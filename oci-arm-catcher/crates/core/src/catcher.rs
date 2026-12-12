//! The retry loop: launch, and on a "come back later" answer wait and try again.

use std::time::{Duration, SystemTime};

use crate::Client;
use crate::api::{Api as _, Instance, LaunchDetails};
use oci_request_signer::{Error, Result};

const RETRY_TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Why an attempt is worth repeating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReason {
    /// "Out of host capacity" — the reason this tool exists.
    OutOfCapacity,
    /// HTTP 429.
    Throttled,
    /// Any other 5xx.
    ServerError,
    /// No answer at all. The request may or may not have reached OCI.
    Network,
}

/// Decide whether `error` is worth retrying. `None` means stop.
///
/// The status code does the work: 4xx means the request itself is wrong (bad OCID, auth,
/// `LimitExceeded`) and will be just as wrong next time, while 5xx, 429 and network errors are
/// OCI's side and pass. Only the documented capacity response is treated as a rejection.
pub fn classify(error: &Error) -> Option<RetryReason> {
    match error {
        Error::Transport(_) => Some(RetryReason::Network),
        Error::Api(api) => {
            let message = api.message.to_ascii_lowercase();
            if matches!(api.status, 401 | 403)
                || matches!(
                    api.code.as_str(),
                    "LimitExceeded"
                        | "QuotaExceeded"
                        | "InvalidatedRetryToken"
                        | "NotAuthenticated"
                        | "NotAuthorized"
                        | "NotAuthorizedOrNotFound"
                        | "TenantSuspended"
                        | "AccountDisabled"
                )
            {
                None
            } else if api.status == 429 {
                Some(RetryReason::Throttled)
            } else if api.status == 500
                && api.code == "InternalError"
                && ["out of host capacity", "out of capacity"]
                    .iter()
                    .any(|prefix| {
                        message.trim() == *prefix
                            || message
                                .trim()
                                .strip_prefix(*prefix)
                                .is_some_and(|suffix| suffix.starts_with(['.', ':']))
                    })
            {
                Some(RetryReason::OutOfCapacity)
            } else if api.status >= 500 {
                Some(RetryReason::ServerError)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Something that can launch an instance — the OCI client, or a fake in tests.
pub trait Launcher {
    /// One `LaunchInstance` call.
    fn launch(&self, details: &LaunchDetails, retry_token: &str) -> Result<Instance>;
}

impl Launcher for Client {
    fn launch(&self, details: &LaunchDetails, retry_token: &str) -> Result<Instance> {
        self.launch_instance(details, retry_token)
    }
}

/// What to launch and how patiently.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Launch request; its availability domain is overwritten from `availability_domains`.
    pub details: LaunchDetails,
    /// Availability domains to rotate through, one per attempt.
    pub availability_domains: Vec<String>,
    /// Wait between attempts.
    pub interval: Duration,
    /// Give up after this many attempts; `None` keeps going.
    pub max_attempts: Option<u64>,
}

/// Progress, for the caller to display.
#[derive(Debug)]
pub enum Event<'a> {
    /// About to call `LaunchInstance`.
    Attempt {
        /// 1-based attempt number.
        number: u64,
        /// Availability domain of this attempt.
        availability_domain: &'a str,
    },
    /// The attempt failed but will be retried after `wait`.
    Retrying {
        /// The error OCI (or the network) gave.
        error: &'a Error,
        /// Why it is retryable.
        reason: RetryReason,
        /// How long until the next attempt.
        wait: Duration,
    },
}

/// What the loop needs from the outside world, so tests can run it instantly.
pub trait Environment {
    /// Report progress.
    fn event(&mut self, event: Event<'_>);
    /// Wait between attempts.
    fn sleep(&mut self, duration: Duration);
    /// A fresh `opc-retry-token`.
    fn new_token(&mut self) -> String;
}

/// In-memory retry helper for callers that manage their own authorization and recovery.
/// The executable uses its persistent hunt instead.
pub fn run(launcher: &impl Launcher, plan: &Plan, env: &mut impl Environment) -> Result<Instance> {
    assert!(
        !plan.availability_domains.is_empty(),
        "a plan needs at least one availability domain"
    );
    let mut details = plan.details.clone();
    let mut ad_index = 0;
    let mut token = env.new_token();
    let mut token_started = SystemTime::now();
    let mut launch_uncertain = false;
    let mut attempt = 0;
    let mut consecutive_429 = 0;

    loop {
        attempt += 1;
        details
            .availability_domain
            .clone_from(&plan.availability_domains[ad_index]);
        env.event(Event::Attempt {
            number: attempt,
            availability_domain: &details.availability_domain,
        });

        let error = match launcher.launch(&details, &token) {
            Ok(instance) => return Ok(instance),
            Err(error) => error,
        };
        let Some(reason) = classify(&error) else {
            return Err(error);
        };
        if plan.max_attempts.is_some_and(|max| attempt >= max) {
            return Err(error);
        }

        let retry_after = match &error {
            Error::Api(api) => api.retry_after.unwrap_or_default(),
            _ => Duration::ZERO,
        };
        let wait = if reason == RetryReason::Throttled {
            consecutive_429 += 1;
            let Some(delay) =
                throttle_delay(consecutive_429, retry_after, plan.interval, random_jitter())
            else {
                return Err(error);
            };
            delay
        } else {
            consecutive_429 = 0;
            plan.interval.max(retry_after)
        };

        // A server or network error may come after OCI accepted the launch.
        launch_uncertain |= matches!(reason, RetryReason::Network | RetryReason::ServerError);
        if launch_uncertain
            && token_started
                .elapsed()
                .unwrap_or(Duration::MAX)
                .saturating_add(wait)
                >= RETRY_TOKEN_TTL
        {
            return Err(expired_retry_token(&error));
        }

        env.event(Event::Retrying {
            error: &error,
            reason,
            wait,
        });
        env.sleep(wait);
        if launch_uncertain {
            if token_started.elapsed().unwrap_or(Duration::MAX) >= RETRY_TOKEN_TTL {
                return Err(expired_retry_token(&error));
            }
        } else {
            ad_index = (ad_index + 1) % plan.availability_domains.len();
            token = env.new_token();
            token_started = SystemTime::now();
        }
    }
}

fn expired_retry_token(error: &Error) -> Error {
    Error::Transport(format!(
        "cannot retry before the retry token expires: check OCI for an existing instance before restarting ({error})"
    ))
}

/// A whole-second throttle hold. Positive jitter never reduces the documented minimum.
pub fn throttle_delay(
    count: u32,
    retry_after: Duration,
    interval: Duration,
    jitter: u64,
) -> Option<Duration> {
    match count {
        1..=4 => {
            let base = 900 << (count - 1);
            Some(
                Duration::from_secs(base + jitter % (base / 10 + 1))
                    .max(retry_after)
                    .max(interval),
            )
        }
        _ => None,
    }
}

/// Random input for a throttling delay.
pub fn random_jitter() -> u64 {
    let token = random_token();
    u64::from_str_radix(&token[..16], 16).unwrap_or_default()
}

/// A random `opc-retry-token`.
pub fn random_token() -> String {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the OS random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};

    use super::*;
    use crate::api::{A1_FLEX, ShapeConfig, SourceDetails, VnicDetails};
    use oci_request_signer::ApiError;

    fn api(status: u16, code: &str, message: &str) -> Error {
        Error::Api(ApiError::new(status, code, message))
    }

    fn capacity() -> Error {
        api(500, "InternalError", "Out of host capacity.")
    }

    fn instance() -> Instance {
        Instance {
            id: "ocid1.instance.oc1..caught".into(),
            display_name: None,
            lifecycle_state: Some("PROVISIONING".into()),
            region: None,
        }
    }

    /// Replays scripted results and records what it was asked.
    struct FakeLauncher {
        results: RefCell<VecDeque<Result<Instance>>>,
        calls: RefCell<Vec<(String, String)>>,
    }

    impl FakeLauncher {
        fn new(results: Vec<Result<Instance>>) -> Self {
            Self {
                results: RefCell::new(results.into()),
                calls: RefCell::default(),
            }
        }
    }

    impl Launcher for FakeLauncher {
        fn launch(&self, details: &LaunchDetails, token: &str) -> Result<Instance> {
            self.calls
                .borrow_mut()
                .push((details.availability_domain.clone(), token.to_owned()));
            self.results
                .borrow_mut()
                .pop_front()
                .expect("unscripted call")
        }
    }

    #[derive(Default)]
    struct FakeEnv {
        sleeps: Vec<Duration>,
        tokens: u32,
    }

    impl Environment for FakeEnv {
        fn event(&mut self, _: Event<'_>) {}
        fn sleep(&mut self, d: Duration) {
            self.sleeps.push(d);
        }
        fn new_token(&mut self) -> String {
            self.tokens += 1;
            format!("t{}", self.tokens)
        }
    }

    fn plan(ads: &[&str]) -> Plan {
        Plan {
            details: LaunchDetails {
                availability_domain: String::new(),
                compartment_id: "c".into(),
                display_name: "d".into(),
                shape: A1_FLEX.into(),
                shape_config: ShapeConfig {
                    ocpus: 2.0,
                    memory_in_gbs: 12.0,
                },
                source_details: SourceDetails {
                    source_type: "image".into(),
                    image_id: "i".into(),
                    boot_volume_size_in_gbs: None,
                },
                create_vnic_details: VnicDetails {
                    subnet_id: "s".into(),
                    assign_public_ip: true,
                },
                metadata: BTreeMap::new(),
            },
            availability_domains: ads.iter().map(|s| s.to_string()).collect(),
            interval: Duration::from_secs(300),
            max_attempts: None,
        }
    }

    #[test]
    fn classifies_by_status() {
        assert_eq!(classify(&capacity()), Some(RetryReason::OutOfCapacity));
        assert_eq!(
            classify(&api(400, "InvalidParameter", "Out of capacity for shape")),
            None
        );
        assert_eq!(
            classify(&api(429, "TooManyRequests", "slow down")),
            Some(RetryReason::Throttled)
        );
        assert_eq!(
            classify(&api(502, "Http502", "<html>")),
            Some(RetryReason::ServerError)
        );
        assert_eq!(
            classify(&Error::Transport("reset".into())),
            Some(RetryReason::Network)
        );
        for fatal in [
            api(400, "LimitExceeded", "standard-a1-core-count"),
            api(401, "NotAuthenticated", "bad signature"),
            api(404, "NotAuthorizedOrNotFound", "nope"),
            api(400, "InvalidParameter", "bad image"),
        ] {
            assert_eq!(classify(&fatal), None, "{fatal}");
        }
    }

    #[test]
    fn rate_limit_uses_exponential_base_and_never_shortens_retry_after() {
        let interval = Duration::from_secs(300);
        for (attempt, minimum) in [(1, 900), (2, 1800), (3, 3600), (4, 7200)] {
            assert_eq!(
                throttle_delay(attempt, Duration::ZERO, interval, 0),
                Some(Duration::from_secs(minimum))
            );
            assert_eq!(
                throttle_delay(attempt, Duration::ZERO, interval, 1),
                Some(Duration::from_secs(minimum + 1))
            );
        }
        let oracle = Duration::from_secs(16000);
        assert_eq!(throttle_delay(4, oracle, interval, 1), Some(oracle));
        assert_eq!(throttle_delay(5, Duration::ZERO, interval, 1), None);
        assert_eq!(
            classify(&api(403, "NotAuthorized", "Out of host capacity")),
            None
        );
    }

    #[test]
    fn retries_capacity_errors_rotating_ads_until_success() {
        let launcher = FakeLauncher::new(vec![Err(capacity()), Err(capacity()), Ok(instance())]);
        let mut env = FakeEnv::default();
        let got = run(&launcher, &plan(&["AD-1", "AD-2"]), &mut env).unwrap();

        assert_eq!(got.id, "ocid1.instance.oc1..caught");
        let calls = launcher.calls.borrow();
        let ads: Vec<_> = calls.iter().map(|(ad, _)| ad.as_str()).collect();
        assert_eq!(ads, ["AD-1", "AD-2", "AD-1"]);
        let tokens: Vec<_> = calls.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(tokens, ["t1", "t2", "t3"]);
        assert_eq!(env.sleeps, [Duration::from_secs(300); 2]);
    }

    #[test]
    fn network_errors_resend_the_same_request() {
        let launcher = FakeLauncher::new(vec![
            Err(Error::Transport("timed out".into())),
            Ok(instance()),
        ]);
        run(&launcher, &plan(&["AD-1", "AD-2"]), &mut FakeEnv::default()).unwrap();
        let calls = launcher.calls.borrow();
        assert_eq!(calls[0], calls[1], "same AD and same retry token");
    }

    #[test]
    fn ambiguous_server_error_preserves_token_and_domain_on_later_retries() {
        let launcher = FakeLauncher::new(vec![
            Err(api(502, "Http502", "gateway error")),
            Err(api(429, "TooManyRequests", "slow down")),
            Err(capacity()),
            Ok(instance()),
        ]);
        run(&launcher, &plan(&["AD-1", "AD-2"]), &mut FakeEnv::default()).unwrap();
        let calls = launcher.calls.borrow();
        assert!(calls.iter().all(|call| call == &calls[0]));
    }

    #[test]
    fn stops_before_an_ambiguous_launch_would_use_an_expired_token() {
        let launcher = FakeLauncher::new(vec![Err(api(502, "Http502", "gateway error"))]);
        let mut plan = plan(&["AD-1"]);
        plan.interval = RETRY_TOKEN_TTL;
        let mut env = FakeEnv::default();
        let error = run(&launcher, &plan, &mut env).unwrap_err();
        assert!(error.to_string().contains("retry token expires"));
        assert_eq!(launcher.calls.borrow().len(), 1);
        assert!(env.sleeps.is_empty());
    }

    #[test]
    fn stops_on_fatal_errors() {
        let launcher = FakeLauncher::new(vec![
            Err(capacity()),
            Err(api(400, "LimitExceeded", "too many cores")),
        ]);
        let mut env = FakeEnv::default();
        let err = run(&launcher, &plan(&["AD-1"]), &mut env).unwrap_err();
        assert!(err.to_string().contains("LimitExceeded"));
        assert_eq!(env.sleeps.len(), 1);
    }

    #[test]
    fn honours_max_attempts() {
        let launcher = FakeLauncher::new(vec![Err(capacity()), Err(capacity())]);
        let mut p = plan(&["AD-1"]);
        p.max_attempts = Some(2);
        let mut env = FakeEnv::default();
        let err = run(&launcher, &p, &mut env).unwrap_err();
        assert!(matches!(err, Error::Api(_)));
        assert_eq!(launcher.calls.borrow().len(), 2);
        assert_eq!(env.sleeps.len(), 1);
    }

    #[test]
    fn random_tokens_differ() {
        let a = random_token();
        assert_eq!(a.len(), 32);
        assert_ne!(a, random_token());
    }
}
