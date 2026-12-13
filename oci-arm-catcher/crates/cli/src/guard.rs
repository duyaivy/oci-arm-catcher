//! Validate the Free Tier subscription, platform image and tenancy-wide resource usage.

use std::net::Ipv4Addr;

use anyhow::{Context as _, Result, ensure};
use oci_arm_catcher_core::{A1_FLEX, Api as _, Client, LaunchDetails, Plan};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const OCPU: f64 = 2.0;
const MEMORY: f64 = 12.0;
// Oracle's ASEAN price list currently differs from the 200 GB Always Free guide.
const STORAGE: f64 = 100.0;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CostRisk(pub &'static str);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Subscription {
    plan_type: String,
    upgrade_state: Option<String>,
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
            "FREE_TIER/PROMO, tenancy home region. OCI used: {:.2}/2 OCPU, {:.2}/12 GB RAM, {:.2}/100 GB boot + block (catcher ceiling)",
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

fn account_and_domains(client: &Client) -> Result<Vec<String>> {
    ensure!(
        client.home_region()?.as_deref() == Some(client.region()),
        CostRisk("home region could not be verified")
    );
    let subscription: Vec<Subscription> = client.list(
        "subscriptions",
        &format!(
            "/20191001/subscriptions?compartmentId={}&ospHomeRegion={}",
            client.tenancy(),
            client.region()
        ),
    )?;
    match subscription.as_slice() {
        [sub] if sub.plan_type == "FREE_TIER" && sub.upgrade_state.as_deref() == Some("PROMO") => {}
        _ => {
            return Err(CostRisk(
                "OCI has not verified a single non-upgraded Free Tier subscription",
            )
            .into());
        }
    }
    let domains: Vec<_> = client
        .availability_domains()?
        .into_iter()
        .map(|ad| ad.name)
        .collect();
    ensure!(
        !domains.is_empty(),
        CostRisk("OCI did not report the tenancy availability domains")
    );
    Ok(domains)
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
        CostRisk("requested resources exceed the verified Always Free allocation")
    );
    Ok(())
}

pub fn preflight(
    client: &Client,
    d: &LaunchDetails,
    os_version: &str,
    remaining: u64,
) -> Result<Usage> {
    let domains = account_and_domains(client)?;
    ensure!(
        domains.contains(&d.availability_domain),
        "launch availability domain is outside the home region"
    );
    let subnet: Value = client.get(
        "iaas",
        &format!("/20160918/subnets/{}", d.create_vnic_details.subnet_id),
    )?;
    validate_subnet(&subnet, d.create_vnic_details.assign_public_ip)?;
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
                    )? >= requested,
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
    // Once the Free Tier subscription and home region are verified, LaunchInstance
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

/// Report posted costs for the previous two complete UTC days when explicitly enabled.
pub fn costs(client: &Client, now: u64) -> Result<Option<f64>> {
    let end = now / 86400 * 86400;
    let date = |value| -> Result<String> {
        Ok(OffsetDateTime::from_unix_timestamp(value as i64)?.format(&Rfc3339)?)
    };
    let result: Value = client.post(
        "usageapi",
        "/20200107/usage",
        &json!({
            "tenantId": client.tenancy(),
            "granularity": "DAILY",
            "queryType": "COST",
            "timeUsageStarted": date(end.saturating_sub(2 * 86400))?,
            "timeUsageEnded": date(end)?
        }),
        &[],
    )?;
    let Some(items) = result["items"].as_array() else {
        return Ok(None);
    };
    let mut total = 0.0;
    for row in items {
        let Some(amount) = row["computedAmount"].as_f64().filter(|v| v.is_finite()) else {
            return Ok(None);
        };
        if row["currency"] != "USD" {
            return Ok(None);
        }
        total += amount.max(0.0);
    }
    Ok((!items.is_empty()).then_some(total))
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
