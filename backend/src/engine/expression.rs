//! Template expression resolution (`${...}` substitution), loop condition
//! evaluation, and composite condition tree evaluation.

use std::collections::HashMap;

use serde_json::Value;

use crate::models::WorkflowTask;
use crate::models::common::{CompareOp, ConditionNode};

// ── Template expression resolution ──────────────────────────────────────────

/// Recursively resolve `${...}` template expressions in a JSON value.
///
/// Supported expressions:
///   ${workflow.input.field.path}  — value from the workflow input
///   ${workflow.workflowId}        — the workflow's ID
///   ${refName.output.field.path}  — output of a completed task by reference name
pub(crate) fn resolve_value(
    val: &Value,
    workflow_input: &Value,
    task_outputs: &HashMap<String, Value>,
    workflow_id: &str,
) -> Value {
    substitute(val, &|expr| {
        resolve_expression(expr, workflow_input, task_outputs, workflow_id)
    })
}

#[cfg(test)]
pub(crate) fn resolve_string_value(
    s: &str,
    workflow_input: &Value,
    task_outputs: &HashMap<String, Value>,
    workflow_id: &str,
) -> Value {
    substitute_string(s, &|expr| {
        resolve_expression(expr, workflow_input, task_outputs, workflow_id)
    })
}

/// Evaluate a workflow definition's `outputParameters`. `context` maps
/// "workflow" and every task reference name to the fields expressions can read.
///
/// As in Conductor, an expression that matches nothing (such as a task in a
/// branch that did not run) becomes `null` (the text "null" inside a longer string).
pub(crate) fn resolve_output_parameters(
    output_parameters: &HashMap<String, Value>,
    context: &Value,
) -> Value {
    let resolve = |val: &Value| {
        substitute(val, &|expr| {
            let path: Vec<&str> = expr.trim().split('.').collect();
            let found = navigate_json(context, &path);
            if found.is_none() {
                tracing::warn!(expression = %expr, "Workflow output expression matched nothing, using null");
            }
            Some(found.unwrap_or(Value::Null))
        })
    };
    Value::Object(
        output_parameters
            .iter()
            .map(|(name, val)| (name.clone(), resolve(val)))
            .collect(),
    )
}

/// Replace every `${...}` in `val` with what `lookup` returns for it. An
/// expression for which it returns `None` is left as written.
fn substitute(val: &Value, lookup: &dyn Fn(&str) -> Option<Value>) -> Value {
    match val {
        Value::String(s) => substitute_string(s, lookup),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute(v, lookup)))
                .collect(),
        ),
        Value::Array(arr) => Value::Array(arr.iter().map(|v| substitute(v, lookup)).collect()),
        other => other.clone(),
    }
}

fn substitute_string(s: &str, lookup: &dyn Fn(&str) -> Option<Value>) -> Value {
    // If the entire string is a single ${...} expression, preserve the resolved type
    let trimmed = s.trim();
    if trimmed.starts_with("${") && trimmed.ends_with('}') {
        let inner = &trimmed[2..trimmed.len() - 1];
        if !inner.contains("${")
            && let Some(resolved) = lookup(inner)
        {
            return resolved;
        }
    }

    if !s.contains("${") {
        return Value::String(s.to_string());
    }

    // String interpolation for mixed content like "prefix-${workflow.input.id}-suffix"
    let mut result = String::new();
    let mut remaining = s;

    while let Some(start) = remaining.find("${") {
        result.push_str(&remaining[..start]);
        let after = &remaining[start + 2..];
        if let Some(end) = after.find('}') {
            let expr = &after[..end];
            match lookup(expr) {
                Some(Value::String(v)) => result.push_str(&v),
                Some(Value::Null) => result.push_str("null"),
                Some(v) => result.push_str(&v.to_string()),
                None => {
                    result.push_str("${");
                    result.push_str(expr);
                    result.push('}');
                }
            }
            remaining = &after[end + 1..];
        } else {
            result.push_str(&remaining[start..]);
            remaining = "";
        }
    }
    result.push_str(remaining);
    Value::String(result)
}

pub(crate) fn resolve_expression(
    expr: &str,
    workflow_input: &Value,
    task_outputs: &HashMap<String, Value>,
    _workflow_id: &str,
) -> Option<Value> {
    let parts: Vec<&str> = expr.split('.').collect();
    if parts.len() < 2 {
        return None;
    }

    if parts[0] == "workflow" {
        return match parts[1] {
            "workflowId" => Some(Value::String(_workflow_id.to_string())),
            "input" => {
                if parts.len() == 2 {
                    Some(workflow_input.clone())
                } else {
                    navigate_json(workflow_input, &parts[2..])
                }
            }
            _ => None,
        };
    }

    // Task reference: refName.output.field.path
    if parts[1] == "output"
        && let Some(output) = task_outputs.get(parts[0])
    {
        if parts.len() == 2 {
            return Some(output.clone());
        }
        return navigate_json(output, &parts[2..]);
    }

    None
}

pub(crate) fn navigate_json(val: &Value, path: &[&str]) -> Option<Value> {
    let mut current = val;
    for &segment in path {
        current = navigate_json_segment(current, segment)?;
    }
    Some(current.clone())
}

fn navigate_json_segment<'a>(val: &'a Value, segment: &str) -> Option<&'a Value> {
    match val {
        Value::Object(map) => map.get(segment),
        Value::Array(items) => segment.parse::<usize>().ok().and_then(|idx| items.get(idx)),
        _ => None,
    }
}

// ── DO_WHILE iterations ─────────────────────────────────────────────────────

/// The body of `loop_task` as it runs in one iteration. Every reference name in
/// it gets the suffix `__<iteration>`, as in Conductor.
pub(crate) fn loop_body(loop_task: &WorkflowTask, iteration: usize) -> Vec<WorkflowTask> {
    fn rename(tasks: &mut [WorkflowTask], suffix: &str) {
        for task in tasks {
            task.task_reference_name.push_str(suffix);
            task.join_on.iter_mut().for_each(|r| r.push_str(suffix));
            rename(&mut task.loop_over, suffix);
            rename(&mut task.default_case, suffix);
            task.fork_tasks
                .iter_mut()
                .chain(task.decision_cases.values_mut())
                .for_each(|branch| rename(branch, suffix));
        }
    }
    let mut body = loop_task.loop_over.clone();
    rename(&mut body, &format!("__{iteration}"));
    body
}

/// The iteration a DO_WHILE task is in, as recorded in its output.
pub(crate) fn loop_iteration(output: &Value) -> usize {
    output
        .get("iteration")
        .and_then(Value::as_u64)
        .map_or(1, |i| i.max(1) as usize)
}

/// `reference_name` as written in the definition's loop body, without the
/// suffix of the innermost loop, or `None` when it has none.
pub(crate) fn strip_iteration(reference_name: &str) -> Option<&str> {
    let (base, iteration) = reference_name.rsplit_once("__")?;
    (!base.is_empty() && !iteration.is_empty() && iteration.bytes().all(|b| b.is_ascii_digit()))
        .then_some(base)
}

/// Definitions refer to loop body tasks without a suffix, meaning the latest
/// iteration. Adds those names, unless a task already has the name itself.
pub(crate) fn add_loop_aliases(tasks: &mut serde_json::Map<String, Value>) {
    let iterations = |name: &str| -> Vec<u64> {
        let mut found = Vec::new();
        let mut rest = name;
        while let Some(base) = strip_iteration(rest) {
            found.push(rest[base.len() + 2..].parse().unwrap_or(u64::MAX));
            rest = base;
        }
        found.reverse();
        found
    };
    let mut latest: HashMap<String, (Vec<u64>, String)> = HashMap::new();
    for name in tasks.keys() {
        let order = iterations(name);
        let mut base = name.as_str();
        while let Some(shorter) = strip_iteration(base) {
            base = shorter;
            if tasks.contains_key(base) {
                continue;
            }
            let newest = latest
                .entry(base.to_string())
                .or_insert_with(|| (order.clone(), name.clone()));
            if order > newest.0 {
                *newest = (order.clone(), name.clone());
            }
        }
    }
    for (alias, (_, name)) in latest {
        let value = tasks[&name].clone();
        tasks.insert(alias, value);
    }
}

/// Whether a loop condition uses this engine's own short forms, which
/// [`evaluate_loop_condition`] handles: a literal, `iteration < N`, or a single
/// word meaning "the last task's `shouldContinue` or `result`". Anything else is
/// JavaScript.
pub(crate) fn is_simple_loop_condition(condition: &str) -> bool {
    let condition = condition.trim();
    let is_word = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    is_word(condition)
        || condition
            .strip_prefix("iteration")
            .map(str::trim)
            .and_then(|rest| rest.strip_prefix("<=").or_else(|| rest.strip_prefix('<')))
            .is_some_and(|n| n.trim().parse::<usize>().is_ok())
}

// ── Loop condition evaluation ───────────────────────────────────────────────

/// Evaluate a DO_WHILE loop condition. Supports:
///   - `"iteration < N"` — continue while iteration count is below N
///   - `"true"` / `"false"` — literal
///   - Otherwise: check if the last task output's `result` field is truthy
pub(crate) fn evaluate_loop_condition(
    condition: &str,
    last_output: &Value,
    iteration: usize,
) -> bool {
    let trimmed = condition.trim();

    if trimmed == "false" || trimmed.is_empty() {
        return false;
    }
    if trimmed == "true" {
        return true;
    }

    // Simple "iteration < N" pattern
    if let Some(rest) = trimmed.strip_prefix("iteration") {
        let rest = rest.trim();
        if let Some(n_str) = rest.strip_prefix('<')
            && let Ok(n) = n_str.trim().parse::<usize>()
        {
            return iteration < n;
        }
        if let Some(n_str) = rest.strip_prefix("<=")
            && let Ok(n) = n_str.trim().parse::<usize>()
        {
            return iteration <= n;
        }
    }

    // Check last task output for a truthy "result" field
    match last_output
        .get("shouldContinue")
        .or_else(|| last_output.get("result"))
    {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s != "false" && !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::Null) => false,
        _ => false,
    }
}

// ── Composite condition tree evaluation ─────────────────────────────────────

/// Recursively evaluate a `ConditionNode` tree against workflow/task input.
pub(crate) fn evaluate_condition_tree(node: &ConditionNode, input: &Value) -> bool {
    match node {
        ConditionNode::And(children) => children.iter().all(|c| evaluate_condition_tree(c, input)),
        ConditionNode::Or(children) => children.iter().any(|c| evaluate_condition_tree(c, input)),
        ConditionNode::Not(child) => !evaluate_condition_tree(child, input),
        ConditionNode::Compare { field, op, value } => {
            let actual = navigate_json_path(input, field);
            compare_values(&actual, op, value)
        }
    }
}

/// Navigate a dot-separated path in a JSON value.
fn navigate_json_path(val: &Value, path: &str) -> Value {
    let mut current = val;
    for segment in path.split('.') {
        match navigate_json_segment(current, segment) {
            Some(v) => current = v,
            None => return Value::Null,
        }
    }
    current.clone()
}

/// Compare an actual JSON value against an expected value using a `CompareOp`.
fn compare_values(actual: &Value, op: &CompareOp, expected: &Value) -> bool {
    match op {
        CompareOp::Eq => json_values_equal(actual, expected),
        CompareOp::Neq => !json_values_equal(actual, expected),
        CompareOp::Gt => json_numeric_cmp(actual, expected).is_some_and(|o| o.is_gt()),
        CompareOp::Gte => json_numeric_cmp(actual, expected).is_some_and(|o| o.is_ge()),
        CompareOp::Lt => json_numeric_cmp(actual, expected).is_some_and(|o| o.is_lt()),
        CompareOp::Lte => json_numeric_cmp(actual, expected).is_some_and(|o| o.is_le()),
        CompareOp::Contains => {
            let haystack = value_to_string(actual);
            let needle = value_to_string(expected);
            haystack.contains(&needle)
        }
        CompareOp::StartsWith => {
            let haystack = value_to_string(actual);
            let needle = value_to_string(expected);
            haystack.starts_with(&needle)
        }
        CompareOp::EndsWith => {
            let haystack = value_to_string(actual);
            let needle = value_to_string(expected);
            haystack.ends_with(&needle)
        }
    }
}

fn json_values_equal(a: &Value, b: &Value) -> bool {
    // Loose equality: compare as strings if types differ
    if std::mem::discriminant(a) == std::mem::discriminant(b) {
        a == b
    } else {
        value_to_string(a) == value_to_string(b)
    }
}

fn json_numeric_cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    let a_f = a
        .as_f64()
        .or_else(|| value_to_string(a).parse::<f64>().ok())?;
    let b_f = b
        .as_f64()
        .or_else(|| value_to_string(b).parse::<f64>().ok())?;
    a_f.partial_cmp(&b_f)
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
