//! What an agent may call, and the tasks that run those calls.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::build::*;
use super::config::{Object, ToolConfig, reference};
use super::guardrails::Checks;
use super::human::{Question, approval_schemas};
use super::scripts::{self, fill, per_server};

static CREDENTIAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[$]\{([A-Za-z_][A-Za-z0-9_.]*)\}").expect("valid pattern"));
static MARKED_CREDENTIAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"#\{([A-Za-z_][A-Za-z0-9_.]*)\}").expect("valid pattern"));

const ROUTE: &str = "$.toolCalls != null && $.toolCalls.length > 0 ? 'tool_call' : 'none'";

fn plain_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Hide `${NAME}` in headers from the parameters of the task that carries them.
fn hide_credentials(headers: &Value) -> Value {
    let Value::Object(headers) = headers else {
        return headers.clone();
    };
    let hidden = headers.iter().map(|(name, value)| {
        let value = CREDENTIAL
            .replace_all(&plain_text(value), "#{$1}")
            .into_owned();
        (name.clone(), Value::String(value))
    });
    Value::Object(hidden.collect())
}

/// Turn `${NAME}` of a header into a reference to the secret of that name.
pub(crate) fn as_secrets(text: &str) -> String {
    CREDENTIAL
        .replace_all(text, "$${workflow.secrets.$1}")
        .into_owned()
}

fn marked_as_secrets(headers: &Value) -> Value {
    let Value::Object(headers) = headers else {
        return headers.clone();
    };
    let shown = headers.iter().map(|(name, value)| {
        let value = plain_text(value);
        let value = MARKED_CREDENTIAL
            .replace_all(&value, "$${workflow.secrets.$1}")
            .into_owned();
        (name.clone(), Value::String(value))
    });
    Value::Object(shown.collect())
}

fn task_type(kind: &str) -> &'static str {
    match kind {
        "http" | "api" => "HTTP",
        "mcp" => "CALL_MCP_TOOL",
        "agent_tool" => "SUB_WORKFLOW",
        "decision" => "SWITCH",
        "human" => "HUMAN",
        "generate_image" => "GENERATE_IMAGE",
        "generate_audio" => "GENERATE_AUDIO",
        "generate_video" => "GENERATE_VIDEO",
        "rag_index" => "LLM_INDEX_TEXT",
        "rag_search" => "LLM_SEARCH_INDEX",
        "pull_workflow_messages" => "PULL_WORKFLOW_MESSAGES",
        _ => "SIMPLE",
    }
}

/// How the model is told about the tools.
pub(crate) fn specs<'a>(tools: impl IntoIterator<Item = &'a ToolConfig>) -> Vec<Value> {
    let spec = |tool: &ToolConfig| {
        let mut spec = object(json!({
            "name": tool.name,
            "type": task_type(tool.kind()),
            "description": tool.description,
            "selfDescribing": true,
        }));
        let optional = [
            ("inputSchema", tool.input_schema.clone()),
            ("outputSchema", tool.output_schema.clone()),
            ("maxCalls", tool.max_calls.map(Value::from)),
        ];
        spec.extend(
            optional
                .into_iter()
                .filter_map(|(k, v)| Some((k.to_string(), v?))),
        );
        let mut settings = Object::new();
        let known: &[(&str, &str, &str)] = match tool.kind() {
            "mcp" => &[("mcpServer", "server_url", "")],
            "api" => &[
                ("baseUrl", "base_url", ""),
                ("method", "method", "POST"),
                ("path", "path", ""),
            ],
            _ => &[],
        };
        if !known.is_empty() && tool.config.is_some() {
            for (to, from, default) in known {
                let value = tool
                    .setting(from)
                    .cloned()
                    .unwrap_or_else(|| json!(default));
                settings.insert((*to).into(), value);
            }
            if let Some(headers) = tool.setting("headers") {
                settings.insert("headers".into(), headers.clone());
            }
        }
        settings.insert("selfDescribing".into(), json!(true));
        spec.insert("configParams".into(), Value::Object(settings));
        Value::Object(spec)
    };
    tools.into_iter().map(spec).collect()
}

/// Paths to the settings of tools that are only known once the agent runs.
#[derive(Clone, Copy, Default)]
pub(crate) struct Discovered<'a> {
    pub mcp: Option<&'a str>,
    pub api: Option<&'a str>,
}

/// Everything about the tools of one agent that routing their calls needs.
pub(crate) struct Calls<'a> {
    pub agent: String,
    pub llm: &'a str,
    pub tools: &'a [ToolConfig],
    pub model: Option<&'a str>,
    pub approval: bool,
    pub discovered: Option<Discovered<'a>>,
}

impl Calls<'_> {
    /// The switch that runs the calls a model asked for, and the checks inside it.
    pub(crate) fn router(&self) -> Built<(Value, Checks)> {
        let guarded = self
            .tools
            .iter()
            .flat_map(|t| t.guardrails.iter().flatten());
        let guardrails = guarded.collect::<Vec<_>>();
        let mut tasks = Vec::new();
        let mut checks = Checks::default();
        if !guardrails.is_empty() {
            let format = format!("{}_format_tool_calls", self.agent);
            tasks.push(script(
                &format,
                scripts::FORMAT_TOOL_CALLS,
                json!({"tool_calls": self.asked()}),
            ));
            let content = at(format!("{format}.output.result.formatted"));
            checks = Checks::tools(&guardrails, &self.agent, &content)?;
            tasks.append(&mut checks.tasks);
        }
        if self.approval {
            tasks.extend(self.with_approval()?);
        } else {
            tasks.extend(self.run(""));
        }
        let mut router = script_switch(
            &format!("{}_tool_router", self.agent),
            ROUTE,
            json!({"toolCalls": self.asked()}),
            cases([("tool_call", tasks)]),
            Vec::new(),
        );
        router["name"] = json!("SWITCH");
        Ok((router, checks))
    }

    fn asked(&self) -> String {
        at(format!("{}.output.toolCalls", self.llm))
    }

    /// Run the calls next to each other and remember what they returned.
    fn run(&self, branch: &str) -> Tasks {
        let branch = if branch.is_empty() {
            String::new()
        } else {
            format!("{branch}_")
        };
        let name = |step: &str| format!("{}_{branch}{step}", self.agent);
        let enrich = name("enrich_tools");
        let merged = name("merge_state");
        let joined = name("fork_join");
        let mut fork = named(
            "FORK_JOIN_DYNAMIC",
            "FORK_JOIN_DYNAMIC",
            &name("fork"),
            json!({
                "dynamicTasks": at(format!("{enrich}.output.result.dynamicTasks")),
                "dynamicTasksInputs": {},
            }),
        );
        fork["dynamicForkTasksParam"] = json!("dynamicTasks");
        fork["dynamicForkTasksInputParamName"] = json!("dynamicTasksInputs");
        vec![
            self.enrich(&enrich),
            fork,
            named("JOIN", "JOIN", &joined, json!({})),
            script(
                &merged,
                scripts::STATE_MERGE,
                json!({
                    "currentState": STATE,
                    "previousToolResults": "${workflow.variables._last_tool_results}",
                    "joinOutput": at(format!("{joined}.output")),
                }),
            ),
            set(
                &name("set_state"),
                json!({
                    "_agent_state": at(format!("{merged}.output.result.mergedState")),
                    "_last_tool_results": at(format!("{merged}.output.result.toolResults")),
                }),
            ),
        ]
    }

    /// The script that turns calls of a model into tasks.
    fn enrich(&self, reference: &str) -> Value {
        let settings = self.settings();
        let known = self
            .tools
            .iter()
            .filter_map(|t| t.name.clone())
            .map(|n| (n, json!(true)));
        let known = Value::Object(known.collect());
        let values: &[(&str, &dyn std::fmt::Display)] = &[
            ("http", &settings["http"]),
            ("mcp", &settings["mcp"]),
            ("media", &settings["media"]),
            ("agent_tool", &settings["agent_tool"]),
            ("rag", &settings["rag"]),
            ("cli", &settings["cli"]),
            ("human", &settings["human"]),
            ("messages", &settings["messages"]),
            ("decision", &settings["decision"]),
            ("known", &known),
            ("decision_dispatch", &scripts::DECISION_TOOL_DISPATCH),
        ];
        let template = match self.discovered {
            Some(_) => scripts::ENRICH_TOOLS_DYNAMIC,
            None => scripts::ENRICH_TOOLS,
        };
        let mut inputs = object(json!({"toolCalls": self.asked()}));
        if let Some(discovered) = self.discovered {
            inputs.insert("mcpConfig".into(), json!(discovered.mcp));
            if let Some(api) = discovered.api {
                inputs.insert("apiConfig".into(), json!(api));
            }
        }
        inputs.insert("agentState".into(), json!(STATE));
        inputs.insert("userPrompt".into(), json!(PROMPT));
        script(reference, fill(template, values), Value::Object(inputs))
    }

    fn settings(&self) -> Value {
        let mut all = json!({
            "http": {}, "mcp": {}, "media": {}, "agent_tool": {}, "rag": {}, "cli": {},
            "human": {}, "messages": {}, "decision": {},
        });
        for tool in self.tools {
            let config = tool.config.clone().unwrap_or_default();
            let get = |key: &str, default: Value| config.get(key).cloned().unwrap_or(default);
            let with_defaults = |fallback: String| {
                let mut defaults = config.clone();
                let task_type = defaults.shift_remove("taskType").unwrap_or(json!(fallback));
                json!({"taskType": task_type, "defaults": defaults})
            };
            let (group, entry) = match tool.kind() {
                "http" => {
                    let mut config = config.clone();
                    if let Some(headers) = config.get_mut("headers") {
                        *headers = hide_credentials(headers);
                    }
                    ("http", Value::Object(config))
                }
                "cli" => (
                    "cli",
                    json!({"allowedCommands": get("allowedCommands", json!([]))}),
                ),
                "mcp" => {
                    let headers = hide_credentials(&get("headers", json!({})));
                    (
                        "mcp",
                        json!({"mcpServer": get("server_url", json!("")), "headers": headers}),
                    )
                }
                "agent_tool" => {
                    let default = json!(format!("{}_agent_wf", tool.name()));
                    let mut entry = object(json!({"workflowName": get("workflowName", default)}));
                    for key in ["retryCount", "retryDelaySeconds", "optional"] {
                        entry.extend(config.get(key).map(|v| (key.to_string(), v.clone())));
                    }
                    ("agent_tool", Value::Object(entry))
                }
                kind
                @ ("generate_image" | "generate_audio" | "generate_video" | "generate_pdf") => {
                    ("media", with_defaults(kind.to_uppercase()))
                }
                kind @ ("rag_index" | "rag_search") => {
                    ("rag", with_defaults(task_type(kind).into()))
                }
                "human" => (
                    "human",
                    json!({
                        "displayName": format!("{} — {}", self.agent, tool.name()),
                        "description": tool.description,
                    }),
                ),
                "pull_workflow_messages" => {
                    ("messages", json!({"batchSize": get("batchSize", json!(1))}))
                }
                "decision" => ("decision", Value::Object(config.clone())),
                _ => continue,
            };
            all[group][tool.name()] = entry;
        }
        all
    }

    /// Let a person decide first when one of the calls needs it.
    fn with_approval(&self) -> Built<Tasks> {
        let name = |step: &str| format!("{}_{step}", self.agent);
        let guarded = self.tools.iter().filter(|t| t.approval_required);
        let guarded = guarded
            .map(|t| (t.name().to_string(), json!(true)))
            .collect::<Object>();
        let check = name("check_approval");
        let expression = format!(
            "(function() {{var approvalTools = {};var tcs = $.tool_calls || [];for (var i = 0; i < tcs.length; i++) {{  if (approvalTools[tcs[i].name]) return {{needs_approval: true}};}}return {{needs_approval: false}};}})()",
            Value::Object(guarded)
        );

        let mut question = Question::new(
            name("approval_human"),
            format!("{} Tool Approval", self.agent),
            json!({"tool_calls": self.asked()}),
        );
        if self.discovered.is_none() {
            question = question.schemas(approval_schemas());
        }
        let (mut ask, answer) = question.approval(self.model).build()?;
        let mut approved = Vec::new();
        if self.discovered.is_none() {
            let feedback = name("approval_format_feedback");
            approved.push(script(
                &feedback,
                scripts::FORMAT_HUMAN_FEEDBACK,
                json!({"extra": at(format!("{answer}.extra")), "reason": at(format!("{answer}.reason"))}),
            ));
            approved.push(set(
                &name("approval_store_feedback"),
                json!({"_human_feedback": at(format!("{feedback}.output.result"))}),
            ));
        }
        approved.extend(self.run("approved"));
        let reason = at(format!("{answer}.reason"));
        let rejected = vec![
            set(
                &name("approval_reject_output"),
                json!({
                    "rejectedToolCall": at(format!("{answer}.rejected_tool")),
                    "rejectionReason": reason,
                    "finishReason": "rejected",
                }),
            ),
            terminate(&name("approval_reject"), "COMPLETED", &reason),
        ];
        ask.push(script_switch(
            &name("approval_route"),
            "$.approved == true ? 'approved' : 'rejected'",
            json!({"approved": at(format!("{answer}.approved"))}),
            cases([("approved", approved)]),
            rejected,
        ));

        Ok(vec![
            script(&check, expression, json!({"tool_calls": self.asked()})),
            script_switch(
                &name("approval_gate"),
                "$.needs_approval == true ? 'needs_approval' : 'direct'",
                json!({"needs_approval": at(format!("{check}.output.result.needs_approval"))}),
                cases([("needs_approval", ask)]),
                self.run("direct"),
            ),
        ])
    }
}

/// Tools that the agent has to ask servers for before it can start.
pub(crate) struct Discovery {
    pub tasks: Tasks,
    pub tools: String,
    pub mcp: Option<String>,
    pub api: String,
}

/// Servers named by the tools, without repeats, and the highest number of tools to offer.
fn servers(tools: &[&ToolConfig], keys: &[&str], as_key: &str, max_tools: &mut i64) -> Vec<Value> {
    let mut found: Vec<Value> = Vec::new();
    for tool in tools {
        let url = keys
            .iter()
            .find_map(|k| tool.setting(k))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !url.is_empty() && !found.iter().any(|s| s[as_key] == url) {
            let headers = hide_credentials(tool.setting("headers").unwrap_or(&json!({})));
            found.push(json!({as_key: url, "headers": headers}));
        }
        if let Some(max) = tool.setting("max_tools").and_then(Value::as_f64) {
            *max_tools = max as i64;
        }
    }
    found
}

/// The tasks that list the tools of `mcp` and `api` servers, or none when there are none.
pub(crate) fn discover(
    agent: &str,
    tools: &[ToolConfig],
    model: Option<&str>,
) -> Built<Option<Discovery>> {
    let of = |kind: &str| {
        tools
            .iter()
            .filter(|t| t.kind() == kind)
            .collect::<Vec<_>>()
    };
    let (mcp, api) = (of("mcp"), of("api"));
    let (prefix, filter) = match (mcp.is_empty(), api.is_empty()) {
        (true, true) => return Ok(None),
        (false, true) => ("mcp", "mcp"),
        (true, false) => ("api", "api"),
        (false, false) => ("discovery", "mcp"),
    };
    let agent = reference(agent);
    let fixed = json!(specs(
        tools.iter().filter(|t| !matches!(t.kind(), "mcp" | "api"))
    ));
    let mut max_tools = 32;
    let mcp_servers = servers(&mcp, &["server_url"], "serverUrl", &mut max_tools);
    let api_servers = servers(&api, &["url", "spec_url"], "specUrl", &mut max_tools);

    let mut tasks = Vec::new();
    let mut found = Object::new();
    let mut list = |servers: &[Value],
                    what: &str,
                    kind: &str,
                    key: &str,
                    from: &str,
                    read: &str,
                    path: &str| {
        for (i, server) in servers.iter().enumerate() {
            let list = format!("{agent}_list_{what}_{i}");
            let mut inputs = json!({key: server[from]});
            let headers = marked_as_secrets(&server["headers"]);
            if headers.as_object().is_some_and(|h| !h.is_empty()) {
                inputs["headers"] = headers;
            }
            tasks.push(named(kind, kind, &list, inputs));
            found.insert(
                format!("{read}discovered_{i}"),
                json!(at(format!("{list}.output{path}"))),
            );
        }
    };
    let read = if prefix == "mcp" { "" } else { "mcp_" };
    list(
        &mcp_servers,
        "mcp",
        "LIST_MCP_TOOLS",
        "mcpServer",
        "serverUrl",
        read,
        ".tools",
    );
    list(
        &api_servers,
        "api",
        "LIST_API_TOOLS",
        "specUrl",
        "specUrl",
        "api_",
        "",
    );

    let (mcp_json, api_json) = (json!(mcp_servers), json!(api_servers));
    let prepare_script = if prefix == "mcp" {
        fill(
            scripts::MCP_PREPARE,
            &[
                ("specs", &fixed),
                ("servers", &mcp_json),
                ("reads", &per_server(mcp_servers.len(), scripts::MCP_READS)),
                ("merge", &per_server(mcp_servers.len(), scripts::MCP_MERGE)),
                ("max_tools", &max_tools),
            ],
        )
    } else {
        fill(
            scripts::API_PREPARE,
            &[
                ("specs", &fixed),
                ("mcp_servers", &mcp_json),
                ("api_servers", &api_json),
                (
                    "mcp_reads",
                    &per_server(mcp_servers.len(), scripts::BOTH_MCP_READS),
                ),
                (
                    "mcp_merge",
                    &per_server(mcp_servers.len(), scripts::BOTH_MCP_MERGE),
                ),
                (
                    "api_reads",
                    &per_server(api_servers.len(), scripts::API_READS),
                ),
                (
                    "api_merge",
                    &per_server(api_servers.len(), scripts::API_MERGE),
                ),
                ("max_tools", &max_tools),
            ],
        )
    };
    let prepare = format!("{agent}_{prefix}_prepare");
    let prepared = |field: &str| at(format!("{prepare}.output.result.{field}"));
    tasks.push(script(&prepare, prepare_script, Value::Object(found)));

    // Too many tools for one prompt: let the model pick.
    let step = |step: &str| format!("{agent}_{filter}_filter_{step}");
    let catalog = step("catalog");
    let system = format!(
        "You are a tool selection assistant. Given a user query and a catalog of available tools, select the most relevant tools the AI agent will need. Select at most {max_tools} tools.\n\nTOOL CATALOG:\n${{{catalog}.output.result.catalog}}\n\nRespond with ONLY a JSON object: {{\"selected_tools\": [\"tool_name_1\", \"tool_name_2\", ...]}}"
    );
    let mut inputs = json!({
        "maxTokens": 4096,
        "messages": [message("system", system), message("user", format!("{PROMPT}\n\nRespond in json format."))],
        "temperature": 0,
        "jsonOutput": true,
    });
    if let Some(model) = model.filter(|m| !m.is_empty()) {
        let (provider, model) = parse_model(Some(model))?;
        inputs["llmProvider"] = json!(provider);
        inputs["model"] = json!(model);
    }
    let pick = vec![
        script(
            &catalog,
            fill(scripts::FILTER_CATALOG, &[("max_tools", &max_tools)]),
            json!({"tools": prepared("tools")}),
        ),
        named(
            "LLM_CHAT_COMPLETE",
            "LLM_CHAT_COMPLETE",
            &step("llm"),
            inputs,
        ),
        script(
            &step("inline"),
            scripts::FILTER_TOOLS_DYNAMIC,
            json!({
                "selectedNames": at(format!("{}.output.result", step("llm"))),
                "allTools": prepared("tools"),
            }),
        ),
    ];
    let direct = format!("_{prefix}_direct");
    tasks.push(script_switch(
        &format!("{agent}_{prefix}_threshold"),
        "$.needsFilter == true ? 'filter' : 'direct'",
        json!({"needsFilter": prepared("needsFilter")}),
        cases([("filter", pick)]),
        vec![set(&format!("{agent}{direct}_noop"), json!({direct: true}))],
    ));

    let resolve = format!("{agent}_{prefix}_resolve");
    tasks.push(script(
        &resolve,
        scripts::MCP_RESOLVE,
        json!({
            "filtered_tools": at(format!("{}.output.result.tools", step("inline"))),
            "prepared_tools": prepared("tools"),
            "mcpConfig": prepared("mcpConfig"),
            "apiConfig": prepared("apiConfig"),
        }),
    ));
    let resolved = |field: &str| at(format!("{resolve}.output.result.{field}"));
    Ok(Some(Discovery {
        tasks,
        tools: resolved("tools"),
        mcp: (prefix != "api").then(|| resolved("mcpConfig")),
        api: resolved("apiConfig"),
    }))
}
