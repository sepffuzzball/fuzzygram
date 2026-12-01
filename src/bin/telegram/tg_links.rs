//! Strict classifier for Telegram deep links that the proxy panel cares about.
//!
//! This module is a **pure** classifier: given any string it returns a [`TgLink`].
//! It does not issue TDLib requests, does not hold state, and never draws UI. The
//! host (or the proxy controller) calls [`classify`] to decide whether a pasted or
//! tapped link is a `tg://proxy` / `tg://socks` / `t.me/proxy` / `t.me/socks` link
//! (which is staged for proxy confirmation), an exact `t.me` sticker/emoji pack link
//! (which the host opens as an in-app pack preview), or anything else (which keeps the
//! host's existing behavior — nothing here changes it).
//!
//! # Strictness contract
//!
//! * **Exact scheme/host.** Only `tg://`, `https://`, `http://` and the hostless
//!   `t.me` / `telegram.me` forms are accepted. The host is matched
//!   **case-insensitively** and must be exactly `t.me` or `telegram.me` — a
//!   lookalike such as `t.me.evil.com` or a `www.` prefix is *not* a Telegram
//!   proxy link and yields [`TgLink::Other`].
//! * **No userinfo.** `https://user:pass@t.me/proxy` is rejected; embedded
//!   credentials are never allowed.
//! * **No lookalike paths.** The path must be exactly the single segment `proxy`
//!   or `socks` (case-insensitive); anything with extra path segments, a port, a
//!   foreign host, or an unknown segment is [`TgLink::Other`].
//! * **Canonical link preserved.** A proxy link is returned in a canonical form that
//!   TDLib's `getInternalLinkType` can parse (the query/fragment is preserved
//!   **exactly** so a `secret=` parameter is never altered).
//! * **Redacted `Debug`.** [`TgLink`]'s `Debug` masks the query string of a proxy
//!   link, so logging a classifier result never leaks a proxy `secret`.
//!
//! # Pinned schema (`td_api.tl`) notes
//!
//! This module does not call TDLib; it only recognises the link shapes the proxy
//! controller forwards to `getInternalLinkType`. No schema types are produced here.

use std::fmt;

/// The kind of a t.me pack link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackLinkKind {
    Stickers,
    Emoji,
}

/// A parsed t.me `addstickers` / `addemoji` pack link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackLinkRef {
    pub kind: PackLinkKind,
    pub name: String,
}

/// A classified Telegram link.
#[derive(Clone, PartialEq, Eq)]
pub enum TgLink {
    /// A `tg://proxy` / `tg://socks` / `t.me/proxy` / `t.me/socks` link, carrying
    /// the **canonical** link string to forward to `getInternalLinkType`.
    Proxy(String),
    /// An exact `t.me/addstickers/<name>` / `t.me/addemoji/<name>` pack link.
    /// Never logged with its `name`; the host opens an in-app pack preview.
    Pack(PackLinkRef),
    /// Anything else: the host keeps its current behavior.
    Other,
}

impl fmt::Debug for TgLink {
    // Never reveal the query string (which may carry a proxy `secret`), and never
    // reveal a pack `name`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TgLink::Proxy(link) => write!(f, "Proxy({})", mask_link(link)),
            TgLink::Pack(r) => write!(f, "Pack({:?})", r.kind),
            TgLink::Other => f.write_str("Other"),
        }
    }
}

/// Classify `url`. Trims surrounding whitespace; an empty string is [`TgLink::Other`].
///
/// A `t.me` / `telegram.me` / `telegram.dog` `addstickers`/`addemoji` pack link is
/// [`TgLink::Pack`]; proxy classification stays first and unchanged; everything else is
/// [`TgLink::Other`].
///
/// Recognised proxy forms (each case-insensitive on scheme/host, query preserved):
/// `tg://proxy?…`, `tg://socks?…`, `https://t.me/proxy?…`,
/// `https://telegram.me/socks?…`, `http://t.me/proxy?…`, `t.me/socks?…`,
/// `telegram.me/proxy?…`.
#[must_use]
pub fn classify(url: &str) -> TgLink {
    let s = url.trim();
    if s.is_empty() {
        return TgLink::Other;
    }
    // The `tg://` form is hostless; the no-slash `tg:` variant (`tg:proxy`,
    // `tg:socks`) is treated identically, as TDLib's link parser does.
    let tg_rest = if has_ci_prefix(s, "tg://") {
        Some(&s[5..])
    } else if has_ci_prefix(s, "tg:") {
        Some(&s[3..])
    } else {
        None
    };
    if let Some(rest) = tg_rest {
        let seg = path_segment(rest);
        if is_proxy_segment(seg) {
            let query = query_suffix(rest);
            return TgLink::Proxy(format!("tg://{}{}", seg.to_ascii_lowercase(), query));
        }
        return TgLink::Other;
    }

    let rest = if has_ci_prefix(s, "https://") {
        &s[8..]
    } else if has_ci_prefix(s, "http://") {
        &s[7..]
    } else {
        s
    };
    // `rest` is `[host][/path][?query][#frag]`. Split authority/path at the first
    // delimiter; a host that is not an exact Telegram host (including an embedded
    // `userinfo@` before it or a `:port` suffix) is not a proxy link.
    let (host, path_and_query) = split_authority(rest);
    let host_lower = host.to_ascii_lowercase();
    if !is_tg_host(&host_lower) {
        return TgLink::Other;
    }
    let seg = path_segment(path_and_query);
    if is_proxy_segment(seg) {
        let query = query_suffix(path_and_query);
        return TgLink::Proxy(format!(
            "https://{}/{}{}",
            canonical_host(&host_lower),
            seg.to_ascii_lowercase(),
            query
        ));
    }
    if let Some(pack) = parse_pack_link(s) {
        return TgLink::Pack(pack);
    }
    TgLink::Other
}

/// Parse a t.me `addstickers` / `addemoji` pack link into a typed reference, or `None`
/// for any shape that is not exactly a sticker/emoji pack link.
///
/// Accepted forms (scheme/host case-insensitive): `https://`, `http://`, or no scheme,
/// followed by the exact host `t.me`, `telegram.me` or `telegram.dog`. The path must be
/// exactly `/addstickers/<name>` or `/addemoji/<name>` with an optional single trailing
/// `/`. A query, fragment, userinfo, port, extra path segment, or a foreign host is
/// rejected. `<name>` must be 1..=64 characters from `[A-Za-z0-9_]`.
#[must_use]
pub fn parse_pack_link(s: &str) -> Option<PackLinkRef> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // Strip an optional scheme (https:// / http://), case-insensitively. No scheme is
    // accepted (a bare `t.me/addstickers/<name>` form).
    let rest = if let Some(r) = strip_ci_prefix(s, "https://") {
        r
    } else if let Some(r) = strip_ci_prefix(s, "http://") {
        r
    } else {
        s
    };
    // A query or fragment is never part of an exact pack link.
    if rest.contains(['?', '#']) {
        return None;
    }
    // Split authority / path at the first '/'. Authority carries nothing but the host
    // (a `userinfo@` or `:port` suffix makes it a non-pack link).
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.contains('@') || authority.contains(':') {
        return None;
    }
    let host_lower = authority.to_ascii_lowercase();
    if !is_tg_host(&host_lower) {
        return None;
    }
    let path = path.strip_prefix('/').unwrap_or(path);
    let path = path.strip_suffix('/').unwrap_or(path);
    let (kind, name) = if path_prefix_ci(path, "addstickers/") {
        (PackLinkKind::Stickers, &path["addstickers/".len()..])
    } else if path_prefix_ci(path, "addemoji/") {
        (PackLinkKind::Emoji, &path["addemoji/".len()..])
    } else {
        return None;
    };
    if !is_pack_name_valid(name) {
        return None;
    }
    Some(PackLinkRef {
        kind,
        name: name.to_string(),
    })
}

/// A strict pack-name check shared by [`parse_pack_link`]: 1..=64 chars from
/// `[A-Za-z0-9_]`.
fn is_pack_name_valid(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && b.len() <= 64 && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// Whether `path` starts with `prefix`, case-insensitively (ASCII-only). Requires `path`
/// to be at least as long as `prefix`; never panics on a multi-byte boundary because the
/// compared byte range is ASCII.
fn path_prefix_ci(path: &str, prefix: &str) -> bool {
    path.len() >= prefix.len() && path[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Return `s` with `prefix` removed if it starts with `prefix`, case-insensitively.
fn strip_ci_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

/// Whether `host_lower` is an exact Telegram link host (case-insensitive input).
fn is_tg_host(host_lower: &str) -> bool {
    matches!(host_lower, "t.me" | "telegram.me" | "telegram.dog")
}

/// The canonical host used in a `TgLink::Proxy` link. `telegram.me` normalizes to
/// `t.me`; `telegram.dog` is preserved (the path/shape still parses).
fn canonical_host(host_lower: &str) -> &'static str {
    if host_lower == "telegram.dog" {
        "telegram.dog"
    } else {
        "t.me"
    }
}

/// Whether `seg` is exactly the proxy/socks path segment (case-insensitive).
fn is_proxy_segment(seg: &str) -> bool {
    seg.eq_ignore_ascii_case("proxy") || seg.eq_ignore_ascii_case("socks")
}

/// Strip any query/fragment then surrounding slashes from a path portion.
fn path_segment(rest: &str) -> &str {
    let no_query = rest.split(['?', '#']).next().unwrap_or(rest);
    let no_slash = no_query.trim_start_matches('/');
    no_slash.trim_end_matches('/')
}

/// The exact query/fragment suffix (starting at the first `?` or `#`), preserved
/// verbatim so a `secret=` parameter is never altered; empty if none.
fn query_suffix(rest: &str) -> &str {
    match rest.find(['?', '#']) {
        Some(idx) => &rest[idx..],
        None => "",
    }
}

/// Split `[host][/path][?query][#frag]` into the host (and any userinfo) and the
/// remaining path/query. If there is no delimiter, the whole string is the host.
fn split_authority(s: &str) -> (&str, &str) {
    let idx = s.find(['/', '?', '#']).unwrap_or(s.len());
    (&s[..idx], &s[idx..])
}

/// Whether `s` begins with `prefix`, case-insensitively, on a char boundary.
fn has_ci_prefix(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Mask the query portion of a link for display/logging, so a `secret=` query
/// parameter never leaks through a `Debug`/log line.
fn mask_link(link: &str) -> String {
    match link.split_once('?') {
        Some((base, _)) => format!("{base}?…"),
        None => link.to_string(),
    }
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy_url(link: &str) -> String {
        match classify(link) {
            TgLink::Proxy(l) => l,
            TgLink::Pack(_) => panic!("expected a proxy link for {link:?}"),
            TgLink::Other => panic!("expected a proxy link for {link:?}"),
        }
    }

    fn is_other(link: &str) -> bool {
        classify(link) == TgLink::Other
    }

    #[test]
    fn classifies_every_proxy_form() {
        assert_eq!(
            proxy_url("tg://proxy?server=1.2.3.4&port=443"),
            "tg://proxy?server=1.2.3.4&port=443"
        );
        assert_eq!(
            proxy_url("tg://socks?server=a&port=1080"),
            "tg://socks?server=a&port=1080"
        );
        assert_eq!(
            classify("tg://proxy"),
            TgLink::Proxy("tg://proxy".to_string())
        );
        assert_eq!(
            classify("tg://socks"),
            TgLink::Proxy("tg://socks".to_string())
        );

        assert_eq!(
            proxy_url("https://t.me/proxy?server=x&port=443&secret=dead"),
            "https://t.me/proxy?server=x&port=443&secret=dead"
        );
        assert_eq!(
            proxy_url("https://t.me/socks?server=x&port=1080"),
            "https://t.me/socks?server=x&port=1080"
        );
        assert_eq!(
            proxy_url("http://t.me/proxy?server=x&port=80"),
            "https://t.me/proxy?server=x&port=80"
        );
        assert_eq!(
            proxy_url("https://telegram.me/proxy?server=x&port=443"),
            "https://t.me/proxy?server=x&port=443"
        );
        assert_eq!(
            proxy_url("telegram.me/socks?server=x&port=1080"),
            "https://t.me/socks?server=x&port=1080"
        );
        assert_eq!(
            proxy_url("t.me/proxy?server=x&port=443"),
            "https://t.me/proxy?server=x&port=443"
        );
        assert_eq!(proxy_url("t.me/proxy"), "https://t.me/proxy");
        assert_eq!(
            proxy_url(" t.me/proxy?server=x&port=443  "),
            "https://t.me/proxy?server=x&port=443"
        );
    }

    #[test]
    fn is_case_insensitive_on_scheme_host_and_path() {
        assert_eq!(
            proxy_url("TG://PROXY?server=x&port=443"),
            "tg://proxy?server=x&port=443"
        );
        assert_eq!(
            proxy_url("HTTPS://T.ME/PROXY?server=x&port=443"),
            "https://t.me/proxy?server=x&port=443"
        );
        assert_eq!(
            classify("https://t.me/SOCKS?server=x&port=1080"),
            TgLink::Proxy("https://t.me/socks?server=x&port=1080".to_string())
        );
    }

    #[test]
    fn preserves_query_and_fragment_exactly() {
        assert_eq!(
            classify(
                "https://t.me/proxy?server=a&port=443&secret=deadbeef0123456789abcdef01234567#frag"
            ),
            TgLink::Proxy(
                "https://t.me/proxy?server=a&port=443&secret=deadbeef0123456789abcdef01234567#frag"
                    .to_string()
            )
        );
    }

    #[test]
    fn rejects_lookalikes_and_foreign_hosts() {
        assert!(is_other("https://t.me.evil.com/proxy?server=x&port=443"));
        assert!(is_other("https://t.me/proxy.evil.com?server=x&port=443"));
        assert!(is_other("https://example.com/proxy?server=x&port=443"));
        assert!(is_other("www.t.me/proxy?server=x&port=443"));
        assert!(is_other("t.me:443/proxy?server=x"));
        assert!(is_other(""));
        assert!(is_other("   "));
        assert!(is_other("not a url"));
    }

    #[test]
    fn rejects_userinfo() {
        assert!(is_other("https://user:pass@t.me/proxy?server=x&port=443"));
        assert!(is_other("https://user@t.me/proxy?server=x&port=443"));
        assert!(is_other("tg://user@proxy?server=x"));
    }

    #[test]
    fn rejects_extra_path_and_unknown_segments() {
        assert!(is_other("https://t.me/proxy/extra?server=x&port=443"));
        assert!(is_other("t.me/username?server=x&port=443"));
        assert!(is_other("tg://resolve?domain=x"));
        assert!(is_other("tg://join?invite=abc"));
        assert!(is_other("t.me/usernamer"));
    }

    #[test]
    fn accepts_tg_colon_and_telegram_dog_aliases() {
        // `tg:` without the `//` is accepted as a proxy link (TDLib parses both
        // forms), so a proxy-shaped Telegram URL never falls through to the browser.
        assert_eq!(
            classify("tg:proxy?server=a&port=443"),
            TgLink::Proxy("tg://proxy?server=a&port=443".to_string())
        );
        assert_eq!(
            classify("tg:socks?server=a&port=1080"),
            TgLink::Proxy("tg://socks?server=a&port=1080".to_string())
        );
        // `telegram.dog` is a recognized Telegram link host (the proxy panel must
        // stage it for confirmation, not open it in a browser).
        assert_eq!(
            classify("https://telegram.dog/proxy?server=a&port=443"),
            TgLink::Proxy("https://telegram.dog/proxy?server=a&port=443".to_string())
        );
        assert_eq!(
            classify("telegram.dog/socks?server=a&port=1080"),
            TgLink::Proxy("https://telegram.dog/socks?server=a&port=1080".to_string())
        );
    }

    #[test]
    fn proxy_shaped_links_fail_closed() {
        // A proxy-shaped Telegram link that cannot be parsed into a clean canonical
        // form still classifies as Proxy, so the host never opens a browser tab.
        assert_eq!(
            classify("tg:proxy"),
            TgLink::Proxy("tg://proxy".to_string())
        );
        assert_eq!(
            classify("https://telegram.dog/proxy"),
            TgLink::Proxy("https://telegram.dog/proxy".to_string())
        );
    }

    #[test]
    fn rejects_trailing_junk_after_segment() {
        // A trailing slash is allowed; an extra segment is not.
        assert_eq!(
            classify("https://t.me/socks/?server=x"),
            TgLink::Proxy("https://t.me/socks?server=x".to_string())
        );
        assert!(is_other("tg://socks/extra"));
    }

    #[test]
    fn debug_redacts_query_string() {
        let link = "https://t.me/proxy?server=a&port=443&secret=deadbeef0123456789abcdef01234567";
        let dbg = format!("{:?}", classify(link));
        assert!(
            !dbg.contains("deadbeef0123456789abcdef01234567"),
            "query must be redacted: {dbg}"
        );
        assert!(dbg.contains("?…"), "query must be masked: {dbg}");
        // Non-secret parts stay visible.
        assert!(
            dbg.contains("https://t.me/proxy"),
            "base stays visible: {dbg}"
        );
        // Other variant has no query to leak.
        assert_eq!(format!("{:?}", TgLink::Other), "Other");
    }

    #[test]
    fn parses_valid_pack_links_on_all_hosts_and_forms() {
        for host in ["t.me", "telegram.me", "telegram.dog"] {
            for scheme in ["https://", "http://", ""] {
                for slash in ["", "/"] {
                    let url = format!("{scheme}{host}/addstickers/my_pack{slash}");
                    let r = parse_pack_link(&url).expect("valid sticker link");
                    assert_eq!(r.kind, PackLinkKind::Stickers);
                    assert_eq!(r.name, "my_pack");

                    let url = format!("{scheme}{host}/addemoji/emoji_set{slash}");
                    let r = parse_pack_link(&url).expect("valid emoji link");
                    assert_eq!(r.kind, PackLinkKind::Emoji);
                    assert_eq!(r.name, "emoji_set");
                }
            }
        }
        // Scheme/host/path are case-insensitive.
        let r = parse_pack_link("HTTPS://T.ME/AddStickers/My_Pack").expect("case-insensitive");
        assert_eq!(r.kind, PackLinkKind::Stickers);
        assert_eq!(r.name, "My_Pack");
    }

    #[test]
    fn rejects_invalid_pack_links() {
        let bad = [
            "https://t.me/addstickers",  // no name
            "https://t.me/addstickers/", // empty name (trailing slash with nothing)
            "https://t.me/addstickers/name/extra",
            "https://t.me/addstickers/name?x=1",
            "https://t.me/addsticksers/name#frag",
            "https://t.me:443/addstickers/name",
            "https://user:pass@t.me/addstickers/name",
            "https://user@t.me/addstickers/name",
            "https://t.me.evil.com/addstickers/name",
            "https://www.t.me/addstickers/name",
            "https://t.me/addtheme/name",
            "https://t.me/addstickers/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "https://t.me/addstickers/bad-name",
            "not a link",
            "",
            "   ",
        ];
        for url in bad {
            assert!(
                parse_pack_link(url).is_none(),
                "expected reject for {url:?}"
            );
        }
    }

    #[test]
    fn rejects_pack_names_over_64_or_with_bad_chars() {
        // 65 chars.
        let long = "a".repeat(65);
        let url = format!("https://t.me/addstickers/{long}");
        assert!(parse_pack_link(&url).is_none());
        // 64 chars is fine.
        let ok = "a".repeat(64);
        let url = format!("https://t.me/addstickers/{ok}");
        assert!(parse_pack_link(&url).is_some());
    }

    #[test]
    fn classify_returns_pack_for_valid_sticker_and_emoji_links() {
        for host in ["t.me", "telegram.me", "telegram.dog"] {
            for scheme in ["https://", "http://", ""] {
                for slash in ["", "/"] {
                    let url = format!("{scheme}{host}/addstickers/my_pack{slash}");
                    match classify(&url) {
                        TgLink::Pack(r) => {
                            assert_eq!(r.kind, PackLinkKind::Stickers);
                            assert_eq!(r.name, "my_pack");
                        }
                        other => panic!("expected a pack link for {url:?}, got {other:?}"),
                    }
                    let url = format!("{scheme}{host}/addemoji/emoji_set{slash}");
                    match classify(&url) {
                        TgLink::Pack(r) => {
                            assert_eq!(r.kind, PackLinkKind::Emoji);
                            assert_eq!(r.name, "emoji_set");
                        }
                        other => panic!("expected a pack link for {url:?}, got {other:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn classify_keeps_proxy_and_rejects_non_pack_shapes() {
        // Proxy links still classify as Proxy, never as Pack.
        assert!(matches!(classify("t.me/proxy?server=x"), TgLink::Proxy(_)));
        assert!(matches!(classify("tg://proxy?server=x"), TgLink::Proxy(_)));
        // Rejected pack shapes fall back to Other (never open the browser for a pack).
        let long = "a".repeat(65);
        let long_url = format!("https://t.me/addstickers/{long}");
        for url in [
            "https://t.me/addstickers/name?x=1",
            "https://t.me/addstickers/name/extra",
            long_url.as_str(),
            "https://t.me.evil.com/addstickers/name",
            "https://t.me/addtheme/name",
            "t.me/addstickers",
            "https://t.me:443/addstickers/name",
            "https://user@t.me/addstickers/name",
            "tg://addstickers/name",
        ] {
            assert_eq!(classify(url), TgLink::Other, "expected Other for {url:?}");
        }
    }
}
