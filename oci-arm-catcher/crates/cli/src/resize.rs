//! Conditional A1 shape updates with a write-ahead journal and read-only reconciliation.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use oci_arm_catcher_core::{A1_FLEX, Client, Error, RetryReason, catcher};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::billing::{self, Account, Monitor};
use crate::guard::{self, CostRisk, PaygAttestation, Usage};
use crate::hunt::{self, Mode, STOP, log};
use crate::settings::{EnvFile, parse_env, pick};
use crate::state::{self, State, now, sha256_hex, timestamp};
use crate::ui::{OciOperation, identifier, safe_error};

const GET: OciOperation = OciOperation("Compute.GetInstance");
const UPDATE: OciOperation = OciOperation("Compute.UpdateInstance");
const PROFILE_KEYS: [&str; 6] = [
    "RESIZE_INSTANCE_ID",
    "RESIZE_TARGET_OCPUS",
    "RESIZE_TARGET_MEMORY_GB",
    "RESIZE_RETRY_INTERVAL",
    "RESIZE_MAX_RUNTIME_SECONDS",
    "RESIZE_MAX_ATTEMPTS",
];

pub fn load_profile(file: &mut EnvFile, shared_path: Option<&Path>, name: &str) -> Result<()> {
    let path = shared_path
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .join("resize.d")
        .join(format!("{name}.env"));
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let profile = parse_env(&text);
    ensure!(
        profile
            .keys()
            .all(|key| key == "COMPARTMENT_ID" || PROFILE_KEYS.contains(&key.as_str())),
        "resize profiles may set only COMPARTMENT_ID and resize target or retry settings"
    );
    for key in PROFILE_KEYS {
        file.remove(key);
    }
    file.extend(profile);
    Ok(())
}

#[derive(Deserialize, Serialize)]
pub struct Progress {
    instance: String,
    ad: String,
    original: Size,
    boot_id: String,
    boot_gb: u64,
    baseline: Option<String>,
    pub pending: Option<PendingUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewed_rejection: Option<PendingUpdate>,
}

#[derive(Deserialize, Serialize)]
pub struct PendingUpdate {
    token: String,
    etag: String,
    pub started: u64,
    pub request_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
struct Size {
    ocpus: f64,
    memory: f64,
}

impl Size {
    fn describe(self) -> String {
        format!("{} OCPU / {} GB RAM", self.ocpus, self.memory)
    }

    fn from_config(config: &Value) -> Result<Self> {
        let read = |key: &str| {
            config[key]
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)
                .context(CostRisk("invalid live A1 shape configuration"))
        };
        Ok(Self {
            ocpus: read("ocpus")?,
            memory: read("memoryInGBs")?,
        })
    }
}

struct Options {
    instance: String,
    compartment: String,
    target: Size,
    interval: u64,
    runtime: u64,
    attempts: u64,
    monitor: Option<Monitor>,
    attestation: Option<PaygAttestation>,
}

impl Options {
    fn load(file: &EnvFile) -> Result<Self> {
        let options = Self {
            instance: required(file, "RESIZE_INSTANCE_ID")?,
            compartment: compartment(file)?,
            target: Size {
                ocpus: required(file, "RESIZE_TARGET_OCPUS")?,
                memory: required(file, "RESIZE_TARGET_MEMORY_GB")?,
            },
            interval: pick(None, file, "RESIZE_RETRY_INTERVAL")?.unwrap_or(300),
            runtime: pick(None, file, "RESIZE_MAX_RUNTIME_SECONDS")?.unwrap_or(604800),
            attempts: pick(None, file, "RESIZE_MAX_ATTEMPTS")?.unwrap_or(2016),
            monitor: Monitor::load(file)?,
            attestation: PaygAttestation::load(file)?,
        };
        ensure!(
            guard::valid_ocid(&options.instance, "instance"),
            "invalid RESIZE_INSTANCE_ID"
        );
        ensure!(
            matches!(options.target.ocpus, 1.0 | 2.0)
                && (options.target.ocpus..=12.0).contains(&options.target.memory),
            "resize target must use 1 or 2 OCPUs and 1–12 GB RAM"
        );
        ensure!(
            options.interval > 0 && options.runtime > 0 && options.attempts > 0,
            "resize retry interval, runtime and attempt limit must be positive"
        );
        Ok(options)
    }

    fn path(&self) -> String {
        format!("/20160918/instances/{}", self.instance)
    }

    fn binding(&self, client: &Client) -> Result<String> {
        Ok(sha256_hex(&serde_json::to_vec(&(
            "resize-v1",
            client.tenancy(),
            client.region(),
            &self.compartment,
            &self.instance,
            self.target,
            self.interval,
            self.runtime,
            self.attempts,
        ))?))
    }

    fn observe(&self, client: &Client) -> Result<Live> {
        let (instance, etag): (Value, _) =
            client.get_with_etag("iaas", &self.path()).context(GET)?;
        let region = match instance["region"].as_str() {
            Some("iad") => Some("us-ashburn-1"),
            Some("phx") => Some("us-phoenix-1"),
            region => region,
        };
        ensure!(
            instance["id"] == self.instance
                && instance["compartmentId"] == self.compartment
                && region == Some(client.region())
                && instance["shape"] == A1_FLEX
                && instance["preemptibleInstanceConfig"].is_null(),
            CostRisk(
                "selected instance does not match the configured compartment, region or regular A1 Flex shape"
            )
        );
        let ad = instance["availabilityDomain"]
            .as_str()
            .filter(|ad| !ad.is_empty())
            .context("instance availability domain is missing")?;
        let shape = &instance["shapeConfig"];
        let baseline = match &shape["baselineOcpuUtilization"] {
            Value::Null => None,
            Value::String(value) if value == "BASELINE_1_1" => None,
            Value::String(value) if matches!(value.as_str(), "BASELINE_1_2" | "BASELINE_1_8") => {
                Some(value.clone())
            }
            _ => bail!(CostRisk("unrecognized A1 baseline OCPU utilization")),
        };
        ensure!(
            [
                &shape["localDisks"],
                &shape["nvmes"],
                &shape["localVolumeSizeInGBs"]
            ]
            .iter()
            .all(|value| value.is_null() || value.as_u64() == Some(0))
                && shape["resourceManagement"].is_null(),
            CostRisk("additional shape options require manual review")
        );
        Ok(Live {
            ad: ad.into(),
            etag,
            size: Size::from_config(shape)?,
            lifecycle: instance["lifecycleState"]
                .as_str()
                .unwrap_or_default()
                .into(),
            baseline,
        })
    }
}

struct Live {
    ad: String,
    etag: Option<String>,
    size: Size,
    lifecycle: String,
    baseline: Option<String>,
}

fn required<T: std::str::FromStr>(file: &EnvFile, key: &str) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    pick(None, file, key)?.with_context(|| format!("{key} is required"))
}

fn compartment(file: &EnvFile) -> Result<String> {
    let id: String = required(file, "COMPARTMENT_ID")?;
    ensure!(
        guard::valid_ocid(&id, "compartment") || guard::valid_ocid(&id, "tenancy"),
        "invalid COMPARTMENT_ID"
    );
    Ok(id)
}

pub fn list(client: &Client, file: &EnvFile) -> Result<()> {
    let compartment = compartment(file)?;
    guard::verify_compartment(client, &compartment)?;
    let instances: Vec<Value> = client
        .list(
            "iaas",
            &format!("/20160918/instances?compartmentId={compartment}"),
        )
        .context(OciOperation("Compute.ListInstances"))?;
    for instance in instances {
        if instance["shape"] == A1_FLEX && instance["lifecycleState"] != "TERMINATED" {
            println!(
                "{} {} {} {}",
                identifier(instance["id"].as_str().unwrap_or_default()),
                identifier(instance["displayName"].as_str().unwrap_or_default()),
                identifier(instance["lifecycleState"].as_str().unwrap_or_default()),
                Size::from_config(&instance["shapeConfig"])?.describe()
            );
        }
    }
    Ok(())
}

pub fn run(client: &Client, file: &EnvFile, mode: Mode, id: &str) -> Result<()> {
    ensure!(id != "legacy", "resize requires a named operation ID");
    let options = Options::load(file)?;
    let base = state::directory(file)?;
    let _lock = state::lock(&base, "hunt.lock")?;
    let path = state::operation(&base, id, matches!(mode, Mode::Run | Mode::Prepare))?;
    let binding = options.binding(client)?;
    let mut s = state::read::<State>(&path)?.unwrap_or_else(|| State::new(binding.clone(), now()));
    ensure!(
        s.version == 1 && s.binding == binding && !s.archived && s.instances.is_empty(),
        "resize settings differ from the operation journal or it is archived"
    );
    if !matches!(mode, Mode::Resume | Mode::ResolveRejected) {
        state::check_other_operations(&base, &path, client.tenancy())?;
    }
    let operation = Operation {
        client,
        options: &options,
        base: &base,
        path: &path,
    };
    if mode == Mode::DryRun {
        return operation.dry_run(&mut s, false);
    }
    if matches!(
        mode,
        Mode::Resume | Mode::ResolveRejected | Mode::ReviewBillingPolicy
    ) {
        ensure!(s.is_resize(), "resize journal does not exist");
        ensure!(now() >= s.next, "wait for the persisted OCI retry hold");
        if mode == Mode::ResolveRejected {
            return operation.confirm_rejection(&mut s);
        }
        let review = mode == Mode::ReviewBillingPolicy;
        if s.unresolved() {
            ensure!(
                !review,
                "use resume to reconcile the pending UpdateInstance before reviewing the billing policy"
            );
            operation.reconcile(&mut s, &options.observe(client)?)?;
            ensure!(
                !s.unresolved(),
                "UpdateInstance remains unresolved; preserve the journal and review OCI Audit"
            );
            return Ok(());
        }
        ensure!(
            s.ended.as_deref() == Some("cost_risk") || (review && s.ended.is_none()),
            "resume requires an unresolved request or cost_risk journal; billing policy review also accepts an open resize"
        );
        operation.dry_run(&mut s, review)?;
        if review {
            s.notice(
                "info",
                "Operator reviewed OCI resize billing policy",
                "The resize policy was recorded after fresh subscription, billing and quota checks.".into(),
            );
        }
        if now() >= operation.deadline(&s) {
            s.resumed_at = Some(now());
        }
        s.ended = None;
        state::write(&path, &s)?;
        return Ok(());
    }
    if let Some(ended) = &s.ended {
        log(&format!("terminal={ended} attempts={}", s.attempts));
        ensure!(
            ended == "completed",
            "resize needs operator review; inspect the operation journal"
        );
        return Ok(());
    }
    #[cfg(unix)]
    hunt::install_signals()?;
    if !s.is_resize() {
        s.tenancy = Some(client.tenancy().into());
        s.resize_operation = true;
        s.notice(
            "info",
            "OCI resize started",
            format!(
                "{}. Target: {}. OCI can reboot the instance during resize.",
                options.instance,
                options.target.describe()
            ),
        );
        state::write(&path, &s)?;
    }
    if mode == Mode::Prepare {
        let live = options.observe(client)?;
        if s.resize.is_none() {
            s.resize = Some(operation.snapshot(&live)?);
            state::write(&path, &s)?;
        }
        return Ok(());
    }
    let result = operation.run(&mut s);
    if let Err(error) = &result {
        let (terminal, title) = if s.unresolved() {
            ("intervention", "OCI resize requires operator intervention")
        } else if error.is::<CostRisk>() {
            ("cost_risk", "OCI resize guard blocked the operation")
        } else {
            ("fatal", "OCI resize failed")
        };
        s.notice("error", title, safe_error(error));
        hunt::finish(&path, &mut s, terminal)?;
    }
    result
}

struct Operation<'a> {
    client: &'a Client,
    options: &'a Options,
    base: &'a Path,
    path: &'a Path,
}

impl Operation<'_> {
    fn snapshot(&self, live: &Live) -> Result<Progress> {
        ensure!(
            live.lifecycle == "RUNNING",
            CostRisk("resize requires a RUNNING A1 instance")
        );
        let (boot_id, boot_gb) = self.boot(live)?;
        Ok(Progress {
            instance: self.options.instance.clone(),
            ad: live.ad.clone(),
            original: live.size,
            boot_id,
            boot_gb,
            baseline: live.baseline.clone(),
            pending: None,
            reviewed_rejection: None,
        })
    }

    fn boot(&self, live: &Live) -> Result<(String, u64)> {
        guard::boot_volume(
            self.client,
            &self.options.compartment,
            &live.ad,
            &self.options.instance,
        )
    }

    fn verify_boot(&self, progress: &Progress, live: &Live) -> Result<()> {
        ensure!(
            live.ad == progress.ad
                && live.baseline == progress.baseline
                && self.boot(live)? == (progress.boot_id.clone(), progress.boot_gb),
            CostRisk("boot volume, placement or baseline CPU configuration changed during resize")
        );
        Ok(())
    }

    fn dry_run(&self, s: &mut State, review: bool) -> Result<()> {
        ensure!(
            !s.unresolved(),
            "use resume to reconcile the unresolved request before a resize dry-run"
        );
        let live = self.options.observe(self.client)?;
        let progress = self.snapshot(&live)?;
        if let Some(previous) = &s.resize {
            self.verify_boot(previous, &live)?;
            ensure!(
                live.size == previous.original || live.size == self.options.target,
                CostRisk("current shape differs from both the journal and resize target")
            );
        }
        let mut account = Account::open(self.base, self.client, now())?;
        let (usage, delta, billing) =
            self.verify(s, &mut account, &live, progress.boot_gb, review)?;
        state::check_reservations(self.base, self.client, usage)?;
        if live.size != self.options.target {
            ensure!(
                live.etag.is_some(),
                CostRisk("missing instance ETag; conditional UpdateInstance is required")
            );
        }
        println!(
            "dry_run=passed instance={} lifecycle=RUNNING current={} target={} boot={} GB unchanged. {}. Additional: {} OCPU / {} GB RAM. {}",
            progress.instance,
            live.size.describe(),
            self.options.target.describe(),
            progress.boot_gb,
            usage.describe(),
            delta.ocpus,
            delta.memory,
            billing
        );
        Ok(())
    }

    fn verify(
        &self,
        s: &mut State,
        account: &mut Account,
        live: &Live,
        boot_gb: u64,
        review: bool,
    ) -> Result<(Usage, Usage, String)> {
        account.check()?;
        let t = now();
        let subscription = guard::subscription(self.client, self.options.attestation.as_ref(), t)?;
        let required = subscription.requires_billing();
        let monitor = self.options.monitor.as_ref();
        let fingerprint = monitor.map(|monitor| monitor.fingerprint.as_str());
        let policy_changed = s
            .resize_billing_required
            .is_some_and(|previous| previous != required)
            || ((s.resize_billing_required.is_some() || s.billing_policy.is_some())
                && s.billing_policy.as_deref() != fingerprint);
        let resolving = s.unresolved();
        ensure!(
            review || resolving || !policy_changed,
            CostRisk(
                "resize billing policy changed; review subscription, BILLING_MONITOR_ENABLED, currency and baseline, then run resume --review-billing-policy for this operation"
            )
        );
        let billing = billing::sample(
            self.client,
            monitor,
            required || (monitor.is_some() && (review || s.billing_policy.is_some())),
            t,
        )?;
        if let Some(sample) = &billing {
            account.record(sample, t)?;
        }
        if !resolving && (billing.is_some() || monitor.is_none()) {
            s.resize_billing_required = Some(required);
            s.billing_policy = fingerprint.map(str::to_owned);
        }
        let summary = if let Some(sample) = billing {
            let clear = sample.ensure_clear();
            let summary = sample.describe(t);
            if !resolving {
                s.last_billing = t;
                s.billing_sample = Some(sample);
            }
            clear?;
            summary
        } else {
            "posted billing unverified".into()
        };
        let target = self.options.target;
        let delta = Usage {
            ocpus: (target.ocpus - live.size.ocpus).max(0.0),
            memory: (target.memory - live.size.memory).max(0.0),
            volumes: 0.0,
        };
        let inventory = self.inventory(live)?;
        let current = Usage {
            ocpus: inventory.ocpus,
            memory: inventory.memory,
            volumes: boot_gb as f64,
        };
        let usage = guard::resources(
            self.client,
            &self.options.compartment,
            Some(&live.ad),
            delta,
            current,
        )?;
        self.verify_attestation()?;
        Ok((
            usage,
            delta,
            format!(
                "Subscription: {}. Billing verification: {summary}",
                subscription.label()
            ),
        ))
    }

    fn inventory(&self, live: &Live) -> Result<Size> {
        let compartment = &self.options.compartment;
        let instances: Vec<Value> = self
            .client
            .list(
                "iaas",
                &format!("/20160918/instances?compartmentId={compartment}"),
            )
            .context(OciOperation("Compute.ListInstances"))?;
        let mut matched = false;
        let mut current = Size {
            ocpus: 0.0,
            memory: 0.0,
        };
        for instance in instances {
            if instance["shape"] != A1_FLEX || instance["lifecycleState"] == "TERMINATED" {
                continue;
            }
            let ad = instance["availabilityDomain"]
                .as_str()
                .context(CostRisk("A1 inventory is missing an availability domain"))?;
            if ad != live.ad {
                continue;
            }
            let size = Size::from_config(&instance["shapeConfig"])?;
            if instance["id"] == self.options.instance {
                ensure!(
                    !matched && size == live.size && instance["lifecycleState"] == "RUNNING",
                    CostRisk("selected instance differs between GetInstance and quota inventory")
                );
                matched = true;
            }
            current.ocpus += size.ocpus;
            current.memory += size.memory;
        }
        ensure!(
            matched,
            CostRisk("the selected instance is missing from the compartment inventory")
        );
        Ok(current)
    }

    fn verify_attestation(&self) -> Result<()> {
        if let Some(attestation) = &self.options.attestation {
            attestation.verify_time(now())?;
        }
        Ok(())
    }

    fn complete(&self, s: &mut State, boot_gb: u64, billing: &str) -> Result<()> {
        let progress = s.resize.as_mut().context("missing resize progress")?;
        progress.pending = None;
        let title = if s.attempts == 0 {
            "OCI instance already matches resize target"
        } else {
            "OCI Instance Resize Completed"
        };
        let summary = format!(
            "Previous: {}. Current: {}. Boot volume: {} GB unchanged. Lifecycle: RUNNING. Attempts: {}. Elapsed: {}s. {billing} Last verified billing observation: {}. Post-resize charges may appear later.",
            progress.original.describe(),
            self.options.target.describe(),
            boot_gb,
            s.attempts,
            now().saturating_sub(s.started),
            if s.last_billing == 0 {
                "unavailable".into()
            } else {
                timestamp(s.last_billing)
            }
        );
        log(&summary);
        s.notice("completed", title, summary);
        hunt::finish(self.path, s, "completed")
    }

    fn reconcile(&self, s: &mut State, live: &Live) -> Result<()> {
        let progress = s.resize.as_ref().context("missing resize progress")?;
        ensure!(
            live.ad == progress.ad
                && live.baseline == progress.baseline
                && (live.size == progress.original || live.size == self.options.target)
                && matches!(
                    live.lifecycle.as_str(),
                    "RUNNING" | "STARTING" | "UPDATING" | "STOPPING" | "MOVING"
                ),
            "unexpected instance state while reconciling UpdateInstance"
        );
        if live.lifecycle == "RUNNING" && live.size == self.options.target {
            self.verify_boot(progress, live)?;
            let billing = s
                .allowance
                .clone()
                .unwrap_or_else(|| "Billing verification unavailable".into());
            return self.complete(s, progress.boot_gb, &billing);
        }
        Ok(())
    }

    fn confirm_rejection(&self, s: &mut State) -> Result<()> {
        let progress = s.resize.as_ref().context("missing resize progress")?;
        let pending = progress
            .pending
            .as_ref()
            .context("no pending UpdateInstance to resolve")?;
        let live = self.options.observe(self.client)?;
        ensure!(
            live.lifecycle == "RUNNING"
                && live.size == progress.original
                && live.etag.as_deref() == Some(&pending.etag),
            "instance must still match the preserved pre-update shape and ETag"
        );
        self.verify_boot(progress, &live)?;
        let boot_gb = progress.boot_gb;
        let mut account = Account::open(self.base, self.client, now())?;
        self.verify(s, &mut account, &live, boot_gb, false)?;
        let progress = s.resize.as_mut().context("missing resize progress")?;
        progress.reviewed_rejection = progress.pending.take();
        s.reservation = None;
        s.notice("info", "Operator confirmed OCI rejected resize", format!(
            "The instance remains RUNNING at {}. Review the operation before starting a new worker.",
            live.size.describe()
        ));
        hunt::finish(self.path, s, "rejected_reviewed")
    }

    fn deadline(&self, s: &State) -> u64 {
        s.resumed_at
            .unwrap_or(s.started)
            .saturating_add(self.options.runtime)
    }

    fn run(&self, s: &mut State) -> Result<()> {
        let deadline = self.deadline(s);
        loop {
            let t = now();
            ensure!(t >= s.started, "system clock moved behind resize start");
            if STOP.load(Ordering::Relaxed) {
                return Ok(());
            }
            if t.saturating_sub(s.last_report) >= 86400 {
                s.last_report = t;
                s.notice(
                    "info",
                    "OCI resize daily report",
                    format!(
                        "Attempts: {}. Capacity errors: {}. Rate limits: {}. Last guard: {}",
                        s.attempts,
                        s.capacity,
                        s.throttles,
                        s.allowance.as_deref().unwrap_or("unverified")
                    ),
                );
                state::write(self.path, s)?;
            }
            if t >= deadline && !s.unresolved() {
                return hunt::finish(self.path, s, "runtime_limit");
            }
            if t < s.next {
                ensure!(
                    t < deadline,
                    "runtime ended during OCI retry hold; UpdateInstance remains unresolved"
                );
                std::thread::sleep(Duration::from_secs((s.next - t).min(1)));
                continue;
            }
            let live = match self.options.observe(self.client) {
                Ok(live) => live,
                Err(error) if t < deadline && billing::retryable(&error).is_some() => {
                    hunt::read_failed(s, self.path, error, self.options.interval)?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if s.resize.is_none() {
                match self.snapshot(&live) {
                    Ok(progress) => {
                        s.resize = Some(progress);
                        state::write(self.path, s)?;
                    }
                    Err(error) if billing::retryable(&error).is_some() => {
                        hunt::read_failed(s, self.path, error, self.options.interval)?;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            if let Some(pending) = s
                .resize
                .as_ref()
                .and_then(|progress| progress.pending.as_ref())
            {
                let deadline = deadline.min(pending.started.saturating_add(900));
                if let Err(error) = self.reconcile(s, &live) {
                    if t < deadline && billing::retryable(&error).is_some() {
                        hunt::read_failed(s, self.path, error, self.options.interval)?;
                        continue;
                    }
                    return Err(error);
                }
                if s.ended.as_deref() == Some("completed") {
                    return Ok(());
                }
                ensure!(
                    t < deadline,
                    "no verified outcome for UpdateInstance; review OCI before proceeding"
                );
                s.next = t
                    .saturating_add(self.options.interval.min(30))
                    .min(deadline);
                state::write(self.path, s)?;
                continue;
            }
            let progress = s.resize.as_ref().context("missing resize progress")?;
            ensure!(
                live.lifecycle == "RUNNING"
                    && (live.size == progress.original || live.size == self.options.target),
                CostRisk("current instance lifecycle or sizing differs from the resize journal")
            );
            let boot = self.verify_boot(progress, &live);
            let boot_gb = progress.boot_gb;
            if let Err(error) = boot {
                if billing::retryable(&error).is_some() {
                    hunt::read_failed(s, self.path, error, self.options.interval)?;
                    continue;
                }
                return Err(error);
            }
            let mut account = match Account::open(self.base, self.client, t) {
                Ok(account) => account,
                Err(error) if error.is::<state::Busy>() => {
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let (usage, delta, summary) = match self.verify(s, &mut account, &live, boot_gb, false)
            {
                Ok(verified) => verified,
                Err(error) if billing::retryable(&error).is_some() => {
                    hunt::read_failed(s, self.path, error, self.options.interval)?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if live.size == self.options.target {
                return self.complete(s, boot_gb, &summary);
            }
            if s.attempts >= self.options.attempts {
                return hunt::finish(self.path, s, "attempt_limit");
            }
            state::release_reservations(self.base, self.client, usage)?;
            let etag = live
                .etag
                .filter(|etag| !etag.trim().is_empty())
                .context(CostRisk(
                    "missing instance ETag; conditional UpdateInstance is required",
                ))?;
            let token = catcher::random_token();
            let submitted = now();
            if submitted >= deadline || STOP.load(Ordering::Relaxed) {
                continue;
            }
            self.verify_attestation()?;
            let mut shape = json!({"ocpus": self.options.target.ocpus, "memoryInGBs": self.options.target.memory});
            if let Some(baseline) = live.baseline {
                shape["baselineOcpuUtilization"] = json!(baseline);
            }
            let progress = s.resize.as_mut().context("missing resize progress")?;
            progress.pending = Some(PendingUpdate {
                token: token.clone(),
                etag: etag.clone(),
                started: submitted,
                request_id: None,
            });
            s.reservation = Some(usage.plus(delta));
            s.attempts += 1;
            s.allowance = Some(summary);
            s.next = submitted;
            state::write(self.path, s)?;
            self.verify_attestation()?;
            if STOP.load(Ordering::Relaxed) || now() >= deadline {
                if let Some(progress) = &mut s.resize {
                    progress.pending = None;
                }
                s.reservation = None;
                s.attempts -= 1;
                state::write(self.path, s)?;
                continue;
            }
            let result: oci_arm_catcher_core::Result<(Value, _)> = self.client.put(
                "iaas",
                &self.options.path(),
                &json!({"shapeConfig": shape}),
                &[("if-match", &etag), ("opc-retry-token", &token)],
            );
            match result {
                Ok((_, id)) => {
                    if let Some(pending) = s
                        .resize
                        .as_mut()
                        .and_then(|progress| progress.pending.as_mut())
                    {
                        pending.request_id = id.as_deref().map(identifier);
                    }
                    s.consecutive_429 = 0;
                    state::write(self.path, s)?;
                }
                Err(error) => {
                    if hunt::definite_rejection(&error) {
                        if let Some(progress) = &mut s.resize {
                            progress.pending = None;
                        }
                        s.reservation = None;
                    } else if let Error::Api(api) = &error
                        && let Some(pending) = s
                            .resize
                            .as_mut()
                            .and_then(|progress| progress.pending.as_mut())
                    {
                        pending.request_id = api.request_id.as_deref().map(identifier);
                    }
                    let reason = catcher::classify(&error);
                    if reason == Some(RetryReason::OutOfCapacity) {
                        s.capacity += 1;
                    }
                    let error = anyhow::Error::new(error).context(UPDATE);
                    if s.unresolved() {
                        log(&safe_error(&error));
                        let delay = match error.downcast_ref::<Error>() {
                            Some(Error::Api(api)) => api.retry_after.unwrap_or_default().as_secs(),
                            _ => 0,
                        };
                        s.next = now().saturating_add(delay);
                        state::write(self.path, s)?;
                        if delay > 900 {
                            return Err(error);
                        }
                    } else {
                        hunt::failed(s, self.path, error, reason, self.options.interval)?;
                    }
                }
            }
        }
    }
}
