//! Persisted user-controlled media preferences and their shared data model.
//!
//! Provides the serializable [`MediaPrefs`] document plus the [`AutoplayKind`]
//! enum that classifies each kind of motion media the timeline, stickers, and
//! custom emoji can play. The host loads, persists and applies [`MediaPrefs`],
//! and each session reads a clone of it while scheduling downloads and rendering.
//!
//! The document carries no application state and is side-effect free: it exposes
//! only pure helpers ([`MediaPrefs::allows`], [`MediaPrefs::autoplay_max_bytes`],
//! [`MediaPrefs::sanitize`]) so a hand-written or older file can never grow
//! unbounded or push values outside their supported ranges.
//!
//! # Defaults
//!
//! Every autoplay switch defaults to `true`, the autoplay size cap is 30 MB, the
//! inline media height cap is 300 px, and the sticker size is 120 px. These
//! defaults reproduce the historical hard-coded behavior exactly: the static
//! sticker cap derives to `round(120 * 0.8) == 96` px and the inline TGS cap is
//! `120` px. The download limit remains bounded by the fixed 30 MB gate, so the
//! 30 MB default never changes what a message currently downloads.
use serde::{Deserialize, Serialize};

/// The class of motion media an inline autoplay/activation decision applies to.
///
/// Each variant maps to one user-facing autoplay switch in [`MediaPrefs`]. This
/// type is carried on the constructed playback source so the session can decide,
/// at schedule and render time, whether this particular row should play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoplayKind {
    /// An inline GIF animation (`messageAnimation`, image/gif) or a link-preview
    /// animation.
    Gif,
    /// An inline MP4 video (`messageVideo`) or a link-preview video.
    Video,
    /// An animated WebM/VP9 sticker (`StickerFormat::Webm`).
    VideoSticker,
    /// An animated TGS (Lottie/vector) sticker.
    AnimatedSticker,
    /// An animated custom-emoji glyph (TGS or WebM).
    AnimatedEmoji,
}

/// Persisted media / autoplay preferences.
///
/// Every field is individually user-controlled. Fields are `#[serde(default)]`
/// so a document written before a field existed, or one hand-edited to drop a
/// field, fills the missing value with the historical default. All numeric
/// fields are clamped again on load by [`MediaPrefs::sanitize`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaPrefs {
    /// Whether inline GIF animations autoplay.
    pub autoplay_gifs: bool,
    /// Whether inline MP4 videos autoplay.
    pub autoplay_videos: bool,
    /// Whether animated WebM stickers autoplay.
    pub autoplay_video_stickers: bool,
    /// Whether animated TGS (Lottie/vector) stickers autoplay.
    pub autoplay_animated_stickers: bool,
    /// Whether animated custom-emoji glyphs animate.
    pub autoplay_animated_emoji: bool,
    /// Autoplay download size cap in megabytes.
    pub autoplay_max_mb: u32,
    /// Maximum rendered height (px) of an inline media row.
    pub media_max_height: u32,
    /// Rendered sticker size (px); the static sticker cap derives from it as
    /// `round(sticker_size * 0.8)`.
    pub sticker_size: u32,
}

impl Default for MediaPrefs {
    fn default() -> Self {
        Self {
            autoplay_gifs: true,
            autoplay_videos: true,
            autoplay_video_stickers: true,
            autoplay_animated_stickers: true,
            autoplay_animated_emoji: true,
            autoplay_max_mb: 30,
            media_max_height: 300,
            sticker_size: 120,
        }
    }
}

impl MediaPrefs {
    /// Serialize to canonical JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    /// Parse from JSON, failing closed.
    ///
    /// An invalid document returns [`Self::default`] together with a path-free
    /// error message. A valid document is sanitized (clamped) before being
    /// returned, so a hand-edited file can never push a value out of range.
    #[must_use]
    pub fn from_json(json: &str) -> (MediaPrefs, Option<String>) {
        match serde_json::from_str::<MediaPrefs>(json) {
            Ok(mut prefs) => {
                prefs.sanitize();
                (prefs, None)
            }
            Err(err) => (
                MediaPrefs::default(),
                Some(format!("invalid media settings: {err}")),
            ),
        }
    }
    /// Clamp every numeric field into its supported range. Idempotent.
    fn sanitize(&mut self) {
        self.autoplay_max_mb = self.autoplay_max_mb.clamp(1, 30);
        self.media_max_height = self.media_max_height.clamp(120, 800);
        self.sticker_size = self.sticker_size.clamp(64, 256);
    }
    /// The autoplay download size cap, in bytes.
    #[must_use]
    pub fn autoplay_max_bytes(&self) -> u64 {
        u64::from(self.autoplay_max_mb) * 1024 * 1024
    }
    /// Whether a single autoplay source of `kind` may currently play.
    ///
    /// Returns `false` when the switch for `kind` is disabled. When a byte size
    /// is known (`size_bytes` is `Some`) it must also be within
    /// [`MediaPrefs::autoplay_max_bytes`]; an unknown size is allowed whenever
    /// the kind's switch is enabled (the caller applies the size cap separately
    /// through the download limit).
    #[must_use]
    pub fn allows(&self, kind: AutoplayKind, size_bytes: Option<u64>) -> bool {
        let enabled = match kind {
            AutoplayKind::Gif => self.autoplay_gifs,
            AutoplayKind::Video => self.autoplay_videos,
            AutoplayKind::VideoSticker => self.autoplay_video_stickers,
            AutoplayKind::AnimatedSticker => self.autoplay_animated_stickers,
            AutoplayKind::AnimatedEmoji => self.autoplay_animated_emoji,
        };
        if !enabled {
            return false;
        }
        match size_bytes {
            Some(size) => size <= self.autoplay_max_bytes(),
            None => true,
        }
    }
    /// The derived static (non-animated) sticker cap, in px. For the default
    /// `sticker_size = 120` this is `round(120 * 0.8) == 96`.
    #[must_use]
    pub fn static_sticker_size(&self) -> u32 {
        (f64::from(self.sticker_size) * 0.8).round() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_historical_behavior() {
        let prefs = MediaPrefs::default();
        assert!(prefs.autoplay_gifs);
        assert!(prefs.autoplay_videos);
        assert!(prefs.autoplay_video_stickers);
        assert!(prefs.autoplay_animated_stickers);
        assert!(prefs.autoplay_animated_emoji);
        assert_eq!(prefs.autoplay_max_mb, 30);
        assert_eq!(prefs.media_max_height, 300);
        assert_eq!(prefs.sticker_size, 120);
        assert_eq!(prefs.autoplay_max_bytes(), 30 * 1024 * 1024);
        assert_eq!(prefs.static_sticker_size(), 96);
    }

    #[test]
    fn sanitize_clamps_numeric_fields() {
        let mut prefs = MediaPrefs {
            autoplay_max_mb: 0,
            media_max_height: 10,
            sticker_size: 1000,
            ..MediaPrefs::default()
        };
        prefs.sanitize();
        assert_eq!(prefs.autoplay_max_mb, 1);
        assert_eq!(prefs.media_max_height, 120);
        assert_eq!(prefs.sticker_size, 256);

        prefs.autoplay_max_mb = 99;
        prefs.media_max_height = 9000;
        prefs.sticker_size = 1;
        prefs.sanitize();
        assert_eq!(prefs.autoplay_max_mb, 30);
        assert_eq!(prefs.media_max_height, 800);
        assert_eq!(prefs.sticker_size, 64);
    }

    #[test]
    fn from_json_fills_missing_fields_with_defaults() {
        let (prefs, err) = MediaPrefs::from_json("{}");
        assert!(err.is_none());
        assert_eq!(prefs, MediaPrefs::default());
    }

    #[test]
    fn from_json_round_trips_and_sanitizes() {
        let json = r#"{
            "autoplay_gifs": false,
            "autoplay_videos": true,
            "autoplay_video_stickers": false,
            "autoplay_animated_stickers": true,
            "autoplay_animated_emoji": false,
            "autoplay_max_mb": 5,
            "media_max_height": 400,
            "sticker_size": 200
        }"#;
        let (prefs, err) = MediaPrefs::from_json(json);
        assert!(err.is_none());
        assert!(!prefs.autoplay_gifs);
        assert!(prefs.autoplay_videos);
        assert!(!prefs.autoplay_video_stickers);
        assert!(prefs.autoplay_animated_stickers);
        assert!(!prefs.autoplay_animated_emoji);
        assert_eq!(prefs.autoplay_max_mb, 5);
        assert_eq!(prefs.media_max_height, 400);
        assert_eq!(prefs.sticker_size, 200);
        assert_eq!(prefs.static_sticker_size(), 160);
    }

    #[test]
    fn from_json_rejects_invalid_with_default() {
        let (prefs, err) = MediaPrefs::from_json("{ not json");
        assert!(err.is_some());
        assert_eq!(prefs, MediaPrefs::default());
    }

    #[test]
    fn allows_honors_kind_switch_and_size_cap() {
        let mut prefs = MediaPrefs::default();
        assert!(prefs.allows(AutoplayKind::Gif, Some(1_000)));
        assert!(prefs.allows(AutoplayKind::Gif, None));
        // Over the default 30 MiB cap -> rejected.
        assert!(!prefs.allows(AutoplayKind::Gif, Some(31 * 1024 * 1024)));
        // Exactly at the cap -> allowed.
        assert!(prefs.allows(AutoplayKind::Gif, Some(30 * 1024 * 1024)));

        prefs.autoplay_gifs = false;
        assert!(!prefs.allows(AutoplayKind::Gif, Some(1_000)));
        assert!(!prefs.allows(AutoplayKind::Gif, None));
        assert!(prefs.allows(AutoplayKind::Video, Some(1_000)));

        prefs.autoplay_max_mb = 20;
        assert!(prefs.allows(AutoplayKind::Video, Some(19 * 1024 * 1024)));
        assert!(!prefs.allows(AutoplayKind::Video, Some(21 * 1024 * 1024)));
    }

    #[test]
    fn allows_is_per_kind() {
        let prefs = MediaPrefs {
            autoplay_video_stickers: false,
            autoplay_animated_stickers: false,
            ..MediaPrefs::default()
        };
        assert!(!prefs.allows(AutoplayKind::VideoSticker, Some(1_000)));
        assert!(!prefs.allows(AutoplayKind::AnimatedSticker, Some(1_000)));
        assert!(prefs.allows(AutoplayKind::AnimatedEmoji, Some(1_000)));
        assert!(prefs.allows(AutoplayKind::Gif, Some(1_000)));
    }
}
