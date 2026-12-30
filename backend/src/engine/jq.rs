//! jq programs for JSON_JQ_TRANSFORM tasks.

use std::time::Duration;

use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Compiler, Ctx, Vars, data, unwrap_valr};
use jaq_json::{Val, read};
use serde_json::Value;

const TIME_LIMIT: Duration = Duration::from_secs(5);
const MAX_RESULTS: usize = 10_000;

/// Every output of `program` for `input`.
pub(crate) async fn run(program: &str, input: &Value) -> Result<Vec<Value>, String> {
    let (program, input) = (program.to_string(), input.to_string());
    let work = tokio::task::spawn_blocking(move || evaluate(&program, &input));
    match tokio::time::timeout(TIME_LIMIT, work).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("The jq program crashed".into()),
        Err(_) => Err(format!(
            "The jq program ran longer than {} seconds",
            TIME_LIMIT.as_secs()
        )),
    }
}

fn evaluate(program: &str, input: &str) -> Result<Vec<Value>, String> {
    let defs = jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs());
    let funs = jaq_core::funs()
        .chain(jaq_std::funs())
        .chain(jaq_json::funs());
    let arena = Arena::default();
    let file = File {
        code: program,
        path: (),
    };
    let modules = Loader::new(defs)
        .load(&arena, file)
        .map_err(|_| format!("Cannot parse the jq program: {program}"))?;
    let filter = Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|_| format!("The jq program uses an unknown name: {program}"))?;
    let input = read::parse_single(input.as_bytes()).map_err(|e| e.to_string())?;
    let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([]));

    let mut results = Vec::new();
    for output in filter.id.run((ctx, input)).map(unwrap_valr) {
        if results.len() == MAX_RESULTS {
            return Err(format!(
                "The jq program has more than {MAX_RESULTS} results"
            ));
        }
        let output = output.map_err(|e| e.to_string())?;
        results.push(serde_json::from_str(&output.to_string()).map_err(|e| e.to_string())?);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn returns_every_output() {
        let input = json!({ "a": [{ "n": 1, "t": "x\"y" }, { "n": 2, "t": "z" }] });
        assert_eq!(run(".a | length", &input).await, Ok(vec![json!(2)]));
        assert_eq!(
            run(".a[] | select(.n > 0) | {t}", &input).await,
            Ok(vec![json!({ "t": "x\"y" }), json!({ "t": "z" })])
        );
        assert_eq!(run("empty", &input).await, Ok(vec![]));
    }

    #[tokio::test]
    async fn reports_bad_programs() {
        for program in [".a[", "nope(1)", ".a + 1"] {
            assert!(
                run(program, &json!({ "a": "x" })).await.is_err(),
                "{program}"
            );
        }
    }
}
