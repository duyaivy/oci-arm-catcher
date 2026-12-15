#![cfg(unix)]

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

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
        let dir = tempfile::tempdir().unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let trace = dir.path().join("requests.jsonl");
        let mut server = Server(
            Command::new("python3")
                .arg(root.join("assets/demo/mock-oci.py"))
                .arg("0")
                .env("MOCK_MODE", mode)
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
            "REGION=us-ashburn-1\nSTATE_DIR={}\nSSH_KEY_FILE={}\nCOMPARTMENT_ID=ocid1.tenancy.oc1..mock\nAVAILABILITY_DOMAIN=Abcd:US-ASHBURN-AD-1\nIMAGE_ID=ocid1.image.oc1.us-ashburn-1.aaaademoubuntu2404arm\nSUBNET_ID=ocid1.subnet.oc1.us-ashburn-1.aaaademoprivatesubnet\nRETRY_INTERVAL=1\nMAX_RUNTIME_SECONDS=45\n",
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
fn transient_5xx_and_timeout_reconcile_then_reuse_the_token() {
    for mode in ["server_error", "network_timeout"] {
        let f = Fixture::new(mode);
        let output = f.run("run");
        assert!(output.status.success(), "{mode}: {output:?}");
        let posts = f.posts();
        assert_eq!(posts.len(), 2, "{mode}");
        assert_eq!(posts[0], posts[1], "{mode}");
        let trace = fs::read_to_string(f.dir.path().join("requests.jsonl")).unwrap();
        assert!(trace.contains("/instances?compartmentId=ocid1.tenancy.oc1..mock\""));
    }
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
    assert_eq!(s["billing_usd"], 0.0);
    assert!(s["notices"].as_array().unwrap().iter().any(|n|
        n["status"] == "completed" && n["summary"].as_str().unwrap().contains("USD 0")
    ));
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
        assert!(state["billing_usd"].is_null());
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
        assert!(s["billing_usd"].is_null());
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
    assert!(s["billing_usd"].is_null());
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
        assert_eq!(s["billing_usd"], 0.0000001);
        assert_eq!(
            s["instances"].as_array().unwrap().len(),
            usize::from(launched)
        );
        assert_eq!(f.posts().len(), usize::from(launched));
        let notice = s["notices"].as_array().unwrap().last().unwrap();
        assert_eq!(notice["status"], "error");
        let summary = notice["summary"].as_str().unwrap();
        assert!(summary.contains("USD 0.0000001"), "{summary}");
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
    f.mock(
        "billing.json",
        &serde_json::json!([{"currency":"USD","computedAmount":0}]),
    );

    assert!(!f.run("run").status.success());
    assert!(f.run("dry-run").status.success());
    assert_eq!(f.snapshot().unwrap(), legacy);

    let mut expired = legacy.clone();
    expired["pending"]["started"] = (original_start - 86400).into();
    f.mock("state/hunt.json", &expired);
    assert!(!f.run("resume").status.success());
    assert_eq!(f.snapshot().unwrap(), expired);
    assert!(f.posts().is_empty());
    f.mock("state/hunt.json", &legacy);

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
    assert!(output.status.success(), "{output:?}");
    assert_eq!(f.posts()[0]["token"], "original-token");
    assert!(
        f.snapshot().unwrap()["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["title"] == "OCI hunt daily report")
    );
}
