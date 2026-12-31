//! JSON as a body draws it (DESIGN §4.2.4 "MCP", "Unknown tool"): pretty-printed, or as a list
//! of its fields ([`fields`]), and coloured: keys `p`, strings `s`, numbers `n`,
//! literals `k`.
//!
//! It is a transcript's, so hostile. Printing it again parses it, which holds several copies:
//! only up to [`PRETTY_BYTES`], and serde's own bound on nesting stops a parse that goes too
//! deep. Indentation grows with depth, so what is printed is bounded too: past
//! [`PRINTED_BYTES`] the printing stops and the text is shown as it was sent. Colouring is one
//! pass that never looks back and needs no nesting, whatever the text is, JSON or not.

use std::ops::Range;

use serde_json::Value;

use crate::services::reader::text::Mark;
use crate::syntax::TokenKind;

/// The most of a text printed again as JSON: past it, it is shown as it was sent.
pub const PRETTY_BYTES: usize = 64 * 1024;
/// The most a text printed again may come to: past it, it is shown as it was sent.
pub const PRINTED_BYTES: usize = 3 * PRETTY_BYTES;

/// Bytes written up to [`PRINTED_BYTES`]; a write past them fails, which ends the printing.
struct Bounded(Vec<u8>);

impl std::io::Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.0.len() + buf.len() > PRINTED_BYTES {
            return Err(std::io::Error::other("printed past its bound"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `value` printed by `print` within [`PRINTED_BYTES`].
fn printed(
    value: &Value,
    print: impl FnOnce(&mut Bounded, &Value) -> serde_json::Result<()>,
) -> Option<String> {
    let mut out = Bounded(Vec::new());
    print(&mut out, value).ok()?;
    String::from_utf8(out.0).ok()
}
/// The most marks one text keeps; past them the rest is drawn plain.
pub const MARKS: usize = 64 * 1024;

fn value(text: &str) -> Option<Value> {
    (text.len() <= PRETTY_BYTES)
        .then(|| serde_json::from_str(text).ok())
        .flatten()
}

/// `text` pretty-printed when it is JSON of at most [`PRETTY_BYTES`] whose printing comes to
/// at most [`PRINTED_BYTES`], else as it is.
pub fn pretty(text: String) -> String {
    value(&text)
        .and_then(|value| {
            printed(&value, |out, value| {
                serde_json::to_writer_pretty(out, value)
            })
        })
        .unwrap_or(text)
}

/// The columns the keys of an object are aligned to at most: a longer key pushes its own value
/// along.
const KEY_COLUMNS: usize = 20;
/// The longest a list of plain values is written on its key's line.
const INLINE_BYTES: usize = 72;

/**
 * `text` as a list of its fields when it is JSON, as a tool no provider knows sends its input
 * (DESIGN §4.2.4 "Unknown tool"): a field a line, its key, then its value in the column the
 * object's keys share. A string is written as it reads, without its quotes and escapes; one of
 * several lines, an object, and a list of more than a few plain values go under their key,
 * indented, a list's items each after a `-`. What isn't JSON, or is past the bounds
 * [`pretty`] keeps to, is as it is. With the marks that colour it.
 */
pub fn fields(text: String) -> (String, Vec<(Range<usize>, Mark)>) {
    let mut listed = Listed::default();
    match value(&text) {
        Some(value) if listed.block(&value, 0).is_some() => (listed.text, listed.marks),
        None if !text.trim_start().starts_with(['{', '[']) => (text, Vec::new()),
        _ => {
            let marks = marks(&text);
            (text, marks)
        }
    }
}

/// JSON being listed by its fields: each step is `None` once it comes to more than
/// [`PRINTED_BYTES`]. It nests no deeper than JSON is parsed.
#[derive(Default)]
struct Listed {
    text: String,
    marks: Vec<(Range<usize>, Mark)>,
}

impl Listed {
    fn push(&mut self, text: &str, mark: Option<Mark>) -> Option<()> {
        let start = self.text.len();
        if start + text.len() > PRINTED_BYTES {
            return None;
        }
        self.text.push_str(text);
        if let Some(mark) = mark.filter(|_| self.marks.len() < MARKS) {
            self.marks.push((start..self.text.len(), mark));
        }
        Some(())
    }

    /// `value` as the JSON it is, on one line, coloured.
    fn json(&mut self, value: &Value) -> Option<()> {
        let start = self.text.len();
        let text = as_json(value)?;
        self.push(&text, None)?;
        let left = MARKS - self.marks.len();
        self.marks.extend(
            marks(&text)
                .into_iter()
                .take(left)
                .map(|(range, mark)| (range.start + start..range.end + start, mark)),
        );
        Some(())
    }

    /// Ends the line, and starts the next `indent` in; the first starts where it is.
    fn line(&mut self, indent: usize) -> Option<()> {
        if !self.text.is_empty() {
            self.push("\n", None)?;
        }
        self.push(&" ".repeat(indent), None)
    }

    /// `value` from where the line is, its lines after the first `indent` in: an object's
    /// fields, a list's items, or what fits on the line.
    fn block(&mut self, value: &Value, indent: usize) -> Option<()> {
        match value {
            Value::Object(object) if !object.is_empty() => {
                let keys: Vec<String> = (object.keys())
                    .map(|key| match reads(key, false) {
                        true => Some(key.clone()),
                        false => as_json(&key.as_str().into()),
                    })
                    .collect::<Option<_>>()?;
                let column = (keys.iter())
                    .map(|key| key.chars().count())
                    .filter(|&columns| columns <= KEY_COLUMNS)
                    .max()
                    .unwrap_or(0);
                for (index, (key, value)) in keys.iter().zip(object.values()).enumerate() {
                    if index > 0 {
                        self.line(indent)?;
                    }
                    self.push(key, Some(Mark::Token(TokenKind::Property)))?;
                    if is_block(value) {
                        self.line(indent + 2)?;
                        self.block(value, indent + 2)?;
                    } else {
                        let pad = column.saturating_sub(key.chars().count()) + 2;
                        self.push(&" ".repeat(pad), None)?;
                        self.block(value, indent)?;
                    }
                }
                Some(())
            }
            Value::Array(items) if is_block(value) => {
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        self.line(indent)?;
                    }
                    self.push("-", Some(Mark::Number))?;
                    self.push(" ", None)?;
                    match item {
                        /* A list in a list is what it is: `- -` would say little. */
                        Value::Array(_) => self.json(item)?,
                        _ => self.block(item, indent + 2)?,
                    }
                }
                Some(())
            }
            Value::String(text) if reads(text, true) => {
                for (index, line) in text.trim_end().lines().enumerate() {
                    if index > 0 {
                        self.line(indent)?;
                    }
                    self.push(line, None)?;
                }
                Some(())
            }
            _ => self.json(value),
        }
    }
}

/// `value` as JSON on one line.
fn as_json(value: &Value) -> Option<String> {
    printed(value, |out, value| serde_json::to_writer(out, value))
}

/**
 * Whether `text` reads as itself without its quotes and escapes: it says something, and holds
 * no control character but tabs and, when it may have several lines, their ends.
 */
fn reads(text: &str, lines: bool) -> bool {
    let shown = |line: &str| {
        line.chars()
            .all(|c| !c.is_control() || (lines && c == '\t'))
    };
    !text.trim().is_empty() && (lines || !text.contains('\n')) && text.lines().all(shown)
}

/// Whether `value`, a field's, goes under its key: a string of several lines, an object, or a
/// list of anything but a few plain values.
fn is_block(value: &Value) -> bool {
    match value {
        Value::String(text) => reads(text, true) && text.trim_end().contains('\n'),
        Value::Object(object) => !object.is_empty(),
        Value::Array(items) => {
            let plain = |item: &Value| !item.is_array() && !item.is_object();
            !items.is_empty()
                && !(items.len() <= INLINE_BYTES
                    && items.iter().all(plain)
                    && as_json(value).is_some_and(|text| text.len() <= INLINE_BYTES))
        }
        _ => false,
    }
}

/**
 * The tokens of `text` read as JSON: a string followed by `:` is a key. What isn't JSON is
 * coloured as far as it looks like it, and costs no more.
 */
pub fn marks(text: &str) -> Vec<(Range<usize>, Mark)> {
    let bytes = text.as_bytes();
    let mut marks = Vec::new();
    let mut at = 0;
    while at < bytes.len() && marks.len() < MARKS {
        let start = at;
        let kind = match bytes[at] {
            b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' && bytes[at] != b'\n' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at = (at + 1).min(bytes.len());
                let after = bytes[at..]
                    .iter()
                    .position(|byte| !matches!(byte, b' ' | b'\t'));
                if after.is_some_and(|after| bytes[at + after] == b':') {
                    TokenKind::Property
                } else {
                    TokenKind::String
                }
            }
            b'-' | b'0'..=b'9' => {
                at += 1;
                while at < bytes.len()
                    && matches!(bytes[at], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                {
                    at += 1;
                }
                TokenKind::Number
            }
            b'a'..=b'z' => {
                while at < bytes.len() && bytes[at].is_ascii_lowercase() {
                    at += 1;
                }
                if matches!(&text[start..at], "true" | "false" | "null") {
                    TokenKind::Keyword
                } else {
                    continue;
                }
            }
            _ => {
                at += 1;
                continue;
            }
        };
        /* An escape cut by the text's end, or a string cut inside a character, ends where a
        character does. */
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        if start < at {
            marks.push((start..at, Mark::Token(kind)));
        } else {
            at = start + 1;
        }
    }
    marks
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use sb_test_support::growth::assert_linear;

    use super::*;

    fn tokens(text: &str) -> Vec<(&str, TokenKind)> {
        marks(text)
            .into_iter()
            .map(|(range, mark)| match mark {
                Mark::Token(kind) => (&text[range], kind),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn keys_strings_numbers_and_literals_are_told_apart() {
        let text =
            pretty(r#"{"q":"a \"b\"","n":-1.5e3,"ok":true,"none":null,"list":[1]}"#.to_string());
        assert_eq!(
            tokens(&text),
            [
                ("\"q\"", TokenKind::Property),
                ("\"a \\\"b\\\"\"", TokenKind::String),
                ("\"n\"", TokenKind::Property),
                ("-1500.0", TokenKind::Number),
                ("\"ok\"", TokenKind::Property),
                ("true", TokenKind::Keyword),
                ("\"none\"", TokenKind::Property),
                ("null", TokenKind::Keyword),
                ("\"list\"", TokenKind::Property),
                ("1", TokenKind::Number),
            ]
        );
        assert_eq!(pretty("not json".to_string()), "not json");
        /* Not JSON, cut in a string or an escape or a character: coloured as far as it goes. */
        assert_eq!(tokens("\"open"), [("\"open", TokenKind::String)]);
        assert_eq!(tokens("\"a\\"), [("\"a\\", TokenKind::String)]);
        assert_eq!(tokens("\"é"), [("\"é", TokenKind::String)]);
        assert_eq!(tokens("word truex"), []);
    }

    #[test]
    fn json_is_listed_by_its_fields() {
        let (text, marks) = fields(
            serde_json::json!({
                "query": "select:Read,Edit",
                "max_results": 5,
                "exact": false,
                "tags": ["a", "b"],
                "empty": "",
                "none": {},
                "escape": "\u{1b}[31m",
                "body": "First line.\r\n\tSecond.\n",
                "a_key_longer_than_the_rest": null,
                "questions": [
                    {
                        "ask": "Which one?",
                        "options": [{ "label": "The first" }, { "label": "Both", "note": "a\nb" }],
                    },
                    "Another",
                    [1, 2],
                ],
                "retry": { "wait_ms": 250, "on": "timeout" },
            })
            .to_string(),
        );
        assert_eq!(
            text,
            "\
query        select:Read,Edit
max_results  5
exact        false
tags         [\"a\",\"b\"]
empty        \"\"
none         {}
escape       \"\\u001b[31m\"
body
  First line.
  \tSecond.
a_key_longer_than_the_rest  null
questions
  - ask      Which one?
    options
      - label  The first
      - label  Both
        note
          a
          b
  - Another
  - [1,2]
retry
  wait_ms  250
  on       timeout"
        );
        let coloured: Vec<(&str, Mark)> = marks
            .iter()
            .map(|(range, mark)| (&text[range.clone()], *mark))
            .collect();
        assert_eq!(
            coloured[..4],
            [
                ("query", Mark::Token(TokenKind::Property)),
                ("max_results", Mark::Token(TokenKind::Property)),
                ("5", Mark::Token(TokenKind::Number)),
                ("exact", Mark::Token(TokenKind::Property)),
            ]
        );
        assert!(coloured.contains(&("-", Mark::Number)));
        assert!(
            marks
                .windows(2)
                .all(|pair| pair[0].0.end <= pair[1].0.start)
        );
    }

    #[test]
    fn what_has_no_fields_is_shown_as_it_is() {
        let shown = |text: &str| fields(text.to_string());
        assert_eq!(shown("{}").0, "{}");
        assert_eq!(shown(r#"["One",{"a":1}]"#).0, "- One\n- a  1");
        assert_eq!(shown("\"Said.\"").0, "Said.");
        /* Words are words, whatever of JSON they hold. */
        assert_eq!(
            shown("Took 5 ms: \"ok\""),
            ("Took 5 ms: \"ok\"".to_string(), vec![])
        );
        /* Cut short, it is JSON still, coloured as far as it goes. */
        let cut = "{\"a\": 1, \"b";
        assert_eq!((shown(cut).0.as_str(), shown(cut).1.len()), (cut, 3));
    }

    #[test]
    fn hostile_json_is_listed_within_the_bounds() {
        /* Keys by the thousand, each padded; a string of nothing but line ends, each indented;
        a value nested deep in each field; lists in lists to where JSON is parsed to. */
        let keys: String = (0..PRETTY_BYTES / 12)
            .map(|n| format!(",\"{n}\":1"))
            .collect();
        let lines = "\\n".repeat(PRETTY_BYTES / 2 - 16);
        let deep = |depth: usize| format!("{}1{}", "{\"a\":[".repeat(depth), "]}".repeat(depth));
        let nested: String = (0..PRETTY_BYTES / 500)
            .map(|n| format!(",\"{n}\":{}", deep(50)))
            .collect();
        for hostile in [
            format!("{{\"a_key_of_columns\":0{keys}}}"),
            format!("{{\"a\":\"x{lines}x\"}}"),
            format!("{{\"a\":0{nested}}}"),
            deep(60),
            deep(5_000),
        ] {
            let (text, marks) = fields(hostile);
            assert!(text.len() <= PRINTED_BYTES, "{}", text.len());
            assert!(marks.len() <= MARKS);
            assert!(
                marks
                    .iter()
                    .all(|(range, _)| text.get(range.clone()).is_some())
            );
        }
    }

    #[test]
    fn deep_and_large_json_is_shown_as_sent_and_coloured_in_one_pass() {
        /* Nested past serde's bound: shown as it was sent, never parsed to the bottom. */
        let deep = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert_eq!(pretty(deep(100_000)), deep(100_000));
        assert_eq!(fields(deep(100_000)).0, deep(100_000));
        let objects = |depth: usize| format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth));
        assert_eq!(pretty(objects(50_000)), objects(50_000));
        assert_eq!(marks(&objects(50_000)).len(), 50_001);
        /* Past the bound: not parsed at all. */
        let large = format!("[{}0]", "0,".repeat(PRETTY_BYTES));
        assert_eq!(pretty(large.clone()).len(), large.len());
        /* Within it, nested deep enough that its indentation would come to megabytes: shown as
        sent (the reviewer's 1 MiB at 120 deep printed 127 MB). */
        for depth in [32usize, 64, 120] {
            let n = (PRETTY_BYTES - 2 * depth - 2) / 2;
            let deep = format!(
                "{}{}0{}",
                "[".repeat(depth),
                "0,".repeat(n),
                "]".repeat(depth)
            );
            let printed = pretty(deep.clone());
            assert!(printed.len() <= PRINTED_BYTES, "{depth}: {}", printed.len());
            assert_eq!(printed, deep);
        }
        assert!(pretty(r#"{"a":[1,2]}"#.to_string()).contains('\n'));
        /* A text of nothing but tokens: the marks stop at their bound. */
        let numbers = |count: usize| "1,".repeat(count);
        assert_eq!(marks(&numbers(1_000_000)).len(), MARKS);

        /* Each is coloured at about its bytes' cost: eight times the text, about eight times the
        time. Quotes that never close, and escapes everywhere, too. */
        let linear = |name: &str, size: usize, make: &dyn Fn(usize) -> String| {
            assert_linear(name, size, make, |text| drop(marks(text)));
        };
        linear("nested lists", 12_500, &deep);
        linear("nested objects", 6_250, &objects);
        linear("numbers", 125_000, &numbers);
        linear("escapes everywhere", 125_000, &|count| "\"\\".repeat(count));
        linear("quotes that never close", 250_000, &|count| {
            "\"".repeat(count)
        });
    }
}
