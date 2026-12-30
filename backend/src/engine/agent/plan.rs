//! Turns the plan that a planner wrote into a workflow definition.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::build::*;
use super::compile::name_tasks;
use super::config::{Object, ToolConfig, reference};
use super::guardrails::Checks;
use super::plan_execute::plan_workflow_name;
use super::{condition, scripts};

const DEFAULT_MODEL: &str = "openai/gpt-4o-mini";
const AMBIENT: [&str; 4] = ["session_id", "cwd", "credentials", "media"];
/// Keys by which a schema can be told from an example of the wanted output.
const OF_SCHEMAS: [&str; 11] = [
    "$schema",
    "properties",
    "required",
    "additionalProperties",
    "definitions",
    "$defs",
    "$ref",
    "allOf",
    "anyOf",
    "oneOf",
    "patternProperties",
];
const RAW: &str = "  var raw = ($.toolOut !== null && $.toolOut !== undefined && $.toolOut !== '') ? $.toolOut : $.toolFull;";

/// What a plan became.
#[derive(Default)]
pub(crate) struct Compiled {
    definition: Option<Value>,
    error: Option<String>,
    warnings: Vec<String>,
    stats: Object,
}

impl Compiled {
    pub(crate) fn json(self) -> Value {
        json!({
            "workflowDef": self.definition, "error": self.error, "warnings": self.warnings,
            "stats": self.stats,
        })
    }
}

/// Runs a PLAN_AND_COMPILE task. A plan that does not work is part of the output, so that
/// the workflow can go on without it.
pub(crate) fn run_task(input: &Value) -> Value {
    let given = |key: &str, default: &str| match &input[key] {
        Value::Null => default.to_string(),
        value => as_text(value),
    };
    let name = plan_workflow_name(&given("parentName", "plan"));
    let known = input["knownToolNames"]
        .as_array()
        .into_iter()
        .flatten()
        .map(as_text);
    let mut known = known.filter(|n| !n.is_empty()).collect::<HashSet<_>>();
    if !known.is_empty() {
        known.insert("llm_chat_complete".into());
    }
    let tools = input["parentTools"].as_array().into_iter().flatten();
    let tools = tools.filter_map(|t| serde_json::from_value::<ToolConfig>(t.clone()).ok());
    let timeout = match &input["harnessTimeoutSeconds"] {
        Value::String(text) => text.parse().ok(),
        value => value.as_f64().map(|n| n as i64),
    };
    let timeout = timeout.filter(|t| *t > 0).unwrap_or(600);
    let plan = match &input["planJson"] {
        Value::String(text) => {
            serde_json::from_str(text).map_err(|e| format!("Invalid plan JSON: {e}"))
        }
        plan => Ok(plan.clone()),
    };
    let compiled = match plan {
        Err(error) => Compiled {
            error: Some(error),
            ..Default::default()
        },
        Ok(plan) => compile(
            plan,
            &name,
            &given("model", DEFAULT_MODEL),
            timeout,
            &known,
            tools.collect(),
        ),
    };
    let mut output = compiled.json();
    output["workflowName"] = json!(name);
    output
}

fn as_text(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), Into::into)
}

fn entries(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn is_reference(value: &Value) -> Option<&Value> {
    value.as_object().filter(|m| m.len() == 1)?.get("$ref")
}

pub(crate) fn compile(
    mut plan: Value,
    name: &str,
    model: &str,
    timeout: i64,
    known: &HashSet<String>,
    tools: Vec<ToolConfig>,
) -> Compiled {
    let mut compiled = Compiled::default();
    if !plan.is_object() {
        compiled.error = Some("Plan must be a JSON object".into());
        return compiled;
    }
    let tools = tools.into_iter().filter(|t| !t.name().is_empty());
    let mut plan_tasks = PlanTasks {
        model,
        tools: tools.map(|t| (t.name().to_string(), t)).collect(),
        counter: 0,
        inner: HashMap::new(),
        outputs: HashMap::new(),
        last: None,
        verdict: None,
    };
    match plan_tasks.compile(&mut plan, known, &mut compiled.warnings) {
        Err(error) => compiled.error = Some(error),
        Ok((steps, tasks)) => {
            let result = |r: &String| at(format!("{r}.output.result"));
            let verdict = plan_tasks.verdict.as_ref().map(result);
            let answer = verdict
                .clone()
                .or_else(|| plan_tasks.last.as_ref().map(result));
            compiled.stats = object(json!({"stepCount": steps, "taskCount": tasks.len()}));
            compiled.definition = Some(json!({
                "name": name,
                "version": 1,
                "tasks": tasks,
                "outputParameters": {
                    "result": answer.unwrap_or_default(),
                    "status": verdict.unwrap_or_else(|| "completed".into()),
                },
                "timeoutPolicy": "TIME_OUT_WF",
                "timeoutSeconds": timeout,
                "schemaVersion": 2,
            }));
        }
    }
    compiled
}

struct PlanTasks<'a> {
    model: &'a str,
    tools: HashMap<String, ToolConfig>,
    counter: usize,
    /// For a task that wraps a tool, the task of the tool itself.
    inner: HashMap<String, String>,
    /// Where the output of each finished step is.
    outputs: HashMap<String, String>,
    last: Option<String>,
    verdict: Option<String>,
}

type Planned<T> = Result<T, String>;

impl PlanTasks<'_> {
    fn compile(
        &mut self,
        plan: &mut Value,
        known: &HashSet<String>,
        warnings: &mut Vec<String>,
    ) -> Planned<(usize, Tasks)> {
        let has = |value: &Value| entries(value).next().is_some();
        let steps = plan["steps"].take();
        if !steps.is_null() && !steps.is_array() {
            return Err("Plan steps must be an array".into());
        }
        if !has(&steps) && !has(&plan["validation"]) && !has(&plan["on_success"]) {
            return Err("Plan must have at least one of: steps, validation, on_success".into());
        }
        let steps = self.checked(steps, known, warnings)?;
        for (i, validation) in entries(&plan["validation"]).enumerate() {
            if let Some(source) = validation["success_condition"]
                .as_str()
                .filter(|c| !c.is_empty())
            {
                condition::check(source)
                    .map_err(|e| format!("Validation {i} has unsafe success_condition: {e}"))?;
            }
        }
        let mut tasks = Vec::new();
        for step in in_order(&steps)? {
            self.step(step, &mut tasks)?;
        }
        self.validation(plan, &mut tasks, warnings);
        Ok((steps.len(), tasks))
    }

    /// The steps with an id and only existing dependencies each.
    fn checked(
        &self,
        steps: Value,
        known: &HashSet<String>,
        warnings: &mut Vec<String>,
    ) -> Planned<Vec<Value>> {
        let mut errors = Vec::new();
        let mut ids = HashSet::new();
        let mut steps = entries(&steps).cloned().collect::<Vec<_>>();
        for (i, step) in steps.iter_mut().enumerate() {
            if !step.is_object() {
                return Err(format!(
                    "Plan validation: Step at index {i} is not an object"
                ));
            }
            let mut id = if step["id"].is_null() {
                String::new()
            } else {
                as_text(&step["id"])
            };
            if id.is_empty() {
                id = format!("step_{i}");
                warnings.push(format!("Auto-generated id for step at index {i}: {id}"));
            }
            step["id"] = json!(id);
            if !ids.insert(id.clone()) {
                errors.push(format!("Duplicate step id: {id}"));
            }
        }
        let parallel = steps.iter().filter(|s| s["parallel"] == json!(true));
        let parallel = parallel.map(|s| as_text(&s["id"])).collect::<HashSet<_>>();
        for step in &mut steps {
            let id = as_text(&step["id"]);
            if entries(&step["operations"]).next().is_none() {
                errors.push(format!("Step {id} has no operations"));
            }
            for (i, operation) in entries(&step["operations"]).enumerate() {
                let tool = operation["tool"].as_str().unwrap_or_default();
                if tool.is_empty() {
                    errors.push(format!("Step {id} op {i} missing tool"));
                } else if !known.is_empty() && !known.contains(tool) {
                    errors.push(format!("Step {id} op {i} uses unknown tool '{tool}'"));
                }
                if operation["args"].is_null() && operation["generate"].is_null() {
                    errors.push(format!("Step {id} op {i} needs args or generate"));
                }
                if let Some(problem) = self.list_into_single(tool, &operation["args"], &parallel) {
                    errors.push(format!("Step {id} op {i} {problem}"));
                }
            }
            let mut needs = Vec::new();
            for need in entries(&step["depends_on"]).map(as_text) {
                if ids.contains(&need) {
                    needs.push(need);
                } else {
                    warnings.push(format!("Step {id} dropped unknown dep: {need}"));
                }
            }
            let mut targets = Vec::new();
            referenced(&step["operations"], &mut targets);
            for target in targets {
                if !ids.contains(&target) {
                    errors.push(format!("Step {id} has $ref to unknown step '{target}'"));
                } else if target == id {
                    errors.push(format!("Step {id} has self-referential $ref to '{target}'"));
                } else if !needs.contains(&target) {
                    errors.push(format!(
                        "Step {id} $refs step '{target}' but does not declare it in depends_on"
                    ));
                }
            }
            step["depends_on"] = json!(needs);
        }
        if errors.is_empty() {
            Ok(steps)
        } else {
            Err(format!("Plan validation: {}", errors.join("; ")))
        }
    }

    /// A parallel step has a list as its output, which not every argument can take.
    fn list_into_single(
        &self,
        tool: &str,
        arguments: &Value,
        parallel: &HashSet<String>,
    ) -> Option<String> {
        let properties = self
            .tools
            .get(tool)?
            .input_schema
            .as_ref()?
            .get("properties")?;
        arguments.as_object()?.iter().find_map(|(name, value)| {
            let step = is_reference(value)?.as_str().filter(|s| parallel.contains(*s))?;
            let kind = as_text(properties.get(name)?.get("type").filter(|t| !t.is_null())?);
            (kind != "array").then(|| format!("$refs parallel step '{step}' (output is an array) into arg '{name}' of tool '{tool}' which declares type='{kind}' — either remove parallel=true on '{step}', drop the Ref into an array-typed consumer, or aggregate first"))
        })
    }

    fn unique(&mut self, base: &str) -> String {
        self.counter += 1;
        format!("{base}_{}", self.counter - 1)
    }

    /// The task whose output counts as that of `task`.
    fn end_of(&self, task: &Value) -> String {
        let name = task["taskReferenceName"].as_str().unwrap_or_default();
        self.inner.get(name).cloned().unwrap_or_else(|| name.into())
    }

    fn step(&mut self, step: &Value, tasks: &mut Tasks) -> Planned<()> {
        let id = as_text(&step["id"]);
        let mut branches = Vec::new();
        for (i, operation) in entries(&step["operations"]).enumerate() {
            let tool = operation["tool"].as_str().unwrap_or_default();
            let wrong = |e: String| format!("Step {id} op {i}: {e}");
            branches.push(if operation["args"].is_null() {
                self.generated(&id, i, tool, &operation["generate"])
                    .map_err(wrong)?
            } else {
                let mut arguments = operation["args"].clone();
                self.resolve(&mut arguments).map_err(wrong)?;
                let mut arguments = object(arguments);
                add_ambient(&mut arguments);
                let name = self.unique(&format!("s_{id}"));
                self.guarded(&id, i, tool, arguments, &name)
            });
        }
        let output = if step["parallel"] == json!(true) && branches.len() > 1 {
            let [split, meet] = ["fork", "join"].map(|s| self.unique(&format!("{s}_{id}")));
            let ends = branches
                .iter()
                .filter_map(|b| b.last())
                .map(|t| self.end_of(t));
            let ends = ends.collect::<Vec<_>>();
            let gather = self.unique(&format!("parallel_agg_{id}"));
            let mut inputs = object(json!({"count": ends.len()}));
            for (i, end) in ends.iter().enumerate() {
                inputs.insert(format!("b{i}"), json!(at(format!("{end}.output.result"))));
            }
            tasks.push(with_name("fork_join", fork(&split, branches)));
            tasks.push(with_name("join", join(&meet, &ends)));
            let expression = "(function(){ var out = []; for (var i = 0; i < $.count; i++) out.push($['b' + i]); return out; })()";
            tasks.push(inline(&gather, expression, Value::Object(inputs)));
            gather
        } else {
            tasks.extend(branches.into_iter().flatten());
            let last = tasks.last().map(|t| self.end_of(t)).unwrap_or_default();
            let wrap = self.unique(&format!("step_output_{id}"));
            tasks.push(inline(
                &wrap,
                "(function(){ var r = $.simpleResult; if (r !== null && r !== undefined && r !== '') return r; return $.fullOutput; })()",
                json!({"simpleResult": at(format!("{last}.output.result")), "fullOutput": at(format!("{last}.output"))}),
            ));
            wrap
        };
        self.outputs
            .insert(id, at(format!("{output}.output.result")));
        self.last = Some(output);
        Ok(())
    }

    /// A call whose arguments a model writes when the step runs.
    fn generated(&mut self, id: &str, i: usize, tool: &str, wanted: &Value) -> Planned<Tasks> {
        let given = |key: &str, default: &str| {
            let text = if wanted[key].is_null() {
                String::new()
            } else {
                as_text(&wanted[key])
            };
            if text.is_empty() {
                default.to_string()
            } else {
                text
            }
        };
        let default_provider = self
            .model
            .split_once('/')
            .map_or("openai", |(provider, _)| provider);
        let model = given("model", self.model);
        let (provider, model) = model.split_once('/').unwrap_or((default_provider, &model));
        let shape = given("output_schema", "{}");
        let mut asked = given("instructions", "");
        if !wanted["context"].is_null() {
            let mut context = json!([wanted["context"]]);
            self.resolve(&mut context)?;
            asked.push_str(&format!("\n\nContext:\n{}", as_text(&context[0])));
        }
        asked.push_str("\n\nRespond as json.");
        let schema = self.tools.get(tool).and_then(|t| t.input_schema.clone());

        let ask = self.unique(&format!("llm_{id}"));
        let system = format!(
            "Output ONLY valid JSON matching this shape: {shape}. No markdown fences, no explanation, just the JSON object."
        );
        let max_tokens = match &wanted["max_tokens"] {
            Value::String(text) => text.parse().ok(),
            value => value.as_f64().map(|n| n as i64),
        };
        let inputs = json!({
            "llmProvider": provider,
            "model": model,
            "messages": [message("system", system), message("user", asked)],
            "maxTokens": max_tokens.unwrap_or(4096),
            "temperature": wanted["temperature"].as_f64().unwrap_or(0.0),
            "jsonOutput": true,
        });
        let mut call = named("LLM_CHAT_COMPLETE", "llm_chat_complete", &ask, inputs);
        retries(&mut call, 1);
        let read = self.unique(&format!("p_{id}"));
        let valid = self.unique(&format!("v_{id}"));

        let mut arguments = Object::new();
        match serde_json::from_str::<Value>(&shape) {
            Err(_) => {
                arguments.insert("_args".into(), json!(at(format!("{valid}.output.result"))));
            }
            Ok(Value::Object(shape)) => {
                if OF_SCHEMAS.iter().any(|k| shape.contains_key(*k)) {
                    return Err("output_schema looks like a JSON Schema — use an instance-shape example object instead, e.g. {\"path\":\"...\",\"content\":\"...\"}".into());
                }
                for key in shape.keys() {
                    arguments.insert(
                        key.clone(),
                        json!(at(format!("{valid}.output.result.{key}"))),
                    );
                }
            }
            Ok(_) => return Err("output_schema must be a JSON object".into()),
        }
        add_ambient(&mut arguments);
        let run = self.unique(&format!("t_{id}"));
        let stop = self.unique(&format!("p_term_{id}"));
        let reason = format!(
            "LLM output rejected for {tool}: {}",
            at(format!("{valid}.output.result.reason"))
        );
        let choose = self.unique(&format!("pgate_{id}"));
        let run_it = self.guarded(id, i, tool, arguments, &run);
        let gate = script_switch(
            &choose,
            "(function(){ return $.parsed && $.parsed.__parse_error ? \"err\" : \"ok\"; })()",
            json!({"parsed": at(format!("{valid}.output.result"))}),
            cases([("ok", run_it)]),
            vec![with_name(
                "TERMINATE_TASK",
                terminate(&stop, "FAILED", &reason),
            )],
        );
        self.inner.insert(choose, run);
        Ok(vec![
            call,
            inline(
                &read,
                scripts::PARSE_LLM_OUTPUT,
                json!({"llmOut": at(format!("{ask}.output.result"))}),
            ),
            inline(
                &valid,
                scripts::SCHEMA_VALIDATOR,
                json!({"parsed": at(format!("{read}.output.result")), "schema": schema.unwrap_or(json!({}))}),
            ),
            with_name("switch", gate),
        ])
    }

    /// The task of a tool, behind the checks that the tool has.
    fn guarded(&mut self, id: &str, i: usize, tool: &str, arguments: Object, name: &str) -> Tasks {
        let call = self.call(tool, arguments.clone(), name);
        let guardrails = self
            .tools
            .get(tool)
            .and_then(|t| t.guardrails.clone())
            .unwrap_or_default();
        if guardrails.is_empty() {
            return vec![call];
        }
        let base = format!("s_{id}_{i}_{}", reference(tool));
        let agent = format!("pac_{base}");
        let format = self.unique(&format!("{base}_format"));
        let mut own = arguments;
        AMBIENT.iter().for_each(|key| {
            own.shift_remove(*key);
        });
        let keys = own.keys().cloned().collect::<Vec<_>>();
        let mut tasks = vec![inline(
            &format,
            "(function(){  var keys = $.argKeys || []; var a = $.args || {};  var out = {};  for (var i = 0; i < keys.length; i++) { var k = keys[i]; out[k] = a[k]; }  try { return {formatted: JSON.stringify(out)}; }  catch(e) { return {formatted: String(out)}; }})()",
            json!({"argKeys": keys, "args": own}),
        )];
        let content = at(format!("{format}.output.result.formatted"));
        let guardrails = guardrails.iter().collect::<Vec<_>>();
        let Ok(checks) = Checks::before_call(&guardrails, &agent, &content) else {
            // A check that cannot be made must not let the call through.
            let reason = format!("A guardrail of tool '{tool}' is not valid");
            tasks.push(terminate(
                &format!("{agent}_guardrail_term"),
                "FAILED",
                &reason,
            ));
            return tasks;
        };
        let mut checking = json!(checks.tasks);
        name_tasks(&mut checking);
        tasks.extend(entries(&checking).cloned());

        let many = checks.verdicts.len() > 1;
        let mut inner = call;
        for (i, (check, inline)) in checks.verdicts.iter().enumerate().rev() {
            let suffix = if many {
                format!("_pg_{i}")
            } else {
                "_pg".into()
            };
            let verdict = format!("{check}.output{}", if *inline { ".result" } else { "" });
            let stop = |why: &str| {
                let name = format!("{agent}_guardrail_term_{why}{suffix}");
                let stop = terminate(&name, "FAILED", &at(format!("{verdict}.message")));
                (why.to_string(), vec![with_name("TERMINATE_TASK", stop)])
            };
            // Within a plan there is no turn to repeat, so every verdict ends it.
            let on_fail = guardrails[i]
                .on_fail
                .as_deref()
                .unwrap_or("raise")
                .to_lowercase();
            let mut routes = vec![stop("raise")];
            if matches!(on_fail.as_str(), "retry" | "fix" | "human") {
                routes.push(stop(&on_fail));
            }
            let gate = format!("{agent}_guardrail_gate{suffix}");
            self.inner.insert(gate.clone(), name.into());
            let gate = switch(
                &gate,
                at(format!("{verdict}.on_fail")),
                cases(routes),
                vec![inner],
            );
            inner = with_name("switch", gate);
        }
        tasks.push(inner);
        tasks
    }

    /// The task that runs a tool.
    fn call(&self, tool: &str, arguments: Object, name: &str) -> Value {
        let config = self.tools.get(tool);
        let kind = config
            .map(ToolConfig::kind)
            .filter(|k| !k.is_empty())
            .unwrap_or("worker");
        let settings = config.and_then(|c| c.config.clone()).unwrap_or_default();
        let get = |key: &str, default: Value| settings.get(key).cloned().unwrap_or(default);
        let own = || {
            let own = arguments
                .iter()
                .filter(|(k, _)| !AMBIENT.contains(&k.as_str()));
            Value::Object(own.map(|(k, v)| (k.clone(), v.clone())).collect())
        };
        let everything = || {
            let mut all = settings.clone();
            all.extend(arguments.clone());
            Value::Object(all)
        };
        let mut task = match kind {
            "agent_tool" => {
                let workflow = settings
                    .get("workflowName")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty());
                let workflow = workflow.map_or_else(|| format!("{tool}_agent_wf"), Into::into);
                let asked = ["request", "prompt", "message", "input", "query"];
                let asked = asked
                    .iter()
                    .find_map(|k| arguments.get(*k).filter(|v| !v.is_null()));
                let inputs =
                    json!({"prompt": asked.cloned().unwrap_or(json!("")), "session_id": SESSION});
                let mut task = named("SUB_WORKFLOW", &workflow, name, inputs);
                task["subWorkflowParam"] = json!({"name": workflow, "version": 1});
                task["retryCount"] = get("retryCount", json!(1));
                task["retryDelaySeconds"] = get("retryDelaySeconds", json!(2));
                task["retryLogic"] = json!("FIXED");
                if let Some(optional) = settings.get("optional") {
                    task["optional"] = optional.clone();
                }
                return task;
            }
            "human" => {
                let mut inputs = arguments;
                inputs.insert(
                    "__humanTaskDefinition".into(),
                    json!({
                        "assignmentCompletionStrategy": "LEAVE_OPEN", "displayName": tool,
                        "userFormTemplate": {"version": 0},
                    }),
                );
                return named("HUMAN", tool, name, Value::Object(inputs));
            }
            "http" | "api" => {
                let request = json!({
                    "uri": get("url", get("base_url", json!(""))),
                    "method": get("method", json!("GET")),
                    "headers": get("headers", json!({})),
                    "body": own(),
                    "accept": get("accept", json!("application/json")),
                    "contentType": get("contentType", json!("application/json")),
                    "connectionTimeOut": 30000,
                    "readTimeOut": 30000,
                });
                named("HTTP", tool, name, json!({"http_request": request}))
            }
            "mcp" => {
                let inputs = json!({
                    "mcpServer": get("server_url", json!("")), "method": tool, "arguments": own(),
                    "headers": get("headers", json!({})),
                });
                named("CALL_MCP_TOOL", "call_mcp_tool", name, inputs)
            }
            "generate_image" | "generate_audio" | "generate_video" | "generate_pdf" => {
                named(&kind.to_uppercase(), kind, name, everything())
            }
            "rag_index" => named("LLM_INDEX_TEXT", "llm_index_text", name, everything()),
            "rag_search" => named("LLM_SEARCH_INDEX", "llm_search_index", name, everything()),
            "pull_workflow_messages" => {
                let mut inputs = arguments;
                inputs
                    .entry("batchSize")
                    .or_insert_with(|| get("batchSize", json!(1)));
                named("PULL_WORKFLOW_MESSAGES", tool, name, Value::Object(inputs))
            }
            _ => worker(tool, name, Value::Object(arguments)),
        };
        retries(&mut task, 2);
        task
    }

    /// Put the outputs of earlier steps in place of `{"$ref": step}`.
    fn resolve(&self, node: &mut Value) -> Planned<()> {
        if let Some(target) = is_reference(node) {
            let Some(step) = target.as_str().filter(|s| !s.is_empty()) else {
                return Err(format!("$ref must be a non-empty string, got: {target}"));
            };
            let Some(output) = self.outputs.get(step) else {
                return Err(format!(
                    "$ref points at unknown step: '{step}' (must be in depends_on and exist in the plan)"
                ));
            };
            *node = json!(output);
            return Ok(());
        }
        match node {
            Value::Object(map) => map.values_mut().try_for_each(|v| self.resolve(v)),
            Value::Array(list) => list.iter_mut().try_for_each(|v| self.resolve(v)),
            _ => Ok(()),
        }
    }

    /// The checks after the last step, and what follows from them.
    fn validation(&mut self, plan: &Value, tasks: &mut Tasks, warnings: &mut Vec<String>) {
        let validations = entries(&plan["validation"]).collect::<Vec<_>>();
        if validations.is_empty() {
            tasks.extend(self.actions(&plan["on_success"], "ok"));
            if entries(&plan["on_failure"]).next().is_some() {
                warnings.push(
                    "on_failure ignored: plan has no validation, so it can never fail validation"
                        .into(),
                );
            }
            return;
        }
        let single = validations.len() == 1;
        let mut chains = Vec::new();
        let mut verdicts = Vec::new();
        for validation in validations {
            let mut arguments = object(validation["args"].clone());
            add_ambient(&mut arguments);
            let run = self.unique("val");
            let call = self.call(
                validation["tool"].as_str().unwrap_or_default(),
                arguments,
                &run,
            );
            let verdict = self.unique("val_eval");
            let condition = validation["success_condition"]
                .as_str()
                .filter(|c| !c.is_empty());
            let inputs = json!({"toolOut": at(format!("{run}.output.result")), "toolFull": at(format!("{run}.output"))});
            chains.push(vec![
                call,
                inline(&verdict, &verdict_script(condition, single), inputs),
            ]);
            verdicts.push(verdict);
        }
        let verdict = if single {
            tasks.extend(chains.into_iter().flatten());
            verdicts.remove(0)
        } else {
            let [split, meet] = ["val_fork", "val_join"].map(|name| self.unique(name));
            tasks.push(with_name("val_fork", fork(&split, chains)));
            tasks.push(with_name("val_join", join(&meet, &verdicts)));
            let all = self.unique("val_agg");
            let mut inputs = object(json!({"count": verdicts.len()}));
            for (i, verdict) in verdicts.iter().enumerate() {
                inputs.insert(
                    format!("v{i}"),
                    json!(at(format!("{verdict}.output.result"))),
                );
            }
            let expression = "(function(){ var all = true; for (var i = 0; i < $.count; i++) { var r = $['v' + i]; if (r == null) { all = false; continue; } var d; try { d = typeof r === 'string' ? JSON.parse(r) : r; } catch(e) { d = r; } if (typeof d === 'object' && d !== null && d.passed === false) all = false; else if (typeof d === 'string' && d.indexOf('ERROR') >= 0) all = false; } return all ? 'passed' : 'failed'; })()";
            tasks.push(inline(&all, expression, Value::Object(inputs)));
            all
        };
        let mut passed = self.actions(&plan["on_success"], "ok");
        let mut failed = self.actions(&plan["on_failure"], "fail");
        let stop = self.unique("term");
        failed.push(with_name(
            "TERMINATE_TASK",
            terminate(&stop, "FAILED", "Plan validation failed"),
        ));
        if passed.is_empty() {
            let nothing = set(&self.unique("ok_noop"), json!({"_validation": "passed"}));
            passed.push(with_name("SET_VARIABLE", nothing));
        }
        let choose = self.unique("vsw");
        let value = at(format!("{verdict}.output.result"));
        tasks.push(with_name(
            "switch",
            switch(&choose, value, cases([("passed", passed)]), failed),
        ));
        self.verdict = Some(verdict);
    }

    fn actions(&mut self, actions: &Value, prefix: &str) -> Tasks {
        let mut tasks = Vec::new();
        for action in entries(actions).filter(|a| a.is_object()) {
            let mut arguments = object(action["args"].clone());
            add_ambient(&mut arguments);
            let name = self.unique(prefix);
            tasks.push(self.call(&as_text(&action["tool"]), arguments, &name));
        }
        tasks
    }
}

fn with_name(name: &str, mut task: Value) -> Value {
    task["name"] = json!(name);
    task
}

fn inline(reference: &str, expression: &str, inputs: Value) -> Value {
    with_name("INLINE_TASK", script(reference, expression, inputs))
}

fn retries(task: &mut Value, delay: i64) {
    task["retryCount"] = json!(1);
    task["retryLogic"] = json!("FIXED");
    task["retryDelaySeconds"] = json!(delay);
}

fn add_ambient(arguments: &mut Object) {
    arguments.shift_remove("credentials");
    arguments.insert("session_id".into(), json!(SESSION));
    arguments.insert("cwd".into(), json!("${workflow.input.cwd}"));
    arguments.insert("media".into(), json!(MEDIA));
}

/// Steps that a value refers to, in the order in which they come up.
fn referenced(node: &Value, found: &mut Vec<String>) {
    if let Some(target) = is_reference(node) {
        if let Some(step) = target.as_str().filter(|s| !s.is_empty())
            && !found.iter().any(|f| f == step)
        {
            found.push(step.into());
        }
        return;
    }
    match node {
        Value::Object(map) => map.values().for_each(|v| referenced(v, found)),
        Value::Array(list) => list.iter().for_each(|v| referenced(v, found)),
        _ => {}
    }
}

/// Every step after the ones it depends on.
fn in_order(steps: &[Value]) -> Planned<Vec<&Value>> {
    let ids = steps
        .iter()
        .map(|s| s["id"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    let position = |id: &str| ids.iter().position(|i| *i == id);
    let mut order = Vec::new();
    let mut done = vec![false; steps.len()];
    for start in 0..steps.len() {
        // The steps that are being looked at, each with the next dependency to follow.
        let mut path = if done[start] {
            Vec::new()
        } else {
            vec![(start, 0)]
        };
        while let Some((step, next)) = path.last_mut() {
            let step = *step;
            let Some(need) = steps[step]["depends_on"].get(*next).and_then(Value::as_str) else {
                done[step] = true;
                order.push(&steps[step]);
                path.pop();
                continue;
            };
            *next += 1;
            let Some(need) = position(need).filter(|n| !done[*n]) else {
                continue;
            };
            if let Some(from) = path.iter().position(|(s, _)| *s == need) {
                let circle = path[from..].iter().map(|(s, _)| ids[*s]).chain([ids[need]]);
                return Err(format!(
                    "Cycle in depends_on: {}",
                    circle.collect::<Vec<_>>().join(" -> ")
                ));
            }
            path.push((need, 0));
        }
    }
    Ok(order)
}

fn verdict_script(condition: Option<&str>, single: bool) -> String {
    let Some(condition) = condition else {
        let parse = "  var d; try { d = typeof raw === 'string' ? JSON.parse(raw) : raw; } catch(e) { d = raw; }";
        return if single {
            format!(
                "(function(){{{RAW}  if (raw == null) return 'failed';{parse}  if (typeof d === 'object' && d !== null && d.passed === false) return 'failed';  if (typeof d === 'string' && d.indexOf('ERROR') >= 0) return 'failed';  return 'passed';}})()"
            )
        } else {
            format!(
                "(function(){{{RAW}  if (raw == null) return {{passed: false, reason: 'null output'}};{parse}  if (typeof d === 'object' && d !== null && d.passed === false) return {{passed: false, reason: d.reason || 'passed=false'}};  if (typeof d === 'string' && d.indexOf('ERROR') >= 0) return {{passed: false, reason: d}};  return {{passed: true}};}})()"
            )
        };
    };
    let parse = "  var out; try { out = typeof raw === 'string' ? JSON.parse(raw) : (raw || {}); } catch(e) { out = raw; }";
    let answer = if single {
        "return ok ? 'passed' : 'failed'; } catch(e) { return 'failed'; }"
    } else {
        "return {passed: !!ok}; } catch(e) { return {passed: false, reason: 'condition error: ' + e.message}; }"
    };
    format!(
        "(function(){{{RAW}{parse}  try {{ var ok = (function($){{ return ({condition}); }})(out);  {answer}}})()"
    )
}
