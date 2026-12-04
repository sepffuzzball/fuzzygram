//! Worker-thread native Save and Choose-folder dialogs.
//!
//! The native rfd file dialogs are blocking and must never run on the UI thread, so
//! each dialog is opened on a dedicated `std::thread` and the outcome is delivered
//! over an `mpsc` channel that the caller polls. A thread panic (or a build without a
//! native dialog backend) is reported as [`DialogResult::Unavailable`], so the caller
//! can offer a typed-path fallback instead of blocking forever.
//!
//! These dialogs are not yet wired into the session (the next step adds the UI), so
//! the public entry points are intentionally kept warning-free until that wiring lands.
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

/// The outcome of a background Save/Choose-folder dialog.
///
/// `Picked` / `Cancelled` are only produced by the native desktop backend (the Linux
/// desktop `imp`); on targets without it the dialog always reports
/// [`DialogResult::Unavailable`], so those two variants are allowed dead-code there
/// (they are still matched by the session, which keeps compiling everywhere).
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(all(feature = "desktop", target_os = "linux")), allow(dead_code))]
pub enum DialogResult {
    /// The user picked a destination path.
    Picked(PathBuf),
    /// The user dismissed the dialog.
    Cancelled,
    /// No native dialog is available (non-desktop build) or the worker panicked.
    Unavailable,
}

#[cfg(all(feature = "desktop", target_os = "linux"))]
mod imp {
    use super::DialogResult;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::PathBuf;
    use std::sync::mpsc::{Receiver, channel};

    pub(super) fn save_file(
        suggested_name: String,
        start_dir: Option<PathBuf>,
    ) -> Receiver<DialogResult> {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(move || {
                let mut dialog = rfd::FileDialog::new();
                dialog = dialog.set_file_name(suggested_name);
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                match dialog.save_file() {
                    Some(path) => DialogResult::Picked(path),
                    None => DialogResult::Cancelled,
                }
            }));
            let result = match result {
                Ok(value) => value,
                Err(_) => DialogResult::Unavailable,
            };
            let _ = tx.send(result);
        });
        rx
    }

    pub(super) fn pick_folder(start_dir: Option<PathBuf>) -> Receiver<DialogResult> {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(move || {
                let mut dialog = rfd::FileDialog::new();
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                match dialog.pick_folder() {
                    Some(path) => DialogResult::Picked(path),
                    None => DialogResult::Cancelled,
                }
            }));
            let result = match result {
                Ok(value) => value,
                Err(_) => DialogResult::Unavailable,
            };
            let _ = tx.send(result);
        });
        rx
    }

    pub(super) fn pick_file(
        start_dir: Option<PathBuf>,
        filter_name: &'static str,
        extensions: &[&'static str],
    ) -> Receiver<DialogResult> {
        let (tx, rx) = channel();
        let extensions_owned = extensions.to_vec();
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(move || {
                let mut dialog = rfd::FileDialog::new();
                dialog = dialog.add_filter(filter_name, &extensions_owned);
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                match dialog.pick_file() {
                    Some(path) => DialogResult::Picked(path),
                    None => DialogResult::Cancelled,
                }
            }));
            let result = match result {
                Ok(value) => value,
                Err(_) => DialogResult::Unavailable,
            };
            let _ = tx.send(result);
        });
        rx
    }
}

#[cfg(not(all(feature = "desktop", target_os = "linux")))]
mod imp {
    use super::DialogResult;
    use std::path::PathBuf;
    use std::sync::mpsc::{Receiver, channel};

    fn unavailable() -> Receiver<DialogResult> {
        let (tx, rx) = channel();
        let _ = tx.send(DialogResult::Unavailable);
        rx
    }

    pub(super) fn save_file(_: String, _: Option<PathBuf>) -> Receiver<DialogResult> {
        unavailable()
    }

    pub(super) fn pick_folder(_: Option<PathBuf>) -> Receiver<DialogResult> {
        unavailable()
    }

    pub(super) fn pick_file(
        _: Option<PathBuf>,
        _: &'static str,
        _: &[&'static str],
    ) -> Receiver<DialogResult> {
        unavailable()
    }
}

/// Open a native "Save file" dialog on a worker thread with the given suggested name
/// and optional starting directory. Returns immediately; poll the receiver for the
/// outcome.
pub fn save_file(suggested_name: String, start_dir: Option<PathBuf>) -> Receiver<DialogResult> {
    imp::save_file(suggested_name, start_dir)
}

/// Open a native "Choose folder" dialog on a worker thread. Returns immediately; poll
/// the receiver for the outcome.
pub fn pick_folder(start_dir: Option<PathBuf>) -> Receiver<DialogResult> {
    imp::pick_folder(start_dir)
}

/// Open a native "Open file" dialog on a worker thread, filtered to the given extensions.
/// Returns immediately; poll the receiver for the outcome.
pub fn pick_file(
    start_dir: Option<PathBuf>,
    filter_name: &'static str,
    extensions: &[&'static str],
) -> Receiver<DialogResult> {
    imp::pick_file(start_dir, filter_name, extensions)
}
