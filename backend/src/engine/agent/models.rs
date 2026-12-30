//! Clients of the language model providers. Requests have the form that Conductor OSS
//! 3.34.12 (Apache License 2.0) sends, so agents behave the same on both.
//!
//! A provider is set up with its environment variables, `OPENAI_API_KEY` for example.

use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};

use super::chat::{continue_from, plain};
use super::remote::causes;

const DEFAULT_MAX_TOKENS: i64 = 8192;
const MAX_MEDIA_BYTES: usize = 20 * 1024 * 1024;
/// Models that only think adaptively, by a part of their name.
const ADAPTIVE_THINKING: [&str; 3] = ["opus", "fable", "mythos"];

/// Answers can take minutes, but a connection must not.
pub(super) static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .build()
        .unwrap_or_default()
});

#[derive(Clone, Copy, PartialEq)]
enum Api {
    /// OpenAI's Responses API.
    Responses,
    Azure,
    Anthropic,
    /// `/chat/completions` below this path.
    Chat(&'static str),
    Cohere,
    Gemini,
    Ollama,
}

struct Provider {
    names: &'static [&'static str],
    key: &'static str,
    base: &'static str,
    default_base: &'static str,
    api: Api,
}

const PROVIDERS: [Provider; 10] = [
    provider(
        &["openai"],
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "https://api.openai.com/v1",
        Api::Responses,
    ),
    provider(
        &["anthropic"],
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "https://api.anthropic.com",
        Api::Anthropic,
    ),
    provider(
        &["gemini", "google_gemini"],
        "GEMINI_API_KEY",
        "GEMINI_BASE_URL",
        "https://generativelanguage.googleapis.com",
        Api::Gemini,
    ),
    provider(
        &["azureopenai", "azure_openai"],
        "AZURE_OPENAI_API_KEY",
        "AZURE_OPENAI_BASE_URL",
        "",
        Api::Azure,
    ),
    provider(
        &["mistral"],
        "MISTRAL_API_KEY",
        "MISTRAL_BASE_URL",
        "https://api.mistral.ai",
        Api::Chat("/v1"),
    ),
    provider(
        &["cohere"],
        "COHERE_API_KEY",
        "COHERE_BASE_URL",
        "https://api.cohere.ai",
        Api::Cohere,
    ),
    provider(
        &["grok"],
        "XAI_API_KEY",
        "GROK_BASE_URL",
        "https://api.x.ai",
        Api::Chat("/v1"),
    ),
    provider(
        &["perplexity"],
        "PERPLEXITY_API_KEY",
        "PERPLEXITY_BASE_URL",
        "https://api.perplexity.ai",
        Api::Chat(""),
    ),
    provider(
        &["huggingface"],
        "HUGGINGFACE_API_KEY",
        "HUGGINGFACE_BASE_URL",
        "https://router.huggingface.co/v1",
        Api::Responses,
    ),
    provider(
        &["ollama"],
        "",
        "OLLAMA_BASE_URL",
        "http://localhost:11434",
        Api::Ollama,
    ),
];

const fn provider(
    names: &'static [&'static str],
    key: &'static str,
    base: &'static str,
    default_base: &'static str,
    api: Api,
) -> Provider {
    Provider {
        names,
        key,
        base,
        default_base,
        api,
    }
}

fn env(name: &str) -> Option<String> {
    let value = if name.is_empty() {
        None
    } else {
        std::env::var(name).ok()
    };
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl Provider {
    fn find(name: &str) -> Option<&'static Provider> {
        PROVIDERS
            .iter()
            .find(|p| p.names.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    fn configured(&self) -> bool {
        self.api == Api::Ollama || env(self.key).is_some()
    }
}

/// Which providers can be used, for `GET /api/providers/status`.
pub(crate) async fn provider_status() -> Value {
    let mut providers = Vec::new();
    for name in [
        "openai",
        "anthropic",
        "gemini",
        "azureopenai",
        "aws_bedrock",
        "mistral",
        "cohere",
        "grok",
        "perplexity",
        "huggingface",
        "ollama",
    ] {
        let known = Provider::find(name);
        let mut entry =
            json!({ "name": name, "configured": known.is_some_and(Provider::configured) });
        let mut base = known.and_then(|p| env(p.base));
        if name == "ollama" {
            let url = base.get_or_insert_with(|| "http://localhost:11434".into());
            let probe = CLIENT
                .get(url.as_str())
                .timeout(Duration::from_secs(2))
                .send()
                .await;
            entry["reachable"] = probe.is_ok().into();
        }
        if let Some(base) = base {
            entry["baseUrl"] = base.into();
        }
        providers.push(entry);
    }
    json!({ "managedByHost": false, "providers": providers })
}

struct Media {
    mime: String,
    base64: String,
}

impl Media {
    fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.base64)
    }
}

/// A tool call of the model. The arguments are JSON text.
struct Call {
    id: String,
    name: String,
    arguments: String,
}

impl Call {
    fn parsed(&self) -> Value {
        serde_json::from_str(&self.arguments)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    }
}

struct Returned {
    id: String,
    name: String,
    output: String,
}

enum Turn {
    System(String),
    User(String, Vec<Media>),
    Assistant(String),
    Calls(Vec<Call>),
    Results(Vec<Returned>),
}

#[derive(Default)]
struct Reply {
    text: String,
    calls: Vec<Call>,
    finish: String,
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: Option<i64>,
    response_id: Option<String>,
    reasoning: Vec<String>,
    reasoning_tokens: Option<i64>,
}

/// Ask the model of a chat task. The input is one that [`super::chat::prepare`] completed.
pub(super) async fn chat(input: &Value) -> Result<Value, String> {
    let name = input["llmProvider"].as_str().unwrap_or_default();
    let missing = || format!("no configuration found for: {name}");
    let provider = Provider::find(name).ok_or_else(missing)?;
    let key = env(provider.key);
    if key.is_none() && provider.api != Api::Ollama {
        return Err(missing());
    }
    let own_base = input["baseUrl"]
        .as_str()
        .filter(|url| !url.trim().is_empty())
        .map(String::from);
    let base = own_base
        .or_else(|| env(provider.base))
        .unwrap_or_else(|| provider.default_base.into());
    if base.is_empty() {
        return Err(missing());
    }
    let turns = turns(input).await?;
    let request = Request {
        input,
        turns,
        base: base.trim_end_matches('/'),
        key: key.as_deref().unwrap_or_default(),
    };
    let reply = match provider.api {
        Api::Responses | Api::Azure => request.responses(provider.api == Api::Azure, name).await?,
        Api::Anthropic => request.anthropic().await?,
        Api::Chat(path) => request.chat_completions(path, name).await?,
        Api::Cohere => request.cohere().await?,
        Api::Gemini => request.gemini().await?,
        Api::Ollama => request.ollama().await?,
    };
    answer(input, reply)
}

/// The input of an LLM_TEXT_COMPLETE task as that of a chat.
pub(super) fn text_as_chat(input: &Value) -> Value {
    let mut chat = input.clone();
    let prompt = ["promptName", "prompt"]
        .iter()
        .map(|key| &input[*key])
        .find(|v| !v.is_null());
    let mut prompt = prompt.map(plain).unwrap_or_default();
    for (name, value) in input["promptVariables"].as_object().into_iter().flatten() {
        prompt = prompt.replace(&format!("${{{name}}}"), &plain(value));
    }
    chat["instructions"] = prompt.into();
    chat["messages"] = json!([{ "role": "user", "message": "use the instructions given to generate the response." }]);
    chat
}

fn strings<'a>(value: &'a Value, key: &str) -> Vec<&'a str> {
    value[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The name of the tool that a call was really about, when its input nests it.
fn nested_method(input: &Value) -> Option<String> {
    input
        .as_object()?
        .values()
        .find_map(|v| v.as_object()?.get("method")?.as_str().map(String::from))
}

async fn turns(input: &Value) -> Result<Vec<Turn>, String> {
    let mut turns = Vec::new();
    if let Some(text) = input["instructions"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
    {
        turns.push(Turn::System(text.into()));
    }
    for message in input["messages"].as_array().into_iter().flatten() {
        let text = plain(&message["message"]);
        let calls = message["toolCalls"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let named = |call: &Value| {
            let name =
                nested_method(&call["inputParameters"]).unwrap_or_else(|| plain(&call["name"]));
            (plain(&call["taskReferenceName"]), name)
        };
        turns.push(match message["role"].as_str().unwrap_or("user") {
            "system" => Turn::System(text),
            "assistant" => Turn::Assistant(text),
            "tool_call" => Turn::Calls(
                calls
                    .iter()
                    .map(|call| {
                        let (id, name) = named(call);
                        let given = &call["inputParameters"];
                        let arguments = if given.is_null() {
                            "{}".into()
                        } else {
                            given.to_string()
                        };
                        Call {
                            id,
                            name,
                            arguments,
                        }
                    })
                    .collect(),
            ),
            "tool" => Turn::Results(
                calls
                    .iter()
                    .map(|call| {
                        let (id, name) = named(call);
                        Returned {
                            id,
                            name,
                            output: call["output"].to_string(),
                        }
                    })
                    .collect(),
            ),
            _ => {
                let mut media = Vec::new();
                for item in strings(message, "media")
                    .into_iter()
                    .filter(|item| !item.trim().is_empty())
                {
                    media.push(load_media(item, message["mimeType"].as_str()).await?);
                }
                Turn::User(text, media)
            }
        });
    }
    // Providers want the last word to be the user's.
    match turns.last() {
        None | Some(Turn::User(..)) => {}
        Some(Turn::Assistant(text)) => {
            let text = continue_from(text);
            turns.pop();
            turns.push(Turn::User(text, vec![]));
        }
        Some(_) => turns.push(Turn::User(continue_from(""), vec![])),
    }
    Ok(turns)
}

async fn load_media(item: &str, mime: Option<&str>) -> Result<Media, String> {
    if let Some((kind, data)) = item
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    {
        return Ok(Media {
            mime: kind.into(),
            base64: data.into(),
        });
    }
    if !item.starts_with("http://") && !item.starts_with("https://") {
        return Ok(Media {
            mime: mime.unwrap_or("application/octet-stream").into(),
            base64: item.into(),
        });
    }
    let failed = |e: String| format!("Could not load media from {item}: {e}");
    let mut response = CLIENT
        .get(item)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| failed(causes(&e)))?;
    let sent = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok());
    let sent = sent
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_string());
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| failed(causes(&e)))? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_MEDIA_BYTES {
            return Err(failed("it is larger than 20 MB".into()));
        }
    }
    let mime = mime
        .map(String::from)
        .or(sent)
        .unwrap_or_else(|| "application/octet-stream".into());
    Ok(Media {
        mime,
        base64: BASE64.encode(bytes),
    })
}

/// Fields that a provider only gets when they have a value.
fn with_options(mut body: Value, options: &[(&str, Value)]) -> Value {
    for (name, value) in options {
        let empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
        if !empty {
            body[*name] = value.clone();
        }
    }
    body
}

struct Request<'a> {
    input: &'a Value,
    turns: Vec<Turn>,
    base: &'a str,
    key: &'a str,
}

impl Request<'_> {
    fn option(&self, name: &str) -> Value {
        self.input[name].clone()
    }

    fn model(&self) -> &str {
        self.input["model"].as_str().unwrap_or_default()
    }

    fn max_tokens(&self) -> i64 {
        self.input["maxTokens"]
            .as_i64()
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_TOKENS)
    }

    fn tools(&self, describe: impl Fn(&Value, Value) -> Value) -> Vec<Value> {
        let tools = self.input["tools"].as_array().into_iter().flatten();
        tools
            .map(|tool| {
                let schema = Some(&tool["inputSchema"])
                    .filter(|s| s.is_object())
                    .cloned();
                describe(tool, schema.unwrap_or_else(|| json!({ "type": "object" })))
            })
            .collect()
    }

    fn system(&self) -> Option<String> {
        let texts: Vec<&str> = self
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::System(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (!texts.is_empty()).then(|| texts.join("\n"))
    }

    /// `api` and `call` name the API and what failed in the messages people see.
    async fn send(
        &self,
        url: String,
        headers: &[(&str, String)],
        body: &Value,
        call: &str,
        api: &str,
    ) -> Result<Value, String> {
        let mut request = CLIENT.post(url).json(body);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let failed = |reason: String| format!("{call} failed: {reason} — caused by: {reason}");
        let response = request.send().await.map_err(|e| failed(causes(&e)))?;
        let status = response.status();
        let text = response.text().await.map_err(|e| failed(causes(&e)))?;
        if !status.is_success() {
            return Err(failed(format!(
                "{api} failed with status {}: {text}",
                status.as_u16()
            )));
        }
        serde_json::from_str(&text).map_err(|e| failed(format!("the answer is not JSON: {e}")))
    }

    fn bearer(&self) -> (&'static str, String) {
        ("Authorization", format!("Bearer {}", self.key))
    }

    async fn responses(&self, azure: bool, provider: &str) -> Result<Reply, String> {
        let mut items = Vec::new();
        for turn in &self.turns {
            match turn {
                Turn::System(_) => {}
                Turn::User(text, media) if media.is_empty() => {
                    items.push(json!({ "type": "message", "role": "user", "content": text }));
                }
                Turn::User(text, media) => {
                    let mut parts = Vec::new();
                    if !text.trim().is_empty() {
                        parts.push(json!({ "type": "input_text", "text": text }));
                    }
                    parts.extend(media.iter().map(|m| json!({ "type": "input_image", "image_url": m.data_url() })));
                    items.push(json!({ "type": "message", "role": "user", "content": parts }));
                }
                Turn::Assistant(text) => {
                    if !text.trim().is_empty() {
                        items.push(json!({ "type": "message", "role": "assistant", "content": text }));
                    }
                }
                Turn::Calls(calls) => items.extend(calls.iter().map(|call| {
                    json!({ "type": "function_call", "call_id": call.id, "name": call.name, "arguments": call.arguments })
                })),
                Turn::Results(results) => items.extend(
                    results.iter().map(|r| json!({ "type": "function_call_output", "call_id": r.id, "output": r.output })),
                ),
            }
        }
        let mut tools = Vec::new();
        if self.input["webSearch"] == true {
            tools.push(json!({ "type": "web_search" }));
        }
        if self.input["codeInterpreter"] == true {
            tools.push(json!({ "type": "code_interpreter", "container": { "type": "auto" } }));
        }
        let stores = strings(self.input, "fileSearchVectorStoreIds");
        if !stores.is_empty() {
            tools.push(json!({ "type": "file_search", "vector_store_ids": stores }));
        }
        tools.extend(self.tools(|tool, schema| {
            json!({ "type": "function", "name": tool["name"], "description": tool["description"], "parameters": schema })
        }));
        let reasons = ["o1", "o3", "o4", "gpt-5"]
            .iter()
            .any(|p| self.model().to_lowercase().starts_with(p));
        let hugging_face = provider.eq_ignore_ascii_case("huggingface");
        let reasoning = with_options(
            json!({}),
            &[
                ("effort", self.option("reasoningEffort")),
                ("summary", self.option("reasoningSummary")),
            ],
        );
        let body = with_options(
            json!({ "model": self.model(), "input": items }),
            &[
                ("instructions", self.system().into()),
                ("tools", tools.into()),
                ("previous_response_id", self.option("previousResponseId")),
                // Conductor never sends it to OpenAI, as many of its models refuse it.
                (
                    "temperature",
                    if hugging_face {
                        self.option("temperature")
                    } else {
                        Value::Null
                    },
                ),
                (
                    "top_p",
                    if reasons {
                        Value::Null
                    } else {
                        self.option("topP")
                    },
                ),
                ("max_output_tokens", self.max_tokens().into()),
                (
                    "reasoning",
                    if reasoning == json!({}) {
                        Value::Null
                    } else {
                        reasoning
                    },
                ),
                (
                    "text",
                    if self.input["jsonOutput"] == true {
                        json!({ "format": { "type": "json_object" } })
                    } else {
                        Value::Null
                    },
                ),
            ],
        );
        let url = match (azure, self.base) {
            (true, base) if !base.ends_with("/openai/v1") => format!("{base}/openai/v1/responses"),
            (false, base) if !base.ends_with("/v1") => format!("{base}/v1/responses"),
            (_, base) => format!("{base}/responses"),
        };
        let auth = if azure {
            ("api-key", self.key.to_string())
        } else {
            self.bearer()
        };
        let sent = self
            .send(
                url,
                &[auth],
                &body,
                "OpenAI Responses API call",
                "Responses API",
            )
            .await?;

        let mut reply = Reply {
            finish: match sent["status"].as_str() {
                None | Some("completed") => "STOP".into(),
                Some("incomplete") => "MAX_TOKENS".into(),
                Some("failed") => "ERROR".into(),
                Some(other) => other.to_uppercase(),
            },
            prompt_tokens: sent["usage"]["input_tokens"].as_i64().unwrap_or(0),
            completion_tokens: sent["usage"]["output_tokens"].as_i64().unwrap_or(0),
            total_tokens: Some(sent["usage"]["total_tokens"].as_i64().unwrap_or(0)),
            response_id: sent["id"].as_str().map(String::from),
            reasoning_tokens: sent
                .pointer("/usage/output_tokens_details/reasoning_tokens")
                .and_then(Value::as_i64),
            ..Default::default()
        };
        let mut texts = Vec::new();
        for item in sent["output"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("message") => {
                    let parts = item["content"].as_array().into_iter().flatten();
                    texts.extend(
                        parts
                            .filter(|p| p["type"] == "output_text")
                            .filter_map(|p| p["text"].as_str()),
                    );
                }
                Some("function_call") => {
                    reply.call(&item["call_id"], &item["name"], &item["arguments"])
                }
                Some("reasoning") => {
                    let parts = item["summary"].as_array().into_iter().flatten();
                    reply
                        .reasoning
                        .extend(parts.filter_map(|p| p["text"].as_str().map(String::from)));
                }
                _ => {}
            }
        }
        reply.text = texts.join("\n");
        Ok(reply)
    }

    async fn anthropic(&self) -> Result<Reply, String> {
        let mut messages = Vec::new();
        for turn in &self.turns {
            let (role, content) = match turn {
                Turn::System(_) => continue,
                Turn::User(text, media) if media.is_empty() => ("user", json!(text)),
                Turn::User(text, media) => {
                    let mut blocks = Vec::new();
                    if !text.trim().is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                    blocks.extend(media.iter().map(|m| {
                        json!({ "type": "image", "source": { "type": "base64", "media_type": m.mime, "data": m.base64 } })
                    }));
                    ("user", json!(blocks))
                }
                Turn::Assistant(text) if text.trim().is_empty() => continue,
                Turn::Assistant(text) => ("assistant", json!(text)),
                Turn::Calls(calls) => (
                    "assistant",
                    calls
                        .iter()
                        .map(|c| json!({ "type": "tool_use", "id": c.id, "name": c.name, "input": c.parsed() }))
                        .collect(),
                ),
                Turn::Results(results) => (
                    "user",
                    results
                        .iter()
                        .map(|r| json!({ "type": "tool_result", "tool_use_id": r.id, "content": r.output }))
                        .collect(),
                ),
            };
            messages.push(json!({ "role": role, "content": content }));
        }
        let mut tools = Vec::new();
        if self.input["webSearch"] == true {
            tools.push(json!({ "type": "web_search_20250305", "name": "web_search" }));
        }
        let runs_code = self.input["codeInterpreter"] == true;
        if runs_code {
            tools.push(json!({ "type": "code_execution_20250825", "name": "code_execution" }));
        }
        tools.extend(self.tools(|tool, schema| {
            json!({ "type": "custom", "name": tool["name"], "description": tool["description"], "input_schema": schema })
        }));

        let budget = self.input["thinkingTokenLimit"].as_i64().unwrap_or(0);
        let model = self.model().to_lowercase();
        let mut max_tokens = self.max_tokens();
        let mut effort = self.option("reasoningEffort");
        let mut thinking = Value::Null;
        if budget > 0 && ADAPTIVE_THINKING.iter().any(|line| model.contains(line)) {
            thinking = json!({ "type": "adaptive" });
            if effort.as_str().is_none_or(str::is_empty) {
                effort = match budget {
                    ..4000 => "low",
                    4000..16000 => "medium",
                    16000..32000 => "high",
                    _ => "xhigh",
                }
                .into();
            }
        } else if budget > 0 {
            thinking = json!({ "type": "enabled", "budget_tokens": budget });
            max_tokens = max_tokens.max(budget.saturating_add(DEFAULT_MAX_TOKENS));
        }
        let effort = effort
            .as_str()
            .filter(|e| !e.is_empty())
            .map(|e| json!({ "effort": e }));
        let mut body = with_options(
            json!({ "model": self.model(), "max_tokens": max_tokens, "messages": messages }),
            &[
                ("system", self.system().into()),
                (
                    "temperature",
                    if budget > 0 {
                        json!(1.0)
                    } else {
                        self.option("temperature")
                    },
                ),
                ("top_p", self.option("topP")),
                ("top_k", self.option("topK")),
                ("stop_sequences", self.option("stopWords")),
                ("tools", tools.into()),
                ("thinking", thinking),
                ("output_config", effort.into()),
            ],
        );
        let mut headers = vec![
            ("x-api-key", self.key.to_string()),
            ("anthropic-version", "2023-06-01".into()),
        ];
        if runs_code {
            headers.push(("anthropic-beta", "code-execution-2025-08-25".into()));
        }
        let url = format!("{}/v1/messages", self.base);
        let (call, api) = ("Anthropic Messages API call", "Anthropic Messages API");
        let mut sent = self.send(url.clone(), &headers, &body, call, api).await;
        // Newer models refuse to be given a temperature.
        if let Err(reason) = &sent
            && reason.contains("failed with status 400")
            && reason.contains("temperature")
            && body
                .as_object_mut()
                .is_some_and(|b| b.shift_remove("temperature").is_some())
        {
            sent = self.send(url, &headers, &body, call, api).await;
        }
        let sent = sent?;

        let mut reply = Reply {
            finish: match sent["stop_reason"].as_str() {
                None | Some("end_turn") => "STOP".into(),
                Some("tool_use") => "TOOL_CALLS".into(),
                Some(other) => other.to_uppercase(),
            },
            prompt_tokens: sent["usage"]["input_tokens"].as_i64().unwrap_or(0),
            completion_tokens: sent["usage"]["output_tokens"].as_i64().unwrap_or(0),
            ..Default::default()
        };
        let wants_reasoning = self.input["reasoningSummary"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
        let mut texts = Vec::new();
        for block in sent["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => texts.extend(block["text"].as_str()),
                Some("tool_use") => reply.call(&block["id"], &block["name"], &block["input"]),
                Some("thinking") if wants_reasoning => {
                    reply.reasoning.push(plain(&block["thinking"]))
                }
                _ => {}
            }
        }
        reply.text = texts.join("\n");
        Ok(reply)
    }

    /// Messages as `/chat/completions` and Cohere take them.
    fn chat_messages(&self, name_results: bool, calls_have_text: bool) -> Vec<Value> {
        let mut messages = Vec::new();
        for turn in &self.turns {
            match turn {
                Turn::System(text) => messages.push(json!({ "role": "system", "content": text })),
                Turn::User(text, media) if media.is_empty() => {
                    messages.push(json!({ "role": "user", "content": text }))
                }
                Turn::User(text, media) => {
                    let mut parts = Vec::new();
                    if !text.trim().is_empty() {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                    parts.extend(media.iter().map(
                        |m| json!({ "type": "image_url", "image_url": { "url": m.data_url() } }),
                    ));
                    messages.push(json!({ "role": "user", "content": parts }));
                }
                Turn::Assistant(text) => {
                    messages.push(json!({ "role": "assistant", "content": text }))
                }
                Turn::Calls(calls) => {
                    let calls: Vec<Value> = calls
                        .iter()
                        .map(|c| {
                            json!({ "id": c.id, "type": "function", "function": { "name": c.name, "arguments": c.arguments } })
                        })
                        .collect();
                    let mut message = json!({ "role": "assistant", "tool_calls": calls });
                    if calls_have_text {
                        message["content"] = "{}".into();
                    }
                    messages.push(message);
                }
                Turn::Results(results) => messages.extend(results.iter().map(|r| {
                    let mut message =
                        json!({ "role": "tool", "tool_call_id": r.id, "content": r.output });
                    if name_results {
                        message["name"] = r.name.as_str().into();
                    }
                    message
                })),
            }
        }
        messages
    }

    fn function_tools(&self) -> Vec<Value> {
        self.tools(|tool, schema| {
            json!({ "type": "function", "function": {
                "name": tool["name"], "description": tool["description"], "parameters": schema,
            } })
        })
    }

    async fn chat_completions(&self, path: &str, provider: &str) -> Result<Reply, String> {
        let mistral = provider.eq_ignore_ascii_case("mistral");
        let mut body = with_options(
            json!({ "model": self.model(), "messages": self.chat_messages(mistral, true) }),
            &[
                ("tools", self.function_tools().into()),
                ("temperature", self.option("temperature")),
                ("top_p", self.option("topP")),
                ("max_tokens", self.max_tokens().into()),
                ("stop", self.option("stopWords")),
                ("frequency_penalty", self.option("frequencyPenalty")),
                ("presence_penalty", self.option("presencePenalty")),
                (
                    "top_k",
                    if mistral {
                        Value::Null
                    } else {
                        self.option("topK")
                    },
                ),
            ],
        );
        if mistral {
            for (name, value) in [
                ("top_p", 1.0),
                ("presence_penalty", 0.0),
                ("frequency_penalty", 0.0),
            ] {
                if body[name].is_null() {
                    body[name] = value.into();
                }
            }
            body["stream"] = false.into();
            body["safe_prompt"] = false.into();
            if self.input["jsonOutput"] == true {
                body["response_format"] = json!({ "type": "json_object" });
            }
        }
        let url = format!("{}{path}/chat/completions", self.base);
        let sent = self
            .send(
                url,
                &[self.bearer()],
                &body,
                "Chat Completions API call",
                "Chat Completions API",
            )
            .await?;
        let choice = &sent["choices"][0];
        let mut reply = Reply {
            text: choice["message"]["content"]
                .as_str()
                .unwrap_or_default()
                .into(),
            finish: match choice["finish_reason"].as_str() {
                None => "STOP".into(),
                Some("length") => "MAX_TOKENS".into(),
                Some(other) => other.to_uppercase(),
            },
            prompt_tokens: sent["usage"]["prompt_tokens"].as_i64().unwrap_or(0),
            completion_tokens: sent["usage"]["completion_tokens"].as_i64().unwrap_or(0),
            total_tokens: sent["usage"]["total_tokens"].as_i64(),
            ..Default::default()
        };
        for call in choice["message"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
        {
            reply.call(
                &call["id"],
                &call["function"]["name"],
                &call["function"]["arguments"],
            );
        }
        Ok(reply)
    }

    async fn cohere(&self) -> Result<Reply, String> {
        let body = with_options(
            json!({ "model": self.model(), "messages": self.chat_messages(false, false), "stream": false }),
            &[
                ("tools", self.function_tools().into()),
                ("temperature", self.option("temperature")),
                ("p", self.option("topP")),
                ("k", self.option("topK")),
                ("max_tokens", self.max_tokens().into()),
                ("stop_sequences", self.option("stopWords")),
                ("frequency_penalty", self.option("frequencyPenalty")),
                ("presence_penalty", self.option("presencePenalty")),
            ],
        );
        let url = format!("{}/v2/chat", self.base);
        let sent = self
            .send(
                url,
                &[self.bearer()],
                &body,
                "Cohere chat call",
                "Cohere chat API",
            )
            .await?;
        let blocks = sent["message"]["content"].as_array().into_iter().flatten();
        let mut reply = Reply {
            text: blocks
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect(),
            finish: match sent["finish_reason"].as_str() {
                None | Some("COMPLETE") => "STOP".into(),
                Some("TOOL_CALL") => "TOOL_CALLS".into(),
                Some(other) => other.into(),
            },
            prompt_tokens: sent
                .pointer("/usage/tokens/input_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            completion_tokens: sent
                .pointer("/usage/tokens/output_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            ..Default::default()
        };
        for call in sent["message"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
        {
            reply.call(
                &call["id"],
                &call["function"]["name"],
                &call["function"]["arguments"],
            );
        }
        Ok(reply)
    }

    async fn gemini(&self) -> Result<Reply, String> {
        let mut contents = Vec::new();
        for turn in &self.turns {
            let (role, parts): (&str, Vec<Value>) = match turn {
                Turn::System(_) => continue,
                Turn::User(text, media) => {
                    let mut parts = Vec::new();
                    if media.is_empty() || !text.trim().is_empty() {
                        parts.push(json!({ "text": text }));
                    }
                    parts.extend(media.iter().map(
                        |m| json!({ "inlineData": { "mimeType": m.mime, "data": m.base64 } }),
                    ));
                    ("user", parts)
                }
                Turn::Assistant(text) if text.trim().is_empty() => continue,
                Turn::Assistant(text) => ("model", vec![json!({ "text": text })]),
                Turn::Calls(calls) => (
                    "model",
                    calls
                        .iter()
                        .map(|c| json!({ "functionCall": { "name": c.name, "args": c.parsed() } }))
                        .collect(),
                ),
                Turn::Results(results) => (
                    "user",
                    results
                        .iter()
                        .map(|r| {
                            let output = serde_json::from_str::<Value>(&r.output)
                                .ok()
                                .filter(Value::is_object);
                            let output = output.unwrap_or_else(|| json!({ "result": r.output }));
                            json!({ "functionResponse": { "name": r.name, "response": output } })
                        })
                        .collect(),
                ),
            };
            contents.push(json!({ "role": role, "parts": parts }));
        }
        let mut tools = Vec::new();
        if self.input["webSearch"] == true || self.input["googleSearchRetrieval"] == true {
            tools.push(json!({ "googleSearch": {} }));
        }
        if self.input["codeInterpreter"] == true {
            tools.push(json!({ "codeExecution": {} }));
        }
        let functions = self.tools(|tool, schema| {
            json!({ "name": tool["name"], "description": plain(&tool["description"]), "parameters": schema })
        });
        if !functions.is_empty() {
            tools.push(json!({ "functionDeclarations": functions }));
        }
        let budget = self.input["thinkingTokenLimit"].as_i64().filter(|n| *n > 0);
        let mut generation = with_options(
            json!({ "maxOutputTokens": self.max_tokens() }),
            &[
                ("temperature", self.option("temperature")),
                ("topP", self.option("topP")),
                ("topK", self.option("topK")),
                ("stopSequences", self.option("stopWords")),
                ("frequencyPenalty", self.option("frequencyPenalty")),
                ("presencePenalty", self.option("presencePenalty")),
                (
                    "thinkingConfig",
                    budget.map(|n| json!({ "thinkingBudget": n })).into(),
                ),
            ],
        );
        // Gemini cannot combine this with tools.
        if self.input["jsonOutput"] == true && tools.is_empty() {
            generation["responseMimeType"] = "application/json".into();
        }
        let body = with_options(
            json!({ "contents": contents, "generationConfig": generation }),
            &[
                (
                    "systemInstruction",
                    self.system()
                        .map(|text| json!({ "parts": [{ "text": text }] }))
                        .into(),
                ),
                ("tools", tools.into()),
            ],
        );
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.base,
            self.model()
        );
        let key = ("x-goog-api-key", self.key.to_string());
        let sent = self
            .send(url, &[key], &body, "Gemini generateContent", "Gemini API")
            .await?;

        let usage = &sent["usageMetadata"];
        let thoughts = usage["thoughtsTokenCount"].as_i64();
        let candidate = &sent["candidates"][0];
        let mut reply = Reply {
            finish: candidate["finishReason"].as_str().unwrap_or("STOP").into(),
            prompt_tokens: usage["promptTokenCount"].as_i64().unwrap_or(0),
            completion_tokens: usage["candidatesTokenCount"].as_i64().unwrap_or(0)
                + thoughts.unwrap_or(0),
            reasoning_tokens: thoughts,
            ..Default::default()
        };
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(call) = part.get("functionCall") {
                reply.call(&call["name"], &call["name"], &call["args"]);
            } else if let Some(text) = part["text"].as_str() {
                if part["thought"] == true {
                    reply.reasoning.push(text.into());
                } else {
                    reply.text += text;
                }
            }
        }
        Ok(reply)
    }

    async fn ollama(&self) -> Result<Reply, String> {
        let mut messages = Vec::new();
        for turn in &self.turns {
            match turn {
                Turn::System(text) => messages.push(json!({ "role": "system", "content": text })),
                Turn::User(text, media) => {
                    let images: Vec<&String> = media.iter().map(|m| &m.base64).collect();
                    messages.push(with_options(
                        json!({ "role": "user", "content": text }),
                        &[("images", json!(images))],
                    ));
                }
                Turn::Assistant(text) => {
                    messages.push(json!({ "role": "assistant", "content": text }))
                }
                Turn::Calls(calls) => {
                    let calls: Vec<Value> = calls
                        .iter()
                        .map(|c| json!({ "function": { "name": c.name, "arguments": c.parsed() } }))
                        .collect();
                    messages
                        .push(json!({ "role": "assistant", "content": "", "tool_calls": calls }));
                }
                Turn::Results(results) => {
                    messages.extend(results.iter().map(
                        |r| json!({ "role": "tool", "tool_name": r.name, "content": r.output }),
                    ))
                }
            }
        }
        let options = with_options(
            json!({ "num_predict": self.max_tokens() }),
            &[
                ("temperature", self.option("temperature")),
                ("top_p", self.option("topP")),
                ("top_k", self.option("topK")),
                ("stop", self.option("stopWords")),
                ("frequency_penalty", self.option("frequencyPenalty")),
                ("presence_penalty", self.option("presencePenalty")),
            ],
        );
        let body = with_options(
            json!({ "model": self.model(), "messages": messages, "stream": false, "options": options }),
            &[
                ("tools", self.function_tools().into()),
                (
                    "format",
                    if self.input["jsonOutput"] == true {
                        "json".into()
                    } else {
                        Value::Null
                    },
                ),
            ],
        );
        let sent = self
            .send(
                format!("{}/api/chat", self.base),
                &[],
                &body,
                "Ollama chat call",
                "Ollama chat API",
            )
            .await?;
        let mut reply = Reply {
            text: sent["message"]["content"]
                .as_str()
                .unwrap_or_default()
                .into(),
            finish: match sent["done_reason"].as_str() {
                None => "STOP".into(),
                Some("length") => "MAX_TOKENS".into(),
                Some(other) => other.to_uppercase(),
            },
            prompt_tokens: sent["prompt_eval_count"].as_i64().unwrap_or(0),
            completion_tokens: sent["eval_count"].as_i64().unwrap_or(0),
            ..Default::default()
        };
        for call in sent["message"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
        {
            reply.call(
                &Value::Null,
                &call["function"]["name"],
                &call["function"]["arguments"],
            );
        }
        Ok(reply)
    }
}

impl Reply {
    fn call(&mut self, id: &Value, name: &Value, arguments: &Value) {
        let id = plain(id);
        self.calls.push(Call {
            id: if id.trim().is_empty() {
                uuid::Uuid::new_v4().to_string()
            } else {
                id
            },
            name: plain(name),
            arguments: plain(arguments),
        });
        self.finish = "TOOL_CALLS".into();
    }
}

/// Models often send objects and lists as text inside the arguments of a tool.
fn unpack(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            Value::Object(fields.into_iter().map(|(k, v)| (k, unpack(v))).collect())
        }
        Value::Array(items) => items.into_iter().map(unpack).collect(),
        Value::String(text) => {
            let inner = text.trim();
            let packed = (inner.starts_with('{') && inner.ends_with('}'))
                || (inner.starts_with('[') && inner.ends_with(']'));
            match serde_json::from_str(inner) {
                Ok(value) if packed => unpack(value),
                _ => Value::String(text),
            }
        }
        other => other,
    }
}

/// The output of a chat task.
fn answer(input: &Value, reply: Reply) -> Result<Value, String> {
    let mut output = Map::new();
    if reply.calls.is_empty() {
        output.insert(
            "result".into(),
            result(&reply.text, input["jsonOutput"] == true)?,
        );
    } else {
        output.insert("result".into(), json!([]));
    }
    output.insert("media".into(), json!([]));
    if !reply.calls.is_empty() {
        let tools = input["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let calls: Vec<Value> = reply
            .calls
            .iter()
            .map(|call| {
                let tool = tools.iter().find(|t| t["name"] == call.name.as_str());
                let mut arguments = unpack(call.parsed());
                arguments["method"] = call.name.as_str().into();
                json!({
                    "taskReferenceName": call.id, "name": call.name, "inputParameters": arguments,
                    "integrationNames": tool.and_then(|t| t.get("integrationNames")).cloned().unwrap_or_else(|| json!({})),
                    "type": tool.and_then(|t| t["type"].as_str()).unwrap_or("SIMPLE"),
                })
            })
            .collect();
        output.insert("toolCalls".into(), calls.into());
    }
    output.insert("finishReason".into(), reply.finish.as_str().into());
    if let Some(id) = reply.response_id {
        output.insert("responseId".into(), id.into());
    }
    let reasoning = reply.reasoning.join("\n\n");
    if !reasoning.trim().is_empty() {
        output.insert("reasoning".into(), reasoning.into());
    }
    if let Some(tokens) = reply.reasoning_tokens {
        output.insert("reasoningTokens".into(), tokens.into());
    }
    output.insert("promptTokens".into(), reply.prompt_tokens.into());
    output.insert("completionTokens".into(), reply.completion_tokens.into());
    let total = reply
        .total_tokens
        .unwrap_or(reply.prompt_tokens + reply.completion_tokens);
    output.insert("tokenUsed".into(), total.into());
    Ok(Value::Object(output))
}

/// An answer that is a JSON object becomes one. Any other stays text.
fn result(text: &str, wants_json: bool) -> Result<Value, String> {
    if text.is_empty() && !wants_json {
        return Ok("".into());
    }
    let trimmed = text.trim();
    let bare = match trimmed.strip_prefix("```json") {
        Some(rest) => rest.trim_end().strip_suffix("```").unwrap_or(rest).trim(),
        None => trimmed,
    };
    match serde_json::from_str::<Map<String, Value>>(bare) {
        Ok(object) => Ok(Value::Object(object)),
        Err(e) if wants_json => {
            Err(json!({ "error": e.to_string(), "response": bare }).to_string())
        }
        Err(_) => Ok(bare.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_objects_are_read_as_json() {
        assert_eq!(
            result("```json\n{\"a\":1}\n```", false),
            Ok(json!({ "a": 1 }))
        );
        assert_eq!(result(" hello ", false), Ok(json!("hello")));
        assert_eq!(result("[1]", false), Ok(json!("[1]")));
        assert!(
            result("no", true)
                .unwrap_err()
                .contains("\"response\":\"no\"")
        );
    }

    #[test]
    fn tool_calls_keep_the_type_of_their_tool() {
        let mut reply = Reply {
            prompt_tokens: 2,
            completion_tokens: 3,
            ..Default::default()
        };
        reply.call(
            &json!("c1"),
            &json!("find"),
            &json!("{\"where\":\"{\\\"a\\\":1}\",\"n\":\"5\"}"),
        );
        let output = answer(
            &json!({ "tools": [{ "name": "find", "type": "HTTP" }] }),
            reply,
        )
        .unwrap();
        let call = &output["toolCalls"][0];
        assert_eq!(call["type"], "HTTP");
        assert_eq!(
            call["inputParameters"],
            json!({ "where": { "a": 1 }, "n": "5", "method": "find" })
        );
        assert_eq!(
            (&output["finishReason"], &output["tokenUsed"]),
            (&json!("TOOL_CALLS"), &json!(5))
        );
    }

    #[tokio::test]
    async fn the_user_has_the_last_word() {
        let input = json!({ "instructions": "Be kind", "messages": [
            { "role": "user", "message": "hi" }, { "role": "assistant", "message": "I was" },
        ] });
        let turns = turns(&input).await.unwrap();
        assert!(matches!(&turns[0], Turn::System(text) if text == "Be kind"));
        assert!(
            matches!(&turns[2], Turn::User(text, _) if text.starts_with("You were saying:\n\nI was"))
        );
    }

    #[tokio::test]
    async fn a_provider_without_a_key_is_named() {
        let input = json!({ "llmProvider": "nobody", "messages": [] });
        assert_eq!(
            chat(&input).await.unwrap_err(),
            "no configuration found for: nobody"
        );
    }
}
