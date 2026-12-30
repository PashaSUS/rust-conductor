use chrono::Utc;
use serde_json::Value;
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;
use crate::models::*;

impl WorkflowEngine {
    pub async fn start_workflow(&self, req: &StartWorkflowRequest) -> Result<String, EngineError> {
        self.start_workflow_with_id(req, Uuid::new_v4().to_string())
            .await
    }

    /// Start a workflow under a caller-chosen id. If that id already exists the
    /// call is a no-op, so a caller that derives the id can retry safely.
    pub(crate) async fn start_workflow_with_id(
        &self,
        req: &StartWorkflowRequest,
        workflow_id: String,
    ) -> Result<String, EngineError> {
        let mut def = match &req.workflow_def {
            Some(def) => def.clone(),
            None => {
                let wanted = (req.version > 0).then_some(req.version);
                self.get_workflow_def(&req.name, wanted)
                    .await
                    .map_err(|e| match e {
                        EngineError::NotFound(_) => EngineError::NotFound(format!(
                            "No such workflow defined. name={}, version={}",
                            req.name,
                            wanted.map_or("null".into(), |v| v.to_string())
                        )),
                        e => e,
                    })?
            }
        };
        let name = if req.name.is_empty() {
            &def.name.clone()
        } else {
            &req.name
        };
        let version = def.version;

        // 108. Resolve workflow inheritance before scheduling
        if def.base_workflow.is_some() {
            def = self.resolve_inheritance(&def).await?;
        }

        // Apply per-definition input parameter descriptions:
        //  - fill in default_value for missing inputs
        //  - reject request if a required parameter is missing and has no default
        // This is skipped entirely when `input_parameter_definitions` is empty, so
        // definitions using only the legacy Netflix `inputParameters: [names]`
        // behave exactly as before.
        let uploaded = self
            .named_payload(req.external_input_payload_storage_path.as_deref())
            .await?;
        let effective_input = apply_input_parameter_definitions(
            &def.input_parameter_definitions,
            uploaded.as_ref().unwrap_or(&req.input),
        )?;

        let now = Utc::now();
        let db = self.shards.shard_for(&workflow_id);

        let tags_json = serde_json::to_value(&req.tags).unwrap_or(Value::Array(vec![]));
        let timeout = matches!(def.timeout_policy, TimeoutPolicy::TimeOutWf)
            .then_some(def.timeout_seconds)
            .filter(|secs| *secs > 0);
        let sla_deadline = [def.sla_deadline_seconds, timeout]
            .into_iter()
            .flatten()
            .min()
            .and_then(chrono::Duration::try_seconds)
            .and_then(|wait| now.checked_add_signed(wait));

        let inserted = sqlx::query(
            "INSERT INTO workflow (workflow_id, workflow_name, workflow_version, status, input, correlation_id, start_time, update_time, priority, workflow_def, tags, sla_deadline, parent_workflow_id, parent_workflow_task_id, task_to_domain, variables, created_by)
             VALUES ($1, $2, $3, 'RUNNING', $4, $5, $6, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
             ON CONFLICT (workflow_id) DO NOTHING",
        )
        .bind(&workflow_id)
        .bind(name)
        .bind(version)
        .bind(&effective_input)
        .bind(&req.correlation_id)
        .bind(now)
        .bind(req.priority)
        .bind(serde_json::to_value(&def).ok())
        .bind(&tags_json)
        .bind(sla_deadline)
        .bind(&req.parent_workflow_id)
        .bind(&req.parent_workflow_task_id)
        .bind(serde_json::to_value(&req.task_to_domain).unwrap_or_else(|_| Value::Object(Default::default())))
        .bind(serde_json::json!(def.variables))
        .bind(&req.created_by)
        .execute(db)
        .await
        .map_err(|e| {
            tracing::error!(workflow_id = %workflow_id, name = %req.name, error = %e, "Failed to INSERT workflow row");
            EngineError::Database(e.to_string())
        })?;
        if inserted.rows_affected() == 0 {
            tracing::info!(workflow_id = %workflow_id, "Workflow already started");
            return Ok(workflow_id);
        }

        crate::metrics::record_workflow_started();

        if let Err(e) =
            Box::pin(self.schedule_tasks(&workflow_id, &def.tasks, &effective_input, 0)).await
        {
            tracing::error!(workflow_id = %workflow_id, error = %e, "Failed to schedule initial tasks, marking workflow FAILED");
            let _ = sqlx::query(
                "UPDATE workflow SET status = 'FAILED', end_time = NOW(), update_time = NOW(), reason_for_incompletion = $2 WHERE workflow_id = $1",
            )
            .bind(&workflow_id)
            .bind(format!("Failed to schedule initial tasks: {e}"))
            .execute(db)
            .await;
            return Err(e);
        }

        // System tasks may already be done, and no worker will report them.
        let ended_early = self.take_ended_early(&workflow_id);
        if (ended_early || def.tasks.first().is_some_and(may_finish_at_once))
            && let Err(e) = Box::pin(self.advance_workflow(&workflow_id)).await
        {
            tracing::error!(workflow_id = %workflow_id, error = %e, "Failed to advance a new workflow, leaving it to the sweeper");
        }

        tracing::info!(workflow_id = %workflow_id, name = %req.name, "Workflow started");
        Ok(workflow_id)
    }

    /// Whether the workflow only runs to test its definition.
    async fn is_test(&self, workflow_id: &str) -> Result<bool, EngineError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM workflow WHERE workflow_id = $1 AND task_to_domain->>'*' = $2)",
        )
        .bind(workflow_id)
        .bind(super::TEST_DOMAIN)
        .fetch_one(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))
    }

    /// Note that a task of this workflow already ended, so that whoever
    /// scheduled it advances the workflow.
    pub(crate) fn note_ended_early(&self, workflow_id: &str) {
        self.ended_early
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(workflow_id.to_string());
    }

    pub(crate) fn take_ended_early(&self, workflow_id: &str) -> bool {
        self.ended_early
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(workflow_id)
    }

    pub(crate) async fn schedule_tasks(
        &self,
        workflow_id: &str,
        tasks: &[WorkflowTask],
        input: &Value,
        start_seq: i32,
    ) -> Result<(), EngineError> {
        if tasks.is_empty() {
            return Ok(());
        }

        let task_def = &tasks[0];
        let task_type = task_def.task_type.as_str();

        // A dynamic task can turn out to be of any type.
        if super::workflow_test::acts_outside(task_type) && self.is_test(workflow_id).await? {
            let stub = WorkflowTask {
                task_type: "SIMPLE".into(),
                ..task_def.clone()
            };
            return self
                .create_and_queue_worker_task(workflow_id, &stub, input, start_seq)
                .await;
        }

        match task_type {
            "FORK_JOIN" | "FORK" => {
                self.handle_fork_task(workflow_id, task_def, input, start_seq)
                    .await?;
                if tasks.len() > 1 {
                    let next = &tasks[1];
                    if next.task_type == "JOIN" {
                        self.handle_join_task(workflow_id, next, input, start_seq + 1000)
                            .await?;
                    }
                }
            }
            "JOIN" => {
                self.handle_join_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "DECISION" | "SWITCH" => {
                self.handle_decision_task(workflow_id, task_def, tasks, input, start_seq)
                    .await?;
            }
            "SUB_WORKFLOW" => {
                self.handle_sub_workflow_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "TERMINATE" => {
                self.handle_terminate_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "SET_VARIABLE" => {
                self.handle_set_variable_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "HTTP" => {
                let task_id = self
                    .handle_http_task(workflow_id, task_def, input, start_seq)
                    .await?;
                self.retry_failed_task(workflow_id, &task_id).await?;
            }
            "WAIT" => {
                self.handle_wait_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "DO_WHILE" => {
                self.handle_do_while_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "EVENT" => {
                self.handle_event_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "LAMBDA" | "INLINE" => {
                self.handle_lambda_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "DYNAMIC" => {
                self.handle_dynamic_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            // Both spellings are accepted: Netflix Conductor uses
            // FORK_JOIN_DYNAMIC; some clients/UIs use DYNAMIC_FORK_JOIN.
            "DYNAMIC_FORK_JOIN" | "FORK_JOIN_DYNAMIC" => {
                self.handle_dynamic_fork_join_task(workflow_id, task_def, tasks, input, start_seq)
                    .await?;
            }
            "MAP" => {
                self.handle_map_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "HUMAN" => {
                self.handle_human_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "NOOP" => {
                self.handle_noop_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "START_WORKFLOW" => {
                self.handle_start_workflow_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "JSON_JQ_TRANSFORM" => {
                self.handle_jq_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            "WAIT_FOR_SIGNAL" => {
                self.handle_wait_for_signal_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            _ if super::agent::task::is_agent_task(task_type) => {
                self.handle_agent_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
            _ => {
                if task_type != "SIMPLE" {
                    tracing::warn!(
                        workflow_id = %workflow_id,
                        task_type = %task_type,
                        ref_name = %task_def.task_reference_name,
                        "Unknown task type, treating as worker task"
                    );
                }
                self.create_and_queue_worker_task(workflow_id, task_def, input, start_seq)
                    .await?;
            }
        }

        Ok(())
    }
}

/// Whether scheduling `task` can leave the workflow ready for its next step
/// without anything reporting back: the engine must then advance it again.
pub(crate) fn may_finish_at_once(task: &WorkflowTask) -> bool {
    match task.task_type.as_str() {
        "FORK_JOIN" | "FORK" => task
            .fork_tasks
            .iter()
            .any(|branch| branch.first().is_none_or(may_finish_at_once)),
        "DO_WHILE" => task.loop_over.first().is_none_or(may_finish_at_once),
        "JOIN" | "DECISION" | "SWITCH" | "TERMINATE" | "SET_VARIABLE" | "HTTP" | "EVENT"
        | "LAMBDA" | "INLINE" | "DYNAMIC" | "NOOP" | "START_WORKFLOW" | "JSON_JQ_TRANSFORM"
        | "MAP" | "DYNAMIC_FORK_JOIN" | "FORK_JOIN_DYNAMIC" => true,
        // Workers, signals and child workflows advance the workflow themselves.
        _ => false,
    }
}

/// Apply `WorkflowInputParameterDef` rules to the request input.
///
/// * Returns the original `input` unchanged when `defs` is empty (legacy
///   Netflix-Conductor behaviour preserved exactly).
/// * Otherwise, fills in `default_value` for any parameter missing from the
///   request, and returns `EngineError::InvalidInput` (HTTP 400) if a
///   parameter marked `required = true` is absent and has no default.
/// * Never mutates request fields the caller didn't declare — extra keys
///   pass through untouched, matching Conductor's permissive input model.
pub(crate) fn apply_input_parameter_definitions(
    defs: &[crate::models::WorkflowInputParameterDef],
    input: &Value,
) -> Result<Value, EngineError> {
    if defs.is_empty() {
        return Ok(input.clone());
    }

    // Normalise: if caller passed null / non-object, treat as empty object so
    // that we can apply defaults safely without rejecting the request.
    let mut obj = match input {
        Value::Object(map) => map.clone(),
        Value::Null => serde_json::Map::new(),
        other => {
            return Err(EngineError::InvalidInput(format!(
                "workflow input must be a JSON object, got {}",
                match other {
                    Value::Bool(_) => "boolean",
                    Value::Number(_) => "number",
                    Value::String(_) => "string",
                    Value::Array(_) => "array",
                    _ => "value",
                }
            )));
        }
    };

    let mut missing: Vec<String> = Vec::new();
    for def in defs {
        if obj.contains_key(&def.name) {
            continue;
        }
        if let Some(default) = &def.default_value {
            obj.insert(def.name.clone(), default.clone());
        } else if def.required {
            missing.push(def.name.clone());
        }
    }

    if !missing.is_empty() {
        return Err(EngineError::InvalidInput(format!(
            "missing required workflow input parameter(s): {}",
            missing.join(", ")
        )));
    }

    Ok(Value::Object(obj))
}

#[cfg(test)]
mod input_param_tests {
    use super::*;
    use crate::models::WorkflowInputParameterDef;
    use serde_json::json;

    fn def(name: &str, required: bool, default: Option<Value>) -> WorkflowInputParameterDef {
        WorkflowInputParameterDef {
            name: name.to_string(),
            description: None,
            param_type: None,
            required,
            default_value: default,
            example: None,
        }
    }

    #[test]
    fn empty_defs_returns_input_unchanged() {
        let input = json!({"a": 1});
        let out = apply_input_parameter_definitions(&[], &input).unwrap();
        assert_eq!(out, input);
    }

    #[test]
    fn applies_default_for_missing() {
        let defs = vec![def("retries", false, Some(json!(3)))];
        let out = apply_input_parameter_definitions(&defs, &json!({})).unwrap();
        assert_eq!(out, json!({"retries": 3}));
    }

    #[test]
    fn caller_value_overrides_default() {
        let defs = vec![def("retries", false, Some(json!(3)))];
        let out = apply_input_parameter_definitions(&defs, &json!({"retries": 7})).unwrap();
        assert_eq!(out, json!({"retries": 7}));
    }

    #[test]
    fn missing_required_returns_invalid_input() {
        let defs = vec![def("user_id", true, None)];
        let err = apply_input_parameter_definitions(&defs, &json!({})).unwrap_err();
        match err {
            EngineError::InvalidInput(msg) => assert!(msg.contains("user_id")),
            other => panic!("expected InvalidInput, got {other:?}"),
        }
    }

    #[test]
    fn null_input_treated_as_empty_object() {
        let defs = vec![def("x", false, Some(json!("y")))];
        let out = apply_input_parameter_definitions(&defs, &Value::Null).unwrap();
        assert_eq!(out, json!({"x": "y"}));
    }

    #[test]
    fn non_object_input_rejected() {
        let defs = vec![def("x", false, None)];
        let err = apply_input_parameter_definitions(&defs, &json!([1, 2])).unwrap_err();
        assert!(matches!(err, EngineError::InvalidInput(_)));
    }
}
