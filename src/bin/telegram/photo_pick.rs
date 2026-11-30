//! Background "choose a profile photo" worker.
//!
//! The native file dialog (rfd) and the image decode/crop run on a dedicated
//! worker thread, so the UI thread never blocks while the dialog is open or the
//! picked file is being center-cropped to a square JPEG. The session owns a
//! [`PhotoPick`] handle and polls it each frame; the worker communicates only
//! through an `mpsc` channel, so no dialog state ever crosses the UI thread.
//!
//! rfd's XDG portal backend runs its own (pollster) async runtime and talks to
//! the desktop portal over D-Bus; we call it from a plain `std::thread` via the
//! blocking `pick_file()` API, which is exactly the non-blocking-off-the-UI-
//! thread arrangement this module exists to provide.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};

use crate::telegram::profile_edit::square_crop_to_jpeg;

/// The outcome of a background profile-photo pick/crop.
#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)] // constructed only once the profile window (step B) reaches this picker.
pub(crate) enum PhotoPickResult {
    /// The user dismissed the dialog (or the picker was closed before it completed).
    Cancelled,
    /// The picked or dropped image was center-cropped to a square JPEG at `path`.
    Ready {
        path: PathBuf,
        width: u32,
        height: u32,
    },
    /// The dialog, the file read, or the crop failed. The message is user-facing
    /// text, never a path/secret.
    Failed(String),
}

/// The live status of the profile-photo pipeline, used by the profile window to
/// show a placeholder while a photo is being chosen or processed.
#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)] // `Choosing`/`Processing` are set only by the profile window (step B).
pub(crate) enum PhotoStatus {
    /// The native file dialog is open.
    Choosing,
    /// A dropped file is being cropped (no dialog).
    Processing,
    /// The last pick/crop failed; the message is user-facing text.
    Failed(String),
}

/// A running background profile-photo pick/crop worker.
///
/// The handle is `Send`-free and is meant to be owned and polled by the session
/// on the UI thread. Drop it any time to abandon the pick: the worker thread's
/// eventual channel send is simply ignored.
pub(crate) struct PhotoPick {
    rx: Receiver<PhotoPickResult>,
}

impl PhotoPick {
    /// Open the native file dialog on a background thread, then center-crop the
    /// picked image to a square JPEG at `dst`. Returns immediately; call
    /// [`PhotoPick::try_recv`] to poll for completion.
    #[allow(dead_code)] // entered via `choose_profile_photo` (profile window, step B).
    pub fn start(dst: PathBuf) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Choose profile photo")
                .add_filter("Images", &["jpg", "jpeg", "png", "webp", "gif"])
                .pick_file();
            let result = match picked {
                Some(src) => crop_to_jpeg(&src, &dst),
                None => PhotoPickResult::Cancelled,
            };
            // Ignore a send failure: the session already dropped the handle.
            let _ = tx.send(result);
        });
        Self { rx }
    }

    /// Skip the dialog and center-crop `src` to a square JPEG at `dst`. Used for
    /// a file the user dropped onto the profile window. Runs the crop on a worker
    /// thread exactly like [`PhotoPick::start`], so the UI thread never blocks.
    #[allow(dead_code)] // entered via `profile_photo_from_dropped` (profile window, step B).
    pub fn start_from_file(src: PathBuf, dst: PathBuf) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(crop_to_jpeg(&src, &dst));
        });
        Self { rx }
    }

    /// Poll for a completed result. Returns `None` while the worker is still
    /// running, or after the handle has already consumed the single result.
    pub fn try_recv(&self) -> Option<PhotoPickResult> {
        self.rx.try_recv().ok()
    }

    /// Build a handle whose channel the caller controls, so tests never open a
    /// real dialog and can inject an arbitrary result.
    #[cfg(test)]
    pub(crate) fn from_channel(rx: Receiver<PhotoPickResult>) -> Self {
        Self { rx }
    }
}

#[allow(dead_code)] // reached only through `start`/`start_from_file` above.
fn crop_to_jpeg(src: &std::path::Path, dst: &std::path::Path) -> PhotoPickResult {
    match square_crop_to_jpeg(src, dst) {
        Ok((width, height)) => PhotoPickResult::Ready {
            path: dst.to_path_buf(),
            width,
            height,
        },
        Err(message) => PhotoPickResult::Failed(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn scratch_dir(name: &str) -> PathBuf {
        let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("fz-photo-pick-{}-{}-{n}", std::process::id(), name));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn write_png(path: &Path, width: u32, height: u32) {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]));
        img.save(path).expect("write png");
    }

    fn wait_for(pick: &PhotoPick) -> PhotoPickResult {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(result) = pick.try_recv() {
                return result;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the crop worker"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn start_from_file_crops_to_ready_square_jpeg() {
        let dir = scratch_dir("crop");
        let src = dir.join("in.png");
        let dst = dir.join("out.jpg");
        write_png(&src, 300, 200);
        let pick = PhotoPick::start_from_file(src, dst.clone());
        match wait_for(&pick) {
            PhotoPickResult::Ready {
                path,
                width,
                height,
            } => {
                assert_eq!(path, dst);
                assert_eq!(width, 200);
                assert_eq!(height, 200);
                assert!(dst.exists(), "cropped JPEG must exist at dst");
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn start_from_file_garbage_is_failed() {
        let dir = scratch_dir("garbage");
        let src = dir.join("garbage.png");
        let dst = dir.join("out.jpg");
        std::fs::write(&src, b"this is not an image").expect("write garbage");
        let pick = PhotoPick::start_from_file(src, dst);
        match wait_for(&pick) {
            PhotoPickResult::Failed(_) => {}
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
