//! Typed parser for Telegram link previews (`messageText.link_preview`).
//!
//! This is a **display-only** slice for the server-provided link preview that TDLib
//! already resolves for a `messageText` message. It never crawls or fetches the URL
//! itself and never decodes untrusted bytes: it only reads the `linkPreview` /
//! `LinkPreviewType` payload Telegram supplied, and returns typed media references
//! (photo / video / animation / document) plus friendly human metadata.
//!
//! # Gating
//! A preview is only surfaced when the outer message is **not** self-destructing and
//! **not** ephemeral (mirrors `media::parse_save_signals`' expiry/ephemeral rules), so
//! an auto-destroying message's preview is never shown or decoded. There is no
//! spoiler/secret concept on a plain `messageText` link preview.
//!
//! # Trust posture
//! * Only a `linkPreview` object with `@type == "linkPreview"` is accepted.
//! * Every media reference requires a **positive, i32-bounded** TDLib `file.id` and
//!   **sane** (positive, bounded) dimensions; malformed entries (non-positive id,
//!   non-positive/oversized dimensions) are dropped, never trusted.
//! * Photos are selected **near the inline size** rather than as an arbitrary largest,
//!   so a reasonable display resolution is chosen instead of a possibly huge original.
//! * Unsupported `LinkPreviewType` values still yield friendly metadata
//!   (site name / title / description) with `media == None`; only types we can render
//!   produce a media reference.
//! * `LinkPreview` itself is never re-parsed from the URL — TDLib did that for us.
//!
//! Pinned schema (`td_api.tl`): `messageText text:formattedText link_preview:linkPreview`,
//! `linkPreview url:string display_url:string site_name:string title:string description:formattedText author:string type:LinkPreviewType ...`,
//! and the `linkPreviewType*` constructors.

//! This module is wired into `parse.rs` to turn a TDLib-provided link preview into a
//! bounded timeline card (static raster preview + text attribution). A few items remain
//! intentionally unused until further integration (e.g. document ref fields), so the
//! `#![allow(dead_code)]` stays to keep the build warning-free.
#![allow(dead_code)]

use serde_json::Value;

/// Upper bound for a TDLib `file.id` (it is an `int32`); any larger value is not a
/// genuine TDLib handle and is rejected.
pub const MAX_FILE_ID: i64 = i32::MAX as i64;

/// Upper bound for a renderable photo/video/animation dimension in pixels. Anything
/// larger is an implausible metadata value and is not selected.
pub const MAX_DIMENSION: i64 = 100_000;

/// Target longest side (pixels) for choosing an inline photo size. We prefer the
/// smallest size that is at least this large; if none qualify we fall back to the
/// largest available, rather than blindly picking the absolute largest.
pub const INLINE_PHOTO_TARGET: i64 = 256;

/// A typed reference to a photo we can render from a positive TDLib file id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoRef {
    pub file_id: i64,
    pub width: i64,
    pub height: i64,
}

/// A typed reference to a video we can render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoRef {
    pub file_id: i64,
    pub width: i64,
    pub height: i64,
    pub duration: i64,
    /// The video file size in bytes (from the embedded `file.size`); `0` means unknown.
    pub size: i64,
    pub is_mp4: bool,
    /// A static cover photo TDLib supplied (for `linkPreviewTypeVideo`), if any. Used as the
    /// timeline's static preview when the video is not inlined/played.
    pub cover: Option<PhotoRef>,
}

/// A typed reference to an animation we can render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimationRef {
    pub file_id: i64,
    pub width: i64,
    pub height: i64,
    pub duration: i64,
    /// The animation file size in bytes (from the embedded `file.size`); `0` means unknown.
    pub size: i64,
    pub format: Option<super::playback_source::InlineFormat>,
    /// A static thumbnail photo TDLib supplied (for `linkPreviewTypeEmbeddedAnimationPlayer`),
    /// if any. Used as the timeline's static preview.
    pub thumbnail: Option<PhotoRef>,
}

/// A typed reference to a document from a link preview (full document metadata is
/// handled by [`crate::telegram::document`]; this is the minimal displayable ref).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentRef {
    pub file_id: i64,
    pub file_name: String,
    pub mime_type: String,
    pub size: i64,
}

/// One album item from a `linkPreviewTypeAlbum`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlbumItem {
    Photo(PhotoRef),
    Video(VideoRef),
}

/// A media album from a link preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Album {
    pub items: Vec<AlbumItem>,
    pub caption: String,
}

/// The media a link preview carries, when any is renderable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkMediaKind {
    Photo(PhotoRef),
    Video(VideoRef),
    Animation(AnimationRef),
    Document(DocumentRef),
    Album(Album),
}

impl LinkMediaKind {
    /// The best static image ref for a timeline preview: the photo itself, a video/animation
    /// cover thumbnail, or the first album photo. Document links have no static image.
    /// Used to build a bounded raster preview — never to fetch the URL.
    #[must_use]
    pub fn static_photo(&self) -> Option<PhotoRef> {
        match self {
            LinkMediaKind::Photo(p) => Some(p.clone()),
            LinkMediaKind::Video(v) => v.cover.clone(),
            LinkMediaKind::Animation(a) => a.thumbnail.clone(),
            LinkMediaKind::Album(album) => album.items.iter().find_map(|item| match item {
                AlbumItem::Photo(p) => Some(p.clone()),
                AlbumItem::Video(_) => None,
            }),
            LinkMediaKind::Document(_) => None,
        }
    }
}

/// A parsed link preview: friendly metadata plus an optional typed media reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkMedia {
    pub url: String,
    pub display_url: String,
    pub site_name: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub(super) youtube: Option<super::youtube::VideoId>,
    /// `None` when the preview type is unsupported (friendly metadata only).
    pub media: Option<LinkMediaKind>,
}

impl LinkMedia {
    /// Keep source names and captions, never Telegram's resolved delivery URL.
    /// The link the sender typed remains in the message itself.
    pub fn attribution(&self) -> String {
        let label = |text: &str, limit| {
            let text = text.trim();
            if text.is_empty()
                || text == self.display_url.trim()
                || text == self.url.trim()
                || text.contains("://")
                || text
                    .get(..4)
                    .is_some_and(|start| start.eq_ignore_ascii_case("www."))
                || (text.contains('/') && text.split_whitespace().count() == 1)
            {
                return None;
            }
            let mut words = text
                .split_whitespace()
                .flat_map(|word| word.chars().chain([' ']));
            let mut result: String = words.by_ref().take(limit).collect();
            result.truncate(result.trim_end().len());
            if words.any(|ch| !ch.is_whitespace()) {
                result.push('…');
            }
            Some(result)
        };
        let site = label(&self.site_name, 48);
        let title = label(&self.title, 110);
        match (site, title) {
            (Some(site), Some(title)) if site != title => format!("{site} · {title}"),
            (Some(label), _) | (_, Some(label)) => label,
            (None, None) => label(&self.author, 48).unwrap_or_default(),
        }
    }
}

/// Whether the outer `message` should have its link preview shown: not expiring and
/// not ephemeral. A `messageText` link preview has no spoiler/secret dimension here.
///
/// This deliberately does **not** require `can_be_saved`: a preview is a display-only
/// affordance, so it is shown even when the message is not saveable (unlike a document
/// export, which gates on `can_be_saved`). The strict expiry/ephemeral gate is reused
/// from the canonical [`crate::telegram::media::parse_save_signals`], so it fails closed
/// on missing/unreadable expiry timers and on zero-size/unknown signals.
pub fn message_eligible(message: &Value) -> bool {
    let signals = super::media::parse_save_signals(message);
    !signals.expiring && !signals.ephemeral
}

/// Parse a link preview from a full `message` object. Returns `None` when the message
/// is expiring/ephemeral, is not `messageText`, or carries no (non-null) `link_preview`.
pub fn parse_link_preview(message: &Value) -> Option<LinkMedia> {
    if !message_eligible(message) {
        return None;
    }
    let content = message.get("content")?;
    if type_str(content) != Some("messageText") {
        return None;
    }
    let preview = content.get("link_preview")?;
    if preview.is_null() {
        return None;
    }
    parse_preview(preview)
}

/// Parse an already-extracted `linkPreview` object (no message gate). `None` when it is
/// not a `linkPreview` object.
pub fn parse_preview(preview: &Value) -> Option<LinkMedia> {
    if type_str(preview) != Some("linkPreview") {
        return None;
    }
    let url = str_at(preview, "url").unwrap_or("").to_string();
    let youtube = super::youtube::parse(&url).or_else(|| {
        let player = preview.get("type")?;
        (type_str(player) == Some("linkPreviewTypeEmbeddedVideoPlayer"))
            .then(|| super::youtube::parse(str_at(player, "url")?))
            .flatten()
    });
    let Some(media) = preview_media(preview) else {
        // Friendly metadata only for unsupported types; still a valid preview.
        return Some(friendly_only(preview, url, youtube));
    };
    Some(LinkMedia {
        url,
        display_url: str_at(preview, "display_url").unwrap_or("").to_string(),
        site_name: str_at(preview, "site_name").unwrap_or("").to_string(),
        title: str_at(preview, "title").unwrap_or("").to_string(),
        description: formatted_text(preview.get("description")).unwrap_or_default(),
        author: str_at(preview, "author").unwrap_or("").to_string(),
        youtube,
        media: Some(media),
    })
}

fn friendly_only(
    preview: &Value,
    url: String,
    youtube: Option<super::youtube::VideoId>,
) -> LinkMedia {
    LinkMedia {
        url,
        display_url: str_at(preview, "display_url").unwrap_or("").to_string(),
        site_name: str_at(preview, "site_name").unwrap_or("").to_string(),
        title: str_at(preview, "title").unwrap_or("").to_string(),
        description: formatted_text(preview.get("description")).unwrap_or_default(),
        author: str_at(preview, "author").unwrap_or("").to_string(),
        youtube,
        media: None,
    }
}

#[cfg(test)]
#[test]
fn attribution_excludes_cdn_url_and_bounds_human_labels() {
    let cdn = format!("cdn.example.net/files/video.mp4?token={}", "a".repeat(800));
    let mut link = parse_preview(&serde_json::json!({
        "@type": "linkPreview", "url": format!("https://{cdn}"), "display_url": cdn
    }))
    .unwrap();
    assert!(link.attribution().is_empty());
    link.title = cdn;
    link.site_name = "  Instagram\n Video  ".into();
    assert_eq!(link.attribution(), "Instagram Video");
    link.title = "長".repeat(500);
    let label = link.attribution();
    assert!(label.starts_with("Instagram Video · "));
    assert!(label.ends_with('…'));
    assert!(label.chars().count() <= 161);
}

/// Inspect the `LinkPreviewType` payload and produce a typed media reference.
fn preview_media(preview: &Value) -> Option<LinkMediaKind> {
    let ty = preview.get("type")?;
    let name = type_str(ty)?;
    match name {
        "linkPreviewTypePhoto"
        | "linkPreviewTypeArticle"
        | "linkPreviewTypeApp"
        | "linkPreviewTypeWebApp" => {
            let photo = photo_from(ty.get("photo")?)?;
            Some(LinkMediaKind::Photo(photo))
        }
        "linkPreviewTypeVideo" => {
            // Prefer a renderable video, carrying its cover photo so the timeline can show a
            // static preview; fall back to the cover photo only (no video).
            let cover = ty.get("cover").and_then(photo_from);
            let mut video = ty.get("video").and_then(video_from);
            if let Some(v) = &mut video {
                v.cover = cover.clone().or(v.cover.take());
            }
            video
                .map(LinkMediaKind::Video)
                .or_else(|| cover.map(LinkMediaKind::Photo))
        }
        "linkPreviewTypeAnimation" => {
            let a = animation_from(ty.get("animation")?)?;
            Some(LinkMediaKind::Animation(a))
        }
        "linkPreviewTypeDocument" => {
            let d = document_from(ty.get("document")?)?;
            Some(LinkMediaKind::Document(d))
        }
        "linkPreviewTypeEmbeddedVideoPlayer" => {
            let thumb = ty.get("thumbnail").and_then(photo_from);
            let mut video = ty.get("video").and_then(video_from);
            if let Some(v) = &mut video {
                v.cover = thumb.clone().or(v.cover.take());
            }
            video
                .map(LinkMediaKind::Video)
                .or_else(|| thumb.map(LinkMediaKind::Photo))
        }
        "linkPreviewTypeEmbeddedAnimationPlayer" => {
            let thumb = ty.get("thumbnail").and_then(photo_from);
            if let Some(mut a) = ty.get("animation").and_then(animation_from) {
                a.thumbnail = thumb.clone().or(a.thumbnail.take());
                Some(LinkMediaKind::Animation(a))
            } else {
                thumb.map(LinkMediaKind::Photo)
            }
        }
        "linkPreviewTypeVideoNote" => {
            // A video note is a video with a square, circular-consistent frame; treat
            // it as a video reference only if we can positively resolve its file and
            // its (square) length is sane.
            let vn = ty.get("video_note")?;
            let file = vn.get("video")?;
            let file_id = positive_file_id(file)?;
            let length = sane_dim(i64_at(vn, "length").unwrap_or(0))?;
            Some(LinkMediaKind::Video(VideoRef {
                file_id,
                width: length,
                height: length,
                duration: i64_at(vn, "duration").unwrap_or(0).max(0),
                size: file_size(file),
                is_mp4: true,
                cover: None,
            }))
        }
        "linkPreviewTypeAlbum" => {
            let album = album_from(ty)?;
            Some(LinkMediaKind::Album(album))
        }
        _ => None,
    }
}

fn video_from(video: &Value) -> Option<VideoRef> {
    if type_str(video) != Some("video") {
        return None;
    }
    let file = video.get("video")?;
    let file_id = positive_file_id(file)?;
    let width = sane_dim(i64_at(video, "width").unwrap_or(0))?;
    let height = sane_dim(i64_at(video, "height").unwrap_or(0))?;
    Some(VideoRef {
        file_id,
        width,
        height,
        duration: i64_at(video, "duration").unwrap_or(0).max(0),
        size: file_size(file),
        is_mp4: str_at(video, "mime_type") == Some("video/mp4"),
        cover: video.get("thumbnail").and_then(static_thumbnail),
    })
}

fn animation_from(anim: &Value) -> Option<AnimationRef> {
    if type_str(anim) != Some("animation") {
        return None;
    }
    let file = anim.get("animation")?;
    let file_id = positive_file_id(file)?;
    let width = sane_dim(i64_at(anim, "width").unwrap_or(0))?;
    let height = sane_dim(i64_at(anim, "height").unwrap_or(0))?;
    Some(AnimationRef {
        file_id,
        width,
        height,
        duration: i64_at(anim, "duration").unwrap_or(0).max(0),
        size: file_size(file),
        format: match str_at(anim, "mime_type") {
            Some("image/gif") => Some(super::playback_source::InlineFormat::Gif),
            Some("video/mp4") => Some(super::playback_source::InlineFormat::Mp4),
            _ => None,
        },
        thumbnail: anim.get("thumbnail").and_then(static_thumbnail),
    })
}

fn static_thumbnail(value: &Value) -> Option<PhotoRef> {
    let thumb = super::raster::thumbnail_from_obj(value)?;
    Some(PhotoRef {
        file_id: thumb.file_id.into(),
        width: thumb.width.into(),
        height: thumb.height.into(),
    })
}

/// Pick a photo size for inline display. Requires a positive, i32-bounded file id and
/// sane (positive, bounded) dimensions on each candidate. We prefer the smallest size
/// whose longest side is at least [`INLINE_PHOTO_TARGET`] (a near-inline resolution),
/// breaking ties by larger area; if no size reaches the target we fall back to the
/// largest available size (never silently returning `None` when a photo exists).
fn photo_from(photo: &Value) -> Option<PhotoRef> {
    if type_str(photo) != Some("photo") {
        return None;
    }
    let sizes = photo.get("sizes")?.as_array()?;
    let mut best_above: Option<(i64, i64, PhotoRef)> = None; // (effective, area, ref)
    let mut best_fallback: Option<(i64, PhotoRef)> = None; // (area, ref)
    for size in sizes {
        if type_str(size) != Some("photoSize") {
            continue;
        }
        let Some(file) = size.get("photo") else {
            continue;
        };
        let Some(file_id) = positive_file_id(file) else {
            continue;
        };
        let Some(width) = sane_dim(i64_at(size, "width").unwrap_or(0)) else {
            continue;
        };
        let Some(height) = sane_dim(i64_at(size, "height").unwrap_or(0)) else {
            continue;
        };
        let area = width.saturating_mul(height);
        let effective = width.max(height);
        let candidate = PhotoRef {
            file_id,
            width,
            height,
        };
        if effective >= INLINE_PHOTO_TARGET {
            let better = match best_above {
                Some((e, a, _)) => effective < e || (effective == e && area > a),
                None => true,
            };
            if better {
                best_above = Some((effective, area, candidate));
            }
        } else {
            let better = best_fallback.as_ref().is_none_or(|(a, _)| area > *a);
            if better {
                best_fallback = Some((area, candidate));
            }
        }
    }
    best_above
        .map(|(_, _, r)| r)
        .or_else(|| best_fallback.map(|(_, r)| r))
}

fn document_from(doc: &Value) -> Option<DocumentRef> {
    if type_str(doc) != Some("document") {
        return None;
    }
    let file = doc.get("document")?;
    let file_id = positive_file_id(file)?;
    Some(DocumentRef {
        file_id,
        file_name: str_at(doc, "file_name").unwrap_or("").to_string(),
        mime_type: str_at(doc, "mime_type").unwrap_or("").to_string(),
        size: i64_at(file, "size").unwrap_or(0),
    })
}

fn album_from(ty: &Value) -> Option<Album> {
    let items = ty.get("media")?.as_array()?;
    let mut out = Vec::new();
    for item in items {
        match type_str(item) {
            Some("linkPreviewAlbumMediaPhoto") => {
                if let Some(p) = photo_from(item.get("photo")?) {
                    out.push(AlbumItem::Photo(p));
                }
            }
            Some("linkPreviewAlbumMediaVideo") => {
                if let Some(v) = video_from(item.get("video")?) {
                    out.push(AlbumItem::Video(v));
                }
            }
            _ => {}
        }
    }
    Some(Album {
        items: out,
        caption: str_at(ty, "caption").unwrap_or("").to_string(),
    })
}

/// `formattedText.text` as a plain string; `""` when absent/malformed.
fn formatted_text(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if type_str(v) != Some("formattedText") {
        return None;
    }
    Some(str_at(v, "text").unwrap_or("").to_string())
}

/// Read `file.size` (int53) as a byte count; `0` means unknown/empty.
fn file_size(file: &Value) -> i64 {
    file.get("size").and_then(Value::as_i64).unwrap_or(0)
}

/// Require a `file` object whose `id` is a positive TDLib file id within the `int32`
/// range (a genuine TDLib handle).
fn positive_file_id(file: &Value) -> Option<i64> {
    if type_str(file) != Some("file") {
        return None;
    }
    let id = file.get("id")?.as_i64()?;
    ((1..=MAX_FILE_ID).contains(&id)).then_some(id)
}

/// A sane renderable dimension: strictly positive and bounded by [`MAX_DIMENSION`].
fn sane_dim(value: i64) -> Option<i64> {
    ((1..=MAX_DIMENSION).contains(&value)).then_some(value)
}

fn type_str(value: &Value) -> Option<&str> {
    value.get("@type")?.as_str()
}

fn str_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn i64_at(value: &Value, key: &str) -> Option<i64> {
    value.get(key)?.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base_message() -> serde_json::Value {
        json!({
            "@type": "message",
            "id": 1, "chat_id": 5, "date": 1, "is_outgoing": false,
            "can_be_saved": true,
            "self_destruct_in": 0.0, "auto_delete_in": 0.0, "ephemeral_message_id": 0,
        })
    }

    fn content_with(preview: serde_json::Value) -> serde_json::Value {
        let mut m = base_message();
        m["content"] = json!({ "@type": "messageText", "link_preview": preview });
        m
    }

    fn simple_preview(kind: &str, ty: serde_json::Value) -> serde_json::Value {
        json!({
            "@type": "linkPreview",
            "url": "https://example.com/a",
            "display_url": "example.com/a",
            "site_name": "Example",
            "title": "A thing",
            "description": {"@type": "formattedText", "text": "It is a thing."},
            "author": "Author",
            "type": {"@type": kind, "photo": ty, "video": ty, "animation": ty, "document": ty},
        })
    }

    #[test]
    fn parses_photo_preview_near_inline_size() {
        // Sizes span thumbnails to originals; the inline pick must select the one
        // closest above the inline target (256), not the absolute largest (1024).
        let preview = json!({
            "@type": "linkPreview",
            "url": "https://example.com/a", "display_url": "example.com/a",
            "site_name": "Example", "title": "A thing",
            "description": {"@type": "formattedText", "text": "It is a thing."},
            "author": "Author",
            "type": {"@type": "linkPreviewTypePhoto", "photo": {
                "@type": "photo",
                "sizes": [
                    {"@type": "photoSize", "type": "t", "width": 100, "height": 100,
                     "photo": {"@type": "file", "id": 1}},
                    {"@type": "photoSize", "type": "m", "width": 256, "height": 256,
                     "photo": {"@type": "file", "id": 2}},
                    {"@type": "photoSize", "type": "l", "width": 512, "height": 512,
                     "photo": {"@type": "file", "id": 3}},
                    {"@type": "photoSize", "type": "x", "width": 1024, "height": 1024,
                     "photo": {"@type": "file", "id": 4}},
                ],
            }},
        });
        let media = parse_link_preview(&content_with(preview)).unwrap();
        assert_eq!(media.site_name, "Example");
        assert_eq!(media.title, "A thing");
        assert_eq!(media.description, "It is a thing.");
        assert_eq!(media.url, "https://example.com/a");
        match media.media {
            Some(LinkMediaKind::Photo(p)) => {
                assert_eq!(
                    p.file_id, 2,
                    "must pick the near-inline size, not the largest"
                );
                assert_eq!((p.width, p.height), (256, 256));
            }
            other => panic!("expected Photo, got {other:?}"),
        }
    }

    #[test]
    fn photo_pick_falls_back_to_largest_when_all_below_target() {
        let preview = json!({
            "@type": "linkPreview",
            "url": "https://example.com/a", "display_url": "example.com/a",
            "site_name": "Ex", "title": "", "description": null, "author": "",
            "type": {"@type": "linkPreviewTypePhoto", "photo": {
                "@type": "photo",
                "sizes": [
                    {"@type": "photoSize", "type": "t", "width": 50, "height": 50,
                     "photo": {"@type": "file", "id": 1}},
                    {"@type": "photoSize", "type": "m", "width": 200, "height": 200,
                     "photo": {"@type": "file", "id": 2}},
                ],
            }},
        });
        let media = parse_link_preview(&content_with(preview)).unwrap();
        match media.media {
            Some(LinkMediaKind::Photo(p)) => assert_eq!(p.file_id, 2, "fallback picks the largest"),
            other => panic!("expected Photo, got {other:?}"),
        }
    }

    #[test]
    fn bounds_reject_oversized_ids_and_dimensions() {
        // A file id beyond the int32 range is not a genuine TDLib handle.
        let over_id = json!({
            "@type": "linkPreview", "url": "https://x", "display_url": "x",
            "site_name": "", "title": "", "description": null, "author": "",
            "type": {"@type": "linkPreviewTypeVideo", "video": {
                "@type": "video", "width": 640, "height": 360, "duration": 5,
                "video": {"@type": "file", "id": i32::MAX as i64 + 1},
            }},
        });
        let m = parse_link_preview(&content_with(over_id)).unwrap();
        assert!(m.media.is_none(), "oversized file id must be rejected");

        // An implausible dimension is not selected.
        let over_dim = json!({
            "@type": "linkPreview", "url": "https://x", "display_url": "x",
            "site_name": "", "title": "", "description": null, "author": "",
            "type": {"@type": "linkPreviewTypeAnimation", "animation": {
                "@type": "animation", "width": 200_000, "height": 200_000, "duration": 5,
                "animation": {"@type": "file", "id": 9},
            }},
        });
        let m2 = parse_link_preview(&content_with(over_dim)).unwrap();
        assert!(m2.media.is_none(), "oversized dimension must be rejected");
    }

    #[test]
    fn link_display_does_not_require_can_be_saved() {
        // A preview is a display-only affordance: even without `can_be_saved` (absent
        // or false) it must still be shown, unlike a document export.
        let mut m = base_message();
        m.as_object_mut().unwrap().remove("can_be_saved");
        m["content"] = json!({ "@type": "messageText", "link_preview": simple_preview(
            "linkPreviewTypePhoto",
            json!({"@type": "photo", "sizes": [
                {"@type": "photoSize", "type": "m", "width": 256, "height": 256,
                 "photo": {"@type": "file", "id": 1}}]})
        )});
        assert!(
            parse_link_preview(&m).is_some(),
            "link display must not require can_be_saved"
        );

        let mut m2 = base_message();
        m2["can_be_saved"] = json!(false);
        m2["content"] = json!({ "@type": "messageText", "link_preview": simple_preview(
            "linkPreviewTypePhoto",
            json!({"@type": "photo", "sizes": [
                {"@type": "photoSize", "type": "m", "width": 256, "height": 256,
                 "photo": {"@type": "file", "id": 1}}]})
        )});
        assert!(parse_link_preview(&m2).is_some());
    }

    #[test]
    fn video_note_is_treated_as_video() {
        let preview = json!({
            "@type": "linkPreview",
            "url": "https://example.com/vn",
            "display_url": "example.com/vn",
            "site_name": "Ex", "title": "", "description": null,
            "author": "",
            "type": {
                "@type": "linkPreviewTypeVideoNote",
                "video_note": {
                    "@type": "videoNote", "length": 240, "duration": 3,
                    "video": {"@type": "file", "id": 77},
                },
            },
        });
        let media = parse_link_preview(&content_with(preview)).unwrap();
        match media.media {
            Some(LinkMediaKind::Video(v)) => {
                assert_eq!(v.file_id, 77);
                assert_eq!(v.duration, 3);
            }
            other => panic!("expected Video, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_type_yields_friendly_metadata_only() {
        let preview = json!({
            "@type": "linkPreview",
            "url": "https://t.me/somechat",
            "display_url": "t.me/somechat",
            "site_name": "Telegram",
            "title": "Some chat",
            "description": {"@type": "formattedText", "text": "A chat."},
            "author": "",
            "type": {"@type": "linkPreviewTypeMessage"},
        });
        let media = parse_link_preview(&content_with(preview)).unwrap();
        assert_eq!(media.site_name, "Telegram");
        assert_eq!(media.title, "Some chat");
        assert_eq!(media.description, "A chat.");
        assert!(media.media.is_none(), "no renderable media");
    }

    #[test]
    fn album_parses_photos_and_videos() {
        let preview = json!({
            "@type": "linkPreview",
            "url": "https://example.com/album", "display_url": "example.com/album",
            "site_name": "Ex", "title": "Album", "description": null, "author": "",
            "type": {
                "@type": "linkPreviewTypeAlbum",
                "caption": "summer",
                "media": [
                    {"@type": "linkPreviewAlbumMediaPhoto",
                     "photo": {"@type": "photo", "sizes": [
                        {"@type": "photoSize", "type": "m", "width": 100, "height": 100,
                         "photo": {"@type": "file", "id": 5}}]}},
                    {"@type": "linkPreviewAlbumMediaVideo",
                     "video": {"@type": "video", "width": 640, "height": 360, "duration": 9,
                               "video": {"@type": "file", "id": 6}}},
                ],
            },
        });
        let media = parse_link_preview(&content_with(preview)).unwrap();
        match media.media {
            Some(LinkMediaKind::Album(a)) => {
                assert_eq!(a.caption, "summer");
                assert_eq!(a.items.len(), 2);
                assert_eq!(
                    a.items[0],
                    AlbumItem::Photo(PhotoRef {
                        file_id: 5,
                        width: 100,
                        height: 100
                    })
                );
                match &a.items[1] {
                    AlbumItem::Video(v) => assert_eq!(v.file_id, 6),
                    other => panic!("expected video, got {other:?}"),
                }
            }
            other => panic!("expected Album, got {other:?}"),
        }
    }

    #[test]
    fn expiring_or_ephemeral_message_gates_preview() {
        let mut m = base_message();
        m["self_destruct_in"] = json!(10.0);
        m["content"] = json!({ "@type": "messageText", "link_preview": simple_preview(
            "linkPreviewTypePhoto",
            json!({"@type": "photo", "sizes": [
                {"@type": "photoSize", "type": "m", "width": 1, "height": 1,
                 "photo": {"@type": "file", "id": 1}}]})
        )});
        assert!(
            parse_link_preview(&m).is_none(),
            "expiring messages must hide preview"
        );
    }

    #[test]
    fn non_text_content_and_missing_preview_are_none() {
        let mut m = base_message();
        m["content"] = json!({ "@type": "messagePhoto" });
        assert!(parse_link_preview(&m).is_none());

        let mut m2 = base_message();
        m2["content"] = json!({ "@type": "messageText", "link_preview": null });
        assert!(parse_link_preview(&m2).is_none());
    }

    #[test]
    fn message_eligible_accepts_clean_message() {
        let m = base_message();
        assert!(message_eligible(&m));
        let mut exp = base_message();
        exp["auto_delete_in"] = json!(5.0);
        assert!(!message_eligible(&exp));
        let mut eph = base_message();
        eph["ephemeral_message_id"] = json!(3);
        assert!(!message_eligible(&eph));
    }
}
