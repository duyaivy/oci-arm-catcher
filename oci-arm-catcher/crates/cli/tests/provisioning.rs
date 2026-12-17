#![cfg(unix)]

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use time::{
    Duration as CalendarDuration, OffsetDateTime, Time, format_description::well_known::Rfc3339,
};

const TENANCY: &str = "ocid1.tenancy.oc1..mock";

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    _server: Server,
    dir: TempDir,
    endpoint: String,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        Self::in_home_region(mode, "us-ashburn-1")
    }

    fn in_home_region(mode: &str, home_region: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let trace = dir.path().join("requests.jsonl");
        let mut server = Server(
            Command::new("python3")
                .arg(root.join("assets/demo/mock-oci.py"))
                .arg("0")
                .env("MOCK_MODE", mode)
                .env("MOCK_HOME_REGION", home_region)
                .env("MOCK_FAILS", "1")
                .env("MOCK_TRACE", trace)
                .env("MOCK_SUBSCRIPTIONS", dir.path().join("subscriptions.json"))
                .env("MOCK_BILLING", dir.path().join("billing.json"))
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut port = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let endpoint = format!("http://127.0.0.1:{}", port.trim());
        let key = dir.path().join("key.pem");
        fs::copy(root.join("assets/demo/test-key-pkcs8.pem"), &key).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let config = dir.path().join("oci");
        fs::write(&config, format!(
            "[DEFAULT]\nuser=ocid1.user.oc1..mock\nfingerprint=00:11:22:33\ntenancy=ocid1.tenancy.oc1..mock\nregion=us-ashburn-1\nkey_file={}\n",
            key.display()
        )).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(dir.path().join("id.pub"), "ssh-ed25519 AAAA mock\n").unwrap();
        fs::write(dir.path().join("catcher.env"), format!(
            "REGION=us-ashburn-1\nSTATE_DIR={}\nSSH_KEY_FILE={}\nCOMPARTMENT_ID=ocid1.tenancy.oc1..mock\nAVAILABILITY_DOMAIN=Abcd:US-ASHBURN-AD-1\nIMAGE_ID=ocid1.image.oc1.us-ashburn-1.aaaademoubuntu2404arm\nSUBNET_ID=ocid1.subnet.oc1.us-ashburn-1.aaaademoprivatesubnet\nRETRY_INTERVAL=1\nMAX_RUNTIME_SECONDS=45\nBILLING_CURRENCY=USD\n",
            dir.path().join("state").display(), dir.path().join("id.pub").display()
        )).unwrap();
        Self {
            _server: server,
            dir,
            endpoint,
        }
    }

    fn command(&self, name: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_oci-arm-catcher"));
        cmd.current_dir(self.dir.path())
            .env_clear()
            .env("OCI_ARM_CATCHER_ENDPOINT", &self.endpoint)
            .arg("--oci-config")
            .arg(self.dir.path().join("oci"))
            .arg("--env-file")
            .arg(self.dir.path().join("catcher.env"))
            .arg(name);
        cmd
    }

    fn run(&self, name: &str) -> Output {
        self.command(name).output().unwrap()
    }

    fn snapshot(&self) -> Option<Value> {
        let value = fs::read(self.dir.path().join("state/hunt.json")).ok()?;
        Some(serde_json::from_slice(&value).unwrap())
    }

    fn wait_state(&self, matches: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + Duration::from_secs(40);
        while Instant::now() < end {
            if let Some(value) = self.snapshot().filter(&matches) {
                return value;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "journal did not reach expected state: {:?}",
            self.snapshot()
        );
    }

    fn posts(&self) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|row| row["path"] == "/20160918/instances" && row["method"] == "POST")
            .collect()
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(self.dir.path().join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    fn mock(&self, filename: &str, payload: &Value) {
        fs::write(self.dir.path().join(filename), payload.to_string()).unwrap();
    }

    fn append(&self, settings: &str) {
        use std::io::Write as _;
        fs::OpenOptions::new()
            .append(true)
            .open(self.dir.path().join("catcher.env"))
            .unwrap()
            .write_all(settings.as_bytes())
            .unwrap();
    }

    fn stop_child(child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[test]
fn capacity_retries_then_waits_for_running_and_delivery_failure_cannot_relaunch() {
    let f = Fixture::new("capacity");
    f.append("NOTIFICATION_ENABLED=true\n");
    let output = f.run("run");
    assert!(output.status.success(), "{output:?}");
    let s = f.snapshot().unwrap();
    assert_eq!(s["ended"], "completed");
    assert_eq!(s["attempts"], 2);
    assert_eq!(s["capacity"], 1);
    assert_eq!(s["ready"], 1);
    assert_ne!(f.posts()[0]["token"], f.posts()[1]["token"]);
    assert!(!f.run("notify").status.success());
    assert!(f.run("run").status.success());
    assert_eq!(f.posts().len(), 2);
    assert!(
        s["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["status"] == "completed")
    );
}

#[test]
fn dry_run_and_existing_instance_submit_nothing() {
    let f = Fixture::new("existing");
    assert!(f.run("dry-run").status.success());
    assert!(f.snapshot().is_none());
    assert!(f.run("run").status.success());
    assert_eq!(f.snapshot().unwrap()["ready"], 1);
    assert!(f.posts().is_empty());
}

#[test]
fn dry_run_checks_public_and_private_subnets_without_submitting() {
    for (mode, public_ip, passes) in [
        ("public", true, true),
        ("public", false, true),
        ("success", false, true),
        ("success", true, false),
        ("unknown_subnet", false, false),
        ("unknown_subnet", true, false),
    ] {
        let f = Fixture::new(mode);
        f.append(&format!("ASSIGN_PUBLIC_IP={public_ip}\n"));
        let output = f.run("dry-run");
        assert_eq!(
            output.status.success(),
            passes,
            "{mode} {public_ip}: {output:?}"
        );
        assert!(f.snapshot().is_none());
        assert!(f.posts().is_empty());
    }
}

#[test]
fn public_subnet_launch_sends_the_requested_ip_flag_and_verifies_the_vnic() {
    for (mode, public_ip, passes) in [
        ("public", true, true),
        ("public", false, true),
        ("public_missing_ip", true, false),
    ] {
        let f = Fixture::new(mode);
        f.append(&format!("ASSIGN_PUBLIC_IP={public_ip}\n"));
        let output = f.run("run");
        assert_eq!(output.status.success(), passes, "{mode}: {output:?}");
        let posts = f.posts();
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0]["details"]["createVnicDetails"]["assignPublicIp"],
            public_ip
        );
        let snapshot = f.snapshot().unwrap();
        if passes {
            let expected = if public_ip { "203.0.113.42" } else { "none" };
            assert_eq!(snapshot["ended"], "completed");
            assert!(
                snapshot["notices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|notice| {
                        notice["summary"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("Public IP: {expected}."))
                    })
            );
        } else {
            assert_eq!(snapshot["ended"], "cost_risk");
            assert_eq!(snapshot["ready"], 0);
        }
    }
}

#[test]
fn auth_and_cost_guard_fail_closed() {
    for code in ["401", "403", "quota", "unknown", "paid"] {
        let f = Fixture::new(code);
        let output = f.run("run");
        assert!(!output.status.success(), "{code}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("SECRET_IN_BODY"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("SECRET_IN_BODY"));
        let expected = if matches!(code, "401" | "403") {
            "fatal"
        } else {
            "cost_risk"
        };
        assert_eq!(f.snapshot().unwrap()["ended"], expected, "{code}");
        assert_eq!(f.posts().len(), usize::from(expected == "fatal"));
    }
}

#[test]
fn throttle_honors_retry_after_without_extra_launches() {
    let f = Fixture::new("throttle");
    let mut child = f.command("run").stdout(Stdio::null()).spawn().unwrap();
    let s = f.wait_state(|s| s["throttles"] == 1);
    Fixture::stop_child(&mut child);
    assert!(s["next"].as_u64().unwrap() >= s["started"].as_u64().unwrap() + 1800);
    assert_eq!(f.posts().len(), 1);
}

#[test]
fn uncertain_restart_adopts_the_original_instance() {
    let f = Fixture::new("ambiguous");
    let mut child = f.command("run").stdout(Stdio::null()).spawn().unwrap();
    f.wait_state(|s| s["attempts"] == 1 && s["pending"].is_object());
    let end = Instant::now() + Duration::from_secs(3);
    while f.posts().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(f.posts().len(), 1);
    Fixture::stop_child(&mut child);
    // Advance the persisted hold for this fixture only. OCI still has the instance.
    let mut s = f.snapshot().unwrap();
    s["next"] = s["started"].clone();
    fs::write(
        f.dir.path().join("state/hunt.json"),
        serde_json::to_vec(&s).unwrap(),
    )
    .unwrap();
    let output = f.run("run");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(f.snapshot().unwrap()["ready"], 1);
    assert_eq!(f.posts().len(), 1);
}

#[test]
fn ambiguous_launch_is_reconciled_without_replaying_the_token() {
    let f = Fixture::new("server_error");
    let output = f.run("run");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(f.posts().len(), 1);
    let s = f.snapshot().unwrap();
    assert!(s["pending"].is_object());
    assert!(
        f.requests()
            .iter()
            .any(|r| r["path"] == "/20160918/instances?compartmentId=ocid1.tenancy.oc1..mock")
    );
    let review = f
        .command("resolve-rejected")
        .args(["--operation-id", "legacy"])
        .output()
        .unwrap();
    assert!(review.status.success(), "{review:?}");
    assert_eq!(
        f.snapshot().unwrap()["reviewed_rejection"]["token"],
        s["pending"]["token"]
    );
    assert_eq!(f.posts().len(), 1);
}

#[test]
fn time_attempt_limits_and_posted_cost_are_terminal() {
    for (mode, settings, reason) in [
        ("throttle", "MAX_RUNTIME_SECONDS=2\n", "runtime_limit"),
        ("capacity", "MAX_ATTEMPTS=1\n", "attempt_limit"),
        ("success", "BILLING_MONITOR_ENABLED=true\n", "cost_risk"),
    ] {
        let f = Fixture::new(mode);
        f.append(settings);
        let output = f.run("run");
        assert_eq!(output.status.success(), reason != "cost_risk", "{output:?}");
        assert_eq!(f.snapshot().unwrap()["ended"], reason);
        assert_eq!(f.posts().len(), usize::from(reason != "cost_risk"));
    }
}

#[test]
fn payg_dry_run_and_launch_verify_billing_and_support_two_ocpus() {
    let f = Fixture::new("payg");
    f.append("BILLING_MONITOR_ENABLED=true\nOCPUS=2\nMEMORY_GB=12\n");
    let dry = f.run("dry-run");
    assert!(dry.status.success(), "{dry:?}");
    assert!(String::from_utf8_lossy(&dry.stdout).contains("PAYG/UPGRADED"));
    assert!(f.snapshot().is_none());
    assert!(f.posts().is_empty());

    let run = f.run("run");
    assert!(run.status.success(), "{run:?}");
    let posts = f.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["details"]["shape"], "VM.Standard.A1.Flex");
    assert_eq!(posts[0]["details"]["shapeConfig"]["ocpus"], 2.0);
    assert_eq!(posts[0]["details"]["shapeConfig"]["memoryInGBs"], 12.0);
    assert_eq!(
        posts[0]["details"]["sourceDetails"]["bootVolumeSizeInGBs"],
        50
    );
    let s = f.snapshot().unwrap();
    assert_eq!(s["subscription"], "PAYG/UPGRADED");
    assert_eq!(s["billing_sample"]["currency"], "USD");
    assert!(s["billing_sample"]["charge"].is_null());
    assert!(s["notices"].as_array().unwrap().iter().any(|n| {
        n["status"] == "completed"
            && n["summary"]
                .as_str()
                .unwrap()
                .contains("No unapproved USD cost")
    }));
    let usage = f
        .requests()
        .into_iter()
        .find(|r| r["path"] == "/20200107/usage")
        .unwrap();
    assert_eq!(usage["details"]["queryType"], "COST");
    assert_eq!(
        usage["details"]["groupBy"],
        serde_json::json!(["skuPartNumber", "currency"])
    );
}

#[test]
fn free_tier_still_launches_with_billing_disabled_or_unavailable() {
    for enabled in [false, true] {
        let f = Fixture::new("success");
        f.mock("billing.json", &serde_json::json!([]));
        if enabled {
            f.append("BILLING_MONITOR_ENABLED=true\n");
        }
        assert!(f.run("run").status.success());
        let state = f.snapshot().unwrap();
        assert_eq!(state["subscription"], "FREE_TIER/PROMO");
        assert!(state["billing_sample"].is_null());
        assert_eq!(
            f.requests().iter().any(|r| r["path"] == "/20200107/usage"),
            enabled
        );
        assert_eq!(f.posts().len(), 1);
        assert_eq!(f.posts()[0]["details"]["shapeConfig"]["ocpus"], 1.0);
        assert_eq!(f.posts()[0]["details"]["shapeConfig"]["memoryInGBs"], 6.0);
    }
}

#[test]
fn invalid_subscription_pairs_fail_closed() {
    for subscriptions in [
        serde_json::json!([{"planType":"PAYG","upgradeState":"SUBMITTED"}]),
        serde_json::json!([{"planType":"PAYG","upgradeState":"ERROR"}]),
        serde_json::json!([{"planType":"PAYG"}]),
        serde_json::json!([{"planType":"PAY_AS_YOU_GO","upgradeState":"UPGRADED"}]),
        serde_json::json!([{"planType":"FREE_TIER","upgradeState":"UPGRADED"}]),
        serde_json::json!([{"planType":"FREE_TIER","upgradeState":"PROMO"},
                           {"planType":"PAYG","upgradeState":"UPGRADED"}]),
        serde_json::json!([]),
    ] {
        let f = Fixture::new("payg");
        f.mock("subscriptions.json", &subscriptions);
        f.append("BILLING_MONITOR_ENABLED=true\n");
        assert!(!f.run("run").status.success(), "{subscriptions}");
        assert_eq!(f.snapshot().unwrap()["ended"], "cost_risk");
        assert!(f.posts().is_empty());
    }
}

#[test]
fn payg_service_limits_cannot_expand_tenancy_ceilings() {
    for mode in [
        "payg_core_quota",
        "payg_memory_quota",
        "payg_storage_quota",
        "payg_target_quota",
    ] {
        let f = Fixture::new(mode);
        f.append("BILLING_MONITOR_ENABLED=true\nCOMPARTMENT_ID=ocid1.compartment.oc1..target\n");
        assert!(!f.run("dry-run").status.success(), "{mode}");
        assert!(!f.run("run").status.success(), "{mode}");
        assert_eq!(f.snapshot().unwrap()["ended"], "cost_risk", "{mode}");
        assert!(f.posts().is_empty(), "{mode}");
    }
}

#[test]
fn payg_unavailable_billing_blocks_dry_run_and_launch() {
    for (mode, settings, data) in [
        (
            "payg",
            "",
            serde_json::json!([{"currency":"USD","computedAmount":0}]),
        ),
        (
            "payg",
            "BILLING_MONITOR_ENABLED=true\n",
            serde_json::json!([]),
        ),
        (
            "payg",
            "BILLING_MONITOR_ENABLED=true\n",
            serde_json::json!([{"computedAmount":0}]),
        ),
        (
            "payg",
            "BILLING_MONITOR_ENABLED=true\n",
            serde_json::json!([{"currency":"EUR","computedAmount":0}]),
        ),
        (
            "payg",
            "BILLING_MONITOR_ENABLED=true\n",
            serde_json::json!([{"currency":"USD","computedAmount":0,"isForecast":true}]),
        ),
        (
            "payg",
            "BILLING_MONITOR_ENABLED=true\n",
            serde_json::json!([{"currency":"USD","computedAmount":-1}]),
        ),
        (
            "payg_billing_forbidden",
            "BILLING_MONITOR_ENABLED=true\n",
            serde_json::json!([]),
        ),
    ] {
        let f = Fixture::new(mode);
        f.mock("billing.json", &data);
        f.append(settings);
        assert!(!f.run("dry-run").status.success(), "{mode}: {data}");
        assert!(f.snapshot().is_none());
        let run = f.run("run");
        assert!(!run.status.success(), "{mode}: {data}");
        assert!(!String::from_utf8_lossy(&run.stdout).contains("SECRET_IN_BODY"));
        let s = f.snapshot().unwrap();
        assert_eq!(s["ended"], "cost_risk");
        assert!(s["billing_sample"].is_null());
        assert!(f.posts().is_empty());
        assert!(
            s["notices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["status"] == "error")
        );
    }
}

#[test]
fn payg_billing_throttle_holds_without_submitting() {
    let f = Fixture::new("payg_billing_throttle");
    f.append("BILLING_MONITOR_ENABLED=true\n");
    let mut child = f.command("run").stdout(Stdio::null()).spawn().unwrap();
    let s = f.wait_state(|s| s["throttles"] == 1);
    Fixture::stop_child(&mut child);
    assert!(s["next"].as_u64().unwrap() >= s["started"].as_u64().unwrap() + 1800);
    assert!(s["billing_sample"].is_null());
    assert!(f.posts().is_empty());
}

#[test]
fn payg_positive_cost_on_later_page_or_after_launch_stops_hunt() {
    for (mode, launched) in [
        ("payg_billing_paginated", false),
        ("payg_billing_after_launch", true),
    ] {
        let f = Fixture::new(mode);
        f.append("BILLING_MONITOR_ENABLED=true\n");
        let output = f.run("run");
        assert!(!output.status.success(), "{mode}: {output:?}");
        let s = f.snapshot().unwrap();
        assert_eq!(s["ended"], "cost_risk");
        assert_eq!(
            s["billing_sample"]["charge"]["amount"].as_f64(),
            Some(0.0000001)
        );
        assert_eq!(
            s["instances"].as_array().unwrap().len(),
            usize::from(launched)
        );
        assert_eq!(f.posts().len(), usize::from(launched));
        let notice = s["notices"].as_array().unwrap().last().unwrap();
        assert_eq!(notice["status"], "error");
        let summary = notice["summary"].as_str().unwrap();
        assert!(summary.contains("Unapproved charge of USD "), "{summary}");
        assert!(summary.contains("Existing OCI resources"), "{summary}");
        assert!(f.requests().iter().all(|r| r["method"] != "DELETE"));
        assert!(!f.run("resume").status.success());
        assert_eq!(f.snapshot().unwrap(), s);
    }
}

#[test]
fn resume_preserves_legacy_journal_token_and_notification_cursor() {
    let f = Fixture::new("paid");
    f.append("BILLING_MONITOR_ENABLED=true\n");
    assert!(!f.run("run").status.success());
    let mut legacy = f.snapshot().unwrap();
    assert_eq!(legacy["ended"], "cost_risk");
    legacy.as_object_mut().unwrap().remove("subscription");
    let original_start = legacy["started"].as_u64().unwrap();
    legacy["started"] = (original_start - 60).into();
    legacy["next"] = legacy["started"].clone();
    legacy["pending"] =
        serde_json::json!({"token":"original-token","ad":0,"started":legacy["started"]});
    legacy["attempts"] = 1.into();
    legacy["last_report"] = 0.into();
    let cursor = serde_json::json!({"run_id":legacy["run_id"],"offset":1});
    f.mock("state/hunt.json", &legacy);
    f.mock("state/notify.json", &cursor);
    f.mock(
        "subscriptions.json",
        &serde_json::json!([{"planType":"PAYG","upgradeState":"UPGRADED"}]),
    );
    f.mock("billing.json", &json!([zero_row("USD")]));

    assert!(!f.run("run").status.success());
    assert!(f.run("dry-run").status.success());
    assert_eq!(f.snapshot().unwrap(), legacy);

    let output = f.run("resume");
    assert!(output.status.success(), "{output:?}");
    let resumed = f.snapshot().unwrap();
    assert!(resumed["ended"].is_null());
    assert!(resumed["resumed_at"].as_u64().unwrap() >= original_start);
    for key in [
        "run_id",
        "started",
        "next",
        "attempts",
        "pending",
        "instances",
        "last_report",
    ] {
        assert_eq!(resumed[key], legacy[key], "{key}");
    }
    assert!(
        resumed["notices"]
            .as_array()
            .unwrap()
            .starts_with(legacy["notices"].as_array().unwrap())
    );
    assert_eq!(
        fs::read_to_string(f.dir.path().join("state/notify.json")).unwrap(),
        cursor.to_string()
    );
    assert!(f.posts().is_empty());

    let output = f.run("run");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(f.snapshot().unwrap()["pending"]["token"], "original-token");
    assert!(f.posts().is_empty());
}

fn attestation(tenancy: &str, home_region: &str, verified: i64, expires: i64) -> String {
    let now = OffsetDateTime::now_utc();
    let date = |days| {
        (now + CalendarDuration::days(days))
            .format(&Rfc3339)
            .unwrap()
    };
    format!(
        "PAYG_VERIFIED_TENANCY={tenancy}\nPAYG_VERIFIED_HOME_REGION={home_region}\nPAYG_VERIFIED_AT={}\nPAYG_VERIFIED_UNTIL={}\n",
        date(verified),
        date(expires)
    )
}

fn configure_manual(f: &Fixture) {
    f.append("SUBSCRIPTION_VERIFICATION=manual-payg\nBILLING_MONITOR_ENABLED=true\nBILLING_CURRENCY=SGD\n");
    f.append(&attestation(TENANCY, "us-ashburn-1", -1, 7));
}

fn cost_row(days_ago: i64, sku: &str, resource_id: &str, amount: f64) -> Value {
    let start =
        OffsetDateTime::now_utc().replace_time(Time::MIDNIGHT) - CalendarDuration::days(days_ago);
    json!({
        "currency": "SGD",
        "computedAmount": amount,
        "skuPartNumber": sku,
        "resourceId": resource_id,
        "timeUsageStarted": start.format(&Rfc3339).unwrap(),
        "timeUsageEnded": (start + CalendarDuration::DAY).format(&Rfc3339).unwrap()
    })
}

fn zero_row(currency: &str) -> Value {
    let mut row = cost_row(2, "B00000", "example-resource", 0.0);
    row["currency"] = currency.into();
    row
}

fn baseline(tenancy: &str, currency: &str, historical: &Value) -> String {
    baseline_rows(tenancy, currency, std::slice::from_ref(historical))
}

fn baseline_rows(tenancy: &str, currency: &str, historical: &[Value]) -> String {
    let rows: Vec<Value> = historical
        .iter()
        .map(|row| {
            json!({
                "date": &row["timeUsageStarted"].as_str().unwrap()[..10],
                "sku": row["skuPartNumber"], "resource_id": row["resourceId"],
                "amount": row["computedAmount"]
            })
        })
        .collect();
    let baseline = json!({"tenancy":tenancy,"currency":currency,"rows":rows});
    format!("BILLING_BASELINE={baseline}\n")
}

#[test]
fn osp_404_requires_an_explicit_manual_mode_before_resuming_in_sgd() {
    let f = Fixture::new("osp_forbidden");
    f.append("BILLING_MONITOR_ENABLED=true\nBILLING_CURRENCY=SGD\n");
    // Confirmation fields alone never switch the default OSP mode.
    f.append(&attestation(TENANCY, "us-ashburn-1", -1, 7));
    let output = f.run("run");
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(log.contains("OSP.ListSubscriptions"), "{log}");
    assert!(
        log.contains("http=404 code=NotAuthorizedOrNotFound"),
        "{log}"
    );
    assert!(!log.contains("SECRET_IN_BODY"));
    assert!(f.posts().is_empty());
    let before = f.snapshot().unwrap();
    assert_eq!(before["ended"], "cost_risk");

    configure_manual(&f);
    let cost = cost_row(2, "B12345", "example-resource", 0.006552701097);
    f.mock("billing.json", &json!([cost]));
    let dry = f.run("dry-run");
    assert!(
        !dry.status.success(),
        "historical charge needs explicit approval"
    );
    let log = String::from_utf8_lossy(&dry.stderr);
    assert!(
        log.contains("SGD 0.006552701097") && log.contains("SKU B12345"),
        "{log}"
    );
    f.append(&baseline(TENANCY, "SGD", &cost));
    assert!(!f.run("dry-run").status.success());
    let review = f.command("billing").arg("--review").output().unwrap();
    assert!(review.status.success(), "{review:?}");
    let dry = f.run("dry-run");
    assert!(dry.status.success(), "{dry:?}");
    assert_eq!(f.snapshot().unwrap(), before);
    assert!(f.run("resume").status.success());
    assert!(f.posts().is_empty());
    let output = f.run("run");
    assert!(output.status.success(), "{output:?}");
    let after = f.snapshot().unwrap();
    assert_eq!(after["run_id"], before["run_id"]);
    assert_eq!(after["subscription"], "PAYG (manual attestation)");
    assert_eq!(after["billing_sample"]["currency"], "SGD");
    assert_eq!(after["billing_sample"]["approved_rows"], 1);
    assert_eq!(f.posts().len(), 1);
    assert_eq!(f.posts()[0]["details"]["shapeConfig"]["ocpus"], 1.0);
    assert_eq!(f.posts()[0]["details"]["shapeConfig"]["memoryInGBs"], 6.0);
    assert_eq!(
        f.posts()[0]["details"]["sourceDetails"]["bootVolumeSizeInGBs"],
        50
    );
    let requests = f.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["path"]
                .as_str()
                .unwrap()
                .starts_with("/20191001/subscriptions"))
            .count(),
        1
    );
    assert!(requests.iter().any(|r| r["path"] == "/20200107/usage"
        && r["details"]["groupBy"] == json!(["skuPartNumber", "currency", "resourceId"])));
}

#[test]
fn manual_payg_rejects_expired_future_and_mismatched_attestations() {
    for (tenancy, region, home_region, from, until, reason) in [
        (
            TENANCY,
            "us-ashburn-1",
            "us-ashburn-1",
            -2,
            -1,
            "verification period",
        ),
        (
            TENANCY,
            "us-ashburn-1",
            "us-ashburn-1",
            1,
            2,
            "verification period",
        ),
        (
            "ocid1.tenancy.oc1..other",
            "us-ashburn-1",
            "us-ashburn-1",
            -1,
            1,
            "does not match",
        ),
        (
            TENANCY,
            "us-phoenix-1",
            "us-ashburn-1",
            -1,
            1,
            "does not match",
        ),
        (
            TENANCY,
            "us-ashburn-1",
            "us-phoenix-1",
            -1,
            1,
            "Identity.ListRegionSubscriptions",
        ),
    ] {
        let f = Fixture::in_home_region("osp_forbidden", home_region);
        f.append("SUBSCRIPTION_VERIFICATION=manual-payg\nBILLING_MONITOR_ENABLED=true\nBILLING_CURRENCY=SGD\n");
        f.append(&attestation(tenancy, region, from, until));
        let output = f.run("run");
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
        assert_eq!(f.snapshot().unwrap()["ended"], "cost_risk");
        assert!(f.requests().iter().all(|r| r["method"] != "POST"));
    }
}

#[test]
fn manual_payg_still_requires_billing_and_checks_the_provisioning_guard() {
    for (mode, settings, reason) in [
        (
            "osp_forbidden",
            "BILLING_MONITOR_ENABLED=false\n",
            "BILLING_MONITOR_ENABLED",
        ),
        ("missing_image", "", "Compute.GetImage"),
        ("unknown_subnet", "", "subnet"),
        ("payg_core_quota", "", "tenancy ceiling"),
    ] {
        let f = Fixture::new(mode);
        configure_manual(&f);
        f.append(settings);
        f.mock("billing.json", &json!([zero_row("SGD")]));
        let output = f.run("run");
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
        assert!(f.posts().is_empty());
    }
}

#[test]
fn billing_requires_an_explicit_currency_and_accepts_other_configured_codes() {
    let f = Fixture::new("payg");
    f.append("BILLING_MONITOR_ENABLED=true\nBILLING_CURRENCY=\n");
    let missing = f.run("dry-run");
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("BILLING_CURRENCY is required"));
    f.append("BILLING_CURRENCY=EUR\n");
    let mismatch = f.run("dry-run");
    assert!(!mismatch.status.success());
    let log = String::from_utf8_lossy(&mismatch.stderr);
    assert!(
        log.contains("unexpected currency USD (expected EUR)"),
        "{log}"
    );
    f.mock("billing.json", &json!([zero_row("EUR")]));
    let dry = f.run("dry-run");
    assert!(dry.status.success(), "{dry:?}");
    assert!(f.posts().is_empty());
}

#[test]
fn baseline_cannot_mask_increases_new_buckets_duplicates_or_be_changed_after_a_stop() {
    let historical = cost_row(2, "B12345", "example-resource", 0.006552701097);
    for posted in [
        json!([cost_row(2, "B12345", "example-resource", 0.006552701098)]),
        json!([cost_row(1, "B12345", "example-resource", 0.0000001)]),
        json!([cost_row(2, "B99999", "example-resource", 0.0000001)]),
        json!([cost_row(2, "B12345", "other-resource", 0.0000001)]),
        json!([historical, historical]),
        json!([
            cost_row(2, "B12345", "example-resource", 0.0000001),
            cost_row(2, "B99999", "example-resource", -0.006552701097)
        ]),
    ] {
        let f = Fixture::new("osp_forbidden");
        configure_manual(&f);
        f.append(&baseline(TENANCY, "SGD", &historical));
        f.mock("billing.json", &posted);
        let output = f.run("run");
        assert!(!output.status.success(), "{output:?}");
        let s = f.snapshot().unwrap();
        assert_eq!(s["ended"], "cost_risk");
        assert_eq!(s["billing_sample"]["currency"], "SGD");
        assert!(s["billing_sample"]["charge"].is_object());
        assert!(s["billing_policy"].is_string());
        assert!(f.posts().is_empty());

        f.append(&baseline(TENANCY, "SGD", &posted[0]));
        f.mock("billing.json", &json!([zero_row("SGD")]));
        if posted[0] == historical {
            // A duplicated approved row can never add approved balance.
            f.append("BILLING_BASELINE=\n");
        }
        let resume = f.run("resume");
        assert!(!resume.status.success(), "{resume:?}");
        assert!(
            String::from_utf8_lossy(&resume.stderr).contains("unapproved cost remains blocked")
        );
        assert_eq!(f.snapshot().unwrap(), s);
    }
}

#[test]
fn baseline_must_match_the_tenancy_currency_and_a_completed_day() {
    for (tenancy, currency, ago, reason) in [
        (
            "ocid1.tenancy.oc1..other",
            "SGD",
            2,
            "tenancy does not match",
        ),
        (TENANCY, "USD", 2, "configured currency"),
        (TENANCY, "SGD", 0, "completed UTC days"),
    ] {
        let f = Fixture::new("osp_forbidden");
        configure_manual(&f);
        let cost = cost_row(ago, "B12345", "example-resource", 0.006552701097);
        f.append(&baseline(tenancy, currency, &cost));
        f.mock("billing.json", &json!([cost]));
        let dry = f.run("dry-run");
        assert!(!dry.status.success(), "{dry:?}");
        assert!(
            String::from_utf8_lossy(&dry.stderr).contains(reason),
            "{dry:?}"
        );
        assert!(f.posts().is_empty());
    }
}

const RESIZE_ID: &str = "ocid1.instance.oc1.us-ashburn-1.aaaaarmfree";

fn resize_fixture(mode: &str) -> Fixture {
    let f = Fixture::new(mode);
    f.append(&format!("RESIZE_INSTANCE_ID={RESIZE_ID}\nRESIZE_TARGET_OCPUS=2\nRESIZE_TARGET_MEMORY_GB=12\nRESIZE_RETRY_INTERVAL=1\nRESIZE_MAX_RUNTIME_SECONDS=8\nBILLING_MONITOR_ENABLED=true\nSUBSCRIPTION_VERIFICATION=manual-payg\n"));
    f.append(&attestation(TENANCY, "us-ashburn-1", -1, 7));
    if matches!(mode, "resize_child" | "resize_foreign") {
        f.append("COMPARTMENT_ID=ocid1.compartment.oc1..mock\n");
    }
    f
}

fn resize_state(f: &Fixture) -> Value {
    serde_json::from_slice(
        &fs::read(f.dir.path().join("state/operations/resize/operation.json")).unwrap(),
    )
    .unwrap()
}

fn resize_profile(f: &Fixture, name: &str, settings: &str) {
    let dir = f.dir.path().join("resize.d");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{name}.env")), settings).unwrap();
}

fn updates(f: &Fixture) -> Vec<Value> {
    let requests = f.requests();
    for row in &requests {
        assert!(
            row["method"] == "GET"
                || row["method"] == "POST"
                    && row["path"].as_str().unwrap().split('?').next() == Some("/20200107/usage")
                || row["method"] == "PUT"
                    && row["path"] == format!("/20160918/instances/{RESIZE_ID}"),
            "unexpected resource mutation {row}"
        );
    }
    requests
        .into_iter()
        .filter(|row| row["method"] == "PUT")
        .collect()
}

#[test]
fn resize_uses_verified_delta_and_conditional_shape_only_request() {
    for mode in [
        "resize_success",
        "resize_child",
        "resize_regional_storage",
        "resize_capacity",
        "resize_lost",
    ] {
        let f = resize_fixture(mode);
        let discovery = f.run("list-instances");
        assert!(
            discovery.status.success()
                && String::from_utf8_lossy(&discovery.stdout).contains(RESIZE_ID)
        );
        let dry = f.command("resize").arg("--dry-run").output().unwrap();
        assert!(dry.status.success(), "{mode}: {dry:?}");
        assert!(String::from_utf8_lossy(&dry.stdout).contains("Additional: 1 OCPU / 6 GB RAM"));
        assert!(updates(&f).is_empty());
        let run = f.run("resize");
        assert!(run.status.success(), "{mode}: {run:?}");
        let s = resize_state(&f);
        assert_eq!(s["ended"], "completed");
        assert_eq!(s["resize"]["boot_gb"], 100);
        assert!(s["resize"]["pending"].is_null());
        assert!(s["billing_policy"].is_string());
        assert_eq!(s["resize_billing_required"], true);
        let completed = s["notices"].as_array().unwrap().last().unwrap()["summary"]
            .as_str()
            .unwrap();
        let observed = OffsetDateTime::from_unix_timestamp(s["last_billing"].as_i64().unwrap())
            .unwrap()
            .format(&Rfc3339)
            .unwrap();
        assert!(completed.contains(&format!("Last verified billing observation: {observed}")));
        assert!(completed.contains("Post-resize charges may appear later"));
        let updates = updates(&f);
        assert_eq!(updates.len(), if mode == "resize_capacity" { 2 } else { 1 });
        assert_eq!(updates[0]["etag"], "\"v1\"");
        assert_eq!(
            updates[0]["details"],
            json!({"shapeConfig": {"ocpus": 2.0, "memoryInGBs": 12.0}})
        );
        if mode == "resize_capacity" {
            assert_ne!(updates[0]["token"], updates[1]["token"]);
            assert_eq!(s["capacity"], 1);
        }
    }

    let f = resize_fixture("resize_success");
    f.append("RESIZE_TARGET_OCPUS=1\nRESIZE_TARGET_MEMORY_GB=6\n");
    assert!(f.run("resize").status.success());
    assert_eq!(resize_state(&f)["ended"], "completed");
    assert!(updates(&f).is_empty());
}

#[test]
fn regional_and_full_request_quotas_fail_closed() {
    for mode in ["regional_zero", "missing_regional", "multi_quota"] {
        let f = Fixture::new(mode);
        if mode == "multi_quota" {
            f.append("INSTANCE_COUNT=2\n");
        }
        let dry = f.run("dry-run");
        assert!(!dry.status.success(), "{mode}: {dry:?}");
        assert!(f.posts().is_empty());
    }
    for mode in [
        "resize_regional_zero",
        "resize_missing_usage",
        "resize_inconsistent_usage",
        "resize_no_etag",
        "resize_foreign",
    ] {
        let f = resize_fixture(mode);
        let run = f.run("resize");
        assert!(!run.status.success(), "{mode}: {run:?}");
        assert!(updates(&f).is_empty());
    }
}

#[test]
fn resize_rate_limit_is_persisted_and_a_conflict_never_retries() {
    let f = resize_fixture("resize_throttle");
    let output = f.run("resize");
    assert!(output.status.success(), "{output:?}");
    let s = resize_state(&f);
    assert_eq!(s["throttles"], 1);
    assert!(s["next"].as_u64().unwrap() >= s["started"].as_u64().unwrap() + 1800);
    assert!(s["resize"]["pending"].is_null());
    assert_eq!(updates(&f).len(), 1);

    let f = resize_fixture("resize_conflict");
    assert!(!f.run("resize").status.success());
    assert_eq!(updates(&f).len(), 1);
}

#[test]
fn resize_ambiguous_http_error_preserves_intent_and_blocks_other_operations() {
    let f = resize_fixture("resize_ambiguous");
    f.append("RESIZE_MAX_RUNTIME_SECONDS=2\n");
    let output = f.run("resize");
    assert!(!output.status.success(), "{output:?}");
    assert!(!format!("{output:?}").contains("SECRET_IN_BODY"));
    let s = resize_state(&f);
    assert_eq!(s["ended"], "intervention");
    assert!(s["resize"]["pending"]["token"].is_string());
    assert!(
        !f.command("resume")
            .args(["--operation-id", "resize"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !f.command("run")
            .args(["--operation-id", "other"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !f.command("resize")
            .args(["--operation-id", "second"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(updates(&f).len(), 1);
    let reviewed = f
        .command("resolve-rejected")
        .args(["--operation-id", "resize"])
        .output()
        .unwrap();
    assert!(reviewed.status.success(), "{reviewed:?}");
    assert_eq!(resize_state(&f)["ended"], "rejected_reviewed");
    assert_eq!(updates(&f).len(), 1);
}

#[test]
fn resize_restart_recovers_after_crash_without_replaying_and_serializes_workers() {
    let f = resize_fixture("resize_inflight");
    resize_profile(
        &f,
        "second",
        &format!(
            "RESIZE_INSTANCE_ID={RESIZE_ID}\nRESIZE_TARGET_OCPUS=2\nRESIZE_TARGET_MEMORY_GB=12\n"
        ),
    );
    let mut child = f.command("resize").stdout(Stdio::null()).spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    while updates(&f).is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(updates(&f).len(), 1);
    assert!(
        !f.command("resize")
            .args(["--resize-profile", "second"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !f.command("run")
            .args(["--operation-id", "hunt"])
            .output()
            .unwrap()
            .status
            .success()
    );
    Fixture::stop_child(&mut child);
    assert!(resize_state(&f)["resize"]["pending"].is_object());
    // Policy drift must preserve read-only reconciliation of a submitted update.
    f.append("BILLING_CURRENCY=SGD\n");
    let output = f.run("resize");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(updates(&f).len(), 1);
    assert_eq!(resize_state(&f)["ended"], "completed");
}

#[test]
fn resize_profiles_share_quota_and_account_settings_with_distinct_journals() {
    let f = resize_fixture("resize_regional_zero");
    for (name, size) in [
        ("steady", "1\nRESIZE_TARGET_MEMORY_GB=6"),
        ("larger", "2\nRESIZE_TARGET_MEMORY_GB=12"),
    ] {
        resize_profile(
            &f,
            name,
            &format!("RESIZE_INSTANCE_ID={RESIZE_ID}\nRESIZE_TARGET_OCPUS={size}\n"),
        );
        let prepared = f
            .command("resize")
            .args(["--resize-profile", name, "--prepare"])
            .output()
            .unwrap();
        assert!(prepared.status.success(), "{prepared:?}");
        assert!(
            f.dir
                .path()
                .join(format!("state/operations/{name}/operation.json"))
                .is_file()
        );
    }
    let steady = f
        .command("resize")
        .args(["--resize-profile", "steady", "--dry-run"])
        .output()
        .unwrap();
    assert!(steady.status.success(), "{steady:?}");
    assert!(String::from_utf8_lossy(&steady.stdout).contains("No unapproved USD cost"));
    let larger = f
        .command("resize")
        .args(["--resize-profile", "larger", "--dry-run"])
        .output()
        .unwrap();
    assert!(!larger.status.success());
    assert!(
        String::from_utf8_lossy(&larger.stderr).contains("regional"),
        "{larger:?}"
    );
    resize_profile(
        &f,
        "unsafe",
        "STATE_DIR=/tmp/other\nBILLING_MONITOR_ENABLED=false\n",
    );
    for name in ["unsafe", "../catcher"] {
        assert!(
            !f.command("resize")
                .args(["--resize-profile", name, "--dry-run"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    resize_profile(&f, "missing-target", "RESIZE_TARGET_OCPUS=2\n");
    let missing = f
        .command("resize")
        .args(["--resize-profile", "missing-target", "--dry-run"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&missing.stderr).contains("RESIZE_INSTANCE_ID is required"));
    assert!(updates(&f).is_empty());
}

#[test]
fn resize_policy_changes_require_review_before_a_restart_can_submit() {
    for change in ["currency", "baseline", "monitor", "required"] {
        let f = resize_fixture("resize_throttle");
        let old = cost_row(6, "B77777", "historical-resource", 0.001);
        f.append("BILLING_CURRENCY=SGD\nRESIZE_MAX_RUNTIME_SECONDS=45\n");
        f.mock("billing.json", &json!([zero_row("SGD")]));
        let mut worker = f.command("resize").stdout(Stdio::null()).spawn().unwrap();
        let journal = f.dir.path().join("state/operations/resize/operation.json");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if journal.is_file() && resize_state(&f)["throttles"] == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Fixture::stop_child(&mut worker);
        let mut before = resize_state(&f);
        assert_eq!(before["throttles"], 1);
        assert!(before["billing_policy"].is_string());
        // Simulate restarting after the rate-limit hold has expired.
        before["next"] = before["started"].clone();
        f.mock("state/operations/resize/operation.json", &before);
        match change {
            "currency" => {
                f.append("BILLING_CURRENCY=EUR\n");
                f.mock("billing.json", &json!([zero_row("EUR")]));
            }
            "baseline" => {
                f.append(&baseline(TENANCY, "SGD", &old));
                f.mock("billing.json", &json!([old, zero_row("SGD")]));
            }
            "monitor" => f.append("BILLING_MONITOR_ENABLED=false\n"),
            "required" => f.append("SUBSCRIPTION_VERIFICATION=osp\n"),
            _ => unreachable!(),
        }
        let blocked = f.run("resize");
        assert!(!blocked.status.success(), "{change}: {blocked:?}");
        assert!(
            String::from_utf8_lossy(&blocked.stderr).contains("resize billing policy changed"),
            "{change}: {blocked:?}"
        );
        assert_eq!(resize_state(&f)["ended"], "cost_risk");
        let resume = f
            .command("resume")
            .args(["--operation-id", "resize"])
            .output()
            .unwrap();
        assert!(!resume.status.success(), "{change}: {resume:?}");
        let review = f
            .command("resume")
            .args(["--operation-id", "resize", "--review-billing-policy"])
            .output()
            .unwrap();
        assert_eq!(
            review.status.success(),
            change != "monitor",
            "{change}: {review:?}"
        );
        let after = resize_state(&f);
        assert_eq!(after["run_id"], before["run_id"]);
        if matches!(change, "currency" | "baseline") {
            assert_ne!(after["billing_policy"], before["billing_policy"]);
        } else {
            assert_eq!(after["billing_policy"], before["billing_policy"]);
        }
        assert_eq!(after["resize_billing_required"], change != "required");
        assert_eq!(updates(&f).len(), 1);
    }
}

#[test]
fn resize_restart_before_request_never_guesses_or_submits() {
    let f = resize_fixture("resize_success");
    f.append("RESIZE_MAX_RUNTIME_SECONDS=2\n");
    assert!(
        f.command("resize")
            .arg("--prepare")
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut s = resize_state(&f);
    s["attempts"] = 1.into();
    s["resize"]["pending"] =
        json!({"token":"intent-before-crash","etag":"v1","started":s["started"]});
    f.mock("state/operations/resize/operation.json", &s);
    let output = f.run("resize");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(
        resize_state(&f)["resize"]["pending"]["token"],
        "intent-before-crash"
    );
    assert!(updates(&f).is_empty());
}

#[test]
fn completed_legacy_hunt_is_kept_and_billing_polls_and_latches_after_completion() {
    let f = Fixture::new("payg");
    f.append("BILLING_MONITOR_ENABLED=true\n");
    assert!(f.run("run").status.success());
    let legacy = f.snapshot().unwrap();
    assert_eq!(legacy["ended"], "completed");
    let cursor = json!({"run_id":legacy["run_id"],"offset":1,"submitted":false});
    f.mock("state/notify.json", &cursor);
    f.append("DISPLAY_NAME=second\n");
    let output = f
        .command("run")
        .args(["--operation-id", "new-hunt"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let after = f.snapshot().unwrap();
    assert_eq!(after["run_id"], legacy["run_id"]);
    assert_eq!(after["notices"], legacy["notices"]);
    assert_eq!(
        fs::read_to_string(f.dir.path().join("state/notify.json")).unwrap(),
        cursor.to_string()
    );
    assert_eq!(f.posts().len(), 2);
    f.mock(
        "billing.json",
        &json!([{"currency":"USD","computedAmount":0.01}]),
    );
    assert!(!f.run("billing").status.success());
    assert!(!f.run("billing").status.success());
    let billing = f
        .dir
        .path()
        .join(format!("state/monitor/{TENANCY}/billing.json"));
    let s: Value = serde_json::from_slice(&fs::read(billing).unwrap()).unwrap();
    assert_eq!(
        s["notices"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["title"] == "Unapproved OCI billing detected")
            .count(),
        1
    );
    f.mock("billing.json", &json!([zero_row("USD")]));
    assert!(!f.run("billing").status.success());
    assert!(
        f.command("billing")
            .arg("--review")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(f.run("billing").status.success());
}

#[test]
fn billing_missing_or_delayed_rows_block_payg_and_notify_once_after_the_grace_period() {
    let f = resize_fixture("resize_success");
    let historical = [
        cost_row(10, "B77777", "historical-resource", 0.001),
        cost_row(12, "B66666", "another-historical-resource", 0.006552701097),
    ];
    f.append("BILLING_CURRENCY=SGD\n");
    f.append(&baseline_rows(TENANCY, "SGD", &historical));
    f.mock("billing.json", &json!(historical));
    let dry = f.command("resize").arg("--dry-run").output().unwrap();
    assert!(!dry.status.success());
    let diagnostic = String::from_utf8_lossy(&dry.stderr);
    assert!(diagnostic.contains("no valid zero-cost or exactly approved row"));
    assert!(diagnostic.contains("2 of 2 approved rows matched"));
    assert!(diagnostic.contains(&historical[0]["timeUsageStarted"].as_str().unwrap()[..10]));
    assert!(updates(&f).is_empty());
    assert!(!f.run("billing").status.success());
    let path = format!("state/monitor/{TENANCY}/billing.json");
    let mut state: Value =
        serde_json::from_slice(&fs::read(f.dir.path().join(&path)).unwrap()).unwrap();
    assert!(state["last_success"].is_null());
    state["started"] = (state["started"].as_u64().unwrap() - 172801).into();
    f.mock(&path, &state);
    assert!(!f.run("billing").status.success());
    assert!(!f.run("billing").status.success());
    let state: Value = serde_json::from_slice(&fs::read(f.dir.path().join(path)).unwrap()).unwrap();
    assert_eq!(
        state["notices"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["title"] == "OCI billing verification unavailable")
            .count(),
        1
    );
    f.mock(
        "billing.json",
        &json!([historical[0], historical[1], zero_row("SGD")]),
    );
    assert!(f.run("billing").status.success());
    let dry = f.command("resize").arg("--dry-run").output().unwrap();
    assert!(dry.status.success(), "{dry:?}");
    assert!(updates(&f).is_empty());
}

#[test]
fn billing_requires_actual_zero_cost_rows_and_complete_pages() {
    let f = resize_fixture("resize_success");
    for (rows, expected) in [
        (json!([]), "OCI returned no posted cost rows"),
        (
            json!([{"currency":"USD","computedAmount":0}]),
            "outside the requested UTC day boundaries",
        ),
        (json!([zero_row("USD")]), "Latest verified posted UTC day"),
    ] {
        f.mock("billing.json", &rows);
        let output = f.run("billing");
        assert_eq!(output.status.success(), expected.starts_with("Latest"));
        assert!(format!("{output:?}").contains(expected));
    }

    let f = resize_fixture("resize_billing_incomplete");
    let incomplete = f.command("resize").arg("--dry-run").output().unwrap();
    assert!(!incomplete.status.success());
    assert!(
        String::from_utf8_lossy(&incomplete.stderr).contains("response is missing the items array")
    );
    assert!(
        f.requests()
            .iter()
            .any(|r| r["path"] == "/20200107/usage?page=next")
    );
    assert!(updates(&f).is_empty());
}

#[test]
fn fresh_zero_cost_does_not_hide_missing_approvals_or_new_sgd_charges() {
    let f = resize_fixture("resize_success");
    let old = cost_row(10, "B77777", "historical-resource", 0.001);
    f.append("BILLING_CURRENCY=SGD\n");
    f.append(&baseline(TENANCY, "SGD", &old));
    f.mock("billing.json", &json!([zero_row("SGD")]));
    let incomplete = f.run("billing");
    assert!(!incomplete.status.success());
    assert!(
        String::from_utf8_lossy(&incomplete.stderr)
            .contains("approved historical rows within the query window are missing or differ")
    );

    f.mock(
        "billing.json",
        &json!([
            old,
            zero_row("SGD"),
            cost_row(1, "B99999", "new-resource", 0.0000001)
        ]),
    );
    let charged = f.command("resize").arg("--dry-run").output().unwrap();
    assert!(!charged.status.success());
    assert!(String::from_utf8_lossy(&charged.stderr).contains("SKU B99999"));
    f.mock("billing.json", &json!([old, zero_row("SGD")]));
    assert!(!f.run("billing").status.success());
    assert!(updates(&f).is_empty());
}

#[test]
fn a_legacy_unapproved_charge_requires_review_before_new_operations() {
    let f = Fixture::new("payg");
    f.append("BILLING_MONITOR_ENABLED=true\n");
    f.mock(
        "billing.json",
        &json!([{"currency":"USD","computedAmount":0.01}]),
    );
    assert!(!f.run("run").status.success());
    assert!(f.snapshot().unwrap()["billing_sample"]["charge"].is_object());
    let account = format!("state/monitor/{TENANCY}/billing.json");
    fs::remove_file(f.dir.path().join(account)).unwrap();
    f.mock("billing.json", &json!([zero_row("USD")]));
    assert!(
        !f.command("run")
            .args(["--operation-id", "other"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(f.posts().is_empty());
    assert!(
        f.command("billing")
            .arg("--review")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        f.command("archive")
            .args(["--operation-id", "legacy"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(f.snapshot().unwrap()["archived"].as_bool().unwrap());
    assert!(
        f.command("run")
            .args(["--operation-id", "after-review"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(f.posts().len(), 1);
}
