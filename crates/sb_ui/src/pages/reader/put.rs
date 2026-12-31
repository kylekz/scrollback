//! What was put into the agent's context that nobody asked and it didn't write: a subagent's
//! report (DESIGN §4.2.7), and instructions (§4.2.11). Each is a row that says what it is, and
//! opens onto its text in prose rows.

use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
    px,
};
use sb_core::transcript::{Content, Instructions};

use super::ReaderView;
use super::blocks::{copy_button, on_toggle, ringed, target};
use super::rows::Row;
use crate::agents;
use crate::automation::AutomationTargetExt as _;
use crate::components::{Tone, focus_ring, icon, tag};
use crate::format;
use crate::hostile;
use crate::icons::SbIcon;
use crate::services::ActiveServices as _;
use crate::services::reader::BlockRef;
use crate::theme::{SbTheme, StyledText as _};

/// How many of the tools instructions deny are named on their row, before it says how many
/// more there are.
const DENIED_SHOWN: usize = 3;

/// The chevron of a row that opens.
fn chevron(open: bool, theme: &SbTheme) -> impl gpui::IntoElement {
    icon(
        if open {
            SbIcon::ChevronDown
        } else {
            SbIcon::ChevronRight
        },
        theme.sizes.icon_xs,
        theme.colors.fg3,
    )
}

/**
 * What a subagent handed back (DESIGN §4.2.7): a box as its task's is, so that it doesn't read
 * as what the agent wrote: which kind of subagent it is from, what it was started to do, the
 * model it ran on and when. Closed, the row is the whole of the box; open, its top.
 */
pub fn report(
    ix: usize,
    row: &Row,
    at: &BlockRef,
    open: bool,
    focused: bool,
    theme: &SbTheme,
    cx: &mut Context<ReaderView>,
) -> AnyElement {
    let c = &theme.colors;
    let reader = cx.services().reader.read(cx);
    let Some((session, block)) = reader
        .open_session()
        .and_then(|session| Some((session, session.block(at)?)))
    else {
        return div().into_any_element();
    };
    let Content::Report {
        text,
        kind,
        description,
        model,
    } = &block.content
    else {
        return div().into_any_element();
    };
    let from = match kind {
        Some(kind) => hostile::label(&format!("Report from {kind}")),
        None => "Report from a subagent".to_string(),
    };
    /* What it was started to do; else how the report starts, so that several are told apart. */
    let about = description
        .as_deref()
        .or_else(|| text.lines().find(|line| !line.trim().is_empty()))
        .map(hostile::label)
        .unwrap_or_default();
    let model = (model.as_deref())
        .map(|model| hostile::label(&agents::model_name(&session.id.provider, model, cx)));
    let time = block.at;
    let name = target("report", at, session);
    let group: SharedString = format!("message-{ix}").into();
    div()
        .id(("report", ix))
        .group(group.clone())
        .flex()
        .items_center()
        .gap(theme.spacing.md)
        .h(theme.sizes.activity_row + theme.spacing.sm)
        .px(px(10.))
        .bg(c.s2)
        .border_1()
        .border_color(c.line_subtle)
        .rounded_t(theme.radii.row)
        .map(|this| match open {
            true => this.border_b_0(),
            false => this.rounded_b(theme.radii.row),
        })
        .when(focused, |this| this.shadow(focus_ring(false, theme)))
        .text_color(c.fg3)
        .text_spec(&theme.text.secondary)
        .whitespace_nowrap()
        .cursor_pointer()
        .on_click(on_toggle(ix, row, cx))
        .child(icon(SbIcon::Bot, theme.sizes.icon_sm, c.fg3))
        .child(
            div()
                .flex_shrink(0.)
                .max_w(gpui::relative(0.5))
                .overflow_hidden()
                .text_ellipsis()
                .text_color(c.fg)
                .text_spec(&theme.text.control_small)
                .child(from),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .text_color(c.fg2)
                .child(about),
        )
        .when(open, |this| {
            this.child(copy_button(
                ("copy-report", ix).into(),
                group,
                focused,
                at,
                theme,
            ))
        })
        .children(model.map(|model| {
            div()
                .flex_none()
                .max_w(px(160.))
                .overflow_hidden()
                .text_ellipsis()
                .text_spec(&theme.text.count)
                .child(model)
        }))
        .children(time.map(|time| {
            div()
                .flex_none()
                .text_spec(&theme.text.number)
                .child(format::clock(time))
        }))
        .child(chevron(open, theme))
        .automation_target(name)
}

/**
 * Instructions put into the agent's context (DESIGN §4.2.11): quietly, on one line, as a file
 * loaded into it is: a skill's name; or rules' name, and the tools they deny.
 */
pub fn instructions(
    ix: usize,
    row: &Row,
    at: &BlockRef,
    open: bool,
    focused: bool,
    theme: &SbTheme,
    cx: &mut Context<ReaderView>,
) -> AnyElement {
    let c = &theme.colors;
    let reader = cx.services().reader.read(cx);
    let Some(session) = reader.open_session() else {
        return div().into_any_element();
    };
    let Some(Content::Instructions { kind, name, .. }) =
        session.block(at).map(|block| &block.content)
    else {
        return div().into_any_element();
    };
    let (glyph, lead, denied) = match kind {
        Instructions::Skill => (SbIcon::BookOpen, Some("Skill"), [].as_slice()),
        Instructions::Rules { denied } => (SbIcon::ShieldCheck, None, denied.as_slice()),
    };
    let named = hostile::label(name);
    let shown: Vec<String> = (denied.iter().take(DENIED_SHOWN))
        .map(|denied| hostile::label(denied))
        .collect();
    let more = denied.len() - shown.len();
    let name = target("instructions", at, session);
    ringed(
        div()
            .id(("instructions", ix))
            .flex()
            .items_center()
            .gap(theme.spacing.md)
            .h(theme.sizes.thought_row)
            .rounded(theme.radii.control)
            .text_color(c.fg3)
            .text_spec(&theme.text.secondary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(|style| style.bg(c.s1)),
        focused,
        theme,
    )
    .on_click(on_toggle(ix, row, cx))
    .child(icon(glyph, theme.sizes.icon_sm, c.fg3))
    .children(lead.map(|lead| div().flex_none().child(lead)))
    .child(
        div()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .text_color(c.fg2)
            .child(named),
    )
    .when(!shown.is_empty(), |this| {
        this.child(div().flex_none().child("deny"))
            .children(
                (shown.into_iter())
                    .map(|denied| tag(denied, Tone::Neutral, true, theme).max_w(px(160.))),
            )
            .when(more > 0, |this| {
                this.child(div().flex_none().child(format!("+{more} more")))
            })
    })
    .child(chevron(open, theme))
    .automation_target(name)
}
