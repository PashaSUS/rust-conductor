//! Agents on other servers, reached with the Agent2Agent (A2A) protocol.
//!
//! Follows `A2AService` and `A2AWorkers` of Conductor OSS (Apache License 2.0).

use std::net::IpAddr;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use reqwest::Url;
use serde_json::{Map, Value, json};

use super::discovery::{event_data, headers};
use super::task::{Outcome, Run};
use crate::engine::error::EngineError;

const MAX_BYTES: usize = 10 * 1024 * 1024;
const CARD_FIELDS: [&str; 19] = [
    "name",
    "description",
    "url",
    "version",
    "protocolVersion",
    "preferredTransport",
    "documentationUrl",
    "iconUrl",
    "provider",
    "capabilities",
    "skills",
    "defaultInputModes",
    "defaultOutputModes",
    "supportedInterfaces",
    "additionalInterfaces",
    "securitySchemes",
    "securityRequirements",
    "security",
    "signatures",
];
/// JSON-RPC errors that another attempt would not change.
const FINAL_ERRORS: [i64; 11] = [
    -32700, -32600, -32601, -32602, -32001, -32002, -32003, -32004, -32005, -32007, -32006,
];

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
});

/// What went wrong, and whether trying again is pointless.
pub(crate) struct Failure {
    pub reason: String,
    pub terminal: bool,
}

impl Failure {
    fn terminal(reason: impl Into<String>) -> Self {
        Failure {
            reason: reason.into(),
            terminal: true,
        }
    }

    fn passing(reason: impl Into<String>) -> Self {
        Failure {
            reason: reason.into(),
            terminal: false,
        }
    }
}

/// An error with everything that led to it. The error itself only says that sending failed.
pub(super) fn causes(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(error);
    while let Some(error) = cause {
        text = format!("{text}: {error}");
        cause = error.source();
    }
    text
}

fn is_metadata_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.octets()[..2] == [169, 254],
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_metadata_address(v4.into()),
            None => matches!(
                v6.segments(),
                [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254] | [0xfe80, 0, 0, 0, 0, 0, 0xa9fe, 0xa9fe]
            ),
        },
    }
}

/// Agents may be anywhere except where clouds hand out the credentials of a server.
async fn checked(url: &str) -> Result<Url, Failure> {
    let parsed = Url::parse(url)
        .map_err(|e| Failure::terminal(format!("agentUrl is not a valid URL: {url} — {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Failure::terminal(format!(
            "agentUrl must use http or https, got: {}",
            parsed.scheme()
        )));
    }
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(80);
    // An unknown host fails when it is called.
    if let Ok(addresses) = tokio::net::lookup_host((host, port)).await {
        for address in addresses.map(|a| a.ip()) {
            if is_metadata_address(address) {
                return Err(Failure::terminal(format!(
                    "agentUrl resolves to a cloud metadata address — SSRF blocked: {address}"
                )));
            }
        }
    }
    Ok(parsed)
}

fn shortened(body: &str) -> String {
    match body.char_indices().nth(500) {
        Some((end, _)) => format!("{}…", &body[..end]),
        None => body.into(),
    }
}

async fn send(
    request: reqwest::RequestBuilder,
    operation: &str,
    limit: Duration,
) -> Result<String, Failure> {
    let failed = |e: reqwest::Error| Failure::passing(causes(&e));
    let mut response = request.timeout(limit).send().await.map_err(failed)?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_BYTES {
            return Err(Failure::terminal("A2A response exceeds the 10 MiB limit"));
        }
    }
    let body = String::from_utf8_lossy(&bytes).into_owned();
    if status.is_success() {
        return Ok(body);
    }
    Err(Failure {
        reason: format!(
            "HTTP {} from A2A agent ({operation}): {}",
            status.as_u16(),
            shortened(&body)
        ),
        terminal: !(status.is_server_error() || matches!(status.as_u16(), 408 | 429)),
    })
}

/// The card in which an agent describes itself.
pub(crate) async fn agent_card(url: &str, headers: &[(String, String)]) -> Result<Value, Failure> {
    let given = checked(url).await?;
    let candidates = if given.path().to_lowercase().ends_with(".json") {
        vec![url.to_string()]
    } else {
        let base = url.trim_end_matches('/');
        ["agent-card.json", "agent.json"]
            .iter()
            .map(|file| format!("{base}/.well-known/{file}"))
            .collect()
    };
    let mut failure = Failure::passing("no agent card found");
    for candidate in candidates {
        let mut request = CLIENT.get(&candidate).header("Accept", "application/json");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let sent = send(
            request,
            &format!("GET agent card {candidate}"),
            Duration::from_secs(30),
        )
        .await;
        match sent.map(|body| serde_json::from_str::<Value>(&body)) {
            Ok(Ok(card)) if card.is_object() => return Ok(tidy_card(&card)),
            Ok(_) => {
                failure = Failure::passing(format!(
                    "The agent card at {candidate} is not a JSON object"
                ))
            }
            Err(e) => failure = e,
        }
    }
    Err(failure)
}

fn tidy_card(card: &Value) -> Value {
    let mut tidy = Map::new();
    for field in CARD_FIELDS {
        if let Some(value) = card.get(field).filter(|v| !v.is_null()) {
            tidy.insert(field.into(), value.clone());
        }
    }
    if let Some(Value::Object(capabilities)) = tidy.get_mut("capabilities") {
        for name in [
            "streaming",
            "pushNotifications",
            "stateTransitionHistory",
            "extendedAgentCard",
        ] {
            capabilities.entry(name).or_insert(false.into());
        }
    }
    for field in [
        "supportsAuthenticatedExtendedCard",
        "supportsExtendedAgentCard",
    ] {
        tidy.insert(field.into(), (card[field] == true).into());
    }
    Value::Object(tidy)
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// Whether an agent type means a remote agent. That is the default.
pub(crate) fn is_a2a(agent_type: &Value) -> bool {
    text(agent_type).is_none_or(|kind| kind.eq_ignore_ascii_case("a2a"))
}

async fn endpoint(run: &Run, headers: &[(String, String)]) -> Result<String, Failure> {
    let Some(url) = text(&run.input["agentUrl"]) else {
        return Err(Failure::terminal("agentUrl must not be blank"));
    };
    let agent = &run.metadata["agent"];
    if is_a2a(&agent["agentType"])
        && let Some(url) = text(&agent["a2a"]["agentCard"]["url"])
    {
        return Ok(url.into());
    }
    if !url
        .split('?')
        .next()
        .unwrap_or(url)
        .to_lowercase()
        .ends_with(".json")
    {
        return Ok(url.into());
    }
    let card = agent_card(url, headers).await?;
    text(&card["url"]).map(String::from).ok_or_else(|| {
        Failure::terminal(format!(
            "Agent Card resolved from {url} does not advertise a JSON-RPC 'url'"
        ))
    })
}

struct Agent<'a> {
    endpoint: &'a str,
    headers: &'a [(String, String)],
}

impl Agent<'_> {
    /// The results of a call. Only a streamed one has several.
    async fn call(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Vec<Value>, Failure> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let url = checked(self.endpoint).await?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut request = CLIENT
            .post(url)
            .json(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .header("Accept", "application/json, text/event-stream");
        for (name, value) in self.headers {
            request = request.header(name, value);
        }
        let body = send(request, &format!("{method} {}", self.endpoint), limit).await?;
        let answers = match serde_json::from_str::<Value>(&body) {
            Ok(answer) => vec![answer],
            Err(_) => event_data(&body)
                .iter()
                .filter_map(|data| serde_json::from_str(data).ok())
                .collect(),
        };
        let mut results = Vec::new();
        for mut answer in answers {
            let error = &answer["error"];
            if !error.is_null() {
                let code = error["code"].as_i64().unwrap_or(0);
                let mut reason = format!(
                    "A2A JSON-RPC error {code} from {} ({method}): {}",
                    self.endpoint,
                    super::chat::plain(&error["message"])
                );
                if !error["data"].is_null() {
                    reason += &format!(" {}", error["data"]);
                }
                return Err(Failure {
                    reason,
                    terminal: FINAL_ERRORS.contains(&code),
                });
            }
            if let Some(result) = answer
                .get_mut("result")
                .map(Value::take)
                .filter(Value::is_object)
            {
                results.push(result);
            }
        }
        Ok(results)
    }

    async fn call_once(&self, method: &str, params: Value) -> Result<Value, Failure> {
        let results = self.call(method, params, Duration::from_secs(120)).await?;
        results.into_iter().next_back().ok_or_else(|| {
            Failure::passing(format!(
                "A2A agent {} answered {method} without a result",
                self.endpoint
            ))
        })
    }

    async fn task(&self, id: &str, history: &Value) -> Result<Value, Failure> {
        let mut params = json!({ "id": id });
        if !history.is_null() {
            params["historyLength"] = history.clone();
        }
        self.call_once("tasks/get", params).await
    }
}

/// Put the events of a streamed answer together to the task or message they describe.
fn joined(events: Vec<Value>) -> Option<Value> {
    let mut joined: Option<Value> = None;
    for event in events {
        let kind = event["kind"].as_str().unwrap_or_default().to_string();
        if !matches!(kind.as_str(), "status-update" | "artifact-update") {
            joined = Some(event);
            continue;
        }
        let task = joined.get_or_insert_with(|| {
            json!({ "kind": "task", "id": event["taskId"], "contextId": event["contextId"], "status": { "state": "working" } })
        });
        if kind == "status-update" {
            task["status"] = event["status"].clone();
            continue;
        }
        let new = &event["artifact"];
        if !task["artifacts"].is_array() {
            task["artifacts"] = json!([]);
        }
        let Some(artifacts) = task["artifacts"].as_array_mut() else {
            continue;
        };
        match artifacts
            .iter_mut()
            .find(|a| a["artifactId"] == new["artifactId"])
        {
            Some(known) if event["append"] == true => {
                if let (Some(parts), Some(more)) =
                    (known["parts"].as_array_mut(), new["parts"].as_array())
                {
                    parts.extend(more.iter().cloned());
                }
            }
            Some(known) => *known = new.clone(),
            None => artifacts.push(new.clone()),
        }
    }
    joined
}

fn state(task: &Value) -> String {
    let state = task["status"]["state"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let state = state
        .strip_prefix("task_state_")
        .unwrap_or(&state)
        .replace('_', "-");
    if state.is_empty() {
        "unknown".into()
    } else {
        state
    }
}

fn is_final(state: &str) -> bool {
    matches!(state, "completed" | "canceled" | "failed" | "rejected")
}

fn needs_somebody(state: &str) -> bool {
    matches!(state, "input-required" | "auth-required")
}

fn parts_text(parts: &Value) -> Vec<&str> {
    parts
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect()
}

fn task_text(task: &Value) -> Option<String> {
    let artifacts = task["artifacts"].as_array().into_iter().flatten();
    let mut texts: Vec<&str> = artifacts.flat_map(|a| parts_text(&a["parts"])).collect();
    if texts.is_empty() {
        texts = parts_text(&task["status"]["message"]["parts"]);
    }
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// The output of an AGENT task that the remote `task` answers.
pub(super) fn task_output(output: &mut Value, task: &Value) {
    output["state"] = state(task).into();
    output["taskId"] = task["id"].clone();
    output["contextId"] = task["contextId"].clone();
    if task["artifacts"].is_array() {
        output["artifacts"] = task["artifacts"].clone();
    }
    output["task"] = task.clone();
    if let Some(text) = task_text(task) {
        output["text"] = text.into();
    }
    if task["status"]["message"].is_object() {
        output["agentMessage"] = task["status"]["message"].clone();
    }
}

/// Positive number of an input field.
pub(super) fn number(input: &Value, name: &str, default: i64) -> i64 {
    let given = &input[name];
    given
        .as_i64()
        .or_else(|| given.as_str()?.trim().parse().ok())
        .map_or(default, |n| n.max(1))
}

fn callback_url() -> Option<String> {
    let url = std::env::var("CONDUCTOR_A2A_CALLBACK_URL").ok()?;
    let url = url.trim().trim_end_matches('/');
    (!url.is_empty()).then(|| url.into())
}

/// Start a remote agent, or see how far it is when the task already started it.
pub(super) async fn run(run: &Run) -> Outcome {
    let input = &run.input;
    let mut output = run.output.clone();
    let Some(_) = text(&input["agentUrl"]) else {
        return Outcome::terminal("AGENT requires 'agentUrl'").with(output);
    };
    let headers = headers(input);
    let endpoint = match endpoint(run, &headers).await {
        Ok(endpoint) => endpoint,
        Err(e) if e.terminal => return Outcome::terminal(e.reason).with(output),
        Err(e) => {
            return Outcome::failed(format!("Failed to resolve A2A endpoint: {}", e.reason))
                .with(output);
        }
    };
    let agent = Agent {
        endpoint: &endpoint,
        headers: &headers,
    };
    let now = Utc::now().timestamp_millis();
    let started = output["a2aStartedAt"].as_i64().unwrap_or(now);
    output["a2aStartedAt"] = started.into();
    let max_seconds = number(input, "maxDurationSeconds", 86_400);

    let Some(remote_id) = text(&output["taskId"]).map(String::from) else {
        return match start(&agent, run, &mut output, max_seconds).await {
            Ok(answer) if answer["kind"] == "message" || answer.get("status").is_none() => {
                output["state"] = "message".into();
                for (name, value) in [
                    ("contextId", &answer["contextId"]),
                    ("taskId", &answer["taskId"]),
                ] {
                    if !value.is_null() {
                        output[name] = value.clone();
                    }
                }
                let texts = parts_text(&answer["parts"]);
                if !texts.is_empty() {
                    output["text"] = texts.join("\n").into();
                }
                output["agentMessage"] = answer;
                Outcome::done(output)
            }
            Ok(task) => progress(input, output, &task),
            Err(e) if e.terminal => Outcome::terminal(e.reason).with(output),
            Err(e) => Outcome::failed(format!("Failed to call agent: {}", e.reason)).with(output),
        };
    };

    if now - started > max_seconds.saturating_mul(1000) {
        cancel_quietly(&agent, &remote_id).await;
        return Outcome::terminal(format!(
            "AGENT exceeded max duration of {max_seconds}s without the remote agent reaching a terminal state"
        ))
        .with(output);
    }
    match agent.task(&remote_id, &input["historyLength"]).await {
        Ok(task) => {
            output["a2aPollFailures"] = 0.into();
            progress(input, output, &task)
        }
        Err(e) if e.terminal => Outcome::terminal(e.reason).with(output),
        Err(e) => {
            let failures = output["a2aPollFailures"].as_i64().unwrap_or(0) + 1;
            output["a2aPollFailures"] = failures.into();
            if failures >= number(input, "maxPollFailures", 30) {
                cancel_quietly(&agent, &remote_id).await;
                let reason = format!(
                    "A2A agent unreachable after {failures} consecutive poll failures: {}",
                    e.reason
                );
                return Outcome::terminal(reason).with(output);
            }
            Outcome::later(output, next_look(input))
        }
    }
}

/// Seconds until the next look at a remote task. An agent that calls back needs few.
fn next_look(input: &Value) -> i64 {
    if input["pushNotification"] == true && callback_url().is_some() {
        number(input, "pushBackstopPollSeconds", 300)
    } else {
        number(input, "pollIntervalSeconds", 5)
    }
}

fn progress(input: &Value, mut output: Value, task: &Value) -> Outcome {
    let state = state(task);
    if !is_final(&state) && !needs_somebody(&state) {
        output["state"] = state.into();
        output["taskId"] = task["id"].clone();
        output["contextId"] = task["contextId"].clone();
        if text(&task["id"]).is_none() {
            return Outcome::terminal("The A2A agent answered with a task without an id")
                .with(output);
        }
        return Outcome::later(output, next_look(input));
    }
    task_output(&mut output, task);
    let said = task_text(task)
        .map(|text| format!(": {text}"))
        .unwrap_or_default();
    match state.as_str() {
        "canceled" => Outcome {
            status: "CANCELED",
            ..Outcome::failed(format!("Remote agent task was canceled{said}")).with(output)
        },
        "failed" | "rejected" => {
            Outcome::failed(format!("Remote agent task ended in state '{state}'{said}"))
                .with(output)
        }
        _ => Outcome::done(output),
    }
}

async fn start(
    agent: &Agent<'_>,
    run: &Run,
    output: &mut Value,
    max_seconds: i64,
) -> Result<Value, Failure> {
    let input = &run.input;
    let mut message = match input["message"].as_object() {
        Some(message) if !message.is_empty() => message.clone(),
        _ => {
            let parts = match input["parts"].as_array() {
                Some(parts) if !parts.is_empty() => json!(parts),
                _ => {
                    let said = ["text", "prompt"]
                        .iter()
                        .find_map(|name| text(&input[*name]).and(input[*name].as_str()));
                    let said = said.ok_or_else(|| {
                        Failure::terminal("AGENT requires one of: message, parts, text, or prompt")
                    })?;
                    json!([{ "kind": "text", "text": said }])
                }
            };
            Map::from_iter([("parts".to_string(), parts)])
        }
    };
    message.entry("role").or_insert("user".into());
    // The same for every attempt, so that an agent can recognise a repeated message.
    let id = format!(
        "a2a-{}:{}:{}",
        run.workflow_id,
        run.reference,
        run.iteration()
    );
    message.entry("messageId").or_insert(id.into());
    message.entry("kind").or_insert("message".into());
    for field in ["contextId", "taskId"] {
        if let Some(value) = text(&input[field]) {
            message.entry(field).or_insert(value.into());
        }
    }
    if input["metadata"].is_object() {
        message
            .entry("metadata")
            .or_insert(input["metadata"].clone());
    }

    let streaming = input["streaming"] == true;
    let mut configuration = Map::new();
    if !input["historyLength"].is_null() {
        configuration.insert("historyLength".into(), input["historyLength"].clone());
    }
    if !streaming
        && input["pushNotification"] == true
        && let Some(url) = callback_url()
    {
        let expires = Utc::now().timestamp_millis() + 86_400_000;
        let token = format!("{}:{expires}", uuid::Uuid::new_v4());
        configuration.insert(
            "pushNotificationConfig".into(),
            json!({
                "url": format!("{url}/api/a2a/callback/{}", run.task_id), "token": token,
                "authentication": { "schemes": ["Bearer"], "credentials": token },
            }),
        );
        output["pushToken"] = token.into();
    }
    let mut params = json!({ "message": message });
    if !configuration.is_empty() {
        params["configuration"] = configuration.into();
    }
    if !streaming {
        return agent.call_once("message/send", params).await;
    }
    let limit = Duration::from_secs(max_seconds as u64);
    joined(agent.call("message/stream", params, limit).await?).ok_or_else(|| {
        Failure::passing("Streaming produced no events (stream may have dropped); will retry")
    })
}

async fn cancel_quietly(agent: &Agent<'_>, id: &str) {
    if let Err(e) = agent.call_once("tasks/cancel", json!({ "id": id })).await {
        tracing::warn!(endpoint = %agent.endpoint, remote_task = %id, error = %e.reason, "Could not cancel a remote agent task");
    }
}

/// Cancel what an AGENT task started, because the task itself was canceled.
pub(super) async fn cancel_started(run: &Run) {
    let headers = headers(&run.input);
    if let Some(id) = text(&run.output["taskId"])
        && let Ok(endpoint) = endpoint(run, &headers).await
    {
        cancel_quietly(
            &Agent {
                endpoint: &endpoint,
                headers: &headers,
            },
            id,
        )
        .await;
    }
}

/// A CANCEL_AGENT task for a remote agent.
pub(super) async fn cancel(run: &Run) -> Outcome {
    for field in ["agentUrl", "taskId"] {
        if text(&run.input[field]).is_none() {
            return Outcome::terminal(format!("CANCEL_AGENT requires '{field}'"));
        }
    }
    let headers = headers(&run.input);
    let canceled = async {
        let endpoint = endpoint(run, &headers).await?;
        let agent = Agent {
            endpoint: &endpoint,
            headers: &headers,
        };
        agent
            .call_once("tasks/cancel", json!({ "id": run.input["taskId"] }))
            .await
    };
    match canceled.await {
        Ok(task) => Outcome::done(json!({ "task": task })),
        Err(e) => Outcome::failed(format!("Failed to cancel A2A task: {}", e.reason)),
    }
}

/// A GET_AGENT_CARD task.
/// The card for `POST /api/a2a/agent-card`.
pub(crate) async fn requested_card(request: &Value) -> Result<Value, EngineError> {
    if !is_a2a(&request["agentType"]) {
        return Err(EngineError::InvalidInput(
            "A2A agent-card discovery requires agentType 'a2a'".into(),
        ));
    }
    let Some(url) = text(&request["agentUrl"]) else {
        return Err(EngineError::InvalidInput(
            "A2A agent-card discovery requires 'agentUrl'".into(),
        ));
    };
    agent_card(url, &headers(request))
        .await
        .map_err(|e| EngineError::Internal(e.reason))
}

pub(super) async fn card(run: &Run) -> Outcome {
    if !is_a2a(&run.input["agentType"]) {
        let kind = super::chat::plain(&run.input["agentType"]);
        return Outcome::terminal(format!(
            "Unsupported agentType '{kind}' (only 'a2a' is supported)"
        ));
    }
    let Some(url) = text(&run.input["agentUrl"]) else {
        return Outcome::terminal("GET_AGENT_CARD requires 'agentUrl'");
    };
    match agent_card(url, &headers(&run.input)).await {
        Ok(card) => Outcome::done(json!({ "agentCard": card })),
        Err(e) if e.terminal => Outcome::terminal(e.reason),
        Err(e) => Outcome::failed(format!("Task execution failed: {}", e.reason)),
    }
}

/// How a callback changes the AGENT task it is for.
pub(super) enum Called {
    Unauthorised,
    Unreachable,
    NothingNew,
    Ended(Outcome),
}

/// A remote agent says that something changed. What changed is asked, not believed.
pub(super) async fn called_back(run: &Run, token: Option<&str>, open: bool) -> Called {
    let stored = run.output["pushToken"].as_str().unwrap_or_default();
    let expired = stored
        .rsplit_once(':')
        .and_then(|(_, expires)| expires.parse::<i64>().ok())
        .is_some_and(|expires| Utc::now().timestamp_millis() > expires);
    if stored.is_empty() || expired || !token.is_some_and(|token| same_secret(token, stored)) {
        return Called::Unauthorised;
    }
    if !open {
        return Called::NothingNew;
    }
    let headers = headers(&run.input);
    let (Some(id), Ok(endpoint)) = (text(&run.output["taskId"]), endpoint(run, &headers).await)
    else {
        return Called::NothingNew;
    };
    match (Agent {
        endpoint: &endpoint,
        headers: &headers,
    })
    .task(id, &run.input["historyLength"])
    .await
    {
        Err(_) => Called::Unreachable,
        Ok(task) => match progress(&run.input, run.output.clone(), &task) {
            Outcome {
                again_after: Some(_),
                ..
            } => Called::NothingNew,
            outcome => Called::Ended(outcome),
        },
    }
}

/// Compares in the same time wherever the texts differ.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |different, (a, b)| different | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn metadata_addresses_and_other_schemes_are_refused() {
        for (url, reason) in [
            ("http://169.254.169.254/x", "SSRF blocked: 169.254.169.254"),
            ("http://[::ffff:169.254.169.254]/", "SSRF blocked"),
            ("http://[fd00:ec2::254]/", "SSRF blocked"),
            ("ftp://x", "must use http or https, got: ftp"),
            ("nope", "is not a valid URL"),
        ] {
            let failure = checked(url).await.expect_err(url);
            assert!(
                failure.terminal && failure.reason.contains(reason),
                "{url}: {}",
                failure.reason
            );
        }
        assert!(checked("http://127.0.0.1:1/a2a").await.is_ok());
    }

    #[test]
    fn states_are_read_in_every_spelling() {
        let task = |state: &str| json!({ "status": { "state": state } });
        assert_eq!(state(&task("TASK_STATE_INPUT_REQUIRED")), "input-required");
        assert_eq!(state(&task("")), "unknown");
    }

    #[test]
    fn a_remote_task_decides_how_the_task_ends() {
        let with = |state: &str| {
            let message = json!({ "parts": [{ "text": "why" }] });
            progress(
                &json!({}),
                json!({}),
                &json!({ "id": "r", "status": { "state": state, "message": message } }),
            )
        };
        assert_eq!(with("working").again_after, Some(5));
        assert_eq!(with("input-required").status, "COMPLETED");
        assert_eq!(
            with("rejected").reason.unwrap(),
            "Remote agent task ended in state 'rejected': why"
        );
        assert_eq!(
            (
                with("canceled").status,
                with("completed").output["text"].clone()
            ),
            ("CANCELED", json!("why"))
        );
    }

    #[test]
    fn streamed_events_become_one_task() {
        let task = joined(vec![
            json!({ "kind": "status-update", "taskId": "t", "contextId": "c", "status": { "state": "working" } }),
            json!({ "kind": "artifact-update", "artifact": { "artifactId": "a", "parts": [{ "text": "one" }] } }),
            json!({ "kind": "artifact-update", "append": true, "artifact": { "artifactId": "a", "parts": [{ "text": "two" }] } }),
            json!({ "kind": "status-update", "status": { "state": "completed" } }),
        ])
        .unwrap();
        assert_eq!(
            (state(&task), task_text(&task).unwrap()),
            ("completed".into(), "one\ntwo".into())
        );
        assert!(joined(vec![]).is_none());
    }

    #[test]
    fn a_card_keeps_only_what_the_protocol_knows() {
        let card = tidy_card(&json!({ "name": "n", "secret": 1, "capabilities": {} }));
        assert_eq!(
            (&card["secret"], &card["capabilities"]["streaming"]),
            (&Value::Null, &json!(false))
        );
    }
}
