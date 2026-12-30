//! Turns the description of an agent into a workflow definition.
//!
//! This follows the compiler of Conductor OSS 3.34.12 (Apache License 2.0,
//! https://github.com/conductor-oss/conductor), down to the names of the tasks, so that
//! clients which look for a task of an agent find it here as well.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::build::*;
use super::config::{AgentConfig, CLAUDE_CODE, Object, Strategy, ToolConfig, reference, text};
use super::guardrails::{Checks, wants_retry};
use super::scripts::{self, fill};
use super::tools::{Calls, Discovered, Discovery, discover, specs};
use super::{graph, multi};

const CONTEXT_MAX_BYTES: i64 = 32_768;
const CONTEXT_MAX_VALUE_BYTES: i64 = 4_096;
pub(crate) const DEFAULT_MAX_TOKENS: i64 = 16_384;
const DEFAULT_THINKING_TOKENS: i64 = 8_192;
const SYNTHESIZE: &str = "(function(){  var txt = $.llm_result;  if (txt !== null && txt !== undefined && String(txt).trim() !== '' && String(txt).trim() !== '[]') {  return txt;  }  var tcs = $.tool_calls;  if (Array.isArray(tcs) && tcs.length > 0) {  var summary = [];  for (var i = 0; i < tcs.length; i++) {  var tc = tcs[i] || {};  summary.push({name: tc.name, inputs: tc.inputParameters || tc.inputs || {}});  }  try { return JSON.stringify(summary); } catch (e) { return String(summary); }  }  return txt || '';})()";

/// The definition for `agent`, as JSON.
pub(crate) fn compile(agent: &AgentConfig) -> Built<Value> {
    let mut definition = if agent.metadata_flag("_framework_passthrough") {
        passthrough(agent)?
    } else if agent
        .metadata
        .as_ref()
        .is_some_and(|m| m.get("_graph_structure").is_some_and(Value::is_object))
    {
        graph::compile(agent)?
    } else {
        by_strategy(agent)?
    };
    if let Some(masked) = agent.masked_fields.as_ref().filter(|m| !m.is_empty()) {
        definition["maskedFields"] = json!(masked);
    }
    stamp(&mut definition, agent);
    name_tasks(&mut definition["tasks"]);
    unique_references(&mut definition);
    Ok(definition)
}

fn by_strategy(agent: &AgentConfig) -> Built<Value> {
    let name = agent.name();
    if agent.external {
        return invalid(format!(
            "Cannot compile external agent '{name}' directly. External agents are compiled as SubWorkflowTask references."
        ));
    }
    let slots = agent.planner.is_some() || agent.fallback.is_some();
    if slots && agent.strategy != Some(Strategy::PlanExecute) {
        let strategy = agent.strategy.map_or("(unset → handoff)", Strategy::name);
        return invalid(format!(
            "Named slots ``planner=`` and ``fallback=`` are only valid with ``strategy=Strategy.PLAN_EXECUTE``. Agent '{name}' has strategy='{strategy}'. Either set ``strategy=Strategy.PLAN_EXECUTE`` or pass the sub-agents via ``agents=[…]`` instead."
        ));
    }
    let coordinated = agent.strategy.is_some_and(|s| s != Strategy::Handoff);
    match (agent.has_team(), agent.tools().is_empty()) {
        (true, tools_empty) if coordinated || tools_empty => multi::compile(agent),
        (true, _) => with_tools(agent, true),
        (false, true) => simple(agent),
        (false, false) => with_tools(agent, false),
    }
}

/// An agent that runs wholly inside one worker of the client.
pub(crate) fn passthrough(agent: &AgentConfig) -> Built<Value> {
    let Some(tool) = agent.tools().first() else {
        return invalid(format!(
            "Passthrough agent '{}' must have exactly one worker tool defined.",
            agent.name()
        ));
    };
    let inputs = json!({"prompt": PROMPT, "session_id": SESSION, "media": MEDIA, "cwd": "${workflow.input.cwd}"});
    let mut definition = json!({
        "name": agent.name,
        "version": 1,
        "inputParameters": ["prompt", "session_id", "media", "cwd", "context"],
        "tasks": [worker(tool.name(), "_fw_task", inputs)],
        "outputParameters": {"result": "${_fw_task.output.result}", "context": "${workflow.input.context}"},
    });
    stamp(&mut definition, agent);
    Ok(definition)
}

/// Marks the definition as an agent and keeps the description it came from.
pub(crate) fn stamp(definition: &mut Value, agent: &AgentConfig) {
    let mut capabilities = Vec::new();
    collect_capabilities(agent, &mut capabilities);
    let mut metadata = object(definition["metadata"].take());
    metadata.insert("classifier".into(), json!("agent"));
    metadata.insert("agent_capabilities".into(), json!(capabilities));
    metadata.insert("agentDef".into(), json!(agent));
    definition["metadata"] = Value::Object(metadata);
}

fn collect_capabilities(agent: &AgentConfig, found: &mut Vec<String>) {
    let own = match (agent.has_team(), agent.tools().is_empty()) {
        (true, false) => vec!["tool-calling".to_string(), "multi-agent-hybrid".into()],
        (true, true) => {
            let strategy = agent.strategy.unwrap_or_default().name().replace('_', "-");
            vec![format!("multi-agent-{strategy}")]
        }
        (false, false) => vec!["tool-calling".into()],
        (false, true) => vec!["simple".into()],
    };
    for capability in own {
        if !found.contains(&capability) {
            found.push(capability);
        }
    }
    let team = agent.agents().iter();
    for member in team
        .chain(agent.planner.as_deref())
        .chain(agent.fallback.as_deref())
    {
        collect_capabilities(member, found);
    }
}

pub(crate) fn definition(agent: &AgentConfig, about: &str) -> Value {
    json!({
        "name": agent.name,
        "version": 1,
        "description": format!("{about}{}", agent.name()),
        "inputParameters": ["prompt", "session_id", "media", "cwd"],
        "timeoutSeconds": 60,
    })
}

/// Set the tasks, the result and the time limit of a definition.
pub(crate) fn finish(definition: &mut Value, agent: &AgentConfig, tasks: Tasks, output: Value) {
    definition["tasks"] = json!(tasks);
    definition["outputParameters"] = output;
    definition["timeoutSeconds"] = json!(agent.timeout_seconds.max(0));
    if agent.timeout_seconds > 0 {
        definition["timeoutPolicy"] = json!("TIME_OUT_WF");
    }
}

/// Instructions as text, and the tasks that fetch them when a worker writes them.
pub(crate) fn instructions(agent: &AgentConfig, reference: &str) -> (Tasks, String) {
    let text = match &agent.instructions {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(map)) if map.contains_key("_worker_ref") => {
            let name = map["_worker_ref"].as_str().filter(|n| !n.trim().is_empty());
            let Some(name) = name else {
                return Default::default();
            };
            let ask = format!("{reference}_worker");
            let context = json!({"prompt": PROMPT, "session_id": SESSION, "media": MEDIA});
            let mut about = object(json!({"name": agent.name}));
            let optional = [
                ("model", agent.model.clone().map(Value::from)),
                ("description", agent.description.clone().map(Value::from)),
                (
                    "metadata",
                    agent
                        .metadata
                        .clone()
                        .filter(|m| !m.is_empty())
                        .map(Value::from),
                ),
            ];
            about.extend(
                optional
                    .into_iter()
                    .filter_map(|(k, v)| Some((k.to_string(), v?))),
            );
            let inputs = json!({
                "ctx": context, "context": context, "agent": about, "prompt": PROMPT,
                "session_id": SESSION, "sessionId": SESSION, "media": MEDIA,
            });
            let answer = json!({"worker_output": at(format!("{ask}.output"))});
            let tasks = vec![
                worker(name, &ask, inputs),
                script(reference, scripts::NORMALIZE_INSTRUCTIONS, answer),
            ];
            return (tasks, at(format!("{reference}.output.result")));
        }
        Some(other) => as_java_text(other),
    };
    (Vec::new(), text)
}

/// Text of a value in the form that Java gives to maps and lists.
fn as_java_text(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let entries = map.iter().map(|(k, v)| format!("{k}={}", as_java_text(v)));
            format!("{{{}}}", entries.collect::<Vec<_>>().join(", "))
        }
        Value::Array(list) => {
            format!(
                "[{}]",
                list.iter().map(as_java_text).collect::<Vec<_>>().join(", ")
            )
        }
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Calls that run once before the first turn, and what the model is told about them.
fn prefill(agent: &AgentConfig) -> (Tasks, Option<String>) {
    let calls = agent.prefill_tools.as_deref().unwrap_or_default();
    if calls.is_empty() {
        return (Vec::new(), None);
    }
    let agent = agent.reference();
    let mut told = String::from(
        "# Pre-loaded context\n\nThe following inputs were collected deterministically at the start of this run and are provided here as static context. They are NOT callable tools in this conversation — do not attempt to call any of them. If you need fresh information, use the tools advertised in your tool list.\n\n",
    );
    let mut tasks = Vec::new();
    let mut references = Vec::new();
    for (i, call) in calls.iter().enumerate() {
        let reference = format!("{agent}_prefill_{i}");
        let arguments = call.arguments.clone().unwrap_or_default();
        told.push_str(&format!("## {}", text(&call.tool_name)));
        if !arguments.is_empty() {
            let shown = arguments
                .iter()
                .map(|(k, v)| format!("{k}={}", as_java_text(v)));
            told.push_str(&format!("({})", shown.collect::<Vec<_>>().join(", ")));
        }
        told.push_str(&format!(
            "\n\n{}\n\n",
            at(format!("{reference}.output.result"))
        ));
        tasks.push(worker(
            text(&call.tool_name),
            &reference,
            Value::Object(arguments),
        ));
        references.push(reference);
    }
    if tasks.len() > 1 {
        let branches = tasks.into_iter().map(|t| vec![t]).collect();
        tasks = vec![
            fork(&format!("{agent}_prefill_fork"), branches),
            join(&format!("{agent}_prefill_join"), &references),
        ];
    }
    (tasks, Some(told))
}

/// The task that asks the model. `tools` is the list it may call, if any.
pub(crate) fn ask_model(
    agent: &AgentConfig,
    reference: &str,
    tools: Option<Vec<Value>>,
    prefilled: Option<String>,
) -> Built<Value> {
    let (provider, model) = parse_model(agent.model.as_deref())?;
    let mut inputs = object(json!({"llmProvider": provider, "model": model}));
    if agent.metadata_flag("_builtin_web_search") {
        if !matches!(provider.to_lowercase().as_str(), "openai" | "anthropic") {
            return invalid(format!(
                "Provider-native web search requires an OpenAI or Anthropic model; got '{provider}'"
            ));
        }
        inputs.insert("webSearch".into(), json!(true));
    }
    if let Some(url) = agent.base_url.as_ref().filter(|u| !u.trim().is_empty()) {
        inputs.insert("baseUrl".into(), json!(url));
    }

    let mut messages = Vec::new();
    match &agent.instructions {
        Some(Value::Object(template))
            if template.contains_key("name")
                && template.get("type") == Some(&json!("prompt_template")) =>
        {
            inputs.insert("instructionsTemplate".into(), template["name"].clone());
            for (from, to) in [
                ("variables", "templateVariables"),
                ("version", "promptVersion"),
            ] {
                if let Some(value) = template.get(from).filter(|v| !v.is_null()) {
                    inputs.insert(to.into(), value.clone());
                }
            }
        }
        _ => {
            let system = system_text(agent, tools.is_some(), &mut inputs);
            if !system.is_empty() {
                messages.push(message("system", system));
            }
        }
    }
    if let Some(memory) = agent.memory.as_ref().and_then(|m| m.messages.as_ref()) {
        messages.extend(memory.iter().cloned());
    }
    messages.extend(prefilled.map(|told| message("system", told)));
    messages.push(json!({"role": "user", "message": PROMPT, "media": MEDIA}));
    inputs.insert("messages".into(), json!(messages));

    let has_tools = tools.is_some();
    if let Some(tools) = tools {
        inputs.insert("tools".into(), json!(tools));
    }
    inputs.insert(
        "maxTokens".into(),
        json!(agent.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)),
    );
    if let Some(budget) = agent.context_window_budget {
        inputs.insert("contextWindowBudget".into(), json!(budget));
    }
    if let Some(temperature) = agent.temperature {
        inputs.insert("temperature".into(), json!(temperature));
    } else if has_tools {
        inputs.insert("temperature".into(), json!(0));
    }
    let thinking = agent.thinking_config.as_ref().filter(|t| t.enabled);
    if let Some(thinking) = thinking {
        let tokens = thinking
            .budget_tokens
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_THINKING_TOKENS);
        inputs.insert("thinkingTokenLimit".into(), json!(tokens));
    }
    if let Some(effort) = agent
        .reasoning_effort
        .as_ref()
        .filter(|e| !e.trim().is_empty())
        && (thinking.is_some() || !provider.eq_ignore_ascii_case("anthropic"))
    {
        inputs.insert("reasoningEffort".into(), json!(effort));
        inputs.insert("reasoningSummary".into(), json!("auto"));
    }
    let mut ask = named(
        "LLM_CHAT_COMPLETE",
        "LLM_CHAT_COMPLETE",
        reference,
        Value::Object(inputs),
    );
    ask["taskDefinition"] = json!({
        "name": "LLM_CHAT_COMPLETE",
        "retryCount": 3,
        "retryLogic": "EXPONENTIAL_BACKOFF",
        "retryDelaySeconds": 2,
        "backoffScaleFactor": 2,
    });
    Ok(ask)
}

fn system_text(agent: &AgentConfig, has_tools: bool, inputs: &mut Object) -> String {
    let (_, mut text) = instructions(agent, &format!("{}_instructions", agent.reference()));
    if has_tools && text.is_empty() {
        text = "You are a helpful assistant.".into();
    }
    if let Some(schema) = agent.output_type.as_ref().and_then(|t| t.schema.as_ref()) {
        let definitions = schema.get("$defs").and_then(Value::as_object);
        let schema = short_schema(&inline_references(&json!(schema), definitions, 0));
        if has_tools {
            text.push_str(&format!("\n\nWhen providing your final answer, respond with a JSON object matching this schema: {schema}. Output only valid JSON."));
        } else {
            let gap = if text.is_empty() { "" } else { "\n\n" };
            text.push_str(&format!("{gap}Respond with a JSON object matching this schema: {schema}. Output only valid JSON, no other text."));
            inputs.insert("jsonOutput".into(), json!(true));
        }
    }
    let listed = |list: &Option<Vec<String>>| {
        list.as_ref()
            .filter(|l| !l.is_empty())
            .map(|l| l.join(", "))
    };
    if let Some(code) = agent.code_execution.as_ref().filter(|c| c.enabled) {
        let languages = listed(&code.allowed_languages);
        let languages = languages.as_deref().unwrap_or("python, javascript, bash");
        text.push_str(&format!("\n\nYou have code execution capabilities. Use the execute_code tool to write and run code. Supported languages: {languages}. Each execution runs in an isolated environment — no state, variables, or imports persist between calls. Always include all necessary imports at the top of every code block (e.g. import subprocess, import os, import json)."));
        if let Some(commands) = listed(&code.allowed_commands) {
            text.push_str(&format!(
                " Allowed shell commands: {commands}. Do not use other commands."
            ));
        }
    }
    if let Some(cli) = agent.cli_config.as_ref().filter(|c| c.enabled) {
        text.push_str("\n\nYou have CLI command execution capabilities. Use the run_command tool to execute shell commands directly. By default commands run without a shell interpreter (safer). Set shell=True only when you need pipes, redirects, or glob expansion.");
        if let Some(commands) = listed(&cli.allowed_commands) {
            text.push_str(&format!(
                " Allowed commands: {commands}. Do not use other commands."
            ));
        }
        if !cli.allow_shell {
            text.push_str(" Shell mode is disabled — do not set shell=True.");
        }
    }
    if agent.enable_planning == Some(true) {
        text.push_str("\n\nBefore executing, create a step-by-step plan. Think through each step carefully, then execute the plan systematically using your available tools. After each step, verify progress before moving to the next.");
    }
    text
}

const MAX_SCHEMA_DEPTH: usize = 32;

/// Put the types that a schema refers to in place of the references.
fn inline_references(node: &Value, definitions: Option<&Object>, depth: usize) -> Value {
    match node {
        Value::Object(map) if map.contains_key("$ref") => {
            let name = map["$ref"]
                .as_str()
                .and_then(|r| r.strip_prefix("#/$defs/"));
            match name.and_then(|n| definitions?.get(n)) {
                // A type that contains itself would never end.
                Some(found) if found.is_object() && depth < MAX_SCHEMA_DEPTH => {
                    inline_references(found, definitions, depth + 1)
                }
                _ => node.clone(),
            }
        }
        Value::Object(map) => {
            let entries = map.iter().filter(|(k, _)| *k != "$defs");
            let entries =
                entries.map(|(k, v)| (k.clone(), inline_references(v, definitions, depth)));
            Value::Object(entries.collect())
        }
        Value::Array(list) => list
            .iter()
            .map(|v| inline_references(v, definitions, depth))
            .collect(),
        other => other.clone(),
    }
}

/// A schema in a few words, for a prompt.
fn short_schema(node: &Value) -> String {
    let Value::Object(map) = node else {
        return as_java_text(node);
    };
    let kind = map.get("type").map(as_java_text);
    match kind.as_deref() {
        Some("array") => match map.get("items") {
            Some(items) if items.is_object() => format!("[{}]", short_schema(items)),
            _ => "list".into(),
        },
        kind if kind == Some("object") || map.contains_key("properties") => {
            let Some(properties) = map.get("properties").and_then(Value::as_object) else {
                return "object".into();
            };
            let fields = properties
                .iter()
                .map(|(k, v)| format!("'{k}': {}", short_schema(v)));
            format!("{{{}}}", fields.collect::<Vec<_>>().join(", "))
        }
        Some("string") => "str".into(),
        Some("integer") => "int".into(),
        Some("number") => "float".into(),
        Some("boolean") => "bool".into(),
        Some("null") => "None".into(),
        kind => {
            if let Some(Value::Array(variants)) = map.get("anyOf") {
                let mut parts: Vec<String> = Vec::new();
                for part in variants.iter().map(short_schema).filter(|p| p != "None") {
                    if !parts.contains(&part) {
                        parts.push(part);
                    }
                }
                parts.push("None".into());
                parts.join(" | ")
            } else if let Some(values) = map.get("enum") {
                as_java_text(values)
            } else {
                kind.unwrap_or("any").into()
            }
        }
    }
}

/// The task of a callback, if the agent has one at this position.
fn callback(agent: &AgentConfig, position: &str, llm: Option<&str>) -> Option<Value> {
    let callbacks = agent.callbacks.iter().flatten();
    let callback = callbacks
        .into_iter()
        .find(|c| c.position.as_deref() == Some(position))?;
    let mut inputs = json!({"callback_position": position, "agent_name": agent.name});
    if let Some(llm) = llm {
        inputs["llm_result"] = json!(at(format!("{llm}.output.result")));
        inputs["tool_calls"] = json!(at(format!("{llm}.output.toolCalls")));
    }
    Some(worker(
        text(&callback.task_name),
        &format!("{}_{position}", agent.name()),
        inputs,
    ))
}

fn resolve_output(reference: &str, llm: &str) -> Value {
    script(
        reference,
        scripts::RESOLVE_OUTPUT,
        json!({
            "llm_result": at(format!("{llm}.output.result")),
            "finish_reason": at(format!("{llm}.output.finishReason")),
            "fixed_output": "${workflow.variables._fixed_output}",
            "edited_output": "${workflow.variables._human_edited_output}",
        }),
    )
}

/// The answers of failed checks count as messages of the user.
fn add_participants(ask: &mut Value, retries: &[String]) {
    if !retries.is_empty() {
        let users = retries
            .iter()
            .map(|r| (r.clone(), json!("user")))
            .collect::<Object>();
        ask["inputParameters"]["participants"] = Value::Object(users);
    }
}

/// Everything that a loop condition reads.
fn loop_inputs(references: &[&str], verdicts: &[(String, bool)]) -> Object {
    let mut inputs = Object::new();
    let all = references
        .iter()
        .copied()
        .chain(verdicts.iter().map(|(name, _)| name.as_str()));
    for name in all {
        inputs.insert(name.into(), json!(at(name)));
    }
    inputs
}

fn simple(agent: &AgentConfig) -> Built<Value> {
    let name = agent.reference();
    let llm = format!("{name}_llm");
    let mut definition = definition(agent, "Agent workflow for ");
    let (before, _) = instructions(agent, &format!("{name}_instructions"));
    let (prefills, told) = prefill(agent);
    let mut ask = ask_model(agent, &llm, None, told)?;

    let mut tasks = Vec::new();
    tasks.extend(callback(agent, "before_agent", None));
    tasks.extend(before);
    tasks.extend(prefills);
    let guardrails = agent.output_guardrails();
    if guardrails.is_empty() {
        tasks.extend(callback(agent, "before_model", Some(&llm)));
        tasks.push(ask);
        tasks.extend(callback(agent, "after_model", Some(&llm)));
        tasks.extend(callback(agent, "after_agent", Some(&llm)));
        definition["tasks"] = json!(tasks);
        definition["outputParameters"] = json!({
            "result": at(format!("{llm}.output.result")),
            "finishReason": at(format!("{llm}.output.finishReason")),
            "context": "${workflow.input.context}",
        });
        return Ok(definition);
    }

    let content = at(format!("{llm}.output.result"));
    let checks = Checks::output(&guardrails, agent.name(), &content, agent.model.as_deref())?;
    add_participants(&mut ask, &checks.retries);
    let mut over = Vec::new();
    over.extend(callback(agent, "before_model", Some(&llm)));
    over.push(ask);
    over.extend(callback(agent, "after_model", Some(&llm)));
    over.extend(checks.tasks);

    let turn = format!("{name}_loop");
    let mut reason =
        format!("$.{llm}['finishReason'] == 'LENGTH' || $.{llm}['finishReason'] == 'MAX_TOKENS'");
    if !checks.verdicts.is_empty() {
        reason.push_str(&format!(" || ({})", wants_retry(&checks.verdicts)));
    }
    let condition = format!(
        "if ( $.{turn}['iteration'] < {} && $._stop_requested != true && ({reason}) ) {{ true; }} else {{ false; }}",
        agent.turns()
    );
    let mut inputs = loop_inputs(&[&llm], &checks.verdicts);
    inputs.insert(
        "_stop_requested".into(),
        json!("${workflow.variables._stop_requested}"),
    );
    tasks.push(repeat(&turn, condition, over, inputs));
    let resolve = format!("{name}_resolve_output");
    tasks.push(resolve_output(&resolve, &llm));
    tasks.extend(callback(agent, "after_agent", Some(&llm)));
    let output = json!({
        "result": at(format!("{resolve}.output.result.result")),
        "finishReason": at(format!("{resolve}.output.result.finishReason")),
        "context": "${workflow.input.context}",
    });
    finish(&mut definition, agent, tasks, output);
    Ok(definition)
}

/// What the model sees before each turn: signals, results of tools and shared state.
pub(crate) fn inject_context(reference: &str) -> Value {
    script(
        reference,
        scripts::CONTEXT_INJECTION,
        json!({
            "state": STATE,
            "signals": "${workflow.variables._signal_injection}",
            "toolResults": "${workflow.variables._last_tool_results}",
            "maxSize": CONTEXT_MAX_BYTES,
            "maxValueSize": CONTEXT_MAX_VALUE_BYTES,
        }),
    )
}

pub(crate) fn add_context_to_prompt(ask: &mut Value, inject: &str) {
    let messages = ask["inputParameters"]["messages"].as_array_mut();
    let prompt = messages.into_iter().flatten().find(|m| m["role"] == "user");
    if let Some(prompt) = prompt {
        let text = format!("{}{PROMPT}", at(format!("{inject}.output.result")));
        *prompt = json!({"role": "user", "message": text, "media": MEDIA});
    }
}

/// An agent that calls tools in a loop. With `hands_over`, it can also give the
/// conversation to one of its sub-agents.
fn with_tools(agent: &AgentConfig, hands_over: bool) -> Built<Value> {
    let name = agent.reference();
    let step = |step: &str| format!("{name}_{step}");
    let llm = step("llm");
    let about = if hands_over {
        "Hybrid agent: "
    } else {
        "Agent workflow for "
    };
    let mut definition = definition(agent, about);

    let mut tools = agent.tools().to_vec();
    let transfers = agent
        .agents()
        .iter()
        .filter(|_| hands_over)
        .map(|sub| (format!("{name}_transfer_to_{}", sub.reference()), sub));
    let transfers = transfers.collect::<Vec<_>>();
    for (transfer, sub) in &transfers {
        let summary = sub.summary(|| format!("Agent: {}", sub.name()));
        let about = format!("Transfer the conversation to {}. {summary}", sub.name());
        let mut tool = ToolConfig::new("worker", transfer, about);
        tool.input_schema = Some(json!({"type": "object", "properties": {}, "required": []}));
        tools.push(tool);
    }

    let approval = tools.iter().any(|t| t.approval_required);
    let (before, _) = instructions(agent, &step("instructions"));
    let discovery = discover(agent.name(), &tools, agent.model.as_deref())?;
    let (prefills, told) = prefill(agent);
    let known = discovery.is_none().then(|| specs(&tools));
    let mut ask = ask_model(agent, &llm, known, told)?;
    if let Some(Discovery { tools, .. }) = &discovery {
        ask["inputParameters"]["tools"] = json!(tools);
    }
    if approval
        && !hands_over
        && let Some(messages) = ask["inputParameters"]["messages"].as_array_mut()
    {
        messages.push(message("system", "${workflow.variables._human_feedback}"));
    }
    let calls = Calls {
        agent: name.clone(),
        llm: &llm,
        tools: agent.tools(),
        model: agent.model.as_deref(),
        approval,
        discovered: discovery.as_ref().map(|d| Discovered {
            mcp: d.mcp.as_deref(),
            api: Some(&d.api),
        }),
    };
    let (mut router, tool_checks) = calls.router()?;

    let inject = step("ctx_inject");
    add_context_to_prompt(&mut ask, &inject);
    let mut checks = match agent.output_guardrails() {
        guardrails if guardrails.is_empty() => Checks::default(),
        guardrails => {
            let content = at(format!("{llm}.output.result"));
            Checks::output(&guardrails, agent.name(), &content, agent.model.as_deref())?
        }
    };
    checks.verdicts.extend(tool_checks.verdicts);
    checks.retries.extend(tool_checks.retries);
    add_participants(&mut ask, &checks.retries);

    let mut over = vec![inject_context(&inject)];
    if !hands_over {
        over.extend(callback(agent, "before_model", Some(&llm)));
    }
    over.push(ask);
    if !hands_over {
        over.extend(callback(agent, "after_model", Some(&llm)));
    }
    over.extend(checks.tasks);

    let turn = step("loop");
    let called = format!("($.{llm}['toolCalls'] != null && $.{llm}['toolCalls'].length > 0)");
    let mut reason = called.clone();
    if !checks.verdicts.is_empty() {
        reason = format!("({called} || {})", wants_retry(&checks.verdicts));
    }
    let mut also = String::new();
    let mut read = vec![llm.clone()];
    let transfer = step("check_transfer");
    if hands_over {
        let targets = transfers
            .iter()
            .map(|(t, sub)| (t.clone(), json!(sub.name)));
        let targets = Value::Object(targets.collect());
        over.push(detect_transfer(&transfer, &llm, &targets));
        only_without_transfer(&mut router, &transfer);
        reason = format!("({reason} && ($.{transfer}.result.is_transfer != true))");
        read.push(transfer.clone());
    } else if let Some(calls) = router["decisionCases"]["tool_call"].as_array_mut() {
        if let Some(first) = callback(agent, "before_tool", Some(&llm)) {
            calls.insert(0, first);
        }
        calls.extend(callback(agent, "after_tool", Some(&llm)));
    }
    over.push(router);
    if !hands_over {
        for (task, reference) in
            stop_checks(agent, &format!("{llm}.output.result"), &turn, Some(&llm))
        {
            over.push(task);
            also.push_str(&format!(" && $.{reference}.should_continue == true"));
            read.push(reference);
        }
    }
    let condition = format!(
        "if ( $.{turn}['iteration'] < {} && $._stop_requested != true && ($.{llm}['finishReason'] == 'LENGTH' || $.{llm}['finishReason'] == 'MAX_TOKENS' || {reason}){also} ) {{ true; }} else {{ false; }}",
        agent.turns()
    );
    let read = read.iter().map(String::as_str).collect::<Vec<_>>();
    let mut inputs = loop_inputs(&read, &checks.verdicts);
    inputs.insert(
        "_stop_requested".into(),
        json!("${workflow.variables._stop_requested}"),
    );
    let turns = repeat(&turn, condition, over, inputs);

    let mut tasks = Vec::new();
    if !hands_over {
        tasks.extend(callback(agent, "before_agent", None));
    }
    tasks.extend(discovery.into_iter().flat_map(|d| d.tasks));
    tasks.extend(before);
    let resolve = step("ctx_resolve");
    tasks.push(resolve_context(&resolve));
    let mut state = json!({
        "_agent_state": at(format!("{resolve}.output.result")),
        "_last_tool_results": [],
        "_stop_requested": false,
        "_signal_injection": "",
    });
    if approval {
        state["_human_feedback"] = json!("");
    }
    tasks.push(set(&step("init_state"), state));
    tasks.extend(prefills);

    if hands_over {
        tasks.push(turns);
        tasks.push(hand_over(agent, &name, &transfer)?);
        let mut results = object(json!({"direct": at(format!("{llm}.output.result"))}));
        for sub in agent.agents() {
            let result = at(format!("{name}_transfer_{}.output.result", sub.reference()));
            results.insert(sub.name().into(), json!(result));
        }
        let output = json!({
            "result": results,
            "finishReason": at(format!("{llm}.output.finishReason")),
            "context": STATE,
        });
        finish(&mut definition, agent, tasks, output);
        return Ok(definition);
    }

    tasks.push(
        match agent.required_tools.as_ref().filter(|r| !r.is_empty()) {
            Some(required) => insist_on_tools(&name, &turn, turns, required),
            None => turns,
        },
    );
    tasks.extend(callback(agent, "after_agent", Some(&llm)));
    let mut output = json!({
        "rejectionReason": "${workflow.variables.rejectionReason}",
        "context": STATE,
    });
    if agent.output_guardrails().is_empty() {
        let last = step("synth_output");
        let inputs = json!({
            "llm_result": at(format!("{llm}.output.result")),
            "tool_calls": at(format!("{llm}.output.toolCalls")),
        });
        tasks.push(script(&last, SYNTHESIZE, inputs));
        output["result"] = json!(at(format!("{last}.output.result")));
        output["finishReason"] = json!(at(format!("{llm}.output.finishReason")));
    } else {
        let last = step("resolve_output");
        tasks.push(resolve_output(&last, &llm));
        output["result"] = json!(at(format!("{last}.output.result.result")));
        output["finishReason"] = json!(at(format!("{last}.output.result.finishReason")));
    }
    finish(&mut definition, agent, tasks, output);
    Ok(definition)
}

/// Repeat the whole loop, at most three times, until the required tools were called.
fn insist_on_tools(name: &str, turn: &str, turns: Value, required: &[String]) -> Value {
    let check = format!("{name}_required_tools_check");
    let outer = format!("{name}_required_tools_loop");
    let expression = format!(
        "(function() {{  var required = {};  var output = $.completedTaskNames;  var outputStr = JSON.stringify(output);  var missing = [];  for (var i = 0; i < required.length; i++) {{  if (outputStr.indexOf(required[i]) < 0) missing.push(required[i]);  }}  if (missing.length > 0) {{  return {{ satisfied: false, missing: missing,     message: 'You MUST call these tools before completing: ' + missing.join(', ') }};  }}  return {{ satisfied: true }};}})()",
        json!(required)
    );
    let done = json!({"completedTaskNames": at(format!("{turn}.output"))});
    let condition = format!(
        "if ( $.{check}.output.satisfied == false && $.{outer}['iteration'] < 3 ) {{ true; }} else {{ false; }}"
    );
    let over = vec![turns, script(&check, expression, done)];
    repeat(&outer, condition, over, loop_inputs(&[&check], &[]))
}

/// Workers that decide whether the agent is finished, with the reference of each.
pub(crate) fn stop_checks(
    agent: &AgentConfig,
    result: &str,
    turn: &str,
    llm: Option<&str>,
) -> Vec<(Value, String)> {
    let name = agent.reference();
    let mut found = Vec::new();
    let mut add = |task: &str, reference: String| {
        let mut inputs =
            json!({"result": at(result), "iteration": at(format!("{turn}.output.iteration"))});
        if let Some(llm) = llm {
            inputs["messages"] = json!(at(format!("{llm}.input.messages")));
        }
        found.push((worker(task, &reference, inputs), reference));
    };
    if let Some(stop) = &agent.stop_when {
        add(text(&stop.task_name), format!("{name}_stop_when"));
    }
    if agent.termination.is_some() {
        let reference = format!("{name}_termination");
        add(&reference.clone(), reference);
    }
    found
}

/// `targets` maps the name of each transfer tool to the agent it leads to.
pub(crate) fn detect_transfer(reference: &str, llm: &str, targets: &Value) -> Value {
    let expression = fill(scripts::DETECT_TRANSFER, &[("allowed", targets)]);
    let calls = json!({"tool_calls": at(format!("{llm}.output.toolCalls"))});
    let mut task = script(reference, expression, calls);
    task["name"] = json!("INLINE");
    task
}

/// A turn that hands the conversation over does not run its other calls.
pub(crate) fn only_without_transfer(router: &mut Value, transfer: &str) {
    let is_transfer = at(format!("{transfer}.output.result.is_transfer"));
    router["inputParameters"]["isTransfer"] = json!(is_transfer);
    router["expression"] = json!(
        "$.isTransfer == true ? 'none' : ($.toolCalls != null && $.toolCalls.length > 0 ? 'tool_call' : 'none')"
    );
}

fn hand_over(agent: &AgentConfig, name: &str, transfer: &str) -> Built<Value> {
    let mut targets = Vec::new();
    for sub in agent.agents() {
        let reference = format!("{name}_transfer_{}", sub.reference());
        targets.push((sub.name(), vec![sub_agent(sub, &reference, PROMPT, STATE)?]));
    }
    let to = at(format!("{transfer}.output.result.transfer_to"));
    let mut switch = switch(
        &format!("{name}_transfer_check"),
        to,
        cases(targets),
        Vec::new(),
    );
    if let Some(switch) = switch.as_object_mut() {
        switch.shift_remove("defaultCase");
    }
    Ok(switch)
}

/// The sub-workflow that runs another agent.
pub(crate) fn sub_agent(
    sub: &AgentConfig,
    reference: &str,
    prompt: &str,
    context: &str,
) -> Built<Value> {
    let mut inputs =
        json!({"prompt": prompt, "media": MEDIA, "session_id": SESSION, "context": context});
    if text(&sub.include_contents).eq_ignore_ascii_case("none") {
        inputs["include_contents"] = json!("none");
    }
    if sub.external {
        let mut task = named("SUB_WORKFLOW", sub.name(), reference, inputs);
        task["subWorkflowParam"] = json!({"name": sub.name});
        return Ok(task);
    }
    Ok(sub_workflow(sub.name(), reference, compile(sub)?, inputs))
}

pub(crate) fn is_claude_code(agent: &AgentConfig) -> bool {
    text(&agent.model).starts_with(CLAUDE_CODE)
}

/// Any value as text.
pub(crate) fn as_text(reference: &str, value: String) -> Value {
    script(
        reference,
        "(function(){ var v = $.raw; return (v == null || v === undefined) ? '' : (typeof v === 'object' ? JSON.stringify(v) : String(v)); })()",
        json!({"raw": value}),
    )
}

/// Runs `visit` on every list of tasks directly inside `task`.
fn for_each_list(task: &mut Value, visit: &mut dyn FnMut(&mut Value)) {
    for key in ["loopOver", "defaultCase"] {
        if let Some(list) = task.get_mut(key) {
            visit(list);
        }
    }
    if let Some(Value::Object(cases)) = task.get_mut("decisionCases") {
        cases.values_mut().for_each(&mut *visit);
    }
    if let Some(Value::Array(branches)) = task.get_mut("forkTasks") {
        branches.iter_mut().for_each(visit);
    }
}

/// Tasks without a name take their reference as the name.
pub(crate) fn name_tasks(tasks: &mut Value) {
    for task in tasks.as_array_mut().into_iter().flatten() {
        if task["type"] == "LLM_CHAT_COMPLETE" {
            task["name"] = json!("llm_chat_complete");
        } else if task
            .get("name")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            task["name"] = task["taskReferenceName"].clone();
        }
        for_each_list(task, &mut name_tasks);
        if let Some(nested) = task.pointer_mut("/subWorkflowParam/workflowDefinition/tasks") {
            name_tasks(nested);
        }
    }
}

/// Give a second task of the same reference another one, also where it is read.
fn unique_references(definition: &mut Value) {
    let mut renames = Vec::new();
    rename_repeated(&mut definition["tasks"], &mut HashSet::new(), &mut renames);
    if !renames.is_empty() {
        update_references(&mut definition["tasks"], &renames);
        replace_references(&mut definition["outputParameters"], &renames);
    }
}

fn rename_repeated(
    tasks: &mut Value,
    seen: &mut HashSet<String>,
    renames: &mut Vec<(String, String)>,
) {
    for task in tasks.as_array_mut().into_iter().flatten() {
        let current = task["taskReferenceName"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !current.is_empty() && !seen.insert(current.clone()) {
            let mut n = 2;
            while !seen.insert(format!("{current}_{n}")) {
                n += 1;
            }
            let new = format!("{current}_{n}");
            task["taskReferenceName"] = json!(new);
            renames.retain(|(old, _)| *old != current);
            renames.push((current, new));
        }
        for_each_list(task, &mut |list| rename_repeated(list, seen, renames));
        if let Some(nested) = task.pointer_mut("/subWorkflowParam/workflowDefinition")
            && nested.is_object()
        {
            unique_references(nested);
        }
    }
}

fn update_references(tasks: &mut Value, renames: &[(String, String)]) {
    for task in tasks.as_array_mut().into_iter().flatten() {
        for key in ["inputParameters", "expression"] {
            if let Some(value) = task.get_mut(key) {
                replace_references(value, renames);
            }
        }
        for_each_list(task, &mut |list| update_references(list, renames));
    }
}

fn replace_references(value: &mut Value, renames: &[(String, String)]) {
    match value {
        Value::String(text) if text.contains("${") => {
            for (old, new) in renames {
                *text = text.replace(&format!("${{{old}."), &format!("${{{new}."));
                *text = text.replace(&format!("${{{old}}}"), &format!("${{{new}}}"));
            }
        }
        Value::Array(list) => list.iter_mut().for_each(|v| replace_references(v, renames)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|v| replace_references(v, renames)),
        _ => {}
    }
}

/// `name` as a task reference that no other task has yet.
pub(crate) fn allocate(used: &mut HashSet<String>, name: &str) -> String {
    let mut candidate = name.to_string();
    let mut n = 2;
    while !used.insert(candidate.clone()) {
        candidate = format!("{name}_{n}");
        n += 1;
    }
    candidate
}

/// A gate decides after a stage of a pipeline whether the next one runs.
pub(crate) fn gate(config: &Object, name: &str, previous: &str) -> Built<Value> {
    if config.get("type") == Some(&json!("text_contains")) {
        let sensitive = config.get("caseSensitive") != Some(&json!(false));
        let wanted = config
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let wanted = if sensitive {
            wanted.to_string()
        } else {
            wanted.to_lowercase()
        };
        let lower = if sensitive {
            ""
        } else {
            "content = content.toLowerCase();"
        };
        let expression = format!(
            "(function() {{var content = String($.result || '');{lower}var sentinel = {};var found = content.indexOf(sentinel) >= 0;return {{decision: found ? 'stop' : 'continue'}};}})()",
            scripts::quoted(&wanted)
        );
        return Ok(script(name, expression, json!({"result": previous})));
    }
    match config.get("taskName") {
        Some(task) => Ok(worker(
            task.as_str().unwrap_or_default(),
            name,
            json!({"result": previous}),
        )),
        None => {
            let kind = config.get("type").and_then(Value::as_str).unwrap_or("null");
            invalid(format!("Unknown gate type: {kind}"))
        }
    }
}

/// The part of a name after which the target of a transfer follows.
pub(crate) const TRANSFER: &str = "_transfer_to_";

pub(crate) fn transfer_targets(tools: &[ToolConfig]) -> Value {
    let targets = tools.iter().filter_map(|tool| {
        let (_, target) = tool.name().split_once(TRANSFER)?;
        Some((tool.name().to_string(), json!(target)))
    });
    Value::Object(targets.collect())
}

pub(crate) fn step_name(agent: &AgentConfig, step: &str) -> String {
    format!("{}_{step}", reference(agent.name()))
}
