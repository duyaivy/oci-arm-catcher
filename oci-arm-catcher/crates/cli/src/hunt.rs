//! Single-writer provisioner. Every possible submission is recorded before touching OCI.

use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use oci_arm_catcher_core::{Client, Error, Instance, LaunchDetails, Plan, RetryReason, catcher};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::guard::{self, CostRisk};
use crate::settings::{EnvFile, pick};
use crate::state::{self, Pending, State, now, timestamp};
use crate::ui::{identifier, safe_error};

const DAY: u64 = 86400;
const RETRY_TOKEN_WINDOW: u64 = DAY - 60;
static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
fn install_signals() -> Result<()> {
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
    billing: bool,
}

impl Options {
    pub fn load(file: &EnvFile) -> Result<Self> {
        let result = Self {
            count: pick(None, file, "INSTANCE_COUNT")?.unwrap_or(1),
            runtime: pick(None, file, "MAX_RUNTIME_SECONDS")?.unwrap_or(7 * DAY),
            os_version: pick(None, file, "UBUNTU_VERSION")?.unwrap_or_else(|| "24.04".into()),
            billing: pick(None, file, "BILLING_MONITOR_ENABLED")?.unwrap_or(false),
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

pub fn run(client: &Client, plan: &Plan, file: &EnvFile, dry_run: bool) -> Result<()> {
    let options = Options::load(file)?;
    let plan_errors = guard::validate_request(plan, options.count);
    if dry_run {
        plan_errors?;
        for ad in &plan.availability_domains {
            let mut details = plan.details.clone();
            details.availability_domain.clone_from(ad);
            let usage = guard::preflight(client, &details, &options.os_version, options.count)?;
            log(&format!(
                "dry_run=passed ad={} {}",
                identifier(ad),
                usage.describe()
            ));
        }
        return Ok(());
    }
    #[cfg(unix)]
    install_signals()?;
    let dir = state::directory(file)?;
    let _lock = state::lock(&dir, "hunt.lock")?;
    let path = dir.join("hunt.json");
    let binding = binding(client, plan, &options)?;
    let current = state::read::<State>(&path)?;
    let mut journal = current.unwrap_or_else(|| {
        let mut s = State::new(binding.clone(), now());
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
    ensure!(
        journal.version == 1 && journal.binding == binding,
        "configuration differs from the existing hunt; preserve state and reconcile OCI before starting a new run"
    );
    if let Some(ended) = &journal.ended {
        log(&format!("terminal={ended} attempts={}", journal.attempts));
        ensure!(
            !matches!(ended.as_str(), "fatal" | "cost_risk"),
            "hunt requires operator intervention"
        );
        return Ok(());
    }
    state::write(&path, &journal)?;
    let result = plan_errors.and_then(|()| hunt(client, plan, &options, &path, &mut journal));
    if let Err(error) = &result {
        if journal.ended.is_some() {
            return result;
        }
        let mut terminal = "fatal";
        let mut status = "error";
        if error.downcast_ref::<CostRisk>().is_some() {
            terminal = "cost_risk";
            status = "needs_approval";
        }
        let reason = safe_error(error);
        journal.notice(status, "OCI hunt stopped", reason.clone());
        finish(&path, &mut journal, terminal)?;
        log(&format!("reason={reason}"));
    }
    result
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

fn sha256_hex(payload: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, payload)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn hunt(client: &Client, plan: &Plan, options: &Options, path: &Path, s: &mut State) -> Result<()> {
    let deadline = s.started.saturating_add(options.runtime);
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
        if s.ready as u64 >= options.count {
            return finish(path, s, "completed");
        }
        if time >= deadline
            || (s.ready == s.instances.len() && s.attempts >= plan.max_attempts.unwrap_or(2016))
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
                report(s, path, time)?;
            }
            std::thread::sleep(Duration::from_secs(
                (s.next - time).min(deadline - time).min(1),
            ));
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
            state::write(path, s)?;
            continue;
        }

        let mut details = plan.details.clone();
        if options.count > 1 {
            details.display_name = format!("{}-{}", details.display_name, index + 1);
        }
        let ad = s.pending.as_ref().map_or(s.ad, |p| p.ad);
        details.availability_domain = plan
            .availability_domains
            .get(ad)
            .context("invalid persisted AD")?
            .clone();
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
            can_replay(s.pending.as_ref(), now()),
            "OCI retry token is near expiry or the clock moved backwards; reconcile the pending launch manually"
        );
        let verified = match guard::preflight(
            client,
            &details,
            &options.os_version,
            options.count - s.ready as u64,
        ) {
            Ok(usage) => usage,
            Err(error) => {
                // An unavailable cost guard can retry an explicit 429 only, without submitting.
                if error.downcast_ref::<Error>().is_some_and(|err| {
                    matches!(catcher::classify(err), Some(RetryReason::Throttled))
                }) {
                    read_failed(s, path, error, plan.interval.as_secs())?;
                    continue;
                }
                let reason = safe_error(&error);
                log(&format!("phase=cost_preflight {reason}"));
                if error.downcast_ref::<Error>().is_some_and(
                    |err| matches!(err, Error::Api(api) if matches!(api.status, 401 | 403)),
                ) {
                    return Err(error);
                }
                return Err(error.context(CostRisk(
                    "Always Free verification failed; review OCI limits, subscription and image",
                )));
            }
        };
        s.allowance = Some(verified.describe());
        if options.billing && (s.last_billing == 0 || time.saturating_sub(s.last_billing) >= DAY) {
            check_billing(client, s, path, time, plan.interval.as_secs())?;
            if s.ended.is_some() {
                return Err(CostRisk("OCI billing reported a positive charge").into());
            }
            if s.next > now() {
                continue;
            }
        }
        if time.saturating_sub(s.last_report) >= DAY {
            report(s, path, time)?;
        }
        let submitted = now();
        if submitted >= deadline || STOP.load(Ordering::Relaxed) {
            continue;
        }
        ensure!(
            can_replay(s.pending.as_ref(), submitted),
            "OCI retry token is near expiry; reconcile the pending launch manually"
        );
        let uncertain = s.pending.is_some();
        let pending = s.pending.get_or_insert_with(|| Pending {
            token: catcher::random_token(),
            started: submitted,
            ad,
        });
        let token = pending.token.clone();
        s.attempts += 1;
        // A crash before reading the response still leaves a minimum hold.
        s.next = submitted.saturating_add(plan.interval.as_secs().max(900));
        state::write(path, s)?;
        if STOP.load(Ordering::Relaxed) || now() >= deadline {
            continue;
        }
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
                if !uncertain
                    && matches!(
                        reason,
                        Some(RetryReason::OutOfCapacity | RetryReason::Throttled)
                    )
                {
                    s.pending = None;
                }
                if reason == Some(RetryReason::OutOfCapacity) {
                    s.capacity += 1;
                    if s.pending.is_none() {
                        s.ad = (s.ad + 1) % plan.availability_domains.len();
                    }
                }
                failed(s, path, error, reason, plan.interval.as_secs())?;
            }
        }
    }
}

fn check_billing(
    client: &Client,
    s: &mut State,
    path: &Path,
    time: u64,
    interval: u64,
) -> Result<()> {
    s.last_billing = time;
    s.billing_usd = match guard::costs(client, time) {
        Ok(cost) => cost,
        Err(error) => {
            log(&format!("phase=billing {}", safe_error(&error)));
            if error
                .downcast_ref::<Error>()
                .is_some_and(|e| matches!(e, Error::Api(api) if api.status == 429))
            {
                s.billing_usd = None;
                read_failed(s, path, error, interval)?;
            }
            None
        }
    };
    if let Some(amount) = s.billing_usd.filter(|amount| *amount > 0.0) {
        s.notice(
            "error",
            "OCI billing recorded charges",
            format!("USD {amount:.6} (last two complete UTC days)"),
        );
        return finish(path, s, "cost_risk");
    }
    state::write(path, s)
}

fn report(s: &mut State, path: &Path, time: u64) -> Result<()> {
    s.last_report = time;
    let billing = s.billing_usd.map_or_else(
        || "Unavailable or disabled".into(),
        |amount| {
            format!(
                "USD {amount:.6} (sample taken {} for the preceding two complete UTC days)",
                timestamp(s.last_billing)
            )
        },
    );
    s.notice("info", "OCI hunt daily report", format!(
        "Attempts: {}. Capacity errors: {}. Rate limits: {}. Elapsed: {}s. Next OCI work: {}. Last verified: {}. Billing: {}. State: {}.",
        s.attempts, s.capacity, s.throttles, time - s.started, timestamp(s.next),
        s.allowance.as_deref().unwrap_or("resource usage pending"), billing,
        if s.ready < s.instances.len() { "waiting for RUNNING" } else { "trying to allocate" }
    ));
    state::write(path, s)
}

fn read_failed(s: &mut State, path: &Path, error: anyhow::Error, interval: u64) -> Result<()> {
    match error.downcast::<Error>() {
        Ok(error) => {
            let reason = catcher::classify(&error).filter(|r| *r != RetryReason::OutOfCapacity);
            failed(s, path, error, reason, interval)
        }
        Err(error) => Err(error),
    }
}

fn failed(
    s: &mut State,
    path: &Path,
    error: Error,
    reason: Option<RetryReason>,
    interval: u64,
) -> Result<()> {
    let retry_after = match &error {
        Error::Api(api) => api.retry_after.unwrap_or_default(),
        _ => Duration::ZERO,
    };
    let error = anyhow::Error::from(error);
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

fn can_replay(pending: Option<&Pending>, time: u64) -> bool {
    pending.is_none_or(|p| {
        time.checked_sub(p.started)
            .is_some_and(|age| age < RETRY_TOKEN_WINDOW)
    })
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
    let items: Vec<Observed> = client.list("iaas", &uri)?;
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
            && marker
                .as_ref()
                .is_none_or(
                    |marker| found.freeform_tags.get("oci-arm-catcher-request") == Some(marker)
                ),
        "an instance with the requested name already exists and could not be matched safely"
    );
    Ok(Some(found))
}

fn get_instance(client: &Client, id: &str) -> Result<Observed> {
    ensure!(
        guard::valid_ocid(id, "instance"),
        "invalid persisted instance OCID"
    );
    let instance: Observed = client.get("iaas", &format!("/20160918/instances/{id}"))?;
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
    use oci_arm_catcher_core::client::query_value;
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
    let attachments: Vec<Value> = client.list("iaas", &format!(
        "/20160918/bootVolumeAttachments?compartmentId={compartment}&availabilityDomain={}&instanceId={id}",
        query_value(&instance.availability_domain)
    ))?;
    let boot = attachments
        .iter()
        .find(|item| item["lifecycleState"] == "ATTACHED")
        .and_then(|item| item["bootVolumeId"].as_str())
        .filter(|id| guard::valid_ocid(id, "bootvolume"))
        .context("RUNNING instance did not report an attached boot volume")?;
    let volume: Value = client.get("iaas", &format!("/20160918/bootVolumes/{boot}"))?;
    let size = volume["sizeInGBs"]
        .as_u64()
        .context("could not verify actual boot volume size")?;
    ensure!(
        Some(size) == d.source_details.boot_volume_size_in_gbs && volume["vpusPerGB"] == 10,
        CostRisk("RUNNING instance boot volume differs from the expected size or Balanced tier")
    );
    let attachments: Vec<Value> = client.list(
        "iaas",
        &format!("/20160918/vnicAttachments?compartmentId={compartment}&instanceId={id}"),
    )?;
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
    let vnic: Value = client.get("iaas", &format!("/20160918/vnics/{vnic}"))?;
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
        "Region: {}. Name: {}. Instance OCID: {}. OCPU: {}. RAM: {} GB. Boot: {} GB. OS: Ubuntu {} ARM64. Public IP: {}. Attempts: {}. Elapsed: {}s. OCI state: RUNNING. OCI timeCreated: {}. Verified: {}. Hunt: {}.",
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
        if completed {
            "completed"
        } else {
            "continuing to requested count"
        }
    )
}

fn finish(path: &Path, s: &mut State, terminal: &str) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_launch_expires_without_fresh_token() {
        let pending = Pending {
            token: "kept".into(),
            started: 5,
            ad: 0,
        };
        assert!(can_replay(Some(&pending), 5 + RETRY_TOKEN_WINDOW - 1));
        assert!(!can_replay(Some(&pending), 5 + RETRY_TOKEN_WINDOW));
        assert!(!can_replay(Some(&pending), 4));
    }
}
