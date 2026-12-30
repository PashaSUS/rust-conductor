//! Signals to the task a workflow is blocked on, and calls that wait for a
//! workflow to finish or block.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;
use super::is_task_terminal;
use super::rerun::has_ended;
use super::task_ops::parse_task_status;
use crate::models::*;

/// Longest a call may wait.
const MAX_WAIT: Duration = Duration::from_secs(120);
/// How deep to look into child workflows.
const MAX_DEPTH: usize = 20;

/// What a waiting call answers with.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReturnStrategy {
    /// The workflow that was called.
    #[default]
    TargetWorkflow,
    /// The workflow, possibly a child, that has the task everything waits for.
    BlockingWorkflow,
    /// The task everything waits for.
    BlockingTask,
    BlockingTaskInput,
}

/// The state of a workflow once a wait is over.
struct Waited {
    target: Workflow,
    blocked: Option<(Workflow, TaskResult)>,
    timed_out: bool,
}

/// Where to look for the blocked task next.
enum Step {
    Found(Box<TaskResult>),
    Children(Vec<String>),
}

/// A WAIT task blocks a workflow until it is signalled. Other tasks that are in
/// progress are up to workers or people.
fn look_into(workflow: &Workflow) -> Step {
    let open = || {
        workflow
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::InProgress)
    };
    match open().find(|t| t.task_type == "WAIT") {
        Some(task) => Step::Found(Box::new(task.clone())),
        None => Step::Children(
            open()
                .filter(|t| t.task_type == "SUB_WORKFLOW")
                .filter_map(|t| t.sub_workflow_id.clone())
                .collect(),
        ),
    }
}

impl WorkflowEngine {
    /// The WAIT task that `target` is blocked on, directly or in a child workflow.
    async fn blocked_task(
        &self,
        target: &Workflow,
    ) -> Result<Option<(Workflow, TaskResult)>, EngineError> {
        let mut open = vec![(target.clone(), 0)];
        while let Some((workflow, depth)) = open.pop() {
            match look_into(&workflow) {
                Step::Found(task) => return Ok(Some((workflow, *task))),
                Step::Children(ids) if depth < MAX_DEPTH => {
                    for id in ids.into_iter().rev() {
                        match self.get_workflow(&id).await {
                            Ok(child) => open.push((child, depth + 1)),
                            Err(EngineError::NotFound(_)) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
                Step::Children(_) => {}
            }
        }
        Ok(None)
    }

    /// Finish the blocked task of a workflow. `false` = there is none.
    pub async fn signal_workflow(
        &self,
        workflow_id: &str,
        status: &str,
        output: &Value,
    ) -> Result<bool, EngineError> {
        let status = parse_task_status(status)?;
        let target = self.get_workflow(workflow_id).await?;
        let Some((workflow, task)) = self.blocked_task(&target).await? else {
            return Ok(false);
        };
        self.update_task(&TaskUpdateRequest {
            task_id: task.task_id,
            workflow_instance_id: workflow.workflow_id,
            status,
            output_data: output.clone(),
            ..Default::default()
        })
        .await?;
        Ok(true)
    }

    /// Like [`Self::signal_workflow`], then wait until the workflow ends or
    /// blocks again.
    pub async fn signal_workflow_and_wait(
        &self,
        workflow_id: &str,
        status: &str,
        output: &Value,
        strategy: ReturnStrategy,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !self.signal_workflow(workflow_id, status, output).await? {
            return Err(EngineError::NotFound(format!(
                "Found no blocked task in workflow {workflow_id} to signal"
            )));
        }
        let waited = self.wait_for_workflow(workflow_id, None, timeout).await?;
        Ok(answer(waited, strategy, &Uuid::new_v4().to_string()))
    }

    /// Start a workflow and wait until it ends, blocks, or the task named by
    /// `until_task` is finished.
    pub async fn execute_workflow(
        &self,
        request: &StartWorkflowRequest,
        request_id: Option<String>,
        until_task: Option<&str>,
        strategy: ReturnStrategy,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        let id = self.start_workflow(request).await?;
        let waited = self.wait_for_workflow(&id, until_task, timeout).await?;
        let request_id = request_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        Ok(answer(waited, strategy, &request_id))
    }

    async fn wait_for_workflow(
        &self,
        workflow_id: &str,
        until_task: Option<&str>,
        timeout: Duration,
    ) -> Result<Waited, EngineError> {
        let deadline = Instant::now() + timeout.min(MAX_WAIT);
        let mut pause = Duration::from_millis(20);
        loop {
            let target = self.get_workflow(workflow_id).await?;
            let blocked = self.blocked_task(&target).await?;
            let reached = until_task.is_some_and(|name| {
                target
                    .tasks
                    .iter()
                    .any(|t| t.reference_task_name == name && is_task_terminal(&t.status))
            });
            let done = has_ended(&target.status) || blocked.is_some() || reached;
            let left = deadline.saturating_duration_since(Instant::now());
            if done || left.is_zero() {
                return Ok(Waited {
                    target,
                    blocked,
                    timed_out: !done,
                });
            }
            tokio::time::sleep(pause.min(left)).await;
            pause = (pause * 3 / 2).min(Duration::from_millis(200));
        }
    }
}

fn answer(waited: Waited, strategy: ReturnStrategy, request_id: &str) -> Value {
    let Waited {
        target,
        blocked,
        timed_out,
    } = waited;
    let mut body = json!({
        "responseType": strategy,
        "targetWorkflowId": target.workflow_id,
        "targetWorkflowStatus": target.status,
        "requestId": request_id,
        "signalTimeout": timed_out,
    });
    let details = match (strategy, blocked) {
        (ReturnStrategy::BlockingTask | ReturnStrategy::BlockingTaskInput, Some((wf, task))) => {
            json!({
                "workflowId": wf.workflow_id,
                "workflowType": wf.workflow_name,
                "correlationId": wf.correlation_id,
                "priority": wf.priority,
                "taskId": task.task_id,
                "taskType": task.task_type,
                "taskDefName": task.task_def_name,
                "referenceTaskName": task.reference_task_name,
                "retryCount": task.retry_count,
                "status": task.status,
                "input": task.input_data,
                "output": task.output_data,
                "createTime": task.scheduled_time,
                "updateTime": task.update_time,
            })
        }
        (ReturnStrategy::BlockingWorkflow, Some((wf, _))) => workflow_details(wf),
        // Nothing blocks the workflow, so there is only the workflow to show.
        _ => workflow_details(target),
    };
    if let (Value::Object(body), Value::Object(details)) = (&mut body, details) {
        body.extend(details.into_iter().filter(|(_, value)| !value.is_null()));
    }
    body
}

fn workflow_details(wf: Workflow) -> Value {
    json!({
        "workflowId": wf.workflow_id,
        "correlationId": wf.correlation_id,
        "priority": wf.priority,
        "status": wf.status,
        "input": wf.input,
        "output": wf.output,
        "variables": wf.variables,
        "tasks": wf.tasks,
        "createdBy": wf.created_by,
        "createTime": wf.create_time,
        "updateTime": wf.update_time,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflow(tasks: Value) -> Workflow {
        serde_json::from_value(json!({
            "workflowId": "wf", "workflowName": "n", "workflowVersion": 1, "status": "RUNNING",
            "startTime": 1, "updateTime": 1, "input": { "a": 1 }, "tasks": tasks,
        }))
        .unwrap()
    }

    fn task(id: &str, kind: &str, status: &str) -> Value {
        json!({
            "taskId": id, "workflowInstanceId": "wf", "taskType": kind, "referenceTaskName": id,
            "status": status, "inputData": { "p": id }, "subWorkflowId": format!("child-of-{id}"),
        })
    }

    #[test]
    fn only_an_open_wait_task_blocks() {
        let wf = workflow(json!([
            task("done", "WAIT", "COMPLETED"),
            task("person", "HUMAN", "IN_PROGRESS"),
            task("wait", "WAIT", "IN_PROGRESS"),
        ]));
        assert!(matches!(look_into(&wf), Step::Found(t) if t.task_id == "wait"));

        let wf = workflow(json!([
            task("person", "HUMAN", "IN_PROGRESS"),
            task("sub", "SUB_WORKFLOW", "IN_PROGRESS"),
            task("old", "SUB_WORKFLOW", "COMPLETED"),
        ]));
        assert!(matches!(look_into(&wf), Step::Children(ids) if ids == ["child-of-sub"]));
    }

    #[test]
    fn the_answer_follows_the_strategy() {
        let ask = |strategy, blocked: bool| {
            let target = workflow(json!([task("wait", "WAIT", "IN_PROGRESS")]));
            let task = target.tasks[0].clone();
            let waited = Waited {
                blocked: blocked.then(|| (target.clone(), task)),
                target,
                timed_out: false,
            };
            answer(waited, strategy, "r")
        };
        let task = ask(ReturnStrategy::BlockingTask, true);
        assert_eq!(task["responseType"], "BLOCKING_TASK");
        assert_eq!(task["input"], json!({ "p": "wait" }));
        assert_eq!(task["status"], "IN_PROGRESS");

        for (strategy, blocked) in [
            (ReturnStrategy::TargetWorkflow, true),
            (ReturnStrategy::BlockingTask, false),
        ] {
            let body = ask(strategy, blocked);
            assert_eq!(body["input"], json!({ "a": 1 }));
            assert_eq!(body["targetWorkflowStatus"], "RUNNING");
            assert_eq!(body["requestId"], "r");
        }
    }
}
