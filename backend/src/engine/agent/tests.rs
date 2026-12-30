//! Compares compiled agents with what Conductor OSS answered for the same description.

use serde_json::Value;

/// Development aid: set `AGENT_CASES` (descriptions) and `AGENT_OUT` (file to write).
#[test]
#[ignore = "writes the compiled agents to a file for a comparison"]
fn write_compiled() {
    let read = |name| std::fs::read_to_string(std::env::var(name).unwrap()).unwrap();
    let cases: serde_json::Map<String, Value> = serde_json::from_str(&read("AGENT_CASES")).unwrap();
    let mut out = serde_json::Map::new();
    for (name, case) in cases {
        if case.get("plan").is_some() || name.starts_with("ip_") {
            let answer = super::describe::inspect_plan(&case);
            out.insert(
                name,
                answer.unwrap_or_else(|e| serde_json::json!({"error": e.to_string()})),
            );
            continue;
        }
        let request = serde_json::from_value::<super::describe::AgentRequest>(case).unwrap();
        let answer = match request.describe("agent_plan") {
            Ok(d) => serde_json::json!({"workflowDef": d.definition, "requiredWorkers": d.workers}),
            Err(e) => serde_json::json!({"error": e.to_string()}),
        };
        out.insert(name, answer);
    }
    std::fs::write(
        std::env::var("AGENT_OUT").unwrap(),
        serde_json::to_string(&out).unwrap(),
    )
    .unwrap();
}
