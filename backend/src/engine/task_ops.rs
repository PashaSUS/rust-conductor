use std::collections::HashMap;

use chrono::Utc;
use futures::StreamExt;
use futures::future::join_all;
use serde_json::Value;

use super::WorkflowEngine;
use super::error::EngineError;
use super::rows::{TaskLogRow, TaskRow};
use crate::models::*;

pub(crate) fn parse_task_status(status: &str) -> Result<TaskStatus, EngineError> {
    serde_json::from_value(Value::String(status.to_string()))
        .map_err(|_| EngineError::InvalidInput(format!("Invalid task status: {status}")))
}

impl WorkflowEngine {
    pub async fn get_task(&self, task_id: &str) -> Result<TaskResult, EngineError> {
        if let Some((_wf_id, db)) = self.resolve_task_shard(task_id).await?
            && let Some(r) = sqlx::query_as::<_, TaskRow>("SELECT * FROM task WHERE task_id = $1")
                .bind(task_id)
                .fetch_optional(db)
                .await
                .map_err(|e| {
                    tracing::error!(task_id = %task_id, error = %e, "DB error fetching task");
                    EngineError::Database(e.to_string())
                })?
        {
            return Ok(r.into());
        }
        tracing::error!(task_id = %task_id, "Task not found on any shard");
        Err(EngineError::NotFound(format!(
            "Task not found for taskId: {task_id}"
        )))
    }

    pub async fn poll_task(
        &self,
        task_type: &str,
        worker_id: Option<&str>,
        domain: Option<&str>,
    ) -> Result<Option<PollTask>, EngineError> {
        crate::metrics::record_task_poll(task_type);
        let queue_name = super::queue_name_for(task_type, domain);
        let task_id = match self.queue.dequeue(&queue_name).await {
            Some(id) => id,
            None => return Ok(None),
        };

        // Resolve shard via routing hash (O(1) Redis lookup, no fan-out)
        let result = async {
            if let Some((wf_id, db)) = self.resolve_task_shard(&task_id).await?
                && let Some(r) = sqlx::query_as::<_, TaskRow>("SELECT * FROM task WHERE task_id = $1")
                    .bind(&task_id)
                    .fetch_optional(db)
                    .await
                    .map_err(|e| {
                        tracing::error!(task_id = %task_id, error = %e, "DB error fetching task during poll");
                        EngineError::Database(e.to_string())
                    })?
                {
                    let db = self.shards.shard_for(&wf_id);
                    let now = Utc::now();
                    let updated = sqlx::query(
                        "UPDATE task SET status = 'IN_PROGRESS', start_time = $2, update_time = $2, poll_count = poll_count + 1, worker_id = $3 WHERE task_id = $1 AND status = 'SCHEDULED'",
                    )
                    .bind(&task_id)
                    .bind(now)
                    .bind(worker_id)
                    .execute(db)
                    .await
                    .map_err(|e| {
                        tracing::error!(task_id = %task_id, workflow_id = %wf_id, error = %e, "DB error transitioning polled task to IN_PROGRESS");
                        EngineError::Database(e.to_string())
                    })?;

                    // Another worker already claimed this task (race/duplicate queue entry).
                    // Return nothing — do NOT re-enqueue; the task is already dispatched.
                    if updated.rows_affected() == 0 {
                        tracing::warn!(
                            task_id = %task_id,
                            current_status = %r.status,
                            "Polled task is no longer SCHEDULED (already claimed or terminated); discarding stale queue message"
                        );
                        return Ok(None);
                    }

                    let (env_vars, runtime_metadata) = super::rows::split_env(r.env_vars);
                    return Ok(Some(PollTask {
                        task_id: r.task_id,
                        workflow_instance_id: r.workflow_instance_id,
                        task_type: super::rows::visible_type(r.task_type, &r.task_def_name),
                        task_def_name: r.task_def_name,
                        reference_task_name: r.reference_task_name,
                        status: TaskStatus::InProgress,
                        input_data: super::env_store::with_secrets(r.input_data),
                        scheduled_time: Some(r.scheduled_time.timestamp_millis()),
                        start_time: Some(now.timestamp_millis()),
                        callback_after_seconds: r.callback_after_seconds,
                        poll_count: r.poll_count + 1,
                        retry_count: r.retry_count,
                        priority: r.priority,
                        worker_id: worker_id.map(str::to_string),
                        env_vars,
                        runtime_metadata,
                        output_data: r.output_data,
                    }));
                }
            Ok::<Option<PollTask>, EngineError>(None)
        }
        .await;

        match result {
            Ok(Some(task)) => Ok(Some(task)),
            Ok(None) => {
                // Task not found in DB (routing miss, replication lag, or genuine orphan).
                // The dequeued task_id is discarded; the sweeper will re-enqueue it from
                // the primary DB within its next cycle if the task is still SCHEDULED.
                tracing::warn!(
                    task_id = %task_id,
                    queue = %queue_name,
                    "Dequeued task not found in DB or no longer claimable; queue message discarded"
                );
                Ok(None)
            }
            Err(e) => {
                // DB lookup failed after dequeue — re-enqueue the task via Kafka so it is not lost
                tracing::warn!(task_id = %task_id, error = %e, "Re-enqueuing task after poll DB failure");
                let _ = self.enqueue_task(&queue_name, &task_id).await;
                Err(e)
            }
        }
    }

    pub async fn update_task(&self, update: &TaskUpdateRequest) -> Result<String, EngineError> {
        let uploaded = self
            .named_payload(update.external_output_payload_storage_path.as_deref())
            .await?;
        if let Some(output_data) = uploaded {
            return Box::pin(self.update_task(&TaskUpdateRequest {
                output_data,
                external_output_payload_storage_path: None,
                ..update.clone()
            }))
            .await;
        }
        let now = Utc::now();
        let status_str = update.status.to_string();
        let is_terminal = matches!(
            update.status,
            TaskStatus::Completed
                | TaskStatus::CompletedWithErrors
                | TaskStatus::Failed
                | TaskStatus::FailedWithTerminalError
                | TaskStatus::TimedOut
        );

        if is_terminal
            && matches!(
                update.status,
                TaskStatus::Failed | TaskStatus::FailedWithTerminalError | TaskStatus::TimedOut
            )
        {
            tracing::error!(
                task_id = %update.task_id,
                workflow_id = %update.workflow_instance_id,
                status = %status_str,
                reason = ?update.reason_for_incompletion,
                worker_id = ?update.worker_id,
                "Task update with error status"
            );
        }

        // Validate output data against task definition's output schema
        if matches!(
            update.status,
            TaskStatus::Completed | TaskStatus::CompletedWithErrors
        ) && let Ok(task) = self.get_task(&update.task_id).await
            && let Ok(task_def) = self.get_task_def(&task.task_def_name).await
            && task_def.enforce_schema
            && let Some(schema) = &task_def.output_schema
            && let Some(expected_keys) = &schema.data
        {
            let output = &update.output_data;
            for key in expected_keys.keys() {
                if output.get(key).is_none() {
                    tracing::error!(
                        task_id = %update.task_id,
                        missing_key = %key,
                        "Output schema validation failed: missing required key"
                    );
                    return Err(EngineError::InvalidState(format!(
                        "Output schema validation failed: missing key '{key}'"
                    )));
                }
            }
        }

        if update.status == TaskStatus::InProgress {
            return self.report_progress(update).await;
        }

        let db = self.shards.shard_for(&update.workflow_instance_id);

        let updated = sqlx::query(
            "UPDATE task SET status = $2, output_data = $3, update_time = $4, end_time = CASE WHEN $5 THEN $4 ELSE end_time END, worker_id = COALESCE($6, worker_id), reason_for_incompletion = $7 WHERE task_id = $1 \
             AND status NOT IN ('COMPLETED', 'COMPLETED_WITH_ERRORS', 'SKIPPED', 'FAILED', 'FAILED_WITH_TERMINAL_ERROR', 'TIMED_OUT', 'CANCELED')",
        )
        .bind(&update.task_id)
        .bind(&status_str)
        .bind(&update.output_data)
        .bind(now)
        .bind(is_terminal)
        .bind(&update.worker_id)
        .bind(&update.reason_for_incompletion)
        .execute(db)
        .await
        .map_err(|e| {
            tracing::error!(task_id = %update.task_id, workflow_id = %update.workflow_instance_id, error = %e, "DB error updating task status");
            EngineError::Database(e.to_string())
        })?;

        // Clean up routing entry when task reaches terminal status
        if is_terminal {
            let _ = self.delete_task_routing(&update.task_id).await;
        }

        // A finished task keeps its result: this is a repeated report, or a late
        // one for an attempt that timed out and may have been retried since.
        // Finish what a failed earlier call may have left undone.
        if updated.rows_affected() == 0 {
            tracing::warn!(task_id = %update.task_id, status = %status_str, "Ignoring update of a finished task");
            self.retry_or_advance(&update.workflow_instance_id, &update.task_id)
                .await?;
            return Ok(update.task_id.clone());
        }

        if update.status == TaskStatus::Completed
            || update.status == TaskStatus::CompletedWithErrors
        {
            self.advance_workflow(&update.workflow_instance_id).await?;
        } else if update.status == TaskStatus::Failed
            || update.status == TaskStatus::FailedWithTerminalError
            || update.status == TaskStatus::TimedOut
        {
            self.handle_task_failure(
                &update.workflow_instance_id,
                &update.task_id,
                &update.status,
                update.reason_for_incompletion.as_deref(),
            )
            .await?;
        }

        Ok(update.task_id.clone())
    }

    /// A worker that is not done yet gives the task back, to be polled again after
    /// `callbackAfterSeconds`. With `extendLease` it keeps the task.
    async fn report_progress(&self, update: &TaskUpdateRequest) -> Result<String, EngineError> {
        let keeps = update.extend_lease;
        let delay = update.callback_after_seconds.max(0);
        let requeued: Option<(String, String, Option<String>)> = sqlx::query_as(concat!(
            "UPDATE task SET output_data = COALESCE(NULLIF($2, 'null'::jsonb), output_data), update_time = NOW(), \
                 worker_id = COALESCE($3, worker_id), reason_for_incompletion = $4, callback_after_seconds = $5, \
                 status = CASE WHEN $6 OR w.system THEN 'IN_PROGRESS' ELSE 'SCHEDULED' END, \
                 enqueue_at = CASE WHEN w.system THEN enqueue_at \
                     WHEN NOT $6 AND $5 > 0 THEN NOW() + $5 * INTERVAL '1 second' END \
             FROM (SELECT task_id AS id, task_type = 'HTTP' OR task_type IN ",
            super::system_task_types!(),
            " AS system FROM task WHERE task_id = $1) w \
             WHERE task_id = w.id AND status IN ('SCHEDULED', 'IN_PROGRESS') \
             RETURNING status, task_def_name, domain"
        ))
        .bind(&update.task_id)
        .bind(&update.output_data)
        .bind(&update.worker_id)
        .bind(&update.reason_for_incompletion)
        .bind(delay)
        .bind(keeps)
        .fetch_optional(self.shards.shard_for(&update.workflow_instance_id))
        .await
        .map_err(|e| {
            tracing::error!(task_id = %update.task_id, error = %e, "DB error updating task progress");
            EngineError::Database(e.to_string())
        })?;
        if let Some((status, name, domain)) = requeued
            && status == "SCHEDULED"
            && delay == 0
        {
            self.set_task_routing(&update.task_id, &update.workflow_instance_id)
                .await?;
            self.enqueue_task(
                &super::queue_name_for(&name, domain.as_deref()),
                &update.task_id,
            )
            .await
            .map_err(EngineError::Redis)?;
        }
        Ok(update.task_id.clone())
    }

    /// Make the tasks that wait for their callback time available at once.
    pub async fn reset_callbacks(&self, workflow_id: &str) -> Result<(), EngineError> {
        let wf = self.get_workflow_status(workflow_id, false).await?;
        if super::rerun::has_ended(&wf.status) {
            return Err(EngineError::InvalidState(format!(
                "Workflow is in terminal state. Status = {}",
                wf.status
            )));
        }
        sqlx::query(
            "UPDATE task SET callback_after_seconds = 0, enqueue_at = NOW(), update_time = NOW() \
             WHERE workflow_instance_id = $1 AND status = 'SCHEDULED' AND callback_after_seconds > 0 AND enqueue_at IS NOT NULL",
        )
        .bind(workflow_id)
        .execute(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;
        self.dispatch_due_retries().await
    }

    pub async fn ack_task(
        &self,
        task_id: &str,
        worker_id: Option<&str>,
    ) -> Result<bool, EngineError> {
        if let Some((_wf_id, db)) = self.resolve_task_shard(task_id).await? {
            let r = sqlx::query(
                "UPDATE task SET worker_id = COALESCE($2, worker_id), update_time = NOW() WHERE task_id = $1 AND status = 'IN_PROGRESS'",
            )
            .bind(task_id)
            .bind(worker_id)
            .execute(db)
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;
            return Ok(r.rows_affected() > 0);
        }
        Ok(false)
    }

    pub async fn batch_poll_tasks(
        &self,
        task_type: &str,
        worker_id: Option<&str>,
        count: usize,
        _timeout: u64,
        domain: Option<&str>,
    ) -> Result<Vec<PollTask>, EngineError> {
        if count == 0 {
            return Ok(vec![]);
        }

        let queue_name = super::queue_name_for(task_type, domain);
        let task_ids = self
            .queue
            .batch_dequeue(&queue_name, count, std::time::Duration::from_millis(500))
            .await;

        if task_ids.is_empty() {
            return Ok(vec![]);
        }

        let (mut tasks, failed) = self.claim_tasks(&task_ids, worker_id).await;
        for task_id in failed {
            // Put it back in the queue so the task is not lost.
            let _ = self.enqueue_task(&queue_name, &task_id).await;
        }
        if tasks.len() < task_ids.len() {
            tracing::warn!(
                queue = %queue_name,
                dequeued = task_ids.len(),
                claimed = tasks.len(),
                "Batch poll: some tasks were missing, no longer SCHEDULED or put back"
            );
        }
        // Highest priority first, then oldest first: the claim returns no order
        tasks.sort_by_key(|t| (std::cmp::Reverse(t.priority), t.scheduled_time));
        Ok(tasks)
    }

    /// Marks dequeued tasks as started by this worker, with one write per shard.
    /// Returns the tasks it got and the ids it could not try because of an error.
    /// Tasks that are gone or no longer SCHEDULED are in neither list.
    async fn claim_tasks(
        &self,
        task_ids: &[String],
        worker_id: Option<&str>,
    ) -> (Vec<PollTask>, Vec<String>) {
        let mut failed = Vec::new();
        let routing = match self.batch_get_task_routing(task_ids).await {
            Ok(routing) => routing,
            Err(e) => {
                tracing::warn!(error = %e, "Batch poll: task routing lookup failed");
                return (vec![], task_ids.to_vec());
            }
        };

        let mut by_shard: HashMap<usize, Vec<String>> = HashMap::new();
        for (task_id, workflow_id) in task_ids.iter().zip(routing) {
            let workflow_id = match workflow_id {
                Some(id) => Some(id),
                None => match self.resolve_task_shard(task_id).await {
                    Ok(found) => found.map(|(id, _)| id),
                    Err(e) => {
                        tracing::warn!(task_id = %task_id, error = %e, "Batch poll: no shard found");
                        failed.push(task_id.clone());
                        None
                    }
                },
            };
            if let Some(id) = workflow_id {
                let shard = self.shards.shard_index(&id);
                by_shard.entry(shard).or_default().push(task_id.clone());
            }
        }

        let now = Utc::now();
        let claims = by_shard.into_iter().map(|(shard, ids)| async move {
            // Locking in id order keeps overlapping batches from deadlocking.
            let rows = sqlx::query_as::<_, TaskRow>(
                "UPDATE task SET status = 'IN_PROGRESS', start_time = $2, update_time = $2, \
                 poll_count = poll_count + 1, worker_id = $3 \
                 WHERE task_id = ANY(ARRAY( \
                     SELECT task_id FROM task WHERE task_id = ANY($1) AND status = 'SCHEDULED' \
                     ORDER BY task_id FOR UPDATE)) \
                 RETURNING *",
            )
            .bind(&ids)
            .bind(now)
            .bind(worker_id)
            .fetch_all(&self.shards.all_shards()[shard])
            .await;
            (ids, rows)
        });

        let mut tasks = Vec::with_capacity(task_ids.len());
        for (ids, rows) in join_all(claims).await {
            match rows {
                Ok(rows) => tasks.extend(rows.into_iter().map(|r| {
                    let (env_vars, runtime_metadata) = super::rows::split_env(r.env_vars);
                    PollTask {
                        task_id: r.task_id,
                        workflow_instance_id: r.workflow_instance_id,
                        task_type: super::rows::visible_type(r.task_type, &r.task_def_name),
                        task_def_name: r.task_def_name,
                        reference_task_name: r.reference_task_name,
                        status: TaskStatus::InProgress,
                        input_data: super::env_store::with_secrets(r.input_data),
                        scheduled_time: Some(r.scheduled_time.timestamp_millis()),
                        start_time: Some(now.timestamp_millis()),
                        callback_after_seconds: r.callback_after_seconds,
                        poll_count: r.poll_count,
                        retry_count: r.retry_count,
                        priority: r.priority,
                        worker_id: r.worker_id,
                        env_vars,
                        runtime_metadata,
                        output_data: r.output_data,
                    }
                })),
                Err(e) => {
                    tracing::warn!(tasks = ids.len(), error = %e, "Batch poll: claim failed");
                    failed.extend(ids);
                }
            }
        }
        (tasks, failed)
    }

    pub async fn get_task_logs(&self, task_id: &str) -> Result<Vec<TaskExecLog>, EngineError> {
        if let Some((_wf_id, db)) = self.resolve_task_shard(task_id).await? {
            let rows = sqlx::query_as::<_, TaskLogRow>(
                "SELECT log_message, task_id, created_time FROM task_log WHERE task_id = $1 ORDER BY created_time",
            )
            .bind(task_id)
            .fetch_all(db)
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;
            return Ok(rows
                .into_iter()
                .map(|r| TaskExecLog {
                    log: r.log_message,
                    task_id: r.task_id,
                    created_time: Some(r.created_time.timestamp_millis()),
                })
                .collect());
        }
        Ok(vec![])
    }

    pub async fn add_task_log(&self, task_id: &str, log: &str) -> Result<(), EngineError> {
        if let Some((_wf_id, db)) = self.resolve_task_shard(task_id).await? {
            sqlx::query("INSERT INTO task_log (task_id, log_message) VALUES ($1, $2)")
                .bind(task_id)
                .bind(log)
                .execute(db)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
            return Ok(());
        }
        Err(EngineError::NotFound(format!("Task not found: {task_id}")))
    }

    #[allow(clippy::too_many_arguments)]
    /// Reports a task's result, then polls for the worker's next task of the
    /// same type. Nothing is polled when the reported task is not finished.
    pub async fn update_task_and_poll(
        &self,
        update: &TaskUpdateRequest,
    ) -> Result<Option<PollTask>, EngineError> {
        // Read first: a finished task loses its routing entry.
        let task = self.get_task(&update.task_id).await?;
        self.update_task(update).await?;
        if !super::is_task_terminal(&update.status) {
            return Ok(None);
        }
        self.poll_task(
            &task.task_def_name,
            update.worker_id.as_deref(),
            task.domain.as_deref(),
        )
        .await
    }

    /// Tasks by id, in the given order. Ids that no longer exist are left out.
    pub async fn get_tasks(&self, task_ids: Vec<String>) -> Result<Vec<TaskResult>, EngineError> {
        let found: Vec<_> = futures::stream::iter(task_ids)
            .map(|id| async move { self.get_task(&id).await })
            .buffered(16)
            .collect()
            .await;
        super::skip_missing(found)
    }

    pub async fn get_queue_sizes(
        &self,
    ) -> Result<std::collections::HashMap<String, i64>, EngineError> {
        // Query all read shards for SCHEDULED task counts grouped by actual
        // worker queue name. Domain queues must be exposed as `domain:taskName`
        // so ConductorSharp workers decide to poll them.
        let futs: Vec<_> = self.shards.read_shards().iter().map(|shard| {
            async move {
                let rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(
                    "SELECT task_def_name, domain, COUNT(*) FROM task WHERE status = 'SCHEDULED' GROUP BY task_def_name, domain",
                )
                .fetch_all(shard)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
                Ok::<_, EngineError>(rows)
            }
        }).collect();

        let results = join_all(futs).await;
        let mut sizes = std::collections::HashMap::new();
        for result in results {
            for (name, domain, count) in result? {
                let queue_name = super::queue_name_for(&name, domain.as_deref());
                *sizes.entry(queue_name).or_insert(0i64) += count;
            }
        }
        Ok(sizes)
    }

    // ── Update task by reference name ──

    /// Update the open task with this reference name. `None` = there is none.
    pub async fn update_task_by_ref_name(
        &self,
        workflow_id: &str,
        task_ref_name: &str,
        status: &str,
        output: &Value,
        worker_id: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let status: TaskStatus = parse_task_status(status)?;
        let task_id: Option<String> = sqlx::query_scalar(
            "SELECT task_id FROM task WHERE workflow_instance_id = $1 AND reference_task_name = $2 \
             AND status IN ('SCHEDULED', 'IN_PROGRESS') ORDER BY seq DESC, retry_count DESC LIMIT 1",
        )
        .bind(workflow_id)
        .bind(task_ref_name)
        .fetch_optional(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;
        let Some(task_id) = task_id else {
            return Ok(None);
        };
        self.update_task(&TaskUpdateRequest {
            task_id,
            workflow_instance_id: workflow_id.to_string(),
            status,
            output_data: output.clone(),
            worker_id: worker_id.map(str::to_string),
            ..Default::default()
        })
        .await
        .map(Some)
    }

    // ── In-progress tasks ──

    pub async fn get_in_progress_tasks(
        &self,
        task_type: &str,
    ) -> Result<Vec<TaskResult>, EngineError> {
        let futs: Vec<_> = self.shards.read_shards().iter().map(|shard| {
            async move {
                sqlx::query_as::<_, TaskRow>(
                    "SELECT * FROM task WHERE task_def_name = $1 AND status = 'IN_PROGRESS' ORDER BY start_time DESC",
                )
                .bind(task_type)
                .fetch_all(shard)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))
            }
        }).collect();

        let results = join_all(futs).await;
        let mut all_tasks = Vec::new();
        for result in results {
            all_tasks.extend(result?.into_iter().map(|r| r.into()));
        }
        Ok(all_tasks)
    }

    pub async fn get_in_progress_task_for_workflow(
        &self,
        workflow_id: &str,
        task_ref_name: &str,
    ) -> Result<Option<TaskResult>, EngineError> {
        let db = self.shards.shard_for(workflow_id);
        let row = sqlx::query_as::<_, TaskRow>(
            "SELECT * FROM task WHERE workflow_instance_id = $1 AND reference_task_name = $2 AND status = 'IN_PROGRESS' LIMIT 1",
        )
        .bind(workflow_id)
        .bind(task_ref_name)
        .fetch_optional(db)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        Ok(row.map(|r| r.into()))
    }

    // ── Queue details ──

    pub async fn get_all_queue_details(
        &self,
    ) -> Result<std::collections::HashMap<String, i64>, EngineError> {
        self.get_queue_sizes().await
    }

    pub async fn get_all_queue_details_verbose(
        &self,
    ) -> Result<
        std::collections::HashMap<String, std::collections::HashMap<String, i64>>,
        EngineError,
    > {
        let futs: Vec<_> = self.shards.read_shards().iter().map(|shard| {
            async move {
                let rows: Vec<(String, Option<String>, String, i64)> = sqlx::query_as(
                    "SELECT task_def_name, domain, status, COUNT(*) FROM task WHERE status IN ('SCHEDULED', 'IN_PROGRESS') GROUP BY task_def_name, domain, status",
                )
                .fetch_all(shard)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
                Ok::<_, EngineError>(rows)
            }
        }).collect();

        let results = join_all(futs).await;
        let mut details: std::collections::HashMap<String, std::collections::HashMap<String, i64>> =
            std::collections::HashMap::new();
        for result in results {
            for (name, domain, status, count) in result? {
                let queue_name = super::queue_name_for(&name, domain.as_deref());
                *details
                    .entry(queue_name)
                    .or_default()
                    .entry(status)
                    .or_insert(0) += count;
            }
        }
        Ok(details)
    }

    pub async fn get_poll_data(&self, task_type: &str) -> Result<Vec<PollData>, EngineError> {
        let futs: Vec<_> = self.shards.read_shards().iter().map(|shard| {
            async move {
                let rows: Vec<(Option<String>, Option<String>, Option<i64>)> = sqlx::query_as(
                    "SELECT domain, worker_id, MAX(EXTRACT(EPOCH FROM update_time)::bigint * 1000) FROM task WHERE task_def_name = $1 AND status = 'IN_PROGRESS' GROUP BY domain, worker_id",
                )
                .bind(task_type)
                .fetch_all(shard)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
                Ok::<_, EngineError>(rows)
            }
        }).collect();

        let results = join_all(futs).await;
        let mut poll_data = Vec::new();
        for result in results {
            for (domain, worker_id, last_poll) in result? {
                poll_data.push(PollData {
                    queue_name: Some(super::queue_name_for(task_type, domain.as_deref())),
                    domain,
                    worker_id,
                    last_poll_time: last_poll,
                });
            }
        }
        Ok(poll_data)
    }

    pub async fn get_all_poll_data(&self) -> Result<Vec<PollData>, EngineError> {
        let futs: Vec<_> = self.shards.read_shards().iter().map(|shard| {
            async move {
                let rows: Vec<(String, Option<String>, Option<String>, Option<i64>)> = sqlx::query_as(
                    "SELECT task_def_name, domain, worker_id, MAX(EXTRACT(EPOCH FROM update_time)::bigint * 1000) FROM task WHERE status = 'IN_PROGRESS' GROUP BY task_def_name, domain, worker_id",
                )
                .fetch_all(shard)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
                Ok::<_, EngineError>(rows)
            }
        }).collect();

        let results = join_all(futs).await;
        let mut poll_data = Vec::new();
        for result in results {
            for (task_type, domain, worker_id, last_poll) in result? {
                poll_data.push(PollData {
                    queue_name: Some(super::queue_name_for(&task_type, domain.as_deref())),
                    domain,
                    worker_id,
                    last_poll_time: last_poll,
                });
            }
        }
        Ok(poll_data)
    }
}
