//! Descriptions written for other agent frameworks, turned into an [`AgentConfig`].

use serde_json::{Value, json};

use super::build::{Built, invalid};
use super::config::*;
use super::skill;

pub(crate) fn normalize(framework: &str, raw: &Object) -> Built<AgentConfig> {
    match framework {
        "openai" => Ok(openai(raw)),
        "google_adk" => Ok(google_adk(raw)),
        "vercel_ai" => Ok(vercel_ai(raw)),
        "langgraph" => Ok(langgraph(raw)),
        "langchain" => Ok(wrapped(raw, "langchain_agent", "LangChain")),
        "claude_agent_sdk" => Ok(wrapped(raw, "claude_agent_sdk_agent", "Claude Agent SDK")),
        "skill" => skill::normalize(raw),
        _ => invalid(format!(
            "Unsupported agent framework: '{framework}'. Supported frameworks: [openai, langgraph, google_adk, langchain, skill, claude_agent_sdk, vercel_ai]"
        )),
    }
}

fn string<'a>(raw: &'a Object, key: &str) -> Option<&'a str> {
    raw.get(key)?.as_str()
}

fn string_or(raw: &Object, key: &str, default: &str) -> Option<String> {
    Some(string(raw, key).unwrap_or(default).to_string())
}

fn map<'a>(raw: &'a Object, key: &str) -> Option<&'a Object> {
    raw.get(key)?.as_object()
}

fn list<'a>(raw: &'a Object, key: &str) -> impl Iterator<Item = &'a Object> {
    raw.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn integer(raw: &Object, key: &str) -> Option<i64> {
    raw.get(key)?.as_f64().map(|n| n as i64)
}

fn present<'a>(raw: &'a Object, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| raw.get(*key))
        .find(|value| !value.is_null())
}

fn is_true(raw: &Object, key: &str) -> bool {
    raw.get(key) == Some(&Value::Bool(true))
}

fn some<T>(list: Vec<T>) -> Option<Vec<T>> {
    (!list.is_empty()).then_some(list)
}

fn with_provider(model: &str, provider: &str, default: &str) -> Option<String> {
    Some(match model {
        "" => format!("{provider}/{default}"),
        model if model.contains('/') => model.to_string(),
        model => format!("{provider}/{model}"),
    })
}

fn schema(value: Option<&Value>) -> Option<Value> {
    value.filter(|v| v.is_object()).cloned()
}

fn worker(name: &str, raw: &Object, schema: Option<Value>) -> ToolConfig {
    let mut tool = ToolConfig::new(
        "worker",
        name,
        string(raw, "description").unwrap_or_default(),
    );
    tool.input_schema = schema;
    tool
}

/// A tool that runs `agent`.
pub(crate) fn agent_tool(name: &str, about: &str, asked: &str, agent: &AgentConfig) -> ToolConfig {
    let mut tool = ToolConfig::new("agent_tool", name, about);
    tool.input_schema = Some(json!({
        "type": "object",
        "properties": {"request": {"type": "string", "description": asked}},
        "required": ["request"],
    }));
    tool.config = json!({"agentConfig": agent}).as_object().cloned();
    tool
}

/// A tool as OpenAI, Google and LangGraph describe it. None when the provider has it
/// built in, or when it cannot be recognized.
fn tool(raw: &Object, normalize: fn(&Object) -> AgentConfig) -> Option<ToolConfig> {
    let parameters = schema(raw.get("parameters"));
    if raw.contains_key("_worker_ref") {
        let name = string(raw, "_worker_ref").unwrap_or("unknown_tool");
        return Some(worker(name, raw, parameters));
    }
    match kind(raw) {
        "WebSearchTool"
        | "web_search"
        | "CodeInterpreterTool"
        | "code_interpreter"
        | "GoogleSearchTool"
        | "google_search"
        | "CodeExecutionTool"
        | "code_execution" => None,
        "FileSearchTool" | "file_search" => Some(ToolConfig::new(
            "worker",
            "file_search",
            "Search through files",
        )),
        "FunctionTool" | "function" | "function_tool" => Some(worker(
            string(raw, "name").unwrap_or("unknown_tool"),
            raw,
            parameters,
        )),
        "AgentTool" => {
            let agent = normalize(map(raw, "agent")?);
            let about = format!("Invoke agent: {}", agent.name());
            let mut tool = agent_tool(
                string(raw, "name").unwrap_or(agent.name()),
                string(raw, "description").unwrap_or(&about),
                "The request or question to send to this agent",
                &agent,
            );
            if let Some(schema) = &mut tool.input_schema {
                schema["additionalProperties"] = json!(false);
            }
            Some(tool)
        }
        _ => {
            let name = raw.get("name")?.as_str().unwrap_or("unknown_tool");
            Some(worker(name, raw, parameters))
        }
    }
}

fn kind(raw: &Object) -> &str {
    string(raw, "_type")
        .or_else(|| string(raw, "type"))
        .unwrap_or_default()
}

fn has_tool(raw: &Object, kinds: [&str; 2]) -> bool {
    list(raw, "tools").any(|t| kinds.contains(&kind(t)))
}

fn guardrails(
    raw: &Object,
    groups: &[(&str, Option<&str>)],
    guess: bool,
) -> Option<Vec<GuardrailConfig>> {
    let mut all = Vec::new();
    for (key, position) in groups {
        for raw in list(raw, key) {
            let kind = string(raw, "_type").unwrap_or_default().to_lowercase();
            let guessed = if guess && kind.contains("input") {
                "input"
            } else {
                "output"
            };
            let position = string(raw, "position")
                .or(*position)
                .filter(|p| guess || !p.is_empty());
            let name = string(raw, "name").unwrap_or("guardrail");
            let inside = |key: &str| string(map(raw, key)?, "_worker_ref");
            let own = if guess { None } else { string(raw, "taskName") };
            let task = own
                .or_else(|| string(raw, "_worker_ref"))
                .or_else(|| inside("execute"))
                .or_else(|| inside("guardrail_function"))
                .or_else(|| inside("guardrailFunction"));
            all.push(GuardrailConfig {
                name: Some(name.into()),
                position: Some(position.unwrap_or(guessed).into()),
                guardrail_type: Some("custom".into()),
                task_name: Some(task.filter(|t| !t.is_empty()).unwrap_or(name).into()),
                ..Default::default()
            });
        }
    }
    some(all)
}

fn output_type(value: Option<&Value>) -> Option<OutputType> {
    let schema = value?.as_object()?.clone();
    Some(OutputType {
        schema: Some(schema),
        class_name: None,
    })
}

fn model_settings(raw: &Object, config: &mut AgentConfig) {
    let settings = map(raw, "model_settings").or_else(|| map(raw, "modelSettings"));
    for from in settings.into_iter().chain([raw]) {
        if let Some(temperature) = from.get("temperature") {
            config.temperature = temperature.as_f64();
        }
        for key in ["max_tokens", "maxTokens"] {
            if from.contains_key(key) {
                config.max_tokens = integer(from, key);
            }
        }
    }
}

fn openai(raw: &Object) -> AgentConfig {
    let team = list(raw, "handoffs").map(openai).collect::<Vec<_>>();
    let mut config = AgentConfig {
        name: string_or(raw, "name", "openai_agent"),
        synthesize: Some(is_true(raw, "synthesize")),
        model: with_provider(string(raw, "model").unwrap_or("gpt-4o"), "openai", "gpt-4o"),
        instructions: raw.get("instructions").cloned(),
        tools: some(list(raw, "tools").filter_map(|t| tool(t, openai)).collect()),
        agents: some(team),
        output_type: output_type(present(raw, &["output_type", "outputType"])),
        guardrails: guardrails(
            raw,
            &[
                ("guardrails", None),
                ("input_guardrails", Some("input")),
                ("output_guardrails", Some("output")),
                ("inputGuardrails", Some("input")),
                ("outputGuardrails", Some("output")),
            ],
            true,
        ),
        ..Default::default()
    };
    if has_tool(raw, ["WebSearchTool", "web_search"]) {
        config.metadata = json!({"_builtin_web_search": true}).as_object().cloned();
    }
    if has_tool(raw, ["CodeInterpreterTool"; 2]) {
        config.code_execution = Some(CodeExecution {
            enabled: true,
            ..Default::default()
        });
    }
    model_settings(raw, &mut config);
    config
}

fn google_adk(raw: &Object) -> AgentConfig {
    let default = "gemini-3.8-flash";
    let model = std::env::var("AGENT_DEFAULT_MODEL")
        .ok()
        .filter(|m| !m.is_empty());
    let model = model.or_else(|| {
        with_provider(
            string(raw, "model").unwrap_or(default),
            "google_gemini",
            default,
        )
    });
    let mut instructions = present(raw, &["instruction", "instructions"]).cloned();
    if let Some(global) = string(raw, "global_instruction").filter(|g| !g.is_empty()) {
        let own = instructions
            .as_ref()
            .and_then(Value::as_str)
            .filter(|i| !i.is_empty());
        instructions = Some(
            own.map_or_else(|| global.into(), |own| format!("{global}\n\n{own}"))
                .into(),
        );
    }
    let generate = map(raw, "generate_content_config");
    let mut config = AgentConfig {
        name: string_or(raw, "name", "google_adk_agent"),
        synthesize: Some(is_true(raw, "synthesize")),
        model,
        instructions,
        description: string(raw, "description")
            .filter(|d| !d.is_empty())
            .map(Into::into),
        tools: some(
            list(raw, "tools")
                .filter_map(|t| tool(t, google_adk))
                .collect(),
        ),
        agents: some(list(raw, "sub_agents").map(google_adk).collect()),
        output_type: output_type(raw.get("output_schema")),
        temperature: raw.get("temperature").and_then(Value::as_f64),
        max_tokens: integer(raw, "max_tokens"),
        enable_planning: present(raw, &["planner"]).map(|_| true),
        include_contents: string(raw, "include_contents").map(Into::into),
        guardrails: guardrails(
            raw,
            &[
                ("guardrails", None),
                ("input_guardrails", Some("input")),
                ("output_guardrails", Some("output")),
            ],
            false,
        ),
        ..Default::default()
    };
    if has_tool(raw, ["GoogleSearchTool", "google_search"]) {
        config
            .metadata
            .get_or_insert_default()
            .insert("_builtin_web_search".into(), json!(true));
    }
    if has_tool(raw, ["CodeExecutionTool", "code_execution"]) {
        config.code_execution = Some(CodeExecution {
            enabled: true,
            ..Default::default()
        });
    }
    if config.agents.is_some() {
        config.strategy = Some(match string(raw, "_type") {
            Some("SequentialAgent") => Strategy::Sequential,
            Some("ParallelAgent") => Strategy::Parallel,
            _ => Strategy::Handoff,
        });
        config.allowed_transitions = transitions(raw, config.name());
    }
    if string(raw, "_type") == Some("LoopAgent") {
        config.strategy = Some(Strategy::Sequential);
        if let Some(turns) = integer(raw, "max_iterations").filter(|n| *n > 0) {
            config.max_turns = turns;
        }
    }
    if let Some(key) = string(raw, "output_key").filter(|k| !k.is_empty()) {
        config
            .metadata
            .get_or_insert_default()
            .insert("output_key".into(), json!(key));
    }
    if let Some(generate) = generate {
        if let Some(temperature) = generate.get("temperature") {
            config.temperature = temperature.as_f64();
        }
        if generate.contains_key("max_output_tokens") {
            config.max_tokens = integer(generate, "max_output_tokens");
        }
    }
    let positions = [
        "before_model",
        "after_model",
        "before_tool",
        "after_tool",
        "before_agent",
        "after_agent",
    ];
    let callbacks = positions.into_iter().filter_map(|position| {
        let task = string(map(raw, &format!("{position}_callback"))?, "_worker_ref")?;
        Some(Callback {
            position: Some(position.into()),
            task_name: Some(task.into()),
        })
    });
    config.callbacks = some(callbacks.collect());
    config.thinking_config =
        if let Some(thinking) = generate.and_then(|g| map(g, "thinking_config")) {
            let budget =
                integer(thinking, "thinking_budget").or_else(|| integer(thinking, "budget_tokens"));
            Some(Thinking {
                enabled: true,
                budget_tokens: budget,
            })
        } else {
            map(raw, "thinkingConfig").map(|thinking| Thinking {
                enabled: is_true(thinking, "enabled"),
                budget_tokens: integer(thinking, "budgetTokens"),
            })
        };
    config
}

/// To whom each sub-agent may hand over, when one of them is restricted.
fn transitions(raw: &Object, parent: &str) -> Option<Object> {
    let names = list(raw, "sub_agents").map(|a| string(a, "name").unwrap_or_default());
    let names = names.collect::<Vec<_>>();
    let mut all = Object::new();
    for agent in list(raw, "sub_agents") {
        let name = string(agent, "name").unwrap_or_default();
        let no_parent = is_true(agent, "disallow_transfer_to_parent");
        let no_peers = is_true(agent, "disallow_transfer_to_peers");
        if no_parent || no_peers {
            let parent = (!no_parent).then_some(parent).into_iter();
            let peers = names.iter().copied().filter(|n| !no_peers && *n != name);
            all.insert(name.into(), json!(parent.chain(peers).collect::<Vec<_>>()));
        }
    }
    (!all.is_empty()).then_some(all)
}

fn vercel_ai(raw: &Object) -> AgentConfig {
    let model = match raw.get("model") {
        Some(Value::String(model)) => with_provider(model, "openai", "gpt-4o"),
        Some(Value::Object(model)) => {
            let first = |keys: &[&str]| keys.iter().find_map(|k| string(model, k));
            let provider = first(&["provider", "providerId"]).unwrap_or("openai");
            let id = first(&["modelId", "model", "name"]);
            id.and_then(|id| with_provider(id, provider, "gpt-4o"))
        }
        _ => None,
    };
    let tool = |own_name: Option<&str>, raw: &Object| {
        if raw.contains_key("_worker_ref") {
            let name = string(raw, "_worker_ref")
                .or(own_name)
                .unwrap_or("unknown_tool");
            return Some(worker(name, raw, schema(raw.get("parameters"))));
        }
        let name = own_name.or_else(|| string(raw, "name"))?;
        Some(worker(
            name,
            raw,
            schema(present(raw, &["parameters", "inputSchema", "schema"])),
        ))
    };
    let tools = match raw.get("tools") {
        Some(Value::Object(tools)) => tools
            .iter()
            .filter_map(|(name, raw)| tool(Some(name), raw.as_object()?))
            .collect(),
        _ => list(raw, "tools")
            .filter_map(|raw| tool(None, raw))
            .collect(),
    };
    let mut config = AgentConfig {
        name: string(raw, "name")
            .or_else(|| string(raw, "id"))
            .or(Some("vercel_ai_agent"))
            .map(Into::into),
        model: model.or_else(|| Some("openai/gpt-4o".into())),
        instructions: present(raw, &["system", "instructions", "systemPrompt"]).cloned(),
        tools: some(tools),
        output_type: output_type(present(raw, &["output_type", "outputType", "schema"])),
        ..Default::default()
    };
    model_settings(raw, &mut config);
    if let Some(steps) = integer(raw, "maxSteps") {
        config.max_turns = steps;
    }
    config
}

/// An agent of which only the worker that runs it is known.
fn wrapped(raw: &Object, default: &str, framework: &str) -> AgentConfig {
    let name = string(raw, "name").unwrap_or(default);
    let run = string(raw, "_worker_name").unwrap_or(name);
    AgentConfig {
        name: Some(name.into()),
        metadata: json!({"_framework_passthrough": true}).as_object().cloned(),
        tools: Some(vec![ToolConfig::new(
            "worker",
            run,
            format!("{framework} passthrough worker"),
        )]),
        ..Default::default()
    }
}

fn langgraph(raw: &Object) -> AgentConfig {
    if let Some(graph) = map(raw, "_graph") {
        return langgraph_nodes(raw, graph);
    }
    if !raw.contains_key("model") || raw.contains_key("_worker_name") || raw.contains_key("_graph")
    {
        return wrapped(raw, "langgraph_agent", "LangGraph");
    }
    let known = |raw: &&Object| kind_is_agent(raw) || raw.contains_key("_worker_ref");
    AgentConfig {
        name: string_or(raw, "name", "langgraph_agent"),
        model: string_or(raw, "model", "openai/gpt-4o-mini"),
        instructions: raw.get("instructions").cloned(),
        temperature: raw.get("temperature").and_then(Value::as_f64),
        max_tokens: integer(raw, "max_tokens"),
        tools: some(
            list(raw, "tools")
                .filter(known)
                .filter_map(|t| tool(t, langgraph))
                .collect(),
        ),
        ..Default::default()
    }
}

fn kind_is_agent(raw: &Object) -> bool {
    string(raw, "_type") == Some("AgentTool")
}

fn langgraph_nodes(raw: &Object, graph: &Object) -> AgentConfig {
    let mut tools = Vec::new();
    let mut nested = Object::new();
    let add = |tools: &mut Vec<ToolConfig>, raw: &Object, key: &str, about: String| {
        if let Some(name) = string(raw, key).filter(|n| !n.is_empty()) {
            tools.push(ToolConfig::new("worker", name, about));
        }
    };
    for node in list(graph, "nodes").filter(|n| !is_true(n, "_human_node")) {
        let name = string(node, "name").unwrap_or_default();
        if is_true(node, "_subgraph_node") {
            add(
                &mut tools,
                node,
                "_subgraph_prep_ref",
                format!("Subgraph prep for {name}"),
            );
            add(
                &mut tools,
                node,
                "_subgraph_finish_ref",
                format!("Subgraph finish for {name}"),
            );
            if let Some(inner) = map(node, "_subgraph_config") {
                let inner = langgraph(inner);
                nested.insert(name.into(), json!(inner));
                tools.extend(inner.tools.unwrap_or_default());
            }
        } else if is_true(node, "_llm_node") {
            add(
                &mut tools,
                node,
                "_llm_prep_ref",
                format!("LLM prep for {name}"),
            );
            add(
                &mut tools,
                node,
                "_llm_finish_ref",
                format!("LLM finish for {name}"),
            );
        } else {
            let about = string(node, "name").or_else(|| string(node, "_worker_ref"));
            add(
                &mut tools,
                node,
                "_worker_ref",
                about.unwrap_or_default().into(),
            );
        }
    }
    for choice in list(graph, "conditional_edges") {
        let from = string(choice, "source").unwrap_or("unknown");
        add(
            &mut tools,
            choice,
            "_router_ref",
            format!("Router for {from}"),
        );
    }
    let mut metadata = Object::new();
    metadata.insert("_graph_structure".into(), json!(graph));
    for key in ["_reducers", "_retry_policies"] {
        if let Some(settings) = map(graph, key).filter(|m| !m.is_empty()) {
            metadata.insert(key.into(), json!(settings));
        }
    }
    if let Some(limit) = integer(graph, "_recursion_limit") {
        metadata.insert("_recursion_limit".into(), json!(limit));
    }
    if !nested.is_empty() {
        metadata.insert("_subgraph_configs".into(), Value::Object(nested));
    }
    AgentConfig {
        name: string_or(raw, "name", "langgraph_agent"),
        model: string(raw, "model").map(Into::into),
        tools: graph.contains_key("nodes").then_some(tools),
        metadata: Some(metadata),
        ..Default::default()
    }
}
