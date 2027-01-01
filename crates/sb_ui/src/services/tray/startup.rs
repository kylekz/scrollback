//! Starting with Windows: scrollback's value in the registry's `Run` key, which Windows runs as
//! the person signs in, started with `--in-tray`. Turning a program off in Task Manager or in
//! Windows' Settings leaves its `Run` value and marks it in `StartupApproved` instead, which is
//! read here and cleared when scrollback is turned on again.

use std::io;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// scrollback's value in both.
const NAME: &str = "scrollback";

/// Whether Windows starts scrollback as the person signs in.
pub(super) fn is_on() -> bool {
    /* The mark's first byte is odd while the program is turned off. It is 12 bytes long; a
    longer one isn't one to read. */
    let mut mark = [0u8; 12];
    let mut size = mark.len() as u32;
    // SAFETY: the names are NUL-terminated and outlive the call, and `size` is `mark`'s.
    let marked = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(APPROVED).as_ptr(),
            wide(NAME).as_ptr(),
            RRF_RT_REG_BINARY,
            null_mut(),
            mark.as_mut_ptr().cast(),
            &mut size,
        )
    } == ERROR_SUCCESS;
    // SAFETY: as above; with no buffer it only says whether the value is there.
    let there = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(RUN).as_ptr(),
            wide(NAME).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    } == ERROR_SUCCESS;
    there && !(marked && mark[0] & 1 == 1)
}

/// Has Windows start scrollback, this program, in the tray as the person signs in; or no longer.
pub(super) fn set(on: bool) -> io::Result<()> {
    if !on {
        return forget();
    }
    let command = wide(&format!(
        "\"{}\" --in-tray",
        std::env::current_exe()?.display()
    ));
    // SAFETY: the names and the value are NUL-terminated and outlive the call, and the size is
    // the value's in bytes, with its NUL.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(RUN).as_ptr(),
            wide(NAME).as_ptr(),
            REG_SZ,
            command.as_ptr().cast(),
            size_of_val(command.as_slice()) as u32,
        )
    })?;
    delete(APPROVED)
}

/// Takes scrollback's values out of the registry: it no longer starts with Windows, or is being
/// uninstalled.
pub fn forget() -> io::Result<()> {
    delete(RUN)?;
    delete(APPROVED)
}

fn delete(key: &str) -> io::Result<()> {
    // SAFETY: the names are NUL-terminated and outlive the call.
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(NAME).as_ptr()) }
    {
        ERROR_FILE_NOT_FOUND => Ok(()),
        code => check(code),
    }
}

fn check(code: u32) -> io::Result<()> {
    match code {
        ERROR_SUCCESS => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

/// `text` as Windows takes it: UTF-16, NUL-terminated.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
