//! What a model is told in an LLM_CHAT_COMPLETE task: the messages of the task, what was
//! said and done in earlier turns of the same loop, and a summary when that gets too long.
//!
//! Follows `AgentChatCompleteTaskMapper` of Conductor OSS (Apache License 2.0).

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::engine::expression::strip_iteration;
use crate::engine::{is_task_successful, is_task_terminal};
use crate::models::TaskResult;

/// Exchanges kept word for word when older ones are summarised.
const RECENT_EXCHANGES: usize = 5;
const CHARS_PER_TOKEN: f64 = 3.5;
const CONTINUE: &str = "Please continue where you left off.";
const NOTHING_TO_SAY: &str = "No non-empty user prompt or media was available for the LLM call. The execution started with an empty prompt or an upstream step produced empty output.";
/// Tools whose results only confirm that something was written.
const WRITE_ONLY_TOOLS: [&str; 2] = ["contextbook_write", "contextbook_summary"];

/// Tokens a model can read, by the first matching prefix of its name.
const CONTEXT_WINDOWS: [(&str, usize); 20] = [
    ("gpt-5.4", 1_050_000),
    ("gpt-5", 400_000),
    ("gpt-4.1", 1_047_576),
    ("o4-mini", 200_000),
    ("o3", 200_000),
    ("o1-mini", 128_000),
    ("o1", 200_000),
    ("gpt-4o", 128_000),
    ("gpt-4-turbo", 128_000),
    ("gpt-3.5-turbo", 16_385),
    ("claude-opus-4-6", 1_000_000),
    ("claude-sonnet-4-6", 1_000_000),
    ("claude-sonnet-4-5", 1_000_000),
    ("claude-sonnet-4-0", 1_000_000),
    ("claude-opus-4-5", 200_000),
    ("claude-opus-4-1", 200_000),
    ("claude-opus-4-0", 200_000),
    ("claude-haiku-4-5", 200_000),
    ("claude", 200_000),
    ("gemini", 1_048_576),
];

pub(super) fn continue_from(said: &str) -> String {
    if said.trim().is_empty() {
        CONTINUE.into()
    } else {
        format!("You were saying:\n\n{said}\n\n{CONTINUE}")
    }
}

fn message(role: &str, text: impl Into<String>) -> Value {
    json!({ "role": role, "message": text.into(), "media": [] })
}

fn role(message: &Value) -> &str {
    message["role"].as_str().unwrap_or_default()
}

fn said(message: &Value) -> &str {
    message["message"].as_str().unwrap_or_default()
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

/// Text of a value, without quotes when it is a string.
pub(super) fn plain(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Complete the input of the chat task `reference`. An error ends the workflow.
pub(super) fn prepare(
    input: &mut Value,
    reference: &str,
    tasks: &[TaskResult],
) -> Result<(), String> {
    if !input.is_object() {
        *input = json!({});
    }
    let mut messages = match input["messages"].take() {
        Value::Array(messages) => messages,
        Value::Null => vec![],
        other => {
            return Err(format!(
                "Error preparing chat completion task input: 'messages' is not a list: {other}"
            ));
        }
    };
    for message in &mut messages {
        let Some(fields) = message.as_object_mut() else {
            return Err(
                "Error preparing chat completion task input: a message is not an object".into(),
            );
        };
        if let Some(text) = fields
            .get_mut("message")
            .filter(|text| !text.is_string() && !text.is_null())
        {
            *text = plain(text).into();
        }
        if !fields.get("media").is_some_and(Value::is_array) {
            fields.insert("media".into(), json!([]));
        }
    }
    if messages.is_empty()
        && let Some(text) = input["userInput"].as_str()
    {
        messages.push(super::chat::message("user", text));
    }

    messages.extend(history(input, reference, tasks));
    condense(input, &mut messages, reference, tasks);
    if let Some(variables) = input["promptVariables"].as_object() {
        for message in &mut messages {
            let mut text = said(message).to_string();
            for (name, value) in variables {
                text = text.replace(&format!("${{{name}}}"), &plain(value));
            }
            if message["message"].is_string() {
                message["message"] = text.into();
            }
        }
    }
    messages.retain(|message| {
        has_text(message) || has_media(message) || !list(message, "toolCalls").is_empty()
    });
    shorten_write_only(&mut messages);
    if !messages
        .iter()
        .any(|m| role(m) == "user" && (has_text(m) || has_media(m)))
    {
        return Err(NOTHING_TO_SAY.into());
    }
    if messages
        .last()
        .is_some_and(|last| !matches!(role(last), "user" | "tool"))
    {
        messages.push(super::chat::message("user", CONTINUE));
    }
    if input["jsonOutput"] == true
        && !messages
            .iter()
            .any(|m| role(m) == "user" && said(m).to_lowercase().contains("json"))
    {
        messages.push(super::chat::message(
            "user",
            "Formatting instruction: return the response as json.",
        ));
    }
    input["messages"] = messages.into();
    if !input["tools"].is_array() {
        input["tools"] = json!([]);
    }
    Ok(())
}

fn has_text(message: &Value) -> bool {
    !said(message).trim().is_empty()
}

fn has_media(message: &Value) -> bool {
    list(message, "media")
        .iter()
        .any(|m| m.as_str().is_some_and(|m| !m.trim().is_empty()))
}

/// The name in the definition, and the suffix the loops around the task added.
fn split(reference: &str) -> (&str, &str) {
    let name = std::iter::successors(Some(reference), |name| strip_iteration(name))
        .last()
        .unwrap_or(reference);
    reference.split_at(name.len())
}

/// Earlier turns: what the model answered, and what the tools it called returned.
fn history(input: &Value, reference: &str, tasks: &[TaskResult]) -> Vec<Value> {
    let name = split(reference).0;
    // The provider keeps the conversation itself, or cannot continue its own words.
    let own_turns = input["previousResponseId"]
        .as_str()
        .is_none_or(|id| id.trim().is_empty())
        && !input["llmProvider"]
            .as_str()
            .is_some_and(|p| p.eq_ignore_ascii_case("anthropic"));

    let mut history = Vec::new();
    for task in tasks
        .iter()
        .filter(|t| is_task_terminal(&t.status) && t.reference_task_name != reference)
    {
        let (task_name, turn) = split(&task.reference_task_name);
        let speaker = if task_name == name {
            if !own_turns {
                continue;
            }
            "assistant"
        } else {
            match input["participants"][task_name].as_str() {
                Some(role) => role,
                None => continue,
            }
        };
        let output = &task.output_data;
        if matches!(
            task.task_type.as_str(),
            "HTTP" | "SIMPLE" | "MCP" | "CALL_MCP_TOOL"
        ) {
            history.push(json!({ "role": "tool", "message": null, "media": [], "toolCalls": [{
                "taskReferenceName": task.reference_task_name, "name": task.task_def_name, "type": task.task_type,
                "inputParameters": task.input_data, "output": output,
            }] }));
        } else if task.task_type == "SUB_WORKFLOW" {
        } else if !list(output, "toolCalls").is_empty() {
            history.extend(tool_exchange(list(output, "toolCalls"), turn, tasks));
        } else if !output["result"].is_null() {
            let result = &output["result"];
            let text = plain(result.get("response").unwrap_or(result));
            let cut_off = matches!(
                output["finishReason"].as_str(),
                Some("MAX_TOKENS" | "LENGTH")
            );
            let mut turn = if cut_off && !text.trim().is_empty() {
                message("user", continue_from(&text))
            } else {
                message(if cut_off { "user" } else { speaker }, text)
            };
            turn["media"] = list(output, "media")
                .iter()
                .filter_map(|m| m.get("location").cloned())
                .collect();
            history.push(turn);
        }
    }
    history
}

/// The tool calls of one turn that have a result, followed by those results.
fn tool_exchange(calls: &[Value], turn: &str, tasks: &[TaskResult]) -> Vec<Value> {
    let (mut made, mut answers) = (Vec::new(), Vec::new());
    for call in calls {
        let id = call["taskReferenceName"].as_str().unwrap_or_default();
        let ran: Vec<&TaskResult> = tasks
            .iter()
            .filter(|t| split(&t.reference_task_name).1 == turn && is_task_terminal(&t.status))
            .collect();
        let exact: Vec<_> = ran
            .iter()
            .filter(|t| split(&t.reference_task_name).0 == id)
            .collect();
        let prefix = format!("{id}_");
        let ran = if exact.is_empty() {
            ran.iter()
                .filter(|t| t.reference_task_name.starts_with(&prefix))
                .collect()
        } else {
            exact
        };
        for task in ran {
            let mut unique = split(&task.reference_task_name).0.to_string();
            if task.retry_count > 0 {
                unique += &format!("_retry{}", task.retry_count);
            }
            made.push(json!({
                "taskReferenceName": unique, "name": call["name"], "type": call["type"],
                "inputParameters": call["inputParameters"],
            }));
            let mut asked = task.input_data.clone();
            if let Some(fields) = asked.as_object_mut() {
                fields.shift_remove("_agent_state");
                fields.shift_remove("method");
            }
            let (output, text) = if is_task_successful(&task.status) {
                let mut output = task.output_data.clone();
                if task.task_type == "SUB_WORKFLOW" {
                    if !output["result"].is_null() {
                        output = json!({ "result": output["result"] });
                    }
                    asked = asked["workflowInput"].take();
                }
                let text = match &output["result"] {
                    Value::Null => output.to_string(),
                    result => plain(result),
                };
                (output, text)
            } else {
                let reason = task
                    .reason_for_incompletion
                    .clone()
                    .filter(|r| !r.is_empty());
                let reason = reason
                    .unwrap_or_else(|| format!("Tool execution failed (status: {})", task.status));
                (json!({ "status": "FAILED", "error": reason }), reason)
            };
            let mut answer = message("tool", text);
            answer["toolCalls"] = json!([{
                "taskReferenceName": unique, "name": task.task_def_name, "type": task.task_type,
                "inputParameters": asked, "output": output,
            }]);
            answers.push(answer);
        }
    }
    if made.is_empty() {
        return vec![];
    }
    let mut turn =
        vec![json!({ "role": "tool_call", "message": null, "media": [], "toolCalls": made })];
    turn.append(&mut answers);
    turn
}

fn shorten_write_only(messages: &mut [Value]) {
    for message in messages.iter_mut().filter(|m| m["role"] == "tool") {
        let mut shorten = false;
        for call in message["toolCalls"].as_array_mut().into_iter().flatten() {
            let name = call["name"].as_str().unwrap_or_default();
            if WRITE_ONLY_TOOLS.iter().any(|tool| name.contains(tool)) {
                shorten = true;
                if call["output"].is_object() {
                    call["output"]["result"] = "[ok]".into();
                }
            }
        }
        if shorten {
            message["message"] = "[ok]".into();
        }
    }
}

fn context_window(model: &str) -> Option<usize> {
    CONTEXT_WINDOWS
        .iter()
        .find(|(prefix, _)| model.starts_with(prefix))
        .map(|(_, tokens)| *tokens)
}

/// Replace the older part of a conversation by a summary when the previous turn ran out
/// of tokens, or when the model could not read all of it.
fn condense(input: &mut Value, messages: &mut Vec<Value>, reference: &str, tasks: &[TaskResult]) {
    let name = split(reference).0;
    let ran_out = tasks
        .iter()
        .rfind(|t| {
            t.reference_task_name != reference
                && is_task_terminal(&t.status)
                && split(&t.reference_task_name).0 == name
        })
        .is_some_and(|t| {
            matches!(
                t.output_data["finishReason"].as_str(),
                Some("LENGTH" | "MAX_TOKENS")
            )
        });
    if !ran_out {
        let Some(window) = context_window(input["model"].as_str().unwrap_or_default()) else {
            return;
        };
        let characters: usize = messages
            .iter()
            .map(|m| said(m).len() + length(&m["toolCalls"]))
            .sum::<usize>()
            + length(&input["tools"])
            + input["instructions"].as_str().map_or(0, str::len);
        let reply = input["maxTokens"].as_u64().unwrap_or(0) as usize;
        if (characters as f64 / CHARS_PER_TOKEN) as usize <= window.saturating_sub(reply) {
            return;
        }
    }

    let opening = messages
        .iter()
        .take_while(|m| matches!(role(m), "system" | "user"))
        .count();
    let exchanges = exchanges(&messages[opening..]);
    if exchanges.is_empty() {
        return;
    }
    let before = messages.len();
    let condensed = exchanges.len().saturating_sub(RECENT_EXCHANGES);
    if condensed > 0 {
        let mut shorter = messages[..opening].to_vec();
        shorter.push(message("assistant", summary(&exchanges[..condensed])));
        shorter.extend(
            exchanges[condensed..]
                .iter()
                .flat_map(|e| e.iter().cloned()),
        );
        *messages = shorter;
    }
    input["_condensation"] = json!({
        "trigger": if ran_out { "token limit hit" } else { "proactive (exceeds context window)" },
        "messagesBefore": before, "messagesAfter": messages.len(), "exchangesCondensed": condensed,
    });
}

fn length(value: &Value) -> usize {
    if value.is_null() {
        0
    } else {
        value.to_string().len()
    }
}

/// Tool calls stay together with their results.
fn exchanges(messages: &[Value]) -> Vec<&[Value]> {
    let mut found = Vec::new();
    let mut start = 0;
    while start < messages.len() {
        let mut end = start + 1;
        if role(&messages[start]) == "tool_call" {
            while end < messages.len() && role(&messages[end]) == "tool" {
                end += 1;
            }
        }
        found.push(&messages[start..end]);
        start = end;
    }
    found
}

fn shortened(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.into(),
    }
}

fn summary(exchanges: &[&[Value]]) -> String {
    let mut text = String::from("[Earlier conversation condensed]\n\n");
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let result = |call: &Value| {
        format!(
            "{}: {}",
            plain(&call["name"]),
            shortened(&plain(&call["output"]), 150)
        )
    };
    for exchange in exchanges {
        let first = &exchange[0];
        let calls = list(first, "toolCalls");
        match role(first) {
            "tool_call" => {
                *counts.entry("tool").or_default() += 1;
                let names: Vec<String> = calls.iter().map(|c| plain(&c["name"])).collect();
                text += &format!("- Called tools: {}", names.join(", "));
                for call in exchange[1..]
                    .iter()
                    .filter_map(|m| list(m, "toolCalls").first())
                {
                    text += &format!("\n  {}", result(call));
                }
                text += "\n";
            }
            "tool" => {
                *counts.entry("tool").or_default() += 1;
                text += &format!("- Tool {}\n", calls.first().map(result).unwrap_or_default());
            }
            "assistant" => {
                *counts.entry("said").or_default() += 1;
                text += &format!("- Response: {}\n", shortened(said(first), 200));
            }
            "user" => text += &format!("- User: {}\n", shortened(said(first), 200)),
            _ => {}
        }
    }
    let count = |kind| counts.get(kind).copied().unwrap_or(0);
    text + &format!(
        "\n[End of condensed context — {} tool exchange(s), {} assistant response(s) condensed]",
        count("tool"),
        count("said")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(reference: &str, kind: &str, output: Value) -> TaskResult {
        serde_json::from_value(json!({
            "taskId": reference, "workflowInstanceId": "w", "taskType": kind, "taskDefName": "tool",
            "referenceTaskName": reference, "status": "COMPLETED", "inputData": { "path": "p", "method": "tool" },
            "outputData": output, "seq": 0,
        }))
        .unwrap()
    }

    fn asked(provider: &str) -> Value {
        json!({ "llmProvider": provider, "model": "gpt-4o", "messages": [{ "role": "user", "message": "hi" }] })
    }

    fn roles(input: &Value) -> Vec<&str> {
        list(input, "messages").iter().map(role).collect()
    }

    fn turns() -> Vec<TaskResult> {
        let call = json!({ "toolCalls": [{ "taskReferenceName": "c", "name": "tool", "inputParameters": {} }] });
        vec![
            task("llm__1", "LLM_CHAT_COMPLETE", call.clone()),
            task("c_0__1", "SIMPLE", json!({ "result": "first" })),
            task("llm__2", "LLM_CHAT_COMPLETE", call),
            task("c_0__2", "SIMPLE", json!({ "result": "second" })),
        ]
    }

    #[test]
    fn tool_results_stay_with_the_turn_that_asked_for_them() {
        let mut input = asked("openai");
        prepare(&mut input, "llm__3", &turns()).unwrap();
        assert_eq!(
            roles(&input),
            ["user", "tool_call", "tool", "tool_call", "tool"]
        );
        assert_eq!(input["messages"][2]["message"], "first");
        assert_eq!(
            input["messages"][4]["toolCalls"][0]["output"]["result"],
            "second"
        );
        assert_eq!(
            input["messages"][4]["toolCalls"][0]["inputParameters"],
            json!({ "path": "p" })
        );
    }

    #[test]
    fn anthropic_gets_no_turns_of_its_own() {
        let mut input = asked("anthropic");
        prepare(&mut input, "llm__3", &turns()).unwrap();
        assert_eq!(roles(&input), ["user"]);
    }

    #[test]
    fn older_exchanges_are_summarised_when_tokens_ran_out() {
        let mut tasks: Vec<TaskResult> = (1..9)
            .map(|n| {
                task(
                    &format!("llm__{n}"),
                    "LLM_CHAT_COMPLETE",
                    json!({ "result": format!("answer {n}") }),
                )
            })
            .collect();
        tasks[7].output_data["finishReason"] = "MAX_TOKENS".into();
        let mut input = asked("openai");
        prepare(&mut input, "llm__9", &tasks).unwrap();
        assert_eq!(input["_condensation"]["exchangesCondensed"], 3);
        assert_eq!(list(&input, "messages").len(), 7);
        assert!(said(&input["messages"][1]).contains("- Response: answer 3\n"));
        assert!(said(&input["messages"][6]).starts_with("You were saying:\n\nanswer 8"));
    }

    #[test]
    fn a_conversation_needs_something_from_the_user() {
        let mut input = json!({ "messages": [{ "role": "system", "message": "x" }, { "role": "user", "message": " " }] });
        assert_eq!(prepare(&mut input, "llm", &[]).unwrap_err(), NOTHING_TO_SAY);
    }

    #[test]
    fn variables_and_the_json_hint_are_added() {
        let mut input = json!({
            "messages": [{ "role": "user", "message": "hello ${name}" }], "promptVariables": { "name": "Ann" }, "jsonOutput": true
        });
        prepare(&mut input, "llm", &[]).unwrap();
        assert_eq!(input["messages"][0]["message"], "hello Ann");
        assert_eq!(roles(&input), ["user", "user"]);
    }
}
