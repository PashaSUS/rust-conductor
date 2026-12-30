//! Reads the settings at the top of a `SKILL.md` file. They are YAML; this knows the part
//! of it that such files use: nested mappings, lists, quoted text and text blocks.

use serde_json::Value;

use super::config::Object;

type Parsed<T> = Result<T, String>;

struct Line<'a> {
    indent: usize,
    text: &'a str,
}

struct Reader<'a> {
    lines: Vec<Line<'a>>,
    at: usize,
}

pub(crate) fn parse(source: &str) -> Parsed<Value> {
    let lines = source.lines().map(|line| {
        let text = line.trim_start_matches(' ');
        Line {
            indent: line.len() - text.len(),
            text: text.trim_end(),
        }
    });
    let mut reader = Reader {
        lines: lines.collect(),
        at: 0,
    };
    let value = reader.block(0)?;
    match reader.peek() {
        Some(line) => Err(format!("unexpected line '{}'", line.text)),
        None => Ok(value),
    }
}

/// Where a comment starts, outside quotes.
fn without_comment(text: &str) -> &str {
    let mut quote = None;
    let mut before = ' ';
    for (i, c) in text.char_indices() {
        match quote {
            Some(q) if c == q && before != '\\' => quote = None,
            Some(_) => {}
            None if c == '#' && before.is_whitespace() => return text[..i].trim_end(),
            None if matches!(c, '"' | '\'') && !before.is_alphanumeric() => quote = Some(c),
            None => {}
        }
        before = c;
    }
    text
}

/// Split `key: value`. The colon must be followed by a space or the end.
fn entry(text: &str) -> Option<(&str, &str)> {
    let from = match text.chars().next()? {
        quote @ ('"' | '\'') => text[1..].find(quote)? + 2,
        _ => 0,
    };
    let colon = text[from..].match_indices(':').map(|(i, _)| from + i);
    let colon = colon
        .into_iter()
        .find(|i| text[i + 1..].is_empty() || text[i + 1..].starts_with(' '))?;
    Some((text[..colon].trim(), text[colon + 1..].trim()))
}

impl<'a> Reader<'a> {
    /// The next line with content.
    fn peek(&mut self) -> Option<&Line<'a>> {
        while self
            .lines
            .get(self.at)
            .is_some_and(|l| l.text.is_empty() || l.text.starts_with('#'))
        {
            self.at += 1;
        }
        self.lines.get(self.at)
    }

    fn block(&mut self, least: usize) -> Parsed<Value> {
        let Some(line) = self.peek() else {
            return Ok(Value::Null);
        };
        let indent = line.indent;
        if indent < least {
            return Ok(Value::Null);
        }
        if line.text == "-" || line.text.starts_with("- ") {
            return self.list(indent);
        }
        if entry(line.text).is_none() {
            let text = line.text;
            self.at += 1;
            return self.scalar(text, indent);
        }
        self.mapping(indent)
    }

    fn mapping(&mut self, indent: usize) -> Parsed<Value> {
        let mut map = Object::new();
        while let Some(line) = self.peek() {
            let text = line.text;
            if line.indent < indent || text.starts_with("- ") {
                break;
            }
            let (true, Some((key, value))) = (line.indent == indent, entry(text)) else {
                return Err(format!("unexpected line '{text}'"));
            };
            self.at += 1;
            let key = match inline(key)? {
                Value::String(key) => key,
                other => other.to_string(),
            };
            let value = self.value(without_comment(value), indent)?;
            map.insert(key, value);
        }
        Ok(Value::Object(map))
    }

    fn list(&mut self, indent: usize) -> Parsed<Value> {
        let mut list = Vec::new();
        while let Some(line) = self.lines.get(self.at) {
            if line.text.is_empty() || line.text.starts_with('#') {
                self.at += 1;
                continue;
            }
            if line.indent != indent || !(line.text == "-" || line.text.starts_with("- ")) {
                break;
            }
            let item = line.text[1..].trim_start();
            if entry(item).is_some() && !item.starts_with(['{', '[']) {
                // A mapping that starts on the line of the dash.
                let inner = indent + line.text.len() - item.len();
                self.lines[self.at] = Line {
                    indent: inner,
                    text: item,
                };
                list.push(self.mapping(inner)?);
            } else {
                self.at += 1;
                list.push(self.value(without_comment(item), indent)?);
            }
        }
        Ok(Value::Array(list))
    }

    /// What follows a key or a dash.
    fn value(&mut self, text: &str, indent: usize) -> Parsed<Value> {
        if text.is_empty() {
            // A list may stand at the same depth as its key.
            let list = self
                .peek()
                .is_some_and(|l| l.indent == indent && l.text.starts_with("- "));
            return if list {
                self.list(indent)
            } else {
                self.block(indent + 1)
            };
        }
        if text.starts_with(['|', '>']) {
            return Ok(Value::String(self.text_block(text, indent)));
        }
        self.scalar(text, indent + 1)
    }

    /// A value that may go on in deeper lines.
    fn scalar(&mut self, text: &str, least: usize) -> Parsed<Value> {
        let mut text = text.to_string();
        while let Some(line) = self.lines.get(self.at) {
            if line.text.is_empty() || line.indent < least.max(1) {
                break;
            }
            let more = without_comment(line.text);
            if !text.starts_with(['"', '\'', '[', '{']) && entry(more).is_some() {
                return Err(format!("unexpected line '{more}'"));
            }
            text = format!("{text} {more}");
            self.at += 1;
        }
        inline(&text)
    }

    fn text_block(&mut self, style: &str, indent: usize) -> String {
        let mut lines: Vec<String> = Vec::new();
        let mut depth = None;
        while let Some(line) = self.lines.get(self.at) {
            if !line.text.is_empty() && line.indent <= indent {
                break;
            }
            let depth = *depth.get_or_insert(line.indent);
            let extra = if line.text.is_empty() {
                0
            } else {
                line.indent.saturating_sub(depth)
            };
            lines.push(format!("{}{}", " ".repeat(extra), line.text));
            self.at += 1;
        }
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        let mut text = String::new();
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                let fold = style.starts_with('>') && !line.is_empty() && !lines[i - 1].is_empty();
                text.push_str(if fold { " " } else { "\n" });
            }
            text.push_str(line);
        }
        if !style.contains('-') && !text.is_empty() {
            text.push('\n');
        }
        text
    }
}

fn inline(text: &str) -> Parsed<Value> {
    let mut rest = text.trim();
    let value = flow(&mut rest, false)?;
    if rest.trim().is_empty() {
        Ok(value)
    } else {
        Err(format!("unexpected text '{}'", rest.trim()))
    }
}

/// One value, taken off the front of `rest`. Inside brackets a comma ends it.
fn flow(rest: &mut &str, inside: bool) -> Parsed<Value> {
    *rest = rest.trim_start();
    match rest.chars().next() {
        Some('[') => {
            let mut list = Vec::new();
            *rest = rest[1..].trim_start();
            while !rest.starts_with(']') {
                list.push(flow(rest, true)?);
                next_item(rest, ']')?;
            }
            *rest = &rest[1..];
            Ok(Value::Array(list))
        }
        Some('{') => {
            let mut map = Object::new();
            *rest = rest[1..].trim_start();
            while !rest.starts_with('}') {
                let colon = rest.find(':').ok_or("missing ':' in a mapping")?;
                let Value::String(key) = inline(&rest[..colon])? else {
                    return Err("a key must be text".into());
                };
                *rest = &rest[colon + 1..];
                map.insert(key, flow(rest, true)?);
                next_item(rest, '}')?;
            }
            *rest = &rest[1..];
            Ok(Value::Object(map))
        }
        Some(quote @ ('"' | '\'')) => quoted(rest, quote),
        _ => {
            let end = if inside {
                rest.find([',', ']', '}']).unwrap_or(rest.len())
            } else {
                rest.len()
            };
            let text = rest[..end].trim();
            *rest = &rest[end..];
            Ok(plain(text))
        }
    }
}

fn next_item(rest: &mut &str, end: char) -> Parsed<()> {
    *rest = rest.trim_start();
    if let Some(after) = rest.strip_prefix(',') {
        *rest = after.trim_start();
        return Ok(());
    }
    if rest.starts_with(end) {
        Ok(())
    } else {
        Err(format!("missing '{end}'"))
    }
}

fn quoted(rest: &mut &str, quote: char) -> Parsed<Value> {
    let mut text = String::new();
    let mut chars = rest.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            if quote == '\'' && chars.next_if(|(_, c)| *c == quote).is_some() {
                text.push(quote);
                continue;
            }
            *rest = &rest[i + 1..];
            return Ok(Value::String(text));
        }
        if c == '\\' && quote == '"' {
            match chars.next().map(|(_, c)| c) {
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some('u') => {
                    let digits = chars.by_ref().take(4).map(|(_, c)| c).collect::<String>();
                    let code = u32::from_str_radix(&digits, 16)
                        .ok()
                        .and_then(char::from_u32);
                    text.push(code.ok_or("wrong character code")?);
                }
                Some(other) => text.push(other),
                None => break,
            }
        } else {
            text.push(c);
        }
    }
    Err("missing closing quote".into())
}

fn plain(text: &str) -> Value {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => Value::Null,
        "true" | "True" | "TRUE" | "yes" | "Yes" | "on" | "On" => Value::Bool(true),
        "false" | "False" | "FALSE" | "no" | "No" | "off" | "Off" => Value::Bool(false),
        _ => {
            if let Ok(number) = text.parse::<i64>() {
                return number.into();
            }
            let number = text.starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c));
            let number = text.parse::<f64>().ok().filter(|n| number && n.is_finite());
            number.map_or_else(|| text.into(), Value::from)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn reads_the_settings_of_a_skill() {
        let source = "name: review # the name\ndescription: >-\n  Reviews code.\n  Finds bugs.\nallowed-tools: [Read, \"Grep: all\"]\nmetadata:\n  version: 1.2\n  tags:\n  - a\n  - key: b\n    other: 'it''s'\n  notes: |\n    one\n      two\nempty:\nurl: http://x.y/z#top\nlong: some text\n  that goes on\n";
        let expected = json!({
            "name": "review", "description": "Reviews code. Finds bugs.",
            "allowed-tools": ["Read", "Grep: all"],
            "metadata": {"version": 1.2, "tags": ["a", {"key": "b", "other": "it's"}], "notes": "one\n  two\n"},
            "empty": null, "url": "http://x.y/z#top", "long": "some text that goes on",
        });
        assert_eq!(super::parse(source), Ok(expected));
        assert!(super::parse("name: \"open").is_err());
        assert!(super::parse("name: a\n   stray: b\n  worse: c").is_err());
    }
}
