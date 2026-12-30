use std::collections::HashMap;

use chrono::Utc;
use serde_json::Value;

use super::env_store;
use crate::models::*;

#[derive(sqlx::FromRow)]
pub(crate) struct OrphanedTaskRow {
    pub task_id: String,
    pub task_def_name: String,
    pub workflow_instance_id: String,
    pub domain: Option<String>,
}

#[derive(sqlx::FromRow)]
#[allow(dead_code)]
pub(crate) struct WorkflowRow {
    pub workflow_id: String,
    pub workflow_name: String,
    pub workflow_version: i32,
    pub status: String,
    pub input: Value,
    pub output: Value,
    pub correlation_id: Option<String>,
    pub start_time: chrono::DateTime<Utc>,
    pub end_time: Option<chrono::DateTime<Utc>>,
    pub update_time: chrono::DateTime<Utc>,
    pub created_by: Option<String>,
    pub priority: i32,
    pub variables: Value,
    pub reason_for_incompletion: Option<String>,
    pub workflow_def: Option<Value>,
    pub parent_workflow_id: Option<String>,
    pub parent_workflow_task_id: Option<String>,
    pub tags: Value,
    pub sla_deadline: Option<chrono::DateTime<Utc>>,
    pub task_to_domain: Value,
    pub last_retried_time: Option<chrono::DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct TaskRow {
    pub task_id: String,
    pub workflow_instance_id: String,
    pub task_type: String,
    pub task_def_name: String,
    pub reference_task_name: String,
    pub status: String,
    pub input_data: Value,
    pub output_data: Value,
    pub scheduled_time: chrono::DateTime<Utc>,
    pub start_time: Option<chrono::DateTime<Utc>>,
    pub end_time: Option<chrono::DateTime<Utc>>,
    pub update_time: chrono::DateTime<Utc>,
    pub poll_count: i32,
    pub worker_id: Option<String>,
    pub seq: i32,
    pub retry_count: i32,
    pub callback_after_seconds: i64,
    pub reason_for_incompletion: Option<String>,
    pub sub_workflow_id: Option<String>,
    pub parent_task_id: Option<String>,
    pub priority: i32,
    pub env_vars: Option<Value>,
    pub domain: Option<String>,
    pub retried: bool,
    pub retried_task_id: Option<String>,
}

/// Conductor gives the name of a worker task as its type.
pub(crate) fn visible_type(task_type: String, name: &str) -> String {
    if task_type == "SIMPLE" {
        name.to_string()
    } else {
        task_type
    }
}

/// Conductor gives the type of these tasks as their name.
fn visible_name(task_type: &str, name: String) -> String {
    match task_type {
        "FORK"
        | "JOIN"
        | "SWITCH"
        | "LLM_CHAT_COMPLETE"
        | "CALL_MCP_TOOL"
        | "LIST_MCP_TOOLS"
        | "LIST_API_TOOLS"
        | "PLANNER_CONTEXT_FETCH" => task_type.to_string(),
        _ => name,
    }
}

impl From<TaskRow> for TaskResult {
    fn from(r: TaskRow) -> Self {
        TaskResult {
            task_id: r.task_id.clone(),
            workflow_instance_id: r.workflow_instance_id,
            task_def_name: visible_name(&r.task_type, r.task_def_name.clone()),
            task_type: visible_type(r.task_type, &r.task_def_name),
            reference_task_name: r.reference_task_name,
            status: serde_json::from_value(Value::String(r.status))
                .unwrap_or(TaskStatus::Scheduled),
            input_data: r.input_data,
            output_data: r.output_data,
            reason_for_incompletion: r.reason_for_incompletion,
            scheduled_time: Some(r.scheduled_time.timestamp_millis()),
            start_time: r.start_time.map(|t| t.timestamp_millis()),
            end_time: r.end_time.map(|t| t.timestamp_millis()),
            update_time: Some(r.update_time.timestamp_millis()),
            poll_count: r.poll_count,
            worker_id: r.worker_id,
            seq: r.seq,
            retry_count: r.retry_count,
            callback_after_seconds: r.callback_after_seconds,
            logs: vec![],
            external_input_payload_storage_path: None,
            external_output_payload_storage_path: None,
            correlation_id: None,
            start_delay_in_seconds: None,
            retried_task_id: r.retried_task_id,
            retried: r.retried,
            executed: false,
            callback_from_worker: true,
            response_timeout_seconds: None,
            workflow_type: None,
            domain: r.domain,
            rate_limit_per_frequency: None,
            rate_limit_frequency_in_seconds: None,
            workflow_priority: None,
            execution_name_space: None,
            isolation_group_id: None,
            iteration: None,
            sub_workflow_id: r.sub_workflow_id,
            subworkflow_changed: false,
            first_start_time: None,
            parent_task_id: r.parent_task_id,
            loop_over_task: false,
            queue_wait_time: None,
            workflow_task: None,
            task_definition: None,
            last_heartbeat_time: None,
        }
    }
}

#[derive(sqlx::FromRow)]
#[allow(dead_code)]
pub(crate) struct TaskSummaryRow {
    pub task_id: String,
    pub workflow_instance_id: String,
    pub task_type: String,
    pub task_def_name: String,
    pub status: String,
    pub scheduled_time: chrono::DateTime<Utc>,
    pub start_time: Option<chrono::DateTime<Utc>>,
    pub end_time: Option<chrono::DateTime<Utc>>,
    pub update_time: chrono::DateTime<Utc>,
    pub input: Option<String>,
    pub output: Option<String>,
    pub reason_for_incompletion: Option<String>,
    pub domain: Option<String>,
    pub workflow_name: String,
    pub correlation_id: Option<String>,
    pub workflow_priority: i32,
    pub sort_key: Value,
}

#[derive(sqlx::FromRow)]
pub(crate) struct TaskLogRow {
    pub log_message: String,
    pub task_id: String,
    pub created_time: chrono::DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct ConfigRow {
    pub key: String,
    pub value: Value,
}

#[derive(sqlx::FromRow)]
pub(crate) struct WorkflowSummaryRow {
    pub classifier: String,
    pub workflow_id: String,
    pub workflow_name: String,
    pub workflow_version: i32,
    pub status: String,
    pub start_time: chrono::DateTime<Utc>,
    pub end_time: Option<chrono::DateTime<Utc>>,
    pub input: Option<String>,
    pub output: Option<String>,
    pub correlation_id: Option<String>,
    pub priority: i32,
    pub parent_workflow_id: Option<String>,
    pub update_time: chrono::DateTime<Utc>,
    pub created_by: Option<String>,
    pub reason_for_incompletion: Option<String>,
    pub task_to_domain: sqlx::types::Json<std::collections::HashMap<String, String>>,
    pub failed_references: Vec<String>,
    pub failed_names: Vec<String>,
    pub sort_key: Value,
}

/// Under this name, `env_vars` of a task keeps the names of the secrets that its worker gets.
const RUNTIME_NAMES: &str = "conductor.runtimeMetadata";

/// What to keep with a task for the worker that will get it. Secrets only by name.
pub(crate) fn env_of_worker(def: &TaskDef) -> Option<Value> {
    if def.runtime_metadata.is_empty() {
        return def.env_vars.clone();
    }
    let mut env = def
        .env_vars
        .clone()
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    env[RUNTIME_NAMES] = def.runtime_metadata.clone().into();
    Some(env)
}

/// Split what [`env_of_worker`] made, and look up the secrets.
pub(crate) fn split_env(env: Option<Value>) -> (Option<Value>, Option<HashMap<String, String>>) {
    let Some(Value::Object(mut env)) = env else {
        return (env, None);
    };
    let Some(names) = env.remove(RUNTIME_NAMES) else {
        return (Some(Value::Object(env)), None);
    };
    let names = names
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let known = names.filter_map(|name| {
        let value = env_store::get(env_store::SECRET_PREFIX, name).or_else(|| env_store::get(env_store::ENV_PREFIX, name));
        if value.is_none() {
            tracing::warn!(name = %name, "A task needs a secret or environment variable that is not set");
        }
        Some((name.to_string(), value?))
    });
    let known = known.collect();
    ((!env.is_empty()).then_some(Value::Object(env)), Some(known))
}
