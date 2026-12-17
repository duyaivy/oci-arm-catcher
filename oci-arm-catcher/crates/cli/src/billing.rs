//! Read-only OCI Cost Analysis with a fixed, explicitly approved historical baseline.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use oci_arm_catcher_core::{Client, Error, RetryReason, catcher, client::query_value};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};
use time::{
    Date, Duration, OffsetDateTime, Time, UtcOffset,
    format_description::well_known::{Iso8601, Rfc3339},
};

use crate::guard::{self, CostRisk, PaygAttestation, valid_ocid};
use crate::settings::{EnvFile, pick};
use crate::state::{self, Notice, sha256_hex, timestamp};
use crate::ui::{OciOperation, identifier, safe_error};

const OPERATION: &str = "UsageApi.RequestSummarizedUsages";
const WINDOW: &str = "62 completed UTC days, with up to 48 hours of posting delay";
const FRESH_DAYS: i64 = 3;
const STALE_SECONDS: u64 = 172800;

pub struct Monitor {
    currency: String,
    baseline_tenancy: Option<String>,
    approved: BTreeMap<CostKey, Decimal>,
    pub fingerprint: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    tenancy: String,
    currency: String,
    rows: Vec<ApprovedRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovedRow {
    date: String,
    sku: String,
    resource_id: Option<String>,
    amount: Number,
}

#[derive(Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
struct CostKey {
    date: String,
    sku: String,
    resource_id: Option<String>,
}

// Normalize OCI and configuration numbers exactly, including scientific notation.
// Binary floats could round a small increase to the approved amount.
#[derive(Eq, PartialEq, Serialize)]
struct Decimal {
    negative: bool,
    digits: String,
    exponent: i64,
}

impl Decimal {
    fn parse(amount: &Number) -> Option<Self> {
        let raw = amount.as_str();
        let negative = raw.starts_with('-');
        let unsigned = raw.strip_prefix('-').unwrap_or(raw);
        let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
            None => (unsigned, 0),
        };
        let fraction = mantissa.split_once('.').map_or(0, |(_, tail)| tail.len());
        let digits = mantissa.replace('.', "");
        let significant = digits.trim_start_matches('0');
        let normalized = significant.trim_end_matches('0');
        if normalized.is_empty() {
            return Some(Self {
                negative: false,
                digits: String::new(),
                exponent: 0,
            });
        }
        let trailing = significant.len() - normalized.len();
        Some(Self {
            negative,
            digits: normalized.into(),
            exponent: exponent
                .checked_sub(fraction as i64)?
                .checked_add(trailing as i64)?,
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Sample {
    currency: String,
    approved_rows: usize,
    charge: Option<Charge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_posted_day: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Charge {
    amount: Number,
    date: Option<String>,
    sku: Option<String>,
    resource_id: Option<String>,
}

impl Sample {
    pub fn has_charge(&self) -> bool {
        self.charge.is_some()
    }

    pub fn ensure_clear(&self) -> Result<()> {
        if let Some(charge) = &self.charge {
            return Err(
                anyhow::Error::new(CostRisk("OCI reported an unapproved actual charge"))
                    .context(format!("{OPERATION}: {}", charge.describe(&self.currency))),
            );
        }
        Ok(())
    }

    pub fn describe(&self, time: u64) -> String {
        let observation = match &self.charge {
            Some(charge) => charge.describe(&self.currency),
            None => format!(
                "No unapproved {} cost in posted data ({} approved historical rows matched)",
                self.currency, self.approved_rows
            ),
        };
        let latest = self
            .latest_posted_day
            .as_deref()
            .map_or_else(String::new, |day| {
                format!(" Latest verified posted UTC day {day}.")
            });
        format!(
            "{observation}.{latest} Sample taken {} ({WINDOW})",
            timestamp(time)
        )
    }
}

impl Charge {
    fn describe(&self, currency: &str) -> String {
        format!(
            "Unapproved charge of {currency} {} (UTC date {}, SKU {}, resource {})",
            self.amount,
            self.date.as_deref().unwrap_or("unavailable"),
            self.sku.as_deref().unwrap_or("unavailable"),
            self.resource_id.as_deref().unwrap_or("unavailable"),
        )
    }
}

impl Monitor {
    pub fn load(file: &EnvFile) -> Result<Option<Self>> {
        if !pick(None, file, "BILLING_MONITOR_ENABLED")?.unwrap_or(false) {
            return Ok(None);
        }
        let currency: String = pick(None, file, "BILLING_CURRENCY")?
            .context("BILLING_CURRENCY is required when the Billing Monitor is enabled")?;
        ensure!(
            currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase()),
            "BILLING_CURRENCY must be a three-letter uppercase currency code"
        );
        let baseline: Option<String> = pick(None, file, "BILLING_BASELINE")?;
        let mut baseline_tenancy = None;
        let mut approved = BTreeMap::new();
        if let Some(baseline) = baseline {
            let baseline: Baseline =
                serde_json::from_str(&baseline).context("invalid BILLING_BASELINE JSON")?;
            ensure!(
                valid_ocid(&baseline.tenancy, "tenancy")
                    && baseline.currency == currency
                    && !baseline.rows.is_empty(),
                "BILLING_BASELINE requires a tenancy, the configured currency and approved rows"
            );
            baseline_tenancy = Some(baseline.tenancy);
            for row in baseline.rows {
                let date = Date::parse(&row.date, &Iso8601::DATE)
                    .context("BILLING_BASELINE row date must be YYYY-MM-DD (UTC)")?;
                let amount = Decimal::parse(&row.amount)
                    .filter(|v| !v.negative && !v.digits.is_empty())
                    .context("BILLING_BASELINE row amount must be a positive decimal")?;
                ensure!(
                    !row.sku.is_empty()
                        && identifier(&row.sku) == row.sku
                        && row.resource_id.as_ref().is_none_or(|id| !id.is_empty()),
                    "BILLING_BASELINE row requires a SKU and a resource ID when supplied"
                );
                let key = CostKey {
                    date: date.to_string(),
                    sku: row.sku,
                    resource_id: row.resource_id,
                };
                ensure!(
                    approved.insert(key, amount).is_none(),
                    "duplicate BILLING_BASELINE row"
                );
            }
        }
        let fingerprint = sha256_hex(&serde_json::to_vec(&(
            &currency,
            &baseline_tenancy,
            approved.iter().collect::<Vec<_>>(),
        ))?);
        Ok(Some(Self {
            currency,
            baseline_tenancy,
            approved,
            fingerprint,
        }))
    }

    pub fn has_baseline(&self) -> bool {
        self.baseline_tenancy.is_some()
    }

    pub fn observe(&self, client: &Client, now: u64) -> Result<Sample> {
        let (start, end) = window(now)?;
        ensure!(
            self.baseline_tenancy
                .as_deref()
                .is_none_or(|id| id == client.tenancy()),
            CostRisk("BILLING_BASELINE tenancy does not match the OCI signing profile")
        );
        let end_date = end.date().to_string();
        ensure!(
            self.approved.keys().all(|key| key.date < end_date),
            CostRisk("BILLING_BASELINE can only approve completed UTC days")
        );
        let mut group_by = vec!["skuPartNumber", "currency"];
        if self.has_baseline() {
            group_by.push("resourceId");
        }
        let body = json!({
            "tenantId": client.tenancy(),
            "granularity": "DAILY",
            "queryType": "COST",
            "isAggregateByTime": false,
            "groupBy": group_by,
            "timeUsageStarted": start.format(&Rfc3339)?,
            "timeUsageEnded": end.format(&Rfc3339)?
        });
        let base = "/20200107/usage";
        let mut path = base.to_owned();
        let mut pages = HashSet::new();
        let mut matched = HashSet::new();
        let mut row_count = 0;
        let mut latest = None;
        let mut invalid = None;
        loop {
            let (result, next): (Value, _) = client
                .post_with_page("usageapi", &path, &body)
                .context(OciOperation(OPERATION))?;
            if let Some(items) = result["items"].as_array() {
                row_count += items.len();
                for row in items {
                    if row["currency"] != self.currency {
                        let actual = row["currency"].as_str().map(identifier);
                        invalid = Some(match actual {
                            Some(currency) => {
                                format!(
                                    "unexpected currency {currency} (expected {})",
                                    self.currency
                                )
                            }
                            None => "response is missing the currency".into(),
                        });
                        continue;
                    }
                    if !matches!(row["isForecast"], Value::Null | Value::Bool(false)) {
                        invalid =
                            Some("response contains forecast or invalid forecast status".into());
                        continue;
                    }
                    let Some((amount, decimal)) = row["computedAmount"]
                        .as_number()
                        .and_then(|amount| Some((amount, Decimal::parse(amount)?)))
                    else {
                        invalid = Some("response contains an invalid computedAmount".into());
                        continue;
                    };
                    let day = actual_day(row, start, end);
                    let approved = cost_key(row, start, end).is_some_and(|key| {
                        self.approved.get(&key) == Some(&decimal) && matched.insert(key)
                    });
                    if decimal.digits.is_empty() || decimal.negative || approved {
                        if let Some(day) = day {
                            if !decimal.negative {
                                latest = latest.max(Some(day));
                            }
                        } else {
                            invalid = Some(
                                "response contains a row outside the requested UTC day boundaries"
                                    .into(),
                            );
                        }
                        continue;
                    }
                    return Ok(Sample {
                        currency: self.currency.clone(),
                        approved_rows: matched.len(),
                        latest_posted_day: None,
                        charge: Some(Charge {
                            amount: amount.clone(),
                            date: row_utc(row, "timeUsageStarted")
                                .map(|time| time.date().to_string()),
                            sku: row["skuPartNumber"].as_str().map(identifier),
                            resource_id: row["resourceId"].as_str().map(identifier),
                        }),
                    });
                }
            } else {
                invalid = Some("response is missing the items array".into());
            }
            let Some(next) = next else { break };
            ensure!(
                pages.insert(next.clone()) && pages.len() <= 100,
                CostRisk("UsageApi.RequestSummarizedUsages pagination could not be verified")
            );
            path = format!("{base}?page={}", query_value(&next));
        }
        let earliest_recent = end - Duration::days(FRESH_DAYS);
        let start_day = start.date().to_string();
        let expected = self
            .approved
            .keys()
            .filter(|key| key.date >= start_day)
            .count();
        let latest_day = latest.map(|day| day.date().to_string());
        let problem = invalid.or_else(|| {
            if row_count == 0 {
                Some("OCI returned no posted cost rows".into())
            } else if latest.is_none_or(|day| day < earliest_recent) {
                Some("no valid zero-cost or exactly approved row in the freshness window".into())
            } else if matched.len() < expected {
                Some(
                    "some approved historical rows within the query window are missing or differ"
                        .into(),
                )
            } else {
                None
            }
        });
        ensure!(
            problem.is_none(),
            anyhow::Error::new(CostRisk("OCI cost data could not be verified")).context(format!(
                "{OPERATION}: {} (currency {}, {} posted rows across {} pages, {} of {} approved rows matched, latest verified UTC day {}, fresh UTC days {} through {}). Cost Analysis can lag up to 48 hours. Check the same UTC range in OCI Cost Analysis.",
                problem.as_deref().unwrap_or_default(),
                self.currency,
                row_count,
                pages.len() + 1,
                matched.len(),
                expected,
                latest_day.as_deref().unwrap_or("unavailable"),
                earliest_recent.date(),
                end.date().previous_day().context("missing previous UTC day")?,
            ))
        );
        Ok(Sample {
            currency: self.currency.clone(),
            approved_rows: matched.len(),
            charge: None,
            latest_posted_day: latest_day,
        })
    }
}

fn row_utc(row: &Value, key: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(row[key].as_str()?, &Rfc3339)
        .ok()
        .map(|time| time.to_offset(UtcOffset::UTC))
}

fn window(now: u64) -> Result<(OffsetDateTime, OffsetDateTime)> {
    let end =
        OffsetDateTime::from_unix_timestamp(i64::try_from(now)?)?.replace_time(Time::MIDNIGHT);
    Ok((end - Duration::days(62), end))
}

fn actual_day(row: &Value, start: OffsetDateTime, end: OffsetDateTime) -> Option<OffsetDateTime> {
    let day = row_utc(row, "timeUsageStarted")?;
    (day >= start
        && day < end
        && day.time() == Time::MIDNIGHT
        && day + Duration::DAY == row_utc(row, "timeUsageEnded")?)
    .then_some(day)
}

fn cost_key(row: &Value, start: OffsetDateTime, end: OffsetDateTime) -> Option<CostKey> {
    let day = actual_day(row, start, end)?;
    let resource_id = match &row["resourceId"] {
        Value::Null => None,
        Value::String(id) if id.is_empty() => None,
        Value::String(id) => Some(id.clone()),
        _ => return None,
    };
    Some(CostKey {
        date: day.date().to_string(),
        sku: row["skuPartNumber"].as_str()?.into(),
        resource_id,
    })
}

pub fn sample(
    client: &Client,
    monitor: Option<&Monitor>,
    required: bool,
    now: u64,
) -> Result<Option<Sample>> {
    let Some(monitor) = monitor else {
        ensure!(
            !required,
            CostRisk("billing verification requires BILLING_MONITOR_ENABLED=true")
        );
        return Ok(None);
    };
    match monitor.observe(client, now) {
        Ok(sample) => Ok(Some(sample)),
        Err(error) if !required && !monitor.has_baseline() && retryable(&error).is_none() => {
            crate::hunt::log(&format!("phase=billing {}", safe_error(&error)));
            Ok(None)
        }
        Err(error) if retryable(&error).is_some() || error.is::<CostRisk>() => Err(error),
        Err(error) => Err(error.context(CostRisk("OCI billing verification failed"))),
    }
}

pub fn retryable(error: &anyhow::Error) -> Option<RetryReason> {
    error
        .downcast_ref::<Error>()
        .and_then(catcher::classify)
        .filter(|reason| *reason != RetryReason::OutOfCapacity)
}

#[derive(Serialize, Deserialize)]
struct Journal {
    run_id: String,
    notices: Vec<Notice>,
    started: u64,
    last_success: Option<u64>,
    last_sample: Option<Sample>,
    blocking: Option<Sample>,
    #[serde(default)]
    legacy_cost_hold: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
    unavailable_alerted: bool,
    quota_alerted: bool,
}

pub struct Account {
    _lock: std::fs::File,
    path: PathBuf,
    journal: Journal,
}

impl Account {
    pub fn open(base: &Path, client: &Client, now: u64) -> Result<Self> {
        let monitors = base.join("monitor");
        state::mkdir(&monitors)?;
        let dir = monitors.join(client.tenancy());
        state::mkdir(&dir)?;
        let lock = state::lock(&dir, "billing.lock")?;
        let path = dir.join("billing.json");
        let journal = if let Some(journal) = state::read::<Journal>(&path)? {
            journal
        } else {
            let mut journal = Journal {
                run_id: catcher::random_token(),
                notices: Vec::new(),
                started: now,
                last_success: None,
                last_sample: None,
                blocking: None,
                legacy_cost_hold: false,
                last_error: None,
                unavailable_alerted: false,
                quota_alerted: false,
            };
            if let Some(legacy) = state::read::<state::State>(&base.join("hunt.json"))?
                && legacy.ended.as_deref() == Some("cost_risk")
                && legacy
                    .tenancy
                    .as_deref()
                    .is_none_or(|id| id == client.tenancy())
            {
                journal.blocking = legacy.billing_sample.filter(Sample::has_charge);
                journal.legacy_cost_hold = legacy.billing_usd.is_some_and(|amount| amount > 0.0);
                if journal.blocking.is_some() || journal.legacy_cost_hold {
                    state::write(&path, &journal)?;
                }
            }
            journal
        };
        Ok(Self {
            _lock: lock,
            path,
            journal,
        })
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            self.journal.blocking.is_none() && !self.journal.legacy_cost_hold,
            CostRisk(
                "unapproved cost remains blocked; review the billing journal and run billing --review"
            )
        );
        Ok(())
    }

    fn notice(&mut self, title: &str, summary: String) {
        self.journal.notices.push(Notice {
            status: "error".into(),
            title: title.into(),
            summary,
        });
    }

    pub fn record(&mut self, sample: &Sample, now: u64) -> Result<()> {
        self.journal.last_success = Some(now);
        self.journal.last_sample = Some(sample.clone());
        self.journal.unavailable_alerted = false;
        self.journal.last_error = None;
        if sample.has_charge() && self.journal.blocking.is_none() {
            self.journal.blocking = Some(sample.clone());
            self.notice("Unapproved OCI billing detected", sample.describe(now));
        }
        state::write(&self.path, &self.journal)
    }
}

pub fn poll(client: &Client, file: &EnvFile, review: bool) -> Result<()> {
    let dir = state::directory(file)?;
    let now = state::now();
    let mut account = Account::open(&dir, client, now)?;
    let result = (|| {
        let monitor =
            Monitor::load(file)?.context("enable BILLING_MONITOR_ENABLED to poll posted costs")?;
        let observed = monitor.observe(client, now)?;
        account.record(&observed, now)?;
        println!("{}", observed.describe(now));
        observed.ensure_clear()?;
        Ok(())
    })();
    if let Err(error) = &result {
        let failure = safe_error(error);
        account.journal.last_error = Some(failure.clone());
        if !account.journal.unavailable_alerted
            && now.saturating_sub(
                account
                    .journal
                    .last_success
                    .unwrap_or(account.journal.started),
            ) >= STALE_SECONDS
        {
            account.journal.unavailable_alerted = true;
            account.notice("OCI billing verification unavailable", failure);
        }
    }
    if let Some(t) = account.journal.last_success {
        println!("Last verified posted observation: {}", timestamp(t));
    }
    if let Some(blocking) = &account.journal.blocking {
        println!(
            "Billing review required. {}",
            blocking.describe(account.journal.last_success.unwrap_or(now))
        );
    }
    let allowance = (|| {
        let attestation = PaygAttestation::load(file)?;
        let subscription = guard::subscription(client, attestation.as_ref(), now)?;
        let usage = guard::resources(
            client,
            client.tenancy(),
            None,
            Default::default(),
            Default::default(),
        )?;
        println!(
            "Subscription: {}. {}",
            subscription.label(),
            usage.describe()
        );
        Ok(())
    })();
    match &allowance {
        Ok(()) => account.journal.quota_alerted = false,
        Err(error) if !account.journal.quota_alerted => {
            account.journal.quota_alerted = true;
            account.notice(
                "OCI subscription or quota verification failed",
                safe_error(error),
            );
        }
        Err(_) => {}
    }
    if review && result.is_ok() && allowance.is_ok() {
        account.journal.blocking = None;
        account.journal.legacy_cost_hold = false;
    }
    state::write(&account.path, &account.journal)?;
    result?;
    allowance?;
    account.check()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookback_covers_prior_months_and_excludes_the_current_utc_day() {
        let now = OffsetDateTime::parse("2026-01-01T23:59:59Z", &Rfc3339)
            .unwrap()
            .unix_timestamp();
        let (start, end) = window(now as u64).unwrap();
        assert_eq!(start.date().to_string(), "2025-10-31");
        assert_eq!(end.format(&Rfc3339).unwrap(), "2026-01-01T00:00:00Z");
    }

    #[test]
    fn historical_amount_matches_exactly_without_rounding() {
        let decimal = |raw: &str| Decimal::parse(&raw.parse::<Number>().unwrap()).unwrap();
        assert!(decimal("0.006552701097") == decimal("6.552701097e-3"));
        assert!(decimal("0.0065527010970") == decimal("0.006552701097"));
        assert!(decimal("0.006552701097000000001") != decimal("0.006552701097"));
        assert!(!decimal("1e-400").digits.is_empty());
    }
}
