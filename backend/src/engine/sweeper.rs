use chrono::Utc;

use super::WorkflowEngine;
use super::error::EngineError;
use super::rows::OrphanedTaskRow;

/// For tasks without a definition.
const DEFAULT_RESPONSE_TIMEOUT_SECS: i64 = 600;

impl WorkflowEngine {
    /// Scans for orphaned tasks across all shards: SCHEDULED worker tasks in
    /// DB but missing from Redis queues. Also times out stale IN_PROGRESS
    /// **worker** tasks. System tasks are never touched.
    /// Queue the SCHEDULED worker tasks of one workflow again, then look for its
    /// next step. Returns whether there were any; a task that was still queued
    /// is only handed out once.
    pub async fn repair_workflow(&self, workflow_id: &str) -> Result<bool, EngineError> {
        self.get_workflow_status(workflow_id, false).await?;
        let waiting = sqlx::query_as::<_, OrphanedTaskRow>(concat!(
            "SELECT task_id, task_def_name, workflow_instance_id, domain FROM task \
             WHERE workflow_instance_id = $1 AND status = 'SCHEDULED' AND enqueue_at IS NULL AND task_type NOT IN ",
            super::system_task_types!(),
        ))
        .bind(workflow_id)
        .fetch_all(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;
        for task in &waiting {
            self.set_task_routing(&task.task_id, workflow_id).await?;
            let queue = super::queue_name_for(&task.task_def_name, task.domain.as_deref());
            self.enqueue_task(&queue, &task.task_id)
                .await
                .map_err(EngineError::Redis)?;
        }
        self.decide_workflow(workflow_id).await?;
        Ok(!waiting.is_empty())
    }

    pub async fn sweep_orphaned_tasks(&self) -> Result<u64, EngineError> {
        let mut recovered: u64 = 0;

        for shard in self.shards.all_shards() {
            // 1. Re-queue orphaned SCHEDULED *worker* tasks.
            //    SELECT candidates first, then UPDATE + enqueue each one
            //    individually so a single Kafka failure doesn't block the rest.
            let orphans = sqlx::query_as::<_, OrphanedTaskRow>(concat!(
                "SELECT task_id, task_def_name, workflow_instance_id, domain FROM task \
                     WHERE status = 'SCHEDULED' AND enqueue_at IS NULL AND task_type NOT IN ",
                super::system_task_types!(),
                " AND scheduled_time < NOW() - INTERVAL '30 seconds'"
            ))
            .fetch_all(shard)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "DB error scanning for orphaned SCHEDULED tasks");
                EngineError::Database(e.to_string())
            })?;

            if !orphans.is_empty() {
                tracing::error!(
                    count = orphans.len(),
                    "Found orphaned SCHEDULED tasks, re-queuing"
                );
                for orphan in &orphans {
                    // Enqueue first — only bump scheduled_time on success
                    self.set_task_routing(&orphan.task_id, &orphan.workflow_instance_id)
                        .await?;
                    let queue_name =
                        super::queue_name_for(&orphan.task_def_name, orphan.domain.as_deref());
                    match self.enqueue_task(&queue_name, &orphan.task_id).await {
                        Ok(_) => {
                            // Bump scheduled_time so this orphan isn't re-queued next cycle
                            let _ = sqlx::query(
                                "UPDATE task SET scheduled_time = NOW(), update_time = NOW() WHERE task_id = $1",
                            )
                            .bind(&orphan.task_id)
                            .execute(shard)
                            .await;
                            recovered += 1;
                        }
                        Err(e) => {
                            // Leave scheduled_time unchanged so it's retried next sweep
                            tracing::error!(
                                task_id = %orphan.task_id,
                                error = %e,
                                "Kafka enqueue failed for orphaned task, will retry next sweep"
                            );
                        }
                    }
                }
            }

            recovered += self.take_over_agent_tasks(shard).await?;

            // 2. Time out stale IN_PROGRESS *worker* tasks and collect affected workflows
            let timed_out = self.time_out_tasks(shard).await?;

            if !timed_out.is_empty() {
                tracing::error!(count = timed_out.len(), "Timed out stale IN_PROGRESS tasks");

                // Retry each timed-out task. When it has no retries left, advance the
                // workflow so it fails or proceeds (if the task was optional).
                for (task_id, wf_id) in &timed_out {
                    if let Err(e) = self.retry_or_advance(wf_id, task_id).await {
                        tracing::error!(workflow_id = %wf_id, task_id = %task_id, error = %e, "Sweep retry or advance after timeout failed");
                    }
                }
            }

            // 3. Sweep ACTUALLY-stale SUB_WORKFLOW parent tasks.
            //    The hot path `try_complete_parent_sub_workflow` advances the
            //    parent the moment a child completes, so any SUB_WORKFLOW task
            //    that is still IN_PROGRESS but hasn't been touched in a while
            //    is the genuine "child finished but parent never got the
            //    notification" case (e.g. the backend that completed the child
            //    crashed before advancing the parent).
            //
            //    Without this time filter every parent with an active child
            //    is picked up on every cycle, calls `advance_workflow` for
            //    nothing, and floods the DB at high throughput.
            let stale_subs: Vec<(String,)> = sqlx::query_as(
                "SELECT DISTINCT t.workflow_instance_id FROM task t \
                 JOIN workflow w ON w.workflow_id = t.workflow_instance_id \
                 WHERE t.task_type = 'SUB_WORKFLOW' AND t.status = 'IN_PROGRESS' \
                   AND w.status = 'RUNNING' \
                   AND t.update_time < NOW() - INTERVAL '30 seconds'",
            )
            .fetch_all(shard)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "DB error scanning for stale SUB_WORKFLOW tasks");
                EngineError::Database(e.to_string())
            })?;

            if !stale_subs.is_empty() {
                tracing::warn!(
                    count = stale_subs.len(),
                    "Found stale SUB_WORKFLOW tasks, advancing parent workflows"
                );
            }

            for (wf_id,) in &stale_subs {
                if let Err(e) = self.advance_workflow(wf_id).await {
                    tracing::error!(workflow_id = %wf_id, error = %e, "Sweep advance failed");
                }
            }

            // 4. Detect RUNNING workflows with no pending task other than a JOIN or
            //    DO_WHILE, which only wait for tasks that are already finished.
            //    These got stuck because schedule_tasks failed after the workflow
            //    row was created, or because all tasks completed but
            //    advance_workflow was never triggered.
            let stuck_workflows: Vec<(String,)> = sqlx::query_as(
                "WITH stuck AS MATERIALIZED (SELECT w.workflow_id, w.workflow_def FROM workflow w \
                 WHERE w.status = 'RUNNING' \
                   AND w.update_time < NOW() - INTERVAL '30 seconds' \
                   AND NOT EXISTS ( \
                     SELECT 1 FROM task t \
                     WHERE t.workflow_instance_id = w.workflow_id \
                       AND t.status IN ('SCHEDULED','IN_PROGRESS') \
                       AND t.task_type NOT IN ('JOIN', 'DO_WHILE') \
                   )) \
                 SELECT workflow_id FROM stuck \
                 WHERE workflow_def->'metadata'->'tracked_externally' IS NULL",
            )
            .fetch_all(shard)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "DB error scanning for stuck RUNNING workflows");
                EngineError::Database(e.to_string())
            })?;

            for (wf_id,) in &stuck_workflows {
                tracing::error!(workflow_id = %wf_id, "Detected stuck RUNNING workflow with no active tasks, advancing");
                if let Err(e) = self.advance_workflow(wf_id).await {
                    tracing::error!(workflow_id = %wf_id, error = %e, "Sweep advance for stuck workflow failed");
                }
            }

            // 5. Safety net: RUNNING workflows with a non-optional FAILED task
            //    that somehow wasn't caught by advance_workflow (e.g. the
            //    advance returned Ok(false) before the fix). Attempts replaced by
            //    a retry are not failures of the workflow.
            let failed_task_workflows: Vec<(String,)> = sqlx::query_as(
                "SELECT DISTINCT t.workflow_instance_id FROM task t \
                 JOIN workflow w ON w.workflow_id = t.workflow_instance_id \
                 WHERE t.status IN ('FAILED','TIMED_OUT') AND NOT t.retried \
                   AND w.status = 'RUNNING' \
                   AND t.update_time < NOW() - INTERVAL '30 seconds'",
            )
            .fetch_all(shard)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "DB error scanning for RUNNING workflows with FAILED tasks");
                EngineError::Database(e.to_string())
            })?;

            if !failed_task_workflows.is_empty() {
                tracing::error!(
                    count = failed_task_workflows.len(),
                    "Found RUNNING workflows with FAILED tasks, advancing"
                );
            }

            for (wf_id,) in &failed_task_workflows {
                if let Err(e) = self.advance_workflow(wf_id).await {
                    tracing::error!(workflow_id = %wf_id, error = %e, "Sweep advance for workflow with FAILED task failed");
                }
            }

            // 6. Heartbeat timeout detection (110)
            //    Fail IN_PROGRESS tasks with heartbeat_timeout_seconds set
            //    whose update_time exceeds the timeout.
            let heartbeat_timed_out: Vec<(String, String)> = sqlx::query_as(
                "SELECT t.task_id, t.workflow_instance_id FROM task t \
                 JOIN workflow w ON w.workflow_id = t.workflow_instance_id \
                 WHERE t.status = 'IN_PROGRESS' \
                   AND w.status = 'RUNNING' \
                   AND w.workflow_def IS NOT NULL \
                   AND t.update_time < NOW() - INTERVAL '1 second' * COALESCE( \
                       (SELECT (elem->>'heartbeatTimeoutSeconds')::bigint \
                        FROM jsonb_array_elements(w.workflow_def->'tasks') elem \
                        WHERE elem->>'taskReferenceName' = t.reference_task_name \
                          AND elem->>'heartbeatTimeoutSeconds' IS NOT NULL \
                        LIMIT 1), \
                       999999999)",
            )
            .fetch_all(shard)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "DB error scanning for heartbeat-timed-out tasks");
                EngineError::Database(e.to_string())
            })?;

            if !heartbeat_timed_out.is_empty() {
                let now = Utc::now();
                tracing::warn!(
                    count = heartbeat_timed_out.len(),
                    "Found tasks with expired heartbeat, timing out"
                );
                for (task_id, wf_id) in &heartbeat_timed_out {
                    let _ = sqlx::query(
                        "UPDATE task SET status = 'TIMED_OUT', end_time = $2, update_time = $2, \
                         reason_for_incompletion = 'Heartbeat timeout' \
                         WHERE task_id = $1 AND status = 'IN_PROGRESS'",
                    )
                    .bind(task_id)
                    .bind(now)
                    .execute(shard)
                    .await;

                    if let Err(e) = self.retry_or_advance(wf_id, task_id).await {
                        tracing::error!(workflow_id = %wf_id, task_id = %task_id, error = %e, "Sweep retry or advance after heartbeat timeout failed");
                    }
                }
            }
        }

        if recovered > 0 {
            tracing::info!(count = recovered, "Re-queued orphaned SCHEDULED tasks");
        }

        Ok(recovered)
    }

    /// End the worker tasks that ran longer than their definition allows: without
    /// an update for `responseTimeoutSeconds`, or longer than `timeoutSeconds` in
    /// all. Returns the tasks and their workflows.
    async fn time_out_tasks(
        &self,
        shard: &crate::store::postgres::DbPool,
    ) -> Result<Vec<(String, String)>, EngineError> {
        let db_err = |e: sqlx::Error| {
            tracing::error!(error = %e, "DB error timing out stale IN_PROGRESS tasks");
            EngineError::Database(e.to_string())
        };
        let names: Vec<String> = sqlx::query_scalar(concat!(
            "SELECT DISTINCT task_def_name FROM task WHERE status = 'IN_PROGRESS' AND task_type NOT IN ",
            super::system_task_types!()
        ))
        .fetch_all(shard)
        .await
        .map_err(db_err)?;

        let mut timed_out = Vec::new();
        for name in names {
            let (response, total) = match self.get_task_def(&name).await {
                Ok(def) => (def.response_timeout_seconds, def.timeout_seconds),
                Err(EngineError::NotFound(_)) => (DEFAULT_RESPONSE_TIMEOUT_SECS, 0),
                Err(e) => return Err(e),
            };
            if response <= 0 && total <= 0 {
                continue;
            }
            let rows: Vec<(String, String)> = sqlx::query_as(concat!(
                "UPDATE task SET status = 'TIMED_OUT', end_time = NOW(), update_time = NOW(), \
                     reason_for_incompletion = CASE WHEN $2 > 0 AND update_time < NOW() - $2 * INTERVAL '1 second' \
                         THEN 'responseTimeout: ' || $2 || ' exceeded for the task' \
                         ELSE 'Task timed out after ' || $3 || ' seconds' END \
                 WHERE status = 'IN_PROGRESS' AND task_def_name = $1 \
                   AND (($2 > 0 AND update_time < NOW() - $2 * INTERVAL '1 second') \
                        OR ($3 > 0 AND start_time < NOW() - $3 * INTERVAL '1 second')) \
                   AND task_type NOT IN ",
                super::system_task_types!(),
                " RETURNING task_id, workflow_instance_id"
            ))
            .bind(&name)
            .bind(response)
            .bind(total)
            .fetch_all(shard)
            .await
            .map_err(db_err)?;
            timed_out.extend(rows);
        }
        Ok(timed_out)
    }

    /// Starts a background loop that periodically sweeps for orphaned tasks.
    /// Uses adaptive intervals: decreases when work is found, increases when idle.
    pub fn start_background_sweeper(engine: std::sync::Arc<Self>) {
        tokio::spawn(async move {
            let min_interval = engine.sweeper_min_interval_secs;
            let max_interval = engine.sweeper_max_interval_secs;
            let mut current_interval = 30u64.clamp(min_interval, max_interval);

            loop {
                tokio::time::sleep(std::time::Duration::from_secs(current_interval)).await;

                let mut work_done = false;

                match engine.sweep_orphaned_tasks().await {
                    Ok(recovered) if recovered > 0 => {
                        work_done = true;
                    }
                    Ok(_) => {}
                    Err(e) => tracing::error!(error = %e, "Background sweep failed"),
                }
                // Check SLA breaches
                match engine.check_sla_breaches().await {
                    Ok(n) if n > 0 => {
                        tracing::warn!(count = n, "SLA breaches detected");
                        work_done = true;
                    }
                    Err(e) => tracing::error!(error = %e, "SLA breach check failed"),
                    _ => {}
                }

                // Adaptive interval: if work was done, speed up; if idle, slow down
                if work_done {
                    current_interval = (current_interval / 2).max(min_interval);
                    tracing::debug!(
                        interval_secs = current_interval,
                        "Sweeper found work, decreasing interval"
                    );
                } else {
                    current_interval = (current_interval + 5).min(max_interval);
                }
            }
        });
    }
}
