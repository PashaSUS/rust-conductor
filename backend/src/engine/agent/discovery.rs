//! What agents find out while they run: the tools of MCP servers, the operations of HTTP
//! APIs, and documents a planner reads.
//!
//! Follows `MCPService`, `ListApiToolsTask` and `PlannerContextFetchTask` of Conductor OSS
//! (Apache License 2.0).

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

use super::remote::causes;
use super::task::Outcome;

const MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_CACHED_BYTES: usize = 1024 * 1024;
const SPEC_PATHS: [&str; 6] = [
    "/openapi.json",
    "/swagger.json",
    "/v3/api-docs",
    "/swagger/v1/swagger.json",
    "/api-docs",
    "/.well-known/openapi.json",
];

/// Redirects are followed here, where credentials can be kept from other servers.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_default()
});

struct Fetched {
    status: u16,
    etag: Option<String>,
    body: String,
}

/// Header names and values of a task's input.
pub(super) fn headers(input: &Value) -> Vec<(String, String)> {
    let headers = input["headers"].as_object().into_iter().flatten();
    headers
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), super::chat::plain(v)))
        .collect()
}

async fn fetch(
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<&Value>,
) -> Result<Fetched, String> {
    let mut url = Url::parse(url).map_err(|e| format!("{e}: {url}"))?;
    let has_credentials = headers.iter().any(|(name, _)| {
        ["authorization", "cookie", "proxy-authorization"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
    });
    for _ in 0..=MAX_REDIRECTS {
        let mut request = CLIENT.request(method.clone(), url.clone());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let mut response = request.send().await.map_err(|e| causes(&e))?;
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        };
        if response.status().is_redirection()
            && response.status() != reqwest::StatusCode::NOT_MODIFIED
        {
            let target = header("location").and_then(|to| url.join(&to).ok());
            let target = target.ok_or("the server redirects without a valid Location")?;
            if has_credentials && target.origin() != url.origin() {
                return Err("Refusing to forward credentials across a redirect".into());
            }
            url = target;
            continue;
        }
        let (status, etag) = (response.status().as_u16(), header("etag"));
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| causes(&e))? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_BYTES {
                return Err("the response exceeds the 10 MiB limit".into());
            }
        }
        return Ok(Fetched {
            status,
            etag,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    Err("the server exceeded the redirect limit".into())
}

/// The data of a server-sent event stream that holds one message.
pub(super) fn event_data(body: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    for line in body.lines().chain([""]) {
        if let Some(text) = line.strip_prefix("data:") {
            data.push(text.strip_prefix(' ').unwrap_or(text));
        } else if line.is_empty() && !data.is_empty() {
            events.push(data.join("\n"));
            data.clear();
        }
    }
    events
}

// ── MCP ──────────────────────────────────────────────────────────────────────

async fn mcp(input: &Value, method: &str, params: Value) -> Result<Value, String> {
    let server = input["mcpServer"].as_str().unwrap_or_default();
    let mut headers = headers(input);
    headers.push((
        "Accept".into(),
        "application/json, text/event-stream".into(),
    ));
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let answer = fetch(Method::POST, server, &headers, Some(&request)).await?;
    if !(200..300).contains(&answer.status) {
        return Err(format!(
            "HTTP {} error from MCP server: {}",
            answer.status, answer.body
        ));
    }
    let answer: Value = match serde_json::from_str(&answer.body) {
        Ok(answer) => answer,
        // The answer can come after notifications.
        Err(_) => event_data(&answer.body)
            .iter()
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|m| m.get("result").is_some() || m.get("error").is_some())
            .ok_or_else(|| format!("No data found in SSE response: {}", answer.body))?,
    };
    if let Some(error) = answer.get("error").filter(|e| !e.is_null()) {
        return Err(format!("JSON-RPC error: {error}"));
    }
    match answer.get("result") {
        Some(result) => Ok(result.clone()),
        None => Err("Invalid JSON-RPC response: missing 'result' field".into()),
    }
}

pub(super) async fn list_mcp_tools(input: &Value) -> Outcome {
    let listed = mcp(input, "tools/list", json!({})).await.and_then(|result| match result["tools"].as_array() {
        Some(tools) => Ok(tools
            .iter()
            .map(|t| json!({ "name": t["name"], "description": t["description"], "inputSchema": t["inputSchema"] }))
            .collect::<Value>()),
        None => Err("Invalid response: 'tools' field is missing or not an array".into()),
    });
    match listed {
        Ok(tools) => Outcome::done(json!({ "tools": tools })),
        Err(e) => {
            let server = input["mcpServer"].as_str().unwrap_or_default();
            Outcome::failed(format!(
                "Task execution failed: Failed to list MCP tools from {server}: {e}"
            ))
        }
    }
}

pub(super) async fn call_mcp_tool(input: &Value) -> Outcome {
    let name = input["method"].as_str().unwrap_or_default();
    let arguments = Some(&input["arguments"])
        .filter(|a| a.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    match mcp(
        input,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
    .await
    {
        Ok(result) => {
            let mut content = result["content"].as_array().cloned().unwrap_or_default();
            for item in &mut content {
                if let Some(text) = item["text"].as_str() {
                    item["parsed"] = serde_json::from_str(text).unwrap_or_else(|_| text.into());
                }
            }
            Outcome::done(json!({ "content": content, "isError": result["isError"] == true }))
        }
        Err(e) => {
            let server = input["mcpServer"].as_str().unwrap_or_default();
            Outcome::failed(format!(
                "Task execution failed: Failed to call MCP tool '{name}' on {server}: {e}"
            ))
        }
    }
}

// ── HTTP APIs ────────────────────────────────────────────────────────────────

pub(super) async fn list_api_tools(input: &Value) -> Outcome {
    let failed = |reason: String| Outcome {
        output: json!({ "error": reason }),
        ..Outcome::failed(reason)
    };
    let Some(url) = input["specUrl"]
        .as_str()
        .filter(|url| !url.trim().is_empty())
    else {
        return failed("Missing required input parameter 'specUrl'".into());
    };
    let headers = headers(input);
    let mut found = fetch_spec(url, &headers)
        .await
        .map(|spec| (url.to_string(), spec));
    if let (None, Ok(parsed)) = (&found, Url::parse(url)) {
        for path in SPEC_PATHS {
            let candidate = format!("{}{path}", parsed.origin().ascii_serialization());
            if let Some(spec) = fetch_spec(&candidate, &headers).await {
                found = Some((candidate, spec));
                break;
            }
        }
    }
    let Some((url, spec)) = found else {
        return failed(format!(
            "Could not retrieve a valid API spec from {url} (also tried well-known paths)"
        ));
    };
    match describe_api(&spec, &url) {
        Some(output) => Outcome::done(output),
        None => failed(format!("Unrecognised API spec format from {url}")),
    }
}

async fn fetch_spec(url: &str, headers: &[(String, String)]) -> Option<Value> {
    let answer = fetch(Method::GET, url, headers, None).await.ok()?;
    if answer.status >= 400 {
        None
    } else {
        serde_json::from_str(&answer.body).ok()
    }
}

fn describe_api(spec: &Value, url: &str) -> Option<Value> {
    let origin = Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    if spec["openapi"]
        .as_str()
        .is_some_and(|v| v.starts_with("3."))
    {
        let server = spec["servers"][0]["url"]
            .as_str()
            .filter(|s| !s.trim().is_empty());
        let base = match server {
            Some(server) if Url::parse(server).is_ok() => server.to_string(),
            Some(server) => Url::parse(&origin)
                .and_then(|o| o.join(server))
                .map(String::from)
                .unwrap_or(origin),
            None => origin,
        };
        Some(json!({ "tools": operations(spec, true), "baseUrl": base, "format": "openapi3" }))
    } else if spec["swagger"] == "2.0" {
        let path = spec["basePath"].as_str().unwrap_or_default();
        let base = match spec["host"].as_str().filter(|host| !host.trim().is_empty()) {
            Some(host) => format!(
                "{}://{host}{path}",
                spec["schemes"][0].as_str().unwrap_or("https")
            ),
            None => format!("{origin}{path}"),
        };
        Some(json!({ "tools": operations(spec, false), "baseUrl": base, "format": "swagger2" }))
    } else if !spec["info"]["_postman_id"].is_null() || spec["item"].is_array() {
        let mut tools = Vec::new();
        postman(&spec["item"], "", &mut tools);
        let base = postman_origin(&spec["item"]).unwrap_or_default();
        Some(json!({ "tools": tools, "baseUrl": base, "format": "postman" }))
    } else {
        None
    }
}

/// Lower case, with one `_` for every run of other characters.
fn slug(text: &str, keep_underscores: bool) -> String {
    let mut slug = String::new();
    for c in text
        .chars()
        .filter(|c| keep_underscores || !matches!(c, '{' | '}'))
    {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !keep_underscores && c != '/' || !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let slug = slug.strip_prefix('_').unwrap_or(&slug);
    slug.strip_suffix('_').unwrap_or(slug).into()
}

fn operations(spec: &Value, version3: bool) -> Vec<Value> {
    let mut tools = Vec::new();
    for (path, methods) in spec["paths"].as_object().into_iter().flatten() {
        for (method, operation) in methods.as_object().into_iter().flatten() {
            let method = method.to_uppercase();
            if !matches!(
                method.as_str(),
                "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS" | "TRACE"
            ) {
                continue;
            }
            let id = operation["operationId"]
                .as_str()
                .filter(|id| !id.trim().is_empty());
            let name = id.map_or_else(
                || format!("{}_{}", method.to_lowercase(), slug(path, false)),
                String::from,
            );
            let about = operation["summary"]
                .as_str()
                .or(operation["description"].as_str())
                .unwrap_or_default();
            tools.push(json!({
                "name": name, "description": about, "method": method, "path": path,
                "inputSchema": operation_schema(spec, operation, version3),
            }));
        }
    }
    tools
}

/// Follow a `$ref` inside the same document.
fn resolved<'a>(spec: &'a Value, value: &'a Value) -> &'a Value {
    let mut value = value;
    for _ in 0..10 {
        match value["$ref"]
            .as_str()
            .and_then(|r| r.strip_prefix('#'))
            .and_then(|r| spec.pointer(r))
        {
            Some(target) => value = target,
            None => break,
        }
    }
    value
}

fn property(schema: &Value, about: &Value, place: &str) -> Value {
    let mut property = Map::new();
    property.insert(
        "type".into(),
        schema["type"].as_str().unwrap_or("string").into(),
    );
    if let Some(format) = schema.get("format") {
        property.insert("format".into(), super::chat::plain(format).into());
    }
    if let Some(allowed) = schema["enum"].as_array() {
        property.insert(
            "enum".into(),
            allowed.iter().map(super::chat::plain).collect(),
        );
    }
    property.insert("in".into(), place.into());
    if let Some(about) = about.as_str() {
        property.insert("description".into(), about.into());
    }
    Value::Object(property)
}

fn operation_schema(spec: &Value, operation: &Value, version3: bool) -> Value {
    let mut properties = Map::new();
    let mut required: Vec<Value> = Vec::new();
    let mut body = None;
    for parameter in operation["parameters"].as_array().into_iter().flatten() {
        let parameter = resolved(spec, parameter);
        let place = parameter["in"].as_str().unwrap_or_default();
        if !version3 && place == "body" {
            body = parameter.get("schema");
            continue;
        }
        let Some(name) = parameter["name"].as_str().filter(|n| !n.trim().is_empty()) else {
            continue;
        };
        let schema = parameter
            .get("schema")
            .map_or(parameter, |schema| resolved(spec, schema));
        properties.insert(
            name.into(),
            property(schema, &parameter["description"], place),
        );
        if parameter["required"] == true {
            required.push(name.into());
        }
    }
    if version3
        && let Some(content) = resolved(spec, &operation["requestBody"])["content"].as_object()
    {
        let media = content
            .get("application/json")
            .or_else(|| content.values().next());
        body = media.and_then(|m| m.get("schema"));
    }
    if let Some(body) = body.map(|body| resolved(spec, body)) {
        if let Some(fields) = body["properties"].as_object() {
            for (name, field) in fields {
                let field = resolved(spec, field);
                properties.insert(name.clone(), property(field, &field["description"], "body"));
            }
            required.extend(body["required"].as_array().into_iter().flatten().cloned());
        } else {
            let kind = body["type"].as_str().unwrap_or("object");
            properties.insert("body".into(), json!({ "type": kind, "in": "body" }));
        }
    }
    let mut schema = json!({ "type": "object", "properties": properties });
    if !required.is_empty() {
        schema["required"] = required.into();
    }
    schema
}

fn postman_url(request: &Value) -> Option<&str> {
    request["url"]
        .as_str()
        .or_else(|| request["url"]["raw"].as_str())
}

fn postman_origin(items: &Value) -> Option<String> {
    items.as_array()?.iter().find_map(|item| {
        let own = postman_url(&item["request"]).and_then(|url| Url::parse(url).ok());
        own.map(|url| url.origin().ascii_serialization())
            .or_else(|| postman_origin(&item["item"]))
    })
}

fn postman(items: &Value, prefix: &str, tools: &mut Vec<Value>) {
    for item in items.as_array().into_iter().flatten() {
        let name = item["name"].as_str().unwrap_or("unnamed");
        let name = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}_{name}")
        };
        if item["item"].is_array() {
            postman(&item["item"], &name, tools);
            continue;
        }
        let Some(request) = item.get("request") else {
            continue;
        };
        let url = postman_url(request).unwrap_or_default();
        let about = item["description"]
            .as_str()
            .or(request["description"].as_str())
            .unwrap_or_default();
        tools.push(json!({
            "name": slug(&name, true),
            "description": about,
            "method": request.as_str().or(request["method"].as_str()).unwrap_or("GET").to_uppercase(),
            "path": Url::parse(url).map(|u| u.path().to_string()).unwrap_or_else(|_| url.into()),
            "inputSchema": postman_schema(request),
        }));
    }
}

fn postman_schema(request: &Value) -> Value {
    let mut properties = Map::new();
    let body = &request["body"];
    match body["mode"].as_str() {
        Some("raw") => {
            let raw = body["raw"].as_str().unwrap_or_default();
            match serde_json::from_str::<Value>(raw) {
                Ok(Value::Object(fields)) => {
                    for (name, value) in fields {
                        let kind = match value {
                            Value::Bool(_) => "boolean",
                            Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
                            Value::Number(_) => "number",
                            Value::Array(_) => "array",
                            Value::Object(_) => "object",
                            _ => "string",
                        };
                        properties.insert(name, json!({ "type": kind }));
                    }
                }
                Err(_) if !raw.trim().is_empty() => {
                    properties.insert("body".into(), json!({ "type": "string" }));
                }
                _ => {}
            }
        }
        Some(mode @ ("urlencoded" | "formdata")) => {
            for field in body[mode].as_array().into_iter().flatten() {
                properties.insert(
                    field["key"].as_str().unwrap_or("unknown").into(),
                    json!({ "type": "string" }),
                );
            }
        }
        _ => {}
    }
    for field in request["url"]["query"].as_array().into_iter().flatten() {
        let name = field["key"].as_str().unwrap_or("unknown");
        properties.insert(name.into(), json!({ "type": "string", "in": "query" }));
    }
    json!({ "type": "object", "properties": properties })
}

// ── Documents for a planner ──────────────────────────────────────────────────

struct Cached {
    body: String,
    status: u16,
    etag: Option<String>,
    until: Instant,
}

static CONTEXTS: LazyLock<Mutex<lru::LruCache<String, Cached>>> = LazyLock::new(|| {
    Mutex::new(lru::LruCache::new(
        std::num::NonZeroUsize::new(256).expect("not zero"),
    ))
});

fn contexts() -> std::sync::MutexGuard<'static, lru::LruCache<String, Cached>> {
    CONTEXTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) async fn fetch_context(input: &Value) -> Outcome {
    let failed = |reason: String| Outcome {
        output: json!({ "error": reason }),
        ..Outcome::failed(reason)
    };
    let done = |body: &str, status: u16, hit: bool| {
        Outcome::done(
            json!({ "response": { "body": body, "statusCode": status }, "cache_hit": hit }),
        )
    };
    let Some(url) = input["url"].as_str().filter(|url| !url.trim().is_empty()) else {
        return failed("Missing required input parameter 'url'".into());
    };
    let ttl = &input["ttl_seconds"];
    let ttl = ttl
        .as_u64()
        .or_else(|| ttl.as_str()?.parse().ok())
        .unwrap_or(60);
    let ttl = Duration::from_secs(ttl.clamp(1, 7 * 86_400));
    let required = input["required"] != false;
    let mut headers = headers(input);
    headers.sort();
    let key = format!("{url}\0{headers:?}");

    let mut stale = None;
    if let Some(known) = contexts().get(&key) {
        if known.until > Instant::now() {
            return done(&known.body, known.status, true);
        }
        stale = known.etag.clone();
    }
    if let Some(etag) = &stale {
        headers.push(("If-None-Match".into(), etag.clone()));
    }
    match fetch(Method::GET, url, &headers, None).await {
        Ok(answer) if answer.status == 304 && stale.is_some() => match contexts().get_mut(&key) {
            Some(known) => {
                known.until = Instant::now() + ttl;
                done(&known.body, known.status, true)
            }
            None => failed(format!("PLANNER_CONTEXT_FETCH {url} returned status 304")),
        },
        Ok(answer) if (200..300).contains(&answer.status) => {
            if answer.body.len() <= MAX_CACHED_BYTES {
                let (body, etag) = (answer.body.clone(), answer.etag);
                contexts().put(
                    key,
                    Cached {
                        body,
                        status: answer.status,
                        etag,
                        until: Instant::now() + ttl,
                    },
                );
            }
            done(&answer.body, answer.status, false)
        }
        Ok(answer) if required => failed(format!(
            "PLANNER_CONTEXT_FETCH {url} returned status {}",
            answer.status
        )),
        Err(e) if required => failed(format!("PLANNER_CONTEXT_FETCH {url} failed: {e}")),
        Ok(answer) => done("", answer.status, false),
        Err(_) => done("", 0, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operations_of_an_openapi_document_become_tools() {
        let spec = json!({
            "openapi": "3.0.1", "servers": [{ "url": "/v1" }],
            "components": { "schemas": { "Pet": { "required": ["name"], "properties": { "name": { "type": "string" } } } } },
            "paths": { "/pets/{id}": {
                "parameters": [],
                "put": {
                    "summary": "Change a pet",
                    "parameters": [{ "name": "id", "in": "path", "required": true, "schema": { "type": "integer" } }],
                    "requestBody": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pet" } } } }
                }
            } }
        });
        let api = describe_api(&spec, "http://shop/openapi.json").unwrap();
        assert_eq!(api["baseUrl"], "http://shop/v1");
        let tool = &api["tools"][0];
        assert_eq!(
            (&tool["name"], &tool["method"]),
            (&json!("put_pets_id"), &json!("PUT"))
        );
        assert_eq!(tool["inputSchema"]["required"], json!(["id", "name"]));
        assert_eq!(tool["inputSchema"]["properties"]["name"]["in"], "body");
    }

    #[test]
    fn swagger_and_postman_documents_are_read_too() {
        let swagger = json!({ "swagger": "2.0", "host": "h", "basePath": "/b", "paths": { "/a/b": { "get": {} } } });
        let api = describe_api(&swagger, "http://x/swagger.json").unwrap();
        assert_eq!(
            (&api["baseUrl"], &api["tools"][0]["name"]),
            (&json!("https://h/b"), &json!("get_a_b"))
        );

        let postman = json!({ "item": [{ "name": "Users", "item": [{ "name": "Add one", "request": {
            "method": "post", "url": { "raw": "http://p:1/users?x=1", "query": [{ "key": "x" }] },
            "body": { "mode": "raw", "raw": "{\"age\":3}" }
        } }] }] });
        let api = describe_api(&postman, "http://x/p.json").unwrap();
        let tool = &api["tools"][0];
        assert_eq!(
            (&api["baseUrl"], &tool["name"]),
            (&json!("http://p:1"), &json!("users_add_one"))
        );
        assert_eq!(tool["inputSchema"]["properties"]["age"]["type"], "integer");
        assert!(describe_api(&json!({ "a": 1 }), "http://x").is_none());
    }

    #[test]
    fn events_are_split_at_empty_lines() {
        assert_eq!(
            event_data(": hi\ndata: {\"a\":\ndata: 1}\n\nevent: x\ndata:2"),
            ["{\"a\":\n1}", "2"]
        );
    }
}
