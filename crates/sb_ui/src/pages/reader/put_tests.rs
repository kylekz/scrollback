//! What is put in the agent's context that nobody typed as it reads (DESIGN §4.2.2, §4.2.4,
//! §4.2.7, §4.2.11), over `sb_test_support::reader::put`'s session.

use gpui::{TestAppContext, VisualTestContext};
use pretty_assertions::assert_eq;
use sb_test_support::reader;

use super::blocks::kind_name;
use super::features_tests::{draw, open, snapshot, synced};
use super::rows::{BodyPart, Quoted, Row, RowKind, rows};
use crate::services::ActiveServices as _;
use crate::services::reader::{BlockRef, Load, Piece, Toggle, shape};
use crate::system::{SystemRequest, SystemShell};
use crate::test_support::open_shell;

/// Opens the session.
fn opened(cx: &mut VisualTestContext) {
    cx.update(|_, cx| crate::system::install(SystemShell::scripted(), cx));
    synced(
        |tree| {
            reader::put(tree);
        },
        cx,
    );
    open("Reader fixture: put between the turns", cx);
}

fn laid(cx: &mut VisualTestContext) -> Vec<Row> {
    cx.update(|_, cx| {
        let reader = cx.services().reader.read(cx);
        rows(reader.open_session().unwrap(), reader.full_calls(), None)
    })
}

/// The first row of the kind `kind`, as [`kind_name`] names it.
fn first(kind: &str, cx: &mut VisualTestContext) -> Row {
    laid(cx)
        .into_iter()
        .find(|row| kind_name(&row.kind) == kind)
        .unwrap_or_else(|| panic!("a {kind} row"))
}

/// The call of the tool `name`.
fn call(name: &str, cx: &mut VisualTestContext) -> BlockRef {
    cx.update(|_, cx| {
        let main = (cx.services().reader.read(cx).open_session())
            .and_then(|open| open.main())
            .unwrap();
        let (block, _) = main.calls().find(|(_, call)| call.name == name).unwrap();
        BlockRef {
            conversation: main.item.clone(),
            block,
        }
    })
}

fn toggle(toggle: Toggle, cx: &mut VisualTestContext) {
    let reader = cx.update(|_, cx| cx.services().reader.clone());
    reader.update(cx, |reader, cx| reader.toggle(toggle, cx));
    draw(cx);
}

#[gpui::test]
fn what_nobody_typed_is_rows_of_its_own(cx: &mut TestAppContext) {
    let (_, cx) = open_shell(cx);
    opened(cx);
    let kinds: Vec<&str> = laid(cx).iter().map(|row| kind_name(&row.kind)).collect();
    assert_eq!(
        kinds,
        [
            "prompt",
            "prose",
            "instructions",
            "author",
            "reply",
            "call",
            "call",
            "call",
            "call",
            "call",
            "reply",
            /* Neither is the agent's own words, so its mark is over what it says next. */
            "report",
            "report",
            "author",
            "reply",
            "turn",
            "prompt",
            "prose",
            "prose",
            "prose",
            "prose",
            "instructions",
            "note",
            "author",
            "reply",
        ]
    );
    /* A turn is told by the user's own words, not by what they answer. */
    cx.update(|_, cx| {
        let reader = cx.services().reader.read(cx);
        let turns = &reader.open_session().unwrap().margin().turns;
        assert_eq!(turns[1].1, reader::ANSWERED[0].1);
    });
}

#[gpui::test]
fn a_report_opens_in_its_box_and_copies_whole(cx: &mut TestAppContext) {
    let (_, cx) = open_shell(cx);
    opened(cx);
    let report = first("report", cx);
    assert!(!report.is_open());
    toggle(report.toggle().unwrap(), cx);
    let rows = laid(cx);
    let at = (rows.iter())
        .position(|row| row.key() == report.key())
        .unwrap();
    assert!(rows[at].is_open());
    let boxed: Vec<bool> = (rows[at + 1..].iter())
        .map_while(|row| match &row.kind {
            RowKind::Prose {
                boxed: true, last, ..
            } => Some(*last),
            _ => None,
        })
        .collect();
    /* Its Markdown, its code, and what follows that: the last closes the box. */
    assert_eq!(boxed, [false, false, true]);
    /* The keyboard's Copy takes the report as it was written. */
    cx.update(|_, cx| {
        let reader = cx.services().reader.read(cx);
        let text = super::message_text(reader.open_session().unwrap(), report.block().unwrap());
        assert_eq!(text.as_deref(), Some(reader::REPORT));
    });
}

#[gpui::test]
fn a_prompts_passages_are_set_apart_from_what_it_says(cx: &mut TestAppContext) {
    let (_, cx) = open_shell(cx);
    opened(cx);
    let rows = laid(cx);
    let turn = (rows.iter())
        .position(|row| kind_name(&row.kind) == "turn")
        .unwrap();
    let prose: Vec<(BlockRef, Quoted)> = (rows[turn..].iter())
        .filter_map(|row| match &row.kind {
            RowKind::Prose {
                at,
                quoted,
                reply: false,
                ..
            } => Some((at.clone(), *quoted)),
            _ => None,
        })
        .collect();
    assert_eq!(
        prose.iter().map(|(_, quoted)| *quoted).collect::<Vec<_>>(),
        [Quoted::First, Quoted::No, Quoted::First, Quoted::No]
    );
    cx.update(|_, cx| {
        let reader = cx.services().reader.read(cx);
        let Some(Load::Loaded(prose)) = reader.open_session().unwrap().prose(&prose[0].0) else {
            panic!("the prompt's prose is prepared");
        };
        let texts: Vec<&str> = (prose.pieces.iter())
            .map(|piece| match piece {
                Piece::Markdown(text) => text.as_str().trim(),
                other => panic!("{other:?}"),
            })
            .collect();
        let [first, second] = reader::ANSWERED;
        assert_eq!(texts, [first.0, first.1, second.0, second.1]);
    });
}

#[gpui::test]
fn a_tool_of_no_kind_is_listed_by_its_fields_and_copied_as_sent(cx: &mut TestAppContext) {
    let (_, cx) = open_shell(cx);
    opened(cx);
    let probe = call("PlaylistProbe", cx);
    toggle(Toggle::Call(probe.clone()), cx);
    let reader = cx.update(|_, cx| cx.services().reader.clone());
    reader.read_with(cx, |reader, _| {
        let open = reader.open_session().unwrap();
        assert_eq!(
            shape::target(open.call(&probe).unwrap(), None),
            "PlaylistProbe · https://example.com/playlist?list=PL000 · \
             Read it as the importer does:"
        );
        let Some(Load::Loaded(body)) = open.body(&probe) else {
            panic!("the body is read");
        };
        let input = &body.input.as_ref().unwrap().text;
        assert!(input.starts_with("playlist  https://"), "{input}");
        assert!(input.ends_with("on        [\"timeout\",\"rate_limited\"]\n  then      fail"));
    });
    /* What is copied is the JSON, which can be used again. */
    reader.update(cx, |reader, cx| reader.copy_call(&probe, false, cx));
    cx.run_until_parked();
    let copied = cx.update(|_, cx| match crate::system::requests(cx).last() {
        Some(SystemRequest::Copy(text)) => text.clone(),
        other => panic!("{other:?}"),
    });
    assert!(
        copied.starts_with("{\n  \"playlist\": \"https://"),
        "{copied}"
    );
}

#[gpui::test]
fn a_skill_shows_its_instructions(cx: &mut TestAppContext) {
    let (_, cx) = open_shell(cx);
    opened(cx);
    let skill = call("Skill", cx);
    toggle(Toggle::Call(skill.clone()), cx);
    let parts: Vec<BodyPart> = (laid(cx).into_iter())
        .filter_map(|row| match row.kind {
            RowKind::Body { part, .. } => Some(part),
            _ => None,
        })
        .collect();
    assert_eq!(
        parts,
        [BodyPart::Head, BodyPart::Fetched { piece: 0, chunk: 0 }]
    );
}

/// Find reaches what is closed: in a report, in instructions, in a skill's.
#[gpui::test]
fn find_opens_what_was_put_in_the_context(cx: &mut TestAppContext) {
    let (shell, cx) = open_shell(cx);
    opened(cx);
    for (query, kind) in [
        ("of it reading pages", "report"),
        ("in the present tense", "instructions"),
        ("Prefer the path that exists", "call"),
    ] {
        cx.simulate_keystrokes("secondary-f");
        cx.simulate_input(query);
        cx.run_until_parked();
        draw(cx);
        let (_, count, _) = snapshot(&shell, cx).find.expect("Find is open");
        assert!(count.is_some_and(|it| it.starts_with("1 of ")), "{query}");
        assert!(
            laid(cx)
                .iter()
                .any(|row| kind_name(&row.kind) == kind && row.is_open()),
            "{query} opened a {kind}"
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
    }
}
