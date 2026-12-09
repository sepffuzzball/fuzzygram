//! Offline runtime self-check for the packaging/release path.
//!
//! The hidden `--self-check REPORT` mode opens no eframe window, does not log in
//! to Telegram and touches no network. It resolves the runtime components exactly
//! the way the connected slice does, loads what can be loaded, runs the ffmpeg /
//! ffprobe probes that the voice-note and video capabilities depend on, and writes
//! a plain-text report to `REPORT` (also printed to stdout). The process exits 0
//! only when every required check is ok, else 1.
//!
//! Child processes are spawned with arguments only (never a shell), stdin is
//! `/dev/null`, each has a hard 30 s timeout and is killed on expiry, and on
//! Windows the child is created with `CREATE_NO_WINDOW`. Nothing here mutates the
//! process environment.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Hard deadline for any single ffmpeg/ffprobe child.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// The NTgCalls C ABI this build targets (see the `// ntgcalls.h v3.0.7` notes).
const NTGCALLS_VERSION: &str = "3.0.7";

/// One line of the self-check report: a check that is ok, a check that failed
/// with a short reason, or a pure info line that never affects the exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// `<name>: ok`
    Ok(&'static str),
    /// `<name>: FAIL <reason>`
    Fail(&'static str, String),
    /// `<name>: <value>`
    Info(&'static str, String),
}

/// Render the report lines. Every line is exactly one of:
/// `<name>: ok`, `<name>: FAIL <reason>`, or `<name>: <value>`.
#[must_use]
pub fn render(items: &[Item]) -> String {
    let mut out = String::new();
    for item in items {
        match item {
            Item::Ok(name) => out.push_str(&format!("{name}: ok\n")),
            Item::Fail(name, reason) => out.push_str(&format!("{name}: FAIL {reason}\n")),
            Item::Info(name, value) => out.push_str(&format!("{name}: {value}\n")),
        }
    }
    out
}

/// Whether every item is ok (no `Fail`). Info lines never force a nonzero exit.
#[must_use]
pub fn is_all_ok(items: &[Item]) -> bool {
    !items.iter().any(|i| matches!(i, Item::Fail(..)))
}

// --------------------------------------------------------------- child runner

/// The result of running one child to completion (or a timeout / spawn failure).
pub struct ChildOut {
    /// Whether the process was successfully spawned.
    pub spawned: bool,
    /// The exit code, if the process exited normally (not killed/timeout).
    pub status: Option<i32>,
    /// Raw stdout bytes.
    pub stdout: Vec<u8>,
    /// Raw stderr bytes.
    pub stderr: Vec<u8>,
    /// Whether the 30 s hard deadline expired and the child was killed.
    pub timed_out: bool,
}

/// Run `program` with `args` (never a shell), stdin `/dev/null`, stdout/stderr
/// piped. Kills and reaps the child after [`CHECK_TIMEOUT`] so no zombie is left.
#[must_use]
pub fn run_child(program: &Path, args: &[String]) -> ChildOut {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ChildOut {
                spawned: false,
                status: None,
                stdout: Vec::new(),
                stderr: e.to_string().into_bytes(),
                timed_out: false,
            };
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + CHECK_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let stdout = out_reader.join().unwrap_or_default();
                    let stderr = err_reader.join().unwrap_or_default();
                    return ChildOut {
                        spawned: true,
                        status: None,
                        stdout,
                        stderr,
                        timed_out: true,
                    };
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let stdout = out_reader.join().unwrap_or_default();
                let stderr = err_reader.join().unwrap_or_default();
                return ChildOut {
                    spawned: true,
                    status: None,
                    stdout,
                    stderr,
                    timed_out: false,
                };
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    ChildOut {
        spawned: true,
        status,
        stdout,
        stderr,
        timed_out: false,
    }
}

/// Whether the child did not exit cleanly: never spawned, a nonzero exit, or a
/// hard timeout.
fn child_failed(out: &ChildOut) -> bool {
    !out.spawned || !out.status.eq(&Some(0)) || out.timed_out
}

/// A short human reason for a child that [`child_failed`] reports as failed.
fn fail_reason(out: &ChildOut) -> String {
    if !out.spawned {
        return format!("could not run: {}", String::from_utf8_lossy(&out.stderr));
    }
    if out.timed_out {
        return "timed out after 30s".to_string();
    }
    format!(
        "exit {}: {}",
        out.status.unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr)
    )
}

// ---------------------------------------------------------------- named checks

/// `tdjson`: load the library and require the reported `getOption("version")`
/// value to equal the [`raw::SCHEMA_VERSION`] this build expects.
pub fn check_tdjson(path: &Path) -> Item {
    if !path.is_file() {
        return Item::Fail(
            "tdjson",
            format!("library not found at '{}'", path.display()),
        );
    }
    match crate::telegram::raw::TdJson::load(path) {
        Ok(json) => {
            // `TdJson::load` already validates the version; repeat the exact
            // td_execute so the report can name the value actually seen.
            let seen = json
                .execute(c"{\"@type\":\"getOption\",\"name\":\"version\"}")
                .and_then(|v| v["value"].as_str().map(str::to_owned));
            match seen {
                Some(v) if v == crate::telegram::raw::SCHEMA_VERSION => Item::Ok("tdjson"),
                Some(v) => Item::Fail(
                    "tdjson",
                    format!(
                        "TDLib {v} != expected {}",
                        crate::telegram::raw::SCHEMA_VERSION
                    ),
                ),
                None => Item::Fail(
                    "tdjson",
                    "getOption(\"version\") returned no value".to_string(),
                ),
            }
        }
        Err(e) => Item::Fail("tdjson", e),
    }
}

/// `ntgcalls`: load the library and, through the version call, require the C ABI
/// version this build targets (see [`NTGCALLS_VERSION`]).
pub fn check_ntgcalls(path: &Path) -> Item {
    if !path.is_file() {
        return Item::Fail(
            "ntgcalls",
            format!("library not found at '{}'", path.display()),
        );
    }
    match crate::telegram::ntgcalls::Ntgcalls::load(path) {
        Ok(lib) => {
            let version = lib.version();
            if version == NTGCALLS_VERSION {
                Item::Ok("ntgcalls")
            } else {
                Item::Fail(
                    "ntgcalls",
                    format!("version {version} != {NTGCALLS_VERSION}"),
                )
            }
        }
        Err(e) => Item::Fail("ntgcalls", e),
    }
}

/// `ffmpeg_opus`: encode a 1 s sine into Ogg/Opus and require exit 0 and a
/// non-empty output file (`dir/a.ogg`).
pub fn check_ffmpeg_opus(ffmpeg: &Path, dir: &Path) -> Item {
    let ogg = dir.join("a.ogg");
    let ogg_str = ogg.to_string_lossy().into_owned();
    let args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "lavfi".to_string(),
        "-i".to_string(),
        "sine=frequency=440:duration=1".to_string(),
        "-c:a".to_string(),
        "libopus".to_string(),
        "-f".to_string(),
        "ogg".to_string(),
        ogg_str,
    ];
    let out = run_child(ffmpeg, &args);
    if child_failed(&out) {
        return Item::Fail("ffmpeg_opus", fail_reason(&out));
    }
    match std::fs::metadata(&ogg) {
        Ok(m) if m.len() > 0 => Item::Ok("ffmpeg_opus"),
        Ok(_) => Item::Fail("ffmpeg_opus", "a.ogg is empty".to_string()),
        Err(e) => Item::Fail("ffmpeg_opus", format!("a.ogg missing: {e}")),
    }
}

/// `ffmpeg_vp9_alpha`: encode a yuva420p VP9 WebM with an alpha channel, then
/// decode it back to raw RGBA and require a non-empty frame. Nothing is checked
/// about color values, only that the alpha-capable encode/decode round trip works.
pub fn check_ffmpeg_vp9(ffmpeg: &Path, dir: &Path) -> Item {
    let webm = dir.join("v.webm");
    let webm_str = webm.to_string_lossy().into_owned();
    let encode_args = vec![
        "-f".to_string(),
        "lavfi".to_string(),
        "-i".to_string(),
        "color=c=red@0.5:s=64x64:d=1,format=yuva420p".to_string(),
        "-c:v".to_string(),
        "libvpx-vp9".to_string(),
        "-pix_fmt".to_string(),
        "yuva420p".to_string(),
        webm_str.clone(),
    ];
    let enc = run_child(ffmpeg, &encode_args);
    if child_failed(&enc) {
        return Item::Fail("ffmpeg_vp9_alpha", fail_reason(&enc));
    }
    let decode_args = vec![
        "-c:v".to_string(),
        "libvpx-vp9".to_string(),
        "-i".to_string(),
        webm_str,
        "-f".to_string(),
        "rawvideo".to_string(),
        "-pix_fmt".to_string(),
        "rgba".to_string(),
        "pipe:1".to_string(),
    ];
    let dec = run_child(ffmpeg, &decode_args);
    if child_failed(&dec) {
        return Item::Fail("ffmpeg_vp9_alpha", fail_reason(&dec));
    }
    if dec.stdout.is_empty() {
        Item::Fail("ffmpeg_vp9_alpha", "decoded frame is empty".to_string())
    } else {
        Item::Ok("ffmpeg_vp9_alpha")
    }
}

/// `ffprobe`: probe `dir/a.ogg` for a parsable duration > 0.
pub fn check_ffprobe(ffprobe: &Path, dir: &Path) -> Item {
    let ogg = dir.join("a.ogg");
    let ogg_str = ogg.to_string_lossy().into_owned();
    let args = vec![
        "-v".to_string(),
        "error".to_string(),
        "-show_entries".to_string(),
        "format=duration".to_string(),
        "-of".to_string(),
        "json".to_string(),
        ogg_str,
    ];
    let out = run_child(ffprobe, &args);
    if child_failed(&out) {
        return Item::Fail("ffprobe", fail_reason(&out));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let duration = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| {
            v["format"]["duration"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
        })
        .filter(|d| *d > 0.0);
    match duration {
        Some(_) => Item::Ok("ffprobe"),
        None => Item::Fail("ffprobe", "duration not parsed or <= 0".to_string()),
    }
}

// ------------------------------------------------------------------ info lines

/// `data_dir`: whether the platform data directory resolves. Never created here.
pub fn info_data_dir() -> Item {
    match crate::telegram::app_paths::current_data_dir() {
        Some(_) => Item::Info("data_dir", "found".to_string()),
        None => Item::Info("data_dir", "missing".to_string()),
    }
}

/// `api_credentials`: whether baked build-time credentials resolve. Never prints
/// the actual id/hash values.
pub fn info_api_credentials() -> Item {
    let id = crate::pick_api_id(None, option_env!("FUZZYGRAM_BUILD_API_ID"));
    let hash = crate::pick_api_hash(None, option_env!("FUZZYGRAM_BUILD_API_HASH"));
    let value = if id.is_some() && hash.is_some() {
        "baked"
    } else {
        "missing"
    };
    Item::Info("api_credentials", value.to_string())
}

/// `version`: the running package version.
pub fn info_version() -> Item {
    Item::Info("version", env!("CARGO_PKG_VERSION").to_string())
}

// ---------------------------------------------------------------- orchestration

/// Run every check, write the report and return whether it is all ok.
pub fn run(report_path: &Path) -> bool {
    let mut items = Vec::new();

    // tdjson: CLI None -> FUZZYGRAM_TDLIB env -> bundled, exactly as run_telegram
    // does. A resolution error is reported as a FAIL line, not a hard exit.
    items.push(match crate::resolve_tdlib(None) {
        Ok(path) => check_tdjson(&path),
        Err(e) => Item::Fail("tdjson", e),
    });

    // ntgcalls: resolved through the same search the connected slice uses.
    items.push(match crate::telegram::ntgcalls::resolve_library_path() {
        Ok(path) => check_ntgcalls(&path),
        Err(e) => Item::Fail("ntgcalls", e),
    });

    let temp = match tempfile::TempDir::new() {
        Ok(t) => t,
        Err(e) => {
            for name in ["ffmpeg_opus", "ffmpeg_vp9_alpha", "ffprobe"] {
                items.push(Item::Fail(name, format!("no temp dir: {e}")));
            }
            items.push(info_data_dir());
            items.push(info_api_credentials());
            items.push(info_version());
            return finish(report_path, &items);
        }
    };
    let dir = temp.path();

    // ffmpeg/ffprobe resolve through voice_record, which is what the recording
    // features actually use; do not PATH-search at check time.
    let ffmpeg = crate::telegram::voice_record::ffmpeg_path();
    items.push(check_ffmpeg_opus(&ffmpeg, dir));
    items.push(check_ffmpeg_vp9(&ffmpeg, dir));
    items.push(match crate::telegram::voice_record::ffprobe_path() {
        Some(probe) => check_ffprobe(&probe, dir),
        None => Item::Fail("ffprobe", "no ffprobe found".to_string()),
    });

    items.push(info_data_dir());
    items.push(info_api_credentials());
    items.push(info_version());

    finish(report_path, &items)
}

fn finish(report_path: &Path, items: &[Item]) -> bool {
    let text = render(items);
    print!("{text}");
    if let Err(e) = std::fs::write(report_path, &text) {
        eprintln!(
            "could not write self-check report {}: {e}",
            report_path.display()
        );
        return false;
    }
    is_all_ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    #[test]
    fn self_check_report_format() {
        let items = [
            Item::Ok("tdjson"),
            Item::Fail("ffmpeg_opus", "sine decode failed".to_string()),
            Item::Info("version", "0.1.3".to_string()),
        ];
        let text = render(&items);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "tdjson: ok");
        assert_eq!(lines[1], "ffmpeg_opus: FAIL sine decode failed");
        assert_eq!(lines[2], "version: 0.1.3");
        assert!(!is_all_ok(&items), "a FAIL line must force a nonzero exit");

        let ok = [
            Item::Ok("tdjson"),
            Item::Ok("ffmpeg_opus"),
            Item::Info("version", "0.1.3".to_string()),
        ];
        assert!(is_all_ok(&ok), "all-ok with only info lines must exit 0");
    }

    #[test]
    fn self_check_missing_tdjson_fails() {
        let missing = std::path::Path::new("/definitely/not/here/libtdjson.so");
        let item = check_tdjson(missing);
        match &item {
            Item::Fail(name, reason) => {
                assert_eq!(*name, "tdjson");
                assert!(!reason.is_empty(), "reason must be non-empty");
            }
            _ => panic!("expected a FAIL for a missing tdjson"),
        }
    }

    #[test]
    fn self_check_ffmpeg_checks_pass_with_real_ffmpeg() {
        // Only run when an absolute FUZZYGRAM_FFMPEG is set; otherwise skip.
        let ffmpeg = match std::env::var("FUZZYGRAM_FFMPEG") {
            Ok(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
            _ => return,
        };
        let temp = tempfile::TempDir::new().unwrap();
        let dir = temp.path();
        assert_eq!(check_ffmpeg_opus(&ffmpeg, dir), Item::Ok("ffmpeg_opus"));
        let ffprobe = ffmpeg.with_file_name("ffprobe");
        if ffprobe.is_file() {
            assert_eq!(check_ffprobe(&ffprobe, dir), Item::Ok("ffprobe"));
        }
        assert_eq!(check_ffmpeg_vp9(&ffmpeg, dir), Item::Ok("ffmpeg_vp9_alpha"));
    }
}
