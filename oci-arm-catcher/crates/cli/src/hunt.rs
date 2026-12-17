//! Single-writer provisioner. Every possible submission is recorded before touching OCI.

use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use oci_arm_catcher_core::{Client, Error, Instance, LaunchDetails, Plan, RetryReason, catcher};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::billing::{self, Account, Monitor, Sample};
use crate::guard::{self, CostRisk, PaygAttestation};
use crate::settings::{EnvFile, pick};
use crate::state::{self, Pending, State, now, sha256_hex, timestamp};
use crate::ui::{OciOperation, identifier, safe_error};

const DAY: u64 = 86400;
pub static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
pub fn install_signals() -> Result<()> {
    // SAFETY: the handler only stores to a lock-free atomic. Each handler has C ABI.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            ensure!(
                libc::signal(signal, stop as *const () as libc::sighandler_t) != libc::SIG_ERR,
                "could not install shutdown handler"
            );
        }
    }
    Ok(())
}

pub struct Options {
    count: u64,
    runtime: u64,
    os_version: String,
    billing: Option<Monitor>,
    attestation: Option<PaygAttestation>,
}

impl Options {
    pub fn load(file: &EnvFile) -> Result<Self> {
        let result = Self {
            count: pick(None, file, "INSTANCE_COUNT")?.unwrap_or(1),
            runtime: pick(None, file, "MAX_RUNTIME_SECONDS")?.unwrap_or(7 * DAY),
            os_version: pick(None, file, "UBUNTU_VERSION")?.unwrap_or_else(|| "24.04".into()),
            billing: Monitor::load(file)?,
            attestation: PaygAttestation::load(file)?,
        };
        ensure!(result.runtime > 0, "MAX_RUNTIME_SECONDS must be positive");
        Ok(result)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observed {
    #[serde(flatten)]
    instance: Instance,
    shape: String,
    image_id: Option<String>,
    source_details: Option<Value>,
    availability_domain: String,
    shape_config: Value,
    #[serde(default)]
    freeform_tags: std::collections::BTreeMap<String, String>,
    time_created: Option<String>,
}

#[derive(PartialEq, Eq)]
pub enum Mode {
    Run,
    DryRun,
    Resume,
    ReviewBillingPolicy,
    Prepare,
    ResolveRejected,
}

pub fn run(client: &Client, plan: &Plan, file: &EnvFile, mode: Mode, id: &str) -> Result<()> {
    let options = Options::load(file)?;
    let plan_errors = guard::validate_request(plan, options.count);
    let dir = state::directory(file)?;
    if mode == Mode::DryRun {
        let _lock = state::lock(&dir, "hunt.lock")?;
        let path = state::operation(&dir, id, false)?;
        state::check_other_operations(&dir, &path, client.tenancy())?;
        let mut account = Account::open(&dir, client, now())?;
        account.check()?;
        plan_errors?;
        let time = now();
        let subscription = guard::subscription(client, options.attestation.as_ref(), time)?;
        let billing = billing::sample(
            client,
            options.billing.as_ref(),
            subscription.requires_billing(),
            time,
        )?;
        if let Some(sample) = &billing {
            account.record(sample, time)?;
        }
        check_charges(billing.as_ref())?;
        for ad in &plan.availability_domains {
            let mut details = plan.details.clone();
            details.availability_domain.clone_from(ad);
            let usage = guard::preflight(client, &details, &options.os_version, options.count)?;
            state::check_reservations(&dir, client, usage)?;
            verify_attestation_time(&options)?;
            log(&format!(
                "dry_run=passed ad={} subscription={} {}. Billing: {}",
                identifier(ad),
                subscription.label(),
                usage.describe(),
                billing_summary(options.billing.is_some(), billing.as_ref(), time)
            ));
        }
        return Ok(());
    }
    #[cfg(unix)]
    install_signals()?;
    let _lock = state::lock(&dir, "hunt.lock")?;
    let path = state::operation(&dir, id, matches!(mode, Mode::Run | Mode::Prepare))?;
    if mode != Mode::ResolveRejected {
        state::check_other_operations(&dir, &path, client.tenancy())?;
    }
    let binding = binding(client, plan, &options)?;
    let current = state::read::<State>(&path)?;
    if matches!(mode, Mode::Resume | Mode::ResolveRejected) {
        plan_errors?;
        let mut journal = current.context("hunt journal does not exist")?;
        verify_binding(&journal, &binding)?;
        if mode == Mode::ResolveRejected {
            ensure!(
                journal.pending.is_some() && journal.ready == journal.instances.len(),
                "no unresolved LaunchInstance to review"
            );
            ensure!(
                now() >= journal.next,
                "wait for the persisted OCI retry hold"
            );
            let (details, _) = launch_details(plan, &options, &journal)?;
            ensure!(
                lookup(client, &details, journal.pending.as_ref())?.is_none(),
                "a matching OCI instance exists; use resume to reconcile the launch"
            );
            journal.reviewed_rejection = journal.pending.take();
            journal.reservation = None;
            journal.notice(
                "info",
                "Operator confirmed OCI rejected launch",
                "The saved request is recorded as rejected. A new hunt can use a new operation ID."
                    .into(),
            );
            return finish(&path, &mut journal, "rejected_reviewed");
        }
        return resume(client, plan, &options, &dir, &path, &mut journal);
    }
    let mut journal = current.unwrap_or_else(|| {
        let mut s = State::new(binding.clone(), now());
        s.tenancy = Some(client.tenancy().into());
        log(&format!("state=started region={}", client.region()));
        s.notice(
            "info",
            "OCI hunt started",
            format!(
                "Region {}. Target: {} Ubuntu ARM instance(s). Public IPv4 requested: {}.",
                client.region(),
                options.count,
                plan.details.create_vnic_details.assign_public_ip
            ),
        );
        s
    });
    verify_binding(&journal, &binding)?;
    if let Some(ended) = &journal.ended {
        log(&format!("terminal={ended} attempts={}", journal.attempts));
        ensure!(
            !matches!(ended.as_str(), "fatal" | "cost_risk"),
            "hunt requires operator intervention; see the deployment runbook for journal recovery"
        );
        return Ok(());
    }
    journal.tenancy = Some(client.tenancy().into());
    state::write(&path, &journal)?;
    if mode == Mode::Prepare {
        return plan_errors;
    }
    let result = plan_errors.and_then(|()| hunt(client, plan, &options, &dir, &path, &mut journal));
    if let Err(error) = &result {
        if journal.ended.is_some() {
            return result;
        }
        let terminal = if error.downcast_ref::<CostRisk>().is_some() {
            "cost_risk"
        } else {
            "fatal"
        };
        let reason = safe_error(error);
        let summary = format!(
            "{reason}. Subscription: {}. Last verified quota: {}. Billing: {}. Existing OCI resources stay under OCI lifecycle management.",
            journal.subscription.as_deref().unwrap_or("unverified"),
            journal.allowance.as_deref().unwrap_or("usage unverified"),
            billing_summary(
                options.billing.is_some(),
                journal.billing_sample.as_ref(),
                journal.last_billing
            )
        );
        journal.notice("error", "OCI hunt stopped", summary.clone());
        finish(&path, &mut journal, terminal)?;
        log(&format!("reason={summary}"));
    }
    result
}

fn verify_binding(journal: &State, binding: &str) -> Result<()> {
    ensure!(
        journal.version == 1
            && !journal.is_resize()
            && !journal.archived
            && journal.binding == binding,
        "configuration differs from the existing hunt; preserve state and reconcile OCI before starting a new run"
    );
    Ok(())
}

fn resume(
    client: &Client,
    plan: &Plan,
    options: &Options,
    base: &Path,
    path: &Path,
    s: &mut State,
) -> Result<()> {
    ensure!(
        s.ended.as_deref() == Some("cost_risk") || s.unresolved(),
        "resume requires a cost_risk journal or an unresolved submission"
    );
    let time = now();
    let mut account = Account::open(base, client, time)?;
    account.check()?;
    ensure!(
        time >= s.started && time >= s.next,
        "wait for the persisted retry hold and verify the system clock"
    );
    let subscription = guard::subscription(client, options.attestation.as_ref(), time)?;
    let required = subscription.requires_billing()
        || s.billing_usd.is_some_and(|usd| usd > 0.0)
        || s.billing_sample.as_ref().is_some_and(Sample::has_charge);
    // Recovery with a configured monitor requires a usable fresh sample even on Free Tier.
    let monitor = options.billing.as_ref();
    verify_billing_policy(s, monitor)?;
    let billing = billing::sample(client, monitor, required || monitor.is_some(), time)?;
    if let Some(sample) = &billing {
        account.record(sample, time)?;
    }
    check_charges(billing.as_ref())?;

    let (details, _) = launch_details(plan, options, s)?;
    let found =
        s.ready == s.instances.len() && lookup(client, &details, s.pending.as_ref())?.is_some();
    if !found && s.ready == s.instances.len() {
        ensure!(
            s.attempts < plan.max_attempts.unwrap_or(2016),
            "the journal has reached its attempt limit"
        );
    }
    let remaining = options
        .count
        .saturating_sub(s.instances.len() as u64 + u64::from(found));
    let usage = guard::preflight(
        client,
        &details,
        &options.os_version,
        if s.unresolved() { 0 } else { remaining },
    )?;

    verify_attestation_time(options)?;
    let verified_at = now();
    if verified_at >= deadline(s, options) {
        s.resumed_at = Some(verified_at);
    }
    s.subscription = Some(subscription.label().into());
    s.allowance = Some(usage.describe());
    record_billing(s, monitor, billing, time);
    s.ended = None;
    s.notice("info", "OCI hunt cleared to resume", format!(
        "Subscription: {}. {}. Billing: {}. Start the hunt service to continue with the existing journal.",
        subscription.label(), usage.describe(), billing_summary(monitor.is_some(), s.billing_sample.as_ref(), time)
    ));
    state::write(path, s)?;
    log(&format!(
        "state=resume_ready subscription={}",
        subscription.label()
    ));
    Ok(())
}

fn binding(client: &Client, plan: &Plan, options: &Options) -> Result<String> {
    let payload = serde_json::to_vec(&(
        1,
        client.tenancy(),
        client.region(),
        &plan.details,
        &plan.availability_domains,
        plan.interval.as_secs(),
        plan.max_attempts,
        options.count,
        options.runtime,
        &options.os_version,
    ))?;
    Ok(sha256_hex(&payload))
}

fn deadline(s: &State, options: &Options) -> u64 {
    s.resumed_at
        .unwrap_or(s.started)
        .saturating_add(options.runtime)
}

fn hunt(
    client: &Client,
    plan: &Plan,
    options: &Options,
    base: &Path,
    path: &Path,
    s: &mut State,
) -> Result<()> {
    let deadline = deadline(s, options);
    loop {
        let time = now();
        ensure!(
            time >= s.started,
            "system clock moved behind the persisted start time"
        );
        if STOP.load(Ordering::Relaxed) {
            log(&format!(
                "reason=shutdown attempts={} elapsed_s={}",
                s.attempts,
                time - s.started
            ));
            return Ok(());
        }
        verify_attestation_time(options)?;
        if s.ready as u64 >= options.count {
            return finish(path, s, "completed");
        }
        if time >= deadline || (!s.unresolved() && s.attempts >= plan.max_attempts.unwrap_or(2016))
        {
            let reason = if time >= deadline {
                "runtime_limit"
            } else {
                "attempt_limit"
            };
            s.notice("info", "OCI hunt limit reached", format!(
                "{reason}. {} attempts, {} confirmed RUNNING. Pending requests must be reconciled before creating another hunt.",
                s.attempts, s.ready
            ));
            return finish(path, s, reason);
        }
        if time < s.next {
            if time.saturating_sub(s.last_report) >= DAY {
                report(s, path, time, options.billing.is_some())?;
            }
            std::thread::sleep(Duration::from_secs(
                (s.next - time).min(deadline - time).min(1),
            ));
            continue;
        }

        let interval = plan.interval.as_secs();
        let mut account = match Account::open(base, client, time) {
            Ok(account) => account,
            Err(error) if error.is::<state::Busy>() => {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            Err(error) => return Err(error),
        };
        let verified = (|| {
            account.check()?;
            let subscription = match guard::subscription(client, options.attestation.as_ref(), time)
            {
                Ok(subscription) => subscription,
                Err(error) => {
                    s.subscription = None;
                    return Err(error);
                }
            };
            s.subscription = Some(subscription.label().into());
            let required = subscription.requires_billing();
            let monitor = options.billing.as_ref();
            verify_billing_policy(s, monitor)?;
            if required
                || monitor.is_none()
                || s.billing_usd.is_some()
                || s.last_billing == 0
                || time.saturating_sub(s.last_billing) >= DAY
            {
                s.billing_sample = None;
                s.last_billing = 0;
                let billing = billing::sample(client, monitor, required, time)?;
                if let Some(sample) = &billing {
                    account.record(sample, time)?;
                }
                record_billing(s, monitor, billing, time);
                check_charges(s.billing_sample.as_ref())?;
            }
            Ok(())
        })();
        if !check_guard(s, path, verified, interval)? {
            continue;
        }

        let index = s.ready;
        if let Some(id) = s.instances.get(index).cloned() {
            let instance = match get_instance(client, &id) {
                Ok(instance) => instance,
                Err(error) => {
                    read_failed(s, path, error, plan.interval.as_secs())?;
                    continue;
                }
            };
            match instance.instance.lifecycle_state.as_deref() {
                Some("RUNNING") => {
                    let resources = match running_details(client, &instance, &plan.details) {
                        Ok(resources) => resources,
                        Err(error) => {
                            read_failed(s, path, error, plan.interval.as_secs())?;
                            continue;
                        }
                    };
                    s.ready += 1;
                    s.consecutive_429 = 0;
                    s.next = time;
                    let completed = s.ready as u64 == options.count;
                    s.notice(
                        "completed",
                        "OCI instance RUNNING",
                        success(client, options, s, &instance, resources, completed),
                    );
                    if completed {
                        return finish(path, s, "completed");
                    }
                }
                Some("PROVISIONING" | "STARTING" | "CREATING_IMAGE" | "MOVING") => {
                    s.next = now().saturating_add(plan.interval.as_secs());
                    s.consecutive_429 = 0;
                    log(&format!(
                        "state=waiting_for_running next_retry={}",
                        timestamp(s.next)
                    ));
                }
                _ => bail!("OCI accepted an instance that is neither RUNNING nor progressing"),
            }
            if time.saturating_sub(s.last_report) >= DAY {
                report(s, path, time, options.billing.is_some())?;
            } else {
                state::write(path, s)?;
            }
            continue;
        }

        let (details, ad) = launch_details(plan, options, s)?;
        let existing = match lookup(client, &details, s.pending.as_ref()) {
            Ok(instance) => instance,
            Err(error) => {
                read_failed(s, path, error, plan.interval.as_secs())?;
                continue;
            }
        };
        if let Some(instance) = existing {
            s.instances.push(instance.instance.id);
            s.pending = None;
            s.consecutive_429 = 0;
            log("state=reconciled");
            state::write(path, s)?;
            continue;
        }
        ensure!(
            s.pending.is_none(),
            "an earlier LaunchInstance has no confirmed result; reconcile its persisted request in OCI before proceeding"
        );
        let verified = guard::preflight(
            client,
            &details,
            &options.os_version,
            options.count - s.ready as u64,
        )
        .and_then(|usage| {
            state::release_reservations(base, client, usage)?;
            s.allowance = Some(usage.describe());
            let single = crate::guard::launch_resources(&details, 1.0);
            Ok(usage.plus(single))
        });
        let mut reservation = None;
        let verified = verified.map(|value| reservation = Some(value));
        if !check_guard(s, path, verified, interval)? {
            continue;
        }
        if time.saturating_sub(s.last_report) >= DAY {
            report(s, path, time, options.billing.is_some())?;
        }
        let submitted = now();
        if submitted >= deadline || STOP.load(Ordering::Relaxed) {
            continue;
        }
        verify_attestation_time(options)?;
        let token = catcher::random_token();
        s.pending = Some(Pending {
            token: token.clone(),
            started: submitted,
            ad,
            request_id: None,
        });
        s.reservation = reservation;
        s.attempts += 1;
        // A crash before reading the response still leaves a minimum hold.
        s.next = submitted.saturating_add(plan.interval.as_secs().max(900));
        state::write(path, s)?;
        if STOP.load(Ordering::Relaxed) || now() >= deadline {
            s.pending = None;
            s.reservation = None;
            s.attempts -= 1;
            state::write(path, s)?;
            continue;
        }
        verify_attestation_time(options)?;
        log(&format!(
            "state=submitting attempts={} elapsed_s={} ad={}",
            s.attempts,
            submitted - s.started,
            identifier(&details.availability_domain)
        ));
        match launch(client, &details, &token) {
            Ok((instance, request_id)) => {
                ensure!(
                    guard::valid_ocid(&instance.id, "instance"),
                    "invalid instance OCID in launch response"
                );
                s.instances.push(instance.id);
                s.pending = None;
                s.consecutive_429 = 0;
                s.next = now();
                state::write(path, s)?;
                log(&format!(
                    "state=accepted opc_request_id={}",
                    identifier(request_id.as_deref().unwrap_or("-"))
                ));
            }
            Err(error) => {
                let reason = catcher::classify(&error);
                if definite_rejection(&error) {
                    s.pending = None;
                    s.reservation = None;
                } else if let Error::Api(api) = &error
                    && let Some(pending) = &mut s.pending
                {
                    pending.request_id = api.request_id.as_deref().map(identifier);
                }
                if reason == Some(RetryReason::OutOfCapacity) {
                    s.capacity += 1;
                    if s.pending.is_none() {
                        s.ad = (s.ad + 1) % plan.availability_domains.len();
                    }
                }
                let error =
                    anyhow::Error::new(error).context(OciOperation("Compute.LaunchInstance"));
                failed(s, path, error, reason, plan.interval.as_secs())?;
            }
        }
    }
}

fn launch_details(plan: &Plan, options: &Options, s: &State) -> Result<(LaunchDetails, usize)> {
    let mut details = plan.details.clone();
    if options.count > 1 {
        details.display_name = format!("{}-{}", details.display_name, s.ready + 1);
    }
    let ad = s.pending.as_ref().map_or(s.ad, |p| p.ad);
    details.availability_domain = plan
        .availability_domains
        .get(ad)
        .context("invalid persisted AD")?
        .clone();
    Ok((details, ad))
}

fn verify_attestation_time(options: &Options) -> Result<()> {
    if let Some(attestation) = &options.attestation {
        attestation.verify_time(now())?;
    }
    Ok(())
}

fn verify_billing_policy(s: &State, monitor: Option<&Monitor>) -> Result<()> {
    if let (Some(existing), Some(monitor)) = (&s.billing_policy, monitor) {
        ensure!(
            existing == &monitor.fingerprint,
            CostRisk(
                "billing currency or approved baseline differs from the existing hunt journal"
            )
        );
    }
    Ok(())
}

fn record_billing(s: &mut State, monitor: Option<&Monitor>, billing: Option<Sample>, time: u64) {
    if let Some(monitor) = monitor
        && billing.is_some()
        && s.billing_policy.is_none()
    {
        s.billing_policy = Some(monitor.fingerprint.clone());
    }
    s.billing_usd = None;
    s.billing_sample = billing;
    s.last_billing = if monitor.is_some() { time } else { 0 };
}

fn check_charges(billing: Option<&Sample>) -> Result<()> {
    billing.map_or(Ok(()), Sample::ensure_clear)
}

fn check_guard(s: &mut State, path: &Path, result: Result<()>, interval: u64) -> Result<bool> {
    let Err(error) = result else { return Ok(true) };
    if billing::retryable(&error).is_some() {
        read_failed(s, path, error, interval)?;
        return Ok(false);
    }
    if error.downcast_ref::<CostRisk>().is_some()
        || error
            .downcast_ref::<Error>()
            .is_some_and(|err| matches!(err, Error::Api(api) if matches!(api.status, 401 | 403)))
    {
        return Err(error);
    }
    Err(error.context(CostRisk("OCI Always Free preflight could not be verified")))
}

fn billing_summary(enabled: bool, sample: Option<&Sample>, time: u64) -> String {
    match (enabled, sample) {
        (false, _) => "disabled".into(),
        (true, None) => "unavailable".into(),
        (true, Some(sample)) => sample.describe(time),
    }
}

fn report(s: &mut State, path: &Path, time: u64, billing_enabled: bool) -> Result<()> {
    s.last_report = time;
    s.notice("info", "OCI hunt daily report", format!(
        "Attempts: {}. Capacity errors: {}. Rate limits: {}. Elapsed: {}s. Next OCI work: {}. Subscription: {}. Quota: {}. Billing: {}. State: {}.",
        s.attempts, s.capacity, s.throttles, time - s.started, timestamp(s.next),
        s.subscription.as_deref().unwrap_or("unverified"),
        s.allowance.as_deref().unwrap_or("resource usage pending"),
        billing_summary(billing_enabled, s.billing_sample.as_ref(), s.last_billing),
        if s.ready < s.instances.len() { "waiting for RUNNING" } else { "trying to allocate" }
    ));
    state::write(path, s)
}

pub fn read_failed(s: &mut State, path: &Path, error: anyhow::Error, interval: u64) -> Result<()> {
    let reason = error
        .downcast_ref::<Error>()
        .and_then(catcher::classify)
        .filter(|r| *r != RetryReason::OutOfCapacity);
    failed(s, path, error, reason, interval)
}

pub fn failed(
    s: &mut State,
    path: &Path,
    error: anyhow::Error,
    reason: Option<RetryReason>,
    interval: u64,
) -> Result<()> {
    let retry_after = match error.downcast_ref::<Error>() {
        Some(Error::Api(api)) => api.retry_after.unwrap_or_default(),
        _ => Duration::ZERO,
    };
    let detail = safe_error(&error);
    log(&format!("state=oci_error {detail}"));
    let Some(reason) = reason else {
        return Err(error);
    };
    let wait = if reason == RetryReason::Throttled {
        s.throttles += 1;
        s.consecutive_429 += 1;
        let delay = catcher::throttle_delay(
            s.consecutive_429,
            retry_after,
            Duration::from_secs(interval),
            catcher::random_jitter(),
        );
        s.notice(
            "info",
            "OCI rate limited",
            format!(
                "{} consecutive HTTP 429. {detail}. {}.",
                s.consecutive_429,
                delay.map_or_else(
                    || "Stopping".into(),
                    |d| format!("Holding OCI calls for at least {}s", d.as_secs())
                )
            ),
        );
        delay.context("five consecutive HTTP 429 responses")?
    } else {
        s.consecutive_429 = 0;
        Duration::from_secs(interval).max(retry_after)
    };
    let seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() != 0));
    s.next = now().saturating_add(seconds);
    log(&format!(
        "state=waiting attempts={} elapsed_s={} next_retry={}",
        s.attempts,
        now().saturating_sub(s.started),
        timestamp(s.next)
    ));
    state::write(path, s)
}

pub fn definite_rejection(error: &Error) -> bool {
    matches!(
        catcher::classify(error),
        Some(RetryReason::OutOfCapacity | RetryReason::Throttled)
    ) || matches!(error, Error::Api(api) if matches!(api.status, 400 | 401 | 403 | 404 | 412)
            || matches!(api.code.as_str(), "QuotaExceeded" | "LimitExceeded") && api.status < 500)
}

fn lookup(
    client: &Client,
    details: &LaunchDetails,
    pending: Option<&Pending>,
) -> Result<Option<Observed>> {
    use oci_arm_catcher_core::client::query_value;
    let mut uri = format!(
        "/20160918/instances?compartmentId={}",
        details.compartment_id
    );
    if pending.is_none() {
        uri.push_str(&format!(
            "&displayName={}",
            query_value(&details.display_name)
        ));
    }
    let items: Vec<Observed> = client
        .list("iaas", &uri)
        .context(OciOperation("Compute.ListInstances"))?;
    let marker = pending.map(|p| sha256_hex(p.token.as_bytes()));
    let mut matches = items.into_iter().filter(|obj| {
        obj.instance.display_name.as_deref() == Some(details.display_name.as_str())
            || marker.as_ref().is_some_and(|marker| {
                obj.freeform_tags.get("oci-arm-catcher-request") == Some(marker)
            })
    });
    let Some(found) = matches.next() else {
        return Ok(None);
    };
    // A terminated match can be the result of the uncertain request. Never replace automatically.
    ensure!(
        matches.next().is_none()
            && guard::valid_ocid(&found.instance.id, "instance")
            && found.shape == details.shape
            && matches_image(&found, details)
            && found.shape_config["ocpus"].as_f64() == Some(f64::from(details.shape_config.ocpus))
            && found.shape_config["memoryInGBs"].as_f64()
                == Some(f64::from(details.shape_config.memory_in_gbs))
            && marker.as_ref().is_none_or(|marker| {
                found.availability_domain == details.availability_domain
                    && found.freeform_tags.get("oci-arm-catcher-request") == Some(marker)
            }),
        "an instance with the requested name already exists and could not be matched safely"
    );
    Ok(Some(found))
}

fn get_instance(client: &Client, id: &str) -> Result<Observed> {
    ensure!(
        guard::valid_ocid(id, "instance"),
        "invalid persisted instance OCID"
    );
    let instance: Observed = client
        .get("iaas", &format!("/20160918/instances/{id}"))
        .context(OciOperation("Compute.GetInstance"))?;
    ensure!(
        instance.instance.id == id,
        "OCI returned an unexpected instance OCID"
    );
    Ok(instance)
}

fn launch(
    client: &Client,
    details: &LaunchDetails,
    token: &str,
) -> oci_arm_catcher_core::Result<(Instance, Option<String>)> {
    let mut body = serde_json::to_value(details)
        .map_err(|_| Error::Transport("invalid launch body".into()))?;
    body["freeformTags"] = json!({"oci-arm-catcher-request": sha256_hex(token.as_bytes())});
    body["sourceDetails"]["bootVolumeVpusPerGB"] = json!(10);
    client.post_with_id(
        "iaas",
        "/20160918/instances",
        &body,
        &[("opc-retry-token", token)],
    )
}

fn matches_image(instance: &Observed, details: &LaunchDetails) -> bool {
    instance
        .image_id
        .as_deref()
        .or_else(|| instance.source_details.as_ref()?.get("imageId")?.as_str())
        == Some(details.source_details.image_id.as_str())
}

struct RunningResources {
    boot_gb: u64,
    public_ip: Option<Ipv4Addr>,
}

fn running_details(
    client: &Client,
    instance: &Observed,
    d: &LaunchDetails,
) -> Result<RunningResources> {
    let id = &instance.instance.id;
    let compartment = &d.compartment_id;
    ensure!(
        matches_image(instance, d)
            && instance.shape == d.shape
            && instance.shape_config["ocpus"].as_f64() == Some(f64::from(d.shape_config.ocpus))
            && instance.shape_config["memoryInGBs"].as_f64()
                == Some(f64::from(d.shape_config.memory_in_gbs)),
        "RUNNING instance does not match the desired platform, image or shape"
    );
    let (_, size) = guard::boot_volume(client, compartment, &instance.availability_domain, id)?;
    ensure!(
        Some(size) == d.source_details.boot_volume_size_in_gbs,
        CostRisk("RUNNING instance boot volume differs from the expected size")
    );
    let attachments: Vec<Value> = client
        .list(
            "iaas",
            &format!("/20160918/vnicAttachments?compartmentId={compartment}&instanceId={id}"),
        )
        .context(OciOperation("Compute.ListVnicAttachments"))?;
    let [attachment]: [&Value; 1] = attachments
        .iter()
        .filter(|item| item["lifecycleState"] == "ATTACHED")
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected one attached VNIC"))?;
    let vnic = attachment["vnicId"]
        .as_str()
        .filter(|id| guard::valid_ocid(id, "vnic"))
        .context("instance VNIC is unavailable")?;
    let vnic: Value = client
        .get("iaas", &format!("/20160918/vnics/{vnic}"))
        .context(OciOperation("Networking.GetVnic"))?;
    let public_ip = vnic["publicIp"].as_str().and_then(|ip| ip.parse().ok());
    ensure!(
        vnic["subnetId"] == d.create_vnic_details.subnet_id
            && vnic["isPrimary"] == true
            && vnic["privateIp"].as_str().is_some_and(|ip| !ip.is_empty())
            && if d.create_vnic_details.assign_public_ip {
                public_ip.is_some()
            } else {
                vnic["publicIp"].is_null()
            },
        CostRisk(
            "could not verify the primary VNIC matches the configured subnet and public IPv4 setting"
        )
    );
    Ok(RunningResources {
        boot_gb: size,
        public_ip,
    })
}

fn success(
    client: &Client,
    options: &Options,
    s: &State,
    instance: &Observed,
    resources: RunningResources,
    completed: bool,
) -> String {
    format!(
        "Region: {}. Name: {}. Instance OCID: {}. OCPU: {}. RAM: {} GB. Boot: {} GB. OS: Ubuntu {} ARM64. Public IP: {}. Attempts: {}. Elapsed: {}s. OCI state: RUNNING. OCI timeCreated: {}. Verified: {}. Subscription: {}. Quota: {}. Billing: {}. Hunt: {}.",
        client.region(),
        instance
            .instance
            .display_name
            .as_deref()
            .unwrap_or("unknown"),
        instance.instance.id,
        instance.shape_config["ocpus"],
        instance.shape_config["memoryInGBs"],
        resources.boot_gb,
        options.os_version,
        resources
            .public_ip
            .map_or_else(|| "none".into(), |ip| ip.to_string()),
        s.attempts,
        now().saturating_sub(s.started),
        instance.time_created.as_deref().unwrap_or("unknown"),
        timestamp(now()),
        s.subscription.as_deref().unwrap_or("unverified"),
        s.allowance.as_deref().unwrap_or("no allocation required"),
        billing_summary(
            options.billing.is_some(),
            s.billing_sample.as_ref(),
            s.last_billing
        ),
        if completed {
            "completed"
        } else {
            "continuing to requested count"
        }
    )
}

pub fn finish(path: &Path, s: &mut State, terminal: &str) -> Result<()> {
    s.ended = Some(terminal.into());
    state::write(path, s)?;
    log(&format!(
        "terminal={terminal} attempts={} elapsed_s={}",
        s.attempts,
        now().saturating_sub(s.started)
    ));
    Ok(())
}

pub fn log(message: &str) {
    println!("{} {message}", timestamp(now()));
}
