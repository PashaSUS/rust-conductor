use std::collections::HashMap;

use chrono::Utc;
use futures::StreamExt;
use futures::future::join_all;
use serde_json::Value;
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;
use super::rerun::has_ended;
use super::rows::{TaskRow, WorkflowRow};
use crate::models::*;

/// Simple base64 encode (no padding, URL-safe).
pub(super) fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(CHARS[(triple & 0x3F) as usize] as char);
        }
    }
    out
}

/// Simple base64 decode (URL-safe, no padding).
pub(super) fn base64_decode(data: &[u8]) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }
    let unpadded_len = data.iter().filter(|&&b| b != b'=').count();
    if unpadded_len % 4 == 1 {
        return None;
    }

    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        if b == b'=' {
            continue;
        }
        buf = (buf << 6) | val(b)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub(crate) fn not_found(workflow_id: &str) -> EngineError {
    EngineError::NotFound(format!("No such workflow found by id: {workflow_id}"))
}

/// Names of the tasks that failed at some point, each once.
fn failed_names(tasks: &[TaskResult], name: fn(&TaskResult) -> &String) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for task in tasks.iter().filter(|t| super::is_task_failed(&t.status)) {
        if !names.contains(name(task)) {
            names.push(name(task).clone());
        }
    }
    names
}

fn workflow_from_row(row: WorkflowRow, mut tasks: Vec<TaskResult>) -> Workflow {
    for task in &mut tasks {
        task.workflow_type = Some(row.workflow_name.clone());
        task.correlation_id = row.correlation_id.clone();
        task.workflow_priority = Some(row.priority);
    }
    Workflow {
        workflow_id: row.workflow_id,
        workflow_name: row.workflow_name,
        workflow_version: row.workflow_version,
        status: serde_json::from_value(Value::String(row.status))
            .unwrap_or(WorkflowStatus::Running),
        input: row.input,
        output: row.output,
        failed_reference_task_names: failed_names(&tasks, |t| &t.reference_task_name),
        failed_task_names: failed_names(&tasks, |t| &t.task_def_name),
        tasks,
        correlation_id: row.correlation_id,
        create_time: row.start_time.timestamp_millis(),
        start_time: row.start_time.timestamp_millis(),
        end_time: row.end_time.map(|t| t.timestamp_millis()),
        update_time: row.update_time.timestamp_millis(),
        created_by: row.created_by,
        updated_by: None,
        reason_for_incompletion: row.reason_for_incompletion,
        workflow_definition: row
            .workflow_def
            .and_then(|v| serde_json::from_value(v).ok()),
        priority: row.priority,
        variables: serde_json::from_value(row.variables).unwrap_or_default(),
        owner_app: None,
        parent_workflow_id: row.parent_workflow_id,
        parent_workflow_task_id: row.parent_workflow_task_id,
        re_run_from_workflow_id: None,
        event: None,
        task_to_domain: serde_json::from_value(row.task_to_domain).unwrap_or_default(),
        external_input_payload_storage_path: None,
        external_output_payload_storage_path: None,
        last_retried_time: row.last_retried_time.map(|t| t.timestamp_millis()),
        history: vec![],
        idempotency_key: None,
        rate_limit_key: None,
        rate_limited: None,
    }
}

/// `tasks` come sorted by position and attempt. A later attempt has the position
/// of the first, so it moves to where it belongs in time.
fn number_tasks(tasks: Vec<TaskResult>) -> Vec<TaskResult> {
    let (mut retries, mut numbered): (Vec<_>, Vec<_>) =
        tasks.into_iter().partition(|t| t.retry_count > 0);
    retries.sort_by_key(|t| t.scheduled_time);
    for retry in retries {
        let at = numbered
            .iter()
            .position(|t| t.scheduled_time > retry.scheduled_time)
            .unwrap_or(numbered.len());
        numbered.insert(at, retry);
    }
    for (i, task) in numbered.iter_mut().enumerate() {
        task.seq = i as i32 + 1;
    }
    numbered
}

impl WorkflowEngine {
    /// The workflow as clients see it, with its tasks numbered from 1 in the
    /// order they were created.
    pub async fn get_workflow(&self, workflow_id: &str) -> Result<Workflow, EngineError> {
        let mut workflow = self.load_workflow(workflow_id).await?;
        workflow.tasks = number_tasks(workflow.tasks);
        let defined = workflow
            .workflow_definition
            .as_ref()
            .map_or(&[][..], |def| &def.tasks);
        for task in &mut workflow.tasks {
            let iteration = task
                .reference_task_name
                .rsplit_once("__")
                .and_then(|(_, iteration)| iteration.parse().ok());
            task.iteration = Some(iteration.unwrap_or(0));
            task.loop_over_task = iteration.is_some();
            task.queue_wait_time = task
                .start_time
                .zip(task.scheduled_time)
                .map(|(started, scheduled)| (started - scheduled).max(0));
            task.workflow_task = super::retry::find_task(defined, &task.reference_task_name)
                .and_then(|task| serde_json::to_value(task).ok());
        }
        Ok(workflow)
    }

    /// The workflow with the engine's own task positions.
    pub(crate) async fn load_workflow(&self, workflow_id: &str) -> Result<Workflow, EngineError> {
        let db = self.shards.shard_for(workflow_id);

        let wf_row = sqlx::query_as::<_, WorkflowRow>(
            "SELECT * FROM workflow WHERE workflow_id = $1",
        )
        .bind(workflow_id)
        .fetch_optional(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, error = %e, "DB error fetching workflow");
            EngineError::Database(e.to_string())
        })?
        .ok_or_else(|| {
            tracing::error!(workflow_id = %workflow_id, "Workflow not found");
            not_found(workflow_id)
        })?;

        let tasks = sqlx::query_as::<_, TaskRow>(
            "SELECT * FROM task WHERE workflow_instance_id = $1 ORDER BY seq, retry_count",
        )
        .bind(workflow_id)
        .fetch_all(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, error = %e, "DB error fetching workflow tasks");
            EngineError::Database(e.to_string())
        })?;

        let tasks: Vec<TaskResult> = tasks.into_iter().map(|r| r.into()).collect();

        Ok(workflow_from_row(wf_row, tasks))
    }

    /// End a workflow and everything it still has open. Does nothing when it
    /// already ended without completing.
    pub async fn terminate_workflow(
        &self,
        workflow_id: &str,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        let ended: Option<Option<String>> = sqlx::query_scalar(
            "UPDATE workflow SET status = 'TERMINATED', end_time = NOW(), update_time = NOW(), reason_for_incompletion = $2 \
             WHERE workflow_id = $1 AND status IN ('RUNNING', 'PAUSED') RETURNING parent_workflow_id",
        )
        .bind(workflow_id)
        .bind(reason)
        .fetch_optional(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, error = %e, "DB error terminating workflow");
            EngineError::Database(e.to_string())
        })?;
        let Some(parent) = ended else {
            return match self.current_status(workflow_id).await? {
                WorkflowStatus::Completed => Err(EngineError::InvalidState(
                    "Cannot terminate a COMPLETED workflow.".into(),
                )),
                _ => Ok(()),
            };
        };
        self.cancel_open_tasks(workflow_id, reason).await?;
        self.store_output(workflow_id).await?;
        self.publish_agent_events(workflow_id).await;
        tracing::info!(workflow_id = %workflow_id, "Workflow terminated");

        // A parent that still waits for this workflow fails or moves on.
        if let Some(parent) = parent
            && let Err(e) = Box::pin(self.advance_workflow(&parent)).await
        {
            tracing::warn!(workflow_id = %parent, error = %e, "Could not advance the parent of a terminated workflow, sweeper will retry");
        }
        Ok(())
    }

    async fn current_status(&self, workflow_id: &str) -> Result<WorkflowStatus, EngineError> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM workflow WHERE workflow_id = $1")
                .bind(workflow_id)
                .fetch_optional(self.shards.shard_for(workflow_id))
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
        status
            .and_then(|s| serde_json::from_value(Value::String(s)).ok())
            .ok_or_else(|| not_found(workflow_id))
    }

    pub async fn pause_workflow(&self, workflow_id: &str) -> Result<(), EngineError> {
        let result = sqlx::query(
            "UPDATE workflow SET status = 'PAUSED', update_time = NOW() WHERE workflow_id = $1 AND status = 'RUNNING'",
        )
        .bind(workflow_id)
        .execute(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        if result.rows_affected() == 0 {
            let wf = self.get_workflow_status(workflow_id, false).await?;
            if has_ended(&wf.status) {
                return Err(EngineError::InvalidState(format!(
                    "Workflow {}.{}/{workflow_id} has ended, status cannot be updated.",
                    wf.workflow_name, wf.workflow_version
                )));
            }
        } else {
            self.publish_agent_pause(workflow_id).await;
        }
        Ok(())
    }

    pub async fn resume_workflow(&self, workflow_id: &str) -> Result<(), EngineError> {
        let db = self.shards.shard_for(workflow_id);
        let result = sqlx::query(
            "UPDATE workflow SET status = 'RUNNING', update_time = NOW() WHERE workflow_id = $1 AND status = 'PAUSED'",
        )
        .bind(workflow_id)
        .execute(db)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        if result.rows_affected() == 0 {
            let status = self.current_status(workflow_id).await?;
            if has_ended(&status) {
                return Err(EngineError::InvalidState(format!(
                    "The workflow {workflow_id} is not PAUSED so cannot resume. Current status is {status}"
                )));
            }
            return Ok(());
        }

        // Re-advance to schedule any pending tasks that were frozen during pause
        if let Err(e) = self.advance_workflow(workflow_id).await {
            tracing::warn!(workflow_id = %workflow_id, error = %e, "Advance after resume failed, sweeper will retry");
        }

        // Re-enqueue any SCHEDULED worker tasks that may have been orphaned
        let orphans: Vec<(String, String, Option<String>)> = sqlx::query_as(
            concat!(
                "SELECT task_id, task_def_name, domain FROM task \
                 WHERE workflow_instance_id = $1 AND status = 'SCHEDULED' AND enqueue_at IS NULL AND task_type NOT IN ",
                super::system_task_types!()
            ),
        )
        .bind(workflow_id)
        .fetch_all(db)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        for (task_id, task_def_name, domain) in &orphans {
            let _ = self.set_task_routing(task_id, workflow_id).await;
            let queue_name = super::queue_name_for(task_def_name, domain.as_deref());
            let _ = self.enqueue_task(&queue_name, task_id).await;
        }

        tracing::info!(workflow_id = %workflow_id, re_queued = orphans.len(), "Workflow resumed");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn workflow_stats(&self) -> Result<HashMap<String, i64>, EngineError> {
        let futs: Vec<_> = self
            .shards
            .read_shards()
            .iter()
            .map(|shard| {
                sqlx::query_as::<_, (String, i64)>(
                    "SELECT status, COUNT(*) FROM workflow GROUP BY status",
                )
                .fetch_all(shard)
            })
            .collect();

        let results = join_all(futs).await;
        let mut stats: HashMap<String, i64> = HashMap::new();
        for result in results {
            let rows = result.map_err(|e| EngineError::Database(e.to_string()))?;
            for (status, count) in rows {
                *stats.entry(status).or_insert(0) += count;
            }
        }

        Ok(stats)
    }

    pub async fn workflow_metrics(&self, name: &str) -> Result<WorkflowMetrics, EngineError> {
        let query = r#"
            SELECT status, start_time, end_time
            FROM workflow
            WHERE workflow_name = $1
            ORDER BY start_time DESC
            LIMIT 100
        "#;

        let read_shards = self.shards.read_shards();
        let futs: Vec<_> = read_shards
            .iter()
            .map(|shard| async move {
                sqlx::query_as::<_, (String, chrono::DateTime<Utc>, Option<chrono::DateTime<Utc>>)>(
                    query,
                )
                .bind(name)
                .fetch_all(shard)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))
            })
            .collect();

        let results = join_all(futs).await;
        let mut all_rows: Vec<(String, chrono::DateTime<Utc>, Option<chrono::DateTime<Utc>>)> =
            Vec::new();
        for result in results {
            all_rows.extend(result?);
        }

        // Sort by start_time desc and take top 100 across all shards
        all_rows.sort_by_key(|r| std::cmp::Reverse(r.1));
        all_rows.truncate(100);

        let total = all_rows.len() as i64;
        if total == 0 {
            return Ok(WorkflowMetrics {
                workflow_name: name.to_string(),
                sample_size: 0,
                status_distribution: HashMap::new(),
                success_rate: 0.0,
                failure_rate: 0.0,
                avg_duration_ms: None,
                min_duration_ms: None,
                max_duration_ms: None,
                p50_duration_ms: None,
                p95_duration_ms: None,
            });
        }

        let mut status_dist: HashMap<String, i64> = HashMap::new();
        let mut durations: Vec<i64> = Vec::new();
        let mut completed = 0i64;
        let mut failed = 0i64;

        for (status, start, end) in &all_rows {
            *status_dist.entry(status.clone()).or_insert(0) += 1;
            match status.as_str() {
                "COMPLETED" => completed += 1,
                "FAILED" | "TIMED_OUT" => failed += 1,
                _ => {}
            }
            if let Some(e) = end {
                let dur = (*e - *start).num_milliseconds();
                if dur >= 0 {
                    durations.push(dur);
                }
            }
        }

        durations.sort();

        let avg = if durations.is_empty() {
            None
        } else {
            Some(durations.iter().sum::<i64>() / durations.len() as i64)
        };
        let min_d = durations.first().copied();
        let max_d = durations.last().copied();
        let p50 = if durations.is_empty() {
            None
        } else {
            Some(durations[durations.len() / 2])
        };
        let p95 = if durations.is_empty() {
            None
        } else {
            Some(
                durations[(durations.len() as f64 * 0.95) as usize].min(*durations.last().unwrap()),
            )
        };

        Ok(WorkflowMetrics {
            workflow_name: name.to_string(),
            sample_size: total,
            status_distribution: status_dist,
            success_rate: completed as f64 / total as f64 * 100.0,
            failure_rate: failed as f64 / total as f64 * 100.0,
            avg_duration_ms: avg,
            min_duration_ms: min_d,
            max_duration_ms: max_d,
            p50_duration_ms: p50,
            p95_duration_ms: p95,
        })
    }

    pub async fn decide_workflow(&self, workflow_id: &str) -> Result<(), EngineError> {
        self.advance_workflow(workflow_id).await
    }

    /// Check for RUNNING workflows whose SLA deadline has passed.
    /// Breached workflows are failed with status TIMED_OUT.
    pub async fn check_sla_breaches(&self) -> Result<u64, EngineError> {
        let mut breached: u64 = 0;

        for shard in self.shards.all_shards() {
            let rows: Vec<(String,)> = sqlx::query_as(
                "SELECT workflow_id FROM workflow \
                 WHERE status = 'RUNNING' \
                   AND sla_deadline IS NOT NULL \
                   AND sla_deadline < NOW()",
            )
            .fetch_all(shard)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "DB error checking SLA breaches");
                EngineError::Database(e.to_string())
            })?;

            for (wf_id,) in &rows {
                tracing::warn!(workflow_id = %wf_id, "Workflow passed its deadline, timing it out");
                if let Err(e) = self
                    .fail_workflow(wf_id, Some("Workflow timed out"), "TIMED_OUT")
                    .await
                {
                    tracing::error!(workflow_id = %wf_id, error = %e, "Failed to fail SLA-breached workflow");
                } else {
                    breached += 1;
                }
            }
        }

        Ok(breached)
    }

    /// Mark a task as skipped before the workflow gets to it.
    pub async fn skip_task(
        &self,
        workflow_id: &str,
        task_reference_name: &str,
        req: &SkipTaskRequest,
    ) -> Result<(), EngineError> {
        let wf = self.get_workflow(workflow_id).await?;
        if has_ended(&wf.status) {
            return Err(EngineError::InvalidState(format!(
                "Workflow {workflow_id} is not running so the task referenced by {task_reference_name} cannot be skipped"
            )));
        }
        if !wf
            .workflow_definition
            .as_ref()
            .is_some_and(|d| super::retry::find_task(&d.tasks, task_reference_name).is_some())
        {
            return Err(EngineError::InvalidInput(format!(
                "The task referenced by {task_reference_name} does not exist in the WorkflowDefinition {}",
                wf.workflow_name
            )));
        }
        if wf
            .tasks
            .iter()
            .any(|t| t.reference_task_name == task_reference_name)
        {
            return Err(EngineError::InvalidState(format!(
                "The task referenced {task_reference_name} has already been processed, cannot be skipped"
            )));
        }
        let task_id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let output = serde_json::json!(req.task_output.clone().unwrap_or_default());
        let input = serde_json::json!(req.task_input.clone().unwrap_or_default());
        let db = self.shards.shard_for(workflow_id);

        sqlx::query(
            "INSERT INTO task (task_id, workflow_instance_id, task_type, task_def_name, reference_task_name, status, output_data, scheduled_time, start_time, end_time, update_time, input_data, seq)
             VALUES ($1, $2, 'SKIPPED', $3, $3, 'SKIPPED', $4, $5, $5, $5, $5, $6, \
                 (SELECT COALESCE(MAX(seq) + 1, 0) FROM task WHERE workflow_instance_id = $2))",
        )
        .bind(&task_id)
        .bind(workflow_id)
        .bind(task_reference_name)
        .bind(&output)
        .bind(now)
        .bind(&input)
        .execute(db)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        self.advance_workflow(workflow_id).await
    }

    /// Workflows of one name with one of these correlation ids, newest first.
    /// Finished ones are only included with `include_closed`.
    pub async fn get_correlated_workflows(
        &self,
        name: &str,
        correlation_ids: &[String],
        include_closed: bool,
        include_tasks: bool,
    ) -> Result<Vec<Workflow>, EngineError> {
        let futs = self.shards.read_shards().iter().map(|shard| {
            sqlx::query_as::<_, (chrono::DateTime<Utc>, String)>(
                "SELECT start_time, workflow_id FROM workflow \
                 WHERE workflow_name = $1 AND correlation_id = ANY($2) \
                 AND ($3 OR status IN ('RUNNING', 'PAUSED'))",
            )
            .bind(name)
            .bind(correlation_ids)
            .bind(include_closed)
            .fetch_all(shard)
        });
        let mut found = Vec::new();
        for rows in join_all(futs).await {
            found.extend(rows.map_err(|e| EngineError::Database(e.to_string()))?);
        }
        found.sort_by(|a, b| b.cmp(a));
        self.get_workflows(found.into_iter().map(|(_, id)| id).collect(), include_tasks)
            .await
    }

    /// Workflows by id, in the given order. Ids that no longer exist are left out.
    pub async fn get_workflows(
        &self,
        workflow_ids: Vec<String>,
        include_tasks: bool,
    ) -> Result<Vec<Workflow>, EngineError> {
        let found: Vec<_> = futures::stream::iter(workflow_ids)
            .map(|id| async move { self.get_workflow_status(&id, include_tasks).await })
            .buffered(16)
            .collect()
            .await;
        super::skip_missing(found)
    }

    pub async fn get_running_workflows(
        &self,
        name: &str,
        version: Option<i32>,
        start_time: Option<i64>,
        end_time: Option<i64>,
    ) -> Result<Vec<String>, EngineError> {
        let mut base_query = String::from(
            "SELECT workflow_id FROM workflow WHERE workflow_name = $1 AND status = 'RUNNING'",
        );
        if let Some(v) = version {
            base_query.push_str(&format!(" AND workflow_version = {v}"));
        }
        if let Some(st) = start_time {
            base_query.push_str(&format!(" AND start_time >= to_timestamp({st} / 1000.0)"));
        }
        if let Some(et) = end_time {
            base_query.push_str(&format!(" AND start_time <= to_timestamp({et} / 1000.0)"));
        }
        base_query.push_str(" ORDER BY start_time DESC");

        let futs: Vec<_> = self
            .shards
            .read_shards()
            .iter()
            .map(|shard| {
                // Safe as SQL: only whole numbers are put into the text
                let q = base_query.clone();
                async move {
                    sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(q))
                        .bind(name)
                        .fetch_all(shard)
                        .await
                        .map_err(|e| EngineError::Database(e.to_string()))
                }
            })
            .collect();

        let results = join_all(futs).await;
        let mut all_ids = Vec::new();
        for result in results {
            all_ids.extend(result?);
        }
        Ok(all_ids)
    }

    pub async fn delete_workflow(
        &self,
        workflow_id: &str,
        archive: bool,
    ) -> Result<(), EngineError> {
        let db = self.shards.shard_for(workflow_id);

        if archive {
            let result =
                sqlx::query("UPDATE workflow SET status = 'TERMINATED' WHERE workflow_id = $1")
                    .bind(workflow_id)
                    .execute(db)
                    .await
                    .map_err(|e| EngineError::Database(e.to_string()))?;
            if result.rows_affected() == 0 {
                return Err(not_found(workflow_id));
            }
        } else {
            let result = sqlx::query("DELETE FROM workflow WHERE workflow_id = $1")
                .bind(workflow_id)
                .execute(db)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
            if result.rows_affected() == 0 {
                return Err(not_found(workflow_id));
            }
        }
        Ok(())
    }

    // ── Workflow Status ──

    pub async fn get_workflow_status(
        &self,
        workflow_id: &str,
        include_tasks: bool,
    ) -> Result<Workflow, EngineError> {
        if include_tasks {
            self.get_workflow(workflow_id).await
        } else {
            let db = self.shards.shard_for(workflow_id);
            let wf_row =
                sqlx::query_as::<_, WorkflowRow>("SELECT * FROM workflow WHERE workflow_id = $1")
                    .bind(workflow_id)
                    .fetch_optional(db)
                    .await
                    .map_err(|e| EngineError::Database(e.to_string()))?
                    .ok_or_else(|| not_found(workflow_id))?;

            Ok(workflow_from_row(wf_row, vec![]))
        }
    }

    // ── Update Workflow Variables ──

    pub async fn update_workflow_variables(
        &self,
        workflow_id: &str,
        variables: &HashMap<String, Value>,
    ) -> Result<Workflow, EngineError> {
        let db = self.shards.shard_for(workflow_id);
        let vars_json =
            serde_json::to_value(variables).unwrap_or(Value::Object(Default::default()));

        sqlx::query(
            "UPDATE workflow SET variables = variables || $2, update_time = NOW() WHERE workflow_id = $1",
        )
        .bind(workflow_id)
        .bind(&vars_json)
        .execute(db)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        self.get_workflow(workflow_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::{base64_decode, base64_encode};

    #[test]
    fn base64_url_roundtrip_without_padding() {
        for data in [
            b"".as_slice(),
            b"hello".as_slice(),
            &[0, 1, 2, 253, 254, 255],
            br#"{"t":123,"id":"wf-1"}"#,
        ] {
            let encoded = base64_encode(data);
            assert!(!encoded.contains('='));
            assert!(!encoded.contains('+'));
            assert!(!encoded.contains('/'));
            assert_eq!(base64_decode(encoded.as_bytes()), Some(data.to_vec()));
        }
    }

    #[test]
    fn base64_decode_accepts_legacy_standard_url_chars() {
        assert_eq!(base64_decode(b"+/8="), Some(vec![251, 255]));
    }

    #[test]
    fn base64_decode_rejects_invalid_chars_and_lengths() {
        assert_eq!(base64_decode(b"abc!"), None);
        assert_eq!(base64_decode(b"A"), None);
    }
}
