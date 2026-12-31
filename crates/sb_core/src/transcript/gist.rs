//! A tool call's input in a line, for a tool of no kind scrollback knows (PLAN §7.4).

use serde_json::Value;

/// The largest input looked into: one longer than this is no line's worth.
const INPUT_BYTES: usize = 64 * 1024;
/// The most characters taken of one string, and of all of them.
const STRING_CHARS: usize = 120;
const GIST_CHARS: usize = 240;

/**
 * What the input `input`, JSON, says in a line: the first line of each of its strings, in the
 * order written, with a `·` between; its first string at any depth when it has none of its
 * own. Numbers and flags are left out, which say nothing without their names. `None` when it
 * holds no text.
 */
pub fn gist(input: &str) -> Option<String> {
    let input: Value = (input.len() <= INPUT_BYTES)
        .then(|| serde_json::from_str(input).ok())
        .flatten()?;
    let own: Vec<String> = match &input {
        Value::Object(fields) => fields.values().filter_map(line).collect(),
        _ => Vec::new(),
    };
    let said = if own.is_empty() {
        first(&input)?
    } else {
        own.join(" · ")
    };
    Some(said.chars().take(GIST_CHARS).collect())
}

/// The first line of the string `value` that says something.
fn line(value: &Value) -> Option<String> {
    (value.as_str()?.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(STRING_CHARS).collect())
}

/// The first string in `value`, however deep: no deeper than JSON is parsed.
fn first(value: &Value) -> Option<String> {
    match value {
        Value::Array(items) => items.iter().find_map(first),
        Value::Object(fields) => fields.values().find_map(first),
        _ => line(value),
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn an_input_is_said_by_its_strings() {
        for (input, said) in [
            (
                r#"{"query":"select:Chart","max_results":5}"#,
                "select:Chart",
            ),
            (r#"{"id":"3","status":"done"}"#, "3 · done"),
            (r##"{"plan":"\n# The plan\n\nFirst, …"}"##, "# The plan"),
            (
                r#"{"questions":[{"question":"Which one?"}],"n":1}"#,
                "Which one?",
            ),
            (r#""a string""#, "a string"),
        ] {
            assert_eq!(gist(input).as_deref(), Some(said), "{input}");
        }
        for input in ["{}", r#"{"n":1,"on":true}"#, r#"{"s":" "}"#, "not json"] {
            assert_eq!(gist(input), None, "{input}");
        }
        /* However long it is, and however deep. */
        let long = format!(r#"{{"text":"{}"}}"#, "a".repeat(1_000));
        assert_eq!(gist(&long).unwrap().len(), STRING_CHARS);
        assert_eq!(
            gist(&format!(r#"{{"text":"{}"}}"#, "a".repeat(INPUT_BYTES))),
            None
        );
        assert_eq!(gist(&"[".repeat(50_000)), None);
    }
}
