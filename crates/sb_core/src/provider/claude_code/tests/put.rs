//! What Claude Code and Claude Desktop put in the user's place that is neither a plain prompt
//! nor a note.

use pretty_assertions::assert_eq;
use sb_test_support::ProjectsTree;
use serde_json::json;

use super::super::audit::audit;
use super::{outline, own, parse, session};
use crate::transcript::{SpanKind, index};

/// A report as Claude Code frames it.
fn framed(report: &str) -> String {
    let lines: Vec<String> = report.lines().map(|line| format!("  {line}")).collect();
    format!(
        "[Subagent hand-back] The text below is the final report of a subagent. \
         The report follows:\n{}",
        lines.join("\n")
    )
}

#[test]
fn a_subagents_report_is_its_own_with_what_its_call_said_of_it() {
    let mut tree = ProjectsTree::new();
    let mut session = session(&mut tree);
    let t = &mut session.transcript;
    t.prompt("Check the parser.");
    let started = |t: &mut sb_test_support::Records, input, detail| {
        let call = t.call("Agent", input);
        t.result_with(&call, json!("Started."), false, detail);
    };
    started(
        t,
        json!({ "subagent_type": "reviewer", "description": "Read it", "prompt": "Read.", "model": "small" }),
        json!({ "agentId": "a1", "status": "async_launched", "resolvedModel": "model-2" }),
    );
    started(
        t,
        json!({ "subagent_type": "tester", "description": "Test it", "prompt": "Test.", "model": "small" }),
        json!({ "agentId": "a2", "status": "async_launched" }),
    );
    t.reply("Two are at it.");
    let report = framed("# Done\n\n- One\n  - Two");
    t.user(
        json!(format!(
            "<agent-message from=\"reviewer\">\n{report}\n</agent-message>"
        )),
        json!({ "isMeta": true, "origin": {
            "kind": "peer", "from": "reviewer", "senderTaskId": "a1", "body": report,
        } }),
    );
    t.reply("The first is done.");
    /* Named by the id its message is from, delivered while the agent worked, after a note. */
    t.record(
        "attachment",
        json!({ "attachment": {
            "type": "queued_command", "isMeta": true,
            "prompt": format!("<agent-message from=\"a2\">It took two tries.\n{}</agent-message>", framed("Passed.")),
            "origin": { "kind": "peer" },
        } }),
    );
    /* One whose call isn't known is from whoever sent it. */
    t.user(
        json!([{ "type": "text", "text": framed("Late.") }]),
        json!({ "origin": { "kind": "peer", "from": "a9", "name": "helper" } }),
    );
    /* The user can write what looks like one. */
    t.prompt(&framed("Mine."));

    let (transcript, files) = parse(&tree, &session);
    assert_eq!(
        outline(own(&transcript), &files),
        r##"turn 1
  prompt: "Check the parser."
  Agent: subagent Some("reviewer") (Some("Read it")) on small: "Read."
    Ok Ran { model: Some("model-2"), calls: None, duration: None } "Started."
  Agent: subagent Some("tester") (Some("Test it")) on small: "Test."
    Ok "Started."
  reply by model-1: "Two are at it."
  report by Some("reviewer") (Some("Read it")) on Some("model-2"): "# Done\n\n- One\n  - Two"
  reply by model-1: "The first is done."
  report by Some("tester") (Some("Test it")) on Some("small"): "Passed."
  note (hand-back): "It took two tries."
  report by Some("helper") (None) on None: "Late."
turn 2
  prompt: "[Subagent hand-back] The text below is the final report of a subagent. The report follows:\n  Mine."
"##
    );
    /* Search finds a report's text, and no session is named by one. */
    let index = index(&transcript);
    assert_eq!(index.title.as_deref(), Some("Check the parser."));
    assert!(
        (index.spans.iter()).any(|span| span.kind == SpanKind::Reply && span.text == "Passed.")
    );
}

#[test]
fn a_reply_quotes_what_it_answers() {
    let mut tree = ProjectsTree::new();
    let mut session = session(&mut tree);
    let t = &mut session.transcript;
    t.user(
        json!("<!-- reply 1 -->\n> Shall I go on?\n> With both?\n\nYes, both.\n\n<!-- reply 2 -->\n\n> Then stop?\nNo."),
        json!({ "origin": { "kind": "human" } }),
    );
    t.user(
        json!([
            { "type": "text", "text": "First." },
            { "type": "text", "text": "<!-- reply 1 -->\n> é\n\nAnd this." },
        ]),
        json!({}),
    );
    /* A comment over no quote, and a quote under no comment, are the user's own. */
    t.prompt("<!-- reply 1 -->\nNothing quoted.");
    t.prompt("> Someone said\n\nSo what?");

    let (transcript, files) = parse(&tree, &session);
    let conversation = own(&transcript);
    assert_eq!(
        outline(conversation, &files),
        r#"turn 1
  prompt: "> Shall I go on?\n> With both?\n\nYes, both.\n\n> Then stop?\nNo." quoting "> Shall I go on?\n> With both?" quoting "> Then stop?"
turn 2
  prompt: "First.\n\n> é\n\nAnd this." quoting "> é"
turn 3
  prompt: "<!-- reply 1 -->\nNothing quoted."
turn 4
  prompt: "> Someone said\n\nSo what?"
"#
    );
    /* A turn is known by the user's own words. */
    let words: Vec<_> = (conversation.blocks().iter())
        .map(|block| block.content.first_words())
        .collect();
    assert_eq!(
        words,
        [
            Some("Yes, both."),
            Some("First."),
            Some("<!-- reply 1 -->"),
            Some("> Someone said"),
        ]
    );
}

#[test]
fn a_skills_instructions_are_under_the_call_that_loaded_it() {
    let mut tree = ProjectsTree::new();
    let mut session = session(&mut tree);
    let t = &mut session.transcript;
    t.prompt("Open the page.");
    let folder = |name: &str| {
        format!(
            "Base directory for this skill: /home/user/.claude/skills/{name}\n\n# {name}\n\nUse it."
        )
    };
    let calls = t.calls(
        7,
        &[
            (
                "Skill",
                json!({ "skill": "web:browse", "args": "example.com" }),
            ),
            ("Skill", json!({ "skill": "chart", "args": "" })),
        ],
    );
    for call in &calls {
        t.result(call, json!("Launching skill"));
    }
    t.user(
        json!([{ "type": "text", "text": folder("chart") }]),
        json!({ "isMeta": true }),
    );
    t.user(json!(folder("browse")), json!({ "isMeta": true }));
    /* By the call its record names, whatever it says. */
    let call = t.call("Skill", json!({ "skill": "plain" }));
    t.result(&call, json!("Launching skill"));
    t.user(
        json!("Be plain."),
        json!({ "isMeta": true, "sourceToolUseID": call.id }),
    );
    /* Loaded by no call, and a call that loaded nothing. */
    t.user(json!(folder("browse")), json!({ "isMeta": true }));
    let call = t.call("Skill", json!({ "skill": "gone" }));
    t.failure(&call, "Unknown skill: gone");
    t.prompt(&folder("typed"));

    let (transcript, files) = parse(&tree, &session);
    assert_eq!(
        outline(own(&transcript), &files),
        r##"turn 1
  prompt: "Open the page."
  Skill: skill web:browse (Some("example.com"))
    Ok "Launching skill" "Base directory for this skill: /home/user/.claude/skills/browse\n\n# browse\n\nUse it."
  Skill: skill chart (None)
    Ok "Launching skill" "Base directory for this skill: /home/user/.claude/skills/chart\n\n# chart\n\nUse it."
  Skill: skill plain (None)
    Ok "Launching skill" "Be plain."
  instructions (Skill) "browse": "Base directory for this skill: /home/user/.claude/skills/browse\n\n# browse\n\nUse it."
  Skill: skill gone (None)
    Failed "Unknown skill: gone"
turn 2
  prompt: "Base directory for this skill: /home/user/.claude/skills/typed\n\n# typed\n\nUse it."
"##
    );
}

#[test]
fn auto_modes_rules_are_instructions_that_name_what_is_denied() {
    let mut tree = ProjectsTree::new();
    let mut session = session(&mut tree);
    let t = &mut session.transcript;
    t.prompt("Go on.");
    let mut rules = |text| {
        t.record(
            "attachment",
            json!({ "attachment": { "type": "auto_mode_rules", "text": text } }),
        );
    };
    rules(json!(
        "In auto mode calls are checked.\n- Not a rule\n\nDenied tool calls, as tool or tool(pattern):\n- Bash(npm:*)\n- WebFetch"
    ));
    rules(json!("In auto mode calls are checked."));
    rules(json!(7));

    let (transcript, files) = parse(&tree, &session);
    assert_eq!(
        outline(own(&transcript), &files),
        r#"turn 1
  prompt: "Go on."
  instructions (Rules { denied: ["Bash(npm:*)", "WebFetch"] }) "Auto mode rules": "In auto mode calls are checked.\n- Not a rule\n\nDenied tool calls, as tool or tool(pattern):\n- Bash(npm:*)\n- WebFetch"
  instructions (Rules { denied: [] }) "Auto mode rules": "In auto mode calls are checked."
  "attachment/auto_mode_rules" with an unreadable text
"#
    );
}

/// An attachment of a kind from a later release says what the model was given of it.
#[test]
fn an_attachment_it_does_not_know_is_a_note_of_what_was_given() {
    let mut tree = ProjectsTree::new();
    let mut session = session(&mut tree);
    let t = &mut session.transcript;
    t.prompt("/chart the sales.");
    /* Of a skill the prompt names, the prompt says enough. */
    t.record(
        "attachment",
        json!({
            "attachment": { "type": "skill_mention", "skillName": "chart" },
            "rendered": [{ "content": "<system-reminder>\nIt names a skill.\n</system-reminder>" }],
        }),
    );
    t.record(
        "attachment",
        json!({
            "attachment": { "type": "deep_focus_enter" },
            "rendered": [
                { "content": "<system-reminder>\nTake your time.\n</system-reminder>" },
                { "content": "<b>Check</b> twice." },
            ],
        }),
    );

    let (transcript, files) = parse(&tree, &session);
    assert_eq!(
        outline(own(&transcript), &files),
        r#"turn 1
  prompt: "/chart the sales."
  note (deep_focus_enter): "Take your time.\n\n<b>Check</b> twice."
"#
    );
    /* The check still names the kind, which is how a new one shows up. */
    let unknown: Vec<_> = audit(&files, &transcript).unknown.into_iter().collect();
    assert_eq!(unknown, [("attachment deep_focus_enter".to_string(), 1)]);
}

#[test]
fn a_tool_that_was_looked_up_is_its_name() {
    let mut tree = ProjectsTree::new();
    let mut session = session(&mut tree);
    let t = &mut session.transcript;
    let call = t.call("ToolSearch", json!({ "query": "select:Chart" }));
    t.result(
        &call,
        json!([{ "type": "tool_reference", "tool_name": "Chart" }, { "type": "tool_reference" }]),
    );
    let (transcript, files) = parse(&tree, &session);
    assert_eq!(
        outline(own(&transcript), &files),
        r#"turn 1
  ToolSearch: other (Other): {"query":"select:Chart"}
    Ok "Chart" "{\"type\":\"tool_reference\"}"
"#
    );
}
