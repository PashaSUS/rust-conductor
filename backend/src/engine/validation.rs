//! The checks Conductor makes on definitions and start requests, with its
//! messages. Features only this engine has are not held to them.

use std::collections::HashSet;

use serde::Serialize;
use serde_json::Value;

use super::error::EngineError;
use super::waits::wait_end;
use crate::models::*;

/// One entry of `validationErrors`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Violation {
    pub path: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_value: Option<String>,
}

type Violations = Vec<Violation>;

fn add(found: &mut Violations, path: &str, message: impl Into<String>) {
    found.push(Violation {
        path: path.into(),
        message: message.into(),
        invalid_value: None,
    });
}

fn add_value(
    found: &mut Violations,
    path: String,
    message: impl Into<String>,
    value: impl ToString,
) {
    found.push(Violation {
        path,
        message: message.into(),
        invalid_value: Some(value.to_string()),
    });
}

fn finish(found: Violations) -> Result<(), EngineError> {
    if found.is_empty() {
        Ok(())
    } else {
        Err(EngineError::Validation(found))
    }
}

/// `operation` is the name Conductor puts in the path, such as `registerWorkflowDef`.
pub fn check_workflow_def(def: &WorkflowDef, operation: &str) -> Result<(), EngineError> {
    finish(workflow_def(def, &format!("{operation}.arg0")))
}

pub fn check_workflow_defs(defs: &[WorkflowDef], operation: &str) -> Result<(), EngineError> {
    finish(
        defs.iter()
            .enumerate()
            .flat_map(|(i, def)| workflow_def(def, &format!("{operation}.arg0[{i}]")))
            .collect(),
    )
}

pub fn check_task_def(def: &TaskDef, operation: &str) -> Result<(), EngineError> {
    finish(task_def(def, &format!("{operation}.arg0")))
}

pub fn check_task_defs(defs: &[TaskDef], operation: &str) -> Result<(), EngineError> {
    finish(
        defs.iter()
            .enumerate()
            .flat_map(|(i, def)| task_def(def, &format!("{operation}.arg0[{i}]")))
            .collect(),
    )
}

pub fn check_start(request: &StartWorkflowRequest) -> Result<(), EngineError> {
    let mut found = Vec::new();
    if request.name.is_empty() {
        add(
            &mut found,
            "startWorkflow.arg0.name",
            "Workflow name cannot be null or empty",
        );
    }
    if let Some(def) = &request.workflow_def {
        found.extend(workflow_def(def, "startWorkflow.arg0.workflowDef"));
    }
    finish(found)
}

pub fn check_task_update(update: &TaskUpdateRequest) -> Result<(), EngineError> {
    let mut found = Vec::new();
    if update.task_id.is_empty() {
        add(
            &mut found,
            "updateTask.arg0.taskId",
            "Task ID cannot be null or empty",
        );
    }
    if update.workflow_instance_id.is_empty() {
        add(
            &mut found,
            "updateTask.arg0.workflowInstanceId",
            "Workflow Id cannot be null or empty",
        );
    }
    finish(found)
}

fn workflow_def(def: &WorkflowDef, path: &str) -> Violations {
    let mut found = Vec::new();
    if def.name.is_empty() {
        add_value(
            &mut found,
            format!("{path}.name"),
            "WorkflowDef name cannot be null or empty",
            "",
        );
    }
    if def.schema_version != 2 {
        add_value(
            &mut found,
            format!("{path}.schemaVersion"),
            "workflowDef schemaVersion: 2 is only supported",
            def.schema_version,
        );
    }
    // A definition that extends another one may add no tasks of its own.
    if def.tasks.is_empty() && def.base_workflow.is_none() {
        add(
            &mut found,
            &format!("{path}.tasks"),
            "WorkflowTask list cannot be empty",
        );
    }

    let mut every_task = Vec::new();
    list_tasks(&def.tasks, &format!("{path}.tasks"), &mut every_task);
    let mut references = HashSet::new();
    for (task, _) in &every_task {
        if !references.insert(task.task_reference_name.as_str()) {
            add(
                &mut found,
                path,
                format!(
                    "taskReferenceName: {} should be unique across tasks for a given workflowDefinition: {}",
                    task.task_reference_name, def.name
                ),
            );
        }
    }
    // The tasks a definition inherits are not known here.
    if def.base_workflow.is_none() {
        for (task, _) in &every_task {
            for (name, value) in &task.input_parameters {
                undefined_references(task, name, value, &references, path, &mut found);
            }
        }
    }
    for (task, task_path) in &every_task {
        workflow_task(task, task_path, &mut found);
    }
    found
}

/// Every task with its path. As in Conductor, the tasks of a loop count for
/// the names but are not checked further, so theirs is empty.
fn list_tasks<'a>(
    tasks: &'a [WorkflowTask],
    path: &str,
    all: &mut Vec<(&'a WorkflowTask, String)>,
) {
    for (i, task) in tasks.iter().enumerate() {
        let path = if path.is_empty() {
            String::new()
        } else {
            format!("{path}[{i}]")
        };
        let below = |suffix: String| {
            if path.is_empty() {
                path.clone()
            } else {
                format!("{path}{suffix}")
            }
        };
        all.push((task, path.clone()));
        for (case, branch) in &task.decision_cases {
            list_tasks(
                branch,
                &below(format!(".decisionCases[{case}].<map value>")),
                all,
            );
        }
        list_tasks(&task.default_case, &below(".defaultCase".into()), all);
        for (i, branch) in task.fork_tasks.iter().enumerate() {
            list_tasks(
                branch,
                &below(format!(".forkTasks[{i}].<list element>")),
                all,
            );
        }
        list_tasks(&task.loop_over, "", all);
    }
}

fn undefined_references(
    task: &WorkflowTask,
    name: &str,
    value: &Value,
    references: &HashSet<&str>,
    path: &str,
    found: &mut Violations,
) {
    match value {
        Value::String(text) => {
            for expression in text.split("${").skip(1) {
                let Some((expression, _)) = expression.split_once('}') else {
                    continue;
                };
                let Some((source, _)) = expression.trim().split_once('.') else {
                    continue;
                };
                let source = source.split('[').next().unwrap_or(source);
                if source != "workflow" && !references.contains(source) {
                    add(
                        found,
                        path,
                        format!(
                            "taskReferenceName: {source} for given task: {} input value: {name} of input parameter: {text} is not defined in workflow definition.",
                            task.name
                        ),
                    );
                }
            }
        }
        Value::Object(fields) => {
            for (name, value) in fields {
                undefined_references(task, name, value, references, path, found);
            }
        }
        Value::Array(items) => {
            for value in items {
                undefined_references(task, name, value, references, path, found);
            }
        }
        _ => {}
    }
}

fn workflow_task(task: &WorkflowTask, path: &str, found: &mut Violations) {
    if path.is_empty() {
        return;
    }
    if task.name.is_empty() {
        add(
            found,
            &format!("{path}.name"),
            "WorkflowTask name cannot be empty or null",
        );
    }
    if task.task_reference_name.is_empty() {
        add(
            found,
            &format!("{path}.taskReferenceName"),
            "WorkflowTask taskReferenceName name cannot be empty or null",
        );
    }

    let kind = task.task_type.as_str();
    let has_input = |name: &str| {
        task.input_parameters
            .get(name)
            .is_some_and(|value| !value.is_null())
    };
    let mut missing = |field: &str| {
        add(
            found,
            path,
            format!(
                "{field} field is required for taskType: {kind} taskName: {}",
                task.name
            ),
        );
    };
    match kind {
        "SUB_WORKFLOW" if task.sub_workflow_param.is_none() => missing("subWorkflowParam"),
        // The designer puts the sink of an event in its input.
        "EVENT" if task.sink.is_none() && !has_input("sink") => missing("sink"),
        "DYNAMIC" if task.dynamic_task_name_param.is_none() => missing("dynamicTaskNameParam"),
        "HTTP" if !has_input("http_request") && !has_input("uri") => {
            missing("inputParameters.http_request or inputParameters.uri");
        }
        "KAFKA_PUBLISH" if !has_input("kafka_request") => missing("inputParameters.kafka_request"),
        "JSON_JQ_TRANSFORM" if !has_input("queryExpression") => {
            missing("inputParameters.queryExpression");
        }
        "DO_WHILE" => {
            if task.loop_condition.is_none() {
                missing("loopCondition");
            }
            if task.loop_over.is_empty() {
                missing("loopOver");
            }
        }
        // This engine also takes the fields of a DECISION here.
        "SWITCH"
            if task.condition_tree.is_none()
                && task.case_value_param.is_none()
                && task.case_expression.is_none() =>
        {
            if task.evaluator_type.is_none() {
                missing("evaluatorType");
            } else if task.expression.is_none() {
                missing("expression");
            }
        }
        "DECISION"
            if task.condition_tree.is_none()
                && task.case_value_param.is_none()
                && task.case_expression.is_none() =>
        {
            missing("caseValueParam or caseExpression");
        }
        "FORK_JOIN_DYNAMIC" => {
            let (tasks, inputs) = (
                task.dynamic_fork_tasks_param.is_some(),
                task.dynamic_fork_tasks_input_param_name.is_some(),
            );
            if task.dynamic_fork_join_tasks_param.is_none() {
                if !tasks {
                    missing("dynamicForkTasksParam");
                }
                if !inputs {
                    missing("dynamicForkTasksInputParamName");
                }
            } else if tasks || inputs {
                add(
                    found,
                    path,
                    format!(
                        "dynamicForkJoinTasksParam or combination of dynamicForkTasksInputParamName and dynamicForkTasksParam cam be used for taskType: {kind} taskName: {}",
                        task.name
                    ),
                );
            }
        }
        _ => {}
    }

    match kind {
        "SWITCH" | "DECISION" if task.decision_cases.is_empty() => add(
            found,
            path,
            format!(
                "decisionCases should have atleast one task for taskType: {kind} taskName: {}",
                task.name
            ),
        ),
        "FORK_JOIN" if task.fork_tasks.is_empty() => add(
            found,
            path,
            format!(
                "forkTasks should have atleast one task for taskType: {kind} taskName: {}",
                task.name
            ),
        ),
        "TERMINATE" => {
            let status = task
                .input_parameters
                .get("terminationStatus")
                .and_then(Value::as_str);
            // This engine can also end a workflow as TERMINATED.
            if !matches!(status, Some("COMPLETED" | "FAILED" | "TERMINATED")) {
                add(
                    found,
                    path,
                    format!(
                        "terminate task must have an terminationStatus parameter and must be set to COMPLETED or FAILED, taskName: {}",
                        task.name
                    ),
                );
            }
        }
        "WAIT" => {
            let input: Value = task
                .input_parameters
                .iter()
                .filter(|(_, value)| !value.to_string().contains("${"))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<serde_json::Map<_, _>>()
                .into();
            if let Err(reason) = wait_end(&input, chrono::Utc::now()) {
                add(found, path, reason);
            }
        }
        _ => {}
    }
}

fn task_def(def: &TaskDef, path: &str) -> Violations {
    let mut found = Vec::new();
    if def.name.is_empty() {
        add_value(
            &mut found,
            format!("{path}.name"),
            "TaskDef name cannot be null or empty",
            "",
        );
    }
    if def.retry_count < 0 {
        add_value(
            &mut found,
            format!("{path}.retryCount"),
            format!("TaskDef retryCount: {} must be >= 0", def.retry_count),
            def.retry_count,
        );
    }
    if def.response_timeout_seconds < 1 {
        add_value(
            &mut found,
            format!("{path}.responseTimeoutSeconds"),
            format!(
                "TaskDef responseTimeoutSeconds: {} should be minimum 1 second",
                def.response_timeout_seconds
            ),
            def.response_timeout_seconds,
        );
    }
    if let Some(seconds) = def.poll_timeout_seconds.filter(|seconds| *seconds < 0) {
        add_value(
            &mut found,
            format!("{path}.pollTimeoutSeconds"),
            format!("TaskDef pollTimeoutSeconds: {seconds} must be >= 0"),
            seconds,
        );
    }
    if def.backoff_scale_factor < 1 {
        add_value(
            &mut found,
            format!("{path}.backoffScaleFactor"),
            format!(
                "TaskDef backoffScaleFactor: {} must be >= 1. Applicable for LINEAR_BACKOFF",
                def.backoff_scale_factor
            ),
            def.backoff_scale_factor,
        );
    }
    if def.timeout_seconds > 0 && def.response_timeout_seconds > def.timeout_seconds {
        add(
            &mut found,
            path,
            format!(
                "TaskDef: {} responseTimeoutSeconds: {} must be less than timeoutSeconds: {}",
                def.name, def.response_timeout_seconds, def.timeout_seconds
            ),
        );
    }
    if let Some(total) = def
        .total_timeout_seconds
        .filter(|total| *total > 0 && def.timeout_seconds > *total)
    {
        add(
            &mut found,
            path,
            format!(
                "TaskDef: {} timeoutSeconds: {} must be less than or equal to totalTimeoutSeconds: {total}",
                def.name, def.timeout_seconds
            ),
        );
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn messages(tasks: Value) -> Vec<(String, String)> {
        let def = serde_json::from_value(json!({ "name": "w", "tasks": tasks })).unwrap();
        workflow_def(&def, "d")
            .into_iter()
            .map(|v| (v.path, v.message))
            .collect()
    }

    #[test]
    fn valid_definitions_pass() {
        let tasks = json!([
            { "name": "a", "taskReferenceName": "a", "type": "SIMPLE" },
            { "name": "b", "taskReferenceName": "b", "type": "WAIT", "inputParameters": { "duration": "${workflow.input.d}" } },
            { "name": "c", "taskReferenceName": "c", "type": "DO_WHILE", "loopCondition": "false", "loopOver": [
                { "name": "d", "taskReferenceName": "d", "type": "SIMPLE", "inputParameters": { "x": ["${a.output.y}", "${CPEWF_TASK_ID}"] } }
            ] }
        ]);
        assert_eq!(messages(tasks), vec![]);
    }

    #[test]
    fn problems_carry_their_path() {
        let http = json!({ "name": "h", "taskReferenceName": "h", "type": "HTTP" });
        let missing = "inputParameters.http_request or inputParameters.uri field is required for taskType: HTTP taskName: h";
        assert_eq!(
            messages(
                json!([{ "name": "f", "taskReferenceName": "f", "type": "FORK_JOIN", "forkTasks": [[http]] }])
            ),
            vec![(
                "d.tasks[0].forkTasks[0].<list element>[0]".into(),
                missing.into()
            )]
        );
        assert_eq!(
            messages(json!([{ "name": "a", "taskReferenceName": "a", "inputParameters": { "p": { "q": "${zz.output.x}" } } }])),
            vec![("d".into(), "taskReferenceName: zz for given task: a input value: q of input parameter: ${zz.output.x} is not defined in workflow definition.".into())]
        );
        assert_eq!(
            messages(json!([])),
            vec![("d.tasks".into(), "WorkflowTask list cannot be empty".into())]
        );
    }

    #[test]
    fn a_wrong_wait_is_refused() {
        let wait = |input: Value| {
            messages(json!([{ "name": "w", "taskReferenceName": "w", "type": "WAIT", "inputParameters": input }])).len()
        };
        assert_eq!(wait(json!({ "duration": "abc" })), 1);
        assert_eq!(wait(json!({ "duration": "1s", "until": "2027-01-01" })), 1);
        assert_eq!(wait(json!({ "duration": "2 hours" })), 0);
    }
}
