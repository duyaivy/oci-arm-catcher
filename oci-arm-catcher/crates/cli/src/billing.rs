//! Read-only OCI Cost Analysis with a fixed, explicitly approved historical baseline.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context as _, Result, ensure};
use oci_arm_catcher_core::{Client, client::query_value};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};
use time::{
    Date, Duration, OffsetDateTime, Time, UtcOffset,
    format_description::well_known::{Iso8601, Rfc3339},
};

use crate::guard::{CostRisk, valid_ocid};
use crate::settings::{EnvFile, pick};
use crate::state::{sha256_hex, timestamp};
use crate::ui::{OciOperation, identifier};

const OPERATION: &str = "UsageApi.RequestSummarizedUsages";
const WINDOW: &str = "completed UTC days this month, with at least three days of lookback";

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

#[derive(Deserialize, Serialize)]
pub struct Sample {
    currency: String,
    approved_rows: usize,
    charge: Option<Charge>,
}

#[derive(Deserialize, Serialize)]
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
        format!("{observation}. Sample taken {} ({WINDOW})", timestamp(time))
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
        let end =
            OffsetDateTime::from_unix_timestamp(i64::try_from(now)?)?.replace_time(Time::MIDNIGHT);
        let month = end.replace_day(1)?;
        let start = month.min(end - Duration::days(3));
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
        let mut has_zero = false;
        let mut invalid = None;
        loop {
            let (result, next): (Value, _) = client
                .post_with_page("usageapi", &path, &body)
                .context(OciOperation(OPERATION))?;
            if let Some(items) = result["items"].as_array() {
                for row in items {
                    if row["currency"] != self.currency {
                        let actual = row["currency"].as_str().map(identifier);
                        invalid = Some(match actual {
                            Some(currency) => format!("unexpected currency {currency}"),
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
                    if decimal.digits.is_empty() {
                        has_zero = true;
                        continue;
                    }
                    if decimal.negative {
                        continue;
                    }
                    if let Some(key) = cost_key(row, start, end)
                        && self.approved.get(&key) == Some(&decimal)
                        && matched.insert(key)
                    {
                        continue;
                    }
                    return Ok(Sample {
                        currency: self.currency.clone(),
                        approved_rows: matched.len(),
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
        if let Some(reason) = invalid {
            return Err(
                anyhow::Error::new(CostRisk("OCI cost data could not be verified")).context(
                    format!("{OPERATION}: {reason} (expected {})", self.currency),
                ),
            );
        }
        ensure!(
            has_zero || !matched.is_empty(),
            CostRisk("UsageApi.RequestSummarizedUsages returned no usable actual cost rows")
        );
        Ok(Sample {
            currency: self.currency.clone(),
            approved_rows: matched.len(),
            charge: None,
        })
    }
}

fn row_utc(row: &Value, key: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(row[key].as_str()?, &Rfc3339)
        .ok()
        .map(|time| time.to_offset(UtcOffset::UTC))
}

fn cost_key(row: &Value, start: OffsetDateTime, end: OffsetDateTime) -> Option<CostKey> {
    let day = row_utc(row, "timeUsageStarted")?;
    if day < start
        || day >= end
        || day.time() != Time::MIDNIGHT
        || day + Duration::DAY != row_utc(row, "timeUsageEnded")?
    {
        return None;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_amount_matches_exactly_without_rounding() {
        let decimal = |raw: &str| Decimal::parse(&raw.parse::<Number>().unwrap()).unwrap();
        assert!(decimal("0.006552701097") == decimal("6.552701097e-3"));
        assert!(decimal("0.0065527010970") == decimal("0.006552701097"));
        assert!(decimal("0.006552701097000000001") != decimal("0.006552701097"));
        assert!(!decimal("1e-400").digits.is_empty());
    }
}
