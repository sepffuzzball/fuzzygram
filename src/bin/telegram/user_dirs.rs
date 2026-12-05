//! Resolve the user's XDG "Downloads" directory without evaluating shell code.
//!
//! This is a deliberately conservative parser for `user-dirs.dirs`: we read only the
//! `XDG_DOWNLOAD_DIR=` line, accept a double-quoted value that is either an absolute
//! path or starts with `$HOME/`, and refuse anything that would require shell
//! expansion (other `$VAR`s, backticks, command substitution, escapes). We never
//! create directories; a directory must already exist to be returned.

use std::path::{Path, PathBuf};

/// Resolve the user's Downloads directory, or `None`.
///
/// Reads `$XDG_CONFIG_HOME/user-dirs.dirs` (falling back to `$HOME/.config/`),
/// parses the `XDG_DOWNLOAD_DIR` line, and returns it only if it is an existing
/// directory. If no usable value is found, falls back to `$HOME/Downloads` when it
/// exists. Never creates a directory.
pub fn downloads_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let dirs_file = config_home.join("user-dirs.dirs");
    let contents = std::fs::read_to_string(dirs_file).ok()?;
    if let Some(dir) = parse_download_dir(&contents, &home)
        && dir.is_dir()
    {
        return Some(dir);
    }
    let fallback = home.join("Downloads");
    if fallback.is_dir() {
        return Some(fallback);
    }
    None
}

/// Pure parser for `XDG_DOWNLOAD_DIR` in `contents`.
///
/// Returns the resolved path only when the value is a double-quoted absolute path or
/// a `$HOME/…` path and is shell-free; existence is not checked here (see
/// [`downloads_dir`]). A bare `"$HOME"` (meaning the home folder itself) is treated
/// as invalid and ignored.
pub fn parse_download_dir(contents: &str, home: &Path) -> Option<PathBuf> {
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(value) = line.strip_prefix("XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let value = value.trim();
        if !value.starts_with('"') || !value.ends_with('"') || value.len() < 2 {
            // Unquoted or malformed values are ignored (rejected).
            continue;
        }
        let inner = &value[1..value.len() - 1];
        if !is_shell_free(inner) {
            continue;
        }
        if inner == "$HOME" {
            // The home folder itself is not a valid Downloads target.
            continue;
        }
        let path = if let Some(rest) = inner.strip_prefix("$HOME/") {
            home.join(rest)
        } else if Path::new(inner).is_absolute() {
            PathBuf::from(inner)
        } else {
            // Some other `$VAR` or a relative path: reject.
            continue;
        };
        return Some(path);
    }
    None
}

/// Whether `value` contains only characters we can resolve without shell evaluation:
/// no backticks, no backslash escapes, no command substitution, and no `$` other than
/// the `$HOME` prefix.
fn is_shell_free(value: &str) -> bool {
    if value.contains('`') || value.contains('\\') || value.contains("$(") {
        return false;
    }
    let mut rest = value;
    while let Some(pos) = rest.find('$') {
        let tail = &rest[pos..];
        if !tail.starts_with("$HOME") {
            return false;
        }
        rest = &tail[5..];
        // After `$HOME` the next character must be a separator or end of string.
        if !rest.is_empty() && !rest.starts_with('/') {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/home/testuser")
    }

    #[test]
    fn parses_home_downloads() {
        let out = parse_download_dir("XDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n", &home());
        assert_eq!(out, Some(PathBuf::from("/home/testuser/Downloads")));
    }

    #[test]
    fn parses_absolute_path() {
        // The absolute value must be a real absolute path on the host. It is
        // mapped through test_abs (a `C:\...` path on Windows); the parser
        // rejects backslash escapes, so the config value is fed with forward
        // slashes, and the returned path is compared against that same value.
        let abs = crate::telegram::test_abs("/srv/shared/dl");
        let value = abs.to_string_lossy().replace('\\', "/");
        let out = parse_download_dir(&format!("XDG_DOWNLOAD_DIR=\"{}\"\n", value), &home());
        assert_eq!(out, Some(PathBuf::from(value)));
    }

    #[test]
    fn missing_line_is_none() {
        let out = parse_download_dir("XDG_DOCUMENTS_DIR=\"$HOME/Documents\"\n", &home());
        assert_eq!(out, None);
    }

    #[test]
    fn bare_home_is_rejected() {
        let out = parse_download_dir("XDG_DOWNLOAD_DIR=\"$HOME\"\n", &home());
        assert_eq!(out, None);
    }

    #[test]
    fn other_variable_is_rejected() {
        let out = parse_download_dir("XDG_DOWNLOAD_DIR=\"$OTHER/x\"\n", &home());
        assert_eq!(out, None);
    }

    #[test]
    fn backtick_and_substitution_are_rejected() {
        assert_eq!(
            parse_download_dir("XDG_DOWNLOAD_DIR=\"`pwd`/Downloads\"\n", &home()),
            None
        );
        assert_eq!(
            parse_download_dir("XDG_DOWNLOAD_DIR=\"$(cmd)/Downloads\"\n", &home()),
            None
        );
    }

    #[test]
    fn comment_line_is_ignored() {
        let out = parse_download_dir(
            "# a comment\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n",
            &home(),
        );
        assert_eq!(out, Some(PathBuf::from("/home/testuser/Downloads")));
    }

    #[test]
    fn unquoted_value_is_rejected() {
        let out = parse_download_dir("XDG_DOWNLOAD_DIR=$HOME/Downloads\n", &home());
        assert_eq!(out, None);
    }
}
