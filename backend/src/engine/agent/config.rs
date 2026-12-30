//! What a client sends to describe an agent. The JSON is that of Conductor's `AgentConfig`.

use std::collections::HashSet;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

pub(crate) type Object = Map<String, Value>;

/// An explicit null counts as "not sent".
fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Strategy {
    #[default]
    Handoff,
    Sequential,
    Parallel,
    Router,
    RoundRobin,
    Random,
    Swarm,
    Manual,
    PlanExecute,
}

impl Strategy {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Handoff => "handoff",
            Self::Sequential => "sequential",
            Self::Parallel => "parallel",
            Self::Router => "router",
            Self::RoundRobin => "round_robin",
            Self::Random => "random",
            Self::Swarm => "swarm",
            Self::Manual => "manual",
            Self::PlanExecute => "plan_execute",
        }
    }
}

const fn default_turns() -> i64 {
    100
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct AgentConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<Strategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub router: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_type: Option<OutputType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<Vec<GuardrailConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
    pub max_turns: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window_budget: Option<i64>,
    #[serde(deserialize_with = "or_default")]
    pub timeout_seconds: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_when: Option<WorkerRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub termination: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoffs: Option<Vec<Handoff>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callbacks: Option<Vec<Callback>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_transitions: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub introduction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_execution: Option<CodeExecution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_config: Option<CliConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_contents: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_config: Option<Thinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_planning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner: Option<Box<AgentConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Box<AgentConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefill_tools: Option<Vec<PrefillCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_max_turns: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_source: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner_context: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub masked_fields: Option<Vec<String>>,
    #[serde(deserialize_with = "or_default")]
    pub external: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synthesize: Option<bool>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: None,
            description: None,
            model: None,
            base_url: None,
            instructions: None,
            tools: None,
            agents: None,
            strategy: Some(Strategy::Handoff),
            router: None,
            output_type: None,
            guardrails: None,
            memory: None,
            max_turns: default_turns(),
            max_tokens: None,
            context_window_budget: None,
            timeout_seconds: Default::default(),
            temperature: None,
            reasoning_effort: None,
            stop_when: None,
            termination: None,
            handoffs: None,
            callbacks: None,
            allowed_transitions: None,
            introduction: None,
            metadata: None,
            code_execution: None,
            cli_config: None,
            include_contents: None,
            thinking_config: None,
            enable_planning: None,
            planner: None,
            fallback: None,
            required_tools: None,
            prefill_tools: None,
            gate: None,
            credentials: None,
            fallback_max_turns: None,
            plan_source: None,
            planner_context: None,
            masked_fields: None,
            external: Default::default(),
            synthesize: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ToolConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_type: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub approval_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<Vec<GuardrailConfig>>,
    #[serde(deserialize_with = "or_default")]
    pub stateful: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct GuardrailConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guardrail_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<String>,
    pub max_retries: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patterns: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Memory {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_messages: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Callback {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Handoff {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_contains: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CodeExecution {
    #[serde(deserialize_with = "or_default")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_languages: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CliConfig {
    #[serde(deserialize_with = "or_default")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<i64>,
    #[serde(deserialize_with = "or_default")]
    pub allow_shell: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Thinking {
    #[serde(deserialize_with = "or_default")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct PrefillCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Object>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WorkerRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct OutputType {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
}

impl Default for ToolConfig {
    fn default() -> Self {
        Self {
            name: None,
            description: None,
            input_schema: None,
            output_schema: None,
            tool_type: Some("worker".into()),
            approval_required: false,
            timeout_seconds: None,
            max_calls: None,
            config: None,
            guardrails: None,
            stateful: false,
        }
    }
}

impl Default for GuardrailConfig {
    fn default() -> Self {
        Self {
            name: None,
            guardrail_type: None,
            position: Some("output".into()),
            on_fail: Some("retry".into()),
            max_retries: 3,
            patterns: None,
            mode: None,
            message: None,
            model: None,
            policy: None,
            max_tokens: None,
            task_name: None,
        }
    }
}

impl ToolConfig {
    pub(crate) fn new(kind: &str, name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            description: Some(description.into()),
            tool_type: Some(kind.into()),
            ..Self::default()
        }
    }

    pub(crate) fn kind(&self) -> &str {
        self.tool_type.as_deref().unwrap_or("worker")
    }

    pub(crate) fn name(&self) -> &str {
        text(&self.name)
    }

    pub(crate) fn setting(&self, key: &str) -> Option<&Value> {
        self.config.as_ref()?.get(key)
    }
}

/// The text, or empty when there is none.
pub(crate) fn text(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("")
}

fn filled(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.trim().is_empty())
}

pub(crate) const CLAUDE_CODE: &str = "claude-code";

impl AgentConfig {
    pub(crate) fn name(&self) -> &str {
        text(&self.name)
    }

    /// The name in the form that a task reference may have.
    pub(crate) fn reference(&self) -> String {
        reference(self.name())
    }

    pub(crate) fn tools(&self) -> &[ToolConfig] {
        self.tools.as_deref().unwrap_or_default()
    }

    pub(crate) fn agents(&self) -> &[AgentConfig] {
        self.agents.as_deref().unwrap_or_default()
    }

    pub(crate) fn synthesizes(&self) -> bool {
        self.synthesize != Some(false)
    }

    pub(crate) fn turns(&self) -> i64 {
        if self.max_turns > 0 {
            self.max_turns
        } else {
            25
        }
    }

    pub(crate) fn has_team(&self) -> bool {
        !self.agents().is_empty() || self.planner.is_some() || self.fallback.is_some()
    }

    pub(crate) fn output_guardrails(&self) -> Vec<&GuardrailConfig> {
        let all = self.guardrails.iter().flatten();
        all.filter(|g| g.position.as_deref() == Some("output"))
            .collect()
    }

    pub(crate) fn metadata_flag(&self, key: &str) -> bool {
        self.metadata.as_ref().and_then(|m| m.get(key)) == Some(&Value::Bool(true))
    }

    /// What a coordinator is told about this agent.
    pub(crate) fn summary(&self, fallback: impl FnOnce() -> String) -> String {
        match (&self.description, &self.instructions) {
            (Some(description), _) if !description.is_empty() => description.clone(),
            (_, Some(Value::String(instructions))) => instructions.clone(),
            _ => fallback(),
        }
    }

    /// Agents that run in the Claude Code SDK have no prompt of their own here: the
    /// whole agent is one worker task.
    pub(crate) fn mark_claude_code(&mut self) {
        let team = self.agents.iter_mut().flatten();
        for agent in team
            .chain(self.planner.as_deref_mut())
            .chain(self.fallback.as_deref_mut())
        {
            if text(&agent.model).starts_with(CLAUDE_CODE) {
                let metadata = agent.metadata.get_or_insert_default();
                metadata.insert("_framework_passthrough".into(), Value::Bool(true));
                if agent.tools().is_empty() {
                    let about = "Claude Agent SDK passthrough worker";
                    agent.tools = Some(vec![ToolConfig::new("worker", agent.name(), about)]);
                }
            }
            agent.mark_claude_code();
        }
    }

    /// Names of tasks that workers of the client must handle, although the workflow
    /// itself only learns some of them while it runs.
    pub(crate) fn declared_workers(&self, names: &mut Vec<String>, seen: &mut HashSet<String>) {
        let mut add = |name: &Option<String>| {
            if let Some(name) = filled(name)
                && seen.insert(name.to_string())
            {
                names.push(name.to_string());
            }
        };
        self.tools()
            .iter()
            .filter(|t| t.kind() == "worker")
            .for_each(|t| add(&t.name));
        let handoffs = self
            .handoffs
            .iter()
            .flatten()
            .filter(|_| self.strategy == Some(Strategy::Swarm));
        handoffs
            .filter(|h| h.kind.as_deref() == Some("on_condition"))
            .for_each(|h| add(&h.task_name));
        self.callbacks
            .iter()
            .flatten()
            .for_each(|c| add(&c.task_name));
        for agent in self.agents() {
            agent.declared_workers(names, seen);
        }
    }
}

pub(crate) fn reference(name: &str) -> String {
    let keep = |c: char| {
        if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '_'
        }
    };
    name.chars().map(keep).collect()
}
