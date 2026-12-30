//! The task types that agents add. The engine runs them itself, in the background: a model
//! or another agent can take minutes to answer, and the workflow must not be locked meanwhile.
//!
//! While a task works, its `update_time` is renewed, so that another server takes it over
//! when this one stops. Between two looks at a remote agent, `enqueue_at` holds the time of
//! the next one.

use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};

use super::remote::{self, Called};
use super::{chat, discovery, models, plan};
use crate::engine::WorkflowEngine;
use crate::engine::env_store::with_secrets;
use crate::engine::error::EngineError;
use crate::engine::expression::strip_iteration;
use crate::models::{RetryLogic, TaskDef, TaskResult, TaskStatus, WorkflowTask};

const HEARTBEAT: Duration = Duration::from_secs(20);
/// Seconds without a heartbeat after which the server that ran a task is considered gone.
const LOST_AFTER_SECS: i32 = 90;

/// The task types run here, as an SQL list.
macro_rules! agent_task_types {
    () => {
        "('LLM_CHAT_COMPLETE','LLM_TEXT_COMPLETE','PLAN_AND_COMPILE','PLANNER_CONTEXT_FETCH','LIST_API_TOOLS',\
          'LIST_MCP_TOOLS','CALL_MCP_TOOL','AGENT','GET_AGENT_CARD','CANCEL_AGENT')"
    };
}
pub(crate) use agent_task_types;

pub(crate) fn is_agent_task(task_type: &str) -> bool {
    matches!(
        task_type,
        "LLM_CHAT_COMPLETE"
            | "LLM_TEXT_COMPLETE"
            | "PLAN_AND_COMPILE"
            | "PLANNER_CONTEXT_FETCH"
            | "LIST_API_TOOLS"
            | "LIST_MCP_TOOLS"
            | "CALL_MCP_TOOL"
            | "AGENT"
            | "GET_AGENT_CARD"
            | "CANCEL_AGENT"
    )
}

/// How the types that call other servers are retried when no task definition says so.
pub(crate) fn default_task_def(task_type: &str) -> Option<TaskDef> {
    let retried = is_agent_task(task_type)
        && !matches!(
            task_type,
            "PLAN_AND_COMPILE" | "PLANNER_CONTEXT_FETCH" | "LIST_API_TOOLS"
        );
    let def = json!({
        "name": task_type, "retryCount": 3, "retryLogic": RetryLogic::LinearBackoff, "retryDelaySeconds": 2,
    });
    retried.then(|| serde_json::from_value(def).ok()).flatten()
}

/// One run of a task.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct Run {
    pub workflow_id: String,
    pub task_id: String,
    pub task_type: String,
    pub reference: String,
    pub input: Value,
    /// What earlier looks at a remote agent left.
    #[sqlx(default)]
    pub output: Value,
    /// Of the task in the definition.
    #[sqlx(skip)]
    pub metadata: Value,
}

impl Run {
    pub(super) fn iteration(&self) -> &str {
        strip_iteration(&self.reference).map_or("0", |name| &self.reference[name.len() + 2..])
    }
}

/// What a run led to.
#[derive(Debug)]
pub(crate) struct Outcome {
    pub status: &'static str,
    pub output: Value,
    pub reason: Option<String>,
    /// Seconds until the next look, for a task that has not ended.
    pub again_after: Option<i64>,
    /// The run of another agent on this engine.
    pub child: Option<String>,
}

impl Outcome {
    pub(super) fn done(output: Value) -> Self {
        Outcome {
            status: "COMPLETED",
            output,
            reason: None,
            again_after: None,
            child: None,
        }
    }

    pub(super) fn failed(reason: impl Into<String>) -> Self {
        Outcome {
            status: "FAILED",
            reason: Some(reason.into()),
            ..Self::done(json!({}))
        }
    }

    /// A failure that another attempt would not change.
    pub(super) fn terminal(reason: impl Into<String>) -> Self {
        Outcome {
            status: "FAILED_WITH_TERMINAL_ERROR",
            ..Self::failed(reason)
        }
    }

    pub(super) fn later(output: Value, seconds: i64) -> Self {
        Outcome {
            status: "IN_PROGRESS",
            again_after: Some(seconds),
            ..Self::done(output)
        }
    }

    pub(super) fn with(self, output: Value) -> Self {
        Outcome { output, ..self }
    }
}

fn db_err(e: sqlx::Error) -> EngineError {
    EngineError::Database(e.to_string())
}

const RUN_COLUMNS: &str = "task_id, workflow_instance_id AS workflow_id, task_type, \
     reference_task_name AS reference, COALESCE(input_data, '{}') AS input, COALESCE(output_data, '{}') AS output";

impl WorkflowEngine {
    /// Create a task of one of these types and start it.
    pub(crate) async fn handle_agent_task(
        &self,
        workflow_id: &str,
        task_def: &WorkflowTask,
        input: &Value,
        seq: i32,
    ) -> Result<(), EngineError> {
        let mut task_input = self
            .resolve_task_input(workflow_id, task_def, input)
            .await?;
        if task_def.task_type == "LLM_CHAT_COMPLETE" {
            let tasks = self.load_workflow(workflow_id).await?.tasks;
            if let Err(reason) =
                chat::prepare(&mut task_input, &task_def.task_reference_name, &tasks)
            {
                return self
                    .fail_workflow(workflow_id, Some(&reason), "FAILED")
                    .await;
            }
        }
        let output = json!({});
        let (task_id, is_new) = self
            .insert_task_record(
                workflow_id,
                task_def,
                &task_input,
                seq,
                "IN_PROGRESS",
                &output,
                None,
            )
            .await?;
        if is_new {
            self.start_agent_run(Run {
                workflow_id: workflow_id.into(),
                task_id,
                task_type: task_def.task_type.clone(),
                reference: task_def.task_reference_name.clone(),
                input: task_input,
                output,
                metadata: task_def.metadata.clone().unwrap_or_default(),
            });
        }
        Ok(())
    }

    /// Run a task that is IN_PROGRESS, without waiting for it.
    pub(crate) fn start_agent_run(&self, run: Run) {
        let engine = self.clone();
        tokio::spawn(async move {
            if let Err(e) = engine.run_agent_task(&run).await {
                // Not lost: without a heartbeat it is taken up again.
                tracing::error!(workflow_id = %run.workflow_id, task_id = %run.task_id, task_type = %run.task_type, error = %e, "Agent task could not be finished");
            }
        });
    }

    /// Take up a task that was created earlier. Its definition is read again.
    pub(crate) fn resume_agent_run(&self, mut run: Run) {
        let engine = self.clone();
        tokio::spawn(async move {
            if matches!(run.task_type.as_str(), "AGENT" | "CANCEL_AGENT")
                && let Ok(Some(task)) = engine.defined_task(&run.workflow_id, &run.reference).await
            {
                run.metadata = task.metadata.unwrap_or_default();
            }
            engine.start_agent_run(run);
        });
    }

    async fn run_agent_task(&self, run: &Run) -> Result<(), EngineError> {
        let work = self.agent_outcome(run);
        tokio::pin!(work);
        let outcome = loop {
            tokio::select! {
                outcome = &mut work => break outcome,
                () = tokio::time::sleep(HEARTBEAT) => {
                    let alive = sqlx::query(
                        "UPDATE task SET update_time = NOW() WHERE task_id = $1 AND status = 'IN_PROGRESS'",
                    )
                    .bind(&run.task_id)
                    .execute(self.shards.shard_for(&run.workflow_id))
                    .await;
                    match alive {
                        // Canceled meanwhile. Dropping the work ends its requests.
                        Ok(updated) if updated.rows_affected() == 0 => return Ok(()),
                        Ok(_) => {}
                        Err(e) => tracing::warn!(task_id = %run.task_id, error = %e, "Could not renew an agent task"),
                    }
                }
            }
        };
        self.record_agent_outcome(run, outcome, "").await?;
        Ok(())
    }

    /// Store what a run led to and let the workflow go on. Returns `false` when the task
    /// had already ended.
    async fn record_agent_outcome(
        &self,
        run: &Run,
        outcome: Outcome,
        worker: &str,
    ) -> Result<bool, EngineError> {
        let updated = sqlx::query(
            "UPDATE task SET status = $2, output_data = $3, reason_for_incompletion = $4, \
                 enqueue_at = NOW() + $5 * INTERVAL '1 second', callback_after_seconds = COALESCE($5, 0), \
                 end_time = CASE WHEN $5 IS NULL THEN NOW() END, update_time = NOW(), \
                 sub_workflow_id = COALESCE($6, sub_workflow_id), worker_id = COALESCE(NULLIF($7, ''), worker_id) \
             WHERE task_id = $1 AND status = 'IN_PROGRESS'",
        )
        .bind(&run.task_id)
        .bind(outcome.status)
        .bind(&outcome.output)
        .bind(&outcome.reason)
        .bind(outcome.again_after)
        .bind(&outcome.child)
        .bind(worker)
        .execute(self.shards.shard_for(&run.workflow_id))
        .await
        .map_err(db_err)?;
        if updated.rows_affected() == 0 {
            if outcome.again_after.is_some() {
                // Canceled while the other agent was being started.
                let run = Run {
                    output: outcome.output,
                    ..run.clone()
                };
                self.cancel_agent_run(&run, outcome.child.as_deref(), None)
                    .await;
            }
            return Ok(false);
        }
        if outcome.again_after.is_some() {
            return Ok(true);
        }
        let status = match outcome.status {
            "COMPLETED" => {
                self.advance_workflow(&run.workflow_id).await?;
                return Ok(true);
            }
            "CANCELED" => TaskStatus::Canceled,
            "FAILED_WITH_TERMINAL_ERROR" => TaskStatus::FailedWithTerminalError,
            _ => TaskStatus::Failed,
        };
        tracing::warn!(workflow_id = %run.workflow_id, task_ref = %run.reference, reason = ?outcome.reason, "Agent task failed");
        self.handle_task_failure(
            &run.workflow_id,
            &run.task_id,
            &status,
            outcome.reason.as_deref(),
        )
        .await?;
        Ok(true)
    }

    async fn agent_outcome(&self, run: &Run) -> Outcome {
        // Secrets are filled in now, so that they are not stored with the task.
        let run = &Run {
            input: with_secrets(run.input.clone()),
            ..run.clone()
        };
        let answered = |answer: Result<Value, String>| match answer {
            Ok(output) => Outcome::done(output),
            Err(reason) => Outcome::failed(format!("Task execution failed: {reason}")),
        };
        match run.task_type.as_str() {
            "LLM_CHAT_COMPLETE" => answered(models::chat(&run.input).await),
            "LLM_TEXT_COMPLETE" => answered(models::chat(&models::text_as_chat(&run.input)).await),
            "PLAN_AND_COMPILE" => Outcome::done(plan::run_task(&run.input)),
            "PLANNER_CONTEXT_FETCH" => discovery::fetch_context(&run.input).await,
            "LIST_API_TOOLS" => discovery::list_api_tools(&run.input).await,
            "LIST_MCP_TOOLS" => discovery::list_mcp_tools(&run.input).await,
            "CALL_MCP_TOOL" => discovery::call_mcp_tool(&run.input).await,
            "GET_AGENT_CARD" => remote::card(run).await,
            "AGENT" if is_local(&run.input) => self.run_local_agent(run).await,
            "CANCEL_AGENT" if is_local(&run.input) => self.cancel_local_agent(&run.input).await,
            "AGENT" | "CANCEL_AGENT" if !remote::is_a2a(&run.input["agentType"]) => {
                let kind = chat::plain(&run.input["agentType"]);
                Outcome::terminal(format!(
                    "Unsupported agentType '{kind}' (supported: 'a2a', 'conductor')"
                ))
            }
            "AGENT" => remote::run(run).await,
            "CANCEL_AGENT" => remote::cancel(run).await,
            other => Outcome::terminal(format!("Unknown agent task type {other}")),
        }
    }

    /// Look at remote agents whose time has come. Those of a paused workflow wait for it
    /// to resume. Servers can run this at the same time.
    pub(crate) async fn look_at_waiting_agents(
        &self,
        shard: &crate::store::postgres::DbPool,
    ) -> Result<(), EngineError> {
        let due: Vec<Run> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE task SET enqueue_at = NULL, update_time = NOW(), poll_count = poll_count + 1 FROM workflow w \
             WHERE enqueue_at <= NOW() AND task.status = 'IN_PROGRESS' AND task_type = 'AGENT' \
               AND w.workflow_id = workflow_instance_id AND w.status = 'RUNNING' \
             RETURNING {RUN_COLUMNS}",
        )))
        .fetch_all(shard)
        .await
        .map_err(db_err)?;
        due.into_iter().for_each(|run| self.resume_agent_run(run));
        Ok(())
    }

    /// Take over the tasks of servers that stopped. Returns how many there were.
    pub(crate) async fn take_over_agent_tasks(
        &self,
        shard: &crate::store::postgres::DbPool,
    ) -> Result<u64, EngineError> {
        let lost: Vec<Run> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE task SET update_time = NOW() \
             WHERE status = 'IN_PROGRESS' AND enqueue_at IS NULL AND task_type IN {} \
               AND update_time < NOW() - $1 * INTERVAL '1 second' \
             RETURNING {RUN_COLUMNS}",
            agent_task_types!()
        )))
        .bind(LOST_AFTER_SECS)
        .fetch_all(shard)
        .await
        .map_err(db_err)?;
        let count = lost.len() as u64;
        for run in lost {
            tracing::warn!(workflow_id = %run.workflow_id, task_id = %run.task_id, task_type = %run.task_type, "Taking over an agent task that stopped");
            self.resume_agent_run(run);
        }
        Ok(count)
    }

    async fn agent_run(
        &self,
        workflow_id: &str,
        task_id: &str,
    ) -> Result<Option<Run>, EngineError> {
        let run: Option<Run> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {RUN_COLUMNS} FROM task WHERE task_id = $1"
        )))
        .bind(task_id)
        .fetch_optional(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_err)?;
        let Some(mut run) = run else {
            return Ok(None);
        };
        if let Some(task) = self.defined_task(workflow_id, &run.reference).await? {
            run.metadata = task.metadata.unwrap_or_default();
        }
        Ok(Some(run))
    }

    /// Cancel the agents that canceled AGENT tasks had started on other servers.
    pub(crate) fn cancel_remote_agents(&self, workflow_id: &str, task_ids: Vec<String>) {
        if task_ids.is_empty() {
            return;
        }
        let (engine, workflow_id) = (self.clone(), workflow_id.to_string());
        tokio::spawn(async move {
            for task_id in task_ids {
                match engine.agent_run(&workflow_id, &task_id).await {
                    Ok(Some(run)) => engine.cancel_agent_run(&run, None, None).await,
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(task_id = %task_id, error = %e, "Could not cancel a remote agent")
                    }
                }
            }
        });
    }

    async fn cancel_agent_run(&self, run: &Run, child: Option<&str>, reason: Option<&str>) {
        if let Some(child) = child {
            let reason = reason.unwrap_or("Cancelled by parent workflow");
            if let Err(e) = Box::pin(self.terminate_workflow(child, Some(reason))).await {
                tracing::warn!(execution_id = %child, error = %e, "Could not cancel an agent");
            }
        } else if !is_local(&run.input) {
            remote::cancel_started(&Run {
                input: with_secrets(run.input.clone()),
                ..run.clone()
            })
            .await;
        }
    }

    /// Answer the callback of a remote agent with an HTTP status.
    pub(crate) async fn agent_called_back(
        &self,
        task_id: &str,
        token: Option<&str>,
    ) -> Result<u16, EngineError> {
        let task = match self.get_task(task_id).await {
            Ok(task) if task.task_type == "AGENT" => task,
            Ok(_) | Err(EngineError::NotFound(_)) => return Ok(404),
            Err(e) => return Err(e),
        };
        let Some(mut run) = self.agent_run(&task.workflow_instance_id, task_id).await? else {
            return Ok(404);
        };
        run.input = with_secrets(run.input);
        Ok(
            match remote::called_back(&run, token, task.status == TaskStatus::InProgress).await {
                Called::Unauthorised => 403,
                Called::Unreachable => 502,
                Called::NothingNew => 200,
                Called::Ended(outcome) => {
                    self.record_agent_outcome(&run, outcome, "a2a-callback")
                        .await?;
                    200
                }
            },
        )
    }

    // ── Agents of this engine ────────────────────────────────────────────

    async fn run_local_agent(&self, run: &Run) -> Outcome {
        let input = &run.input;
        let mut output = run.output.clone();
        let now = Utc::now().timestamp_millis();
        let started = output["agentStartTime"].as_i64().unwrap_or(now);
        output["agentStartTime"] = started.into();
        let seconds = remote::number(input, "pollIntervalSeconds", 5);
        let known = output["executionId"].as_str().map(String::from);

        let Some(id) = known else {
            let text = |name: &str| input[name].as_str().filter(|text| !text.trim().is_empty());
            let id = match text("executionId") {
                Some(id) => {
                    let Some(prompt) = text("prompt") else {
                        return Outcome::terminal(
                            "AGENT (conductor) requires 'prompt' when resuming an execution",
                        )
                        .with(output);
                    };
                    match self.answer_agent(id, &json!({ "result": prompt })).await {
                        Ok(()) => id.to_string(),
                        Err(e) => return call_failed(&e).with(output),
                    }
                }
                None if text("prompt").is_none() => {
                    return Outcome::terminal("AGENT requires 'prompt'").with(output);
                }
                None => {
                    let mut request = input.clone();
                    if text("idempotencyKey").is_none() {
                        let key = format!(
                            "conductor-agent-{}:{}:{}",
                            run.workflow_id,
                            run.reference,
                            run.iteration()
                        );
                        request["idempotencyKey"] = key.into();
                    }
                    match Box::pin(self.start_agent(&request)).await {
                        Ok(started) => {
                            output["agentName"] = started["agentName"].clone();
                            let id = chat::plain(&started["executionId"]);
                            output["executionId"] = id.as_str().into();
                            describe_run(
                                &mut output,
                                input,
                                &json!({ "executionId": id }),
                                "working",
                            );
                            return Outcome {
                                child: Some(id),
                                ..Outcome::later(output, seconds)
                            };
                        }
                        Err(e) => return call_failed(&e).with(output),
                    }
                }
            };
            output["executionId"] = id.as_str().into();
            return match self.agent_status(&id).await {
                Ok(status) => local_progress(input, output, &status, seconds),
                Err(e) => call_failed(&e).with(output),
            };
        };

        let max_seconds = remote::number(input, "maxDurationSeconds", 86_400);
        if now - started > max_seconds.saturating_mul(1000) {
            self.cancel_agent_run(run, Some(&id), Some("AGENT exceeded max duration"))
                .await;
            let reason = format!(
                "AGENT exceeded max duration of {max_seconds}s without the agent reaching a terminal state"
            );
            return Outcome::terminal(reason).with(output);
        }
        match self.agent_status(&id).await {
            Ok(status) => {
                output["agentPollFailures"] = 0.into();
                local_progress(input, output, &status, seconds)
            }
            Err(e) => {
                let failures = output["agentPollFailures"].as_i64().unwrap_or(0) + 1;
                output["agentPollFailures"] = failures.into();
                if failures < remote::number(input, "maxPollFailures", 30) {
                    return Outcome::later(output, seconds);
                }
                self.cancel_agent_run(run, Some(&id), Some("Conductor agent unreachable"))
                    .await;
                let reason = format!(
                    "Conductor agent unreachable after {failures} consecutive poll failures: {e}"
                );
                Outcome::terminal(reason).with(output)
            }
        }
    }

    async fn cancel_local_agent(&self, input: &Value) -> Outcome {
        let Some(id) = input["executionId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
        else {
            return Outcome::terminal("CANCEL_AGENT requires 'executionId'");
        };
        let reason = input["reason"]
            .as_str()
            .filter(|reason| !reason.trim().is_empty());
        let reason = reason.unwrap_or("Cancelled by CANCEL_AGENT task");
        match Box::pin(self.terminate_workflow(id, Some(reason))).await {
            Ok(()) => Outcome::done(json!({ "executionId": id, "canceled": true })),
            Err(e) => Outcome::failed(format!("Failed to cancel agent execution {id}: {e}")),
        }
    }
}

fn is_local(input: &Value) -> bool {
    input["agentType"]
        .as_str()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("conductor"))
}

fn call_failed(error: &EngineError) -> Outcome {
    match error {
        EngineError::InvalidInput(reason) => Outcome::terminal(reason),
        other => Outcome::failed(format!("Conductor agent call failed: {other}")),
    }
}

fn local_progress(input: &Value, mut output: Value, status: &Value, seconds: i64) -> Outcome {
    let child = Some(chat::plain(&status["executionId"]));
    let reason = |default: &str| {
        status["reasonForIncompletion"]
            .as_str()
            .unwrap_or(default)
            .to_string()
    };
    if status["startTime"].is_number() {
        output["agentStartTime"] = status["startTime"].clone();
    }
    if status["isComplete"] == true {
        output["agentEndTime"] = status["endTime"]
            .as_i64()
            .unwrap_or_else(|| Utc::now().timestamp_millis())
            .into();
    }
    if status["isWaiting"] == true {
        output["waiting"] = true.into();
        if status["pendingTool"].is_object() {
            output["pendingTool"] = status["pendingTool"].clone();
        }
        describe_run(&mut output, input, status, "input-required");
        return Outcome {
            child,
            ..Outcome::done(output)
        };
    }
    match status["status"].as_str().unwrap_or_default() {
        "COMPLETED" => {
            output["output"] = status["output"].clone();
            if let Some(text) = result_text(&status["output"]) {
                output["text"] = text.into();
            }
            describe_run(&mut output, input, status, "completed");
            Outcome {
                child,
                ..Outcome::done(output)
            }
        }
        "TERMINATED" => {
            describe_run(&mut output, input, status, "canceled");
            let reason = reason("Conductor agent execution was canceled");
            Outcome {
                child,
                status: "CANCELED",
                ..Outcome::failed(reason).with(output)
            }
        }
        "FAILED" | "TIMED_OUT" => {
            describe_run(&mut output, input, status, "failed");
            Outcome {
                child,
                ..Outcome::failed(reason("Conductor agent execution failed")).with(output)
            }
        }
        _ => {
            describe_run(&mut output, input, status, "working");
            Outcome {
                child,
                ..Outcome::later(output, seconds)
            }
        }
    }
}

fn result_text(output: &Value) -> Option<String> {
    ["text", "result"]
        .iter()
        .find_map(|name| output[*name].as_str())
        .map(String::from)
}

/// Describe a run of this engine like a remote task, so that workflows read both alike.
fn describe_run(output: &mut Value, input: &Value, status: &Value, state: &str) {
    let id = &status["executionId"];
    let context = input["sessionId"]
        .as_str()
        .filter(|id| !id.trim().is_empty());
    let context = context.map_or_else(|| id.clone(), Value::from);
    let ended = matches!(state, "completed" | "failed" | "canceled");

    let said = result_text(&status["output"]).filter(|text| !text.trim().is_empty());
    let why = matches!(state, "failed" | "canceled")
        .then(|| status["reasonForIncompletion"].as_str())
        .flatten();
    let mut parts = Vec::new();
    if let Some(text) = said.as_deref().or(why) {
        parts.push(json!({ "kind": "text", "text": text }));
    }
    if status["pendingTool"].is_object() {
        parts.push(json!({ "kind": "data", "data": { "pendingTool": status["pendingTool"] } }));
    }
    let mut task_status = json!({ "state": state });
    if !parts.is_empty() {
        task_status["message"] = json!({
            "kind": "message", "role": "agent", "messageId": format!("{}-agent-message", chat::plain(id)),
            "taskId": id, "contextId": context, "parts": parts,
        });
    }
    let time = if ended {
        &output["agentEndTime"]
    } else {
        &status["startTime"]
    };
    if let Some(time) = time
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
    {
        task_status["timestamp"] = time
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into();
    }
    let mut metadata = json!({ "agentType": "conductor", "executionId": id });
    if output["agentName"].is_string() {
        metadata["agentName"] = output["agentName"].clone();
    }
    let mut task = json!({ "kind": "task", "id": id, "contextId": context, "status": task_status, "metadata": metadata });
    if state == "completed" {
        let mut parts = Vec::new();
        if let Some(text) = said {
            parts.push(json!({ "kind": "text", "text": text }));
        }
        if status["output"].as_object().is_some_and(|o| !o.is_empty()) {
            parts.push(json!({ "kind": "data", "data": status["output"] }));
        }
        if !parts.is_empty() {
            task["artifacts"] = json!([{
                "artifactId": format!("{}-result", chat::plain(id)), "name": "Conductor agent result", "parts": parts,
            }]);
        }
    }
    let text = output.get("text").cloned();
    remote::task_output(output, &task);
    // The agent's own text, if it had one, not that of the description.
    if let Some(text) = text {
        output["text"] = text;
    }
}

/// The tool an agent waits for somebody to answer, for `GET /api/agent/{id}/status`.
pub(super) fn waits_for_somebody(task: &TaskResult) -> bool {
    task.status == TaskStatus::InProgress
        && matches!(task.task_type.as_str(), "HUMAN" | "PULL_WORKFLOW_MESSAGES")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_lists_of_types_agree() {
        let list = agent_task_types!();
        let types: Vec<&str> = list
            .trim_matches(['(', ')'])
            .split(',')
            .map(|t| t.trim().trim_matches('\''))
            .collect();
        assert_eq!(types.len(), 10);
        assert!(types.iter().all(|t| is_agent_task(t)), "{types:?}");
    }

    #[test]
    fn a_run_of_this_engine_reads_like_a_remote_task() {
        let status = json!({
            "executionId": "e", "status": "COMPLETED", "isComplete": true, "startTime": 1000, "endTime": 2000,
            "output": { "result": "hi" }
        });
        let outcome = local_progress(&json!({}), json!({ "agentName": "a" }), &status, 5);
        assert_eq!(
            (outcome.status, outcome.child.as_deref()),
            ("COMPLETED", Some("e"))
        );
        let output = outcome.output;
        assert_eq!(
            (&output["text"], &output["state"]),
            (&json!("hi"), &json!("completed"))
        );
        assert_eq!(
            output["task"]["status"]["timestamp"],
            "1970-01-01T00:00:02.000Z"
        );
        assert_eq!(
            output["artifacts"][0]["parts"][1]["data"],
            json!({ "result": "hi" })
        );
    }

    #[test]
    fn an_iteration_is_the_last_suffix() {
        let run = |reference: &str| Run {
            workflow_id: String::new(),
            task_id: String::new(),
            task_type: "AGENT".into(),
            reference: reference.into(),
            input: json!({}),
            output: json!({}),
            metadata: Value::Null,
        };
        assert_eq!(
            (run("a").iteration(), run("a__1__3").iteration()),
            ("0", "3")
        );
    }
}
