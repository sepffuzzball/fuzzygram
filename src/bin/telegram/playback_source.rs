use serde_json::Value;
use std::path::PathBuf;

use super::media_prefs::AutoplayKind;
use super::{media, preview::TdFile, raster};

pub(crate) const AUTOPLAY_MAX_BYTES: i64 = 30_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InlineFormat {
    Gif,
    Mp4,
    /// An animated WebM/VP9 sticker (Telegram `StickerFormat::Webm`), decoded by the
    /// [`playback`](super::playback) player with the alpha plane preserved.
    Webm,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InlineSource {
    pub file_id: i32,
    pub format: InlineFormat,
    pub width: u32,
    pub height: u32,
    pub looping: bool,
    /// The motion-media kind this source belongs to, used to gate autoplay on the
    /// user's per-format switches.
    pub kind: AutoplayKind,
    /// Known byte size of the source, when the parser could determine it. `None`
    /// means an unknown size (allowed whenever the kind's switch is enabled).
    pub size: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TransferState {
    Waiting,
    Unavailable,
    Complete(PathBuf),
}

impl InlineSource {
    /// A finite transfer cap also applies when Telegram's initial size was an
    /// estimate. The limit is the caller-supplied value (already bounded to the
    /// fixed 30 MiB gate); the decoder must independently validate the resulting
    /// file.
    pub(crate) fn download(self, extra: &str, limit: i64) -> String {
        serde_json::json!({
            "@type": "downloadFile", "file_id": self.file_id,
            "priority": 1, "offset": 0, "limit": limit,
            "synchronous": false, "@extra": extra,
        })
        .to_string()
    }

    pub(crate) fn transfer(self, file: &TdFile) -> TransferState {
        if file.id != self.file_id {
            return TransferState::Waiting;
        }
        if file.size >= AUTOPLAY_MAX_BYTES
            || (file.download_offset == 0 && file.downloaded_prefix_size >= AUTOPLAY_MAX_BYTES)
        {
            return TransferState::Unavailable;
        }
        if !file.download_completed {
            return TransferState::Waiting;
        }
        if file.download_offset != 0 || file.size <= 0 || file.downloaded_prefix_size < file.size {
            return TransferState::Unavailable;
        }
        match file.local_path.as_deref().filter(|p| !p.is_empty()) {
            Some(path) => TransferState::Complete(PathBuf::from(path)),
            None => TransferState::Unavailable,
        }
    }
}

/// Playback is separate from saving; an ordinary viewed message need not be
/// forwardable. Refuse to autoplay if the size or viewing gates are unknown.
pub(crate) fn inline_source(message: &Value) -> Option<InlineSource> {
    let content = message.get("content")?;
    let signals = media::parse_save_signals(message);
    if signals.ephemeral || signals.expiring || !raster::content_reveal(content) {
        return None;
    }
    let (key, looping, kind) = match content.get("@type")?.as_str()? {
        "messageAnimation" => ("animation", true, AutoplayKind::Gif),
        "messageVideo" => ("video", false, AutoplayKind::Video),
        _ => return None,
    };
    let object = content.get(key)?;
    let format = match object.get("mime_type")?.as_str()? {
        "image/gif" if looping => InlineFormat::Gif,
        "video/mp4" => InlineFormat::Mp4,
        _ => return None,
    };
    let file = object.get(key)?;
    if file.get("@type")?.as_str()? != "file" {
        return None;
    }
    let size = file.get("size")?.as_i64()?;
    let estimated = file.get("expected_size")?.as_i64()?;
    let transfer_size = if size == 0 { estimated } else { size };
    if !(1..AUTOPLAY_MAX_BYTES).contains(&transfer_size) {
        return None;
    }
    let file_id = i32::try_from(file.get("id")?.as_i64()?).ok()?;
    let dimension = |key| {
        let n = u32::try_from(object.get(key)?.as_u64()?).ok()?;
        (1..=raster::MAX_DIM).contains(&n).then_some(n)
    };
    (file_id > 0).then_some(InlineSource {
        file_id,
        format,
        width: dimension("width")?,
        height: dimension("height")?,
        looping,
        kind,
        size: Some(transfer_size as u64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn video(bytes: i64) -> Value {
        json!({
            "@type": "message", "id": 42, "chat_id": 7,
            "self_destruct_in": 0, "auto_delete_in": 0, "ephemeral_message_id": 0,
            "content": {
                "@type": "messageVideo", "has_spoiler": false, "is_secret": false,
                "video": {
                    "mime_type": "video/mp4", "width": 640, "height": 360,
                    "video": {"@type": "file", "id": 17, "size": bytes, "expected_size": 0}
                }
            }
        })
    }

    #[test]
    fn inline_playback_requires_supported_media_size_and_visibility() {
        assert_eq!(
            inline_source(&video(AUTOPLAY_MAX_BYTES - 1))
                .unwrap()
                .format,
            InlineFormat::Mp4
        );
        assert!(inline_source(&video(AUTOPLAY_MAX_BYTES)).is_none());
        assert!(inline_source(&video(0)).is_none());
        let mut m = video(4096);
        m["content"]["has_spoiler"] = json!(true);
        assert!(inline_source(&m).is_none());
        m["content"]["has_spoiler"] = json!(false);
        m["ephemeral_message_id"] = json!(56);
        assert!(inline_source(&m).is_none());
    }

    #[test]
    fn telegram_animations_loop_with_either_gif_or_mp4_source() {
        let mut m = video(4096);
        let file = m["content"]["video"]["video"].take();
        m["content"] = json!({
            "@type": "messageAnimation", "has_spoiler":false, "is_secret":false,
            "animation": {"mime_type":"image/gif","width":32,"height":32,"animation":file}
        });
        let source = inline_source(&m).unwrap();
        assert_eq!(source.format, InlineFormat::Gif);
        assert!(source.looping);
        m["content"]["animation"]["mime_type"] = json!("video/mp4");
        assert_eq!(inline_source(&m).unwrap().format, InlineFormat::Mp4);
    }

    #[test]
    fn autoplay_never_decodes_a_partial_or_oversized_transfer() {
        let source = inline_source(&video(4096)).unwrap();
        let request: Value = serde_json::from_str(&source.download("fzm:9", 12345)).unwrap();
        assert_eq!(request["limit"], 12345);
        assert_eq!(request["file_id"], source.file_id);
        let mut file = TdFile {
            id: source.file_id,
            size: 4096,
            local_path: Some("test.mp4".into()),
            download_completed: false,
            downloaded_prefix_size: 4096,
            download_offset: 0,
        };
        assert_eq!(source.transfer(&file), TransferState::Waiting);
        file.download_completed = true;
        assert!(matches!(source.transfer(&file), TransferState::Complete(_)));
        file.downloaded_prefix_size = 4095;
        assert_eq!(source.transfer(&file), TransferState::Unavailable);
        file.downloaded_prefix_size = 4096;
        file.download_offset = 1;
        assert_eq!(source.transfer(&file), TransferState::Unavailable);
        file.download_offset = 0;
        file.size = AUTOPLAY_MAX_BYTES;
        assert_eq!(source.transfer(&file), TransferState::Unavailable);
    }
}
