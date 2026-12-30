//! From the request of a client to a workflow definition.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Value, json};

use super::build::{Built, invalid};
use super::compile::compile;
use super::config::{AgentConfig, Object};
use super::normalize::normalize;
use super::plan;
use super::plan_execute::plan_workflow_name;

/// How a client describes an agent, and what it wants to start it with.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct AgentRequest {
    #[serde(alias = "agentName")]
    pub name: Option<String>,
    pub version: Option<i32>,
    pub agent_config: Option<Value>,
    pub framework: Option<String>,
    pub raw_config: Option<Object>,
    pub skill_ref: Option<Value>,
}

/// An agent, ready to be registered.
pub(crate) struct Described {
    pub agent: AgentConfig,
    pub definition: Value,
    /// Names of the tasks that workers of the client have to run.
    pub workers: Vec<String>,
}

impl AgentRequest {
    pub(crate) fn agent(&self) -> Built<AgentConfig> {
        let mut agent = if let Some(framework) = self.framework.as_deref().filter(|f| !f.is_empty())
        {
            let Some(raw) = &self.raw_config else {
                return invalid(format!("rawConfig is required for framework '{framework}'"));
            };
            normalize(framework, raw)?
        } else {
            match &self.agent_config {
                None | Some(Value::Null) => {
                    return invalid("agentConfig is required when framework is not specified");
                }
                Some(config) => serde_json::from_value(config.clone()).map_err(|e| {
                    crate::engine::EngineError::InvalidInput(format!("agentConfig: {e}"))
                })?,
            }
        };
        agent.mark_claude_code();
        Ok(agent)
    }

    pub(crate) fn describe(&self, default_name: &str) -> Built<Described> {
        let mut agent = self.agent()?;
        if agent.name().is_empty() {
            agent.name = Some(default_name.into());
        }
        self.describe_agent(agent)
    }

    /// Compile `agent` and note in the definition what it was made from.
    pub(crate) fn describe_agent(&self, agent: AgentConfig) -> Built<Described> {
        let mut definition = compile(&agent)?;
        let sdk = self.framework.as_deref().unwrap_or("conductor");
        definition["metadata"]["agent_sdk"] = json!(sdk);
        let mut source = match &self.raw_config {
            Some(raw) => json!(raw),
            None => json!(agent),
        };
        if let Some(skill) = &self.skill_ref {
            source["skillRef"] = skill.clone();
        }
        definition["metadata"]["agentDef"] = source;
        definition["metadata"]["normalizedAgentDef"] = json!(agent);
        let workers = needed_workers(&definition, &agent);
        Ok(Described {
            agent,
            definition,
            workers,
        })
    }
}

/// What a finished plan would become for a plan-and-execute agent.
pub(crate) fn inspect_plan(request: &Value) -> Built<Value> {
    if !request["agentConfig"].is_object() {
        return invalid("inspectPlan: agentConfig is required");
    }
    if request["plan"].is_null() {
        return invalid("inspectPlan: plan is required");
    }
    let agent = serde_json::from_value::<AgentConfig>(request["agentConfig"].clone())
        .map_err(|e| crate::engine::EngineError::InvalidInput(format!("agentConfig: {e}")))?;
    if agent.strategy != Some(super::config::Strategy::PlanExecute) {
        let strategy = agent.strategy.map_or("null", super::config::Strategy::name);
        return invalid(format!(
            "inspectPlan: agentConfig.strategy must be 'plan_execute', got '{strategy}'"
        ));
    }
    let name = if agent.name().is_empty() {
        "agent_inspect"
    } else {
        agent.name()
    };
    let known = agent
        .tools()
        .iter()
        .map(|t| t.name().to_string())
        .filter(|n| !n.is_empty());
    let compiled = plan::compile(
        request["plan"].clone(),
        &plan_workflow_name(name),
        agent.model.as_deref().unwrap_or_default(),
        agent.timeout_seconds,
        &known.collect(),
        agent.tools().to_vec(),
    );
    Ok(compiled.json())
}

/// Names of the tasks that workers of the client have to run.
pub(super) fn needed_workers(definition: &Value, agent: &AgentConfig) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut workers = Vec::new();
    simple_tasks(&definition["tasks"], &mut workers, &mut seen);
    agent.declared_workers(&mut workers, &mut seen);
    workers
}

fn simple_tasks(tasks: &Value, names: &mut Vec<String>, seen: &mut HashSet<String>) {
    for task in tasks.as_array().into_iter().flatten() {
        if task["type"] == "SIMPLE"
            && let Some(name) = task["name"].as_str()
            && seen.insert(name.to_string())
        {
            names.push(name.to_string());
        }
        for key in ["loopOver", "defaultCase"] {
            simple_tasks(&task[key], names, seen);
        }
        for branch in task["decisionCases"]
            .as_object()
            .into_iter()
            .flat_map(|c| c.values())
        {
            simple_tasks(branch, names, seen);
        }
        for branch in task["forkTasks"].as_array().into_iter().flatten() {
            simple_tasks(branch, names, seen);
        }
        if let Some(nested) = task.pointer("/subWorkflowParam/workflowDefinition/tasks") {
            simple_tasks(nested, names, seen);
        }
    }
}
