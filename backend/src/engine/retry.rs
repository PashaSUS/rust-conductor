//! Automatic task retries driven by the task definition's `retryCount`,
//! `retryLogic`, `retryDelaySeconds`, `backoffScaleFactor`, `retryOnErrors` and
//! `timeoutPolicy`.
//!
//! The failed attempt keeps its row and is marked `retried`. The next attempt is
//! a new SCHEDULED row for the same reference name with `retry_count + 1`. Its
//! `enqueue_at` holds the time the delay ends; no worker can poll it before
//! [`WorkflowEngine::dispatch_due_retries`] clears that column and queues it.

use serde_json::Value;
use uuid::Uuid;

use super::WorkflowEngine;
use super::advanced::collect_all_tasks;
use super::agent::task;
use super::error::EngineError;
use super::expression::strip_iteration;
use super::rows::TaskRow;
use crate::models::*;

const DISPATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const DISPATCH_BATCH: i64 = 100;

#[derive(sqlx::FromRow)]
struct DueRetry {
    task_id: String,
    workflow_instance_id: String,
    task_type: String,
    task_def_name: String,
    reference_task_name: String,
    domain: Option<String>,
    input_data: Value,
}

impl WorkflowEngine {
    /// Schedule the next attempt of a FAILED or TIMED_OUT task.
    ///
    /// Returns `false` when no retry is left or allowed, so the caller must
    /// handle the failure. Returns `true` when the failure needs no handling: a
    /// new attempt was scheduled, one already exists, or the workflow has ended.
    /// Safe to call repeatedly and concurrently for the same task.
    pub(crate) async fn retry_failed_task(
        &self,
        workflow_id: &str,
        task_id: &str,
    ) -> Result<bool, EngineError> {
        let db = self.shards.shard_for(workflow_id);
        let db_err = |e: sqlx::Error| {
            tracing::error!(workflow_id = %workflow_id, task_id = %task_id, error = %e, "DB error while retrying task");
            EngineError::Database(e.to_string())
        };

        let row = sqlx::query_as::<_, TaskRow>("SELECT * FROM task WHERE task_id = $1")
            .bind(task_id)
            .fetch_optional(db)
            .await
            .map_err(db_err)?;
        let Some(task) = row.map(TaskResult::from) else {
            return Ok(false);
        };
        if task.retried {
            return Ok(true);
        }
        if !matches!(task.status, TaskStatus::Failed | TaskStatus::TimedOut)
            || !is_queued_type(&task.task_type)
        {
            return Ok(false);
        }

        let task_def = match self.get_task_def(&task.task_def_name).await {
            Ok(def) => def,
            Err(EngineError::NotFound(_)) => match task::default_task_def(&task.task_type) {
                Some(def) => def,
                None => return Ok(false),
            },
            Err(e) => return Err(e),
        };
        let count_override = self
            .defined_task(workflow_id, &task.reference_task_name)
            .await?
            .and_then(|t| t.retry_count);

        let Some(delay) = retry_delay_seconds(
            &task_def,
            count_override,
            &task.status,
            task.reason_for_incompletion.as_deref(),
            task.retry_count,
        ) else {
            return Ok(false);
        };

        let mut tx = db.begin().await.map_err(db_err)?;
        // The lock makes a concurrent terminate either see the new attempt and
        // cancel it, or be seen here.
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM workflow WHERE workflow_id = $1 FOR SHARE")
                .bind(workflow_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        if !matches!(status.as_deref(), Some("RUNNING" | "PAUSED")) {
            return Ok(true);
        }
        let claimed = sqlx::query(
            "UPDATE task SET retried = TRUE WHERE task_id = $1 AND NOT retried AND status IN ('FAILED', 'TIMED_OUT')",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if claimed.rows_affected() == 0 {
            return Ok(true);
        }
        // Same `seq` as the failed attempt, so "last task" ordering is unaffected;
        // readers break the tie on `retry_count`.
        let new_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO task (task_id, workflow_instance_id, task_type, task_def_name, reference_task_name, status, input_data, \
                 scheduled_time, update_time, seq, retry_count, callback_after_seconds, parent_task_id, priority, env_vars, domain, \
                 retried_task_id, enqueue_at) \
             SELECT $2, workflow_instance_id, task_type, task_def_name, reference_task_name, 'SCHEDULED', input_data, \
                 NOW() + INTERVAL '1 second' * $3, NOW(), seq, retry_count + 1, $3, parent_task_id, priority, env_vars, domain, \
                 task_id, NOW() + INTERVAL '1 second' * $3 \
             FROM task WHERE task_id = $1 \
             ON CONFLICT DO NOTHING",
        )
        .bind(task_id)
        .bind(&new_id)
        .bind(delay)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;

        tracing::warn!(
            workflow_id = %workflow_id,
            task_ref = %task.reference_task_name,
            failed_task_id = %task_id,
            task_id = %new_id,
            retry_count = task.retry_count + 1,
            delay_secs = delay,
            reason = ?task.reason_for_incompletion,
            "Task failed, retry scheduled"
        );
        Ok(true)
    }

    /// Mark an `optional` task that failed for good as COMPLETED_WITH_ERRORS, so
    /// that the workflow, joins and loops continue past it. Returns `false` when
    /// the task is not optional. Call only after [`Self::retry_failed_task`]
    /// found no retry left.
    pub(crate) async fn settle_optional_failure(
        &self,
        workflow_id: &str,
        task_id: &str,
    ) -> Result<bool, EngineError> {
        let db = self.shards.shard_for(workflow_id);
        let db_err = |e: sqlx::Error| {
            tracing::error!(workflow_id = %workflow_id, task_id = %task_id, error = %e, "DB error while settling optional task");
            EngineError::Database(e.to_string())
        };
        let reference_name: Option<String> =
            sqlx::query_scalar("SELECT reference_task_name FROM task WHERE task_id = $1")
                .bind(task_id)
                .fetch_optional(db)
                .await
                .map_err(db_err)?;
        let Some(reference_name) = reference_name else {
            return Ok(false);
        };
        if !self
            .defined_task(workflow_id, &reference_name)
            .await?
            .is_some_and(|t| t.optional)
        {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE task SET status = 'COMPLETED_WITH_ERRORS', update_time = NOW() \
             WHERE task_id = $1 AND NOT retried AND status IN ('FAILED', 'FAILED_WITH_TERMINAL_ERROR', 'TIMED_OUT', 'CANCELED')",
        )
        .bind(task_id)
        .execute(db)
        .await
        .map_err(db_err)?;
        tracing::warn!(workflow_id = %workflow_id, task_ref = %reference_name, "Optional task failed, continuing the workflow");
        Ok(true)
    }

    /// React to a task that was just reported as failed: retry it, continue past
    /// it when it is optional, or fail the workflow.
    pub(crate) async fn handle_task_failure(
        &self,
        workflow_id: &str,
        task_id: &str,
        status: &TaskStatus,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        if self.retry_failed_task(workflow_id, task_id).await? {
            return Ok(());
        }
        if self.settle_optional_failure(workflow_id, task_id).await? {
            return self.advance_workflow(workflow_id).await;
        }
        let workflow_status = match status {
            TaskStatus::TimedOut => "TIMED_OUT",
            TaskStatus::Canceled => "TERMINATED",
            _ => "FAILED",
        };
        let reason = super::advance::task_failure(task_id, workflow_status, reason);
        self.fail_workflow(workflow_id, Some(&reason), workflow_status)
            .await
    }

    /// The task as written in the definition this workflow runs, or as a dynamic
    /// fork was given it. `None` for other tasks created at runtime.
    pub(crate) async fn defined_task(
        &self,
        workflow_id: &str,
        reference_name: &str,
    ) -> Result<Option<WorkflowTask>, EngineError> {
        let def: Option<Value> =
            sqlx::query_scalar("SELECT workflow_def FROM workflow WHERE workflow_id = $1")
                .bind(workflow_id)
                .fetch_optional(self.shards.shard_for(workflow_id))
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?
                .flatten();
        let defined = def
            .and_then(|def| serde_json::from_value::<WorkflowDef>(def).ok())
            .and_then(|def| find_task(&def.tasks, reference_name).cloned());
        if defined.is_some() {
            return Ok(defined);
        }
        let forked: Vec<Value> = sqlx::query_scalar(
            "SELECT input_data->'forkedTaskDefs' FROM task \
             WHERE workflow_instance_id = $1 AND task_type = 'FORK' AND input_data ? 'forkedTaskDefs' \
             ORDER BY seq DESC",
        )
        .bind(workflow_id)
        .fetch_all(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;
        Ok(forked
            .into_iter()
            .filter_map(|tasks| serde_json::from_value::<Vec<WorkflowTask>>(tasks).ok())
            .find_map(|tasks| find_task(&tasks, reference_name).cloned()))
    }

    /// Retry a task the sweeper timed out, or let the workflow act on the failure.
    pub(crate) async fn retry_or_advance(
        &self,
        workflow_id: &str,
        task_id: &str,
    ) -> Result<(), EngineError> {
        if self.retry_failed_task(workflow_id, task_id).await? {
            return Ok(());
        }
        self.advance_workflow(workflow_id).await
    }

    /// Queue retries whose delay has ended. Retries of a paused workflow wait
    /// for it to resume. Replicas can run this at the same time.
    pub(crate) async fn dispatch_due_retries(&self) -> Result<(), EngineError> {
        for shard in self.shards.all_shards() {
            loop {
                let due = sqlx::query_as::<_, DueRetry>(concat!(
                    "WITH due AS MATERIALIZED ( \
                         SELECT t.task_id FROM task t \
                         JOIN workflow w ON w.workflow_id = t.workflow_instance_id \
                         WHERE t.enqueue_at <= NOW() AND t.status = 'SCHEDULED' AND w.status = 'RUNNING' \
                         ORDER BY t.enqueue_at LIMIT $1 \
                         FOR UPDATE OF t SKIP LOCKED \
                     ) \
                     UPDATE task SET enqueue_at = NULL, scheduled_time = NOW(), update_time = NOW(), \
                         status = CASE WHEN task_type = 'HTTP' OR task_type IN ",
                    task::agent_task_types!(),
                    " THEN 'IN_PROGRESS' ELSE 'SCHEDULED' END, \
                         start_time = CASE WHEN task_type = 'HTTP' OR task_type IN ",
                    task::agent_task_types!(),
                    " THEN NOW() END \
                     FROM due WHERE task.task_id = due.task_id \
                     RETURNING task.task_id, workflow_instance_id, task_type, task_def_name, reference_task_name, domain, input_data",
                ))
                .bind(DISPATCH_BATCH)
                .fetch_all(shard)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;

                let last_batch = (due.len() as i64) < DISPATCH_BATCH;
                for retry in due {
                    if retry.task_type == "HTTP" {
                        let engine = self.clone();
                        tokio::spawn(async move { engine.run_http_retry(retry).await });
                    } else if task::is_agent_task(&retry.task_type) {
                        self.resume_agent_run(task::Run {
                            workflow_id: retry.workflow_instance_id,
                            task_id: retry.task_id,
                            task_type: retry.task_type,
                            reference: retry.reference_task_name,
                            input: retry.input_data,
                            output: Value::Object(Default::default()),
                            metadata: Value::Null,
                        });
                    } else if let Err(e) = self.enqueue_retry(&retry).await {
                        // Not lost: the sweeper re-queues SCHEDULED tasks after 30s.
                        tracing::error!(task_id = %retry.task_id, error = %e, "Failed to queue task retry");
                    }
                }
                if last_batch {
                    break;
                }
            }
            self.end_due_waits(shard).await?;
            self.look_at_waiting_agents(shard).await?;
        }
        Ok(())
    }

    /// Complete the WAIT tasks whose time has come. Those of a paused workflow
    /// wait for it to resume.
    async fn end_due_waits(
        &self,
        shard: &crate::store::postgres::DbPool,
    ) -> Result<(), EngineError> {
        let ended: Vec<String> = sqlx::query_scalar(
            "UPDATE task SET status = 'COMPLETED', enqueue_at = NULL, end_time = NOW(), update_time = NOW() \
             FROM workflow w \
             WHERE enqueue_at <= NOW() AND task.status = 'IN_PROGRESS' AND task_type = 'WAIT' \
               AND w.workflow_id = workflow_instance_id AND w.status = 'RUNNING' \
             RETURNING workflow_instance_id",
        )
        .fetch_all(shard)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;
        for workflow_id in ended {
            // Not lost: the sweeper advances workflows without open tasks.
            if let Err(e) = self.advance_workflow(&workflow_id).await {
                tracing::error!(workflow_id = %workflow_id, error = %e, "Could not advance a workflow after WAIT");
            }
        }
        Ok(())
    }

    async fn enqueue_retry(&self, retry: &DueRetry) -> Result<(), EngineError> {
        self.set_task_routing(&retry.task_id, &retry.workflow_instance_id)
            .await?;
        let queue = super::queue_name_for(&retry.task_def_name, retry.domain.as_deref());
        self.enqueue_task(&queue, &retry.task_id)
            .await
            .map_err(EngineError::Redis)
    }

    async fn run_http_retry(&self, retry: DueRetry) {
        let (workflow_id, task_id) = (&retry.workflow_instance_id, &retry.task_id);
        let result = async {
            self.execute_http_task(workflow_id, task_id, &retry.input_data)
                .await?;
            self.retry_or_advance(workflow_id, task_id).await
        }
        .await;
        if let Err(e) = result {
            tracing::error!(workflow_id = %workflow_id, task_id = %task_id, error = %e, "HTTP task retry failed to run");
        }
    }

    /// Background loop that queues retries when their delay ends.
    pub fn start_retry_dispatcher(engine: std::sync::Arc<Self>) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(DISPATCH_INTERVAL).await;
                if let Err(e) = engine.dispatch_due_retries().await {
                    tracing::error!(error = %e, "Task retry dispatch failed");
                }
            }
        });
    }
}

/// Worker and HTTP tasks. The engine's own control-flow tasks are not retried.
pub(crate) fn is_queued_type(task_type: &str) -> bool {
    !matches!(
        task_type,
        "FORK"
            | "FORK_JOIN"
            | "JOIN"
            | "DECISION"
            | "SWITCH"
            | "SUB_WORKFLOW"
            | "DO_WHILE"
            | "TERMINATE"
            | "SET_VARIABLE"
            | "WAIT"
            | "HUMAN"
            | "NOOP"
            | "START_WORKFLOW"
            | "JSON_JQ_TRANSFORM"
            | "LAMBDA"
            | "INLINE"
            | "EVENT"
            | "MAP"
            | "WAIT_FOR_SIGNAL"
            | "DYNAMIC"
            | "DYNAMIC_FORK_JOIN"
            | "FORK_JOIN_DYNAMIC"
    )
}

/// Find a task by reference name anywhere in a workflow definition. DO_WHILE
/// body tasks run as `<ref>__<iteration>`.
pub(crate) fn find_task<'a>(
    tasks: &'a [WorkflowTask],
    reference_name: &str,
) -> Option<&'a WorkflowTask> {
    let all = collect_all_tasks(tasks);
    let find = |name: &str| all.iter().copied().find(|t| t.task_reference_name == name);
    // One suffix for each loop around the task
    std::iter::successors(Some(reference_name), |name| strip_iteration(name)).find_map(find)
}

/// Seconds to wait before the next attempt, or `None` when the task must not be
/// retried. `retries_done` is the retry count of the attempt that failed.
fn retry_delay_seconds(
    def: &TaskDef,
    count_override: Option<i32>,
    status: &TaskStatus,
    reason: Option<&str>,
    retries_done: i32,
) -> Option<i64> {
    if retries_done >= count_override.unwrap_or(def.retry_count) {
        return None;
    }
    match status {
        TaskStatus::Failed => {
            let reason = reason.unwrap_or("");
            if !def.retry_on_errors.is_empty()
                && !def.retry_on_errors.iter().any(|p| reason.contains(p))
            {
                return None;
            }
        }
        TaskStatus::TimedOut => {
            if matches!(def.timeout_policy, TaskTimeoutPolicy::TimeOutWf) {
                return None;
            }
        }
        _ => return None,
    }

    let base = i64::from(def.retry_delay_seconds.max(0));
    let delay = match def.retry_logic {
        RetryLogic::Fixed => base,
        RetryLogic::LinearBackoff => base
            .saturating_mul(i64::from(def.backoff_scale_factor.max(1)))
            .saturating_mul(i64::from(retries_done) + 1),
        RetryLogic::ExponentialBackoff => base.saturating_mul(1_i64 << retries_done.clamp(0, 31)),
    };
    Some(delay.min(i64::from(i32::MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def(fields: Value) -> TaskDef {
        let mut def = json!({ "name": "t" });
        def.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(def).unwrap()
    }

    fn failed(def: &TaskDef, retries_done: i32) -> Option<i64> {
        retry_delay_seconds(def, None, &TaskStatus::Failed, Some("boom"), retries_done)
    }

    #[test]
    fn retries_until_the_count_runs_out() {
        let d = def(json!({ "retryCount": 2, "retryDelaySeconds": 5 }));
        assert_eq!(failed(&d, 0), Some(5));
        assert_eq!(failed(&d, 1), Some(5));
        assert_eq!(failed(&d, 2), None);
        assert_eq!(failed(&def(json!({ "retryCount": 0 })), 0), None);
    }

    #[test]
    fn a_missing_retry_count_means_three_retries_a_minute_apart() {
        let d = def(json!({}));
        assert_eq!(failed(&d, 2), Some(60));
        assert_eq!(failed(&d, 3), None);
    }

    #[test]
    fn backoff_grows_with_each_retry() {
        let linear = def(
            json!({ "retryCount": 9, "retryDelaySeconds": 10, "retryLogic": "LINEAR_BACKOFF", "backoffScaleFactor": 2 }),
        );
        let exponential = def(
            json!({ "retryCount": 9, "retryDelaySeconds": 10, "retryLogic": "EXPONENTIAL_BACKOFF" }),
        );
        let delays = |d: &TaskDef| (0..4).map(|n| failed(d, n).unwrap()).collect::<Vec<_>>();
        assert_eq!(delays(&linear), [20, 40, 60, 80]);
        assert_eq!(delays(&exponential), [10, 20, 40, 80]);
    }

    #[test]
    fn huge_backoff_is_capped() {
        let d = def(
            json!({ "retryCount": 1000, "retryDelaySeconds": i32::MAX, "retryLogic": "EXPONENTIAL_BACKOFF" }),
        );
        assert_eq!(failed(&d, 999), Some(i64::from(i32::MAX)));
    }

    #[test]
    fn terminal_errors_are_not_retried() {
        let d = def(json!({ "retryCount": 5 }));
        for status in [
            TaskStatus::FailedWithTerminalError,
            TaskStatus::Canceled,
            TaskStatus::Completed,
        ] {
            assert_eq!(retry_delay_seconds(&d, None, &status, None, 0), None);
        }
    }

    #[test]
    fn timeouts_follow_the_timeout_policy() {
        let timed_out = |policy: &str| {
            let d = def(json!({ "retryDelaySeconds": 1, "timeoutPolicy": policy }));
            retry_delay_seconds(&d, None, &TaskStatus::TimedOut, None, 0)
        };
        assert_eq!(timed_out("RETRY"), Some(1));
        assert_eq!(timed_out("ALERT_ONLY"), Some(1));
        assert_eq!(timed_out("TIME_OUT_WF"), None);
    }

    #[test]
    fn retry_on_errors_filters_failures_but_not_timeouts() {
        let d = def(json!({ "retryDelaySeconds": 1, "retryOnErrors": ["timeout", "503"] }));
        let run = |status, reason| retry_delay_seconds(&d, None, &status, reason, 0);
        assert_eq!(run(TaskStatus::Failed, Some("got 503")), Some(1));
        assert_eq!(run(TaskStatus::Failed, Some("bad input")), None);
        assert_eq!(run(TaskStatus::Failed, None), None);
        assert_eq!(run(TaskStatus::TimedOut, None), Some(1));
    }

    #[test]
    fn workflow_task_overrides_the_task_definition() {
        let d = def(json!({ "retryCount": 3, "retryDelaySeconds": 1 }));
        let run = |over, done| retry_delay_seconds(&d, over, &TaskStatus::Failed, None, done);
        assert_eq!(run(Some(0), 0), None);
        assert_eq!(run(Some(5), 4), Some(1));
        assert_eq!(run(None, 4), None);
    }

    #[test]
    fn tasks_are_found_in_nested_definitions() {
        let tasks: Vec<WorkflowTask> = serde_json::from_value(json!([
            { "name": "a", "taskReferenceName": "a" },
            { "name": "f", "taskReferenceName": "f", "type": "FORK_JOIN", "forkTasks": [[
                { "name": "b", "taskReferenceName": "b", "retryCount": 7 }
            ]] },
            { "name": "l", "taskReferenceName": "l", "type": "DO_WHILE", "loopOver": [
                { "name": "c", "taskReferenceName": "c__x", "retryCount": 1 }
            ] }
        ]))
        .unwrap();
        let count = |name: &str| find_task(&tasks, name).map(|t| t.retry_count);
        assert_eq!(count("a"), Some(None));
        assert_eq!(count("b"), Some(Some(7)));
        assert_eq!(count("c__x__2"), Some(Some(1)));
        assert_eq!(count("c__x__2__11"), Some(Some(1)));
        assert_eq!(count("b__other"), None);
        assert_eq!(count("missing"), None);
    }

    #[test]
    fn only_worker_and_http_tasks_are_retried() {
        assert!(is_queued_type("SIMPLE"));
        assert!(is_queued_type("HTTP"));
        assert!(is_queued_type("custom_type"));
        assert!(!is_queued_type("SUB_WORKFLOW"));
        assert!(!is_queued_type("WAIT"));
    }
}
