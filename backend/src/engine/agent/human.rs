//! Asking a person: the HUMAN task and the steps that make sense of the answer.

use serde_json::{Value, json};

use super::build::*;
use super::config::Object;
use super::scripts;

const APPROVAL_PROMPT: &str = "Convert the human's response into a JSON object:\n{\"approved\": <boolean>, \"reason\": <string or null>}\n\nRules:\n- approved=true for: approve, yes, ok, LGTM, looks good, go ahead, etc.\n- approved=false for: reject, no, deny, not approved, etc.\n- If they give a reason, put it in reason.\n- If input is already valid JSON with these fields, return as-is.\nOutput ONLY the JSON object.";
const GUARDRAIL_PROMPT: &str = "Convert the human's response into a JSON object:\n{\"approved\": <boolean>, \"edited_output\": <string or null>, \"reason\": <string or null>}\n\nRules:\n- approved=true for: approve, yes, ok, LGTM, looks good, go ahead, etc.\n- approved=false for: reject, no, deny, not approved, etc.\n- If they provide corrected content, put it in edited_output.\n- If they give a reason for rejection, put it in reason.\n- If input is already valid JSON with these fields, return as-is.\nOutput ONLY the JSON object.";

/// How a free answer is turned into fields.
struct Reading {
    validate: &'static str,
    process: &'static str,
    prompt: String,
    /// What the last step reads besides the answer.
    extra: Object,
}

pub(crate) struct Question<'a> {
    reference: String,
    title: String,
    context: Object,
    schemas: Option<(Value, Value)>,
    model: Option<&'a str>,
    reading: Option<Reading>,
}

fn field(title: &str, about: &str, kind: &str) -> Value {
    json!({"type": kind, "title": title, "description": about})
}

pub(crate) fn approval_schemas() -> (Value, Value) {
    let fields = json!({
        "approved": field("Approved", "Approve or reject the tool execution", "boolean"),
        "reason": field("Reason", "Reason for rejection", "string"),
    });
    (
        json!({"type": "object", "required": ["approved"], "properties": fields}),
        json!({"ui:order": ["approved", "reason"], "approved": {"ui:widget": "radio"}, "reason": {"ui:widget": "textarea"}}),
    )
}

fn guardrail_schemas() -> (Value, Value) {
    let fields = json!({
        "approved": field("Approved", "Approve or reject the LLM output", "boolean"),
        "edited_output": field("Edited Output", "Provide corrected output if editing", "string"),
        "reason": field("Reason", "Reason for rejection", "string"),
    });
    (
        json!({"type": "object", "required": ["approved"], "properties": fields}),
        json!({"ui:order": ["approved", "edited_output", "reason"], "approved": {"ui:widget": "radio"}, "edited_output": {"ui:widget": "textarea"}, "reason": {"ui:widget": "textarea"}}),
    )
}

impl<'a> Question<'a> {
    pub(crate) fn new(
        reference: impl Into<String>,
        title: impl Into<String>,
        context: Value,
    ) -> Self {
        Self {
            reference: reference.into(),
            title: title.into(),
            context: object(context),
            schemas: None,
            model: None,
            reading: None,
        }
    }

    pub(crate) fn schemas(mut self, schemas: (Value, Value)) -> Self {
        self.schemas = Some(schemas);
        self
    }

    pub(crate) fn approval(mut self, model: Option<&'a str>) -> Self {
        self.model = model;
        self.reading = Some(Reading {
            validate: scripts::APPROVAL_VALIDATE,
            process: scripts::APPROVAL_CHECK,
            prompt: APPROVAL_PROMPT.into(),
            extra: Object::new(),
        });
        self
    }

    pub(crate) fn guardrail(mut self, model: Option<&'a str>, content: &str) -> Self {
        self.model = model;
        self.schemas = Some(guardrail_schemas());
        self.reading = Some(Reading {
            validate: scripts::HUMAN_VALIDATE,
            process: scripts::HUMAN_PROCESS,
            prompt: GUARDRAIL_PROMPT.into(),
            extra: object(json!({"llm_output": content})),
        });
        self
    }

    pub(crate) fn graph_node(
        mut self,
        model: Option<&'a str>,
        prompt: &str,
        state: &Value,
    ) -> Self {
        let asked = if prompt.is_empty() {
            String::new()
        } else {
            format!("Context — the human was asked: \"{prompt}\"\n\n")
        };
        self.model = model;
        self.schemas = Some((
            json!({"type": "object", "properties": {"response": field("Response", "Provide your response as JSON or plain text", "string")}}),
            json!({"ui:order": ["response"], "response": {"ui:widget": "textarea"}}),
        ));
        self.reading = Some(Reading {
            validate: scripts::GRAPH_NODE_VALIDATE,
            process: scripts::GRAPH_NODE_PROCESS,
            prompt: format!(
                "Convert the human's free-form response into a JSON object with the appropriate fields.\n\n{asked}Rules:\n- Extract all meaningful key-value pairs from the response.\n- Use snake_case field names that match the context.\n- Preserve the original values (strings, booleans, numbers) as-is.\n- If input is already valid JSON, return as-is.\nOutput ONLY the JSON object."
            ),
            extra: object(json!({"previousState": state})),
        });
        self
    }

    /// The tasks, and the path of the final answer.
    pub(crate) fn build(self) -> Built<(Tasks, String)> {
        let reference = self.reference;
        let mut inputs = object(json!({"__humanTaskDefinition": {
            "assignmentCompletionStrategy": "LEAVE_OPEN",
            "displayName": self.title,
            "userFormTemplate": {"version": 0},
        }}));
        if let Some((schema, ui)) = self.schemas {
            inputs.insert("response_schema".into(), schema);
            inputs.insert("response_ui_schema".into(), ui);
        }
        inputs.extend(self.context);
        let mut tasks = vec![named(
            "HUMAN",
            &reference,
            &reference,
            Value::Object(inputs),
        )];
        let Some(reading) = self.reading else {
            return Ok((tasks, format!("{reference}.output")));
        };

        let validate = format!("{reference}_validate");
        let normalizer = format!("{reference}_normalizer");
        let answer = json!({"human_output": at(format!("{reference}.output"))});
        tasks.push(script(&validate, reading.validate, answer));
        if self.model.is_some() {
            let messages = [
                message("system", reading.prompt),
                message("user", at(format!("{validate}.output.result.raw_text"))),
            ];
            let normalize = llm(
                &normalizer,
                self.model,
                json!({"messages": messages, "temperature": 0, "jsonOutput": true}),
            )?;
            let noop = format!("{reference}_normalize_noop");
            tasks.push(script_switch(
                &format!("{reference}_normalize_switch"),
                "$.needs_normalize == true ? 'needs_normalize' : 'skip'",
                json!({"needs_normalize": at(format!("{validate}.output.result.needs_normalize"))}),
                cases([("needs_normalize", vec![normalize])]),
                vec![set(&noop, json!({"_normalize_skipped": true}))],
            ));
        }
        let process = format!("{reference}_process");
        let mut inputs = object(json!({
            "validated": at(format!("{validate}.output.result")),
            "normalized": at(format!("{normalizer}.output.result")),
        }));
        inputs.extend(reading.extra);
        tasks.push(script(&process, reading.process, Value::Object(inputs)));
        Ok((tasks, format!("{process}.output.result")))
    }
}
