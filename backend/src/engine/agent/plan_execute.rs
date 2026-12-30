//! Plan and execute: a planner writes a plan as JSON, the plan becomes a workflow, and
//! another agent takes over when that does not work.

use serde_json::{Value, json};

use super::build::*;
use super::compile::{as_text, definition, finish, sub_agent};
use super::config::{AgentConfig, Object, ToolConfig, reference, text};
use super::{schema_subset, scripts, tools};
use crate::engine::EngineError;

const PLAN_SCHEMA: &str = include_str!("plan_schema.md");
const CONTEXT: &str = "${workflow.variables.context}";
const CWD: &str = "${workflow.input.cwd}";

pub(crate) fn plan_workflow_name(parent: &str) -> String {
    format!("pe_{}_plan", reference(parent))
}

fn unusable<T>(message: String) -> Built<T> {
    Err(EngineError::Internal(message))
}

pub(crate) fn compile(agent: &AgentConfig) -> Built<Value> {
    let name = agent.name();
    let Some(planner) = agent.planner.as_deref() else {
        return invalid(
            "PLAN_EXECUTE strategy requires ``planner=<Agent>`` on the parent agent. The legacy ``agents=[planner, fallback]`` positional shape is no longer accepted — set the named slots ``planner=`` (required) and ``fallback=`` (optional) instead.",
        );
    };
    check_tools(agent)?;
    let mut definition = definition(agent, "Plan-Execute harness: ");
    let prefix = agent.reference();
    let step = |step: &str| format!("{prefix}_{step}");
    let resolve = step("ctx_resolve");
    let mut tasks = vec![
        resolve_context(&resolve),
        set(
            &step("ctx_init"),
            json!({"context": at(format!("{resolve}.output.result"))}),
        ),
    ];

    let (before, context) = planner_context(agent, &prefix)?;
    let mut prompt = String::from(PROMPT);
    if let Some(context) = context {
        prompt.push_str(&format!(
            "\n\n## Reference Context\n{}",
            at(format!("{context}.output.result"))
        ));
    }
    if !agent.tools().is_empty() {
        prompt.push_str(&format!("\n\n{}", available_tools(agent.tools())));
    }
    prompt.push_str(&format!("\n\n{PLAN_SCHEMA}"));
    plan_stage(planner, &prefix, &prompt, before, &mut tasks)?;

    let mut content = String::new();
    if let Some(source) = &agent.plan_source {
        let tool = source
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if tool.trim().is_empty() {
            return invalid("plan_source must include a non-empty 'tool' field");
        }
        if !agent.tools().iter().any(|t| t.name() == tool) {
            return invalid(format!(
                "plan_source.tool '{tool}' is not registered as a harness-level tool on '{name}'. The plan_reader task is emitted in the harness's task namespace, so the tool must be declared in tools=[...] on the harness itself (declaring it on a sub-agent does not work)."
            ));
        }
        let mut inputs = object(source.get("args").cloned().unwrap_or_default());
        inputs.extend(object(
            json!({"session_id": SESSION, "cwd": CWD, "media": MEDIA}),
        ));
        let mut read = worker(tool, &step("plan_reader"), Value::Object(inputs));
        read["optional"] = json!(true);
        tasks.push(read);
        content = at(format!("{}.output.result", step("plan_reader")));
    }
    let extract = step("extract_json");
    tasks.push(script(
        &extract,
        scripts::EXTRACT_JSON_FENCE,
        json!({
            "staticPlan": "${workflow.input.static_plan}",
            "rawResult": at(format!("{}.output.result", step("planner"))),
            "coercedResult": at(format!("{}.output.result", step("planner_coerce"))),
            "planReaderContent": content,
        }),
    ));
    let plan = at(format!("{extract}.output.result.plan_json"));
    let written = at(format!("{extract}.output.result.markdown_plan"));
    let has_plan = step("has_json");
    tasks.push(script(&has_plan, scripts::HAS_PLAN, json!({"json": plan})));
    tasks.push(switch(
        &step("plan_route"),
        at(format!("{has_plan}.output.result")),
        cases([("has_plan", run_plan(agent, &prefix, &plan, &written)?)]),
        without_plan(agent, &prefix, &written)?,
    ));
    let select = step("output_select");
    let result = json!({"r": "${workflow.variables.final_result}"});
    tasks.push(script(&select, scripts::SELECT_PLAN_OUTPUT, result));
    let output = json!({"result": at(format!("{select}.output.result")), "context": CONTEXT});
    finish(&mut definition, agent, tasks, output);
    Ok(definition)
}

fn check_tools(agent: &AgentConfig) -> Built<()> {
    let name = agent.name();
    if agent.fallback.is_none() {
        let mut offenders = Vec::new();
        for tool in agent.tools() {
            for guardrail in tool.guardrails.iter().flatten() {
                let on_fail = text(&guardrail.on_fail);
                if guardrail.on_fail.is_some() && !on_fail.eq_ignore_ascii_case("raise") {
                    offenders.push(format!(
                        "{}:{} (on_fail={on_fail})",
                        tool.name(),
                        text(&guardrail.name)
                    ));
                }
            }
        }
        if !offenders.is_empty() {
            return unusable(format!(
                "PLAN_EXECUTE harness '{name}' has guardrails with on_fail=retry|fix|human but no fallback agent. In plan mode these collapse to TERMINATE — the user-intended retry-with-feedback semantics do not apply. Either configure a ``fallback=<Agent>`` on the harness, or set ``on_fail=raise`` on these guardrails to acknowledge fail-closed semantics. Offenders: {}",
                offenders.join(", ")
            ));
        }
    }
    for tool in agent.tools() {
        let schema = tool.input_schema.as_ref().and_then(Value::as_object);
        let location = format!("PLAN_EXECUTE '{name}': tool '{}' inputSchema", tool.name());
        if let Some(problem) = schema.and_then(|s| schema_subset::problem(s, &location)) {
            return unusable(problem);
        }
    }
    Ok(())
}

fn available_tools(tools: &[ToolConfig]) -> String {
    let mut told = String::from(
        "## Available tools\n\nYour plan's ``operations[].tool`` field MUST use a tool name from the list below. Any other name will fail plan validation and route to the fallback agent.\n\n",
    );
    for tool in tools {
        told.push_str(&format!(
            "- **`{}`**",
            tool.name.as_deref().unwrap_or("(unnamed)")
        ));
        if !text(&tool.description).is_empty() {
            told.push_str(&format!(" — {}", text(&tool.description)));
        }
        told.push('\n');
        let properties = tool
            .input_schema
            .as_ref()
            .and_then(|s| s.get("properties")?.as_object());
        if let Some(properties) = properties.filter(|p| !p.is_empty()) {
            let arguments = properties.iter().map(|(name, about)| {
                let kind = about
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("string");
                format!("\"{name}\": <{kind}>")
            });
            told.push_str(&format!(
                "    args: {{{}}}\n",
                arguments.collect::<Vec<_>>().join(", ")
            ));
        }
    }
    told
}

/// Tasks that collect what the planner should know, and the one that writes it down.
fn planner_context(agent: &AgentConfig, prefix: &str) -> Built<(Tasks, Option<String>)> {
    let mut entries = Vec::new();
    let mut fetches = Vec::new();
    for (i, entry) in agent.planner_context.iter().flatten().enumerate() {
        let filled = |key: &str| entry[key].as_str().filter(|v| !v.is_empty());
        if let Some(text) = filled("text") {
            entries.push(json!({"type": "text", "text": text}));
            continue;
        }
        let Some(url) = filled("url") else { continue };
        let fetch = format!("{prefix}_ctx_fetch_{i}");
        let mut headers = Object::new();
        for (name, value) in entry["headers"].as_object().into_iter().flatten() {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_string);
            if value.contains(['\r', '\n']) {
                return invalid(format!(
                    "plannerContext header '{name}' contains CR/LF — rejected to prevent HTTP response splitting"
                ));
            }
            headers.insert(name.clone(), json!(tools::as_secrets(&value)));
        }
        let required = entry["required"] != json!(false);
        let number = |key: &str, default: i64| entry[key].as_f64().map_or(default, |n| n as i64);
        let max_bytes = number("maxBytes", 16_384);
        let mut task = named(
            "PLANNER_CONTEXT_FETCH",
            "PLANNER_CONTEXT_FETCH",
            &fetch,
            json!({
                "url": url, "headers": headers, "required": required, "maxBytes": max_bytes,
                "ttl_seconds": number("ttlSeconds", 60),
            }),
        );
        if !required {
            task["optional"] = json!(true);
        }
        fetches.push((fetch.clone(), task));
        entries.push(json!({
            "type": "url", "url": url, "required": required, "maxBytes": max_bytes,
            "body": at(format!("{fetch}.output.response.body")),
            "statusCode": at(format!("{fetch}.output.response.statusCode")),
        }));
    }
    if entries.is_empty() {
        return Ok((Vec::new(), None));
    }
    let (references, mut tasks): (Vec<_>, Vec<_>) = fetches.into_iter().unzip();
    if tasks.len() > 1 {
        let branches = tasks.into_iter().map(|t| vec![t]).collect();
        tasks = vec![
            fork(&format!("{prefix}_ctx_fork"), branches),
            join(&format!("{prefix}_ctx_join"), &references),
        ];
    }
    let build = format!("{prefix}_ctx_build");
    tasks.push(script(
        &build,
        scripts::PLANNER_CONTEXT_BUILDER,
        json!({"entries": entries}),
    ));
    Ok((tasks, Some(build)))
}

/// Ask the planner, unless the caller brought a plan.
fn plan_stage(
    planner: &AgentConfig,
    prefix: &str,
    prompt: &str,
    before: Tasks,
    tasks: &mut Tasks,
) -> Built<()> {
    let step = |step: &str| format!("{prefix}_{step}");
    let (gate, run, merge) = (
        step("planner_gate"),
        step("planner"),
        step("planner_ctx_merge"),
    );
    let plan = json!({"staticPlan": "${workflow.input.static_plan}"});
    tasks.push(script(&gate, scripts::NEEDS_PLANNER, plan));
    let mut live = before;
    live.extend([
        sub_agent(planner, &run, prompt, CONTEXT)?,
        merge_context(&merge, CONTEXT, at(format!("{run}.output.context"))),
        set(
            &step("planner_ctx_set"),
            json!({"context": at(format!("{merge}.output.result"))}),
        ),
        as_text(&step("planner_coerce"), at(format!("{run}.output.result"))),
    ]);
    let skipped = "(function(){ return {result: '[planner skipped — static_plan supplied]'}; })();";
    let mut route = task(
        "SWITCH",
        &step("planner_route"),
        json!({"route": at(format!("{gate}.output.result"))}),
    );
    route["evaluatorType"] = json!("value-param");
    route["expression"] = json!("route");
    route["decisionCases"] = cases([(
        "skip",
        vec![script(&step("planner_skipped"), skipped, json!({}))],
    )]);
    route["defaultCase"] = json!(live);
    tasks.push(route);
    Ok(())
}

fn run_plan(agent: &AgentConfig, prefix: &str, plan: &str, written: &str) -> Built<Tasks> {
    let step = |step: &str| format!("{prefix}_{step}");
    let build = step("plan_and_compile");
    let mut inputs = json!({
        "planJson": plan,
        "parentName": agent.name,
        "model": agent.model.as_deref().unwrap_or("openai/gpt-4o-mini"),
    });
    if agent.timeout_seconds > 0 {
        inputs["harnessTimeoutSeconds"] = json!(agent.timeout_seconds);
    }
    let known = agent
        .tools()
        .iter()
        .map(ToolConfig::name)
        .filter(|n| !n.is_empty());
    let known = known.collect::<Vec<_>>();
    if !known.is_empty() {
        inputs["knownToolNames"] = json!(known);
    }
    if !agent.tools().is_empty() {
        inputs["parentTools"] = json!(agent.tools());
    }
    let built = step("compile_status");
    let definition = at(format!("{build}.output.workflowDef"));
    let status = json!({"wfDef": definition, "err": at(format!("{build}.output.error"))});

    let not_built = if agent.fallback.is_some() {
        let mut tasks = fall_back(agent, &step("compile"), written, &build)?;
        let result = at(format!("{prefix}_compile_fallback.output.result"));
        tasks.push(set(
            &step("compile_fallback_set"),
            json!({"final_result": result}),
        ));
        tasks
    } else {
        let reason = format!(
            "Plan compilation failed: {}",
            at(format!("{build}.output.error"))
        );
        vec![terminate(&step("compile_fail"), "FAILED", &reason)]
    };

    let (name, run, outcome) = (
        plan_workflow_name(agent.name()),
        step("plan_exec"),
        step("exec_status"),
    );
    let passed = json!({"prompt": PROMPT, "session_id": SESSION, "context": CONTEXT, "cwd": CWD, "media": MEDIA});
    let mut execute = named("SUB_WORKFLOW", &name, &run, passed);
    execute["subWorkflowParam"] =
        json!({"name": name, "version": 1, "workflowDefinition": definition});
    execute["optional"] = json!(true);
    let mut failed = fall_back(agent, prefix, written, &run)?;
    if agent.fallback.is_some() {
        let result = at(format!("{prefix}_fallback.output.result"));
        failed.push(set(&step("fallback_set"), json!({"final_result": result})));
    }
    let done = set(
        &step("exec_success_set"),
        json!({"final_result": at(format!("{run}.output.result"))}),
    );
    let run_it = vec![
        execute,
        script(
            &outcome,
            "(function(){ var s = String($.taskStatus || ''); return (s === 'COMPLETED') ? 'success' : 'failed'; })()",
            json!({"taskStatus": at(format!("{run}.status"))}),
        ),
        switch(
            &step("exec_route"),
            at(format!("{outcome}.output.result")),
            cases([("failed", failed)]),
            vec![done],
        ),
    ];
    Ok(vec![
        named("PLAN_AND_COMPILE", "plan_and_compile", &build, inputs),
        script(
            &built,
            "(function(){ if ($.err || !$.wfDef) return 'compile_failed'; return 'ok'; })()",
            status,
        ),
        switch(
            &step("compile_gate"),
            at(format!("{built}.output.result")),
            cases([("compile_failed", not_built)]),
            run_it,
        ),
    ])
}

/// The agent that takes over, with its own number of turns when the parent sets one.
fn fallback_agent(agent: &AgentConfig) -> Option<AgentConfig> {
    let mut fallback = agent.fallback.as_deref()?.clone();
    fallback.max_turns = agent.fallback_max_turns.unwrap_or(fallback.max_turns);
    Some(fallback)
}

fn fall_back(agent: &AgentConfig, prefix: &str, plan: &str, failed: &str) -> Built<Tasks> {
    let Some(fallback) = fallback_agent(agent) else {
        let reason = "Plan execution failed and no fallback agent configured";
        return Ok(vec![terminate(
            &format!("{prefix}_no_fallback_term"),
            "FAILED",
            reason,
        )]);
    };
    let prompt = format!("{prefix}_fb_prompt");
    let expression = "(function(){ var errors = ''; try { errors = JSON.stringify($.execOutput || {}, null, 2); } catch(e) { errors = String($.execOutput); } return $.originalPrompt + '\\n\\nPlan:\\n' + $.plan + '\\n\\nExecution errors:\\n' + errors; })()";
    let inputs = json!({"plan": plan, "execOutput": at(format!("{failed}.output")), "originalPrompt": PROMPT});
    let told = at(format!("{prompt}.output.result"));
    Ok(vec![
        script(&prompt, expression, inputs),
        sub_agent(&fallback, &format!("{prefix}_fallback"), &told, CONTEXT)?,
    ])
}

fn without_plan(agent: &AgentConfig, prefix: &str, written: &str) -> Built<Tasks> {
    let step = |step: &str| format!("{prefix}_{step}");
    let Some(fallback) = fallback_agent(agent) else {
        let reason = "No JSON plan found and no fallback agent configured";
        return Ok(vec![terminate(&step("noplan_term"), "FAILED", reason)]);
    };
    let (prompt, run) = (step("np_prompt"), step("noplan_fallback"));
    let expression =
        "(function(){ return $.originalPrompt + '\\n\\nPlanner output:\\n' + $.plan; })()";
    let result = json!({"final_result": at(format!("{run}.output.result"))});
    Ok(vec![
        script(
            &prompt,
            expression,
            json!({"plan": written, "originalPrompt": PROMPT}),
        ),
        sub_agent(
            &fallback,
            &run,
            &at(format!("{prompt}.output.result")),
            CONTEXT,
        )?,
        set(&step("noplan_fallback_set"), result),
    ])
}
