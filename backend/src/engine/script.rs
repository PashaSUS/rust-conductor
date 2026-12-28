//! JavaScript evaluation for INLINE, SWITCH and DO_WHILE.
//!
//! As in Conductor, a script reads its input as `$` and its result is the value
//! of its last statement. It has no access to files, the network or modules.

use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, CaughtError, Context, Runtime, context::EvalOptions};
use serde_json::Value;

/// Same limit as Conductor's default.
const MAX_EXECUTION: Duration = Duration::from_secs(4);
const MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 512 * 1024;

/// Evaluate `script` with `input` as `$`. `undefined` and functions become null.
pub(crate) async fn evaluate(script: &str, input: &Value) -> Result<Value, String> {
    let (script, input) = (script.to_string(), input.to_string());
    tokio::task::spawn_blocking(move || run(&script, &input, MAX_EXECUTION))
        .await
        .map_err(|e| format!("Script evaluation crashed: {e}"))?
}

/// Whether a loop condition's result means "continue", by Conductor's rules.
pub(crate) fn is_true(result: &Value) -> bool {
    match result {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n > 0.0),
        _ => false,
    }
}

fn run(script: &str, input: &str, limit: Duration) -> Result<Value, String> {
    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    runtime.set_memory_limit(MAX_MEMORY_BYTES);
    runtime.set_max_stack_size(MAX_STACK_BYTES);
    let deadline = Instant::now() + limit;
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let context = Context::full(&runtime).map_err(|e| e.to_string())?;

    let result = context.with(|ctx| {
        let evaluated = (|| {
            ctx.globals().set("$", ctx.json_parse(input)?)?;
            let mut options = EvalOptions::default();
            options.strict = false;
            let value: rquickjs::Value = ctx.eval_with_options(script, options)?;
            ctx.json_stringify(value)?
                .map(|s| s.to_string())
                .transpose()
        })();
        evaluated.catch(&ctx).map_err(|e| match &e {
            CaughtError::Exception(e) => format!(
                "{}: {}",
                e.get::<_, String>("name")
                    .unwrap_or_else(|_| "Error".into()),
                e.message().unwrap_or_default()
            ),
            other => other.to_string(),
        })
    });
    match result {
        Ok(json) => json.map_or(Ok(Value::Null), |json| {
            serde_json::from_str(&json).map_err(|e| e.to_string())
        }),
        Err(_) if Instant::now() >= deadline => Err(format!(
            "Script not evaluated within {} seconds, interrupted",
            limit.as_secs()
        )),
        Err(e) => Err(format!("Error evaluating the script: {}", e.trim())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(script: &str, input: Value) -> Result<Value, String> {
        run(script, &input.to_string(), MAX_EXECUTION)
    }

    #[test]
    fn the_result_is_the_value_of_the_last_statement() {
        let input = json!({ "a": 20, "loop": { "iteration": 2 }, "max": 3, "s": "x" });
        let ok =
            |script, want: Value| assert_eq!(eval(script, input.clone()), Ok(want), "{script}");
        ok("(function(){ return $.a * 2 + 2; })()", json!(42));
        ok(
            "if ($.loop['iteration'] < $.max) { true; } else { false; }",
            json!(true),
        );
        ok(
            "function e() { return {v: [$.s, 1.5]}; } e();",
            json!({ "v": ["x", 1.5] }),
        );
        ok("undeclared = 1; undeclared + 1", json!(2));
        ok("$.missing", Value::Null);
        ok("(() => 1)", Value::Null);
    }

    #[test]
    fn errors_are_reported() {
        assert!(
            eval("$.a.b.c", json!({}))
                .unwrap_err()
                .contains("undefined")
        );
        assert!(
            eval("throw new Error('boom')", json!({}))
                .unwrap_err()
                .contains("boom")
        );
        assert!(eval("if (", json!({})).unwrap_err().contains("SyntaxError"));
    }

    #[test]
    fn runaway_scripts_are_stopped() {
        let started = Instant::now();
        let err = run("while (true) {}", "{}", Duration::from_millis(200)).unwrap_err();
        assert!(err.contains("interrupted"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            eval(
                "let a = []; while (true) a.push('x'.repeat(1e6) + a.length)",
                json!({})
            )
            .is_err()
        );
        assert!(eval("(function f() { return f() + 1; })()", json!({})).is_err());
    }

    #[test]
    fn scripts_have_no_host_access() {
        for name in ["require", "process", "std", "os", "fetch"] {
            assert_eq!(
                eval(&format!("typeof {name}"), json!({})),
                Ok(json!("undefined"))
            );
        }
    }

    #[test]
    fn only_true_and_positive_numbers_continue_a_loop() {
        for (value, want) in [
            (json!(true), true),
            (json!(1), true),
            (json!(0), false),
            (json!(-1), false),
            (json!("true"), false),
            (Value::Null, false),
        ] {
            assert_eq!(is_true(&value), want, "{value}");
        }
    }
}
