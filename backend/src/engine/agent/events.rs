//! What happens in a run of an agent, as a stream of events for `GET /api/agent/stream/{id}`.
//!
//! Events follow from the state of the workflow. After every change, the events that the
//! state implies are offered to a stream in Redis, which takes each of them once. So any
//! server can add to a stream, and any can read it. Agents that an agent calls add to the
//! stream of the first one.

use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex};

use chrono::Utc;
use deadpool_redis::redis;
use serde_json::{Map, Value, json};

use super::service::pending_tool;
use super::task::is_agent_task;
use crate::engine::WorkflowEngine;
use crate::engine::error::EngineError;
use crate::engine::expression::strip_iteration;
use crate::engine::retry::is_queued_type;
use crate::models::{TaskResult, TaskStatus, Workflow, WorkflowDef, WorkflowStatus};

/// Events a stream keeps.
const KEPT: usize = 200;
const KEEP_SECS: i64 = 7 * 86_400;
const KEEP_ENDED_SECS: i64 = 300;

/// Add the events that a stream does not have yet.
/// KEYS: events, state, known. ARGV: events kept, seconds to live while the run goes on and
/// after it, 1 when the run ended, then a key and the JSON of every event.
/// Servers may get here in another order than they read the run, so one that saw it going on
/// does not take back that it ended. `reopen_agent_stream` does.
const ADD_EVENTS: &str = r#"
    for i = 5, #ARGV, 2 do
        if redis.call('SADD', KEYS[3], ARGV[i]) == 1 then
            local id = redis.call('HINCRBY', KEYS[2], 'id', 1)
            redis.call('ZADD', KEYS[1], id, id .. ':' .. ARGV[i + 1])
        end
    end
    redis.call('ZREMRANGEBYRANK', KEYS[1], 0, -(tonumber(ARGV[1]) + 1))
    if ARGV[4] == '1' then
        redis.call('HSET', KEYS[2], 'ended', '1')
    end
    local ended = redis.call('HEXISTS', KEYS[2], 'ended') == 1
    for _, key in ipairs(KEYS) do
        redis.call('EXPIRE', key, ended and ARGV[3] or ARGV[2])
    end
    return 1
"#;

struct Event {
    at: i64,
    /// Names the event, so that it is only added once.
    key: String,
    body: Value,
}

/// Which stream the events of a workflow belong to. `None` for workflows without agents.
static STREAMS: LazyLock<Mutex<lru::LruCache<String, Option<String>>>> = LazyLock::new(|| {
    Mutex::new(lru::LruCache::new(
        NonZeroUsize::new(10_000).expect("not zero"),
    ))
});

fn streams() -> std::sync::MutexGuard<'static, lru::LruCache<String, Option<String>>> {
    STREAMS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn is_agent(metadata: &Value) -> bool {
    match metadata["classifier"]
        .as_str()
        .filter(|c| !c.trim().is_empty())
    {
        Some(classifier) => classifier == "agent",
        None => !metadata["agent_sdk"].is_null() || !metadata["agentDef"].is_null(),
    }
}

/// Whether a workflow may have a stream. Most have none, and must not pay for it.
pub(crate) fn may_have_events(wf: &Workflow, def: &WorkflowDef) -> bool {
    wf.parent_workflow_id.is_some() || def.metadata.as_ref().is_some_and(|m| is_agent(&json!(m)))
}

fn stream_keys(stream: &str) -> [String; 3] {
    ["events", "state", "known"].map(|part| format!("conductor:agent_stream:{{{stream}}}:{part}"))
}

impl WorkflowEngine {
    /// The stream of a workflow, and whether that was not known here yet.
    async fn agent_stream(&self, workflow_id: &str) -> Result<(Option<String>, bool), EngineError> {
        if let Some(known) = streams().get(workflow_id) {
            return Ok((known.clone(), false));
        }
        let row: Option<(Option<String>, Option<Value>)> = sqlx::query_as(
            "SELECT parent_workflow_id, workflow_def->'metadata' FROM workflow WHERE workflow_id = $1",
        )
        .bind(workflow_id)
        .fetch_optional(self.shards.shard_for(workflow_id))
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?;
        let Some((parent, metadata)) = row else {
            return Ok((None, false));
        };
        let of_parent = match parent.filter(|p| !p.is_empty()) {
            Some(parent) => Box::pin(self.agent_stream(&parent)).await?.0,
            None => None,
        };
        let stream = of_parent.or_else(|| {
            metadata
                .is_some_and(|m| is_agent(&m))
                .then(|| workflow_id.to_string())
        });
        streams().put(workflow_id.into(), stream.clone());
        Ok((stream, true))
    }

    /// Offer the events of a workflow to its stream. Agents run without it as well, so a
    /// failure is only logged.
    pub(crate) async fn publish_agent_events(&self, workflow_id: &str) {
        if let Err(e) = self.try_publish_agent_events(workflow_id).await {
            tracing::warn!(workflow_id = %workflow_id, error = %e, "Could not publish the events of an agent");
        }
    }

    async fn try_publish_agent_events(&self, workflow_id: &str) -> Result<(), EngineError> {
        let (Some(stream), is_new) = self.agent_stream(workflow_id).await? else {
            return Ok(());
        };
        let wf = match self.load_workflow(workflow_id).await {
            Ok(wf) => wf,
            Err(EngineError::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let is_root = stream == workflow_id;
        if is_new
            && !is_root
            && let Some(parent) = &wf.parent_workflow_id
        {
            // That it was called comes before what it does.
            Box::pin(self.publish_agent_events(parent)).await;
        }
        let ended = is_root && has_ended(&wf.status);
        self.add_agent_events(&stream, events_of(&wf, &stream), ended)
            .await
    }

    async fn add_agent_events(
        &self,
        stream: &str,
        events: Vec<Event>,
        ended: bool,
    ) -> Result<(), EngineError> {
        let redis_err = |e: String| EngineError::Redis(e);
        let mut conn = self
            .redis
            .pool_for_key(stream)
            .get()
            .await
            .map_err(|e| redis_err(e.to_string()))?;
        let mut command = redis::cmd("EVAL");
        command.arg(ADD_EVENTS).arg(3);
        for key in stream_keys(stream) {
            command.arg(key);
        }
        command
            .arg(KEPT)
            .arg(KEEP_SECS)
            .arg(KEEP_ENDED_SECS)
            .arg(i32::from(ended));
        for event in events {
            command.arg(event.key).arg(event.body.to_string());
        }
        let _: i64 = command
            .query_async(&mut *conn)
            .await
            .map_err(|e| redis_err(e.to_string()))?;
        Ok(())
    }

    /// A run that had ended goes on, and so does its stream.
    pub(crate) async fn reopen_agent_stream(&self, workflow_id: &str) {
        let reopened = async {
            if self.agent_stream(workflow_id).await?.0.as_deref() != Some(workflow_id) {
                return Ok(());
            }
            let redis_err = |e: String| EngineError::Redis(e);
            let pool = self.redis.pool_for_key(workflow_id);
            let mut conn = pool.get().await.map_err(|e| redis_err(e.to_string()))?;
            let [_, state, _] = stream_keys(workflow_id);
            let mut command = redis::cmd("HDEL");
            command.arg(state).arg("ended");
            let _: i64 = command
                .query_async(&mut *conn)
                .await
                .map_err(|e| redis_err(e.to_string()))?;
            Ok::<(), EngineError>(())
        };
        if let Err(e) = reopened.await {
            tracing::warn!(workflow_id = %workflow_id, error = %e, "Could not reopen the events of an agent");
        }
    }

    /// Add one event that does not follow from the state of the workflow.
    async fn add_agent_event(&self, workflow_id: &str, body: Value) -> Result<(), EngineError> {
        let stream = self
            .agent_stream(workflow_id)
            .await?
            .0
            .unwrap_or_else(|| workflow_id.into());
        let event = Event {
            at: 0,
            key: uuid::Uuid::new_v4().to_string(),
            body: with_run(body, workflow_id, None),
        };
        self.add_agent_events(&stream, vec![event], false).await
    }

    /// Say that a run was paused.
    pub(crate) async fn publish_agent_pause(&self, workflow_id: &str) {
        let paused = async {
            if self.agent_stream(workflow_id).await?.0.is_some() {
                self.add_agent_event(workflow_id, json!({ "type": "waiting", "pendingTool": {} }))
                    .await?;
            }
            Ok::<(), EngineError>(())
        };
        if let Err(e) = paused.await {
            tracing::warn!(workflow_id = %workflow_id, error = %e, "Could not publish that an agent was paused");
        }
    }

    /// Add an event that a framework outside the engine reports. Unknown ones are ignored.
    pub(crate) async fn push_agent_event(
        &self,
        workflow_id: &str,
        event: &Value,
    ) -> Result<(), EngineError> {
        let text = |name: &str| super::chat::plain(&event[name]);
        let body = match event["type"].as_str().unwrap_or_default() {
            "thinking" => json!({ "content": text("content") }),
            "tool_call" => json!({ "toolName": text("toolName"), "args": event["args"] }),
            "tool_result" => json!({ "toolName": text("toolName"), "result": event["result"] }),
            "context_condensed" => json!({
                "content": text("trigger"),
                "messagesBefore": event["messagesBefore"].as_i64().unwrap_or(0),
                "messagesAfter": event["messagesAfter"].as_i64().unwrap_or(0),
                "exchangesCondensed": event["exchangesCondensed"].as_i64().unwrap_or(0),
            }),
            kind @ ("subagent_start" | "subagent_stop") => {
                let who = ["subWorkflowId", "agentId"]
                    .iter()
                    .find_map(|name| event[*name].as_str())
                    .unwrap_or("unknown");
                if kind == "subagent_start" {
                    json!({ "target": who, "content": text("prompt") })
                } else {
                    json!({ "target": who, "result": event["result"] })
                }
            }
            _ => return Ok(()),
        };
        let mut body = body;
        body["type"] = event["type"].clone();
        self.add_agent_event(workflow_id, body).await
    }

    /// The stream that `workflow_id` reads. Fails when there is no such workflow.
    pub(crate) async fn open_agent_stream(&self, workflow_id: &str) -> Result<String, EngineError> {
        self.get_workflow_status(workflow_id, false).await?;
        self.publish_agent_events(workflow_id).await;
        Ok(self
            .agent_stream(workflow_id)
            .await?
            .0
            .unwrap_or_else(|| workflow_id.into()))
    }

    /// The events after `after` with their numbers, and whether no more will come.
    pub(crate) async fn read_agent_stream(
        &self,
        stream: &str,
        after: u64,
    ) -> Result<(Vec<(u64, Value)>, bool), EngineError> {
        let redis_err = |e: String| EngineError::Redis(e);
        let mut conn = self
            .redis
            .pool_for_key(stream)
            .get()
            .await
            .map_err(|e| redis_err(e.to_string()))?;
        let [events, state, _] = stream_keys(stream);
        // In one transaction, so that no event is missed when the stream ends between the two.
        let (events, ended): (Vec<String>, Option<String>) = redis::pipe()
            .atomic()
            .zrangebyscore(events, format!("({after}"), "+inf")
            .hget(state, "ended")
            .query_async(&mut *conn)
            .await
            .map_err(|e| redis_err(e.to_string()))?;
        let events = events.iter().filter_map(|event| {
            let (id, body) = event.split_once(':')?;
            let id: u64 = id.parse().ok()?;
            let mut body: Value = serde_json::from_str(body).ok()?;
            body["id"] = id.into();
            Some((id, body))
        });
        Ok((events.collect(), ended.is_some()))
    }
}

fn has_ended(status: &WorkflowStatus) -> bool {
    !matches!(status, WorkflowStatus::Running | WorkflowStatus::Paused)
}

/// Complete an event. Fields without a value are left out.
fn with_run(body: Value, run: &str, at: Option<i64>) -> Value {
    let mut fields = match body {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    fields.retain(|_, value| !value.is_null());
    fields.entry("executionId").or_insert(run.into());
    fields.insert(
        "timestamp".into(),
        at.unwrap_or_else(|| Utc::now().timestamp_millis()).into(),
    );
    Value::Object(fields)
}

/// Everything that has happened so far, in order.
fn events_of(wf: &Workflow, stream: &str) -> Vec<Event> {
    let mut events = Vec::new();
    let id = &wf.workflow_id;
    let mut add = |at: Option<i64>, key: String, body: Value| {
        let at = at.unwrap_or(0);
        events.push(Event {
            at,
            key,
            body: with_run(body, id, Some(at)),
        });
    };
    let is_root = stream == id;
    if !is_root {
        let name = wf
            .workflow_name
            .strip_suffix("_wf")
            .unwrap_or(&wf.workflow_name);
        let parent = wf.parent_workflow_id.as_deref().unwrap_or(stream);
        let body =
            json!({ "type": "handoff", "target": handoff_target(name), "executionId": parent });
        add(Some(wf.start_time), format!("{id}:start"), body);
    }
    for task in &wf.tasks {
        let (task_id, reference) = (&task.task_id, &task.reference_task_name);
        let scheduled = task.scheduled_time.or(task.start_time);
        let started = match task.task_type.as_str() {
            "LLM_CHAT_COMPLETE" => {
                let condensed = &task.input_data["_condensation"];
                if condensed.is_object() && task.retry_count == 0 {
                    let mut body = condensed.clone();
                    body["type"] = "context_condensed".into();
                    body["content"] = body["trigger"].take();
                    add(scheduled, format!("{task_id}:condensed"), body);
                }
                Some(json!({ "type": "thinking", "content": reference }))
            }
            "PULL_WORKFLOW_MESSAGES" => {
                Some(json!({ "type": "waiting", "pendingTool": { "taskRefName": reference } }))
            }
            "HUMAN" => Some(json!({ "type": "waiting", "pendingTool": pending_tool(task) })),
            "SUB_WORKFLOW" => {
                Some(json!({ "type": "handoff", "target": handoff_target(reference) }))
            }
            _ => None,
        };
        if let Some(body) = started {
            add(scheduled, format!("{task_id}:start"), body);
        }
        for (part, body) in ended(task).into_iter().enumerate() {
            add(
                task.end_time.or(task.update_time),
                format!("{task_id}:end{part}"),
                body,
            );
        }
    }
    let end = format!("{id}:{}", wf.end_time.unwrap_or(0));
    match wf.status {
        WorkflowStatus::Running | WorkflowStatus::Paused => {}
        WorkflowStatus::Completed => {
            if is_root {
                add(
                    wf.end_time,
                    end,
                    json!({ "type": "done", "output": wf.output }),
                );
            }
        }
        _ => {
            let reason = wf
                .reason_for_incompletion
                .as_deref()
                .filter(|r| !r.is_empty());
            let reason = reason.unwrap_or("Workflow terminated");
            add(
                wf.end_time,
                end,
                json!({ "type": "error", "toolName": "workflow", "content": reason }),
            );
        }
    }
    // Stable, so that what happens at the same time keeps the order of the tasks. The end
    // of the workflow stays last, whatever the clocks of the servers say.
    let ends = events
        .pop_if(|_| has_ended(&wf.status) && (is_root || wf.status != WorkflowStatus::Completed));
    events.sort_by_key(|event| event.at);
    events.extend(ends);
    events
}

/// The events of a task that has ended.
fn ended(task: &TaskResult) -> Vec<Value> {
    let reference = &task.reference_task_name;
    let output = &task.output_data;
    match task.status {
        TaskStatus::Failed | TaskStatus::FailedWithTerminalError => {
            vec![
                json!({ "type": "error", "toolName": reference, "content": task.reason_for_incompletion }),
            ]
        }
        TaskStatus::TimedOut => {
            vec![json!({ "type": "error", "toolName": reference, "content": "Task timed out" })]
        }
        TaskStatus::Completed
            if reference.contains("guardrail") && output["passed"].is_boolean() =>
        {
            if output["passed"] == true {
                vec![json!({ "type": "guardrail_pass", "guardrailName": reference })]
            } else {
                vec![
                    json!({ "type": "guardrail_fail", "guardrailName": reference, "content": output["message"] }),
                ]
            }
        }
        TaskStatus::Completed if is_tool(task) => {
            let input = &task.input_data;
            let name = ["_agent_tool_name", "method"]
                .iter()
                .find_map(|name| input[*name].as_str());
            let name = name.unwrap_or(&task.task_def_name);
            let result = Some(&output["result"])
                .filter(|r| !r.is_null())
                .unwrap_or(output);
            vec![
                json!({ "type": "tool_call", "toolName": name, "args": input }),
                json!({ "type": "tool_result", "toolName": name, "result": result }),
            ]
        }
        _ => vec![],
    }
}

/// Tools are what workers and people do for an agent. Those the engine runs itself only
/// show in the run, as with Conductor.
fn is_tool(task: &TaskResult) -> bool {
    let kind = task.task_type.as_str();
    !task.reference_task_name.contains("_fw_")
        && (kind == "HUMAN" || (is_queued_type(kind) && kind != "HTTP" && !is_agent_task(kind)))
}

/// The agent that a reference like `team_handoff_0_writer__2` names.
fn handoff_target(reference: &str) -> &str {
    static NAMED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^.+?_(?:handoff|agent|step|sequential|parallel|round_robin|router|swarm|random|manual)_\d+_(.*)$",
        )
        .expect("valid expression")
    });
    static NUMBERED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^\d+_(.*)$").expect("valid expression"));
    let name = strip_iteration(reference).unwrap_or(reference);
    let found = NAMED.captures(name).or_else(|| NUMBERED.captures(name));
    found
        .and_then(|groups| groups.get(1))
        .map_or(name, |group| group.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflow(status: &str, tasks: Value) -> Workflow {
        serde_json::from_value(json!({
            "workflowId": "w", "workflowName": "helper_wf", "workflowVersion": 1, "status": status, "input": {},
            "output": { "result": "bye" }, "tasks": tasks, "createTime": 1, "startTime": 1, "endTime": 5, "updateTime": 5,
        }))
        .unwrap()
    }

    fn task(reference: &str, kind: &str, status: &str, times: (i64, i64)) -> Value {
        json!({
            "taskId": reference, "workflowInstanceId": "w", "taskType": kind, "taskDefName": "look_up",
            "referenceTaskName": reference, "status": status, "inputData": { "q": 1 }, "outputData": { "result": "r" },
            "scheduledTime": times.0, "endTime": times.1, "seq": 0,
        })
    }

    fn types(events: &[Event]) -> Vec<&str> {
        events
            .iter()
            .map(|e| e.body["type"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_run_is_told_in_order() {
        let wf = workflow(
            "COMPLETED",
            json!([
                task("llm__1", "LLM_CHAT_COMPLETE", "COMPLETED", (1, 2)),
                task("c_0__1", "SIMPLE", "COMPLETED", (2, 3)),
                task("hook", "HTTP", "COMPLETED", (2, 3)),
                task("llm__2", "LLM_CHAT_COMPLETE", "COMPLETED", (3, 9)),
            ]),
        );
        let events = events_of(&wf, "w");
        assert_eq!(
            types(&events),
            ["thinking", "tool_call", "tool_result", "thinking", "done"]
        );
        assert_eq!(events[1].body["toolName"], "look_up");
        assert_eq!(events[4].body["output"]["result"], "bye");
    }

    #[test]
    fn an_agent_of_a_team_only_says_that_it_started_and_failed() {
        let events = events_of(&workflow("COMPLETED", json!([])), "root");
        assert_eq!(
            (types(&events), &events[0].body["target"]),
            (vec!["handoff"], &json!("helper"))
        );
        assert_eq!(events[0].body["executionId"], "root");
        assert_eq!(
            types(&events_of(&workflow("FAILED", json!([])), "root")),
            ["handoff", "error"]
        );
        let failed = events_of(&workflow("FAILED", json!([])), "root");
        assert_eq!(failed[1].body["executionId"], "w");
    }

    #[test]
    fn handoffs_name_the_agent() {
        for (reference, target) in [
            ("team_handoff_0_writer__2", "writer"),
            ("team_round_robin_1_b_c", "b_c"),
            ("0_first", "first"),
            ("call_0_0__1", "call_0_0"),
            ("team_router", "team_router"),
        ] {
            assert_eq!(handoff_target(reference), target);
        }
    }

    #[test]
    fn plain_workflows_are_not_agents() {
        assert!(!is_agent(&Value::Null));
        assert!(!is_agent(
            &json!({ "classifier": "workflow", "agent_sdk": "x" })
        ));
        assert!(is_agent(&json!({ "agent_sdk": "conductor" })));
    }
}
