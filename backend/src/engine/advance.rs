use std::collections::HashMap;

use chrono::Utc;
use serde_json::Value;

use super::agent::events::may_have_events;
use super::agent::service::is_tracked;
use super::error::EngineError;
use super::execution::may_finish_at_once;
use super::expression::{loop_body, loop_iteration, resolve_output_parameters};
use super::{WorkflowEngine, is_task_failed, is_task_terminal};
use crate::models::*;
use deadpool_redis::redis;

/// What walking a sequence of definition tasks led to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Progress {
    /// Every task in the sequence is finished.
    Done,
    /// Something outside the engine has to happen first, or the workflow ended.
    Waiting,
    /// Tasks were scheduled that may already be finished: load them and look again.
    Changed,
}

/// Why a workflow ended when one of its tasks did not complete.
pub(crate) fn task_failure(task_id: &str, workflow_status: &str, reason: Option<&str>) -> String {
    format!(
        "Task {task_id} failed with status: {workflow_status} and reason: '{}'",
        reason.unwrap_or("null")
    )
}

/// The case a SWITCH or DECISION chose. Tasks from before Conductor's field
/// names were used have `selectedBranch`.
fn selected_case(output: &Value) -> &str {
    output
        .get("selectedCase")
        .or_else(|| output.pointer("/caseOutput/0"))
        .or_else(|| output.get("selectedBranch"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Seconds an advance lock survives without renewal, in case its holder dies.
const ADVANCE_LOCK_TTL_SECS: u32 = 30;

/// Take the lock, or leave the dirty flag for its holder. Returns 1 when taken.
/// KEYS: lock, dirty. ARGV: token, lock TTL.
const ADVANCE_ACQUIRE: &str = r#"
    if redis.call('SET', KEYS[1], ARGV[1], 'NX', 'EX', ARGV[2]) then
        redis.call('DEL', KEYS[2])
        return 1
    end
    redis.call('SET', KEYS[2], '1', 'EX', 60)
    return 0
"#;

/// Release the lock, unless the dirty flag was set: then clear the flag, renew
/// the lock and return 1, so that the holder advances again.
/// KEYS: lock, dirty. ARGV: token, lock TTL.
const ADVANCE_RELEASE: &str = r#"
    local holder = redis.call('GET', KEYS[1])
    if holder and holder ~= ARGV[1] then
        return 0
    end
    if redis.call('DEL', KEYS[2]) == 1 then
        redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[2])
        return 1
    end
    redis.call('DEL', KEYS[1])
    return 0
"#;

impl WorkflowEngine {
    pub(crate) async fn advance_workflow(&self, workflow_id: &str) -> Result<(), EngineError> {
        // Per-workflow distributed lock to prevent concurrent advance_workflow
        // calls from racing to schedule the same next task.
        //
        // IMPORTANT: We must NOT hold a Redis connection across the full
        // `advance_workflow_inner` call. That function performs many SQL
        // round-trips and other Redis ops, so holding the connection here
        // pegs every concurrent advance to one slot in the deadpool, which
        // exhausts the pool under high load (observed as
        // "Timeout occurred while waiting for a slot to become available").
        //
        // Instead: acquire → take lock → drop. Do the work. Acquire again → release.
        //
        // CONCURRENCY CORRECTNESS: a naive "skip if held" misses updates
        // committed by other callers between our snapshot read and lock
        // release. Concretely: branch A completes → acquires lock → reads
        // workflow → B is still IN_PROGRESS → JOIN check fails → returns.
        // Meanwhile B completes and tries to advance, but the lock is still
        // held → skipped → JOIN is never re-evaluated and the workflow hangs.
        //
        // So a skipped caller leaves a "dirty" flag, and the holder advances
        // again when it finds one. Both steps must be atomic, hence the scripts:
        // a flag set after the holder's last look, or after it released the
        // lock, would be seen by nobody.
        let lock_key = format!("conductor:advance_lock:{}", workflow_id);
        let dirty_key = format!("conductor:advance_dirty:{}", workflow_id);
        let token = uuid::Uuid::new_v4().to_string();

        if !self
            .advance_lock_step(ADVANCE_ACQUIRE, workflow_id, &lock_key, &dirty_key, &token)
            .await?
        {
            tracing::debug!(workflow_id = %workflow_id, "advance_workflow skipped — lock held by another caller; flagged dirty");
            return Ok(());
        }

        // Every extra round uses up a flag left by another caller, so this ends
        // when the callers do. A failed round is repeated for them as well.
        loop {
            let result = self.advance_workflow_inner(workflow_id).await;
            match self
                .advance_lock_step(ADVANCE_RELEASE, workflow_id, &lock_key, &dirty_key, &token)
                .await
            {
                Ok(true) => {
                    tracing::debug!(workflow_id = %workflow_id, "advance_workflow re-running due to dirty flag");
                }
                Ok(false) => return result,
                Err(e) => {
                    // The lock expires on its own; the sweeper picks up a missed flag.
                    tracing::warn!(workflow_id = %workflow_id, error = %e, "Could not release advance lock; it will expire");
                    return result;
                }
            }
        }
    }

    /// Runs one of the advance lock scripts on a short-lived connection.
    async fn advance_lock_step(
        &self,
        script: &str,
        workflow_id: &str,
        lock_key: &str,
        dirty_key: &str,
        token: &str,
    ) -> Result<bool, EngineError> {
        let redis_err = |e: String| {
            tracing::warn!(workflow_id = %workflow_id, error = %e, "Redis failed for advance lock");
            EngineError::Redis(e)
        };
        let mut conn = self
            .redis
            .pool_for_key(workflow_id)
            .get()
            .await
            .map_err(|e| redis_err(e.to_string()))?;
        let answer: i64 = redis::cmd("EVAL")
            .arg(script)
            .arg(2)
            .arg(lock_key)
            .arg(dirty_key)
            .arg(token)
            .arg(ADVANCE_LOCK_TTL_SECS)
            .query_async(&mut *conn)
            .await
            .map_err(|e| redis_err(e.to_string()))?;
        Ok(answer == 1)
    }

    async fn advance_workflow_inner(&self, workflow_id: &str) -> Result<(), EngineError> {
        let mut has_events = false;
        let result = loop {
            match self
                .advance_workflow_once(workflow_id, &mut has_events)
                .await
            {
                Ok(Progress::Changed) => {}
                other => break other.map(drop),
            }
        };
        if has_events {
            self.publish_agent_events(workflow_id).await;
        }
        result
    }

    async fn advance_workflow_once(
        &self,
        workflow_id: &str,
        has_events: &mut bool,
    ) -> Result<Progress, EngineError> {
        let wf = self.load_workflow(workflow_id).await?;
        if wf.status != WorkflowStatus::Running {
            return Ok(Progress::Waiting);
        }
        let Some(def) = &wf.workflow_definition else {
            tracing::error!(workflow_id = %workflow_id, "advance_workflow called but workflow has no embedded definition");
            return Ok(Progress::Waiting);
        };
        if is_tracked(def) {
            return Ok(Progress::Waiting);
        }
        *has_events = may_have_events(&wf, def);

        let task_map: HashMap<String, &TaskResult> = wf
            .tasks
            .iter()
            // A retry of the workflow replaces these, so they count as not there.
            .filter(|t| !t.retried)
            .map(|t| (t.reference_task_name.clone(), t))
            .collect();

        let next_seq = wf.tasks.iter().map(|t| t.seq).max().unwrap_or(-1) + 1;

        let progress = self
            .evaluate_and_schedule(workflow_id, &def.tasks, &task_map, &wf.input, next_seq)
            .await?;

        if progress == Progress::Done {
            let db = self.shards.shard_for(workflow_id);

            let wf_status: String = sqlx::query_scalar(
                "SELECT status FROM workflow WHERE workflow_id = $1",
            )
            .bind(workflow_id)
            .fetch_one(db)
            .await
            .map_err(|e| {
                tracing::error!(workflow_id = %workflow_id, error = %e, "Failed to read workflow status during completion check");
                EngineError::Database(e.to_string())
            })?;

            if wf_status != "RUNNING" {
                return Ok(Progress::Waiting);
            }

            let output = self.workflow_output(&wf, def).await?;

            let now = Utc::now();
            sqlx::query(
                "UPDATE workflow SET status = 'COMPLETED', end_time = $2, update_time = $2, output = $3 WHERE workflow_id = $1",
            )
            .bind(workflow_id)
            .bind(now)
            .bind(&output)
            .execute(db)
            .await
            .map_err(|e| {
                tracing::error!(workflow_id = %workflow_id, error = %e, "Failed to mark workflow COMPLETED");
                EngineError::Database(e.to_string())
            })?;

            tracing::info!(workflow_id = %workflow_id, "Workflow completed");

            crate::metrics::record_workflow_completed();

            // Fire completion webhook if configured
            self.notify_webhooks(def, workflow_id, "COMPLETED", &output);

            if std::mem::take(has_events) {
                self.publish_agent_events(workflow_id).await;
            }

            self.try_complete_parent_sub_workflow(workflow_id, &output)
                .await?;
        }

        Ok(progress)
    }

    /// Output of a completed workflow: the definition's `outputParameters`, or
    /// the last task's output when it declares none.
    async fn workflow_output(
        &self,
        wf: &Workflow,
        def: &WorkflowDef,
    ) -> Result<Value, EngineError> {
        let workflow_id = &wf.workflow_id;
        let db = self.shards.shard_for(workflow_id);
        let db_err = |e: sqlx::Error| {
            tracing::error!(workflow_id = %workflow_id, error = %e, "Failed to read task outputs for workflow completion");
            EngineError::Database(e.to_string())
        };

        if def.output_parameters.is_empty() {
            let last: Option<Value> = sqlx::query_scalar(
                "SELECT COALESCE(output_data, '{}') FROM task WHERE workflow_instance_id = $1 ORDER BY seq DESC, retry_count DESC LIMIT 1",
            )
            .bind(workflow_id)
            .fetch_optional(db)
            .await
            .map_err(db_err)?;
            return Ok(last.unwrap_or(Value::Object(Default::default())));
        }

        // Read again: this advance may have completed tasks after loading `wf`.
        let template = serde_json::json!(def.output_parameters).to_string();
        let context = self
            .expression_context(workflow_id, &template, &wf.input)
            .await?;
        Ok(resolve_output_parameters(&def.output_parameters, &context))
    }

    /// Recursively walk a sequence of definition tasks and schedule whatever
    /// comes next.
    async fn evaluate_and_schedule(
        &self,
        workflow_id: &str,
        def_tasks: &[WorkflowTask],
        task_map: &HashMap<String, &TaskResult>,
        input: &Value,
        seq: i32,
    ) -> Result<Progress, EngineError> {
        for (idx, task_def) in def_tasks.iter().enumerate() {
            let ref_name = &task_def.task_reference_name;

            match task_map.get(ref_name.as_str()) {
                Some(task) if is_task_terminal(&task.status) => {
                    // Once the next task exists, an optional failure is settled.
                    let moved_on = def_tasks
                        .get(idx + 1)
                        .is_some_and(|next| task_map.contains_key(&next.task_reference_name));
                    if is_task_failed(&task.status)
                        && !moved_on
                        && self.retry_failed_task(workflow_id, &task.task_id).await?
                    {
                        return Ok(Progress::Waiting);
                    }

                    if is_task_failed(&task.status) && task_def.optional {
                        self.settle_optional_failure(workflow_id, &task.task_id)
                            .await?;
                    }
                    if is_task_failed(&task.status) && !task_def.optional {
                        let wf_status = if task.status == TaskStatus::TimedOut {
                            "TIMED_OUT"
                        } else {
                            "FAILED"
                        };
                        tracing::error!(
                            workflow_id = %workflow_id,
                            task_ref = %ref_name,
                            task_status = ?task.status,
                            reason = ?task.reason_for_incompletion,
                            "Non-optional task failed, failing workflow"
                        );
                        self.fail_workflow(
                            workflow_id,
                            Some(&task_failure(
                                &task.task_id,
                                wf_status,
                                task.reason_for_incompletion.as_deref(),
                            )),
                            wf_status,
                        )
                        .await?;
                        return Ok(Progress::Waiting);
                    }

                    match task_def.task_type.as_str() {
                        "FORK_JOIN" | "FORK" => {
                            // Every branch moves on by itself, so look at all of them.
                            let mut progress = Progress::Done;
                            for branch in &task_def.fork_tasks {
                                match Box::pin(self.evaluate_and_schedule(
                                    workflow_id,
                                    branch,
                                    task_map,
                                    input,
                                    seq,
                                ))
                                .await?
                                {
                                    Progress::Done => {}
                                    Progress::Changed => progress = Progress::Changed,
                                    Progress::Waiting if progress == Progress::Done => {
                                        progress = Progress::Waiting;
                                    }
                                    Progress::Waiting => {}
                                }
                            }
                            if progress != Progress::Done {
                                return Ok(progress);
                            }
                            continue;
                        }
                        "DECISION" | "SWITCH" => {
                            let selected = selected_case(&task.output_data);
                            let branch = task_def
                                .decision_cases
                                .get(selected)
                                .unwrap_or(&task_def.default_case);
                            let progress = Box::pin(self.evaluate_and_schedule(
                                workflow_id,
                                branch,
                                task_map,
                                input,
                                seq,
                            ))
                            .await?;
                            if progress != Progress::Done {
                                return Ok(progress);
                            }
                            continue;
                        }
                        _ => continue,
                    }
                }

                Some(task) => {
                    match task_def.task_type.as_str() {
                        "JOIN" => {
                            let effective_task_def = effective_join_task_def(task_def, task);
                            if self
                                .check_join_prerequisites(workflow_id, &effective_task_def)
                                .await?
                            {
                                self.complete_join(
                                    workflow_id,
                                    &task.task_id,
                                    &effective_task_def.join_on,
                                )
                                .await?;
                                continue;
                            }
                        }
                        "DO_WHILE" => {
                            let iteration = loop_iteration(&task.output_data);
                            let body = loop_body(task_def, iteration);
                            let progress = Box::pin(self.evaluate_and_schedule(
                                workflow_id,
                                &body,
                                task_map,
                                input,
                                seq,
                            ))
                            .await?;
                            if progress != Progress::Done {
                                return Ok(progress);
                            }
                            // Look again either way, for the next iteration or
                            // for the task after the loop.
                            self.finish_loop_iteration(workflow_id, task_def, task, input)
                                .await?;
                            return Ok(Progress::Changed);
                        }
                        "SUB_WORKFLOW" => {
                            if let Some(sub_id) = &task.sub_workflow_id {
                                match self.get_workflow(sub_id).await {
                                    Ok(sub_wf) => match sub_wf.status {
                                        WorkflowStatus::Completed => {
                                            self.complete_sub_workflow_task(
                                                workflow_id,
                                                &task.task_id,
                                                sub_id,
                                                &sub_wf.output,
                                            )
                                            .await?;
                                            continue;
                                        }
                                        WorkflowStatus::Failed
                                        | WorkflowStatus::Terminated
                                        | WorkflowStatus::TimedOut => {
                                            tracing::error!(
                                                workflow_id = %workflow_id,
                                                sub_workflow_id = %sub_id,
                                                sub_status = ?sub_wf.status,
                                                task_id = %task.task_id,
                                                "Sub-workflow ended with non-success status, failing parent task and workflow"
                                            );
                                            let reason = self
                                                .fail_sub_workflow_task(
                                                    workflow_id,
                                                    &task.task_id,
                                                    sub_id,
                                                )
                                                .await?;
                                            if self
                                                .settle_optional_failure(workflow_id, &task.task_id)
                                                .await?
                                            {
                                                continue;
                                            }
                                            let wf_status = match sub_wf.status {
                                                WorkflowStatus::TimedOut => "TIMED_OUT",
                                                _ => "FAILED",
                                            };
                                            self.fail_workflow(
                                                workflow_id,
                                                Some(&task_failure(
                                                    &task.task_id,
                                                    wf_status,
                                                    Some(&reason),
                                                )),
                                                wf_status,
                                            )
                                            .await?;
                                            return Ok(Progress::Waiting);
                                        }
                                        _ => {}
                                    },
                                    Err(e) => {
                                        tracing::error!(
                                            workflow_id = %workflow_id,
                                            sub_workflow_id = %sub_id,
                                            error = %e,
                                            "Failed to fetch sub-workflow status"
                                        );
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    return Ok(Progress::Waiting);
                }

                None => {
                    self.schedule_tasks(workflow_id, &def_tasks[idx..], input, seq)
                        .await?;

                    let ended_early = self.take_ended_early(workflow_id);
                    return Ok(if ended_early || may_finish_at_once(task_def) {
                        Progress::Changed
                    } else {
                        Progress::Waiting
                    });
                }
            }
        }

        Ok(Progress::Done)
    }

    /// Complete a SUB_WORKFLOW task with the child workflow's output.
    pub(crate) async fn complete_sub_workflow_task(
        &self,
        workflow_id: &str,
        task_id: &str,
        child_id: &str,
        output: &Value,
    ) -> Result<(), EngineError> {
        let now = Utc::now();
        let db = self.shards.shard_for(workflow_id);
        sqlx::query(
            "UPDATE task SET status = 'COMPLETED', end_time = $3, update_time = $3, \
                 output_data = CASE WHEN jsonb_typeof($2) = 'object' THEN $2 ELSE jsonb_build_object('result', $2) END \
                     || jsonb_build_object('subWorkflowId', $4::text) \
             WHERE task_id = $1 AND status = 'IN_PROGRESS'",
        )
        .bind(task_id)
        .bind(output)
        .bind(now)
        .bind(child_id)
        .execute(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, task_id = %task_id, error = %e, "Failed to complete sub-workflow task");
            EngineError::Database(e.to_string())
        })?;
        Ok(())
    }

    /// Mark a SUB_WORKFLOW task as FAILED because its child did not complete.
    /// Returns the reason it now has.
    async fn fail_sub_workflow_task(
        &self,
        workflow_id: &str,
        task_id: &str,
        child_id: &str,
    ) -> Result<String, EngineError> {
        let db_err = |e: sqlx::Error| {
            tracing::error!(workflow_id = %workflow_id, child_id = %child_id, error = %e, "DB error while failing a sub-workflow task");
            EngineError::Database(e.to_string())
        };
        let (name, version, reason, output): (String, i32, Option<String>, Option<Value>) =
            sqlx::query_as(
                "SELECT workflow_name, workflow_version, reason_for_incompletion, output FROM workflow WHERE workflow_id = $1",
            )
            .bind(child_id)
            .fetch_one(self.shards.shard_for(child_id))
            .await
            .map_err(db_err)?;
        let reason = format!(
            "Sub workflow {name}.{version}/{child_id} failure reason: {}",
            reason.as_deref().unwrap_or("null")
        );
        sqlx::query(
            "UPDATE task SET output_data = CASE WHEN jsonb_typeof($2) = 'object' THEN $2 ELSE '{}'::jsonb END \
                 || jsonb_build_object('subWorkflowId', $3::text) WHERE task_id = $1",
        )
        .bind(task_id)
        .bind(output.unwrap_or(Value::Null))
        .bind(child_id)
        .execute(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_err)?;
        self.fail_task(workflow_id, task_id, &reason).await?;
        Ok(reason)
    }

    /// Store the output of a workflow that ended without completing.
    pub(crate) async fn store_output(&self, workflow_id: &str) -> Result<(), EngineError> {
        let workflow = self.load_workflow(workflow_id).await?;
        let Some(def) = &workflow.workflow_definition else {
            return Ok(());
        };
        let output = self.workflow_output(&workflow, def).await?;
        sqlx::query("UPDATE workflow SET output = $2 WHERE workflow_id = $1")
            .bind(workflow_id)
            .bind(&output)
            .execute(self.shards.shard_for(workflow_id))
            .await
            .map_err(|e| {
                tracing::error!(workflow_id = %workflow_id, error = %e, "DB error while storing the output of an ended workflow");
                EngineError::Database(e.to_string())
            })?;
        Ok(())
    }

    /// Mark a task as FAILED.
    pub(crate) async fn fail_task(
        &self,
        workflow_id: &str,
        task_id: &str,
        reason: &str,
    ) -> Result<(), EngineError> {
        let now = Utc::now();
        let db = self.shards.shard_for(workflow_id);
        tracing::error!(workflow_id = %workflow_id, task_id = %task_id, reason = %reason, "Marking task as FAILED");
        sqlx::query(
            "UPDATE task SET status = 'FAILED', reason_for_incompletion = $2, end_time = $3, update_time = $3 WHERE task_id = $1",
        )
        .bind(task_id)
        .bind(reason)
        .bind(now)
        .execute(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, task_id = %task_id, error = %e, "DB error while marking task FAILED");
            EngineError::Database(e.to_string())
        })?;
        Ok(())
    }

    /// When a child workflow completes, find and complete the parent's
    /// SUB_WORKFLOW task so the parent can advance.
    ///
    /// Each step is retried a few times on transient DB errors (e.g. PgBouncer
    /// `query_wait_timeout` under burst load). If retries are exhausted we fall
    /// through to the sweeper, which picks the parent up via the
    /// "stale SUB_WORKFLOW" sweep after 30s — but at high throughput we want
    /// the hot path to succeed nearly always so the sweeper stays idle.
    pub(crate) async fn try_complete_parent_sub_workflow(
        &self,
        child_workflow_id: &str,
        child_output: &Value,
    ) -> Result<(), EngineError> {
        let child_db = self.shards.shard_for(child_workflow_id);

        let mut parent_info: Option<(Option<String>, Option<String>)> = None;
        let mut last_err: Option<sqlx::Error> = None;
        for attempt in 0..3u32 {
            match sqlx::query_as(
                "SELECT parent_workflow_id, parent_workflow_task_id FROM workflow WHERE workflow_id = $1",
            )
            .bind(child_workflow_id)
            .fetch_optional(child_db)
            .await
            {
                Ok(row) => {
                    parent_info = row;
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    // Tiny back-off before retry (10ms, 30ms)
                    tokio::time::sleep(std::time::Duration::from_millis(10 * (1 + attempt as u64) * (1 + attempt as u64))).await;
                }
            }
        }
        if let Some(e) = last_err {
            tracing::error!(child_workflow_id = %child_workflow_id, error = %e, "Failed to look up parent_workflow_id for child after retries");
            return Err(EngineError::Database(e.to_string()));
        }

        if let Some((Some(parent_wf_id), Some(parent_task_id))) = parent_info {
            // Retry the parent task UPDATE — this is the most contention-prone step.
            let mut last_err: Option<EngineError> = None;
            for attempt in 0..3u32 {
                match self
                    .complete_sub_workflow_task(
                        &parent_wf_id,
                        &parent_task_id,
                        child_workflow_id,
                        child_output,
                    )
                    .await
                {
                    Ok(()) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        tokio::time::sleep(std::time::Duration::from_millis(
                            10 * (1 + attempt as u64) * (1 + attempt as u64),
                        ))
                        .await;
                    }
                }
            }
            if let Some(e) = last_err {
                return Err(e);
            }
            Box::pin(self.advance_workflow(&parent_wf_id)).await?;
        }
        Ok(())
    }

    /// End a running workflow with `terminal_status`. Its output is computed as
    /// for a completed one.
    pub(crate) async fn fail_workflow(
        &self,
        workflow_id: &str,
        reason: Option<&str>,
        terminal_status: &str,
    ) -> Result<(), EngineError> {
        self.end_workflow(workflow_id, reason, terminal_status, None)
            .await
    }

    /// Like [`Self::fail_workflow`], with a given `output`.
    pub(crate) async fn end_workflow(
        &self,
        workflow_id: &str,
        reason: Option<&str>,
        terminal_status: &str,
        output: Option<&Value>,
    ) -> Result<(), EngineError> {
        tracing::error!(
            workflow_id = %workflow_id,
            status = %terminal_status,
            reason = ?reason,
            "Failing workflow"
        );

        // 104. Saga compensation — if the workflow definition has saga_enabled,
        // run compensation tasks before marking the workflow as failed.
        {
            let db = self.shards.shard_for(workflow_id);
            if let Some(def_json) = sqlx::query_scalar::<_, Option<Value>>(
                "SELECT workflow_def FROM workflow WHERE workflow_id = $1",
            )
            .bind(workflow_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
            .flatten()
            {
                if let Ok(def) = serde_json::from_value::<WorkflowDef>(def_json) {
                    if def.saga_enabled {
                        // Fetch completed tasks for compensation
                        let completed_rows: Vec<TaskResult> = self
                            .get_workflow(workflow_id)
                            .await
                            .map(|wf| {
                                wf.tasks
                                    .into_iter()
                                    .filter(|t| t.status == TaskStatus::Completed)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Err(e) = self
                            .run_saga_compensation(workflow_id, &def, &completed_rows)
                            .await
                        {
                            tracing::error!(
                                workflow_id = %workflow_id,
                                error = %e,
                                "Saga compensation failed"
                            );
                        }
                    }
                }
            }
        }

        // Only allow known terminal statuses to prevent SQL injection
        let safe_status = match terminal_status {
            "TIMED_OUT" => "TIMED_OUT",
            "TERMINATED" => "TERMINATED",
            _ => "FAILED",
        };
        let db = self.shards.shard_for(workflow_id);
        let now = Utc::now();

        sqlx::query(
            sqlx::AssertSqlSafe(format!("UPDATE workflow SET status = '{safe_status}', end_time = $2, update_time = $2, reason_for_incompletion = $3, output = COALESCE($4, output) WHERE workflow_id = $1 AND status = 'RUNNING'")),
        )
        .bind(workflow_id)
        .bind(now)
        .bind(reason)
        .bind(output)
        .execute(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, error = %e, "DB error while setting workflow to {}", safe_status);
            EngineError::Database(e.to_string())
        })?;

        crate::metrics::record_workflow_failed();

        self.cancel_open_tasks(workflow_id, reason).await?;
        if output.is_none() {
            self.store_output(workflow_id).await?;
        }
        self.publish_agent_events(workflow_id).await;

        // If this is a child of a SUB_WORKFLOW, propagate failure to parent
        let parent_info: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT parent_workflow_id, parent_workflow_task_id FROM workflow WHERE workflow_id = $1",
        )
        .bind(workflow_id)
        .fetch_optional(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, error = %e, "Failed to look up parent for failed child workflow");
            EngineError::Database(e.to_string())
        })?;

        if let Some((Some(parent_wf_id), Some(parent_task_id))) = parent_info {
            tracing::error!(
                child_workflow_id = %workflow_id,
                parent_workflow_id = %parent_wf_id,
                parent_task_id = %parent_task_id,
                "Propagating failure from child sub-workflow to parent"
            );
            let reason = self
                .fail_sub_workflow_task(&parent_wf_id, &parent_task_id, workflow_id)
                .await?;
            if self
                .settle_optional_failure(&parent_wf_id, &parent_task_id)
                .await?
            {
                Box::pin(self.advance_workflow(&parent_wf_id)).await?;
            } else {
                let reason = task_failure(&parent_task_id, terminal_status, Some(&reason));
                Box::pin(self.fail_workflow(&parent_wf_id, Some(&reason), terminal_status)).await?;
            }
        }

        self.trigger_failure_workflow(workflow_id, reason).await?;

        // Fire failure webhook if configured
        {
            let db = self.shards.shard_for(workflow_id);
            if let Some(def_json) = sqlx::query_scalar::<_, Option<Value>>(
                "SELECT workflow_def FROM workflow WHERE workflow_id = $1",
            )
            .bind(workflow_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
            .flatten()
                && let Ok(def) = serde_json::from_value::<WorkflowDef>(def_json)
            {
                self.notify_webhooks(&def, workflow_id, terminal_status, &Value::Null);
            }
        }

        tracing::warn!(workflow_id = %workflow_id, status = %terminal_status, "Workflow terminated");
        Ok(())
    }

    /// If the workflow definition specifies a `failure_workflow`, start it.
    async fn trigger_failure_workflow(
        &self,
        failed_workflow_id: &str,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        let db = self.shards.shard_for(failed_workflow_id);

        let def_json: Option<Value> =
            sqlx::query_scalar("SELECT workflow_def FROM workflow WHERE workflow_id = $1")
                .bind(failed_workflow_id)
                .fetch_optional(db)
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?
                .flatten();

        let Some(def_json) = def_json else {
            return Ok(());
        };
        let def: WorkflowDef = match serde_json::from_value(def_json) {
            Ok(d) => d,
            Err(e) => {
                tracing::error!(workflow_id = %failed_workflow_id, error = %e, "Failed to deserialize workflow_def for failure workflow trigger");
                return Ok(());
            }
        };

        let Some(failure_wf_name) = &def.failure_workflow else {
            return Ok(());
        };
        if failure_wf_name.is_empty() {
            return Ok(());
        }

        let (wf_input, wf_tasks): (Value, Value) = {
            let wf = self.get_workflow(failed_workflow_id).await?;
            let tasks_json = serde_json::to_value(&wf.tasks).unwrap_or(Value::Array(vec![]));
            (wf.input, tasks_json)
        };

        let compensation_input = serde_json::json!({
            "failedWorkflowId": failed_workflow_id,
            "failureReason": reason.unwrap_or(""),
            "failedWorkflowInput": wf_input,
            "failedWorkflowTasks": wf_tasks,
        });

        let req = StartWorkflowRequest {
            name: failure_wf_name.clone(),
            version: 1,
            input: compensation_input,
            correlation_id: Some(failed_workflow_id.to_string()),
            priority: 0,
            task_to_domain: Default::default(),
            workflow_def: None,
            external_input_payload_storage_path: None,
            created_by: Some("system:failure-handler".to_string()),
            idempotency_key: None,
            idempotency_strategy: None,
            tags: vec![],
            parent_workflow_id: None,
            parent_workflow_task_id: None,
        };

        match self.start_workflow(&req).await {
            Ok(comp_id) => {
                tracing::info!(
                    failed_id = %failed_workflow_id,
                    compensation_id = %comp_id,
                    failure_workflow = %failure_wf_name,
                    "Failure/compensation workflow started"
                );
            }
            Err(e) => {
                tracing::error!(
                    failed_id = %failed_workflow_id,
                    failure_workflow = %failure_wf_name,
                    error = %e,
                    "Failed to start failure/compensation workflow"
                );
            }
        }

        Ok(())
    }

    /// Fire a webhook (POST) for workflow lifecycle events.
    /// Runs in a detached task so it never blocks the main workflow path.
    pub(crate) fn fire_webhook(url: String, payload: Value) {
        tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap_or_default();
            match client.post(&url).json(&payload).send().await {
                Ok(resp) => {
                    tracing::info!(url = %url, status = %resp.status(), "Webhook delivered");
                }
                Err(e) => {
                    tracing::error!(url = %url, error = %e, "Webhook delivery failed");
                }
            }
        });
    }

    /// Notify configured webhooks on workflow completion or failure.
    pub(crate) fn notify_webhooks(
        &self,
        def: &WorkflowDef,
        workflow_id: &str,
        status: &str,
        output: &Value,
    ) {
        let payload = serde_json::json!({
            "workflowId": workflow_id,
            "workflowName": def.name,
            "status": status,
            "output": output,
        });

        match status {
            "COMPLETED" => {
                if let Some(url) = &def.on_complete_webhook
                    && !url.is_empty()
                {
                    Self::fire_webhook(url.clone(), payload);
                }
            }
            "FAILED" | "TIMED_OUT" => {
                if let Some(url) = &def.on_failure_webhook
                    && !url.is_empty()
                {
                    Self::fire_webhook(url.clone(), payload);
                }
            }
            _ => {}
        }
    }
}

fn effective_join_task_def(def: &WorkflowTask, task: &TaskResult) -> WorkflowTask {
    let mut effective = def.clone();
    if effective.join_on.is_empty()
        && let Some(runtime_join_on) = runtime_join_on_refs(&task.input_data)
    {
        effective.join_on = runtime_join_on;
    }
    effective
}

pub(crate) fn runtime_join_on_refs(input: &Value) -> Option<Vec<String>> {
    let refs: Vec<String> = input
        .get("joinOn")
        .or_else(|| input.get("__dynamicJoinOn"))
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|v| v.as_str().map(str::trim))
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    (!refs.is_empty()).then_some(refs)
}

#[cfg(test)]
mod dynamic_join_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn runtime_join_on_overrides_empty_static_join() {
        let def = WorkflowTask {
            task_type: "JOIN".to_string(),
            ..Default::default()
        };
        let task = TaskResult {
            task_id: "join-id".to_string(),
            workflow_instance_id: "wf-id".to_string(),
            task_type: "JOIN".to_string(),
            task_def_name: "join".to_string(),
            reference_task_name: "join".to_string(),
            status: TaskStatus::InProgress,
            input_data: json!({ "joinOn": ["a", "b"] }),
            output_data: json!({}),
            reason_for_incompletion: None,
            scheduled_time: None,
            start_time: None,
            end_time: None,
            update_time: None,
            poll_count: 0,
            worker_id: None,
            seq: 0,
            retry_count: 0,
            callback_after_seconds: 0,
            logs: vec![],
            external_input_payload_storage_path: None,
            external_output_payload_storage_path: None,
            correlation_id: None,
            start_delay_in_seconds: None,
            retried_task_id: None,
            retried: false,
            executed: false,
            callback_from_worker: false,
            response_timeout_seconds: None,
            workflow_type: None,
            domain: None,
            rate_limit_per_frequency: None,
            rate_limit_frequency_in_seconds: None,
            workflow_priority: None,
            execution_name_space: None,
            isolation_group_id: None,
            iteration: None,
            sub_workflow_id: None,
            subworkflow_changed: false,
            first_start_time: None,
            parent_task_id: None,
            loop_over_task: false,
            queue_wait_time: None,
            workflow_task: None,
            task_definition: None,
            last_heartbeat_time: None,
        };

        let effective = effective_join_task_def(&def, &task);

        assert_eq!(effective.join_on, vec!["a".to_string(), "b".to_string()]);
    }
}
