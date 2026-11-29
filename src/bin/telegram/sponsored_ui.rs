#![allow(dead_code)]
// Public API for the sponsored integration; the binary crate does not call it yet (same pattern as document.rs / sponsored.rs).

//! Reusable egui ad card for an authorized sponsored-message display snapshot.
//!
//! This is a *rendering-only* contract for the sponsored integration: it takes an
//! already-authorised [`SponsoredCard`] snapshot plus a caller-supplied media
//! texture, draws a bounded card, and returns typed [`SponsoredIntent`]s for the
//! integration to dispatch. It never opens URLs itself, never looks up files or
//! textures (the caller supplies the exact media [`egui::TextureId`]), and never
//! issues an impression on its own — impression/receipt decisions are the
//! caller's, guided by the returned rect and [`is_fully_visible`].
//!
//! # Safety properties
//!
//! * **Explicit Sponsored / Recommended** — the badge is never inferred; it comes
//!   directly from `SponsoredCard::is_recommended` via [`label_text`].
//! * **Media is exact and supplied by the caller** — [`SponsoredCard::media_texture`]
//!   is used verbatim, no lookup. If the ad has media but no texture is supplied,
//!   [`SponsoredCard::is_blocked`] is true and the card draws nothing and reports
//!   `displayable = false`, so the caller never emits an impression/receipt for an
//!   ad whose media it cannot actually display.
//! * **Safe sponsor destination** — the sponsor URL is never opened automatically.
//!   [`sponsor_url_scheme`] classifies it; a click returns typed intents
//!   ([`OpenSponsor`](SponsoredIntent::OpenSponsor) /
//!   [`OpenTelegram`](SponsoredIntent::OpenTelegram)) and an **unsafe scheme**
//!   returns [`UnsupportedSponsorUrl`](SponsoredIntent::UnsupportedSponsorUrl) with
//!   no open/click.
//! * **Full visibility is geometry + foreground only** — [`is_fully_visible`] is a
//!   pure function of the laid-out card rect, the viewport clip, and whether the
//!   pane is in the focused foreground. It is **independent of hover**; hover only
//!   affects styling. A card that is clipped by the viewport, or in a background
//!   pane, is never "fully visible", so no impression.
//! * **Typed intents only** — every interaction returns a [`SponsoredIntent`]; the
//!   card never calls TDLib or changes the controller. Exact `chat_id`/`message_id`
//!   are preserved on every intent.
//! * **Report options** — concrete option rendering is provided only for the
//!   existing [`sponsored::ReportOption`] type via [`show_report_options`], which
//!   resends the chosen `option_id` bytes ([`sponsored::decode_option_id`]).
//!
//! The module deliberately pulls in no renderer state; a `Context` is not required
//! to use the pure helpers, and the egui widget is usable headlessly (see tests).

use eframe::egui;

use crate::telegram::sponsored;

// ------------------------------------------------------------------ card

/// Whether the card content is text or media, for gating and layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardContentKind {
    Text,
    Animation,
    Photo,
    Video,
    Other,
}

impl CardContentKind {
    /// True for content kinds that require displayed media.
    pub fn is_media(self) -> bool {
        matches!(
            self,
            CardContentKind::Animation | CardContentKind::Photo | CardContentKind::Video
        )
    }
}

/// A bounded, authorised snapshot of a sponsored message ready to display.
///
/// Construct via [`SponsoredCard::from_message`] (which derives the fields from a
/// parsed [`sponsored::SponsoredMessage`]) or directly. The caller supplies exact
/// media: `media_texture` is the texture for the **current** ad's media file, or
/// `None` when not yet available.
#[derive(Debug, Clone, PartialEq)]
pub struct SponsoredCard {
    pub chat_id: i64,
    pub message_id: i64,
    pub is_recommended: bool,
    pub title: String,
    pub sponsor_url: String,
    pub sponsor_info: String,
    pub additional_info: String,
    pub body_text: String,
    pub content_kind: CardContentKind,
    pub action_text: String,
    pub can_report: bool,
    /// Exact media texture supplied by the caller, or `None` when unavailable.
    pub media_texture: Option<egui::TextureId>,
}

impl SponsoredCard {
    /// Build a snapshot from a parsed sponsored message plus the caller-supplied
    /// media texture (if the media file is actually ready to display).
    pub fn from_message(
        chat_id: i64,
        msg: &sponsored::SponsoredMessage,
        media_texture: Option<egui::TextureId>,
    ) -> Self {
        let (content_kind, body_text) = sponsored_text(msg);
        SponsoredCard {
            chat_id,
            message_id: msg.message_id,
            is_recommended: msg.is_recommended,
            title: msg.title.clone(),
            sponsor_url: msg.sponsor.url.clone(),
            sponsor_info: msg.sponsor.info.clone(),
            additional_info: msg.additional_info.clone(),
            body_text,
            content_kind,
            action_text: msg.button_text.clone(),
            can_report: msg.can_be_reported,
            media_texture,
        }
    }

    pub fn has_media(&self) -> bool {
        self.content_kind.is_media()
    }

    /// True when the ad has media but no texture was supplied: the caller must not
    /// show it (and must not count an impression/receipt for it).
    pub fn is_blocked(&self) -> bool {
        self.has_media() && self.media_texture.is_none()
    }

    /// The explicit label: "Recommended" or "Sponsored".
    pub fn label_text(&self) -> &'static str {
        label_text(self.is_recommended)
    }
}

fn sponsored_text(msg: &sponsored::SponsoredMessage) -> (CardContentKind, String) {
    match &msg.content {
        sponsored::SponsoredContent::Text { plain_text } => {
            (CardContentKind::Text, plain_text.clone())
        }
        sponsored::SponsoredContent::Animation { caption, .. } => {
            (CardContentKind::Animation, caption.clone())
        }
        sponsored::SponsoredContent::Photo { caption, .. } => {
            (CardContentKind::Photo, caption.clone())
        }
        sponsored::SponsoredContent::Video { caption, .. } => {
            (CardContentKind::Video, caption.clone())
        }
        sponsored::SponsoredContent::Other { kind } => (CardContentKind::Other, kind.clone()),
    }
}

/// The display label for a sponsored message. Never inferred from context.
pub fn label_text(is_recommended: bool) -> &'static str {
    if is_recommended {
        "Recommended"
    } else {
        "Sponsored"
    }
}

// ------------------------------------------------------------------ intents

/// A typed UI intent returned by the card for the integration to dispatch. The
/// card never opens anything or changes state itself.
#[derive(Debug, Clone, PartialEq)]
pub enum SponsoredIntent {
    /// Open a safe http(s) sponsor web page.
    OpenSponsor {
        chat_id: i64,
        message_id: i64,
        url: String,
    },
    /// Open a Telegram link (`tg://` or `t.me/...`).
    OpenTelegram {
        chat_id: i64,
        message_id: i64,
        url: String,
    },
    /// An unsafe/unknown URL scheme: typed "unsupported", never auto-opened.
    UnsupportedSponsorUrl {
        chat_id: i64,
        message_id: i64,
        url: String,
        scheme: String,
    },
    /// Clicked the ad (from a button, the sponsor name, or the media).
    ClickSponsor {
        chat_id: i64,
        message_id: i64,
        is_media_click: bool,
        from_fullscreen: bool,
    },
    /// Clicked the report button (initial request with no option id).
    Report { chat_id: i64, message_id: i64 },
    /// Chose a concrete report option to resend.
    ReportOption {
        chat_id: i64,
        message_id: i64,
        option_id: Vec<u8>,
    },
    /// Nothing to do.
    NoOp,
}

/// The classified scheme of a sponsor URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlScheme {
    Http,
    Https,
    Telegram,
    Unsupported,
}

/// Classify a sponsor URL scheme. Conservative: only `http`, `https`, `tg://` and
/// `t.me/` are supported; any other explicit scheme is `Unsupported` (so the card
/// never auto-opens an unsafe URL). A bare host with no scheme is treated as
/// `Https`; an empty/blank URL is `Unsupported` (not clickable).
pub fn sponsor_url_scheme(url: &str) -> UrlScheme {
    let url = url.trim();
    if url.is_empty() {
        return UrlScheme::Unsupported;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") {
        return UrlScheme::Http;
    }
    if lower.starts_with("https://") {
        return UrlScheme::Https;
    }
    if lower.starts_with("tg://") || lower.starts_with("t.me/") {
        return UrlScheme::Telegram;
    }
    // An explicit `scheme:` that is not one of the safe ones is unsupported.
    if let Some(scheme) = explicit_scheme(url) {
        let s = scheme.to_ascii_lowercase();
        match s.as_str() {
            "http" | "https" | "tg" => {} // already handled by starts_with, but be safe
            other if other == "https" || other == "http" || other == "tg" => {}
            _ => return UrlScheme::Unsupported,
        }
        return UrlScheme::Https;
    }
    // Bare host (no scheme, no colon): assume a safe web link.
    UrlScheme::Https
}

/// The textual scheme of a URL (lowercased), or `""` when none.
pub fn url_scheme_name(url: &str) -> String {
    match sponsor_url_scheme(url) {
        UrlScheme::Http => "http".to_string(),
        UrlScheme::Https => "https".to_string(),
        UrlScheme::Telegram => "telegram".to_string(),
        UrlScheme::Unsupported => explicit_scheme(url)
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default(),
    }
}

/// Detect an explicit `scheme:` prefix. To avoid misreading a host that merely
/// contains a port (`example.com:8080`), a scheme candidate is discarded if it
/// contains a `.` or `/`.
fn explicit_scheme(url: &str) -> Option<&str> {
    let bytes = url.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b':' => {
                if bytes[..i].contains(&b'.') {
                    return None;
                }
                return Some(&url[..i]);
            }
            b'/' | b'.' | b'\\' | b'?' | b'#' => return None,
            c if c.is_ascii_alphanumeric() || c == b'+' || c == b'-' => {}
            _ => return None,
        }
        i += 1;
    }
    None
}

/// The typed intents for clicking the sponsor link/name in this card.
pub fn sponsor_click_intents(view: &SponsoredCardView<'_>) -> Vec<SponsoredIntent> {
    let chat_id = view.card.chat_id;
    let message_id = view.card.message_id;
    let mut out = vec![SponsoredIntent::ClickSponsor {
        chat_id,
        message_id,
        is_media_click: false,
        from_fullscreen: view.from_fullscreen,
    }];
    let url = view.card.sponsor_url.trim().to_string();
    if url.is_empty() {
        return out;
    }
    let scheme = url_scheme_name(&url);
    match sponsor_url_scheme(&url) {
        UrlScheme::Http | UrlScheme::Https => out.push(SponsoredIntent::OpenSponsor {
            chat_id,
            message_id,
            url,
        }),
        UrlScheme::Telegram => out.push(SponsoredIntent::OpenTelegram {
            chat_id,
            message_id,
            url,
        }),
        UrlScheme::Unsupported => out.push(SponsoredIntent::UnsupportedSponsorUrl {
            chat_id,
            message_id,
            url,
            scheme,
        }),
    }
    out
}

/// The typed intents for clicking the action button / ad body in this card.
pub fn action_click_intents(view: &SponsoredCardView<'_>) -> Vec<SponsoredIntent> {
    vec![SponsoredIntent::ClickSponsor {
        chat_id: view.card.chat_id,
        message_id: view.card.message_id,
        is_media_click: false,
        from_fullscreen: view.from_fullscreen,
    }]
}

/// The typed intents for clicking the media in this card.
pub fn media_click_intents(view: &SponsoredCardView<'_>) -> Vec<SponsoredIntent> {
    vec![SponsoredIntent::ClickSponsor {
        chat_id: view.card.chat_id,
        message_id: view.card.message_id,
        is_media_click: true,
        from_fullscreen: view.from_fullscreen,
    }]
}

/// The typed intent for clicking the report button.
pub fn report_intent(chat_id: i64, message_id: i64) -> SponsoredIntent {
    SponsoredIntent::Report {
        chat_id,
        message_id,
    }
}

// ------------------------------------------------------------- visibility

/// Full visibility is geometric and foreground-only, never hover-dependent.
///
/// Returns true only when `foreground` is true (the pane is the focused foreground
/// — not occluded, not a background window) **and** `card_rect` is fully contained
/// within the `clip_rect` viewport clip (no part of the card is clipped away).
pub fn is_fully_visible(card_rect: egui::Rect, clip_rect: egui::Rect, foreground: bool) -> bool {
    if !foreground {
        return false;
    }
    if card_rect.width() <= 0.0 || card_rect.height() <= 0.0 || card_rect == egui::Rect::NOTHING {
        return false;
    }
    clip_rect.min.x <= card_rect.min.x
        && clip_rect.min.y <= card_rect.min.y
        && clip_rect.max.x >= card_rect.max.x
        && clip_rect.max.y >= card_rect.max.y
}

// ------------------------------------------------------------------ widget

/// Narrow display options for the card.
#[derive(Debug, Clone)]
pub struct SponsoredCardView<'a> {
    pub card: &'a SponsoredCard,
    /// The card layout width in points.
    pub width: f32,
    /// Whether the user expanded the sponsored video fullscreen before clicking.
    pub from_fullscreen: bool,
}

/// The result of rendering a card.
#[derive(Debug, Clone)]
pub struct SponsoredCardRender {
    /// The laid-out card rect (or `Rect::NOTHING` when blocked/not drawn).
    pub rect: egui::Rect,
    /// True when the card was actually drawn with its (optional) media present.
    /// If false, the caller must not issue an impression/receipt.
    pub displayable: bool,
    /// Intents collected from this frame's pointer interaction.
    pub intents: Vec<SponsoredIntent>,
    /// The action button rect, if drawn (for click simulation / layout).
    pub action_button_rect: Option<egui::Rect>,
    /// The sponsor link rect, if drawn.
    pub sponsor_rect: Option<egui::Rect>,
    /// The report button rect, if drawn.
    pub report_rect: Option<egui::Rect>,
    /// The media rect, if drawn.
    pub media_rect: Option<egui::Rect>,
}

/// Maximum media display height, so a card rect stays bounded.
pub const MEDIA_MAX_HEIGHT: f32 = 160.0;
/// Default card width.
pub const DEFAULT_CARD_WIDTH: f32 = 320.0;

/// Draw the sponsored card and return typed intents plus the laid-out rect.
///
/// * A card whose media is required but unavailable ([`SponsoredCard::is_blocked`])
///   draws nothing and returns `displayable = false`, so no impression is counted.
/// * All interaction returns [`SponsoredIntent`]s; the card never opens a URL.
pub fn show_sponsored_card(ui: &mut egui::Ui, view: &SponsoredCardView<'_>) -> SponsoredCardRender {
    let card = view.card;
    let mut intents: Vec<SponsoredIntent> = Vec::new();
    let mut action_button_rect = None;
    let mut sponsor_rect = None;
    let mut report_rect = None;
    let mut media_rect = None;

    if card.is_blocked() {
        return SponsoredCardRender {
            rect: egui::Rect::NOTHING,
            displayable: false,
            intents,
            action_button_rect,
            sponsor_rect,
            report_rect,
            media_rect,
        };
    }

    let frame = egui::Frame::group(ui.style()).inner_margin(egui::Margin::symmetric(8, 6));
    let inner = frame.show(ui, |ui| {
        ui.set_min_width(view.width);

        // Badge + title.
        ui.horizontal(|ui| {
            let color = if card.is_recommended {
                egui::Color32::from_rgb(153, 102, 255)
            } else {
                egui::Color32::from_rgb(120, 160, 220)
            };
            ui.colored_label(
                color,
                egui::RichText::new(card.label_text()).size(10.0).strong(),
            );
            if !card.title.is_empty() {
                ui.label(egui::RichText::new(&card.title).strong());
            }
        });

        // Body: text/caption, or media when a texture is supplied.
        if card.has_media() {
            if let Some(tex) = card.media_texture {
                let size = egui::vec2(view.width, (view.width * 0.56).min(MEDIA_MAX_HEIGHT));
                let image = egui::Image::new((tex, size)).sense(egui::Sense::click());
                let resp = ui.add(image);
                if resp.rect.min.y < resp.rect.max.y {
                    media_rect = Some(resp.rect);
                }
                if resp.clicked() {
                    intents.extend(media_click_intents(view));
                }
            }
        } else if !card.body_text.is_empty() {
            ui.label(&card.body_text);
        }

        // Additional info (e.g. "Ad" disclaimer line).
        if !card.additional_info.is_empty() {
            ui.label(egui::RichText::new(&card.additional_info).small().weak());
        }

        // Sponsor info / URL — click is handled by the integration via intents.
        if !card.sponsor_url.is_empty() || !card.sponsor_info.is_empty() {
            let text = if !card.sponsor_url.is_empty() {
                card.sponsor_url.as_str()
            } else {
                card.sponsor_info.as_str()
            };
            let resp = ui.add(egui::Link::new(text));
            sponsor_rect = Some(resp.rect);
            if resp.clicked() {
                intents.extend(sponsor_click_intents(view));
            }
        }

        // Actions: primary action button + optional report button.
        ui.horizontal(|ui| {
            if !card.action_text.is_empty() {
                let resp =
                    ui.add(egui::Button::new(&card.action_text).min_size(egui::vec2(0.0, 0.0)));
                action_button_rect = Some(resp.rect);
                if resp.clicked() {
                    intents.extend(action_click_intents(view));
                }
            }
            if card.can_report {
                let resp = ui.button("Report");
                report_rect = Some(resp.rect);
                if resp.clicked() {
                    intents.push(report_intent(card.chat_id, card.message_id));
                }
            }
        });
    });

    let rect = inner.response.rect;
    SponsoredCardRender {
        rect,
        displayable: true,
        intents,
        action_button_rect,
        sponsor_rect,
        report_rect,
        media_rect,
    }
}

/// Render concrete report options (only for the existing
/// [`sponsored::ReportOption`] type) and return typed `ReportOption` intents for
/// any clicked option.
pub fn show_report_options(
    ui: &mut egui::Ui,
    chat_id: i64,
    message_id: i64,
    options: &[sponsored::ReportOption],
) -> Vec<SponsoredIntent> {
    let mut intents = Vec::new();
    for option in options {
        let text = if option.text.is_empty() {
            "(other)".to_string()
        } else {
            option.text.clone()
        };
        let resp = ui.button(text);
        if resp.clicked() {
            intents.push(report_option_intent(chat_id, message_id, option));
        }
    }
    intents
}

/// The typed intent for choosing a report option, decoding the base64 option id
/// back to raw bytes so it can be resubmitted.
pub fn report_option_intent(
    chat_id: i64,
    message_id: i64,
    option: &sponsored::ReportOption,
) -> SponsoredIntent {
    SponsoredIntent::ReportOption {
        chat_id,
        message_id,
        option_id: sponsored::decode_option_id(&option.id_b64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_text_card(chat_id: i64, message_id: i64) -> SponsoredCard {
        SponsoredCard {
            chat_id,
            message_id,
            is_recommended: false,
            title: "A title".to_string(),
            sponsor_url: "https://example.com".to_string(),
            sponsor_info: String::new(),
            additional_info: String::new(),
            body_text: "Hello".to_string(),
            content_kind: CardContentKind::Text,
            action_text: "Open".to_string(),
            can_report: true,
            media_texture: None,
        }
    }

    fn make_media_card() -> SponsoredCard {
        let mut c = make_text_card(1, 7);
        c.content_kind = CardContentKind::Photo;
        c.media_texture = None; // blocked until a texture is supplied
        c
    }

    fn sample_texture_id() -> egui::TextureId {
        egui::TextureId::default()
    }

    // ------------------------------------------------------------ pure logic

    #[test]
    fn label_is_explicit_and_never_inferred() {
        assert_eq!(label_text(true), "Recommended");
        assert_eq!(label_text(false), "Sponsored");
        let rec = make_text_card(1, 2);
        let rec = SponsoredCard {
            is_recommended: true,
            ..rec
        };
        assert_eq!(rec.label_text(), "Recommended");
        assert_eq!(make_text_card(1, 2).label_text(), "Sponsored");
    }

    #[test]
    fn url_scheme_classification_is_conservative() {
        assert_eq!(sponsor_url_scheme("https://x.com"), UrlScheme::Https);
        assert_eq!(sponsor_url_scheme("http://x.com"), UrlScheme::Http);
        assert_eq!(
            sponsor_url_scheme("tg://resolve?domain=x"),
            UrlScheme::Telegram
        );
        assert_eq!(sponsor_url_scheme("t.me/example"), UrlScheme::Telegram);
        assert_eq!(sponsor_url_scheme("example.com"), UrlScheme::Https);
        assert_eq!(sponsor_url_scheme("example.com:8080"), UrlScheme::Https);
        assert_eq!(sponsor_url_scheme("mailto:a@b.c"), UrlScheme::Unsupported);
        assert_eq!(
            sponsor_url_scheme("javascript:void(0)"),
            UrlScheme::Unsupported
        );
        assert_eq!(sponsor_url_scheme("ftp://host"), UrlScheme::Unsupported);
        assert_eq!(sponsor_url_scheme(""), UrlScheme::Unsupported);
        assert_eq!(sponsor_url_scheme("   "), UrlScheme::Unsupported);
    }

    #[test]
    fn sponsor_click_returns_typed_intents_and_never_auto_opens() {
        let card = make_text_card(1, 2);
        let view = SponsoredCardView {
            card: &card,
            width: 320.0,
            from_fullscreen: false,
        };
        let intents = sponsor_click_intents(&view);
        assert!(intents.iter().any(|i| matches!(
            i,
            SponsoredIntent::ClickSponsor {
                chat_id: 1,
                message_id: 2,
                is_media_click: false,
                from_fullscreen: false
            }
        )));
        assert!(intents.iter().any(|i| matches!(i, SponsoredIntent::OpenSponsor { chat_id: 1, message_id: 2, url, } if url == "https://example.com")));

        // Unsafe scheme: typed unsupported, no open.
        let mut c = make_text_card(1, 2);
        c.sponsor_url = "mailto:x@y.z".to_string();
        let view = SponsoredCardView {
            card: &c,
            width: 320.0,
            from_fullscreen: true,
        };
        let intents = sponsor_click_intents(&view);
        assert!(intents.iter().any(|i| matches!(i, SponsoredIntent::UnsupportedSponsorUrl { url, scheme, .. } if url == "mailto:x@y.z" && scheme == "mailto")));
        assert!(
            !intents
                .iter()
                .any(|i| matches!(i, SponsoredIntent::OpenSponsor { .. }))
        );
        assert!(intents.iter().any(|i| matches!(
            i,
            SponsoredIntent::ClickSponsor {
                from_fullscreen: true,
                ..
            }
        )));

        // Empty URL: only a click intent (no open, not unsupported).
        let mut c = make_text_card(1, 2);
        c.sponsor_url = "".to_string();
        let view = SponsoredCardView {
            card: &c,
            width: 320.0,
            from_fullscreen: false,
        };
        let intents = sponsor_click_intents(&view);
        assert_eq!(intents.len(), 1);
        assert!(matches!(intents[0], SponsoredIntent::ClickSponsor { .. }));
    }

    #[test]
    fn stream_media_gating_blocks_missing_texture() {
        let media = make_media_card();
        assert!(media.is_blocked());
        assert!(media.has_media());
        let mut ready = media.clone();
        ready.media_texture = Some(sample_texture_id());
        assert!(!ready.is_blocked());
        let text = make_text_card(1, 2);
        assert!(!text.is_blocked());
    }

    #[test]
    fn full_visibility_is_geometric_and_foreground_only() {
        let clip = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(400.0, 400.0));
        let inside = egui::Rect::from_min_max(egui::pos2(10.0, 10.0), egui::pos2(300.0, 300.0));
        assert!(is_fully_visible(inside, clip, true));

        // Clipped at any edge -> not fully visible.
        let clipped_right =
            egui::Rect::from_min_max(egui::pos2(10.0, 10.0), egui::pos2(450.0, 300.0));
        assert!(!is_fully_visible(clipped_right, clip, true));
        let clipped_top =
            egui::Rect::from_min_max(egui::pos2(0.0, -10.0), egui::pos2(300.0, 300.0));
        assert!(!is_fully_visible(clipped_top, clip, true));

        // Background pane -> never visible, even if fully contained.
        assert!(!is_fully_visible(inside, clip, false));

        // Empty / untouched rect -> not visible.
        assert!(!is_fully_visible(egui::Rect::NOTHING, clip, true));
        assert!(!is_fully_visible(
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(0.0, 0.0)),
            clip,
            true
        ));
    }

    #[test]
    fn media_click_intents_mark_media_click_and_report_intent_preserves_ids() {
        let card = make_text_card(42, 99);
        let view = SponsoredCardView {
            card: &card,
            width: 320.0,
            from_fullscreen: false,
        };
        assert!(matches!(
            media_click_intents(&view)[0],
            SponsoredIntent::ClickSponsor {
                chat_id: 42,
                message_id: 99,
                is_media_click: true,
                from_fullscreen: false
            }
        ));
        assert!(matches!(
            report_intent(42, 99),
            SponsoredIntent::Report {
                chat_id: 42,
                message_id: 99
            }
        ));
        assert!(matches!(
            action_click_intents(&view)[0],
            SponsoredIntent::ClickSponsor {
                is_media_click: false,
                ..
            }
        ));
    }

    // --------------------------------------------------- headless egui card

    fn render_card(card: &SponsoredCard, script: &[Vec<egui::Event>]) -> SponsoredCardRender {
        let ctx = egui::Context::default();
        let mut last = None;
        for events in script {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events: events.clone(),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let view = SponsoredCardView {
                        card,
                        width: DEFAULT_CARD_WIDTH,
                        from_fullscreen: false,
                    };
                    last = Some(show_sponsored_card(ui, &view));
                });
            });
        }
        last.expect("card should render")
    }

    fn click_events(pos: egui::Pos2) -> Vec<Vec<egui::Event>> {
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // Hover frame first (establishes pointer inside), then press, then release.
        vec![
            vec![egui::Event::PointerMoved(pos)],
            vec![egui::Event::PointerMoved(pos), press(true)],
            vec![press(false)],
        ]
    }

    #[test]
    fn headless_text_card_renders_displayable_and_clicky() {
        let card = make_text_card(1, 2);
        let r = render_card(&card, &[vec![]]);
        assert!(r.displayable);
        assert!(r.rect != egui::Rect::NOTHING && r.rect.width() > 0.0 && r.rect.height() > 0.0);
        let btn = r.action_button_rect.expect("action button should be drawn");
        assert!(r.report_rect.is_some());

        // Click the action button -> ClickSponsor intent.
        let r2 = render_card(&card, &click_events(btn.center()));
        assert!(r2.intents.iter().any(|i| matches!(
            i,
            SponsoredIntent::ClickSponsor {
                chat_id: 1,
                message_id: 2,
                is_media_click: false,
                ..
            }
        )));
    }

    #[test]
    fn headless_media_blocked_never_displays() {
        let card = make_media_card(); // media, no texture
        let r = render_card(&card, &[vec![]]);
        assert!(
            !r.displayable,
            "media ad without a texture must not be displayed"
        );
        assert_eq!(r.rect, egui::Rect::NOTHING);
        assert!(r.intents.is_empty());
    }

    #[test]
    fn headless_media_ready_displays_and_media_click_is_typed() {
        let mut card = make_media_card();
        card.media_texture = Some(sample_texture_id());
        let r = render_card(&card, &[vec![]]);
        assert!(r.displayable);
        let media = r.media_rect.expect("media should draw");
        let r2 = render_card(&card, &click_events(media.center()));
        assert!(r2.intents.iter().any(|i| matches!(
            i,
            SponsoredIntent::ClickSponsor {
                is_media_click: true,
                ..
            }
        )));
    }

    #[test]
    fn headless_sponsor_link_click_emits_open_sponsor() {
        let card = make_text_card(1, 2);
        let r = render_card(&card, &[vec![]]);
        let sponsor = r.sponsor_rect.expect("sponsor link should draw");
        let r2 = render_card(&card, &click_events(sponsor.center()));
        assert!(r2.intents.iter().any(|i| matches!(i, SponsoredIntent::OpenSponsor { url, .. } if url == "https://example.com")));
    }

    #[test]
    fn headless_report_button_click_emits_report() {
        let card = make_text_card(1, 2);
        let r = render_card(&card, &[vec![]]);
        let report = r.report_rect.expect("report button should draw");
        let r2 = render_card(&card, &click_events(report.center()));
        assert!(r2.intents.iter().any(|i| matches!(
            i,
            SponsoredIntent::Report {
                chat_id: 1,
                message_id: 2
            }
        )));
    }

    #[test]
    fn report_options_resend_chosen_option_bytes() {
        let option = sponsored::ReportOption {
            id_b64: "Zm9v".to_string(), // base64 "foo"
            text: "Abuse".to_string(),
        };
        let intent = report_option_intent(1, 2, &option);
        assert!(
            matches!(intent, SponsoredIntent::ReportOption { chat_id: 1, message_id: 2, option_id } if option_id == b"foo")
        );
    }
}
