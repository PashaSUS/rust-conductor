use std::collections::HashMap;

use chrono::Utc;
use serde_json::Value;
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;
use super::expression::{
    add_loop_aliases, evaluate_condition_tree, evaluate_loop_condition, is_simple_loop_condition,
    loop_body, loop_iteration, resolve_value, strip_iteration,
};
use super::script;
use crate::models::*;

/// Stops a loop whose condition never becomes false.
const MAX_LOOP_ITERATIONS: usize = 10_000;

impl WorkflowEngine {
    /// Create a task record in the DB. Returns `(task_id, is_new)`.
    /// `is_new` is `true` when the row was freshly inserted, `false` when a
    /// non-terminal task with the same (workflow_id, reference_task_name) already
    /// existed. The unique partial index `idx_task_unique_ref` is the ultimate
    /// guard; the SELECT-first path is just an optimistic fast check.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn insert_task_record(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
        status: &str,
        output: &Value,
        sub_workflow_id: Option<&str>,
    ) -> Result<(String, bool), EngineError> {
        let db = self.shards.shard_for(workflow_id);

        // Fast-path dedup: check if a non-terminal task already exists
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT task_id FROM task WHERE workflow_instance_id = $1 AND reference_task_name = $2 AND status NOT IN ('FAILED', 'TIMED_OUT', 'CANCELED') LIMIT 1",
        )
        .bind(workflow_id)
        .bind(&task_def.task_reference_name)
        .fetch_optional(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, ref_name = %task_def.task_reference_name, error = %e, "DB error during task dedup check");
            EngineError::Database(e.to_string())
        })?;

        if let Some(existing_id) = existing {
            tracing::debug!(
                task_id = %existing_id,
                ref_name = %task_def.task_reference_name,
                "Task already exists, skipping duplicate creation"
            );
            return Ok((existing_id, false));
        }

        let task_id = Uuid::new_v4().to_string();
        let now = Utc::now();

        let task_input = if task_def.input_parameters.is_empty() {
            input.clone()
        } else {
            let raw = serde_json::to_value(&task_def.input_parameters)
                .unwrap_or_else(|_| Value::Object(Default::default()));
            let raw_str = raw.to_string();
            if raw_str.contains("${") {
                let task_outputs = self.task_outputs(workflow_id).await?;
                resolve_value(&raw, input, &task_outputs, workflow_id)
            } else {
                raw
            }
        };

        let is_terminal = matches!(status, "COMPLETED" | "SKIPPED" | "COMPLETED_WITH_ERRORS");
        let is_scheduled = status == "SCHEDULED";

        let result = sqlx::query(
            "INSERT INTO task (task_id, workflow_instance_id, task_type, task_def_name, reference_task_name, status, input_data, output_data, scheduled_time, start_time, end_time, update_time, seq, sub_workflow_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, CASE WHEN $13 THEN NULL ELSE $9 END, CASE WHEN $10 THEN $9 ELSE NULL END, $9, $11, $12)",
        )
        .bind(&task_id)
        .bind(workflow_id)
        .bind(&task_def.task_type)
        .bind(&task_def.name)
        .bind(&task_def.task_reference_name)
        .bind(status)
        .bind(&task_input)
        .bind(output)
        .bind(now)
        .bind(is_terminal)
        .bind(seq)
        .bind(sub_workflow_id)
        .bind(is_scheduled)
        .execute(db)
        .await;

        match result {
            Ok(_) => {
                tracing::debug!(
                    task_id = %task_id,
                    task_type = %task_def.task_type,
                    ref_name = %task_def.task_reference_name,
                    status = %status,
                    "Task record created"
                );
                Ok((task_id, true))
            }
            Err(e) => {
                let err_str = e.to_string();
                if err_str.contains("idx_task_unique_ref")
                    || err_str.contains("duplicate key")
                    || err_str.contains("unique constraint")
                {
                    tracing::error!(
                        workflow_id = %workflow_id,
                        ref_name = %task_def.task_reference_name,
                        "Task insert race condition detected, resolving duplicate"
                    );
                    let id: String = sqlx::query_scalar(
                        "SELECT task_id FROM task WHERE workflow_instance_id = $1 AND reference_task_name = $2 AND status NOT IN ('FAILED', 'TIMED_OUT', 'CANCELED') LIMIT 1",
                    )
                    .bind(workflow_id)
                    .bind(&task_def.task_reference_name)
                    .fetch_one(db)
                    .await
                    .map_err(|e2| {
                        tracing::error!(workflow_id = %workflow_id, ref_name = %task_def.task_reference_name, error = %e2, "Failed to fetch winner task_id after insert race");
                        EngineError::Database(e2.to_string())
                    })?;

                    tracing::debug!(
                        task_id = %id,
                        ref_name = %task_def.task_reference_name,
                        "Task race resolved — returning winner's id"
                    );
                    Ok((id, false))
                } else {
                    tracing::error!(
                        workflow_id = %workflow_id,
                        ref_name = %task_def.task_reference_name,
                        task_type = %task_def.task_type,
                        error = %err_str,
                        "Failed to insert task record"
                    );
                    Err(EngineError::Database(err_str))
                }
            }
        }
    }

    /// FORK_JOIN / FORK — auto-complete the fork task, then schedule the first
    /// task of every parallel branch concurrently.
    pub(crate) async fn handle_fork_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let fork_output = serde_json::json!({ "forkedBranches": task_def.fork_tasks.len() });
        let (_task_id, is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                input,
                seq,
                "COMPLETED",
                &fork_output,
                None,
            )
            .await?;

        if !is_new {
            return Ok(());
        }

        // Schedule all fork branches concurrently
        let branch_futs: Vec<_> = task_def
            .fork_tasks
            .iter()
            .enumerate()
            .filter(|(_, branch)| !branch.is_empty())
            .map(|(branch_idx, branch)| {
                let branch_seq = seq + 1 + branch_idx as i32;
                Box::pin(self.schedule_tasks(workflow_id, branch, input, branch_seq))
            })
            .collect();

        let results = futures::future::join_all(branch_futs).await;
        for result in results {
            result?;
        }

        tracing::info!(
            workflow_id = %workflow_id,
            branches = task_def.fork_tasks.len(),
            "FORK scheduled – {} parallel branches",
            task_def.fork_tasks.len()
        );
        Ok(())
    }

    /// JOIN — create the task as IN_PROGRESS, then immediately check whether
    /// all prerequisite tasks are already done.
    pub(crate) async fn handle_join_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let (task_id, _is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                input,
                seq,
                "IN_PROGRESS",
                &Value::Object(Default::default()),
                None,
            )
            .await?;

        if task_def.join_on.is_empty() {
            tracing::error!(
                workflow_id = %workflow_id,
                ref_name = %task_def.task_reference_name,
                "JOIN task has empty join_on list, auto-completing"
            );
        }

        if self.check_join_prerequisites(workflow_id, task_def).await? {
            self.complete_task_by_id(workflow_id, &task_id).await?;
            tracing::info!(workflow_id = %workflow_id, "JOIN auto-completed — all branches done");
        }
        Ok(())
    }

    /// Returns true when every reference in `join_on` has a terminal status.
    pub(crate) async fn check_join_prerequisites(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
    ) -> Result<bool, EngineError> {
        if task_def.join_on.is_empty() {
            return Ok(true);
        }
        let db = self.shards.shard_for(workflow_id);
        for ref_name in &task_def.join_on {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM task WHERE workflow_instance_id = $1 AND reference_task_name = $2 ORDER BY seq DESC, retry_count DESC LIMIT 1",
            )
            .bind(workflow_id)
            .bind(ref_name)
            .fetch_optional(db)
            .await
            .map_err(|e| {
                tracing::error!(workflow_id = %workflow_id, join_ref = %ref_name, error = %e, "DB error checking join prerequisite");
                EngineError::Database(e.to_string())
            })?;

            match status.as_deref() {
                Some("COMPLETED") | Some("SKIPPED") | Some("COMPLETED_WITH_ERRORS") => continue,
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Record a task whose input is already resolved. [`Self::insert_task_record`]
    /// would resolve the definition's `inputParameters` a second time.
    async fn insert_resolved_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        task_input: &Value,
        seq: i32,
        status: &str,
        output: &Value,
    ) -> Result<(String, bool), EngineError> {
        let mut def = task_def.clone();
        def.input_parameters.clear();
        self.insert_task_record(workflow_id, &def, task_input, seq, status, output, None)
            .await
    }

    /// Record a system task that could not be evaluated, so that the workflow
    /// fails, or continues past it when it is optional.
    async fn insert_failed_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        task_input: &Value,
        seq: i32,
        reason: &str,
    ) -> Result<(), EngineError> {
        let output = serde_json::json!({ "error": reason });
        let (task_id, is_new) = self
            .insert_resolved_task(workflow_id, task_def, task_input, seq, "FAILED", &output)
            .await?;
        if is_new {
            self.fail_task(workflow_id, &task_id, reason).await?;
        }
        Ok(())
    }

    /// DECISION / SWITCH — auto-complete with the selected branch, then
    /// schedule the first task of that branch.
    pub(crate) async fn handle_decision_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        parent_tasks: &[WorkflowTask],
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;
        let case_value = match self.evaluate_case_value(task_def, &task_input, input).await {
            Ok(value) => value,
            Err(reason) => {
                return self
                    .insert_failed_task(workflow_id, task_def, &task_input, seq, &reason)
                    .await;
            }
        };
        // `selectedBranch` is what this engine reads; the others are Conductor's.
        let output = serde_json::json!({
            "selectedBranch": &case_value,
            "selectedCase": &case_value,
            "evaluationResult": [&case_value],
        });

        let (_task_id, is_new) = self
            .insert_resolved_task(
                workflow_id,
                task_def,
                &task_input,
                seq,
                "COMPLETED",
                &output,
            )
            .await?;

        if !is_new {
            return Ok(());
        }

        let branch = task_def
            .decision_cases
            .get(&case_value)
            .unwrap_or(&task_def.default_case);

        if !branch.is_empty() {
            Box::pin(self.schedule_tasks(workflow_id, branch, input, seq + 1)).await?;
        } else if parent_tasks.len() > 1 {
            Box::pin(self.schedule_tasks(workflow_id, &parent_tasks[1..], input, seq + 1)).await?;
        }

        tracing::info!(
            workflow_id = %workflow_id,
            selected = %case_value,
            "DECISION evaluated"
        );
        Ok(())
    }

    /// The case a DECISION or SWITCH selects.
    async fn evaluate_case_value(
        &self,
        task_def: &WorkflowTask,
        task_input: &Value,
        workflow_input: &Value,
    ) -> Result<String, String> {
        let text = |val: &Value| match val {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };

        // 106: Composite condition tree takes precedence when present
        if let Some(tree) = &task_def.condition_tree {
            return Ok(evaluate_condition_tree(tree, workflow_input).to_string());
        }

        if let Some(expression) = &task_def.expression {
            return match task_def.evaluator_type.as_deref().unwrap_or("value-param") {
                "value-param" => Ok(task_input.get(expression).map_or("null".into(), text)),
                "javascript" | "graaljs" => script::evaluate(expression, task_input)
                    .await
                    .map(|v| text(&v)),
                other => Err(format!("No evaluator registered for type: {other}")),
            };
        }

        if let Some(param) = &task_def.case_value_param
            && let Some(val) = task_input.get(param).or_else(|| workflow_input.get(param))
        {
            return Ok(text(val));
        }
        if let Some(expression) = &task_def.case_expression {
            if let Some(val) = task_input
                .get(expression)
                .or_else(|| workflow_input.get(expression))
            {
                return Ok(text(val));
            }
            return script::evaluate(expression, task_input)
                .await
                .map(|v| text(&v));
        }
        Ok(String::new())
    }

    /// SUB_WORKFLOW — create the task as IN_PROGRESS first, then start a child
    /// workflow only if we won the creation race.
    /// Enforces max-depth limiting to prevent infinite recursion.
    pub(crate) async fn handle_sub_workflow_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        // Check sub-workflow depth to prevent infinite recursion (max 10 levels)
        const MAX_SUB_WORKFLOW_DEPTH: u32 = 10;
        let depth = self.get_sub_workflow_depth(workflow_id).await?;
        if depth >= MAX_SUB_WORKFLOW_DEPTH {
            tracing::error!(
                workflow_id = %workflow_id,
                depth = depth,
                max_depth = MAX_SUB_WORKFLOW_DEPTH,
                "Sub-workflow max depth exceeded"
            );
            return Err(EngineError::InvalidState(format!(
                "Sub-workflow max depth ({MAX_SUB_WORKFLOW_DEPTH}) exceeded at depth {depth}"
            )));
        }

        let params = task_def.sub_workflow_param.as_ref().ok_or_else(|| {
            tracing::error!(
                workflow_id = %workflow_id,
                ref_name = %task_def.task_reference_name,
                "SUB_WORKFLOW task missing sub_workflow_param"
            );
            EngineError::InvalidState("SUB_WORKFLOW task missing sub_workflow_param".into())
        })?;

        let (task_id, is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                input,
                seq,
                "IN_PROGRESS",
                &Value::Object(Default::default()),
                None,
            )
            .await?;

        if !is_new {
            tracing::debug!(
                workflow_id = %workflow_id,
                ref_name = %task_def.task_reference_name,
                "SUB_WORKFLOW task already exists, skipping duplicate"
            );
            return Ok(());
        }

        // CRITICAL: parent linkage must be set ATOMICALLY with the child
        // workflow INSERT. If we started the child first and UPDATEd
        // parent_workflow_id afterwards, at high worker concurrency the child
        // could complete before the UPDATE landed, and its completion handler
        // would observe parent_workflow_id=NULL and silently skip notifying
        // the parent — the parent's SUB_WORKFLOW task would then stay
        // IN_PROGRESS until the sweep timed it out.
        let child_req = StartWorkflowRequest {
            name: params.name.clone(),
            version: params.version.unwrap_or(1),
            input: input.clone(),
            correlation_id: None,
            priority: 0,
            task_to_domain: Default::default(),
            workflow_def: None,
            external_input_payload_storage_path: None,
            created_by: None,
            idempotency_key: None,
            idempotency_strategy: None,
            tags: vec![],
            parent_workflow_id: Some(workflow_id.to_string()),
            parent_workflow_task_id: Some(task_id.clone()),
        };
        let child_id = self.start_workflow(&child_req).await?;

        // Update the parent's task with the child's id (on parent's shard).
        let parent_db = self.shards.shard_for(workflow_id);
        if let Err(e) =
            // A child made of system tasks may already have completed this task.
            sqlx::query("UPDATE task SET sub_workflow_id = $2, output_data = CASE WHEN status = 'IN_PROGRESS' THEN $3 ELSE output_data END WHERE task_id = $1")
                .bind(&task_id)
                .bind(&child_id)
                .bind(serde_json::json!({ "subWorkflowId": &child_id }))
                .execute(parent_db)
                .await
        {
            tracing::error!(task_id = %task_id, child_id = %child_id, error = %e, "Failed to link parent task→child, failing sub-workflow task");
            self.fail_task(
                workflow_id,
                &task_id,
                &format!("Failed to set sub_workflow_id on parent task: {e}"),
            )
            .await?;
            return Err(EngineError::Database(e.to_string()));
        }

        tracing::info!(
            workflow_id = %workflow_id,
            child_id = %child_id,
            "SUB_WORKFLOW started"
        );
        Ok(())
    }

    /// Worker / simple task — insert a SCHEDULED record and push to Redis.
    pub(crate) async fn create_and_queue_worker_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let (task_id, is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                input,
                seq,
                "SCHEDULED",
                &Value::Object(Default::default()),
                None,
            )
            .await?;

        // Resolve domain from workflow's task_to_domain map. Netflix Conductor
        // keys this map by task type/name and supports "*"; keep reference-name
        // fallback for older rust-conductor callers.
        let domain = self
            .lookup_task_domain(workflow_id, &task_def.name, &task_def.task_reference_name)
            .await;
        let queue_name = super::queue_name_for(&task_def.name, domain.as_deref());

        // Persist resolved domain on the task row so subsequent re-enqueues
        // (sweeper, resume, poll retry) route to the same queue.
        if is_new && domain.is_some() {
            let db = self.shards.shard_for(workflow_id);
            let _ = sqlx::query("UPDATE task SET domain = $2 WHERE task_id = $1")
                .bind(&task_id)
                .bind(domain.as_deref())
                .execute(db)
                .await;
        }

        // Inject env_vars from task definition into the task row
        if is_new
            && let Ok(td) = self.get_task_def(&task_def.name).await
            && let Some(env) = &td.env_vars
        {
            let db = self.shards.shard_for(workflow_id);
            let _ = sqlx::query("UPDATE task SET env_vars = $2 WHERE task_id = $1")
                .bind(&task_id)
                .bind(env)
                .execute(db)
                .await;
        }

        if is_new {
            self.set_task_routing(&task_id, workflow_id).await?;
            self.queue
                .enqueue(&queue_name, &task_id)
                .await
                .map_err(|e| {
                    tracing::error!(
                        workflow_id = %workflow_id,
                        task_id = %task_id,
                        error = %e,
                        "Kafka enqueue failed for worker task"
                    );
                    EngineError::Redis(e)
                })?;
        } else {
            // Task already exists — if it's still SCHEDULED, re-enqueue it
            // because the original Kafka push may have been lost.
            let db = self.shards.shard_for(workflow_id);
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM task WHERE task_id = $1 AND enqueue_at IS NULL",
            )
            .bind(&task_id)
            .fetch_optional(db)
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;

            if status.as_deref() == Some("SCHEDULED") {
                tracing::warn!(
                    workflow_id = %workflow_id,
                    task_id = %task_id,
                    "Re-enqueuing existing SCHEDULED task (possible lost enqueue)"
                );
                self.set_task_routing(&task_id, workflow_id).await?;
                self.queue
                    .enqueue(&queue_name, &task_id)
                    .await
                    .map_err(|e| {
                        tracing::error!(
                            workflow_id = %workflow_id,
                            task_id = %task_id,
                            error = %e,
                            "Kafka re-enqueue failed for existing SCHEDULED task"
                        );
                        EngineError::Redis(e)
                    })?;
            }
        }
        Ok(())
    }

    /// Look up the domain mapped for a task in the workflow's `task_to_domain`
    /// map. Netflix Conductor checks task type/name first, supports a global
    /// `*`, and treats comma-separated values as ordered fallback domains.
    pub(crate) async fn lookup_task_domain(
        &self,
        workflow_id: &str,
        task_name: &str,
        task_reference_name: &str,
    ) -> Option<String> {
        let db = self.shards.shard_for(workflow_id);
        let row: Option<(Option<Value>,)> =
            sqlx::query_as("SELECT task_to_domain FROM workflow WHERE workflow_id = $1")
                .bind(workflow_id)
                .fetch_optional(db)
                .await
                .ok()
                .flatten();
        let map = row.and_then(|(v,)| v)?;
        let v = map
            .get(task_name)
            .or_else(|| map.get(task_reference_name))
            .or_else(|| map.get("*"))?;
        select_task_domain(v.as_str()?)
    }

    /// Mark an existing task as COMPLETED by its task_id.
    pub(crate) async fn complete_task_by_id(
        &self,
        workflow_id: &str,
        task_id: &str,
    ) -> Result<(), EngineError> {
        let now = Utc::now();
        let db = self.shards.shard_for(workflow_id);
        sqlx::query(
            "UPDATE task SET status = 'COMPLETED', end_time = $2, update_time = $2 WHERE task_id = $1 AND status NOT IN ('COMPLETED', 'SKIPPED', 'COMPLETED_WITH_ERRORS', 'FAILED', 'TIMED_OUT', 'CANCELED')",
        )
        .bind(task_id)
        .bind(now)
        .execute(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, task_id = %task_id, error = %e, "DB error while completing task by ID");
            EngineError::Database(e.to_string())
        })?;
        Ok(())
    }

    // ── TERMINATE ────────────────────────────────────────────────────────

    /// TERMINATE — immediately end the workflow with a given status.
    /// Input parameters:
    ///   terminationStatus: "COMPLETED" | "FAILED" (default "FAILED")
    ///   terminationReason: optional string
    ///   workflowOutput: optional JSON value to set as workflow output
    pub(crate) async fn handle_terminate_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        let term_status = task_input
            .get("terminationStatus")
            .and_then(|v| v.as_str())
            .unwrap_or("FAILED");

        let reason = task_input
            .get("terminationReason")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let wf_output = task_input
            .get("workflowOutput")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));

        let output = serde_json::json!({
            "terminationStatus": term_status,
            "terminationReason": &reason,
        });

        let (_task_id, _is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &task_input,
                seq,
                "COMPLETED",
                &output,
                None,
            )
            .await?;

        let db = self.shards.shard_for(workflow_id);
        let now = Utc::now();

        if term_status == "COMPLETED" {
            sqlx::query(
                "UPDATE workflow SET status = 'COMPLETED', end_time = $2, update_time = $2, output = $3, reason_for_incompletion = $4 WHERE workflow_id = $1 AND status = 'RUNNING'",
            )
            .bind(workflow_id)
            .bind(now)
            .bind(&wf_output)
            .bind(if reason.is_empty() { None } else { Some(&reason) })
            .execute(db)
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;

            tracing::info!(workflow_id = %workflow_id, "TERMINATE task — workflow completed");
        } else {
            self.fail_workflow(workflow_id, Some(&reason), "FAILED")
                .await?;
            tracing::info!(workflow_id = %workflow_id, reason = %reason, "TERMINATE task — workflow failed");
        }

        Ok(())
    }

    // ── SET_VARIABLE ─────────────────────────────────────────────────────

    /// SET_VARIABLE — merge input parameters into the workflow's `variables`
    /// JSON column, then auto-complete.
    pub(crate) async fn handle_set_variable_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;
        let db = self.shards.shard_for(workflow_id);

        // Read current variables
        let current: Value = sqlx::query_scalar(
            "SELECT COALESCE(variables, '{}') FROM workflow WHERE workflow_id = $1",
        )
        .bind(workflow_id)
        .fetch_one(db)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        // Merge
        let mut vars = match current {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        if let Value::Object(new_vars) = &task_input {
            for (k, v) in new_vars {
                vars.insert(k.clone(), v.clone());
            }
        }
        let merged = Value::Object(vars.clone());

        // Write back
        sqlx::query(
            "UPDATE workflow SET variables = $2, update_time = NOW() WHERE workflow_id = $1",
        )
        .bind(workflow_id)
        .bind(&merged)
        .execute(db)
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;

        // Auto-complete the task with the merged variables as output
        let (_task_id, _is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &task_input,
                seq,
                "COMPLETED",
                &merged,
                None,
            )
            .await?;

        tracing::info!(workflow_id = %workflow_id, keys = ?vars.keys().collect::<Vec<_>>(), "SET_VARIABLE completed");
        Ok(())
    }

    // ── HTTP ─────────────────────────────────────────────────────────────

    /// HTTP — execute an HTTP request inline. Returns the task id.
    /// Input parameters:
    ///   http_request: { uri, method, headers, body, connectionTimeOut, readTimeOut }
    pub(crate) async fn handle_http_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<String, EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        let (task_id, is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &task_input,
                seq,
                "IN_PROGRESS",
                &Value::Object(Default::default()),
                None,
            )
            .await?;

        if !is_new {
            return Ok(task_id);
        }

        self.execute_http_task(workflow_id, &task_id, &task_input)
            .await?;
        Ok(task_id)
    }

    /// Send the request of an IN_PROGRESS HTTP task and record the result on it.
    pub(crate) async fn execute_http_task(
        &self,
        workflow_id: &str,
        task_id: &str,
        task_input: &Value,
    ) -> Result<(), EngineError> {
        let http_req = task_input
            .get("http_request")
            .cloned()
            .unwrap_or_else(|| task_input.clone());

        let uri = http_req.get("uri").and_then(|v| v.as_str()).unwrap_or("");

        if uri.is_empty() {
            return self
                .fail_task(
                    workflow_id,
                    task_id,
                    "HTTP task missing 'uri' in http_request",
                )
                .await;
        }

        let method = http_req
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_uppercase();

        let timeout_ms = http_req
            .get("connectionTimeOut")
            .or_else(|| http_req.get("readTimeOut"))
            .and_then(|v| v.as_u64())
            .unwrap_or(30_000);

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(timeout_ms))
            .build()
            .map_err(|e| {
                tracing::error!(workflow_id = %workflow_id, error = %e, "Failed to build HTTP client");
                EngineError::InvalidState(format!("HTTP client build error: {e}"))
            })?;

        let mut req_builder = match method.as_str() {
            "POST" => client.post(uri),
            "PUT" => client.put(uri),
            "DELETE" => client.delete(uri),
            "PATCH" => client.patch(uri),
            "HEAD" => client.head(uri),
            _ => client.get(uri),
        };

        // Apply headers
        if let Some(Value::Object(headers)) = http_req.get("headers") {
            for (k, v) in headers {
                let header_val = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                req_builder = req_builder.header(k.as_str(), header_val);
            }
        }

        // Apply body
        if let Some(body) = http_req.get("body") {
            match body {
                Value::String(s) => {
                    req_builder = req_builder.body(s.clone());
                }
                other => {
                    req_builder = req_builder.json(other);
                }
            }
        }

        let (task_status, output, reason) = match req_builder.send().await {
            Ok(response) => {
                let status_code = response.status().as_u16();
                let resp_headers: HashMap<String, String> = response
                    .headers()
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                    .collect();
                let resp_body: Value = response.json().await.unwrap_or(Value::Null);

                let output = serde_json::json!({
                    "response": {
                        "statusCode": status_code,
                        "headers": resp_headers,
                        "body": resp_body,
                    }
                });

                if (200..400).contains(&status_code) {
                    tracing::info!(workflow_id = %workflow_id, status_code = status_code, uri = %uri, "HTTP task completed");
                    ("COMPLETED", output, None)
                } else {
                    tracing::warn!(workflow_id = %workflow_id, status_code = status_code, uri = %uri, "HTTP task failed with non-2xx/3xx status");
                    (
                        "FAILED",
                        output,
                        Some(format!("HTTP request returned status {status_code}")),
                    )
                }
            }
            Err(e) => {
                tracing::error!(workflow_id = %workflow_id, uri = %uri, error = %e, "HTTP task request failed");
                (
                    "FAILED",
                    Value::Object(Default::default()),
                    Some(format!("HTTP request failed: {e}")),
                )
            }
        };

        // The task may have been canceled or timed out while the request ran.
        sqlx::query(
            "UPDATE task SET status = $2, output_data = $3, reason_for_incompletion = $4, end_time = NOW(), update_time = NOW() \
             WHERE task_id = $1 AND status = 'IN_PROGRESS'",
        )
        .bind(task_id)
        .bind(task_status)
        .bind(&output)
        .bind(&reason)
        .execute(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;
        Ok(())
    }

    // ── WAIT ─────────────────────────────────────────────────────────────

    /// WAIT — create task in IN_PROGRESS. The task stays in-progress until
    /// an external signal completes it (via the complete-task API) or the
    /// sweeper times it out.
    /// Input parameters (optional):
    ///   duration: e.g. "10s", "5m", "1h" — auto-complete after duration (future: sweeper)
    pub(crate) async fn handle_wait_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        let (_task_id, _is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &task_input,
                seq,
                "IN_PROGRESS",
                &Value::Object(Default::default()),
                None,
            )
            .await?;

        tracing::info!(workflow_id = %workflow_id, ref_name = %task_def.task_reference_name, "WAIT task created — awaiting external signal");
        Ok(())
    }

    // ── DO_WHILE ─────────────────────────────────────────────────────────

    /// DO_WHILE — run `loop_over` once, then again while `loop_condition` holds.
    /// Schedules the first iteration; the workflow's advances run the body and
    /// call [`Self::finish_loop_iteration`]. The task's output holds the current
    /// `iteration` and, by iteration number, the outputs of the body tasks.
    pub(crate) async fn handle_do_while_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        if task_def.loop_over.is_empty() {
            tracing::warn!(workflow_id = %workflow_id, "DO_WHILE has empty loop_over, auto-completing");
        }
        let (status, iteration) = if task_def.loop_over.is_empty() {
            ("COMPLETED", 0)
        } else {
            ("IN_PROGRESS", 1)
        };
        let output = serde_json::json!({ "iteration": iteration });
        let (_task_id, is_new) = self
            .insert_resolved_task(workflow_id, task_def, &task_input, seq, status, &output)
            .await?;

        if is_new && iteration == 1 {
            let body = loop_body(task_def, 1);
            Box::pin(self.schedule_tasks(workflow_id, &body, input, seq + 1)).await?;
        }
        Ok(())
    }

    /// Called when every body task of the current iteration is finished: moves
    /// `task` to the next iteration, whose body the caller then schedules, or
    /// ends the loop.
    pub(crate) async fn finish_loop_iteration(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        task: &TaskResult,
        input: &Value,
    ) -> Result<(), EngineError> {
        let db = self.shards.shard_for(workflow_id);
        let iteration = loop_iteration(&task.output_data);
        let outputs = self.task_outputs(workflow_id).await?;

        let suffix = format!("__{iteration}");
        let body = loop_body(task_def, iteration);
        let body_outputs: serde_json::Map<String, Value> =
            super::advanced::collect_all_tasks(&body)
                .into_iter()
                .filter_map(|t| {
                    let output = outputs.get(&t.task_reference_name)?;
                    let name = t.task_reference_name.strip_suffix(&suffix)?;
                    Some((name.to_string(), output.clone()))
                })
                .collect();
        let mut output = task.output_data.as_object().cloned().unwrap_or_default();
        output.insert(iteration.to_string(), Value::Object(body_outputs.clone()));
        output.insert("iteration".into(), iteration.into());

        let should_continue = match task_def.loop_condition.as_deref() {
            None => Ok(false),
            Some(condition) if is_simple_loop_condition(condition) => {
                let last = body
                    .last()
                    .and_then(|t| outputs.get(&t.task_reference_name))
                    .unwrap_or(&Value::Null);
                Ok(evaluate_loop_condition(condition, last, iteration))
            }
            Some(condition) => {
                // Resolved again, as parameters may refer to body tasks
                let mut script_input = self
                    .resolve_task_input(workflow_id, task_def, input)
                    .await?
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                script_input.extend(body_outputs);
                let mut name = Some(task_def.task_reference_name.as_str());
                while let Some(loop_name) = name {
                    script_input.insert(loop_name.to_string(), Value::Object(output.clone()));
                    name = strip_iteration(loop_name);
                }
                script::evaluate(condition, &Value::Object(script_input))
                    .await
                    .map(|result| script::is_true(&result))
                    .map_err(|e| format!("Unable to evaluate condition {condition}: {e}"))
            }
        };
        let should_continue = match should_continue {
            Ok(true) if iteration >= MAX_LOOP_ITERATIONS => Err(format!(
                "DO_WHILE exceeded max iterations ({MAX_LOOP_ITERATIONS})"
            )),
            other => other,
        };

        let status = match &should_continue {
            Ok(true) => {
                output.insert("iteration".into(), (iteration + 1).into());
                "IN_PROGRESS"
            }
            Ok(false) => "COMPLETED",
            Err(_) => "FAILED",
        };
        sqlx::query(
            "UPDATE task SET status = $2, output_data = $3, reason_for_incompletion = $4, update_time = NOW(), \
                 end_time = CASE WHEN $2 = 'IN_PROGRESS' THEN NULL ELSE NOW() END \
             WHERE task_id = $1 AND status = 'IN_PROGRESS' \
             AND COALESCE((output_data->>'iteration')::bigint, 1) = $5",
        )
        .bind(&task.task_id)
        .bind(status)
        .bind(Value::Object(output))
        .bind(should_continue.err())
        .bind(iteration as i64)
        .execute(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, task_id = %task.task_id, error = %e, "DB error while finishing a DO_WHILE iteration");
            EngineError::Database(e.to_string())
        })?;
        tracing::debug!(workflow_id = %workflow_id, iteration, status, "DO_WHILE iteration finished");
        Ok(())
    }

    // ── EVENT ────────────────────────────────────────────────────────────

    /// EVENT — publish an event to the configured sink, then auto-complete.
    /// Input parameters:
    ///   The task's `sink` field specifies the Kafka topic.
    ///   All input_parameters become the event payload.
    pub(crate) async fn handle_event_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        let sink = task_def.sink.as_deref().unwrap_or("conductor_events");

        let event_payload = serde_json::json!({
            "workflowId": workflow_id,
            "taskRefName": &task_def.task_reference_name,
            "sink": sink,
            "payload": &task_input,
        });

        // Publish to Kafka
        let payload_str =
            serde_json::to_string(&event_payload).unwrap_or_else(|_| "{}".to_string());

        match self.queue.produce(sink, &payload_str).await {
            Ok(()) => {
                let output = serde_json::json!({ "event": { "sink": sink, "published": true } });
                let (_task_id, _is_new) = self
                    .insert_task_record(
                        workflow_id,
                        task_def,
                        &task_input,
                        seq,
                        "COMPLETED",
                        &output,
                        None,
                    )
                    .await?;
                tracing::info!(workflow_id = %workflow_id, sink = %sink, "EVENT task published and completed");
            }
            Err(e) => {
                let output = serde_json::json!({ "event": { "sink": sink, "published": false, "error": e } });
                let (task_id, _) = self
                    .insert_task_record(
                        workflow_id,
                        task_def,
                        &task_input,
                        seq,
                        "FAILED",
                        &output,
                        None,
                    )
                    .await?;
                tracing::error!(workflow_id = %workflow_id, sink = %sink, error = %e, "EVENT task Kafka publish failed");
                let _ = self
                    .fail_task(workflow_id, &task_id, &format!("Event publish failed: {e}"))
                    .await;
            }
        }

        Ok(())
    }

    // ── DYNAMIC ───────────────────────────────────────────────────────

    /// DYNAMIC — resolve the actual task type at runtime from input parameters.
    /// The `dynamic_task_name_param` field names the input parameter whose
    /// resolved value is the task type to dispatch (e.g. "taskToExecute").
    pub(crate) async fn handle_dynamic_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let param_name = task_def
            .dynamic_task_name_param
            .as_deref()
            .unwrap_or("dynamicTaskName");

        // Resolve inputParameters first so we can read the dynamic task name
        let resolved_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        let resolved_task_name = resolved_input
            .get(param_name)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                tracing::error!(
                    workflow_id = %workflow_id,
                    ref_name = %task_def.task_reference_name,
                    param = %param_name,
                    "DYNAMIC task: could not resolve task name from inputParameters"
                );
                EngineError::NotFound(format!(
                    "DYNAMIC task '{}' could not resolve param '{}'",
                    task_def.task_reference_name, param_name
                ))
            })?;

        // Build a cloned WorkflowTask with the resolved name and type SIMPLE
        let mut resolved_def = task_def.clone();
        resolved_def.name = resolved_task_name.clone();
        resolved_def.task_type = "SIMPLE".to_string();

        // Remove the dynamic param from the input so it doesn't get passed to the worker
        let worker_input = if let Value::Object(mut map) = resolved_input {
            map.remove(param_name);
            Value::Object(map)
        } else {
            resolved_input
        };

        // Override inputParameters to empty so insert_task_record uses our resolved worker_input directly
        resolved_def.input_parameters = std::collections::HashMap::new();

        self.create_and_queue_worker_task(workflow_id, &resolved_def, &worker_input, seq)
            .await?;

        tracing::info!(
            workflow_id = %workflow_id,
            ref_name = %task_def.task_reference_name,
            resolved_task = %resolved_task_name,
            "DYNAMIC task dispatched"
        );
        Ok(())
    }

    // ── DYNAMIC_FORK_JOIN ────────────────────────────────────────────────

    /// DYNAMIC_FORK_JOIN — dynamically fork multiple tasks based on input
    /// parameters resolved at runtime, then auto-create a JOIN that waits
    /// for all forked tasks to complete.
    ///
    /// Supports two input formats:
    ///
    /// **Format 1** (`dynamicForkJoinTasksParam`): A single input parameter
    /// containing an array of `{ "taskRefName", "taskType", "name", "input" }`.
    ///
    /// **Format 2** (`dynamicForkTasksParam` + `dynamicForkTasksInputParamName`):
    /// One param holds an array of WorkflowTask definitions, another holds a
    /// map of `{ refName: inputObject }`.
    pub(crate) async fn handle_dynamic_fork_join_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        parent_tasks: &[WorkflowTask],
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let resolved_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        // Collect dynamic tasks with per-task input parameters attached.
        // We later schedule them with the parent workflow input context so
        // expressions like ${workflow.input.foo} resolve correctly.
        let mut forked_tasks: Vec<WorkflowTask> = Vec::new();

        if let Some(param_name) = &task_def.dynamic_fork_join_tasks_param {
            // Format 1: single param with array of {taskRefName, taskType, name, input}
            let tasks_value = resolved_input.get(param_name.as_str()).ok_or_else(|| {
                tracing::error!(
                    workflow_id = %workflow_id,
                    ref_name = %task_def.task_reference_name,
                    param = %param_name,
                    "DYNAMIC_FORK_JOIN: could not find param in resolved input"
                );
                EngineError::NotFound(format!(
                    "DYNAMIC_FORK_JOIN '{}': param '{}' not found in input",
                    task_def.task_reference_name, param_name
                ))
            })?;

            let tasks_arr = tasks_value.as_array().ok_or_else(|| {
                EngineError::InvalidState(format!(
                    "DYNAMIC_FORK_JOIN '{}': param '{}' is not an array",
                    task_def.task_reference_name, param_name
                ))
            })?;

            for item in tasks_arr {
                let ref_name = item
                    .get("taskReferenceName")
                    .or_else(|| item.get("taskRefName"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let task_type = item
                    .get("type")
                    .or_else(|| item.get("taskType"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("SIMPLE");
                let task_name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(ref_name);
                let task_input = item
                    .get("input")
                    .or_else(|| item.get("inputParameters"))
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));

                let input_parameters = task_input
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();

                let wt = WorkflowTask {
                    name: task_name.to_string(),
                    task_reference_name: ref_name.to_string(),
                    task_type: task_type.to_string(),
                    description: None,
                    input_parameters,
                    optional: false,
                    start_delay: 0,
                    sub_workflow_param: None,
                    join_on: Vec::new(),
                    fork_tasks: Vec::new(),
                    decision_cases: Default::default(),
                    default_case: Vec::new(),
                    case_expression: None,
                    case_value_param: None,
                    loop_condition: None,
                    loop_over: Vec::new(),
                    retry_count: None,
                    evaluator_type: None,
                    expression: None,
                    script_expression: None,
                    dynamic_task_name_param: None,
                    dynamic_fork_join_tasks_param: None,
                    dynamic_fork_tasks_param: None,
                    dynamic_fork_tasks_input_param_name: None,
                    sink: None,
                    task_definition: None,
                    rate_limited: None,
                    default_exclusive_join_task: Vec::new(),
                    async_complete: false,
                    on_state_change: None,
                    join_status: None,
                    cache_config: None,
                    permissive: None,
                    ..Default::default()
                };
                forked_tasks.push(wt);
            }
        } else if let Some(tasks_param) = &task_def.dynamic_fork_tasks_param {
            // Format 2: separate task defs + input map
            let tasks_value = resolved_input.get(tasks_param.as_str()).ok_or_else(|| {
                EngineError::NotFound(format!(
                    "DYNAMIC_FORK_JOIN '{}': param '{}' not found",
                    task_def.task_reference_name, tasks_param
                ))
            })?;

            let input_param_name = task_def
                .dynamic_fork_tasks_input_param_name
                .as_deref()
                .unwrap_or("forkedTasksInputs");

            let inputs_map = resolved_input
                .get(input_param_name)
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();

            let tasks_arr = tasks_value.as_array().ok_or_else(|| {
                EngineError::InvalidState(format!(
                    "DYNAMIC_FORK_JOIN '{}': param '{}' is not an array",
                    task_def.task_reference_name, tasks_param
                ))
            })?;

            for item in tasks_arr {
                let mut wt: WorkflowTask = serde_json::from_value(item.clone()).map_err(|e| {
                    EngineError::InvalidState(format!(
                        "DYNAMIC_FORK_JOIN: invalid task definition: {e}"
                    ))
                })?;
                let task_input = inputs_map
                    .get(&wt.task_reference_name)
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));

                // Merge per-task input map (format 2) into the task definition
                // inputParameters so branch tasks resolve against parent input.
                if let Some(obj) = task_input.as_object() {
                    for (k, v) in obj {
                        wt.input_parameters.insert(k.clone(), v.clone());
                    }
                }

                forked_tasks.push(wt);
            }
        } else {
            return Err(EngineError::InvalidState(format!(
                "DYNAMIC_FORK_JOIN '{}': requires dynamicForkJoinTasksParam or dynamicForkTasksParam",
                task_def.task_reference_name
            )));
        }

        if forked_tasks.is_empty() {
            return Err(EngineError::InvalidState(format!(
                "DYNAMIC_FORK_JOIN '{}': resolved to zero tasks",
                task_def.task_reference_name
            )));
        }

        // Complete the fork task itself
        let fork_output = serde_json::json!({
            "forkedBranches": forked_tasks.len(),
            "forkedTaskRefs": forked_tasks.iter().map(|t| &t.task_reference_name).collect::<Vec<_>>(),
        });
        let (_task_id, is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &resolved_input,
                seq,
                "COMPLETED",
                &fork_output,
                None,
            )
            .await?;

        if !is_new {
            return Ok(());
        }

        // Schedule all forked tasks in parallel
        let join_on: Vec<String> = forked_tasks
            .iter()
            .map(|t| t.task_reference_name.clone())
            .collect();
        let fork_count = forked_tasks.len();

        // Prepare owned task arrays so they live long enough for async scheduling
        let prepared: Vec<(Vec<WorkflowTask>, i32)> = forked_tasks
            .into_iter()
            .enumerate()
            .map(|(idx, wt)| (vec![wt], seq + 1 + idx as i32))
            .collect();

        let branch_futs: Vec<_> = prepared
            .iter()
            .map(|(tasks, branch_seq)| {
                Box::pin(self.schedule_tasks(workflow_id, tasks, input, *branch_seq))
            })
            .collect();

        let results = futures::future::join_all(branch_futs).await;
        for result in results {
            result?;
        }

        // Auto-create and schedule a JOIN task — check if the next task in the
        // definition is already a JOIN, otherwise synthesize one.
        let mut join_task = if parent_tasks.len() > 1 && parent_tasks[1].task_type == "JOIN" {
            let mut jt = parent_tasks[1].clone();
            jt.join_on = join_on.clone();
            jt
        } else {
            WorkflowTask {
                name: format!("{}_join", task_def.task_reference_name),
                task_reference_name: format!("{}_join", task_def.task_reference_name),
                task_type: "JOIN".to_string(),
                description: None,
                input_parameters: Default::default(),
                optional: false,
                start_delay: 0,
                sub_workflow_param: None,
                join_on: join_on.clone(),
                fork_tasks: Vec::new(),
                decision_cases: Default::default(),
                default_case: Vec::new(),
                case_expression: None,
                case_value_param: None,
                loop_condition: None,
                loop_over: Vec::new(),
                retry_count: None,
                evaluator_type: None,
                expression: None,
                script_expression: None,
                dynamic_task_name_param: None,
                dynamic_fork_join_tasks_param: None,
                dynamic_fork_tasks_param: None,
                dynamic_fork_tasks_input_param_name: None,
                sink: None,
                task_definition: None,
                rate_limited: None,
                default_exclusive_join_task: Vec::new(),
                async_complete: false,
                on_state_change: None,
                join_status: None,
                cache_config: None,
                permissive: None,
                ..Default::default()
            }
        };
        join_task
            .input_parameters
            .insert("joinOn".to_string(), serde_json::json!(join_on));

        self.handle_join_task(workflow_id, &join_task, input, seq + 1000)
            .await?;

        tracing::info!(
            workflow_id = %workflow_id,
            ref_name = %task_def.task_reference_name,
            branches = fork_count,
            "DYNAMIC_FORK_JOIN scheduled – {} parallel tasks",
            fork_count
        );
        Ok(())
    }

    // ── MAP ──────────────────────────────────────────────────────────────

    /// MAP task: fan-out over an array, creating one sub-task per item,
    /// then auto-JOIN to collect results.
    pub(crate) async fn handle_map_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        let items_param = task_def.map_items_param.as_deref().unwrap_or("items");
        let items = task_input
            .get(items_param)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let map_template = task_def.map_task.as_ref().ok_or_else(|| {
            EngineError::InvalidState(format!(
                "MAP task '{}' missing map_task template",
                task_def.task_reference_name
            ))
        })?;

        let parallelism = task_def
            .map_parallelism
            .unwrap_or(items.len() as i32)
            .max(1) as usize;

        // Record the MAP task itself as COMPLETED
        let map_output = serde_json::json!({
            "itemCount": items.len(),
            "parallelism": parallelism,
        });
        let (_map_task_id, is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &task_input,
                seq,
                "COMPLETED",
                &map_output,
                None,
            )
            .await?;

        if !is_new {
            return Ok(());
        }

        // Create sub-tasks for each item
        let mut fork_refs = Vec::new();
        for (idx, item) in items.iter().enumerate() {
            let mut sub_task = map_template.as_ref().clone();
            sub_task.task_reference_name = format!("{}__map_{}", task_def.task_reference_name, idx);
            sub_task.name = format!("{}_map_{}", map_template.name, idx);

            // Inject the item and index into sub-task input
            let mut sub_input = task_input.clone();
            if let Some(obj) = sub_input.as_object_mut() {
                obj.insert("mapItem".to_string(), item.clone());
                obj.insert("mapIndex".to_string(), Value::Number(idx.into()));
            }

            let sub_seq = seq + 1 + idx as i32;
            fork_refs.push(sub_task.task_reference_name.clone());

            // Schedule sub-task (respect parallelism: schedule up to `parallelism` at once)
            if idx < parallelism {
                self.create_and_queue_worker_task(workflow_id, &sub_task, &sub_input, sub_seq)
                    .await?;
            } else {
                // Create as SCHEDULED but don't queue — will be picked up by advance
                self.insert_task_record(
                    workflow_id,
                    &sub_task,
                    &sub_input,
                    sub_seq,
                    "SCHEDULED",
                    &Value::Object(Default::default()),
                    None,
                )
                .await?;
            }
        }

        // Create an auto-JOIN task that waits for all sub-tasks
        let join_task = WorkflowTask {
            name: format!("{}_join", task_def.name),
            task_reference_name: format!("{}__map_join", task_def.task_reference_name),
            task_type: "JOIN".into(),
            join_on: fork_refs,
            ..Default::default()
        };
        self.handle_join_task(
            workflow_id,
            &join_task,
            input,
            seq + items.len() as i32 + 100,
        )
        .await?;

        tracing::info!(
            workflow_id = %workflow_id,
            ref_name = %task_def.task_reference_name,
            items = items.len(),
            parallelism = parallelism,
            "MAP task scheduled"
        );
        Ok(())
    }

    // ── WAIT_FOR_SIGNAL ──────────────────────────────────────────────────

    /// Create an IN_PROGRESS task that waits for an external signal.
    /// Completed by `send_signal()` in advanced.rs.
    pub(crate) async fn handle_wait_for_signal_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        // Extract the signal name from input parameters
        let signal_name = task_input
            .get("signalName")
            .and_then(|v| v.as_str())
            .unwrap_or(&task_def.task_reference_name);

        let input_with_signal = serde_json::json!({
            "signalName": signal_name,
            "waitingSince": Utc::now().timestamp_millis(),
            "originalInput": task_input,
        });

        let (_task_id, _is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &input_with_signal,
                seq,
                "IN_PROGRESS",
                &Value::Object(Default::default()),
                None,
            )
            .await?;

        tracing::info!(
            workflow_id = %workflow_id,
            ref_name = %task_def.task_reference_name,
            signal_name = %signal_name,
            "WAIT_FOR_SIGNAL task created, awaiting signal"
        );
        Ok(())
    }

    // ── LAMBDA / INLINE ──────────────────────────────────────────────────

    /// LAMBDA / INLINE — evaluate an expression on the task input. The task's
    /// output is `{ "result": ... }`.
    pub(crate) async fn handle_lambda_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;

        let result = evaluate_inline(task_def, &task_input).await;
        let output = match result {
            Ok(result) => serde_json::json!({ "result": result }),
            Err(reason) => {
                return self
                    .insert_failed_task(workflow_id, task_def, &task_input, seq, &reason)
                    .await;
            }
        };
        self.insert_resolved_task(
            workflow_id,
            task_def,
            &task_input,
            seq,
            "COMPLETED",
            &output,
        )
        .await?;

        tracing::info!(
            workflow_id = %workflow_id,
            ref_name = %task_def.task_reference_name,
            "LAMBDA task evaluated"
        );
        Ok(())
    }

    // ── Shared helper ────────────────────────────────────────────────────

    /// Resolve task input parameters using template expressions.
    async fn resolve_task_input(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
    ) -> Result<Value, EngineError> {
        if task_def.input_parameters.is_empty() {
            return Ok(input.clone());
        }
        let raw = serde_json::to_value(&task_def.input_parameters)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        let raw_str = raw.to_string();
        if !raw_str.contains("${") {
            return Ok(raw);
        }
        let task_outputs = self.task_outputs(workflow_id).await?;
        Ok(resolve_value(&raw, input, &task_outputs, workflow_id))
    }

    /// Outputs that expressions can read, by reference name: those of finished
    /// tasks and of running loops.
    async fn task_outputs(&self, workflow_id: &str) -> Result<HashMap<String, Value>, EngineError> {
        let rows: Vec<(String, Value)> = sqlx::query_as(
            "SELECT reference_task_name, output_data FROM task \
             WHERE workflow_instance_id = $1 \
             AND (status IN ('COMPLETED','SKIPPED','COMPLETED_WITH_ERRORS') \
                  OR (task_type = 'DO_WHILE' AND status = 'IN_PROGRESS'))",
        )
        .bind(workflow_id)
        .fetch_all(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, error = %e, "DB error fetching task outputs for template resolution");
            EngineError::Database(e.to_string())
        })?;
        let mut outputs = rows.into_iter().collect();
        add_loop_aliases(&mut outputs);
        Ok(outputs.into_iter().collect())
    }

    /// Walk the parent_workflow_id chain to compute sub-workflow nesting depth.
    async fn get_sub_workflow_depth(&self, workflow_id: &str) -> Result<u32, EngineError> {
        let mut depth = 0u32;
        let mut current_id = workflow_id.to_string();
        loop {
            let db = self.shards.shard_for(&current_id);
            let parent: Option<Option<String>> = sqlx::query_scalar(
                "SELECT parent_workflow_id FROM workflow WHERE workflow_id = $1",
            )
            .bind(&current_id)
            .fetch_optional(db)
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;

            match parent {
                Some(Some(pid)) if !pid.is_empty() => {
                    depth += 1;
                    current_id = pid;
                    if depth > 100 {
                        // Safety: break infinite loops
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(depth)
    }
}

/// The result of a LAMBDA or INLINE task. Conductor passes the expression and
/// `evaluatorType` as input parameters. This engine also accepts them as fields
/// of the task, where the expression may be plain JSON or the name of an input.
async fn evaluate_inline(task_def: &WorkflowTask, task_input: &Value) -> Result<Value, String> {
    let text = |name: &str| task_input.get(name).and_then(Value::as_str);

    if let Some(expression) = task_def
        .script_expression
        .as_deref()
        .or(task_def.expression.as_deref())
    {
        if let Ok(value) = serde_json::from_str::<Value>(expression) {
            return Ok(value);
        }
        if let Some(value) = task_input.get(expression) {
            return Ok(value.clone());
        }
        return script::evaluate(expression, task_input).await;
    }

    let Some(expression) = text("expression").or_else(|| text("scriptExpression")) else {
        // Without an expression the input is passed through
        return Ok(task_input.clone());
    };
    match text("evaluatorType").unwrap_or("javascript") {
        "javascript" | "graaljs" => script::evaluate(expression, task_input).await,
        "value-param" => Ok(task_input.get(expression).cloned().unwrap_or(Value::Null)),
        other => Err(format!("Unknown evaluator '{other}' in INLINE task")),
    }
}

fn select_task_domain(domain: &str) -> Option<String> {
    let selected = domain.split(',').map(str::trim).rfind(|d| !d.is_empty())?;
    if selected.eq_ignore_ascii_case("NO_DOMAIN") {
        None
    } else {
        Some(selected.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::select_task_domain;

    #[test]
    fn select_task_domain_uses_last_non_empty_entry() {
        assert_eq!(select_task_domain("blue, green"), Some("green".to_string()));
        assert_eq!(
            select_task_domain("blue,, green "),
            Some("green".to_string())
        );
    }

    #[test]
    fn select_task_domain_treats_no_domain_as_none() {
        assert_eq!(select_task_domain("NO_DOMAIN"), None);
        assert_eq!(select_task_domain("blue, NO_DOMAIN"), None);
        assert_eq!(select_task_domain(" , "), None);
    }
}
