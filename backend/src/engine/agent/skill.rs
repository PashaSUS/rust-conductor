//! Skills: a `SKILL.md` file with its scripts, further files and helper agents, turned
//! into an agent.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::build::{Built, invalid};
use super::config::*;
use super::normalize::agent_tool;
use super::yaml;

/// Longer instructions are cut into sections that the agent loads when it needs them.
const LONG: usize = 50_000;

static FRONTMATTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\A---\s*\n(.*?)\n---\s*\n(.*)\z").expect("valid pattern"));

pub(crate) fn normalize(raw: &Object) -> Built<AgentConfig> {
    inside(raw, &mut Vec::new())
}

fn inside(raw: &Object, open: &mut Vec<String>) -> Built<AgentConfig> {
    let map = |key: &str| {
        raw.get(key)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let source = raw
        .get("skillMd")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let model = raw.get("model").map(text).unwrap_or_default();
    let (settings, body) = match FRONTMATTER.captures(source) {
        Some(parts) => (frontmatter(&parts[1])?, parts[2].trim().to_string()),
        None => (Object::new(), source.to_string()),
    };
    let name = settings.get("name").map(text);
    let skill = name.clone().unwrap_or_else(|| "null".into());
    let about = settings.get("description").map(text).unwrap_or_default();
    let roots = workspace_roots(raw.get("workspace").unwrap_or(&Value::Null));

    let mut body = body;
    let mut parts = Vec::new();
    if body.chars().count() > LONG {
        parts = sections(&body);
        if !parts.is_empty() {
            body = short_instructions(&about, &body, &parts);
        }
    }
    if !roots.is_empty() {
        body = with_workspace(&body, &roots);
    }

    let models = raw.get("agentModels").unwrap_or(&Value::Null);
    let mut tools = Vec::new();
    for (agent, instructions) in map("agentFiles") {
        let mut helper = AgentConfig {
            name: Some(agent.clone()),
            instructions: Some(instructions.clone()),
            model: Some(
                models[agent]
                    .as_str()
                    .map_or_else(|| model.clone(), Into::into),
            ),
            ..Default::default()
        };
        if !roots.is_empty() {
            helper.instructions = Some(with_workspace(&text(instructions), &roots).into());
            helper.tools = Some(workspace_tools(&skill, &roots));
        }
        tools.push(agent_tool(
            &format!("{skill}__{agent}"),
            &format!("Invoke the {agent} agent"),
            &format!("The request or question to send to the {agent} agent"),
            &helper,
        ));
    }
    let worker = |name: &str, about: String, schema: Value| {
        let mut tool = ToolConfig::new("worker", format!("{skill}__{name}"), about);
        tool.input_schema = Some(schema);
        tool
    };
    for (script, _) in map("scripts") {
        let command = json!({"type": "string", "description": format!("Arguments to pass to the {script} script")});
        let schema =
            json!({"type": "object", "properties": {"command": command}, "required": ["command"]});
        tools.push(worker(
            script,
            format!("Run {script} script from {skill} skill"),
            schema,
        ));
    }
    let files = raw
        .get("resourceFiles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .cloned();
    let files = files.chain(
        parts
            .iter()
            .map(|(slug, _)| json!(format!("skill_section:{slug}"))),
    );
    let files = files.collect::<Vec<_>>();
    if !files.is_empty() {
        let about = if parts.is_empty() {
            format!("Read a reference or resource file from the {skill} skill directory")
        } else {
            format!(
                "Read a reference file or skill section from the {skill} skill. Use skill_section:* paths to load instruction sections on demand."
            )
        };
        let path = json!({
            "type": "string",
            "description": "Relative path within the skill directory, or skill_section:<name> for instruction sections",
            "enum": files,
        });
        let schema = json!({"type": "object", "properties": {"path": path}, "required": ["path"]});
        tools.push(worker("read_skill_file", about, schema));
    }
    if !roots.is_empty() {
        tools.extend(workspace_tools(&skill, &roots));
    }
    for (other, raw_other) in map("crossSkillRefs") {
        if open.contains(other) {
            return invalid(format!(
                "Circular skill reference detected: '{other}' is already being normalized. Stack: [{}]",
                open.join(", ")
            ));
        }
        let mut raw_other = raw_other.as_object().cloned().unwrap_or_default();
        if !roots.is_empty() && !raw_other.contains_key("workspace") {
            raw_other.insert("workspace".into(), raw["workspace"].clone());
        }
        open.push(other.clone());
        let agent = inside(&raw_other, open)?;
        open.pop();
        tools.push(agent_tool(
            agent.name(),
            super::config::text(&agent.description),
            &format!(
                "The request or question to send to the {} agent",
                agent.name()
            ),
            &agent,
        ));
    }
    Ok(AgentConfig {
        name,
        model: Some(model),
        instructions: Some(body.into()),
        description: Some(about),
        metadata: settings.get("metadata").and_then(Value::as_object).cloned(),
        tools: (!tools.is_empty()).then_some(tools),
        ..Default::default()
    })
}

fn frontmatter(source: &str) -> Built<Object> {
    match yaml::parse(source) {
        Ok(Value::Object(settings)) => Ok(settings),
        Ok(Value::Null) => Ok(Object::new()),
        Ok(_) => invalid("SKILL.md frontmatter must be a mapping"),
        Err(e) => invalid(format!("Invalid SKILL.md frontmatter: {e}")),
    }
}

/// The parts of the instructions under each `## ` heading, by a short name.
fn sections(body: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut add = |part: &str| {
        let part = part.trim();
        let Some(heading) = part.lines().next().and_then(|l| l.strip_prefix("## ")) else {
            return;
        };
        let slug = slug(heading);
        if slug.is_empty() {
            return;
        }
        match found.iter_mut().find(|(s, _)| *s == slug) {
            Some(same) => same.1 = part.into(),
            None => found.push((slug, part.into())),
        }
    };
    let mut start = 0;
    for (i, _) in body.match_indices("\n## ") {
        add(&body[start..i + 1]);
        start = i + 1;
    }
    add(&body[start..]);
    found
}

fn slug(heading: &str) -> String {
    let kept = heading.to_lowercase();
    let kept = kept.chars().filter(|c| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || c.is_ascii_whitespace() || *c == '-'
    });
    let kept = kept.collect::<String>();
    let words = kept
        .split(|c: char| c == '-' || c.is_ascii_whitespace())
        .filter(|w| !w.is_empty());
    words.collect::<Vec<_>>().join("-")
}

fn short_instructions(about: &str, body: &str, sections: &[(String, String)]) -> String {
    let before = match body.find("\n## ") {
        Some(end) => body[..end].trim(),
        None if body.starts_with("## ") => "",
        None => body,
    };
    let mut text = String::new();
    for part in [about, before].into_iter().filter(|p| !p.is_empty()) {
        text.push_str(&format!("{part}\n\n"));
    }
    text.push_str("## Available sections (use read_skill_file to load):\n");
    for (slug, section) in sections {
        let heading = section
            .lines()
            .next()
            .unwrap_or_default()
            .trim_start_matches("## ")
            .trim();
        text.push_str(&format!("- skill_section:{slug} — {heading}\n"));
    }
    text.trim().into()
}

fn workspace_roots(workspace: &Value) -> Vec<String> {
    if workspace["enabled"] == json!(false) {
        return Vec::new();
    }
    let mut roots: Vec<String> = Vec::new();
    for root in workspace["roots"].as_array().into_iter().flatten() {
        let name = root["name"].as_str().filter(|n| !n.trim().is_empty());
        if let Some(name) = name.filter(|n| !roots.iter().any(|r| r == n)) {
            roots.push(name.into());
        }
    }
    if roots.is_empty() && workspace["enabled"] == json!(true) {
        roots.push("workspace".into());
    }
    roots
}

fn with_workspace(body: &str, roots: &[String]) -> String {
    let body = body.trim();
    let gap = if body.is_empty() { "" } else { "\n\n" };
    format!(
        "{body}{gap}## Workspace Context\nThis run exposes local files through workspace tools. Use list_workspace_files, read_workspace_file, search_workspace, git_status, and git_diff when task context requires repository or filesystem contents.\nAvailable root names: {}.",
        roots.join(", ")
    )
}

fn workspace_tools(skill: &str, roots: &[String]) -> Vec<ToolConfig> {
    let field = |kind: &str, about: &str| json!({"type": kind, "description": about});
    let directory = field("string", "Directory path relative to the selected root");
    let tool = |name: &str, about: &str, fields: Value, required: &[&str]| {
        let mut properties = json!({"root": {
            "type": "string",
            "description": "Filesystem root name. Defaults to the first configured root when omitted.",
            "enum": roots,
        }});
        if let (Some(all), Value::Object(fields)) = (properties.as_object_mut(), fields) {
            all.extend(fields);
        }
        let mut schema = json!({"type": "object", "properties": properties});
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        let mut tool = ToolConfig::new("worker", format!("{skill}__{name}"), about);
        tool.input_schema = Some(schema);
        tool
    };
    vec![
        tool(
            "list_workspace_files",
            "List files available in the local workspace or configured filesystem roots",
            json!({
                "path": directory,
                "glob": field("string", "Optional file glob such as src/**/*.py"),
                "limit": field("integer", "Maximum number of file paths to return"),
            }),
            &[],
        ),
        tool(
            "read_workspace_file",
            "Read a file from the local workspace or configured filesystem roots",
            json!({
                "path": field("string", "File path relative to the selected root"),
                "limit": field("integer", "Maximum bytes to return"),
            }),
            &["path"],
        ),
        tool(
            "search_workspace",
            "Search text in files from the local workspace or configured filesystem roots",
            json!({
                "query": field("string", "Text to search for"),
                "path": directory,
                "glob": field("string", "Optional file glob such as **/*.java"),
                "ignoreCase": field("boolean", "Whether to ignore case"),
                "limit": field("integer", "Maximum number of matches to return"),
            }),
            &["query"],
        ),
        tool(
            "git_status",
            "Show git status for a local workspace root",
            json!({}),
            &[],
        ),
        tool(
            "git_diff",
            "Show git diff for a local workspace root",
            json!({
                "path": field("string", "Optional file path relative to the selected root"),
                "staged": field("boolean", "When true, show staged changes"),
                "base": field("string", "Optional base revision or range"),
            }),
            &[],
        ),
    ]
}
