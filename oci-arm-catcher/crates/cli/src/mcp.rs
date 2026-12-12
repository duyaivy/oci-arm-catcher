//! Streamable HTTP MCP client and an independent persistent notification worker.

use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hunt::log;
use crate::settings::{EnvFile, pick};
use crate::state::{self, State};

const ENDPOINT: &str = "https://github-discord-notify-bot.onrender.com/mcp";
const VERSION: &str = "2025-11-25";

struct Mcp {
    agent: ureq::Agent,
    endpoint: String,
    bearer: String,
    session: Option<String>,
    version: Option<String>,
    id: u64,
}

impl Mcp {
    fn open(file: &EnvFile) -> Result<Self> {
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
                && url.query().is_none(),
            "MCP endpoint must use HTTPS without URL credentials or query"
        );
        let bearer = match std::env::var_os("CREDENTIALS_DIRECTORY") {
            Some(directory) => {
                let token = std::path::PathBuf::from(directory).join("mcp-token");
                std::fs::read_to_string(token).context("could not load systemd MCP credential")?
            }
            None => {
                let token = file
                    .get("MCP_TOKEN_FILE")
                    .context("set MCP_TOKEN_FILE or load the mcp-token systemd credential")?;
                let token = oci_arm_catcher_core::expand_home(token);
                state::private(&token, false)?;
                std::fs::read_to_string(token).context("could not read MCP bearer token file")?
            }
        };
        let bearer = bearer.trim().to_owned();
        ensure!(
            !bearer.is_empty() && bearer.bytes().all(|b| b.is_ascii_graphic()),
            "invalid MCP bearer credential"
        );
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
            property["type"] == "string" && val.is_string(),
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

pub fn check(file: &EnvFile) -> Result<()> {
    let mut mcp = Mcp::open(file)?;
    let tools = mcp.tools()?;
    for name in [
        "send_notification",
        "list_agents",
        "get_notification_status",
    ] {
        let input = schema(&tools, name)?;
        let output = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .and_then(|tool| tool.get("outputSchema"));
        println!(
            "{name} input={input} output={}",
            output.unwrap_or(&Value::Null)
        );
    }
    let id = agent_id(file)?;
    verify_route(&mut mcp, &tools, &id)?;
    log("notification_route=verified agent=custom");
    Ok(())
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
            (row["agent"] == agent || row["id"] == agent || row["identifier"] == agent)
                && row["enabled"] != false
                && row["configured"] != false
                && (row["threadId"].as_str().is_some_and(|id| !id.is_empty())
                    || row["configured"] == true
                    || row["hasThread"] == true)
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
    notification_id: Option<String>,
}

enum DeliveryStatus {
    Delivered,
    Pending,
    Absent,
    Failed,
}

fn delivery_status(value: &Value) -> Result<DeliveryStatus> {
    let value = if value["notification"].is_object() {
        &value["notification"]
    } else {
        value
    };
    match value["deliveryStatus"]
        .as_str()
        .or_else(|| value["status"].as_str())
    {
        Some("sent" | "delivered") => Ok(DeliveryStatus::Delivered),
        Some("queued" | "pending" | "processing" | "retrying") => Ok(DeliveryStatus::Pending),
        Some("not_found") => Ok(DeliveryStatus::Absent),
        Some("failed" | "error") => Ok(DeliveryStatus::Failed),
        _ if value["found"] == false => Ok(DeliveryStatus::Absent),
        _ => bail!("unrecognized Discord notification delivery status"),
    }
}

pub fn flush(file: &EnvFile) -> Result<()> {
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
    let Some(journal) = state::read::<State>(&dir.join("hunt.json"))? else {
        return Ok(());
    };
    let path = dir.join("notify.json");
    let mut delivery = state::read::<Delivery>(&path)?.unwrap_or_else(|| Delivery {
        run_id: journal.run_id.clone(),
        ..Delivery::default()
    });
    ensure!(
        delivery.run_id == journal.run_id && delivery.offset <= journal.notices.len(),
        "notification cursor does not match the hunt; preserve journal and cursor"
    );
    if delivery.offset == journal.notices.len() {
        return Ok(());
    }
    let agent = agent_id(file)?;
    let mut mcp = Mcp::open(file)?;
    let tools = mcp.tools()?;
    verify_route(&mut mcp, &tools, &agent)?;
    let send = schema(&tools, "send_notification")?;
    let status = schema(&tools, "get_notification_status")?;
    for notice in journal.notices.iter().skip(delivery.offset).take(5) {
        let key = format!("oci-arm-catcher-{}-{}", journal.run_id, delivery.offset);
        let args = json!({"agent":agent, "status":notice.status, "title":notice.title,
            "task":"OCI ARM Catcher", "summary":notice.summary, "idempotencyKey":key});
        validate_call(send, &args)?;
        if !deliver(&path, &mut delivery, status, args, |name, arguments| {
            mcp.call(name, arguments)
        })? {
            break;
        }
    }
    Ok(())
}

fn deliver(
    path: &Path,
    delivery: &mut Delivery,
    status: &Value,
    args: Value,
    mut call: impl FnMut(&str, Value) -> Result<Value>,
) -> Result<bool> {
    let supports_key = status["properties"]["idempotencyKey"]["type"] == "string";
    ensure!(
        supports_key || status["properties"]["notificationId"]["type"] == "string",
        "MCP notification status lookup schema is unsupported"
    );
    let mut lookup = if supports_key {
        json!({"idempotencyKey": args["idempotencyKey"]})
    } else {
        json!({"notificationId": ""})
    };
    if status["required"]
        .as_array()
        .is_some_and(|r| r.contains(&json!("agent")))
    {
        lookup["agent"] = args["agent"].clone();
    }
    validate_call(status, &lookup)?;

    if delivery.submitted {
        update_lookup(&mut lookup, delivery, supports_key)?;
        match delivery_status(&call("get_notification_status", lookup.clone())?)? {
            DeliveryStatus::Delivered => {
                advance(path, delivery)?;
                return Ok(true);
            }
            DeliveryStatus::Pending => {
                log("notification=queued");
                return Ok(false);
            }
            DeliveryStatus::Absent if supports_key => {}
            _ => bail!("Discord delivery needs review; preserving the recorded idempotency key"),
        }
    }
    delivery.submitted = true;
    state::write(path, delivery)?;
    let result = call("send_notification", args)?;
    delivery.notification_id = result["notificationId"]
        .as_str()
        .or_else(|| result["id"].as_str())
        .map(str::to_owned);
    state::write(path, delivery)?;
    update_lookup(&mut lookup, delivery, supports_key)?;
    match delivery_status(&call("get_notification_status", lookup)?)? {
        DeliveryStatus::Delivered => {
            advance(path, delivery)?;
            Ok(true)
        }
        DeliveryStatus::Pending | DeliveryStatus::Absent => {
            log("notification=queued_or_unconfirmed");
            Ok(false)
        }
        DeliveryStatus::Failed => {
            bail!("Discord notification failed; event retained in the journal")
        }
    }
}

fn update_lookup(lookup: &mut Value, delivery: &Delivery, supports_key: bool) -> Result<()> {
    if !supports_key {
        lookup["notificationId"] = json!(delivery.notification_id.as_ref().context(
            "MCP requires notification ID after uncertain send; reconcile the idempotency key with the server operator"
        )?);
    }
    Ok(())
}

fn advance(path: &Path, delivery: &mut Delivery) -> Result<()> {
    delivery.offset += 1;
    delivery.submitted = false;
    delivery.notification_id = None;
    state::write(path, delivery)?;
    log(&format!(
        "notification=delivered sequence={}",
        delivery.offset
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_does_not_confuse_queued_with_delivery() {
        assert!(matches!(
            delivery_status(&json!({"status":"queued"})).unwrap(),
            DeliveryStatus::Pending
        ));
        assert!(matches!(
            delivery_status(&json!({"status":"delivered"})).unwrap(),
            DeliveryStatus::Delivered
        ));
        assert!(delivery_status(&json!({"status":"completed"})).is_err());
    }

    #[test]
    fn timed_out_send_restarts_from_status_without_duplicate_send() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delivery.json");
        let schema = json!({"type":"object","properties":{"idempotencyKey":{"type":"string"}}});
        let args = json!({"agent":"custom","idempotencyKey":"stable-key"});
        let mut delivery = Delivery::default();
        let result = deliver(
            &path,
            &mut delivery,
            &schema,
            args.clone(),
            |name, actual| {
                assert_eq!(name, "send_notification");
                assert_eq!(actual["idempotencyKey"], "stable-key");
                bail!("mock connection timeout after accepting send");
            },
        );
        assert!(result.is_err());
        let mut restored = state::read::<Delivery>(&path).unwrap().unwrap();
        assert!(restored.submitted);
        assert_eq!(restored.offset, 0);
        let mut replies = ["queued", "sent"].into_iter();
        for expected in [false, true] {
            let delivered = deliver(
                &path,
                &mut restored,
                &schema,
                args.clone(),
                |name, actual| {
                    assert_eq!(name, "get_notification_status");
                    assert_eq!(actual["idempotencyKey"], "stable-key");
                    Ok(json!({"status": replies.next().unwrap()}))
                },
            )
            .unwrap();
            assert_eq!(delivered, expected);
        }
        assert_eq!(state::read::<Delivery>(&path).unwrap().unwrap().offset, 1);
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
