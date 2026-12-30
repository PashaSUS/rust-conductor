//! Secrets and environment variables for workflows, read from the server's own
//! environment. Only variables with these prefixes are visible, without them.

use serde_json::Value;

use super::expression::substitute;

pub(crate) const SECRET_PREFIX: &str = "CONDUCTOR_SECRET_";
pub(crate) const ENV_PREFIX: &str = "CONDUCTOR_ENV_";

pub(crate) fn get(prefix: &str, name: &str) -> Option<String> {
    // The name comes from outside, and these would make `std::env::var` panic.
    if name.is_empty() || name.contains(['=', '\0']) {
        return None;
    }
    std::env::var(format!("{prefix}{name}")).ok()
}

/// Names and values, sorted by name.
pub(crate) fn list(prefix: &str) -> Vec<(String, String)> {
    let mut found: Vec<_> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.to_str()?.strip_prefix(prefix)?.to_string();
            (!name.is_empty()).then_some((name, value.into_string().ok()?))
        })
        .collect();
    found.sort();
    found
}

/// Fill in `${workflow.secrets.NAME}`. This happens only when a task is handed
/// out or run, so that secrets are never stored with it.
pub(crate) fn with_secrets(input: Value) -> Value {
    fill(input, |name| get(SECRET_PREFIX, name))
}

fn fill(input: Value, secret: impl Fn(&str) -> Option<String>) -> Value {
    if !has_reference(&input) {
        return input;
    }
    substitute(&input, &|expression| {
        let name = expression.strip_prefix("workflow.secrets.")?;
        secret(name).map(Value::String)
    })
}

fn has_reference(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("${workflow.secrets."),
        Value::Array(items) => items.iter().any(has_reference),
        Value::Object(fields) => fields.values().any(has_reference),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_known_secrets_are_filled_in() {
        let input = json!({ "h": ["Bearer ${workflow.secrets.token}"], "x": "${workflow.secrets.no}", "y": "${other}" });
        let filled = fill(input, |name| (name == "token").then(|| "abc".to_string()));
        assert_eq!(
            filled,
            json!({ "h": ["Bearer abc"], "x": "${workflow.secrets.no}", "y": "${other}" })
        );
    }

    #[test]
    fn odd_names_are_not_found() {
        for name in ["", "a=b", "a\0b", "surely_not_set"] {
            assert_eq!(get(SECRET_PREFIX, name), None);
        }
    }
}
