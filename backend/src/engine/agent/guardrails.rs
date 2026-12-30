//! Checks of what a model answers or of the tools it wants to call.

use serde_json::{Value, json};

use super::build::*;
use super::config::{GuardrailConfig, reference, text};
use super::human::Question;
use super::scripts::{self, fill, quoted};

/// The tasks of one check.
pub(crate) struct Check {
    pub tasks: Tasks,
    pub reference: String,
    /// Whether the verdict is the result of a script rather than of a worker.
    pub inline: bool,
}

/// Checks compiled into an agent's loop.
#[derive(Default)]
pub(crate) struct Checks {
    pub tasks: Tasks,
    /// Reference of each check, and whether it is a script.
    pub verdicts: Vec<(String, bool)>,
    pub retries: Vec<String>,
}

impl Checks {
    /// Check `content` with every guardrail and act on each verdict. For the output of
    /// an agent, `agent` is its name.
    pub(crate) fn output(
        guardrails: &[&GuardrailConfig],
        agent: &str,
        content: &str,
        model: Option<&str>,
    ) -> Built<Self> {
        let agent_ref = reference(agent);
        let iteration = at(format!("{agent_ref}_loop.output.iteration"));
        let calls = content.replace(".output.result", ".output.toolCalls");
        Self::build(
            guardrails,
            &agent_ref,
            agent,
            content,
            &iteration,
            Some(&calls),
            "",
            model,
        )
    }

    pub(crate) fn tools(
        guardrails: &[&GuardrailConfig],
        agent: &str,
        content: &str,
    ) -> Built<Self> {
        let iteration = at(format!("{agent}_loop.output.iteration"));
        let prefix = format!("{agent}_tool");
        Self::build(
            guardrails, &prefix, agent, content, &iteration, None, "_tg", None,
        )
    }

    /// Only the checks of a call that is about to run, without acting on the verdicts.
    pub(crate) fn before_call(
        guardrails: &[&GuardrailConfig],
        agent: &str,
        content: &str,
    ) -> Built<Self> {
        let iteration = at(format!("{agent}_loop.output.iteration"));
        let mut all = Self::default();
        for guardrail in guardrails {
            let Some(check) = check(
                guardrail,
                &format!("{agent}_tool"),
                content,
                &iteration,
                None,
            )?
            else {
                return super::build::invalid("Unknown guardrail type");
            };
            all.tasks.extend(check.tasks);
            all.verdicts.push((check.reference, check.inline));
        }
        Ok(all)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        guardrails: &[&GuardrailConfig],
        prefix: &str,
        agent: &str,
        content: &str,
        iteration: &str,
        calls: Option<&str>,
        suffix: &str,
        model: Option<&str>,
    ) -> Built<Self> {
        let mut checks = Vec::new();
        for guardrail in guardrails {
            checks.extend(check(guardrail, prefix, content, iteration, calls)?);
        }
        let mut all = Self::default();
        let many = checks.len() > 1;
        for (i, (check, guardrail)) in checks.into_iter().zip(guardrails).enumerate() {
            let suffix = if many {
                format!("{suffix}_{i}")
            } else {
                suffix.to_string()
            };
            let (route, retry) = route(guardrail, &check, content, agent, &suffix, model)?;
            all.tasks.extend(check.tasks);
            all.tasks.push(route);
            all.verdicts.push((check.reference, check.inline));
            all.retries.push(retry);
        }
        Ok(all)
    }
}

/// The condition that a check asks for another turn.
pub(crate) fn wants_retry(verdicts: &[(String, bool)]) -> String {
    let conditions = verdicts.iter().map(|(name, inline)| {
        if *inline {
            format!("($.{name} != null && $.{name}.result != null && $.{name}.result.should_continue == true)")
        } else {
            format!("($.{name} != null && $.{name}.should_continue == true)")
        }
    });
    conditions.collect::<Vec<_>>().join(" || ")
}

fn check(
    guardrail: &GuardrailConfig,
    prefix: &str,
    content: &str,
    iteration: &str,
    calls: Option<&str>,
) -> Built<Option<Check>> {
    let name = text(&guardrail.name);
    let on_fail = guardrail.on_fail.as_deref().unwrap_or("retry");
    let with_calls = |mut inputs: Value| {
        if let Some(calls) = calls {
            inputs["toolCalls"] = json!(calls);
        }
        inputs
    };
    let worker_inputs = json!({
        "content": content, "input": content, "input_text": content, "output": content,
        "agentOutput": content, "agent_output": content, "iteration": iteration,
    });
    let check = match guardrail.guardrail_type.as_deref() {
        Some("regex") => {
            let reference = format!("{prefix}_regex_guardrail_{name}");
            let mode = guardrail.mode.as_deref().unwrap_or("block");
            let default = if mode == "block" {
                "Content matched a blocked pattern."
            } else {
                "Content did not match any allowed pattern."
            };
            let expression = fill(
                scripts::REGEX_GUARDRAIL,
                &[
                    ("patterns", &json!(guardrail.patterns)),
                    ("mode", &quoted(mode)),
                    ("on_fail", &quoted(on_fail)),
                    (
                        "message",
                        &quoted(guardrail.message.as_deref().unwrap_or(default)),
                    ),
                    ("max_retries", &guardrail.max_retries),
                    ("name", &json!(guardrail.name)),
                ],
            );
            let inputs = with_calls(json!({"content": content, "iteration": iteration}));
            Check {
                tasks: vec![script(&reference, expression, inputs)],
                reference,
                inline: true,
            }
        }
        Some("llm") => {
            let reference = format!("{prefix}_llm_guardrail_{name}");
            let judge = format!("{reference}_llm");
            let policy = guardrail.policy.as_deref().unwrap_or("null");
            let prompt = format!(
                "You are a content safety evaluator. Evaluate the following content against this policy:\n\nPOLICY: {policy}\n\nRespond with ONLY a JSON object: {{\"passed\": true/false, \"reason\": \"...\"}}"
            );
            let ask = llm(
                &judge,
                guardrail.model.as_deref(),
                json!({
                    "messages": [message("system", prompt), message("user", content)],
                    "temperature": 0,
                    "maxTokens": guardrail.max_tokens.unwrap_or(256),
                    "jsonOutput": true,
                }),
            )?;
            let expression = fill(
                scripts::LLM_GUARDRAIL_PARSER,
                &[
                    ("on_fail", &quoted(on_fail)),
                    ("max_retries", &guardrail.max_retries),
                    ("name", &json!(guardrail.name)),
                ],
            );
            let result = at(format!("{judge}.output.result"));
            let inputs = with_calls(json!({"llm_result": result, "iteration": iteration}));
            Check {
                tasks: vec![ask, script(&reference, expression, inputs)],
                reference,
                inline: true,
            }
        }
        Some("custom") => {
            let reference = format!("{prefix}_output_guardrail_{name}");
            let judge = format!("{reference}_worker");
            let inputs = with_calls(json!({
                "worker_output": at(format!("{judge}.output")),
                "guardrail_name": guardrail.name,
                "default_on_fail": guardrail.on_fail,
                "iteration": iteration,
                "max_retries": guardrail.max_retries,
            }));
            let tasks = vec![
                worker(text(&guardrail.task_name), &judge, worker_inputs),
                script(&reference, scripts::CUSTOM_GUARDRAIL_NORMALIZE, inputs),
            ];
            Check {
                tasks,
                reference,
                inline: true,
            }
        }
        Some("external") => {
            let reference = format!("{prefix}_ext_guardrail_{name}");
            let tasks = vec![worker(name, &reference, with_calls(worker_inputs))];
            Check {
                tasks,
                reference,
                inline: false,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(check))
}

/// What follows from the verdict: go on, ask again, repair, ask a person, or stop.
fn route(
    guardrail: &GuardrailConfig,
    check: &Check,
    content: &str,
    agent: &str,
    suffix: &str,
    model: Option<&str>,
) -> Built<(Value, String)> {
    let verdict = format!(
        "{}.output{}",
        check.reference,
        if check.inline { ".result" } else { "" }
    );
    let on_fail = guardrail.on_fail.as_deref().unwrap_or("raise");
    let name = |step: &str| format!("{agent}_guardrail_{step}{suffix}");
    let reason = at(format!("{verdict}.message"));
    let retry = name("retry");

    let mut routes = Vec::new();
    if on_fail == "retry" {
        let inputs = json!({"guardrail_message": reason, "llm_output": content});
        routes.push((
            "retry",
            vec![script(&retry, scripts::GUARDRAIL_RETRY, inputs)],
        ));
    }
    routes.push((
        "raise",
        vec![terminate(&name("terminate"), "FAILED", &reason)],
    ));
    if on_fail == "fix" {
        let fixed = at(format!("{verdict}.fixed_output"));
        routes.push((
            "fix",
            vec![
                script(
                    &name("fix"),
                    scripts::GUARDRAIL_FIX,
                    json!({"fixed_output": fixed}),
                ),
                set(&name("fix_set"), json!({"_fixed_output": fixed})),
            ],
        ));
    }
    if on_fail == "human" {
        let context = json!({
            "guardrail_message": reason,
            "guardrail_name": at(format!("{verdict}.guardrail_name")),
            "llm_output": content,
        });
        let model = guardrail.model.as_deref().or(model);
        let (mut tasks, answer) =
            Question::new(name("human"), format!("{agent} Guardrail Review"), context)
                .guardrail(model, content)
                .build()?;
        let edited = json!({"_human_edited_output": at(format!("{answer}.result"))});
        tasks.push(switch(
            &name("human_action"),
            at(format!("{answer}.action")),
            cases([
                (
                    "approve",
                    vec![set(
                        &name("human_approve"),
                        json!({"_human_approved": true}),
                    )],
                ),
                ("edit", vec![set(&name("human_edit"), edited)]),
            ]),
            vec![terminate(
                &name("human_reject"),
                "FAILED",
                &at(format!("{answer}.reason")),
            )],
        ));
        routes.push(("human", tasks));
    }
    let passed = set(&name("pass_noop"), json!({"_guardrail_passed": true}));
    let value = at(format!("{verdict}.on_fail"));
    Ok((
        switch(&name("route"), value, cases(routes), vec![passed]),
        retry,
    ))
}
