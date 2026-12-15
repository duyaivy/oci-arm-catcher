//! Validate the OCI subscription, platform image and tenancy-wide Always Free usage.

use std::collections::HashSet;
use std::net::Ipv4Addr;

use anyhow::{Context as _, Result, ensure};
use oci_arm_catcher_core::{A1_FLEX, Api as _, Client, LaunchDetails, Plan};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const OCPU: f64 = 2.0;
const MEMORY: f64 = 12.0;
// Keep the catcher's existing ceiling below the 200 GB in Oracle's Always Free guide.
const STORAGE: f64 = 100.0;
pub const COST_WINDOW: &str = "completed UTC days this month, with at least three days of lookback";

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CostRisk(pub &'static str);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscriptionSummary {
    plan_type: String,
    upgrade_state: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Subscription {
    FreeTier,
    Payg,
}

impl Subscription {
    pub fn label(self) -> &'static str {
        match self {
            Self::FreeTier => "FREE_TIER/PROMO",
            Self::Payg => "PAYG/UPGRADED",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Availability {
    used: Option<u64>,
    available: Option<u64>,
    fractional_usage: Option<f64>,
    fractional_availability: Option<f64>,
}

#[derive(Default)]
pub struct Usage {
    pub ocpus: f64,
    pub memory: f64,
    pub volumes: f64,
}

impl Usage {
    pub fn describe(&self) -> String {
        format!(
            "Home-region tenancy usage: {:.2}/2 OCPU, {:.2}/12 GB RAM, {:.2}/100 GB boot + block (catcher ceilings)",
            self.ocpus, self.memory, self.volumes
        )
    }
}

pub fn validate_request(plan: &Plan, count: u64) -> Result<()> {
    let d = &plan.details;
    ensure!(d.shape == A1_FLEX, CostRisk("only A1 Flex is allowed"));
    ensure!(
        count > 0 && d.shape_config.ocpus.fract() == 0.0,
        CostRisk("positive count and whole A1 OCPUs required")
    );
    ensure!(
        d.shape_config.memory_in_gbs >= 1.0
            && d.shape_config.memory_in_gbs <= d.shape_config.ocpus * 64.0,
        CostRisk("memory does not meet A1 shape bounds")
    );
    let count = count as f64;
    check_limits(&Usage::default(), d, count)?;
    ensure!(
        valid_ocid(&d.compartment_id, "compartment") || valid_ocid(&d.compartment_id, "tenancy"),
        "invalid compartment OCID"
    );
    ensure!(
        valid_ocid(&d.create_vnic_details.subnet_id, "subnet")
            && valid_ocid(&d.source_details.image_id, "image"),
        "invalid subnet or image OCID"
    );
    ensure!(
        !d.display_name.is_empty()
            && d.display_name.len() <= 240
            && !d.display_name.chars().any(char::is_control),
        "invalid display name"
    );
    Ok(())
}

pub fn valid_ocid(value: &str, kind: &str) -> bool {
    value.starts_with(&format!("ocid1.{kind}."))
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

pub fn subscription(client: &Client) -> Result<Subscription> {
    ensure!(
        client.home_region()?.as_deref() == Some(client.region()),
        CostRisk("home region could not be verified")
    );
    let subscriptions: Vec<SubscriptionSummary> = client.list(
        "subscriptions",
        &format!(
            "/20191001/subscriptions?compartmentId={}&ospHomeRegion={}",
            client.tenancy(),
            client.region()
        ),
    )?;
    // OSP Gateway SubscriptionSummary (20191001), not the Organizations API.
    // https://docs.oracle.com/en-us/iaas/tools/python/latest/api/osp_gateway/models/oci.osp_gateway.models.SubscriptionSummary.html
    if let [sub] = subscriptions.as_slice() {
        match (sub.plan_type.as_str(), sub.upgrade_state.as_deref()) {
            ("FREE_TIER", Some("PROMO")) => return Ok(Subscription::FreeTier),
            ("PAYG", Some("UPGRADED")) => return Ok(Subscription::Payg),
            _ => {}
        }
    }
    Err(
        CostRisk("OCI must report one verified FREE_TIER/PROMO or PAYG/UPGRADED subscription")
            .into(),
    )
}

fn limit(
    client: &Client,
    compartment: &str,
    ad: &str,
    service: &str,
    name: &str,
) -> Result<Availability> {
    use oci_arm_catcher_core::client::query_value;
    Ok(client.get("limits", &format!(
        "/20190729/services/{service}/limits/{name}/resourceAvailability?compartmentId={compartment}&availabilityDomain={}",
        query_value(ad)
    ))?)
}

fn finite(value: Option<f64>) -> Result<f64> {
    value
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| CostRisk("Oracle did not report usable resource limit data").into())
}

fn check_limits(usage: &Usage, d: &LaunchDetails, count: f64) -> Result<()> {
    ensure!(
        usage.ocpus + f64::from(d.shape_config.ocpus) * count <= OCPU
            && usage.memory + f64::from(d.shape_config.memory_in_gbs) * count <= MEMORY
            && usage.volumes
                + d.source_details.boot_volume_size_in_gbs.unwrap_or(50) as f64 * count
                <= STORAGE,
        CostRisk(
            "requested resources exceed the tenancy ceiling of 2 OCPU, 12 GB RAM or 100 GB boot + block"
        )
    );
    Ok(())
}

pub fn preflight(
    client: &Client,
    d: &LaunchDetails,
    os_version: &str,
    remaining: u64,
) -> Result<Usage> {
    let domains: Vec<_> = client
        .availability_domains()?
        .into_iter()
        .map(|ad| ad.name)
        .collect();
    ensure!(
        domains.contains(&d.availability_domain),
        CostRisk("launch availability domain could not be verified in the home region")
    );
    let subnet: Value = client.get(
        "iaas",
        &format!("/20160918/subnets/{}", d.create_vnic_details.subnet_id),
    )?;
    validate_subnet(&subnet, d.create_vnic_details.assign_public_ip)?;
    let subnet_ad = &subnet["availabilityDomain"];
    ensure!(
        subnet_ad.is_null() || subnet_ad == &d.availability_domain,
        CostRisk("configured subnet is outside the launch availability domain")
    );
    let image: Value = client.get(
        "iaas",
        &format!("/20160918/images/{}", d.source_details.image_id),
    )?;
    ensure!(
        platform_image(
            &image,
            os_version,
            d.source_details.boot_volume_size_in_gbs.unwrap_or(50)
        ),
        CostRisk("allowlisted OCI Ubuntu ARM platform image and boot size could not be verified")
    );
    let _: Value = client.get(
        "iaas",
        &format!(
            "/20160918/images/{}/shapes/{A1_FLEX}",
            d.source_details.image_id
        ),
    )?;

    let mut usage = Usage::default();
    for (service, name, requested, ceiling) in [
        (
            "compute",
            "standard-a1-core-count",
            f64::from(d.shape_config.ocpus),
            &mut usage.ocpus,
        ),
        (
            "compute",
            "standard-a1-memory-count",
            f64::from(d.shape_config.memory_in_gbs),
            &mut usage.memory,
        ),
        (
            "block-storage",
            "total-storage-gb",
            d.source_details.boot_volume_size_in_gbs.unwrap_or(50) as f64,
            &mut usage.volumes,
        ),
    ] {
        for ad in &domains {
            let root = limit(client, client.tenancy(), ad, service, name)?;
            *ceiling += finite(root.fractional_usage.or(root.used.map(|u| u as f64)))?;
            if ad == &d.availability_domain {
                let target = if d.compartment_id == client.tenancy() {
                    root
                } else {
                    limit(client, &d.compartment_id, ad, service, name)?
                };
                ensure!(
                    finite(
                        target
                            .fractional_availability
                            .or(target.available.map(|u| u as f64))
                    )? >= if remaining == 0 { 0.0 } else { requested },
                    CostRisk("requested resources exceed the target compartment or AD quota")
                );
            }
        }
    }
    check_limits(&usage, d, remaining as f64)?;
    Ok(usage)
}

fn validate_subnet(subnet: &Value, public: bool) -> Result<()> {
    ensure!(
        subnet["lifecycleState"] == "AVAILABLE",
        CostRisk("could not verify the configured subnet is available")
    );
    let prohibits_public_ip = subnet["prohibitPublicIpOnVnic"]
        .as_bool()
        .context(CostRisk(
            "could not verify the configured subnet's public IP policy",
        ))?;
    if public {
        ensure!(
            !prohibits_public_ip
                && matches!(
                    subnet["prohibitInternetIngress"],
                    Value::Null | Value::Bool(false)
                ),
            CostRisk("configured subnet does not permit a public IPv4 address")
        );
        ensure!(
            is_ipv4_cidr(&subnet["cidrBlock"])
                || subnet["ipv4CidrBlocks"]
                    .as_array()
                    .is_some_and(|blocks| { blocks.iter().any(is_ipv4_cidr) }),
            CostRisk("could not verify the configured subnet has an IPv4 CIDR")
        );
    }
    // Once the subscription and home region are verified, LaunchInstance
    // can attach one Oracle-provided ephemeral public IPv4 on the primary VNIC.
    // Oracle documents no separate address charge. Egress has its own allowance.
    // https://docs.oracle.com/en-us/iaas/Content/Network/Tasks/assign-public-ip-instance-launch.htm
    // https://blogs.oracle.com/developers/setting-up-a-virtual-cloud-network-vcn-in-oci
    Ok(())
}

fn is_ipv4_cidr(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|cidr| cidr.split_once('/'))
        .is_some_and(|(addr, prefix)| {
            addr.parse::<Ipv4Addr>().is_ok() && prefix.parse::<u8>().is_ok_and(|p| p <= 32)
        })
}

fn platform_image(image: &Value, os_version: &str, boot_gb: u64) -> bool {
    matches!(os_version, "22.04" | "24.04")
        && image["lifecycleState"] == "AVAILABLE"
        && image["baseImageId"].is_null()
        && image["compartmentId"].is_null()
        && image["listingType"].as_str().is_none_or(|v| v == "NONE")
        && image["operatingSystem"] == "Canonical Ubuntu"
        && image["operatingSystemVersion"] == os_version
        && image["displayName"].as_str().is_some_and(|name| {
            name.starts_with(&format!("Canonical-Ubuntu-{os_version}-aarch64-"))
                || name.starts_with(&format!("Canonical-Ubuntu-{os_version}-Minimal-aarch64-"))
        })
        && image["sizeInMBs"]
            .as_u64()
            .is_some_and(|size| size != 0 && size <= boot_gb * 1024)
}

/// Return one positive actual USD cost, or zero after verifying all returned cost rows.
pub fn costs(client: &Client, now: u64) -> Result<Option<f64>> {
    let end = OffsetDateTime::from_unix_timestamp(i64::try_from(now)?)?
        .replace_time(time::Time::MIDNIGHT);
    let month = end.replace_day(1)?;
    let start = month.min(end - time::Duration::days(3));
    let body = json!({
        "tenantId": client.tenancy(),
        "granularity": "DAILY",
        "queryType": "COST",
        "groupBy": ["skuPartNumber", "currency"],
        "timeUsageStarted": start.format(&Rfc3339)?,
        "timeUsageEnded": end.format(&Rfc3339)?
    });
    let base = "/20200107/usage";
    let mut path = base.to_owned();
    let mut seen = HashSet::new();
    let mut has_zero = false;
    let mut incomplete = false;
    loop {
        let (result, next): (Value, _) = client.post_with_page("usageapi", &path, &body)?;
        if let Some(items) = result["items"].as_array() {
            for row in items {
                if row["currency"] != "USD"
                    || !matches!(row["isForecast"], Value::Null | Value::Bool(false))
                {
                    incomplete = true;
                    continue;
                }
                match row["computedAmount"].as_f64().filter(|v| v.is_finite()) {
                    Some(amount) if amount > 0.0 => return Ok(Some(amount)),
                    Some(amount) => has_zero |= amount == 0.0,
                    None => incomplete = true,
                }
            }
        } else {
            incomplete = true;
        }
        let Some(next) = next else {
            return Ok((has_zero && !incomplete).then_some(0.0));
        };
        ensure!(
            seen.insert(next.clone()) && seen.len() <= 100,
            CostRisk("OCI billing pagination could not be verified")
        );
        path = format!(
            "{base}?page={}",
            oci_arm_catcher_core::client::query_value(&next)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_usage_or_cost_is_not_zero() {
        assert!(finite(None).is_err());
        assert!(finite(Some(f64::NAN)).is_err());
    }

    #[test]
    fn custom_image_is_rejected() {
        assert!(!platform_image(
            &json!({"compartmentId": "custom"}),
            "24.04",
            50
        ));
    }

    #[test]
    fn public_ip_requires_an_available_subnet_with_ipv4_and_public_ip_support() {
        for (subnet, passes) in [
            (
                json!({"lifecycleState":"AVAILABLE","prohibitPublicIpOnVnic":false,"cidrBlock":"10.0.0.0/24"}),
                true,
            ),
            (
                json!({"lifecycleState":"AVAILABLE","prohibitPublicIpOnVnic":false,"ipv4CidrBlocks":["10.0.0.0/24"]}),
                true,
            ),
            (
                json!({"lifecycleState":"AVAILABLE","prohibitPublicIpOnVnic":false,"ipv6CidrBlock":"2001:db8::/64"}),
                false,
            ),
            (
                json!({"lifecycleState":"AVAILABLE","prohibitPublicIpOnVnic":false,"prohibitInternetIngress":true,"cidrBlock":"10.0.0.0/24"}),
                false,
            ),
            (
                json!({"lifecycleState":"UPDATING","prohibitPublicIpOnVnic":false,"cidrBlock":"10.0.0.0/24"}),
                false,
            ),
        ] {
            assert_eq!(validate_subnet(&subnet, true).is_ok(), passes, "{subnet}");
        }
    }
}
