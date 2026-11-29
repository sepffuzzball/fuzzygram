//! Recognize YouTube video URLs without granting a preview-provided URL authority
//! to load content or open an arbitrary site.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoId(String);

/// The canonical embed host and the player's own document origin, kept in lockstep with
/// the WebKitGTK helper (`tools/mini-app/webkit_viewer.c`). The helper builds the same
/// embed URL from the validated id in its fixed HTML.
pub(super) const EMBED_HOST: &str = "https://www.youtube-nocookie.com/embed/";
/// The origin the player page is loaded from; also the `origin` IFrame API param.
pub(super) const PLAYER_ORIGIN: &str = "https://fuzzygram.app";

impl VideoId {
    pub(super) fn watch_url(&self) -> String {
        format!("https://www.youtube.com/watch?v={}", self.0)
    }

    /// The raw id string. Guaranteed to be exactly `[A-Za-z0-9_-]{11}` (it is validated
    /// before construction in [`parse`]). This is the only secret-ish text the player
    /// controller ever needs to log or send to the helper.
    pub(super) fn as_id(&self) -> &str {
        &self.0
    }

    /// The privacy-enhanced embed URL the separate-window player uses. Derived from the
    /// validated id (never from a message-supplied URL or HTML), with autoplay disabled
    /// and the required `origin` client identity set. The helper emits the same URL.
    pub(super) fn embed_url(&self) -> String {
        format!(
            "{}{}?autoplay=0&origin={}",
            EMBED_HOST, self.0, PLAYER_ORIGIN
        )
    }
}

pub(super) fn parse(input: &str) -> Option<VideoId> {
    if input.len() > 2048 || input.chars().any(char::is_control) {
        return None;
    }
    let parsed = url::Url::parse(input).ok()?;
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let id = match (parsed.host_str()?, parsed.path()) {
        ("youtu.be", path) => path.strip_prefix('/')?.to_owned(),
        ("youtube.com" | "www.youtube.com" | "m.youtube.com", "/watch") => {
            let mut ids = parsed.query_pairs().filter(|(key, _)| key == "v");
            let id = ids.next()?.1.into_owned();
            if ids.next().is_some() {
                return None;
            }
            id
        }
        ("youtube.com" | "www.youtube.com" | "m.youtube.com", path) => path
            .strip_prefix("/shorts/")
            .or_else(|| path.strip_prefix("/live/"))
            .or_else(|| path.strip_prefix("/embed/"))?
            .to_owned(),
        ("youtube-nocookie.com" | "www.youtube-nocookie.com", path) => {
            path.strip_prefix("/embed/")?.to_owned()
        }
        _ => return None,
    };
    is_valid_video_id(&id).then_some(VideoId(id))
}

/// True when `id` is exactly the canonical YouTube video id shape (`[A-Za-z0-9_-]{11}`).
/// Mirrored by the WebKitGTK helper (`tools/mini-app/webkit_viewer.c`), which rejects
/// anything else before opening a window; keep the two in lockstep.
pub(super) fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_canonicalizable_videos_and_drops_tracking() {
        let id = "abcDEF012-_";
        for input in [
            format!("https://youtu.be/{id}?si=tracking"),
            format!("https://youtube.com/watch?t=20&v={id}#x"),
            format!("https://m.youtube.com/shorts/{id}"),
            format!("https://www.youtube-nocookie.com/embed/{id}?autoplay=1"),
        ] {
            assert_eq!(
                parse(&input).unwrap().watch_url(),
                format!("https://www.youtube.com/watch?v={id}")
            );
        }
        for input in [
            "https://www.youtube.com.evil.test/watch?v=abcDEF012-_",
            "https://www.youtube.com@evil.test/watch?v=abcDEF012-_",
            "https://evil.test@www.youtube.com/watch?v=abcDEF012-_",
            "https://youtu.be:8443/abcDEF012-_",
            "https://youtu.be/abcDEF012-_/nested",
            "https://youtube.com/watch?v=abcDEF012-_&v=another",
            "https://youtube.com/redirect?q=https://youtu.be/abcDEF012-_",
            "http://youtu.be/abcDEF012-_",
        ] {
            assert!(parse(input).is_none(), "{input}");
        }
    }

    #[test]
    fn exposes_clean_id_and_privacy_embed_url() {
        let id = parse("https://youtu.be/abcDEF012-_?si=tracking").unwrap();
        // The controller only ever needs the bare id (safe to log) and the embed URL
        // (client identity, autoplay off, no tracking).
        assert_eq!(id.as_id(), "abcDEF012-_");
        assert_eq!(
            id.embed_url(),
            "https://www.youtube-nocookie.com/embed/abcDEF012-_?autoplay=0&origin=https://fuzzygram.app"
        );
        // The embed URL must never leak a tracking query param or a message URL.
        assert!(id.embed_url().ends_with("origin=https://fuzzygram.app"));
        assert!(!id.embed_url().contains("si="));
    }
}
