//! Exporting sessions and the command that continues one (PLAN §4.6, DESIGN §4.5): the folder
//! picked, the export in a background job, and the toasts that say what came of it. Neither
//! changes the archive, so neither waits in the queue of the owner's changes.

use std::path::{Path, PathBuf};

use gpui::{AppContext as _, Context};
use sb_core::archive::{ExportError, Exported, Resumable, Resume, RunAt};
use sb_core::catalogue::Session;
use sb_core::location::LocationId;
use sb_core::provider::Provider;

use super::{LibraryService, Toast, UNTITLED, toast_title};
use crate::services::ActiveServices as _;
use crate::{format, system};

/// What the folder picker's button reads.
const EXPORT_HERE: &str = "Export here";

/// What a toast of an export has beside its text: where to look, and for one session how to go
/// on with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Export {
    /// What is shown in the file manager: the session's folder, or for several the one picked.
    pub folder: PathBuf,
    pub resume: Option<Resume>,
}

/// What exporting some sessions came to.
#[derive(Default)]
struct Outcome {
    exported: Vec<Exported>,
    failed: usize,
    /// Why the first that failed did.
    why: Option<String>,
}

/// The name of the folder a session is exported into: its day and its title.
fn folder_name(session: &Session) -> String {
    let title = session.title.as_deref().unwrap_or(UNTITLED);
    match session.ended.or(session.started).and_then(format::iso_day) {
        Some(day) => format!("{day} {title}"),
        None => title.to_string(),
    }
}

fn provider_of<'a>(
    session: &Session,
    providers: &'a [Box<dyn Provider>],
) -> Option<&'a dyn Provider> {
    providers
        .iter()
        .find(|provider| provider.id().as_str() == session.id.provider)
        .map(Box::as_ref)
}

impl LibraryService {
    /// Asks for a folder and writes the files of `sessions` there, each session's in a folder
    /// of its own.
    pub fn export(&mut self, sessions: Vec<Session>, cx: &mut Context<Self>) {
        if sessions.is_empty() {
            return;
        }
        let picked = system::pick_folder(EXPORT_HERE, cx);
        cx.spawn(async move |this, cx| {
            let into = match picked.await {
                Ok(Some(into)) => into,
                Ok(None) => return,
                Err(error) => {
                    log::warn!("the folder picker failed: {error:#}");
                    return;
                }
            };
            this.update(cx, |this, cx| this.export_into(sessions, into, cx))
                .ok();
        })
        .detach();
    }

    fn export_into(&mut self, sessions: Vec<Session>, into: PathBuf, cx: &mut Context<Self>) {
        let Some(archive) = self.archive.read(cx).archive().cloned() else {
            return;
        };
        let providers = cx.services().providers.clone();
        /* It says so until it is done: several large sessions take a while. */
        self.show_toast(
            Toast::said(match sessions.len() {
                1 => format!("Exporting “{}”…", toast_title(&sessions[0])),
                n => format!("Exporting {}…", format::plural(n, "session")),
            }),
            cx,
        );
        self.toast_timer = None;
        let job = cx.background_spawn({
            let (sessions, into) = (sessions.clone(), into.clone());
            async move {
                let mut outcome = Outcome::default();
                for session in &sessions {
                    let exported = match provider_of(session, &providers) {
                        Some(provider) => {
                            archive.export(provider, session, &folder_name(session), &into)
                        }
                        None => Err(ExportError::Nothing),
                    };
                    match exported {
                        Ok(exported) => outcome.exported.push(exported),
                        Err(error) => {
                            log::warn!("a session wasn't exported: {error}");
                            outcome.failed += 1;
                            outcome.why.get_or_insert_with(|| error.to_string());
                        }
                    }
                }
                outcome
            }
        });
        self.exporting += 1;
        cx.spawn(async move |this, cx| {
            let outcome = job.await;
            this.update(cx, |this, cx| {
                this.exporting -= 1;
                let toast = exported_toast(&sessions, outcome, &into);
                this.show_toast(toast, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Puts the command that continues `session` where it ran on the clipboard, and says where
    /// to run it; or says why there is none.
    pub fn copy_resume(&mut self, session: Session, cx: &mut Context<Self>) {
        let Some(archive) = self.archive.read(cx).archive().cloned() else {
            return;
        };
        let providers = cx.services().providers.clone();
        let job = cx.background_spawn({
            let session = session.clone();
            async move {
                match provider_of(&session, &providers) {
                    Some(provider) => archive.resume(provider, &session),
                    None => Ok(Resumable::Never),
                }
            }
        });
        self.exporting += 1;
        cx.spawn(async move |this, cx| {
            let resumable = job.await;
            this.update(cx, |this, cx| {
                this.exporting -= 1;
                let title = super::refused_title(&session);
                let text = match resumable {
                    Ok(Resumable::With(resume)) => {
                        this.copy_command(&resume, cx);
                        return;
                    }
                    Ok(Resumable::Gone) => format!(
                        "“{title}” is gone from {}. Export it, and continue the export.",
                        this.location_name(&session.id.location, cx)
                    ),
                    Ok(Resumable::Never) => {
                        format!("There is no command that continues “{title}”.")
                    }
                    Err(error) => {
                        log::warn!("how to continue a session couldn't be read: {error}");
                        format!("The command for “{title}” couldn't be read from the archive.")
                    }
                };
                this.show_toast(Toast::said(text), cx);
            })
            .ok();
        })
        .detach();
    }

    /// Copies `resume`'s command, and says where to run it.
    pub fn copy_command(&mut self, resume: &Resume, cx: &mut Context<Self>) {
        system::copy_text(resume.command.clone(), cx);
        let place = match &resume.at {
            RunAt::Here => "in a terminal on this computer".to_string(),
            RunAt::Location(id) => {
                format!("in a terminal on {}", self.location_name(id, cx))
            }
            RunAt::Elsewhere(Some(host)) => {
                format!("in a terminal on {}", crate::hostile::label(host))
            }
            RunAt::Elsewhere(None) => "on the machine the session ran on".to_string(),
        };
        self.show_toast(Toast::said(format!("Command copied. Run it {place}.")), cx);
    }

    fn location_name(&self, id: &LocationId, cx: &Context<Self>) -> String {
        cx.services().sync.read(cx).location(id).map_or_else(
            || "the machine it ran on".to_string(),
            |location| crate::components::middle_cut(&location.name, super::REFUSAL_TITLE),
        )
    }
}

/// What the toast says once `sessions` were exported into `into`.
fn exported_toast(sessions: &[Session], mut outcome: Outcome, into: &Path) -> Toast {
    let why = outcome.why.take().unwrap_or_default();
    if outcome.exported.is_empty() {
        return Toast::said(match sessions {
            [session] => format!(
                "“{}” wasn't exported: {why}.",
                super::refused_title(session)
            ),
            _ => format!("None of them was exported: {why}."),
        });
    }
    let files = outcome.exported.iter().map(|it| it.files).sum();
    let bytes = outcome.exported.iter().map(|it| it.bytes).sum();
    let held = format!("{}, {}", format::plural(files, "file"), format::size(bytes));
    let only = (sessions.len() == 1).then(|| outcome.exported.remove(0));
    Toast {
        text: match (sessions, outcome.failed) {
            ([session], _) => format!("Exported “{}” · {held}", toast_title(session)),
            (_, 0) => format!(
                "Exported {} · {held}",
                format::plural(sessions.len(), "session")
            ),
            (_, failed) => format!(
                "Exported {} · {held}. {} couldn't be: {why}.",
                format::plural(sessions.len() - failed, "session"),
                format::count(failed as u64),
            ),
        },
        export: Some(match only {
            Some(exported) => Export {
                folder: exported.folder,
                resume: exported.resume,
            },
            None => Export {
                folder: into.to_path_buf(),
                resume: None,
            },
        }),
        ..Toast::default()
    }
}
