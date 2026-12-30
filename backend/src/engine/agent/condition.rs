//! Conditions that a plan may contain. A model writes them and they become part of a
//! script, so everything that is not a plain comparison of fields is refused.

const MAX_LENGTH: usize = 1024;
/// Brackets and negations inside each other. Deeper conditions could exhaust the stack.
const MAX_DEPTH: usize = 100;

type Checked<T = ()> = Result<T, String>;

pub(crate) fn check(source: &str) -> Checked {
    if source.chars().count() > MAX_LENGTH {
        return Err(format!("condition exceeds {MAX_LENGTH} characters"));
    }
    let mut parser = Parser {
        source: source.chars().collect(),
        at: 0,
        depth: 0,
    };
    parser.either()?;
    parser.space();
    if parser.at < parser.source.len() {
        let rest = parser.source[parser.at..].iter().collect::<String>();
        return parser.fail(&format!("unexpected trailing input: '{rest}'"));
    }
    Ok(())
}

struct Parser {
    source: Vec<char>,
    at: usize,
    depth: usize,
}

impl Parser {
    fn fail<T>(&self, message: &str) -> Checked<T> {
        let short = if self.source.len() <= 80 {
            self.source.iter().collect::<String>()
        } else {
            self.source[..77].iter().collect::<String>() + "…"
        };
        Err(format!("{message} at position {} in: {short}", self.at))
    }

    fn space(&mut self) {
        while self.here().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    fn here(&self) -> Option<char> {
        self.source.get(self.at).copied()
    }

    fn sees(&mut self, token: &str) -> bool {
        self.space();
        token
            .chars()
            .enumerate()
            .all(|(i, c)| self.source.get(self.at + i) == Some(&c))
    }

    fn take(&mut self, token: &str) -> bool {
        let found = self.sees(token);
        if found {
            self.at += token.chars().count();
        }
        found
    }

    fn either(&mut self) -> Checked {
        self.both()?;
        while self.take("||") {
            self.both()?;
        }
        Ok(())
    }

    fn both(&mut self) -> Checked {
        self.not()?;
        while self.take("&&") {
            self.not()?;
        }
        Ok(())
    }

    fn not(&mut self) -> Checked {
        if self.sees("!") && !self.sees("!=") {
            self.take("!");
            return self.deeper(Self::not);
        }
        self.value()?;
        for operator in ["===", "!==", "==", "!=", "<=", ">=", "<", ">"] {
            if self.take(operator) {
                return self.value();
            }
        }
        Ok(())
    }

    fn deeper(&mut self, parse: fn(&mut Self) -> Checked) -> Checked {
        if self.depth == MAX_DEPTH {
            return self.fail("condition is nested too deeply");
        }
        self.depth += 1;
        parse(self)?;
        self.depth -= 1;
        Ok(())
    }

    fn value(&mut self) -> Checked {
        self.space();
        match self.here() {
            None => self.fail("unexpected end of expression"),
            Some('(') => {
                self.at += 1;
                self.deeper(Self::either)?;
                if self.take(")") { Ok(()) } else { self.fail("missing ')'") }
            }
            Some('$') => self.field(),
            Some('"' | '\'') => self.string(),
            Some(c) if c == '-' || c.is_ascii_digit() => self.number(),
            Some(c) if c == '_' || c.is_ascii_alphabetic() => match self.name().as_str() {
                "true" | "false" | "null" => Ok(()),
                name => self.fail(&format!("unknown identifier: '{name}' — only $.field paths and true/false/null literals are allowed")),
            },
            Some(c) => self.fail(&format!("unexpected character '{c}'")),
        }
    }

    fn field(&mut self) -> Checked {
        self.at += 1;
        loop {
            if self.take(".") {
                if self.name().is_empty() {
                    return self.fail("expected identifier after '.'");
                }
            } else if self.take("[") {
                self.space();
                match self.here() {
                    Some('"' | '\'') => self.string()?,
                    Some(c) if c.is_ascii_digit() => self.number()?,
                    _ => return self.fail("subscript must be a string or number literal"),
                }
                if !self.take("]") {
                    return self.fail("missing ']'");
                }
            } else {
                return Ok(());
            }
        }
    }

    fn string(&mut self) -> Checked {
        let quote = self.source[self.at];
        self.at += 1;
        while let Some(c) = self.here() {
            // A backslash always takes the next character along, as it does in the script.
            self.at += if c == '\\' { 2 } else { 1 };
            if c == quote {
                return Ok(());
            }
            if c == '\n' || c == '\r' {
                break;
            }
        }
        self.at = self.at.min(self.source.len());
        self.fail("unterminated string literal")
    }

    fn number(&mut self) -> Checked {
        if self.here() == Some('-') {
            self.at += 1;
        }
        let start = self.at;
        self.digits();
        if self.here() == Some('.') {
            self.at += 1;
            self.digits();
        }
        if self.at == start {
            self.fail("bad numeric literal")
        } else {
            Ok(())
        }
    }

    fn digits(&mut self) {
        while self.here().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
    }

    fn name(&mut self) -> String {
        let start = self.at;
        while self
            .here()
            .is_some_and(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            if self.at == start && self.here().is_some_and(|c| c.is_ascii_digit()) {
                break;
            }
            self.at += 1;
        }
        self.source[start..self.at].iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn accepts_comparisons_of_fields() {
        for good in [
            "$.passed === true",
            "!($.a.b >= -1.5) && ($['k'][0] != \"it's\" || $.x)",
            "$",
            "null == $.error",
        ] {
            assert_eq!(check(good), Ok(()), "{good}");
        }
    }

    #[test]
    fn refuses_everything_else() {
        for bad in [
            "",
            "$.a.b()",
            "process.exit()",
            "$.a ?? 1",
            "($.a).b",
            "$.a = 1",
            "$.a; while(true){}",
            "'open",
            "'a\\'",
            "$[x]",
            "(($.a)",
            &"(".repeat(1000),
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }
}
