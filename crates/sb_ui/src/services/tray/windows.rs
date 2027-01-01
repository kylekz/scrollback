//! Windows' side of the tray: the notification-area icon and its menu (`tray-icon`). It gets its
//! messages from gpui's own message loop through a hidden window of its own.
//!
//! One foreground task owns it, so every call that sends a message is made outside gpui's borrow
//! of the app ([`crate::win32`] says why).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_channel::Sender;
use gpui::Context;
use tray_icon::menu::{ContextMenu as _, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSMICON, SM_CYSMICON, SetMenuDefaultItem,
};

use super::{TrayCommand, TrayLook, TrayService};

/// `scrollback.exe`'s icon in its resources (`crates/scrollback/build.rs`).
const ICON_RESOURCE: u16 = 1;

/// The menu's entries, by the id their events carry.
const OPEN: &str = "open";
const SYNC: &str = "sync";
const QUIT: &str = "quit";

/**
 * Starts the task that owns the icon, and returns where to tell it how the icon should look, or
 * that there should be none. It sends what the icon is asked for to `commands`.
 */
pub(super) fn start(
    commands: Sender<TrayCommand>,
    cx: &mut Context<TrayService>,
) -> Sender<Option<TrayLook>> {
    listen(commands);
    let icon: Rc<RefCell<Option<Icon>>> = Rc::default();
    // An icon whose process just ends stays in the tray until the pointer passes over it.
    cx.on_app_quit({
        let icon = icon.clone();
        move |_, _| {
            let icon = icon.clone();
            async move { drop(icon.take()) }
        }
    })
    .detach();
    let (sender, wanted) = async_channel::unbounded::<Option<TrayLook>>();
    cx.spawn(async move |this, cx| {
        while let Ok(mut next) = wanted.recv().await {
            while let Ok(newer) = wanted.try_recv() {
                next = newer;
            }
            let shown = Icon::follow(&mut icon.borrow_mut(), next);
            if let Err(error) = &shown {
                log::error!("tray: {error:#}");
            }
            if this
                .update(cx, |this, cx| this.landed(matches!(shown, Ok(true)), cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
    sender
}

/// Sends the menu's and the icon's events to `commands`. Each has one handler.
fn listen(commands: Sender<TrayCommand>) {
    // The receiver lasts as long as the tray service; at quit nobody needs the answer.
    let send = move |command| {
        commands.try_send(command).ok();
    };
    MenuEvent::set_event_handler(Some(Arc::new({
        let send = send.clone();
        move |event: MenuEvent| match event.id().as_ref() {
            OPEN => send(TrayCommand::Open),
            SYNC => send(TrayCommand::SyncAll),
            QUIT => send(TrayCommand::Quit),
            _ => {}
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            send(TrayCommand::Open)
        }
    }));
}

/// The icon in the tray, with the parts that change. Dropping it takes it out of the tray.
struct Icon {
    tray: TrayIcon,
    sync: MenuItem,
    look: TrayLook,
}

impl Icon {
    /// Puts the icon up, changes it or takes it down; whether it is up now.
    fn follow(icon: &mut Option<Self>, look: Option<TrayLook>) -> Result<bool> {
        match (icon.as_mut(), look) {
            (Some(icon), Some(look)) => icon.change(look),
            (None, Some(look)) => *icon = Some(Self::new(look)?),
            (_, None) => *icon = None,
        }
        Ok(icon.is_some())
    }

    fn new(look: TrayLook) -> Result<Self> {
        let open = MenuItem::with_id(OPEN, "Open scrollback", true, None);
        let sync = MenuItem::with_id(SYNC, sync_label(&look), !look.syncing, None);
        let quit = MenuItem::with_id(QUIT, "Quit scrollback", true, None);
        let menu = Menu::with_items(&[&open, &sync, &PredefinedMenuItem::separator(), &quit])
            .context("building the tray menu")?;
        /*
         * Open scrollback in bold: it is what a click on the icon does.
         * SAFETY: the handle is the menu's just built, and 0 the position of an entry it has.
         */
        unsafe { SetMenuDefaultItem(menu.hpopupmenu() as _, 0, 1) };
        // SAFETY: a system metric, which takes no pointers.
        let size = unsafe {
            (
                GetSystemMetrics(SM_CXSMICON) as u32,
                GetSystemMetrics(SM_CYSMICON) as u32,
            )
        };
        let picture = tray_icon::Icon::from_resource(ICON_RESOURCE, Some(size))
            .context("reading scrollback.exe's icon")?;
        let tray = TrayIconBuilder::new()
            .with_icon(picture)
            .with_tooltip(&look.tooltip)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .context("adding the tray icon")?;
        Ok(Self { tray, sync, look })
    }

    fn change(&mut self, look: TrayLook) {
        if look.tooltip != self.look.tooltip {
            // Explorer restarting refuses it; the icon it puts back has the last one that took.
            if let Err(error) = self.tray.set_tooltip(Some(&look.tooltip)) {
                log::warn!("tray: changing the tooltip: {error}");
            }
        }
        if look.syncing != self.look.syncing {
            self.sync.set_text(sync_label(&look));
            self.sync.set_enabled(!look.syncing);
        }
        self.look = look;
    }
}

fn sync_label(look: &TrayLook) -> &'static str {
    match look.syncing {
        true => "Syncing…",
        false => "Sync all",
    }
}
