//! Terminal output shared by interactive checks and the service.

pub fn report_error(error: &anyhow::Error) {
    eprintln!("error: {}", safe_error(error));
}

pub fn safe_error(error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<oci_arm_catcher_core::Error>() {
        return match error {
            oci_arm_catcher_core::Error::Api(api) => format!(
                "http={} code={} opc_request_id={}",
                api.status,
                identifier(&api.code),
                identifier(api.request_id.as_deref().unwrap_or("-"))
            ),
            _ => "OCI transport, signing or response validation failed".into(),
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
