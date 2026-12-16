//! Terminal output shared by interactive checks and the service.

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct OciOperation(pub &'static str);

pub fn report_error(error: &anyhow::Error) {
    eprintln!("error: {}", safe_error(error));
}

pub fn safe_error(error: &anyhow::Error) -> String {
    if let Some(oci_error) = error.downcast_ref::<oci_arm_catcher_core::Error>() {
        let detail = match oci_error {
            oci_arm_catcher_core::Error::Api(api) => format!(
                "http={} code={}{} opc_request_id={}",
                api.status,
                identifier(&api.code),
                match oci_arm_catcher_core::catcher::classify(oci_error) {
                    Some(oci_arm_catcher_core::RetryReason::OutOfCapacity) =>
                        " message=Out of host capacity.",
                    _ => "",
                },
                identifier(api.request_id.as_deref().unwrap_or("-"))
            ),
            _ => "OCI transport, signing or response validation failed".into(),
        };
        let operation = error.downcast_ref::<OciOperation>();
        let reason = error.downcast_ref::<crate::guard::CostRisk>();
        return match (operation, reason) {
            (Some(op), Some(reason)) => format!("operation={op} {detail} ({reason})"),
            (Some(op), None) => format!("operation={op} {detail}"),
            (None, Some(reason)) => format!("{reason} ({detail})"),
            (None, None) => detail,
        };
    }
    error.to_string()
}

pub fn identifier(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._-/".contains(*c))
        .take(200)
        .collect()
}
