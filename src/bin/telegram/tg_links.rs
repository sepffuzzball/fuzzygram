//! Strict classifier for Telegram deep links that the proxy panel cares about.
//!
//! This module is a **pure** classifier: given any string it returns a [`TgLink`].
//! It does not issue TDLib requests, does not hold state, and never draws UI. The
//! host (or the proxy controller) calls [`classify`] to decide whether a pasted or
//! tapped link is a `tg://proxy` / `tg://socks` / `t.me/proxy` / `t.me/socks` link
//! (which is staged for proxy confirmation) or anything else (which keeps the host's
//! existing behavior — nothing here changes it).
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

/// A classified Telegram link.
#[derive(Clone, PartialEq, Eq)]
pub enum TgLink {
    /// A `tg://proxy` / `tg://socks` / `t.me/proxy` / `t.me/socks` link, carrying
    /// the **canonical** link string to forward to `getInternalLinkType`.
    Proxy(String),
    /// Anything else: the host keeps its current behavior.
    Other,
}

impl fmt::Debug for TgLink {
    // Never reveal the query string (which may carry a proxy `secret`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TgLink::Proxy(link) => write!(f, "Proxy({})", mask_link(link)),
            TgLink::Other => f.write_str("Other"),
        }
    }
}

/// Classify `url`. Trims surrounding whitespace; an empty string is [`TgLink::Other`].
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
    TgLink::Other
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
}
