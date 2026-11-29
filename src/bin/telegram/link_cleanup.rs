//! Conservative cleanup of tracking query parameters from http(s) links.
//!
//! Provides the helpers behind the Link cleanup privacy preference: strip the well-known
//! tracking parameters (`utm_*`, `fbclid`, `gclid` and similar) from a URL before it is
//! opened, while leaving every functional parameter (`v`, `t`, `q`, `id`, `list`) intact.
//! The module carries no state; the host reads the preference and only calls [`clean_url`]
//! when it is enabled.
//!
//! Everything here is deliberately conservative. Only `http://` / `https://` URLs are
//! touched (the scheme is matched case-insensitively), only the tracked parameters are
//! removed, and every remaining query parameter is kept in its original order and
//! byte-exact (never decoded or re-encoded). When nothing would be removed the helpers
//! report `None`, so a clean URL is left untouched.

/// Query parameter names stripped from every http(s) URL, compared case-insensitively
/// against the parameter name. `utm_*` is handled separately (prefix match).
const ALWAYS_TRACKING: &[&str] = &[
    "fbclid",
    "gclid",
    "dclid",
    "gbraid",
    "wbraid",
    "msclkid",
    "yclid",
    "twclid",
    "ttclid",
    "li_fat_id",
    "igshid",
    "mc_cid",
    "mc_eid",
    "_hsenc",
    "_hsmi",
    "mkt_tok",
    "oly_anon_id",
    "oly_enc_id",
    "vero_id",
    "rb_clickid",
    "s_cid",
    "__s",
];

/// Strip tracking query parameters from `url`, returning the cleaned URL only when at least
/// one parameter was removed. Returns `None` when the URL is left untouched.
///
/// Only `http://` and `https://` URLs are touched (scheme matched case-insensitively);
/// anything else - including `tg://`, `tg:` and `mailto:` - returns `None`. The URL is
/// split into base, query and fragment: the query is the text between the first `?` and the
/// first `#` after it, and the fragment (everything from that `#`) is preserved verbatim,
/// even when it itself contains a `?`. Remaining parameters keep their original order and
/// are never decoded or re-encoded. If no parameters are left, the `?` is dropped.
#[must_use]
pub fn clean_url(url: &str) -> Option<String> {
    let s = url.trim();
    let lower = s.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return None;
    }
    // The fragment starts at the first `#` and is preserved verbatim: a `?` inside the
    // fragment must never be mistaken for the query delimiter.
    let (before_frag, fragment) = match s.find('#') {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    };
    let q_idx = before_frag.find('?')?;
    let (base, query) = (&before_frag[..q_idx], &before_frag[q_idx + 1..]);
    if query.is_empty() {
        return None;
    }
    let host = tracking_host(s);
    let mut kept: Vec<&str> = Vec::new();
    let mut removed = 0usize;
    for param in query.split('&') {
        let (name, value) = match param.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (param, None),
        };
        if is_tracking(name, value, host.as_deref()) {
            removed += 1;
        } else {
            kept.push(param);
        }
    }
    if removed == 0 {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    out.push_str(base);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    out.push_str(fragment);
    Some(out)
}

/// The lowercased host of an http(s) URL, with any userinfo and port removed. Returns
/// `None` for a non-http(s) URL.
#[must_use]
pub fn link_host(url: &str) -> Option<String> {
    let s = url.trim();
    let lower = s.to_ascii_lowercase();
    let rest = if lower.starts_with("http://") {
        &s["http://".len()..]
    } else if lower.starts_with("https://") {
        &s["https://".len()..]
    } else {
        return None;
    };
    let without_userinfo = match rest.rsplit_once('@') {
        Some((_, host)) => host,
        None => rest,
    };
    let host = authority_host(without_userinfo);
    host.map(|h| h.to_ascii_lowercase())
}

/// When the trimmed visible link text is itself a URL or a bare domain (contains a dot,
/// has no whitespace, and its last label is 2-24 ASCII letters), return its lowercased
/// host. Otherwise `None`. The text may optionally start with an `http(s)` scheme or a
/// `www.` prefix.
#[must_use]
pub fn looks_like_host(text: &str) -> Option<String> {
    let s = text.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let rest = if lower.starts_with("http://") {
        &s["http://".len()..]
    } else if lower.starts_with("https://") {
        &s["https://".len()..]
    } else {
        s
    };
    let host = authority_host(rest)?;
    if looks_like_domain(&host) {
        Some(host)
    } else {
        None
    }
}

/// Whether a visible link text names a different host than the URL it opens. Only ever
/// true when the display text looks like a host/domain and the URL is an http(s) URL; a
/// missing or non-host display text is never a mismatch. A leading `www.` is ignored on
/// both sides, and a subdomain of the displayed host (display `example.com`, target
/// `blog.example.com`) counts as a match.
#[must_use]
pub fn host_mismatch(display_text: &str, url: &str) -> bool {
    let (Some(shown), Some(real)) = (looks_like_host(display_text), link_host(url)) else {
        return false;
    };
    let shown = strip_www(&shown);
    let real = strip_www(&real);
    if shown == real {
        return false;
    }
    // A subdomain of the displayed host (in either direction) is not a mismatch.
    if real.ends_with(&format!(".{shown}")) || shown.ends_with(&format!(".{real}")) {
        return false;
    }
    true
}

/// The lowercased host of an http(s) URL, with userinfo and port removed, then with a
/// leading `www.` / `m.` stripped. Used only for the host-specific tracking rules.
fn tracking_host(url: &str) -> Option<String> {
    let mut host = link_host(url)?;
    if let Some(rest) = host.strip_prefix("www.") {
        host = rest.to_string();
    } else if let Some(rest) = host.strip_prefix("m.") {
        host = rest.to_string();
    }
    Some(host)
}

/// Whether `name` is a tracking parameter on the given host. `host` is the normalized host
/// (leading `www.` / `m.` removed), or `None` for a URL without a resolvable host.
fn is_tracking(name: &str, value: Option<&str>, host: Option<&str>) -> bool {
    let name = name.to_ascii_lowercase();
    if name.starts_with("utm_") || ALWAYS_TRACKING.contains(&name.as_str()) {
        return true;
    }
    let Some(host) = host else {
        return false;
    };
    match host {
        "youtube.com" | "youtu.be" | "music.youtube.com" | "open.spotify.com" if name == "si" => {
            return true;
        }
        _ => {}
    }
    if (host == "youtube.com" || host == "youtu.be")
        && name == "feature"
        && let Some(value) = value
        && (value.eq_ignore_ascii_case("share") || value.eq_ignore_ascii_case("shared"))
    {
        return true;
    }
    if (host == "twitter.com" || host == "x.com") && (name == "ref_src" || name == "ref_url") {
        return true;
    }
    if host == "instagram.com" && name == "igsh" {
        return true;
    }
    if host.starts_with("amazon.") && name == "ref" {
        return true;
    }
    false
}

/// The host portion of a URL authority (userinfo already removed), up to the first `/`,
/// `?`, `#` or `:` (port), or `None` when it is empty.
fn authority_host(authority: &str) -> Option<String> {
    let host = authority.split(['/', '?', '#', ':']).next().unwrap_or("");
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

/// Whether `host` looks like a real registered domain: it contains a dot and its last label
/// is 2-24 ASCII letters (nothing else).
fn looks_like_domain(host: &str) -> bool {
    if !host.contains('.') {
        return false;
    }
    let Some(last) = host.rsplit('.').next() else {
        return false;
    };
    let len = last.len();
    (2..=24).contains(&len) && last.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Ignore a leading `www.` on a host, if present.
fn strip_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utm_stripped_keeps_others_in_order() {
        let url = "https://example.com/page?utm_source=x&b=1&utm_campaign=c&c=2";
        assert_eq!(
            clean_url(url).as_deref(),
            Some("https://example.com/page?b=1&c=2")
        );
    }

    #[test]
    fn stripping_every_param_drops_the_question_mark() {
        let url = "https://example.com/page?utm_source=x&fbclid=y";
        assert_eq!(clean_url(url).as_deref(), Some("https://example.com/page"));
    }

    #[test]
    fn fragment_is_preserved_even_when_it_contains_a_question_mark() {
        let url = "https://example.com/page?utm_source=x#frag?more";
        assert_eq!(
            clean_url(url).as_deref(),
            Some("https://example.com/page#frag?more")
        );
    }

    #[test]
    fn uppercase_tracking_name_is_stripped() {
        let url = "https://example.com/page?UTM_Source=x&b=1";
        assert_eq!(
            clean_url(url).as_deref(),
            Some("https://example.com/page?b=1")
        );
    }

    #[test]
    fn youtube_keeps_v_and_t_but_strips_si() {
        let url = "https://youtube.com/watch?v=abc&t=30&si=xyz";
        assert_eq!(
            clean_url(url).as_deref(),
            Some("https://youtube.com/watch?v=abc&t=30")
        );
    }

    #[test]
    fn si_survives_on_a_non_listed_host() {
        let url = "https://example.com/page?si=x&v=1";
        assert_eq!(clean_url(url), None, "nothing is a tracker on this host");
    }

    #[test]
    fn feature_share_is_stripped_but_feature_player_is_kept() {
        let share = "https://youtube.com/watch?v=1&feature=share";
        assert_eq!(
            clean_url(share).as_deref(),
            Some("https://youtube.com/watch?v=1")
        );
        let player = "https://youtube.com/watch?v=1&feature=player";
        assert_eq!(clean_url(player), None, "feature=player is not a tracker");
    }

    #[test]
    fn ref_is_stripped_on_amazon_but_kept_on_github() {
        let amazon = "https://amazon.co.uk/some/product?ref=xyz";
        assert_eq!(
            clean_url(amazon).as_deref(),
            Some("https://amazon.co.uk/some/product")
        );
        let github = "https://github.com/foo?ref=xyz";
        assert_eq!(clean_url(github), None);
    }

    #[test]
    fn non_http_and_tg_and_mailto_give_none() {
        assert_eq!(clean_url("tg://proxy?server=1.2.3.4&port=443"), None);
        assert_eq!(clean_url("mailto:alex@example.com"), None);
        assert_eq!(clean_url("tg://invite/abc"), None);
    }

    #[test]
    fn nothing_to_strip_gives_none() {
        assert_eq!(clean_url("https://example.com/page"), None);
        assert_eq!(clean_url("https://example.com/page?x=1"), None);
    }

    #[test]
    fn valueless_tracking_param_is_handled() {
        let url = "https://example.com/page?fbclid&x=1";
        assert_eq!(
            clean_url(url).as_deref(),
            Some("https://example.com/page?x=1")
        );
    }

    #[test]
    fn percent_encoded_kept_values_stay_byte_exact() {
        let url = "https://example.com/page?utm_source=x&b=a%20b%2Bc";
        assert_eq!(
            clean_url(url).as_deref(),
            Some("https://example.com/page?b=a%20b%2Bc")
        );
    }

    #[test]
    fn link_host_handles_userinfo_port_and_case() {
        assert_eq!(
            link_host("https://user:pass@Example.COM:8080/path").as_deref(),
            Some("example.com")
        );
        assert_eq!(link_host("tg://proxy?server=1.2.3.4").as_deref(), None);
    }

    #[test]
    fn looks_like_host_positive_and_negative() {
        assert_eq!(
            looks_like_host("https://example.com/page").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            looks_like_host("example.com").as_deref(),
            Some("example.com")
        );
        assert_eq!(looks_like_host("click here"), None);
        assert_eq!(looks_like_host("v1.2"), None);
    }

    #[test]
    fn host_mismatch_cases() {
        assert!(host_mismatch("example.com", "https://evil.com/x"));
        assert!(!host_mismatch("example.com", "https://example.com/x"));
        assert!(!host_mismatch("www.example.com", "https://example.com/x"));
        assert!(!host_mismatch("example.com", "https://blog.example.com/x"));
        assert!(!host_mismatch("click here", "https://evil.com/x"));
    }
}
