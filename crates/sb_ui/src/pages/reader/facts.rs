//! The facts margin (DESIGN §4.2.8): the session's facts, its turns, its calls by kind; and the
//! History popover of a file's versions (DESIGN §4.3), from the facts' Version row or a call
//! body's footer.
//!
//! The turns are a `uniform_list`, so a session of thousands of turns costs what the rows in
//! view do; the list keeps the current turn (the one at the top of the column) in view.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, AnyView, App, ClickEvent, Context, Div, InteractiveElement as _, IntoElement,
    ListOffset, ParentElement as _, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_component::tooltip::Tooltip;
use sb_core::catalogue::{Compared, Held, History, Origin, Reason, Session, SessionId};
use sb_core::location::LocationId;
use sb_core::transcript::ToolKind;

use super::ReaderView;
use super::calls::kind_icon;
use super::rows::RowKind;
use crate::agents;
use crate::automation::AutomationTargetExt as _;
use crate::components::{
    ButtonKind, Place, Tone, button, copy_tag, fit_path, icon, icon_button, low_chip, middle_cut,
    overline, tab_stop, text_width, warn_chip, whole_tooltip,
};
use crate::format;
use crate::hostile;
use crate::icons::SbIcon;
use crate::services::ActiveServices as _;
use crate::services::reader::OpenSession;
use crate::theme::{ActiveTheme as _, SbTheme, StyledText as _};

/// The facts margin's width (DESIGN §1.4) and the History popover's.
pub const FACTS_WIDTH: f32 = 268.;
pub const HISTORY_WIDTH: f32 = 440.;
/// How many versions History lays out at first, and more each time more are asked for: a
/// file's versions are as many as its syncs that rewrote it.
pub const HISTORY_SHOWN: usize = 50;
/// A turn's row in the facts.
const TURN_ROW: f32 = 22.;
/// The fewest turns the facts show, however short the window: past them the margin scrolls.
const MIN_TURNS: usize = 4;
/// The margin's padding either side.
const FACTS_PADDING: f32 = 16.;
/// How many models the facts list one a line, and how many their tooltip lists, before they
/// say how many more there are: a hostile transcript can name any number.
const MODELS_SHOWN: usize = 6;
const MODELS_LISTED: usize = 40;
/// How long "Copied" shows over a fact copied.
const COPIED_FOR: Duration = Duration::from_millis(1500);

/// The kinds of call the facts count, each under one label (DESIGN §4.2.8 "Calls").
const CALL_KINDS: &[(&str, &[ToolKind])] = &[
    ("Shell", &[ToolKind::Shell]),
    ("Read", &[ToolKind::Read]),
    ("Search", &[ToolKind::ContentSearch, ToolKind::FileSearch]),
    ("Edit / Write", &[ToolKind::Edit, ToolKind::Write]),
    ("Agents", &[ToolKind::Subagent]),
    ("Todos", &[ToolKind::Todos]),
    ("Web", &[ToolKind::WebSearch, ToolKind::WebFetch]),
    ("Skills", &[ToolKind::Skill]),
    ("MCP", &[ToolKind::Mcp]),
    ("Other", &[ToolKind::Other]),
];

/// Whose History is open: the file's key, and whether it is the session's own transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryOf {
    pub key: Arc<str>,
    pub history: Arc<History>,
    pub main: bool,
}

/// A fact of the session (DESIGN §4.2.8): its label, and under it its value across the margin.
fn fact(label: &'static str, value: impl IntoElement, theme: &SbTheme) -> Div {
    noted_fact(label, None, value, theme)
}

/// [`fact`], with `note` at the right of its label's line.
fn noted_fact(
    label: &'static str,
    note: Option<AnyElement>,
    value: impl IntoElement,
    theme: &SbTheme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .flex()
                .justify_between()
                .text_color(theme.colors.fg3)
                .text_spec(&theme.text.overline)
                .child(label)
                .children(note),
        )
        .child(
            div()
                .text_color(theme.colors.fg2)
                .text_spec(&theme.text.secondary)
                .child(value),
        )
}

/// One line of a fact's value: never wrapped, and cut in its middle where it doesn't fit.
fn line(text: impl IntoElement) -> Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis_middle()
        .child(text)
}

/**
 * The tooltip over "and n more" models: the open session's models, one a line, at most
 * [`MODELS_LISTED`] and then how many more. Read when it shows.
 */
fn models_tooltip(window: &mut Window, cx: &mut App) -> AnyView {
    let listed = cx
        .services()
        .library
        .read(cx)
        .open_session()
        .map(|session| {
            let provider = &session.id.provider;
            let mut lines: Vec<String> = session
                .models
                .iter()
                .take(MODELS_LISTED)
                .map(|model| hostile::label(&agents::model_name(provider, model, cx)))
                .collect();
            let more = session.models.len().saturating_sub(MODELS_LISTED);
            if more > 0 {
                lines.push(format!("\u{2026} {} more", format::count(more as u64)));
            }
            lines.join("\n")
        })
        .unwrap_or_default();
    let listed = SharedString::from(listed);
    Tooltip::element(move |_, _| {
        div()
            .child(listed.clone())
            .debug_selector(|| "facts-models-all".into())
    })
    .build(window, cx)
}

/// The facts that copy their value on a click (DESIGN §4.2.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Copyable {
    Path,
    Branch,
}

impl Copyable {
    fn name(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Branch => "branch",
        }
    }

    fn of(self, session: &Session) -> Option<&str> {
        match self {
            Self::Path => session.project_path.as_deref(),
            Self::Branch => session.branch.as_deref(),
        }
    }

    /// What it reads `f` of in the session open now, when it has one.
    fn read<T>(self, cx: &App, f: impl FnOnce(&str) -> T) -> Option<T> {
        cx.services()
            .library
            .read(cx)
            .open_session()
            .and_then(|session| self.of(session))
            .map(f)
    }
}

impl ReaderView {
    /**
     * A value that may be long, a path or a branch, on one line in mono after `glyph`: cut to
     * the margin's width, keeping its last folder ([`fit_path`]); whole in a tooltip on hover;
     * copied as it reads ([`hostile::one_line`]) by a click, or by `Enter` once `Tab` is on it.
     * What it draws is bounded however long `value` is: the tooltip and Copy read the value
     * only when they are asked for.
     */
    fn copyable(
        &self,
        which: Copyable,
        value: &str,
        glyph: Option<SbIcon>,
        theme: &SbTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let c = &theme.colors;
        let mut room = px(FACTS_WIDTH - 1. - 2. * FACTS_PADDING - 2.);
        if glyph.is_some() {
            room -= theme.sizes.icon_xs + theme.spacing.xs;
        }
        let shown = fit_path(
            &hostile::label(&middle_cut(value, hostile::LABEL_CHARS)),
            room,
            |text| text_width(text, &theme.text.path_fact, window),
        );
        let name = which.name();
        let value = tab_stop(
            div()
                .id(SharedString::from(format!("facts-{name}")))
                .debug_selector(move || format!("facts-{name}"))
                .role(Role::Button)
                .aria_label(format!("Copy the {name}"))
                .flex()
                .items_center()
                .gap(theme.spacing.xs)
                .rounded(theme.radii.small)
                .border_1()
                .border_color(gpui::transparent_black())
                .cursor_pointer(),
            theme,
        )
        .children(glyph.map(|glyph| icon(glyph, theme.sizes.icon_xs, c.fg3)))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_spec(&theme.text.path_fact)
                .child(shown),
        )
        .tooltip(whole_tooltip(
            match which {
                Copyable::Path => "facts-path-whole",
                Copyable::Branch => "facts-branch-whole",
            },
            move |cx| which.read(cx, hostile::whole),
        ))
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            if let Some(text) = which.read(cx, hostile::one_line) {
                crate::system::copy_text(text, cx);
                this.copied(which, cx);
            }
        }))
        .automation_target_with(move || format!("reader/facts/{name}/value").into());
        let copied = (self.facts_copied == Some(which)).then(|| {
            div()
                .debug_selector(|| "facts-copied".into())
                .text_color(c.accent_text)
                .child("Copied")
                .automation_target_with(move || format!("reader/facts/{name}/copied").into())
        });
        noted_fact(
            match which {
                Copyable::Path => "Path",
                Copyable::Branch => "Branch",
            },
            copied,
            value,
            theme,
        )
        .automation_target_with(move || format!("reader/facts/{name}").into())
    }

    /// Says "Copied" over the fact `which` for a moment (DESIGN §4.2.8).
    fn copied(&mut self, which: Copyable, cx: &mut Context<Self>) {
        self.facts_copied = Some(which);
        cx.notify();
        self.facts_copied_shown = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            this.update(cx, |this, cx| {
                this.facts_copied = None;
                cx.notify();
            })
            .ok();
        });
    }
}

/// The number of the version with id `id` in `history`.
pub fn number(history: &History, id: i64) -> Option<u32> {
    history
        .versions
        .iter()
        .find(|(version, _)| version.id == id)
        .map(|(version, _)| version.number)
}

impl ReaderView {
    /// The turn of the session's own conversation at the top of the column.
    pub(super) fn current_turn(&self, open: &OpenSession) -> Option<usize> {
        let main = open.main()?;
        let top = self.list.logical_scroll_top().item_ix;
        let block = self.rows[..=top.min(self.rows.len().checked_sub(1)?)]
            .iter()
            .rev()
            .find_map(|row| row.block().filter(|at| at.conversation == main.item))?;
        let turn = (*open.margin().turn_of.get(block.block.0)?)?;
        usize::try_from(turn).ok()
    }

    /// Scrolls the column to the turn `turn`'s first row.
    pub(super) fn go_to_turn(&mut self, turn: usize, cx: &mut Context<Self>) {
        let reader = cx.services().reader.read(cx);
        let Some(first) = reader
            .open_session()
            .and_then(|open| open.main())
            .and_then(|main| Some((main.item.clone(), *main.turns().get(turn)?.blocks.first()?)))
        else {
            return;
        };
        let Some(row) = self.rows.iter().position(|row| {
            !matches!(row.kind, RowKind::Turn(_))
                && row
                    .block()
                    .is_some_and(|at| at.conversation == first.0 && at.block == first.1)
        }) else {
            return;
        };
        self.list.set_follow_mode(gpui::FollowMode::Normal);
        self.list.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: px(0.),
        });
        if self.rows[row].is_focusable() {
            self.focused = Some((row, self.rows[row].clone()));
        }
        cx.notify();
    }

    /// The facts margin (DESIGN §4.2.8): Session, Turns, Calls.
    pub(super) fn render_facts(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.sb_theme().clone();
        let c = &theme.colors;
        let services = cx.services();
        let (library, reader, sync) = (
            services.library.read(cx),
            services.reader.read(cx),
            services.sync.read(cx),
        );
        let (Some(session), Some(open)) = (library.open_session(), reader.open_session()) else {
            return div().into_any_element();
        };
        let provider = session.id.provider.clone();
        let location = Place::of(session, |id| sync.location(id)).map(|it| it.tag(false, &theme));
        let now = format::now();
        let mut facts: Vec<AnyElement> = Vec::new();
        facts.extend(location.map(|tag| {
            fact(
                "From",
                div()
                    .flex()
                    .child(tag.flex_shrink(1.).min_w_0().text_ellipsis_middle()),
                &theme,
            )
            .into_any_element()
        }));
        /* Its copies kept elsewhere, or the original it is a copy of (DESIGN §4.2.8): each a
        fact of lines, none of them wrapped. */
        let kept = |id: &LocationId| {
            sync.location(id).map_or_else(
                || "another location".to_string(),
                |it| hostile::label(&it.name),
            )
        };
        let tag_line = |label: &str| {
            div()
                .flex()
                .child(copy_tag(label, false, &theme).flex_shrink(1.).min_w_0())
        };
        /* A link the keyboard reaches with Tab, as every control is (DESIGN §4.1). */
        let read = |label: &'static str, id: SessionId, target: String| {
            tab_stop(
                div()
                    .id(SharedString::from(target.clone()))
                    .flex()
                    .items_center()
                    .gap(theme.spacing.xs)
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .rounded(theme.radii.small)
                    .text_color(c.accent_text)
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        let library = cx.services().library.clone();
                        library.update(cx, |library, cx| library.open_kin(id.clone(), cx));
                    })),
                &theme,
            )
            .child(icon(SbIcon::Copy, theme.sizes.icon_xs, c.accent_text))
            .child(line(label))
            .automation_target(target)
        };
        match &session.copy {
            Some(copy) => {
                let original = (open.kin().iter()).find(|kin| kin.copy.is_none());
                facts.push(
                    fact(
                        "Copy",
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(tag_line(&copy.label))
                            .child(line(format!("Kept on {}.", kept(&session.id.location))))
                            .child(line(match &copy.origin {
                                Origin::Unsaid(words) => hostile::label(words),
                                /* The provider's words before the machine's name. */
                                Origin::Host { ran_on, host } => {
                                    format!("{} {}.", hostile::label(ran_on), hostile::label(host))
                                }
                                Origin::Location { ran_on, location } => {
                                    format!("{} {}.", hostile::label(ran_on), kept(location))
                                }
                            }))
                            .children(original.map(|original| {
                                read(
                                    "Read the original",
                                    original.id.clone(),
                                    "reader/facts/original".to_string(),
                                )
                            })),
                        &theme,
                    )
                    .automation_target("reader/facts/copy"),
                );
            }
            None => {
                for (at, (kin, copy)) in (open.kin().iter())
                    .filter_map(|kin| Some((kin, kin.copy.as_ref()?)))
                    .enumerate()
                {
                    let (said, flagged) = match kin.compared {
                        Compared::Same => ("the same as the original", false),
                        Compared::Shorter => ("behind the original", false),
                        Compared::Longer => ("longer than the original", true),
                        Compared::Differs => ("differs from the original", true),
                    };
                    facts.push(
                        fact(
                            "Copy",
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(tag_line(&copy.label))
                                .child(line(format!("Kept on {}.", kept(&kin.id.location))))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(theme.spacing.xs)
                                        .text_color(if flagged { c.yellow } else { c.fg3 })
                                        .when(flagged, |this| {
                                            this.child(icon(
                                                SbIcon::TriangleAlert,
                                                theme.sizes.icon_xs,
                                                c.yellow,
                                            ))
                                        })
                                        .child(line(said).flex_1()),
                                )
                                .when(flagged, |this| {
                                    this.child(read(
                                        "Read the copy",
                                        kin.id.clone(),
                                        format!("reader/facts/read-copy/{at}"),
                                    ))
                                }),
                            &theme,
                        )
                        .automation_target(format!("reader/facts/copy/{at}")),
                    );
                }
            }
        }
        for (which, glyph) in [
            (Copyable::Path, None),
            (Copyable::Branch, Some(SbIcon::GitBranch)),
        ] {
            if let Some(value) = which.of(session) {
                facts.push(self.copyable(which, value, glyph, &theme, window, cx));
            }
        }
        if library.agents() > 1 {
            facts.push(
                fact(
                    "Agent",
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.spacing.xs)
                        .child(agents::mark(&provider, theme.sizes.icon_xs, cx))
                        .child(line(agents::name(&provider, cx)).flex_1()),
                    &theme,
                )
                .into_any_element(),
            );
        }
        if !session.models.is_empty() {
            /* The first few, one a line, then how many more, all of them listed on hover. */
            let models: Vec<Div> = session
                .models
                .iter()
                .take(MODELS_SHOWN)
                .map(|model| {
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.spacing.xs)
                        .child(agents::mark(&provider, theme.sizes.icon_xs, cx))
                        .child(
                            line(hostile::label(&agents::model_name(&provider, model, cx)))
                                .flex_1(),
                        )
                })
                .collect();
            let more = session.models.len().saturating_sub(MODELS_SHOWN);
            facts.push(
                fact(
                    "Models",
                    div()
                        .flex()
                        .flex_col()
                        .debug_selector(|| "facts-models".into())
                        .children(models)
                        .when(more > 0, |this| {
                            this.child(
                                div()
                                    .id("facts-models-more")
                                    .debug_selector(|| "facts-models-more".into())
                                    .text_color(c.fg3)
                                    .child(format!("and {} more", format::count(more as u64)))
                                    .tooltip(models_tooltip),
                            )
                        }),
                    &theme,
                )
                .automation_target("reader/facts/models"),
            );
        }
        if let Some(started) = session.started {
            let mut time = format::clock(started);
            if let Some(ended) = session.ended {
                time.push_str(&format!(" · {}", format::duration(ended - started)));
            }
            facts.push(
                fact(
                    "When",
                    div()
                        .text_spec(&theme.text.number)
                        .child(
                            line(format::day(started, now)).debug_selector(|| "facts-day".into()),
                        )
                        .child(line(time).debug_selector(|| "facts-time".into())),
                    &theme,
                )
                .automation_target("reader/facts/when"),
            );
        }
        let tokens = session.all.tokens;
        if tokens.input + tokens.output > 0 {
            facts.push(
                fact(
                    "Tokens",
                    line(format!(
                        "{} in · {} out",
                        format::tokens(tokens.input + tokens.cache_read + tokens.cache_write),
                        format::tokens(tokens.output)
                    ))
                    .text_spec(&theme.text.number)
                    .debug_selector(|| "facts-tokens".into()),
                    &theme,
                )
                .automation_target("reader/facts/tokens"),
            );
        }
        if let (Some(history), Some(key)) = (open.history(), open.main_key()) {
            let viewing = open
                .viewing()
                .filter(|(viewed, _)| viewed == key)
                .map(|(_, version)| *version);
            let read = number(history, viewing.unwrap_or(history.reading)).unwrap_or(0);
            let of = history.versions.len();
            let older = viewing.is_some();
            let opened = HistoryOf {
                key: key.clone(),
                history: history.clone(),
                main: true,
            };
            facts.push(
                fact(
                    "Version",
                    /* History goes under the number when both don't fit ("v2 of 4 · older"). */
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(theme.spacing.md)
                        .child(
                            line(if older {
                                format!("v{read} of {of} · older")
                            } else {
                                format!("v{read} of {of}")
                            })
                            .text_color(if older {
                                c.yellow
                            } else {
                                c.fg2
                            }),
                        )
                        .child(
                            div()
                                .id("facts-history")
                                .flex()
                                .items_center()
                                .gap(theme.spacing.xs)
                                .whitespace_nowrap()
                                .text_color(c.accent_text)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.history = Some(opened.clone());
                                    this.history_shown = HISTORY_SHOWN;
                                    cx.notify();
                                }))
                                .child(icon(SbIcon::History, theme.sizes.icon_xs, c.accent_text))
                                .child("History")
                                .automation_target("reader/facts/history"),
                        ),
                    &theme,
                )
                .automation_target("reader/facts/version"),
            );
        }
        if let Some(gone) = open.gone() {
            facts.push(
                fact(
                    "Source",
                    line(format!("gone since {}", format::day(gone.since, now))),
                    &theme,
                )
                .automation_target("reader/facts/source"),
            );
        }

        /* Turns: each prompt's time and start, labelled as the session was parsed. */
        let turns = open.margin().turns.clone();
        let current = self.current_turn(open);
        if current != self.facts_turn {
            self.facts_turn = current;
            if let Some(current) = current {
                self.turns_scroll
                    .scroll_to_item(current, gpui::ScrollStrategy::Nearest);
            }
        }
        let finding = self
            .find
            .as_ref()
            .filter(|find| find.is_active() && find.findings.is_some());
        let found: Arc<BTreeMap<usize, usize>> =
            finding.map(|find| find.turns.clone()).unwrap_or_default();
        let matches_in = finding
            .and_then(|find| find.findings.as_ref())
            .map(|findings| {
                let count = findings.matches.len();
                format!(
                    "{}{} {} in {}",
                    format::count(count as u64),
                    if findings.capped { "+" } else { "" },
                    if count == 1 { "match" } else { "matches" },
                    format::count(found.len() as u64)
                )
            });
        let numbered = turns.len() > 9;
        let count = turns.len();
        let turn_list = uniform_list("facts-turns", count, {
            let turns = turns.clone();
            let found = found.clone();
            let theme = theme.clone();
            cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                let c = &theme.colors;
                range
                    .map(|index| {
                        let (at, said) = &turns[index];
                        let on = current == Some(index);
                        div()
                            .id(("facts-turn", index))
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(TURN_ROW))
                            .px(px(6.))
                            .rounded(theme.radii.control)
                            .text_spec(&theme.text.secondary)
                            .cursor_pointer()
                            .when(on, |this| this.bg(c.s3))
                            .hover(|style| style.bg(c.s2))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.go_to_turn(index, cx)
                            }))
                            .when(numbered, |this| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .w(px(22.))
                                        .flex()
                                        .justify_end()
                                        .text_color(if on { c.fg2 } else { c.fg3 })
                                        .text_spec(&theme.text.number)
                                        .child((index + 1).to_string()),
                                )
                            })
                            .children(at.map(|at| {
                                div()
                                    .flex_none()
                                    .text_color(if on { c.fg2 } else { c.fg3 })
                                    .text_spec(&theme.text.number)
                                    .child(format::clock(at))
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_color(if on { c.fg } else { c.fg2 })
                                    .child(said.clone()),
                            )
                            .children(found.get(&index).map(|count| {
                                warn_chip(format::count(*count as u64), &theme)
                                    .h(px(16.))
                                    .px(px(5.))
                            }))
                            .automation_target(format!("reader/facts/turn/{}", index + 1))
                    })
                    .collect()
            })
        })
        .track_scroll(&self.turns_scroll)
        .flex_1()
        .min_h(px(TURN_ROW * count.min(MIN_TURNS) as f32));

        /* Calls by kind, of the session's own conversation, counted as it was parsed. */
        let mut calls: BTreeMap<usize, usize> = BTreeMap::new();
        for (kind, count) in &open.margin().calls {
            if let Some(at) = CALL_KINDS
                .iter()
                .position(|(_, kinds)| kinds.contains(kind))
            {
                *calls.entry(at).or_default() += count;
            }
        }
        let calls: Vec<_> = calls
            .into_iter()
            .map(|(at, count)| {
                let (label, kinds) = CALL_KINDS[at];
                div()
                    .flex()
                    .items_center()
                    .gap(theme.spacing.md)
                    .text_color(c.fg2)
                    .text_spec(&theme.text.secondary)
                    .child(icon(kind_icon(kinds[0]), theme.sizes.icon_xs, c.fg3))
                    .child(label)
                    .child(
                        div()
                            .ml_auto()
                            .text_color(c.fg3)
                            .text_spec(&theme.text.count)
                            .child(format::count(count as u64)),
                    )
            })
            .collect();
        let hair = || div().flex_none().h(px(1.)).bg(c.line_subtle);
        /* In a short window the margin scrolls as a whole, the turns keeping a few rows. */
        div()
            .id("reader-facts")
            .flex()
            .flex_col()
            .gap(px(14.))
            .w(px(FACTS_WIDTH))
            .h_full()
            .pt(px(18.))
            .pb(px(12.))
            .pl(px(FACTS_PADDING))
            .pr(px(FACTS_PADDING))
            .bg(c.bg_panel)
            .border_l_1()
            .border_color(c.line_subtle)
            .overflow_x_hidden()
            .overflow_y_scroll()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(overline("Session", &theme))
                    .children(facts),
            )
            .child(hair())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(overline(
                        &format!("Turns · {}", format::count(count as u64)),
                        &theme,
                    ))
                    .children(matches_in.map(|said| {
                        div()
                            .ml_auto()
                            .text_color(c.fg3)
                            .text_spec(&theme.text.small)
                            .child(said)
                            .automation_target("reader/facts/matches")
                    })),
            )
            .child(turn_list)
            /* A session without calls has no Calls block. */
            .when(!calls.is_empty(), |this| {
                this.child(hair()).child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .debug_selector(|| "facts-calls".into())
                        .child(overline("Calls", &theme))
                        .children(calls),
                )
            })
            .automation_target("reader/facts")
    }

    /**
     * The History popover (DESIGN §4.3): a file's versions, newest first, each with its state
     * (held back, the reading copy, the one being read for a look) and what can be done with
     * it: Read vN, Make vN the reading copy.
     */
    pub(super) fn render_history(&self, of: &HistoryOf, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.sb_theme().clone();
        let c = &theme.colors;
        let reader = cx.services().reader.read(cx);
        let Some(open) = reader.open_session() else {
            return div().into_any_element();
        };
        let provider = agents::name(&open.id.provider, cx);
        let history = &of.history;
        let viewing = open
            .viewing()
            .filter(|(key, _)| *key == of.key)
            .map(|(_, version)| *version);
        let shown = viewing.unwrap_or(history.reading);
        let reading = number(history, history.reading).unwrap_or(0);
        let size = |length: u64| format::file_size(length);
        let copy_length = history
            .versions
            .iter()
            .find(|(version, _)| version.id == history.reading)
            .map_or(0, |(version, _)| version.length);
        let what = if of.main {
            "main transcript".to_string()
        } else {
            hostile::label(super::blocks::file_stem(&of.key))
        };
        let older = history.versions.len().saturating_sub(self.history_shown);
        let blocks = history.versions.iter().rev().take(self.history_shown).map(|(version, extended)| {
            let n = version.number;
            let is_reading = version.id == history.reading;
            let is_shown = version.id == shown && !is_reading;
            let held = version.held_back.filter(|_| !is_reading);
            let why = match version.reason {
                Reason::FirstSync => "First sync",
                Reason::Rewritten => "Source rewritten",
                Reason::Shrank => "Source shrank",
                Reason::Replaced => "Replaced at the source",
                Reason::Refetched => "Fetched again",
            };
            let mut said = format!("{why} · {}", size(version.length));
            if *extended > 0 {
                said.push_str(&format!(
                    " · extended by {}",
                    format::plural(*extended, "sync")
                ));
            }
            if is_reading && history.chosen {
                said.push_str(" · chosen by you");
            }
            if let Some(held) = held {
                said = match held {
                    Held::Shorter => format!(
                        "{why}: {}, down from {} in v{reading}. {provider} may have rewritten the \
                         file. v{reading} stays the reading copy until you choose.",
                        size(version.length),
                        size(copy_length)
                    ),
                    Held::ParsesWorse => format!(
                        "{why}: it reads worse than v{reading}, fewer of its records could be \
                         read. v{reading} stays the reading copy until you choose."
                    ),
                };
            }
            let key = of.key.clone();
            let (item, id, copy) = (history.item, version.id, history.reading);
            let read = button(
                SharedString::from(format!("history-read-{n}")),
                ButtonKind::Plain,
                true,
                true,
                &theme,
            )
            .on_click(cx.listener({
                let key = key.clone();
                move |this, _: &ClickEvent, _, cx| {
                    this.history = None;
                    let viewing = (id != copy).then(|| (key.clone(), id));
                    let reader = cx.services().reader.clone();
                    reader.update(cx, |reader, cx| reader.view_version(viewing, cx));
                }
            }))
            .child(icon(SbIcon::Eye, theme.sizes.icon_xs, c.fg2))
            .child(format!("Read v{n}"))
            .automation_target(format!("reader/history/read/{n}"));
            let make = button(
                SharedString::from(format!("history-make-{n}")),
                ButtonKind::Plain,
                true,
                true,
                &theme,
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.history = None;
                let reader = cx.services().reader.clone();
                reader.update(cx, |reader, cx| reader.make_reading_copy(item, id, cx));
            }))
            .child(format!("Make v{n} the reading copy"))
            .automation_target(format!("reader/history/make/{n}"));
            let (glyph, chip, fill) = if held.is_some() {
                (
                    Some(
                        icon(SbIcon::TriangleAlert, theme.sizes.icon_sm, c.yellow)
                            .into_any_element(),
                    ),
                    Some(low_chip("held back", Tone::Warn, &theme)),
                    Some(c.yellow_soft),
                )
            } else if is_reading {
                (
                    Some(
                        icon(SbIcon::Check, theme.sizes.icon_sm, c.accent_text).into_any_element(),
                    ),
                    Some(low_chip("reading copy", Tone::Accent, &theme)),
                    None,
                )
            } else if is_shown {
                (
                    Some(icon(SbIcon::Eye, theme.sizes.icon_sm, c.fg2).into_any_element()),
                    Some(low_chip("viewing", Tone::Neutral, &theme)),
                    Some(c.s3),
                )
            } else {
                (None, None, None)
            };
            let damaged = version.damaged;
            let actions: Vec<AnyElement> = if damaged {
                Vec::new()
            } else if held.is_some() {
                vec![read.into_any_element(), make.into_any_element()]
            } else if is_shown {
                vec![make.into_any_element()]
            } else if is_reading && viewing.is_none() {
                Vec::new()
            } else {
                vec![read.into_any_element()]
            };
            div()
                .flex()
                .items_start()
                .gap(px(10.))
                .p(theme.spacing.md)
                .rounded(theme.radii.row)
                .when_some(fill, |this, fill| this.bg(fill))
                .child(
                    div()
                        .flex_none()
                        .w(theme.sizes.icon_sm)
                        .pt(px(1.))
                        .children(glyph),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(theme.spacing.xs)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .child(format!("v{n}")),
                                )
                                .children(chip)
                                .when(damaged, |this| {
                                    this.child(low_chip("damaged", Tone::Bad, &theme))
                                })
                                .child(
                                    div()
                                        .ml_auto()
                                        .text_color(c.fg3)
                                        .text_spec(&theme.text.number)
                                        .child(format!(
                                            "{}, {}",
                                            format::day(version.started_at, format::now()),
                                            format::clock(version.started_at)
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .text_color(c.fg2)
                                .text_spec(&theme.text.secondary)
                                .child(said),
                        )
                        .when(!actions.is_empty(), |this| {
                            this.child(div().flex().gap(px(6.)).children(actions))
                        }),
                )
                .automation_target(format!("reader/history/v{n}"))
        });
        div()
            .id("history")
            .occlude()
            .w(px(HISTORY_WIDTH))
            .max_h(px(560.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .rounded(theme.radii.card)
            .border_1()
            .border_color(c.line)
            .bg(c.s2)
            .shadow(theme.shadows.pop.clone())
            .text_spec(&theme.text.row)
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme.spacing.xs)
                    .py(theme.spacing.md)
                    .px(px(14.))
                    .border_b_1()
                    .border_color(c.line_subtle)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.spacing.md)
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("History"),
                            )
                            .child(
                                div()
                                    .text_color(c.fg3)
                                    .text_spec(&theme.text.secondary)
                                    .child(format!(
                                        "{what} · {}",
                                        format::plural(history.versions.len(), "version")
                                    )),
                            )
                            .child(
                                icon_button(
                                    "history-close",
                                    theme.sizes.control_small_height,
                                    &theme,
                                )
                                .ml_auto()
                                .aria_label("Close history")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.history = None;
                                    cx.notify();
                                }))
                                .child(icon(SbIcon::X, theme.sizes.icon_sm, c.fg2))
                                .automation_target("reader/history/close"),
                            ),
                    )
                    .child(
                        div()
                            .text_color(c.fg3)
                            .text_spec(&theme.text.secondary)
                            .child(
                                "A sync never overwrites. Appends extend a version; any other \
                                 change to the source starts a new one.",
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .p(px(6.))
                    .children(blocks)
                    .when(older > 0, |this| {
                        this.child(
                            div()
                                .id("history-older")
                                .p(theme.spacing.md)
                                .text_color(c.accent_text)
                                .text_spec(&theme.text.secondary)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.history_shown += HISTORY_SHOWN;
                                    cx.notify();
                                }))
                                .child(format!(
                                    "{} older not shown · Show {} more",
                                    format::plural(older, "version"),
                                    format::count(older.min(HISTORY_SHOWN) as u64)
                                ))
                                .automation_target("reader/history/older"),
                        )
                    }),
            )
            .when(of.main, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.spacing.md)
                        .py(px(10.))
                        .px(px(14.))
                        .border_t_1()
                        .border_color(c.line_subtle)
                        .bg(c.s1)
                        .text_color(c.fg3)
                        .text_spec(&theme.text.secondary)
                        .child(icon(SbIcon::Info, theme.sizes.icon_sm, c.fg3))
                        .child(div().flex_1().min_w_0().child(
                            "Subagent transcripts and tool results have their own versions, \
                             listed with each call.",
                        )),
                )
            })
            .automation_target("reader/history")
            .into_any_element()
    }
}
