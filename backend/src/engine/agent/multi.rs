//! Agents that lead other agents, one function per strategy.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::build::*;
use super::compile::*;
use super::config::{AgentConfig, Handoff, Object, Strategy, ToolConfig, reference, text};
use super::guardrails::{Checks, wants_retry};
use super::human::Question;
use super::plan_execute;
use super::scripts::{self, fill};
use super::tools::{Calls, specs};

const FINAL_PROMPT: &str = "Based on the work done by the agents above, provide your final response to the user. IMPORTANT: Include ALL details from every agent's response — do NOT summarize or omit code examples, technical specifications, or specific recommendations. Organize the information coherently but preserve completeness.";
const CONTEXT: &str = "${workflow.variables.context}";

pub(crate) fn compile(agent: &AgentConfig) -> Built<Value> {
    let mut names = HashSet::new();
    if !agent.agents().iter().all(|a| names.insert(a.name())) {
        return invalid(format!(
            "Duplicate agent names in '{}'. Each sub-agent must have a unique name.",
            agent.name()
        ));
    }
    let team = match agent.strategy.unwrap_or_default() {
        Strategy::Handoff | Strategy::Router => coordinated(agent)?,
        Strategy::Sequential => sequential(agent)?,
        Strategy::Parallel => parallel(agent)?,
        Strategy::RoundRobin | Strategy::Random => rotation(agent)?,
        Strategy::Swarm => swarm(agent)?,
        Strategy::Manual => manual(agent)?,
        Strategy::PlanExecute => plan_execute::compile(agent)?,
    };
    if agent.output_guardrails().is_empty() {
        Ok(team)
    } else {
        guarded(agent, team)
    }
}

/// Run the whole team again until its answer passes the checks.
fn guarded(agent: &AgentConfig, team: Value) -> Built<Value> {
    let run = step_name(agent, "strategy");
    let inputs = json!({"prompt": PROMPT, "media": MEDIA, "session_id": SESSION});
    let mut team = sub_workflow("", &run, team, inputs);
    if let Some(task) = team.as_object_mut() {
        task.shift_remove("name");
    }
    let content = at(format!("{run}.output.result"));
    let checks = Checks::output(&agent.output_guardrails(), agent.name(), &content, None)?;
    let turn = step_name(agent, "guardrail_loop");
    let condition = format!(
        "if ( $.{}_guardrail_loop['iteration'] < {} && ({}) ) {{ true; }} else {{ false; }}",
        agent.name(),
        agent.turns(),
        wants_retry(&checks.verdicts)
    );
    let read = checks
        .verdicts
        .iter()
        .map(|(name, _)| (name.clone(), json!(at(name))));
    let read = read.collect::<Object>();
    let mut over = vec![team];
    over.extend(checks.tasks);
    let mut definition = definition(agent, "Agent workflow for ");
    definition["tasks"] = json!([repeat(&turn, condition, over, read)]);
    definition["outputParameters"] = json!({"result": content});
    Ok(definition)
}

fn introductions(agent: &AgentConfig) -> String {
    let said = agent
        .agents()
        .iter()
        .filter(|a| !text(&a.introduction).is_empty());
    said.map(|a| format!("[{}]: {}", a.name(), text(&a.introduction)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The conversation as it starts: what the agents say about themselves, then the prompt.
fn opening(agent: &AgentConfig) -> String {
    match introductions(agent) {
        said if said.is_empty() => PROMPT.into(),
        said => format!("{said}\n\n{PROMPT}"),
    }
}

/// A last call that writes one answer from the whole conversation.
fn synthesis(agent: &AgentConfig, instructions: &str) -> Built<Value> {
    let gap = if instructions.is_empty() { "" } else { "\n\n" };
    let messages = [
        message("system", format!("{instructions}{gap}{FINAL_PROMPT}")),
        message("user", CONVERSATION),
    ];
    let tokens = agent.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    let inputs = json!({"maxTokens": tokens, "messages": messages});
    llm(&step_name(agent, "final"), agent.model.as_deref(), inputs)
}

/// Handoff and router: a coordinator picks the next agent until the work is done.
fn coordinated(agent: &AgentConfig) -> Built<Value> {
    let routed = agent.strategy == Some(Strategy::Router);
    if !routed {
        parse_model(agent.model.as_deref())?;
    }
    let about = if routed {
        "Router agent: "
    } else {
        "Handoff agent: "
    };
    let mut definition = definition(agent, about);
    let step = |step: &str| step_name(agent, step);
    let (mut tasks, own) = instructions(agent, &step("instructions"));
    let agents = agent.agents();
    if let Some(reserved) = agents
        .iter()
        .find(|a| a.name().eq_ignore_ascii_case("done"))
    {
        return invalid(format!(
            "Sub-agent name '{}' in '{}' is reserved: the coordinator uses DONE as its completion signal. Rename the agent.",
            reserved.name(),
            agent.name()
        ));
    }
    let names = agents.iter().map(AgentConfig::name).collect::<Vec<_>>();
    let pick = step("router");
    let mut picked = format!("{pick}.output.result");

    let router = agent
        .router
        .as_ref()
        .filter(|_| routed)
        .and_then(Value::as_object);
    let choose = match router {
        Some(router) if router.get("kind") == Some(&json!("decision")) => {
            picked = format!("{pick}.output.selectedCase");
            decision(&pick, router, &names)?
        }
        Some(router) if router.contains_key("taskName") => {
            let inputs = json!({"prompt": CONVERSATION, "conversation": CONVERSATION});
            worker(
                router["taskName"].as_str().unwrap_or_default(),
                &pick,
                inputs,
            )
        }
        Some(router) if router.contains_key("model") || router.contains_key("name") => {
            let router: AgentConfig = serde_json::from_value(json!(router))
                .map_err(|e| crate::engine::EngineError::InvalidInput(e.to_string()))?;
            parse_model(router.model.as_deref())?;
            let (before, instructions) = instructions(&router, &step("router_instructions"));
            tasks.extend(before);
            coordinator(agent, &pick, router.model.as_deref(), &instructions, &names)?
        }
        _ => coordinator(agent, &pick, agent.model.as_deref(), &own, &names)?,
    };

    let normalize = step("route_norm");
    let route = at(format!("{normalize}.output.result"));
    let annotate = step("route_annotate");
    let mut targets = Vec::new();
    for (i, sub) in agents.iter().enumerate() {
        targets.push((sub.name(), handoff_turn(agent, sub, i, "")?));
    }
    let done = script(
        &step("done_noop"),
        "(function() { return {result: 'done'}; })()",
        json!({}),
    );
    targets.push(("DONE", vec![done]));
    let default = match agents.first() {
        Some(first) => handoff_turn(agent, first, 0, "_default")?,
        None => Vec::new(),
    };
    let over = vec![
        choose,
        script(
            &normalize,
            fill(
                scripts::NORMALIZE_ROUTER_DECISION,
                &[("agents", &json!(names))],
            ),
            json!({"raw": at(picked)}),
        ),
        script(
            &annotate,
            "(function() { var d = $.decision; if (d === 'DONE') return $.prev; return $.prev + '\\n\\n[coordinator -> ' + d + ']'; })()",
            json!({"prev": CONVERSATION, "decision": route}),
        ),
        set(
            &step("route_set"),
            json!({"conversation": at(format!("{annotate}.output.result"))}),
        ),
        switch(&step("switch"), route, cases(targets), default),
    ];
    let turn = step("loop");
    let condition = format!(
        "if ( $.{turn}['iteration'] < {} && $.{normalize}['result'] != 'DONE' ) {{ true; }} else {{ false; }}",
        agent.turns()
    );

    let resolve = step("ctx_resolve");
    tasks.push(resolve_context(&resolve));
    let start = json!({
        "conversation": opening(agent),
        "_agent_state": at(format!("{resolve}.output.result")),
    });
    tasks.push(set(&step("init"), start));
    tasks.push(repeat(
        &turn,
        condition,
        over,
        object(json!({&*normalize: at(&normalize)})),
    ));
    let result = if agent.synthesizes() {
        tasks.push(synthesis(agent, &own)?);
        at(format!("{}.output.result", step("final")))
    } else if routed && agent.turns() == 1 {
        "${workflow.variables.selectedResult}".into()
    } else {
        CONVERSATION.into()
    };
    finish(
        &mut definition,
        agent,
        tasks,
        json!({"result": result, "context": STATE}),
    );
    Ok(definition)
}

/// A small workflow that asks a model which agent is next.
fn coordinator(
    agent: &AgentConfig,
    name: &str,
    model: Option<&str>,
    instructions: &str,
    names: &[&str],
) -> Built<Value> {
    let team = agent.name();
    let gap = if instructions.is_empty() { "" } else { "\n\n" };
    let about = agent
        .agents()
        .iter()
        .map(|a| format!("- {}: {}\n", a.name(), a.summary(|| a.name().into())));
    let system = format!(
        "{instructions}{gap}You are a coordinator that delegates tasks to specialized agents.\n\nAvailable agents:\n{}\nScope of your responsibility:\n- You may have been delegated only PART of a larger request. If the conversation contains a delegation note addressed to your team '{team}' — a line like '[<sender> -> {team}]: <instructions>' — judge completion against the MOST RECENT such note's instructions, not the entire original request.\n- If the most recent note addressed to you carries no instructions, complete the parts of the request your agents can handle, then respond DONE.\n- A part of the request is OUT OF SCOPE only if NONE of your available agents could plausibly handle it. Out-of-scope parts are NOT your responsibility: never delegate them, and do NOT withhold DONE because of them. When in doubt, delegate to the closest-matching agent.\n\nBased on the conversation so far, decide the next action:\n- Carefully analyze the user's COMPLETE request. It may contain MULTIPLE parts that require DIFFERENT agents.\n- If ANY in-scope part of the request has NOT yet been addressed by an appropriate agent, respond with ONLY the name of the agent that should handle the unaddressed part (one of: {})\n- ONLY if ALL parts of the request that are in scope have been fully addressed, respond with ONLY the word DONE\n\nImportant: Review the full conversation to check which parts have been handled. Do NOT say DONE until every distinct in-scope part of the request has received a response from a suitable agent.\n\nRespond with a single word — either an agent name or DONE. No other text.",
        about.collect::<String>(),
        names.join(", "),
    );
    let ask = format!("{name}_llm");
    let messages = [
        message("system", system),
        message("user", "${workflow.input.conversation}"),
    ];
    let mut definition = json!({
        "name": format!("{name}_wf"),
        "version": 1,
        "description": format!("Router sub-workflow for {name}"),
        "inputParameters": ["conversation"],
        "tasks": [llm(&ask, model, json!({"maxTokens": 4096, "messages": messages, "temperature": 0}))?],
        "outputParameters": {"result": at(format!("{ask}.output.result"))},
    });
    stamp(&mut definition, agent);
    Ok(sub_workflow(
        name,
        name,
        definition,
        json!({"conversation": CONVERSATION}),
    ))
}

/// A switch that a decision model answers instead of a language model.
fn decision(name: &str, router: &Object, agents: &[&str]) -> Built<Value> {
    let model = router
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty());
    let questions = router.get("questions").and_then(Value::as_object);
    let (Some(model), Some(questions)) = (model, questions) else {
        return invalid("Decision router requires model and questions");
    };
    let fits = |question: &Value| {
        let choices = question["choices"].as_object();
        question["type"] == "choice"
            && choices.is_some_and(|c| {
                c.len() == agents.len() && agents.iter().all(|a| c.contains_key(*a))
            })
    };
    let mut fitting = questions
        .iter()
        .filter(|(_, q)| fits(q))
        .map(|(name, _)| name);
    let (Some(question), None) = (fitting.next(), fitting.next()) else {
        return invalid(
            "Decision router requires exactly one choice question whose choices are the configured agent names",
        );
    };
    let mut inputs = json!({"model": model, "state": CONVERSATION, "questions": questions});
    if let Some(provider) = router
        .get("provider")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    {
        inputs["provider"] = json!(provider);
    }
    let mut task = task("SWITCH", name, inputs);
    task["evaluatorType"] = json!("decision");
    task["expression"] = json!(question);
    task["decisionCases"] = cases(agents.iter().map(|a| (*a, Vec::new())));
    task["defaultCase"] = json!([]);
    Ok(task)
}

/// Names of the tasks around one turn of a sub-agent.
struct Turn {
    run: String,
    concat: String,
    merge: String,
    set: String,
}

/// Run a sub-agent and add its answer to the conversation.
fn turn(sub: &AgentConfig, names: &Turn, more: Value) -> Built<Tasks> {
    let answer = at(format!("{}.output.result", names.run));
    let mut state = object(json!({"conversation": at(format!("{}.output.result", names.concat))}));
    state.extend(object(more));
    state.insert(
        "_agent_state".into(),
        json!(at(format!("{}.output.result", names.merge))),
    );
    Ok(vec![
        sub_agent(sub, &names.run, CONVERSATION, STATE)?,
        script(
            &names.concat,
            fill(scripts::CONCAT, &[("agent", &scripts::escaped(sub.name()))]),
            json!({"prev": CONVERSATION, "response": answer}),
        ),
        merge_context(
            &names.merge,
            STATE,
            at(format!("{}.output.context", names.run)),
        ),
        set(&names.set, Value::Object(state)),
    ])
}

fn handoff_turn(agent: &AgentConfig, sub: &AgentConfig, i: usize, suffix: &str) -> Built<Tasks> {
    let parent = agent.name();
    let names = Turn {
        run: format!("{parent}_handoff_{i}_{}{suffix}", sub.name()),
        concat: format!("{parent}_hconcat_{i}{suffix}"),
        merge: format!("{parent}_hctx_merge_{i}{suffix}"),
        set: format!("{parent}_hset_{i}{suffix}"),
    };
    let only_one =
        agent.strategy == Some(Strategy::Router) && agent.max_turns == 1 && !agent.synthesizes();
    let more = if only_one {
        json!({"selectedResult": at(format!("{}.output.result", names.run))})
    } else {
        json!({})
    };
    turn(sub, &names, more)
}

fn rotation_turns(agent: &AgentConfig) -> Built<Value> {
    let parent = agent.name();
    let mut turns = Vec::new();
    for (i, sub) in agent.agents().iter().enumerate() {
        let names = Turn {
            run: format!("{parent}_agent_{i}_{}", sub.name()),
            concat: format!("{parent}_concat_{i}"),
            merge: format!("{parent}_rctx_merge_{i}"),
            set: format!("{parent}_set_{i}"),
        };
        let remember = agent.allowed_transitions.is_some();
        let more = if remember {
            json!({"last_agent": i.to_string()})
        } else {
            json!({})
        };
        turns.push((i.to_string(), turn(sub, &names, more)?));
    }
    Ok(cases(turns))
}

/// One agent after the other, each with the answer of the one before.
fn sequential(agent: &AgentConfig) -> Built<Value> {
    let mut definition = definition(agent, "Sequential pipeline: ");
    let resolve = step_name(agent, "ctx_init_resolve");
    let mut tasks = vec![
        resolve_context(&resolve),
        set(
            &step_name(agent, "ctx_init"),
            json!({"context": at(format!("{resolve}.output.result"))}),
        ),
    ];
    let result = stages(agent, 0, PROMPT.into(), &mut tasks)?;
    finish(
        &mut definition,
        agent,
        tasks,
        json!({"result": result, "context": CONTEXT}),
    );
    Ok(definition)
}

/// The stages from `first` on. A gate puts the stages after it into a switch.
fn stages(
    agent: &AgentConfig,
    first: usize,
    mut previous: String,
    tasks: &mut Tasks,
) -> Built<String> {
    let agents = agent.agents();
    let run = |i: usize| step_name(agent, &format!("step_{i}_{}", agents[i].name()));
    for (i, sub) in agents.iter().enumerate().skip(first) {
        let run_ref = run(i);
        let prompt = if i > 0 {
            format!("{PROMPT}\n\nPrevious agent output:\n{previous}")
        } else {
            previous
        };
        tasks.push(sub_agent(sub, &run_ref, &prompt, CONTEXT)?);
        if first == 0 {
            let merge = step_name(agent, &format!("ctx_merge_{i}"));
            tasks.push(merge_context(
                &merge,
                CONTEXT,
                at(format!("{run_ref}.output.context")),
            ));
            let merged = json!({"context": at(format!("{merge}.output.result"))});
            tasks.push(set(&step_name(agent, &format!("ctx_set_{i}")), merged));
        }
        previous = at(format!("{run_ref}.output.result"));
        if i + 1 == agents.len() {
            break;
        }
        let coerce = format!("{run_ref}_coerce");
        tasks.push(as_text(&coerce, previous));
        previous = at(format!("{coerce}.output.result"));
        let Some(config) = &sub.gate else { continue };

        let name = step_name(agent, &format!("gate_{i}"));
        tasks.push(gate(config, &name, &previous)?);
        let mut rest = Vec::new();
        stages(agent, i + 1, previous.clone(), &mut rest)?;
        tasks.push(switch(
            &step_name(agent, &format!("gate_switch_{i}")),
            at(format!("{name}.output.result.decision")),
            cases([("continue", rest)]),
            Vec::new(),
        ));
        if first > 0 {
            return Ok(previous);
        }
        // Only the stages up to a closed gate ran: take the last answer there is.
        let select = step_name(agent, "output_selector");
        let last_first = (0..agents.len()).rev();
        let expression =
            last_first.map(|i| format!("if ($.s{i} != null && $.s{i} !== '') return $.s{i}; "));
        let expression = format!(
            "(function() {{{}return '';}})()",
            expression.collect::<String>()
        );
        let answers = (0..agents.len()).map(|i| {
            (
                format!("s{i}"),
                json!(at(format!("{}.output.result", run(i)))),
            )
        });
        tasks.push(script(
            &select,
            expression,
            Value::Object(answers.collect()),
        ));
        return Ok(at(format!("{select}.output.result")));
    }
    Ok(previous)
}

fn parallel(agent: &AgentConfig) -> Built<Value> {
    let mut definition = definition(agent, "Parallel agents: ");
    let step = |step: &str| step_name(agent, step);
    let resolve = step("ctx_resolve");
    let (aggregate, merge) = (step("aggregate"), step("ctx_merge"));
    let mut branches = Vec::new();
    let mut runs = Vec::new();
    let mut answers = Object::new();
    let mut contexts = object(json!({"parentCtx": CONTEXT}));
    let mut each = String::new();
    for (i, sub) in agent.agents().iter().enumerate() {
        let name = sub.name();
        let run = step(&format!("parallel_{i}_{name}"));
        branches.push(vec![sub_agent(sub, &run, PROMPT, CONTEXT)?]);
        answers.insert(name.into(), json!(at(format!("{run}.output.result"))));
        contexts.insert(
            format!("child_{i}"),
            json!(at(format!("{run}.output.context"))),
        );
        runs.push(run);
        // Names may hold characters that a variable must not.
        let (variable, quoted) = (reference(name), scripts::escaped(name));
        each.push_str(&format!("  var v_{variable} = results['{quoted}'];\n  subResults['{quoted}'] = (v_{variable} != null) ? String(v_{variable}) : '';\n  if (v_{variable} != null && String(v_{variable}) !== '') {{\n  parts.push('[{quoted}]: ' + String(v_{variable}));\n  }}\n"));
    }
    let names = agent
        .agents()
        .iter()
        .map(AgentConfig::name)
        .collect::<Vec<_>>();
    contexts.insert("agentNames".into(), json!(names));
    let expression = format!(
        "(function() {{\n  var results = $.agentResults;\n  var subResults = {{}};\n  var parts = [];\n{each}  return {{ result: parts.join('\\n\\n'), subResults: subResults }};\n}})();"
    );
    let mut start = fork(&step("fork"), branches);
    start["joinOn"] = json!(runs);
    let tasks = vec![
        resolve_context(&resolve),
        set(
            &step("ctx_init"),
            json!({"context": at(format!("{resolve}.output.result"))}),
        ),
        start,
        join(&step("fork_join"), &runs),
        script(&aggregate, expression, json!({"agentResults": answers})),
        script(
            &merge,
            scripts::NAMESPACED_MERGE_CONTEXT,
            Value::Object(contexts),
        ),
        set(
            &step("ctx_set"),
            json!({"context": at(format!("{merge}.output.result"))}),
        ),
    ];
    let output = json!({
        "result": at(format!("{aggregate}.output.result.result")),
        "subResults": at(format!("{aggregate}.output.result.subResults")),
        "context": CONTEXT,
    });
    finish(&mut definition, agent, tasks, output);
    Ok(definition)
}

/// A loop over `over` that ends after the last turn or when a worker says so.
fn conversation_loop(agent: &AgentConfig, mut over: Tasks, also: &str, mut read: Object) -> Value {
    let turn = step_name(agent, "loop");
    let mut condition = format!("if ( $.{turn}['iteration'] < {}{also}", agent.turns());
    for (task, reference) in stop_checks(agent, "workflow.variables.conversation", &turn, None) {
        over.push(task);
        condition.push_str(&format!(" && $.{reference}.should_continue == true"));
        read.insert(reference.clone(), json!(at(reference)));
    }
    condition.push_str(" ) { true; } else { false; }");
    repeat(&turn, condition, over, read)
}

/// Agents that speak in turns, in order or at random.
fn rotation(agent: &AgentConfig) -> Built<Value> {
    let random = agent.strategy == Some(Strategy::Random);
    let label = if random {
        "Random discussion: "
    } else {
        "Round-Robin discussion: "
    };
    let mut definition = definition(agent, label);
    let step = |step: &str| step_name(agent, step);
    let count = agent.agents().len();
    let resolve = step("ctx_resolve");
    let mut start = json!({
        "conversation": opening(agent),
        "_agent_state": at(format!("{resolve}.output.result")),
    });
    let mut inputs = json!({"iteration": at(format!("{}.output.iteration", step("loop")))});
    let expression = match &agent.allowed_transitions {
        Some(allowed) => {
            start["last_agent"] = json!("0");
            inputs["last_agent"] = json!("${workflow.variables.last_agent}");
            let template = if random {
                scripts::CONSTRAINED_RANDOM
            } else {
                scripts::CONSTRAINED_ROUND_ROBIN
            };
            fill(
                template,
                &[("allowed", &by_position(agent, allowed)), ("count", &count)],
            )
        }
        None => {
            let template = if random {
                scripts::RANDOM_SELECT
            } else {
                scripts::ROUND_ROBIN_SELECT
            };
            fill(template, &[("count", &count)])
        }
    };
    let select = step("select");
    let over = vec![
        script(&select, expression, inputs),
        switch_only(
            &step("switch"),
            at(format!("{select}.output.result")),
            rotation_turns(agent)?,
        ),
    ];
    let tasks = vec![
        resolve_context(&resolve),
        set(&step("init"), start),
        conversation_loop(agent, over, "", Object::new()),
    ];
    finish(
        &mut definition,
        agent,
        tasks,
        json!({"result": CONVERSATION, "context": STATE}),
    );
    Ok(definition)
}

fn switch_only(name: &str, value: String, decision: Value) -> Value {
    switch(name, value, decision, Vec::new())
}

/// Allowed transitions with positions in place of names.
fn by_position(agent: &AgentConfig, allowed: &Object) -> Value {
    let position = |name: &str| agent.agents().iter().position(|a| a.name() == name);
    let entries = allowed.iter().filter_map(|(from, to)| {
        let to = to.as_array()?.iter().filter_map(|t| position(t.as_str()?));
        let to = to.collect::<Vec<_>>();
        (!to.is_empty()).then_some((position(from)?.to_string(), json!(to)))
    });
    Value::Object(entries.collect())
}

/// A person picks the agent of each turn.
fn manual(agent: &AgentConfig) -> Built<Value> {
    let mut definition = definition(agent, "Manual selection: ");
    let step = |step: &str| step_name(agent, step);
    let resolve = step("ctx_resolve");
    let names = agent
        .agents()
        .iter()
        .map(AgentConfig::name)
        .collect::<Vec<_>>();
    let options = names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.to_string(), json!(i.to_string())));
    let selected = json!({
        "type": "string",
        "title": "Select Agent",
        "description": format!("Choose which agent should respond next: {}", names.join(", ")),
        "enum": names,
    });
    let ask = step("pick_agent");
    let context =
        json!({"agent_options": options.collect::<Object>(), "conversation": CONVERSATION});
    let question = Question::new(
        &ask,
        format!("{}: Select next agent", agent.name()),
        context,
    );
    let schemas = (
        json!({"type": "object", "required": ["selected"], "properties": {"selected": selected}}),
        json!({"ui:order": ["selected"], "selected": {"ui:widget": "select"}}),
    );
    let (mut over, answer) = question.schemas(schemas).build()?;
    let process = step("process_selection");
    over.push(worker(
        &process,
        &process,
        json!({"human_output": at(answer)}),
    ));
    over.push(switch_only(
        &step("switch"),
        at(format!("{process}.output.selected")),
        rotation_turns(agent)?,
    ));
    let start = json!({
        "conversation": opening(agent),
        "_agent_state": at(format!("{resolve}.output.result")),
    });
    let tasks = vec![
        resolve_context(&resolve),
        set(&step("init"), start),
        conversation_loop(agent, over, "", Object::new()),
    ];
    finish(
        &mut definition,
        agent,
        tasks,
        json!({"result": CONVERSATION, "context": STATE}),
    );
    Ok(definition)
}

/// Agents that hand the conversation to each other with transfer tools.
fn swarm(agent: &AgentConfig) -> Built<Value> {
    validate_handoffs(agent)?;
    let mut definition = definition(agent, "Swarm orchestration: ");
    let step = |step: &str| step_name(agent, step);
    let (mut tasks, own) = instructions(agent, &step("instructions"));
    let leader = AgentConfig {
        name: agent.name.clone(),
        model: agent.model.clone(),
        instructions: agent.instructions.clone(),
        tools: agent.tools.clone(),
        guardrails: agent.guardrails.clone(),
        memory: agent.memory.clone(),
        temperature: agent.temperature,
        max_tokens: agent.max_tokens,
        thinking_config: agent.thinking_config.clone(),
        allowed_transitions: agent.allowed_transitions.clone(),
        ..Default::default()
    };
    let mut members = vec![leader];
    members.extend(agent.agents().iter().cloned());

    let mut turns = Vec::new();
    for (i, member) in members.iter().enumerate() {
        let transfers = transfer_tools(member, &members, agent.allowed_transitions.as_ref())?;
        turns.push((i.to_string(), swarm_turn(agent, member, i, &transfers)?));
    }
    let active = "${workflow.variables.active_agent}";
    let results = "${workflow.variables._last_tool_results}";
    let response = "${workflow.variables.last_response}";
    let mut over = vec![switch_only(&step("switch"), active.into(), cases(turns))];

    let mut inputs = object(json!({
        "result": response,
        "active_agent": active,
        "conversation": CONVERSATION,
        "is_transfer": "${workflow.variables.is_transfer}",
        "transfer_to": "${workflow.variables.transfer_to}",
        "tool_results": results,
    }));
    let handoffs = agent.handoffs.as_deref().unwrap_or_default();
    for (i, handoff) in handoffs.iter().enumerate() {
        if handoff.kind.as_deref() == Some("on_condition") {
            let condition = step(&format!("handoff_condition_{i}"));
            let about = json!({
                "result": response, "conversation": CONVERSATION, "context": STATE,
                "active_agent": active, "tool_results": results,
            });
            over.push(worker(text(&handoff.task_name), &condition, about));
            inputs.insert(
                format!("condition_{i}"),
                json!(at(format!("{condition}.output"))),
            );
        }
    }
    let check = step("handoff_check");
    let mut resolve_handoff = script(
        &check,
        handoff_script(handoffs, &members),
        Value::Object(inputs),
    );
    resolve_handoff["name"] = json!("INLINE");
    over.push(resolve_handoff);
    let next = json!({"active_agent": at(format!("{check}.output.result.active_agent"))});
    over.push(set(&step("update_active"), next));

    let resolve = step("ctx_resolve");
    tasks.push(resolve_context(&resolve));
    let start = json!({
        "conversation": opening(agent),
        "active_agent": "0",
        "last_response": "",
        "is_transfer": false,
        "transfer_to": "",
        "_last_tool_results": [],
        "_agent_state": at(format!("{resolve}.output.result")),
    });
    tasks.push(set(&step("init"), start));
    let also = format!(" && $.{check}['result'].handoff == true");
    let read = object(json!({&*check: at(format!("{check}.output"))}));
    tasks.push(conversation_loop(agent, over, &also, read));
    let last = synthesis(agent, &own)?;
    let result = if agent.synthesizes() {
        tasks.push(last);
        at(format!("{}.output.result", step("final")))
    } else {
        CONVERSATION.into()
    };
    finish(
        &mut definition,
        agent,
        tasks,
        json!({"result": result, "context": STATE}),
    );
    Ok(definition)
}

fn validate_handoffs(agent: &AgentConfig) -> Built<()> {
    let blank = |value: &Option<String>| text(value).trim().is_empty();
    for handoff in agent.handoffs.iter().flatten() {
        let kind = text(&handoff.kind);
        if !matches!(kind, "on_tool_result" | "on_text_mention" | "on_condition") {
            return invalid(
                "SWARM handoff type must be on_tool_result, on_text_mention, or on_condition",
            );
        }
        let target = handoff.target.as_deref();
        if target.is_none_or(|t| t != agent.name() && !agent.agents().iter().any(|a| a.name() == t))
        {
            let target = target.unwrap_or("null");
            return invalid(format!(
                "SWARM handoff target must name a swarm agent: {target}"
            ));
        }
        match kind {
            "on_tool_result" if blank(&handoff.tool_name) || blank(&handoff.result_contains) => {
                return invalid("on_tool_result requires toolName and resultContains");
            }
            "on_text_mention" if blank(&handoff.text) => {
                return invalid("on_text_mention requires text");
            }
            "on_condition" if blank(&handoff.task_name) => {
                return invalid("on_condition requires a nonblank taskName");
            }
            _ => {}
        }
    }
    Ok(())
}

fn handoff_script(handoffs: &[Handoff], members: &[AgentConfig]) -> String {
    let indexes = members
        .iter()
        .enumerate()
        .map(|(i, m)| (m.name().to_string(), json!(i)));
    let indexes = Value::Object(indexes.collect());
    let rules = handoffs.iter().enumerate().map(|(i, h)| {
        json!({
            "type": h.kind, "target": h.target, "toolName": h.tool_name,
            "resultContains": h.result_contains, "text": h.text, "index": i,
        })
    });
    let rules = json!(rules.collect::<Vec<_>>());
    fill(
        scripts::SWARM_HANDOFF,
        &[("indexes", &indexes), ("rules", &rules)],
    )
}

/// The tools with which `member` can hand over to each agent it may reach.
fn transfer_tools(
    member: &AgentConfig,
    members: &[AgentConfig],
    of_swarm: Option<&Object>,
) -> Built<Vec<ToolConfig>> {
    let own = member
        .allowed_transitions
        .as_ref()
        .filter(|t| !t.is_empty());
    let allowed = own.or(of_swarm).filter(|t| !t.is_empty());
    let mut tools = Vec::new();
    for peer in members.iter().filter(|p| p.name() != member.name()) {
        let targets = allowed.map(|a| a.get(member.name()).and_then(Value::as_array));
        if targets.is_some_and(|t| !t.is_some_and(|t| t.iter().any(|t| t == peer.name()))) {
            continue;
        }
        let name = format!("{}{TRANSFER}{}", member.name(), peer.name());
        if member.tools().iter().any(|t| t.name() == name) {
            return invalid(format!(
                "SWARM tool name collides with compiler-owned transfer control: {name}"
            ));
        }
        let summary = peer.summary(|| format!("Agent: {}", peer.name()));
        let about = format!(
            "Transfer the conversation to {}. {summary} Call at most ONE transfer tool per turn.",
            peer.name()
        );
        let mut tool = ToolConfig::new("handoff", name, about);
        let note = format!(
            "Hand-off note for {}: what they should do next and any context they need.",
            peer.name()
        );
        tool.input_schema = Some(json!({
            "type": "object",
            "properties": {"message": {"type": "string", "description": note}},
            "required": ["message"],
        }));
        tools.push(tool);
    }
    Ok(tools)
}

fn swarm_turn(
    agent: &AgentConfig,
    member: &AgentConfig,
    i: usize,
    transfers: &[ToolConfig],
) -> Built<Tasks> {
    let parent = agent.name();
    let run = format!("{parent}_agent_{i}_{}", member.name());
    let (concat, merge) = (
        format!("{parent}_concat_{i}"),
        format!("{parent}_sctx_merge_{i}"),
    );
    let output = |field: &str| at(format!("{run}.output.{field}"));
    // The swarm wants to see the result of this agent's tool before its next turn.
    let watched = agent.handoffs.iter().flatten().any(|h| {
        h.kind.as_deref() == Some("on_tool_result")
            && member
                .tools()
                .iter()
                .any(|t| t.name.is_some() && t.name == h.tool_name)
    });
    let inputs =
        json!({"prompt": CONVERSATION, "media": MEDIA, "session_id": SESSION, "context": STATE});
    let workflow = swarm_member(member, transfers, watched)?;
    Ok(vec![
        sub_workflow(member.name(), &run, workflow, inputs),
        script(
            &concat,
            fill(
                scripts::SWARM_CONCAT,
                &[("agent", &scripts::escaped(member.name()))],
            ),
            json!({
                "prev": CONVERSATION,
                "response": output("result"),
                "is_transfer": output("is_transfer"),
                "transfer_to": output("transfer_to"),
                "transfer_message": output("transfer_message"),
            }),
        ),
        merge_context(&merge, STATE, output("context")),
        set(
            &format!("{parent}_set_{i}"),
            json!({
                "conversation": at(format!("{concat}.output.result")),
                "last_response": output("result"),
                "is_transfer": output("is_transfer"),
                "transfer_to": output("transfer_to"),
                "_last_tool_results": output("tool_results"),
                "_agent_state": at(format!("{merge}.output.result")),
            }),
        ),
    ])
}

/// The workflow of one agent of a swarm.
fn swarm_member(member: &AgentConfig, transfers: &[ToolConfig], one_round: bool) -> Built<Value> {
    if is_claude_code(member) {
        let mut member = member.clone();
        if member.tools().is_empty() {
            let about = "Claude Agent SDK passthrough worker";
            member.tools = Some(vec![ToolConfig::new("worker", member.name(), about)]);
        }
        let metadata = member.metadata.get_or_insert_default();
        metadata.insert("_framework_passthrough".into(), json!(true));
        return passthrough(&member);
    }
    let name = member.name();
    let targets = transfer_targets(transfers);
    let transfer = format!("{name}_check_transfer");
    let note = format!("{name}_transfer_msg");
    let read_note = |llm: &str| {
        let expression = fill(scripts::EXTRACT_TRANSFER_MESSAGE, &[("allowed", &targets)]);
        script(
            &note,
            expression,
            json!({"tool_calls": at(format!("{llm}.output.toolCalls"))}),
        )
    };
    let mut output = json!({
        "is_transfer": at(format!("{transfer}.output.result.is_transfer")),
        "transfer_to": at(format!("{transfer}.output.result.transfer_to")),
        "transfer_message": at(format!("{note}.output.result")),
    });

    let mut workflow;
    if member.agents().is_empty() {
        let llm = format!("{name}_llm");
        let mut tools = member.tools().to_vec();
        tools.extend(transfers.iter().cloned());
        let mut ask = ask_model(member, &llm, Some(specs(&tools)), None)?;
        let inject = format!("{name}_ctx_inject");
        add_context_to_prompt(&mut ask, &inject);
        let calls = Calls {
            agent: reference(name),
            llm: &llm,
            tools: &tools,
            model: member.model.as_deref(),
            approval: tools.iter().any(|t| t.approval_required),
            discovered: None,
        };
        let (mut router, _) = calls.router()?;
        only_without_transfer(&mut router, &transfer);
        let turn = format!("{name}_loop");
        let turns = if member.max_turns > 0 {
            member.max_turns
        } else {
            100
        };
        let again = if one_round {
            "false".to_string()
        } else {
            format!(
                "(($.{llm}['toolCalls'] != null && $.{llm}['toolCalls'].length > 0) && ($.{transfer}.result.is_transfer != true))"
            )
        };
        let condition = format!(
            "if ( $.{turn}['iteration'] < {turns} && ($.{llm}['finishReason'] == 'LENGTH' || $.{llm}['finishReason'] == 'MAX_TOKENS' || {again}) ) {{ true; }} else {{ false; }}"
        );
        let over = vec![
            inject_context(&inject),
            ask,
            detect_transfer(&transfer, &llm, &targets),
            router,
        ];
        let read = object(json!({&*llm: at(&llm), &*transfer: at(&transfer)}));
        let resolve = format!("{name}_ctx_resolve");
        let start = json!({"_agent_state": at(format!("{resolve}.output.result")), "_last_tool_results": []});
        workflow = definition(member, "Swarm agent: ");
        workflow["tasks"] = json!([
            resolve_context(&resolve),
            set(&format!("{name}_init_state"), start),
            repeat(&turn, condition, over, read),
            read_note(&llm),
        ]);
        output["result"] = json!(at(format!("{llm}.output.result")));
        output["finishReason"] = json!(at(format!("{llm}.output.finishReason")));
        output["context"] = json!(STATE);
        output["tool_results"] = json!("${workflow.variables._last_tool_results}");
    } else {
        // An agent with its own team: let the team work, then ask whether to hand over.
        let (inner, ask) = (format!("{name}_inner"), format!("{name}_transfer_llm"));
        let inputs = json!({"prompt": PROMPT, "media": MEDIA, "session_id": SESSION, "context": "${workflow.input.context}"});
        let run = sub_workflow(
            &format!("{name}_strategy"),
            &inner,
            super::compile::compile(member)?,
            inputs,
        );
        let coerce = format!("{name}_coerce_result");
        let mut question = json!({
            "maxTokens": member.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            "messages": [
                message("system", "You have just completed your task. Your result is shown above.\n\nIf another agent should handle a different part of the request, call the appropriate transfer tool — at most ONE — and use its `message` argument to tell the receiving agent exactly what to do next. Otherwise, do NOT call any tool — just respond with a brief acknowledgment."),
                message("user", PROMPT),
                message("assistant", at(format!("{coerce}.output.result"))),
            ],
        });
        if !transfers.is_empty() {
            question["tools"] = json!(specs(transfers));
        }
        workflow = definition(member, "Swarm hierarchical agent: ");
        workflow["tasks"] = json!([
            run,
            as_text(&coerce, at(format!("{inner}.output.result"))),
            llm(&ask, member.model.as_deref(), question)?,
            detect_transfer(&transfer, &ask, &targets),
            read_note(&ask),
        ]);
        output["result"] = json!(at(format!("{inner}.output.result")));
        output["finishReason"] = json!("stop");
        output["context"] = json!(at(format!("{inner}.output.context")));
        output["tool_results"] = json!(at(format!("{inner}.output.tool_results")));
    }
    workflow["name"] = json!(format!("{name}_swarm_wf"));
    workflow["outputParameters"] = output;
    stamp(&mut workflow, member);
    Ok(workflow)
}
