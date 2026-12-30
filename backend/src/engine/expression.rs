//! Template expression resolution (`${...}` substitution), loop condition
//! evaluation, and composite condition tree evaluation.

use std::collections::HashMap;

use serde_json::Value;

use crate::models::WorkflowTask;
use crate::models::common::{CompareOp, ConditionNode};

// ── Template expression resolution ──────────────────────────────────────────

/// Replace every `${...}` in `template`. `context` maps "workflow" and every task
/// reference name to the fields expressions can read, such as
/// `${workflow.input.list[0]}`, `${workflow.variables.x}` or `${ref.output.y}`.
///
/// As in Conductor, an expression that matches nothing becomes `null` (the text
/// "null" inside a longer string). References to secrets stay as they are.
pub(crate) fn resolve(template: &Value, context: &Value) -> Value {
    substitute(template, &|expression| {
        let expression = expression.trim();
        // The task id is not known yet, and secrets are filled in at the last moment.
        if expression == "CPEWF_TASK_ID" || expression.starts_with("workflow.secrets.") {
            return None;
        }
        if let Some(name) = expression.strip_prefix("workflow.env.") {
            let value = super::env_store::get(super::env_store::ENV_PREFIX, name);
            return Some(value.map_or(Value::Null, Value::String));
        }
        Some(navigate_json(context, &path_of(expression)).unwrap_or(Value::Null))
    })
}

/// `ref.output.list[0].name` as steps. `[*]` stands for the whole list.
fn path_of(expression: &str) -> Vec<&str> {
    expression
        .split(['.', '[', ']'])
        .filter(|step| !step.is_empty() && *step != "*")
        .collect()
}

/// Which parts of the context the expressions in `template` read: tasks, and
/// workflow fields other than the input and id.
pub(crate) fn needed_context(template: &str) -> (bool, bool) {
    let (mut tasks, mut workflow) = (false, false);
    for expression in template.split("${").skip(1) {
        let expression = expression.split('}').next().unwrap_or("").trim();
        match path_of(expression).as_slice() {
            ["CPEWF_TASK_ID"] => {}
            ["workflow", "input" | "workflowId" | "env" | "secrets", ..] => {}
            ["workflow", ..] => workflow = true,
            _ => tasks = true,
        }
    }
    (tasks, workflow)
}

#[cfg(test)]
fn context(input: &Value, task_outputs: &HashMap<String, Value>, workflow_id: &str) -> Value {
    let mut context: serde_json::Map<String, Value> = task_outputs
        .iter()
        .map(|(name, output)| (name.clone(), serde_json::json!({ "output": output })))
        .collect();
    context.insert(
        "workflow".into(),
        serde_json::json!({ "input": input, "workflowId": workflow_id }),
    );
    Value::Object(context)
}

#[cfg(test)]
pub(crate) fn resolve_value(
    template: &Value,
    input: &Value,
    task_outputs: &HashMap<String, Value>,
    workflow_id: &str,
) -> Value {
    resolve(template, &context(input, task_outputs, workflow_id))
}

#[cfg(test)]
pub(crate) fn resolve_string_value(
    s: &str,
    input: &Value,
    task_outputs: &HashMap<String, Value>,
    workflow_id: &str,
) -> Value {
    resolve_value(&Value::String(s.into()), input, task_outputs, workflow_id)
}

#[cfg(test)]
pub(crate) fn resolve_expression(
    expression: &str,
    input: &Value,
    task_outputs: &HashMap<String, Value>,
    workflow_id: &str,
) -> Option<Value> {
    navigate_json(
        &context(input, task_outputs, workflow_id),
        &path_of(expression),
    )
}

/// Evaluate a workflow definition's `outputParameters`.
pub(crate) fn resolve_output_parameters(
    output_parameters: &HashMap<String, Value>,
    context: &Value,
) -> Value {
    Value::Object(
        output_parameters
            .iter()
            .map(|(name, val)| (name.clone(), resolve(val, context)))
            .collect(),
    )
}

/// Replace every `${...}` in `val` with what `lookup` returns for it. An
/// expression for which it returns `None` is left as written.
pub(crate) fn substitute(val: &Value, lookup: &dyn Fn(&str) -> Option<Value>) -> Value {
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
        // `$${x}` stands for the text `${x}`
        if remaining[..start].ends_with('$') {
            result.push('{');
            remaining = after;
            continue;
        }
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
