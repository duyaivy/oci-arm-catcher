//! OCI request signing over a bounded HTTP transport.

use std::time::{Duration, SystemTime};

use oci_request_signer::signer::Request;
use oci_request_signer::{ApiError, Error, Profile, Result, Signer, encode};
use serde::{Serialize, de::DeserializeOwned};

pub use oci_request_signer::encode as query_value;

/// Loopback endpoint used by recorded demos and integration tests.
pub const ENDPOINT_OVERRIDE_VAR: &str = "OCI_ARM_CATCHER_ENDPOINT";

/// Signed OCI connection. Requests are sent once and redirects are rejected.
pub struct Client {
    signer: Signer,
    agent: ureq::Agent,
    endpoint: Option<String>,
    region: String,
    tenancy: String,
}

/// Connect using a profile and allow only a numeric loopback address for mock endpoints.
pub fn connect(profile: &Profile) -> Result<Client> {
    let endpoint = std::env::var(ENDPOINT_OVERRIDE_VAR).ok();
    if endpoint.as_deref().is_some_and(|url| {
        !url.strip_prefix("http://127.0.0.1:")
            .is_some_and(|port| port.parse::<u16>().is_ok_and(|p| p > 0))
    }) || !profile
        .region
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        || !profile.tenancy.starts_with("ocid1.tenancy.")
        || !profile
            .tenancy
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.')
    {
        return Err(Error::Transport(
            "invalid OCI endpoint, region or tenancy".into(),
        ));
    }
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(25)))
        .user_agent(concat!("oci-arm-catcher/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    Ok(Client {
        signer: Signer::from_profile(profile)?,
        agent,
        endpoint,
        region: profile.region.clone(),
        tenancy: profile.tenancy.clone(),
    })
}

impl Client {
    /// OCI region in the signing profile.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// OCID of the root compartment.
    pub fn tenancy(&self) -> &str {
        &self.tenancy
    }

    /// Signed GET for a JSON document.
    pub fn get<T: DeserializeOwned>(&self, service: &str, path: &str) -> Result<T> {
        self.request(service, path, None, &[])
            .map(|(value, _, _)| value)
    }

    /// Signed POST with a JSON body.
    pub fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        service: &str,
        path: &str,
        body: &B,
        headers: &[(&str, &str)],
    ) -> Result<T> {
        self.post_with_id(service, path, body, headers)
            .map(|(value, _)| value)
    }

    /// A successful POST and its OCI request ID.
    pub fn post_with_id<B: Serialize, T: DeserializeOwned>(
        &self,
        service: &str,
        path: &str,
        body: &B,
        headers: &[(&str, &str)],
    ) -> Result<(T, Option<String>)> {
        let bytes = serde_json::to_vec(body).map_err(|_| invalid_response())?;
        self.request(service, path, Some(&bytes), headers)
            .map(|(value, _, id)| (value, id))
    }

    /// Signed POST for a paginated read-only operation such as RequestSummarizedUsages.
    pub fn post_with_page<B: Serialize, T: DeserializeOwned>(
        &self,
        service: &str,
        path: &str,
        body: &B,
    ) -> Result<(T, Option<String>)> {
        let bytes = serde_json::to_vec(body).map_err(|_| invalid_response())?;
        self.request(service, path, Some(&bytes), &[])
            .map(|(value, page, _)| (value, page))
    }

    /// Signed list, requiring an array or an explicit `items` array and following pagination.
    pub fn list<T: DeserializeOwned>(&self, service: &str, path: &str) -> Result<Vec<T>> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Page<T> {
            Array(Vec<T>),
            Object { items: Vec<T> },
        }
        let mut all = Vec::new();
        let mut page = path.to_owned();
        let mut seen = std::collections::HashSet::new();
        loop {
            let (body, next, _) = self.request::<Page<T>>(service, &page, None, &[])?;
            all.extend(match body {
                Page::Array(items) | Page::Object { items } => items,
            });
            let Some(next) = next else { return Ok(all) };
            if !seen.insert(next.clone()) || seen.len() > 100 {
                return Err(invalid_response());
            }
            let sep = if path.contains('?') { '&' } else { '?' };
            page = format!("{path}{sep}page={}", encode(&next));
        }
    }

    fn request<T: DeserializeOwned>(
        &self,
        service: &str,
        path: &str,
        body: Option<&[u8]>,
        extra: &[(&str, &str)],
    ) -> Result<(T, Option<String>, Option<String>)> {
        let host = self.endpoint.as_ref().map_or_else(
            || match service {
                "limits" | "usageapi" => format!("{service}.{}.oci.oraclecloud.com", self.region),
                "subscriptions" => format!("osp-oci-integ.osp.{}.oci.oraclecloud.com", self.region),
                _ => format!("{service}.{}.oraclecloud.com", self.region),
            },
            |url| url.trim_start_matches("http://").to_owned(),
        );
        let scheme = if self.endpoint.is_some() {
            "http"
        } else {
            "https"
        };
        let url = format!("{scheme}://{host}{path}");
        let date = httpdate::fmt_http_date(SystemTime::now());
        let headers = self.signer.sign(&Request {
            method: if body.is_some() { "post" } else { "get" },
            host: &host,
            path_and_query: path,
            date: &date,
            body,
        });
        let headers = headers
            .iter()
            .filter(|(name, _)| *name != "content-length")
            .map(|(name, value)| (*name, value.as_str()))
            .chain(extra.iter().copied())
            .chain([("date", date.as_str()), ("host", host.as_str())]);
        let mut response = if let Some(body) = body {
            headers
                .fold(self.agent.post(&url), |req, (k, v)| req.header(k, v))
                .send(body)
        } else {
            headers
                .fold(self.agent.get(&url), |req, (k, v)| req.header(k, v))
                .call()
        }
        .map_err(|_| Error::Transport("OCI connection, TLS or HTTP request failed".into()))?;
        let status = response.status().as_u16();
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let request_id = header("opc-request-id");
        let page = header("opc-next-page");
        let retry_after =
            header("retry-after").and_then(|value| retry_after(&value, SystemTime::now()));
        #[derive(serde::Deserialize)]
        struct Fault {
            code: String,
            message: String,
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_to_vec();
        if !(200..300).contains(&status) {
            let fault = bytes
                .ok()
                .and_then(|body| serde_json::from_slice::<Fault>(&body).ok());
            let (code, message) = fault.map_or_else(
                || (format!("Http{status}"), String::new()),
                |f| (f.code, f.message),
            );
            let mut error = ApiError::new(status, code, message);
            error.request_id = request_id;
            error.retry_after = retry_after;
            return Err(error.into());
        }
        let body = serde_json::from_slice(&bytes.map_err(|_| invalid_response())?)
            .map_err(|_| invalid_response())?;
        Ok((body, page, request_id))
    }
}

fn invalid_response() -> Error {
    Error::Transport("invalid or incomplete OCI response".into())
}

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    value
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            let date = httpdate::parse_http_date(value).ok()?;
            Some(date.duration_since(now).unwrap_or_default())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_supports_seconds_and_http_dates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        assert_eq!(retry_after("3600", now), Some(Duration::from_secs(3600)));
        let date = httpdate::fmt_http_date(now + Duration::from_secs(7200));
        assert_eq!(retry_after(&date, now), Some(Duration::from_secs(7200)));
        assert_eq!(retry_after("invalid", now), None);
    }
}
