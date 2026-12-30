//! Scripts that compiled agents run in INLINE tasks.
//!
//! The files in `scripts/` come from Conductor OSS 3.34.12 (Apache License 2.0,
//! https://github.com/conductor-oss/conductor), so that an agent compiled here runs the
//! same steps as one compiled there. `@@name@@` marks a value that is filled in.

use serde_json::Value;

macro_rules! scripts {
    ($($name:ident = $file:literal;)*) => {
        $(pub(crate) const $name: &str = include_str!(concat!("scripts/", $file, ".js"));)*
    };
}

scripts! {
    API_PREPARE = "api_prepare";
    APPROVAL_CHECK = "approval_check";
    APPROVAL_VALIDATE = "approval_validate";
    CONCAT = "concat";
    CONSTRAINED_RANDOM = "constrained_random";
    CONSTRAINED_ROUND_ROBIN = "constrained_round_robin";
    CONTEXT_INJECTION = "context_injection";
    CUSTOM_GUARDRAIL_NORMALIZE = "custom_guardrail_normalize";
    DECISION_TOOL_DISPATCH = "decision_tool_dispatch";
    DETECT_TRANSFER = "detect_transfer";
    ENRICH_TOOLS = "enrich_tools";
    ENRICH_TOOLS_DYNAMIC = "enrich_tools_dynamic";
    EXTRACT_JSON_FENCE = "extract_json_fence";
    EXTRACT_TRANSFER_MESSAGE = "extract_transfer_message";
    FILTER_CATALOG = "filter_catalog";
    FILTER_TOOLS_DYNAMIC = "filter_tools_dynamic";
    FLAT_MERGE_CONTEXT = "flat_merge_context";
    FORMAT_HUMAN_FEEDBACK = "format_human_feedback";
    FORMAT_TOOL_CALLS = "format_tool_calls";
    GRAPH_NODE_PROCESS = "graph_node_process";
    GRAPH_NODE_VALIDATE = "graph_node_validate";
    GUARDRAIL_FIX = "guardrail_fix";
    GUARDRAIL_RETRY = "guardrail_retry";
    HAS_PLAN = "has_plan";
    HUMAN_PROCESS = "human_process";
    HUMAN_VALIDATE = "human_validate";
    LLM_GUARDRAIL_PARSER = "llm_guardrail_parser";
    MCP_PREPARE = "mcp_prepare";
    MCP_RESOLVE = "mcp_resolve";
    NAMESPACED_MERGE_CONTEXT = "namespaced_merge_context";
    NEEDS_PLANNER = "needs_planner";
    NORMALIZE_INSTRUCTIONS = "normalize_instructions";
    NORMALIZE_ROUTER_DECISION = "normalize_router_decision";
    NULL_COALESCE = "null_coalesce";
    PARSE_LLM_OUTPUT = "parse_llm_output";
    PLANNER_CONTEXT_BUILDER = "planner_context_builder";
    RANDOM_SELECT = "random_select";
    REGEX_GUARDRAIL = "regex_guardrail";
    RESOLVE_OUTPUT = "resolve_output";
    ROUND_ROBIN_SELECT = "round_robin_select";
    SCHEMA_VALIDATOR = "schema_validator";
    SELECT_PLAN_OUTPUT = "select_plan_output";
    STATE_MERGE = "state_merge";
    SWARM_CONCAT = "swarm_concat";
    SWARM_HANDOFF = "swarm_handoff";
}

/// Fill in the values of a script. Values are not scanned again, so text of a user
/// that looks like a mark stays as it is.
pub(crate) fn fill(script: &str, values: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut filled = String::with_capacity(script.len() + 256);
    let mut parts = script.split("@@");
    filled.push_str(parts.next().unwrap_or_default());
    while let (Some(name), Some(rest)) = (parts.next(), parts.next()) {
        match values.iter().find(|(n, _)| *n == name) {
            Some((_, value)) => filled.push_str(&value.to_string()),
            None => debug_assert!(false, "no value for {name}"),
        }
        filled.push_str(rest);
    }
    filled
}

/// The scripts of `prefix` numbers `0..count`, one after the other.
pub(crate) fn per_server(count: usize, script: &str) -> String {
    (0..count).map(|i| fill(script, &[("i", &i)])).collect()
}

pub(crate) const MCP_READS: &str = "  var d@@i@@ = $.discovered_@@i@@ || [];";
pub(crate) const MCP_MERGE: &str = "  for (var i = 0; i < d@@i@@.length; i++) {  var t = d@@i@@[i];  var s = servers[@@i@@];  specs.push({name: t.name, type: 'CALL_MCP_TOOL',  description: t.description || '',  inputSchema: _json(t.inputSchema || {type:'object',properties:{}}),  selfDescribing: true,  configParams: {mcpServer: s.serverUrl, headers: s.headers || {}, selfDescribing: true}});  mcpCfg[t.name] = {mcpServer: s.serverUrl, headers: s.headers || {}};  }";
pub(crate) const BOTH_MCP_READS: &str = "  var md@@i@@ = $.mcp_discovered_@@i@@ || [];";
pub(crate) const BOTH_MCP_MERGE: &str = "  for (var i = 0; i < md@@i@@.length; i++) {  var t = md@@i@@[i];  var s = mcpServers[@@i@@];  specs.push({name: t.name, type: 'CALL_MCP_TOOL',  description: t.description || '',  inputSchema: _json(t.inputSchema || {type:'object',properties:{}}),  selfDescribing: true,  configParams: {mcpServer: s.serverUrl, headers: s.headers || {}, selfDescribing: true}});  mcpCfg[t.name] = {mcpServer: s.serverUrl, headers: s.headers || {}};  }";
pub(crate) const API_READS: &str = "  var ad@@i@@ = $.api_discovered_@@i@@ || {};";
pub(crate) const API_MERGE: &str = "  var apiTools@@i@@ = ad@@i@@.tools || [];  var apiBase@@i@@ = ad@@i@@.baseUrl || '';  var apiSrv@@i@@ = apiServers[@@i@@];  for (var i = 0; i < apiTools@@i@@.length; i++) {  var at = apiTools@@i@@[i];  specs.push({name: at.name, type: 'HTTP',  description: at.description || '',  inputSchema: _json(at.inputSchema || {type:'object',properties:{}}),  selfDescribing: true, configParams: {selfDescribing: true}});  apiCfg[at.name] = {baseUrl: apiBase@@i@@,  method: at.method || 'GET', path: at.path || '',  headers: apiSrv@@i@@.headers || {}};  }";

/// Text as a JavaScript literal.
pub(crate) fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

/// Text as a JavaScript literal in single quotes.
pub(crate) fn single_quoted(text: &str) -> String {
    format!("'{}'", escaped(text))
}

/// Text that can stand inside single quotes of a script.
pub(crate) fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}
