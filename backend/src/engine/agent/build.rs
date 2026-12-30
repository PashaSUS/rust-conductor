//! Small helpers that write tasks of a workflow definition as JSON.

use serde_json::{Value, json};

use super::config::Object;
use crate::engine::EngineError;

pub(crate) type Tasks = Vec<Value>;
pub(crate) type Built<T> = Result<T, EngineError>;

pub(crate) const PROMPT: &str = "${workflow.input.prompt}";
pub(crate) const MEDIA: &str = "${workflow.input.media}";
pub(crate) const SESSION: &str = "${workflow.input.session_id}";
pub(crate) const CONVERSATION: &str = "${workflow.variables.conversation}";
pub(crate) const STATE: &str = "${workflow.variables._agent_state}";

pub(crate) fn invalid<T>(message: impl Into<String>) -> Built<T> {
    Err(EngineError::InvalidInput(message.into()))
}

pub(crate) fn at(path: impl std::fmt::Display) -> String {
    format!("${{{path}}}")
}

pub(crate) fn object(value: Value) -> Object {
    match value {
        Value::Object(map) => map,
        _ => Object::new(),
    }
}

pub(crate) fn task(kind: &str, reference: &str, inputs: Value) -> Value {
    json!({"type": kind, "taskReferenceName": reference, "inputParameters": inputs})
}

pub(crate) fn named(kind: &str, name: &str, reference: &str, inputs: Value) -> Value {
    json!({"name": name, "type": kind, "taskReferenceName": reference, "inputParameters": inputs})
}

pub(crate) fn worker(name: &str, reference: &str, inputs: Value) -> Value {
    named("SIMPLE", name, reference, inputs)
}

/// A script task. `inputs` are what the script reads besides its own text.
pub(crate) fn script(reference: &str, expression: impl Into<String>, inputs: Value) -> Value {
    let mut all = object(json!({"evaluatorType": "graaljs", "expression": expression.into()}));
    all.extend(object(inputs));
    task("INLINE", reference, Value::Object(all))
}

pub(crate) fn set(reference: &str, variables: Value) -> Value {
    task("SET_VARIABLE", reference, variables)
}

pub(crate) fn terminate(reference: &str, status: &str, reason: &str) -> Value {
    task(
        "TERMINATE",
        reference,
        json!({"terminationStatus": status, "terminationReason": reason}),
    )
}

pub(crate) fn cases<K: Into<String>>(entries: impl IntoIterator<Item = (K, Tasks)>) -> Value {
    Value::Object(
        entries
            .into_iter()
            .map(|(k, v)| (k.into(), Value::Array(v)))
            .collect(),
    )
}

/// A switch on a value.
pub(crate) fn switch(reference: &str, value: String, decision: Value, default: Tasks) -> Value {
    let mut switch = task("SWITCH", reference, json!({"switchCaseValue": value}));
    switch["evaluatorType"] = json!("value-param");
    switch["expression"] = json!("switchCaseValue");
    switch["decisionCases"] = decision;
    switch["defaultCase"] = json!(default);
    switch
}

/// A switch on a script.
pub(crate) fn script_switch(
    reference: &str,
    expression: &str,
    inputs: Value,
    decision: Value,
    default: Tasks,
) -> Value {
    let mut switch = task("SWITCH", reference, inputs);
    switch["evaluatorType"] = json!("graaljs");
    switch["expression"] = json!(expression);
    switch["decisionCases"] = decision;
    switch["defaultCase"] = json!(default);
    switch
}

pub(crate) fn repeat(reference: &str, condition: String, over: Tasks, inputs: Object) -> Value {
    let mut all = object(json!({reference: at(reference)}));
    all.extend(inputs);
    let mut repeat = task("DO_WHILE", reference, Value::Object(all));
    repeat["loopCondition"] = json!(condition);
    repeat["loopOver"] = json!(over);
    repeat
}

pub(crate) fn fork(reference: &str, branches: Vec<Tasks>) -> Value {
    json!({"type": "FORK_JOIN", "taskReferenceName": reference, "forkTasks": branches})
}

pub(crate) fn join(reference: &str, on: &[String]) -> Value {
    json!({"type": "JOIN", "taskReferenceName": reference, "joinOn": on})
}

pub(crate) fn message(role: &str, text: impl Into<String>) -> Value {
    json!({"role": role, "message": text.into()})
}

/// Starts the state shared by the tasks of an agent from what the caller passed.
pub(crate) fn resolve_context(reference: &str) -> Value {
    let inputs = json!({"ctx": "${workflow.input.context}"});
    script(reference, super::scripts::NULL_COALESCE, inputs)
}

pub(crate) fn merge_context(reference: &str, parent: &str, child: String) -> Value {
    script(
        reference,
        super::scripts::FLAT_MERGE_CONTEXT,
        json!({"parent": parent, "child": child}),
    )
}

/// `provider/model`, split.
pub(crate) fn parse_model(model: Option<&str>) -> Built<(String, String)> {
    let Some(model) = model.filter(|m| !m.trim().is_empty()) else {
        return invalid("Model string cannot be null or empty");
    };
    match model.split_once('/') {
        Some((provider, name)) if !provider.is_empty() && !name.is_empty() => {
            Ok((provider.into(), name.into()))
        }
        _ => invalid(format!(
            "Invalid model format: '{model}'. Expected 'provider/model'."
        )),
    }
}

/// A call of a language model. `inputs` come after the provider and the model.
pub(crate) fn llm(reference: &str, model: Option<&str>, inputs: Value) -> Built<Value> {
    let (provider, model) = parse_model(model)?;
    let mut all = object(json!({"llmProvider": provider, "model": model}));
    all.extend(object(inputs));
    Ok(named(
        "LLM_CHAT_COMPLETE",
        "LLM_CHAT_COMPLETE",
        reference,
        Value::Object(all),
    ))
}

pub(crate) fn sub_workflow(name: &str, reference: &str, definition: Value, inputs: Value) -> Value {
    let mut task = named("SUB_WORKFLOW", name, reference, inputs);
    task["subWorkflowParam"] = json!({"name": definition["name"], "version": definition["version"], "workflowDefinition": definition});
    task
}
