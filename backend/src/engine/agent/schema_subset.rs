//! The part of JSON Schema that plans can check. Anything else must be refused, since
//! it would otherwise count as met without having been looked at.

use serde_json::Value;

use super::config::Object;

const SUPPORTED: [&str; 19] = [
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "minLength",
    "maxLength",
    "pattern",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "title",
    "description",
    "examples",
    "default",
    "$schema",
    "$id",
];
const UNSUPPORTED: [&str; 29] = [
    "$ref",
    "$defs",
    "definitions",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "format",
    "const",
    "multipleOf",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "propertyNames",
    "patternProperties",
    "contentEncoding",
    "contentMediaType",
    "contentSchema",
    "readOnly",
    "writeOnly",
];

/// What is wrong with `schema`, if anything. `location` says whose schema it is.
pub(crate) fn problem(schema: &Object, location: &str) -> Option<String> {
    at_path(schema, location, "")
}

fn at_path(schema: &Object, location: &str, path: &str) -> Option<String> {
    if let Some(key) = schema.keys().find(|k| !SUPPORTED.contains(&k.as_str())) {
        let at = if path.is_empty() { "<root>" } else { path };
        let supported = SUPPORTED.join(", ");
        return Some(if UNSUPPORTED.contains(&key.as_str()) {
            format!(
                "{location}: uses unsupported JSON Schema keyword '{key}' at {at}. The PAC runtime validator implements a Draft-07 subset; keywords like $ref/allOf/oneOf/format would silently pass at runtime, producing permissive validation. Restrict the schema to: {supported}."
            )
        } else {
            format!(
                "{location}: unknown JSON Schema keyword '{key}' at {at}. Allowed keywords: {supported}."
            )
        });
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let inside = properties.into_iter().flatten().find_map(|(name, sub)| {
        at_path(
            sub.as_object()?,
            location,
            &format!("{path}/properties/{name}"),
        )
    });
    inside.or_else(|| match schema.get("items")? {
        Value::Object(items) => at_path(items, location, &format!("{path}/items")),
        Value::Array(list) => list.iter().enumerate().find_map(|(i, sub)| {
            at_path(sub.as_object()?, location, &format!("{path}/items[{i}]"))
        }),
        _ => None,
    })
}
