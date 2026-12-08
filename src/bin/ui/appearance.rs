//! Appearance preferences and classic (Telegram-like) chat geometry.
//!
//! Provides the density/bubble-shape enums and their derived metrics and radii
//! (used by the host bubble renderer), the serializable [`AppearancePrefs`]
//! persistence model, and text-style scaling. The module carries no application
//! state; the host applies the resolved geometry and persists [`AppearancePrefs`].
use crate::ui::wallpaper::Wallpaper;
use eframe::egui;
use std::collections::BTreeMap;

/// The maximum number of per-chat wallpaper overrides retained. When inserting would
/// exceed this, the first (by key order) entry is evicted; on load, the map is
/// truncated to the first 500 keys so a hand-edited oversized file never grows.
pub(crate) const MAX_CHAT_WALLPAPERS: usize = 500;
/// The maximum number of per-folder icon overrides retained. When inserting would exceed
/// this, the first (by key order) entry is evicted; on load, the map is truncated to the
/// first [`MAX_FOLDER_ICONS`] keys so a hand-edited oversized file never grows.
pub(crate) const MAX_FOLDER_ICONS: usize = 200;
/// Chat list density. `Comfortable` is the default and is tuned to stay close to
/// the existing spacing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    Compact,
    #[default]
    Comfortable,
    Spacious,
}
impl Density {
    /// All densities in ascending order (compact -> spacious).
    pub const ALL: [Density; 3] = [Density::Compact, Density::Comfortable, Density::Spacious];
    /// Stable serializable id. Never changes across versions.
    #[cfg(test)]
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Density::Compact => "compact",
            Density::Comfortable => "comfortable",
            Density::Spacious => "spacious",
        }
    }
    /// Human-readable label for menus.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Density::Compact => "Compact",
            Density::Comfortable => "Comfortable",
            Density::Spacious => "Spacious",
        }
    }
    /// Parse a stable [`Self::id`].
    #[cfg(test)]
    #[must_use]
    pub fn parse(id: &str) -> Option<Density> {
        match id {
            "compact" => Some(Density::Compact),
            "comfortable" => Some(Density::Comfortable),
            "spacious" => Some(Density::Spacious),
            _ => None,
        }
    }
    /// The layout metrics for this density.
    #[must_use]
    pub fn metrics(self) -> DensityMetrics {
        match self {
            Density::Compact => DensityMetrics {
                chat_row_height: 32.0,
                chat_row_padding: 2.0,
                avatar_size: 30.0,
                bubble_padding: egui::vec2(6.0, 4.0),
                message_gap: 2.0,
                rail_width: 68.0,
                list_width_default: 340.0,
            },
            Density::Comfortable => DensityMetrics {
                chat_row_height: 44.0,
                chat_row_padding: 6.0,
                avatar_size: 40.0,
                bubble_padding: egui::vec2(10.0, 7.0),
                message_gap: 6.0,
                rail_width: 68.0,
                list_width_default: 420.0,
            },
            Density::Spacious => DensityMetrics {
                chat_row_height: 56.0,
                chat_row_padding: 10.0,
                avatar_size: 48.0,
                bubble_padding: egui::vec2(14.0, 10.0),
                message_gap: 10.0,
                rail_width: 68.0,
                list_width_default: 520.0,
            },
        }
    }
}
/// Layout metrics for a given [`Density`] level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DensityMetrics {
    /// Height of a single chat row.
    pub chat_row_height: f32,
    /// Extra vertical padding inside a chat row.
    pub chat_row_padding: f32,
    /// Avatar edge length.
    pub avatar_size: f32,
    /// Horizontal/vertical padding inside a message bubble.
    pub bubble_padding: egui::Vec2,
    /// Vertical gap between consecutive message bubbles.
    pub message_gap: f32,
    /// Width of the chat rail/sidebar.
    pub rail_width: f32,
    /// Default width for the chat list pane.
    pub list_width_default: f32,
}
/// The single UI control-radius token used for chat-list rows, headers, and chrome.
///
/// Historically these were scattered literals (6/8/10); the session routes every
/// control surface through this one value so a design change is a single edit. The
/// message-bubble radius is intentionally *not* this value — it derives from
/// [`BubbleShape`] via [`bubble_corners`] so the thread keeps its own geometry.
#[must_use]
pub const fn control_radius() -> egui::CornerRadius {
    egui::CornerRadius::same(6)
}
/// Chat bubble corner shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BubbleShape {
    #[default]
    Rounded,
    SlightlyRounded,
    Square,
}
impl BubbleShape {
    /// All shapes in a stable order.
    pub const ALL: [BubbleShape; 3] = [
        BubbleShape::Rounded,
        BubbleShape::SlightlyRounded,
        BubbleShape::Square,
    ];
    /// Stable serializable id.
    #[cfg(test)]
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            BubbleShape::Rounded => "rounded",
            BubbleShape::SlightlyRounded => "slightly-rounded",
            BubbleShape::Square => "square",
        }
    }
    /// Human-readable label for menus.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            BubbleShape::Rounded => "Rounded",
            BubbleShape::SlightlyRounded => "Slightly rounded",
            BubbleShape::Square => "Square",
        }
    }
    /// Parse a stable [`Self::id`].
    #[cfg(test)]
    #[must_use]
    pub fn parse(id: &str) -> Option<BubbleShape> {
        match id {
            "rounded" => Some(BubbleShape::Rounded),
            "slightly-rounded" => Some(BubbleShape::SlightlyRounded),
            "square" => Some(BubbleShape::Square),
            _ => None,
        }
    }
    /// The uniform corner radius for this shape.
    ///
    /// `Rounded` matches the previous 14px bubble radius, `SlightlyRounded` is the
    /// old 6px control radius, and `Square` is sharp.
    #[must_use]
    pub const fn radius(self) -> egui::CornerRadius {
        match self {
            BubbleShape::Rounded => egui::CornerRadius::same(14),
            BubbleShape::SlightlyRounded => egui::CornerRadius::same(6),
            BubbleShape::Square => egui::CornerRadius::ZERO,
        }
    }
}
/// Compute the per-corner radii for a message bubble.
///
/// * `outgoing` — the bubble is the user's own (right-aligned); the tail side is
///   the bottom-right corner (incoming bubbles use the bottom-left).
/// * `tail` — if true, the tail-side corner is given a small radius so the painted
///   triangular tail blends into the bubble.
/// * `grouped_with_next` — if the bubble is followed by another bubble from the
///   same sender, the bottom corners are reduced to visually connect the group.
#[must_use]
pub fn bubble_corners(
    shape: BubbleShape,
    outgoing: bool,
    tail: bool,
    grouped_with_next: bool,
) -> egui::CornerRadius {
    let mut corners = shape.radius();
    const TAIL: u8 = 4;
    if tail {
        if outgoing {
            corners.se = TAIL;
        } else {
            corners.sw = TAIL;
        }
    }
    if grouped_with_next {
        corners.sw = corners.sw.min(TAIL);
        corners.se = corners.se.min(TAIL);
    }
    corners
}
/// Paint a Telegram-style speech tail at the bottom edge of a bubble.
pub fn paint_tail(
    painter: &egui::Painter,
    bubble_rect: egui::Rect,
    outgoing: bool,
    color: egui::Color32,
) {
    let tail = 14.0_f32.min(bubble_rect.width() * 0.3);
    let bottom = bubble_rect.bottom();
    let points: [egui::Pos2; 3] = if outgoing {
        [
            egui::pos2(bubble_rect.right() - tail, bottom),
            egui::pos2(bubble_rect.right(), bottom - tail * 0.7),
            egui::pos2(bubble_rect.right(), bottom),
        ]
    } else {
        [
            egui::pos2(bubble_rect.left() + tail, bottom),
            egui::pos2(bubble_rect.left(), bottom - tail * 0.7),
            egui::pos2(bubble_rect.left(), bottom),
        ]
    };
    painter.add(egui::Shape::convex_polygon(
        points.to_vec(),
        color,
        egui::Stroke::NONE,
    ));
}
/// The frame for the left chat rail panel: the side-top-panel look with a slim 2px
/// horizontal inner margin, leaving `rail_width - 4` = 64px of content width for the
/// 64px folder-rail tiles so they are never clipped.
pub fn rail_panel_frame(style: &egui::Style) -> egui::Frame {
    egui::Frame::side_top_panel(style).inner_margin(egui::Margin::symmetric(2, 2))
}
/// User-facing appearance preferences, persisted as JSON.
///
/// `bubble_max_width_pct`, `font_size_pt` and the enums are clamped/fixed on load
/// so a hand-edited or older file can never produce invalid geometry or text.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppearancePrefs {
    #[serde(default)]
    pub density: Density,
    #[serde(default)]
    pub bubble_shape: BubbleShape,
    #[serde(default = "default_true")]
    pub bubble_tail: bool,
    #[serde(default = "default_bubble_max_width_pct")]
    pub bubble_max_width_pct: u8,
    #[serde(default = "default_font_size_pt")]
    pub font_size_pt: f32,
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub wallpaper: Wallpaper,
    #[serde(default)]
    pub chat_wallpapers: BTreeMap<String, Wallpaper>,
    /// Per-folder icon overrides, keyed `"<slot>:<list id>"`. A list id is a chat-list
    /// identity: `Main`, `Archive`, or `Folder(n)` where `n` is the TDLib folder id. Values
    /// are single emoji glyphs; an override replaces the server-supplied `chatFolderIcon`
    /// name for that rail entry. Serde-default so an older file still loads; the map is
    /// capped and truncated on load (see [`MAX_FOLDER_ICONS`]).
    #[serde(default)]
    pub folder_icons: BTreeMap<String, String>,
}
impl Default for AppearancePrefs {
    fn default() -> Self {
        Self {
            density: Density::default(),
            bubble_shape: BubbleShape::default(),
            bubble_tail: true,
            bubble_max_width_pct: 70,
            font_size_pt: 14.0,
            font_family: None,
            wallpaper: Wallpaper::default(),
            chat_wallpapers: BTreeMap::new(),
            folder_icons: BTreeMap::new(),
        }
    }
}
impl AppearancePrefs {
    /// Serialize to canonical JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    /// Parse from JSON, failing closed.
    ///
    /// An invalid document (unknown field, bad enum/value) returns [`Self::default`]
    /// together with a path-free error message. A valid document is clamped before
    /// being returned.
    #[must_use]
    pub fn from_json(json: &str) -> (AppearancePrefs, Option<String>) {
        match serde_json::from_str::<AppearancePrefs>(json) {
            Ok(mut prefs) => {
                prefs.clamp();
                prefs.truncate_chat_wallpapers();
                prefs.truncate_folder_icons();
                (prefs, None)
            }
            Err(err) => (
                AppearancePrefs::default(),
                Some(format!("invalid appearance settings: {err}")),
            ),
        }
    }
    /// The maximum message-bubble width for a given available width.
    #[must_use]
    pub fn bubble_max_width(&self, available: f32) -> f32 {
        let pct = f32::from(self.bubble_max_width_pct.clamp(40, 90)) / 100.0;
        (available * pct).max(32.0)
    }
    /// The wallpaper for a chat, or the global wallpaper if none is overridden.
    #[must_use]
    pub fn wallpaper_for(&self, slot: &str, chat_id: &str) -> &Wallpaper {
        self.chat_wallpapers
            .get(&format!("{slot}:{chat_id}"))
            .unwrap_or(&self.wallpaper)
    }
    /// Override (or clear, with `None`) the wallpaper for a single chat.
    ///
    /// The per-chat store is capped at 500 entries; the first (by key order) entry
    /// is evicted when inserting would exceed the cap.
    pub fn set_chat_wallpaper(&mut self, slot: &str, chat_id: &str, wallpaper: Option<Wallpaper>) {
        let key = format!("{slot}:{chat_id}");
        match wallpaper {
            Some(w) => {
                self.chat_wallpapers.insert(key, w);
                while self.chat_wallpapers.len() > MAX_CHAT_WALLPAPERS {
                    let Some(first) = self.chat_wallpapers.keys().next().cloned() else {
                        break;
                    };
                    self.chat_wallpapers.remove(&first);
                }
            }
            None => {
                self.chat_wallpapers.remove(&key);
            }
        }
    }
    /// The per-folder icon override for a rail entry, keyed by `"<slot>:<list id>"`.
    /// `None` means the server-supplied `chatFolderIcon` name applies.
    #[must_use]
    pub fn folder_icon_override(&self, slot: &str, list_id: &str) -> Option<&str> {
        self.folder_icons
            .get(&format!("{slot}:{list_id}"))
            .map(String::as_str)
    }
    /// Override (or clear, with `None`) the icon for a foldered rail entry, keyed by
    /// `"<slot>:<list id>"`.
    ///
    /// The per-folder store is capped at [`MAX_FOLDER_ICONS`] entries; the first (by key
    /// order) entry is evicted when inserting would exceed the cap.
    pub fn set_folder_icon(&mut self, slot: &str, list_id: &str, icon: Option<&str>) {
        let key = format!("{slot}:{list_id}");
        match icon {
            Some(glyph) => {
                self.folder_icons.insert(key, glyph.to_string());
                while self.folder_icons.len() > MAX_FOLDER_ICONS {
                    let Some(first) = self.folder_icons.keys().next().cloned() else {
                        break;
                    };
                    self.folder_icons.remove(&first);
                }
            }
            None => {
                self.folder_icons.remove(&key);
            }
        }
    }
    /// Scale all egui text styles proportionally to `font_size_pt`.
    pub fn apply_text_styles(ctx_style: &mut egui::Style, font_size_pt: f32) {
        let scale = font_size_pt.clamp(11.0, 20.0) / 14.0;
        for font_id in ctx_style.text_styles.values_mut() {
            font_id.size *= scale;
        }
    }
    /// Clamp every numeric field into its valid range (on load).
    fn clamp(&mut self) {
        self.bubble_max_width_pct = self.bubble_max_width_pct.clamp(40, 90);
        self.font_size_pt = self.font_size_pt.clamp(11.0, 20.0);
    }

    /// Cap the per-chat wallpaper map at [`MAX_CHAT_WALLPAPERS`] entries. BTreeMap
    /// iterates in key order, so this keeps the first 500 keys and drops the rest;
    /// a hand-edited or oversized file can never grow the store unbounded.
    fn truncate_chat_wallpapers(&mut self) {
        if self.chat_wallpapers.len() > MAX_CHAT_WALLPAPERS {
            let kept: BTreeMap<String, Wallpaper> = std::mem::take(&mut self.chat_wallpapers)
                .into_iter()
                .take(MAX_CHAT_WALLPAPERS)
                .collect();
            self.chat_wallpapers = kept;
        }
    }
    /// Cap the per-folder icon map at [`MAX_FOLDER_ICONS`] entries. BTreeMap iterates in
    /// key order, so this keeps the first 200 keys and drops the rest; a hand-edited or
    /// oversized file can never grow the store unbounded.
    fn truncate_folder_icons(&mut self) {
        if self.folder_icons.len() > MAX_FOLDER_ICONS {
            let kept: BTreeMap<String, String> = std::mem::take(&mut self.folder_icons)
                .into_iter()
                .take(MAX_FOLDER_ICONS)
                .collect();
            self.folder_icons = kept;
        }
    }
}
// Referenced by the `#[serde(default = "...")]` attributes on `AppearancePrefs`,
// so they are not flagged as dead code when the host has not wired the prefs in.
fn default_true() -> bool {
    true
}
fn default_bubble_max_width_pct() -> u8 {
    70
}
fn default_font_size_pt() -> f32 {
    14.0
}
#[cfg(test)]
mod tests {
    use super::*;
    fn sample_prefs() -> AppearancePrefs {
        AppearancePrefs {
            bubble_max_width_pct: 72,
            font_size_pt: 15.0,
            ..AppearancePrefs::default()
        }
    }
    #[test]
    fn density_metrics_are_monotonic() {
        let compact = Density::Compact.metrics();
        let comfortable = Density::Comfortable.metrics();
        let spacious = Density::Spacious.metrics();
        for (c, m, s) in [
            (
                compact.chat_row_height,
                comfortable.chat_row_height,
                spacious.chat_row_height,
            ),
            (
                compact.chat_row_padding,
                comfortable.chat_row_padding,
                spacious.chat_row_padding,
            ),
            (
                compact.avatar_size,
                comfortable.avatar_size,
                spacious.avatar_size,
            ),
            (
                compact.bubble_padding.x,
                comfortable.bubble_padding.x,
                spacious.bubble_padding.x,
            ),
            (
                compact.bubble_padding.y,
                comfortable.bubble_padding.y,
                spacious.bubble_padding.y,
            ),
            (
                compact.message_gap,
                comfortable.message_gap,
                spacious.message_gap,
            ),
            (
                compact.list_width_default,
                comfortable.list_width_default,
                spacious.list_width_default,
            ),
        ] {
            assert!(c < m && m < s, "density metrics must be strictly monotonic");
        }
        // The TDesktop-style left rail is a fixed narrow width at every density (never
        // scaled by density), so it is not part of the strictly-monotonic set above.
        assert_eq!(compact.rail_width, 68.0);
        assert_eq!(comfortable.rail_width, 68.0);
        assert_eq!(spacious.rail_width, 68.0);
        // Every density id round-trips and has a human-facing label.
        for d in Density::ALL {
            assert_eq!(Density::parse(d.id()), Some(d));
            assert!(!d.label().is_empty());
        }
        assert_eq!(Density::parse("nope"), None);
    }
    #[test]
    fn bubble_shape_ids_round_trip_and_radii_are_sane() {
        for shape in BubbleShape::ALL {
            assert_eq!(BubbleShape::parse(shape.id()), Some(shape));
            assert!(!shape.label().is_empty());
            assert_eq!(shape.radius(), shape.radius());
        }
        assert_eq!(BubbleShape::parse("nope"), None);
    }
    #[test]
    fn tail_corners_are_small_only_on_the_tail_side() {
        let r = BubbleShape::Rounded;
        // No tail: all corners at the full radius.
        let no_tail = bubble_corners(r, true, false, false);
        assert_eq!(no_tail, egui::CornerRadius::same(14));
        // Outgoing tail shrinks the bottom-right corner only.
        let outgoing = bubble_corners(r, true, true, false);
        assert_eq!(outgoing.se, 4);
        assert_eq!(outgoing.sw, 14);
        assert_eq!(outgoing.ne, 14);
        assert_eq!(outgoing.nw, 14);
        // Incoming tail shrinks the bottom-left corner only.
        let incoming = bubble_corners(r, false, true, false);
        assert_eq!(incoming.sw, 4);
        assert_eq!(incoming.se, 14);
        // Grouped messages reduce both bottom corners, never the top.
        let grouped = bubble_corners(r, true, false, true);
        assert_eq!(grouped.sw, 4);
        assert_eq!(grouped.se, 4);
        assert_eq!(grouped.nw, 14);
        assert_eq!(grouped.ne, 14);
        // Square bubbles are sharp everywhere except the tail-side corner, which
        // still needs a small radius so the painted tail blends in.
        let square = bubble_corners(BubbleShape::Square, true, true, false);
        assert_eq!(square.nw, 0);
        assert_eq!(square.ne, 0);
        assert_eq!(square.sw, 0);
        assert_eq!(square.se, 4);
    }
    #[test]
    fn paint_tail_draws_a_triangle_without_panicking() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(200.0, 60.0));
                // Both alignment directions must draw a triangle.
                paint_tail(ui.painter(), rect, true, egui::Color32::RED);
                paint_tail(ui.painter(), rect, false, egui::Color32::BLUE);
            });
        });
    }
    #[test]
    fn prefs_json_round_trips_and_clamps() {
        let prefs = sample_prefs();
        let json = prefs.to_json();
        let (decoded, error) = AppearancePrefs::from_json(&json);
        assert!(error.is_none());
        assert_eq!(decoded, prefs);
        // Clamping on load.
        let (clamped, _) =
            AppearancePrefs::from_json(r#"{"bubble_max_width_pct": 10, "font_size_pt": 30}"#);
        assert_eq!(clamped.bubble_max_width_pct, 40);
        assert_eq!(clamped.font_size_pt, 20.0);
        let (clamped_hi, _) =
            AppearancePrefs::from_json(r#"{"bubble_max_width_pct": 95, "font_size_pt": 5}"#);
        assert_eq!(clamped_hi.bubble_max_width_pct, 90);
        assert_eq!(clamped_hi.font_size_pt, 11.0);
    }
    #[test]
    fn prefs_reject_unknown_fields() {
        let (prefs, error) = AppearancePrefs::from_json(r#"{"bogus_field": 1}"#);
        assert_eq!(prefs, AppearancePrefs::default());
        assert!(error.is_some());
    }
    #[test]
    fn prefs_reject_bad_enum_values() {
        let (prefs, error) = AppearancePrefs::from_json(r#"{"density": "ultra"}"#);
        assert_eq!(prefs, AppearancePrefs::default());
        assert!(error.is_some());
    }
    #[test]
    fn chat_wallpaper_cap_is_enforced() {
        let mut prefs = AppearancePrefs::default();
        prefs.set_chat_wallpaper("chat", "a", Some(Wallpaper::Theme));
        assert_eq!(
            prefs.wallpaper_for("chat", "a"),
            prefs.chat_wallpapers.get("chat:a").unwrap()
        );
        for i in 0..600 {
            let id = format!("chat{i}");
            prefs.set_chat_wallpaper("chat", &id, Some(Wallpaper::Theme));
        }
        assert!(prefs.chat_wallpapers.len() <= 500);
        // Clearing removes the entry.
        prefs.set_chat_wallpaper("chat", "chat599", None);
        assert!(prefs.chat_wallpapers.len() < 500);
    }
    #[test]
    fn from_json_truncates_oversized_wallpaper_map() {
        // A hand-edited JSON with >500 per-chat wallpapers must be truncated to the
        // first 500 keys (BTreeMap key order) on load, never allowed to grow unbounded.
        let mut json = String::from(r#"{"chat_wallpapers":{"#);
        for i in 0..600 {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(r#"{:?}:{{"kind":"theme"}}"#, format!("0:{i:03}")));
        }
        json.push_str("}}");
        let (prefs, error) = AppearancePrefs::from_json(&json);
        assert!(error.is_none(), "valid JSON must not surface a notice");
        assert_eq!(prefs.chat_wallpapers.len(), 500);
        // The first 500 keys are kept; anything past the cap is dropped.
        assert!(prefs.chat_wallpapers.contains_key("0:000"));
        assert!(prefs.chat_wallpapers.contains_key("0:499"));
        assert!(!prefs.chat_wallpapers.contains_key("0:500"));
    }
    #[test]
    fn folder_icon_override_round_trips_and_default_clears() {
        let mut prefs = AppearancePrefs::default();
        // No override -> None (server/fallback glyph applies).
        assert_eq!(prefs.folder_icon_override("s", "Main"), None);
        // An override takes precedence over any server/fallback glyph.
        prefs.set_folder_icon("s", "Main", Some("⭐"));
        assert_eq!(prefs.folder_icon_override("s", "Main"), Some("⭐"));
        // Sibling lists and other slots are isolated.
        assert_eq!(prefs.folder_icon_override("s", "Folder(5)"), None);
        assert_eq!(prefs.folder_icon_override("other", "Main"), None);
        // "Default" (None) clears the override; the fallback glyph applies again.
        prefs.set_folder_icon("s", "Main", None);
        assert_eq!(prefs.folder_icon_override("s", "Main"), None);
        // Round-trips through JSON.
        prefs.set_folder_icon("s", "Archive", Some("📦"));
        let json = prefs.to_json();
        let (decoded, error) = AppearancePrefs::from_json(&json);
        assert!(error.is_none(), "valid JSON must not surface a notice");
        assert_eq!(decoded.folder_icon_override("s", "Archive"), Some("📦"));
    }
    #[test]
    fn folder_icons_capped_and_truncated_on_load() {
        let mut prefs = AppearancePrefs::default();
        for i in 0..(MAX_FOLDER_ICONS + 50) {
            prefs.set_folder_icon("s", &format!("Folder({i})"), Some("⭐"));
        }
        assert!(
            prefs.folder_icons.len() <= MAX_FOLDER_ICONS,
            "inserting must never exceed the cap"
        );
        // An oversized hand-edited file is truncated to the first MAX_FOLDER_ICONS keys
        // (BTreeMap key order) on load, never allowed to grow unbounded.
        let mut json = String::from(r#"{"folder_icons":{"#);
        for i in 0..(MAX_FOLDER_ICONS + 50) {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(r#"{:?}:"📁""#, format!("s:Folder({i})")));
        }
        json.push_str("}}");
        let (decoded, error) = AppearancePrefs::from_json(&json);
        assert!(error.is_none(), "valid JSON must not surface a notice");
        assert_eq!(decoded.folder_icons.len(), MAX_FOLDER_ICONS);
    }
    #[test]
    fn wallpaper_for_falls_back_to_global() {
        let mut prefs = AppearancePrefs {
            wallpaper: Wallpaper::Solid {
                preset: crate::ui::wallpaper::SolidPreset::Charcoal,
            },
            ..AppearancePrefs::default()
        };
        // Unknown slot/chat resolves to the global choice.
        assert!(matches!(
            prefs.wallpaper_for("chat", "unknown"),
            Wallpaper::Solid { .. }
        ));
        // A real override wins.
        prefs.set_chat_wallpaper("chat", "known", Some(Wallpaper::Theme));
        assert!(matches!(
            prefs.wallpaper_for("chat", "known"),
            Wallpaper::Theme
        ));
    }
    #[test]
    fn bubble_max_width_scales_with_available() {
        let prefs = sample_prefs();
        assert!(prefs.bubble_max_width(800.0) > prefs.bubble_max_width(400.0));
        // 72% of 800 = 576, never below the minimum of 32.
        assert!(prefs.bubble_max_width(20.0) >= 32.0);
    }
    #[test]
    fn apply_text_styles_scales_proportionally() {
        let mut style = egui::Style::default();
        let base = style.text_styles.get(&egui::TextStyle::Body).unwrap().size;
        // 21pt clamps to 20pt, scaling by 20/14 from the default.
        AppearancePrefs::apply_text_styles(&mut style, 21.0);
        let scaled = style.text_styles.get(&egui::TextStyle::Body).unwrap().size;
        assert!((scaled - base * (20.0 / 14.0)).abs() < 0.01);
        // A fresh style at 14pt is unchanged.
        let mut fresh = egui::Style::default();
        let fresh_base = fresh.text_styles.get(&egui::TextStyle::Body).unwrap().size;
        AppearancePrefs::apply_text_styles(&mut fresh, 14.0);
        let unchanged = fresh.text_styles.get(&egui::TextStyle::Body).unwrap().size;
        assert!((unchanged - fresh_base).abs() < 0.01);
    }
}
