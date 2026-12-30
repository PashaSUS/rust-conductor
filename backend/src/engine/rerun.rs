//! Running a workflow that has ended again, under its own id: restart from the
//! first task, retry what failed, or rerun from a chosen task.
//!
//! When the workflow is the child of a SUB_WORKFLOW task, the workflows above it
//! are opened again as well, so that its result reaches them.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use uuid::Uuid;

use super::WorkflowEngine;
use super::advance::runtime_join_on_refs;
use super::advanced::collect_all_tasks;
use super::error::EngineError;
use super::expression::strip_iteration;
use super::retry::{find_task, is_queued_type};
use super::{is_task_failed, is_task_terminal};
use crate::models::*;

const ENDED: &str = "status IN ('COMPLETED', 'FAILED', 'TIMED_OUT', 'TERMINATED')";
/// A deadline counts from the moment the workflow runs again.
const NEW_DEADLINE: &str = "sla_deadline = NOW() + (sla_deadline - start_time)";

/// Tasks that only wait to be completed from outside.
fn is_waiting_type(task_type: &str) -> bool {
    matches!(task_type, "WAIT" | "WAIT_FOR_SIGNAL" | "HUMAN")
}

/// When a WAIT task that starts again ends by itself.
fn wait_end_of(task: &TaskResult, input: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    (task.task_type == "WAIT")
        .then(|| {
            super::waits::wait_end(input, chrono::Utc::now())
                .ok()
                .flatten()
        })
        .flatten()
}

/// What to do with the unfinished tasks of a workflow that is retried.
#[derive(Default, Debug, PartialEq)]
struct RetryPlan {
    /// Get a new attempt for the workers.
    queued: Vec<String>,
    /// Get a new attempt that waits.
    waiting: Vec<String>,
    /// Get a new attempt with a new child workflow.
    children: Vec<String>,
    /// Are created again by the next advance.
    evaluated: Vec<String>,
    /// JOIN and DO_WHILE tasks that go on where they stopped.
    reopened: Vec<String>,
}

impl RetryPlan {
    /// `keep` is a task the caller handles itself.
    fn new(tasks: &[TaskResult], keep: Option<&str>) -> Self {
        let mut plan = Self::default();
        // The last attempt of each task counts, and they are in order.
        let latest: HashMap<&str, &TaskResult> = tasks
            .iter()
            .map(|t| (t.reference_task_name.as_str(), t))
            .collect();
        for task in tasks {
            let last = latest[task.reference_task_name.as_str()].task_id == task.task_id;
            let unfinished = is_task_failed(&task.status) || task.status == TaskStatus::Canceled;
            if !last || !unfinished || task.retried || keep == Some(&task.task_id) {
                continue;
            }
            let list = match task.task_type.as_str() {
                "JOIN" | "DO_WHILE" => &mut plan.reopened,
                "SUB_WORKFLOW" if task.sub_workflow_id.is_some() => &mut plan.children,
                t if is_waiting_type(t) => &mut plan.waiting,
                t if is_queued_type(t) => &mut plan.queued,
                _ => &mut plan.evaluated,
            };
            list.push(task.task_id.clone());
        }
        plan
    }

    fn has_attempts(&self) -> bool {
        [&self.queued, &self.waiting, &self.children, &self.evaluated]
            .iter()
            .any(|list| !list.is_empty())
    }
}

/// Where a reference name sits in the definition: its name there, and the
/// iteration suffixes the loops around it added.
fn split_iterations<'a>(def: &WorkflowDef, reference_name: &'a str) -> Option<(&'a str, &'a str)> {
    let tasks = collect_all_tasks(&def.tasks);
    std::iter::successors(Some(reference_name), |name| strip_iteration(name))
        .find(|name| tasks.iter().any(|t| t.task_reference_name == **name))
        .map(|name| reference_name.split_at(name.len()))
}

/// The iteration of `loop_ref` that `task_ref` ran in, if it is part of that loop.
fn iteration_in_loop(def: &WorkflowDef, loop_ref: &str, task_ref: &str) -> Option<usize> {
    let (loop_name, loop_suffix) = split_iterations(def, loop_ref)?;
    let (task_name, task_suffix) = split_iterations(def, task_ref)?;
    let body = &find_task(&def.tasks, loop_name)?.loop_over;
    if !collect_all_tasks(body)
        .iter()
        .any(|t| t.task_reference_name == task_name)
    {
        return None;
    }
    task_suffix
        .strip_prefix(loop_suffix)?
        .strip_prefix("__")?
        .split("__")
        .next()?
        .parse()
        .ok()
}

fn describe(wf: &Workflow) -> String {
    format!(
        "{}.{}/{}.{}",
        wf.workflow_name, wf.workflow_version, wf.workflow_id, wf.status
    )
}

pub(crate) fn has_ended(status: &WorkflowStatus) -> bool {
    !matches!(status, WorkflowStatus::Running | WorkflowStatus::Paused)
}

fn db_err(e: sqlx::Error) -> EngineError {
    tracing::error!(error = %e, "DB error while running a workflow again");
    EngineError::Database(e.to_string())
}

fn just_changed(workflow_id: &str) -> EngineError {
    EngineError::InvalidState(format!(
        "Workflow {workflow_id} was changed by another request"
    ))
}

impl WorkflowEngine {
    /// Run the workflow again from its first task. It keeps its definition unless
    /// `use_latest_definitions` is set.
    pub async fn restart_workflow(
        &self,
        workflow_id: &str,
        use_latest_definitions: bool,
    ) -> Result<(), EngineError> {
        let mut wf = self.get_workflow_status(workflow_id, false).await?;
        if !has_ended(&wf.status) {
            return Err(EngineError::InvalidState(format!(
                "Workflow: {} is not in terminal state, unable to restart.",
                describe(&wf)
            )));
        }
        if use_latest_definitions {
            let latest = self.get_workflow_def(&wf.workflow_name, None).await?;
            wf.workflow_definition = Some(self.resolve_inheritance(&latest).await?);
        }
        if wf.status == WorkflowStatus::Completed
            && wf
                .workflow_definition
                .as_ref()
                .is_some_and(|d| !d.restartable)
        {
            return Err(EngineError::NotFound(format!(
                "Workflow: {} is non-restartable",
                describe(&wf)
            )));
        }
        self.start_over(&wf).await
    }

    /// Remove every task and start from the beginning with the definition, input
    /// and correlation id in `wf`.
    async fn start_over(&self, wf: &Workflow) -> Result<(), EngineError> {
        let workflow_id = &wf.workflow_id;
        let def = match &wf.workflow_definition {
            Some(def) => def.clone(),
            None => {
                self.get_workflow_def(&wf.workflow_name, Some(wf.workflow_version))
                    .await?
            }
        };
        let mut tx = self
            .shards
            .shard_for(workflow_id)
            .begin()
            .await
            .map_err(db_err)?;
        let claimed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow SET status = 'RUNNING', output = '{{}}', reason_for_incompletion = NULL, \
                 {NEW_DEADLINE}, start_time = NOW(), end_time = NULL, update_time = NOW(), last_retried_time = NULL, \
                 workflow_def = $2, workflow_version = $3, input = $4, correlation_id = $5 \
             WHERE workflow_id = $1 AND {ENDED}"
        )))
        .bind(workflow_id)
        .bind(serde_json::to_value(&def).ok())
        .bind(def.version)
        .bind(&wf.input)
        .bind(&wf.correlation_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if claimed.rows_affected() == 0 {
            return Err(just_changed(workflow_id));
        }
        sqlx::query(
            "WITH gone AS (DELETE FROM task WHERE workflow_instance_id = $1 RETURNING task_id) \
             DELETE FROM task_log WHERE task_id IN (SELECT task_id FROM gone)",
        )
        .bind(workflow_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        tracing::info!(workflow_id = %workflow_id, "Workflow started over");

        self.reopen_parent(workflow_id).await?;
        self.advance_workflow(workflow_id).await
    }

    /// Continue a workflow that did not complete with new attempts of the tasks
    /// that failed or were cancelled. With `resume_subworkflow_tasks`, a failed
    /// child workflow is retried itself instead of being replaced by a new one.
    pub async fn retry_workflow(
        &self,
        workflow_id: &str,
        resume_subworkflow_tasks: bool,
    ) -> Result<(), EngineError> {
        let wf = self.load_workflow(workflow_id).await?;
        if !has_ended(&wf.status) {
            return Err(EngineError::NotFound(format!(
                "Workflow is still running.  status={}",
                wf.status
            )));
        }
        if wf.tasks.is_empty() {
            return Err(EngineError::InvalidState(
                "Workflow has not started yet".into(),
            ));
        }
        if resume_subworkflow_tasks
            && let Some(child) = wf
                .tasks
                .iter()
                .rev()
                .filter(|t| is_task_failed(&t.status) && !t.retried)
                .find_map(|t| t.sub_workflow_id.as_deref())
            && self
                .get_workflow_status(child, false)
                .await
                .is_ok_and(|c| has_ended(&c.status) && c.status != WorkflowStatus::Completed)
        {
            // This reopens the workflows above it, up to this one and beyond.
            return Box::pin(self.retry_workflow(child, true)).await;
        }

        let plan = RetryPlan::new(&wf.tasks, None);
        let stopped_loop = plan.reopened.iter().any(|id| {
            wf.tasks
                .iter()
                .any(|t| t.task_id == *id && is_task_failed(&t.status))
        });
        if !plan.has_attempts() && !stopped_loop && wf.status != WorkflowStatus::TimedOut {
            return Err(EngineError::InvalidState(
                "There are no retryable tasks! Use restart if you want to attempt entire workflow execution again.".into(),
            ));
        }
        self.run_retry_plan(&wf, plan).await
    }

    async fn run_retry_plan(&self, wf: &Workflow, plan: RetryPlan) -> Result<(), EngineError> {
        let workflow_id = &wf.workflow_id;
        // Only the definition can bring these back.
        for task in wf
            .tasks
            .iter()
            .filter(|t| plan.evaluated.contains(&t.task_id))
        {
            let name = &task.reference_task_name;
            if !wf
                .workflow_definition
                .as_ref()
                .is_some_and(|d| find_task(&d.tasks, name).is_some())
            {
                return Err(EngineError::InvalidState(format!(
                    "Task {name} was created while the workflow ran and cannot be retried. Use restart instead."
                )));
            }
        }

        let db = self.shards.shard_for(workflow_id);
        let mut tx = db.begin().await.map_err(db_err)?;
        let claimed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow SET status = 'RUNNING', reason_for_incompletion = NULL, end_time = NULL, \
                 {NEW_DEADLINE}, update_time = NOW(), last_retried_time = NOW() \
             WHERE workflow_id = $1 AND {ENDED}"
        )))
        .bind(workflow_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if claimed.rows_affected() == 0 {
            return Err(just_changed(workflow_id));
        }

        let replaced = [
            &plan.queued[..],
            &plan.waiting,
            &plan.children,
            &plan.evaluated,
        ]
        .concat();
        sqlx::query("UPDATE task SET retried = TRUE WHERE task_id = ANY($1)")
            .bind(&replaced)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query(
            "UPDATE task SET status = 'IN_PROGRESS', reason_for_incompletion = NULL, end_time = NULL, update_time = NOW() \
             WHERE task_id = ANY($1)",
        )
        .bind(&plan.reopened)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut children = Vec::new();
        for task in wf
            .tasks
            .iter()
            .filter(|t| replaced.contains(&t.task_id) && !plan.evaluated.contains(&t.task_id))
        {
            let queued = plan.queued.contains(&task.task_id);
            let new_id = Uuid::new_v4().to_string();
            let end = wait_end_of(task, &task.input_data);
            sqlx::query(
                "INSERT INTO task (task_id, workflow_instance_id, task_type, task_def_name, reference_task_name, status, input_data, \
                     scheduled_time, start_time, update_time, seq, retry_count, parent_task_id, priority, env_vars, domain, \
                     retried_task_id, enqueue_at) \
                 SELECT $2, workflow_instance_id, task_type, task_def_name, reference_task_name, \
                     CASE WHEN $3 THEN 'SCHEDULED' ELSE 'IN_PROGRESS' END, input_data, \
                     NOW(), CASE WHEN $3 THEN NULL ELSE NOW() END, NOW(), seq, retry_count + 1, parent_task_id, priority, env_vars, domain, \
                     task_id, CASE WHEN $3 THEN NOW() ELSE $4 END \
                 FROM task WHERE task_id = $1",
            )
            .bind(&task.task_id)
            .bind(&new_id)
            .bind(queued)
            .bind(end)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            if let Some(child) = &task.sub_workflow_id {
                children.push((new_id, child.clone(), None));
            }
        }
        tx.commit().await.map_err(db_err)?;
        tracing::info!(workflow_id = %workflow_id, tasks = replaced.len(), "Workflow retried");

        self.reopen_parent(workflow_id).await?;
        self.start_replacements(workflow_id, children).await?;

        if !plan.evaluated.is_empty() {
            // The advance created these as if they were first attempts.
            sqlx::query(
                "UPDATE task n SET retry_count = o.retry_count + 1, retried_task_id = o.task_id FROM task o \
                 WHERE o.task_id = ANY($1) AND n.workflow_instance_id = o.workflow_instance_id \
                   AND n.reference_task_name = o.reference_task_name AND NOT n.retried AND n.retried_task_id IS NULL",
            )
            .bind(&plan.evaluated)
            .execute(db)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    /// Start new child workflows like the old ones, hand waiting tasks to the
    /// workers and look for the next step.
    /// `children`: the task, its old child, and an input that replaces the old one.
    async fn start_replacements(
        &self,
        workflow_id: &str,
        children: Vec<(String, String, Option<Value>)>,
    ) -> Result<(), EngineError> {
        for (task_id, old_child, input) in children {
            let started = async {
                let old = self.get_workflow_status(&old_child, false).await?;
                let req = StartWorkflowRequest {
                    name: old.workflow_name,
                    version: old.workflow_version,
                    // Reruns replace the task's input, which holds that of the child.
                    input: match input {
                        Some(mut input) => match input.get_mut("workflowInput") {
                            Some(child) => child.take(),
                            None => input,
                        },
                        None => old.input,
                    },
                    correlation_id: old.correlation_id,
                    priority: old.priority,
                    task_to_domain: old.task_to_domain,
                    workflow_def: old.workflow_definition,
                    ..Default::default()
                };
                self.start_child_workflow(workflow_id, &task_id, req).await
            }
            .await;
            if let Err(e) = started {
                self.fail_task(
                    workflow_id,
                    &task_id,
                    &format!("Could not start sub-workflow: {e}"),
                )
                .await?;
            }
        }
        // Not lost on an error: the dispatcher looks every second.
        if let Err(e) = self.dispatch_due_retries().await {
            tracing::warn!(workflow_id = %workflow_id, error = %e, "Could not queue tasks at once");
        }
        self.advance_workflow(workflow_id).await
    }

    /// Open the workflow above a child that runs again.
    async fn reopen_parent(&self, child_id: &str) -> Result<(), EngineError> {
        self.reopen_agent_stream(child_id).await;
        let child = self.get_workflow_status(child_id, false).await?;
        let (Some(parent_id), Some(task_id)) =
            (child.parent_workflow_id, child.parent_workflow_task_id)
        else {
            return Ok(());
        };
        let parent = match self.load_workflow(&parent_id).await {
            Err(EngineError::NotFound(_)) => return Ok(()),
            other => other?,
        };
        // The parent may have moved on to another child since.
        if !parent.tasks.iter().any(|t| {
            t.task_id == task_id && !t.retried && t.sub_workflow_id.as_deref() == Some(child_id)
        }) {
            return Ok(());
        }
        sqlx::query(
            "UPDATE task SET status = 'IN_PROGRESS', reason_for_incompletion = NULL, end_time = NULL, update_time = NOW(), \
                 output_data = $2 WHERE task_id = $1",
        )
        .bind(&task_id)
        .bind(serde_json::json!({ "subWorkflowId": child_id }))
        .execute(self.shards.shard_for(&parent_id))
        .await
        .map_err(db_err)?;
        if !has_ended(&parent.status) {
            return Ok(());
        }
        let plan = RetryPlan::new(&parent.tasks, Some(&task_id));
        Box::pin(self.run_retry_plan(&parent, plan)).await
    }

    /// Run a workflow again, from the start or from one of its tasks, optionally
    /// with new input. The task may also be inside a child workflow.
    pub async fn rerun_workflow(
        &self,
        workflow_id: &str,
        req: &RerunWorkflowRequest,
    ) -> Result<String, EngineError> {
        let mut wf = self.load_workflow(workflow_id).await?;
        if !has_ended(&wf.status) {
            return Err(EngineError::InvalidState(format!(
                "Workflow: {} is not in terminal state, unable to rerun.",
                describe(&wf)
            )));
        }
        let task_id = req.re_run_from_task_id.as_deref().unwrap_or("");
        let task = wf.tasks.iter().find(|t| t.task_id == task_id).cloned();
        if !task_id.is_empty() && task.is_none() {
            let Some(child) = self.find_child_with_task(&wf, task_id).await? else {
                return Err(EngineError::InvalidInput(format!(
                    "Task {task_id} not found"
                )));
            };
            let req = RerunWorkflowRequest {
                workflow_input: None,
                correlation_id: None,
                ..req.clone()
            };
            Box::pin(self.rerun_workflow(&child, &req)).await?;
            return Ok(wf.workflow_id);
        }

        if let Some(input) = &req.workflow_input {
            wf.input = serde_json::json!(input);
        }
        if req.correlation_id.is_some() {
            wf.correlation_id = req.correlation_id.clone();
        }
        match task {
            Some(task) => self.rerun_from(&wf, &task, req).await?,
            None => self.start_over(&wf).await?,
        }
        Ok(wf.workflow_id)
    }

    /// The child workflow, at any depth, that a task belongs to.
    async fn find_child_with_task(
        &self,
        wf: &Workflow,
        task_id: &str,
    ) -> Result<Option<String>, EngineError> {
        for child_id in wf.tasks.iter().filter_map(|t| t.sub_workflow_id.as_deref()) {
            let child = match self.load_workflow(child_id).await {
                Err(EngineError::NotFound(_)) => continue,
                other => other?,
            };
            if child.tasks.iter().any(|t| t.task_id == task_id) {
                return Ok(Some(child.workflow_id));
            }
            if let Some(found) = Box::pin(self.find_child_with_task(&child, task_id)).await? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    async fn rerun_from(
        &self,
        wf: &Workflow,
        task: &TaskResult,
        req: &RerunWorkflowRequest,
    ) -> Result<(), EngineError> {
        let workflow_id = &wf.workflow_id;
        let def = wf
            .workflow_definition
            .as_ref()
            .ok_or_else(|| EngineError::InvalidState("Workflow has no definition".into()))?;
        let plan = RerunPlan::new(def, &wf.tasks, task);
        let task_input = req
            .task_input
            .as_ref()
            .map_or_else(|| task.input_data.clone(), |i| serde_json::json!(i));

        let mut tx = self
            .shards
            .shard_for(workflow_id)
            .begin()
            .await
            .map_err(db_err)?;
        let claimed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow SET status = 'RUNNING', output = '{{}}', reason_for_incompletion = NULL, end_time = NULL, \
                 {NEW_DEADLINE}, update_time = NOW(), input = $2, correlation_id = $3 \
             WHERE workflow_id = $1 AND {ENDED}"
        )))
        .bind(workflow_id)
        .bind(&wf.input)
        .bind(&wf.correlation_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if claimed.rows_affected() == 0 {
            return Err(just_changed(workflow_id));
        }
        sqlx::query("DELETE FROM task WHERE task_id = ANY($1)")
            .bind(&plan.removed)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        for (id, output) in &plan.reopened {
            sqlx::query(
                "UPDATE task SET status = 'IN_PROGRESS', output_data = $2, reason_for_incompletion = NULL, \
                     end_time = NULL, update_time = NOW(), retried = FALSE WHERE task_id = $1",
            )
            .bind(id)
            .bind(output)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        let mut children = Vec::new();
        if plan.reset {
            let queued = is_queued_type(&task.task_type);
            sqlx::query(
                "UPDATE task SET status = CASE WHEN $3 THEN 'SCHEDULED' ELSE 'IN_PROGRESS' END, input_data = $2, output_data = '{}', \
                     scheduled_time = NOW(), start_time = CASE WHEN $3 THEN NULL ELSE NOW() END, end_time = NULL, update_time = NOW(), \
                     poll_count = 0, worker_id = NULL, callback_after_seconds = 0, reason_for_incompletion = NULL, \
                     sub_workflow_id = NULL, retried = FALSE, enqueue_at = CASE WHEN $3 THEN NOW() ELSE $4 END \
                 WHERE task_id = $1",
            )
            .bind(&task.task_id)
            .bind(&task_input)
            .bind(queued)
            .bind(wait_end_of(task, &task_input))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            if let Some(child) = &task.sub_workflow_id {
                let input = req.task_input.as_ref().map(|_| task_input.clone());
                children.push((task.task_id.clone(), child.clone(), input));
            }
        }
        tx.commit().await.map_err(db_err)?;
        tracing::info!(workflow_id = %workflow_id, task_ref = %task.reference_task_name, "Workflow rerun from a task");

        self.reopen_parent(workflow_id).await?;
        self.start_replacements(workflow_id, children).await
    }

    /// Cancel what is still open in a workflow that ended, child workflows included.
    pub(crate) async fn cancel_open_tasks(
        &self,
        workflow_id: &str,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        let canceled: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "UPDATE task SET status = 'CANCELED', end_time = NOW(), update_time = NOW() \
             WHERE workflow_instance_id = $1 AND status IN ('SCHEDULED', 'IN_PROGRESS') RETURNING task_id, task_type, sub_workflow_id",
        )
        .bind(workflow_id)
        .fetch_all(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_err)?;
        let reason = format!(
            "Parent workflow has been terminated with reason: {}",
            reason.unwrap_or("none")
        );
        let remote = canceled
            .iter()
            .filter(|(_, task_type, child)| task_type == "AGENT" && child.is_none());
        self.cancel_remote_agents(workflow_id, remote.map(|(id, ..)| id.clone()).collect());
        for child in canceled.into_iter().filter_map(|(.., child)| child) {
            if let Err(e) = Box::pin(self.terminate_workflow(&child, Some(&reason))).await {
                tracing::warn!(workflow_id = %workflow_id, child_id = %child, error = %e, "Could not terminate a child workflow");
            }
        }
        Ok(())
    }
}

/// What a rerun from `target` does with the other tasks.
#[derive(Debug, PartialEq)]
struct RerunPlan {
    removed: Vec<String>,
    /// Loops and joins that wait for the target again, with their output.
    reopened: Vec<(String, Value)>,
    /// The target keeps its row. Otherwise the next advance creates it again.
    reset: bool,
}

impl RerunPlan {
    fn new(def: &WorkflowDef, tasks: &[TaskResult], target: &TaskResult) -> Self {
        let target_ref = &target.reference_task_name;
        let task_type = target.task_type.as_str();
        let reset = is_queued_type(task_type)
            || is_waiting_type(task_type)
            || (task_type == "SUB_WORKFLOW" && target.sub_workflow_id.is_some());

        // The branches of a dynamic fork are not in the definition, so the others
        // must stay, together with the JOIN that knows about them.
        let mut kept: HashSet<&str> = HashSet::new();
        let mut reopened = Vec::new();
        let branches: Vec<(&TaskResult, Vec<String>)> = tasks
            .iter()
            .filter(|t| t.task_type == "JOIN")
            .filter_map(|t| Some((t, runtime_join_on_refs(&t.input_data)?)))
            .collect();
        for (join, refs) in &branches {
            if refs.contains(target_ref) || join.task_id == target.task_id {
                kept.insert(&join.task_id);
                kept.extend(
                    tasks
                        .iter()
                        .filter(|t| refs.contains(&t.reference_task_name))
                        .map(|t| t.task_id.as_str()),
                );
                reopened.push((join.task_id.clone(), serde_json::json!({})));
            }
        }
        for task in tasks
            .iter()
            .filter(|t| t.task_type == "DO_WHILE" && t.task_id != target.task_id)
        {
            let Some(iteration) = iteration_in_loop(def, &task.reference_task_name, target_ref)
            else {
                continue;
            };
            kept.insert(&task.task_id);
            if is_task_terminal(&task.status) {
                let mut output = task.output_data.as_object().cloned().unwrap_or_default();
                output.retain(|key, _| key.parse::<usize>().map_or(true, |n| n < iteration));
                output.insert("iteration".into(), iteration.into());
                reopened.push((task.task_id.clone(), Value::Object(output)));
            }
        }

        let removed = tasks
            .iter()
            .filter(|t| {
                let later_attempt =
                    t.reference_task_name == *target_ref && t.retry_count > target.retry_count;
                let is_target = t.task_id == target.task_id;
                later_attempt
                    || (is_target && !reset && !kept.contains(t.task_id.as_str()))
                    || (t.seq > target.seq && !is_target && !kept.contains(t.task_id.as_str()))
            })
            .map(|t| t.task_id.clone())
            .collect();
        Self {
            removed,
            reopened,
            reset,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task(name: &str, kind: &str, status: &str, seq: i32) -> TaskResult {
        serde_json::from_value(json!({
            "taskId": format!("{name}#{seq}"), "workflowInstanceId": "w", "taskType": kind,
            "referenceTaskName": name, "status": status, "seq": seq,
            "inputData": {}, "outputData": {},
        }))
        .unwrap()
    }

    fn def(tasks: Value) -> WorkflowDef {
        serde_json::from_value(json!({ "name": "w", "tasks": tasks })).unwrap()
    }

    fn simple(name: &str) -> Value {
        json!({ "name": name, "taskReferenceName": name })
    }

    #[test]
    fn a_retry_covers_the_last_attempt_of_what_did_not_finish() {
        let mut first = task("b", "SIMPLE", "FAILED", 1);
        first.retried = true;
        let mut second = task("b", "SIMPLE", "FAILED", 2);
        second.retry_count = 1;
        let mut child = task("s", "SUB_WORKFLOW", "FAILED", 5);
        child.sub_workflow_id = Some("c".into());
        let tasks = [
            task("a", "SIMPLE", "COMPLETED", 0),
            first,
            second,
            task("w", "WAIT", "CANCELED", 3),
            task("i", "INLINE", "FAILED", 4),
            child,
            task("j", "JOIN", "CANCELED", 1000),
        ];
        let plan = RetryPlan::new(&tasks, None);
        assert_eq!(plan.queued, ["b#2"]);
        assert_eq!(plan.waiting, ["w#3"]);
        assert_eq!(plan.evaluated, ["i#4"]);
        assert_eq!(plan.children, ["s#5"]);
        assert_eq!(plan.reopened, ["j#1000"]);
        assert!(RetryPlan::new(&tasks, Some("s#5")).children.is_empty());
    }

    #[test]
    fn a_completed_workflow_has_nothing_to_retry() {
        let tasks = [task("a", "SIMPLE", "COMPLETED", 0)];
        assert_eq!(RetryPlan::new(&tasks, None), RetryPlan::default());
    }

    #[test]
    fn a_rerun_removes_what_came_after() {
        let def = def(json!([simple("a"), simple("b"), simple("c")]));
        let tasks = [
            task("a", "SIMPLE", "COMPLETED", 0),
            task("b", "SIMPLE", "COMPLETED", 1),
            task("c", "SIMPLE", "COMPLETED", 2),
        ];
        let plan = RerunPlan::new(&def, &tasks, &tasks[1]);
        assert_eq!((plan.removed, plan.reset), (vec!["c#2".to_string()], true));
    }

    #[test]
    fn a_rerun_of_a_system_task_creates_it_again() {
        let def = def(json!([simple("i"), simple("b")]));
        let tasks = [
            task("i", "INLINE", "COMPLETED", 0),
            task("b", "SIMPLE", "COMPLETED", 1),
        ];
        let plan = RerunPlan::new(&def, &tasks, &tasks[0]);
        assert_eq!(plan.removed, ["i#0", "b#1"]);
        assert!(!plan.reset);
    }

    #[test]
    fn a_rerun_inside_a_loop_goes_back_to_that_iteration() {
        let def = def(json!([
            { "name": "l", "taskReferenceName": "l", "type": "DO_WHILE", "loopOver": [
                { "name": "m", "taskReferenceName": "m", "type": "DO_WHILE", "loopOver": [simple("x")] }
            ] },
        ]));
        assert_eq!(iteration_in_loop(&def, "l", "x__2__3"), Some(2));
        assert_eq!(iteration_in_loop(&def, "m__2", "x__2__3"), Some(3));
        assert_eq!(iteration_in_loop(&def, "m__1", "x__2__3"), None);
        assert_eq!(iteration_in_loop(&def, "m__2", "l"), None);

        let mut outer = task("l", "DO_WHILE", "COMPLETED", 0);
        outer.output_data = json!({ "1": {}, "2": {}, "3": {}, "iteration": 3 });
        let tasks = [
            outer,
            task("m__2", "DO_WHILE", "COMPLETED", 4),
            task("x__2__1", "SIMPLE", "COMPLETED", 5),
            task("m__3", "DO_WHILE", "COMPLETED", 6),
        ];
        let plan = RerunPlan::new(&def, &tasks, &tasks[2]);
        assert_eq!(plan.removed, ["m__3#6"]);
        assert_eq!(
            plan.reopened,
            [
                ("l#0".to_string(), json!({ "1": {}, "iteration": 2 })),
                ("m__2#4".to_string(), json!({ "iteration": 1 })),
            ]
        );
    }

    #[test]
    fn a_rerun_keeps_the_other_branches_of_a_dynamic_fork() {
        let def = def(json!([simple("f"), simple("after")]));
        let mut join = task("j", "JOIN", "COMPLETED", 1000);
        join.input_data = json!({ "joinOn": ["p", "q"] });
        let tasks = [
            task("p", "SIMPLE", "COMPLETED", 1),
            task("q", "SIMPLE", "COMPLETED", 2),
            join,
            task("after", "SIMPLE", "COMPLETED", 1001),
        ];
        let plan = RerunPlan::new(&def, &tasks, &tasks[0]);
        assert_eq!(plan.removed, ["after#1001"]);
        assert_eq!(plan.reopened, [("j#1000".to_string(), json!({}))]);
    }
}
