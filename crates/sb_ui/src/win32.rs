//! The window calls gpui doesn't have on Windows, for the tray ([`crate::services::tray`]).
//! Lifted from fc's (the owner's own, PLAN D15). Each sends the window messages, so it runs in a
//! foreground task, outside gpui's borrow of the app, as gpui's own do: the window answers them
//! at once, and its handlers borrow the app.

use gpui::{App, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOW, ShowWindow};

/// Takes `window` off the screen, the taskbar and Alt+Tab. gpui keeps it open.
pub(crate) fn hide(window: &Window, cx: &App) {
    let Some(hwnd) = handle(window) else {
        return;
    };
    cx.spawn(async move |_| {
        // SAFETY: ShowWindow takes any handle; one whose window has gone since is refused.
        unsafe { ShowWindow(hwnd as _, SW_HIDE) };
    })
    .detach();
}

/**
 * Shows `window` as it was, and brings it to the front with the keyboard. One `opened_hidden`
 * and never shown is placed on the screen by gpui as it activates it, so it isn't shown here
 * first, where it would be seen to jump.
 */
pub(crate) fn show(window: &Window, opened_hidden: bool, cx: &App) {
    let Some(hwnd) = handle(window) else {
        return;
    };
    let window = window.window_handle();
    cx.spawn(async move |cx| {
        if !opened_hidden {
            // SAFETY: as in `hide`.
            unsafe { ShowWindow(hwnd as _, SW_SHOW) };
        }
        if let Err(error) = window.update(cx, |_, window, _| window.activate_window()) {
            log::warn!("the window went before it could be shown: {error:#}");
        }
    })
    .detach();
}

/// The window's handle, as a number, which a task may hold.
fn handle(window: &Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}
