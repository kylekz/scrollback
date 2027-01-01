//! One scrollback to a data folder on Windows, where it may be in the tray with no window to
//! find (PLAN §5): a second launch brings the running one forward and ends. Lifted from fc's
//! (the owner's own, PLAN D15). The first waits on a named event of its data folder's, which the
//! second sets. macOS brings a running app forward itself.

use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

/// This process is the one on its data folder, and holds the event second launches set; `None`
/// when Windows wouldn't make one.
pub struct First(Option<isize>);

/**
 * Claims `data_dir` for this process. `None` when a scrollback runs on it already, asked to come
 * forward if `show`: this launch is over. Where Windows can't say (one runs as administrator),
 * this one goes on, and the archive's lock says so.
 */
pub fn claim(data_dir: &Path, show: bool) -> Option<First> {
    let name = event_name(data_dir);
    /*
     * SAFETY: the name is NUL-terminated and outlives the call, null attributes are the default,
     * and the last error is read right after the call that sets it.
     */
    let (event, error) = unsafe {
        let event = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
        (event, GetLastError())
    };
    if event.is_null() {
        log::warn!(
            "looking for a scrollback that runs already: {}",
            io::Error::from_raw_os_error(error as i32)
        );
        return Some(First(None));
    }
    if error != ERROR_ALREADY_EXISTS {
        return Some(First(Some(event as isize)));
    }
    /*
     * This launch may take the foreground, being the person's last click; it hands that on.
     * SAFETY: the handle is the one just opened, closed once.
     */
    unsafe {
        if show {
            AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(event);
        }
        CloseHandle(event);
    }
    None
}

impl First {
    /// Calls `show`, on a thread of its own, each time scrollback is started again on its data
    /// folder.
    pub fn on_second_launch(self, show: impl Fn() + Send + 'static) {
        let Some(event) = self.0 else {
            return;
        };
        let waiting = std::thread::Builder::new()
            .name("second-launch".into())
            .spawn(move || {
                // SAFETY: the handle stays open as long as the process, which ends this loop.
                while unsafe { WaitForSingleObject(event as *mut c_void, INFINITE) }
                    == WAIT_OBJECT_0
                {
                    show();
                }
            });
        if let Err(error) = waiting {
            log::warn!("starting scrollback again won't bring this one forward: {error}");
        }
    }
}

/**
 * The event's name in this Windows session, NUL-terminated. A name can't hold a path (no `\`, at
 * most 260 characters), so it has the data folder's hash.
 */
fn event_name(data_dir: &Path) -> Vec<u16> {
    let mut hasher = DefaultHasher::new();
    sb_core::archive::resolved(data_dir)
        .to_string_lossy()
        .to_lowercase()
        .hash(&mut hasher);
    format!("Local\\scrollback-show-{:016x}", hasher.finish())
        .encode_utf16()
        .chain([0])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_launch_on_a_data_folder_brings_the_first_forward() {
        let dir = tempfile::tempdir().unwrap();
        let first = claim(dir.path(), true).expect("nothing runs here");
        let (shown, asked) = std::sync::mpsc::channel();
        first.on_second_launch(move || shown.send(()).unwrap());
        let wait = std::time::Duration::from_secs(10);

        // Windows finds one folder in any case, and so does a launch.
        let spelled = dir.path().to_string_lossy().to_uppercase();
        assert!(claim(Path::new(&spelled), true).is_none());
        asked.recv_timeout(wait).unwrap();

        // Started with Windows while it runs: nothing to show.
        assert!(claim(dir.path(), false).is_none());
        // Another folder is another scrollback's.
        assert!(claim(&dir.path().join("other"), true).is_some());
        assert!(asked.try_recv().is_err());
    }
}
