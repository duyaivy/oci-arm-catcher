//! Streamable HTTP MCP client and an independent persistent notification worker.

use std::ffi::OsStr;
use std::io::{BufReader, ErrorKind};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hunt::log;
use crate::settings::{EnvFile, pick};
use crate::state::{self, Notice};

const ENDPOINT: &str = "https://github-discord-notify-bot.onrender.com/mcp";
const VERSION: &str = "2025-11-25";
const TOKEN_PLACEHOLDER: &str = "TOKEN_CUA_THAY";
// Discord Notify uses JavaScript numbers for SQLite job IDs.
const MAX_JOB_ID: u64 = (1 << 53) - 1;

struct Mcp {
    agent: ureq::Agent,
    endpoint: String,
    bearer: String,
    session: Option<String>,
    version: Option<String>,
    id: u64,
}

impl Mcp {
    fn open(file: &EnvFile, env_path: Option<&Path>) -> Result<Self> {
        let endpoint = std::env::var("MCP_ENDPOINT")
            .ok()
            .or_else(|| file.get("MCP_ENDPOINT").cloned())
            .unwrap_or_else(|| ENDPOINT.into());
        let url = endpoint
            .parse::<ureq::http::Uri>()
            .context("invalid MCP endpoint")?;
        ensure!(
            url.scheme_str() == Some("https")
                && url.authority().is_some_and(|a| !a.as_str().contains('@'))
                && url.query().is_none()
                && !endpoint.contains('#'),
            "MCP endpoint must use HTTPS without URL credentials, query or fragment"
        );
        let bearer = load_bearer(
            file,
            env_path,
            std::env::var_os("CREDENTIALS_DIRECTORY").as_deref(),
            std::env::var_os("MCP_TOKEN_FILE").as_deref(),
            std::env::var_os("MCP_TOKEN").as_deref(),
        )?;
        Self::initialize(endpoint, bearer, Duration::from_secs(45))
    }

    fn initialize(endpoint: String, bearer: String, timeout: Duration) -> Result<Self> {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(timeout))
            .build()
            .into();
        let mut mcp = Self {
            agent,
            endpoint,
            bearer,
            session: None,
            version: None,
            id: 0,
        };
        let result = mcp.rpc(
            "initialize",
            json!({
                "protocolVersion": VERSION, "capabilities": {},
                "clientInfo": {"name": "oci-arm-catcher", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        let version = result["protocolVersion"]
            .as_str()
            .context("MCP did not negotiate a protocol version")?;
        ensure!(
            matches!(version, "2025-03-26" | "2025-06-18" | VERSION)
                && result["capabilities"]["tools"].is_object(),
            "MCP protocol version or tools capability is unsupported"
        );
        mcp.version = Some(version.into());
        mcp.exchange(
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
            None,
        )?;
        Ok(mcp)
    }

    fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        self.exchange(
            json!({"jsonrpc":"2.0", "id":self.id, "method":method, "params":params}),
            Some(self.id),
        )
    }

    fn exchange(&mut self, payload: Value, id: Option<u64>) -> Result<Value> {
        let auth = format!("Bearer {}", self.bearer);
        let mut request = self
            .agent
            .post(&self.endpoint)
            .header("Authorization", auth.as_str())
            .header("Accept", "application/json, text/event-stream");
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session.as_str());
        }
        if let Some(version) = &self.version {
            request = request.header("MCP-Protocol-Version", version.as_str());
        }
        let bytes = serde_json::to_vec(&payload)?;
        let mut response = request
            .header("Content-Type", "application/json")
            .send(bytes.as_slice())
            .map_err(|_| anyhow::anyhow!("MCP connection or HTTP request failed"))?;
        let status = response.status().as_u16();
        if id.is_none() {
            ensure!(
                status == 202,
                "MCP initialized notification returned HTTP {status}"
            );
            return Ok(Value::Null);
        }
        ensure!(status == 200, "MCP RPC returned HTTP {status}");
        if self.version.is_none() {
            self.session = response
                .headers()
                .get("Mcp-Session-Id")
                .and_then(|h| h.to_str().ok())
                .map(str::to_owned);
        }
        let content_type = response
            .headers()
            .get("Content-Type")
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default();
        let event_stream = content_type.starts_with("text/event-stream");
        ensure!(
            event_stream || content_type.starts_with("application/json"),
            "unexpected MCP response content type"
        );
        let value = if event_stream {
            let reader = response
                .body_mut()
                .with_config()
                .limit(1024 * 1024)
                .reader();
            sse_reply(BufReader::new(reader), id)?
        } else {
            let bytes = response
                .body_mut()
                .with_config()
                .limit(1024 * 1024)
                .read_to_vec()
                .map_err(|_| anyhow::anyhow!("MCP response was incomplete"))?;
            serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid MCP JSON response"))?
        };
        ensure!(
            value["jsonrpc"] == "2.0" && value["id"].as_u64() == id,
            "invalid MCP JSON-RPC envelope"
        );
        ensure!(
            value.get("error").is_none(),
            "MCP returned a JSON-RPC error"
        );
        value
            .get("result")
            .cloned()
            .context("MCP response omitted result")
    }

    fn tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut params = json!({});
        for _ in 0..10 {
            let result = self.rpc("tools/list", params)?;
            tools.extend(
                result["tools"]
                    .as_array()
                    .context("invalid MCP tools list")?
                    .iter()
                    .cloned(),
            );
            let Some(cursor) = result["nextCursor"].as_str() else {
                return Ok(tools);
            };
            params = json!({"cursor": cursor});
        }
        bail!("MCP tool list pagination exceeded limit");
    }

    fn call(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let result = self.rpc("tools/call", json!({"name":name, "arguments":arguments}))?;
        ensure!(
            result["isError"] != true,
            "MCP tool {name} reported an error"
        );
        if let Some(value) = result.get("structuredContent") {
            return Ok(value.clone());
        }
        let content = result["content"]
            .as_array()
            .context("MCP tool output missing content")?;
        for item in content {
            if item["type"] == "text"
                && let Some(text) = item["text"].as_str()
                && let Ok(value) = serde_json::from_str(text)
            {
                return Ok(value);
            }
        }
        bail!("MCP tool {name} returned no structured JSON");
    }
}

fn load_bearer(
    file: &EnvFile,
    env_path: Option<&Path>,
    credentials_directory: Option<&OsStr>,
    token_file: Option<&OsStr>,
    token_env: Option<&OsStr>,
) -> Result<String> {
    if let Some(directory) = credentials_directory {
        let path = Path::new(directory).join("mcp-token");
        match std::fs::read_to_string(path) {
            Ok(token) => return Ok(validate_bearer(&token)?.to_owned()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => bail!("could not load systemd MCP credential"),
        }
    }
    let token_file = token_file.filter(|path| !path.is_empty()).or_else(|| {
        file.get("MCP_TOKEN_FILE")
            .filter(|p| !p.is_empty())
            .map(OsStr::new)
    });
    let bearer = if let Some(path) = token_file {
        let path = path.to_str().context("invalid MCP token file path")?;
        let path = oci_arm_catcher_core::expand_home(path);
        state::private(&path, false)?;
        std::fs::read_to_string(path)
            .map_err(|_| anyhow::anyhow!("could not read MCP bearer token file"))?
    } else if let Some(token) = token_env {
        token
            .to_str()
            .context("invalid MCP bearer credential")?
            .to_owned()
    } else {
        let token = file
            .get("MCP_TOKEN")
            .context("set MCP_TOKEN, MCP_TOKEN_FILE or the mcp-token systemd credential")?;
        let path = env_path.context("MCP_TOKEN in config requires a private settings file")?;
        state::private(path, false)?;
        token.clone()
    };
    Ok(validate_bearer(&bearer)?.to_owned())
}

fn validate_bearer(token: &str) -> Result<&str> {
    let token = token.trim();
    ensure!(
        token != TOKEN_PLACEHOLDER,
        "replace the MCP_TOKEN placeholder with an access token issued by Discord Notify"
    );
    ensure!(
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "invalid MCP bearer credential"
    );
    Ok(token)
}

fn sse_reply(reader: impl std::io::BufRead, id: Option<u64>) -> Result<Value> {
    let mut buf = String::new();
    for line in reader.lines() {
        let line = line.map_err(|_| anyhow::anyhow!("MCP event stream interrupted"))?;
        if line.is_empty() && !buf.is_empty() {
            let value: Value = serde_json::from_str(&buf)
                .map_err(|_| anyhow::anyhow!("invalid MCP event data"))?;
            if value["id"].as_u64() == id {
                return Ok(value);
            }
            buf.clear();
        } else if let Some(data) = line.strip_prefix("data:") {
            buf.push_str(data.strip_prefix(' ').unwrap_or(data));
            buf.push('\n');
        }
    }
    bail!("MCP event stream ended without a matching response")
}

fn schema<'a>(tools: &'a [Value], name: &str) -> Result<&'a Value> {
    let schema = tools
        .iter()
        .find(|tool| tool["name"] == name)
        .and_then(|tool| tool.get("inputSchema"))
        .context("required Discord Notify MCP tool or schema is missing")?;
    ensure!(
        schema["type"] == "object",
        "Discord Notify MCP schema must describe an object"
    );
    Ok(schema)
}

fn validate_call(schema: &Value, arguments: &Value) -> Result<()> {
    let args = arguments
        .as_object()
        .context("notification arguments must be an object")?;
    for field in schema["required"].as_array().into_iter().flatten() {
        ensure!(
            field.as_str().is_some_and(|f| args.contains_key(f)),
            "Discord Notify MCP tool requires unsupported arguments"
        );
    }
    for (field, val) in args {
        let property = &schema["properties"][field];
        ensure!(
            matches!(property["type"].as_str(), Some("string") if val.is_string())
                || matches!(property["type"].as_str(), Some("integer") if val.is_i64() || val.is_u64()),
            "Discord Notify MCP field schema is unsupported"
        );
        ensure!(
            property["enum"]
                .as_array()
                .is_none_or(|values| values.contains(val)),
            "Discord Notify MCP field value is unsupported"
        );
        ensure!(
            property["const"].is_null() || property["const"] == *val,
            "Discord Notify MCP field constant does not match"
        );
    }
    Ok(())
}

fn agent_id(file: &EnvFile) -> Result<String> {
    let id = std::env::var("NOTIFICATION_AGENT")
        .ok()
        .or_else(|| file.get("NOTIFICATION_AGENT").cloned())
        .unwrap_or_else(|| "custom".into());
    ensure!(
        id == "custom",
        "the standalone catcher must use the custom MCP agent"
    );
    Ok(id)
}

pub fn check(file: &EnvFile, env_path: Option<&Path>) -> Result<()> {
    let mut mcp = Mcp::open(file, env_path)?;
    let tools = mcp.tools()?;
    let agent = agent_id(file)?;
    notification_schemas(&tools, &agent)?;
    verify_route(&mut mcp, &tools, &agent)?;
    log("notification_route=verified notification_schema=verified agent=custom");
    Ok(())
}

fn notification_schemas<'a>(tools: &'a [Value], agent: &str) -> Result<(&'a Value, &'a Value)> {
    let send = schema(tools, "send_notification")?;
    let status = schema(tools, "get_notification_status")?;
    for event in ["info", "needs_approval", "error", "completed"] {
        validate_call(
            send,
            &notification_args(agent, event, "Check", "Check", "schema-check"),
        )?;
    }
    validate_call(status, &json!({"jobId":1}))?;
    Ok((send, status))
}

fn notification_args(agent: &str, event: &str, title: &str, summary: &str, key: &str) -> Value {
    json!({"agent":agent, "status":event, "title":title,
        "task":"OCI ARM Catcher", "summary":summary, "idempotencyKey":key})
}

fn verify_route(mcp: &mut Mcp, tools: &[Value], agent: &str) -> Result<()> {
    let args = json!({});
    validate_call(schema(tools, "list_agents")?, &args)?;
    let value = mcp.call("list_agents", args)?;
    let agents = value
        .as_array()
        .or_else(|| value["agents"].as_array())
        .context("unrecognized MCP agent list")?;
    ensure!(
        agents.iter().any(|row| {
            row["agent"] == agent
                && row["discordThreadId"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty())
        }),
        "MCP custom route could not be verified; configure its Discord thread in Discord Notify"
    );
    Ok(())
}

#[derive(Default, Deserialize, Serialize)]
struct Delivery {
    run_id: String,
    offset: usize,
    submitted: bool,
    endpoint: Option<String>,
    job_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notification_id: Option<String>,
}

#[derive(Deserialize)]
struct Outbox {
    run_id: String,
    notices: Vec<Notice>,
}

pub fn flush(file: &EnvFile, env_path: Option<&Path>) -> Result<()> {
    let override_enabled = std::env::var("NOTIFICATION_ENABLED")
        .ok()
        .map(|value| value.parse::<bool>())
        .transpose()?;
    let enabled = pick(override_enabled, file, "NOTIFICATION_ENABLED")?.unwrap_or(false);
    if !enabled {
        return Ok(());
    }
    let dir = state::directory(file)?;
    let _lock = state::lock(&dir, "notify.lock")?;
    let mut sources = state::operations(&dir)?;
    for account in state::children(&dir.join("monitor"))? {
        sources.push(("billing".into(), account.join("billing.json")));
    }
    let mut error = None;
    for (_, source) in sources {
        if let Err(failure) = flush_one(file, env_path, &source) {
            error.get_or_insert(failure);
        }
    }
    error.map_or(Ok(()), Err)
}

fn flush_one(file: &EnvFile, env_path: Option<&Path>, source: &Path) -> Result<()> {
    let Some(journal) = state::read::<Outbox>(source)? else {
        return Ok(());
    };
    let path = source.with_file_name("notify.json");
    let mut delivery = state::read::<Delivery>(&path)?.unwrap_or_else(|| Delivery {
        run_id: journal.run_id.clone(),
        ..Delivery::default()
    });
    ensure!(
        delivery.run_id == journal.run_id && delivery.offset <= journal.notices.len(),
        "notification cursor does not match its operation; preserve journal and cursor"
    );
    if delivery.offset == journal.notices.len() {
        return Ok(());
    }
    let agent = agent_id(file)?;
    let mut mcp = Mcp::open(file, env_path)?;
    let tools = mcp.tools()?;
    verify_route(&mut mcp, &tools, &agent)?;
    let (send, status) = notification_schemas(&tools, &agent)?;
    let endpoint = mcp.endpoint.clone();
    for notice in journal.notices.iter().skip(delivery.offset).take(5) {
        let key = format!("oci-arm-catcher-{}-{}", journal.run_id, delivery.offset);
        let args = notification_args(&agent, &notice.status, &notice.title, &notice.summary, &key);
        validate_call(send, &args)?;
        if !deliver(
            &path,
            &mut delivery,
            &endpoint,
            status,
            args,
            |name, arguments| mcp.call(name, arguments),
        )? {
            break;
        }
    }
    Ok(())
}

fn deliver(
    path: &Path,
    delivery: &mut Delivery,
    endpoint: &str,
    status: &Value,
    args: Value,
    mut call: impl FnMut(&str, Value) -> Result<Value>,
) -> Result<bool> {
    ensure!(
        delivery.notification_id.is_none() && (!delivery.submitted || delivery.endpoint.is_some()),
        "legacy Discord submission needs review; preserve the cursor and reconcile its idempotency key"
    );
    ensure!(
        if delivery.submitted {
            delivery.endpoint.as_deref() == Some(endpoint)
        } else {
            delivery.endpoint.is_none() && delivery.job_id.is_none()
        },
        "MCP endpoint or submission state differs from the notification cursor"
    );

    let agent = args["agent"].clone();
    let job_id = if let Some(id) = delivery.job_id {
        id
    } else {
        if !delivery.submitted {
            delivery.submitted = true;
            delivery.endpoint = Some(endpoint.into());
            state::write(path, delivery)?;
        }
        // The server atomically associates the existing job with (agent, idempotencyKey).
        // Replaying the same request recovers its jobId after a lost response.
        let result = call("send_notification", args)?;
        ensure!(
            result["accepted"] == true && result["agent"] == agent,
            "MCP enqueue was not confirmed"
        );
        let id = result["jobId"].as_u64().filter(|id| (1..=MAX_JOB_ID).contains(id))
            .context("MCP enqueue did not return a valid jobId; the cursor will retry with the same idempotency key")?;
        delivery.job_id = Some(id);
        state::write(path, delivery)?;
        id
    };
    ensure!(
        (1..=MAX_JOB_ID).contains(&job_id),
        "invalid persisted MCP jobId"
    );
    let lookup = json!({"jobId":job_id});
    validate_call(status, &lookup)?;
    let result = call("get_notification_status", lookup)?;
    ensure!(
        result["jobId"].as_u64() == Some(job_id) && result["agent"] == agent,
        "MCP status does not match the recorded notification job"
    );
    match result["status"].as_str() {
        Some("completed") => {
            advance(path, delivery)?;
            Ok(true)
        }
        Some(status @ ("pending" | "processing")) => {
            log(&format!("notification={status} job_id={job_id}"));
            Ok(false)
        }
        Some("failed") => {
            bail!("Discord notification job {job_id} failed; event retained in the journal")
        }
        _ => bail!("unrecognized Discord notification delivery status"),
    }
}

fn advance(path: &Path, delivery: &mut Delivery) -> Result<()> {
    delivery.offset += 1;
    delivery.submitted = false;
    delivery.endpoint = None;
    let job_id = delivery
        .job_id
        .take()
        .context("completed notification lacks a jobId")?;
    state::write(path, delivery)?;
    log(&format!(
        "notification=delivered job_id={job_id} sequence={}",
        delivery.offset
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_rejects_the_example_placeholder_and_invalid_values() {
        for token in [TOKEN_PLACEHOLDER, " ", "bad bearer"] {
            assert!(validate_bearer(token).is_err());
        }
        assert_eq!(
            validate_bearer(" mock-access-token\n").unwrap(),
            "mock-access-token"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bearer_precedence_and_file_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("catcher.env");
        let settings = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        settings.persist(&env_path).unwrap();
        let config_file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        std::fs::write(config_file.path(), "config-file-token").unwrap();
        let env_file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        std::fs::write(env_file.path(), "env-file-token").unwrap();
        let file = EnvFile::from([
            ("MCP_TOKEN".into(), "config-token".into()),
            (
                "MCP_TOKEN_FILE".into(),
                config_file.path().to_str().unwrap().into(),
            ),
        ]);
        let credentials = dir.path().join("mcp-token");
        std::fs::write(&credentials, "systemd-token").unwrap();
        let resolve = |settings: &EnvFile, configured_file, env_token| {
            load_bearer(
                settings,
                Some(&env_path),
                Some(dir.path().as_os_str()),
                configured_file,
                env_token,
            )
        };
        let env_token = Some(OsStr::new("env-token"));
        let env_file_path = Some(env_file.path().as_os_str());
        assert_eq!(
            resolve(&file, env_file_path, env_token).unwrap(),
            "systemd-token"
        );
        std::fs::write(&credentials, "invalid token").unwrap();
        assert!(resolve(&file, env_file_path, env_token).is_err());
        std::fs::remove_file(credentials).unwrap();
        assert_eq!(
            resolve(&file, env_file_path, env_token).unwrap(),
            "env-file-token"
        );
        assert_eq!(
            resolve(&file, None, env_token).unwrap(),
            "config-file-token"
        );
        std::fs::set_permissions(config_file.path(), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(resolve(&file, None, env_token).is_err());
        let direct = EnvFile::from([("MCP_TOKEN".into(), "config-token".into())]);
        assert_eq!(resolve(&direct, None, env_token).unwrap(), "env-token");
        assert_eq!(resolve(&direct, None, None).unwrap(), "config-token");
        std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve(&direct, None, None).is_err());
    }

    fn status_schema() -> Value {
        json!({"type":"object","required":["jobId"],"properties":{"jobId":{"type":"integer"}}})
    }

    fn test_args() -> Value {
        notification_args("custom", "info", "Test", "Test", "stable-key")
    }

    #[test]
    fn ambiguous_enqueue_recovers_job_id_and_polls_until_completed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delivery.json");
        let schema = status_schema();
        let mut delivery = Delivery::default();
        let mut jobs = std::collections::HashMap::new();
        let mut send = |name: &str, actual: Value| {
            assert_eq!(name, "send_notification");
            assert_eq!(actual, test_args());
            let key = (
                actual["agent"].to_string(),
                actual["idempotencyKey"].to_string(),
            );
            if jobs.insert(key, 42).is_none() {
                bail!("mock connection timeout after accepting send");
            }
            // A duplicate response can already say completed. Only a status lookup advances.
            Ok(
                json!({"accepted":true,"duplicate":true,"jobId":42,"agent":"custom","queueStatus":"completed"}),
            )
        };

        let result = deliver(
            &path,
            &mut delivery,
            ENDPOINT,
            &schema,
            test_args(),
            &mut send,
        );
        assert!(result.is_err());
        let mut restored = state::read::<Delivery>(&path).unwrap().unwrap();
        assert!(restored.submitted);
        assert_eq!(restored.offset, 0);
        assert_eq!(restored.job_id, None);

        assert!(
            deliver(
                &path,
                &mut restored,
                "https://other.example/mcp",
                &schema,
                test_args(),
                |_, _| {
                    panic!("ambiguous enqueue must stay on the original endpoint");
                }
            )
            .is_err()
        );

        let result = deliver(
            &path,
            &mut restored,
            ENDPOINT,
            &schema,
            test_args(),
            |name, actual| {
                if name == "send_notification" {
                    return send(name, actual);
                }
                assert_eq!(name, "get_notification_status");
                assert_eq!(actual, json!({"jobId":42}));
                assert_eq!(
                    state::read::<Delivery>(&path).unwrap().unwrap().job_id,
                    Some(42)
                );
                bail!("mock status timeout");
            },
        );
        assert!(result.is_err());
        assert_eq!(jobs.len(), 1);
        let mut restored = state::read::<Delivery>(&path).unwrap().unwrap();
        assert_eq!(restored.job_id, Some(42));

        for (status, advances) in [
            ("pending", false),
            ("processing", false),
            ("completed", true),
        ] {
            let delivered = deliver(
                &path,
                &mut restored,
                ENDPOINT,
                &schema,
                test_args(),
                |name, actual| {
                    assert_eq!(name, "get_notification_status");
                    assert_eq!(actual, json!({"jobId":42}));
                    Ok(json!({"status":status,"jobId":42,"agent":"custom"}))
                },
            )
            .unwrap();
            assert_eq!(delivered, advances);
        }
        assert_eq!(state::read::<Delivery>(&path).unwrap().unwrap().offset, 1);
    }

    #[test]
    fn failed_missing_or_mismatched_jobs_keep_the_cursor_and_never_enqueue_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delivery.json");
        let mut delivery = Delivery {
            submitted: true,
            endpoint: Some(ENDPOINT.into()),
            job_id: Some(42),
            ..Delivery::default()
        };
        state::write(&path, &delivery).unwrap();
        for response in [
            Ok(
                json!({"status":"failed","jobId":42,"agent":"custom","lastError":"private-details"}),
            ),
            Ok(json!({"status":"completed","jobId":43,"agent":"custom"})),
            Ok(json!({"status":"completed","jobId":42,"agent":"other"})),
            Ok(json!({"status":"delivered","jobId":42,"agent":"custom"})),
            Err(anyhow::anyhow!(
                "MCP tool get_notification_status reported an error"
            )),
        ] {
            let error = deliver(
                &path,
                &mut delivery,
                ENDPOINT,
                &status_schema(),
                test_args(),
                |name, actual| {
                    assert_eq!(name, "get_notification_status");
                    assert_eq!(actual, json!({"jobId":42}));
                    response
                        .as_ref()
                        .cloned()
                        .map_err(|_| anyhow::anyhow!("job not found"))
                },
            )
            .unwrap_err();
            assert!(!error.to_string().contains("private-details"));
            let persisted = state::read::<Delivery>(&path).unwrap().unwrap();
            assert_eq!(persisted.offset, 0);
            assert_eq!(persisted.job_id, Some(42));
        }
    }

    #[test]
    fn legacy_idle_cursor_resumes_and_legacy_submissions_require_review() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delivery.json");
        let mut legacy: Delivery = serde_json::from_value(json!({
            "run_id":"old","offset":2,"submitted":false,"notification_id":null
        }))
        .unwrap();
        let result = deliver(
            &path,
            &mut legacy,
            ENDPOINT,
            &status_schema(),
            test_args(),
            |name, _| {
                assert_eq!(name, "send_notification");
                Ok(json!({"accepted":true,"jobId":"42","agent":"custom"}))
            },
        );
        assert!(result.is_err());
        assert_eq!(legacy.offset, 2);
        assert!(legacy.submitted);
        assert!(legacy.job_id.is_none());

        for notification_id in [Value::Null, json!("42")] {
            let mut ambiguous: Delivery = serde_json::from_value(json!({
                "run_id":"old","offset":2,"submitted":true,"notification_id":notification_id
            }))
            .unwrap();
            assert!(
                deliver(
                    &path,
                    &mut ambiguous,
                    ENDPOINT,
                    &status_schema(),
                    test_args(),
                    |_, _| {
                        panic!("legacy submission must be reconciled before calling MCP");
                    }
                )
                .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn streamable_http_enqueue_and_status_use_discord_notify_wire_format() {
        use std::io::{BufRead as _, Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for expected in [
                "initialize",
                "notifications/initialized",
                "send_notification",
                "get_notification_status",
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut length = 0;
                let mut auth = false;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(raw) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = raw.trim().parse().unwrap();
                    }
                    auth |= line
                        .trim()
                        .eq_ignore_ascii_case("authorization: Bearer mock-token");
                }
                assert!(auth);
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                let request: Value = serde_json::from_slice(&bytes).unwrap();
                let output = match expected {
                    "initialize" => {
                        assert_eq!(request["method"], expected);
                        json!({"protocolVersion":VERSION,"capabilities":{"tools":{}}})
                    }
                    "notifications/initialized" => {
                        assert_eq!(request["method"], expected);
                        socket.write_all(b"HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
                        continue;
                    }
                    _ => {
                        assert_eq!(request["method"], "tools/call");
                        assert_eq!(request["params"]["name"], expected);
                        let args = &request["params"]["arguments"];
                        let result = if expected == "send_notification" {
                            assert_eq!(*args, test_args());
                            json!({"accepted":true,"duplicate":false,"jobId":42,"agent":"custom","status":"info","queueStatus":"pending"})
                        } else {
                            assert_eq!(*args, json!({"jobId":42}));
                            json!({"jobId":42,"agent":"custom","status":"completed","notificationStatus":"info"})
                        };
                        json!({"content":[{"type":"text","text":result.to_string()}]})
                    }
                };
                let envelope = json!({"jsonrpc":"2.0","id":request["id"],"result":output});
                let event = format!("event: message\ndata: {envelope}\n\n");
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{event}", event.len()).unwrap();
            }
        });
        let mut mcp = Mcp::initialize(
            endpoint.clone(),
            "mock-token".into(),
            Duration::from_secs(2),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.json");
        let mut delivery = Delivery::default();
        assert!(
            deliver(
                &path,
                &mut delivery,
                &endpoint,
                &status_schema(),
                test_args(),
                |name, args| { mcp.call(name, args) }
            )
            .unwrap()
        );
        assert_eq!(state::read::<Delivery>(&path).unwrap().unwrap().offset, 1);
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_mcp_fails_with_a_bounded_request() {
        use std::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (_connection, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(400));
        });
        let result = Mcp::initialize(endpoint, "mock-bearer".into(), Duration::from_millis(100));
        assert!(result.is_err());
        handle.join().unwrap();
    }

    #[test]
    fn stream_ignores_events_for_other_ids() {
        let source = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":4}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":5}\n\n";
        assert_eq!(sse_reply(&source[..], Some(5)).unwrap()["id"], 5);
    }
}
