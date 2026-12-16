//! Validate the OCI subscription, platform image and tenancy-wide Always Free usage.

use std::net::Ipv4Addr;

use anyhow::{Context as _, Result, ensure};
use oci_arm_catcher_core::{A1_FLEX, Api as _, Client, LaunchDetails, Plan};
use serde::Deserialize;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::settings::{EnvFile, pick};
use crate::ui::OciOperation;

const OCPU: f64 = 2.0;
const MEMORY: f64 = 12.0;
// Keep the catcher's existing ceiling below the 200 GB in Oracle's Always Free guide.
const STORAGE: f64 = 100.0;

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
    ManualPayg,
}

impl Subscription {
    pub fn label(self) -> &'static str {
        match self {
            Self::FreeTier => "FREE_TIER/PROMO",
            Self::Payg => "PAYG/UPGRADED",
            Self::ManualPayg => "PAYG (manual attestation)",
        }
    }

    pub fn requires_billing(self) -> bool {
        matches!(self, Self::Payg | Self::ManualPayg)
    }
}

pub struct PaygAttestation {
    tenancy: String,
    home_region: String,
    verified_at: OffsetDateTime,
    expires_at: OffsetDateTime,
}

impl PaygAttestation {
    pub fn load(file: &EnvFile) -> Result<Option<Self>> {
        let mode: Option<String> = pick(None, file, "SUBSCRIPTION_VERIFICATION")?;
        match mode.as_deref() {
            None | Some("osp") => return Ok(None),
            Some("manual-payg") => {}
            _ => anyhow::bail!("SUBSCRIPTION_VERIFICATION must be osp or manual-payg"),
        }
        let required = |key| -> Result<String> {
            pick(None, file, key)?.with_context(|| format!("{key} is required in manual-payg mode"))
        };
        let datetime = |key| -> Result<OffsetDateTime> {
            OffsetDateTime::parse(&required(key)?, &Rfc3339)
                .with_context(|| format!("{key} must be an RFC3339 timestamp"))
        };
        Ok(Some(Self {
            tenancy: required("PAYG_VERIFIED_TENANCY")?,
            home_region: required("PAYG_VERIFIED_HOME_REGION")?,
            verified_at: datetime("PAYG_VERIFIED_AT")?,
            expires_at: datetime("PAYG_VERIFIED_UNTIL")?,
        }))
    }

    pub fn verify_time(&self, now: u64) -> Result<()> {
        let now = OffsetDateTime::from_unix_timestamp(i64::try_from(now)?)?;
        ensure!(
            self.verified_at <= now && now < self.expires_at,
            CostRisk("manual PAYG attestation is expired or outside its verification period")
        );
        Ok(())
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

#[derive(Clone, Copy, Default, Deserialize, serde::Serialize)]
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
    check_limits(Usage::default(), launch_resources(d, count))?;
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

pub fn subscription(
    client: &Client,
    attestation: Option<&PaygAttestation>,
    now: u64,
) -> Result<Subscription> {
    ensure!(
        client
            .home_region()
            .context(OciOperation("Identity.ListRegionSubscriptions"))?
            .as_deref()
            == Some(client.region()),
        CostRisk("Identity.ListRegionSubscriptions did not verify the selected home region")
    );
    if let Some(attestation) = attestation {
        ensure!(
            attestation.tenancy == client.tenancy() && attestation.home_region == client.region(),
            CostRisk("manual PAYG attestation does not match the verified tenancy and home region")
        );
        attestation.verify_time(now)?;
        return Ok(Subscription::ManualPayg);
    }
    let subscriptions: Vec<SubscriptionSummary> = client
        .list(
            "subscriptions",
            &format!(
                "/20191001/subscriptions?compartmentId={}&ospHomeRegion={}",
                client.tenancy(),
                client.region()
            ),
        )
        .context(OciOperation("OSP.ListSubscriptions"))?;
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
        CostRisk("OSP.ListSubscriptions must report one verified FREE_TIER/PROMO or PAYG/UPGRADED subscription")
            .into(),
    )
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
enum Scope {
    #[serde(rename = "AD")]
    Ad,
    #[serde(rename = "REGION")]
    Region,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Definition {
    name: String,
    scope_type: Scope,
}

fn definitions(client: &Client, service: &str) -> Result<Vec<Definition>> {
    client
        .list(
            "limits",
            &format!(
                "/20190729/limitDefinitions?compartmentId={}&serviceName={service}",
                client.tenancy()
            ),
        )
        .context(OciOperation("Limits.ListLimitDefinitions"))
}

fn scope(definitions: &[Definition], name: &str) -> Result<Scope> {
    let mut matching = definitions
        .iter()
        .filter(|definition| definition.name == name);
    let first = matching
        .next()
        .context(CostRisk("applicable quota definition is missing"))?;
    ensure!(
        matching.next().is_none(),
        CostRisk("quota definition is ambiguous")
    );
    Ok(first.scope_type)
}

fn limit(
    client: &Client,
    compartment: &str,
    ad: Option<&str>,
    service: &str,
    name: &str,
) -> Result<(f64, f64)> {
    use oci_arm_catcher_core::client::query_value;
    let mut path = format!(
        "/20190729/services/{service}/limits/{name}/resourceAvailability?compartmentId={compartment}"
    );
    if let Some(ad) = ad {
        path.push_str(&format!("&availabilityDomain={}", query_value(ad)));
    }
    let observed: Availability = client
        .get("limits", &path)
        .context(OciOperation("Limits.GetResourceAvailability"))?;
    Ok((
        finite(
            observed
                .fractional_usage
                .or(observed.used.map(|u| u as f64)),
        )?,
        finite(
            observed
                .fractional_availability
                .or(observed.available.map(|u| u as f64)),
        )?,
    ))
}

fn finite(value: Option<f64>) -> Result<f64> {
    value.filter(|v| v.is_finite() && *v >= 0.0).ok_or_else(|| {
        CostRisk("Limits.GetResourceAvailability did not report usable resource data").into()
    })
}

impl Usage {
    pub fn plus(self, rhs: Self) -> Self {
        Self {
            ocpus: self.ocpus + rhs.ocpus,
            memory: self.memory + rhs.memory,
            volumes: self.volumes + rhs.volumes,
        }
    }

    pub fn includes(self, rhs: Self) -> bool {
        self.ocpus >= rhs.ocpus && self.memory >= rhs.memory && self.volumes >= rhs.volumes
    }
}

fn check_limits(usage: Usage, delta: Usage) -> Result<()> {
    ensure!(
        (Usage {
            ocpus: OCPU,
            memory: MEMORY,
            volumes: STORAGE
        })
        .includes(usage.plus(delta)),
        CostRisk(
            "requested resources exceed the tenancy ceiling of 2 OCPU, 12 GB RAM or 100 GB boot + block"
        )
    );
    Ok(())
}

pub fn launch_resources(d: &LaunchDetails, count: f64) -> Usage {
    Usage {
        ocpus: f64::from(d.shape_config.ocpus) * count,
        memory: f64::from(d.shape_config.memory_in_gbs) * count,
        volumes: d.source_details.boot_volume_size_in_gbs.unwrap_or(50) as f64 * count,
    }
}

pub fn domains(client: &Client) -> Result<Vec<String>> {
    let domains: Vec<_> = client
        .availability_domains()
        .context(OciOperation("Identity.ListAvailabilityDomains"))?
        .into_iter()
        .map(|ad| ad.name)
        .collect();
    ensure!(
        !domains.is_empty()
            && domains.iter().all(|ad| !ad.is_empty())
            && domains
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                == domains.len(),
        CostRisk("home-region availability domains could not be verified")
    );
    Ok(domains)
}

pub fn verify_compartment(client: &Client, compartment: &str) -> Result<()> {
    if compartment == client.tenancy() {
        return Ok(());
    }
    ensure!(
        valid_ocid(compartment, "compartment"),
        CostRisk("compartment is outside the signing tenancy")
    );
    let active: Vec<Value> = client.list("identity", &format!(
        "/20160918/compartments?compartmentId={}&compartmentIdInSubtree=true&accessLevel=ACCESSIBLE&lifecycleState=ACTIVE",
        client.tenancy()
    )).context(OciOperation("Identity.ListCompartments"))?;
    ensure!(
        active
            .iter()
            .any(|entry| entry["id"] == compartment && entry["lifecycleState"] == "ACTIVE"),
        CostRisk("target compartment was not verified in the signing tenancy")
    );
    Ok(())
}

pub fn resources(
    client: &Client,
    compartment: &str,
    ad: Option<&str>,
    requested: Usage,
    existing: Usage,
) -> Result<Usage> {
    verify_compartment(client, compartment)?;
    let domains = domains(client)?;
    ensure!(
        ad.is_none_or(|ad| domains.iter().any(|name| name == ad)),
        CostRisk("target availability domain could not be verified in the home region")
    );
    let compute = definitions(client, "compute")?;
    let storage = definitions(client, "block-storage")?;
    let storage_scope = scope(&storage, "total-storage-gb")?;
    ensure!(
        storage_scope != Scope::Other,
        CostRisk("unsupported storage quota scope")
    );
    let mut usage = Usage::default();
    for (service, name, regional, kind, delta, current, total) in [
        (
            "compute",
            "standard-a1-core-count",
            Some("standard-a1-core-regional-count"),
            Scope::Ad,
            requested.ocpus,
            existing.ocpus,
            &mut usage.ocpus,
        ),
        (
            "compute",
            "standard-a1-memory-count",
            Some("standard-a1-memory-regional-count"),
            Scope::Ad,
            requested.memory,
            existing.memory,
            &mut usage.memory,
        ),
        (
            "block-storage",
            "total-storage-gb",
            None,
            storage_scope,
            requested.volumes,
            existing.volumes,
            &mut usage.volumes,
        ),
    ] {
        if regional.is_some() {
            ensure!(
                scope(&compute, name)? == kind,
                CostRisk("unexpected A1 quota scope")
            );
        }
        if kind == Scope::Ad {
            for domain in &domains {
                let root = limit(client, client.tenancy(), Some(domain), service, name)?;
                *total += root.0;
                if ad == Some(domain) {
                    check_availability(
                        client,
                        compartment,
                        Some(domain),
                        service,
                        name,
                        root,
                        delta,
                        current,
                    )?;
                }
            }
        } else {
            let root = limit(client, client.tenancy(), None, service, name)?;
            *total = root.0;
            check_availability(
                client,
                compartment,
                None,
                service,
                name,
                root,
                delta,
                current,
            )?;
        }
        if let Some(regional) = regional {
            ensure!(
                scope(&compute, regional)? == Scope::Region,
                CostRisk("unexpected regional A1 quota scope")
            );
            let root = limit(client, client.tenancy(), None, service, regional)?;
            ensure!(
                (root.0 - *total).abs() < 1e-8,
                CostRisk("regional and AD A1 usage disagree")
            );
            check_availability(
                client,
                compartment,
                None,
                service,
                regional,
                root,
                delta,
                current,
            )?;
        }
    }
    check_limits(usage, requested)?;
    Ok(usage)
}

#[allow(clippy::too_many_arguments)]
fn check_availability(
    client: &Client,
    compartment: &str,
    ad: Option<&str>,
    service: &str,
    name: &str,
    root: (f64, f64),
    delta: f64,
    existing: f64,
) -> Result<()> {
    let target = if compartment == client.tenancy() {
        root
    } else {
        limit(client, compartment, ad, service, name)?
    };
    ensure!(
        root.0 >= target.0 && target.0 >= existing,
        CostRisk(
            "tenancy and compartment quota usage cannot be reconciled with the selected instance"
        )
    );
    if root.1.min(target.1) < delta {
        return Err(
            anyhow::Error::new(CostRisk("requested resources exceed available OCI quota")).context(
                format!("Limits.GetResourceAvailability: {name} available is below {delta}"),
            ),
        );
    }
    Ok(())
}

pub fn preflight(
    client: &Client,
    d: &LaunchDetails,
    os_version: &str,
    remaining: u64,
) -> Result<Usage> {
    let subnet: Value = client
        .get(
            "iaas",
            &format!("/20160918/subnets/{}", d.create_vnic_details.subnet_id),
        )
        .context(OciOperation("Networking.GetSubnet"))?;
    validate_subnet(&subnet, d.create_vnic_details.assign_public_ip)?;
    let subnet_ad = &subnet["availabilityDomain"];
    ensure!(
        subnet_ad.is_null() || subnet_ad == &d.availability_domain,
        CostRisk("configured subnet is outside the launch availability domain")
    );
    let image: Value = client
        .get(
            "iaas",
            &format!("/20160918/images/{}", d.source_details.image_id),
        )
        .context(OciOperation("Compute.GetImage"))?;
    ensure!(
        platform_image(
            &image,
            os_version,
            d.source_details.boot_volume_size_in_gbs.unwrap_or(50)
        ),
        CostRisk("allowlisted OCI Ubuntu ARM platform image and boot size could not be verified")
    );
    let _: Value = client
        .get(
            "iaas",
            &format!(
                "/20160918/images/{}/shapes/{A1_FLEX}",
                d.source_details.image_id
            ),
        )
        .context(OciOperation("Compute.GetImageShapeCompatibilityEntry"))?;

    resources(
        client,
        &d.compartment_id,
        Some(&d.availability_domain),
        launch_resources(d, remaining as f64),
        Usage::default(),
    )
}

pub fn boot_volume(
    client: &Client,
    compartment: &str,
    ad: &str,
    id: &str,
) -> Result<(String, u64)> {
    use oci_arm_catcher_core::client::query_value;
    let attachments: Vec<Value> = client.list("iaas", &format!(
        "/20160918/bootVolumeAttachments?compartmentId={compartment}&availabilityDomain={}&instanceId={id}",
        query_value(ad)
    )).context(OciOperation("Compute.ListBootVolumeAttachments"))?;
    let mut attached = attachments
        .iter()
        .filter(|item| item["lifecycleState"] == "ATTACHED");
    let boot = attached
        .next()
        .and_then(|item| item["bootVolumeId"].as_str())
        .filter(|id| valid_ocid(id, "bootvolume"))
        .context("RUNNING instance did not report an attached boot volume")?;
    ensure!(
        attached.next().is_none(),
        "instance reported multiple attached boot volumes"
    );
    let volume: Value = client
        .get("iaas", &format!("/20160918/bootVolumes/{boot}"))
        .context(OciOperation("Blockstorage.GetBootVolume"))?;
    let size = volume["sizeInGBs"]
        .as_u64()
        .filter(|size| *size > 0)
        .context("could not verify actual boot volume size")?;
    ensure!(
        volume["vpusPerGB"] == 10 && !matches!(volume["isAutoTuneEnabled"], Value::Bool(true)),
        CostRisk("could not verify Balanced 10 VPU/GB boot storage")
    );
    Ok((boot.into(), size))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
