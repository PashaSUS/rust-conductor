//! Running a workflow definition with made-up task results. Nothing outside the
//! engine is called: tasks that would do that wait for a mock instead.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::expression::strip_iteration;
use super::rerun::has_ended;
use super::{TEST_DOMAIN, WorkflowEngine, error::EngineError};
use crate::models::*;

/// Longest a test may run.
const TIME_LIMIT: Duration = Duration::from_secs(30);
/// How deep child workflows can be tested.
const MAX_DEPTH: usize = 10;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowTestRequest {
    #[serde(flatten)]
    pub start: StartWorkflowRequest,
    /// Results by task reference name, one for each time the task runs.
    #[serde(default)]
    pub task_ref_to_mock_output: HashMap<String, VecDeque<TaskMock>>,
    /// Tests to run in place of SUB_WORKFLOW tasks, by reference name.
    #[serde(default)]
    pub sub_workflow_test_request: HashMap<String, WorkflowTestRequest>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskMock {
    #[serde(default = "completed")]
    status: TaskStatus,
    #[serde(default)]
    output: Value,
}

fn completed() -> TaskStatus {
    TaskStatus::Completed
}

/// Types that reach outside the engine, or wait for something outside it.
pub(crate) fn acts_outside(task_type: &str) -> bool {
    matches!(
        task_type,
        "HTTP" | "EVENT" | "SUB_WORKFLOW" | "START_WORKFLOW" | "WAIT" | "HUMAN" | "WAIT_FOR_SIGNAL"
    ) || (super::agent::task::is_agent_task(task_type) && task_type != "PLAN_AND_COMPILE")
}

/// Make the tasks that need a mock plain worker tasks.
fn stub(tasks: &mut [WorkflowTask], mocks: &HashMap<String, VecDeque<TaskMock>>) {
    for task in tasks {
        let computes = matches!(
            task.task_type.as_str(),
            "INLINE" | "LAMBDA" | "JSON_JQ_TRANSFORM"
        );
        if acts_outside(&task.task_type)
            || (computes && mocks.contains_key(&task.task_reference_name))
        {
            task.task_type = "SIMPLE".into();
        }
        stub(&mut task.loop_over, mocks);
        stub(&mut task.default_case, mocks);
        task.fork_tasks.iter_mut().for_each(|b| stub(b, mocks));
        task.decision_cases
            .values_mut()
            .for_each(|b| stub(b, mocks));
    }
}

/// The entry for a task. Tasks in a loop run as `<ref>__<iteration>`.
fn entry<'a, T>(map: &'a mut HashMap<String, T>, reference: &str) -> Option<&'a mut T> {
    let name = std::iter::successors(Some(reference), |name| strip_iteration(name))
        .find(|name| map.contains_key(*name))?;
    map.get_mut(name)
}

impl WorkflowEngine {
    /// Run the definition until it ends or no mock is left for its open tasks,
    /// and return the workflow. It is removed again afterwards.
    pub async fn test_workflow(
        &self,
        request: WorkflowTestRequest,
    ) -> Result<Workflow, EngineError> {
        // On its own task, so that a caller who leaves does not stop the removal.
        let engine = self.clone();
        tokio::spawn(async move {
            engine
                .run_test(request, Instant::now() + TIME_LIMIT, 0)
                .await
        })
        .await
        .map_err(|e| EngineError::Database(format!("The workflow test stopped: {e}")))?
    }

    async fn run_test(
        &self,
        mut request: WorkflowTestRequest,
        deadline: Instant,
        depth: usize,
    ) -> Result<Workflow, EngineError> {
        if depth > MAX_DEPTH {
            return Err(EngineError::InvalidInput(
                "Child workflow tests are nested too deeply".into(),
            ));
        }
        let original = match request.start.workflow_def.take() {
            Some(def) => def,
            None => {
                let wanted = (request.start.version > 0).then_some(request.start.version);
                self.get_workflow_def(&request.start.name, wanted).await?
            }
        };
        let mut def = self.resolve_inheritance(&original).await?;
        let types = def.tasks.clone();
        def.base_workflow = None;
        def.failure_workflow = None;
        def.on_complete_webhook = None;
        def.on_failure_webhook = None;
        def.saga_enabled = false;
        stub(&mut def.tasks, &request.task_ref_to_mock_output);
        request.start.workflow_def = Some(def);
        request.start.task_to_domain = HashMap::from([("*".into(), TEST_DOMAIN.into())]);

        let id = uuid::Uuid::new_v4().to_string();
        let result = self.drive_test(&id, &mut request, deadline, depth).await;
        if let Err(e) = self.delete_workflow(&id, false).await
            && !matches!(e, EngineError::NotFound(_))
        {
            tracing::error!(workflow_id = %id, error = %e, "Could not remove a tested workflow");
        }
        let mut workflow = result?;
        for task in &mut workflow.tasks {
            task.domain = None;
            if let Some(defined) = super::retry::find_task(&types, &task.reference_task_name)
                && acts_outside(&defined.task_type)
            {
                task.task_type = defined.task_type.clone();
            }
        }
        workflow.task_to_domain.clear();
        Ok(workflow)
    }

    async fn drive_test(
        &self,
        id: &str,
        request: &mut WorkflowTestRequest,
        deadline: Instant,
        depth: usize,
    ) -> Result<Workflow, EngineError> {
        self.start_workflow_with_id(&request.start, id.to_string())
            .await?;
        loop {
            let workflow = self.get_workflow(id).await?;
            if has_ended(&workflow.status) {
                return Ok(workflow);
            }
            let mut progressed = false;
            for task in &workflow.tasks {
                if task.status != TaskStatus::Scheduled {
                    continue;
                }
                let name = &task.reference_task_name;
                let mock = match entry(&mut request.task_ref_to_mock_output, name)
                    .and_then(VecDeque::pop_front)
                {
                    Some(mock) => mock,
                    None => match entry(&mut request.sub_workflow_test_request, name) {
                        Some(child) => {
                            let mut child = child.clone();
                            if child.start.input.is_null() {
                                child.start.input = task.input_data.clone();
                            }
                            let child = Box::pin(self.run_test(child, deadline, depth + 1)).await?;
                            let status = match child.status {
                                WorkflowStatus::Completed => TaskStatus::Completed,
                                WorkflowStatus::Running => continue,
                                _ => TaskStatus::Failed,
                            };
                            TaskMock {
                                status,
                                output: child.output,
                            }
                        }
                        None => continue,
                    },
                };
                self.update_task(&TaskUpdateRequest {
                    task_id: task.task_id.clone(),
                    workflow_instance_id: id.to_string(),
                    status: mock.status,
                    output_data: match mock.output {
                        Value::Null => Value::Object(Default::default()),
                        output => output,
                    },
                    ..Default::default()
                })
                .await?;
                progressed = true;
            }
            if !progressed || Instant::now() >= deadline {
                return self.get_workflow(id).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_are_read_like_conductors() {
        let request: WorkflowTestRequest = serde_json::from_value(json!({
            "name": "w", "version": 2, "input": { "a": 1 },
            "taskRefToMockOutput": { "t": [{ "status": "FAILED", "output": { "x": 1 } }, { "output": {} }] },
            "subWorkflowTestRequest": { "s": { "name": "child" } },
        }))
        .unwrap();
        assert_eq!(request.start.version, 2);
        let mocks = &request.task_ref_to_mock_output["t"];
        assert_eq!(mocks[0].status, TaskStatus::Failed);
        assert_eq!(mocks[1].status, TaskStatus::Completed);
        assert_eq!(request.sub_workflow_test_request["s"].start.name, "child");
    }

    #[test]
    fn nothing_in_a_test_reaches_outside() {
        let mut tasks: Vec<WorkflowTask> = serde_json::from_value(json!([
            { "name": "h", "taskReferenceName": "h", "type": "HTTP" },
            { "name": "i", "taskReferenceName": "i", "type": "INLINE" },
            { "name": "m", "taskReferenceName": "m", "type": "INLINE" },
            { "name": "l", "taskReferenceName": "l", "type": "DO_WHILE",
              "loopOver": [{ "name": "w", "taskReferenceName": "w", "type": "WAIT" }] },
            { "name": "s", "taskReferenceName": "s", "type": "SWITCH",
              "decisionCases": { "a": [{ "name": "e", "taskReferenceName": "e", "type": "EVENT" }] },
              "defaultCase": [{ "name": "c", "taskReferenceName": "c", "type": "SUB_WORKFLOW" }] },
            { "name": "f", "taskReferenceName": "f", "type": "FORK_JOIN",
              "forkTasks": [[{ "name": "p", "taskReferenceName": "p", "type": "HUMAN" }]] },
        ]))
        .unwrap();
        stub(
            &mut tasks,
            &HashMap::from([("m".to_string(), VecDeque::new())]),
        );
        assert_eq!(tasks[0].task_type, "SIMPLE");
        assert_eq!(tasks[1].task_type, "INLINE");
        assert_eq!(tasks[2].task_type, "SIMPLE");
        assert_eq!(tasks[3].loop_over[0].task_type, "SIMPLE");
        assert_eq!(tasks[4].decision_cases["a"][0].task_type, "SIMPLE");
        assert_eq!(tasks[4].default_case[0].task_type, "SIMPLE");
        assert_eq!(tasks[5].fork_tasks[0][0].task_type, "SIMPLE");
    }

    #[test]
    fn loop_iterations_share_their_mocks() {
        let mut mocks = HashMap::from([("t".to_string(), 1)]);
        assert!(entry(&mut mocks, "t__2").is_some());
        assert!(entry(&mut mocks, "t__2__1").is_some());
        assert!(entry(&mut mocks, "other").is_none());
    }
}
