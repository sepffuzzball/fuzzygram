//! System font discovery and user-font installation.
//!
//! [`system_font_families`] scans the system for installable fonts via `fc-list`
//! (with a bounded wait) and falls back to scanning well-known font directories.
//! [`load_font_definitions`] builds an egui [`FontDefinitions`] set that puts the
//! chosen user font first in the proportional family while keeping the egui
//! defaults (and the bundled Noto emoji fallback) after it.
//!
//! All error strings are generated without embedding any filesystem path, so no
//! secrets or user paths leak into logs.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};

use super::emoji::{add_emoji_fallback, add_rich_text_families};

/// A discovered system font: a family name and the file that provides it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFamilyEntry {
    /// Human-facing family name (as reported by fontconfig, or the file stem
    /// when scanning directories directly).
    pub family: String,
    /// Absolute path to the font file.
    pub path: PathBuf,
}

/// Enumerate system fonts that can be installed at runtime.
///
/// Runs `fc-list` with a bounded wait; if `fc-list` is missing or times out it
/// falls back to scanning `/usr/share/fonts` and `~/.local/share/fonts`. Results
/// are deduplicated by family name, sorted, and restricted to `.ttf`/`.otf`/`.ttc`.
pub fn system_font_families() -> Vec<FontFamilyEntry> {
    let mut cmd = Command::new("fc-list");
    cmd.arg("--format=%{family[0]}\t%{file}\n")
        .arg(":style=Regular")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    match run_command_limited(cmd, Duration::from_secs(3)) {
        Some(bytes) => {
            let mut entries = parse_fc_list(&String::from_utf8_lossy(&bytes));
            dedupe_and_sort(&mut entries);
            entries
        }
        None => scan_font_directories(),
    }
}

/// Parse `fc-list --format '%{family[0]}\t%{file}\n'` output.
///
/// Each line is `family<TAB>path`. Lines without both fields, or pointing at a
/// non-font file, are skipped. This is a pure function so it can be unit-tested
/// without spawning a process.
pub fn parse_fc_list(output: &str) -> Vec<FontFamilyEntry> {
    let mut out = Vec::new();
    for line in output.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, '\t');
        let family = parts.next().unwrap_or_default().trim();
        let path = parts.next().unwrap_or_default().trim();
        if family.is_empty() || path.is_empty() {
            continue;
        }
        let path = PathBuf::from(path);
        if !is_font_path(&path) {
            continue;
        }
        out.push(FontFamilyEntry {
            family: family.to_string(),
            path,
        });
    }
    out
}

/// Sorting and family-name de-duplication. The lexical sort gives a deterministic
/// order, and the first path per family (the lexicographically smallest) is kept.
pub(crate) fn dedupe_and_sort(entries: &mut Vec<FontFamilyEntry>) {
    entries.sort_by(|a, b| a.family.cmp(&b.family).then_with(|| a.path.cmp(&b.path)));
    let mut seen = HashSet::new();
    entries.retain(|e| seen.insert(e.family.clone()));
}

/// Build [`FontDefinitions`] that installs the given user font (if any) as the
/// first face of the proportional family, keeping the egui defaults and the
/// bundled Noto emoji fallback after it.
///
/// On any failure (match not found, file unreadable, or oversized) an `Err` is
/// returned and the caller can continue to use the egui defaults.
pub fn load_font_definitions(
    family: Option<&str>,
    entries: &[FontFamilyEntry],
) -> Result<FontDefinitions, String> {
    let mut fonts = FontDefinitions::default();
    add_emoji_fallback(&mut fonts);
    if let Some(name) = family {
        let entry = entries
            .iter()
            .find(|e| e.family == name)
            .ok_or_else(|| format!("font family not found: {name}"))?;
        let bytes = read_font_bytes(&entry.path)?;
        // epaint 0.33.3 panics inside `ab_glyph_font_from_font_data` on unparsable
        // bytes, so validate with the same engine up front. Failure is a path-free
        // `Err` and the caller keeps the egui defaults (never persists the selection).
        ab_glyph::FontRef::try_from_slice_and_index(&bytes, 0)
            .map_err(|_| "font data is not a valid font".to_string())?;
        let key = format!("user-font-{name}");
        fonts
            .font_data
            .insert(key.clone(), Arc::new(FontData::from_owned(bytes)));
        let faces = fonts.families.entry(FontFamily::Proportional).or_default();
        faces.insert(0, key);
    }
    add_rich_text_families(&mut fonts);
    Ok(fonts)
}

/// Install a user font (or `None` for the default) into the given context.
pub fn install(ctx: &egui::Context, family: Option<&str>) -> Result<(), String> {
    let entries = system_font_families();
    let fonts = load_font_definitions(family, &entries)?;
    ctx.set_fonts(fonts);
    Ok(())
}

/// State for the font-family picker (currently just a search filter).
#[derive(Default)]
pub struct FontPickerState {
    search: String,
}

/// Render the font-family picker.
///
/// Returns:
/// * `None` — nothing changed,
/// * `Some(None)` — the user chose the default (system) font,
/// * `Some(Some(family))` — the user chose a specific family.
pub fn font_picker_ui(
    ui: &mut egui::Ui,
    state: &mut FontPickerState,
    entries: &[FontFamilyEntry],
    current: Option<&str>,
) -> Option<Option<String>> {
    let mut out = None;
    let needle = state.search.trim().to_lowercase();
    ui.horizontal(|ui| {
        ui.label("Font:");
        ui.add(
            egui::TextEdit::singleline(&mut state.search)
                .hint_text("search families")
                .desired_width(180.0),
        );
    });
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt("font_family_list")
        .max_height(220.0)
        .show(ui, |ui| {
            if ui
                .selectable_label(current.is_none(), "Default (system)")
                .clicked()
            {
                out = Some(None);
            }
            let mut shown = 0;
            for entry in entries {
                if !needle.is_empty() && !entry.family.to_lowercase().contains(&needle) {
                    continue;
                }
                shown += 1;
                if ui
                    .selectable_label(current == Some(entry.family.as_str()), &entry.family)
                    .clicked()
                {
                    out = Some(Some(entry.family.clone()));
                }
            }
            if shown == 0 {
                ui.weak("No matching fonts");
            }
        });
    out
}

/// Run a command and capture its stdout, waiting at most `timeout`.
///
/// If the child does not finish in time it is killed and `None` is returned, so a
/// hung `fc-list` never blocks startup. The reader thread owns only stdout and reads
/// at most [`MAX_COMMAND_OUTPUT`] bytes; the caller keeps the [`std::process::Child`]
/// and polls `try_wait` with short sleeps until the deadline, then kills and reaps.
/// No lock is held across the wait, so the child can always be killed.
const MAX_COMMAND_OUTPUT: u64 = 4 * 1024 * 1024;

fn run_command_limited(mut cmd: Command, timeout: Duration) -> Option<Vec<u8>> {
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    // Reader thread: reads only stdout, bounded, then reports the bytes. It never
    // touches the child, so the caller can kill/wait concurrently.
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(out) = stdout {
            let mut limited = out.take(MAX_COMMAND_OUTPUT);
            let _ = limited.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
    rx.recv().ok()
}

fn read_font_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|_| "font file is unreadable".to_string())?;
    if meta.len() > 30 * 1024 * 1024 {
        return Err("font file is too large".to_string());
    }
    std::fs::read(path).map_err(|_| "font file is unreadable".to_string())
}

fn scan_font_directories() -> Vec<FontFamilyEntry> {
    let mut paths = Vec::new();
    let mut dirs = vec![PathBuf::from("/usr/share/fonts")];
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        dirs.push(PathBuf::from(home).join(".local/share/fonts"));
    }
    for dir in &dirs {
        scan_font_dir(dir, &mut paths, 2000);
    }
    let mut entries: Vec<FontFamilyEntry> = paths
        .into_iter()
        .map(|path| {
            let family = path
                .file_stem()
                .and_then(OsStr::to_str)
                .map(str::to_string)
                .unwrap_or_else(|| "Font".to_string());
            FontFamilyEntry { family, path }
        })
        .collect();
    dedupe_and_sort(&mut entries);
    entries
}

fn scan_font_dir(dir: &Path, paths: &mut Vec<PathBuf>, cap: usize) {
    if paths.len() >= cap {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if paths.len() >= cap {
            return;
        }
        let path = entry.path();
        if path.is_dir() {
            scan_font_dir(&path, paths, cap);
        } else if is_font_path(&path) {
            paths.push(path);
        }
    }
}

fn is_font_path(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled_emoji_path() -> PathBuf {
        PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/fonts/noto-emoji/NotoEmoji.ttf"
        ))
    }

    #[test]
    fn fc_list_parser_keeps_font_lines_and_skips_junk() {
        let out = concat!(
            "DejaVu Sans\t/usr/share/fonts/dejavu/DejaVuSans.ttf\n",
            "Liberation Mono\t/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf\n",
            "\t/usr/share/fonts/missing-family.ttf\n",
            "NoPath\t\n",
            "BadExt\t/usr/share/fonts/foo.woff\n",
            "weird\t/mnt/data/some.otf\n",
            "\n",
        );
        let entries = parse_fc_list(out);
        // Only the three well-formed font lines are kept; missing family/path,
        // a bad extension, and the blank line are skipped.
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().any(|e| e.family == "DejaVu Sans"));
        assert!(entries.iter().any(|e| e.family == "Liberation Mono"));
        assert!(
            entries
                .iter()
                .any(|e| e.family == "weird" && e.path.ends_with("some.otf"))
        );
    }

    #[test]
    fn font_definitions_keep_the_emoji_fallback() {
        let entries = vec![FontFamilyEntry {
            family: "TestEmoji".to_string(),
            path: bundled_emoji_path(),
        }];
        let fonts = load_font_definitions(Some("TestEmoji"), &entries).unwrap();
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                for id in [
                    egui::FontId::proportional(15.0),
                    egui::FontId::monospace(15.0),
                ] {
                    // Latin falls through to the egui defaults, emoji to the fallback.
                    assert!(fonts.has_glyphs(&id, "Chat text 🫠🫡🤍🦦"));
                }
            });
        });
    }

    #[test]
    fn load_font_definitions_without_a_family_is_the_default() {
        let fonts = load_font_definitions(None, &[]).unwrap();
        // A user font must only appear when a family is requested.
        assert!(
            !fonts
                .families
                .get(&FontFamily::Proportional)
                .unwrap()
                .iter()
                .any(|f| f.starts_with("user-font-"))
        );
        // The emoji fallback is still present.
        assert!(
            fonts
                .families
                .get(&FontFamily::Proportional)
                .unwrap()
                .iter()
                .any(|f| f == "Fuzzygram Noto Emoji")
        );
    }

    #[test]
    fn load_font_definitions_reports_unknown_family() {
        let err = load_font_definitions(Some("Nope"), &[]).unwrap_err();
        assert!(err.contains("Nope"));
    }

    #[test]
    fn oversized_font_is_rejected_without_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.ttf");
        std::fs::write(&path, vec![0u8; 33 * 1024 * 1024]).unwrap();
        let entries = vec![FontFamilyEntry {
            family: "Big".to_string(),
            path,
        }];
        let err = load_font_definitions(Some("Big"), &entries).unwrap_err();
        assert!(!err.contains("big.ttf"));
        assert!(err.contains("large"));
    }

    #[test]
    fn invalid_font_bytes_are_rejected_instead_of_panicking() {
        // epaint 0.33.3 panics in `ab_glyph_font_from_font_data` on unparsable bytes;
        // the pre-validation must turn that into an `Err` (path-free) so the caller
        // keeps the egui defaults.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("truncated.ttf");
        std::fs::write(&path, b"not a real ttf").unwrap();
        let entries = vec![FontFamilyEntry {
            family: "Truncated".to_string(),
            path,
        }];
        let err = load_font_definitions(Some("Truncated"), &entries).unwrap_err();
        assert!(err.contains("valid font"));
        assert!(!err.contains("truncated.ttf"));
    }

    #[test]
    fn run_command_limited_kills_a_hung_child_within_the_deadline() {
        use std::time::Instant;
        // `sh -c 'exec >&-; sleep 5'` closes its stdout and then sleeps; it must not
        // block past the deadline. Limited to 300 ms; allow slack for scheduling.
        let started = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("exec >&-; sleep 5")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let out = run_command_limited(cmd, Duration::from_millis(300));
        assert_eq!(out, None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a hung child must be killed, not waited on forever"
        );
    }

    #[test]
    fn system_scan_and_install_do_not_panic() {
        // Must not depend on a specific system font set; it just has to run.
        let entries = system_font_families();
        let ctx = egui::Context::default();
        // Installing the default (no user font) must succeed.
        assert!(install(&ctx, None).is_ok());
        // Whatever the scan returned, every entry must be well-formed.
        for entry in &entries {
            assert!(!entry.family.is_empty());
            assert!(entry.path.extension().is_some());
        }
    }

    #[test]
    fn font_picker_smoke_runs_with_fake_entries() {
        let fake = vec![
            FontFamilyEntry {
                family: "Alpha Sans".to_string(),
                path: "/fake/alpha.ttf".into(),
            },
            FontFamilyEntry {
                family: "Beta Mono".to_string(),
                path: "/fake/beta.otf".into(),
            },
        ];
        let ctx = egui::Context::default();
        let mut state = FontPickerState::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                // No selection change when nothing is clicked.
                let out = font_picker_ui(ui, &mut state, &fake, None);
                assert!(out.is_none());
                // Searching filters the list, still nothing selected.
                state.search = "beta".to_string();
                let out = font_picker_ui(ui, &mut state, &fake, None);
                assert!(out.is_none());
                state.search.clear();
            });
        });
    }
}
