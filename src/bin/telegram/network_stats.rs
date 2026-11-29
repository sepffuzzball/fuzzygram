//! Bounded, correlated **network-statistics** controller + egui render.
//!
//! This module owns the state of TDLib's network statistics. It issues the exact
//! correlated TDLib requests (`getNetworkStatistics`, `resetNetworkStatistics`) and
//! routes raw replies/updates back into that state. It never touches the session and
//! never draws anything itself except through the [`show`] render helper, which the
//! lead calls each frame with the live controller and a caller-owned
//! [`NetworkStatsUiState`].
//!
//! # What this module owns
//!
//! - **The totals snapshot.** A `getNetworkStatistics` reply is parsed into per
//!   network-type buckets (mobile / wifi / roaming / other), per file-type buckets,
//!   a calls bucket, and aggregate sent/received totals, plus the `since_date`. The
//!   snapshot is authoritative and replaced wholesale on every successful reply
//!   (never optimistically mutated).
//! - **The armed reset.** `resetNetworkStatistics` is destructive, so it is **armed**
//!   first: the first call records intent (emitting nothing) and a second call for
//!   the same intent confirms and emits the request. A successful reset triggers a
//!   fresh `getNetworkStatistics` so the UI never guesses server truth.
//!
//! # Trust / correctness contract
//!
//! * **Exact correlation + epoch discard.** Every request is stamped with a unique
//!   [`TOKEN_PREFIX`]-prefixed `@extra`. At most one request of each *kind* is in
//!   flight at a time (a newer request of the same kind replaces the older, whose
//!   late reply is dropped); a reply is applied only for the matching token **and**
//!   the current auth epoch. Clearing pending state on
//!   [`set_auth_ready`](NetworkStats::set_auth_ready) /
//!   [`set_auth_not_ready`](NetworkStats::set_auth_not_ready) means no stale reply
//!   can ever resurrect old totals.
//! * **Fail closed.** A `networkStatistics` reply that is an `error` leaves the
//!   totals as they were. The reset is armed and only fires on explicit confirmation.
//! * **No secrets.** Network statistics carry no credentials, so no field is sensitive.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! getNetworkStatistics only_current:Bool = NetworkStatistics;   // :18045
//! resetNetworkStatistics = Ok;                                  // :18051
//! networkStatistics since_date:int32 entries:vector<NetworkStatisticsEntry>
//!     = NetworkStatistics;                                      // :11045
//! networkStatisticsEntryFile file_type:FileType network_type:NetworkType
//!     sent_bytes:int53 received_bytes:int53 = NetworkStatisticsEntry;  // :11033
//! networkStatisticsEntryCall network_type:NetworkType
//!     sent_bytes:int53 received_bytes:int53 duration:double
//!     = NetworkStatisticsEntry;                                 // :11040
//! networkTypeNone | networkTypeMobile | networkTypeMobileRoaming
//!     | networkTypeWiFi | networkTypeOther = NetworkType;       // :11011-11023
//! ```
//!
//! `int53` byte counts are parsed from the JSON number and clamped to `u64`; a
//! `network_type`/`file_type` object contributes its `@type` string to the bucketing.

use std::collections::HashMap;

use eframe::egui;
use serde_json::{Value, json};

use super::mini_apps::Epoch;

/// Prefix for every `@extra` token this module generates. Chosen to be neither a
/// prefix of, nor prefixed by, any other `fz…` tag in the crate.
pub const TOKEN_PREFIX: &str = "fzns";

/// Whether `extra` is one of this module's own correlation tokens (a `fzns` hex token).
#[must_use]
pub fn is_network_stats_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

// ------------------------------------------------------------------ commands

/// An output side-effect the lead must perform.
#[derive(Clone, PartialEq, Eq)]
pub enum Command {
    /// A raw TDLib request JSON to send verbatim.
    Send(String),
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::Send(json) => write!(f, "Send({json})"),
        }
    }
}

// --------------------------------------------------------------------- totals

/// A byte count (sent/received), used for bucketed totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bytes {
    pub sent: u64,
    pub received: u64,
}

impl Bytes {
    fn add(&mut self, sent: u64, received: u64) {
        self.sent = self.sent.saturating_add(sent);
        self.received = self.received.saturating_add(received);
    }
}

/// Per-file-type network usage totals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTypeTotal {
    /// The TDLib `fileType*` `@type` string.
    pub kind: String,
    pub bytes: Bytes,
}

/// The parsed, authoritative network-statistics snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkTotals {
    pub mobile: Bytes,
    pub wifi: Bytes,
    pub roaming: Bytes,
    pub other: Bytes,
    pub calls: Bytes,
    /// Per-file-type totals, sorted by `kind` for stable display.
    pub file_types: Vec<FileTypeTotal>,
    /// Aggregate sent/received across every entry.
    pub total: Bytes,
    /// Unix timestamp of the start of the statistics window.
    pub since_date: i32,
}

impl NetworkTotals {
    fn add_net(&mut self, net: NetKind, bytes: Bytes) {
        let bucket = match net {
            NetKind::Mobile => &mut self.mobile,
            NetKind::Wifi => &mut self.wifi,
            NetKind::Roaming => &mut self.roaming,
            NetKind::Other => &mut self.other,
        };
        bucket.add(bytes.sent, bytes.received);
    }
}

// ---------------------------------------------------------------- ui state

/// Host-owned ephemeral UI state for the network-statistics panel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkStatsUiState {
    /// Whether to request statistics for the current account session only.
    pub only_current: bool,
}

impl NetworkStatsUiState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all ephemeral UI state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

// ----------------------------------------------------------------- format

/// Format a byte count in human-readable binary units (e.g. `12.3 KiB`).
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

// ---------------------------------------------------------------- controller

/// The kinds of correlated request this controller issues. At most one request of each
/// kind is in flight at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ReqKind {
    GetStats,
    Reset,
}

/// A pending, not-yet-correlated request.
#[derive(Debug, Clone)]
struct Pending {
    token: String,
    epoch: Epoch,
}

/// The network-statistics controller. The lead owns it, advances auth via
/// [`set_auth_ready`](NetworkStats::set_auth_ready)/[`set_auth_not_ready`](NetworkStats::set_auth_not_ready),
/// issues refresh/reset via the methods, routes raw replies via
/// [`on_reply`](NetworkStats::on_reply), and reads state through the getters to build
/// a UI snapshot. [`show`] draws the panel directly against this controller each frame.
pub struct NetworkStats {
    ready: bool,
    epoch: Epoch,
    pending: HashMap<ReqKind, Pending>,
    next_token: u64,
    reset_pending: bool,
    totals: NetworkTotals,
    error: Option<String>,
    last_only_current: bool,
}

impl Default for NetworkStats {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkStats {
    /// Builds a controller.
    #[must_use]
    pub fn new() -> Self {
        NetworkStats {
            ready: false,
            epoch: Epoch(0),
            pending: HashMap::new(),
            next_token: 0,
            reset_pending: false,
            totals: NetworkTotals::default(),
            error: None,
            last_only_current: false,
        }
    }

    // --------------------------------------------------------------- lifecycle

    /// Mark auth as not ready: drop the whole statistics state.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.pending.clear();
        self.reset_pending = false;
        self.totals = NetworkTotals::default();
        self.error = None;
        Vec::new()
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior state is discarded;
    /// a reply from before the reset is dropped.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending.clear();
        self.reset_pending = false;
        self.totals = NetworkTotals::default();
        self.error = None;
        Vec::new()
    }

    /// Whether auth is ready (and statistics operations are meaningful). When false,
    /// the render disables all controls and shows a "Connecting to TDLib…" label.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.ready
    }

    // ----------------------------------------------------------------- refresh

    /// Request the network statistics (`getNetworkStatistics`). `only_current` limits
    /// the window to the current account session, per the schema. Replaces any
    /// in-flight statistics request.
    pub fn refresh(&mut self, only_current: bool) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        self.last_only_current = only_current;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::GetStats,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
            },
        );
        vec![Command::Send(
            json!({
                "@type": "getNetworkStatistics",
                "@extra": token,
                "only_current": only_current,
            })
            .to_string(),
        )]
    }

    // ------------------------------------------------------------------- reset

    /// Request a statistics reset. Destructive, so it is **armed** first: the first
    /// call records intent (returning no command), and a second call for the same
    /// intent confirms and emits `resetNetworkStatistics`. Fail closed: nothing is
    /// reset without an explicit confirm.
    pub fn request_reset(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if self.reset_pending {
            self.reset_pending = false;
            self.error = None;
            let token = self.fresh_token();
            self.pending.insert(
                ReqKind::Reset,
                Pending {
                    token: token.clone(),
                    epoch: self.epoch,
                },
            );
            vec![Command::Send(
                json!({"@type": "resetNetworkStatistics", "@extra": token}).to_string(),
            )]
        } else {
            self.reset_pending = true;
            Vec::new()
        }
    }

    /// Cancel a pending reset confirmation.
    pub fn cancel_reset(&mut self) -> Vec<Command> {
        self.reset_pending = false;
        Vec::new()
    }

    /// Whether a reset is awaiting confirmation.
    #[must_use]
    pub fn reset_pending(&self) -> bool {
        self.reset_pending
    }

    // ------------------------------------------------------------ reply routing

    /// Route a raw TDLib reply. A correlated reply is applied only for the matching
    /// `fzns` token *and* the current auth epoch; a foreign/stale token or a
    /// stale-epoch reply is dropped.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        if !self.ready {
            return Vec::new();
        }
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !is_network_stats_extra(extra) {
            return Vec::new();
        }
        let Some(kind) = self
            .pending
            .iter()
            .find(|(_, p)| p.token == extra && p.epoch == self.epoch)
            .map(|(kind, _)| *kind)
        else {
            return Vec::new(); // stale/stale-epoch token: drop
        };
        self.pending.remove(&kind);
        match kind {
            ReqKind::GetStats => self.apply_stats(&v),
            ReqKind::Reset => self.apply_reset(&v),
        }
    }

    fn apply_stats(&mut self, v: &Value) -> Vec<Command> {
        if type_str(v) == Some("networkStatistics") {
            self.totals = parse_network_statistics(v);
            self.error = None;
        } else if type_str(v) == Some("error") {
            self.set_error(v); // fail closed: totals unchanged
        }
        Vec::new()
    }

    /// A reset reply: on `ok`, trigger a fresh `getNetworkStatistics` (no optimistic
    /// mutation). On an `error`, surface the message.
    fn apply_reset(&mut self, v: &Value) -> Vec<Command> {
        if type_str(v) == Some("ok") {
            self.error = None;
            self.refresh(self.last_only_current)
        } else if type_str(v) == Some("error") {
            self.set_error(v);
            Vec::new()
        } else {
            Vec::new()
        }
    }

    fn set_error(&mut self, v: &Value) {
        let code = v.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = v.get("message").and_then(Value::as_str).unwrap_or("");
        self.error = Some(format!("Error {code}: {message}"));
    }

    // ------------------------------------------------------------------ getters

    /// The current totals snapshot (authoritative, from `getNetworkStatistics`).
    #[must_use]
    pub fn totals(&self) -> &NetworkTotals {
        &self.totals
    }

    /// The last user-visible error, if any.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    // -------------------------------------------------------------- internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }
}

// ----------------------------------------------------------- reply small helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// The network-type bucket for a `network_type` object. Unknown/unset types fold into
/// `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetKind {
    Mobile,
    Wifi,
    Roaming,
    Other,
}

fn net_kind(net: Option<&Value>) -> NetKind {
    let s = net
        .and_then(|n| n.get("@type"))
        .and_then(Value::as_str)
        .unwrap_or("networkTypeOther");
    match s {
        "networkTypeMobile" => NetKind::Mobile,
        "networkTypeMobileRoaming" => NetKind::Roaming,
        "networkTypeWiFi" => NetKind::Wifi,
        _ => NetKind::Other,
    }
}

fn bytes_at(v: &Value, key: &str) -> u64 {
    v.get(key)
        .and_then(Value::as_i64)
        .and_then(|x| u64::try_from(x).ok())
        .unwrap_or(0)
}

/// Parse a `networkStatistics` value into the typed totals snapshot. Unknown entry
/// shapes are ignored; known entries contribute to their buckets.
fn parse_network_statistics(v: &Value) -> NetworkTotals {
    let since_date = v
        .get("since_date")
        .and_then(Value::as_i64)
        .map(|x| x as i32)
        .unwrap_or(0);
    let mut totals = NetworkTotals {
        since_date,
        ..Default::default()
    };
    let mut file_map: HashMap<String, Bytes> = HashMap::new();
    if let Some(entries) = v.get("entries").and_then(Value::as_array) {
        for entry in entries {
            let kind = entry.get("@type").and_then(Value::as_str).unwrap_or("");
            let net = net_kind(entry.get("network_type"));
            let sent = bytes_at(entry, "sent_bytes");
            let received = bytes_at(entry, "received_bytes");
            let bytes = Bytes { sent, received };
            totals.add_net(net, bytes);
            totals.total.add(sent, received);
            match kind {
                "networkStatisticsEntryFile" => {
                    let file_type = entry
                        .get("file_type")
                        .and_then(|f| f.get("@type"))
                        .and_then(Value::as_str)
                        .unwrap_or("fileTypeUnknown")
                        .to_string();
                    file_map.entry(file_type).or_default().add(sent, received);
                }
                "networkStatisticsEntryCall" => {
                    totals.calls.add(sent, received);
                }
                _ => {}
            }
        }
    }
    let mut file_types: Vec<FileTypeTotal> = file_map
        .into_iter()
        .map(|(kind, bytes)| FileTypeTotal { kind, bytes })
        .collect();
    file_types.sort_by(|a, b| a.kind.cmp(&b.kind));
    totals.file_types = file_types;
    totals
}

// ---------------------------------------------------------------- egui render

/// Render the network-statistics panel. Returns the TDLib requests the lead must send.
///
/// * `ctl`   — the live controller (mutated by UI input and emits requests).
/// * `state` — host-owned ephemeral UI state.
pub fn show(
    ui: &mut egui::Ui,
    ctl: &mut NetworkStats,
    state: &mut NetworkStatsUiState,
) -> Vec<Command> {
    let mut cmds: Vec<Command> = Vec::new();

    ui.heading("Network statistics");

    if let Some(err) = ctl.error()
        && !err.is_empty()
    {
        ui.colored_label(
            egui::Color32::from_rgb(0xff, 0x66, 0x66),
            format!("⚠ {err}"),
        );
    }

    ui.separator();

    if !ctl.ready() {
        ui.label("Connecting to TDLib…");
        return cmds;
    }

    ui.horizontal(|ui| {
        ui.checkbox(&mut state.only_current, "Only current session");
        if ui.button("Refresh").clicked() {
            cmds.extend(ctl.refresh(state.only_current));
        }
    });

    ui.horizontal(|ui| {
        if ctl.reset_pending() {
            if ui.button("Confirm reset").clicked() {
                cmds.extend(ctl.request_reset());
            }
            if ui.button("Cancel").clicked() {
                cmds.extend(ctl.cancel_reset());
            }
        } else if ui.button("Reset").clicked() {
            cmds.extend(ctl.request_reset());
        }
    });

    ui.separator();

    let totals = ctl.totals();
    ui.label(format!("Since: {}", totals.since_date));
    net_row(ui, "Mobile", &totals.mobile);
    net_row(ui, "WiFi", &totals.wifi);
    net_row(ui, "Roaming", &totals.roaming);
    net_row(ui, "Other", &totals.other);

    ui.separator();
    ui.label(format!("Calls: {}", format_both(&totals.calls)));
    for ft in &totals.file_types {
        ui.label(format!("{}: {}", ft.kind, format_both(&ft.bytes)));
    }

    ui.separator();
    ui.label(format!("Total sent: {}", format_bytes(totals.total.sent)));
    ui.label(format!(
        "Total received: {}",
        format_bytes(totals.total.received)
    ));

    cmds
}

fn net_row(ui: &mut egui::Ui, label: &str, b: &Bytes) {
    ui.label(format!("{label}: {}", format_both(b)));
}

fn format_both(b: &Bytes) -> String {
    format!("↑{} ↓{}", format_bytes(b.sent), format_bytes(b.received))
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn controller() -> NetworkStats {
        NetworkStats::new()
    }

    fn ready(c: &mut NetworkStats) {
        c.set_auth_ready();
    }

    fn stats_reply(extra: &str) -> String {
        json!({
            "@type": "networkStatistics",
            "@extra": extra,
            "since_date": 1700000000,
            "entries": [
                {
                    "@type": "networkStatisticsEntryFile",
                    "file_type": {"@type": "fileTypePhoto"},
                    "network_type": {"@type": "networkTypeMobile"},
                    "sent_bytes": 100,
                    "received_bytes": 2000,
                },
                {
                    "@type": "networkStatisticsEntryFile",
                    "file_type": {"@type": "fileTypeDocument"},
                    "network_type": {"@type": "networkTypeWiFi"},
                    "sent_bytes": 50,
                    "received_bytes": 300,
                },
                {
                    "@type": "networkStatisticsEntryCall",
                    "network_type": {"@type": "networkTypeMobile"},
                    "sent_bytes": 10,
                    "received_bytes": 20,
                    "duration": 5.5,
                },
                {
                    "@type": "networkStatisticsEntryFile",
                    "file_type": {"@type": "fileTypePhoto"},
                    "network_type": {"@type": "networkTypeMobileRoaming"},
                    "sent_bytes": 1,
                    "received_bytes": 2,
                },
            ],
        })
        .to_string()
    }

    // -------------------------------------------------------------- exact JSON

    #[test]
    fn refresh_emits_exact_json() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(true);
        let raw = match &cmds[0] {
            Command::Send(s) => s.clone(),
        };
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["@type"], "getNetworkStatistics");
        assert_eq!(v["only_current"], true);
        assert!(is_network_stats_extra(v["@extra"].as_str().unwrap()));
        // only_current is threaded through to the request exactly.
        let cmds = c.refresh(false);
        let raw = match &cmds[0] {
            Command::Send(s) => s.clone(),
        };
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["only_current"], false);
    }

    #[test]
    fn reset_is_armed_then_confirmed_exact_json() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.request_reset().is_empty(), "reset must be armed first");
        assert!(c.reset_pending());
        let cmds = c.request_reset();
        assert!(!c.reset_pending());
        let raw = match &cmds[0] {
            Command::Send(s) => s.clone(),
        };
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["@type"], "resetNetworkStatistics");
        assert!(is_network_stats_extra(v["@extra"].as_str().unwrap()));
        assert_eq!(c.cancel_reset(), vec![]);
    }

    // ------------------------------------------------------ parsing into totals

    #[test]
    fn network_statistics_reply_parses_totals() {
        let mut c = controller();
        ready(&mut c);
        let extra = extract_extra(&c.refresh(true));
        c.on_reply(&stats_reply(&extra));
        let t = c.totals();
        assert_eq!(t.since_date, 1700000000);
        // Mobile: 100/2000 + 10/20 + (roaming separate)
        assert_eq!(t.mobile.sent, 110);
        assert_eq!(t.mobile.received, 2020);
        assert_eq!(t.wifi.sent, 50);
        assert_eq!(t.wifi.received, 300);
        assert_eq!(t.roaming.sent, 1);
        assert_eq!(t.roaming.received, 2);
        assert_eq!(t.other.sent, 0);
        assert_eq!(t.other.received, 0);
        assert_eq!(t.calls.sent, 10);
        assert_eq!(t.calls.received, 20);
        // Total = sum of all entries.
        assert_eq!(t.total.sent, 100 + 50 + 10 + 1);
        assert_eq!(t.total.received, 2000 + 300 + 20 + 2);
        // Per file-type buckets.
        assert_eq!(t.file_types.len(), 2);
        assert_eq!(t.file_types[0].kind, "fileTypeDocument");
        assert_eq!(t.file_types[0].bytes.sent, 50);
        assert_eq!(t.file_types[1].kind, "fileTypePhoto");
        assert_eq!(t.file_types[1].bytes.sent, 100 + 1);
        assert_eq!(t.file_types[1].bytes.received, 2000 + 2);
    }

    #[test]
    fn error_reply_leaves_totals_unchanged() {
        let mut c = controller();
        ready(&mut c);
        let extra = extract_extra(&c.refresh(true));
        c.on_reply(&stats_reply(&extra));
        assert_eq!(c.totals().total.sent, 161);
        // A fresh refresh whose reply is an error: totals unchanged, message surfaced.
        let extra2 = extract_extra(&c.refresh(true));
        let err =
            json!({"@type":"error","@extra":extra2,"code":400,"message":"stats down"}).to_string();
        c.on_reply(&err);
        assert_eq!(c.totals().total.sent, 161, "totals unchanged on error");
        assert_eq!(c.error(), Some("Error 400: stats down"));
    }

    // ------------------------------------------------------------ correlation

    #[test]
    fn stale_token_and_stale_epoch_replies_are_dropped() {
        let mut c = controller();
        ready(&mut c);
        let extra1 = extract_extra(&c.refresh(true));
        let extra2 = extract_extra(&c.refresh(true)); // replaces outstanding
        c.on_reply(&stats_reply(&extra1));
        assert_eq!(c.totals().since_date, 0, "stale token must be dropped");
        c.on_reply(&stats_reply(&extra2));
        assert_eq!(c.totals().since_date, 1700000000);

        c.set_auth_ready();
        c.on_reply(&stats_reply(&extra2));
        assert_eq!(
            c.totals().since_date,
            0,
            "stale-epoch reply must be dropped"
        );
    }

    #[test]
    fn foreign_extra_and_garbage_are_ignored() {
        let mut c = controller();
        ready(&mut c);
        let _ = extract_extra(&c.refresh(true));
        c.on_reply(&json!({"@type":"networkStatistics","@extra":"fzpx0","entries":[]}).to_string());
        c.on_reply(&json!({"@type":"networkStatistics","@extra":"fznsx","entries":[]}).to_string());
        assert_eq!(c.totals().since_date, 0);
        assert!(c.on_reply("not json").is_empty());
    }

    // ------------------------------------------------------------ reset-reply

    #[test]
    fn reset_ok_triggers_fresh_statistics() {
        let mut c = controller();
        ready(&mut c);
        let _ = extract_extra(&c.refresh(true));
        let _ = c.request_reset(); // arm
        let extra = extract_extra(&c.request_reset());
        let cmds = c.on_reply(&json!({"@type":"ok","@extra":extra}).to_string());
        let raw = match &cmds[0] {
            Command::Send(s) => s.clone(),
        };
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["@type"], "getNetworkStatistics");
        assert!(is_network_stats_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn reset_error_surfaces_message() {
        let mut c = controller();
        ready(&mut c);
        let _ = c.request_reset();
        let extra = extract_extra(&c.request_reset());
        let cmds = c.on_reply(
            &json!({"@type":"error","@extra":extra,"code":500,"message":"boom"}).to_string(),
        );
        assert!(cmds.is_empty());
        assert_eq!(c.error(), Some("Error 500: boom"));
    }

    // ------------------------------------------------------------- not ready

    #[test]
    fn not_ready_issues_nothing() {
        let mut c = controller();
        assert!(c.refresh(true).is_empty());
        assert!(c.request_reset().is_empty());
        assert!(!c.ready());
        c.set_auth_ready();
        assert!(c.ready());
        c.set_auth_not_ready();
        assert!(!c.ready());
        assert_eq!(c.totals().since_date, 0);
    }

    // -------------------------------------------------------------- formatting

    #[test]
    fn byte_formatting_is_human_readable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GiB");
    }

    // ------------------------------------------------------------ egui render

    const SCREEN: egui::Vec2 = egui::vec2(460.0, 520.0);

    fn run(ctx: &egui::Context, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    #[test]
    fn render_not_ready_shows_connecting_and_emits_nothing() {
        let ctx = egui::Context::default();
        let mut c = NetworkStats::new();
        let mut state = NetworkStatsUiState::new();
        let mut cmds = Vec::new();
        let f = |ui: &mut egui::Ui| {
            cmds = show(ui, &mut c, &mut state);
        };
        run(&ctx, f);
        assert!(cmds.is_empty());
        assert!(!c.ready());
    }

    #[test]
    fn render_ready_idle_emits_nothing() {
        let ctx = egui::Context::default();
        let mut c = controller();
        ready(&mut c);
        let mut state = NetworkStatsUiState::new();
        let mut cmds = Vec::new();
        let f = |ui: &mut egui::Ui| {
            cmds = show(ui, &mut c, &mut state);
        };
        run(&ctx, f);
        assert!(
            cmds.is_empty(),
            "idle stats render should not emit commands"
        );
    }

    #[test]
    fn render_populated_totals() {
        let ctx = egui::Context::default();
        let mut c = controller();
        ready(&mut c);
        let extra = extract_extra(&c.refresh(true));
        c.on_reply(&stats_reply(&extra));
        let mut state = NetworkStatsUiState::new();
        let mut cmds = Vec::new();
        let f = |ui: &mut egui::Ui| {
            cmds = show(ui, &mut c, &mut state);
        };
        run(&ctx, f);
        assert!(cmds.is_empty());
        assert_eq!(c.totals().total.sent, 161);
    }

    #[test]
    fn ui_state_reset_clears_the_toggle() {
        let mut state = NetworkStatsUiState::new();
        state.only_current = true;
        state.reset();
        assert!(!state.only_current);
        assert_eq!(state, NetworkStatsUiState::default());
    }

    fn extract_extra(cmds: &[Command]) -> String {
        cmds.iter()
            .find_map(|c| match c {
                Command::Send(s) => serde_json::from_str::<Value>(s)
                    .ok()?
                    .get("@extra")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .expect("request must be correlated with an @extra")
    }

    #[test]
    fn tag_prefix_is_hex_only_and_unique() {
        assert!(is_network_stats_extra("fzns0"));
        assert!(is_network_stats_extra("fznsa"));
        assert!(!is_network_stats_extra("fzns"));
        assert!(!is_network_stats_extra("fzpx0"));
        assert!(!is_network_stats_extra("fznsx"));
    }
}
