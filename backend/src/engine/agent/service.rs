//! What clients do with agents: deploy, start, watch, steer and end them.

use std::collections::{HashMap, HashSet};

use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::config::{AgentConfig, Object, Strategy, text};
use super::describe::{AgentRequest, Described, needed_workers};
use super::normalize::normalize;
use super::{chat, compile};
use crate::engine::WorkflowEngine;
use crate::engine::error::EngineError;
use crate::engine::is_task_terminal;
use crate::engine::rerun::has_ended;
use crate::engine::search::WorkflowSearch;
use crate::models::{
    RetryLogic, StartWorkflowRequest, TaskDef, TaskResult, TaskStatus, TaskUpdateRequest, Workflow,
    WorkflowDef, WorkflowTask,
};

/// Marks a workflow that something outside the engine runs. The engine only records it.
const TRACKED: &str = "tracked_externally";

pub(crate) fn is_tracked(def: &WorkflowDef) -> bool {
    def.tasks.is_empty()
        && def
            .metadata
            .as_ref()
            .is_some_and(|m| m.get(TRACKED) == Some(&Value::Bool(true)))
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StartRequest {
    #[serde(flatten)]
    agent: AgentRequest,
    prompt: Option<String>,
    model: Option<String>,
    session_id: Option<String>,
    media: Option<Vec<Option<String>>>,
    context: Option<Object>,
    idempotency_key: Option<String>,
    timeout_seconds: Option<i64>,
    run_id: Option<String>,
    #[serde(rename = "static_plan")]
    static_plan: Option<Object>,
}

/// What to search runs of agents for.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct RunSearch {
    start: i64,
    size: i64,
    sort: String,
    free_text: Option<String>,
    status: Option<String>,
    agent_name: Option<String>,
    session_id: Option<String>,
    classifier: Option<String>,
}

impl Default for RunSearch {
    fn default() -> Self {
        Self {
            start: 0,
            size: 20,
            sort: "startTime:DESC".into(),
            free_text: None,
            status: None,
            agent_name: None,
            session_id: None,
            classifier: None,
        }
    }
}

fn db_err(e: sqlx::Error) -> EngineError {
    EngineError::Database(e.to_string())
}

fn invalid<T>(message: &str) -> Result<T, EngineError> {
    Err(EngineError::InvalidInput(message.into()))
}

fn filled(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

fn as_definition(definition: &Value) -> Result<WorkflowDef, EngineError> {
    let mut definition = definition.clone();
    if let Some(fields) = definition.as_object_mut() {
        fields.entry("timeoutPolicy").or_insert("ALERT_ONLY".into());
        fields.entry("enforceSchema").or_insert(true.into());
    }
    serde_json::from_value(definition).map_err(|e| EngineError::Serde(e.to_string()))
}

/// Read an agent that a client sent inside of something else.
fn embedded_agent(config: &Object) -> Result<AgentConfig, EngineError> {
    let framework = ["_framework", "framework"]
        .iter()
        .find_map(|key| config.get(*key)?.as_str());
    match framework.filter(|f| !f.is_empty()) {
        Some(framework) => normalize(framework, config),
        None => serde_json::from_value(json!(config))
            .map_err(|e| EngineError::InvalidInput(format!("agentConfig: {e}"))),
    }
}

impl WorkflowEngine {
    // ── Definitions ──

    /// Register an agent, with everything it needs to run.
    async fn register_agent(
        &self,
        request: &AgentRequest,
        timeout: Option<i64>,
    ) -> Result<Described, EngineError> {
        if request.framework.as_deref() == Some("skill")
            && request.raw_config.is_none()
            && request.skill_ref.is_some()
        {
            return Err(EngineError::Internal(
                "Skill registry is not available".into(),
            ));
        }
        let mut agent = request.agent()?;
        if let Some(seconds) = timeout.filter(|seconds| *seconds > 0) {
            agent.timeout_seconds = seconds;
        }
        self.register_agents_as_tools(&mut agent).await?;
        let described = request.describe_agent(agent)?;
        self.register_workflow_def(&as_definition(&described.definition)?)
            .await?;
        self.register_agent_tasks(&described.agent).await?;
        Ok(described)
    }

    /// Agents that an agent uses as tools run as workflows of their own.
    async fn register_agents_as_tools(&self, agent: &mut AgentConfig) -> Result<(), EngineError> {
        let tools = agent
            .tools
            .iter_mut()
            .flatten()
            .filter(|t| t.tool_type.as_deref() == Some("agent_tool"));
        for config in tools.filter_map(|t| t.config.as_mut()) {
            let Some(Value::Object(child)) = config.get("agentConfig") else {
                continue;
            };
            let mut child = embedded_agent(child)?;
            Box::pin(self.register_agents_as_tools(&mut child)).await?;
            let definition = as_definition(&compile(&child)?)?;
            self.register_workflow_def(&definition).await?;
            self.register_agent_tasks(&child).await?;
            config.insert("workflowName".into(), definition.name.into());
        }
        for member in agent.agents.iter_mut().flatten().filter(|a| !a.external) {
            Box::pin(self.register_agents_as_tools(member)).await?;
        }
        Ok(())
    }

    async fn register_agent_tasks(&self, agent: &AgentConfig) -> Result<(), EngineError> {
        for (name, credentials) in worker_tasks(agent) {
            let def = json!({
                "name": name, "retryCount": 2, "retryDelaySeconds": 2, "retryLogic": RetryLogic::LinearBackoff,
                "timeoutSeconds": 0, "responseTimeoutSeconds": 3600, "timeoutPolicy": "RETRY",
                "runtimeMetadata": credentials,
            });
            let def: TaskDef =
                serde_json::from_value(def).map_err(|e| EngineError::Serde(e.to_string()))?;
            self.register_task_def(&def).await?;
        }
        Ok(())
    }

    pub(crate) async fn deploy_agent(&self, request: &AgentRequest) -> Result<Value, EngineError> {
        let described = self.register_agent(request, None).await?;
        Ok(
            json!({ "agentName": described.definition["name"], "requiredWorkers": described.workers }),
        )
    }

    async fn agent_definition(
        &self,
        name: &str,
        version: Option<i32>,
    ) -> Result<WorkflowDef, EngineError> {
        self.get_workflow_def(name, version)
            .await
            .map_err(|e| match e {
                EngineError::NotFound(_) => {
                    let version = version.map(|v| format!(" v{v}")).unwrap_or_default();
                    EngineError::NotFound(format!("Agent not found: {name}{version}"))
                }
                e => e,
            })
    }

    /// The description an agent was made from.
    pub(crate) async fn agent_source(
        &self,
        name: &str,
        version: Option<i32>,
    ) -> Result<Value, EngineError> {
        let def = self.agent_definition(name, version).await?;
        source_of(&def)
            .map(|source| json!(source))
            .ok_or_else(|| EngineError::NotFound(format!("No agent definition found for: {name}")))
    }

    pub(crate) async fn delete_agent(
        &self,
        name: &str,
        version: Option<i32>,
    ) -> Result<(), EngineError> {
        let version = match version {
            Some(version) => version,
            None => self.agent_definition(name, None).await?.version,
        };
        self.delete_workflow_def(name, version).await
    }

    /// The latest version of every agent.
    async fn agents(&self) -> Result<Vec<WorkflowDef>, EngineError> {
        let mut latest: Vec<WorkflowDef> = Vec::new();
        // They come sorted by name and version.
        for def in self.list_workflow_defs().await? {
            match latest.last_mut() {
                Some(last) if last.name == def.name => *last = def,
                _ => latest.push(def),
            }
        }
        latest.retain(is_agent_def);
        Ok(latest)
    }

    pub(crate) async fn list_agents(&self) -> Result<Vec<Value>, EngineError> {
        let agents = self.agents().await?;
        let times = self.workflow_def_summaries(None).await?;
        let times: HashMap<(&str, i32), _> = times
            .iter()
            .map(|t| ((t.name.as_str(), t.version), t))
            .collect();
        Ok(agents
            .iter()
            .map(|def| {
                let metadata = |key: &str| def.metadata.as_ref().and_then(|m| m.get(key));
                let time = times.get(&(def.name.as_str(), def.version));
                let content = serde_json::to_vec(&json!(def)).unwrap_or_default();
                let checksum: String = Sha256::digest(&content)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                let mut summary = json!({
                    "name": def.name,
                    "version": def.version,
                    "type": metadata("agent_sdk"),
                    "tags": metadata("agent_capabilities").filter(|tags| tags.is_array()),
                    "createTime": time.map(|t| t.create_time),
                    "updateTime": time.map(|t| t.update_time),
                    "description": def.description,
                    "checksum": checksum,
                    "schemaVersion": def.schema_version,
                    "restartable": def.restartable,
                    "workflowStatusListenerEnabled": def.workflow_status_listener_enabled,
                    "ownerEmail": def.owner_email,
                    "inputParameters": def.input_parameters,
                    "outputParameters": def.output_parameters,
                    "timeoutPolicy": def.timeout_policy,
                    "timeoutSeconds": def.timeout_seconds,
                    "failureWorkflow": def.failure_workflow,
                });
                drop_nulls(&mut summary);
                summary
            })
            .collect())
    }

    // ── Start ──

    /// Start an agent that is registered, or register the one that is described and start it.
    pub(crate) async fn start_agent(&self, request: &Value) -> Result<Value, EngineError> {
        let request: StartRequest = serde_json::from_value(request.clone())
            .map_err(|e| EngineError::InvalidInput(format!("Invalid start request: {e}")))?;
        request.check()?;
        let timeout = request.timeout_seconds.filter(|seconds| *seconds > 0);

        let (agent, definition, source) = if let Some(name) = filled(&request.agent.name) {
            let registered = self.agent_definition(name, request.agent.version).await?;
            if !is_agent_def(&registered) {
                return Err(EngineError::NotFound(format!("Agent not found: {name}")));
            }
            let source = source_of(&registered).cloned().ok_or_else(|| {
                EngineError::Internal(format!(
                    "Registered agent definition is missing metadata.agentDef: {} v{}",
                    registered.name, registered.version
                ))
            })?;
            let sdk = registered
                .metadata
                .as_ref()
                .and_then(|m| m.get("agent_sdk")?.as_str());
            let mut agent = match sdk.filter(|sdk| !sdk.trim().is_empty() && *sdk != "conductor") {
                Some(sdk) => normalize(sdk, &source)?,
                None => serde_json::from_value(json!(source))
                    .map_err(|e| EngineError::Serde(e.to_string()))?,
            };
            agent.mark_claude_code();
            let mut definition = registered.clone();
            if let Some(model) = filled(&request.model) {
                agent.model = Some(model.into());
                self.register_agents_as_tools(&mut agent).await?;
                definition = as_definition(&compile(&agent)?)?;
                definition.name = registered.name;
                definition.version = registered.version;
                self.register_agent_tasks(&agent).await?;
            }
            if let Some(seconds) = timeout {
                definition.timeout_seconds = seconds;
            }
            (agent, definition, Some(source))
        } else {
            let described = self.register_agent(&request.agent, timeout).await?;
            let definition = as_definition(&described.definition)?;
            (
                described.agent,
                definition,
                request.agent.raw_config.clone(),
            )
        };

        let workers = needed_workers(&json!(definition), &agent);
        let name = definition.name.clone();
        let key = filled(&request.idempotency_key).filter(|key| !key.trim().is_empty());
        // The same key always gives the same id, and an id is only started once.
        let id = match key {
            Some(key) => name_based_id(&format!("agent:{name}:{key}")),
            None => uuid::Uuid::new_v4().to_string(),
        };
        let domains = filled(&request.run_id)
            .filter(|run| !run.trim().is_empty())
            .map(|run| {
                let domains = workers
                    .iter()
                    .map(|worker| (worker.clone(), run.to_string()));
                domains.collect::<HashMap<_, _>>()
            });
        let start = json!({
            "name": name, "version": definition.version, "workflowDef": definition, "correlationId": key,
            "input": request.input(source.as_ref()), "taskToDomain": domains.unwrap_or_default(),
        });
        let start: StartWorkflowRequest =
            serde_json::from_value(start).map_err(|e| EngineError::Serde(e.to_string()))?;
        let id = self.start_workflow_with_id(&start, id).await?;
        self.publish_agent_events(&id).await;
        Ok(json!({ "executionId": id, "agentName": name, "requiredWorkers": workers }))
    }

    // ── Runs ──

    pub(crate) async fn agent_status(&self, id: &str) -> Result<Value, EngineError> {
        let wf = self.get_workflow(id).await?;
        let complete = has_ended(&wf.status);
        let open = |t: &&TaskResult| {
            matches!(t.task_type.as_str(), "HUMAN" | "PULL_WORKFLOW_MESSAGES")
                && t.status == TaskStatus::InProgress
        };
        let pending = wf.tasks.iter().find(open);
        let mut status = json!({
            "executionId": id,
            "status": wf.status,
            "isComplete": complete,
            "isRunning": wf.status == crate::models::WorkflowStatus::Running,
            "isWaiting": pending.is_some(),
            "output": complete.then_some(&wf.output),
            "reasonForIncompletion": wf.reason_for_incompletion,
            "startTime": wf.start_time,
            "endTime": wf.end_time,
        });
        drop_nulls(&mut status);
        if let Some(task) = pending {
            status["pendingTool"] = pending_tool(task);
        }
        Ok(status)
    }

    pub(crate) async fn agent_run_detail(&self, id: &str) -> Result<Value, EngineError> {
        let wf = self.get_workflow(id).await?;
        let mut detail = summary_of(&wf);
        if let Some(task) = wf.tasks.iter().rev().find(|t| !is_task_terminal(&t.status)) {
            detail["currentTask"] = json!({
                "taskRefName": task.reference_task_name,
                "taskType": task.task_type,
                "status": task.status,
                "inputData": task.input_data,
                "outputData": task.output_data,
            });
        }
        Ok(detail)
    }

    /// A run with its tasks and the tokens it used.
    pub(crate) async fn agent_run_overview(&self, id: &str) -> Result<Value, EngineError> {
        let wf = self.get_workflow(id).await?;
        let mut run = summary_of(&wf);
        run["startTime"] = wf.start_time.into();
        run["endTime"] = wf.end_time.unwrap_or(0).into();
        let tasks = wf.tasks.iter().map(|task| {
            let mut detail = json!({
                "taskType": task.task_type,
                "referenceTaskName": task.reference_task_name,
                "status": task.status,
                "subWorkflowId": task.sub_workflow_id,
                "outputData": task.output_data,
            });
            drop_nulls(&mut detail);
            detail
        });
        run["tasks"] = tasks.collect();
        let mut tokens = Tokens::default();
        if tokens.add(&wf) {
            run["tokenUsage"] = tokens.json();
        }
        Ok(run)
    }

    /// The whole workflow, and the tokens used by it and all agents it called.
    pub(crate) async fn full_agent_run(&self, id: &str) -> Result<Value, EngineError> {
        let wf = self.get_workflow(id).await?;
        let children = |wf: &Workflow| {
            wf.tasks
                .iter()
                .filter_map(|t| t.sub_workflow_id.clone())
                .collect::<Vec<_>>()
        };
        let mut tokens = Tokens::default();
        tokens.add(&wf);
        let mut seen = HashSet::from([id.to_string()]);
        let mut open = children(&wf);
        while let Some(child) = open.pop() {
            if !seen.insert(child.clone()) {
                continue;
            }
            match self.get_workflow(&child).await {
                Ok(child) => {
                    tokens.add(&child);
                    open.extend(children(&child));
                }
                Err(EngineError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        let mut run = serde_json::to_value(&wf).map_err(|e| EngineError::Serde(e.to_string()))?;
        run["aggregateTokenUsage"] = tokens.json();
        Ok(run)
    }

    pub(crate) async fn search_agent_runs(&self, search: &RunSearch) -> Result<Value, EngineError> {
        let classifiers: Vec<&str> = search
            .classifier
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .collect();
        let classifiers = classifiers
            .into_iter()
            .filter(|c| !c.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        let agent = filled(&search.agent_name);
        let query = if classifiers.is_empty() {
            let names = match agent {
                Some(name) => vec![name.to_string()],
                None => self
                    .agents()
                    .await?
                    .into_iter()
                    .map(|def| def.name)
                    .collect(),
            };
            if names.is_empty() {
                return Ok(json!({ "totalHits": 0, "results": [] }));
            }
            format!("workflowType IN ({})", names.join(","))
        } else {
            let by_name = agent
                .map(|name| format!(" AND workflowType = '{name}'"))
                .unwrap_or_default();
            format!("classifier IN ({classifiers}){by_name}")
        };
        let found = self
            .search_workflows(WorkflowSearch {
                query: Some(&query),
                free_text: filled(&search.session_id).or(search.free_text.as_deref()),
                status: filled(&search.status),
                name: None,
                by_tasks: false,
                tags: None,
                root_only: false,
                start: search.start,
                size: search.size,
                sort: Some(&search.sort),
                cursor: None,
            })
            .await?;
        let as_map = |text: Option<String>| {
            let value = text.and_then(|text| serde_json::from_str::<Value>(&text).ok());
            value.map_or_else(|| "{}".to_string(), |value| java_text(&value))
        };
        let results: Vec<Value> = found
            .results
            .into_iter()
            .map(|run| {
                let mut summary = json!({
                    "executionId": run.workflow_id,
                    "agentName": run.workflow_type,
                    "version": run.version,
                    "status": run.status,
                    "startTime": run.start_time,
                    "updateTime": run.update_time,
                    "endTime": run.end_time,
                    "executionTime": run.execution_time,
                    "input": as_map(run.input),
                    "output": as_map(run.output),
                    "reasonForIncompletion": run.reason_for_incompletion,
                    "createdBy": run.created_by.filter(|by| !by.is_empty()),
                });
                drop_nulls(&mut summary);
                summary
            })
            .collect();
        Ok(json!({ "totalHits": found.total_hits, "results": results }))
    }

    pub(crate) async fn agent_run_tasks(
        &self,
        id: &str,
        statuses: &[String],
        start: usize,
        count: usize,
    ) -> Result<Value, EngineError> {
        let mut tasks = self.get_workflow(id).await?.tasks;
        let mut summary: Map<String, Value> = Map::new();
        for task in &tasks {
            let number = summary.entry(task.status.to_string()).or_insert(json!(0));
            *number = (number.as_i64().unwrap_or(0) + 1).into();
        }
        if !statuses.is_empty() {
            tasks.retain(|task| statuses.contains(&task.status.to_string()));
        }
        let total = tasks.len();
        let page: Vec<TaskResult> = tasks.into_iter().skip(start).take(count).collect();
        Ok(json!({ "results": page, "totalHits": total, "summary": summary }))
    }

    /// Delete runs of agents that ended at least `days` ago.
    pub(crate) async fn prune_agent_runs(
        &self,
        days: i64,
        archive: bool,
    ) -> Result<u64, EngineError> {
        if days < 1 {
            return invalid(&format!(
                "pruneExecutions: olderThanDays must be >= 1, got {days}"
            ));
        }
        let cutoff = Duration::try_days(days).and_then(|days| Utc::now().checked_sub_signed(days));
        let Some(cutoff) = cutoff else {
            return Ok(0);
        };
        let names: Vec<String> = self
            .agents()
            .await?
            .into_iter()
            .map(|def| def.name)
            .collect();
        let mut deleted = 0;
        for shard in self.shards.all_shards() {
            let old: Vec<String> = sqlx::query_scalar(
                "SELECT workflow_id FROM workflow WHERE workflow_name = ANY($1) AND end_time < $2 \
                 AND status IN ('COMPLETED', 'FAILED', 'TERMINATED', 'TIMED_OUT') ORDER BY end_time",
            )
            .bind(&names)
            .bind(cutoff)
            .fetch_all(shard)
            .await
            .map_err(db_err)?;
            for id in old {
                match self.delete_workflow(&id, archive).await {
                    Ok(()) => deleted += 1,
                    Err(e) => {
                        tracing::warn!(workflow_id = %id, error = %e, "Could not delete an old run of an agent")
                    }
                }
            }
        }
        Ok(deleted)
    }

    // ── Steering ──

    /// Answer the question that a run waits with.
    pub(crate) async fn answer_agent(&self, id: &str, answer: &Value) -> Result<(), EngineError> {
        let wf = self.get_workflow(id).await?;
        let waits = |t: &&TaskResult| t.task_type == "HUMAN" && t.status == TaskStatus::InProgress;
        let Some(task) = wf.tasks.iter().find(waits) else {
            return Err(EngineError::Internal(format!(
                "No pending HUMAN task found in execution {id}"
            )));
        };
        let mut output = task.output_data.as_object().cloned().unwrap_or_default();
        output.extend(answer.as_object().cloned().unwrap_or_default());
        self.report_agent_task(
            task,
            TaskStatus::Completed,
            Some(Value::Object(output)),
            None,
        )
        .await
    }

    async fn report_agent_task(
        &self,
        task: &TaskResult,
        status: TaskStatus,
        output: Option<Value>,
        worker: Option<&str>,
    ) -> Result<(), EngineError> {
        self.update_task(&TaskUpdateRequest {
            task_id: task.task_id.clone(),
            workflow_instance_id: task.workflow_instance_id.clone(),
            status,
            output_data: output.unwrap_or_else(|| task.output_data.clone()),
            worker_id: worker.map(String::from),
            ..Default::default()
        })
        .await
        .map(drop)
    }

    /// Report the latest task with this reference.
    pub(crate) async fn update_agent_task(
        &self,
        id: &str,
        reference: &str,
        status: &str,
        worker: &str,
        output: Option<Value>,
    ) -> Result<(), EngineError> {
        let wf = self.get_workflow(id).await?;
        let Some(task) = wf
            .tasks
            .iter()
            .rev()
            .find(|t| t.reference_task_name == reference)
        else {
            return Err(EngineError::NotFound(format!(
                "Task not found: {reference}"
            )));
        };
        let status = match status {
            "IN_PROGRESS" => TaskStatus::InProgress,
            "FAILED" => TaskStatus::Failed,
            "FAILED_WITH_TERMINAL_ERROR" => TaskStatus::FailedWithTerminalError,
            "COMPLETED" => TaskStatus::Completed,
            other => {
                return invalid(&format!(
                    "No enum constant com.netflix.conductor.common.metadata.tasks.TaskResult.Status.{other}"
                ));
            }
        };
        self.report_agent_task(task, status, output, Some(worker))
            .await
    }

    /// Set a variable that the loop of an agent looks at between two turns.
    pub(crate) async fn tell_agent(
        &self,
        id: &str,
        variable: &str,
        value: Value,
    ) -> Result<(), EngineError> {
        let variables = json!({ variable: value });
        let updated = sqlx::query(
            "UPDATE workflow SET variables = variables || $2, update_time = NOW() WHERE workflow_id = $1",
        )
        .bind(id)
        .bind(&variables)
        .execute(self.shards.shard_for(id))
        .await
        .map_err(db_err)?;
        if updated.rows_affected() == 0 {
            return Err(EngineError::NotFound(format!(
                "No agent execution found: {id}"
            )));
        }
        Ok(())
    }

    pub(crate) async fn cancel_agent(
        &self,
        id: &str,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        self.terminate_workflow(id, Some(reason.unwrap_or("Cancelled by user")))
            .await
    }

    // ── Runs of frameworks outside the engine ──

    /// Record a task that something outside the engine works on.
    pub(crate) async fn inject_agent_task(
        &self,
        id: &str,
        request: &Value,
    ) -> Result<Value, EngineError> {
        let wf = self.load_workflow(id).await.map_err(|e| match e {
            EngineError::NotFound(_) => EngineError::NotFound(format!("Execution not found: {id}")),
            e => e,
        })?;
        let text = |name: &str| request[name].as_str().unwrap_or_default();
        let child = &request["subWorkflowParam"];
        let is_child = text("type") == "SUB_WORKFLOW" && child.is_object();
        let given = Some(&request["inputData"])
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(json!({}));
        let mut task = json!({
            "name": text("taskDefName"), "taskReferenceName": text("referenceTaskName"), "type": text("type"),
            "optional": true,
        });
        let child_id = child["executionId"].as_str().filter(|_| is_child);
        let (input, output) = if is_child {
            task["subWorkflowParam"] =
                json!({ "name": chat::plain(&child["name"]), "version": child["version"] });
            let input = json!({
                "subWorkflowName": child["name"], "subWorkflowVersion": child["version"], "workflowInput": given,
            });
            (
                input,
                child_id.map_or(json!({}), |id| json!({ "subWorkflowId": id })),
            )
        } else {
            (given, json!({}))
        };
        let parsed: WorkflowTask = serde_json::from_value(task.clone())
            .map_err(|e| EngineError::InvalidInput(format!("Invalid task: {e}")))?;
        let seq = wf.tasks.iter().map(|t| t.seq).max().unwrap_or(-1) + 1;
        let (task_id, is_new) = self
            .insert_task_record(id, &parsed, &input, seq, "IN_PROGRESS", &output, child_id)
            .await?;
        // A run that the engine drives waits for the task, once it gets there.
        if is_new && !wf.workflow_definition.as_ref().is_some_and(is_tracked) {
            sqlx::query(
                "UPDATE workflow SET workflow_def = jsonb_set(workflow_def, '{tasks}', (workflow_def->'tasks') || $2) \
                 WHERE workflow_id = $1",
            )
            .bind(id)
            .bind(json!([task]))
            .execute(self.shards.shard_for(id))
            .await
            .map_err(db_err)?;
        }
        self.publish_agent_events(id).await;
        Ok(json!({ "taskId": task_id }))
    }

    /// Record a run that something outside the engine drives.
    pub(crate) async fn track_agent_run(&self, request: &Value) -> Result<Value, EngineError> {
        let Some(name) = request["workflowName"]
            .as_str()
            .filter(|name| !name.is_empty())
        else {
            return invalid("workflowName is required");
        };
        let start = json!({
            "name": name, "version": 1,
            "input": Some(&request["input"]).filter(|v| v.is_object()).unwrap_or(&json!({})),
            "parentWorkflowId": request["parentWorkflowId"],
            "parentWorkflowTaskId": (!request["parentWorkflowId"].is_null())
                .then_some(&request["parentWorkflowTaskId"]),
            "workflowDef": {
                "name": name, "version": 1, "tasks": [], "inputParameters": ["prompt"], "metadata": { TRACKED: true },
            },
        });
        let start: StartWorkflowRequest =
            serde_json::from_value(start).map_err(|e| EngineError::InvalidInput(e.to_string()))?;
        Ok(json!({ "executionId": self.start_workflow(&start).await? }))
    }

    pub(crate) async fn complete_tracked_run(
        &self,
        id: &str,
        output: Option<Value>,
    ) -> Result<(), EngineError> {
        let mut tx = self.shards.shard_for(id).begin().await.map_err(db_err)?;
        let updated = sqlx::query(
            "UPDATE workflow SET status = 'COMPLETED', end_time = NOW(), update_time = NOW(), \
             output = COALESCE($2, output) WHERE workflow_id = $1",
        )
        .bind(id)
        .bind(output.filter(Value::is_object))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if updated.rows_affected() == 0 {
            return Err(EngineError::NotFound(format!("Execution not found: {id}")));
        }
        sqlx::query(
            "UPDATE task SET status = 'COMPLETED', end_time = NOW(), update_time = NOW() \
             WHERE workflow_instance_id = $1 AND status = 'IN_PROGRESS'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish_agent_events(id).await;
        Ok(())
    }
}

impl StartRequest {
    fn check(&self) -> Result<(), EngineError> {
        let filled_in =
            |text: &Option<String>| text.as_deref().is_some_and(|text| !text.trim().is_empty());
        let has_media = self.media.iter().flatten().any(filled_in);
        let has_context = self
            .context
            .as_ref()
            .is_some_and(|context| !context.is_empty());
        if !filled_in(&self.prompt) && !has_media && !has_context {
            return invalid(
                "Agent execution requires a non-empty prompt, at least one media item, or non-empty context.",
            );
        }
        let agent = &self.agent;
        let named = filled(&agent.name).is_some();
        let described = agent.agent_config.as_ref().is_some_and(|c| !c.is_null())
            || filled(&agent.framework).is_some()
            || agent.raw_config.is_some()
            || agent.skill_ref.as_ref().is_some_and(|r| !r.is_null());
        if agent.version.is_some() && !named {
            return invalid("agentVersion requires agentName");
        }
        if named && described {
            return invalid(
                "Specify either agentName/agentVersion or inline agent construction details, not both",
            );
        }
        if !named && !described {
            return invalid("Agent start requires agentName or inline agent construction details");
        }
        Ok(())
    }

    fn input(&self, source: Option<&Object>) -> Value {
        let mut input = json!({
            "prompt": self.prompt,
            "media": self.media.as_deref().unwrap_or_default(),
            "context": self.context.clone().unwrap_or_default(),
            "session_id": text(&self.session_id),
        });
        if let Some(plan) = &self.static_plan {
            input["static_plan"] = json!(plan);
        }
        let folder = source.and_then(|source| source.get("cwd")?.as_str());
        input["cwd"] = folder
            .filter(|folder| !folder.trim().is_empty())
            .unwrap_or(".")
            .into();
        input
    }
}

/// Java's `UUID.nameUUIDFromBytes`.
fn name_based_id(name: &str) -> String {
    let mut bytes: [u8; 16] = md5::Md5::digest(name).into();
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn is_agent_def(def: &WorkflowDef) -> bool {
    def.metadata
        .as_ref()
        .is_some_and(|metadata| super::events::is_agent(&json!(metadata)))
}

fn source_of(def: &WorkflowDef) -> Option<&Object> {
    def.metadata.as_ref()?.get("agentDef")?.as_object()
}

fn drop_nulls(value: &mut Value) {
    if let Value::Object(fields) = value {
        fields.retain(|_, value| !value.is_null());
    }
}

fn summary_of(wf: &Workflow) -> Value {
    json!({
        "executionId": wf.workflow_id,
        "agentName": wf.workflow_name,
        "version": wf.workflow_version,
        "status": wf.status,
        "input": wf.input,
        "output": wf.output,
    })
}

/// What a run waits for, as clients show it to a person.
pub(super) fn pending_tool(task: &TaskResult) -> Value {
    let input = &task.input_data;
    let mut pending = json!({
        "taskRefName": task.reference_task_name,
        "tool_name": input["tool_name"],
        "parameters": input["parameters"],
    });
    if let Value::Array(calls) = &input["tool_calls"] {
        let calls = calls.iter().filter(|call| call.is_object()).map(|call| {
            let args = Some(&call["inputParameters"]).filter(|args| !args.is_null());
            json!({ "name": call["name"], "args": args.unwrap_or(&json!({})) })
        });
        let calls: Vec<Value> = calls.collect();
        if !calls.is_empty() {
            pending["toolCalls"] = calls.into();
        }
    }
    for schema in ["response_schema", "response_ui_schema"] {
        if !input[schema].is_null() {
            pending[schema] = input[schema].clone();
        }
    }
    pending
}

#[derive(Default)]
struct Tokens {
    prompt: i64,
    completion: i64,
    total: i64,
}

impl Tokens {
    /// Add what the models of a run used. Returns whether it asked any.
    fn add(&mut self, wf: &Workflow) -> bool {
        let number = |value: &Value| match value {
            Value::String(text) => text.parse().unwrap_or(0),
            value => value
                .as_i64()
                .or_else(|| value.as_f64().map(|n| n as i64))
                .unwrap_or(0),
        };
        let mut found = false;
        for task in wf
            .tasks
            .iter()
            .filter(|t| t.task_type == "LLM_CHAT_COMPLETE")
        {
            let output = &task.output_data;
            found = true;
            let (prompt, completion) = (
                number(&output["promptTokens"]),
                number(&output["completionTokens"]),
            );
            let total = number(&output["tokenUsed"]);
            self.prompt += prompt;
            self.completion += completion;
            self.total += if total > 0 {
                total
            } else {
                prompt + completion
            };
        }
        found
    }

    fn json(&self) -> Value {
        json!({ "promptTokens": self.prompt, "completionTokens": self.completion, "totalTokens": self.total })
    }
}

/// How Java prints a map. The search index of Conductor holds input and output this way.
fn java_text(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::String(text) => text.clone(),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(java_text).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(key, value)| format!("{key}={}", java_text(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
        value => value.to_string(),
    }
}

/// The tasks that workers of the client run for an agent and its team, with the names of
/// the credentials that they get.
fn worker_tasks(agent: &AgentConfig) -> Vec<(String, Vec<String>)> {
    fn collect(agent: &AgentConfig, tasks: &mut Vec<(String, Vec<String>)>) {
        let shared = unique(agent.credentials.iter().flatten().map(String::as_str));
        let mut add = |name: Option<&str>, credentials: &[String]| {
            if let Some(name) = name.filter(|name| !name.trim().is_empty())
                && !tasks.iter().any(|(known, _)| known == name)
            {
                tasks.push((name.into(), credentials.to_vec()));
            }
        };
        for tool in agent.tools().iter().filter(|t| t.kind() == "worker") {
            let own = tool.setting("credentials").and_then(Value::as_array);
            let own = unique(own.into_iter().flatten().filter_map(Value::as_str));
            add(
                Some(tool.name()),
                if own.is_empty() { &shared } else { &own },
            );
        }
        add(
            agent
                .stop_when
                .as_ref()
                .and_then(|w| w.task_name.as_deref()),
            &shared,
        );
        if agent.termination.is_some() {
            add(Some(&format!("{}_termination", agent.name())), &[]);
        }
        let custom = agent
            .guardrails
            .iter()
            .flatten()
            .filter(|g| g.guardrail_type.as_deref() == Some("custom"));
        custom.for_each(|g| add(g.task_name.as_deref(), &shared));
        agent
            .callbacks
            .iter()
            .flatten()
            .for_each(|c| add(c.task_name.as_deref(), &shared));
        add(
            agent
                .gate
                .as_ref()
                .and_then(|g| g.get("taskName")?.as_str()),
            &shared,
        );
        add(
            agent
                .instructions
                .as_ref()
                .and_then(|i| i["_worker_ref"].as_str()),
            &shared,
        );
        add(
            agent.router.as_ref().and_then(|r| r["taskName"].as_str()),
            &shared,
        );
        if agent.strategy == Some(Strategy::Swarm) {
            let handoffs = agent
                .handoffs
                .iter()
                .flatten()
                .filter(|h| h.kind.as_deref() == Some("on_condition"));
            handoffs.for_each(|h| add(h.task_name.as_deref(), &shared));
        }
        if agent.strategy == Some(Strategy::Manual) {
            add(Some(&format!("{}_process_selection", agent.name())), &[]);
        }
        if let Some(graph) = agent
            .metadata
            .as_ref()
            .and_then(|m| m.get("_graph_structure"))
        {
            for (list, key) in [
                ("nodes", "_worker_ref"),
                ("conditional_edges", "_router_ref"),
            ] {
                let refs = graph[list]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item[key].as_str());
                refs.for_each(|name| add(Some(name), &shared));
            }
        }
        agent
            .agents()
            .iter()
            .filter(|a| !a.external)
            .for_each(|member| collect(member, tasks));
    }
    let mut tasks = Vec::new();
    collect(agent, &mut tasks);
    tasks
}

fn unique<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for name in names {
        if !found.iter().any(|known| known == name) {
            found.push(name.into());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_gives_the_id_that_java_gives() {
        assert_eq!(
            name_based_id("hello"),
            "5d41402a-bc4b-3a76-b971-9d911017c592"
        );
    }

    #[test]
    fn values_print_like_java_maps() {
        let value = json!({ "prompt": "hi", "media": [1, "a"], "context": {}, "none": null });
        assert_eq!(
            java_text(&value),
            "{prompt=hi, media=[1, a], context={}, none=null}"
        );
    }

    #[test]
    fn a_start_needs_something_to_do_and_one_agent() {
        let check = |request: Value| {
            serde_json::from_value::<StartRequest>(request)
                .unwrap()
                .check()
                .is_ok()
        };
        assert!(check(json!({ "agentName": "a", "prompt": "hi" })));
        assert!(check(
            json!({ "agentConfig": { "name": "a" }, "context": { "a": 1 } })
        ));
        assert!(!check(json!({ "name": "a", "prompt": " " })));
        assert!(!check(json!({ "prompt": "hi" })));
        assert!(!check(
            json!({ "prompt": "hi", "version": 1, "framework": "openai" })
        ));
        assert!(!check(
            json!({ "name": "a", "prompt": "hi", "framework": "openai" })
        ));
    }

    #[test]
    fn workers_get_the_credentials_of_the_tool_or_the_agent() {
        let agent: AgentConfig = serde_json::from_value(json!({
            "name": "a", "credentials": ["SHARED"], "strategy": "manual", "termination": { "type": "x" },
            "tools": [
                { "name": "own", "toolType": "worker", "config": { "credentials": ["K", "K"] } },
                { "name": "none", "toolType": "worker" },
                { "name": "web", "toolType": "http" },
            ],
            "agents": [
                { "name": "b", "tools": [{ "name": "own", "toolType": "worker" }, { "name": "c", "toolType": "worker" }] },
                { "name": "x", "external": true, "tools": [{ "name": "d", "toolType": "worker" }] },
            ],
        }))
        .unwrap();
        let tasks = worker_tasks(&agent);
        let tasks: Vec<(&str, String)> = tasks
            .iter()
            .map(|(name, keys)| (name.as_str(), keys.join(",")))
            .collect();
        let expected = [
            ("own", "K"),
            ("none", "SHARED"),
            ("a_termination", ""),
            ("a_process_selection", ""),
            ("c", ""),
        ];
        assert_eq!(tasks, expected.map(|(name, keys)| (name, keys.to_string())));
    }
}
