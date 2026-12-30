//! Agents that come as a graph of nodes, such as those written with LangGraph. Every node
//! is a worker of the client that receives the state and returns the new one.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::build::*;
use super::compile::{DEFAULT_MAX_TOKENS, allocate};
use super::config::{AgentConfig, Object};
use super::human::Question;
use super::scripts::single_quoted;

const END: &str = "__end__";
const PASS_ON: &str = "(function(){return{state:$.state,result:$.result};})()";
const TAKE_ONE: &str = "(function(){if($.skip===true||$.skip==='true'){return{state:$.pt_state,result:$.pt_result};}return{state:$.fin_state,result:$.fin_result};})()";

/// Where the state and the result are after a step.
#[derive(Clone)]
struct Last {
    task: String,
    state: String,
    result: String,
}

impl Last {
    fn of_worker(task: String) -> Self {
        Self {
            state: format!("{task}.output.state"),
            result: format!("{task}.output.result"),
            task,
        }
    }

    fn of_script(task: String) -> Self {
        Self {
            state: format!("{task}.output.result.state"),
            result: format!("{task}.output.result.result"),
            task,
        }
    }
}

struct Graph<'a> {
    agent: &'a AgentConfig,
    nodes: HashMap<&'a str, &'a Value>,
    next: HashMap<&'a str, Vec<&'a str>>,
    /// Fields of the state whose values are collected in a list.
    collected: Vec<&'a str>,
    used: HashSet<String>,
    visited: HashSet<&'a str>,
}

pub(crate) fn compile(agent: &AgentConfig) -> Built<Value> {
    let metadata = agent.metadata.clone().unwrap_or_default();
    let of_agent = |key: &str| {
        agent
            .metadata
            .as_ref()
            .and_then(|m| m.get(key))
            .unwrap_or(&Value::Null)
    };
    let graph = of_agent("_graph_structure");
    let list = |key: &str| graph[key].as_array().into_iter().flatten();

    let mut nodes = HashMap::new();
    for node in list("nodes") {
        if let (Some(name), Some(_)) = (node["name"].as_str(), node["_worker_ref"].as_str()) {
            nodes.insert(name, node);
        }
    }
    let mut next: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in list("edges") {
        if let (Some(from), Some(to)) = (edge["source"].as_str(), edge["target"].as_str()) {
            next.entry(from).or_default().push(to);
        }
    }
    let mut choices: HashMap<&str, Value> = HashMap::new();
    for choice in list("conditional_edges") {
        let Some(from) = choice["source"].as_str() else {
            continue;
        };
        let mut choice = choice.clone();
        if let Some(Value::Object(earlier)) = choices.get(from).map(|c| &c["targets"])
            && let Value::Object(targets) = &choice["targets"]
        {
            let mut all = earlier.clone();
            all.extend(targets.clone());
            choice["targets"] = Value::Object(all);
        }
        choices.insert(from, choice);
    }
    let reducers = of_agent("_reducers").as_object().into_iter().flatten();
    let collected = reducers
        .filter(|(_, how)| *how == "add")
        .map(|(field, _)| field.as_str());

    let messages = graph["_input_is_messages"] == json!(true);
    let key = graph["input_key"]
        .as_str()
        .unwrap_or(if messages { "messages" } else { "request" });
    let nested = graph["_is_subgraph"] == json!(true);
    let initial = if nested {
        json!("${workflow.input.state}")
    } else if messages {
        json!({key: [{"role": "user", "content": PROMPT}]})
    } else {
        json!({key: PROMPT})
    };
    let limit = of_agent("_recursion_limit").as_i64().unwrap_or(25);

    let mut graph = Graph {
        agent,
        nodes,
        next,
        collected: collected.collect(),
        used: HashSet::new(),
        visited: HashSet::new(),
    };
    let (tasks, last) = graph.walk(&choices, &initial, limit)?;

    let mut metadata = metadata;
    metadata.insert("_graph_workflow".into(), json!(true));
    if let Some(model) = &agent.model {
        metadata.insert("model".into(), json!(model));
    }
    let mut output = json!({"result": last.as_ref().map_or(String::new(), |l| at(&l.result))});
    if nested {
        output["state"] = json!(last.map_or(String::new(), |l| at(l.state)));
    }
    Ok(json!({
        "name": agent.name,
        "version": 1,
        "inputParameters": ["prompt", "session_id", "media", "cwd"],
        "tasks": tasks,
        "outputParameters": output,
        "metadata": metadata,
    }))
}

impl<'a> Graph<'a> {
    fn after(&self, node: &str) -> Vec<&'a str> {
        self.next.get(node).cloned().unwrap_or_default()
    }

    fn worker_of(&self, node: &str) -> Option<&'a str> {
        self.nodes.get(node)?["_worker_ref"].as_str()
    }

    fn walk(
        &mut self,
        choices: &HashMap<&'a str, Value>,
        initial: &Value,
        limit: i64,
    ) -> Built<(Tasks, Option<Last>)> {
        let mut tasks = Vec::new();
        let mut last: Option<Last> = None;
        // For each node the position of its first task and the state it started from.
        let mut started: HashMap<&str, (usize, Option<String>)> = HashMap::new();
        let mut queue = std::collections::VecDeque::new();

        let first = self.after("__start__");
        if first.len() > 1 {
            let (merged, meeting) = self.fork(&first, initial, "", &mut tasks)?;
            last = Some(merged);
            queue.extend(meeting);
        } else {
            queue.extend(first);
        }
        while let Some(name) = queue.pop_front() {
            if name == END || !self.visited.insert(name) {
                continue;
            }
            started.insert(name, (tasks.len(), last.as_ref().map(|l| l.state.clone())));
            if self.worker_of(name).is_none() {
                continue;
            }
            let state = last
                .as_ref()
                .map_or_else(|| initial.clone(), |l| json!(at(&l.state)));
            let (more, now) = self.node(name, state, true)?;
            tasks.extend(more);

            let Some(choice) = choices.get(name) else {
                let next = self.after(name);
                if next.len() > 1 {
                    let state = json!(at(&now.state));
                    let (merged, meeting) =
                        self.fork(&next, &state, &format!("_{name}"), &mut tasks)?;
                    last = Some(merged);
                    queue.extend(meeting);
                } else {
                    last = Some(now);
                    queue.extend(next);
                }
                continue;
            };
            let targets = choice["targets"].as_object().filter(|t| !t.is_empty());
            let (Some(router), Some(targets)) = (choice["_router_ref"].as_str(), targets) else {
                last = Some(now);
                continue;
            };
            let targets = targets
                .iter()
                .filter_map(|(k, v)| Some((k.as_str(), v.as_str()?)));
            let targets = targets.collect::<Vec<_>>();
            let route = allocate(&mut self.used, router);
            tasks.push(worker(router, &route, json!({"state": at(&now.state)})));

            // Borrow the names from the graph, which outlives the choices.
            let mut known = Vec::new();
            for (_, to) in &targets {
                known.extend(self.nodes.keys().find(|name| *name == to).copied());
            }
            if choice["_dynamic_fanout"] == json!(true) {
                last = Some(self.fan_out(name, &route, &targets, &mut tasks));
                self.visited.extend(&known);
                for target in known {
                    let next = self.after(target);
                    queue.extend(next.into_iter().filter(|n| !self.visited.contains(n)));
                }
                continue;
            }
            let back = targets.iter().filter(|(_, to)| {
                *to != END && self.visited.contains(to) && started.contains_key(to)
            });
            let back = back.copied().collect::<Vec<_>>();
            if let Some((_, to)) = back.first() {
                let (start, entry) = started[to].clone();
                let entry = entry.map_or_else(|| initial.clone(), |state| json!(at(state)));
                let decisions = back
                    .iter()
                    .map(|(decision, _)| *decision)
                    .collect::<Vec<_>>();
                let start = start.min(tasks.len());
                let over = tasks.split_off(start);
                tasks.push(self.turn_back(name, to, over, entry, &route, &decisions, limit));
                last = Some(Last::of_worker(route));
                queue.extend(known.into_iter().filter(|n| !self.visited.contains(n)));
            } else {
                last = Some(
                    self.choose(name, &route, &targets, &mut tasks)?
                        .unwrap_or(now),
                );
                self.visited.extend(known);
            }
        }
        Ok((tasks, last))
    }

    /// The tasks of one node.
    fn node(&mut self, name: &str, state: Value, retries: bool) -> Built<(Tasks, Last)> {
        let spec = self.nodes[name];
        let is = |kind: &str| spec[kind] == json!(true);
        let policy = self
            .agent
            .metadata
            .as_ref()
            .and_then(|m| m.get("_retry_policies")?.get(name));
        let policy = policy.filter(|_| retries).and_then(Value::as_object);
        if is("_human_node") {
            return self.ask_person(name, spec, state);
        }
        if is("_llm_node") {
            return self.ask_model(name, spec, state, policy);
        }
        if is("_subgraph_node") {
            return self.nested(name, spec, state);
        }
        let run = spec["_worker_ref"].as_str().unwrap_or_default();
        let reference = allocate(&mut self.used, run);
        let mut task = worker(run, &reference, json!({"state": state}));
        apply_retries(&mut task, policy);
        Ok((vec![task], Last::of_worker(reference)))
    }

    fn ask_person(&mut self, name: &str, spec: &Value, state: Value) -> Built<(Tasks, Last)> {
        let reference = allocate(&mut self.used, &format!("human_{name}"));
        let prompt = spec["_human_prompt"].as_str().unwrap_or_default();
        let mut context = json!({"state": state});
        if !prompt.is_empty() {
            context["_prompt"] = json!(prompt);
        }
        let title = format!("{} — {name}", self.agent.name());
        let (tasks, _) = Question::new(&reference, title, context)
            .graph_node(self.agent.model.as_deref(), prompt, &state)
            .build()?;
        self.used.extend(
            tasks
                .iter()
                .filter_map(|t| t["taskReferenceName"].as_str())
                .map(str::to_string),
        );
        let task = format!("{reference}_process");
        let last = Last {
            state: format!("{task}.output.result.state"),
            result: format!("{task}.output.result"),
            task,
        };
        Ok((tasks, last))
    }

    /// A node that is a call of a model: the worker prepares the messages and reads the
    /// answer. It can also decide that no call is needed.
    fn ask_model(
        &mut self,
        name: &str,
        spec: &Value,
        state: Value,
        policy: Option<&Object>,
    ) -> Built<(Tasks, Last)> {
        let workers = [&spec["_llm_prep_ref"], &spec["_llm_finish_ref"]]
            .map(|w| w.as_str().unwrap_or_default());
        let prepare = allocate(&mut self.used, workers[0]);
        let ask = allocate(
            &mut self.used,
            &format!("{}_llm", spec["_worker_ref"].as_str().unwrap_or_default()),
        );
        let finish = allocate(&mut self.used, workers[1]);
        let mut first = worker(workers[0], &prepare, json!({"state": state}));
        apply_retries(&mut first, policy);
        let inputs = json!({
            "maxTokens": self.agent.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            "messages": at(format!("{prepare}.output.messages")),
        });
        let live = vec![
            llm(&ask, self.agent.model.as_deref(), inputs)?,
            worker(
                workers[1],
                &finish,
                json!({
                    "state": at(format!("{prepare}.output.state")),
                    "llm_result": at(format!("{ask}.output.result")),
                }),
            ),
        ];
        Ok(self.skippable(name, "_llm", "_skip_llm", first, &prepare, &finish, live))
    }

    /// A node that is a graph of its own.
    fn nested(&mut self, name: &str, spec: &Value, state: Value) -> Built<(Tasks, Last)> {
        let workers = [&spec["_subgraph_prep_ref"], &spec["_subgraph_finish_ref"]]
            .map(|w| w.as_str().unwrap_or_default());
        let prepare = allocate(&mut self.used, workers[0]);
        let finish = allocate(&mut self.used, workers[1]);
        let first = worker(workers[0], &prepare, json!({"state": state}));
        let metadata = self.agent.metadata.as_ref();
        let inner = metadata.and_then(|m| m.get("_subgraph_configs")?.get(name));
        let mut live = Vec::new();
        if let Some(inner) = inner {
            let inner: AgentConfig = serde_json::from_value(inner.clone())
                .map_err(|e| crate::engine::EngineError::InvalidInput(e.to_string()))?;
            let definition = super::compile::compile(&inner)?;
            let run = allocate(&mut self.used, &format!("_sg_sub_{name}"));
            let input = json!({"state": at(format!("{prepare}.output.subgraph_input"))});
            live.push(sub_workflow(inner.name(), &run, definition, input));
            live.push(worker(
                workers[1],
                &finish,
                json!({
                    "state": at(format!("{prepare}.output.state")),
                    "subgraph_result": at(format!("{run}.output.state")),
                }),
            ));
        }
        Ok(self.skippable(
            name,
            "_sg",
            "_skip_subgraph",
            first,
            &prepare,
            &finish,
            live,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn skippable(
        &mut self,
        name: &str,
        prefix: &str,
        flag: &str,
        first: Value,
        prepare: &str,
        finish: &str,
        live: Tasks,
    ) -> (Tasks, Last) {
        let mut names = ["skip", "pt", "out"].map(|step| {
            let name = format!("{prefix}_{step}_{name}");
            (allocate(&mut self.used, &name), name)
        });
        let of = |task: &str, field: &str| at(format!("{task}.output.{field}"));
        let skip = of(prepare, flag);
        let pass = json!({"state": of(prepare, "state"), "result": of(prepare, "result")});
        let mut pass = script(&names[1].0, PASS_ON, pass);
        pass["name"] = json!(std::mem::take(&mut names[1].1));
        let mut choose = switch(
            &names[0].0,
            skip.clone(),
            cases([("true", vec![pass])]),
            live,
        );
        choose["name"] = json!(std::mem::take(&mut names[0].1));
        let mut take = script(
            &names[2].0,
            TAKE_ONE,
            json!({
                "skip": skip,
                "pt_state": of(prepare, "state"), "pt_result": of(prepare, "result"),
                "fin_state": of(finish, "state"), "fin_result": of(finish, "result"),
            }),
        );
        take["name"] = json!(std::mem::take(&mut names[2].1));
        let last = Last::of_script(std::mem::take(&mut names[2].0));
        (vec![first, choose, take], last)
    }

    /// Run the branches that start at `targets` next to each other, up to the node where
    /// they meet, and merge their states.
    fn fork(
        &mut self,
        targets: &[&'a str],
        state: &Value,
        suffix: &str,
        tasks: &mut Tasks,
    ) -> Built<(Last, Option<&'a str>)> {
        let meeting = self.meeting_point(targets);
        let stops = |node: &str| node == END || Some(node) == meeting;
        let mut branches = Vec::new();
        let mut ends = Vec::new();
        for target in targets {
            let mut branch = Vec::new();
            let mut end: Option<Last> = None;
            let mut node = Some(*target).filter(|n| !stops(n));
            while let Some(name) = node {
                if !self.visited.insert(name) || self.worker_of(name).is_none() {
                    break;
                }
                let state = end
                    .as_ref()
                    .map_or_else(|| state.clone(), |l| json!(at(&l.state)));
                let (more, last) = self.node(name, state, false)?;
                branch.extend(more);
                end = Some(last);
                node = match self.after(name)[..] {
                    [next] if !stops(next) => Some(next),
                    _ => None,
                };
            }
            if let Some(end) = end {
                branches.push(branch);
                ends.push(end);
            }
        }
        let [split, meet, merge] = ["_fork", "_join", "_fork_merge"]
            .map(|step| allocate(&mut self.used, &format!("{step}{suffix}")));
        let joined = ends.iter().map(|l| l.task.clone()).collect::<Vec<_>>();
        tasks.push(fork(&split, branches));
        tasks.push(join(&meet, &joined));

        let mut inputs = Object::new();
        let mut expression = String::from("function e(){var m={};");
        for (i, end) in ends.iter().enumerate() {
            inputs.insert(format!("b{i}"), json!(at(&end.state)));
            expression.push_str(&format!(
                "var b{i}=$.b{i};if(b{i}&&typeof b{i}==='object'){{for(var k in b{i}){{"
            ));
            expression.push_str(&self.merge_field(&format!("b{i}")));
            expression.push_str("}}");
        }
        expression.push_str("return{state:m};}e();");
        tasks.push(script(&merge, expression, Value::Object(inputs)));
        Ok((Last::of_script(merge), meeting))
    }

    /// Script that takes field `k` of `from` over into `m`.
    fn merge_field(&self, from: &str) -> String {
        if self.collected.is_empty() {
            return format!("m[k]={from}[k]");
        }
        let fields = self.collected.iter().map(|field| {
            let field = single_quoted(field);
            format!("if(k==={field}){{if(!m[k])m[k]=[];if(Array.isArray({from}[k]))m[k]=m[k].concat({from}[k]);else m[k]=m[k].concat([{from}[k]]);}}")
        });
        format!(
            "{}else{{m[k]={from}[k]}}",
            fields.collect::<Vec<_>>().join("else ")
        )
    }

    /// The first node that every branch reaches.
    fn meeting_point(&self, targets: &[&'a str]) -> Option<&'a str> {
        let reached = targets.iter().map(|target| {
            let mut order = Vec::new();
            let mut queue = std::collections::VecDeque::from([*target]);
            while let Some(node) = queue.pop_front() {
                if !order.contains(&node) {
                    order.push(node);
                    queue.extend(self.after(node));
                }
            }
            order
        });
        let reached = reached.collect::<Vec<_>>();
        let (first, others) = reached.split_first()?;
        let shared = |node: &&&str| {
            **node != END && !targets.contains(*node) && others.iter().all(|o| o.contains(*node))
        };
        first.iter().find(shared).copied()
    }

    /// The router names the nodes to run, any number of times each.
    fn fan_out(
        &mut self,
        name: &str,
        route: &str,
        targets: &[(&str, &str)],
        tasks: &mut Tasks,
    ) -> Last {
        let steps = ["_dyn_enrich", "_dyn_fork", "_dyn_join", "_dyn_merge"];
        let [enrich, split, meet, merge] =
            steps.map(|step| allocate(&mut self.used, &format!("{step}_{name}")));
        let workers = targets.iter().filter_map(|(_, node)| {
            Some(format!(
                "{}:{}",
                single_quoted(node),
                single_quoted(self.worker_of(node)?)
            ))
        });
        let workers = workers.collect::<Vec<_>>().join(",");
        let expression = format!(
            "(function(){{var dt=$.dynamic_tasks;var wm={{{workers}}};var tasks=[];for(var i=0;i<dt.length;i++){{var t=dt[i];var wref=wm[t.node]||t.node;tasks.push({{name:wref,taskReferenceName:wref+'__dyn_'+i,type:'SIMPLE',inputParameters:{{state:t.input}}}});}}return{{dynamicTasks:tasks,dynamicTasksInputs:{{}}}};}})()"
        );
        let mut prepare = script(
            &enrich,
            expression,
            json!({"dynamic_tasks": at(format!("{route}.output.dynamic_tasks"))}),
        );
        prepare["name"] = json!(format!("_dyn_enrich_{name}"));
        let of = |field: &str| at(format!("{enrich}.output.result.{field}"));
        let inputs = json!({"dynamicTasks": of("dynamicTasks"), "dynamicTasksInputs": of("dynamicTasksInputs")});
        let mut fork = named("FORK_JOIN_DYNAMIC", "FORK_JOIN_DYNAMIC", &split, inputs);
        fork["dynamicForkTasksParam"] = json!("dynamicTasks");
        fork["dynamicForkTasksInputParamName"] = json!("dynamicTasksInputs");
        let expression = format!(
            "(function(){{var jo=$.joinOutput;var ps=$.parentState||{{}};var m={{}};for(var k in ps)m[k]=ps[k];for(var ref in jo){{var b=(jo[ref]&&jo[ref].state)?jo[ref].state:null;if(!b||typeof b!=='object')continue;for(var k in b){{{}}}}}var r='';if(m.result)r=m.result;else if(m.final_report)r=m.final_report;else if(m.output)r=m.output;return{{state:m,result:r}};}})()",
            self.merge_field("b")
        );
        let inputs = json!({"joinOutput": at(format!("{meet}.output")), "parentState": at(format!("{route}.output.state"))});
        let mut combine = script(&merge, expression, inputs);
        combine["name"] = json!(format!("_dyn_merge_{name}"));
        tasks.extend([
            prepare,
            fork,
            named("JOIN", "JOIN", &meet, json!({})),
            combine,
        ]);
        Last::of_script(merge)
    }

    /// A choice that leads back to an earlier node: repeat everything since then.
    #[allow(clippy::too_many_arguments)]
    fn turn_back(
        &mut self,
        name: &str,
        target: &str,
        mut over: Tasks,
        entry: Value,
        route: &str,
        decisions: &[&str],
        limit: i64,
    ) -> Value {
        let bridge = allocate(&mut self.used, &format!("_loop_bridge_{target}"));
        let mut take = script(
            &bridge,
            "(function(){var rs=$.router_state;var ps=$.pre_loop_state;if(rs&&typeof rs==='object'&&Object.keys(rs).length>0)return{state:rs};return{state:ps};})()",
            json!({"router_state": at(format!("{route}.output.state")), "pre_loop_state": entry}),
        );
        take["name"] = json!("_loop_bridge");
        if let Some(Value::Object(inputs)) =
            over.first_mut().and_then(|t| t.get_mut("inputParameters"))
        {
            inputs.insert(
                "state".into(),
                json!(at(format!("{bridge}.output.result.state"))),
            );
        }
        over.insert(0, take);
        let turn = allocate(&mut self.used, &format!("_loop_{name}"));
        let again = decisions
            .iter()
            .map(|d| format!("$.{route}['decision'] == {}", single_quoted(d)));
        let condition = format!(
            "if ( $.{turn}['iteration'] < {limit} && ({}) ) {{ true; }} else {{ false; }}",
            again.collect::<Vec<_>>().join(" || ")
        );
        repeat(&turn, condition, over, Object::new())
    }

    /// The router picks one of several nodes.
    fn choose(
        &mut self,
        name: &str,
        route: &str,
        targets: &[(&str, &str)],
        tasks: &mut Tasks,
    ) -> Built<Option<Last>> {
        let switch_name = allocate(&mut self.used, &format!("_route_{name}"));
        let mut branches = Vec::new();
        let mut ends = Vec::new();
        for (decision, node) in targets {
            if self.worker_of(node).is_some() {
                let state = json!(at(format!("{route}.output.state")));
                let (branch, last) = self.node(node, state, false)?;
                branches.push((*decision, branch));
                ends.push((*decision, last));
            }
        }
        let decision = at(format!("{route}.output.decision"));
        let mut choice = switch(&switch_name, decision.clone(), cases(branches), Vec::new());
        choice["name"] = json!(format!("_route_{name}"));
        tasks.push(choice);
        if ends.len() < 2 {
            return Ok(ends.pop().map(|(_, last)| last));
        }
        let coalesce = allocate(&mut self.used, &format!("_coalesce_{name}"));
        let mut inputs = object(json!({"decision": decision}));
        let mut taken = String::new();
        let mut any = String::new();
        for (i, (decision, last)) in ends.iter().enumerate() {
            inputs.insert(format!("r{i}"), json!(at(&last.result)));
            inputs.insert(format!("s{i}"), json!(at(&last.state)));
            let or = if i == 0 { "" } else { "else " };
            taken.push_str(&format!(
                "{or}if(d==={}){{return{{result:$.r{i},state:$.s{i}}};}}",
                single_quoted(decision)
            ));
            any.push_str(&format!(
                "if($.s{i}!=null&&$.s{i}!==undefined){{r=$.r{i};s=$.s{i};}}"
            ));
        }
        let expression = format!(
            "(function(){{var d=$.decision;{taken}var r=null,s=null;{any}return{{result:r!==null?r:'',state:s!==null?s:{{}}}};}})()"
        );
        let mut merge = script(&coalesce, expression, Value::Object(inputs));
        merge["name"] = json!(format!("_coalesce_{name}"));
        tasks.push(merge);
        Ok(Some(Last::of_script(coalesce)))
    }
}

fn apply_retries(task: &mut Value, policy: Option<&Object>) {
    let Some(policy) = policy else { return };
    let number = |key: &str| policy.get(key).and_then(Value::as_f64);
    if let Some(attempts) = number("max_attempts") {
        task["retryCount"] = json!((attempts as i64 - 1).max(0));
    }
    let mut meta = Object::new();
    if let Some(interval) = number("initial_interval") {
        meta.insert(
            "retryDelaySeconds".into(),
            json!((interval.ceil() as i64).max(1)),
        );
    }
    if let Some(factor) = number("backoff_factor") {
        meta.insert("backoffScaleFactor".into(), json!(factor as i64));
    }
    if !meta.is_empty() {
        task["inputParameters"]["_retry_meta"] = Value::Object(meta);
    }
}
