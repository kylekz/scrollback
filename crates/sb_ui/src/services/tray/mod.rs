//! The `tray` service (PLAN §5, DESIGN §4.15): scrollback's icon in Windows' notification area,
//! which keeps it syncing once its window is closed, and starting it with Windows. Lifted from
//! fc's (the owner's own, PLAN D15).
//!
//! The icon follows Settings (`on_close`) and what the sync service is doing, which its tooltip
//! says. What the icon and its menu ask for arrives as [`TrayCommand`]s, from whichever thread;
//! what concerns the window goes on to the shell as a [`TrayEvent`]. macOS keeps an app without
//! windows in the Dock itself, and has no such service. A scripted run has no icon and never
//! reaches the registry: a scenario or a test installs a stand-in for both
//! ([`TrayService::install_scripted`]).
//!
//! **Starting with Windows** is the registry's word, not Settings': Task Manager and Windows'
//! Settings change it too, so it is read again whenever Settings shows. It is offered in an
//! installed copy, whose program stays where it is through updates.

#[cfg(windows)]
mod startup;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use startup::forget as forget_startup;

use async_channel::Sender;
use gpui::{Context, Entity, EventEmitter, Subscription, Task};

use super::{
    ActiveServices as _, ArchiveState, LocationStatus, OnClose, Services, SettingsService,
    UpdatesService,
};
use crate::format;

/// What the icon, its menu or a second launch of scrollback asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// The icon, the menu's first entry, or scrollback started again.
    Open,
    SyncAll,
    Quit,
}

/// What the shell does for the tray.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    /// The window comes to the front.
    Open,
    /// Windows won't have the icon: a window that is put away has nothing to come back by.
    NoIcon,
    Quit,
}

/// The icon's tooltip, and whether its Sync all can be chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayLook {
    pub tooltip: String,
    pub syncing: bool,
}

/// Where the icon is.
enum Place {
    /// Nowhere: this platform has no tray, or a scripted run installed no stand-in.
    Nowhere,
    #[cfg(windows)]
    Windows(Sender<Option<TrayLook>>),
    /// The stand-in: the icon is only told of.
    Scripted,
}

pub struct TrayService {
    settings: Entity<SettingsService>,
    updates: Entity<UpdatesService>,
    place: Place,
    /// What the tray was last told: the icon's look, or no icon.
    wanted: Option<Option<TrayLook>>,
    /// The icon is up, as far as Windows says.
    icon: bool,
    /// Whether scrollback starts with Windows; `None` where that isn't offered.
    starts_with_windows: Option<bool>,
    /// Why the last change to it could not be made.
    startup_failure: Option<String>,
    commands: Sender<TrayCommand>,
    /// What it hears from the services over the archive open now.
    attached: Vec<Subscription>,
    _commands: Task<()>,
    _subscriptions: [Subscription; 3],
}

impl EventEmitter<TrayEvent> for TrayService {}

impl TrayService {
    /// `enabled`: the app may put its icon in the tray, where there is one. `installed`: it is
    /// an installed copy.
    pub fn new(
        settings: &Entity<SettingsService>,
        updates: &Entity<UpdatesService>,
        enabled: bool,
        installed: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let (commands, received) = async_channel::unbounded();
        let run = cx.spawn(async move |this, cx| {
            while let Ok(command) = received.recv().await {
                if this.update(cx, |this, cx| this.run(command, cx)).is_err() {
                    break;
                }
            }
        });
        #[cfg(windows)]
        let (place, starts_with_windows) = match enabled {
            true => (
                Place::Windows(windows::start(commands.clone(), cx)),
                installed.then(startup::is_on),
            ),
            false => (Place::Nowhere, None),
        };
        #[cfg(not(windows))]
        let (place, starts_with_windows) = {
            let _ = (enabled, installed);
            (Place::Nowhere, None)
        };
        Self {
            settings: settings.clone(),
            updates: updates.clone(),
            place,
            wanted: None,
            icon: false,
            starts_with_windows,
            startup_failure: None,
            commands,
            attached: Vec::new(),
            _commands: run,
            _subscriptions: [
                cx.observe(settings, |this, settings, cx| {
                    if settings.read(cx).is_shown() {
                        this.read_startup(cx);
                    }
                    this.follow(cx);
                }),
                cx.observe(updates, |this, _, cx| this.follow(cx)),
                // The services over the archive, now and after the app moves onto another.
                cx.observe_global::<Services>(|this, cx| {
                    let services = cx.services();
                    let (archive, sync) = (services.archive.clone(), services.sync.clone());
                    this.attached = vec![
                        cx.observe(&archive, |this, _, cx| this.follow(cx)),
                        cx.observe(&sync, |this, _, cx| this.follow(cx)),
                    ];
                    this.follow(cx);
                }),
            ],
        }
    }

    /// Where a thread outside gpui sends what it was asked (a second launch, `scrollback`'s
    /// `instance`).
    pub fn commands(&self) -> Sender<TrayCommand> {
        self.commands.clone()
    }

    /// The platform has a tray: Settings shows its rows.
    pub fn is_available(&self) -> bool {
        !matches!(self.place, Place::Nowhere)
    }

    /// The icon is up: closing the window leaves scrollback running, with it to come back by.
    pub fn keeps_running(&self) -> bool {
        self.icon
    }

    /// The icon as it is now, when there is one.
    pub fn look(&self) -> Option<&TrayLook> {
        self.wanted
            .as_ref()
            .filter(|_| self.icon)
            .and_then(Option::as_ref)
    }

    /// Whether scrollback starts with Windows; `None` where that isn't offered.
    pub fn starts_with_windows(&self) -> Option<bool> {
        self.starts_with_windows
    }

    /// Why the last change to starting with Windows could not be made.
    pub fn startup_failure(&self) -> Option<&str> {
        self.startup_failure.as_deref()
    }

    /// Starts scrollback in the tray when the person signs in to Windows, or no longer.
    pub fn set_starts_with_windows(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.starts_with_windows.is_none_or(|now| now == on) {
            return;
        }
        match &self.place {
            Place::Nowhere => return,
            #[cfg(windows)]
            Place::Windows(_) => {
                self.startup_failure = startup::set(on)
                    .inspect_err(|error| log::error!("starting with Windows: {error}"))
                    .err()
                    .map(|error| error.to_string());
                self.read_startup(cx);
            }
            Place::Scripted => self.starts_with_windows = Some(on),
        }
        cx.notify();
    }

    /// What the registry says now, where starting with Windows is offered.
    fn read_startup(&mut self, cx: &mut Context<Self>) {
        #[cfg(windows)]
        if matches!(self.place, Place::Windows(_)) && self.starts_with_windows.is_some() {
            let now = Some(startup::is_on());
            if self.starts_with_windows != now {
                self.starts_with_windows = now;
                cx.notify();
            }
        }
        #[cfg(not(windows))]
        let _ = cx;
    }

    /// The stand-in for Windows' tray, in an installed copy that doesn't start with Windows.
    pub fn install_scripted(&mut self, cx: &mut Context<Self>) {
        self.place = Place::Scripted;
        self.starts_with_windows = Some(false);
        self.wanted = None;
        self.follow(cx);
        cx.notify();
    }

    /// Does what the tray was asked for.
    pub fn run(&mut self, command: TrayCommand, cx: &mut Context<Self>) {
        log::info!("tray: {command:?}");
        match command {
            TrayCommand::Open => cx.emit(TrayEvent::Open),
            TrayCommand::SyncAll => {
                let sync = cx.services().sync.clone();
                sync.update(cx, |sync, cx| sync.sync_all(cx));
            }
            TrayCommand::Quit => cx.emit(TrayEvent::Quit),
        }
    }

    /// Settings, the archive or the syncs changed: the tray follows.
    fn follow(&mut self, cx: &mut Context<Self>) {
        if !self.is_available() || cx.try_global::<Services>().is_none() {
            return;
        }
        let keep = self.settings.read(cx).settings().on_close == OnClose::Tray;
        let wanted = keep.then(|| self.look_now(cx));
        if self.wanted.as_ref() == Some(&wanted) {
            return;
        }
        self.wanted = Some(wanted.clone());
        match &self.place {
            Place::Nowhere => {}
            #[cfg(windows)]
            Place::Windows(tray) => {
                // Its task lasts as long as this service.
                tray.try_send(wanted).ok();
            }
            Place::Scripted => self.landed(wanted.is_some(), cx),
        }
    }

    fn look_now(&self, cx: &Context<Self>) -> TrayLook {
        let services = cx.services();
        let sync = services.sync.read(cx);
        let now = format::now();
        let locations = sync.locations().unwrap_or_default();
        let doing = if matches!(services.archive.read(cx).state(), ArchiveState::Failed(_)) {
            Doing::NoArchive
        } else if sync.is_syncing() {
            Doing::Syncing
        } else {
            let troubled = locations
                .iter()
                .filter(|it| {
                    matches!(sync.status(it), LocationStatus::Failed(_))
                        || sync.stale(it, now).is_some()
                })
                .count();
            match troubled {
                0 => locations
                    .iter()
                    .filter_map(|it| it.last_success)
                    .max()
                    .map_or(Doing::Nothing, Doing::Synced),
                troubled => Doing::Troubled(troubled),
            }
        };
        TrayLook {
            tooltip: tooltip(doing, self.updates.read(cx).ready().is_some(), now),
            syncing: sync.is_syncing(),
        }
    }

    /// How the tray took what it was told.
    fn landed(&mut self, icon: bool, cx: &mut Context<Self>) {
        if self.icon != icon {
            self.icon = icon;
            cx.notify();
        }
        if !icon && matches!(self.wanted, Some(Some(_))) {
            cx.emit(TrayEvent::NoIcon);
        }
    }
}

/// What the tooltip says scrollback is doing.
enum Doing {
    Nothing,
    /// The archive can't be opened.
    NoArchive,
    Syncing,
    /// So many locations' last sync failed, or is too long ago.
    Troubled(usize),
    /// The last good sync, in Unix milliseconds.
    Synced(i64),
}

/// `scrollback`, then what it is doing: `scrollback · synced 14:05`, `scrollback · syncing`,
/// `scrollback · 2 locations need a look · an update is ready`.
fn tooltip(doing: Doing, update: bool, now: i64) -> String {
    let doing = match doing {
        Doing::Nothing => None,
        Doing::NoArchive => Some("the archive can't be opened".to_string()),
        Doing::Syncing => Some("syncing".to_string()),
        Doing::Troubled(1) => Some("1 location needs a look".to_string()),
        Doing::Troubled(n) => Some(format!("{n} locations need a look")),
        Doing::Synced(at) if format::day(at, now) == format::day(now, now) => {
            Some(format!("synced {}", format::clock(at)))
        }
        Doing::Synced(at) => Some(format!("synced {}", format::day(at, now))),
    };
    ["scrollback".to_string()]
        .into_iter()
        .chain(doing)
        .chain(update.then(|| "an update is ready".to_string()))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn the_tooltip_says_what_scrollback_is_doing() {
        const DAY: i64 = 86_400_000;
        let now = 1_700_000_000_000;
        assert_eq!(tooltip(Doing::Nothing, false, now), "scrollback");
        assert_eq!(tooltip(Doing::Syncing, false, now), "scrollback · syncing");
        assert_eq!(
            tooltip(Doing::NoArchive, false, now),
            "scrollback · the archive can't be opened"
        );
        assert_eq!(
            tooltip(Doing::Troubled(1), false, now),
            "scrollback · 1 location needs a look"
        );
        assert_eq!(
            tooltip(Doing::Troubled(2), true, now),
            "scrollback · 2 locations need a look · an update is ready"
        );
        assert_eq!(
            tooltip(Doing::Synced(now), false, now),
            format!("scrollback · synced {}", format::clock(now))
        );
        assert_eq!(
            tooltip(Doing::Synced(now - 3 * DAY), false, now),
            format!("scrollback · synced {}", format::day(now - 3 * DAY, now))
        );
    }
}
