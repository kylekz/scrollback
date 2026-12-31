//! Text in the user's place (PLAN §7.3): what was asked, and what Claude Code put there itself.
//! A `user` record, and a prompt queued as an attachment, hold both, told apart by the record's
//! `isMeta`, by its `origin`, and by the markup Claude Code wraps its own additions in.

use std::ops::Range;

use super::record::{Origin, Text};
use crate::transcript::Content;

/// The `origin` of the notice that a background task finished, which is also its tag.
const TASK_NOTICE: &str = "task-notification";

/// The tags Claude Code wraps what it puts in the user's place itself in. Each such element
/// is a note. The last two are what a command the user ran in shell mode printed.
const WRAPPERS: [&str; 9] = [
    "system-reminder",
    "side-sessions-event",
    "local-command-stdout",
    "local-command-caveat",
    "artifact-view-context",
    "fork-boilerplate",
    TASK_NOTICE,
    "bash-stdout",
    "bash-stderr",
];

/// The tag around a command the user ran in shell mode, which is typed after a `!`.
const SHELL_INPUT: &str = "bash-input";

/// The tags of a slash command.
const COMMAND: [&str; 3] = ["command-name", "command-message", "command-args"];

/// The tags around a message from another session, whose `from-name` or `from` is its sender.
const MESSAGES: [&str; 2] = ["cross-session-message", "agent-message"];

/// What Claude Code writes in the user's place itself, in brackets, and the kind of note each
/// is.
const BRACKETED: [(&str, &str); 2] = [
    ("[Request interrupted by user", "interrupted"),
    ("[Workflow harness", "workflow-harness"),
];

/// What Claude Code frames a subagent's report in as it hands it back: this, what the frame is
/// in a few sentences, and [`REPORT_FOLLOWS`]. The report's lines come after it, indented.
const HAND_BACK: &str = "[Subagent hand-back]";
const REPORT_FOLLOWS: &str = "The report follows:";

/// What a skill's instructions start with: the folder they are in, which is named as the skill.
const SKILL_FOLDER: &str = "Base directory for this skill: ";

/// The comment Claude Desktop writes over each passage the user replies to, on a line of its
/// own: `<!-- reply 1 -->`. The passage follows it as a block quote.
const REPLY: (&str, &str) = ("<!-- reply ", "-->");

/// Text in the user's place, as the model has it: notes, and what the conversation goes on from.
pub(super) struct Said {
    pub notes: Vec<Content>,
    pub asked: Option<Asked>,
}

/// What text in the user's place asks or tells the agent.
pub(super) enum Asked {
    /// A prompt: who it is from when not the user, and the passages it quotes to answer.
    Prompt {
        text: String,
        from: Option<String>,
        quotes: Vec<Range<usize>>,
    },
    /// What a subagent handed back, who it says it is from, and the ids the call that started
    /// it may have given it.
    Report {
        text: String,
        from: String,
        ids: Vec<String>,
    },
}

/**
 * Sorts text in the user's place into what was asked and what Claude Code put there.
 *
 * - Leading elements in the tags Claude Code wraps its own additions in are notes, each of
 *   its tag's kind with the element's content as its text. What follows them is taken on its
 *   own, so a prompt behind a reminder is still a prompt.
 * - With an `origin` other than `human` the rest came from elsewhere. A finished background
 *   task's notice is a note. Anything else (another session, a coordinator) is a prompt from
 *   that sender, and its text is the message alone, without the markup around it; or, in the
 *   frame Claude Code hands a subagent's report back in, that report.
 * - On a record marked `isMeta`, or starting with one of the bracketed notices Claude Code
 *   writes itself (an interruption), the rest is a note.
 * - A slash command is a prompt: the command as it was typed. So is a command run in shell
 *   mode, with the `!` it was typed after.
 * - The rest is the user's prompt, with the passages it replies to ([`replies`]).
 */
pub(super) fn said(text: &str, meta: bool, origin: Option<&Origin>) -> Said {
    let note = |kind: &str, text: &str| Content::Note {
        kind: kind.to_string(),
        text: text.trim().to_string(),
    };
    let mut notes = Vec::new();
    let mut rest = text;
    while let Some(element) = element(rest).filter(|element| WRAPPERS.contains(&element.tag)) {
        notes.push(note(element.tag, element.content));
        rest = element.rest;
    }
    let rest = rest.trim();
    let message = element(rest).filter(|element| MESSAGES.contains(&element.tag));
    let shell = element(rest).filter(|element| element.tag == SHELL_INPUT);
    let asked = match origin.filter(|origin| origin.kind != "human") {
        _ if rest.is_empty() => None,
        Some(origin) if origin.kind == TASK_NOTICE => {
            notes.push(note(TASK_NOTICE, rest));
            None
        }
        Some(origin) => {
            let text = match (&origin.body, &message) {
                (Some(Text(body)), _) => body,
                (None, Some(message)) => message.content,
                (None, None) => rest,
            };
            let id = |id: &Option<Text>| id.as_ref().map(|Text(id)| id.clone());
            let envelope = (message.as_ref())
                .and_then(|message| attribute(message.attributes, "from"))
                .map(str::to_string);
            Some(sent(
                text,
                id(&origin.name)
                    .or(id(&origin.from))
                    .unwrap_or_else(|| origin.kind.clone()),
                [id(&origin.sender_task_id), id(&origin.from), envelope]
                    .into_iter()
                    .flatten()
                    .collect(),
                &mut notes,
            ))
        }
        None if meta => {
            notes.push(note("meta", rest));
            None
        }
        None => match BRACKETED.iter().find(|(start, _)| rest.starts_with(start)) {
            Some((_, kind)) => {
                notes.push(note(kind, rest));
                None
            }
            None => Some(match (command(rest), shell, message) {
                (Some(command), _, _) => typed(command),
                (None, Some(shell), _) => typed(format!("!{}", shell.content.trim())),
                (None, None, Some(message)) => {
                    let from = attribute(message.attributes, "from");
                    sent(
                        message.content,
                        attribute(message.attributes, "from-name")
                            .or(from)
                            .unwrap_or(message.tag)
                            .to_string(),
                        from.map(str::to_string).into_iter().collect(),
                        &mut notes,
                    )
                }
                (None, None, None) => {
                    let (text, quotes) = replies(rest);
                    Asked::Prompt {
                        text,
                        from: None,
                        quotes,
                    }
                }
            }),
        },
    };
    Said { notes, asked }
}

/// What the user typed that quotes nothing.
fn typed(text: String) -> Asked {
    Asked::Prompt {
        text,
        from: None,
        quotes: Vec::new(),
    }
}

/**
 * What the message `text` from the sender `from`, known by `ids`, is: a subagent's report when
 * it is in the frame Claude Code hands one back in, else a prompt. What the frame came after
 * is a note, and the frame itself, which tells the agent what it is reading, is left out.
 */
fn sent(text: &str, from: String, ids: Vec<String>, notes: &mut Vec<Content>) -> Asked {
    let framed = text
        .split_once(HAND_BACK)
        .filter(|(before, _)| before.is_empty() || before.ends_with('\n'));
    let Some((before, framed)) = framed else {
        return Asked::Prompt {
            text: text.trim().to_string(),
            from: Some(from),
            quotes: Vec::new(),
        };
    };
    if !before.trim().is_empty() {
        notes.push(Content::Note {
            kind: "hand-back".to_string(),
            text: before.trim().to_string(),
        });
    }
    let report = framed
        .split_once(REPORT_FOLLOWS)
        .map_or(framed, |(_, report)| report);
    Asked::Report {
        text: outdented(report),
        from,
        ids,
    }
}

/// `text` without the blank lines around it and the spaces every line of it starts with.
fn outdented(text: &str) -> String {
    let said = |line: &&str| !line.trim().is_empty();
    let indent = (text.lines().filter(said))
        .map(|line| line.len() - line.trim_start_matches(' ').len())
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = (text.lines())
        .map(|line| line.get(indent..).unwrap_or(""))
        .skip_while(|line| !said(line))
        .collect();
    lines.join("\n").trim_end().to_string()
}

/**
 * The prompt `text` without the comments Claude Desktop writes over the passages it replies to
 * ([`REPLY`]), and where each passage, a block quote, is in what is left. A comment no quote
 * follows is the user's own, and stays.
 */
fn replies(text: &str) -> (String, Vec<Range<usize>>) {
    let is_reply = |line: &str| {
        line.trim()
            .strip_prefix(REPLY.0)
            .is_some_and(|rest| rest.ends_with(REPLY.1))
    };
    let mut out = String::with_capacity(text.len());
    let mut quotes = Vec::new();
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if !is_reply(line) {
            out.push_str(line);
            continue;
        }
        /* The quote, past any blank lines. */
        let mut between = line.to_string();
        while let Some(blank) = lines.next_if(|line| line.trim().is_empty()) {
            between.push_str(blank);
        }
        let start = out.len();
        while let Some(quoted) = lines.next_if(|line| line.trim_start().starts_with('>')) {
            out.push_str(quoted);
        }
        if out.len() > start {
            quotes.push(start..start + out[start..].trim_end().len());
        } else {
            out.push_str(&between);
        }
    }
    out.truncate(out.trim_end().len());
    (out, quotes)
}

/// The skill whose instructions `text`, which Claude Code put in the user's place, is.
pub(super) fn skill(text: &str) -> Option<&str> {
    let folder = text.strip_prefix(SKILL_FOLDER)?.lines().next()?.trim();
    folder
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
}

/// An element at the start of text: `<tag attributes>content</tag>`, and the text after it.
struct Element<'a> {
    tag: &'a str,
    attributes: &'a str,
    content: &'a str,
    rest: &'a str,
}

/// The element `text` starts with, if it starts with one. One that is never closed runs to
/// the end of the text.
fn element(text: &str) -> Option<Element<'_>> {
    let open = text.trim_start().strip_prefix('<')?;
    let (open, after) = open.split_once('>')?;
    let (tag, attributes) = open.split_once(char::is_whitespace).unwrap_or((open, ""));
    let named = !tag.is_empty()
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    let (content, rest) = after
        .split_once(&format!("</{tag}>"))
        .unwrap_or((after, ""));
    named.then_some(Element {
        tag,
        attributes,
        content,
        rest,
    })
}

/// `text` without the wrapper Claude Code put all of it in, if it did ([`WRAPPERS`]).
pub(super) fn unwrapped(text: &str) -> &str {
    element(text)
        .filter(|element| WRAPPERS.contains(&element.tag) && element.rest.trim().is_empty())
        .map_or(text, |element| element.content)
        .trim()
}

/// The tag of the element `text` starts with, when it is none this parser knows: neither one
/// of Claude Code's own additions, nor a message, nor a command.
pub(super) fn unknown_element(text: &str) -> Option<&str> {
    let tag = element(text)?.tag;
    let known = WRAPPERS.contains(&tag)
        || MESSAGES.contains(&tag)
        || COMMAND.contains(&tag)
        || tag == SHELL_INPUT;
    (!known).then_some(tag)
}

/// The value of the attribute `name` among an element's `attributes`.
fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    attributes
        .split_whitespace()
        .find_map(|attribute| attribute.strip_prefix(name)?.strip_prefix("=\""))
        .and_then(|value| {
            let start = value.as_ptr() as usize - attributes.as_ptr() as usize;
            attributes[start..].split('"').next()
        })
}

/**
 * The slash command `text` records, as it was typed: `/name arguments`. Claude Code writes one
 * as `<command-name>`, `<command-message>` and `<command-args>` elements, in an order that
 * has changed between releases.
 */
fn command(text: &str) -> Option<String> {
    let (mut name, mut message, mut arguments) = (None, None, None);
    let mut rest = text;
    while let Some(element) = element(rest) {
        match element.tag {
            "command-name" => name = Some(element.content.trim()),
            "command-message" => message = Some(element.content.trim()),
            "command-args" => arguments = Some(element.content.trim()),
            _ => break,
        }
        rest = element.rest;
    }
    let typed = [
        name.or(message)?,
        arguments.unwrap_or_default(),
        rest.trim(),
    ];
    Some(
        typed
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
    )
}
