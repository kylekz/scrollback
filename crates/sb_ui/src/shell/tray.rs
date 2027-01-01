//! The window and the tray ([`crate::services::tray`], DESIGN §4.15): closing the window puts it
//! away while scrollback's icon is in the tray, and the icon brings it back. While it is away
//! the syncs run in the background ([`crate::services::SyncService::set_in_background`]).

use gpui::{App, Context, Window};

use super::Shell;
use crate::pages::Showing;
use crate::services::{ActiveServices as _, Leave, TrayEvent};

/// Where the window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Shown,
    /// Put away in the tray, as it was closed.
    Away,
    /// Opened in the tray, and not shown yet.
    OpenedAway,
}

/// Tells the sync service whether anyone is looking.
pub(super) fn in_background(away: bool, cx: &mut App) {
    let sync = cx.services().sync.clone();
    sync.update(cx, |sync, cx| sync.set_in_background(away, cx));
}

impl Shell {
    /**
     * The window was asked to close; whether it may. With the icon in the tray it is put away
     * and stays open, once there is a library to keep syncing. Otherwise closing it quits, which
     * is asked first while the paths editor has changes to save, and waits for a move's finish.
     */
    pub fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if cx.services().tray.read(cx).keeps_running() && Showing::now(cx).is_library() {
            self.place = Place::Away;
            in_background(true, cx);
            crate::system::hide_window(window, cx);
            return false;
        }
        let settings = cx.services().settings.clone();
        if settings.update(cx, |settings, cx| settings.quit_after_finish(cx)) {
            return false;
        }
        let library = cx.services().library.clone();
        let holding = library.read(cx).held().is_some();
        if holding {
            library.update(cx, |library, cx| library.ask_before(Leave::Close, cx));
        }
        !holding
    }

    /// The window is put away in the tray.
    pub fn is_put_away(&self) -> bool {
        self.place != Place::Shown
    }

    /// Shows the window in front.
    fn bring_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opened_away = self.place == Place::OpenedAway;
        if self.is_put_away() {
            self.place = Place::Shown;
            in_background(false, cx);
        }
        crate::system::show_window(window, opened_away, cx);
    }

    /// What the icon, its menu or a second launch asks of the window.
    pub(super) fn tray_event(
        &mut self,
        event: TrayEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TrayEvent::Open => self.bring_back(window, cx),
            TrayEvent::NoIcon if self.is_put_away() => self.bring_back(window, cx),
            TrayEvent::NoIcon => {}
            TrayEvent::Quit => {
                // It is asked over the window.
                if cx.services().library.read(cx).held().is_some() {
                    self.bring_back(window, cx);
                }
                crate::app_menu::quit(cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, TestAppContext, VisualTestContext};
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::services::{OnClose, TrayCommand, TrayService};
    use crate::system::{self, SystemRequest};
    use crate::test_support::open_shell;

    fn tray(cx: &mut VisualTestContext) -> Entity<TrayService> {
        cx.update(|_, cx| cx.services().tray.clone())
    }

    /// Presses the window's close button; whether it may close.
    fn close(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> bool {
        let may =
            cx.update(|window, cx| shell.update(cx, |shell, cx| shell.should_close(window, cx)));
        cx.run_until_parked();
        may
    }

    fn ask(command: TrayCommand, cx: &mut VisualTestContext) {
        tray(cx).update(cx, |tray, cx| tray.run(command, cx));
        cx.run_until_parked();
    }

    fn asked_of_the_window(cx: &mut VisualTestContext) -> Vec<SystemRequest> {
        cx.update(|_, cx| system::requests(cx))
    }

    #[gpui::test]
    fn with_its_icon_in_the_tray_closing_the_window_puts_it_away(cx: &mut TestAppContext) {
        let (shell, cx) = open_shell(cx);
        cx.update(|_, cx| system::install(system::SystemShell::scripted(), cx));
        // No tray, as on macOS: the window closes, and the app quits with it.
        assert!(close(&shell, cx));

        tray(cx).update(cx, |tray, cx| tray.install_scripted(cx));
        cx.run_until_parked();
        assert!(!close(&shell, cx));
        assert!(shell.read_with(cx, |shell, _| shell.is_put_away()));
        assert_eq!(asked_of_the_window(cx), [SystemRequest::HideWindow]);
        // Sync all needs no window.
        ask(TrayCommand::SyncAll, cx);
        assert!(shell.read_with(cx, |shell, _| shell.is_put_away()));

        ask(TrayCommand::Open, cx);
        assert!(!shell.read_with(cx, |shell, _| shell.is_put_away()));
        assert_eq!(
            asked_of_the_window(cx),
            [SystemRequest::HideWindow, SystemRequest::ShowWindow]
        );

        // Settings has closing quit: the icon goes, and the window closes.
        cx.update(|_, cx| {
            let settings = cx.services().settings.clone();
            settings.update(cx, |settings, cx| {
                settings.set_on_close(OnClose::Quit, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(tray(cx).read_with(cx, |tray, _| tray.look().cloned()), None);
        assert!(close(&shell, cx));
    }

    #[gpui::test]
    fn the_icon_says_when_it_last_synced(cx: &mut TestAppContext) {
        let (_shell, cx) = open_shell(cx);
        tray(cx).update(cx, |tray, cx| tray.install_scripted(cx));
        cx.run_until_parked();
        let look = tray(cx)
            .read_with(cx, |tray, _| tray.look().cloned())
            .expect("an icon");
        assert!(
            look.tooltip.starts_with("scrollback · synced "),
            "{}",
            look.tooltip
        );
        assert!(!look.syncing);
    }
}
