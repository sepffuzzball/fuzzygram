//! Fail-closed safety check and launch for the Downloads "Open file" action.
//!
//! Opening a downloaded cache file must never execute it, so the same trust rules
//! that guard saving are applied: the canonicalized source must resolve to a regular
//! file inside one of TDLib's media cache subtrees, use an allowlisted extension, and
//! (on Unix) not be executable. The launch itself is a detached `xdg-open <path>` with
//! no shell and with stdin/stdout/stderr null; the child's exit status is ignored.
//!
//! This module is pure with respect to the session: it does no I/O other than the
//! canonicalize/metadata probes in [`open_allowed`] and the process spawn in
//! [`spawn_open`]. The session owns proficiency revalidation and the user-facing note.

use std::path::Path;

/// TDLib cache subtrees whose completed media is safe to hand to the system opener.
///
/// `stickers` is deliberately absent: a TGS-backed sticker is best left to the
/// in-app renderer rather than the desktop opener. `documents` is handled separately
/// in [`open_allowed`] because only certain extensions are safe to open.
const OPENABLE_SUBDIRS: &[&str] = &[
    "photos",
    "videos",
    "music",
    "voice",
    "video_notes",
    "animations",
];

/// Lowercased extensions that are safe to open externally (media plus document kinds).
const OPENABLE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "heic", "bmp", "mp4", "m4v", "webm", "mkv", "mov", "mp3",
    "m4a", "ogg", "oga", "opus", "flac", "wav", "aac", "pdf", "txt",
];

/// Whether the downloaded file at `source` may be safely opened externally.
///
/// Fails closed: the canonicalized `source` must be a regular file that resolves
/// inside one of TDLib's media cache subtrees (`photos`/`videos`/`music`/`voice`/
/// `video_notes`/`animations`, or `documents` when the extension is allowlisted), the
/// lowercased extension of BOTH the clicked path and the canonical target must be in
/// [`OPENABLE_EXTENSIONS`] (so an in-cache `x.pdf` symlink to `y.sh` is rejected), and
/// (on Unix) the file must not have any executable bit set. A symlink that escapes the
/// cache resolves outside and is rejected. Anything else returns `false` (the UI hides
/// the button rather than revealing a path that cannot be opened).
#[must_use]
pub fn open_allowed(files_root: &Path, source: &Path) -> bool {
    let Ok(root) = files_root.canonicalize() else {
        return false;
    };
    let Ok(src) = source.canonicalize() else {
        return false;
    };
    let Ok(meta) = src.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    // The allowlist must hold on BOTH the name the user clicked and the file the link
    // actually resolves to. A `documents/x.pdf` symlink to `documents/y.sh` passes the
    // click name but must still be rejected: the canonical extension is the security
    // boundary, not the (possibly spoofed) link name.
    if !extension_allowed(source) || !extension_allowed(&src) {
        return false;
    }
    let in_media = OPENABLE_SUBDIRS
        .iter()
        .any(|sub| src.starts_with(root.join(sub)));
    let in_documents = src.starts_with(root.join("documents"));
    let openable = in_media || in_documents;
    #[cfg(unix)]
    let openable = openable && {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 == 0
    };
    openable
}

/// Whether `source`'s lowercased extension is allowlisted.
fn extension_allowed(source: &Path) -> bool {
    source
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .is_some_and(|ext| OPENABLE_EXTENSIONS.contains(&ext.as_str()))
}

/// A cheap, I/O-free plausibility check used only for button visibility.
///
/// It never canonicalizes or stat's, so it cannot catch a symlink escape or an
/// executable bit; those are rejected by the authoritative [`open_allowed`], which the
/// session runs on a worker thread at click time (fail closed). This only asks whether
/// `source` carries an allowlisted extension and sits somewhere under one of the allowed
/// cache subtrees (or `documents`).
///
/// Only the Linux desktop build surfaces the "Open file" button via
/// [`super::session`]'s `download_row_openable`; on other targets this is an
/// unreachable pure helper (kept compiled for its unit tests), so dead-code is allowed.
#[must_use]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn path_looks_openable(source: &Path) -> bool {
    if !extension_allowed(source) {
        return false;
    }
    let mut components = source.components().rev();
    // Skip the file's own component; inspect the directory chain only.
    components.next();
    for comp in components {
        if let Some(name) = comp.as_os_str().to_str()
            && (OPENABLE_SUBDIRS.contains(&name) || name == "documents")
        {
            return true;
        }
    }
    false
}

/// Launch the system opener for `path` via `xdg-open <path>`.
///
/// The child is detached (stdin/stdout/stderr are null) and never waited on; only the
/// *spawn* is observed. Returns an error if the opener process could not be started
/// (missing `xdg-open` or an un-launchable path); the child's eventual exit status is
/// ignored.
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub fn spawn_open(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Stub used on non-Linux/non-desktop builds: no system opener is available, so the
/// "Open file" button stays hidden ([`crate::telegram::session::TelegramSession::download_row_openable`]
/// is false) and this reports an unsupported-platform error rather than launching.
#[cfg(not(all(feature = "desktop", target_os = "linux")))]
pub fn spawn_open(_path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no system opener on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn sample_extensions_are_allowlisted() {
        for ext in [
            "jpg", "jpeg", "png", "gif", "webp", "heic", "bmp", "mp4", "m4v", "webm", "mkv", "mov",
            "mp3", "m4a", "ogg", "oga", "opus", "flac", "wav", "aac", "pdf", "txt",
        ] {
            assert!(
                OPENABLE_EXTENSIONS.contains(&ext),
                "{ext} must be allowlisted"
            );
        }
        assert!(!OPENABLE_EXTENSIONS.contains(&"bin"));
        assert!(!OPENABLE_EXTENSIONS.contains(&"exe"));
        assert!(!OPENABLE_EXTENSIONS.contains(&"sh"));
        assert!(!OPENABLE_EXTENSIONS.contains(&"desktop"));
    }

    fn scratch_root() -> (tempfile::TempDir, PathBuf) {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        fs::create_dir_all(&root).unwrap();
        (scratch, root)
    }

    fn file(root: &Path, rel: &str, data: &[u8]) -> PathBuf {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn allowed_media_in_videos_is_true() {
        let (_t, root) = scratch_root();
        let v = file(&root, "videos/clip.mp4", b"data");
        assert!(open_allowed(&root, &v));
        // A photo under photos with an allowed extension is openable too.
        let p = file(&root, "photos/snap.jpeg", b"data");
        assert!(open_allowed(&root, &p));
    }

    #[test]
    fn path_looks_openable_matches_extension_and_subdir_without_io() {
        // These paths need not exist; the check is purely structural.
        assert!(path_looks_openable(std::path::Path::new(
            "/somewhere/files/videos/clip.mp4"
        )));
        assert!(path_looks_openable(std::path::Path::new(
            "/somewhere/files/documents/report.pdf"
        )));
        // A non-allowlisted extension under a media subdir is not plausible.
        assert!(!path_looks_openable(std::path::Path::new(
            "/somewhere/files/videos/clip.bin"
        )));
        // An allowlisted extension outside the allowed subdirs is not plausible.
        assert!(!path_looks_openable(std::path::Path::new(
            "/somewhere/files/thumbnails/x.jpg"
        )));
        // No extension at all is not plausible.
        assert!(!path_looks_openable(std::path::Path::new(
            "/somewhere/files/videos/loose"
        )));
    }

    #[test]
    fn documents_are_openable_only_for_allowlisted_extensions() {
        let (_t, root) = scratch_root();
        let pdf = file(&root, "documents/x.pdf", b"data");
        assert!(open_allowed(&root, &pdf));
        let bin = file(&root, "documents/x.bin", b"data");
        assert!(!open_allowed(&root, &bin));
    }

    #[test]
    fn executable_like_extensions_are_rejected() {
        let (_t, root) = scratch_root();
        for (rel, ext) in [
            ("documents/x.exe", "exe"),
            ("documents/x.sh", "sh"),
            ("documents/x.desktop", "desktop"),
        ] {
            let p = file(&root, rel, b"data");
            assert!(!open_allowed(&root, &p), "{ext} must not be openable");
        }
    }

    #[cfg(unix)]
    #[test]
    fn exec_bit_marks_a_media_file_unopenable() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, root) = scratch_root();
        let p = file(&root, "videos/clip.mp4", b"data");
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        assert!(
            !open_allowed(&root, &p),
            "executable media must be rejected"
        );
    }

    #[test]
    fn paths_outside_allowed_cache_trees_are_rejected() {
        let (_t, root) = scratch_root();
        for rel in [
            "temp/part",
            "secret/x.mp4",
            "stickers/x.mp4",
            "thumbnails/x.jpg",
        ] {
            let p = file(&root, rel, b"data");
            assert!(!open_allowed(&root, &p), "{rel} must not be openable");
        }
        // A file directly under the cache root is rejected too.
        let root_file = root.join("loose.mp4");
        fs::write(&root_file, b"data").unwrap();
        assert!(!open_allowed(&root, &root_file));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escaping_the_cache_is_rejected() {
        use std::os::unix::fs::symlink;
        let (_t, root) = scratch_root();
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        // A real file outside the cache (the tempdir owns it, so it stays on disk).
        let outside = _t.path().join("outside.mp4");
        fs::write(&outside, b"outside").unwrap();
        let link = docs.join("link.mp4");
        symlink(&outside, &link).unwrap();
        assert!(
            !open_allowed(&root, &link),
            "escaping symlink must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn in_cache_symlink_with_non_openable_target_is_rejected() {
        use std::os::unix::fs::symlink;
        let (_t, root) = scratch_root();
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        // A real shell script inside the cache (so the path resolves in-tree), reachable
        // only through a `x.pdf` link. The click name is allowlisted, but the canonical
        // target's `.sh` is not: the file must be rejected, not handed to the opener.
        let target = docs.join("y.sh");
        fs::write(&target, b"echo hi").unwrap();
        let link = docs.join("x.pdf");
        symlink(&target, &link).unwrap();
        assert!(
            !open_allowed(&root, &link),
            "an in-cache link whose canonical target is non-openable must be rejected"
        );
    }
}
