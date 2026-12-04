//! Pure path helpers for per-user data and bundled runtime resources.
//!
//! Every helper here is a pure function: it takes an [`Os`] family tag plus the
//! exact inputs it needs (an environment lookup, the current executable path),
//! and never reads the real environment or the real exe itself. The thin
//! production wrappers at the bottom read `std::env::consts::OS` and
//! `std::env::current_exe`, so all path-search logic stays unit-testable without
//! touching the process environment or the filesystem.

use std::path::{Path, PathBuf};

/// The OS family a path resolver is asked about. The variant names are the
/// values of `std::env::consts::OS`; the enum is kept tiny and `Copy` so the
/// pure helpers stay injectable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

impl Os {
    /// The OS family for the current build, from the compile-time `consts::OS`.
    pub fn from_current() -> Os {
        match std::env::consts::OS {
            "linux" => Os::Linux,
            "macos" => Os::Macos,
            "windows" => Os::Windows,
            _ => Os::Linux,
        }
    }

    /// The bundled `tdjson` shared-library filename for this OS.
    pub fn tdjson_file(self) -> &'static str {
        match self {
            Os::Linux => "libtdjson.so",
            Os::Macos => "libtdjson.dylib",
            Os::Windows => "tdjson.dll",
        }
    }

    /// The bundled NTgCalls shared-library filename for this OS.
    pub fn ntgcalls_file(self) -> &'static str {
        match self {
            Os::Linux => "libntgcalls.so",
            Os::Macos => "libntgcalls.dylib",
            Os::Windows => "ntgcalls.dll",
        }
    }

    /// The bundled `ffmpeg` binary filename for this OS.
    pub fn ffmpeg_file(self) -> &'static str {
        match self {
            Os::Linux | Os::Macos => "ffmpeg",
            Os::Windows => "ffmpeg.exe",
        }
    }

    /// The bundled `ffprobe` binary filename for this OS.
    pub fn ffprobe_file(self) -> &'static str {
        match self {
            Os::Linux | Os::Macos => "ffprobe",
            Os::Windows => "ffprobe.exe",
        }
    }
}

/// The per-user data directory for `os`, or `None` when the base environment
/// variable is missing or relative. `env` is an injected lookup that returns the
/// value of a variable name, so no real environment read happens here.
pub fn data_dir<F>(os: Os, env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    match os {
        Os::Linux => {
            if let Some(xdg) = env("XDG_DATA_HOME") {
                let xdg = PathBuf::from(xdg);
                if xdg.is_absolute() {
                    return Some(xdg.join("fuzzygram"));
                }
            }
            let home = PathBuf::from(env("HOME")?);
            if !home.is_absolute() {
                return None;
            }
            Some(home.join(".local/share/fuzzygram"))
        }
        Os::Macos => {
            let home = PathBuf::from(env("HOME")?);
            if !home.is_absolute() {
                return None;
            }
            Some(home.join("Library/Application Support/Fuzzygram"))
        }
        Os::Windows => {
            let appdata = PathBuf::from(env("APPDATA")?);
            if !appdata.is_absolute() {
                return None;
            }
            Some(appdata.join("Fuzzygram"))
        }
    }
}

/// The directories searched for a bundled runtime resource next to `exe`, in
/// precedence order. Always the exe's own directory first, then the
/// platform-specific sibling locations an installer would use.
pub fn bundled_dirs(os: Os, exe: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Some(exe_dir) = exe.parent().map(Path::to_path_buf) else {
        return dirs;
    };
    dirs.push(normalize(&exe_dir));
    match os {
        Os::Linux => dirs.push(normalize(&exe_dir.join("..").join("lib").join("fuzzygram"))),
        Os::Macos => {
            dirs.push(normalize(&exe_dir.join("..").join("Frameworks")));
            dirs.push(normalize(&exe_dir.join("..").join("Resources")));
        }
        Os::Windows => {}
    }
    dirs
}

/// The first bundled candidate directory that contains `name` as a regular file,
/// or `None` when none of the bundled directories does.
pub fn find_bundled(os: Os, exe: &Path, name: &str) -> Option<PathBuf> {
    for dir in bundled_dirs(os, exe) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Lexically remove `.` segments and resolve `..` segments against earlier ones.
/// Purely lexical: symlinks are not resolved. Used so a path like
/// `<exe_dir>/../lib/fuzzygram` is reported and searched as `<exe_dir>/../lib/..`
/// collapsed to the concrete directory it names.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Search the bundled-resource directories of the current executable for `name`.
pub fn bundled_current(name: &str) -> Option<PathBuf> {
    find_bundled(Os::from_current(), &std::env::current_exe().ok()?, name)
}

/// The bundled `tdjson` library, if present next to the running executable.
pub fn bundled_tdjson() -> Option<PathBuf> {
    bundled_current(Os::from_current().tdjson_file())
}

/// The bundled NTgCalls library, if present next to the running executable.
pub fn bundled_ntgcalls() -> Option<PathBuf> {
    bundled_current(Os::from_current().ntgcalls_file())
}

/// The bundled `ffmpeg` binary, if present next to the running executable.
pub fn bundled_ffmpeg() -> Option<PathBuf> {
    bundled_current(Os::from_current().ffmpeg_file())
}

/// The bundled `ffprobe` binary, if present next to the running executable.
pub fn bundled_ffprobe() -> Option<PathBuf> {
    bundled_current(Os::from_current().ffprobe_file())
}

/// The per-user data directory for the current OS, or `None` when the base
/// environment variable is missing or relative.
pub fn current_data_dir() -> Option<PathBuf> {
    data_dir(Os::from_current(), |k| std::env::var(k).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xdg_only(xdg: &str) -> impl Fn(&str) -> Option<String> {
        move |k| match k {
            "XDG_DATA_HOME" => Some(xdg.to_string()),
            _ => None,
        }
    }

    fn home_only(home: &str) -> impl Fn(&str) -> Option<String> {
        move |k| match k {
            "HOME" => Some(home.to_string()),
            _ => None,
        }
    }

    fn appdata_only(appdata: &str) -> impl Fn(&str) -> Option<String> {
        move |k| match k {
            "APPDATA" => Some(appdata.to_string()),
            _ => None,
        }
    }

    #[test]
    fn data_dir_linux_prefers_absolute_xdg() {
        let env = xdg_only("/home/u/.local/share");
        assert_eq!(
            data_dir(Os::Linux, env),
            Some(PathBuf::from("/home/u/.local/share/fuzzygram"))
        );
    }

    #[test]
    fn data_dir_linux_falls_back_to_home() {
        let env = home_only("/home/u");
        assert_eq!(
            data_dir(Os::Linux, env),
            Some(PathBuf::from("/home/u/.local/share/fuzzygram"))
        );
    }

    #[test]
    fn data_dir_macos_application_support() {
        let env = home_only("/Users/u");
        assert_eq!(
            data_dir(Os::Macos, env),
            Some(PathBuf::from(
                "/Users/u/Library/Application Support/Fuzzygram"
            ))
        );
    }

    #[test]
    fn data_dir_windows_appdata() {
        // The APPDATA value must be absolute on the host that runs the test, so a
        // root-relative path is used (it is absolute on every supported platform).
        let env = appdata_only("/home/u/AppData/Roaming");
        assert_eq!(
            data_dir(Os::Windows, env),
            Some(PathBuf::from("/home/u/AppData/Roaming/Fuzzygram"))
        );
    }

    #[test]
    fn data_dir_none_without_base() {
        let none = |_k: &str| None::<String>;
        assert_eq!(data_dir(Os::Linux, none), None);
        assert_eq!(data_dir(Os::Linux, xdg_only("relative/path")), None);
        assert_eq!(data_dir(Os::Macos, none), None);
        assert_eq!(data_dir(Os::Windows, none), None);
    }

    #[test]
    fn bundled_dirs_per_os_order() {
        let exe = Path::new("/opt/fuzzygram/bin/fuzzygram");
        assert_eq!(
            bundled_dirs(Os::Linux, exe),
            vec![
                PathBuf::from("/opt/fuzzygram/bin"),
                PathBuf::from("/opt/fuzzygram/lib/fuzzygram"),
            ]
        );
        assert_eq!(
            bundled_dirs(Os::Macos, exe),
            vec![
                PathBuf::from("/opt/fuzzygram/bin"),
                PathBuf::from("/opt/fuzzygram/Frameworks"),
                PathBuf::from("/opt/fuzzygram/Resources"),
            ]
        );
        assert_eq!(
            bundled_dirs(Os::Windows, exe),
            vec![PathBuf::from("/opt/fuzzygram/bin")]
        );
    }

    #[test]
    fn find_bundled_returns_first_existing() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let lib = tmp.path().join("lib").join("fuzzygram");
        std::fs::create_dir_all(&lib).unwrap();
        let name = Os::Linux.ffmpeg_file();
        std::fs::write(lib.join(name), b"x").unwrap();
        let exe = bin.join("fuzzygram");
        let found = find_bundled(Os::Linux, &exe, name);
        assert_eq!(found, Some(lib.join(name)));
        assert_eq!(
            find_bundled(Os::Linux, &exe, Os::Linux.ffprobe_file()),
            None
        );
    }
}
