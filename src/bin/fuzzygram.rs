#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! Fuzzygram local-catalog desktop prototype.
//!
//! This binary is gated behind the `desktop` Cargo feature so normal library
//! builds stay independent of eframe. It is a metadata-only organizer: it shows
//! the catalog stored in SQLite and never contacts Telegram or plays media.
//!
//! Run with `--demo` for an in-memory seeded catalog, or `--db PATH` for a
//! persistent catalog (which is never seeded). Opaque refs supplied by the user
//! in persistent mode are demonstrated as keys only; this prototype does not
//! claim they resolve to real Telegram media.

mod telegram;
mod ui;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use fuzzygram::{
    AnimationRef, Catalog, Collection, CollectionId, CollectionKind, Error, Folder, FolderId,
    FolderKind, PackRef, StickerRef,
};
use telegram::accounts::{self, AccountRegistry};
use telegram::chat_folders::ChatListId;
use telegram::client::TdConfig;
use telegram::filters::Matcher;
use telegram::local_chats::{LocalChats, LocalChatsStore};
use telegram::media_prefs::MediaPrefs;
use telegram::message_menu::{self, MenuItemId};
use telegram::message_prefs::{
    MAX_REPLACEMENTS, MAX_TEMPLATES, MenuItemPref, MessagePrefs, Replacement, ShortcutOverride,
    Template, TimeFormat,
};
use telegram::model::AuthState;
use telegram::notify_service;
use telegram::privacy_prefs::{
    FilterAction, FilterRule, FilterScope, KeywordAlert, MAX_FILTERS, MAX_KEYWORD_ALERTS,
    MAX_PATTERN_CHARS, NotificationRedaction, PrivacyPrefs,
};
use telegram::session::{
    AvatarTarget, ChatPaneMode, PackCopyTarget, TelegramSession, avatar_color, initials,
};
use telegram::settings_presets::{self, PresetsUi, SettingsSnapshot};
use telegram::settings_search::{SettingsNav, SettingsSection};
use telegram::shortcuts::{self, ShortcutAction};
use telegram::startup::{self, LastOpened, StartupPrefs, StartupTarget};
use telegram::td_hub::TdHub;
use telegram::translate::LanguagePrefs;
use telegram::update_check::{
    UpdateCheckService, UpdateOutcome, UpdatePrefs, check_due, current_version, env_check_disabled,
};
use ui::appearance::{AppearancePrefs, BubbleShape, Density};
use ui::fonts::{self, FontFamilyEntry, FontPickerState};
use ui::launcher_badge::LauncherBadge;
use ui::theme::Theme;
use ui::tray::{self, CloseAction, Tray, TrayEvent, TrayPrefs};
use ui::wallpaper::{self, GradientPreset, PatternPreset, SolidPreset, Wallpaper};
use ui::{
    DragPayload, DropTarget, can_accept, dispatch_drop, draggable_label_ui, drop_zone_ui,
    primary_drop, sample_tiles,
};

/// Shown at the top of every view so nobody mistakes this for a live client.
const LOCAL_ONLY_NOTE: &str = "Local metadata only — no Telegram connection, no media playback.";

/// The radius (px) of the round active-account avatar button. 18 px fits the 64 px
/// rail content width (68 px rail minus the 2 px inner margin on each side).
const ACCOUNT_AVATAR_RADIUS: f32 = 18.0;

/// Below this window width the single-pane narrow layout is used (no rail or list
/// side panel).
const NARROW_WIDTH: f32 = 720.0;
/// From this window width the media drawer gets a side panel; below it an open
/// drawer replaces the chat body (the compact drawer).
const DRAWER_SIDEBAR_MIN_WIDTH: f32 = 900.0;
/// The minimum width of a resizable side panel (chat list or media drawer).
const SIDEBAR_MIN_WIDTH: f32 = 200.0;
/// The chat view width the wide dual-sidebar layout (chat list + drawer) keeps free.
const CENTER_TARGET_WIDTH: f32 = 360.0;

/// The chat-list cap in the wide dual-sidebar layout: the window minus the rail, the
/// target center width and the drawer's minimum, never below the panel minimum.
fn dual_sidebar_list_cap(window_width: f32, rail_width: f32) -> f32 {
    (window_width - rail_width - CENTER_TARGET_WIDTH - SIDEBAR_MIN_WIDTH).max(SIDEBAR_MIN_WIDTH)
}

/// The drawer cap in the wide dual-sidebar layout, measured against the width the
/// rail and chat list actually left, so the center keeps its target width.
fn dual_sidebar_drawer_cap(available_width: f32) -> f32 {
    (available_width - CENTER_TARGET_WIDTH).max(SIDEBAR_MIN_WIDTH)
}

/// One entry in the active-account avatar popup menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountMenuEntry {
    /// Switch to the account slot.
    Switch(u32),
    /// Register a new account (shown only while under the hard cap).
    AddAccount,
    /// Open the settings modal.
    Settings,
}

/// Build the notification-service plumbing: the tap channel and the shared state,
/// and spawn the `fznotify` worker thread. Returns the shared state and the
/// channel sender so per-account clients can be tapped and the host can publish
/// presence/prefs. The sink and sound player live in the shared state (the
/// service reads them on every dispatch); tests replace them after construction.
fn start_fznotify(
    wake: Arc<dyn Fn() + Send + Sync>,
) -> (Arc<notify_service::SharedState>, notify_service::NotifyTap) {
    let (notify_tx, notify_rx) = std::sync::mpsc::channel::<(u32, notify_service::NotifyInput)>();
    let shared = Arc::new(notify_service::SharedState::new());
    // Wire the real toast sink to forward resolved actions back through the tap.
    notify_service::set_toast_tap(&shared, notify_tx.clone());
    let service = notify_service::spawn(notify_rx, shared.clone(), wake);
    // Detach: the thread owns its sink/player and keeps processing until the
    // channel(s) close (the last client sender dropped).
    drop(service);
    (shared, notify_tx)
}

// ------------------------------------------------------------------ small refs

fn anim(value: &str) -> AnimationRef {
    AnimationRef::new(value).expect("demo animation ref")
}

fn pack(value: &str) -> PackRef {
    PackRef::new(value).expect("demo pack ref")
}

fn sticker(value: &str) -> StickerRef {
    StickerRef::new(value).expect("demo sticker ref")
}

// ----------------------------------------------------------------- CLI modes

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// In-memory, seeded with a sample catalog.
    Demo,
    /// Persistent catalog at the given path (never seeded).
    Db(PathBuf),
    /// Connected Telegram slice. The paths may be supplied on the CLI or via env
    /// or resolved from built-in defaults/bundled resources; they are validated
    /// before the client starts. With no arguments this is the default mode.
    Telegram {
        tdlib: Option<PathBuf>,
        session_dir: Option<PathBuf>,
    },
    /// Usage explicitly requested via `--help`/`-h`.
    Help,
    /// Hidden packaging/release mode: write the app icon set to DIR and exit.
    ExportIcons(PathBuf),
    /// Hidden packaging/release mode: write a runtime self-check report to REPORT.
    SelfCheck(PathBuf),
}

fn parse_args(args: &[String]) -> Result<Mode, String> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        return Ok(Mode::Help);
    }
    // Hidden packaging/release modes: exactly one value argument and no other
    // flags may be combined; anything else (missing value, an extra flag before or
    // after) is an error. These run before eframe/TDLib, so `--help` still wins.
    if args.first().map(String::as_str) == Some("--export-icons") {
        return match args {
            [_, value] => Ok(Mode::ExportIcons(PathBuf::from(value))),
            _ => Err("--export-icons takes exactly one DIR and no other flags".to_string()),
        };
    }
    if args.first().map(String::as_str) == Some("--self-check") {
        return match args {
            [_, value] => Ok(Mode::SelfCheck(PathBuf::from(value))),
            _ => Err("--self-check takes exactly one REPORT and no other flags".to_string()),
        };
    }
    let mut demo = false;
    let mut db = None;
    let mut telegram = false;
    let mut tdlib = None;
    let mut session_dir = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--db" => {
                let path = iter
                    .next()
                    .ok_or_else(|| "--db requires a PATH argument".to_string())?;
                if db.is_some() {
                    return Err("--db given more than once".to_string());
                }
                db = Some(PathBuf::from(path));
            }
            "--telegram" => telegram = true,
            "--tdlib" => {
                let path = iter
                    .next()
                    .ok_or_else(|| "--tdlib requires a PATH argument".to_string())?;
                if tdlib.is_some() {
                    return Err("--tdlib given more than once".to_string());
                }
                tdlib = Some(PathBuf::from(path));
            }
            "--session-dir" => {
                let path = iter
                    .next()
                    .ok_or_else(|| "--session-dir requires a PATH argument".to_string())?;
                if session_dir.is_some() {
                    return Err("--session-dir given more than once".to_string());
                }
                session_dir = Some(PathBuf::from(path));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if telegram {
        if demo || db.is_some() {
            return Err("choose one of --telegram, --demo, or --db PATH".to_string());
        }
        return Ok(Mode::Telegram { tdlib, session_dir });
    }
    if tdlib.is_some() || session_dir.is_some() {
        return Err("--tdlib and --session-dir require --telegram".to_string());
    }
    match (demo, db) {
        (true, None) => Ok(Mode::Demo),
        (false, Some(path)) => Ok(Mode::Db(path)),
        (false, None) => Ok(Mode::Telegram { tdlib, session_dir }),
        (true, Some(_)) => Err("choose either --demo or --db PATH, not both".to_string()),
    }
}

fn print_usage() {
    eprintln!(
        "fuzzygram — Telegram desktop preview and offline media organizer\n\
         \n\
         Usage:\n\
         \x20 fuzzygram                     connect to Telegram using built-in defaults\n\
         \x20 fuzzygram --demo              open an in-memory catalog seeded with sample data\n\
         \x20 fuzzygram --db PATH           open (creating if needed) the persistent catalog at PATH\n\
         \x20 fuzzygram --telegram --tdlib PATH --session-dir PATH\n\
         \x20                              connect to Telegram via the loaded libtdjson\n\
         \n\
         Telegram mode resolution (first hit wins):\n\
         \x20 --tdlib PATH          absolute path to libtdjson, else\n\
         \x20 FUZZYGRAM_TDLIB       absolute path environment variable, else bundled libtdjson\n\
         \x20 --session-dir PATH    absolute path to the session directory, else\n\
         \x20 FUZZYGRAM_SESSION_DIR  absolute path environment variable, else the per-user\n\
         \x20                        data directory (XDG / Application Support / APPDATA)\n\
         \n\
         Environment variables:\n\
         \x20 FUZZYGRAM_API_ID          Telegram client api_id (int32)\n\
         \x20 FUZZYGRAM_API_HASH        Telegram client api_hash\n\
         \x20 FUZZYGRAM_BUILD_API_ID    build-time default api_id (used when no runtime value)\n\
         \x20 FUZZYGRAM_BUILD_API_HASH  build-time default api_hash\n\
         \x20 FUZZYGRAM_TDLIB_DB_KEY    secret text used as the local DB encryption key, else\n\
         \x20                           <session-dir>/tdlib_db_key, else a random key is generated\n\
         \x20 FUZZYGRAM_NTGCALLS        absolute path to the ntgcalls library\n\
         \x20 FUZZYGRAM_FFMPEG          absolute path to ffmpeg\n\
         \x20 FUZZYGRAM_FFPROBE         absolute path to ffprobe\n\
         \x20 FUZZYGRAM_OPENCC          path to the opencc binary\n\
         \n\
         --help or -h prints this usage.\n\
         Ref keys are opaque and are not claimed to resolve to real media."
    );
}

// -------------------------------------------------------------- demo seeding

fn seed_demo(cat: &Catalog) {
    // GIF tree: Memes -> Pokémon -> Pikachu, and Office -> Tableflip.
    let memes = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    let pokemon = cat
        .create_folder(FolderKind::Gif, "Pokémon", Some(memes))
        .unwrap();
    let pikachu_folder = cat
        .create_folder(FolderKind::Gif, "Pikachu", Some(pokemon))
        .unwrap();
    let office = cat.create_folder(FolderKind::Gif, "Office", None).unwrap();
    let tableflip = cat
        .create_folder(FolderKind::Gif, "Tableflip", Some(office))
        .unwrap();

    let pikachu_gif = anim("demo://gif/pikachu");
    let tableflip_gif = anim("demo://gif/tableflip");
    // The same animation can be filed in more than one folder without aliasing.
    cat.file_gif(pikachu_folder, &pikachu_gif).unwrap();
    cat.file_gif(memes, &pikachu_gif).unwrap();
    cat.file_gif(tableflip, &tableflip_gif).unwrap();
    cat.file_gif(office, &tableflip_gif).unwrap();

    // Sticker tree: SFW and Memes roots.
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let memes_sticker = cat
        .create_folder(FolderKind::Sticker, "Memes", None)
        .unwrap();

    // A source pack with an individual sticker hidden (local preference only).
    let source = cat
        .file_source_pack(sfw, &pack("demo://pack/pokemon"), "Pokémon Pack")
        .unwrap();
    let pikachu = sticker("demo://sticker/pikachu");
    let eevee = sticker("demo://sticker/eevee");
    cat.add_sticker(source, &pikachu).unwrap();
    cat.add_sticker(source, &pikachu).unwrap(); // idempotent
    cat.add_sticker(source, &eevee).unwrap();
    cat.add_sticker(source, &sticker("demo://sticker/raichu"))
        .unwrap();
    cat.set_sticker_hidden(source, &pikachu, true).unwrap();

    // A second source pack with its own stickers so cross-source curation is
    // demonstrable (a curated pack may pull from more than one source pack).
    let gen1 = cat
        .file_source_pack(memes_sticker, &pack("demo://pack/gen1"), "Gen 1")
        .unwrap();
    let bulbasaur = sticker("demo://sticker/bulbasaur");
    cat.add_sticker(gen1, &bulbasaur).unwrap();
    cat.add_sticker(gen1, &sticker("demo://sticker/charmander"))
        .unwrap();

    // A curated local pack that references sticker refs from both source packs;
    // the sticker hidden in the Pokémon pack is still visible here (hiding is
    // independent and never affects a curated pack).
    let curated = cat.file_local_pack(sfw, "Eevee").unwrap();
    cat.add_sticker(curated, &eevee).unwrap();
    cat.add_sticker(curated, &sticker("demo://sticker/pikachu"))
        .unwrap();
    cat.add_sticker(curated, &bulbasaur).unwrap();

    // Seed the library roots so the media drawer has visible samples immediately.
    cat.save_gif(&pikachu_gif).unwrap();
    cat.save_gif(&tableflip_gif).unwrap();
    cat.save_sticker(&sticker("demo://sticker/raichu")).unwrap();
}

// -------------------------------------------------------------- tree helpers

#[derive(Clone)]
struct TreeNode {
    folder: Folder,
    children: Vec<TreeNode>,
}

fn build_tree(cat: &Catalog, kind: FolderKind) -> std::result::Result<Vec<TreeNode>, Error> {
    let mut out = Vec::new();
    for folder in cat.list_root_folders(kind)? {
        out.push(build_node(cat, folder)?);
    }
    Ok(out)
}

fn build_node(cat: &Catalog, folder: Folder) -> std::result::Result<TreeNode, Error> {
    let mut children = Vec::new();
    for child in cat.children(folder.id)? {
        children.push(build_node(cat, child)?);
    }
    Ok(TreeNode { folder, children })
}

fn render_tree_ui(
    ui: &mut egui::Ui,
    nodes: &[TreeNode],
    selected: Option<FolderId>,
    out_clicked: &mut Option<FolderId>,
    out_drops: &mut Vec<(DropTarget, Arc<DragPayload>)>,
    cat: &Catalog,
    depth: usize,
) {
    for node in nodes {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 20.0), egui::Sense::click());
        let hovering = response.dnd_hover_payload::<DragPayload>();
        let released = primary_drop(&response);
        if let Some(payload) = released {
            out_drops.push((DropTarget::Folder(node.folder.id), payload));
        }
        let target = DropTarget::Folder(node.folder.id);
        let ok = hovering
            .as_ref()
            .is_some_and(|p| can_accept(cat, p, target));
        let wrong = hovering.is_some() && !ok;
        let is_selected = selected == Some(node.folder.id);
        let bg = if is_selected {
            ui.visuals().selection.bg_fill
        } else if ok {
            egui::Color32::from_rgb(45, 90, 50)
        } else if wrong {
            egui::Color32::from_rgb(110, 50, 50)
        } else {
            egui::Color32::TRANSPARENT
        };
        if bg != egui::Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 2.0, bg);
        }
        let indent = depth as f32 * 16.0;
        let text_color = if wrong {
            egui::Color32::from_rgb(255, 120, 120)
        } else {
            ui.visuals().text_color()
        };
        ui.painter().text(
            egui::pos2(rect.left() + indent + 4.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &node.folder.name,
            egui::FontId::proportional(14.0),
            text_color,
        );
        if response.clicked() {
            *out_clicked = Some(node.folder.id);
        }
        render_tree_ui(
            ui,
            &node.children,
            selected,
            out_clicked,
            out_drops,
            cat,
            depth + 1,
        );
    }
}

fn all_folders(cat: &Catalog, kind: FolderKind) -> std::result::Result<Vec<Folder>, Error> {
    let mut out = Vec::new();
    let mut stack = cat.list_root_folders(kind)?;
    while let Some(folder) = stack.pop() {
        out.push(folder.clone());
        stack.extend(cat.children(folder.id)?);
    }
    Ok(out)
}

fn subtree_ids(cat: &Catalog, root: FolderId) -> std::result::Result<HashSet<i64>, Error> {
    let mut out = HashSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        out.insert(id.as_i64());
        for child in cat.children(id)? {
            stack.push(child.id);
        }
    }
    Ok(out)
}

fn move_candidates(
    cat: &Catalog,
    folder: FolderId,
    kind: FolderKind,
) -> std::result::Result<Vec<Folder>, Error> {
    let excluded = subtree_ids(cat, folder)?;
    let all = all_folders(cat, kind)?;
    Ok(all
        .into_iter()
        .filter(|f| !excluded.contains(&f.id.as_i64()))
        .collect())
}

fn kind_label(kind: FolderKind) -> &'static str {
    match kind {
        FolderKind::Gif => "GIF",
        FolderKind::Sticker => "Sticker",
    }
}

fn pack_kind_label(kind: CollectionKind) -> &'static str {
    match kind {
        CollectionKind::Source => "source",
        CollectionKind::Local => "curated",
    }
}

fn err_str(r: std::result::Result<(), Error>) -> std::result::Result<(), String> {
    r.map_err(|e| e.to_string())
}

/// Saves a sample tile's media to the matching root, shared by the button and the
/// right-click menu so neither duplicates the storage call.
fn save_sample_tile(cat: &Catalog, payload: &DragPayload) -> std::result::Result<(), String> {
    match payload {
        DragPayload::Gif(animation) => cat.save_gif(animation).map_err(|e| e.to_string()),
        DragPayload::Sticker(sticker) => cat.save_sticker(sticker).map_err(|e| e.to_string()),
    }
}

/// Where a saved media row was reached from; used only to scope the remove action.
#[derive(Clone, Copy)]
enum SavedLocation {
    Root,
    Folder(FolderId),
}

// ---------------------------------------------------------------------- app

struct CatalogApp {
    catalog: Catalog,
    title: String,

    gif_tree: Vec<TreeNode>,
    sticker_tree: Vec<TreeNode>,

    selected_folder: Option<FolderId>,
    selected_pack: Option<CollectionId>,
    selected_root: Option<FolderKind>,
    pending_drops: Vec<(DropTarget, Arc<DragPayload>)>,
    last_selected_folder: Option<FolderId>,
    rename_name: String,
    new_folder_name: String,
    new_root_gif_name: String,
    new_root_sticker_name: String,

    gif_ref_input: String,
    pack_ref_input: String,
    pack_name_input: String,
    curated_name_input: String,

    attach_pack_choice: Option<CollectionId>,
    curation_target: Option<CollectionId>,
    sticker_ref_input: String,
    move_target: Option<FolderId>,
    show_hidden: bool,
    gif_share_targets: Vec<Option<FolderId>>,

    status: Option<std::result::Result<(), String>>,
}

impl CatalogApp {
    fn new(cc: &eframe::CreationContext, catalog: Catalog, title: String) -> Self {
        // Emoji fallback for the offline organizer too, so any inline emoji is legible.
        ui::emoji::install(&cc.egui_ctx);
        let mut status = None;
        let gif_tree = match build_tree(&catalog, FolderKind::Gif) {
            Ok(tree) => tree,
            Err(e) => {
                status = Some(Err(e.to_string()));
                Vec::new()
            }
        };
        let sticker_tree = match build_tree(&catalog, FolderKind::Sticker) {
            Ok(tree) => tree,
            Err(e) => {
                status = Some(Err(e.to_string()));
                Vec::new()
            }
        };
        Self {
            catalog,
            title,
            gif_tree,
            sticker_tree,
            selected_folder: None,
            selected_pack: None,
            selected_root: None,
            pending_drops: Vec::new(),
            last_selected_folder: None,
            rename_name: String::new(),
            new_folder_name: String::new(),
            new_root_gif_name: String::new(),
            new_root_sticker_name: String::new(),
            gif_ref_input: String::new(),
            pack_ref_input: String::new(),
            pack_name_input: String::new(),
            curated_name_input: String::new(),
            attach_pack_choice: None,
            curation_target: None,
            sticker_ref_input: String::new(),
            move_target: None,
            show_hidden: false,
            gif_share_targets: Vec::new(),
            status,
        }
    }

    fn set_status(&mut self, result: std::result::Result<(), String>) {
        // Always surface the result but never leave a stale error for long.
        self.status = Some(result);
    }

    fn refresh_trees(&mut self) {
        match build_tree(&self.catalog, FolderKind::Gif) {
            Ok(tree) => self.gif_tree = tree,
            Err(e) => {
                self.gif_tree = Vec::new();
                self.set_status(Err(e.to_string()));
            }
        }
        match build_tree(&self.catalog, FolderKind::Sticker) {
            Ok(tree) => self.sticker_tree = tree,
            Err(e) => {
                self.sticker_tree = Vec::new();
                self.set_status(Err(e.to_string()));
            }
        }
    }

    fn folder_name(&self, id: FolderId) -> Option<String> {
        self.catalog.folder(id).ok().map(|f| f.name)
    }

    fn show_banner(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("fuzzygram");
            ui.label(&self.title);
        });
        ui.weak(LOCAL_ONLY_NOTE);
        if let Some(result) = &self.status {
            match result {
                Ok(()) => {
                    ui.label(egui::RichText::new("done").color(egui::Color32::DARK_GREEN));
                }
                Err(message) => {
                    ui.label(
                        egui::RichText::new(format!("Error: {message}")).color(egui::Color32::RED),
                    );
                }
            }
        }
        ui.separator();
    }

    fn nav_panel(&mut self, ui: &mut egui::Ui) {
        // ---- Media drawer: the two library roots, distinct from child folders.
        ui.heading("Media drawer");
        let gif_count = match self.catalog.gifs_in_root() {
            Ok(v) => v.len(),
            Err(e) => {
                self.set_status(Err(e.to_string()));
                0
            }
        };
        let sticker_count = match self.catalog.stickers_in_root() {
            Ok(v) => v.len(),
            Err(e) => {
                self.set_status(Err(e.to_string()));
                0
            }
        };
        if ui
            .selectable_label(
                self.selected_root == Some(FolderKind::Gif),
                format!("GIF library root ({gif_count})"),
            )
            .clicked()
        {
            self.selected_root = Some(FolderKind::Gif);
            self.selected_folder = None;
            self.selected_pack = None;
            self.last_selected_folder = None;
        }
        if ui
            .selectable_label(
                self.selected_root == Some(FolderKind::Sticker),
                format!("Sticker library root ({sticker_count})"),
            )
            .clicked()
        {
            self.selected_root = Some(FolderKind::Sticker);
            self.selected_folder = None;
            self.selected_pack = None;
            self.last_selected_folder = None;
        }
        ui.weak("Roots are membership views, not reserved folders.");
        ui.separator();

        // ---- Folder trees (both are drop targets too).
        ui.heading("GIF folders");
        let mut clicked: Option<FolderId> = None;
        render_tree_ui(
            ui,
            &self.gif_tree,
            self.selected_folder,
            &mut clicked,
            &mut self.pending_drops,
            &self.catalog,
            0,
        );
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut self.new_root_gif_name);
            let name = self.new_root_gif_name.clone();
            if ui.button("+ GIF root").clicked() {
                self.create_root(FolderKind::Gif, &name);
            }
        });
        ui.separator();
        ui.heading("Sticker folders");
        render_tree_ui(
            ui,
            &self.sticker_tree,
            self.selected_folder,
            &mut clicked,
            &mut self.pending_drops,
            &self.catalog,
            0,
        );
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut self.new_root_sticker_name);
            let name = self.new_root_sticker_name.clone();
            if ui.button("+ Sticker root").clicked() {
                self.create_root(FolderKind::Sticker, &name);
            }
        });

        if let Some(id) = clicked {
            self.selected_folder = Some(id);
            self.selected_pack = None;
            self.selected_root = None;
            self.last_selected_folder = None;
        }
    }

    fn create_root(&mut self, kind: FolderKind, name: &str) {
        if name.is_empty() {
            return;
        }
        match self.catalog.create_folder(kind, name, None) {
            Ok(id) => {
                self.selected_folder = Some(id);
                self.selected_pack = None;
                self.last_selected_folder = None;
                match kind {
                    FolderKind::Gif => self.new_root_gif_name.clear(),
                    FolderKind::Sticker => self.new_root_sticker_name.clear(),
                }
                self.set_status(Ok(()));
            }
            Err(e) => self.set_status(Err(e.to_string())),
        }
    }

    fn prefill_rename(&mut self, id: FolderId, name: &str) {
        if self.last_selected_folder != Some(id) {
            self.rename_name = name.to_string();
            self.last_selected_folder = Some(id);
        }
    }

    fn folder_view(&mut self, ui: &mut egui::Ui, folder_id: FolderId) {
        let folder = match self.catalog.folder(folder_id) {
            Ok(folder) => folder,
            Err(_) => {
                self.selected_folder = None;
                ui.label("Selected folder no longer exists.");
                return;
            }
        };
        ui.heading(format!("{} — {}", kind_label(folder.kind), folder.name));
        self.prefill_rename(folder_id, &folder.name);

        // This folder is a drop target for media of the matching kind.
        let target = DropTarget::Folder(folder_id);
        let drop_label = match folder.kind {
            FolderKind::Gif => "Drop a GIF here to add it to this GIF folder",
            FolderKind::Sticker => "Drop a sticker here to add it to this sticker folder",
        };
        if let Some(payload) = drop_zone_ui(ui, drop_label, &self.catalog, target) {
            self.pending_drops.push((target, payload));
        }

        ui.horizontal(|ui| {
            ui.label("Rename:");
            ui.text_edit_singleline(&mut self.rename_name);
            if ui.button("Rename").clicked() {
                let r = err_str(self.catalog.rename_folder(folder_id, &self.rename_name));
                self.set_status(r);
            }
        });

        ui.horizontal(|ui| {
            ui.label("New subfolder:");
            ui.text_edit_singleline(&mut self.new_folder_name);
            if ui.button("Create here").clicked() {
                match self.catalog.create_folder(
                    folder.kind,
                    &self.new_folder_name,
                    Some(folder_id),
                ) {
                    Ok(child) => {
                        self.selected_folder = Some(child);
                        self.last_selected_folder = None;
                        self.new_folder_name.clear();
                        self.set_status(Ok(()));
                    }
                    Err(e) => self.set_status(Err(e.to_string())),
                }
            }
        });

        self.move_folder_ui(ui, folder_id, folder.kind);
        ui.separator();

        match folder.kind {
            FolderKind::Gif => self.gif_contents(ui, folder_id),
            FolderKind::Sticker => self.sticker_contents(ui, folder_id),
        }
    }

    fn move_folder_ui(&mut self, ui: &mut egui::Ui, folder_id: FolderId, kind: FolderKind) {
        let candidates = match move_candidates(&self.catalog, folder_id, kind) {
            Ok(candidates) => candidates,
            Err(e) => {
                self.set_status(Err(e.to_string()));
                Vec::new()
            }
        };
        ui.collapsing("Move folder", |ui| {
            if !candidates.is_empty() {
                if let Some(target) = self.move_target
                    && !candidates.iter().any(|f| f.id == target)
                {
                    self.move_target = None;
                }
                let label = self
                    .move_target
                    .and_then(|id| self.folder_name(id))
                    .unwrap_or_else(|| "choose destination…".to_string());
                ui.horizontal(|ui| {
                    ui.label("Destination:");
                    egui::ComboBox::from_id_salt("move_folder")
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            for candidate in &candidates {
                                ui.selectable_value(
                                    &mut self.move_target,
                                    Some(candidate.id),
                                    &candidate.name,
                                );
                            }
                            ui.selectable_value(&mut self.move_target, None, "root");
                        });
                    if ui.button("Move here").clicked() {
                        let r = err_str(self.catalog.move_folder(folder_id, self.move_target));
                        self.set_status(r);
                    }
                });
            } else {
                ui.label("No other folder in this tree — this is the only one.");
            }
        });
    }

    fn gif_contents(&mut self, ui: &mut egui::Ui, folder_id: FolderId) {
        ui.heading("GIFs");
        let gifs = match self.catalog.gifs_in_folder(folder_id) {
            Ok(gifs) => gifs,
            Err(e) => {
                self.set_status(Err(e.to_string()));
                return;
            }
        };
        ui.horizontal(|ui| {
            ui.label("Animation ref:");
            ui.text_edit_singleline(&mut self.gif_ref_input);
            if ui.button("Add GIF").clicked() {
                match AnimationRef::new(self.gif_ref_input.clone()) {
                    Ok(animation) => {
                        let r = err_str(self.catalog.file_gif(folder_id, &animation));
                        self.set_status(r);
                    }
                    Err(e) => self.set_status(Err(e.to_string())),
                }
            }
        });

        ui.separator();
        let share_options: Vec<Folder> = match all_folders(&self.catalog, FolderKind::Gif) {
            Ok(all) => all.into_iter().filter(|f| f.id != folder_id).collect(),
            Err(e) => {
                self.set_status(Err(e.to_string()));
                Vec::new()
            }
        };
        let names: HashMap<i64, String> = share_options
            .iter()
            .map(|f| (f.id.as_i64(), f.name.clone()))
            .collect();
        self.gif_share_targets.resize(gifs.len(), None);

        for (index, animation) in gifs.iter().enumerate() {
            // Each saved GIF row's label is a drag / right-click surface; action
            // buttons stay outside it so they never intercept the drag.
            ui.horizontal(|ui| {
                let row_id = egui::Id::new(("gif_folder_row", folder_id.as_i64(), index));
                let resp = draggable_label_ui(
                    ui,
                    row_id,
                    animation.as_str(),
                    DragPayload::Gif(animation.clone()),
                );
                resp.context_menu(|ui| {
                    if ui.button("Save to GIF root").clicked() {
                        let r = self.catalog.save_gif(animation).map_err(|e| e.to_string());
                        self.set_status(r);
                        ui.close();
                    }
                    if ui.button("Remove from folder").clicked() {
                        let r = err_str(self.catalog.unfile_gif(folder_id, animation));
                        self.set_status(r);
                        ui.close();
                    }
                });
                if ui.button("Save to GIF root").clicked() {
                    let r = self.catalog.save_gif(animation).map_err(|e| e.to_string());
                    self.set_status(r);
                }
                if ui.button("Remove").clicked() {
                    let r = err_str(self.catalog.unfile_gif(folder_id, animation));
                    self.set_status(r);
                }
                ui.push_id(index, |ui| {
                    let selected = self.gif_share_targets[index];
                    let label = selected
                        .and_then(|id| names.get(&id.as_i64()).cloned())
                        .unwrap_or_else(|| "also file into…".to_string());
                    egui::ComboBox::from_id_salt(format!("share_{index}"))
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            for folder in &share_options {
                                ui.selectable_value(
                                    &mut self.gif_share_targets[index],
                                    Some(folder.id),
                                    &folder.name,
                                );
                            }
                        });
                    if ui.button("File").clicked() {
                        if let Some(dest) = self.gif_share_targets[index] {
                            let r = err_str(self.catalog.file_gif(dest, animation));
                            self.set_status(r);
                        } else {
                            self.set_status(Err("choose a destination folder first".to_string()));
                        }
                    }
                });
            });
        }
        if gifs.is_empty() {
            ui.weak("No GIFs filed here yet.");
        }
    }

    fn sticker_contents(&mut self, ui: &mut egui::Ui, folder_id: FolderId) {
        ui.heading("Packs");
        let packs = match self.catalog.packs_in_folder(folder_id) {
            Ok(packs) => packs,
            Err(e) => {
                self.set_status(Err(e.to_string()));
                return;
            }
        };
        ui.horizontal(|ui| {
            ui.label("Source pack ref:");
            ui.text_edit_singleline(&mut self.pack_ref_input);
            ui.label("name:");
            ui.text_edit_singleline(&mut self.pack_name_input);
            if ui.button("Add source pack").clicked() {
                match PackRef::new(self.pack_ref_input.clone()) {
                    Ok(pack_ref) => {
                        let target = {
                            let name = self.pack_name_input.clone();
                            self.catalog.file_source_pack(folder_id, &pack_ref, &name)
                        };
                        match target {
                            Ok(_id) => {
                                self.set_status(Ok(()));
                            }
                            Err(e) => self.set_status(Err(e.to_string())),
                        }
                    }
                    Err(e) => self.set_status(Err(e.to_string())),
                }
            }
        });

        ui.horizontal(|ui| {
            ui.label("Curated pack name:");
            ui.text_edit_singleline(&mut self.curated_name_input);
            if ui.button("Add curated pack").clicked() {
                match self
                    .catalog
                    .file_local_pack(folder_id, &self.curated_name_input)
                {
                    Ok(_id) => {
                        self.set_status(Ok(()));
                    }
                    Err(e) => self.set_status(Err(e.to_string())),
                }
            }
        });

        // The attach picker is catalog-wide (persisted), not limited to packs
        // discovered this session: the UI never has to have visited a folder.
        let all_packs = match self.catalog.list_packs() {
            Ok(all) => all,
            Err(e) => {
                self.set_status(Err(e.to_string()));
                Vec::new()
            }
        };
        let attach_label = self
            .attach_pack_choice
            .and_then(|id| {
                all_packs
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.name.clone())
            })
            .unwrap_or_else(|| "choose a known pack…".to_string());
        ui.horizontal(|ui| {
            ui.label("Attach known pack:");
            egui::ComboBox::from_id_salt("attach_pack")
                .selected_text(attach_label)
                .show_ui(ui, |ui| {
                    for collection in &all_packs {
                        ui.selectable_value(
                            &mut self.attach_pack_choice,
                            Some(collection.id),
                            &collection.name,
                        );
                    }
                });
            if ui.button("Attach").clicked() {
                let r = match self.attach_pack_choice {
                    Some(pack_id) => err_str(self.catalog.add_pack_to_folder(folder_id, pack_id)),
                    None => Err("choose a known pack first".to_string()),
                };
                self.set_status(r);
            }
        });

        ui.separator();
        for collection in &packs {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} [{}] {}",
                    collection.name,
                    pack_kind_label(collection.kind),
                    collection.ref_key.as_deref().unwrap_or("local")
                ));
                if ui.button("Open").clicked() {
                    self.selected_pack = Some(collection.id);
                    self.selected_folder = Some(folder_id);
                }
                if ui.button("Remove from folder").clicked() {
                    let r = err_str(
                        self.catalog
                            .remove_pack_from_folder(folder_id, collection.id),
                    );
                    self.set_status(r);
                }
            });
        }

        // Direct (individual ref) sticker membership is shown separately from the
        // pack rows above; it never auto-creates a pack and never touches hides.
        ui.separator();
        ui.heading("Direct stickers (individual refs)");
        let direct = match self.catalog.stickers_in_folder(folder_id) {
            Ok(direct) => direct,
            Err(e) => {
                self.set_status(Err(e.to_string()));
                Vec::new()
            }
        };
        if direct.is_empty() {
            ui.weak("No individual sticker refs filed here yet (packs are shown above).");
        }
        for (index, sticker) in direct.iter().enumerate() {
            self.saved_sticker_row(
                ui,
                egui::Id::new(("folder_sticker", folder_id.as_i64(), index)),
                sticker,
                SavedLocation::Folder(folder_id),
            );
        }
    }

    fn curation_target_ui(&mut self, ui: &mut egui::Ui) {
        let all = match self.catalog.list_packs() {
            Ok(all) => all,
            Err(e) => {
                self.set_status(Err(e.to_string()));
                Vec::new()
            }
        };
        let locals: Vec<Collection> = all
            .into_iter()
            .filter(|c| c.kind == CollectionKind::Local)
            .collect();
        if locals.is_empty() {
            ui.weak("No curated pack yet — create one in a sticker folder.");
            return;
        }
        if !locals.iter().any(|c| Some(c.id) == self.curation_target) {
            self.curation_target = locals.first().map(|c| c.id);
        }
        let label = self
            .curation_target
            .and_then(|id| locals.iter().find(|c| c.id == id).map(|c| c.name.clone()))
            .unwrap_or_else(|| "choose a curated pack…".to_string());
        ui.horizontal(|ui| {
            ui.label("Curate into:");
            egui::ComboBox::from_id_salt("curation_target")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for collection in &locals {
                        ui.selectable_value(
                            &mut self.curation_target,
                            Some(collection.id),
                            &collection.name,
                        );
                    }
                });
        });
    }

    fn pack_view(&mut self, ui: &mut egui::Ui, pack_id: CollectionId) {
        let collection = match self.catalog.collection(pack_id) {
            Ok(collection) => collection,
            Err(fuzzygram::Error::CollectionNotFound(_)) => {
                self.selected_pack = None;
                ui.label("Selected pack no longer exists.");
                return;
            }
            Err(err) => {
                self.set_status(Err(err.to_string()));
                return;
            }
        };
        if let Some(folder_id) = self.selected_folder {
            let name = self.folder_name(folder_id).unwrap_or_default();
            ui.horizontal(|ui| {
                if ui.button("← Back to folder").clicked() {
                    self.selected_pack = None;
                }
                ui.weak(format!("in {name}"));
            });
        }
        ui.heading(collection.name.clone());
        ui.label(format!("Kind: {}", pack_kind_label(collection.kind)));
        if let Some(reference) = &collection.ref_key {
            ui.label(format!("Ref: {reference}"));
        }

        if collection.kind == CollectionKind::Source {
            ui.checkbox(&mut self.show_hidden, "Show hidden stickers");
            // Manual entry so a source pack can be populated from an opaque ref
            // even when no curate-from-source flow has been used.
            ui.horizontal(|ui| {
                ui.label("Add sticker ref:");
                ui.text_edit_singleline(&mut self.sticker_ref_input);
                if ui.button("Add sticker").clicked() {
                    match StickerRef::new(self.sticker_ref_input.clone()) {
                        Ok(s) => {
                            let r = err_str(self.catalog.add_sticker(pack_id, &s));
                            self.set_status(r);
                        }
                        Err(e) => self.set_status(Err(e.to_string())),
                    }
                }
            });
            self.curation_target_ui(ui);
        } else {
            ui.weak("Curated pack — members shown in curated order; source-pack hide flags never apply here.");
        }
        ui.separator();

        let stickers = match self.catalog.list_stickers(pack_id) {
            Ok(stickers) => stickers,
            Err(e) => {
                self.set_status(Err(e.to_string()));
                return;
            }
        };

        let mut shown = 0;
        for entry in &stickers {
            let hidden = entry.hidden;
            if collection.kind == CollectionKind::Source && hidden && !self.show_hidden {
                continue;
            }
            shown += 1;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(entry.sticker.as_str()).monospace());
                if collection.kind == CollectionKind::Source {
                    if hidden {
                        ui.label(egui::RichText::new("hidden").color(egui::Color32::GRAY));
                        if ui.button("Restore").clicked() {
                            let r = err_str(self.catalog.set_sticker_hidden(
                                pack_id,
                                &entry.sticker,
                                false,
                            ));
                            self.set_status(r);
                        }
                    } else if ui.button("Hide").clicked() {
                        let r = err_str(self.catalog.set_sticker_hidden(
                            pack_id,
                            &entry.sticker,
                            true,
                        ));
                        self.set_status(r);
                    }
                    if ui.button("Curate →").clicked() {
                        let r = match self.curation_target {
                            Some(target) => {
                                err_str(self.catalog.add_sticker(target, &entry.sticker))
                            }
                            None => Err("choose a curated pack target above".to_string()),
                        };
                        self.set_status(r);
                    }
                } else {
                    ui.label(format!("pos {}", entry.position));
                    if ui.button("Remove").clicked() {
                        let r = err_str(self.catalog.remove_sticker(pack_id, &entry.sticker));
                        self.set_status(r);
                    }
                }
            });
        }
        if shown == 0 {
            ui.weak("No stickers shown (hidden stickers are filtered out by default).");
        }
    }

    fn sample_chat_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Sample chat:");
            ui.weak(
                "drag a tile onto a root or folder, or use the save button (right-click also saves)",
            );
        });
        ui.horizontal_wrapped(|ui| {
            for (index, tile) in sample_tiles().iter().enumerate() {
                let payload = tile.payload.clone();
                let save_label = match &payload {
                    DragPayload::Gif(_) => "Save to GIF root",
                    DragPayload::Sticker(_) => "Save to Sticker root",
                };
                // The label is the drag / right-click surface; the save button stays
                // outside it so it never intercepts the drag.
                let resp =
                    draggable_label_ui(ui, ("sample_tile", index), tile.label, payload.clone());
                resp.context_menu(|ui| {
                    if ui.button(save_label).clicked() {
                        let r = save_sample_tile(&self.catalog, &payload);
                        self.set_status(r);
                        ui.close();
                    }
                });
                if ui.button(save_label).clicked() {
                    let r = save_sample_tile(&self.catalog, &payload);
                    self.set_status(r);
                }
            }
        });
    }

    fn root_view(&mut self, ui: &mut egui::Ui, kind: FolderKind) {
        match kind {
            FolderKind::Gif => {
                ui.heading("GIF library root");
                if let Some(payload) = drop_zone_ui(
                    ui,
                    "Drop a GIF here to save it to the GIF root",
                    &self.catalog,
                    DropTarget::GifRoot,
                ) {
                    self.pending_drops.push((DropTarget::GifRoot, payload));
                }
                let gifs = match self.catalog.gifs_in_root() {
                    Ok(gifs) => gifs,
                    Err(e) => {
                        self.set_status(Err(e.to_string()));
                        Vec::new()
                    }
                };
                ui.separator();
                if gifs.is_empty() {
                    ui.weak("No GIFs saved to the root yet.");
                }
                for (index, animation) in gifs.iter().enumerate() {
                    self.saved_gif_row(
                        ui,
                        egui::Id::new(("root_gif", index)),
                        animation,
                        SavedLocation::Root,
                    );
                }
            }
            FolderKind::Sticker => {
                ui.heading("Sticker library root");
                if let Some(payload) = drop_zone_ui(
                    ui,
                    "Drop a sticker here to save it to the sticker root",
                    &self.catalog,
                    DropTarget::StickerRoot,
                ) {
                    self.pending_drops.push((DropTarget::StickerRoot, payload));
                }
                let stickers = match self.catalog.stickers_in_root() {
                    Ok(stickers) => stickers,
                    Err(e) => {
                        self.set_status(Err(e.to_string()));
                        Vec::new()
                    }
                };
                ui.separator();
                if stickers.is_empty() {
                    ui.weak("No stickers saved to the root yet.");
                }
                for (index, sticker) in stickers.iter().enumerate() {
                    self.saved_sticker_row(
                        ui,
                        egui::Id::new(("root_sticker", index)),
                        sticker,
                        SavedLocation::Root,
                    );
                }
            }
        }
    }

    fn saved_gif_row(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        animation: &AnimationRef,
        location: SavedLocation,
    ) {
        let remove_label = match location {
            SavedLocation::Root => "Remove from root",
            SavedLocation::Folder(_) => "Remove from here",
        };
        // The label is the drag / right-click surface; buttons stay outside it so
        // they never intercept the drag.
        ui.horizontal(|ui| {
            let resp = draggable_label_ui(
                ui,
                id,
                animation.as_str(),
                DragPayload::Gif(animation.clone()),
            );
            resp.context_menu(|ui| {
                if ui.button("Save to GIF root").clicked() {
                    let r = self.catalog.save_gif(animation).map_err(|e| e.to_string());
                    self.set_status(r);
                    ui.close();
                }
                if ui.button(remove_label).clicked() {
                    let r = match location {
                        SavedLocation::Root => self
                            .catalog
                            .remove_gif_from_root(animation)
                            .map_err(|e| e.to_string()),
                        SavedLocation::Folder(folder) => self
                            .catalog
                            .unfile_gif(folder, animation)
                            .map_err(|e| e.to_string()),
                    };
                    self.set_status(r);
                    ui.close();
                }
            });
            if ui.button("Save to GIF root").clicked() {
                let r = self.catalog.save_gif(animation).map_err(|e| e.to_string());
                self.set_status(r);
            }
            if ui.button(remove_label).clicked() {
                let r = match location {
                    SavedLocation::Root => self
                        .catalog
                        .remove_gif_from_root(animation)
                        .map_err(|e| e.to_string()),
                    SavedLocation::Folder(folder) => self
                        .catalog
                        .unfile_gif(folder, animation)
                        .map_err(|e| e.to_string()),
                };
                self.set_status(r);
            }
        });
    }

    fn saved_sticker_row(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        sticker: &StickerRef,
        location: SavedLocation,
    ) {
        let remove_label = match location {
            SavedLocation::Root => "Remove from root",
            SavedLocation::Folder(_) => "Remove from here",
        };
        // The label is the drag / right-click surface; buttons stay outside it so
        // they never intercept the drag.
        ui.horizontal(|ui| {
            let resp = draggable_label_ui(
                ui,
                id,
                sticker.as_str(),
                DragPayload::Sticker(sticker.clone()),
            );
            resp.context_menu(|ui| {
                if ui.button("Save to Sticker root").clicked() {
                    let r = self
                        .catalog
                        .save_sticker(sticker)
                        .map_err(|e| e.to_string());
                    self.set_status(r);
                    ui.close();
                }
                if ui.button(remove_label).clicked() {
                    let r = match location {
                        SavedLocation::Root => self
                            .catalog
                            .remove_sticker_from_root(sticker)
                            .map_err(|e| e.to_string()),
                        SavedLocation::Folder(folder) => self
                            .catalog
                            .unfile_sticker_from_folder(folder, sticker)
                            .map_err(|e| e.to_string()),
                    };
                    self.set_status(r);
                    ui.close();
                }
            });
            if ui.button("Save to Sticker root").clicked() {
                let r = self
                    .catalog
                    .save_sticker(sticker)
                    .map_err(|e| e.to_string());
                self.set_status(r);
            }
            if ui.button(remove_label).clicked() {
                let r = match location {
                    SavedLocation::Root => self
                        .catalog
                        .remove_sticker_from_root(sticker)
                        .map_err(|e| e.to_string()),
                    SavedLocation::Folder(folder) => self
                        .catalog
                        .unfile_sticker_from_folder(folder, sticker)
                        .map_err(|e| e.to_string()),
                };
                self.set_status(r);
            }
        });
    }

    fn clean_up_invalid_selection(&mut self) {
        if let Some(folder) = self.selected_folder
            && matches!(
                self.catalog.folder(folder),
                Err(fuzzygram::Error::FolderNotFound(_))
            )
        {
            self.selected_folder = None;
        }
        if let Some(pack) = self.selected_pack
            && matches!(
                self.catalog.collection(pack),
                Err(fuzzygram::Error::CollectionNotFound(_))
            )
        {
            self.selected_pack = None;
        }
    }
}

impl eframe::App for CatalogApp {
    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.refresh_trees();
        self.clean_up_invalid_selection();
        // Drops are buffered during rendering and applied once, after the frame.
        self.pending_drops.clear();

        // The sample chat stays visible (non-modal) while the user navigates targets.
        egui::TopBottomPanel::top("sample_chat").show(ctx, |ui| {
            egui::ScrollArea::horizontal()
                .auto_shrink([false, false])
                .show(ui, |ui| self.sample_chat_ui(ui));
        });

        // Both panes scroll vertically so deep trees and long sticker lists remain
        // navigable; the scroll areas never affect the underlying catalog.
        egui::SidePanel::left("nav")
            .default_width(340.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.nav_panel(ui));
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    self.show_banner(ui);
                    if let Some(pack) = self.selected_pack {
                        self.pack_view(ui, pack);
                    } else if let Some(root) = self.selected_root {
                        self.root_view(ui, root);
                    } else if let Some(folder) = self.selected_folder {
                        self.folder_view(ui, folder);
                    } else {
                        ui.label("Select a media drawer root, folder or pack on the left, or seed the demo.");
                        ui.horizontal(|ui| {
                            ui.label("Local metadata only.");
                            ui.label(
                                "Use --demo for sample data, or --db PATH for a persistent catalog.",
                            );
                        });
                    }
                });
        });

        // Apply any drops collected this frame (read-only rendering never writes).
        let drops = std::mem::take(&mut self.pending_drops);
        for (target, payload) in drops {
            let result = dispatch_drop(&self.catalog, &payload, target);
            self.set_status(result);
        }
    }
}

// ---------------------------------------------------------------- main

// ---------------------------------------------------------------- Telegram app

/// A connected Telegram slice rendered in its own restrained shell. It never
/// claims the offline catalog is connected, and labels features that are not
/// modelled yet (bots/channels until sponsored-message support).
/// An account slot whose server-side sign-out is in flight (a `logOut` was sent).
/// The slot is kept in the registry and switcher until the matching session reaches
/// `authorizationStateClosed`, so removal is never optimistic.
#[derive(Clone, Copy, Debug)]
struct PendingRemove {
    slot: u32,
    started: Instant,
    /// Set once the timeout notice has been surfaced, so it is never re-armed each frame.
    timeout_noted: bool,
}

/// An account slot whose server-side sign-out is in flight, but which is only
/// *logged out* (the device is deauthorized) rather than removed: the slot stays
/// registered and, once `authorizationStateClosed` arrives, its session is recreated
/// so the sign-in flow appears again. Slot 0 is supported.
#[derive(Clone, Copy, Debug)]
struct PendingLogout {
    slot: u32,
    started: Instant,
    /// Set once the timeout notice has been surfaced, so it is never re-armed each frame.
    timeout_noted: bool,
}

/// Transient UI state for the Appearance settings section (never persisted).
#[derive(Default)]
struct AppearanceUiState {
    /// Cached system font families, populated lazily the first time the font
    /// picker is shown (the `fc-list` scan is slow, so it is done once).
    font_entries: Option<Vec<FontFamilyEntry>>,
    font_picker: FontPickerState,
    /// The wallpaper-image path text field.
    wallpaper_image_path: String,
    /// A path-free error from the last wallpaper-image Apply.
    wallpaper_image_error: Option<String>,
    /// Whether "Reset appearance" has been armed (second confirm shown).
    reset_arm: bool,
}

/// Transient UI state for the Settings > Media "Composer" editor: the draft name
/// and text for a new template, and the draft `from`/`to` pair for a new text
/// replacement. These buffers are purely local; the persisted lists live on the
/// shared `Arc<MessagePrefs>`.
#[derive(Default)]
struct ComposerUiState {
    /// The name field for "Add template".
    template_name: String,
    /// The text field for "Add template".
    template_text: String,
    /// The `from` field for "Add replacement".
    replacement_from: String,
    /// The `to` field for "Add replacement".
    replacement_to: String,
    /// The action currently capturing a new key binding (Settings > Shortcuts).
    shortcut_capture: Option<ShortcutAction>,
    /// An inline validation error to show next to the row that just tried a rebind.
    shortcut_error: Option<(ShortcutAction, String)>,
}

/// A connected multi-account Telegram desktop client.
///
/// The app owns a single shared [`TdHub`] transport (one process-wide receive
/// thread), a persisted [`AccountRegistry`] rooted at the session directory, and
/// up to [`accounts::MAX_ACCOUNTS`] live [`TelegramSession`]s — one per registered
/// account slot. Only the active account renders; all accounts are polled each
/// frame so background accounts keep receiving events and stay correlated.
/// A sentinel key used to store the "Add filter for all chats" draft's live compile
/// error in [`FilterEditorUi::compile_errors`]. Never collides with a real rule id.
const FILTER_EDITOR_DRAFT_KEY: u64 = u64::MAX;
/// A sentinel key used to store the "Add alert for all chats" draft's live compile
/// error in [`AlertEditorUi::compile_errors`]. Distinct from
/// [`FILTER_EDITOR_DRAFT_KEY`] so the two editor error maps never collide.
const ALERT_EDITOR_DRAFT_KEY: u64 = u64::MAX - 1;

/// Transient UI state for the Settings > Privacy "Message filters" editor. This lives
/// on the host (which owns the shared `Arc<PrivacyPrefs>`), so every edit is applied
/// immediately via `Arc::make_mut`; nothing is staged through the session outbox. The
/// pattern buffers persist across frames while the user types, and compile errors are
/// recomputed only when a field changes (never per frame).
struct FilterEditorUi {
    /// Per-rule pattern edit buffers, keyed by rule id. Never reset while typing.
    pattern_buffers: BTreeMap<u64, String>,
    /// Live compile errors keyed by rule id (plus [`FILTER_EDITOR_DRAFT_KEY`] for the
    /// draft row). Recomputed on change only.
    compile_errors: BTreeMap<u64, String>,
    /// Whether the initial per-rule error pass has run once (so a broken rule loaded
    /// from disk shows an error on first render without recompiling every frame).
    seeded: bool,
    /// Draft pattern for "Add filter for all chats" (Global scope).
    draft_pattern: String,
    /// Draft "treat as regex" flag.
    draft_is_regex: bool,
    /// Draft "match case" flag.
    draft_case_sensitive: bool,
    /// Draft action (Hide/Conceal/Reveal). `FilterAction` has no `Default`, so this is
    /// set explicitly in the manual `Default` impl below.
    draft_action: FilterAction,
}
impl Default for FilterEditorUi {
    fn default() -> Self {
        FilterEditorUi {
            pattern_buffers: BTreeMap::new(),
            compile_errors: BTreeMap::new(),
            seeded: false,
            draft_pattern: String::new(),
            draft_is_regex: false,
            draft_case_sensitive: false,
            draft_action: FilterAction::Hide,
        }
    }
}

/// Transient UI state for the Settings > Privacy "Keyword alerts" editor. Same
/// contract as [`FilterEditorUi`] but alerts carry no action, so the draft holds no
/// action field. Lives on the host, which owns the shared `Arc<PrivacyPrefs>`, so
/// every edit is applied immediately via `Arc::make_mut`.
#[derive(Default)]
struct AlertEditorUi {
    /// Per-alert pattern edit buffers, keyed by alert id. Never reset while typing.
    pattern_buffers: BTreeMap<u64, String>,
    /// Live compile errors keyed by alert id (plus [`ALERT_EDITOR_DRAFT_KEY`] for the
    /// draft row). Recomputed on change only.
    compile_errors: BTreeMap<u64, String>,
    /// Whether the initial per-alert error pass has run once.
    seeded: bool,
    /// Draft pattern for "Add alert for all chats" (Global scope).
    draft_pattern: String,
    /// Draft "treat as regex" flag.
    draft_is_regex: bool,
    /// Draft "match case" flag.
    draft_case_sensitive: bool,
}

/// Gap kept between the global settings dialog's frame and every window edge.
const SETTINGS_EDGE: f32 = 16.0;
/// Largest outer size of the global settings dialog on big screens.
const SETTINGS_MAX_SIZE: egui::Vec2 = egui::vec2(1040.0, 820.0);
/// Smallest usable inner size of the dialog on tiny windows.
const SETTINGS_MIN_INNER: egui::Vec2 = egui::vec2(240.0, 200.0);
/// Width bounds of the wide-layout section sidebar.
const SETTINGS_NAV_MIN_W: f32 = 180.0;
const SETTINGS_NAV_MAX_W: f32 = 220.0;
/// Gutter between the sidebar and the content column; the divider sits in its middle.
const SETTINGS_GUTTER: f32 = 17.0;
/// Narrowest content column the wide layout may produce. Below
/// `NAV_MIN + GUTTER + CONTENT_MIN` the dialog switches to the compact single column.
const SETTINGS_CONTENT_MIN_W: f32 = 380.0;
/// Height egui's default horizontal [`egui::Separator`] allocates.
const SETTINGS_SEPARATOR_H: f32 = 6.0;

/// Child `Ui` confined to `rect` with an explicit top-down, left-aligned layout, so
/// it never inherits a parent's horizontal direction, and clipped to its rect.
fn settings_column(ui: &mut egui::Ui, id_salt: &'static str, rect: egui::Rect) -> egui::Ui {
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(id_salt)
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::LEFT)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child
}

/// A single-line settings path field as wide as the `ui`'s real available width,
/// less the field's own horizontal margins, so it never pushes past its column.
fn settings_path_field(ui: &mut egui::Ui, text: &mut String, hint: &str) -> egui::Response {
    let margin = egui::Margin::symmetric(4, 2);
    let width = (ui.available_width() - margin.sum().x).max(0.0);
    ui.add(
        egui::TextEdit::singleline(text)
            .margin(margin)
            .desired_width(width)
            .hint_text(hint),
    )
}

/// Geometry and real scroll outputs of the global settings modal's last frame.
#[cfg(test)]
struct SettingsLayoutProbe {
    /// The window's content rect the dialog was sized against.
    screen: egui::Rect,
    /// Outer rect of the modal frame.
    modal: egui::Rect,
    /// Rect reserved between the heading and the Done footer.
    body_area: egui::Rect,
    /// Whether the single-column compact layout was used.
    compact: bool,
    search: egui::Rect,
    /// Wide layout: every sidebar row ("All" first).
    nav_rows: Vec<egui::Rect>,
    /// Compact layout: the section picker.
    picker: Option<egui::Rect>,
    /// Wide layout: the sidebar column.
    nav_column: Option<egui::Rect>,
    content_column: egui::Rect,
    nav_scroll: Option<egui::scroll_area::ScrollAreaOutput<()>>,
    body_scroll: egui::scroll_area::ScrollAreaOutput<()>,
    done: egui::Rect,
}

/// Drop the inner value of a real [`egui::scroll_area::ScrollAreaOutput`], keeping
/// its id, state and geometry for test assertions.
#[cfg(test)]
fn strip_scroll_output<R>(
    output: egui::scroll_area::ScrollAreaOutput<R>,
) -> egui::scroll_area::ScrollAreaOutput<()> {
    egui::scroll_area::ScrollAreaOutput {
        inner: (),
        id: output.id,
        state: output.state,
        content_size: output.content_size,
        inner_rect: output.inner_rect,
    }
}

struct TelegramApp {
    /// The shared multi-client transport. `None` only in the fatal startup error
    /// state (where no session can exist) or in hermetic tests.
    hub: Option<Arc<TdHub>>,
    /// Persisted account slots (never holds secrets). The source of truth for the
    /// active slot and the account cap.
    registry: AccountRegistry,
    /// Live sessions keyed by account slot id. Absent for a slot whose client
    /// failed to start, or which has not been created yet.
    sessions: BTreeMap<u32, TelegramSession>,
    /// A fatal startup error (hub/registry), surfaced on the error screen.
    error: Option<String>,
    tdlib_path: PathBuf,
    session_dir: PathBuf,
    theme: Theme,
    settings_open: bool,
    /// Navigation/search state for the settings window sidebar.
    settings_nav: SettingsNav,
    /// Ephemeral state for the settings presets/export/import panel.
    presets_ui: PresetsUi,
    /// The user-chosen path for saving exported settings JSON.
    export_path: String,
    /// Transient display-name edit buffer for the active account's settings row.
    account_name_edit: String,
    /// Transient accent-color edit buffer for the active account's settings row.
    account_color_edit: String,
    /// The account the account-edit buffers were last loaded for (so they re-load on switch).
    account_edit_slot: Option<u32>,
    scale: u16,
    /// A slot id armed for destructive "remove account" confirmation.
    remove_arm: Option<u32>,
    /// Whether the forced-remove confirmation has been armed (second explicit confirm
    /// shown only after a removal times out).
    remove_force_arm: bool,
    /// A slot whose `logOut` is in flight, kept until it reaches `Closed`. While
    /// set, that account is never removed optimistically and stays in the switcher
    /// marked "Signing out…".
    removing: Option<PendingRemove>,
    /// A slot whose `logOut` is in flight for a *log-out* (not a removal): the slot
    /// stays registered and its session is recreated on `Closed`. While set, the
    /// account is marked "Logging out…" in the switcher.
    logout: Option<PendingLogout>,
    /// A monotonic counter bumped each time a session is created or recreated for a
    /// slot. Combined with the slot id it namespaces each session's egui widgets so
    /// a recreated session (post log-out) never reuses a prior incarnation's widget
    /// state (which could carry a stale proxy form, active-session selection, or
    /// half-typed sign-in input).
    incarnation: u64,
    /// Whether the "Reset all notification settings" destructive confirmation is
    /// armed (the user clicked the button and has not yet confirmed or cancelled).
    scope_reset_confirm: bool,
    /// A transient, human-readable account-management note (auto-cleared).
    account_notice: Option<(String, Instant)>,
    /// The base CLI config. Copied per-slot (only `session_dir` differs) so new
    /// accounts share credentials and library path.
    base_config: TdConfig,
    /// Cross-account notification state, owned by the background `fznotify`
    /// service thread: per-slot pending badge counts and the global sound rate
    /// limiter. Never carries message text or sender names. Shared through the
    /// service's [`notify_service::SharedState`].
    notify_shared: Arc<notify_service::SharedState>,
    /// The tap channel sender used to feed the notification service (one sender
    /// end is kept here so a newly-added account can be tapped at creation).
    notify_tx: notify_service::NotifyTap,
    /// Appearance preferences (density, bubble shape, font, wallpaper). Kept in an
    /// `Arc` so the active session can be handed a cheap clone every frame.
    appearance: Arc<AppearancePrefs>,
    /// The Appearance settings section's transient UI state.
    appearance_ui: AppearanceUiState,
    /// Privacy preferences (SFW/streamer mode, notification redaction, link cleanup,
    /// aliases, filters, keyword alerts). Kept in an `Arc` so the active session can
    /// be handed a cheap clone every frame.
    privacy: Arc<PrivacyPrefs>,
    /// Media preferences (per-format autoplay switches, autoplay size cap, media/sticker
    /// size). Kept in an `Arc` so the active session can be handed a cheap clone every
    /// frame.
    media: Arc<MediaPrefs>,
    /// Message display preferences (12/24-hour clock for bubble send/edit times).
    /// Kept in an `Arc` so the active session can be handed a cheap clone every frame.
    message_prefs: Arc<MessagePrefs>,
    /// Language preferences (the "Translate to" target). Kept in an `Arc` so the active
    /// session can be handed a cheap clone every frame.
    language_prefs: Arc<LanguagePrefs>,
    /// Transient UI state for the Settings > Media "Composer" editor (template and
    /// replacement draft buffers).
    composer_ui: ComposerUiState,
    /// Transient UI state for the Settings > Privacy "Message filters" editor: per-rule
    /// pattern buffers, live compile errors, and the "Add filter for all chats" draft.
    filter_editor: FilterEditorUi,
    /// Transient UI state for the Settings > Privacy "Keyword alerts" editor: per-alert
    /// pattern buffers, live compile errors, and the "Add alert for all chats" draft.
    alert_editor: AlertEditorUi,
    /// Tray preferences (show/minimize/close/start-minimized).
    tray_prefs: TrayPrefs,
    /// The running system tray, when it started successfully.
    tray: Option<Tray>,
    /// Whether the window is currently visible to the user (drives tray toggle).
    window_visible: bool,
    /// Whether the user asked to quit via the tray (bypasses close-to-tray).
    tray_quit_requested: bool,
    /// Whether the previous frame reported the window minimized (rising-edge detect).
    was_minimized: bool,
    /// Whether the tray start has been attempted at least once (so a missing
    /// StatusNotifierWatcher is reported once, not every frame).
    tray_attempted: bool,
    /// Whether the one-shot start-minimized window state has been applied.
    tray_visibility_applied: bool,
    /// The last published unread badge `(count, enabled)`, used only for change
    /// detection so the title/tray/launcher sinks are touched only when the value
    /// actually changes. `None` until the first frame publishes.
    last_badge: Option<(u32, bool)>,
    /// The Unity LauncherEntry D-Bus badge (Linux); a no-op stub elsewhere.
    launcher: LauncherBadge,
    /// Startup preferences (open-on-start and remember-last-chat).
    startup_prefs: StartupPrefs,
    /// The last folder/chat per account slot, used only when `remember_last_chat`.
    last_opened_per_slot: BTreeMap<u32, LastOpened>,
    /// Slots whose startup resolution has already been applied (once per session
    /// incarnation; cleared when a session is (re)created).
    startup_applied: HashSet<u32>,
    /// Slots that have already been re-seeded from the local-chats store this
    /// incarnation, so `sync_local_chats` never clones a session's pins every frame.
    local_chats_seeded: HashSet<u32>,
    /// Per-account local chat pins/hides, loaded from disk and drained back.
    local_chats: LocalChatsStore,
    /// Path for the local chats file (no secrets; never logged).
    local_chats_path: PathBuf,
    /// A path-free notice from a failing-closed preference/settings load.
    prefs_notice: Option<String>,
    /// Persisted update-check preferences (enabled, last check, dismissed version).
    update_prefs: UpdatePrefs,
    /// The bounded off-UI-thread update-check service.
    update_service: UpdateCheckService,
    /// The latest completed check outcome (`None` until the first check lands).
    update_result: Option<UpdateOutcome>,
    /// When a failed check should be retried (1h backoff). Not persisted.
    update_backoff_until: Option<Instant>,
    /// Test-only override for the `FUZZYGRAM_DISABLE_UPDATE_CHECK` env value, so a
    /// test can inject a value without mutating the process environment. Always
    /// `None` in production, where the real env is read.
    update_env_override: Option<String>,
    /// Geometry of the notice "Dismiss" button, captured for tests so a click can
    /// be simulated at the exact position.
    #[cfg(test)]
    update_notice_dismiss_rect: Option<egui::Rect>,
    /// Geometry of the notice "Download" button, captured for tests.
    #[cfg(test)]
    update_notice_download_rect: Option<egui::Rect>,
    /// Geometry of the Settings "Check now" button, captured for tests.
    #[cfg(test)]
    update_check_now_rect: Option<egui::Rect>,
    /// Geometry and scroll outputs of the global settings modal's last frame,
    /// captured for tests.
    #[cfg(test)]
    settings_layout: Option<SettingsLayoutProbe>,
    /// Named widget rects (and the clip they were painted under) recorded by the
    /// settings rows this frame, captured for tests.
    #[cfg(test)]
    settings_row_rects: Vec<(&'static str, egui::Rect, egui::Rect)>,
    /// Geometry of the active-account avatar button drawn this frame, captured for
    /// tests so a click can be simulated and placement can be asserted.
    #[cfg(test)]
    last_account_avatar_rect: Option<egui::Rect>,
    /// Whether the avatar button this frame was drawn in the left rail (true) or
    /// in the central pane's local list/auth controls (false).
    #[cfg(test)]
    last_account_avatar_in_rail: bool,
    /// Inner rect of the `tg_rail` panel on the last frame it was drawn, captured
    /// so tests can assert the avatar is horizontally centered and pinned near the
    /// panel bottom.
    #[cfg(test)]
    last_rail_inner_rect: Option<egui::Rect>,
    /// Rect of the central panel on the last frame it was drawn, captured so tests can
    /// assert the center keeps its width next to both side panels.
    #[cfg(test)]
    last_central_rect: Option<egui::Rect>,
    /// Rect of the Settings > Accounts "Remove this account" button on the last frame
    /// it was drawn (None when hidden), captured so tests can assert the gating and
    /// simulate a click.
    #[cfg(test)]
    last_account_remove_rect: Option<egui::Rect>,
}

/// Whether a staged "copy packs to another account" `target` slot may be used as the
/// destination for `source`. Dropped when it is the source's own slot, when no session
/// exists for it, or when that session is not signed in.
#[must_use]
fn resolve_pack_copy_target(
    source: u32,
    target: u32,
    exists: bool,
    signed_in: bool,
) -> Option<u32> {
    if target == source || !exists || !signed_in {
        None
    } else {
        Some(target)
    }
}

/// The first non-repeat key press in this frame, with the modifiers at the time of the
/// press. Used while capturing a new shortcut binding in Settings > Shortcuts.
#[must_use]
fn captured_key_press(ui: &egui::Ui) -> Option<(egui::Modifiers, egui::Key)> {
    ui.input(|i| {
        i.events.iter().find_map(|ev| match ev {
            egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } => Some((*modifiers, *key)),
            _ => None,
        })
    })
}

/// Render the per-scope default toggle rows (mute / preview / sound / mentions /
/// pinned) for `scope`, dispatching each change through the session's exact
/// [`Session::toggle_scope`] snapshot rewrite. Rows are only shown once the scope's
/// defaults have been received; a "Loading..." placeholder is shown otherwise.
fn scope_settings_toggles(
    ui: &mut egui::Ui,
    session: &mut TelegramSession,
    scope: telegram::notify_scope::NotifyScope,
) {
    let Some(settings) = session.scope_settings_snapshot(scope).cloned() else {
        ui.weak("Loading...");
        return;
    };
    // "Notify" is the state of the checkbox, checked when the scope is NOT muted
    // (muting suppresses notifications entirely, so "Muted (no sound)" was wrong).
    let mut notify = !settings.is_muted();
    if ui.checkbox(&mut notify, "Notify").changed() {
        session.toggle_scope(
            scope,
            telegram::notify_scope::ScopeChange::Muted { muted: !notify },
        );
    }
    let mut preview = settings.show_preview;
    if ui.checkbox(&mut preview, "Message preview").changed() {
        session.toggle_scope(
            scope,
            telegram::notify_scope::ScopeChange::Preview { show: preview },
        );
    }
    let mut sound_on = settings.sound_id != 0;
    if ui.checkbox(&mut sound_on, "Sound").changed() {
        session.toggle_scope(
            scope,
            telegram::notify_scope::ScopeChange::Sound { silent: !sound_on },
        );
    }
    // Mentions and pinned-message rows apply only to group/channel scopes.
    if scope != telegram::notify_scope::NotifyScope::Private {
        let mut mentions = !settings.disable_mention_notifications;
        if ui.checkbox(&mut mentions, "Notify for mentions").changed() {
            session.toggle_scope(
                scope,
                telegram::notify_scope::ScopeChange::Mentions { notify: mentions },
            );
        }
        let mut pinned = !settings.disable_pinned_message_notifications;
        if ui
            .checkbox(&mut pinned, "Notify for pinned messages")
            .changed()
        {
            session.toggle_scope(
                scope,
                telegram::notify_scope::ScopeChange::Pinned { notify: pinned },
            );
        }
    }
}

/// The account-switch digit (`1..=3`) whose effective binding was just pressed, if any.
///
/// Resolves each switch action against the user's rebindable bindings, so an override
/// such as `Alt+1` moves the trigger away from the historical `Ctrl+1`. Used by the
/// host's `Ctrl/Cmd+1..3` account-switching check.
#[must_use]
fn account_switch_digit(prefs: &MessagePrefs, input: &egui::InputState) -> Option<u32> {
    for (digit, action) in [
        (1u32, ShortcutAction::SwitchAccount1),
        (2, ShortcutAction::SwitchAccount2),
        (3, ShortcutAction::SwitchAccount3),
    ] {
        let sc = shortcuts::effective(prefs, action);
        if input.key_pressed(sc.logical_key)
            && shortcuts::matches(prefs, action, input.modifiers, sc.logical_key)
        {
            return Some(digit);
        }
    }
    None
}

/// Set the visibility flag of one context-menu item. An entry is created (defaulting to
/// the given visibility) when the item is not already present in the persisted list.
fn set_menu_item_visible(prefs: &mut MessagePrefs, id: MenuItemId, visible: bool) {
    for entry in &mut prefs.message_menu {
        if MenuItemId::from_id(&entry.id) == Some(id) {
            entry.visible = visible;
            return;
        }
    }
    prefs.message_menu.push(MenuItemPref {
        id: id.id().to_string(),
        visible,
    });
}

/// Re-materialize the persisted menu list from a full ordered id list, preserving each
/// item's current visibility and dropping any stale/unknown entries.
fn overwrite_menu_order(prefs: &mut MessagePrefs, ids: &[MenuItemId]) {
    let new_menu: Vec<MenuItemPref> = ids
        .iter()
        .map(|id| MenuItemPref {
            id: id.id().to_string(),
            visible: message_menu::is_visible(prefs, *id),
        })
        .collect();
    prefs.message_menu = new_menu;
}

/// Move the context-menu item at `index` one row up (`up = true`) or down, re-materializing
/// the persisted order. No-op when the move is out of range.
fn reorder_menu_item(prefs: &mut MessagePrefs, index: usize, up: bool) {
    let mut order = message_menu::ordered_ids(prefs);
    let j = if up {
        index.saturating_sub(1)
    } else {
        index + 1
    };
    if j < order.len() && j != index {
        order.swap(index, j);
        overwrite_menu_order(prefs, &order);
    }
}

impl TelegramApp {
    const THEME_KEY: &str = "telegram_theme";
    const SCALE_KEY: &str = "telegram_ui_scale";
    const APPEARANCE_KEY: &str = "telegram_appearance";
    const PRIVACY_KEY: &str = "telegram_privacy";
    const MEDIA_KEY: &str = "telegram_media";
    const MESSAGES_KEY: &str = "telegram_messages";
    const TRAY_KEY: &str = "telegram_tray";
    const STARTUP_KEY: &str = "telegram_startup";
    const LANGUAGE_KEY: &str = "telegram_language";
    const LAST_OPENED_KEY: &str = "telegram_last_opened";
    const UPDATE_KEY: &str = "telegram_updates";
    const SCALE_RANGE: std::ops::RangeInclusive<u16> = 75..=200;

    fn parse_scale(saved: &str) -> Option<u16> {
        saved.parse().ok().filter(|n| Self::SCALE_RANGE.contains(n))
    }

    /// The switcher position selected by a `Ctrl+<digit>` account shortcut.
    /// `Ctrl+1` → position 0, `Ctrl+2` → position 1, `Ctrl+3` → position 2; any
    /// other digit (or zero) has no mapping.
    fn shortcut_position(digit: u32) -> Option<usize> {
        match digit {
            1..=3 => Some((digit - 1) as usize),
            _ => None,
        }
    }

    /// The effective theme for an account: its per-account override when valid, else
    /// the global theme. Unknown slugs and `None` always fall back to `global`.
    fn resolve_account_theme(account_theme: Option<&str>, global: Theme) -> Theme {
        account_theme.and_then(Theme::parse).unwrap_or(global)
    }

    /// The theme currently in effect for the active account: its per-account override
    /// if set and valid, otherwise the global theme. Never mutates the stored global
    /// theme, so switching accounts can never corrupt the persisted preference.
    fn effective_theme(&self) -> Theme {
        let global = self.theme;
        let override_theme = self
            .registry
            .slots()
            .iter()
            .find(|slot| slot.id == self.registry.active())
            .and_then(|slot| slot.theme.as_deref());
        Self::resolve_account_theme(override_theme, global)
    }

    fn new(cc: &eframe::CreationContext, config: TdConfig) -> Self {
        // Install the Noto Emoji fallback so emoji glyphs render correctly in chat text.
        // Called at construction (not per frame) so it is registered exactly once; the
        // lead-owned emoji module does not rely on private-use ranges for structure.
        ui::emoji::install(&cc.egui_ctx);
        let theme = cc
            .storage
            .and_then(|storage| storage.get_string(Self::THEME_KEY))
            .and_then(|saved| Theme::parse(&saved))
            .unwrap_or_default();
        // The effective theme (account override or global) is installed through
        // `install_theme` once the registry (and active account) is available,
        // below. No theme is applied here so startup goes through one path only.
        let scale = cc
            .storage
            .and_then(|storage| storage.get_string(Self::SCALE_KEY))
            .and_then(|saved| Self::parse_scale(&saved))
            .unwrap_or(100);
        cc.egui_ctx.set_zoom_factor(f32::from(scale) / 100.0);
        cc.egui_ctx
            .options_mut(|options| options.zoom_with_keyboard = false);
        let ctx = cc.egui_ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        // A fatal startup failure (hub/registry) is surfaced in-app so the user sees
        // a clear message instead of a silent exit; per-slot failures are non-fatal
        // and shown as a transient notice while the other accounts keep working.
        let mut app = match Self::build(&config, wake.clone()) {
            Ok(app) => app,
            Err(e) => {
                // Even on a fatal startup failure, spin up the notification
                // service so any wired client (or a future re-add) can notify.
                let (notify_shared, notify_tx) = start_fznotify(wake.clone());
                Self {
                    hub: None,
                    registry: AccountRegistry::anchored(&config.session_dir),
                    sessions: BTreeMap::new(),
                    error: Some(e),
                    tdlib_path: config.tdlib_path.clone(),
                    session_dir: config.session_dir.clone(),
                    theme: Theme::default(),
                    settings_open: false,
                    settings_nav: SettingsNav::new(),
                    presets_ui: PresetsUi::new(),
                    export_path: String::new(),
                    account_name_edit: String::new(),
                    account_color_edit: String::new(),
                    account_edit_slot: None,
                    scale: 100,
                    remove_arm: None,
                    remove_force_arm: false,
                    removing: None,
                    logout: None,
                    incarnation: 0,
                    scope_reset_confirm: false,
                    account_notice: None,
                    notify_shared,
                    notify_tx,
                    appearance: Arc::new(AppearancePrefs::default()),
                    appearance_ui: AppearanceUiState::default(),
                    privacy: Arc::new(PrivacyPrefs::default()),
                    media: Arc::new(MediaPrefs::default()),
                    message_prefs: Arc::new(MessagePrefs::default()),
                    language_prefs: Arc::new(LanguagePrefs::default()),
                    composer_ui: ComposerUiState::default(),
                    filter_editor: FilterEditorUi::default(),
                    alert_editor: AlertEditorUi::default(),
                    tray_prefs: TrayPrefs::default(),
                    tray: None,
                    window_visible: true,
                    tray_quit_requested: false,
                    was_minimized: false,
                    tray_attempted: false,
                    tray_visibility_applied: false,
                    last_badge: None,
                    launcher: LauncherBadge::default(),
                    startup_prefs: StartupPrefs::default(),
                    last_opened_per_slot: BTreeMap::new(),
                    startup_applied: HashSet::new(),
                    local_chats_seeded: HashSet::new(),
                    local_chats: LocalChatsStore::default(),
                    local_chats_path: config.session_dir.join("local_chats.json"),
                    prefs_notice: None,
                    update_prefs: UpdatePrefs::default(),
                    update_service: UpdateCheckService::new(),
                    update_result: None,
                    update_backoff_until: None,
                    update_env_override: None,
                    #[cfg(test)]
                    update_notice_dismiss_rect: None,
                    #[cfg(test)]
                    update_notice_download_rect: None,
                    #[cfg(test)]
                    update_check_now_rect: None,
                    #[cfg(test)]
                    settings_layout: None,
                    #[cfg(test)]
                    settings_row_rects: Vec::new(),
                    #[cfg(test)]
                    last_account_avatar_rect: None,
                    #[cfg(test)]
                    last_account_avatar_in_rail: false,
                    #[cfg(test)]
                    last_rail_inner_rect: None,
                    #[cfg(test)]
                    last_central_rect: None,
                    #[cfg(test)]
                    last_account_remove_rect: None,
                    base_config: config,
                }
            }
        };
        app.theme = theme;
        app.scale = scale;
        // Install the effective theme (the active account's override wins, else the
        // global theme) through the single theme path, so startup matches every
        // other theme change and a per-account override is never skipped.
        app.install_theme(&cc.egui_ctx);
        // Load the persisted appearance/tray/startup/last-opened preferences and the
        // per-account local-chats store. Every parse fails closed (see the helper).
        app.load_persisted_prefs(cc.storage);
        // Apply the persisted font size once at startup. Re-applying it here (rather
        // than every frame) means the global text styles are never re-multiplied.
        Self::apply_font_size(&cc.egui_ctx, app.appearance.font_size_pt);
        // Install the persisted font family, if any. Failure keeps the default fonts
        // and clears the persisted selection (so a hand-corrupted font never blocks a
        // future save with a dead value); the path-free notice tells the user why.
        if let Some(family) = app.appearance.font_family.clone()
            && let Err(err) = fonts::install(&cc.egui_ctx, Some(&family))
        {
            Arc::make_mut(&mut app.appearance).font_family = None;
            app.prefs_notice = Some(err);
        }
        app
    }

    /// Build the hub, registry and one session per registered account slot.
    ///
    /// Hub/registry failures are fatal (returned as `Err`); a failure to start a
    /// single slot's client is not — it surfaces a transient notice and leaves that
    /// slot without a session, so the remaining accounts can still be used.
    fn build(config: &TdConfig, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let registry = AccountRegistry::load(&config.session_dir)?;
        // Spin up the notification service first, so every account client can be
        // tapped at construction (before any event) and the host can publish
        // presence/prefs from the first frame.
        let (notify_shared, notify_tx) = start_fznotify(wake.clone());
        let hub = TdHub::start(&config.tdlib_path, wake)?;
        let slots: Vec<u32> = registry.slots().iter().map(|slot| slot.id).collect();
        let mut sessions = BTreeMap::new();
        let mut account_notice = None;
        for id in slots {
            match registry.config_for(id, config).and_then(|cfg| {
                hub.create_client(&cfg, id, Some(notify_tx.clone()))
                    .map(|client| (cfg, client))
            }) {
                Ok((cfg, client)) => {
                    notify_service::set_command_sink(
                        &notify_shared,
                        id,
                        Arc::new(client.command_handle()),
                    );
                    sessions.insert(id, TelegramSession::new(Box::new(client), &cfg));
                }
                Err(e) => {
                    account_notice =
                        Some((format!("Account {id} could not start: {e}"), Instant::now()));
                }
            }
        }
        Ok(Self {
            hub: Some(hub),
            registry,
            sessions,
            error: None,
            tdlib_path: config.tdlib_path.clone(),
            session_dir: config.session_dir.clone(),
            theme: Theme::default(),
            settings_open: false,
            settings_nav: SettingsNav::new(),
            presets_ui: PresetsUi::new(),
            export_path: String::new(),
            account_name_edit: String::new(),
            account_color_edit: String::new(),
            account_edit_slot: None,
            scale: 100,
            remove_arm: None,
            remove_force_arm: false,
            removing: None,
            logout: None,
            incarnation: 0,
            scope_reset_confirm: false,
            account_notice,
            notify_shared,
            notify_tx,
            appearance: Arc::new(AppearancePrefs::default()),
            appearance_ui: AppearanceUiState::default(),
            privacy: Arc::new(PrivacyPrefs::default()),
            media: Arc::new(MediaPrefs::default()),
            message_prefs: Arc::new(MessagePrefs::default()),
            language_prefs: Arc::new(LanguagePrefs::default()),
            composer_ui: ComposerUiState::default(),
            filter_editor: FilterEditorUi::default(),
            alert_editor: AlertEditorUi::default(),
            tray_prefs: TrayPrefs::default(),
            tray: None,
            window_visible: true,
            tray_quit_requested: false,
            was_minimized: false,
            tray_attempted: false,
            tray_visibility_applied: false,
            last_badge: None,
            launcher: LauncherBadge::default(),
            startup_prefs: StartupPrefs::default(),
            last_opened_per_slot: BTreeMap::new(),
            startup_applied: HashSet::new(),
            local_chats_seeded: HashSet::new(),
            local_chats: LocalChatsStore::default(),
            local_chats_path: config.session_dir.join("local_chats.json"),
            prefs_notice: None,
            update_prefs: UpdatePrefs::default(),
            update_service: UpdateCheckService::new(),
            update_result: None,
            update_backoff_until: None,
            update_env_override: None,
            #[cfg(test)]
            update_notice_dismiss_rect: None,
            #[cfg(test)]
            update_notice_download_rect: None,
            #[cfg(test)]
            update_check_now_rect: None,
            #[cfg(test)]
            settings_layout: None,
            #[cfg(test)]
            settings_row_rects: Vec::new(),
            #[cfg(test)]
            last_account_avatar_rect: None,
            #[cfg(test)]
            last_account_avatar_in_rail: false,
            #[cfg(test)]
            last_rail_inner_rect: None,
            #[cfg(test)]
            last_central_rect: None,
            #[cfg(test)]
            last_account_remove_rect: None,
            base_config: config.clone(),
        })
    }

    /// Poll every connected account and record any newly-discovered identity into
    /// the persisted registry. Called once per frame before any UI renders.
    fn poll_accounts(&mut self) {
        let now = Instant::now();
        if self
            .account_notice
            .as_ref()
            .is_some_and(|(_, till)| now >= *till)
        {
            self.account_notice = None;
        }
        // Collect discovered identities first, then apply them after releasing the
        // mutable session borrow so we never hold `sessions` and `registry` mutably
        // at the same time.
        let ids: Vec<u32> = self.sessions.keys().copied().collect();
        let mut identities = Vec::new();
        for id in ids {
            if let Some(session) = self.sessions.get_mut(&id) {
                session.poll();
                if let Some(account) = session.account_id {
                    let uid = account.as_i64();
                    let label = session.self_label();
                    let known = self.registry.slots().iter().any(|slot| {
                        slot.id == id
                            && slot.user_id == Some(uid)
                            && (label.is_none() || slot.label == label)
                    });
                    if !known {
                        identities.push((id, uid, label));
                    }
                }
            }
        }
        for (id, uid, label) in identities {
            if self.registry.record_identity(id, uid, label).is_ok() {
                self.commit_registry();
            }
        }
        // After polling, advance any in-flight account sign-out; a session that has
        // reached Closed is finalized now that its state is current.
        self.tick_remove();
        // Likewise advance any in-flight log-out (not removal): recreate the session
        // once Closed, keeping the slot registered.
        self.tick_logout();
    }

    /// Whether an explicit `FUZZYGRAM_DISABLE_UPDATE_CHECK` env (non-empty) turns off
    /// automatic checks and hides the Settings rows. The env is read here (not
    /// per-use) so the gate, the Settings rows and the notice behave consistently;
    /// tests inject a value through [`TelegramApp::update_env_override`] instead of
    /// mutating the process environment.
    fn update_check_disabled(&self) -> bool {
        let value = self
            .update_env_override
            .clone()
            .or_else(|| std::env::var("FUZZYGRAM_DISABLE_UPDATE_CHECK").ok());
        env_check_disabled(value.as_deref())
    }

    /// Run the per-frame update gate: drain any completed result, then (unless
    /// disabled by env) submit one check when it is due, not in flight, and not in
    /// the 1h failure backoff. Never requests a repaint itself; the worker wakes
    /// the UI only when a result lands.
    fn tick_update_check(&mut self) {
        while let Some(outcome) = self.update_service.try_recv() {
            self.apply_update_outcome(outcome);
        }
        if self.update_check_disabled() {
            return;
        }
        let now_unix = unix_secs();
        let due = check_due(
            self.update_prefs.enabled,
            self.update_prefs.last_checked_unix,
            now_unix,
        );
        let backoff_ok = self
            .update_backoff_until
            .is_none_or(|till| Instant::now() >= till);
        if due && backoff_ok && !self.update_service.is_busy() {
            self.start_update_check();
        }
    }

    /// Record a completed check outcome. Success (up to date or available) records
    /// the check time so the daily gate is not re-armed; a failure arms the 1h
    /// backoff instead. Persistence happens through the normal save path.
    fn apply_update_outcome(&mut self, outcome: UpdateOutcome) {
        match &outcome {
            UpdateOutcome::UpToDate | UpdateOutcome::Available { .. } => {
                self.update_prefs.last_checked_unix = unix_secs();
                self.update_backoff_until = None;
            }
            UpdateOutcome::Failed => {
                self.update_backoff_until = Some(Instant::now() + Duration::from_secs(3600));
            }
        }
        self.update_result = Some(outcome);
    }

    /// Submit one check, ignoring the daily schedule but never while one is in
    /// flight. Used by the "Check now" button and the auto gate.
    fn start_update_check(&mut self) {
        let _ = self.update_service.submit();
    }

    /// Build a session for `config`. In production this creates a real client on
    /// the shared hub; the `None` hub branch only occurs in the fatal error state
    /// or in hermetic tests. `slot` is the account slot the session serves and is
    /// used to install the notification tap before any event.
    fn make_session(&self, slot: u32, config: &TdConfig) -> Result<TelegramSession, String> {
        match &self.hub {
            Some(hub) => {
                let client = hub.create_client(config, slot, Some(self.notify_tx.clone()))?;
                notify_service::set_command_sink(
                    &self.notify_shared,
                    slot,
                    Arc::new(client.command_handle()),
                );
                Ok(TelegramSession::new(Box::new(client), config))
            }
            None => self.make_test_session(config),
        }
    }

    #[cfg(test)]
    fn make_test_session(&self, config: &TdConfig) -> Result<TelegramSession, String> {
        // No native library available in tests: build the session from a fake
        // client so adding/removing accounts stays hermetic and offline.
        let client = Box::new(test_client::FakeClient::new());
        Ok(TelegramSession::new(client, config))
    }

    #[cfg(not(test))]
    fn make_test_session(&self, _config: &TdConfig) -> Result<TelegramSession, String> {
        // The hub is always present in production, so this only trips in the
        // fatal error state (where adding an account cannot create a client).
        Err("Network transport unavailable.".to_string())
    }

    /// A human-readable switcher label for `id`: the stored label, the discovered
    /// user id, or a generic slot name.
    fn account_label(&self, id: u32) -> String {
        // Honors a custom display name first, then the recorded identity label, then a
        // stable "Account N" fallback (see AccountRegistry::display_label).
        self.registry.display_label(id)
    }

    /// Mask phone numbers in a display string when streamer mode is on. Because the
    /// transform only touches real phone-number runs, names, usernames and "Account N"
    /// labels are left unchanged; this is safe to apply to any account-label surface
    /// (switcher, settings) where a phone number may appear.
    fn mask_for_streamer(&self, s: &str) -> String {
        if self.privacy.streamer_mode {
            crate::telegram::streamer::mask_phones_in_text(s)
        } else {
            s.to_string()
        }
    }

    /// The total unread count for the session in slot `id`. Because each account
    /// owns a distinct session, this is inherently isolated to that account.
    fn total_unread(&self, id: u32) -> i64 {
        self.sessions
            .get(&id)
            .map(TelegramSession::total_unread)
            .unwrap_or(0)
    }

    /// The avatar-menu entry text for `id`: the account label, marked "Signing out…"
    /// while a server-side sign-out is in flight, plus the unread badge.
    fn account_switcher_text(&self, id: u32) -> String {
        let label = self.account_label(id);
        let mut text = if self.removing.is_some_and(|r| r.slot == id) {
            format!("{label} · Signing out…")
        } else if self.logout.is_some_and(|l| l.slot == id) {
            format!("{label} · Logging out…")
        } else {
            label
        };
        let unread = self.total_unread(id);
        let pending = notify_service::pending_badge(&self.notify_shared, id) as i64;
        let badge = unread + pending;
        if badge > 0 {
            text = format!("{text} ({badge})");
        }
        self.mask_for_streamer(&text)
    }

    /// Switch the active account. Mutates only the registry's active slot; every
    /// session (including the previously-active one) is left untouched so switching
    /// never loses or resets another account's state.
    fn switch_account(&mut self, id: u32) {
        if self.registry.active() == id {
            return;
        }
        if self.registry.set_active(id).is_ok() {
            self.remove_arm = None;
            // Viewing the account clears its pending notification badge.
            notify_service::clear_badge(&self.notify_shared, id);
        }
        self.set_notice(format!("Switched to account {}.", self.account_label(id)));
        // Persist after the notice so a read-only failure can surface instead of
        // being hidden by the (presumably successful) switch message.
        self.commit_registry();
    }

    /// Register a new account slot, create its backing directory and start its
    /// session. Refuses to exceed [`accounts::MAX_ACCOUNTS`] and rolls the slot
    /// registration back if the client cannot be created.
    fn add_account(&mut self) -> Result<u32, String> {
        let slot = self.registry.add_slot()?;
        let cfg = match self.registry.config_for(slot.id, &self.base_config) {
            Ok(cfg) => cfg,
            Err(e) => {
                let _ = self.registry.remove_slot(slot.id);
                self.commit_registry();
                return Err(e);
            }
        };
        match self.make_session(slot.id, &cfg) {
            Ok(session) => {
                // A new account session is a fresh incarnation: its egui widgets must
                // never collide with a prior one.
                self.incarnation = self.incarnation.wrapping_add(1);
                self.sessions.insert(slot.id, session);
                // A fresh session resolves its own startup target once.
                self.startup_applied.remove(&slot.id);
                self.commit_registry();
                Ok(slot.id)
            }
            Err(e) => {
                let _ = self.registry.remove_slot(slot.id);
                self.commit_registry();
                Err(e)
            }
        }
    }

    /// Begin a server-side sign-out for `id`: ask its session to `logOut`, then
    /// keep the slot registered and marked "Signing out…" in the switcher until the
    /// server accepts the sign-out (the session reaches `authorizationStateLoggingOut`
    /// then `Closed`), or the user retries / force-removes from a second armed
    /// confirm after a timeout. Fail closed: with no live session, or a session that
    /// closes without ever logging out, the slot is kept and the user is offered
    /// Retry/Keep rather than having local data deleted on a guess.
    fn begin_remove(&mut self, id: u32) -> Result<(), String> {
        if id == 0 {
            return Err("Slot 0 is the root account and cannot be removed.".to_string());
        }
        let label = self.account_label(id);
        if self.registry.slots().iter().all(|slot| slot.id != id) {
            return Err(format!("Unknown account slot {id}."));
        }
        // One pending account change at a time: never overlap a remove with a
        // log-out, and never start a remove for a different slot while one is on the
        // same slot (re-arming the same slot is allowed, e.g. a Retry).
        if self.logout.is_some() {
            return Err(
                "Another account change is in progress; wait for it to finish.".to_string(),
            );
        }
        if self.removing.is_some_and(|r| r.slot != id) {
            return Err(
                "Another account change is in progress; wait for it to finish.".to_string(),
            );
        }
        // Ask the session to sign out. Even with no live session there is nothing to
        // wait for, but we still keep the slot (fail closed) rather than deleting
        // local data we cannot confirm was ever signed out.
        if let Some(session) = self.sessions.get_mut(&id) {
            session.request_log_out();
        }
        self.removing = Some(PendingRemove {
            slot: id,
            started: Instant::now(),
            timeout_noted: false,
        });
        self.remove_arm = None;
        self.remove_force_arm = false;
        self.set_notice(format!("Signing out account {label}…"));
        Ok(())
    }

    /// Advance an in-flight sign-out. Once the account's session has both been
    /// accepted by the server (LoggingOut observed) and reached `Closed`, it is
    /// finalized and its directory deleted. A timeout is surfaced once as a notice
    /// so the user can retry or force-remove from the armed confirmation modal.
    fn tick_remove(&mut self) {
        const REMOVE_TIMEOUT: Duration = Duration::from_secs(5);
        let Some(pr) = self.removing else {
            return;
        };
        let finished = match self.sessions.get(&pr.slot) {
            // Fail closed: only delete the slot directory once the server accepted
            // the sign-out. A merely-crashed `Closed` session (never saw LoggingOut)
            // keeps the slot so the user can retry or force-remove.
            Some(session) => {
                session.logout_completed() && matches!(session.state.auth, AuthState::Closed)
            }
            // No live session: nothing to observe, so keep the slot until the user
            // retries or force-removes.
            None => false,
        };
        if finished {
            if let Err(e) = self.remove_account(pr.slot) {
                // Never loop: clear the pending removal and surface the error.
                self.removing = None;
                self.set_notice(format!(
                    "Could not remove account {}: {e}",
                    self.account_label(pr.slot)
                ));
            }
            return;
        }
        if Instant::now() >= pr.started + REMOVE_TIMEOUT && !pr.timeout_noted {
            self.removing = Some(PendingRemove {
                timeout_noted: true,
                ..pr
            });
            self.set_notice(format!(
                "Account {} is taking a while to sign out — retry or force remove.",
                self.account_label(pr.slot)
            ));
        }
    }

    /// Begin a server-side log-out for `id` (any slot, including slot 0): ask its
    /// session to `logOut`, then wait for `authorizationStateClosed` before recreating
    /// a fresh session for the same slot directory so it shows the sign-in flow again.
    /// The slot stays registered and its recorded identity is cleared. If the slot has
    /// no live session there is nothing to wait for, so it is recreated immediately.
    fn begin_logout(&mut self, id: u32) -> Result<(), String> {
        let label = self.account_label(id);
        if self.registry.slots().iter().all(|slot| slot.id != id) {
            return Err(format!("Unknown account slot {id}."));
        }
        // One pending account change at a time: refuse a log-out while a removal is
        // in flight, or while another slot is already logging out (re-arming the same
        // slot stays allowed).
        if self.removing.is_some() {
            return Err(
                "Another account change is in progress; wait for it to finish.".to_string(),
            );
        }
        if self.logout.is_some_and(|l| l.slot != id) {
            return Err(
                "Another account change is in progress; wait for it to finish.".to_string(),
            );
        }
        if let Some(session) = self.sessions.get_mut(&id) {
            session.request_log_out();
        } else {
            self.recreate_session(id);
            self.logout = None;
            return Ok(());
        }
        self.logout = Some(PendingLogout {
            slot: id,
            started: Instant::now(),
            timeout_noted: false,
        });
        self.set_notice(format!("Logging out account {label}…"));
        Ok(())
    }

    /// Advance an in-flight log-out. Once the account's session reaches
    /// `authorizationStateClosed` (or there is no session), the slot's session is
    /// recreated and the recorded identity cleared, keeping the slot registered. A
    /// timeout is surfaced once as a notice so the user can retry from settings.
    fn tick_logout(&mut self) {
        const LOGOUT_TIMEOUT: Duration = Duration::from_secs(5);
        let Some(pl) = self.logout else {
            return;
        };
        let finished = match self.sessions.get(&pl.slot) {
            Some(session) => matches!(session.state.auth, AuthState::Closed),
            None => true,
        };
        if finished {
            let label = self.account_label(pl.slot);
            self.recreate_session(pl.slot);
            self.logout = None;
            self.set_notice(format!("Logged out account {label}."));
            return;
        }
        if Instant::now() >= pl.started + LOGOUT_TIMEOUT && !pl.timeout_noted {
            self.logout = Some(PendingLogout {
                timeout_noted: true,
                ..pl
            });
            self.set_notice(format!(
                "Account {} is taking a while to log out — retry from Settings.",
                self.account_label(pl.slot)
            ));
        }
    }

    /// Clear every piece of local, per-slot state for `id` (local pins/hidden chats,
    /// per-chat wallpapers, the remembered last-opened position) and persist the
    /// local-chats store. Used on logout and on removal so a fresh sign-in never
    /// inherits a prior account's local state. The wallpaper document, last-opened
    /// map and startup flags are persisted on the next `save()`.
    ///
    /// TODO(startup): after the session lane lands the `is_authenticated`-style
    /// user-id accessor, bind the verified user id alongside `last_opened` so an
    /// identity change on the same slot invalidates the remembered position. For now
    /// clearing on logout/removal is the safe (fail-closed) binding.
    fn clear_slot_local_state(&mut self, id: u32) {
        let key = id.to_string();
        // Clear the slot's local pins/hidden chats. `LocalChatsStore::remove_slot` is
        // test-only in the store, so instead overwrite the entry with an empty set
        // (the leftover empty key re-loads as "no local pins" and is harmless).
        if self.local_chats.slot(&key).is_some() {
            *self.local_chats.slot_mut(&key) = LocalChats::default();
            let _ = self.local_chats.save(&self.local_chats_path);
        }
        let prefix = format!("{key}:");
        Arc::make_mut(&mut self.appearance)
            .chat_wallpapers
            .retain(|k, _| !k.starts_with(&prefix));
        self.last_opened_per_slot.remove(&id);
        self.startup_applied.remove(&id);
        self.local_chats_seeded.remove(&id);
    }

    /// Drop the session in slot `id` (if any) and start a fresh one for the same slot
    /// directory, so a logged-out account shows the sign-in flow again. Clears the
    /// slot's recorded identity and saves. The slot stays registered.
    fn recreate_session(&mut self, id: u32) {
        // A logout is an identity change: drop the old session's local per-slot state
        // before the replacement is created (see [`Self::clear_slot_local_state`]).
        self.clear_slot_local_state(id);
        let cfg = match self.registry.config_for(id, &self.base_config) {
            Ok(cfg) => cfg,
            Err(_) => return,
        };
        // Drop the old (Closed / dead) session first so its client closes and
        // unregisters before the replacement is created for the same slot dir.
        self.sessions.remove(&id);
        // A recreated (sign-in-again) session is a fresh incarnation: namespacing its
        // widgets by (slot, incarnation) keeps a stale proxy/form from a prior
        // incarnation out of the new one.
        self.incarnation = self.incarnation.wrapping_add(1);
        if let Ok(session) = self.make_session(id, &cfg) {
            self.sessions.insert(id, session);
        }
        // A fresh session must resolve its own startup target once (also cleared
        // above, but kept explicit so the intent is clear).
        self.startup_applied.remove(&id);
        if self.registry.clear_identity(id).is_ok() {
            self.commit_registry();
        }
    }

    /// Finalize removal: drop the session (gracefully closing the TDLib client,
    /// which unregisters from the hub, and closing the account catalog), delete the
    /// slot's private backing directory, then unregister the slot and save. Falls
    /// back to slot 0 if the active slot was removed. Refuses slot 0, so the last
    /// account can never be dropped. Clears any pending sign-out state.
    fn remove_account(&mut self, id: u32) -> Result<(), String> {
        if id == 0 {
            return Err("Slot 0 is the root account and cannot be removed.".to_string());
        }
        let label = self.account_label(id);
        // Drop the session first so TdClient::Drop shuts the client down and
        // unregisters it from the hub, and the catalog handle is closed, before the
        // slot's directory is touched.
        self.sessions.remove(&id);
        // The slot is gone for good: clear its local per-slot state too.
        self.clear_slot_local_state(id);
        let dir = self
            .registry
            .slots()
            .iter()
            .find(|slot| slot.id == id)
            .map(|slot| self.registry.root().join(&slot.dir));
        // Delete the backing directory while the slot is still registered so the
        // root-escape guard applies. A directory already gone externally is not
        // fatal to the registry state.
        if let Some(dir) = dir
            && dir.exists()
            && let Err(e) = self.registry.delete_slot_dir(id)
        {
            self.account_notice = Some((
                format!("Could not remove account {id} data: {e}"),
                Instant::now(),
            ));
        }
        self.registry.remove_slot(id)?;
        // The account is gone for good: forget its notification cache. A dead
        // service swallows the send, so this never fails the removal.
        let _ = self
            .notify_tx
            .send((id, notify_service::NotifyInput::ForgetSlot));
        self.commit_registry();
        self.removing = None;
        self.remove_arm = None;
        self.remove_force_arm = false;
        self.set_notice(format!("Removed account {label}."));
        Ok(())
    }

    fn set_notice(&mut self, text: String) {
        self.account_notice = Some((text, Instant::now() + Duration::from_secs(4)));
    }

    /// Persist the account registry through the single commit path. On failure
    /// (including the read-only startup fallback, or an I/O error) it surfaces a
    /// notice so the user knows the change will not survive a restart.
    fn commit_registry(&mut self) {
        if let Err(err) = self.registry.save() {
            self.set_notice(err);
        }
    }

    /// Install the effective theme for the active account through the single
    /// theme path. The per-account override wins when present; otherwise the
    /// global theme is applied. Never installs the global theme over an active
    /// override, and `ctx` is always the current egui context.
    fn install_theme(&mut self, ctx: &egui::Context) {
        self.effective_theme().apply(ctx);
    }

    /// Load the persistence-backed preferences (appearance, tray, startup,
    /// last-opened) and the per-account local-chats store. Every parse fails closed:
    /// a corrupt or incompatible document falls back to [`Default`] and records a
    /// path-free notice rather than aborting startup. Never reads or logs secrets.
    fn load_persisted_prefs(&mut self, storage: Option<&dyn eframe::Storage>) {
        if let Some(json) = storage.and_then(|s| s.get_string(Self::APPEARANCE_KEY)) {
            let (prefs, err) = AppearancePrefs::from_json(&json);
            if let Some(err) = err {
                self.prefs_notice = Some(err);
            }
            self.appearance = Arc::new(prefs);
        }
        if let Some(json) = storage.and_then(|s| s.get_string(Self::PRIVACY_KEY)) {
            let (prefs, err) = PrivacyPrefs::from_json(&json);
            if let Some(err) = err {
                self.prefs_notice = Some(err);
            }
            self.privacy = Arc::new(prefs);
        }
        if let Some(json) = storage.and_then(|s| s.get_string(Self::MEDIA_KEY)) {
            let (prefs, err) = MediaPrefs::from_json(&json);
            if let Some(err) = err {
                self.prefs_notice = Some(err);
            }
            self.media = Arc::new(prefs);
        }
        if let Some(json) = storage.and_then(|s| s.get_string(Self::MESSAGES_KEY)) {
            let (prefs, err) = MessagePrefs::from_json(&json);
            if let Some(err) = err {
                self.prefs_notice = Some(err);
            }
            self.message_prefs = Arc::new(prefs);
        }
        if let Some(json) = storage.and_then(|s| s.get_string(Self::LANGUAGE_KEY)) {
            let (prefs, err) = LanguagePrefs::from_json(&json);
            if let Some(err) = err {
                self.prefs_notice = Some(err);
            }
            self.language_prefs = Arc::new(prefs);
        }
        if let Some(json) = storage.and_then(|s| s.get_string(Self::UPDATE_KEY)) {
            let (prefs, err) = UpdatePrefs::from_json(&json);
            if let Some(err) = err {
                self.prefs_notice = Some(err);
            }
            self.update_prefs = prefs;
        }
        // Never echo a stored wallpaper path into the text field (host paths must not
        // appear in the UI); the "Choose image…" field always starts empty. A set
        // custom-image state is indicated by the "Custom image set" label instead.
        self.appearance_ui.wallpaper_image_path.clear();
        if let Some(json) = storage.and_then(|s| s.get_string(Self::TRAY_KEY)) {
            self.tray_prefs = TrayPrefs::from_json(&json);
        }
        if let Some(json) = storage.and_then(|s| s.get_string(Self::STARTUP_KEY)) {
            self.startup_prefs = serde_json::from_str(&json).unwrap_or_default();
        }
        if let Some(json) = storage.and_then(|s| s.get_string(Self::LAST_OPENED_KEY)) {
            self.last_opened_per_slot = serde_json::from_str(&json).unwrap_or_default();
        }
        // Local chats: loaded from the session directory (never from the app store).
        self.local_chats_path = self.session_dir.join("local_chats.json");
        let (store, err) = LocalChatsStore::load(&self.local_chats_path);
        if let Some(err) = err {
            self.prefs_notice = Some(err);
        }
        self.local_chats = store;
    }

    /// Persist every preference document into `storage`. Serialization cannot fail
    /// for the bool-only tray doc; any other failure fails closed to its default.
    fn persist_prefs_into(&self, storage: &mut dyn eframe::Storage) {
        storage.set_string(Self::THEME_KEY, self.theme.id().to_owned());
        storage.set_string(Self::SCALE_KEY, self.scale.to_string());
        storage.set_string(Self::APPEARANCE_KEY, self.appearance.to_json());
        storage.set_string(Self::PRIVACY_KEY, self.privacy.to_json());
        storage.set_string(Self::MEDIA_KEY, self.media.to_json());
        storage.set_string(Self::MESSAGES_KEY, self.message_prefs.to_json());
        storage.set_string(Self::LANGUAGE_KEY, self.language_prefs.to_json());
        storage.set_string(Self::UPDATE_KEY, self.update_prefs.to_json());
        storage.set_string(Self::TRAY_KEY, self.tray_prefs.to_json());
        storage.set_string(
            Self::STARTUP_KEY,
            serde_json::to_string(&self.startup_prefs).unwrap_or_default(),
        );
        storage.set_string(
            Self::LAST_OPENED_KEY,
            serde_json::to_string(&self.last_opened_per_slot).unwrap_or_default(),
        );
    }

    /// The popup-menu entries for the active-account avatar button: one per
    /// registered account (switch, the active one shown selected), then "Add
    /// account" while under the hard cap, then "Settings". Nothing else.
    fn account_menu_entries(&self) -> Vec<AccountMenuEntry> {
        let mut entries = Vec::new();
        for slot in self.registry.slots() {
            entries.push(AccountMenuEntry::Switch(slot.id));
        }
        if (self.registry.slots().len() as u32) < accounts::MAX_ACCOUNTS {
            entries.push(AccountMenuEntry::AddAccount);
        }
        entries.push(AccountMenuEntry::Settings);
        entries
    }

    /// Perform the action for a chosen avatar-menu entry. Switching goes through the
    /// same registry/active-slot path as every other switcher; "Add account" reuses
    /// the existing add path (gated by the cap) and "Settings" opens the modal.
    fn account_menu_dispatch(&mut self, entry: AccountMenuEntry, ctx: &egui::Context) {
        match entry {
            AccountMenuEntry::Switch(id) => {
                if id != self.registry.active() {
                    self.switch_account(id);
                    self.install_theme(ctx);
                }
            }
            AccountMenuEntry::AddAccount => match self.add_account() {
                Ok(slot) => self.set_notice(format!("Added account {slot}.")),
                Err(e) => self.set_notice(e),
            },
            AccountMenuEntry::Settings => self.settings_open = true,
        }
    }

    /// Draw one row of the avatar popup menu, dispatching on click.
    fn account_menu_row_ui(&mut self, ui: &mut egui::Ui, entry: AccountMenuEntry) {
        let clicked = match entry {
            AccountMenuEntry::Switch(id) => ui
                .selectable_label(id == self.registry.active(), self.account_switcher_text(id))
                .clicked(),
            AccountMenuEntry::AddAccount => ui.button("Add account").clicked(),
            // The app's only Settings entry point: the gear glyph and its label, both
            // opening the modal (the former duplicate toolbar gear is gone).
            AccountMenuEntry::Settings => {
                ui.horizontal(|ui| {
                    let icon = ui::toolbar::icon_button(
                        ui,
                        ui::toolbar::Icon::Settings,
                        "Settings",
                        true,
                        self.settings_open,
                    );
                    let text = ui.button("Settings");
                    icon.clicked() || text.clicked()
                })
                .inner
            }
        };
        if clicked {
            self.account_menu_dispatch(entry, ui.ctx());
        }
    }

    /// Draw the round active-account avatar button and its popup menu. When a
    /// session for the active slot knows its own user id, the real profile photo is
    /// painted (fetched lazily exactly as the other avatar call sites do); otherwise
    /// a deterministic initials circle is shown. The popup opens on a primary click
    /// and lists every account, "Add account" (while under the cap) and "Settings".
    fn account_avatar_button_ui(&mut self, ui: &mut egui::Ui, radius: f32, _in_rail: bool) {
        let active = self.registry.active();
        let label = self.account_label(active);

        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(radius * 2.0, radius * 2.0), egui::Sense::click());
        #[cfg(test)]
        {
            self.last_account_avatar_rect = Some(rect);
            self.last_account_avatar_in_rail = _in_rail;
        }

        // Prefer the active session's own profile photo; fall back to a deterministic
        // initials circle when the account is not ready or its identity is unknown.
        let self_uid = self
            .sessions
            .get(&active)
            .and_then(|s| s.is_authenticated().then(|| s.self_user_id()).flatten());
        if let Some(uid) = self_uid
            && let Some(session) = self.sessions.get_mut(&active)
        {
            session.paint_avatar(ui, AvatarTarget::User(uid), rect.center(), radius);
            if !session.privacy().sfw_mode {
                let file_id = session
                    .state
                    .users
                    .get(&uid)
                    .and_then(|u| u.avatar.as_ref())
                    .map(|a| a.file_id);
                session.ensure_avatar(
                    AvatarTarget::User(uid),
                    file_id,
                    crate::telegram::raster::AUTO_PRIORITY,
                );
            }
        } else {
            // The finished slot's registry accent colour (when set) fills the initials
            // circle first; otherwise fall back to the deterministic label hash.
            let color = self
                .registry
                .color_rgb(active)
                .map(|[r, g, b]| egui::Color32::from_rgb(r, g, b))
                .unwrap_or_else(|| avatar_color(&label));
            let painter = ui.painter();
            painter.circle_filled(rect.center(), radius, color);
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                initials(&label),
                egui::FontId::proportional(radius * 0.7),
                egui::Color32::WHITE,
            );
        }

        let response = response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(label);
        egui::Popup::menu(&response).show(|ui| {
            for entry in self.account_menu_entries() {
                self.account_menu_row_ui(ui, entry);
            }
        });
    }

    /// The Settings > Accounts "Remove this account" row. Mirrors the exact gating of
    /// the removed status-bar switcher's "−" control: it is shown only for a non-root
    /// account when more than one account exists, and is disabled (with the same
    /// hover text) while any account remove/log-out is in flight, except for the slot
    /// being removed. Clicking it arms the same destructive-confirmation modal.
    fn account_remove_button_ui(&mut self, ui: &mut egui::Ui) {
        let active = self.registry.active();
        if self.registry.slots().len() <= 1 || active == 0 {
            #[cfg(test)]
            {
                self.last_account_remove_rect = None;
            }
            return;
        }
        let removal_here = self.removing.is_some_and(|r| r.slot == active);
        let disable_remove = (self.removing.is_some() || self.logout.is_some()) && !removal_here;
        let response = ui.add_enabled(!disable_remove, egui::Button::new("Remove this account"));
        #[cfg(test)]
        {
            self.last_account_remove_rect = Some(response.rect);
        }
        if response
            .on_disabled_hover_text("An account change is in progress.")
            .clicked()
        {
            self.remove_arm = Some(active);
        }
        ui.add_space(6.0);
    }

    /// The armed remove-account confirmation modal.
    fn remove_confirm_ui(&mut self, ctx: &egui::Context) {
        let Some(id) = self.remove_arm else {
            return;
        };
        let label = self.account_label(id);
        // A sign-out already in flight means this is the retry/force/keep prompt.
        let in_progress = self.removing.is_some_and(|r| r.slot == id);
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("account-remove-confirm")).show(ctx, |ui| {
            ui.set_max_width(340.0);
            if in_progress {
                ui.heading("Signing out");
                ui.label(format!(
                    "Account {label} is signing out on Telegram's servers."
                ));
                // Only after the sign-out has timed out can the user force-remove.
                let timed_out = self
                    .removing
                    .is_some_and(|r| r.slot == id && r.timeout_noted);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Retry").clicked() {
                        if let Err(e) = self.begin_remove(id) {
                            self.set_notice(e);
                        }
                        close = true;
                    }
                    if timed_out {
                        // Force remove is destructive to local data, so it needs a second
                        // explicit confirmation. Only shown once the sign-out has timed out.
                        if !self.remove_force_arm {
                            if ui.button("Force remove").clicked() {
                                self.remove_force_arm = true;
                            }
                        } else {
                            ui.weak("Deletes local data; the server session may stay active.");
                            if ui
                                .button(egui::RichText::new("Confirm force remove").strong())
                                .clicked()
                            {
                                if let Err(e) = self.remove_account(id) {
                                    self.set_notice(format!(
                                        "Could not remove account {label}: {e}"
                                    ));
                                }
                                close = true;
                            }
                        }
                    }
                    if ui.button("Keep").clicked() {
                        self.removing = None;
                        self.remove_force_arm = false;
                        self.set_notice(format!("Kept account {label}."));
                        close = true;
                    }
                });
            } else {
                ui.heading("Remove account");
                ui.label(format!("Disconnect and forget account {label}?"));
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                    if ui.button(egui::RichText::new("Remove").strong()).clicked() {
                        if let Err(e) = self.begin_remove(id) {
                            self.set_notice(format!("Could not remove account {label}: {e}"));
                        }
                        close = true;
                    }
                });
            }
        });
        if close || modal.should_close() {
            self.remove_arm = None;
            self.remove_force_arm = false;
        }
    }

    /// A hermetic constructor used by unit tests: no native hub, a caller-provided
    /// registry and session map. Exercises the account-management logic offline.
    #[cfg(test)]
    fn new_for_test(
        registry: AccountRegistry,
        sessions: BTreeMap<u32, TelegramSession>,
        base_config: TdConfig,
    ) -> Self {
        let session_dir = registry.root().to_path_buf();
        let local_chats_path = session_dir.join("local_chats.json");
        let noop_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let (notify_shared, notify_tx) = start_fznotify(noop_wake);
        // A default inert update runner: it always reports the running version (up
        // to date), so no network is touched and no check can spuriously fail until
        // an individual test swaps it via `set_runner`.
        let default_update_body = format!(
            r#"{{"tag_name":"v{}","html_url":"https://github.com/sepffuzzball/fuzzygram/releases/tag/v{}","draft":false,"prerelease":false}}"#,
            current_version(),
            current_version()
        );
        let update_service =
            UpdateCheckService::with_runner(Box::new(move || Ok(default_update_body.clone())));
        let mut app = Self {
            hub: None,
            registry,
            sessions,
            error: None,
            tdlib_path: PathBuf::new(),
            session_dir,
            theme: Theme::default(),
            settings_open: false,
            settings_nav: SettingsNav::new(),
            presets_ui: PresetsUi::new(),
            export_path: String::new(),
            account_name_edit: String::new(),
            account_color_edit: String::new(),
            account_edit_slot: None,
            scale: 100,
            remove_arm: None,
            remove_force_arm: false,
            removing: None,
            logout: None,
            incarnation: 0,
            scope_reset_confirm: false,
            account_notice: None,
            notify_shared,
            notify_tx,
            appearance: Arc::new(AppearancePrefs::default()),
            appearance_ui: AppearanceUiState::default(),
            privacy: Arc::new(PrivacyPrefs::default()),
            media: Arc::new(MediaPrefs::default()),
            message_prefs: Arc::new(MessagePrefs::default()),
            language_prefs: Arc::new(LanguagePrefs::default()),
            composer_ui: ComposerUiState::default(),
            filter_editor: FilterEditorUi::default(),
            alert_editor: AlertEditorUi::default(),
            tray_prefs: TrayPrefs::default(),
            tray: None,
            window_visible: true,
            tray_quit_requested: false,
            was_minimized: false,
            tray_attempted: false,
            tray_visibility_applied: false,
            last_badge: None,
            launcher: LauncherBadge::default(),
            startup_prefs: StartupPrefs::default(),
            last_opened_per_slot: BTreeMap::new(),
            startup_applied: HashSet::new(),
            local_chats_seeded: HashSet::new(),
            local_chats: LocalChatsStore::default(),
            local_chats_path,
            prefs_notice: None,
            update_prefs: UpdatePrefs::default(),
            update_service,
            update_result: None,
            update_backoff_until: None,
            update_env_override: None,
            #[cfg(test)]
            update_notice_dismiss_rect: None,
            #[cfg(test)]
            update_notice_download_rect: None,
            #[cfg(test)]
            update_check_now_rect: None,
            #[cfg(test)]
            settings_layout: None,
            #[cfg(test)]
            settings_row_rects: Vec::new(),
            #[cfg(test)]
            last_account_avatar_rect: None,
            #[cfg(test)]
            last_account_avatar_in_rail: false,
            #[cfg(test)]
            last_rail_inner_rect: None,
            #[cfg(test)]
            last_central_rect: None,
            #[cfg(test)]
            last_account_remove_rect: None,
            base_config,
        };
        // Load the local-chats store (and any defaults) from the session dir. No
        // app storage is available in tests, so only the filesystem-backed parts
        // (local chats) are read here.
        app.load_persisted_prefs(None);
        app
    }

    fn settings_ui(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        #[cfg(test)]
        self.settings_row_rects.clear();
        let previous_theme = self.theme;
        let previous_scale = self.scale;
        let theme_ids = self.theme_ids();
        // A logout confirmed inside a row is deferred until after the modal closure,
        // because `begin_logout` needs `&mut self` after the session borrow ends.
        let mut logout_slot: Option<u32> = None;
        let mut close = false;
        // Size the dialog so its frame keeps SETTINGS_EDGE clear of every window
        // edge: the outer size is the window minus the edges (capped on big
        // screens), and the content gets that minus the popup frame's chrome.
        let screen = ctx.content_rect();
        let style = ctx.style();
        let chrome = style.spacing.menu_margin.sum()
            + egui::Vec2::splat(2.0 * style.visuals.window_stroke().width);
        let outer = (screen.size() - egui::Vec2::splat(2.0 * SETTINGS_EDGE)).min(SETTINGS_MAX_SIZE);
        let inner = (outer - chrome).max(SETTINGS_MIN_INNER);
        let modal = egui::Modal::new(egui::Id::new("telegram-settings")).show(ctx, |ui| {
            ui.set_width(inner.x);
            // Fixed header.
            let top = ui.cursor().top();
            ui.heading("Settings");
            ui.separator();
            let header_h = ui.cursor().top() - top;
            // Fixed footer: gap, separator, gap, Done button.
            let item_gap = ui.spacing().item_spacing.y;
            let button_h = ui.spacing().interact_size.y.max(
                ui.text_style_height(&egui::TextStyle::Button)
                    + 2.0 * ui.spacing().button_padding.y,
            );
            let footer_h = 2.0 * item_gap + SETTINGS_SEPARATOR_H + button_h;
            let body_h = (inner.y - header_h - footer_h).max(120.0);
            // Reserve the body once; the columns below are explicit, disjoint child
            // rects inside it, each with its own top-down layout and scroll scope.
            let (body_area, _) =
                ui.allocate_exact_size(egui::vec2(inner.x, body_h), egui::Sense::hover());
            let compact = inner.x < SETTINGS_NAV_MIN_W + SETTINGS_GUTTER + SETTINGS_CONTENT_MIN_W;
            let (search, nav_rows, picker, nav_column, content_column, nav_scroll, body_scroll);
            if compact {
                // One column: search and a section picker above the scrolling body.
                let mut col = settings_column(ui, "settings-compact-column", body_area);
                search = SettingsNav::search_field(&mut col, &mut self.settings_nav).rect;
                picker = Some(SettingsNav::section_picker(&mut col, &mut self.settings_nav).rect);
                col.separator();
                nav_rows = Vec::new();
                nav_column = None;
                content_column = body_area;
                nav_scroll = None;
                body_scroll = egui::ScrollArea::vertical()
                    .id_salt("settings-body")
                    .max_height(col.available_height())
                    .auto_shrink([false, false])
                    .show(&mut col, |ui| {
                        self.settings_rows_ui(ui, &theme_ids, &mut logout_slot);
                    });
            } else {
                // Two columns: sidebar | gutter with divider | content.
                let nav_w = (inner.x * 0.24).clamp(SETTINGS_NAV_MIN_W, SETTINGS_NAV_MAX_W);
                let nav_rect =
                    egui::Rect::from_min_size(body_area.min, egui::vec2(nav_w, body_area.height()));
                let content_rect = egui::Rect::from_min_max(
                    egui::pos2(nav_rect.right() + SETTINGS_GUTTER, body_area.top()),
                    body_area.max,
                );
                ui.painter().vline(
                    nav_rect.right() + SETTINGS_GUTTER / 2.0,
                    body_area.y_range(),
                    ui.visuals().widgets.noninteractive.bg_stroke,
                );
                // Sidebar: the search stays pinned above the scrolling section list.
                let mut nav_ui = settings_column(ui, "settings-nav-column", nav_rect);
                search = SettingsNav::search_field(&mut nav_ui, &mut self.settings_nav).rect;
                nav_ui.separator();
                let list = egui::ScrollArea::vertical()
                    .id_salt("settings-nav")
                    .max_height(nav_ui.available_height())
                    .auto_shrink([false, false])
                    .show(&mut nav_ui, |ui| {
                        SettingsNav::section_list(ui, &mut self.settings_nav)
                    });
                nav_rows = list.inner.rows.clone();
                nav_scroll = Some(list);
                picker = None;
                nav_column = Some(nav_rect);
                content_column = content_rect;
                let mut body_ui = settings_column(ui, "settings-body-column", content_rect);
                body_scroll = egui::ScrollArea::vertical()
                    .id_salt("settings-body")
                    .max_height(body_ui.available_height())
                    .auto_shrink([false, false])
                    .show(&mut body_ui, |ui| {
                        self.settings_rows_ui(ui, &theme_ids, &mut logout_slot);
                    });
            }
            ui.separator();
            let done = ui.button("Done");
            if done.clicked() {
                close = true;
            }
            #[cfg(test)]
            {
                self.settings_layout = Some(SettingsLayoutProbe {
                    screen,
                    modal: egui::Rect::NOTHING,
                    body_area,
                    compact,
                    search,
                    nav_rows,
                    picker,
                    nav_column,
                    content_column,
                    nav_scroll: nav_scroll.map(strip_scroll_output),
                    body_scroll: strip_scroll_output(body_scroll),
                    done: done.rect,
                });
            }
            #[cfg(not(test))]
            let _ = (
                search,
                nav_rows,
                picker,
                nav_column,
                content_column,
                nav_scroll,
                body_scroll,
            );
        });
        #[cfg(test)]
        if let Some(probe) = self.settings_layout.as_mut() {
            probe.modal = modal.response.rect;
        }
        if self.theme != previous_theme {
            // Install the effective theme: if the active account has a per-account
            // override, the changed global theme must not override it.
            self.install_theme(ctx);
        }
        if self.scale != previous_scale {
            ctx.set_zoom_factor(f32::from(self.scale) / 100.0);
        }
        if let Some(id) = logout_slot {
            if let Err(e) = self.begin_logout(id) {
                self.set_notice(e);
            } else {
                close = true;
            }
        }
        if close || modal.should_close() {
            self.settings_open = false;
        }
    }

    /// The allowed theme id slugs (for validating per-account overrides and imports).
    fn theme_ids(&self) -> Vec<&'static str> {
        Theme::ALL.iter().map(|theme| theme.id()).collect()
    }

    /// Build a settings snapshot from the live registry, theme and scale. Proxy
    /// auto-switch is account-scoped on the active session; with no live session it
    /// reports the default (off). Never carries secrets.
    fn settings_snapshot(&self) -> SettingsSnapshot {
        let mut accounts = Vec::new();
        for slot in self.registry.slots() {
            accounts.push(settings_presets::AccountLook {
                slot_id: slot.id,
                name: slot.display_name.clone(),
                color: slot.color.clone(),
                theme: slot.theme.clone(),
                muted: Some(slot.notify_muted),
                sound: slot.sound.clone(),
            });
        }
        let proxy = self
            .sessions
            .get(&self.registry.active())
            .map(TelegramSession::proxy_auto_switch)
            .unwrap_or(false);
        SettingsSnapshot {
            version: settings_presets::SNAPSHOT_VERSION,
            theme: Some(self.theme.id().to_string()),
            ui_scale: Some(u32::from(self.scale)),
            accounts,
            proxy: Some(settings_presets::ProxyPrefs { auto_switch: proxy }),
        }
    }

    /// Apply a confirmed snapshot, consuming the same validated change set
    /// ([`settings_presets::plan_patch`]) the preview was built from, so Apply can
    /// never diverge from what the user saw. Fields the import leaves omitted
    /// (None) are left unchanged; unknown slots are skipped. Theme is installed
    /// through the single theme path, and any registry setter error is reported.
    fn apply_settings_snapshot(&mut self, snapshot: &SettingsSnapshot, ctx: &egui::Context) {
        let current = self.settings_snapshot();
        let patch = settings_presets::plan_patch(&current, snapshot);
        let theme_ids = self.theme_ids();
        let mut setter_errors = Vec::new();

        if let Some(theme) = patch.theme.as_deref()
            && let Some(theme) = Theme::parse(theme)
        {
            self.theme = theme;
        }
        if let Some(scale) = patch.ui_scale {
            self.scale =
                scale.clamp(settings_presets::SCALE_MIN, settings_presets::SCALE_MAX) as u16;
        }
        // Proxy auto-switch is account-scoped on the active session; apply it there so
        // an imported/confirmed snapshot's flag takes effect immediately.
        if let Some(auto_switch) = patch.proxy_auto_switch
            && let Some(session) = self.sessions.get_mut(&self.registry.active())
        {
            session.set_proxy_auto_switch(auto_switch);
        }
        for account in &patch.accounts {
            if let Some(name) = &account.name
                && let Err(e) = self.registry.set_display_name(account.slot_id, Some(name))
            {
                setter_errors.push(e);
            }
            if let Some(color) = &account.color
                && let Err(e) = self.registry.set_color(account.slot_id, Some(color))
            {
                setter_errors.push(e);
            }
            if let Some(theme) = &account.theme
                && let Err(e) = self
                    .registry
                    .set_theme(account.slot_id, Some(theme), &theme_ids)
            {
                setter_errors.push(e);
            }
            if let Some(muted) = account.muted
                && let Err(e) = self.registry.set_notify_muted(account.slot_id, muted)
            {
                setter_errors.push(e);
            }
            if let Some(sound) = &account.sound
                && let Err(e) = self.registry.set_sound(account.slot_id, Some(sound))
            {
                setter_errors.push(e);
            }
        }
        if !setter_errors.is_empty() {
            self.set_notice(format!(
                "Some account settings were not applied: {}",
                setter_errors.join("; ")
            ));
        }
        self.commit_registry();
        // Re-install the effective theme (the global theme may have changed, and an
        // account override may have been added/removed).
        self.install_theme(ctx);
    }

    /// Copy an exported JSON document to the system clipboard.
    fn copy_export(&mut self, json: &str) {
        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(json.to_owned())) {
            Ok(()) => self.set_notice("Export JSON copied to the clipboard.".to_string()),
            Err(e) => self.set_notice(format!("Could not copy export: {e}")),
        }
    }

    /// Save an exported JSON document to `self.export_path`.
    fn save_export(&mut self, json: &str) {
        if self.export_path.trim().is_empty() {
            self.set_notice("Set an export path first.".to_string());
            return;
        }
        let path = PathBuf::from(self.export_path.trim());
        match std::fs::write(&path, json) {
            Ok(()) => self.set_notice(format!("Export saved to {}.", path.display())),
            Err(e) => self.set_notice(format!("Could not save export: {e}")),
        }
    }

    /// Advance the proxy auto-switch logic on every live session. No-op per session
    /// unless that account's auto-switch is enabled.
    fn tick_proxy_all(&mut self) {
        let now = Instant::now();
        for session in self.sessions.values_mut() {
            session.tick_proxy(now);
        }
    }

    /// If any session just staged a proxy/socks link import, surface the settings
    /// window on the "Proxy & network" section — switching to that session's account
    /// first if needed (a link belongs to a specific account).
    fn check_open_proxy_settings(&mut self) {
        let mut open_slot: Option<u32> = None;
        for (slot, session) in self.sessions.iter_mut() {
            if session.take_open_proxy_settings() {
                open_slot = Some(*slot);
                break;
            }
        }
        if let Some(slot) = open_slot {
            if self.registry.active() != slot {
                self.switch_account(slot);
            }
            self.settings_open = true;
            self.settings_nav.selected_section = Some(SettingsSection::ProxyAndNetwork);
            self.settings_nav.query.clear();
        }
    }

    /// Give every session the list of other accounts it may copy packs to. Only slots other
    /// than the session's own, whose session exists and is signed in (auth ready), are
    /// offered; the label is the exact text the account switcher shows. Called every frame
    /// before the session UI runs. Never persisted.
    fn sync_pack_copy_targets(&mut self) {
        let slot_ids: Vec<u32> = self.sessions.keys().copied().collect();
        // Snapshot readiness and labels before mutating any session, so no session is
        // borrowed while another is being read.
        let mut signed_in: HashMap<u32, bool> = HashMap::new();
        let mut labels: HashMap<u32, String> = HashMap::new();
        for slot in &slot_ids {
            let ready = self
                .sessions
                .get(slot)
                .is_some_and(|s| s.state.auth.is_ready());
            signed_in.insert(*slot, ready);
            if ready {
                labels.insert(*slot, self.account_label(*slot));
            }
        }
        let mut batch: Vec<(u32, Vec<PackCopyTarget>)> = Vec::new();
        for source in &slot_ids {
            let mut targets = Vec::new();
            for other in &slot_ids {
                if other == source {
                    continue;
                }
                if signed_in.get(other).copied().unwrap_or(false) {
                    let label = labels.get(other).cloned().unwrap_or_default();
                    targets.push(PackCopyTarget {
                        slot: *other,
                        label,
                    });
                }
            }
            batch.push((*source, targets));
        }
        for (slot, targets) in batch {
            if let Some(session) = self.sessions.get_mut(&slot) {
                session.set_pack_copy_targets(targets);
            }
        }
    }

    /// Drain each session's staged "copy packs to another account" intent and dispatch it to
    /// the target account. The target is resolved at apply time: if it is missing, equals the
    /// source slot, or is not signed in, the intent is dropped and the source is told via a
    /// generic notice. Otherwise the target receives the entries for its own
    /// resolve -> preview -> confirm -> apply import, and the app switches to that account so
    /// the preview is visible.
    fn sync_pack_copies(&mut self, now: Instant) {
        let source_slots: Vec<u32> = self.sessions.keys().copied().collect();
        for source in source_slots {
            let intent = self
                .sessions
                .get_mut(&source)
                .and_then(TelegramSession::take_pack_copy);
            let Some(intent) = intent else {
                continue;
            };
            let exists = self.sessions.contains_key(&intent.target_slot);
            let signed_in = self
                .sessions
                .get(&intent.target_slot)
                .is_some_and(|s| s.state.auth.is_ready());
            match resolve_pack_copy_target(source, intent.target_slot, exists, signed_in) {
                Some(target) => {
                    if let Some(dest) = self.sessions.get_mut(&target) {
                        dest.receive_pack_copy(intent.entries, now);
                    }
                    if self.registry.active() != target {
                        self.switch_account(target);
                    }
                }
                None => {
                    if let Some(src) = self.sessions.get_mut(&source) {
                        src.set_pack_transfer_notice("That account isn't available");
                    }
                }
            }
        }
    }

    /// Publish the UI-side notification state to the background `fznotify`
    /// service: the presence snapshot, the current privacy preferences, each
    /// registered account's mute/sound snapshot, and each session's
    /// [`notify_service::NotifyPrefs`] (republished only when it actually
    /// changes). The service, not this thread, runs the notification policy and
    /// dispatches badges/sounds/toasts. Never logs message text or names.
    fn publish_notify_state(&mut self, ctx: &egui::Context) {
        let shared = Arc::clone(&self.notify_shared);
        // Publish the presence snapshot (hidden/minimized is not focused).
        notify_service::set_presence(&shared, self.current_presence(ctx));
        // Publish the current privacy preferences (desktop-notification toggles,
        // redaction policy, streamer mode). The service clones the Arc per
        // message, so re-publishing is cheap.
        notify_service::set_privacy(&shared, Arc::clone(&self.privacy));
        // Publish each registered account's notification snapshot.
        for slot in self.registry.slots() {
            notify_service::set_slot(
                &shared,
                notify_service::NotifySlot {
                    slot: slot.id,
                    notify_muted: slot.notify_muted,
                    sound: slot.sound.clone(),
                },
            );
        }
        // Publish each session's notification-relevant prefs, only on change.
        let slot_ids: Vec<u32> = self.sessions.keys().copied().collect();
        for slot in slot_ids {
            if let Some(session) = self.sessions.get(&slot) {
                let prefs = Arc::new(session.notify_prefs(&slot.to_string()));
                notify_service::publish_prefs(&shared, slot, prefs);
            }
        }
    }

    /// Build the current UI presence snapshot from live `ctx` input and window
    /// state. Shared by `publish_notify_state` and the immediate hide/show
    /// publication so the same fields are always used.
    fn current_presence(&self, ctx: &egui::Context) -> notify_service::UiPresence {
        let active = self.registry.active();
        let open_chat = self
            .sessions
            .get(&active)
            .and_then(TelegramSession::open_chat_id);
        notify_service::UiPresence {
            app_focused: ctx.input(|i| i.focused),
            window_visible: self.window_visible,
            minimized: ctx.input(|i| i.viewport().minimized).unwrap_or(false),
            active_slot: active,
            open_chat_id: open_chat,
        }
    }

    /// Render every visible settings row grouped by section. Each section body is
    /// only drawn when the search/section filter has at least one match, and each
    /// row is gated independently by [`SettingsNav::entry_visible`].
    fn settings_rows_ui(
        &mut self,
        ui: &mut egui::Ui,
        theme_ids: &[&'static str],
        logout_slot: &mut Option<u32>,
    ) {
        for section in SettingsSection::ALL {
            if !self.settings_nav.section_matches(section) {
                continue;
            }
            ui.label(egui::RichText::new(section.label()).strong());
            ui.separator();
            match section {
                SettingsSection::Appearance => self.appearance_rows_ui(ui),
                SettingsSection::Media => self.media_rows_ui(ui),
                SettingsSection::Accounts => self.accounts_rows_ui(ui, theme_ids),
                SettingsSection::Notifications => self.notifications_rows_ui(ui),
                SettingsSection::Language => self.language_rows_ui(ui),
                SettingsSection::PrivacyAndSecurity => self.privacy_rows_ui(ui, logout_slot),
                SettingsSection::ProxyAndNetwork => self.proxy_rows_ui(ui),
                SettingsSection::Tray => self.tray_rows_ui(ui),
                SettingsSection::Startup => self.startup_rows_ui(ui),
                SettingsSection::Advanced => self.advanced_rows_ui(ui, theme_ids),
            }
            ui.add_space(10.0);
        }
    }

    /// Appearance: theme + interface scale.
    fn appearance_rows_ui(&mut self, ui: &mut egui::Ui) {
        if self.settings_nav.entry_visible("theme") {
            ui.label(egui::RichText::new("Appearance theme").strong());
            egui::ComboBox::from_id_salt("settings-theme")
                .selected_text(self.theme.label())
                .show_ui(ui, |ui| {
                    for theme in Theme::ALL {
                        ui.selectable_value(&mut self.theme, theme, theme.label());
                    }
                });
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("ui_scale") {
            ui.label(egui::RichText::new("Interface scale").strong());
            ui.weak("Resize text, images, and controls together.");
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::Slider::new(&mut self.scale, Self::SCALE_RANGE).suffix("%"));
                if ui.button("Reset to 100%").clicked() {
                    self.scale = 100;
                }
            });
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("density") {
            ui.label(egui::RichText::new("Chat density").strong());
            ui.weak("Row height and spacing in the chat list.");
            let mut density = self.appearance.density;
            egui::ComboBox::from_id_salt("settings-density")
                .selected_text(density.label())
                .show_ui(ui, |ui| {
                    for option in Density::ALL {
                        ui.selectable_value(&mut density, option, option.label());
                    }
                });
            if density != self.appearance.density {
                Arc::make_mut(&mut self.appearance).density = density;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("bubble_shape") {
            ui.label(egui::RichText::new("Bubble shape").strong());
            let mut shape = self.appearance.bubble_shape;
            egui::ComboBox::from_id_salt("settings-bubble-shape")
                .selected_text(shape.label())
                .show_ui(ui, |ui| {
                    for option in BubbleShape::ALL {
                        ui.selectable_value(&mut shape, option, option.label());
                    }
                });
            if shape != self.appearance.bubble_shape {
                Arc::make_mut(&mut self.appearance).bubble_shape = shape;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("bubble_tail") {
            let mut tail = self.appearance.bubble_tail;
            if ui.checkbox(&mut tail, "Show a speech tail").changed() {
                Arc::make_mut(&mut self.appearance).bubble_tail = tail;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("bubble_max_width") {
            ui.label(egui::RichText::new("Bubble max width").strong());
            let mut pct = self.appearance.bubble_max_width_pct;
            if ui
                .add(egui::Slider::new(&mut pct, 40..=90).suffix("%"))
                .changed()
            {
                Arc::make_mut(&mut self.appearance).bubble_max_width_pct = pct;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("font_size") {
            ui.label(egui::RichText::new("Font size").strong());
            ui.weak("Scales all chat text.");
            let mut size = self.appearance.font_size_pt;
            if ui
                .add(egui::Slider::new(&mut size, 11.0..=20.0).text("pt"))
                .changed()
            {
                let prefs = Arc::make_mut(&mut self.appearance);
                prefs.font_size_pt = size.clamp(11.0, 20.0);
                Self::apply_font_size(ui.ctx(), prefs.font_size_pt);
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("font_family") {
            ui.label(egui::RichText::new("Font family").strong());
            if self.appearance_ui.font_entries.is_none() {
                self.appearance_ui.font_entries = Some(fonts::system_font_families());
            }
            let entries = self.appearance_ui.font_entries.clone().unwrap_or_default();
            let current = self.appearance.font_family.clone();
            if let Some(choice) = fonts::font_picker_ui(
                ui,
                &mut self.appearance_ui.font_picker,
                &entries,
                current.as_deref(),
            ) {
                match fonts::install(ui.ctx(), choice.as_deref()) {
                    Ok(()) => Arc::make_mut(&mut self.appearance).font_family = choice,
                    Err(err) => self.set_notice(err),
                }
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("wallpaper") {
            ui.label(egui::RichText::new("Wallpaper").strong());
            self.wallpaper_picker_ui(ui);
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("reset_appearance") {
            self.reset_appearance_ui(ui);
        }
    }

    /// Reset-then-scale egui text styles so the change never compounds across
    /// frames (the global style would otherwise be re-multiplied each call).
    fn apply_font_size(ctx: &egui::Context, font_size_pt: f32) {
        let desired = font_size_pt.clamp(11.0, 20.0);
        ctx.style_mut(|style| {
            style.text_styles = egui::Style::default().text_styles;
            AppearancePrefs::apply_text_styles(style, desired);
        });
    }

    /// Record a named settings-row widget rect and its clip for tests.
    #[cfg(test)]
    fn record_settings_row(&mut self, name: &'static str, ui: &egui::Ui, rect: egui::Rect) {
        self.settings_row_rects.push((name, rect, ui.clip_rect()));
    }

    /// The wallpaper gallery: preset swatches plus a custom image path. Any choice
    /// mutates the shared appearance prefs and is persisted through `save`.
    fn wallpaper_picker_ui(&mut self, ui: &mut egui::Ui) {
        let palette = self.effective_theme().resolve(ui.ctx().theme());
        let selected = self.appearance.wallpaper.clone();
        let mut changed: Option<Wallpaper> = None;
        ui.horizontal_wrapped(|ui| {
            let is_sel = matches!(selected, Wallpaper::Theme);
            if ui.selectable_label(is_sel, "Theme").clicked() && !is_sel {
                changed = Some(Wallpaper::Theme);
            }
            for preset in SolidPreset::ALL {
                let w = Wallpaper::Solid { preset };
                let is_sel = selected == w;
                if wallpaper::preview_swatch(ui, &w, &palette, egui::vec2(56.0, 40.0))
                    .on_hover_text(preset.label())
                    .clicked()
                    && !is_sel
                {
                    changed = Some(w);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            for preset in GradientPreset::ALL {
                let w = Wallpaper::Gradient { preset };
                let is_sel = selected == w;
                if wallpaper::preview_swatch(ui, &w, &palette, egui::vec2(56.0, 40.0))
                    .on_hover_text(preset.label())
                    .clicked()
                    && !is_sel
                {
                    changed = Some(w);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            for preset in PatternPreset::ALL {
                let w = Wallpaper::Pattern { preset };
                let is_sel = selected == w;
                if wallpaper::preview_swatch(ui, &w, &palette, egui::vec2(56.0, 40.0))
                    .on_hover_text(preset.label())
                    .clicked()
                    && !is_sel
                {
                    changed = Some(w);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Custom image").strong());
            if matches!(&self.appearance.wallpaper, Wallpaper::Image { .. }) {
                ui.weak("Custom image set");
            }
        });
        // Label, field and actions stack so a narrow body column never clips them:
        // the field takes the column's real width and the actions wrap underneath.
        ui.label("Choose image:");
        let field = settings_path_field(
            ui,
            &mut self.appearance_ui.wallpaper_image_path,
            "/absolute/path/to/image",
        );
        #[cfg(test)]
        self.record_settings_row("wallpaper_path", ui, field.rect);
        #[cfg(not(test))]
        let _ = field;
        ui.horizontal_wrapped(|ui| {
            let apply = ui.button("Apply");
            #[cfg(test)]
            self.record_settings_row("wallpaper_apply", ui, apply.rect);
            if apply.clicked() {
                let path = PathBuf::from(self.appearance_ui.wallpaper_image_path.trim());
                match wallpaper::validate_image_path(&path) {
                    Ok(canonical) => match canonical.to_str() {
                        Some(s) => {
                            changed = Some(Wallpaper::Image {
                                path: s.to_string(),
                            });
                            self.appearance_ui.wallpaper_image_error = None;
                        }
                        None => {
                            self.appearance_ui.wallpaper_image_error =
                                Some("wallpaper image path is not valid text".to_string());
                        }
                    },
                    Err(err) => self.appearance_ui.wallpaper_image_error = Some(err),
                }
            }
            if matches!(&self.appearance.wallpaper, Wallpaper::Image { .. }) {
                let remove = ui.button("Remove image");
                #[cfg(test)]
                self.record_settings_row("wallpaper_remove", ui, remove.rect);
                if remove.clicked() {
                    changed = Some(Wallpaper::Theme);
                }
            }
        });
        if let Some(err) = &self.appearance_ui.wallpaper_image_error {
            ui.colored_label(egui::Color32::from_rgb(220, 90, 90), err);
        }
        if let Some(w) = changed {
            let is_image = matches!(&w, Wallpaper::Image { .. });
            Arc::make_mut(&mut self.appearance).wallpaper = w;
            if !is_image {
                self.appearance_ui.wallpaper_image_error = None;
            }
        }
    }

    /// A two-step "Reset appearance" with an armed confirmation, so a single click
    /// can never wipe the user's customisation by accident.
    fn reset_appearance_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Reset appearance").strong());
        if !self.appearance_ui.reset_arm {
            if ui.button("Reset to defaults").clicked() {
                self.appearance_ui.reset_arm = true;
            }
            return;
        }
        ui.weak("Restore density, bubble shape, font and wallpaper?");
        ui.horizontal(|ui| {
            if ui
                .button(egui::RichText::new("Confirm reset").strong())
                .clicked()
            {
                *Arc::make_mut(&mut self.appearance) = AppearancePrefs::default();
                Self::apply_font_size(ui.ctx(), 14.0);
                let _ = fonts::install(ui.ctx(), None);
                self.appearance_ui.wallpaper_image_path.clear();
                self.appearance_ui.wallpaper_image_error = None;
                self.appearance_ui.reset_arm = false;
            }
            if ui.button("Cancel").clicked() {
                self.appearance_ui.reset_arm = false;
            }
        });
    }

    /// System tray behaviour (show/minimize/close/start-minimized). Each row is
    /// gated by its own settings-search entry, mirroring `appearance_rows_ui`.
    fn tray_rows_ui(&mut self, ui: &mut egui::Ui) {
        if self.settings_nav.entry_visible("tray_enabled") {
            let mut enabled = self.tray_prefs.enabled;
            if ui.checkbox(&mut enabled, "Show tray icon").changed() {
                self.tray_prefs.enabled = enabled;
                if !enabled {
                    // Disabling the tray must never leave a hidden window unreachable.
                    self.disable_tray(ui.ctx());
                }
            }
        }
        if self.settings_nav.entry_visible("tray_minimize") {
            ui.checkbox(&mut self.tray_prefs.minimize_to_tray, "Minimize to tray");
        }
        if self.settings_nav.entry_visible("tray_close") {
            ui.checkbox(&mut self.tray_prefs.close_to_tray, "Close to tray");
        }
        if self.settings_nav.entry_visible("tray_start_minimized") {
            ui.checkbox(
                &mut self.tray_prefs.start_minimized,
                "Start minimized to tray",
            );
        }
        if self.settings_nav.entry_visible("tray_unread_badge") {
            ui.checkbox(
                &mut self.tray_prefs.unread_badge,
                "Show unread count (title, taskbar, tray)",
            );
        }
    }

    /// Startup behaviour (open-on-start and remember-last-chat) plus a one-line
    /// explanation of hidden chats. The folder picker only offers lists that exist
    /// on the active account; Main and Archive are always present.
    fn startup_rows_ui(&mut self, ui: &mut egui::Ui) {
        if self.settings_nav.entry_visible("startup_open") {
            ui.label(egui::RichText::new("Open on start").strong());
            ui.weak("Choose what to open on launch.");
            let mut available = vec![ChatListId::Main, ChatListId::Archive];
            if let Some(session) = self.sessions.get(&self.registry.active()) {
                for list in session.available_lists() {
                    if !available.contains(&list) {
                        available.push(list);
                    }
                }
            }
            let mut target = self.startup_prefs.open_on_start.clone();
            egui::ComboBox::from_id_salt("startup-open")
                .selected_text(match &target {
                    StartupTarget::LastOpened => "Last opened".to_string(),
                    StartupTarget::Folder(list) => chat_list_label(list),
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut target, StartupTarget::LastOpened, "Last opened");
                    for list in &available {
                        let option = StartupTarget::Folder(*list);
                        ui.selectable_value(&mut target, option, chat_list_label(list));
                    }
                });
            if target != self.startup_prefs.open_on_start {
                self.startup_prefs.open_on_start = target;
            }
            ui.add_space(6.0);
        }
        if self
            .settings_nav
            .entry_visible("startup_remember_last_chat")
        {
            ui.checkbox(
                &mut self.startup_prefs.remember_last_chat,
                "Reopen the last folder/chat on start",
            );
            ui.weak("Off: start at the folder root rather than reopening a chat.");
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("hidden_chats") {
            ui.label(egui::RichText::new("Hidden chats").strong());
            ui.weak(
                "Chats you hide stay hidden on this device only; they are never \
                 deleted and can be unhidden from the folder menu.",
            );
            ui.add_space(6.0);
        }
    }

    /// Accounts: per-account name/color/theme, order and shortcut mapping.
    fn accounts_rows_ui(&mut self, ui: &mut egui::Ui, theme_ids: &[&'static str]) {
        let active = self.registry.active();
        let Some(slot) = self
            .registry
            .slots()
            .iter()
            .find(|s| s.id == active)
            .cloned()
        else {
            return;
        };
        let label = self.account_label(active);
        if self.settings_nav.entry_visible("account_name") {
            ui.label(egui::RichText::new("Account name").strong());
            ui.weak(format!(
                "For {} (slot {active})",
                self.mask_for_streamer(&label)
            ));
            if self.account_edit_slot != Some(active) {
                self.account_name_edit = slot.display_name.clone().unwrap_or_default();
                self.account_edit_slot = Some(active);
            }
            if ui
                .text_edit_singleline(&mut self.account_name_edit)
                .changed()
            {
                match self
                    .registry
                    .set_display_name(active, Some(self.account_name_edit.trim()))
                {
                    Ok(()) => self.commit_registry(),
                    Err(err) => self.set_notice(err),
                }
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("account_color") {
            ui.label(egui::RichText::new("Account color").strong());
            ui.weak("#RRGGBB accent (clear to disable).");
            if self.account_edit_slot != Some(active) {
                self.account_color_edit = slot.color.clone().unwrap_or_default();
                self.account_edit_slot = Some(active);
            }
            if self.settings_nav.entry_visible("account_name") {
                // The two buffers reload together; do not re-branch.
            }
            if ui
                .text_edit_singleline(&mut self.account_color_edit)
                .changed()
            {
                let value = self.account_color_edit.trim();
                let value = if value.is_empty() { None } else { Some(value) };
                match self.registry.set_color(active, value) {
                    Ok(()) => self.commit_registry(),
                    Err(err) => self.set_notice(err),
                }
            }
            if let Some(rgb) = self.registry.color_rgb(active) {
                let [r, g, b] = rgb;
                ui.colored_label(
                    egui::Color32::from_rgb(r, g, b),
                    format!("#{:02X}{:02X}{:02X}", r, g, b),
                );
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("account_theme") {
            ui.label(egui::RichText::new("Account theme").strong());
            ui.weak("Overrides the global theme for this account only.");
            let mut chosen = slot.theme.clone();
            let selected = chosen.as_deref().unwrap_or("Inherit global");
            egui::ComboBox::from_id_salt("settings-account-theme")
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut chosen, None, "Inherit global");
                    for theme in Theme::ALL {
                        ui.selectable_value(
                            &mut chosen,
                            Some(theme.id().to_string()),
                            theme.label(),
                        );
                    }
                });
            if chosen != slot.theme {
                match self
                    .registry
                    .set_theme(active, chosen.as_deref(), theme_ids)
                {
                    Ok(()) => {
                        self.commit_registry();
                        // A per-account override edit must re-install the effective
                        // theme immediately.
                        self.install_theme(ui.ctx());
                    }
                    Err(err) => self.set_notice(err),
                }
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("accounts_edit_profile") {
            ui.label(egui::RichText::new("Profile").strong());
            ui.weak("Your name, username, bio and photo on Telegram.");
            let ready = self
                .sessions
                .get(&active)
                .is_some_and(|s| s.state.auth.is_ready());
            let button = ui
                .add_enabled(ready, egui::Button::new("Edit profile…"))
                .on_disabled_hover_text("Available once this account is signed in.");
            if button.clicked()
                && let Some(session) = self.sessions.get_mut(&active)
            {
                session.open_profile_editor();
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("account_order") {
            ui.label(egui::RichText::new("Account order").strong());
            let pos = self.registry.slots().iter().position(|s| s.id == active);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(pos.is_some_and(|p| p > 0), egui::Button::new("Move up"))
                    .clicked()
                {
                    let _ = self
                        .registry
                        .move_slot(active, pos.unwrap_or(0).saturating_sub(1));
                    self.commit_registry();
                }
                if ui
                    .add_enabled(
                        pos.is_some_and(|p| p + 1 < self.registry.slots().len()),
                        egui::Button::new("Move down"),
                    )
                    .clicked()
                {
                    let _ = self.registry.move_slot(active, pos.unwrap_or(0) + 1);
                    self.commit_registry();
                }
            });
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("account_shortcuts") {
            ui.label(egui::RichText::new("Account shortcuts").strong());
            ui.weak("Ctrl+1..3 switch to the account at that position.");
            let slots = self.registry.slots();
            for (index, slot) in slots.iter().enumerate() {
                if index >= 3 {
                    break;
                }
                ui.label(format!(
                    "Ctrl+{} → {}",
                    index + 1,
                    self.account_label(slot.id)
                ));
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("account_remove") {
            self.account_remove_button_ui(ui);
        }
    }

    /// Notifications: per-account mute and sound.
    fn notifications_rows_ui(&mut self, ui: &mut egui::Ui) {
        let active = self.registry.active();
        let Some(slot) = self
            .registry
            .slots()
            .iter()
            .find(|s| s.id == active)
            .cloned()
        else {
            return;
        };
        let label = self.account_label(active);
        if self.settings_nav.entry_visible("notifications_mute") {
            ui.label(egui::RichText::new("Notification mute").strong());
            ui.weak(format!(
                "For {label} (slot {active}); the badge still increments."
            ));
            let mut muted = slot.notify_muted;
            if ui
                .checkbox(&mut muted, "Muted (no sound for this account)")
                .changed()
            {
                match self.registry.set_notify_muted(active, muted) {
                    Ok(()) => self.commit_registry(),
                    Err(err) => self.set_notice(err),
                }
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("notification_sound") {
            ui.label(egui::RichText::new("Notification sound").strong());
            let mut chosen = slot.sound.clone().unwrap_or_else(|| "none".to_string());
            let selected = telegram::notifications::sound_label(&chosen);
            egui::ComboBox::from_id_salt("settings-account-sound")
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for sound in telegram::notifications::SOUND_IDS {
                        ui.selectable_value(
                            &mut chosen,
                            (*sound).to_string(),
                            telegram::notifications::sound_label(sound),
                        );
                    }
                });
            if chosen != slot.sound.clone().unwrap_or_else(|| "none".to_string()) {
                let value = if chosen == "none" {
                    None
                } else {
                    Some(chosen.as_str())
                };
                match self.registry.set_sound(active, value) {
                    Ok(()) => self.commit_registry(),
                    Err(err) => self.set_notice(err),
                }
            }
            ui.add_space(6.0);
        }
        // Account-level notification scope defaults, per-scope exceptions and the
        // global reset. Each section is gated independently by `entry_visible`.
        self.notification_scope_rows_ui(ui);
    }

    /// Settings > Language: the "Translate to" target-language picker. In-app only (the
    /// bubble shows the translation and a toggle line; it never copies the message).
    fn language_rows_ui(&mut self, ui: &mut egui::Ui) {
        if self.settings_nav.entry_visible("translate_to") {
            ui.label(egui::RichText::new("Translate to").strong());
            ui.weak("The target language for the Translate context-menu item (in-app only).");
            let mut current = self.language_prefs.translate_to.clone();
            egui::ComboBox::from_id_salt("translate-to")
                .selected_text(current.clone())
                .show_ui(ui, |ui| {
                    for lang in telegram::translate::TRANSLATE_LANGUAGES {
                        ui.selectable_value(&mut current, (*lang).to_string(), *lang);
                    }
                });
            if current != self.language_prefs.translate_to {
                Arc::make_mut(&mut self.language_prefs).translate_to = current;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("draft_translate_to") {
            ui.label(egui::RichText::new("Translate my drafts to").strong());
            ui.weak("The target language for the Translate draft menu item (in-app only).");
            let mut current = self.language_prefs.draft_translate_to.clone();
            egui::ComboBox::from_id_salt("draft-translate-to")
                .selected_text(current.clone())
                .show_ui(ui, |ui| {
                    for lang in telegram::translate::TRANSLATE_LANGUAGES {
                        ui.selectable_value(&mut current, (*lang).to_string(), *lang);
                    }
                });
            if current != self.language_prefs.draft_translate_to {
                Arc::make_mut(&mut self.language_prefs).draft_translate_to = current;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("chinese_convert") {
            ui.label(egui::RichText::new("Chinese conversion").strong());
            ui.weak("Convert Simplified/Traditional Chinese text with the system opencc.");
            let opencc_missing = self
                .sessions
                .get(&self.registry.active())
                .map(|s| s.opencc_availability() == telegram::opencc::Availability::Missing)
                .unwrap_or(false);
            if opencc_missing {
                ui.weak("opencc not found");
            }
            let mut current = self.language_prefs.chinese_convert.clone();
            egui::ComboBox::from_id_salt("chinese-convert")
                .selected_text(telegram::opencc::opencc_config_label(&current))
                .show_ui(ui, |ui| {
                    for (id, label) in telegram::opencc::OPENCC_CONFIGS {
                        ui.selectable_value(&mut current, (*id).to_string(), *label);
                    }
                });
            if current != self.language_prefs.chinese_convert {
                Arc::make_mut(&mut self.language_prefs).chinese_convert = current;
            }
            ui.add_space(6.0);
        }
    }

    /// Notification scope (account-level default) sections: per-scope preview / sound /
    /// mentions / pinned toggles, the per-scope exceptions list, and the global reset.
    /// Each section is gated independently by `entry_visible` so the search filter can
    /// never show a row the user filtered out. The per-scope sections show "Loading..."
    /// until the scope defaults are received; the exceptions section loads lazily when
    /// opened (at most one request per scope in flight); the global reset is a
    /// two-step destructive confirmation.
    fn notification_scope_rows_ui(&mut self, ui: &mut egui::Ui) {
        let active = self.registry.active();
        let Some(session) = self.sessions.get_mut(&active) else {
            ui.weak("No live session for this account.");
            return;
        };
        // The scope defaults / exceptions / reset block is meaningless (and would show
        // "Loading..." forever) while the account is not authorized. Same readiness gate
        // the rest of the settings UI uses here: `state.auth.is_ready()`.
        if !session.state.auth.is_ready() {
            return;
        }
        let scopes = [
            (
                "notification_scope_private",
                "Private chats",
                telegram::notify_scope::NotifyScope::Private,
            ),
            (
                "notification_scope_group",
                "Groups",
                telegram::notify_scope::NotifyScope::Group,
            ),
            (
                "notification_scope_channel",
                "Channels",
                telegram::notify_scope::NotifyScope::Channel,
            ),
        ];
        for (key, title, scope) in scopes {
            if !self.settings_nav.entry_visible(key) {
                continue;
            }
            ui.add_space(4.0);
            egui::CollapsingHeader::new(title)
                .default_open(false)
                .show(ui, |ui| {
                    scope_settings_toggles(ui, session, scope);
                });
        }
        // Per-scope exception list. Opened lazily: the lists are requested on the first
        // frame the body is shown (each scope is throttled to one in-flight request).
        if self.settings_nav.entry_visible("notification_exceptions") {
            ui.add_space(4.0);
            egui::CollapsingHeader::new("Notification exceptions")
                .default_open(false)
                .show(ui, |ui| {
                    for (_, title, scope) in scopes {
                        ui.label(egui::RichText::new(title).strong());
                        let in_flight = session.scope_exceptions_in_flight(scope);
                        match session.scope_exceptions_snapshot(scope) {
                            telegram::notify_scope::ExceptionList::Loading => {
                                session.request_scope_exceptions(scope);
                                ui.weak("Loading...");
                            }
                            telegram::notify_scope::ExceptionList::Failed => {
                                ui.weak("Couldn't load exceptions");
                                if !in_flight && ui.small_button("Refresh").clicked() {
                                    session.request_scope_exceptions(scope);
                                }
                            }
                            telegram::notify_scope::ExceptionList::Loaded(_) => {
                                // A scope can list chats that have all returned to
                                // defaults; those rows are filtered, so the list may
                                // be empty even when the id vector is non-empty. Treat
                                // that exactly like the empty-ids case: "No exceptions"
                                // plus a Refresh control.
                                if session.exceptions_list_empty(scope) {
                                    ui.weak("No exceptions");
                                    if !in_flight && ui.small_button("Refresh").clicked() {
                                        session.request_scope_exceptions(scope);
                                    }
                                } else {
                                    // While a mute/reset request is in flight, a further
                                    // action would supersede it (latest wins), so disable
                                    // the per-row Reset buttons.
                                    let busy = session.chat_mute_in_flight();
                                    let rows = session.exception_rows(scope);
                                    for row in rows {
                                        ui.horizontal(|ui| {
                                            ui.label(&row.title);
                                            if !row.summary.is_empty() {
                                                ui.weak(&row.summary);
                                            }
                                            if ui
                                                .add_enabled(!busy, egui::Button::new("Reset"))
                                                .clicked()
                                            {
                                                session.reset_exception_chat(row.chat_id);
                                            }
                                        });
                                    }
                                    if !in_flight && ui.small_button("Refresh").clicked() {
                                        session.request_scope_exceptions(scope);
                                    }
                                }
                            }
                        }
                    }
                });
        }
        // Global reset: a two-step destructive confirmation.
        if self.settings_nav.entry_visible("notification_reset_all") {
            ui.add_space(4.0);
            if !self.scope_reset_confirm {
                if ui
                    .button("Reset all notification settings")
                    .on_hover_text(
                        "Restore every per-scope default and every per-chat setting to the server defaults.",
                    )
                    .clicked()
                {
                    self.scope_reset_confirm = true;
                }
            } else {
                ui.horizontal(|ui| {
                    ui.label("Reset everything?");
                    if ui.button("Reset all").clicked() {
                        session.reset_all_notification_settings();
                        self.scope_reset_confirm = false;
                    }
                    if ui.button("Cancel").clicked() {
                        self.scope_reset_confirm = false;
                    }
                });
            }
        }
        ui.add_space(6.0);
    }

    /// Media: per-format autoplay switches, the autoplay size cap and the media/sticker
    /// render sizes. Every row is gated independently by [`SettingsNav::entry_visible`]
    /// so the search filter cannot show a row the user filtered out.
    fn media_rows_ui(&mut self, ui: &mut egui::Ui) {
        if self.settings_nav.entry_visible("media_autoplay") {
            ui.label(egui::RichText::new("Autoplay").strong());
            ui.weak("Controls which animated media plays in place. Disabled media shows its static cover instead.");
            let prefs = &mut *Arc::make_mut(&mut self.media);
            let mut gifs = prefs.autoplay_gifs;
            if ui.checkbox(&mut gifs, "Autoplay GIFs").changed() {
                prefs.autoplay_gifs = gifs;
            }
            let mut videos = prefs.autoplay_videos;
            if ui.checkbox(&mut videos, "Autoplay videos").changed() {
                prefs.autoplay_videos = videos;
            }
            let mut video_stickers = prefs.autoplay_video_stickers;
            if ui
                .checkbox(&mut video_stickers, "Autoplay video stickers")
                .changed()
            {
                prefs.autoplay_video_stickers = video_stickers;
            }
            let mut animated_stickers = prefs.autoplay_animated_stickers;
            if ui
                .checkbox(&mut animated_stickers, "Autoplay animated stickers")
                .changed()
            {
                prefs.autoplay_animated_stickers = animated_stickers;
            }
            let mut animated_emoji = prefs.autoplay_animated_emoji;
            if ui
                .checkbox(&mut animated_emoji, "Animate custom emoji")
                .changed()
            {
                prefs.autoplay_animated_emoji = animated_emoji;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("media_autoplay_limit") {
            ui.label(egui::RichText::new("Autoplay size limit").strong());
            ui.weak("Media larger than this is not auto-downloaded (its static cover is shown).");
            let mut mb = self.media.autoplay_max_mb;
            if ui
                .add(egui::Slider::new(&mut mb, 1..=30).text("MB"))
                .changed()
            {
                Arc::make_mut(&mut self.media).autoplay_max_mb = mb;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("media_max_height") {
            ui.label(egui::RichText::new("Media height").strong());
            ui.weak("Maximum rendered height of an inline media row (still larger media is scaled down).");
            let mut height = self.media.media_max_height;
            if ui
                .add(egui::Slider::new(&mut height, 120..=800).text("px"))
                .changed()
            {
                Arc::make_mut(&mut self.media).media_max_height = height;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("media_sticker_size") {
            ui.label(egui::RichText::new("Sticker size").strong());
            ui.weak("Rendered sticker size; the static sticker cover is proportionally smaller.");
            let mut size = self.media.sticker_size;
            if ui
                .add(egui::Slider::new(&mut size, 64..=256).text("px"))
                .changed()
            {
                Arc::make_mut(&mut self.media).sticker_size = size;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("message_time_format") {
            ui.label(egui::RichText::new("Time format").strong());
            ui.weak("How message send and edit times are shown in chat bubbles.");
            let mut fmt = self.message_prefs.time_format;
            let mut changed = false;
            ui.horizontal(|ui| {
                if ui.radio(fmt == TimeFormat::H24, "24-hour").clicked() {
                    fmt = TimeFormat::H24;
                    changed = true;
                }
                if ui.radio(fmt == TimeFormat::H12, "12-hour").clicked() {
                    fmt = TimeFormat::H12;
                    changed = true;
                }
            });
            if changed {
                Arc::make_mut(&mut self.message_prefs).time_format = fmt;
            }
            ui.add_space(6.0);
        }
        self.composer_rows_ui(ui);
    }

    /// Media > Composer: the optional formatting toolbar toggle, saved message
    /// templates and text-replacement rules. Every row is gated independently by
    /// [`SettingsNav::entry_visible`] so search never shows a filtered-out row.
    fn composer_rows_ui(&mut self, ui: &mut egui::Ui) {
        if self.settings_nav.entry_visible("composer_format_toolbar") {
            ui.label(egui::RichText::new("Formatting toolbar").strong());
            ui.weak("Shows a formatting toolbar (bold, italic, quote, code block, clear) above the composer input.");
            let mut show = self.message_prefs.show_format_toolbar;
            if ui
                .checkbox(&mut show, "Show the formatting toolbar")
                .changed()
            {
                Arc::make_mut(&mut self.message_prefs).show_format_toolbar = show;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("composer_templates") {
            ui.label(egui::RichText::new("Message templates").strong());
            ui.weak(
                "Saved blocks of text inserted from the composer's Templates menu. A name must be 1-64 characters; the text 1-4096 characters.",
            );
            let prefs = &mut *Arc::make_mut(&mut self.message_prefs);
            let mut delete: Option<usize> = None;
            for i in 0..prefs.templates.len() {
                let template = prefs.templates[i].clone();
                ui.horizontal(|ui| {
                    let mut name = template.name.clone();
                    let mut text = template.text.clone();
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut name)
                                .desired_width(180.0)
                                .hint_text("Name"),
                        )
                        .changed()
                    {
                        let name = name.trim().to_string();
                        if (1..=64).contains(&name.chars().count()) {
                            prefs.templates[i].name = name;
                        }
                    }
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut text)
                                .desired_width(f32::INFINITY)
                                .hint_text("Text"),
                        )
                        .changed()
                        && (1..=4096).contains(&text.chars().count())
                    {
                        prefs.templates[i].text = text;
                    }
                    if ui.button("Delete").clicked() {
                        delete = Some(i);
                    }
                });
            }
            if let Some(i) = delete {
                prefs.templates.remove(i);
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.composer_ui.template_name)
                        .desired_width(180.0)
                        .hint_text("New template name"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.composer_ui.template_text)
                        .desired_width(240.0)
                        .hint_text("Text"),
                );
                let name = self.composer_ui.template_name.trim();
                let text = self.composer_ui.template_text.trim();
                let name_ok = !name.is_empty()
                    && (1..=64).contains(&name.chars().count())
                    && !text.is_empty()
                    && (1..=4096).contains(&text.chars().count());
                if ui.add_enabled(name_ok, egui::Button::new("Add")).clicked() {
                    prefs.templates.push(Template {
                        name: name.to_string(),
                        text: text.to_string(),
                    });
                    self.composer_ui.template_name.clear();
                    self.composer_ui.template_text.clear();
                }
            });
            ui.weak(format!(
                "{} of {} template slots used.",
                prefs.templates.len(),
                MAX_TEMPLATES
            ));
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("composer_replacements") {
            ui.label(egui::RichText::new("Text replacements").strong());
            ui.weak(
                "When you type a matching word and then a space, it is replaced. Ctrl+Z right after undoes it.",
            );
            let prefs = &mut *Arc::make_mut(&mut self.message_prefs);
            let mut enabled = prefs.replacements_enabled;
            if ui
                .checkbox(&mut enabled, "Enable text replacements")
                .changed()
            {
                prefs.replacements_enabled = enabled;
            }
            let mut delete: Option<usize> = None;
            for i in 0..prefs.replacements.len() {
                let replacement = prefs.replacements[i].clone();
                ui.horizontal(|ui| {
                    let mut from = replacement.from.clone();
                    let mut to = replacement.to.clone();
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut from)
                                .desired_width(120.0)
                                .hint_text("From"),
                        )
                        .changed()
                    {
                        let from = from.trim().to_string();
                        if (1..=32).contains(&from.chars().count())
                            && !from.chars().any(|c| c.is_whitespace())
                            && !prefs
                                .replacements
                                .iter()
                                .enumerate()
                                .any(|(j, r2)| j != i && r2.from == from)
                        {
                            prefs.replacements[i].from = from;
                        }
                    }
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut to)
                                .desired_width(320.0)
                                .hint_text("To"),
                        )
                        .changed()
                        && (1..=1024).contains(&to.chars().count())
                    {
                        prefs.replacements[i].to = to;
                    }
                    if ui.button("Delete").clicked() {
                        delete = Some(i);
                    }
                });
            }
            if let Some(i) = delete {
                prefs.replacements.remove(i);
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.composer_ui.replacement_from)
                        .desired_width(120.0)
                        .hint_text("From"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.composer_ui.replacement_to)
                        .desired_width(240.0)
                        .hint_text("To"),
                );
                let from = self.composer_ui.replacement_from.trim();
                let to = self.composer_ui.replacement_to.trim();
                let to_ok = !to.is_empty() && (1..=1024).contains(&to.chars().count());
                let from_ok = !from.is_empty()
                    && (1..=32).contains(&from.chars().count())
                    && !from.chars().any(|c| c.is_whitespace())
                    && to_ok
                    && !prefs.replacements.iter().any(|r| r.from == from);
                if ui.add_enabled(from_ok, egui::Button::new("Add")).clicked() {
                    prefs.replacements.push(Replacement {
                        from: from.to_string(),
                        to: to.to_string(),
                    });
                    self.composer_ui.replacement_from.clear();
                    self.composer_ui.replacement_to.clear();
                }
            });
            ui.weak(format!(
                "{} of {} replacement slots used.",
                prefs.replacements.len(),
                MAX_REPLACEMENTS
            ));
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("composer_shortcuts") {
            ui.label(egui::RichText::new("Keyboard shortcuts").strong());
            ui.weak(
                "Rebind each action to any Ctrl or Alt key. Esc, Enter/Shift+Enter, \
                 Ctrl+Z/C/V/X/A and the media-player keys stay fixed.",
            );
            let prefs = Arc::make_mut(&mut self.message_prefs);
            // Resolve an active capture: Esc cancels, any other key press is a candidate.
            let mut captured: Option<(ShortcutAction, String)> = None;
            let mut cancelled = false;
            if let Some(action) = self.composer_ui.shortcut_capture {
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    cancelled = true;
                } else if let Some((mods, key)) = captured_key_press(ui) {
                    let sc = egui::KeyboardShortcut::new(shortcuts::canonical_modifiers(mods), key);
                    captured = Some((action, shortcuts::format_binding(&sc)));
                }
            }
            // Apply a captured candidate (valid) or expose its error; stop capturing.
            if let Some((action, binding)) = &captured {
                if let Some(err) = shortcuts::binding_error(prefs, *action, binding) {
                    self.composer_ui.shortcut_error = Some((*action, err));
                } else {
                    prefs
                        .shortcut_overrides
                        .retain(|o| ShortcutAction::from_id(&o.action) != Some(*action));
                    prefs.shortcut_overrides.push(ShortcutOverride {
                        action: action.id().to_string(),
                        binding: binding.clone(),
                    });
                    prefs.sanitize();
                    self.composer_ui.shortcut_error = None;
                }
                self.composer_ui.shortcut_capture = None;
            } else if cancelled {
                self.composer_ui.shortcut_capture = None;
                self.composer_ui.shortcut_error = None;
            }
            if ui
                .add_enabled(
                    !prefs.shortcut_overrides.is_empty(),
                    egui::Button::new("Reset all"),
                )
                .clicked()
            {
                prefs.shortcut_overrides.clear();
            }
            let capturing = self.composer_ui.shortcut_capture;
            let mut next_capture = capturing;
            let mut next_error = self.composer_ui.shortcut_error.clone();
            for action in ShortcutAction::ALL {
                ui.horizontal(|ui| {
                    ui.label(action.label());
                    if capturing == Some(action) {
                        ui.weak("Press a key... (Esc to cancel)");
                    } else {
                        ui.weak(shortcuts::effective_text(prefs, action));
                    }
                    if capturing.is_none() && ui.button("Change").clicked() {
                        next_capture = Some(action);
                        next_error = None;
                    }
                    if shortcuts::has_override(prefs, action) && ui.button("Reset").clicked() {
                        prefs
                            .shortcut_overrides
                            .retain(|o| ShortcutAction::from_id(&o.action) != Some(action));
                        if next_error.as_ref().is_some_and(|(a, _)| *a == action) {
                            next_error = None;
                        }
                    }
                });
                if let Some((err_action, err)) = &next_error
                    && *err_action == action
                {
                    ui.weak(err.clone());
                }
            }
            self.composer_ui.shortcut_capture = next_capture;
            self.composer_ui.shortcut_error = next_error;
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("message_menu") {
            ui.label(egui::RichText::new("Message context menu").strong());
            ui.weak(
                "Show, hide and reorder the items in a message's right-click menu. \
                 Items that don't apply to a message are still hidden.",
            );
            let prefs = Arc::make_mut(&mut self.message_prefs);
            let order = message_menu::ordered_ids(prefs);
            let mut move_at: Option<(usize, bool)> = None; // (index, up)
            for (i, id) in order.iter().enumerate() {
                ui.horizontal(|ui| {
                    let mut visible = message_menu::is_visible(prefs, *id);
                    if ui.checkbox(&mut visible, id.label()).changed() {
                        set_menu_item_visible(prefs, *id, visible);
                    }
                    if i > 0 && ui.button("Up").clicked() {
                        move_at = Some((i, true));
                    }
                    if i + 1 < order.len() && ui.button("Down").clicked() {
                        move_at = Some((i, false));
                    }
                });
            }
            if let Some((i, up)) = move_at {
                reorder_menu_item(prefs, i, up);
            }
            if ui.button("Reset to default").clicked() {
                prefs.message_menu.clear();
            }
            ui.add_space(6.0);
        }
    }

    /// Privacy & security: privacy toggles, sign-out (armed confirm) and active
    /// sessions.
    fn privacy_rows_ui(&mut self, ui: &mut egui::Ui, logout_slot: &mut Option<u32>) {
        let active = self.registry.active();
        let op_pending = self.removing.is_some() || self.logout.is_some();
        let label = self.account_label(active);
        let masked_label = self.mask_for_streamer(&label);
        if self.settings_nav.entry_visible("privacy_sfw") {
            ui.label(egui::RichText::new("Safe-for-work mode").strong());
            ui.weak("Hides profile pictures and group photos, shortens chat names to initials, and covers photos, GIFs and videos.");
            let mut value = self.privacy.sfw_mode;
            if ui
                .checkbox(&mut value, "Enable safe-for-work mode")
                .changed()
            {
                Arc::make_mut(&mut self.privacy).sfw_mode = value;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("privacy_streamer") {
            ui.label(egui::RichText::new("Streamer mode").strong());
            ui.weak(
                "Masks phone numbers, hides locally hidden chats, and blurs session and proxy details. Notification redaction arrives with desktop notifications.",
            );
            let mut value = self.privacy.streamer_mode;
            if ui.checkbox(&mut value, "Enable streamer mode").changed() {
                Arc::make_mut(&mut self.privacy).streamer_mode = value;
            }
            ui.add_space(6.0);
        }
        if self
            .settings_nav
            .entry_visible("privacy_desktop_notifications")
        {
            ui.label(egui::RichText::new("Desktop notifications").strong());
            ui.weak(
                "Shows a system notification for new messages. Needs a notification service; does nothing if none is running.",
            );
            let mut value = self.privacy.desktop_notifications;
            if ui
                .checkbox(&mut value, "Enable desktop notifications")
                .changed()
            {
                Arc::make_mut(&mut self.privacy).desktop_notifications = value;
            }
            ui.add_space(6.0);
        }
        if self
            .settings_nav
            .entry_visible("privacy_notification_redaction")
        {
            ui.label(egui::RichText::new("Notification redaction").strong());
            ui.weak("What to hide in desktop notifications. Streamer mode always hides both.");
            let mut choice = self.privacy.notification_redaction;
            // The redaction choice only matters while desktop notifications are on;
            // disable the combo otherwise so the user is not offered an inert option.
            ui.add_enabled_ui(self.privacy.desktop_notifications, |ui| {
                egui::ComboBox::from_id_salt("settings-notification-redaction")
                    .selected_text(choice.label())
                    .show_ui(ui, |ui| {
                        for option in NotificationRedaction::ALL {
                            ui.selectable_value(&mut choice, option, option.label());
                        }
                    });
            });
            if choice != self.privacy.notification_redaction {
                Arc::make_mut(&mut self.privacy).notification_redaction = choice;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("privacy_link_cleanup") {
            ui.label(egui::RichText::new("Link cleanup").strong());
            ui.weak("Removes tracking parameters (utm_*, fbclid, gclid and similar) from links before opening them. You can still open the original.");
            let mut value = self.privacy.link_cleanup;
            if ui
                .checkbox(&mut value, "Clean tracking parameters from links")
                .changed()
            {
                Arc::make_mut(&mut self.privacy).link_cleanup = value;
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("privacy_filters") {
            self.privacy_filters_ui(ui);
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("privacy_keyword_alerts") {
            self.privacy_keyword_alerts_ui(ui);
            ui.add_space(6.0);
        }
        let show_logout = self.settings_nav.entry_visible("log_out");
        let show_sessions = self.settings_nav.entry_visible("active_sessions");
        if let Some(session) = self.sessions.get_mut(&active) {
            if show_logout {
                ui.label(egui::RichText::new("Log out").strong());
                if session.state.auth.is_ready() {
                    if session.logout_armed() {
                        ui.horizontal(|ui| {
                            if ui
                                .button(egui::RichText::new("Confirm log out").strong())
                                .clicked()
                            {
                                *logout_slot = Some(active);
                            }
                            if ui.button("Keep").clicked() {
                                session.cancel_log_out();
                            }
                        });
                        ui.weak("Confirm to sign this account out on Telegram's servers.");
                    } else if ui
                        .add_enabled(!op_pending, egui::Button::new("Log out"))
                        .on_disabled_hover_text("An account change is in progress.")
                        .clicked()
                    {
                        session.arm_log_out();
                    } else {
                        ui.weak("Armed: confirm to sign this account out.");
                    }
                } else {
                    ui.weak("Sign-in in progress; log out is available once ready.");
                }
                ui.weak(format!("{} (slot {active})", masked_label));
                ui.add_space(6.0);
            }
            if show_sessions {
                ui.label(egui::RichText::new("Active sessions").strong());
                ui.push_id((active, self.incarnation), |ui| {
                    session.active_sessions_ui(ui)
                });
                ui.add_space(6.0);
            }
        } else if show_logout || show_sessions {
            ui.weak("No live session for this account.");
        }
    }
    /// A short, human-readable label for a filter rule's scope (used by the Settings
    /// editor so the user can tell a global rule from a chat/topic-scoped one).
    fn filter_scope_label(&self, scope: &FilterScope) -> String {
        match scope {
            FilterScope::Global => "All chats".to_string(),
            FilterScope::Chat { .. } => "This chat".to_string(),
            FilterScope::Topic { .. } => "This topic".to_string(),
        }
    }
    /// The Settings > Privacy "Message filters" editor. Lists every filter rule (global,
    /// chat and topic-scoped) and applies each edit immediately to the shared prefs via
    /// `Arc::make_mut`. The host owns the prefs, so nothing is staged through the session
    /// outbox here. Compile errors are recomputed only on a field change, never per frame.
    fn privacy_filters_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Message filters").strong());
        ui.weak("Hides, conceals or reveals messages whose text matches a keyword or regular expression. Applies to the timeline, chat previews, search results and desktop notifications. Server-side spoiler entities are untouched.");
        ui.weak(format!(
            "{} of {} rules",
            self.privacy.filters.len(),
            MAX_FILTERS
        ));
        ui.add_space(4.0);
        // Seed the per-rule compile errors once: any rule already broken in the persisted
        // prefs shows its error on first render, without recompiling every frame.
        if !self.filter_editor.seeded {
            self.filter_editor.compile_errors.clear();
            for rule in &self.privacy.filters {
                if !rule.enabled {
                    continue;
                }
                if let Err(err) =
                    Matcher::compile(&rule.pattern, rule.is_regex, rule.case_sensitive)
                {
                    self.filter_editor.compile_errors.insert(rule.id, err);
                }
            }
            self.filter_editor.seeded = true;
        }
        let rules: Vec<FilterRule> = self.privacy.filters.clone();
        if rules.is_empty() {
            ui.weak("No filter rules yet.");
        } else {
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    for rule in &rules {
                        self.filter_settings_rule_row(ui, rule);
                    }
                });
        }
        ui.separator();
        self.filter_settings_draft_row(ui);
    }
    /// Render one filter rule row in the Settings editor and apply any change to the
    /// shared prefs immediately. The per-rule pattern text edit persists across frames;
    /// the live compile error is recomputed only when a field in this row changes.
    fn filter_settings_rule_row(&mut self, ui: &mut egui::Ui, rule: &FilterRule) {
        let rule_id = rule.id;
        ui.push_id(rule_id, |ui| {
            let mut buffer = self
                .filter_editor
                .pattern_buffers
                .get(&rule_id)
                .cloned()
                .unwrap_or_else(|| rule.pattern.clone());
            let mut enabled = rule.enabled;
            let mut is_regex = rule.is_regex;
            let mut case_sensitive = rule.case_sensitive;
            let mut action = rule.action;
            // `changed` (any field edit this frame) only drives the live compile-error
            // recompute; by itself it never applies an edit.
            let mut changed = false;
            // A pattern field commit: only when the field loses focus and the buffer differs
            // from the stored pattern. Typing alone never applies an edit.
            let mut pattern_commit = false;
            // A flag/action change applies an edit immediately, using the committed pattern
            // rather than the uncommitted buffer.
            let mut flag_changed = false;
            // Whether the pattern field currently holds keyboard focus, so an uncommitted
            // in-progress edit is never clobbered by an external pattern change re-sync.
            let mut pattern_focused = false;
            ui.horizontal(|ui| {
                if ui.checkbox(&mut enabled, "").changed() {
                    changed = true;
                    flag_changed = true;
                }
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut buffer)
                        .char_limit(MAX_PATTERN_CHARS)
                        .desired_width(220.0)
                        .hint_text("pattern"),
                );
                if resp.changed() {
                    changed = true;
                }
                pattern_focused = resp.has_focus();
                // A single-line TextEdit surrenders focus on Enter, so lost_focus covers
                // both Enter and a click-away commit.
                if resp.lost_focus() && buffer != rule.pattern {
                    pattern_commit = true;
                }
            });
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut is_regex, "Regex")
                    .on_hover_text("Treat the pattern as a regular expression")
                    .changed()
                {
                    changed = true;
                    flag_changed = true;
                }
                if ui
                    .checkbox(&mut case_sensitive, "Aa")
                    .on_hover_text("Match letter case")
                    .changed()
                {
                    changed = true;
                    flag_changed = true;
                }
                egui::ComboBox::from_id_salt(("settings-filter-action", rule_id))
                    .selected_text(action.label())
                    .show_ui(ui, |ui| {
                        for a in FilterAction::ALL {
                            if ui.selectable_value(&mut action, a, a.label()).changed() {
                                changed = true;
                                flag_changed = true;
                            }
                        }
                    });
                let scope_label = self.filter_scope_label(&rule.scope);
                ui.label(egui::RichText::new(scope_label).weak().small());
            });
            // Delete + live compile error (recomputed only on a field change).
            let mut delete = false;
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    delete = true;
                }
                if changed {
                    match Matcher::compile(&buffer, is_regex, case_sensitive).err() {
                        Some(err) => {
                            self.filter_editor.compile_errors.insert(rule_id, err);
                        }
                        None => {
                            self.filter_editor.compile_errors.remove(&rule_id);
                        }
                    }
                }
                if let Some(err) = self
                    .filter_editor
                    .compile_errors
                    .get(&rule_id)
                    .filter(|s| !s.is_empty())
                {
                    ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(220, 90, 90)));
                }
            });
            if delete {
                let prefs = Arc::make_mut(&mut self.privacy);
                prefs.filters.retain(|r| r.id != rule_id);
                self.filter_editor.pattern_buffers.remove(&rule_id);
            } else if pattern_commit || flag_changed {
                // Commit the pattern only on Enter / lost-focus; commit flag/action changes
                // immediately, always using the committed pattern (never the uncommitted
                // buffer).
                let commit_pattern = if pattern_commit {
                    buffer.clone()
                } else {
                    rule.pattern.clone()
                };
                let prefs = Arc::make_mut(&mut self.privacy);
                if let Some(existing) = prefs.filters.iter_mut().find(|r| r.id == rule_id) {
                    existing.pattern = commit_pattern;
                    existing.is_regex = is_regex;
                    existing.case_sensitive = case_sensitive;
                    existing.action = action;
                    existing.enabled = enabled;
                }
            }
            // Keep the buffer only while it differs from the stored pattern and was not just
            // committed or deleted, so afterwards it re-seeds from the stored value. When the
            // pattern changed elsewhere (e.g. the per-chat filters window) while the field has
            // no focus and was not edited this frame, re-sync the buffer to the committed
            // pattern instead of leaving stale text on screen.
            if pattern_commit || delete {
                self.filter_editor.pattern_buffers.remove(&rule_id);
            } else if !pattern_focused && !changed && buffer != rule.pattern {
                self.filter_editor
                    .pattern_buffers
                    .insert(rule_id, rule.pattern.clone());
            } else if buffer != rule.pattern {
                self.filter_editor
                    .pattern_buffers
                    .insert(rule_id, buffer.clone());
            } else {
                self.filter_editor.pattern_buffers.remove(&rule_id);
            }
        });
    }
    /// The "Add filter for all chats" draft row (scope is always
    /// [`FilterScope::Global`]). On add, a new rule is pushed with a fresh id, respecting
    /// [`MAX_FILTERS`]; the pattern is trimmed and an empty pattern is ignored.
    fn filter_settings_draft_row(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Add filter for all chats").small());
        let mut pattern = self.filter_editor.draft_pattern.clone();
        let mut is_regex = self.filter_editor.draft_is_regex;
        let mut case_sensitive = self.filter_editor.draft_case_sensitive;
        let mut action = self.filter_editor.draft_action;
        let mut changed = false;
        if ui
            .add(
                egui::TextEdit::singleline(&mut pattern)
                    .char_limit(MAX_PATTERN_CHARS)
                    .desired_width(220.0)
                    .hint_text("pattern"),
            )
            .changed()
        {
            changed = true;
        }
        ui.horizontal(|ui| {
            if ui.checkbox(&mut is_regex, "Regex").changed() {
                changed = true;
            }
            if ui.checkbox(&mut case_sensitive, "Aa").changed() {
                changed = true;
            }
            egui::ComboBox::from_id_salt("settings-filter-draft-action")
                .selected_text(action.label())
                .show_ui(ui, |ui| {
                    for a in FilterAction::ALL {
                        if ui.selectable_value(&mut action, a, a.label()).changed() {
                            changed = true;
                        }
                    }
                });
            let can_add = !pattern.trim().is_empty() && self.privacy.filters.len() < MAX_FILTERS;
            if ui
                .add_enabled(can_add, egui::Button::new("Add for all chats"))
                .clicked()
            {
                let prefs = Arc::make_mut(&mut self.privacy);
                prefs.filters.push(FilterRule {
                    id: prefs.next_rule_id(),
                    scope: FilterScope::Global,
                    pattern: pattern.trim().to_string(),
                    is_regex,
                    case_sensitive,
                    action,
                    enabled: true,
                });
                pattern.clear();
                // Mark as changed so the (now-empty) draft pattern is re-validated and a
                // stale error from the previous pattern is cleared.
                changed = true;
            }
            if changed {
                match Matcher::compile(&pattern, is_regex, case_sensitive).err() {
                    Some(err) => {
                        self.filter_editor
                            .compile_errors
                            .insert(FILTER_EDITOR_DRAFT_KEY, err);
                    }
                    None => {
                        self.filter_editor
                            .compile_errors
                            .remove(&FILTER_EDITOR_DRAFT_KEY);
                    }
                }
            }
            if let Some(err) = self
                .filter_editor
                .compile_errors
                .get(&FILTER_EDITOR_DRAFT_KEY)
                .filter(|s| !s.is_empty())
            {
                ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(220, 90, 90)));
            }
        });
        // Persist the draft fields (the pattern may have been cleared by an Add).
        self.filter_editor.draft_pattern = pattern;
        self.filter_editor.draft_is_regex = is_regex;
        self.filter_editor.draft_case_sensitive = case_sensitive;
        self.filter_editor.draft_action = action;
    }

    /// The Settings > Privacy "Keyword alerts" editor. Lists every keyword alert
    /// (global, chat and topic-scoped) and applies each edit immediately to the shared
    /// prefs via `Arc::make_mut`, exactly like [`Self::privacy_filters_ui`]. Compile
    /// errors are recomputed only on a field change, never per frame.
    fn privacy_keyword_alerts_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Keyword alerts").strong());
        ui.weak("Notify me about messages that match, even in muted chats.");
        ui.weak(format!(
            "{} of {} alerts",
            self.privacy.keyword_alerts.len(),
            MAX_KEYWORD_ALERTS
        ));
        ui.add_space(4.0);
        // Seed the per-alert compile errors once: any alert already broken in the
        // persisted prefs shows its error on first render, without recompiling.
        if !self.alert_editor.seeded {
            self.alert_editor.compile_errors.clear();
            for alert in &self.privacy.keyword_alerts {
                if !alert.enabled {
                    continue;
                }
                if let Err(err) =
                    Matcher::compile(&alert.pattern, alert.is_regex, alert.case_sensitive)
                {
                    self.alert_editor.compile_errors.insert(alert.id, err);
                }
            }
            self.alert_editor.seeded = true;
        }
        let alerts: Vec<KeywordAlert> = self.privacy.keyword_alerts.clone();
        if alerts.is_empty() {
            ui.weak("No keyword alerts yet.");
        } else {
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    for alert in &alerts {
                        self.alert_settings_rule_row(ui, alert);
                    }
                });
        }
        ui.separator();
        self.alert_settings_draft_row(ui);
    }
    /// Render one keyword-alert row in the Settings editor and apply any change to the
    /// shared prefs immediately. The per-alert pattern text edit persists across
    /// frames; the live compile error is recomputed only when a field in this row
    /// changes. No action combo (alerts do not carry one).
    fn alert_settings_rule_row(&mut self, ui: &mut egui::Ui, alert: &KeywordAlert) {
        let alert_id = alert.id;
        ui.push_id(("settings-alert-rule", alert_id), |ui| {
            let mut buffer = self
                .alert_editor
                .pattern_buffers
                .get(&alert_id)
                .cloned()
                .unwrap_or_else(|| alert.pattern.clone());
            let mut enabled = alert.enabled;
            let mut is_regex = alert.is_regex;
            let mut case_sensitive = alert.case_sensitive;
            let mut changed = false;
            let mut pattern_commit = false;
            let mut flag_changed = false;
            let mut pattern_focused = false;
            ui.horizontal(|ui| {
                if ui.checkbox(&mut enabled, "").changed() {
                    changed = true;
                    flag_changed = true;
                }
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut buffer)
                        .char_limit(MAX_PATTERN_CHARS)
                        .desired_width(220.0)
                        .hint_text("pattern"),
                );
                if resp.changed() {
                    changed = true;
                }
                pattern_focused = resp.has_focus();
                if resp.lost_focus() && buffer != alert.pattern {
                    pattern_commit = true;
                }
            });
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut is_regex, "Regex")
                    .on_hover_text("Treat the pattern as a regular expression")
                    .changed()
                {
                    changed = true;
                    flag_changed = true;
                }
                if ui
                    .checkbox(&mut case_sensitive, "Aa")
                    .on_hover_text("Match letter case")
                    .changed()
                {
                    changed = true;
                    flag_changed = true;
                }
                let scope_label = self.filter_scope_label(&alert.scope);
                ui.label(egui::RichText::new(scope_label).weak().small());
            });
            let mut delete = false;
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    delete = true;
                }
                if changed {
                    match Matcher::compile(&buffer, is_regex, case_sensitive).err() {
                        Some(err) => {
                            self.alert_editor.compile_errors.insert(alert_id, err);
                        }
                        None => {
                            self.alert_editor.compile_errors.remove(&alert_id);
                        }
                    }
                }
                if let Some(err) = self
                    .alert_editor
                    .compile_errors
                    .get(&alert_id)
                    .filter(|s| !s.is_empty())
                {
                    ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(220, 90, 90)));
                }
            });
            if delete {
                let prefs = Arc::make_mut(&mut self.privacy);
                prefs.keyword_alerts.retain(|a| a.id != alert_id);
                self.alert_editor.pattern_buffers.remove(&alert_id);
            } else if pattern_commit || flag_changed {
                let commit_pattern = if pattern_commit {
                    buffer.clone()
                } else {
                    alert.pattern.clone()
                };
                let prefs = Arc::make_mut(&mut self.privacy);
                if let Some(existing) = prefs.keyword_alerts.iter_mut().find(|a| a.id == alert_id) {
                    existing.pattern = commit_pattern;
                    existing.is_regex = is_regex;
                    existing.case_sensitive = case_sensitive;
                    existing.enabled = enabled;
                }
            }
            if pattern_commit || delete {
                self.alert_editor.pattern_buffers.remove(&alert_id);
            } else if !pattern_focused && !changed && buffer != alert.pattern {
                self.alert_editor
                    .pattern_buffers
                    .insert(alert_id, alert.pattern.clone());
            } else if buffer != alert.pattern {
                self.alert_editor
                    .pattern_buffers
                    .insert(alert_id, buffer.clone());
            } else {
                self.alert_editor.pattern_buffers.remove(&alert_id);
            }
        });
    }
    /// The "Add alert for all chats" draft row (scope is always
    /// [`FilterScope::Global`]). On add, a new alert is pushed with a fresh id,
    /// respecting [`MAX_KEYWORD_ALERTS`]; the pattern is trimmed and an empty pattern
    /// is ignored.
    fn alert_settings_draft_row(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Add alert for all chats").small());
        let mut pattern = self.alert_editor.draft_pattern.clone();
        let mut is_regex = self.alert_editor.draft_is_regex;
        let mut case_sensitive = self.alert_editor.draft_case_sensitive;
        let mut changed = false;
        if ui
            .add(
                egui::TextEdit::singleline(&mut pattern)
                    .char_limit(MAX_PATTERN_CHARS)
                    .desired_width(220.0)
                    .hint_text("pattern"),
            )
            .changed()
        {
            changed = true;
        }
        ui.horizontal(|ui| {
            if ui.checkbox(&mut is_regex, "Regex").changed() {
                changed = true;
            }
            if ui.checkbox(&mut case_sensitive, "Aa").changed() {
                changed = true;
            }
            let can_add = !pattern.trim().is_empty()
                && self.privacy.keyword_alerts.len() < MAX_KEYWORD_ALERTS;
            if ui
                .add_enabled(can_add, egui::Button::new("Add for all chats"))
                .clicked()
            {
                let prefs = Arc::make_mut(&mut self.privacy);
                prefs.keyword_alerts.push(KeywordAlert {
                    id: prefs.next_rule_id(),
                    scope: FilterScope::Global,
                    pattern: pattern.trim().to_string(),
                    is_regex,
                    case_sensitive,
                    enabled: true,
                });
                pattern.clear();
                // Mark as changed so the (now-empty) draft pattern is re-validated and a
                // stale error from the previous pattern is cleared.
                changed = true;
            }
            if changed {
                match Matcher::compile(&pattern, is_regex, case_sensitive).err() {
                    Some(err) => {
                        self.alert_editor
                            .compile_errors
                            .insert(ALERT_EDITOR_DRAFT_KEY, err);
                    }
                    None => {
                        self.alert_editor
                            .compile_errors
                            .remove(&ALERT_EDITOR_DRAFT_KEY);
                    }
                }
            }
            if let Some(err) = self
                .alert_editor
                .compile_errors
                .get(&ALERT_EDITOR_DRAFT_KEY)
                .filter(|s| !s.is_empty())
            {
                ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(220, 90, 90)));
            }
        });
        // Persist the draft fields (the pattern may have been cleared by an Add).
        self.alert_editor.draft_pattern = pattern;
        self.alert_editor.draft_is_regex = is_regex;
        self.alert_editor.draft_case_sensitive = case_sensitive;
    }

    /// Proxy & network: the proxy panel (list/ping/auto-switch/import) and network stats.
    fn proxy_rows_ui(&mut self, ui: &mut egui::Ui) {
        let active = self.registry.active();
        let proxy_visible = self.settings_nav.entry_visible("proxy_list")
            || self.settings_nav.entry_visible("ping_all")
            || self.settings_nav.entry_visible("auto_switch_proxy")
            || self.settings_nav.entry_visible("import_proxy_link");
        if proxy_visible {
            ui.label(egui::RichText::new("Proxy").strong());
            if let Some(session) = self.sessions.get_mut(&active) {
                egui::CollapsingHeader::new("Proxy list, pings & auto-switch")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.push_id((active, self.incarnation), |ui| session.proxy_ui(ui));
                    });
            } else {
                ui.weak("No live session for this account.");
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("network_stats") {
            ui.label(egui::RichText::new("Network statistics").strong());
            if let Some(session) = self.sessions.get_mut(&active) {
                egui::CollapsingHeader::new("Network statistics")
                    .default_open(false)
                    .show(ui, |ui| session.network_stats_ui(ui));
            } else {
                ui.weak("No live session for this account.");
            }
            ui.add_space(6.0);
        }
    }

    /// Advanced: export, import and presets.
    fn advanced_rows_ui(&mut self, ui: &mut egui::Ui, theme_ids: &[&'static str]) {
        if self.settings_nav.entry_visible("export_settings") {
            ui.label(egui::RichText::new("Export settings").strong());
            let json = settings_presets::export_json(&self.settings_snapshot());
            // Label, field and actions stack so a narrow body column never clips
            // them: the field takes the column's real width, the actions wrap below.
            ui.label("Path:");
            let field = settings_path_field(ui, &mut self.export_path, "fuzzygram-settings.json");
            #[cfg(test)]
            self.record_settings_row("export_path", ui, field.rect);
            #[cfg(not(test))]
            let _ = field;
            ui.horizontal_wrapped(|ui| {
                let copy = ui.button("Copy to clipboard");
                #[cfg(test)]
                self.record_settings_row("export_copy", ui, copy.rect);
                if copy.clicked() {
                    self.copy_export(&json);
                }
                let save = ui.button("Save to file");
                #[cfg(test)]
                self.record_settings_row("export_save", ui, save.rect);
                if save.clicked() {
                    self.save_export(&json);
                }
            });
            if self.export_path.is_empty() {
                ui.weak("Set a path to save, or copy the JSON to the clipboard.");
            }
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("import_settings") {
            ui.label(egui::RichText::new("Import settings").strong());
            ui.add(
                egui::TextEdit::multiline(&mut self.presets_ui.import_text)
                    .desired_width(ui.available_width())
                    .desired_rows(3)
                    .hint_text("Paste exported settings JSON…"),
            );
            ui.horizontal(|ui| {
                if ui.button("Preview import").clicked() {
                    match settings_presets::parse_import(
                        self.presets_ui.import_text.trim(),
                        theme_ids,
                    ) {
                        Ok(snapshot) => {
                            self.presets_ui.staged = Some(snapshot);
                            self.presets_ui.error = None;
                        }
                        Err(err) => {
                            self.presets_ui.staged = None;
                            self.presets_ui.error = Some(err.to_string());
                        }
                    }
                }
                if ui.button("Clear").clicked() {
                    self.presets_ui.import_text.clear();
                    self.presets_ui.staged = None;
                }
            });
            if let Some(error) = &self.presets_ui.error {
                ui.colored_label(egui::Color32::from_rgb(220, 90, 90), error);
            }
            self.staged_preview_ui(ui);
            ui.add_space(6.0);
        }
        if self.settings_nav.entry_visible("presets") {
            ui.label(egui::RichText::new("Presets").strong());
            ui.weak("Apply a preset, then confirm the diff preview.");
            for preset in settings_presets::builtin_presets() {
                if ui.button(preset.name).clicked() {
                    self.presets_ui.staged = Some(preset.snapshot.clone());
                    self.presets_ui.error = None;
                }
            }
            self.staged_preview_ui(ui);
            ui.add_space(6.0);
        }
        self.update_settings_rows_ui(ui);
    }

    /// The update-check Settings rows (Advanced section), hidden entirely when the
    /// `FUZZYGRAM_DISABLE_UPDATE_CHECK` env is set.
    fn update_settings_rows_ui(&mut self, ui: &mut egui::Ui) {
        if self.update_check_disabled() {
            return;
        }
        if !self.settings_nav.entry_visible("check_updates") {
            return;
        }
        ui.label(egui::RichText::new(format!("Fuzzygram {}", current_version())).strong());
        ui.weak("Check GitHub Releases for a newer version once a day.");
        ui.checkbox(
            &mut self.update_prefs.enabled,
            "Check for updates automatically",
        );
        ui.horizontal(|ui| {
            let mut busy = self.update_service.is_busy();
            let resp = ui.add_enabled(!busy, egui::Button::new("Check now"));
            if resp.clicked() {
                self.start_update_check();
                busy = self.update_service.is_busy();
            }
            #[cfg(test)]
            {
                self.update_check_now_rect = Some(resp.rect);
            }
            if busy {
                ui.weak("Checking...");
            } else {
                match &self.update_result {
                    Some(UpdateOutcome::UpToDate) => {
                        ui.weak("Up to date");
                    }
                    Some(UpdateOutcome::Available { version, url }) => {
                        ui.weak(format!("Update available: {version}"));
                        if ui.link("Download").clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(url.clone()));
                        }
                    }
                    Some(UpdateOutcome::Failed) => {
                        ui.weak("Update check failed");
                    }
                    None => {}
                }
            }
        });
        ui.add_space(6.0);
    }

    /// The one small dismissible "update available" banner, shown only when the
    /// latest check found a newer release that has not been dismissed. Reuses the
    /// one-line weak label + small "Download"/"Dismiss" button pattern.
    fn update_notice_ui(&mut self, ctx: &egui::Context) {
        if self.update_check_disabled() {
            return;
        }
        let (version, url) = match &self.update_result {
            Some(UpdateOutcome::Available { version, url }) => (version.clone(), url.clone()),
            _ => return,
        };
        if self.update_prefs.dismissed_version.as_deref() == Some(version.as_str()) {
            return;
        }
        let mut download = false;
        let mut dismiss = false;
        egui::TopBottomPanel::top("update_available_notice").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("Fuzzygram {version} is available"))
                        .weak()
                        .size(12.0),
                );
                let d = ui.small_button("Download");
                download = d.clicked();
                let dis = ui.small_button("Dismiss");
                dismiss = dis.clicked();
                #[cfg(test)]
                {
                    self.update_notice_download_rect = Some(d.rect);
                    self.update_notice_dismiss_rect = Some(dis.rect);
                }
            });
        });
        if download {
            ctx.open_url(egui::OpenUrl::new_tab(url));
        }
        if dismiss {
            self.update_prefs.dismissed_version = Some(version);
        }
    }

    /// The diff preview + confirm/cancel for a staged snapshot (import or preset).
    /// Nothing is applied without an explicit Apply click.
    fn staged_preview_ui(&mut self, ui: &mut egui::Ui) {
        let Some(incoming) = self.presets_ui.staged.clone() else {
            return;
        };
        let current = self.settings_snapshot();
        ui.separator();
        ui.label(egui::RichText::new("Changes").strong());
        let changes = settings_presets::diff(&current, &incoming);
        if changes.is_empty() {
            ui.weak("No changes.");
        } else {
            for change in &changes {
                ui.label(format!("{}: {} → {}", change.field, change.from, change.to));
            }
        }
        ui.horizontal(|ui| {
            if ui.button(egui::RichText::new("Apply").strong()).clicked() {
                self.apply_settings_snapshot(&incoming, ui.ctx());
                self.presets_ui.staged = None;
                self.presets_ui.error = None;
            }
            if ui.button("Cancel").clicked() {
                self.presets_ui.staged = None;
            }
        });
    }

    /// Schedule the wake-ups that must happen on a quiet connection whatever the body
    /// draws: the active session's bounded waits and the transient account notice's
    /// expiry (so the toast disappears on time without input).
    fn schedule_repaints(&self, ctx: &egui::Context, active: u32) {
        if let Some(delay) = self
            .sessions
            .get(&active)
            .and_then(|session| session.next_repaint_after())
        {
            ctx.request_repaint_after(delay);
        }
        if let Some((_, till)) = &self.account_notice {
            ctx.request_repaint_after(till.saturating_duration_since(Instant::now()));
        }
    }

    /// The transient account notice (add success / errors / switch) as a small,
    /// non-interactive toast at the bottom left, beside the rail-pinned or local
    /// avatar. Painted directly on a foreground layer so it shows on its first frame
    /// and never takes input from the panels below.
    fn account_notice_ui(&self, ctx: &egui::Context, palette: ui::theme::Palette) {
        let Some((text, _)) = &self.account_notice else {
            return;
        };
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("account_notice_toast"),
        ));
        let screen = ctx.content_rect();
        let wrap = (screen.width() - 48.0).clamp(80.0, 320.0);
        let galley = painter.layout(
            text.clone(),
            egui::FontId::proportional(12.0),
            palette.text,
            wrap,
        );
        let pad = egui::vec2(10.0, 6.0);
        let size = galley.size() + pad * 2.0;
        let rect = egui::Rect::from_min_size(
            egui::pos2(screen.left() + 12.0, screen.bottom() - 12.0 - size.y),
            size,
        );
        painter.rect(
            rect,
            6.0,
            palette.raised,
            egui::Stroke::new(1.0_f32, palette.border),
            egui::StrokeKind::Inside,
        );
        painter.galley(rect.min + pad, galley, palette.text);
    }

    /// The no-session screen. The account avatar stays reachable in its local
    /// controls (switch account, add account, Settings). Returns whether the avatar
    /// menu switched accounts this frame.
    fn error_screen(&mut self, ctx: &egui::Context) -> bool {
        let active = self.registry.active();
        let mut switched = false;
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                self.account_avatar_button_ui(ui, ACCOUNT_AVATAR_RADIUS, false);
            });
            switched = self.registry.active() != active;
            if switched {
                ctx.request_repaint();
                return;
            }
            ui.heading("Telegram connection");
            ui.label(
                egui::RichText::new(self.error.as_deref().unwrap_or("unknown error"))
                    .color(self.theme.resolve(ctx.theme()).error),
            );
            ui.separator();
            ui.label(format!("tdjson: {}", self.tdlib_path.display()));
            ui.label(format!("session dir: {}", self.session_dir.display()));
            ui.weak("Check the native library path, session directory, and required environment variables.");
        });
        switched
    }

    /// Record the active session's last-opened folder/chat, but only when the user
    /// opted in to reopening it and only after this incarnation's startup target has
    /// been applied to that slot. This prevents the initial Main/no-chat state from
    /// overwriting a saved position before startup actually runs. Cheap pointer-free
    /// read; never writes to disk.
    fn record_last_opened(&mut self) {
        if !self.startup_prefs.remember_last_chat {
            return;
        }
        let active = self.registry.active();
        // The slot must have resolved its startup target this incarnation; otherwise
        // `last_opened()` still reports the initial (Main, no chat) state. Also only
        // record while authenticated.
        if !self.startup_applied.contains(&active) {
            return;
        }
        if let Some(session) = self.sessions.get(&active)
            && session.is_authenticated()
            && let Some(last) = session.last_opened()
        {
            self.last_opened_per_slot.insert(active, last);
        }
    }

    /// Resolve and apply the startup target exactly once per session incarnation.
    ///
    /// [`Self::startup_applied`] is cleared when a session is (re)created, so a
    /// fresh sign-in (or a removed/re-added slot) resolves its own startup once.
    /// The resolver never returns a chat when `remember_last_chat` is off. `now` is
    /// a single frame timestamp used by the session's bounded startup wait.
    fn apply_startup(&mut self, now: Instant) {
        let slots: Vec<u32> = self.sessions.keys().copied().collect();
        for slot in slots {
            if self.startup_applied.contains(&slot) {
                continue;
            }
            // The session must be ready to serve a startup list; an unready session is
            // retried on a later frame (never blocking on a missing folder set).
            if !self
                .sessions
                .get(&slot)
                .is_some_and(|s| s.startup_ready(now))
            {
                continue;
            }
            let last = self.last_opened_per_slot.get(&slot);
            let available;
            let (list, chat);
            if let Some(session) = self.sessions.get_mut(&slot) {
                available = session.available_lists();
                (list, chat) = startup::resolve_startup(&self.startup_prefs, last, &available);
                session.open_startup(list, chat);
            }
            self.startup_applied.insert(slot);
        }
    }

    /// Drain per-session local pin/hide changes into the persisted store (saved
    /// atomically) and per-chat wallpaper changes into the appearance prefs, then
    /// re-seed each session from the store. Draining happens **before** seeding so a
    /// user's in-flight change is captured rather than overwritten.
    ///
    /// A session is only ever seeded once per incarnation (on creation, or
    /// immediately after a change removed it from the store), so a session's pins are
    /// never re-cloned every frame. The wallpaper store is left to the session's own
    /// `set_appearance` pointer-equality guard.
    fn sync_local_chats(&mut self) {
        let path = self.local_chats_path.clone();
        for (slot, session) in self.sessions.iter_mut() {
            let slot_str = slot.to_string();
            if let Some(changed) = session.take_local_chats_changed() {
                *self.local_chats.slot_mut(&slot_str) = changed;
                let _ = self.local_chats.save(&path);
            }
            // Seed only newly-created sessions (and re-seed after a change cleared the
            // entry below); otherwise leave the session's own local_chats untouched.
            if self.local_chats_seeded.insert(*slot) || self.local_chats.slot(&slot_str).is_none() {
                let seeded = self
                    .local_chats
                    .slot(&slot_str)
                    .cloned()
                    .unwrap_or_default();
                session.set_local_chats(seeded);
            }
            if let Some((chat_id, wallpaper)) = session.take_chat_wallpaper_change() {
                Arc::make_mut(&mut self.appearance).set_chat_wallpaper(
                    &slot_str,
                    &chat_id.to_string(),
                    wallpaper,
                );
            }
            if let Some((key, glyph)) = session.take_folder_icon_change() {
                // The key is "<slot>:<list-id>"; split at the first ':' (an account slot
                // string never contains ':'). Persist into the shared appearance prefs the
                // same way the wallpaper drain does (stored, then saved on next save()).
                if let Some((icon_slot, list_id)) = key.split_once(':') {
                    Arc::make_mut(&mut self.appearance).set_folder_icon(
                        icon_slot,
                        list_id,
                        glyph.as_deref(),
                    );
                }
            }
        }
    }

    /// Drain any local alias edits staged by a session's contact-profile window and apply
    /// them to the shared [`PrivacyPrefs`]. The host owns the mutation of the shared prefs
    /// (via `Arc::make_mut`) so the session never has to mutate its own read-only `Arc`;
    /// the edit is applied with the same slot string the host passed to `set_appearance`,
    /// which is the key prefix `alias_for`/`set_alias` use.
    fn sync_alias_edits(&mut self) {
        for (slot, session) in self.sessions.iter_mut() {
            let edits = session.take_alias_edits();
            if edits.is_empty() {
                continue;
            }
            let slot_str = slot.to_string();
            for (uid, alias) in edits {
                Arc::make_mut(&mut self.privacy).set_alias(&slot_str, uid, alias.as_deref());
            }
        }
    }

    /// Apply any filter edits staged by the per-chat "Message filters" window this frame
    /// to the shared privacy prefs. Called after render (per the host/outbox pattern) so
    /// the session's read-only `Arc` is never mutated directly; the session's
    /// `set_privacy` (called every frame) then rebuilds the compiled rules and the
    /// timeline reflects the change. The prefs are only re-allocated once per frame, and
    /// only when at least one session actually staged an edit.
    fn sync_filter_edits(&mut self) {
        for session in self.sessions.values_mut() {
            let edits = session.take_filter_edits();
            if edits.is_empty() {
                continue;
            }
            let prefs = Arc::make_mut(&mut self.privacy);
            for edit in edits {
                prefs.apply_filter_edit(&edit);
            }
        }
    }

    /// Apply any keyword-alert edits staged by the per-chat filters window this frame
    /// to the shared privacy prefs. Same pattern as [`Self::sync_filter_edits`]: the
    /// session's read-only `Arc` is never mutated directly, and the prefs are only
    /// re-allocated once per frame and only when at least one session staged an edit.
    fn sync_alert_edits(&mut self) {
        for session in self.sessions.values_mut() {
            let edits = session.take_alert_edits();
            if edits.is_empty() {
                continue;
            }
            let prefs = Arc::make_mut(&mut self.privacy);
            for edit in edits {
                prefs.apply_alert_edit(&edit);
            }
        }
    }

    /// Apply any composer-settings edit staged by a session this frame (formatting-toolbar
    /// toggle, template add/delete) to the shared message prefs. Called after render, per the
    /// host/outbox pattern: the session renders against a read-only clone of the `Arc` and only
    /// stages a full prefs snapshot when the user actually edits something, so the host's
    /// per-frame `set_message_prefs` never overwrites an unsaved edit. The result is sanitized
    /// and adopted through the same `Arc::make_mut` path the settings UI uses, so the normal
    /// persistence flow saves it.
    fn sync_message_prefs_edits(&mut self) {
        for session in self.sessions.values_mut() {
            let Some(mut edit) = session.take_message_prefs_edit() else {
                continue;
            };
            edit.sanitize();
            *Arc::make_mut(&mut self.message_prefs) = edit;
        }
    }

    /// Start (once) and drive the system tray: attempt to start it when enabled,
    /// update the unread badge, and dispatch any user events (show/hide/toggle/quit).
    /// Fail closed — if the tray cannot start, `self.tray` stays `None` and the host
    /// never hides the window where there is nothing to restore it from.
    fn handle_tray(&mut self, ctx: &egui::Context) {
        if !self.tray_attempted && self.tray_prefs.enabled && tray::tray_supported() {
            self.tray_attempted = true;
            let wake_ctx = ctx.clone();
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());
            match Tray::start(wake) {
                Ok(tray) => self.tray = Some(tray),
                Err(err) => self.prefs_notice = Some(err),
            }
        }
        let events: Vec<TrayEvent> = {
            let Some(tray) = self.tray.as_mut() else {
                return;
            };
            let mut collected = Vec::new();
            while let Some(event) = tray.try_recv() {
                collected.push(event);
            }
            collected
        };
        for event in events {
            match event {
                TrayEvent::Show => self.show_window(ctx),
                TrayEvent::Hide => self.hide_window(ctx),
                TrayEvent::ToggleWindow => {
                    if self.window_visible {
                        self.hide_window(ctx);
                    } else {
                        self.show_window(ctx);
                    }
                }
                // The watcher went offline: reveal the window (fail closed) so a hidden
                // window is never left without a tray to restore it.
                TrayEvent::Lost => self.show_window(ctx),
                TrayEvent::Quit => {
                    self.tray_quit_requested = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    /// The unread count for the window/taskbar/tray badge, summed over every live
    /// session whose account is not muted in the registry (`notify_muted`),
    /// clamped to a non-negative `u32`. Each session contributes only the chats
    /// that are not effectively muted (see [`TelegramSession::badge_unread`]); a
    /// muted account contributes nothing. Never logs counts.
    fn badge_unread_total(&self) -> u32 {
        let mut total: i64 = 0;
        for slot in self.registry.slots() {
            if slot.notify_muted {
                continue;
            }
            if let Some(session) = self.sessions.get(&slot.id) {
                total += session.badge_unread();
            }
        }
        total.clamp(0, u32::MAX as i64) as u32
    }

    /// Publish the unread badge to the window title, tray and launcher sinks. The
    /// count is forced to 0 when the badge feature is disabled (the title shows
    /// plainly, the tray/launcher clear their badge). The title and launcher are
    /// touched only when the (count, enabled) pair actually changes; the **tray**
    /// is refreshed on every frame (see [`publish_badge_and_tray`]) so a tray
    /// created after the last change still receives the current count.
    fn publish_unread_badge(&mut self, ctx: &egui::Context) {
        let enabled = self.tray_prefs.unread_badge;
        let count = if enabled {
            self.badge_unread_total()
        } else {
            0
        };
        let mut sinks = RealBadgeSinks {
            ctx,
            launcher: &mut self.launcher,
        };
        publish_badge_and_tray(
            self.tray.as_mut(),
            &mut self.last_badge,
            &mut sinks,
            count,
            enabled,
        );
    }

    /// Whether hiding to the tray is safe right now. This is the single fail-closed
    /// gate: the icon must be enabled, a tray must be present, and its watcher must
    /// be available. Nothing hides to a tray that is not actually usable.
    fn tray_active(&self) -> bool {
        let present = self.tray.is_some();
        let available = self.tray.as_ref().is_some_and(|tray| tray.is_available());
        tray::tray_active(&self.tray_prefs, present, available)
    }

    /// Drop the tray (the user un-checked "Show tray icon") and ensure the window is
    /// revealed. Resets the one-shot attempt flag so re-enabling retries a start.
    fn disable_tray(&mut self, ctx: &egui::Context) {
        self.tray = None;
        self.tray_attempted = false;
        self.show_window(ctx);
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.window_visible = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        // Publish the visible presence immediately so a restored window stops
        // notifying as soon as it is shown (the next frame's regular publish
        // reflects the OS-reported focus).
        let mut presence = self.current_presence(ctx);
        presence.app_focused = true;
        presence.window_visible = true;
        presence.minimized = false;
        notify_service::set_presence(&self.notify_shared, presence);
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.window_visible = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        // Publish the hidden presence immediately so the service never keeps the
        // stale "focused" snapshot (a hidden window must still notify). A hidden
        // window is never treated as "the user is looking at it".
        let presence = self.current_presence(ctx);
        notify_service::set_presence(
            &self.notify_shared,
            notify_service::presence_after_hide(presence),
        );
    }

    /// Handle the one-shot start-minimized state, close-to-tray, and minimize-to-tray.
    /// Every decision is fail-closed: only hiding to the tray when the tray is
    /// actually running, available, and enabled (`tray_active`).
    fn handle_window_commands(&mut self, ctx: &egui::Context) {
        if !self.tray_visibility_applied {
            self.tray_visibility_applied = true;
            if self.tray_active() && self.tray_prefs.start_minimized {
                self.hide_window(ctx);
            }
        }
        // Fail closed: `close_action`/`minimize_action` only hide to tray when a tray
        // is actually running, available, and the user enabled that behaviour.
        let tray_running = self.tray_active();
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested
            && !self.tray_quit_requested
            && tray::close_action(&self.tray_prefs, tray_running) == CloseAction::HideToTray
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(ctx);
            return;
        }
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        if minimized
            && !self.was_minimized
            && tray::minimize_action(&self.tray_prefs, tray_running) == CloseAction::HideToTray
        {
            self.hide_window(ctx);
        }
        self.was_minimized = minimized;
    }

    /// Drain the background notification service's request queue (toast actions
    /// that open a chat). Each request switches the active account to the target
    /// slot if needed, shows the window, opens the chat, and focuses the composer
    /// when requested. An unknown slot is ignored. Never blocks.
    fn drain_ui_requests(&mut self, ctx: &egui::Context) {
        while let Some(req) = notify_service::pop_ui_request(&self.notify_shared) {
            let notify_service::UiRequest::OpenChat {
                slot,
                chat_id,
                focus_composer,
            } = req;
            if !self.sessions.contains_key(&slot) {
                continue;
            }
            if self.registry.active() != slot {
                self.switch_account(slot);
            }
            self.show_window(ctx);
            let compact_drawer = ctx.content_rect().width() < DRAWER_SIDEBAR_MIN_WIDTH;
            if let Some(session) = self.sessions.get_mut(&slot) {
                session.open_chat(chat_id);
                if focus_composer {
                    // A Reply must land in the composer: a compact drawer (which replaces
                    // the chat body) is dismissed so the composer renders and consumes
                    // the pending focus through its normal path.
                    if compact_drawer {
                        session.close_drawer();
                    }
                    session.set_composer_focus_pending(true);
                }
            }
        }
    }
}

impl eframe::App for TelegramApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.persist_prefs_into(storage);
    }

    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // A single per-frame timestamp used by every bounded wait in this frame, so all
        // sessions observe the same clock (startup resolution, etc.).
        let now = Instant::now();
        // Drain every connected account first so the switcher badges and the active
        // chat view are never stale, and so background accounts keep correlating.
        self.poll_accounts();
        // Install the egui context on every session so a background opencc conversion
        // can wake the UI once its result lands (results must appear without input).
        for session in self.sessions.values_mut() {
            session.set_opencc_wake(ctx.clone());
        }
        // Install the egui context on the update-check service so a background
        // check can wake the UI once its result lands (results must appear without
        // input).
        self.update_service.set_wake(ctx.clone());
        // Advance the daily update gate and drain any completed check result.
        self.tick_update_check();
        // Advance proxy auto-switch and surface proxy settings if a proxy/socks
        // link was just staged.
        self.tick_proxy_all();
        self.check_open_proxy_settings();
        // Give every session the list of other signed-in accounts it may copy packs to, then
        // dispatch any copy intents before the session UI runs so the target's preview is
        // visible after any account switch.
        self.sync_pack_copy_targets();
        self.sync_pack_copies(now);
        // Startup resolution (once per incarnation) must run before last-opened is
        // recorded, so `record_last_opened` only sees a slot whose startup target is
        // already applied (and never records the initial Main/no-chat state).
        self.apply_startup(now);
        self.record_last_opened();
        self.sync_local_chats();
        self.handle_tray(ctx);
        // Publish the unread badge (window title, tray, launcher) right after the
        // tray is serviced so a same-frame tray/title/launcher change is consistent.
        self.publish_unread_badge(ctx);
        self.handle_window_commands(ctx);
        // Drain background toast-action requests (open chat / reply) next to the
        // window commands so a toast click can restore and steer the window even
        // while it is hidden or minimized.
        self.drain_ui_requests(ctx);
        // Publish the UI notification state AFTER window commands so a frame that
        // hides, minimizes or shows the window publishes the post-command presence
        // (the service never keeps a stale "focused" snapshot). The service runs
        // the policy and dispatches badges/sounds/toasts off the UI thread.
        self.publish_notify_state(ctx);

        let width = ctx.content_rect().width();
        let narrow = width < NARROW_WIDTH;
        // Below this width the drawer gets a full content pane instead of
        // squeezing the composer between two sidebars.
        let drawer_in_sidebar = width >= DRAWER_SIDEBAR_MIN_WIDTH;

        // A leftover shortcut-capture from a previously-closed Settings dialog must never
        // block account switching: clear it as soon as the dialog is not open.
        if !self.settings_open {
            self.composer_ui.shortcut_capture = None;
            self.composer_ui.shortcut_error = None;
        }

        // The one small dismissible update-available banner (only when a newer
        // release is found and not dismissed). Rendered above everything else.
        self.update_notice_ui(ctx);

        // Ctrl/Cmd+1..3 account switching. Skipped while a text field is focused (or
        // when the app wants keyboard input) so typing is never stolen, and while a
        // shortcut is being captured in Settings. Position 0..2 maps to the slot at
        // that display order, resolved against the effective (rebindable) binding.
        let active = self.registry.active();
        if !ctx.memory(|m| m.focused().is_some())
            && !ctx.wants_keyboard_input()
            && self.composer_ui.shortcut_capture.is_none()
        {
            let pressed_digit = ctx.input(|input| account_switch_digit(&self.message_prefs, input));
            if let Some(digit) = pressed_digit
                && let Some(position) = Self::shortcut_position(digit)
            {
                let target = self
                    .registry
                    .slot_at_position(position)
                    .map(|slot| slot.id)
                    .filter(|&id| id != active);
                if let Some(id) = target {
                    self.switch_account(id);
                    // Apply the switched-to account's per-account theme (or its global
                    // fallback) immediately through the single theme path.
                    self.install_theme(ctx);
                }
            }
        }

        // The shortcut may have changed the active slot above; re-read it so this
        // frame renders the account the user just selected. The palette must be
        // resolved before the mutable session borrow so the per-account theme (which
        // reads the registry) does not alias the session borrow.
        let active = self.registry.active();
        let palette = self.effective_theme().resolve(ctx.theme());
        // Bounded waits (history timeouts, debounce deadlines, Mini App runtime) and the
        // transient account notice must wake the UI on a quiet connection whatever the
        // body below draws, so they are scheduled here, independent of the layout.
        self.schedule_repaints(ctx, active);
        // The transient account notice (add success / errors / switch) is a small
        // floating toast near the account avatar rather than a permanent strip.
        self.account_notice_ui(ctx, palette);
        // Density metrics drive the rail and chat-list widths (classic layout).
        let metrics = self.appearance.density.metrics();
        // Cap for a lone resizable side panel (chat list or media drawer): the panels
        // reuse the stored width from the previous frame (egui PanelState), so without
        // a cap a single over-wide child lets the panel creep wider every frame and
        // squeeze the chat view. A fraction of the window, never below the 200px minimum.
        let sidebar_cap = (width * 0.6).max(200.0);
        // The slim left rail (folder rail + the account avatar pinned at its bottom) is
        // only drawn for a wide, ready window. Otherwise the avatar lives in the local
        // list/auth controls of the central pane; it is never in both places in a frame.
        let ready = self
            .sessions
            .get(&active)
            .is_some_and(|s| s.is_authenticated());
        let rail_visible = ready && !narrow;
        // The avatar menu can change the active slot; track it so a stale panel is
        // never drawn for an account the user just left (see the repaint below).
        let mut rail_switched = false;
        if rail_visible {
            egui::SidePanel::left("tg_rail")
                .frame(crate::ui::appearance::rail_panel_frame(&ctx.style()).fill(palette.panel))
                .exact_width(metrics.rail_width)
                .resizable(false)
                .show(ctx, |ui| {
                    #[cfg(test)]
                    {
                        self.last_rail_inner_rect = Some(ui.max_rect());
                    }
                    // Pin the active-account avatar to the bottom of the rail; the folder
                    // rail scroll area fills the space above it and still scrolls.
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                        self.account_avatar_button_ui(ui, ACCOUNT_AVATAR_RADIUS, true);
                        ui.separator();
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    // Re-resolve the active slot in case the avatar menu just
                                    // changed it, so the folder rail never draws a stale account.
                                    let now = self.registry.active();
                                    rail_switched = now != active;
                                    if let Some(session) = self.sessions.get_mut(&now) {
                                        session.set_palette(palette);
                                        session.set_appearance(
                                            self.appearance.clone(),
                                            &now.to_string(),
                                        );
                                        session.set_privacy(self.privacy.clone());
                                        session.set_media_prefs(self.media.clone());
                                        session.set_message_prefs(self.message_prefs.clone());
                                        session.set_language_prefs(self.language_prefs.clone());
                                        session.folder_rail_ui(ui);
                                    }
                                });
                        });
                    });
                });
        }
        // Set when the avatar in the central pane's local controls switches accounts.
        let mut local_switched = false;
        if rail_switched {
            // The rail changed accounts this frame: skip drawing the chat/list/thread so
            // a panel for the previous account never flashes with the wrong palette. A
            // repaint is already requested, so the next frame renders the new account.
            ctx.request_repaint();
        } else if let Some(session) = self.sessions.get_mut(&active) {
            session.begin_chat_drop_frame();
            // The chat UI reads the resolved palette each frame; never left stale.
            session.set_palette(palette);
            // Hand the shared appearance prefs (density, bubble shape, font, wallpaper)
            // to the active session for this account slot; pointer-equality skip makes
            // this a cheap no-op when the Arc is unchanged.
            session.set_appearance(self.appearance.clone(), &active.to_string());
            session.set_privacy(self.privacy.clone());
            session.set_media_prefs(self.media.clone());
            session.set_message_prefs(self.message_prefs.clone());
            session.set_language_prefs(self.language_prefs.clone());
            let auth_ready = session.state.auth.is_ready();
            let drawer_open = session.drawer_open();
            let has_chat = session.selected_chat.is_some();
            // Wide dual-sidebar mode (chat list + drawer side panel): the two panels
            // share the room left by the rail and a target center width, the list
            // leaving at least the drawer's minimum and the drawer then capped against
            // what the list actually left. Otherwise the single-panel cap applies.
            let dual = auth_ready && !narrow && drawer_open && drawer_in_sidebar;
            let rail_width = if rail_visible {
                metrics.rail_width
            } else {
                0.0
            };
            let list_cap = if dual {
                dual_sidebar_list_cap(width, rail_width)
            } else {
                sidebar_cap
            };
            if auth_ready && !narrow {
                egui::SidePanel::left("tg_chats")
                    .frame(egui::Frame::side_top_panel(&ctx.style()).fill(palette.panel))
                    .default_width(metrics.list_width_default)
                    .min_width(SIDEBAR_MIN_WIDTH)
                    .max_width(list_cap)
                    .resizable(true)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| session.chat_list_ui(ui));
                    });
            }
            // On-demand connected media drawer: browse saved roots/folders, create
            // nested folders, and accept drags. Only shown when the account catalog is
            // available and the user toggled it open.
            if auth_ready && drawer_open && drawer_in_sidebar {
                let drawer_cap = if dual {
                    dual_sidebar_drawer_cap(ctx.available_rect().width())
                } else {
                    sidebar_cap
                };
                egui::SidePanel::right("tg_drawer")
                    .frame(egui::Frame::side_top_panel(&ctx.style()).fill(palette.panel))
                    .default_width(300.0)
                    .max_width(drawer_cap)
                    .resizable(true)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| session.drawer_ui(ui));
                    });
            }
            let frame = egui::Frame::central_panel(&ctx.style()).fill(palette.timeline);
            egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
                #[cfg(test)]
                {
                    self.last_central_rect = Some(ui.max_rect());
                }
                if auth_ready && !(narrow && !has_chat) {
                    // The selected chat's own header sits above its body (or the compact
                    // drawer); with no chat a clean empty state keeps the drawer toggle.
                    if let Some(session) = self.sessions.get_mut(&active) {
                        if drawer_in_sidebar {
                            // Room for a drawer side panel: the plain chat view.
                            session.chat_view_ui(ui);
                        } else {
                            session.chat_pane_ui(
                                ui,
                                ChatPaneMode {
                                    compact_drawer: true,
                                    narrow,
                                },
                            );
                        }
                    }
                    return;
                }
                // Narrow list or sign-in: compact local controls with the account avatar
                // (the rail is not drawn), outside any scroller so they stay reachable.
                ui.horizontal(|ui| {
                    self.account_avatar_button_ui(ui, ACCOUNT_AVATAR_RADIUS, false);
                    local_switched = self.registry.active() != active;
                    if auth_ready
                        && !local_switched
                        && let Some(session) = self.sessions.get_mut(&active)
                    {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            session.drawer_toggle_ui(ui);
                        });
                    }
                });
                if local_switched {
                    return;
                }
                let Some(session) = self.sessions.get_mut(&active) else {
                    return;
                };
                session.status_notices_ui(ui);
                if !auth_ready {
                    ui.push_id((active, self.incarnation), |ui| {
                        session.auth_ui(ui);
                    });
                } else if session.drawer_open() {
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("tg_drawer_compact")
                        .auto_shrink([false, false])
                        .show(ui, |ui| session.drawer_ui(ui));
                } else {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            // The folder rail is hidden below 720pt, so surface the
                            // compact folder picker at the top of the chat list to
                            // keep list switching reachable (matches the rail entries).
                            session.list_picker_ui(ui);
                            ui.separator();
                            session.chat_list_ui(ui);
                        });
                }
            });
            // The drop frame begun above always ends on the same session, even when the
            // local avatar menu switched accounts mid-frame.
            if let Some(session) = self.sessions.get_mut(&active) {
                session.finish_chat_drop_frame();
                // Account-level windows (Downloads, media-export modal) must render whenever
                // the account is authenticated, even with no chat open and in the compact
                // layout, so they are drawn here - after the sidebar/chat view so modals sit
                // on top - and never from chat_view_ui. The host draws them only for the
                // active account, and not on a frame that just left it.
                if !local_switched && session.state.auth.is_ready() {
                    session.account_windows_ui(ctx);
                }
            }
            if local_switched {
                ctx.request_repaint();
            }
        } else {
            local_switched = self.error_screen(ctx);
        }
        let switched = rail_switched || local_switched;
        self.settings_ui(ctx);
        // The own-profile editor is drawn after Settings so it stacks above it when
        // opened from Settings > Accounts, and independently of the chat view (it works
        // with no chat selected and in the narrow layout). Skipped on the frame the
        // avatar menu switched accounts, like the panels above.
        if !switched {
            let active = self.registry.active();
            if let Some(session) = self.sessions.get_mut(&active)
                && session.state.auth.is_ready()
            {
                session.profile_editor_ui(ctx);
            }
        }
        self.remove_confirm_ui(ctx);
        // Drain any alias edits staged by a contact-profile window this frame and apply
        // them to the shared privacy prefs (after render, per the host/outbox pattern).
        self.sync_alias_edits();
        // Likewise drain any filter edits staged by the per-chat "Message filters"
        // window, applying them to the shared prefs so they take effect everywhere.
        self.sync_filter_edits();
        // And any keyword-alert edits staged by the same window.
        self.sync_alert_edits();
        // And any composer-settings edits staged by a session this frame (toolbar toggle or
        // template add/delete), adopting them into the shared prefs so they persist.
        self.sync_message_prefs_edits();
    }
}

/// Current Unix time in seconds, from the system clock. Used only for the
/// not-persisted daily gate and the recorded check time; the user-facing label
/// never needs it.
fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A short, path-free human label for a chat list (used by the startup picker).
/// Never exposes a user path or secret.
fn chat_list_label(list: &ChatListId) -> String {
    match list {
        ChatListId::Main => "Main chat list".to_string(),
        ChatListId::Archive => "Archived chats".to_string(),
        ChatListId::Folder(id) => format!("Folder {id}"),
    }
}

/// The window title for the app, reflecting the unread badge. A count of 0 (or a
/// disabled badge) yields the plain app name; a count above 99 is capped to
/// "99+" exactly like the chat-list badge, so a huge count never spans the title.
#[must_use]
fn unread_title(count: u32) -> String {
    if count == 0 {
        "fuzzygram".to_string()
    } else {
        let shown = if count > 99 {
            "99+".to_string()
        } else {
            count.to_string()
        };
        format!("({shown}) fuzzygram")
    }
}

/// The two change-detected sinks an unread-badge change is pushed to. Kept as a
/// trait so the publishing logic is testable without any live launcher or
/// viewport. The **tray** is deliberately excluded: it is refreshed every frame
/// (see [`TelegramApp::publish_unread_badge`]), so it is not part of the
/// change-detected path.
trait BadgeSinks {
    fn set_title(&mut self, title: String);
    fn set_launcher(&mut self, count: u32);
}

/// The live change-detected sinks wired to the window title
/// (`ViewportCommand::Title`) and the Unity LauncherEntry badge.
struct RealBadgeSinks<'a> {
    ctx: &'a egui::Context,
    launcher: &'a mut LauncherBadge,
}

impl BadgeSinks for RealBadgeSinks<'_> {
    fn set_title(&mut self, title: String) {
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::Title(title));
    }

    fn set_launcher(&mut self, count: u32) {
        self.launcher.set(count);
    }
}

/// Push a `(count, enabled)` badge state into `sinks`, updating `last` only when
/// the pair actually changes. Returns whether anything was published. The caller
/// must pass the count it wants surfaced (0 when the badge is disabled); this
/// function is what forces the cap and the title text, and it never touches a
/// sink unless the *pair* changed, so a frame where nothing moved is a no-op.
/// The tray is updated separately by the caller on every frame.
fn publish_badge(
    last: &mut Option<(u32, bool)>,
    sinks: &mut impl BadgeSinks,
    count: u32,
    enabled: bool,
) -> bool {
    let key = (count, enabled);
    if *last == Some(key) {
        return false;
    }
    *last = Some(key);
    sinks.set_title(unread_title(count));
    sinks.set_launcher(count);
    true
}

/// The tray portion of the unread badge. Separated from [`BadgeSinks`] because
/// the tray is **not** part of the change-detected path: it is refreshed on every
/// frame, so a tray created lazily in `handle_tray`, recreated after
/// `TrayEvent::Lost`, or enabled mid-session still receives the current count
/// rather than waiting for the count to change. [`Tray`] already dedupes
/// identical values, so refreshing every frame is cheap.
trait BadgeTray {
    fn set_unread(&mut self, count: u32);
}

impl BadgeTray for Tray {
    fn set_unread(&mut self, count: u32) {
        Tray::set_unread(self, count);
    }
}

/// Publish an unread badge state. The change-detected sinks (title + launcher)
/// are touched only when the `(count, enabled)` pair changes; the tray is
/// refreshed unconditionally on every call so a tray surfaced after the last
/// change still receives the current count. The tray is passed as a generic sink
/// so a test can inject a recorder; the app passes `self.tray`. Returns whether
/// the change-detected sinks were published.
fn publish_badge_and_tray<T: BadgeTray>(
    tray: Option<&mut T>,
    last: &mut Option<(u32, bool)>,
    sinks: &mut impl BadgeSinks,
    count: u32,
    enabled: bool,
) -> bool {
    let changed = publish_badge(last, sinks, count, enabled);
    if let Some(tray) = tray {
        tray.set_unread(count);
    }
    changed
}

/// Resolve the tdjson library path. A CLI `--tdlib` or `FUZZYGRAM_TDLIB` wins and
/// must be absolute (TDLib wants an explicit path), then a bundled `libtdjson`
/// next to the executable, then an error that lists the bundled directories that
/// were searched.
pub(crate) fn resolve_tdlib(cli: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = cli {
        if !p.is_absolute() {
            return Err(format!("--tdlib path must be absolute: {}", p.display()));
        }
        return Ok(p);
    }
    if let Some(e) = std::env::var_os("FUZZYGRAM_TDLIB") {
        let p = PathBuf::from(e);
        if p.as_os_str().is_empty() {
            return Err("FUZZYGRAM_TDLIB is empty".to_string());
        }
        if !p.is_absolute() {
            return Err(format!(
                "FUZZYGRAM_TDLIB path must be absolute: {}",
                p.display()
            ));
        }
        return Ok(p);
    }
    if let Some(bundled) = telegram::app_paths::bundled_tdjson() {
        return Ok(bundled);
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let dirs = telegram::app_paths::bundled_dirs(telegram::app_paths::Os::from_current(), &exe);
    let mut msg = "tdjson library not found: set FUZZYGRAM_TDLIB or pass --tdlib; no bundled \
                   libtdjson was found. Searched:"
        .to_string();
    for d in &dirs {
        msg.push(' ');
        msg.push_str(&d.display().to_string());
    }
    Err(msg)
}

/// Resolve the session directory. A CLI `--session-dir` or `FUZZYGRAM_SESSION_DIR`
/// wins and must be absolute, otherwise the per-user data directory for the
/// platform is used, otherwise an error naming the two env-var/flag inputs.
fn resolve_session_dir(cli: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = cli {
        if !p.is_absolute() {
            return Err(format!(
                "--session-dir path must be absolute: {}",
                p.display()
            ));
        }
        return Ok(p);
    }
    if let Some(e) = std::env::var_os("FUZZYGRAM_SESSION_DIR") {
        let p = PathBuf::from(e);
        if p.as_os_str().is_empty() {
            return Err("FUZZYGRAM_SESSION_DIR is empty".to_string());
        }
        if !p.is_absolute() {
            return Err(format!(
                "FUZZYGRAM_SESSION_DIR path must be absolute: {}",
                p.display()
            ));
        }
        return Ok(p);
    }
    if let Some(dir) = telegram::app_paths::current_data_dir() {
        return Ok(dir);
    }
    Err("--session-dir PATH or FUZZYGRAM_SESSION_DIR is required (no platform data directory found)"
        .to_string())
}

/// Create the session directory and any missing parents. On Unix the directory is
/// private (`0700`); the intermediate parents get the same mode.
fn create_dir_all_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Pick the Telegram API id: a valid runtime (env) value wins, else a valid baked
/// build-time value, else `None`. Valid means it parses as an `i32` greater than 0
/// (the same validation the previous env-only path applied).
pub(crate) fn pick_api_id(runtime: Option<&str>, baked: Option<&str>) -> Option<i32> {
    let valid = |s: &str| s.parse::<i32>().ok().filter(|&id| id > 0);
    runtime.and_then(valid).or_else(|| baked.and_then(valid))
}

/// Pick the Telegram API hash: a non-empty trimmed runtime (env) value wins, else
/// a non-empty trimmed baked build-time value, else `None`.
pub(crate) fn pick_api_hash(runtime: Option<&str>, baked: Option<&str>) -> Option<String> {
    let valid = |s: &str| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    };
    runtime.and_then(valid).or_else(|| baked.and_then(valid))
}

/// Generate 32 random bytes from the OS and hex-encode them. Never logged.
fn generated_db_key() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("failed to generate a random DB key: {e}"))?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

/// Create the local DB-key file with `key`. On Unix the file is created private
/// (`0600`) and only when it does not already exist.
fn create_db_key(path: &Path, key: &str) -> Result<(), String> {
    use std::io::Write;
    let mut f =
        open_new_db_key(path).map_err(|e| format!("could not create {}: {e}", path.display()))?;
    f.write_all(key.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

#[cfg(unix)]
fn open_new_db_key(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_new_db_key(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Replace the contents of an existing (empty) DB-key file with `key`. On Unix a
/// file that must be created is made private (`0600`); an existing file keeps its
/// current mode.
fn overwrite_db_key(path: &Path, key: &str) -> Result<(), String> {
    use std::io::Write;
    let mut f = open_existing_db_key(path)
        .map_err(|e| format!("could not overwrite {}: {e}", path.display()))?;
    f.write_all(key.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

#[cfg(unix)]
fn open_existing_db_key(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_existing_db_key(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

/// Return an error naming `FUZZYGRAM_TDLIB_DB_KEY` if the session dir already holds
/// a Telegram database. A TDLib database can live in a `tdlib` directory (slot 0),
/// behind an `accounts.json` registry, or behind an `accounts/` directory holding
/// per-account slots (each of which carries its own `tdlib` database).
fn ensure_no_existing_db(session_dir: &Path) -> Result<(), String> {
    let has_tdlib_db = session_dir.join("tdlib").is_dir();
    let has_accounts_json = session_dir.join("accounts.json").is_file();
    let has_accounts_dir = session_dir.join("accounts").is_dir();
    if has_tdlib_db || has_accounts_json || has_accounts_dir {
        return Err(
            "a Telegram database already exists in the session dir; set FUZZYGRAM_TDLIB_DB_KEY \
             to the key it was created with (no tdlib_db_key file found)"
                .to_string(),
        );
    }
    Ok(())
}

/// Resolve the TDLib local DB encryption key. `FUZZYGRAM_TDLIB_DB_KEY` wins, else
/// the `<session_dir>/tdlib_db_key` file (trimmed, non-empty), else - if the
/// session dir already holds a Telegram database (an `accounts.json` registry, a
/// `tdlib` directory, or an `accounts/` per-account directory) - an error telling
/// the user to set `FUZZYGRAM_TDLIB_DB_KEY`, else a freshly generated random key
/// that is written back to that file. Never logs the key.
///
/// A key file that exists but cannot be read (permission denied) or that is not
/// valid UTF-8 is never overwritten; the error points at the file and at
/// `FUZZYGRAM_TDLIB_DB_KEY`. Only a present-but-empty/whitespace file is replaced
/// (and only when no database already exists).
fn resolve_db_key(env_key: Option<&str>, session_dir: &Path) -> Result<String, String> {
    if let Some(k) = env_key {
        let t = k.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    let key_path = session_dir.join("tdlib_db_key");
    match std::fs::read_to_string(&key_path) {
        Ok(contents) => {
            let t = contents.trim();
            if !t.is_empty() {
                return Ok(t.to_string());
            }
            // A present-but-empty/whitespace file: replace it, but only when no
            // database already exists (otherwise the key is unknown and needed).
            ensure_no_existing_db(session_dir)?;
            let key = generated_db_key()?;
            overwrite_db_key(&key_path, &key)?;
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure_no_existing_db(session_dir)?;
            let key = generated_db_key()?;
            create_db_key(&key_path, &key)?;
            Ok(key)
        }
        Err(e) => Err(format!(
            "could not read the DB key file '{}' ({e}); set FUZZYGRAM_TDLIB_DB_KEY to the key \
             the database was created with",
            key_path.display()
        )),
    }
}

fn run_telegram(tdlib: Option<PathBuf>, session_dir: Option<PathBuf>) {
    let tdlib = match resolve_tdlib(tdlib) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if !tdlib.is_file() {
        eprintln!("tdjson library not found at '{}'", tdlib.display());
        std::process::exit(1);
    }
    let session_dir = match resolve_session_dir(session_dir) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = create_dir_all_private(&session_dir) {
        eprintln!(
            "could not create session dir '{}': {e}",
            session_dir.display()
        );
        std::process::exit(1);
    }

    let api_id = match pick_api_id(
        std::env::var("FUZZYGRAM_API_ID").ok().as_deref(),
        option_env!("FUZZYGRAM_BUILD_API_ID"),
    ) {
        Some(id) => id,
        None => {
            eprintln!("FUZZYGRAM_API_ID is required (int32): set it in your environment.");
            std::process::exit(1);
        }
    };
    let api_hash = match pick_api_hash(
        std::env::var("FUZZYGRAM_API_HASH").ok().as_deref(),
        option_env!("FUZZYGRAM_BUILD_API_HASH"),
    ) {
        Some(h) => h,
        None => {
            eprintln!("FUZZYGRAM_API_HASH is required: set it in your environment.");
            std::process::exit(1);
        }
    };
    let db_key = match resolve_db_key(
        std::env::var("FUZZYGRAM_TDLIB_DB_KEY").ok().as_deref(),
        &session_dir,
    ) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    let config = TdConfig {
        tdlib_path: tdlib,
        session_dir,
        api_id,
        api_hash,
        db_key,
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id(ui::launcher_badge::with_app_id())
            .with_inner_size([1100.0, 700.0])
            .with_icon(ui::app_icon::egui_icon_data(32)),
        ..Default::default()
    };
    let result = eframe::run_native(
        "fuzzygram",
        native_options,
        Box::new(move |cc| Ok(Box::new(TelegramApp::new(cc, config)))),
    );
    if let Err(err) = result {
        eprintln!("could not start the window: {err}");
        std::process::exit(1);
    }
}

fn run_app(catalog: Catalog, title: String) {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1000.0, 640.0]),
        persist_window: false,
        ..Default::default()
    };
    let result = eframe::run_native(
        "fuzzygram",
        native_options,
        Box::new(move |cc| Ok(Box::new(CatalogApp::new(cc, catalog, title)))),
    );
    if let Err(err) = result {
        eprintln!("could not start the window: {err}");
        // A failed startup is a real error, not a graceful shutdown.
        std::process::exit(1);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(Mode::Help) => print_usage(),
        Ok(Mode::Demo) => {
            let catalog = match Catalog::open_in_memory() {
                Ok(catalog) => catalog,
                Err(e) => {
                    eprintln!("failed to open in-memory catalog: {e}");
                    std::process::exit(1);
                }
            };
            seed_demo(&catalog);
            run_app(catalog, "Demo (seeded sample catalog)".to_string());
        }
        Ok(Mode::Db(path)) => {
            let catalog = match Catalog::open(&path) {
                Ok(catalog) => catalog,
                Err(e) => {
                    eprintln!("failed to open catalog at {}: {e}", path.display());
                    std::process::exit(1);
                }
            };
            run_app(catalog, format!("Local catalog: {}", path.display()));
        }
        Ok(Mode::Telegram { tdlib, session_dir }) => {
            run_telegram(tdlib, session_dir);
        }
        Ok(Mode::ExportIcons(dir)) => {
            if let Err(message) = ui::icon_export::export_icons(&dir) {
                eprintln!("{message}");
                std::process::exit(1);
            }
        }
        Ok(Mode::SelfCheck(report)) => {
            let ok = telegram::self_check::run(&report);
            std::process::exit(if ok { 0 } else { 1 });
        }
        Err(message) => {
            eprintln!("error: {message}\n");
            print_usage();
            std::process::exit(1);
        }
    }
}

/// A fake TDLib client for hermetic account-management tests: it records the
/// requests it was asked to send and lets tests inject events. Because the app
/// never starts a real hub in tests, [`TelegramApp::make_test_session`] builds a
/// session from this fake client so adding/removing accounts stays offline.
#[cfg(test)]
mod test_client {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::telegram::client::TgClient;
    use crate::telegram::model::TgEvent;

    #[derive(Default)]
    struct FakeShared {
        events: VecDeque<TgEvent>,
        sent: Vec<String>,
        next_extra: AtomicU64,
    }

    /// A fake client that queues injected events and records outgoing requests
    /// verbatim. State is shared behind an `Arc` so a test can hold a handle that
    /// observes (and injects into) the same client the session owns.
    #[derive(Clone)]
    pub struct FakeClient {
        shared: Arc<Mutex<FakeShared>>,
    }

    impl Default for FakeClient {
        fn default() -> Self {
            Self {
                shared: Arc::new(Mutex::new(FakeShared::default())),
            }
        }
    }

    impl FakeClient {
        pub fn new() -> Self {
            Self::default()
        }

        /// Queue an event for the next `try_next` calls.
        pub fn push(&self, event: TgEvent) {
            self.shared.lock().unwrap().events.push_back(event);
        }

        /// A snapshot of every request this client was asked to send.
        pub fn sent_requests(&self) -> Vec<String> {
            self.shared.lock().unwrap().sent.clone()
        }
    }

    impl TgClient for FakeClient {
        fn send(&self, json: String) {
            self.shared.lock().unwrap().sent.push(json);
        }

        fn fresh_extra(&self) -> String {
            let n = self
                .shared
                .lock()
                .unwrap()
                .next_extra
                .fetch_add(1, Ordering::Relaxed);
            format!("fz:{n}")
        }

        fn try_next(&self) -> Option<TgEvent> {
            self.shared.lock().unwrap().events.pop_front()
        }
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    #[test]
    fn saved_ui_scale_is_bounded() {
        use super::TelegramApp;
        for scale in ["75", "100", "200"] {
            assert_eq!(TelegramApp::parse_scale(scale), scale.parse().ok());
        }
        for invalid in ["", "0", "74", "201", "NaN", "125.5"] {
            assert_eq!(TelegramApp::parse_scale(invalid), None);
        }
    }
    use super::*;
    use crate::telegram::chat_folders::{ChatFolder, FolderSet};
    use crate::telegram::chat_mute::ChatNotificationSettings;
    use crate::telegram::desktop_notify::RecordingToasts;
    use crate::telegram::local_chats::LocalChats;
    use crate::telegram::model::{
        AuthState, ChatInfo, ChatKind, ChatPermissions, ChatUpdate, ContentKind, Message,
        NotificationBody, NotificationGroupKind, NotificationItem, TgEvent, UnreadReactionState,
    };
    use crate::telegram::notifications::SoundPlayer;
    use eframe::App;
    use eframe::Storage;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    #[test]
    fn demo_seed_builds_expected_layout() {
        let cat = Catalog::open_in_memory().unwrap();
        seed_demo(&cat);

        // GIF tree: two roots, nested branches.
        let gif_roots = cat.list_root_folders(FolderKind::Gif).unwrap();
        assert_eq!(gif_roots.len(), 2);
        let memes = gif_roots.iter().find(|f| f.name == "Memes").unwrap();
        let pokemon = &cat.children(memes.id).unwrap()[0];
        assert_eq!(pokemon.name, "Pokémon");
        let pikachu = &cat.children(pokemon.id).unwrap()[0];
        assert_eq!(pikachu.name, "Pikachu");

        // Same GIF filed in multiple folders.
        assert!(
            cat.gifs_in_folder(memes.id)
                .unwrap()
                .iter()
                .any(|a| a.as_str() == "demo://gif/pikachu")
        );
        assert!(
            cat.gifs_in_folder(pikachu.id)
                .unwrap()
                .iter()
                .any(|a| a.as_str() == "demo://gif/pikachu")
        );

        // Source pack hides a sticker locally; the curated pack must not hide it.
        let sfw = cat
            .list_root_folders(FolderKind::Sticker)
            .unwrap()
            .into_iter()
            .find(|f| f.name == "SFW")
            .unwrap();
        let packs = cat.packs_in_folder(sfw.id).unwrap();
        let source = packs
            .iter()
            .find(|c| c.kind == CollectionKind::Source)
            .unwrap();
        assert!(
            cat.sticker_hidden(source.id, &sticker("demo://sticker/pikachu"))
                .unwrap()
        );
        let curated = packs
            .iter()
            .find(|c| c.kind == CollectionKind::Local)
            .unwrap();
        let members = cat.list_stickers(curated.id).unwrap();
        // The curated pack pulls from two source packs (cross-source curation)
        // and still shows the sticker that is hidden in its source pack.
        assert_eq!(members.len(), 3);
        assert!(
            members
                .iter()
                .any(|e| e.sticker.as_str() == "demo://sticker/pikachu" && !e.hidden)
        );
        let curated_refs: Vec<&str> = members.iter().map(|e| e.sticker.as_str()).collect();
        assert!(curated_refs.contains(&"demo://sticker/bulbasaur"));

        // Gen 1 is source pack seeded with its own stickers, so a user can
        // actually curate from it.
        let gen1 = cat
            .list_packs()
            .unwrap()
            .into_iter()
            .find(|c| c.name == "Gen 1")
            .unwrap();
        assert_eq!(cat.list_stickers(gen1.id).unwrap().len(), 2);

        // The demo seeds the media drawer roots so they are never empty.
        assert!(
            cat.gifs_in_root()
                .unwrap()
                .iter()
                .any(|a| a.as_str() == "demo://gif/pikachu")
        );
        assert!(
            cat.stickers_in_root()
                .unwrap()
                .iter()
                .any(|s| s.as_str() == "demo://sticker/raichu")
        );
    }

    #[test]
    fn cli_parses_demo_db_and_help() {
        assert_eq!(parse_args(&["--help".into()]).unwrap(), Mode::Help);
        assert!(parse_args(&["--telegram".into(), "--demo".into()]).is_err());
        assert!(parse_args(&["--tdlib".into(), "file".into()]).is_err());
        assert_eq!(parse_args(&["--demo".to_string()]).unwrap(), Mode::Demo);
        let Mode::Db(path) = parse_args(&["--db".to_string(), "x.sqlite".to_string()]).unwrap()
        else {
            panic!("expected Db mode");
        };
        assert_eq!(path, PathBuf::from("x.sqlite"));
        assert_eq!(
            parse_args(&[]).unwrap(),
            Mode::Telegram {
                tdlib: None,
                session_dir: None
            }
        );
        assert!(parse_args(&["--demo".to_string(), "--db".to_string(), "x".to_string()]).is_err());
        assert!(parse_args(&["--unknown".to_string()]).is_err());
    }

    #[test]
    fn cli_parses_telegram_paths() {
        let Mode::Telegram { tdlib, session_dir } = parse_args(&[
            "--telegram".to_string(),
            "--tdlib".to_string(),
            "/tmp/libtdjson.so".to_string(),
            "--session-dir".to_string(),
            "/tmp/fz-session".to_string(),
        ])
        .unwrap() else {
            panic!("expected Telegram mode");
        };
        assert_eq!(tdlib, Some(PathBuf::from("/tmp/libtdjson.so")));
        assert_eq!(session_dir, Some(PathBuf::from("/tmp/fz-session")));
    }

    #[test]
    fn parse_args_no_args_is_telegram() {
        let Mode::Telegram { tdlib, session_dir } = parse_args(&[]).unwrap() else {
            panic!("no arguments should launch Telegram mode");
        };
        assert_eq!(tdlib, None);
        assert_eq!(session_dir, None);
    }

    #[test]
    fn parse_args_help_still_prints_usage() {
        assert_eq!(parse_args(&["--help".to_string()]).unwrap(), Mode::Help);
        assert_eq!(parse_args(&["-h".to_string()]).unwrap(), Mode::Help);
    }

    #[test]
    fn parse_args_export_icons() {
        let Mode::ExportIcons(dir) =
            parse_args(&["--export-icons".to_string(), "/tmp/icons".to_string()]).unwrap()
        else {
            panic!("expected ExportIcons mode");
        };
        assert_eq!(dir, PathBuf::from("/tmp/icons"));
    }

    #[test]
    fn parse_args_self_check() {
        let Mode::SelfCheck(report) =
            parse_args(&["--self-check".to_string(), "/tmp/report.txt".to_string()]).unwrap()
        else {
            panic!("expected SelfCheck mode");
        };
        assert_eq!(report, PathBuf::from("/tmp/report.txt"));
    }

    #[test]
    fn parse_args_hidden_modes_reject_other_flags() {
        // A hidden mode with an extra trailing flag.
        assert!(
            parse_args(&[
                "--export-icons".to_string(),
                "/tmp/icons".to_string(),
                "--demo".to_string(),
            ])
            .is_err()
        );
        // A hidden mode with no value argument at all.
        assert!(parse_args(&["--export-icons".to_string()]).is_err());
        assert!(parse_args(&["--self-check".to_string()]).is_err());
        // A hidden mode with an extra leading flag.
        assert!(
            parse_args(&[
                "--demo".to_string(),
                "--self-check".to_string(),
                "/tmp/report.txt".to_string(),
            ])
            .is_err()
        );
        // Self-check with an extra trailing flag.
        assert!(
            parse_args(&[
                "--self-check".to_string(),
                "/tmp/report.txt".to_string(),
                "--telegram".to_string(),
            ])
            .is_err()
        );
    }

    #[test]
    fn api_id_env_wins_over_baked() {
        assert_eq!(pick_api_id(Some("123456"), Some("99")), Some(123456));
    }

    #[test]
    fn api_id_falls_back_to_baked() {
        assert_eq!(pick_api_id(None, Some("99")), Some(99));
        // An empty runtime value is invalid and falls back to the baked value.
        assert_eq!(pick_api_id(Some(""), Some("99")), Some(99));
    }

    #[test]
    fn api_id_invalid_rejected() {
        assert_eq!(pick_api_id(Some("abc"), None), None);
        assert_eq!(pick_api_id(Some("0"), None), None);
    }

    #[test]
    fn db_key_generated_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let key1 = resolve_db_key(None, dir.path()).unwrap();
        let key2 = resolve_db_key(None, dir.path()).unwrap();
        assert_eq!(key1, key2);
        assert_eq!(key1.len(), 64);
        assert!(key1.chars().all(|c| c.is_ascii_hexdigit()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let md = std::fs::metadata(dir.path().join("tdlib_db_key")).unwrap();
            assert_eq!(md.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn db_key_not_generated_for_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("accounts.json"), b"{}").unwrap();
        let err = resolve_db_key(None, dir.path()).unwrap_err();
        assert!(
            err.contains("FUZZYGRAM_TDLIB_DB_KEY"),
            "unexpected error: {err}"
        );
        assert!(!dir.path().join("tdlib_db_key").exists());
    }

    #[test]
    fn db_key_env_wins() {
        let dir = tempfile::tempdir().unwrap();
        let key = resolve_db_key(Some("env-db-key"), dir.path()).unwrap();
        assert_eq!(key, "env-db-key");
        assert!(!dir.path().join("tdlib_db_key").exists());
    }

    #[test]
    fn db_key_unreadable_file_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("tdlib_db_key");
        std::fs::write(&key_path, "saved-key").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Strip all permission bits so a normal user cannot read the file.
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            // A privileged process (e.g. root) can still read a `0o000` file, so the
            // unreadable branch is not exercisable there; skip the assertions.
            if std::fs::read_to_string(&key_path).is_ok() {
                std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                return;
            }
            let err = resolve_db_key(None, dir.path()).unwrap_err();
            assert!(
                err.contains("FUZZYGRAM_TDLIB_DB_KEY"),
                "error should name the env var: {err}"
            );
            assert!(
                err.contains("tdlib_db_key"),
                "error should name the key file: {err}"
            );
            // Restore permissions, then verify the saved key was never overwritten.
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "saved-key");
        }
        #[cfg(not(unix))]
        {
            // No permission bits to strip; the file reads normally and is reused.
            assert_eq!(resolve_db_key(None, dir.path()).unwrap(), "saved-key");
        }
    }

    #[test]
    fn db_key_empty_file_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("tdlib_db_key");
        // A present-but-empty file may be overwritten with a fresh key (no DB here).
        std::fs::write(&key_path, "").unwrap();
        let key = resolve_db_key(None, dir.path()).unwrap();
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(std::fs::read_to_string(&key_path).unwrap(), key);
    }

    #[test]
    fn db_key_not_generated_for_accounts_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("accounts")).unwrap();
        std::fs::create_dir(dir.path().join("accounts/1")).unwrap();
        let err = resolve_db_key(None, dir.path()).unwrap_err();
        assert!(
            err.contains("FUZZYGRAM_TDLIB_DB_KEY"),
            "unexpected error: {err}"
        );
        assert!(!dir.path().join("tdlib_db_key").exists());
    }

    fn base_config(root: &std::path::Path) -> TdConfig {
        TdConfig {
            tdlib_path: PathBuf::from("/tmp/no-such-tdjson.so"),
            session_dir: root.to_path_buf(),
            api_id: 1,
            api_hash: "test-hash".to_string(),
            db_key: "test-db-key".to_string(),
        }
    }

    /// Build a hermetic app rooted at `temp` with the legacy slot 0 plus
    /// `extra_slots` additional registered slots, each with its own offline
    /// session. No native hub or library is involved. Returns the app plus a
    /// handle to each slot's fake client so a test can inject events and inspect
    /// the requests that slot's session sent.
    fn test_app_with_slots(
        temp: &tempfile::TempDir,
        extra_slots: u32,
    ) -> (TelegramApp, BTreeMap<u32, super::test_client::FakeClient>) {
        let root = temp.path();
        let mut registry = AccountRegistry::load(root).expect("load registry");
        for _ in 0..extra_slots {
            registry.add_slot().expect("add slot");
        }
        let cfg = base_config(root);
        let mut sessions = BTreeMap::new();
        let mut handles = BTreeMap::new();
        for slot in registry.slots() {
            let client = super::test_client::FakeClient::new();
            handles.insert(slot.id, client.clone());
            sessions.insert(slot.id, TelegramSession::new(Box::new(client), &cfg));
        }
        (TelegramApp::new_for_test(registry, sessions, cfg), handles)
    }

    #[test]
    fn switching_accounts_leaves_other_sessions_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 2); // slots 0, 1, 2
        app.sessions.get_mut(&0).unwrap().selected_chat = Some(5);
        app.sessions.get_mut(&1).unwrap().selected_chat = Some(9);
        app.switch_account(1);
        assert_eq!(app.registry.active(), 1);
        // Switching only changes the active slot: no other session is mutated.
        assert_eq!(app.sessions.get(&0).unwrap().selected_chat, Some(5));
        assert_eq!(app.sessions.get(&1).unwrap().selected_chat, Some(9));
        assert_eq!(app.sessions.get(&2).unwrap().selected_chat, None);
        assert_eq!(app.account_label(1), "Account 1");
    }

    /// A composer-settings edit staged by a session (toolbar toggle, template
    /// add/delete) is sanitized and adopted into the shared message prefs by the
    /// host's post-render handoff, so it is never lost to the per-frame clone and
    /// reaches the normal persistence path. A frame with no interaction stages no
    /// edit.
    #[test]
    fn host_adopts_session_message_prefs_edit_only_when_staged() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // An idle session stages nothing.
        app.sync_message_prefs_edits();
        assert!(!app.message_prefs.show_format_toolbar);
        // A session staging a toolbar toggle yields an edit the host adopts.
        app.sessions
            .get_mut(&0)
            .unwrap()
            .with_message_prefs_edit(|p| p.show_format_toolbar = true);
        app.sync_message_prefs_edits();
        assert!(app.message_prefs.show_format_toolbar);
        // The edit was taken, so it is not re-applied (no double count).
        app.sync_message_prefs_edits();
        assert!(app.message_prefs.show_format_toolbar);
    }

    #[test]
    fn resolve_pack_copy_target_rejects_missing_self_and_unavailable() {
        use super::resolve_pack_copy_target;
        // The source copying to its own slot.
        assert_eq!(resolve_pack_copy_target(0, 0, true, true), None);
        // A slot with no session.
        assert_eq!(resolve_pack_copy_target(0, 1, false, true), None);
        // A session that is not signed in.
        assert_eq!(resolve_pack_copy_target(0, 1, true, false), None);
        // A valid target.
        assert_eq!(resolve_pack_copy_target(0, 1, true, true), Some(1));
    }

    #[test]
    fn export_settings_json_never_leaks_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // Populate every field a snapshot carries (including account identity data
        // and a proxy block) to ensure none of the secret-bearing internals leak.
        let _ = app.registry.set_display_name(0, Some("Primary"));
        let _ = app.registry.set_color(0, Some("#3366FF"));
        let _ = app.registry.set_theme(0, Some("dark"), &app.theme_ids());
        let _ = app.registry.set_notify_muted(0, true);
        let _ = app.registry.set_sound(0, Some("chime"));
        let json = settings_presets::export_json(&app.settings_snapshot());
        for secret in [
            "password",
            "passwd",
            "secret",
            "token",
            "api_hash",
            "db_key",
            "user_id",
            "session_dir",
            "\"dir\"",
        ] {
            assert!(
                !json.contains(secret),
                "export leaked {secret:?} in: {json}"
            );
        }
        // The exported document must still carry the chosen per-account fields and
        // the proxy block (which holds only the no-secret auto-switch flag).
        assert!(json.contains("Primary"));
        assert!(json.contains("auto_switch"));
        assert!(json.contains("dark"));
    }

    #[test]
    fn account_shortcut_mapping_is_exact() {
        // Ctrl+1 → position 0, Ctrl+2 → position 1, Ctrl+3 → position 2.
        assert_eq!(TelegramApp::shortcut_position(1), Some(0));
        assert_eq!(TelegramApp::shortcut_position(2), Some(1));
        assert_eq!(TelegramApp::shortcut_position(3), Some(2));
        // Any other digit has no mapping (so it never steals a key).
        assert_eq!(TelegramApp::shortcut_position(0), None);
        assert_eq!(TelegramApp::shortcut_position(4), None);
    }

    #[test]
    fn account_theme_fallback_uses_global_for_unknown_or_none() {
        let global = Theme::Dark;
        // No override and an unknown slug both fall back to the global theme.
        assert_eq!(
            TelegramApp::resolve_account_theme(None, global),
            Theme::Dark
        );
        assert_eq!(
            TelegramApp::resolve_account_theme(Some("bogus"), global),
            Theme::Dark
        );
        // A known override is honored; the fallback never mutates the global.
        assert_eq!(
            TelegramApp::resolve_account_theme(Some("light"), global),
            Theme::Light
        );
        assert_eq!(
            TelegramApp::resolve_account_theme(Some("tokyo-night"), global),
            Theme::TokyoNight
        );
        assert_eq!(global, Theme::Dark, "global must be unchanged");
    }

    /// A minimal [`Message`] for notification-policy tests. Carries no text beyond a
    /// stub, so the checks never depend on message content.
    fn test_message(chat_id: i64, is_outgoing: bool) -> Message {
        Message {
            id: 1,
            chat_id,
            is_outgoing,
            date: 100,
            text: "hi".to_string(),
            plain_text: true,
            reply_to: None,
            sender: None,
            sender_chat: None,
            content_kind: ContentKind::Text,
            media: None,
            document: None,
            media_album_id: 0,
            content_file_id: None,
            media_gate: Default::default(),
            reactions: None,
            unread_reaction_state: UnreadReactionState::Unknown,
            poll: None,
            custom_emoji: Vec::new(),
            service_notice: None,
            topic_id: None,
            entities: Vec::new(),
            edit_date: 0,
            forward_origin: None,
            views: None,
            forwards: None,
            reply_count: None,
            author_signature: String::new(),
            via_bot_user_id: 0,
            story: None,
            speech: None,
        }
    }

    /// A [`SoundPlayer`] that records the ids it was asked to play, shared through an
    /// `Arc` so the test can inspect the fake after it is boxed into the app.
    #[derive(Clone, Default)]
    struct FakeSoundPlayer {
        played: Arc<Mutex<Vec<String>>>,
    }

    impl SoundPlayer for FakeSoundPlayer {
        fn play(&mut self, sound: &str) -> String {
            self.played.lock().unwrap().push(sound.to_string());
            String::new()
        }
    }

    /// Enqueue an incoming `updateNewMessage` for `slot`, publish the current UI
    /// notification state, and feed the background notification service so it runs
    /// the policy (badges/sounds/toasts) off the UI thread. This is the
    /// `NewMessage` path; under Phase N1 it only notifies for a keyword alert in a
    /// chat the cache considers muted, so tests that must exercise the ordinary
    /// to/badge path use [`deliver_group_notice`] instead.
    fn deliver_notice(
        app: &mut TelegramApp,
        handles: &BTreeMap<u32, super::test_client::FakeClient>,
        slot: u32,
        chat_id: i64,
        is_outgoing: bool,
        ctx: &egui::Context,
    ) {
        let event = TgEvent::NewMessage(test_message(chat_id, is_outgoing));
        deliver_input(app, handles, slot, event, ctx);
    }

    /// Enqueue an incoming `updateNotificationGroup` for `slot` and drive it
    /// through the same publish/feed pipeline as [`deliver_notice`]. TDLib's
    /// notification groups are the authoritative source for the ordinary
    /// toast/badge/sound path (Phase N1).
    fn deliver_group_notice(
        app: &mut TelegramApp,
        handles: &BTreeMap<u32, super::test_client::FakeClient>,
        slot: u32,
        chat_id: i64,
        message_id: i64,
        is_outgoing: bool,
        ctx: &egui::Context,
    ) {
        deliver_input(
            app,
            handles,
            slot,
            group_notice(chat_id, message_id, is_outgoing),
            ctx,
        );
    }

    /// Build an [`TgEvent::NotificationGroup`] carrying one ordinary message
    /// notification, in the exact shape TDLib reports for a non-silent, prefixed
    /// group (no removed ids).
    fn group_notice(chat_id: i64, message_id: i64, is_outgoing: bool) -> TgEvent {
        let mut message = test_message(chat_id, is_outgoing);
        message.id = message_id;
        TgEvent::NotificationGroup {
            group_id: message_id as i32,
            kind: NotificationGroupKind::Messages,
            chat_id,
            settings_chat_id: 0,
            sound_id: 1,
            total_count: 1,
            added: vec![NotificationItem {
                id: message_id as i32,
                date: 100,
                is_silent: false,
                body: NotificationBody::NewMessage {
                    message: Box::new(message),
                    show_preview: true,
                },
            }],
            removed: Vec::new(),
        }
    }

    /// Enqueue `event` for `slot`, publish the current UI state, and feed the
    /// background service so it runs the policy off the UI thread.
    fn deliver_input(
        app: &mut TelegramApp,
        handles: &BTreeMap<u32, super::test_client::FakeClient>,
        slot: u32,
        event: TgEvent,
        ctx: &egui::Context,
    ) {
        handles[&slot].push(event.clone());
        app.sessions.get_mut(&slot).unwrap().poll();
        // Publish the same UI state the real update loop would, then send the input
        // through the tap channel. The service (not this thread) decides and
        // dispatches, exactly as in production.
        app.publish_notify_state(ctx);
        feed_service(app, slot, &event);
    }

    /// Feed a single [`TgEvent`] to the background service through the app's tap
    /// channel and wait for it to be processed. No-op (and no wait) when the event
    /// carries nothing the notification lane needs.
    fn feed_service(app: &mut TelegramApp, slot: u32, event: &TgEvent) {
        let before = crate::telegram::notify_service::processed(&app.notify_shared);
        if let Some(input) = crate::telegram::notify_service::notify_input(event) {
            let _ = app.notify_tx.send((slot, input));
            crate::telegram::notify_service::wait_processed(
                &app.notify_shared,
                before + 1,
                std::time::Duration::from_millis(2000),
            );
        }
    }

    /// The recorded toast requests currently held by the shared recording sink.
    fn recorded_toasts(app: &TelegramApp) -> Vec<crate::telegram::desktop_notify::ToastRequest> {
        let guard = app
            .notify_shared
            .sink
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rec = guard
            .as_ref()
            .as_any()
            .downcast_ref::<RecordingToasts>()
            .expect("recording sink");
        rec.0.clone()
    }

    /// Install a recording toast sink (no D-Bus) into the shared service state.
    fn install_recording_toasts(app: &mut TelegramApp) {
        *app.notify_shared
            .sink
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Box::new(RecordingToasts::default());
    }

    /// Install a fake sound player into the shared service state.
    fn install_fake_player(app: &mut TelegramApp, player: FakeSoundPlayer) {
        *app.notify_shared
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Box::new(player);
    }

    #[test]
    fn muted_account_notice_produces_no_badge_and_no_sound() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slots 0, 1
        app.registry.set_notify_muted(1, true).unwrap();
        app.registry.set_sound(1, Some("chime")).unwrap();
        let player = FakeSoundPlayer::default();
        let played = Arc::clone(&player.played);
        install_fake_player(&mut app, player);
        let ctx = egui::Context::default();
        // A muted account must suppress both the badge and the sound.
        deliver_group_notice(&mut app, &handles, 1, 10, 1, false, &ctx);
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 1),
            0,
            "muted account must not badge"
        );
        assert!(
            played.lock().unwrap().is_empty(),
            "muted account must not sound"
        );
    }

    #[test]
    fn desktop_toast_only_raised_when_policy_would_notify() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slots 0, 1
        // Enable desktop notifications and install a recording sink (no D-Bus).
        Arc::make_mut(&mut app.privacy).desktop_notifications = true;
        install_recording_toasts(&mut app);
        // Mute the active account so an incoming message there stays silent.
        app.registry.set_notify_muted(0, true).unwrap();
        let ctx = egui::Context::default();
        // A muted account must raise no toast.
        deliver_group_notice(&mut app, &handles, 0, 10, 1, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            0,
            "muted account must not toast"
        );
        // An unmuted account must raise exactly one toast, coalesce-keyed by slot/chat.
        deliver_group_notice(&mut app, &handles, 1, 20, 1, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            1,
            "unmuted account must toast exactly once"
        );
        assert_eq!(recorded_toasts(&app)[0].key, "1:20");
        // A second message in the same chat raises a second (replacing) toast, not a
        // stack; the key stays the same.
        deliver_group_notice(&mut app, &handles, 1, 20, 2, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            2,
            "each message yields one request"
        );
        assert_eq!(recorded_toasts(&app)[1].key, "1:20");
    }

    #[test]
    fn notify_exactly_one_toast_per_message() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slot 0
        Arc::make_mut(&mut app.privacy).desktop_notifications = true;
        install_recording_toasts(&mut app);
        let ctx = egui::Context::default();
        // The session applies the NewMessage AND the service is fed exactly once
        // through the tap channel: the app-level path must raise exactly one
        // toast, never a duplicate.
        deliver_group_notice(&mut app, &handles, 0, 10, 1, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            1,
            "one message must raise exactly one toast"
        );
    }

    #[test]
    fn filter_hide_suppresses_desktop_toast() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slot 0
        // A Global Hide matching the incoming text must suppress the toast entirely.
        let prefs = crate::telegram::privacy_prefs::PrivacyPrefs {
            desktop_notifications: true,
            filters: vec![FilterRule {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                action: FilterAction::Hide,
                enabled: true,
            }],
            ..Default::default()
        };
        app.privacy = Arc::new(prefs);
        install_recording_toasts(&mut app);
        // Propagate the filter rules to the session so the Hide verdict is computed
        // when the notice is queued.
        let session = app.sessions.get_mut(&0).unwrap();
        session.set_privacy(app.privacy.clone());
        session.set_media_prefs(app.media.clone());
        session.set_message_prefs(app.message_prefs.clone());
        session.set_language_prefs(app.language_prefs.clone());
        let ctx = egui::Context::default();
        deliver_group_notice(&mut app, &handles, 0, 10, 1, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            0,
            "a Hide verdict must suppress the desktop toast"
        );
    }

    #[test]
    fn filter_conceal_raises_placeholder_toast() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slot 0
        // A Global Conceal matching the incoming text must still raise a toast, but the
        // body is replaced with the generic "Filtered message" label.
        let prefs = crate::telegram::privacy_prefs::PrivacyPrefs {
            desktop_notifications: true,
            filters: vec![FilterRule {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                action: FilterAction::Conceal,
                enabled: true,
            }],
            ..Default::default()
        };
        app.privacy = Arc::new(prefs);
        install_recording_toasts(&mut app);
        let session = app.sessions.get_mut(&0).unwrap();
        session.set_privacy(app.privacy.clone());
        session.set_media_prefs(app.media.clone());
        session.set_message_prefs(app.message_prefs.clone());
        session.set_language_prefs(app.language_prefs.clone());
        let ctx = egui::Context::default();
        deliver_group_notice(&mut app, &handles, 0, 10, 1, false, &ctx);
        let rec = recorded_toasts(&app);
        assert_eq!(
            rec.len(),
            1,
            "a Conceal verdict must raise exactly one toast"
        );
        assert_eq!(
            rec[0].body, "Filtered message",
            "a Conceal verdict must not leak the matched text into the toast"
        );
    }

    /// A muted-by-TDLib notification settings block (`use_default_mute_for` false,
    /// `mute_for > 0`), used to simulate a chat that is muted but not account-muted.
    fn muted_chat_settings() -> ChatNotificationSettings {
        ChatNotificationSettings {
            use_default_mute_for: false,
            mute_for: 300,
            use_default_sound: true,
            sound_id: 0,
            use_default_show_preview: true,
            show_preview: true,
            use_default_mute_stories: true,
            mute_stories: false,
            use_default_story_sound: true,
            story_sound_id: 0,
            use_default_show_story_poster: true,
            show_story_poster: true,
            use_default_disable_pinned_message_notifications: true,
            disable_pinned_message_notifications: false,
            use_default_disable_mention_notifications: true,
            disable_mention_notifications: false,
        }
    }

    /// Queue a chat that TDLib reports as muted into `slot`'s session, so a notice for
    /// that chat reports `chat_muted = true` while the account stays unmuted. Also
    /// feed the chat to the background service so its cache knows the title and mute
    /// settings before any message for that chat is decided.
    fn push_muted_chat(
        app: &mut TelegramApp,
        handles: &BTreeMap<u32, super::test_client::FakeClient>,
        slot: u32,
        chat_id: i64,
    ) {
        let event = TgEvent::Chat(ChatUpdate::Full(ChatInfo {
            id: chat_id,
            title: "Project Alpha".to_string(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(100),
            kind: ChatKind::Private,
            user_id: Some(chat_id),
            supergroup_id: None,
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: Some(muted_chat_settings()),
            video_chat: None,
            is_translatable: false,
            positions: Vec::new(),
        }));
        handles[&slot].push(event.clone());
        app.sessions.get_mut(&slot).unwrap().poll();
        feed_service(app, slot, &event);
    }

    #[test]
    fn keyword_alert_bypasses_chat_mute() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slot 0
        // A global keyword alert matching the incoming text, plus desktop toasts on.
        let prefs = crate::telegram::privacy_prefs::PrivacyPrefs {
            desktop_notifications: true,
            keyword_alerts: vec![KeywordAlert {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                enabled: true,
            }],
            ..Default::default()
        };
        app.privacy = Arc::new(prefs);
        install_recording_toasts(&mut app);
        // Propagate the alert and filter rules to the session so the match/verdict is
        // computed when the notice is queued.
        let session = app.sessions.get_mut(&0).unwrap();
        session.set_privacy(app.privacy.clone());
        session.set_media_prefs(app.media.clone());
        session.set_message_prefs(app.message_prefs.clone());
        session.set_language_prefs(app.language_prefs.clone());
        let ctx = egui::Context::default();
        // The chat is TDLib-muted, so an ordinary message would not notify. A matching
        // keyword alert must bypass the chat mute (but not account mute or Hide).
        push_muted_chat(&mut app, &handles, 0, 10);
        deliver_notice(&mut app, &handles, 0, 10, false, &ctx);
        let rec = recorded_toasts(&app);
        assert_eq!(
            rec.len(),
            1,
            "a keyword alert in a muted chat must raise exactly one toast"
        );
        assert_eq!(
            rec[0].summary, "Keyword alert: Project Alpha",
            "the toast must be labelled as a keyword alert"
        );
        assert_eq!(rec[0].body, "hi");
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 0),
            1,
            "a keyword alert must badge"
        );
        // A second matching message in the same chat raises a replacing toast (same key).
        deliver_notice(&mut app, &handles, 0, 10, false, &ctx);
        let rec = recorded_toasts(&app);
        assert_eq!(rec.len(), 2);
        assert_eq!(rec[1].key, "0:10");
    }

    #[test]
    fn keyword_alert_non_matching_message_in_muted_chat_stays_silent() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slot 0
        // The alert pattern never matches the incoming "hi", so the muted chat is not
        // bypassed and no toast/badge is raised.
        let prefs = crate::telegram::privacy_prefs::PrivacyPrefs {
            desktop_notifications: true,
            keyword_alerts: vec![KeywordAlert {
                id: 1,
                scope: FilterScope::Global,
                pattern: "deploy".to_string(),
                is_regex: false,
                case_sensitive: false,
                enabled: true,
            }],
            ..Default::default()
        };
        app.privacy = Arc::new(prefs);
        install_recording_toasts(&mut app);
        let session = app.sessions.get_mut(&0).unwrap();
        session.set_privacy(app.privacy.clone());
        session.set_media_prefs(app.media.clone());
        session.set_message_prefs(app.message_prefs.clone());
        session.set_language_prefs(app.language_prefs.clone());
        let ctx = egui::Context::default();
        push_muted_chat(&mut app, &handles, 0, 10);
        deliver_notice(&mut app, &handles, 0, 10, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            0,
            "a non-matching message in a muted chat must not toast"
        );
        // Chat mute suppresses only the sound/toast, never the unread badge for an
        // incoming message (only an account mute suppresses the badge).
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 0),
            1,
            "a muted chat still badges an incoming message"
        );
    }

    #[test]
    fn keyword_alert_hide_filter_still_suppresses_toast() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slot 0
        // The message matches a keyword alert AND a Global Hide filter. The Hide verdict
        // means the alert must not bypass the mute, and the toast must be suppressed.
        let prefs = crate::telegram::privacy_prefs::PrivacyPrefs {
            desktop_notifications: true,
            keyword_alerts: vec![KeywordAlert {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                enabled: true,
            }],
            filters: vec![FilterRule {
                id: 2,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                action: FilterAction::Hide,
                enabled: true,
            }],
            ..Default::default()
        };
        app.privacy = Arc::new(prefs);
        install_recording_toasts(&mut app);
        let session = app.sessions.get_mut(&0).unwrap();
        session.set_privacy(app.privacy.clone());
        session.set_media_prefs(app.media.clone());
        session.set_message_prefs(app.message_prefs.clone());
        session.set_language_prefs(app.language_prefs.clone());
        let ctx = egui::Context::default();
        push_muted_chat(&mut app, &handles, 0, 10);
        deliver_notice(&mut app, &handles, 0, 10, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            0,
            "a Hide verdict plus a muted chat must suppress the keyword-alert toast"
        );
        // Even a Hide-verdict message badges (a muted chat suppresses only the sound
        // and toast), so the alert does not cause an extra badge beyond the incoming
        // message's own.
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 0),
            1,
            "a muted chat still badges an incoming (hidden) message"
        );
    }

    #[test]
    fn keyword_alert_does_not_bypass_account_mute() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slot 0
        // The account itself is muted, so even a matching keyword alert in an unmuted
        // chat must not notify.
        app.registry.set_notify_muted(0, true).unwrap();
        let prefs = crate::telegram::privacy_prefs::PrivacyPrefs {
            desktop_notifications: true,
            keyword_alerts: vec![KeywordAlert {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                enabled: true,
            }],
            ..Default::default()
        };
        app.privacy = Arc::new(prefs);
        install_recording_toasts(&mut app);
        let session = app.sessions.get_mut(&0).unwrap();
        session.set_privacy(app.privacy.clone());
        session.set_media_prefs(app.media.clone());
        session.set_message_prefs(app.message_prefs.clone());
        session.set_language_prefs(app.language_prefs.clone());
        let ctx = egui::Context::default();
        // A real notification group would raise a toast/badge (the chat is not
        // muted), but the account-level mute suppresses it; a keyword alert never
        // bypasses an account mute.
        deliver_group_notice(&mut app, &handles, 0, 10, 1, false, &ctx);
        assert_eq!(
            recorded_toasts(&app).len(),
            0,
            "a matching keyword alert must not bypass an account mute"
        );
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 0),
            0
        );
    }

    #[test]
    fn active_open_chat_notice_produces_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 0);
        app.sessions.get_mut(&0).unwrap().selected_chat = Some(10);
        let player = FakeSoundPlayer::default();
        let played = Arc::clone(&player.played);
        install_fake_player(&mut app, player);
        let ctx = egui::Context::default();
        ctx.input_mut(|input| input.focused = true);
        // A message in the chat that is currently open and focused is already visible:
        // no badge and no sound.
        deliver_group_notice(&mut app, &handles, 0, 10, 1, false, &ctx);
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 0),
            0,
            "open chat must not badge"
        );
        assert!(
            played.lock().unwrap().is_empty(),
            "open chat must not sound"
        );
    }

    #[test]
    fn inactive_account_notice_badges_then_clears_on_switch() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slots 0, 1
        app.registry.set_notify_muted(0, true).unwrap(); // mute the active account so it stays silent
        app.registry.set_sound(1, Some("chime")).unwrap();
        let player = FakeSoundPlayer::default();
        let played = Arc::clone(&player.played);
        install_fake_player(&mut app, player);
        let ctx = egui::Context::default();
        // An inactive account's message is not yet visible: it must badge and sound.
        deliver_group_notice(&mut app, &handles, 1, 10, 1, false, &ctx);
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 1),
            1,
            "inactive account must badge"
        );
        assert_eq!(played.lock().unwrap().as_slice(), &["chime".to_string()]);
        // Switching to that account views it, clearing its pending badge.
        app.switch_account(1);
        assert_eq!(app.registry.active(), 1);
        assert_eq!(
            crate::telegram::notify_service::pending_badge(&app.notify_shared, 1),
            0,
            "switch must clear the badge"
        );
    }

    /// A read-only snapshot that only sets the global theme (leaving account and
    /// proxy fields omitted), used by the read-only-fallback tests.
    fn theme_only_snapshot() -> settings_presets::SettingsSnapshot {
        settings_presets::SettingsSnapshot {
            version: settings_presets::SNAPSHOT_VERSION,
            theme: Some("dark".to_string()),
            ui_scale: None,
            accounts: Vec::new(),
            proxy: None,
        }
    }

    #[test]
    fn read_only_fallback_preserves_valid_multi_account_registry_on_apply() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // A valid multi-account registry already exists on disk.
        let mut real = AccountRegistry::load(root).expect("load");
        real.add_slot().expect("add slot"); // slots 0, 1
        real.save().expect("save");
        let baseline = std::fs::read(root.join("accounts.json")).unwrap();
        // A failed TDLib startup falls back to `AccountRegistry::anchored`, a
        // read-only slot-0-only registry; it must not rewrite the real file.
        let fallback = AccountRegistry::anchored(root);
        let cfg = base_config(root);
        let mut app = TelegramApp::new_for_test(fallback, BTreeMap::new(), cfg);
        let ctx = egui::Context::default();
        app.apply_settings_snapshot(&theme_only_snapshot(), &ctx);
        assert_eq!(
            app.theme,
            Theme::Dark,
            "theme must still be applied in memory"
        );
        assert_eq!(
            std::fs::read(root.join("accounts.json")).unwrap(),
            baseline,
            "read-only fallback must not overwrite accounts.json"
        );
    }

    #[test]
    fn read_only_fallback_preserves_corrupt_registry_on_apply() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let corrupt = b"{ this is not valid json\n".to_vec();
        std::fs::write(root.join("accounts.json"), &corrupt).unwrap();
        // The registry cannot be loaded -> the app falls back to the read-only anchor.
        assert!(AccountRegistry::load(root).is_err());
        let fallback = AccountRegistry::anchored(root);
        let cfg = base_config(root);
        let mut app = TelegramApp::new_for_test(fallback, BTreeMap::new(), cfg);
        let ctx = egui::Context::default();
        app.apply_settings_snapshot(&theme_only_snapshot(), &ctx);
        assert_eq!(
            std::fs::read(root.join("accounts.json")).unwrap(),
            corrupt,
            "must not rewrite or discard a corrupt registry"
        );
    }

    #[test]
    fn account_edits_persist_across_reload() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0); // slot 0
        // Edit per-account fields through the single commit path.
        app.registry.set_display_name(0, Some("Primary")).unwrap();
        app.registry.set_color(0, Some("#3366FF")).unwrap();
        app.registry.set_notify_muted(0, true).unwrap();
        app.registry.set_sound(0, Some("chime")).unwrap();
        app.commit_registry();
        // Reload from disk and confirm every edit survived.
        let reloaded = AccountRegistry::load(temp.path()).expect("reload");
        let slot = reloaded
            .slots()
            .iter()
            .find(|s| s.id == 0)
            .expect("slot 0 present");
        assert_eq!(slot.display_name.as_deref(), Some("Primary"));
        assert_eq!(slot.color.as_deref(), Some("#3366FF"));
        assert!(slot.notify_muted);
        assert_eq!(slot.sound.as_deref(), Some("chime"));
    }

    #[test]
    fn apply_partial_import_leaves_omitted_fields_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.registry.set_display_name(0, Some("Original")).unwrap();
        app.registry.set_color(0, Some("#112233")).unwrap();
        app.commit_registry();
        let ctx = egui::Context::default();
        // A partial import: only the name is set; color/theme/mute/sound are omitted.
        let snapshot = settings_presets::SettingsSnapshot {
            version: settings_presets::SNAPSHOT_VERSION,
            theme: None,
            ui_scale: None,
            accounts: vec![settings_presets::AccountLook {
                slot_id: 0,
                name: Some("Renamed".to_string()),
                color: None,
                theme: None,
                muted: None,
                sound: None,
            }],
            proxy: None,
        };
        app.apply_settings_snapshot(&snapshot, &ctx);
        assert_eq!(app.registry.display_label(0), "Renamed");
        // Omitted fields are left untouched.
        assert_eq!(app.registry.color_rgb(0), Some([0x11, 0x22, 0x33]));
    }

    #[test]
    fn apply_import_with_unknown_slot_is_skipped_without_error() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let ctx = egui::Context::default();
        // The import references a slot this install does not have.
        let snapshot = settings_presets::SettingsSnapshot {
            version: settings_presets::SNAPSHOT_VERSION,
            theme: None,
            ui_scale: None,
            accounts: vec![settings_presets::AccountLook {
                slot_id: 9,
                name: Some("Zed".to_string()),
                color: None,
                theme: None,
                muted: None,
                sound: None,
            }],
            proxy: None,
        };
        // The preview shows the unknown slot as skipped.
        let current = app.settings_snapshot();
        let changes = settings_presets::diff(&current, &snapshot);
        assert!(
            changes
                .iter()
                .any(|c| c.field.contains("account 9 (skipped)")),
            "unknown slot must be shown as skipped: {changes:?}"
        );
        // Apply neither errors nor adds a bogus slot.
        app.apply_settings_snapshot(&snapshot, &ctx);
        assert_eq!(app.registry.slots().len(), 1, "no phantom slot added");
        assert!(app.account_notice.is_none(), "no setter error expected");
    }

    #[test]
    fn silent_account_does_not_consume_sound_cooldown() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slots 0, 1
        // Slot 0 (active) is silent; slot 1 is audible.
        app.registry.set_sound(0, Some("none")).unwrap();
        app.registry.set_sound(1, Some("chime")).unwrap();
        let player = FakeSoundPlayer::default();
        let played = Arc::clone(&player.played);
        install_fake_player(&mut app, player);
        let ctx = egui::Context::default();
        // The silent notice must not reserve the global cooldown, so the audible
        // notice from the other account still plays immediately.
        deliver_group_notice(&mut app, &handles, 0, 10, 1, false, &ctx);
        deliver_group_notice(&mut app, &handles, 1, 11, 1, false, &ctx);
        assert_eq!(
            played.lock().unwrap().as_slice(),
            &["chime".to_string()],
            "the audible notice must play; the silent one must not consume the cooldown"
        );
    }

    #[test]
    fn effective_theme_prefers_override_and_never_installs_global_over_it() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // A per-account override must win over the global theme.
        app.registry
            .set_theme(0, Some("tokyo-night"), &app.theme_ids())
            .unwrap();
        app.theme = Theme::Dark;
        assert_eq!(
            app.effective_theme(),
            Theme::TokyoNight,
            "override must win"
        );
        // Installing through the single theme path does not install the global
        // theme over an active override.
        let ctx = egui::Context::default();
        app.install_theme(&ctx);
        assert_eq!(
            app.effective_theme(),
            Theme::TokyoNight,
            "global theme must not override an active override"
        );
        // Clearing the override falls back to the global theme.
        app.registry.set_theme(0, None, &app.theme_ids()).unwrap();
        assert_eq!(
            app.effective_theme(),
            Theme::Dark,
            "must fall back to global"
        );
    }

    #[test]
    fn add_account_honors_the_cap() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        assert_eq!(app.add_account().unwrap(), 1);
        assert_eq!(app.add_account().unwrap(), 2);
        // The cap is reached: a fourth account is refused.
        let err = app.add_account().unwrap_err();
        assert!(err.contains("At most"), "unexpected error: {err}");
        assert_eq!(app.registry.slots().len(), 3);
        assert_eq!(app.sessions.len(), 3);
    }

    #[test]
    fn remove_account_refuses_the_last_and_reassigns_active() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // The single remaining account (slot 0) can never be removed.
        assert!(app.remove_account(0).is_err());
        // Add a second account, then remove it: active must not dangle.
        app.add_account().unwrap();
        assert_eq!(app.registry.slots().len(), 2);
        assert_eq!(app.sessions.len(), 2);
        app.remove_account(1).unwrap();
        assert_eq!(app.registry.slots().len(), 1);
        assert_eq!(app.sessions.len(), 1);
        assert!(!app.sessions.contains_key(&1));
        assert_eq!(app.registry.active(), 0);
        // Removing the *active* account falls back to slot 0.
        app.add_account().unwrap();
        app.switch_account(1);
        assert_eq!(app.registry.active(), 1);
        app.remove_account(1).unwrap();
        assert_eq!(app.registry.active(), 0);
        assert!(!app.sessions.contains_key(&1));
    }

    #[test]
    fn logout_or_removal_clears_slot_local_state() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1); // slots 0, 1
        // Seed distinct local state for each slot.
        let mut local0 = LocalChats::default();
        local0.pin(42);
        *app.local_chats.slot_mut("0") = local0;
        app.last_opened_per_slot.insert(
            0,
            LastOpened {
                list: ChatListId::Main,
                chat_id: Some(42),
            },
        );
        app.startup_applied.insert(0);
        app.local_chats_seeded.insert(0);
        Arc::make_mut(&mut app.appearance)
            .chat_wallpapers
            .insert("0:42".to_string(), Wallpaper::Theme);

        let mut local1 = LocalChats::default();
        local1.pin(7);
        *app.local_chats.slot_mut("1") = local1;
        app.last_opened_per_slot.insert(
            1,
            LastOpened {
                list: ChatListId::Archive,
                chat_id: None,
            },
        );
        app.startup_applied.insert(1);
        app.local_chats_seeded.insert(1);
        Arc::make_mut(&mut app.appearance)
            .chat_wallpapers
            .insert("1:7".to_string(), Wallpaper::Theme);

        // Logout slot 0 (recreate). A fresh sign-in must not inherit any of slot 0's
        // local state, while slot 1's state is left completely intact.
        app.recreate_session(0);

        assert!(
            !app.local_chats.slot("0").is_some_and(|l| l.is_pinned(42)),
            "slot 0's pin must be cleared on logout"
        );
        assert!(!app.last_opened_per_slot.contains_key(&0));
        assert!(!app.startup_applied.contains(&0));
        assert!(!app.local_chats_seeded.contains(&0));
        assert!(!app.appearance.chat_wallpapers.contains_key("0:42"));
        // Slot 1 unaffected.
        assert!(app.local_chats.slot("1").is_some_and(|l| l.is_pinned(7)));
        assert!(app.last_opened_per_slot.contains_key(&1));
        assert!(app.startup_applied.contains(&1));
        assert!(app.local_chats_seeded.contains(&1));
        assert!(app.appearance.chat_wallpapers.contains_key("1:7"));

        // Removal path clears the removed slot too.
        let (mut app2, _) = test_app_with_slots(&temp, 1); // slots 0, 1
        let mut la = LocalChats::default();
        la.pin(9);
        *app2.local_chats.slot_mut("1") = la;
        app2.startup_applied.insert(1);
        app2.local_chats_seeded.insert(1);
        app2.remove_account(1).unwrap();
        assert!(!app2.local_chats.slot("1").is_some_and(|l| l.is_pinned(9)));
        assert!(!app2.startup_applied.contains(&1));
        assert!(!app2.local_chats_seeded.contains(&1));
        assert!(
            app2.registry.slots().iter().all(|s| s.id != 1),
            "the removed slot must be unregistered"
        );
    }

    #[test]
    fn removing_an_account_logs_out_then_removes_after_closed() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slots 0, 1
        // Arming + confirming sends logOut on that account only, and the slot and
        // session both stay until a Closed state arrives (never optimistic).
        app.begin_remove(1).unwrap();
        assert_eq!(app.registry.slots().len(), 2, "slot must stay until closed");
        assert!(
            app.sessions.contains_key(&1),
            "session must stay until closed"
        );
        assert!(app.removing.is_some(), "a sign-out must be in flight");
        let sent = handles.get(&1).unwrap().sent_requests();
        assert!(
            sent.iter().any(|s| s.contains("\"@type\":\"logOut\"")),
            "the removed account must receive a logOut: {sent:?}"
        );
        assert!(
            handles
                .get(&0)
                .unwrap()
                .sent_requests()
                .iter()
                .all(|s| !s.contains("\"@type\":\"logOut\"")),
            "the unrelated account must not log out"
        );
        // The account is only forgotten once the server confirms the sign-out: the
        // session first reaches LoggingOut (server accepted) and only then Closed.
        // Fail closed: a mere Closed without LoggingOut must NOT remove.
        handles
            .get(&1)
            .unwrap()
            .push(TgEvent::auth(AuthState::LoggingOut));
        handles
            .get(&1)
            .unwrap()
            .push(TgEvent::auth(AuthState::Closed));
        app.poll_accounts();
        assert_eq!(app.registry.slots().len(), 1, "closed must trigger removal");
        assert!(
            !app.sessions.contains_key(&1),
            "session dropped after closed"
        );
        assert!(app.removing.is_none(), "no sign-out left in flight");
        assert!(
            !temp.path().join("accounts/1").exists(),
            "the slot directory must be removed after logout"
        );
    }

    #[test]
    fn logging_out_slot_zero_recreates_session_and_keeps_slot() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 0); // slot 0 only
        // Log out is allowed for slot 0 (it never removes the root account).
        app.begin_logout(0).unwrap();
        assert!(app.logout.is_some(), "log-out must be in flight");
        assert_eq!(app.registry.slots().len(), 1, "slot must stay registered");
        assert!(
            app.sessions.contains_key(&0),
            "session must stay until closed"
        );
        // The server confirms the sign-out by reaching authorizationStateClosed.
        handles
            .get(&0)
            .unwrap()
            .push(TgEvent::auth(AuthState::Closed));
        app.poll_accounts();
        assert!(app.logout.is_none(), "log-out must clear after closed");
        assert!(app.removing.is_none(), "log-out must not touch removal");
        assert_eq!(app.registry.slots().len(), 1, "slot 0 is never removed");
        let recreated = app.sessions.get(&0).expect("session must be recreated");
        assert!(
            !matches!(recreated.state.auth, AuthState::Closed),
            "a fresh session must start the sign-in flow again"
        );
    }

    #[test]
    fn logging_out_slot_one_keeps_the_slot_and_clears_identity() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slots 0, 1
        app.registry.record_identity(1, 99, None).unwrap();
        app.begin_logout(1).unwrap();
        assert!(app.logout.is_some());
        handles
            .get(&1)
            .unwrap()
            .push(TgEvent::auth(AuthState::Closed));
        app.poll_accounts();
        assert!(app.logout.is_none());
        assert!(app.removing.is_none());
        assert_eq!(
            app.registry.slots().len(),
            2,
            "slot 1 must stay registered after log-out"
        );
        assert!(app.sessions.contains_key(&1), "session 1 must be recreated");
        let slot1 = app.registry.slots().iter().find(|s| s.id == 1).unwrap();
        assert_eq!(slot1.user_id, None, "recorded identity must be cleared");
    }

    #[test]
    fn remove_account_error_clears_removing() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 0);
        // Slot 0 cannot be removed (its directory is the root). A Closed session must
        // not loop forever trying to remove it.
        app.removing = Some(PendingRemove {
            slot: 0,
            started: Instant::now(),
            timeout_noted: false,
        });
        handles
            .get(&0)
            .unwrap()
            .push(TgEvent::auth(AuthState::LoggingOut));
        handles
            .get(&0)
            .unwrap()
            .push(TgEvent::auth(AuthState::Closed));
        app.poll_accounts();
        assert!(
            app.removing.is_none(),
            "a failed removal must clear the pending state"
        );
        assert!(
            app.account_notice.is_some(),
            "the error must be surfaced as a notice"
        );
    }

    #[test]
    fn logout_second_slot_is_refused_while_one_is_pending() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 2); // slots 0, 1, 2
        app.begin_logout(1).unwrap();
        assert!(app.logout.is_some());
        // A second log-out on a different slot is refused (single pending op).
        let err = app.begin_logout(2).unwrap_err();
        assert!(err.contains("in progress"), "unexpected error: {err}");
        // Re-arming the SAME slot's log-out is allowed.
        app.begin_logout(1).unwrap();
        assert_eq!(app.logout.unwrap().slot, 1);
    }

    #[test]
    fn remove_is_refused_while_logout_is_pending() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 2); // slots 0, 1, 2
        app.begin_logout(1).unwrap();
        // A removal while a log-out is pending is refused (no overlapping ops).
        let err = app.begin_remove(2).unwrap_err();
        assert!(err.contains("in progress"), "unexpected error: {err}");
        assert!(app.removing.is_none(), "no removal may start");
    }

    #[test]
    fn remove_is_refused_for_other_slot_while_one_removal_is_pending() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 2); // slots 0, 1, 2
        app.begin_remove(1).unwrap();
        assert!(app.removing.is_some());
        // Removing a DIFFERENT slot while one removal is pending is refused.
        let err = app.begin_remove(2).unwrap_err();
        assert!(err.contains("in progress"), "unexpected error: {err}");
        // Re-arming the SAME slot (a retry) stays allowed.
        app.begin_remove(1).unwrap();
        assert_eq!(app.removing.unwrap().slot, 1);
    }

    #[test]
    fn crashed_closed_keeps_the_slot_until_forced() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 1); // slots 0, 1
        app.begin_remove(1).unwrap();
        // The session reaches Closed WITHOUT ever reaching LoggingOut (a crash): fail
        // closed and keep the slot rather than deleting local data on a guess.
        handles
            .get(&1)
            .unwrap()
            .push(TgEvent::auth(AuthState::Closed));
        app.poll_accounts();
        assert_eq!(
            app.registry.slots().len(),
            2,
            "a crashed Closed must keep the slot"
        );
        assert!(app.removing.is_some(), "the sign-out must stay in flight");
        // The directory is still present (never deleted without a confirmed log-out).
        assert!(temp.path().join("accounts/1").exists());
    }

    #[test]
    fn timeout_arms_force_remove_and_still_keeps_slot() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1); // slots 0, 1
        app.begin_remove(1).unwrap();
        // Simulate the sign-out stalling: the deadline has passed but no LoggingOut.
        app.removing.as_mut().unwrap().started = Instant::now() - std::time::Duration::from_secs(6);
        app.poll_accounts();
        assert!(
            app.removing.as_ref().unwrap().timeout_noted,
            "the timeout must be noted so Force remove becomes available"
        );
        assert_eq!(
            app.registry.slots().len(),
            2,
            "the slot is kept until the user force-removes"
        );
        // The force-remove confirmation is eligible exactly after the timeout.
        assert!(app.removing.unwrap().timeout_noted);
    }

    #[test]
    fn no_live_session_keeps_slot_until_retry_or_force() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1); // slots 0, 1
        // The slot's client failed to start: no live session exists for it.
        app.sessions.remove(&1);
        app.begin_remove(1).unwrap();
        assert!(app.removing.is_some());
        app.poll_accounts();
        assert_eq!(
            app.registry.slots().len(),
            2,
            "no live session -> keep the slot (fail closed)"
        );
        assert!(app.removing.is_some());
        assert!(temp.path().join("accounts/1").exists());
    }

    /// An in-memory [`eframe::Storage`] so preference persistence can be exercised
    /// without a real eframe app directory.
    #[derive(Default)]
    struct MemStorage(HashMap<String, String>);

    impl eframe::Storage for MemStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_string(), value);
        }
        fn flush(&mut self) {}
    }

    #[test]
    fn persisted_prefs_round_trip_through_storage_keys() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // Non-default values across every preference document.
        Arc::make_mut(&mut app.appearance).font_size_pt = 18.0;
        Arc::make_mut(&mut app.appearance).bubble_tail = false;
        app.tray_prefs = TrayPrefs {
            enabled: true,
            minimize_to_tray: true,
            close_to_tray: true,
            start_minimized: false,
            unread_badge: true,
        };
        app.startup_prefs = StartupPrefs {
            open_on_start: StartupTarget::Folder(ChatListId::Archive),
            remember_last_chat: false,
        };
        app.last_opened_per_slot.insert(
            0,
            LastOpened {
                list: ChatListId::Archive,
                chat_id: Some(7),
            },
        );

        let mut storage = MemStorage::default();
        app.persist_prefs_into(&mut storage);

        // A fresh app must load exactly the same values back.
        let (mut app2, _) = test_app_with_slots(&temp, 0);
        app2.load_persisted_prefs(Some(&storage));
        assert_eq!(*app2.appearance, *app.appearance);
        assert_eq!(app2.tray_prefs, app.tray_prefs);
        assert_eq!(app2.startup_prefs, app.startup_prefs);
        assert_eq!(app2.last_opened_per_slot, app.last_opened_per_slot);
    }

    #[test]
    fn corrupt_prefs_json_fails_closed_to_defaults() {
        let temp = tempfile::tempdir().unwrap();
        // A valid local-chats file so the only notice comes from the corrupt
        // appearance document rather than the filesystem-backed store.
        std::fs::write(temp.path().join("local_chats.json"), b"{}").unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let mut storage = MemStorage::default();
        storage.set_string(TelegramApp::APPEARANCE_KEY, "not json".to_string());
        storage.set_string(TelegramApp::PRIVACY_KEY, "not json".to_string());
        storage.set_string(TelegramApp::MEDIA_KEY, "not json".to_string());
        storage.set_string(TelegramApp::TRAY_KEY, "{".to_string());
        storage.set_string(TelegramApp::STARTUP_KEY, "bogus".to_string());
        storage.set_string(TelegramApp::LAST_OPENED_KEY, "[]".to_string());
        app.load_persisted_prefs(Some(&storage));
        assert_eq!(*app.appearance, AppearancePrefs::default());
        assert_eq!(*app.privacy, PrivacyPrefs::default());
        assert_eq!(*app.media, MediaPrefs::default());
        assert_eq!(app.tray_prefs, TrayPrefs::default());
        assert_eq!(app.startup_prefs, StartupPrefs::default());
        assert!(app.last_opened_per_slot.is_empty());
        let notice = app
            .prefs_notice
            .as_deref()
            .expect("corrupt prefs must surface a notice");
        assert!(
            !notice.contains("telegram_appearance"),
            "notice must not leak a storage key: {notice}"
        );
        assert!(
            !notice.contains(temp.path().to_str().unwrap()),
            "notice must not leak a path: {notice}"
        );
    }

    #[test]
    fn apply_startup_runs_once_per_incarnation_and_reruns_on_recreate() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.startup_prefs.open_on_start = StartupTarget::Folder(ChatListId::Archive);

        // 1. Not authenticated yet: the slot is retried, never marked applied.
        app.apply_startup(Instant::now());
        assert!(
            app.startup_applied.is_empty(),
            "an unready session must not be marked applied"
        );

        // 2. Once authenticated, the startup target is resolved and applied.
        app.sessions.get_mut(&0).unwrap().state.auth = AuthState::Ready;
        app.apply_startup(Instant::now());
        assert!(app.startup_applied.contains(&0));
        assert_eq!(
            app.sessions.get(&0).unwrap().current_list(),
            ChatListId::Archive
        );

        // 3. A preference change does not re-resolve an already-applied slot.
        app.startup_prefs.open_on_start = StartupTarget::Folder(ChatListId::Main);
        app.apply_startup(Instant::now());
        assert_eq!(
            app.sessions.get(&0).unwrap().current_list(),
            ChatListId::Archive,
            "an applied slot must not be re-resolved"
        );

        // 4. A fresh incarnation (slot cleared) re-resolves to the current target.
        app.startup_applied.remove(&0);
        app.apply_startup(Instant::now());
        assert_eq!(
            app.sessions.get(&0).unwrap().current_list(),
            ChatListId::Main
        );
    }

    #[test]
    fn record_last_opened_respects_remember_last_chat() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.startup_prefs.remember_last_chat = true;
        // Startup must have resolved this slot this incarnation, and the session must
        // be authenticated, before a position is recorded (never the initial state).
        app.startup_applied.insert(0);
        app.sessions.get_mut(&0).unwrap().state.auth = AuthState::Ready;
        app.sessions.get_mut(&0).unwrap().selected_chat = Some(42);
        app.record_last_opened();
        let last = app
            .last_opened_per_slot
            .get(&0)
            .expect("remembering must record when enabled");
        assert_eq!(last.chat_id, Some(42));

        let (mut app2, _) = test_app_with_slots(&temp, 0);
        app2.startup_prefs.remember_last_chat = false;
        app2.startup_applied.insert(0);
        app2.sessions.get_mut(&0).unwrap().state.auth = AuthState::Ready;
        app2.sessions.get_mut(&0).unwrap().selected_chat = Some(99);
        app2.record_last_opened();
        assert!(
            app2.last_opened_per_slot.is_empty(),
            "remembering must not record when disabled"
        );
    }

    #[test]
    fn record_last_opened_skips_unresolved_or_unauthenticated_slot() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.startup_prefs.remember_last_chat = true;
        // Not yet authenticated: must not record even though startup never ran.
        app.sessions.get_mut(&0).unwrap().selected_chat = Some(42);
        app.record_last_opened();
        assert!(app.last_opened_per_slot.is_empty());

        // Authenticated but startup not yet applied: still not recorded (the initial
        // Main/no-chat state must never overwrite a saved position).
        let (mut app2, _) = test_app_with_slots(&temp, 0);
        app2.startup_prefs.remember_last_chat = true;
        app2.sessions.get_mut(&0).unwrap().state.auth = AuthState::Ready;
        app2.sessions.get_mut(&0).unwrap().selected_chat = Some(42);
        app2.record_last_opened();
        assert!(app2.last_opened_per_slot.is_empty());
    }

    #[test]
    fn sync_local_chats_drains_and_saves_to_session_dir() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // Seed a local pin and mark it dirty, exactly as the options menu would.
        let session = app.sessions.get_mut(&0).unwrap();
        let mut local = LocalChats::default();
        local.pin(42);
        session.set_local_chats(local);
        session.mark_local_chats_dirty();

        app.sync_local_chats();

        // The store must now hold the pin and the file must be written to disk.
        assert!(
            app.local_chats.slot("0").unwrap().is_pinned(42),
            "the drained change must reach the store"
        );
        let on_disk = std::fs::read_to_string(&app.local_chats_path).expect("written file");
        assert!(
            on_disk.contains("42"),
            "the saved file must contain the pin"
        );
    }

    #[test]
    fn corrupt_local_chats_json_loads_empty_without_path() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("local_chats.json"), b"not json").unwrap();
        let mut registry = AccountRegistry::load(temp.path()).expect("load registry");
        registry.add_slot().expect("add slot");
        let cfg = base_config(temp.path());
        let mut sessions = BTreeMap::new();
        for slot in registry.slots() {
            let client = super::test_client::FakeClient::new();
            sessions.insert(slot.id, TelegramSession::new(Box::new(client), &cfg));
        }
        let app = TelegramApp::new_for_test(registry, sessions, cfg);
        assert_eq!(
            app.local_chats.len(),
            0,
            "a corrupt file must load as an empty store"
        );
        let notice = app
            .prefs_notice
            .as_deref()
            .expect("a corrupt file must surface a notice");
        assert!(
            !notice.contains("local_chats.json"),
            "notice must not leak a path: {notice}"
        );
        assert!(
            !notice.contains(temp.path().to_str().unwrap()),
            "notice must not leak a path: {notice}"
        );
    }

    #[test]
    fn close_request_without_tray_does_not_hide_window() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.tray_prefs.close_to_tray = true;
        app.window_visible = true;
        let ctx = egui::Context::default();
        // Synthesize a window manager close request on the root viewport.
        ctx.input_mut(|i| {
            i.raw
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .events
                .push(egui::ViewportEvent::Close);
        });
        app.handle_window_commands(&ctx);
        assert!(
            app.window_visible,
            "with no tray a close must not hide the window (it quits normally)"
        );
        assert!(!app.tray_quit_requested);
    }

    #[test]
    fn disabling_the_tray_reveals_the_window() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.tray_prefs.enabled = true;
        app.window_visible = false;
        let ctx = egui::Context::default();
        app.disable_tray(&ctx);
        assert!(
            app.window_visible,
            "un-checking the tray must never leave the window hidden"
        );
        assert!(app.tray.is_none());
        assert!(
            !app.tray_attempted,
            "re-enabling the tray must retry a start"
        );
    }

    #[test]
    fn wallpaper_path_field_is_never_prefilled_from_storage() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        Arc::make_mut(&mut app.appearance).wallpaper = Wallpaper::Image {
            path: "/srv/media/photo.png".to_string(),
        };
        let mut storage = MemStorage::default();
        app.persist_prefs_into(&mut storage);

        let (mut app2, _) = test_app_with_slots(&temp, 0);
        // Simulate a stale value from a previous frame; loading must clear it so a
        // stored host path is never echoed into the picker text field.
        app2.appearance_ui.wallpaper_image_path = "stale".to_string();
        app2.load_persisted_prefs(Some(&storage));
        assert!(matches!(app2.appearance.wallpaper, Wallpaper::Image { .. }));
        assert!(
            app2.appearance_ui.wallpaper_image_path.is_empty(),
            "stored wallpaper paths must not be echoed into the text field"
        );
    }

    #[test]
    fn media_prefs_persist_and_load_round_trip_through_storage() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // Non-default media preferences across every field.
        {
            let media = Arc::make_mut(&mut app.media);
            media.autoplay_gifs = false;
            media.autoplay_videos = false;
            media.autoplay_video_stickers = false;
            media.autoplay_animated_stickers = false;
            media.autoplay_animated_emoji = false;
            media.autoplay_max_mb = 12;
            media.media_max_height = 500;
            media.sticker_size = 180;
        }
        let mut storage = MemStorage::default();
        app.persist_prefs_into(&mut storage);

        // A fresh app must load exactly the same media preferences back.
        let (mut app2, _) = test_app_with_slots(&temp, 0);
        app2.load_persisted_prefs(Some(&storage));
        assert_eq!(*app2.media, *app.media);
    }

    #[test]
    fn message_prefs_persist_and_load_round_trip_through_storage() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        Arc::make_mut(&mut app.message_prefs).time_format = TimeFormat::H12;
        let mut storage = MemStorage::default();
        app.persist_prefs_into(&mut storage);
        // A fresh app must load exactly the same message prefs back.
        let (mut app2, _) = test_app_with_slots(&temp, 0);
        app2.load_persisted_prefs(Some(&storage));
        assert_eq!(*app2.message_prefs, *app.message_prefs);
    }

    #[test]
    fn message_prefs_garbage_stored_value_falls_back_to_default() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        assert_eq!(*app.message_prefs, MessagePrefs::default());
        // A garbage value under the messages key fails closed to the default document.
        let mut storage = MemStorage::default();
        storage.set_string("telegram_messages", "not json".to_string());
        app.load_persisted_prefs(Some(&storage));
        assert_eq!(*app.message_prefs, MessagePrefs::default());
    }

    #[test]
    fn settings_rows_render_without_panicking() {
        let temp = tempfile::tempdir().unwrap();
        let (app, _) = test_app_with_slots(&temp, 0);
        // `egui::__run_test_ui` requires an `Fn` closure, so drive the app through a
        // `RefCell` instead of capturing a `&mut` (which would be `FnMut`).
        let app = std::cell::RefCell::new(app);
        egui::__run_test_ui(|ui| {
            let mut app = app.borrow_mut();
            app.appearance_rows_ui(ui);
            app.tray_rows_ui(ui);
            app.startup_rows_ui(ui);
        });
    }

    /// Run one headless frame drawing the host's Language settings rows and return every text
    /// string the frame emitted (mirrors the session test collection helper).
    fn language_rows_text(app: &mut TelegramApp) -> String {
        let ctx = egui::Context::default();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.language_rows_ui(ui));
            },
        );
        fn collect(shape: &egui::epaint::Shape, out: &mut String) {
            match shape {
                egui::epaint::Shape::Text(ts) if !ts.galley.job.text.is_empty() => {
                    out.push_str(&ts.galley.job.text);
                    out.push('\n');
                }
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = String::new();
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut out);
        }
        out
    }

    /// Settings > Language must offer the "Translate my drafts to" ComboBox alongside the
    /// existing "Translate to" picker.
    #[test]
    fn language_rows_render_draft_translate_combo() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let text = language_rows_text(&mut app);
        assert!(
            text.contains("Translate to"),
            "the message-translation target combo must render: {text}"
        );
        assert!(
            text.contains("Translate my drafts to"),
            "the draft-translation target combo must render: {text}"
        );
    }

    fn input_state(mods: egui::Modifiers, key: egui::Key) -> egui::InputState {
        let mut input = egui::InputState::default();
        input.modifiers = mods;
        input.events = vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: mods,
        }];
        input
    }

    /// The account-switch digit check must honor a rebinding: SwitchAccount1 set to
    /// `Alt+1` fires on Alt+1 (not Ctrl+1), while the untouched Ctrl+2 still fires.
    #[test]
    fn account_switch_digit_respects_rebound_binding() {
        let mut prefs = MessagePrefs::default();
        prefs.shortcut_overrides.push(ShortcutOverride {
            action: "switch_account_1".to_string(),
            binding: "Alt+1".to_string(),
        });
        prefs.sanitize();

        let alt1 =
            account_switch_digit(&prefs, &input_state(egui::Modifiers::ALT, egui::Key::Num1));
        assert_eq!(alt1, Some(1));
        let ctrl1 = account_switch_digit(
            &prefs,
            &input_state(egui::Modifiers::COMMAND, egui::Key::Num1),
        );
        assert_eq!(ctrl1, None);
        let ctrl2 = account_switch_digit(
            &prefs,
            &input_state(egui::Modifiers::COMMAND, egui::Key::Num2),
        );
        assert_eq!(ctrl2, Some(2));
    }

    /// The context-menu reorder/visibility helpers are pure host-side state mutators:
    /// moving the first row up is a no-op, moving it down swaps, and hiding then
    /// resetting restores the default order and full visibility.
    #[test]
    fn menu_item_visibility_and_reorder_helpers() {
        let mut prefs = MessagePrefs::default();

        // Hiding an item removes it from the effective (rendered) order.
        set_menu_item_visible(&mut prefs, MenuItemId::React, false);
        assert!(!message_menu::effective_order(&prefs).contains(&MenuItemId::React));

        // Moving the first row up is a no-op.
        let before = message_menu::ordered_ids(&prefs);
        reorder_menu_item(&mut prefs, 0, true);
        assert_eq!(message_menu::ordered_ids(&prefs), before);

        // Moving the first row down swaps it with the second; the rest is unchanged.
        reorder_menu_item(&mut prefs, 0, false);
        let after = message_menu::ordered_ids(&prefs);
        assert_eq!(after[0], before[1]);
        assert_eq!(after[1], before[0]);
        assert_eq!(&after[2..], &before[2..]);
        // The hidden item stays hidden through the reorder.
        assert!(!message_menu::effective_order(&prefs).contains(&MenuItemId::React));

        // Hiding then resetting (clearing the persisted list) restores the default.
        set_menu_item_visible(&mut prefs, MenuItemId::Pin, false);
        prefs.message_menu.clear();
        assert_eq!(
            message_menu::ordered_ids(&prefs),
            message_menu::default_order().to_vec()
        );
        assert_eq!(
            message_menu::effective_order(&prefs),
            message_menu::default_order().to_vec()
        );
    }

    #[test]
    fn drain_ui_requests_switches_account_and_opens_chat() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1); // slots 0, 1
        let ctx = egui::Context::default();
        assert_eq!(app.registry.active(), 0);
        crate::telegram::notify_service::push_ui_request(
            &app.notify_shared,
            crate::telegram::notify_service::UiRequest::OpenChat {
                slot: 1,
                chat_id: 777_000_123,
                focus_composer: false,
            },
        );
        app.drain_ui_requests(&ctx);
        assert_eq!(app.registry.active(), 1);
        assert_eq!(
            app.sessions.get(&1).unwrap().open_chat_id(),
            Some(777_000_123)
        );
        // The queue is drained.
        assert_eq!(
            crate::telegram::notify_service::pop_ui_request(&app.notify_shared),
            None
        );
    }

    #[test]
    fn drain_ui_requests_focuses_composer_when_requested() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let ctx = egui::Context::default();
        crate::telegram::notify_service::push_ui_request(
            &app.notify_shared,
            crate::telegram::notify_service::UiRequest::OpenChat {
                slot: 0,
                chat_id: 42,
                focus_composer: true,
            },
        );
        app.drain_ui_requests(&ctx);
        assert_eq!(app.sessions.get(&0).unwrap().open_chat_id(), Some(42));
        assert!(app.sessions.get(&0).unwrap().composer_focus_pending());
    }

    #[test]
    fn drain_ui_requests_ignores_unknown_slot() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let ctx = egui::Context::default();
        crate::telegram::notify_service::push_ui_request(
            &app.notify_shared,
            crate::telegram::notify_service::UiRequest::OpenChat {
                slot: 999,
                chat_id: 42,
                focus_composer: false,
            },
        );
        app.drain_ui_requests(&ctx);
        // No session exists for 999: the request is dropped without a panic or
        // an account switch, and the queue is drained.
        assert_eq!(app.registry.active(), 0);
        assert!(app.sessions.get(&0).unwrap().open_chat_id().is_none());
        assert_eq!(
            crate::telegram::notify_service::pop_ui_request(&app.notify_shared),
            None
        );
    }

    /// Push a full-chat update into a session through its fake client and poll,
    /// so the badge-unread count can be driven from the host test module (the
    /// session's `apply` is private; `poll` is the public ingest path).
    fn seed_chat(
        session: &mut TelegramSession,
        client: &super::test_client::FakeClient,
        id: i64,
        unread_count: i64,
        kind: ChatKind,
        settings: Option<ChatNotificationSettings>,
    ) {
        client.push(TgEvent::Chat(ChatUpdate::Full(ChatInfo {
            id,
            title: "Chat".to_string(),
            unread_count,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(1),
            positions: Vec::new(),
            kind,
            user_id: None,
            supergroup_id: None,
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: settings,
            video_chat: None,
            is_translatable: false,
        })));
        session.poll();
    }

    /// A recording [`BadgeSinks`] that never touches a launcher, D-Bus or
    /// viewport, so the change-detected publishing logic (title + launcher) can be
    /// asserted exactly. The tray is asserted separately via [`RecTray`].
    struct RecBadgeSinks {
        title: Vec<String>,
        launcher: Vec<u32>,
    }

    impl RecBadgeSinks {
        fn new() -> Self {
            Self {
                title: Vec::new(),
                launcher: Vec::new(),
            }
        }
    }

    impl BadgeSinks for RecBadgeSinks {
        fn set_title(&mut self, title: String) {
            self.title.push(title);
        }
        fn set_launcher(&mut self, count: u32) {
            self.launcher.push(count);
        }
    }

    /// A recording [`BadgeTray`] that captures every count handed to it, so the
    /// always-refresh tray path can be asserted without a live D-Bus tray.
    #[derive(Default)]
    struct RecTray {
        calls: Vec<u32>,
    }

    impl BadgeTray for RecTray {
        fn set_unread(&mut self, count: u32) {
            self.calls.push(count);
        }
    }

    #[test]
    fn unread_title_formats_zero_count_and_cap() {
        // A zero count (or disabled badge) yields the plain app name.
        assert_eq!(super::unread_title(0), "fuzzygram");
        // A non-zero count is shown in parentheses.
        assert_eq!(super::unread_title(1), "(1) fuzzygram");
        assert_eq!(super::unread_title(99), "(99) fuzzygram");
        // Anything above 99 is capped exactly like the chat-list badge.
        assert_eq!(super::unread_title(100), "(99+) fuzzygram");
        assert_eq!(super::unread_title(12345), "(99+) fuzzygram");
    }

    #[test]
    fn badge_total_sums_accounts_and_skips_muted_account() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 2); // slots 0, 1, 2
        // Slot 0: an unmuted account with a live chat that has 5 unread.
        {
            let session = app.sessions.get_mut(&0).unwrap();
            seed_chat(
                session,
                &handles[&0],
                -1001234567890,
                5,
                ChatKind::Supergroup { is_channel: false },
                None,
            );
        }
        // Slot 1: an account muted at the registry level; its chats never count.
        app.registry.set_notify_muted(1, true).unwrap();
        {
            let session = app.sessions.get_mut(&1).unwrap();
            seed_chat(
                session,
                &handles[&1],
                -1009876543210,
                7,
                ChatKind::Supergroup { is_channel: true },
                None,
            );
        }
        // Slot 2: an unmuted account with a private chat that has 3 unread.
        {
            let session = app.sessions.get_mut(&2).unwrap();
            seed_chat(session, &handles[&2], 777000123, 3, ChatKind::Private, None);
        }
        assert_eq!(app.badge_unread_total(), 5 + 3);
        // Flipping slot 1 unmuted brings its 7 unread into the total.
        app.registry.set_notify_muted(1, false).unwrap();
        assert_eq!(app.badge_unread_total(), 5 + 7 + 3);
    }

    #[test]
    fn publish_unread_badge_sends_title_only_on_change() {
        let mut last: Option<(u32, bool)> = None;
        let mut sinks = RecBadgeSinks::new();
        // First publish: the change-detected sinks (title + launcher) are hit
        // exactly once with the new value.
        assert!(super::publish_badge(&mut last, &mut sinks, 3, true));
        assert_eq!(sinks.title, vec!["(3) fuzzygram".to_string()]);
        assert_eq!(sinks.launcher, vec![3]);
        // The same (count, enabled) pair is a no-op: no change-detected sink is
        // touched again.
        assert!(!super::publish_badge(&mut last, &mut sinks, 3, true));
        assert_eq!(sinks.title.len(), 1);
        assert_eq!(sinks.launcher.len(), 1);
        // A changed count publishes once.
        assert!(super::publish_badge(&mut last, &mut sinks, 5, true));
        assert_eq!(
            sinks.title,
            vec!["(3) fuzzygram".to_string(), "(5) fuzzygram".to_string()]
        );
        assert_eq!(sinks.launcher, vec![3, 5]);
        // Toggling the badge off forces a zero count and clears each sink.
        assert!(super::publish_badge(&mut last, &mut sinks, 0, false));
        assert_eq!(sinks.title.last().unwrap(), "fuzzygram");
        assert_eq!(sinks.launcher.last(), Some(&0));
        // A repeat of (0, false) publishes nothing new.
        assert!(!super::publish_badge(&mut last, &mut sinks, 0, false));
    }

    #[test]
    fn tray_created_after_publish_receives_current_count() {
        let mut last: Option<(u32, bool)> = None;
        let mut sinks = RecBadgeSinks::new();
        let mut tray = RecTray::default();
        // First frame: the count changes, but the tray does not exist yet.
        assert!(super::publish_badge_and_tray(
            None::<&mut RecTray>,
            &mut last,
            &mut sinks,
            3,
            true,
        ));
        assert!(tray.calls.is_empty());
        // The count then stays at 3, and a tray is created on a later frame. Even
        // though the (count, enabled) pair has not changed, the new tray must
        // still receive the current count on its first frame.
        assert!(!super::publish_badge_and_tray(
            Some(&mut tray),
            &mut last,
            &mut sinks,
            3,
            true,
        ));
        assert_eq!(tray.calls, vec![3]);
        // It keeps receiving the current count on subsequent frames (the tray's
        // own dedup makes identical values cheap).
        super::publish_badge_and_tray(Some(&mut tray), &mut last, &mut sinks, 3, true);
        assert_eq!(tray.calls, vec![3, 3]);
    }

    #[test]
    fn badge_disabled_publishes_zero() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, handles) = test_app_with_slots(&temp, 0);
        // An unmuted live chat with 9 unread, so the enabled total is non-zero.
        {
            let session = app.sessions.get_mut(&0).unwrap();
            seed_chat(session, &handles[&0], 777000123, 9, ChatKind::Private, None);
        }
        assert_eq!(app.badge_unread_total(), 9);
        // With the badge disabled, publishing forces a zero count, not the real total.
        app.tray_prefs.unread_badge = false;
        let ctx = egui::Context::default();
        app.publish_unread_badge(&ctx);
        assert_eq!(app.last_badge, Some((0, false)));
        // Re-enabling restores the real count on the next publish.
        app.tray_prefs.unread_badge = true;
        app.publish_unread_badge(&ctx);
        assert_eq!(app.last_badge, Some((9, true)));
    }

    // --------------------------------------------------------- update check

    /// A GitHub-releases `latest` body for a given tag and URL, never a draft or prerelease.
    fn update_body(version: &str, url: &str) -> String {
        format!(r#"{{"tag_name":"{version}","html_url":"{url}","draft":false,"prerelease":false}}"#)
    }

    /// Run one frame of an egui app against a single (reused) context, invoking
    /// `render`; returns every text string the frame emitted.
    fn run_app_frame(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        mut render: impl FnMut(&mut TelegramApp, &egui::Context) -> String,
    ) -> String {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 800.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                render(app, ctx);
            },
        );
        collect_text(&output.shapes)
    }

    /// Like [`run_app_frame`], but with an explicit window size so tests can exercise
    /// the narrow (< 720 pt) layout.
    fn run_app_frame_sized(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        size: egui::Vec2,
        mut render: impl FnMut(&mut TelegramApp, &egui::Context) -> String,
    ) -> String {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ctx| {
                render(app, ctx);
            },
        );
        collect_text(&output.shapes)
    }

    fn collect_text(shapes: &[egui::epaint::ClippedShape]) -> String {
        fn walk(shape: &egui::epaint::Shape, out: &mut String) {
            match shape {
                egui::epaint::Shape::Text(ts) if !ts.galley.job.text.is_empty() => {
                    out.push_str(&ts.galley.job.text);
                    out.push('\n');
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = String::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    /// Spin the per-frame gate (draining any completed result and re-arming the
    /// gate) until `cond` holds, without being racy against the worker thread.
    fn wait_update(app: &mut TelegramApp, mut cond: impl FnMut(&TelegramApp) -> bool) {
        for _ in 0..600 {
            app.tick_update_check();
            if cond(app) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(cond(app), "update check did not settle");
    }

    /// Render the Settings update rows once (into a fresh context) and return their text.
    fn update_rows_text(app: &mut TelegramApp) -> String {
        let ctx = egui::Context::default();
        run_app_frame(app, &ctx, vec![], |a, ctx| {
            egui::CentralPanel::default().show(ctx, |ui| a.update_settings_rows_ui(ui));
            String::new()
        })
    }

    #[test]
    fn update_prefs_missing_defaults_enabled() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let storage = MemStorage::default();
        // No `telegram_updates` key: defaults must apply, enabled on.
        app.load_persisted_prefs(Some(&storage));
        assert!(
            app.update_prefs.enabled,
            "missing prefs must default to enabled"
        );
        assert_eq!(app.update_prefs.last_checked_unix, 0);
        assert_eq!(app.update_prefs.dismissed_version, None);
    }

    #[test]
    fn update_prefs_invalid_falls_back() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("local_chats.json"), b"{}").unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let mut storage = MemStorage::default();
        storage.set_string(TelegramApp::UPDATE_KEY, "not json".to_string());
        app.load_persisted_prefs(Some(&storage));
        assert!(
            app.update_prefs.enabled,
            "invalid update prefs must fall back to the default (enabled)"
        );
        assert_eq!(app.update_prefs.last_checked_unix, 0);
        let notice = app
            .prefs_notice
            .as_deref()
            .expect("invalid update prefs must surface a notice");
        assert!(
            notice.contains("invalid update settings"),
            "the notice must not leak a path: {notice}"
        );
    }

    #[test]
    fn update_check_runs_once_when_due() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.update_env_override = Some(String::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rc = calls.clone();
        let body = update_body(
            "v0.2.0",
            "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.2.0",
        );
        let bodyc = body.clone();
        app.update_service.set_runner(Box::new(move || {
            rc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(bodyc.clone())
        }));
        // Never checked: due now.
        assert!(check_due(
            app.update_prefs.enabled,
            app.update_prefs.last_checked_unix,
            unix_secs(),
        ));
        wait_update(&mut app, |a| a.update_result.is_some());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one check must be submitted when due"
        );
        assert!(
            app.update_prefs.last_checked_unix != 0,
            "a successful check must record the check time"
        );
        assert_eq!(
            app.update_result,
            Some(UpdateOutcome::Available {
                version: "v0.2.0".to_string(),
                url: "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.2.0".to_string(),
            })
        );
        // The recorded time must survive the save/load path.
        let mut storage = MemStorage::default();
        app.persist_prefs_into(&mut storage);
        let (mut app2, _) = test_app_with_slots(&temp, 0);
        app2.load_persisted_prefs(Some(&storage));
        assert_eq!(
            app2.update_prefs.last_checked_unix,
            app.update_prefs.last_checked_unix
        );
    }

    #[test]
    fn update_check_failure_backs_off() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.update_env_override = Some(String::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rc = calls.clone();
        app.update_service.set_runner(Box::new(move || {
            rc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("boom".to_string())
        }));
        wait_update(&mut app, |a| a.update_result.is_some());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a failure must not be retried in the same frame"
        );
        assert_eq!(app.update_result, Some(UpdateOutcome::Failed));
        assert!(
            app.update_backoff_until.is_some(),
            "a failed check must arm the 1h backoff"
        );
        assert_eq!(
            app.update_prefs.last_checked_unix, 0,
            "a failed check must not record a check time"
        );
    }

    #[test]
    fn update_notice_dismiss_hides_version() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.update_env_override = Some(String::new());
        let version = "v0.2.0".to_string();
        let url = "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.2.0".to_string();
        app.update_result = Some(UpdateOutcome::Available {
            version: version.clone(),
            url: url.clone(),
        });
        assert_eq!(app.update_prefs.dismissed_version, None);

        let ctx = egui::Context::default();
        // First render captures the Dismiss button geometry; the notice appears.
        let first = run_app_frame(&mut app, &ctx, vec![], |a, c| {
            a.update_notice_ui(c);
            String::new()
        });
        assert!(
            first.contains(&format!("Fuzzygram {version} is available")),
            "the update notice must render: {first}"
        );
        let rect = app
            .update_notice_dismiss_rect
            .expect("the Dismiss button must render");
        let pos = rect.center();
        // Click the Dismiss button across frames (pointer move, press, release).
        run_app_frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerMoved(pos)],
            |a, c| {
                a.update_notice_ui(c);
                String::new()
            },
        );
        run_app_frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            |a, c| {
                a.update_notice_ui(c);
                String::new()
            },
        );
        run_app_frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            |a, c| {
                a.update_notice_ui(c);
                String::new()
            },
        );
        assert_eq!(
            app.update_prefs.dismissed_version.as_deref(),
            Some(version.as_str()),
            "Dismiss must record the dismissed version"
        );
        // The notice must now be hidden.
        let after = run_app_frame(&mut app, &ctx, vec![], |a, c| {
            a.update_notice_ui(c);
            String::new()
        });
        assert!(
            !after.contains(&format!("Fuzzygram {version} is available")),
            "a dismissed update must hide the notice: {after}"
        );
    }

    #[test]
    fn update_check_now_button_submits() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.update_env_override = Some(String::new());
        // Just checked now: not due for the automatic daily gate.
        let now = unix_secs();
        app.update_prefs.last_checked_unix = now;
        assert!(!check_due(
            app.update_prefs.enabled,
            app.update_prefs.last_checked_unix,
            unix_secs(),
        ));

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rc = calls.clone();
        let body = update_body(
            "v0.2.0",
            "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.2.0",
        );
        let bodyc = body.clone();
        app.update_service.set_runner(Box::new(move || {
            rc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(bodyc.clone())
        }));

        // Not due, so no automatic submission on a bare frame.
        app.tick_update_check();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Render the rows to capture the "Check now" button geometry.
        let ctx = egui::Context::default();
        let _ = run_app_frame(&mut app, &ctx, vec![], |a, c| {
            egui::CentralPanel::default().show(c, |ui| a.update_settings_rows_ui(ui));
            String::new()
        });
        let rect = app
            .update_check_now_rect
            .expect("the Check now button must render");
        let pos = rect.center();
        // Click "Check now": it must submit even though the daily gate is not due.
        run_app_frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerMoved(pos)],
            |a, c| {
                egui::CentralPanel::default().show(c, |ui| a.update_settings_rows_ui(ui));
                String::new()
            },
        );
        run_app_frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            |a, c| {
                egui::CentralPanel::default().show(c, |ui| a.update_settings_rows_ui(ui));
                String::new()
            },
        );
        run_app_frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            |a, c| {
                egui::CentralPanel::default().show(c, |ui| a.update_settings_rows_ui(ui));
                String::new()
            },
        );
        wait_update(&mut app, |a| a.update_result.is_some());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Check now must submit even when the daily gate is not due"
        );
        assert!(matches!(
            app.update_result,
            Some(UpdateOutcome::Available { .. })
        ));
    }

    #[test]
    fn update_rows_hidden_when_disabled_by_env() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        // Disabled by an injected env value: the rows must not render.
        app.update_env_override = Some("1".to_string());
        let text = update_rows_text(&mut app);
        assert!(
            !text.contains("Check for updates automatically"),
            "rows must be hidden when env disables the check: {text}"
        );
        // And the pure predicate rejects the value / accepts empty/unset.
        assert!(env_check_disabled(Some("1")));
        assert!(!env_check_disabled(Some("")));
        assert!(!env_check_disabled(None));
    }

    #[test]
    fn update_rows_render_when_enabled() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.update_env_override = Some(String::new());
        let text = update_rows_text(&mut app);
        assert!(
            text.contains("Check for updates automatically"),
            "rows must render when the check is enabled: {text}"
        );
    }

    /// Run one frame of the production `settings_ui` at `size` and return its probe.
    fn settings_frame(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> SettingsLayoutProbe {
        app.settings_layout = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ctx| app.settings_ui(ctx),
        );
        app.settings_layout
            .take()
            .expect("settings_ui must render and report its layout via the test hook")
    }

    /// Open the settings modal at `size` and let the modal area settle.
    fn settled_settings(
        size: egui::Vec2,
    ) -> (
        tempfile::TempDir,
        TelegramApp,
        egui::Context,
        SettingsLayoutProbe,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.settings_open = true;
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::light());
        ctx.all_styles_mut(|styles| styles.spacing.item_spacing = egui::vec2(8.0, 8.0));
        for _ in 0..3 {
            let _ = settings_frame(&mut app, &ctx, size, vec![]);
        }
        let probe = settings_frame(&mut app, &ctx, size, vec![]);
        (temp, app, ctx, probe)
    }

    /// Shared checks: the dialog keeps clear of the window, header/body/footer stack
    /// in order, and the body ScrollArea is a real, overflowing viewport inside the
    /// body area.
    fn assert_settings_frame_fits(p: &SettingsLayoutProbe) {
        let allowed = p.screen.shrink(SETTINGS_EDGE - 0.5);
        assert!(
            allowed.contains_rect(p.modal),
            "modal {:?} must keep {SETTINGS_EDGE} pt clear of the window {:?}",
            p.modal,
            p.screen
        );
        assert!(
            p.modal.contains_rect(p.body_area),
            "body area inside the modal"
        );
        assert!(p.modal.contains_rect(p.done), "Done inside the modal");
        assert!(
            p.done.top() >= p.body_area.bottom(),
            "Done sits below the body"
        );
        let body = &p.body_scroll;
        assert!(
            p.body_area.expand(0.5).contains_rect(body.inner_rect),
            "body viewport {:?} must stay inside the body area {:?}",
            body.inner_rect,
            p.body_area
        );
        assert!(
            body.inner_rect.height() > 150.0,
            "body viewport must have real height, got {:?}",
            body.inner_rect
        );
        assert!(
            body.content_size.y > body.inner_rect.height(),
            "default rows {:?} must overflow the viewport {:?}",
            body.content_size,
            body.inner_rect
        );
    }

    /// Wheel over the body moves only the body's offset.
    fn assert_wheel_scrolls_body_only(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        size: egui::Vec2,
        before: &SettingsLayoutProbe,
    ) {
        let pointer = before.body_scroll.inner_rect.center();
        let nav_before = before.nav_scroll.as_ref().map(|n| n.state.offset);
        assert_eq!(
            before.body_scroll.state.offset.y, 0.0,
            "body starts at the top"
        );
        let _ = settings_frame(
            app,
            ctx,
            size,
            vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -240.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let mut after = settings_frame(app, ctx, size, vec![egui::Event::PointerMoved(pointer)]);
        for _ in 0..20 {
            after = settings_frame(app, ctx, size, vec![egui::Event::PointerMoved(pointer)]);
        }
        assert!(
            after.body_scroll.state.offset.y > 1.0,
            "wheel over the body must scroll it, offset {:?}",
            after.body_scroll.state.offset
        );
        assert_eq!(
            after.nav_scroll.as_ref().map(|n| n.state.offset),
            nav_before,
            "wheel over the body must not scroll the sidebar"
        );
        assert_eq!(
            after.body_scroll.inner_rect, before.body_scroll.inner_rect,
            "scrolling must not move the body viewport"
        );
        if let (Some(a), Some(b)) = (&after.nav_column, &before.nav_column) {
            assert_eq!(a, b, "scrolling must not move the sidebar");
        }
    }

    /// Desktop (900x500): two disjoint, top-aligned columns separated by a gutter;
    /// the search is pinned above a vertical section list; the content column is
    /// generously wide and scrolls on its own.
    #[test]
    fn settings_modal_desktop_layout_has_sidebar_and_wide_body() {
        let size = egui::vec2(900.0, 500.0);
        let (_temp, mut app, ctx, p) = settled_settings(size);
        assert!(!p.compact, "900 pt must use the two-column layout");
        assert_settings_frame_fits(&p);
        assert_eq!(
            app.settings_nav,
            SettingsNav::new(),
            "default: no query, All"
        );

        let nav = p.nav_column.expect("wide layout has a sidebar column");
        let content = p.content_column;
        assert!(
            (SETTINGS_NAV_MIN_W..=SETTINGS_NAV_MAX_W).contains(&nav.width()),
            "sidebar width {} out of bounds",
            nav.width()
        );
        assert!(
            content.width() >= SETTINGS_CONTENT_MIN_W,
            "content column {} too narrow",
            content.width()
        );
        assert!(
            nav.right() + SETTINGS_GUTTER <= content.left() + 0.5,
            "columns must be disjoint with a gutter: {nav:?} {content:?}"
        );
        assert_eq!(nav.top(), content.top(), "columns are top-aligned");
        assert_eq!(nav.top(), p.body_area.top());

        // Search pinned at the top of the sidebar, filling it, never past it.
        assert!(
            nav.expand(0.5).contains_rect(p.search),
            "search {:?} spills",
            p.search
        );
        assert!(
            (p.search.top() - nav.top()).abs() < 1.0,
            "search is top-aligned"
        );
        assert!(
            p.search.width() > nav.width() - 2.0,
            "search fills the sidebar"
        );

        // Section rows: All + every section, stacked vertically, left-aligned.
        assert_eq!(p.nav_rows.len(), SettingsSection::ALL.len() + 1);
        let nav_scroll = p.nav_scroll.as_ref().expect("sidebar ScrollArea");
        assert!(nav_scroll.inner_rect.top() >= p.search.bottom());
        let mut prev = p.search.bottom();
        for row in &p.nav_rows {
            assert!(row.top() >= prev - 0.5, "rows stack vertically: {row:?}");
            assert!(
                row.left() >= nav.left() - 0.5 && row.right() <= nav.right() + 0.5,
                "row {row:?} must stay inside the sidebar {nav:?}"
            );
            assert!((row.left() - nav.left()).abs() < 1.0, "rows left-aligned");
            prev = row.bottom();
        }

        // Body: top-aligned in the content column, full width and height.
        let body = &p.body_scroll;
        assert!(content.expand(0.5).contains_rect(body.inner_rect));
        assert!((body.inner_rect.top() - content.top()).abs() < 1.0);
        assert!((body.inner_rect.left() - content.left()).abs() < 1.0);
        assert!(
            body.inner_rect.width() >= SETTINGS_CONTENT_MIN_W - 20.0,
            "body viewport {:?} must be generously wide",
            body.inner_rect
        );
        assert!((body.inner_rect.height() - content.height()).abs() < 1.0);
        assert_ne!(nav_scroll.id, body.id, "nav and body scroll ids differ");

        assert_wheel_scrolls_body_only(&mut app, &ctx, size, &p);
    }

    /// Compact (600x420): one column with search and a section picker above the
    /// body, no sidebar, and the body fully below the controls.
    #[test]
    fn settings_modal_compact_layout_stacks_controls_above_body() {
        let size = egui::vec2(600.0, 420.0);
        let (_temp, mut app, ctx, p) = settled_settings(size);
        assert!(p.compact, "600 pt must use the compact layout");
        assert_settings_frame_fits(&p);
        assert!(p.nav_column.is_none() && p.nav_scroll.is_none());
        assert!(
            p.nav_rows.is_empty(),
            "no row of section tabs in compact mode"
        );
        assert_eq!(
            app.settings_nav,
            SettingsNav::new(),
            "default: no query, All"
        );

        let area = p.body_area;
        let picker = p.picker.expect("compact layout has a section picker");
        assert!(
            area.expand(0.5).contains_rect(p.search),
            "search {:?} spills",
            p.search
        );
        assert!(
            area.expand(0.5).contains_rect(picker),
            "picker {picker:?} spills"
        );
        assert!(
            (p.search.top() - area.top()).abs() < 1.0,
            "search is top-aligned"
        );
        assert!(
            p.search.width() > area.width() - 2.0,
            "search fills the column"
        );
        assert!(picker.top() >= p.search.bottom(), "picker below the search");
        assert!(
            (picker.left() - area.left()).abs() < 1.0,
            "picker left-aligned"
        );

        let body = &p.body_scroll;
        assert!(
            body.inner_rect.top() >= picker.bottom(),
            "body {:?} must sit fully below the controls {picker:?}",
            body.inner_rect
        );
        assert!(
            body.inner_rect.width() > area.width() * 0.9,
            "body {:?} must use the column width {:?}",
            body.inner_rect,
            area
        );

        assert_wheel_scrolls_body_only(&mut app, &ctx, size, &p);
    }

    /// Render the settings modal at `size` with `section` selected, wheel-scrolling
    /// the body until the row widget `name` is fully inside the body viewport, and
    /// return the frame's probe with that widget's rect and paint clip.
    fn settings_row_in_view(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        size: egui::Vec2,
        section: SettingsSection,
        name: &str,
    ) -> (SettingsLayoutProbe, egui::Rect, egui::Rect) {
        app.settings_nav.selected_section = Some(section);
        let find = |app: &TelegramApp| {
            app.settings_row_rects
                .iter()
                .find(|(n, _, _)| *n == name)
                .map(|(_, rect, clip)| (*rect, *clip))
                .unwrap_or_else(|| panic!("settings row {name} was not rendered"))
        };
        for _ in 0..3 {
            let probe = settings_frame(app, ctx, size, vec![]);
            let body = probe.body_scroll.inner_rect;
            let (rect, clip) = find(app);
            if rect.top() >= body.top() && rect.bottom() <= body.bottom() {
                return (probe, rect, clip);
            }
            // Scroll the body (its real persisted ScrollArea state) so the row is
            // centred in the viewport.
            let mut state = probe.body_scroll.state;
            state.offset.y = (state.offset.y + rect.center().y - body.center().y).max(0.0);
            state.store(ctx, probe.body_scroll.id);
        }
        panic!("settings row {name} never scrolled into the body viewport");
    }

    /// A phone-narrow compact settings modal keeps the custom-wallpaper and the
    /// export rows inside the body column: each path field fits the column and every
    /// action button wraps underneath it, fully inside the body viewport and its
    /// paint clip, and stays clickable with its original feedback.
    #[test]
    fn settings_compact_wallpaper_and_export_actions_fit_the_body_column() {
        let size = egui::vec2(360.0, 640.0);
        let (_temp, mut app, ctx, p) = settled_settings(size);
        assert!(p.compact, "360 pt must use the compact layout");
        assert_settings_frame_fits(&p);
        // A stored image wallpaper also shows the Remove image action.
        Arc::make_mut(&mut app.appearance).wallpaper = Wallpaper::Image {
            path: "/nonexistent/fuzzygram-test-wallpaper.png".to_string(),
        };
        let rows = [
            (SettingsSection::Appearance, "wallpaper_path"),
            (SettingsSection::Appearance, "wallpaper_apply"),
            (SettingsSection::Appearance, "wallpaper_remove"),
            (SettingsSection::Advanced, "export_path"),
            (SettingsSection::Advanced, "export_copy"),
            (SettingsSection::Advanced, "export_save"),
        ];
        for (section, name) in rows {
            let (probe, rect, clip) = settings_row_in_view(&mut app, &ctx, size, section, name);
            let body = probe.body_scroll.inner_rect;
            assert!(rect.width() > 0.0, "{name} has a real width: {rect:?}");
            assert!(
                body.expand(0.5).contains_rect(rect),
                "{name} {rect:?} must stay inside the body viewport {body:?}"
            );
            assert!(
                clip.expand(0.5).contains_rect(rect),
                "{name} {rect:?} must not be clipped by {clip:?}"
            );
            assert!(
                probe.content_column.expand(0.5).contains_rect(clip),
                "{name} clip {clip:?} must lie in the body column {:?}",
                probe.content_column
            );
        }
        // The action buttons sit under their field, not beside it.
        let rect_of = |app: &TelegramApp, name: &str| {
            app.settings_row_rects
                .iter()
                .find(|(n, _, _)| *n == name)
                .map(|(_, rect, _)| *rect)
                .unwrap()
        };
        let (_, apply, _) = settings_row_in_view(
            &mut app,
            &ctx,
            size,
            SettingsSection::Appearance,
            "wallpaper_apply",
        );
        let field = rect_of(&app, "wallpaper_path");
        assert!(apply.top() >= field.bottom(), "Apply wraps under the field");
        // Apply stays actionable: an empty path reports the path-free error and keeps
        // the stored wallpaper.
        app.appearance_ui.wallpaper_image_path.clear();
        let pos = apply.center();
        for pressed in [true, false] {
            let _ = settings_frame(
                &mut app,
                &ctx,
                size,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(
            app.appearance_ui.wallpaper_image_error.as_deref(),
            Some("wallpaper image is not found")
        );
        assert!(matches!(app.appearance.wallpaper, Wallpaper::Image { .. }));
        let (_, save, _) = settings_row_in_view(
            &mut app,
            &ctx,
            size,
            SettingsSection::Advanced,
            "export_save",
        );
        let field = rect_of(&app, "export_path");
        assert!(
            save.top() >= field.bottom(),
            "Save to file wraps under the field"
        );
    }

    // ------------------------------------------------ account avatar button

    /// Make slot 0 ready (authenticated, identified) and give it several folders so
    /// the rail is drawn; the other slots stay unauthenticated.
    fn make_ready_many_folders(app: &mut TelegramApp) {
        let session = app.sessions.get_mut(&0).unwrap();
        session.state.auth = AuthState::Ready;
        session.set_test_self_id(777_000_123);
        session.set_test_folders(FolderSet {
            folders: (1..=8)
                .map(|i| ChatFolder {
                    id: i,
                    title: format!("Folder {i}"),
                    icon_name: None,
                    color_id: 0,
                })
                .collect(),
            main_position: 0,
            tags_enabled: false,
        });
    }

    /// Run one full `update` frame at the default 1000x800 size.
    fn run_update_frame(app: &mut TelegramApp, ctx: &egui::Context) -> String {
        let mut frame = eframe::Frame::_new_kittest();
        run_app_frame(app, ctx, vec![], |a, c| {
            a.update(c, &mut frame);
            String::new()
        })
    }

    /// Run one full `update` frame at a custom window size.
    fn run_update_frame_sized(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        size: egui::Vec2,
    ) -> String {
        let mut frame = eframe::Frame::_new_kittest();
        run_app_frame_sized(app, ctx, vec![], size, |a, c| {
            a.update(c, &mut frame);
            String::new()
        })
    }

    /// Run one full `update` frame (1000x800) injecting pointer events.
    fn run_update_frame_events(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> String {
        let mut frame = eframe::Frame::_new_kittest();
        run_app_frame(app, ctx, events, |a, c| {
            a.update(c, &mut frame);
            String::new()
        })
    }

    #[test]
    fn toolbar_no_longer_renders_fuzzygram_title() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let ctx = egui::Context::default();
        let text = run_update_frame(&mut app, &ctx);
        assert!(
            !text.contains("Fuzzygram\n"),
            "the toolbar must not render a standalone Fuzzygram title: {text}"
        );
    }

    #[test]
    fn account_avatar_is_centered_and_pinned_in_rail_when_ready() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1);
        make_ready_many_folders(&mut app);
        let ctx = egui::Context::default();
        run_update_frame(&mut app, &ctx);

        let avatar = app.last_account_avatar_rect.expect("avatar button rect");
        assert!(
            app.last_account_avatar_in_rail,
            "a ready wide window must pin the avatar to the rail"
        );
        let rail = app.last_rail_inner_rect.expect("rail inner rect");
        let avatar_center = avatar.center();
        assert!(
            rail.contains_rect(avatar),
            "avatar {avatar:?} must sit inside the rail panel {rail:?}"
        );
        assert!(
            (avatar_center.x - rail.center().x).abs() <= 1.0,
            "avatar must be horizontally centered: center {avatar_center:?} vs rail {}",
            rail.center()
        );
        assert!(
            (rail.bottom() - avatar.bottom()).abs() <= 10.0,
            "avatar must be pinned near the rail bottom: avatar {:.1} vs rail {:.1}",
            avatar.bottom(),
            rail.bottom()
        );
    }

    #[test]
    fn account_avatar_moves_to_toolbar_when_narrow() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        make_ready_many_folders(&mut app);
        let ctx = egui::Context::default();
        run_update_frame_sized(&mut app, &ctx, egui::vec2(600.0, 800.0));
        assert!(app.last_account_avatar_rect.is_some());
        assert!(
            !app.last_account_avatar_in_rail,
            "a narrow window draws the avatar in the toolbar, not the rail"
        );
    }

    #[test]
    fn account_avatar_moves_to_toolbar_when_not_ready() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let ctx = egui::Context::default();
        run_update_frame(&mut app, &ctx);
        assert!(app.last_account_avatar_rect.is_some());
        assert!(
            !app.last_account_avatar_in_rail,
            "a not-ready account draws the avatar in the toolbar, not the rail"
        );
    }

    #[test]
    fn account_menu_entries_are_exact() {
        let temp = tempfile::tempdir().unwrap();
        // Two slots: under the hard cap, so "Add account" is offered.
        let (app, _) = test_app_with_slots(&temp, 1);
        assert_eq!(
            app.account_menu_entries(),
            vec![
                AccountMenuEntry::Switch(0),
                AccountMenuEntry::Switch(1),
                AccountMenuEntry::AddAccount,
                AccountMenuEntry::Settings,
            ]
        );
        // Three slots: at the cap, so "Add account" is hidden.
        let (app, _) = test_app_with_slots(&temp, 2);
        assert_eq!(
            app.account_menu_entries(),
            vec![
                AccountMenuEntry::Switch(0),
                AccountMenuEntry::Switch(1),
                AccountMenuEntry::Switch(2),
                AccountMenuEntry::Settings,
            ]
        );
    }

    #[test]
    fn account_menu_dispatch_switches_adds_and_opens_settings() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1);
        let ctx = egui::Context::default();
        assert_eq!(app.registry.active(), 0);
        app.account_menu_dispatch(AccountMenuEntry::Switch(1), &ctx);
        assert_eq!(app.registry.active(), 1);
        // Switching to the already-active account is a no-op.
        app.account_menu_dispatch(AccountMenuEntry::Switch(1), &ctx);
        assert_eq!(app.registry.active(), 1);
        // Settings opens the modal.
        app.account_menu_dispatch(AccountMenuEntry::Settings, &ctx);
        assert!(app.settings_open);
        // Add account (under the cap) registers a new slot.
        let before = app.registry.slots().len();
        app.account_menu_dispatch(AccountMenuEntry::AddAccount, &ctx);
        assert_eq!(app.registry.slots().len(), before + 1);
    }

    #[test]
    fn account_avatar_menu_opens_and_lists_entries() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1);
        make_ready_many_folders(&mut app);
        let ctx = egui::Context::default();
        run_update_frame(&mut app, &ctx);
        let rect = app.last_account_avatar_rect.expect("avatar button rect");
        let pos = rect.center();
        // Click the avatar in the rail to toggle its popup open.
        run_update_frame_events(&mut app, &ctx, vec![egui::Event::PointerMoved(pos)]);
        run_update_frame_events(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let release = run_update_frame_events(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        // Give the popup one more frame to settle before inspecting its text.
        let settle = run_update_frame_events(&mut app, &ctx, vec![]);
        let text = format!("{release}\n{settle}");
        assert!(
            text.contains("Add account"),
            "the popup must offer Add account: {text}"
        );
        assert!(
            text.contains("Settings"),
            "the popup must offer Settings: {text}"
        );
        assert!(
            text.contains("Account 1"),
            "the popup must list every account: {text}"
        );
    }

    #[test]
    fn add_account_notice_renders_in_toolbar() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        let ctx = egui::Context::default();
        app.account_menu_dispatch(AccountMenuEntry::AddAccount, &ctx);
        assert!(app.account_notice.is_some(), "add must set a notice");
        let text = run_update_frame(&mut app, &ctx);
        assert!(
            text.contains("Added account"),
            "the toolbar must render the add-account notice: {text}"
        );
    }

    #[test]
    fn account_remove_button_renders_only_when_removable() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1); // slots 0 and 1
        let ctx = egui::Context::default();
        app.settings_open = true;
        app.settings_nav.selected_section = Some(SettingsSection::Accounts);
        // Active slot is the root (0): removal is not offered.
        run_update_frame(&mut app, &ctx);
        assert!(
            app.last_account_remove_rect.is_none(),
            "the root account in a multi-account window must not offer removal"
        );
        // Switch to a non-root slot: removal becomes available.
        app.account_menu_dispatch(AccountMenuEntry::Switch(1), &ctx);
        run_update_frame(&mut app, &ctx);
        assert!(
            app.last_account_remove_rect.is_some(),
            "a non-root slot in a multi-account window must offer removal"
        );
    }

    #[test]
    fn account_remove_button_click_arms_removal() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 1); // slots 0 and 1
        let ctx = egui::Context::default();
        app.settings_nav.selected_section = Some(SettingsSection::Accounts);
        app.account_menu_dispatch(AccountMenuEntry::Switch(1), &ctx);
        // Render only the Accounts rows in a plain central panel so the button is on
        // screen and its rect can be targeted by a synthetic pointer click.
        fn render_accounts(app: &mut TelegramApp, ctx: &egui::Context, events: Vec<egui::Event>) {
            run_app_frame(app, ctx, events, |a, c| {
                egui::CentralPanel::default().show(c, |ui| a.accounts_rows_ui(ui, &[]));
                String::new()
            });
        }
        render_accounts(&mut app, &ctx, vec![]);
        let rect = app
            .last_account_remove_rect
            .expect("the remove button must be on screen");
        let pos = rect.center();
        render_accounts(&mut app, &ctx, vec![egui::Event::PointerMoved(pos)]);
        render_accounts(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        render_accounts(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(
            app.remove_arm,
            Some(1),
            "clicking Remove this account must arm removal for the active slot"
        );
    }

    // ------------------------------------------------ chat header / layout

    /// Make slot 0 ready and open one visible group chat titled `title`, with a
    /// healthy connection so no transient status notice is due.
    fn ready_app_with_open_chat(
        temp: &tempfile::TempDir,
        title: &str,
    ) -> (TelegramApp, BTreeMap<u32, super::test_client::FakeClient>) {
        let (mut app, handles) = test_app_with_slots(temp, 0);
        make_ready_many_folders(&mut app);
        let client = handles.get(&0).unwrap().clone();
        let session = app.sessions.get_mut(&0).unwrap();
        seed_chat(session, &client, 5, 0, ChatKind::BasicGroup, None);
        client.push(TgEvent::Chat(ChatUpdate::Title {
            chat_id: 5,
            title: title.to_string(),
        }));
        session.poll();
        session.state.connection = crate::telegram::model::ConnectionState::Ready;
        // Let the once-per-incarnation startup resolution run first so it does not
        // reset the selection made below.
        run_update_frame(&mut app, &egui::Context::default());
        let session = app.sessions.get_mut(&0).unwrap();
        session.open_chat(5);
        assert_eq!(session.selected_chat, Some(5), "the chat is open");
        (app, handles)
    }

    /// Run one full `update` frame at `size` with `events`, returning its text.
    fn update_frame_at(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> String {
        let mut frame = eframe::Frame::_new_kittest();
        run_app_frame_sized(app, ctx, events, size, |a, c| {
            a.update(c, &mut frame);
            String::new()
        })
    }

    /// Click `pos` across three full frames (move, press, release) at `size`.
    fn click_update_at(
        app: &mut TelegramApp,
        ctx: &egui::Context,
        size: egui::Vec2,
        pos: egui::Pos2,
    ) -> String {
        update_frame_at(app, ctx, size, vec![egui::Event::PointerMoved(pos)]);
        update_frame_at(
            app,
            ctx,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        update_frame_at(
            app,
            ctx,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        )
    }

    /// The central panel's inner margin: `last_central_rect` is its inner rect.
    const CENTRAL_MARGIN: f32 = 8.0;

    /// The removed global status strip leaves no panel behind.
    fn assert_no_status_strip(ctx: &egui::Context, text: &str) {
        assert!(
            egui::containers::panel::PanelState::load(ctx, egui::Id::new("tg_status")).is_none(),
            "the global tg_status strip must be gone"
        );
        for permanent in [
            "Telegram: Connected",
            "Connected \u{b7}",
            "Local DB encrypted",
        ] {
            assert!(
                !text.contains(permanent),
                "no permanent status text {permanent:?}: {text}"
            );
        }
    }

    /// The selected chat's header (its title) stays visible with the media drawer
    /// open on both sides of the 720 and 900 pt boundaries: below 900 the drawer
    /// replaces only the chat body (no drawer side panel), from 900 it is a side
    /// panel next to the body. The rail (with the avatar) appears from 720 on, and
    /// the narrow layout carries Back in the chat header.
    #[test]
    fn chat_header_stays_with_drawer_across_720_and_900_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _handles) = ready_app_with_open_chat(&temp, "Header Title");
        app.sessions.get_mut(&0).unwrap().drawer.open = true;
        for (width, wide, side_drawer) in [
            (719.0, false, false),
            (720.0, true, false),
            (899.0, true, false),
            (900.0, true, true),
        ] {
            let size = egui::vec2(width, 800.0);
            let ctx = egui::Context::default();
            let mut text = String::new();
            for _ in 0..3 {
                app.last_account_avatar_rect = None;
                app.last_central_rect = None;
                app.sessions.get_mut(&0).unwrap().test_clear_header_rects();
                text = update_frame_at(&mut app, &ctx, size, vec![]);
            }
            assert!(
                text.contains("Header Title"),
                "{width}: the chat header title must stay visible: {text}"
            );
            let session = app.sessions.get(&0).unwrap();
            assert!(session.drawer_open(), "{width}: drawer stays open");
            let (info, back, toggle) = session.test_header_rects();
            assert!(info.is_some(), "{width}: the Info control is painted");
            assert!(toggle.is_some(), "{width}: the drawer toggle is reachable");
            assert_eq!(back.is_some(), !wide, "{width}: Back only when narrow");
            let central = app.last_central_rect.expect("central panel drawn");
            if side_drawer {
                assert!(
                    central.right() < width - 150.0,
                    "{width}: a drawer side panel sits right of the chat {central:?}"
                );
                assert!(
                    text.contains("Text posting is unavailable in this chat."),
                    "{width}: the chat body stays beside the drawer: {text}"
                );
            } else {
                assert!(
                    (central.right() + CENTRAL_MARGIN - width).abs() <= 1.0,
                    "{width}: no drawer side panel below 900 {central:?}"
                );
                assert!(
                    !text.contains("Text posting is unavailable in this chat."),
                    "{width}: the compact drawer replaces the body: {text}"
                );
            }
            if wide {
                assert!(
                    app.last_account_avatar_rect.is_some() && app.last_account_avatar_in_rail,
                    "{width}: the avatar is pinned to the rail"
                );
            } else {
                assert!(
                    app.last_account_avatar_rect.is_none(),
                    "{width}: no avatar strip above an open narrow chat"
                );
            }
            assert_no_status_strip(&ctx, &text);
        }
    }

    /// Compact drawer (800 pt): the header toggle closes it through the session
    /// cleanup and the chat body returns; narrow (600 pt): Back in the chat header
    /// closes the chat and the list's local controls show the account avatar.
    #[test]
    fn compact_drawer_closes_and_narrow_back_reaches_avatar() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _handles) = ready_app_with_open_chat(&temp, "Header Title");
        app.sessions.get_mut(&0).unwrap().drawer.open = true;
        let size = egui::vec2(800.0, 700.0);
        let ctx = egui::Context::default();
        for _ in 0..3 {
            update_frame_at(&mut app, &ctx, size, vec![]);
        }
        let (_, _, toggle) = app.sessions.get(&0).unwrap().test_header_rects();
        let toggle = toggle.expect("drawer toggle painted in the chat header");
        click_update_at(&mut app, &ctx, size, toggle.center());
        assert!(!app.sessions.get(&0).unwrap().drawer_open(), "closed");
        let text = update_frame_at(&mut app, &ctx, size, vec![]);
        assert!(text.contains("Header Title"), "{text}");
        assert!(
            text.contains("Text posting is unavailable in this chat."),
            "the body is back: {text}"
        );

        let size = egui::vec2(600.0, 700.0);
        let ctx = egui::Context::default();
        for _ in 0..3 {
            update_frame_at(&mut app, &ctx, size, vec![]);
        }
        let (_, back, _) = app.sessions.get(&0).unwrap().test_header_rects();
        let back = back.expect("narrow Back painted in the chat header");
        click_update_at(&mut app, &ctx, size, back.center());
        assert_eq!(app.sessions.get(&0).unwrap().selected_chat, None);
        app.last_account_avatar_rect = None;
        let text = update_frame_at(&mut app, &ctx, size, vec![]);
        assert!(
            app.last_account_avatar_rect.is_some() && !app.last_account_avatar_in_rail,
            "the narrow list controls carry the avatar"
        );
        assert!(
            app.sessions
                .get(&0)
                .unwrap()
                .test_header_rects()
                .2
                .is_some(),
            "the no-chat drawer toggle stays in the local controls"
        );
        assert_no_status_strip(&ctx, &text);
    }

    /// Not ready and no session: the avatar (the account menu with Settings) stays
    /// reachable in the local auth / error controls, never in a top strip.
    #[test]
    fn account_avatar_reachable_when_not_ready_or_without_session() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        for size in [egui::vec2(1000.0, 800.0), egui::vec2(600.0, 800.0)] {
            let ctx = egui::Context::default();
            app.last_account_avatar_rect = None;
            let text = update_frame_at(&mut app, &ctx, size, vec![]);
            assert!(app.last_account_avatar_rect.is_some(), "not ready {size:?}");
            assert!(!app.last_account_avatar_in_rail);
            assert_no_status_strip(&ctx, &text);
        }
        app.sessions.remove(&0);
        for size in [egui::vec2(1000.0, 800.0), egui::vec2(600.0, 800.0)] {
            let ctx = egui::Context::default();
            app.last_account_avatar_rect = None;
            let text = update_frame_at(&mut app, &ctx, size, vec![]);
            assert!(text.contains("Telegram connection"), "error screen: {text}");
            assert!(
                app.last_account_avatar_rect.is_some(),
                "no session {size:?}"
            );
            assert!(!app.last_account_avatar_in_rail);
            assert_no_status_strip(&ctx, &text);
        }
    }

    /// With both the chat list and the drawer side panel open, the center keeps its
    /// target width even with the widest list default; a lone list keeps the 60% cap.
    #[test]
    fn dual_sidebars_keep_center_width() {
        assert_eq!(dual_sidebar_list_cap(900.0, 68.0), 272.0);
        assert_eq!(dual_sidebar_drawer_cap(560.0), 200.0);
        assert_eq!(dual_sidebar_list_cap(700.0, 68.0), SIDEBAR_MIN_WIDTH);
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _handles) = ready_app_with_open_chat(&temp, "Header Title");
        Arc::make_mut(&mut app.appearance).density = Density::Spacious;
        let rail = app.appearance.density.metrics().rail_width;
        for width in [900.0, 1000.0, 1280.0] {
            let size = egui::vec2(width, 800.0);
            let ctx = egui::Context::default();
            app.sessions.get_mut(&0).unwrap().drawer.open = true;
            for _ in 0..4 {
                update_frame_at(&mut app, &ctx, size, vec![]);
            }
            let central = app.last_central_rect.expect("central panel drawn");
            assert!(
                central.width() + 2.0 * CENTRAL_MARGIN >= CENTER_TARGET_WIDTH - 1.0,
                "{width}: center {central:?} must keep {CENTER_TARGET_WIDTH} pt"
            );
            assert!(
                central.right() < width - 150.0,
                "{width}: drawer panel shown"
            );
            // A lone chat list (drawer closed) keeps the ordinary 60% cap.
            app.sessions.get_mut(&0).unwrap().close_drawer();
            for _ in 0..4 {
                update_frame_at(&mut app, &ctx, size, vec![]);
            }
            let central = app.last_central_rect.expect("central panel drawn");
            let list = central.left() - CENTRAL_MARGIN - rail;
            assert!(
                list <= width * 0.6 + 1.0 && list >= SIDEBAR_MIN_WIDTH - 1.0,
                "{width}: lone list width {list} keeps the single-panel cap"
            );
            assert!(
                (central.right() + CENTRAL_MARGIN - width).abs() <= 1.0,
                "{width}: no drawer"
            );
        }
    }

    /// The transient account notice schedules its own expiry repaint, whatever the
    /// body draws, and renders as a toast.
    #[test]
    fn account_notice_schedules_expiry_repaint() {
        let temp = tempfile::tempdir().unwrap();
        let (mut app, _) = test_app_with_slots(&temp, 0);
        app.sessions.remove(&0);
        app.account_notice = Some((
            "Switched to account 0.".to_string(),
            Instant::now() + Duration::from_secs(2),
        ));
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 800.0),
                )),
                ..Default::default()
            },
            |c| app.update(c, &mut frame),
        );
        let delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .expect("root viewport output")
            .repaint_delay;
        assert!(
            delay <= Duration::from_secs(2),
            "the notice expiry must be scheduled, got {delay:?}"
        );
        assert!(collect_text(&output.shapes).contains("Switched to account 0."));
    }
}
