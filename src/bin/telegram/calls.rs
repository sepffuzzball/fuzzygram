//! Runtime 1:1 voice call engine and lifecycle state machine.
//!
//! TDLib only carries call signalling (the `createCall`/`acceptCall`/
//! `discardCall`/`sendCallSignalingData` requests and the `updateCall`/
//! `updateNewCallSignalingData` updates); the actual media flows through the
//! NTgCalls WebRTC engine. This module owns the bridge between the two:
//!
//! * a [`CallEngine`] trait that abstracts the engine (real NTgCalls vs the fake
//!   test double),
//! * a real implementation that drives **every** blocking NTgCalls call on one
//!   dedicated worker thread, so the egui thread never runs C code. Commands go
//!   in on a channel and events come out on another; each dispatched call is
//!   bounded by a 10 s guard (a hung C call fails the call instead of freezing
//!   the UI).
//! * a pure [`CallSession`] state machine (idle / dialing / incoming /
//!   connecting / live) plus the request builders for the `fzvc` lane.
//!
//! NTgCalls callbacks fire on its own C++ threads; they only enqueue a typed
//! [`CallEngineEvent`] onto an mpsc channel (never touch egui). The session's
//! poll loop drains that channel and owns all UI state.

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::fmt;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::ntgcalls::{
    self, AudioDescription, MediaDescription, Ntgcalls, RtcServer, VideoDescription,
    VideoSourceGroup,
};

/// `@extra` prefix for correlated call requests.
pub const EXTRA_PREFIX: &str = "fzvc";

/// Whether an `@extra` belongs to this module's correlated call requests.
pub fn is_calls_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

/// Build a fresh `@extra` token for a call request.
pub fn calls_extra(seq: u64) -> String {
    format!("{EXTRA_PREFIX}{seq}")
}

/// `@extra` prefix for correlated group-video-chat (group call) requests. It is
/// deliberately disjoint from every other lane tag (see the parse.rs prefix
/// disjointness tests), and in particular it is never a prefix of, nor prefixed
/// by, the 1:1 `fzvc` call lane.
pub const GROUP_EXTRA_PREFIX: &str = "fzvg";

/// Whether an `@extra` belongs to this module's correlated group call requests.
pub fn is_group_extra(extra: &str) -> bool {
    extra.starts_with(GROUP_EXTRA_PREFIX)
}

/// Build a fresh `@extra` token for a group call request.
pub fn group_extra(seq: u64) -> String {
    format!("{GROUP_EXTRA_PREFIX}{seq}")
}

/// WebRTC library versions advertised in `callProtocol` when the engine is not
/// loaded yet. The real NTgCalls reported exactly these on the v3.0.7 spike;
/// they are the fallback only because a lazy engine may not be loaded at the
/// moment the first request is built, so the version list must be stable before
/// we can query `ntg_get_protocol`.
pub const DEFAULT_LIBRARY_VERSIONS: &[&str] = &["8.0.0", "9.0.0", "12.0.0", "13.0.0"];

/// Every dispatched NTgCalls command is bounded by this guard. The session records
/// a deadline when it enqueues a command and fails the call if the worker has not
/// reported an outcome within this window, so a genuinely hung C call can never
/// freeze the UI (the UI thread never blocks; it just notices the deadline passing).
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// A call-engine error (never logs ids/secrets; a short human-readable message).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallError {
    message: String,
}

impl CallError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CallError {}

impl From<String> for CallError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

/// The NTgCalls-reported connection state, mapped off the C enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionKind {
    Connected,
    Failed,
    Timeout,
    Closed,
}

/// A decoded video frame for the UI. Conversion from the NTgCalls I420 frame
/// happens off the UI thread (in the frames callback inside [`super::ntgcalls`]),
/// so the UI only ever receives an RGBA pixel buffer plus its dimensions. The
/// frame is bounded (a single latest frame per source is kept), so it can never
/// grow without limit.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoFrame {
    /// Decoded width in pixels (already rotation- and cap-applied).
    pub width: u32,
    /// Decoded height in pixels (already rotation- and cap-applied).
    pub height: u32,
    /// `width * height * 4` RGBA bytes (opaque alpha = 255).
    pub rgba: Vec<u8>,
}

/// The mailbox keeping only the newest decoded frame per source (remote and
/// self preview, plus each group-call participant endpoint). Older frames are
/// dropped rather than queued, so the mailbox is never unbounded. Shared between
/// the NTgCalls frames callback (writer) and the session UI (reader) via
/// `Arc<Mutex<VideoFrames>>`.
#[derive(Default)]
pub struct VideoFrames {
    /// Latest incoming (remote peer) video frame.
    pub remote: Option<VideoFrame>,
    /// Latest self-camera (capture) frame, used for the local preview.
    pub self_view: Option<VideoFrame>,
    /// Latest decoded frame per group-call participant video endpoint. Bounded by
    /// `GROUP_VIDEO_SLOTS`; only registered endpoints are ever stored.
    pub group: HashMap<String, VideoFrame>,
}

/// The routing table mapping a decoded playback frame's `ssrc` back to the
/// group-call participant endpoint it belongs to. The engine worker maintains it
/// as `add_group_video` / `remove_group_video` commands are processed; the NTgCalls
/// frames callback reads it to route group playback frames (never logged - the
/// ssrc and endpoint are internal keys).
#[derive(Default)]
pub(crate) struct VideoRouting {
    /// `ssrc -> endpoint` for every registered participant video track.
    ssrc_to_endpoint: HashMap<i64, String>,
    /// `endpoint -> the ssrcs it registered`, so a remove can unregister them all.
    endpoint_ssrcs: HashMap<String, Vec<i64>>,
}

impl VideoRouting {
    /// Register an endpoint's source groups: every source id in every group maps
    /// to this endpoint. `endpoint_ssrcs` records them so a later remove can
    /// unregister the exact set.
    pub(crate) fn add_endpoint(&mut self, endpoint: &str, source_groups: &[VideoSourceGroup]) {
        self.remove_endpoint(endpoint);
        let mut ssrcs = Vec::new();
        for group in source_groups {
            for source in &group.source_ids {
                let ssrc = i64::from(*source);
                self.ssrc_to_endpoint.insert(ssrc, endpoint.to_string());
                ssrcs.push(ssrc);
            }
        }
        self.endpoint_ssrcs.insert(endpoint.to_string(), ssrcs);
    }

    /// Unregister an endpoint and every ssrc it owned.
    fn remove_endpoint(&mut self, endpoint: &str) {
        if let Some(ssrcs) = self.endpoint_ssrcs.remove(endpoint) {
            for ssrc in ssrcs {
                self.ssrc_to_endpoint.remove(&ssrc);
            }
        }
    }

    /// Drop every registered route (on group call end / account switch).
    fn clear(&mut self) {
        self.ssrc_to_endpoint.clear();
        self.endpoint_ssrcs.clear();
    }

    /// Look up the endpoint owning `ssrc`, if any. The returned `&str` borrows
    /// this routing table, so callers that need it past the lock scope must clone.
    pub(crate) fn get(&self, ssrc: &i64) -> Option<&str> {
        self.ssrc_to_endpoint.get(ssrc).map(|s| s.as_str())
    }

    /// Whether no endpoint is registered (no ssrc routes and no endpoint groups).
    /// Used by tests to confirm a group call end / account switch cleared the table.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.ssrc_to_endpoint.is_empty() && self.endpoint_ssrcs.is_empty()
    }
}

/// Which video source a [`VideoFrame`] belongs to (remote peer vs local camera
/// preview). The frames callback uses this to route a frame to the right mailbox
/// slot; tests inject frames the same way. Test-only (references come from the
/// `#[cfg(test)]` fake engine's frame injection).
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoSource {
    /// Incoming video from the remote peer (playback external camera).
    Remote,
    /// The local camera capture (self preview).
    SelfView,
    /// A group-call participant's video, keyed by its endpoint.
    Group(String),
}

/// A convenience getter for the number of bytes an RGBA [`VideoFrame`] would
/// need, used only for bounds checks in tests.
#[cfg(test)]
pub fn video_frame_byte_len(width: u32, height: u32) -> usize {
    (width as usize) * (height as usize) * 4
}

/// One engine command op, matched back to the [`CallEngineEvent::CommandDone`] /
/// [`CallEngineEvent::CommandFailed`] the worker emits for it. The session uses it
/// to gate state changes (e.g. mute only applies on `CommandDone`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallOp {
    CreateP2p,
    SkipExchange,
    ConnectP2p,
    SendSignaling,
    SetMute {
        muted: bool,
    },
    SetCamera {
        on: bool,
    },
    Stop,
    /// Create a group call room (the NTgCalls counterpart of `createVideoChat` /
    /// the join-payload generation). The worker delivers the join payload through
    /// a [`CallEngineEvent::GroupPayload`] event before the command outcome.
    CreateGroup,
    /// Connect the already-joined group call transport using the server's join
    /// response (the string TDLib returned for `joinVideoChat`).
    ConnectGroup,
    /// Toggle the local camera for a group video chat. The resulting state is
    /// reported asynchronously via `CommandDone(SetGroupCamera { on })`, so the
    /// UI only flips on the worker's ack.
    SetGroupCamera {
        on: bool,
    },
    /// Register a group-call participant's incoming video track (the engine's
    /// counterpart of adding a remote source). The endpoint is carried so the
    /// session can match a failure back to the tile it concerns (non-fatal).
    AddGroupVideo {
        endpoint: String,
    },
    /// Unregister a group-call participant's incoming video track.
    RemoveGroupVideo {
        endpoint: String,
    },
    /// Begin a local screen-share presentation (the NTgCalls counterpart of
    /// `startGroupCallScreenSharing`'s payload generation). The worker delivers
    /// the presentation payload through a [`CallEngineEvent::PresentationPayload`]
    /// event before the command outcome, exactly as `CreateGroup` does for the
    /// join payload.
    InitPresentation,
    /// Connect the presentation transport using the server's response to
    /// `startGroupCallScreenSharing` (the string TDLib returned as `Text`).
    ConnectPresentation,
    /// End the local screen-share presentation (the engine counterpart of
    /// `endGroupCallScreenSharing`). A failure is silent - the share simply ends.
    StopPresentation,
}

impl CallOp {
    /// Whether `self` is the same logical command as `other`. For `SetMute` the exact
    /// requested state is not part of identity: the worker reports the *actual* mic state
    /// (which may already be what was requested), so the tie-in ack can carry a different
    /// `muted` value than was enqueued. The session only needs to match the command kind
    /// when clearing the command guard, so `SetMute` ops match each other regardless of
    /// the booleans.
    pub fn same_kind(&self, other: &CallOp) -> bool {
        match (self, other) {
            (CallOp::SetMute { .. }, CallOp::SetMute { .. }) => true,
            _ => self == other,
        }
    }
}

/// A typed event emitted by a [`CallEngine`] to the session. NTgCalls callbacks
/// (which fire on its own threads) only ever build one of these and enqueue it;
/// they never touch UI state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallEngineEvent {
    /// NTgCalls produced signaling bytes for `chat_id` that must be relayed to
    /// the peer via `sendCallSignalingData`.
    SignalingOut { chat_id: i64, data: Vec<u8> },
    /// The NTgCalls connection state changed for `chat_id`.
    Connection { chat_id: i64, state: ConnectionKind },
    /// An engine command completed successfully on the worker thread.
    CommandDone { op: CallOp },
    /// An engine command failed on the worker thread. The UI always fails the call.
    CommandFailed { op: CallOp },
    /// The library produced a group call join payload for `chat_id` (from
    /// `ntg_create_call`). The session hands this payload to TDLib in
    /// `joinVideoChat`; its `ssrc` becomes `audio_source_id`.
    GroupPayload { chat_id: i64, payload: String },
    /// The library produced a screen-share join payload for `chat_id` (from
    /// `ntg_init_presentation`). The session hands this payload to TDLib in
    /// `startGroupCallScreenSharing`; its `ssrc` becomes `audio_source_id`.
    PresentationPayload { chat_id: i64, payload: String },
}

/// A TDLib `callServer` relay server, translated into the engine input. Never
/// logged (no servers/ids in Debug is deliberate - see `CallSession`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallServer {
    pub id: u64,
    pub ipv4: String,
    pub ipv6: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub turn: bool,
    pub stun: bool,
    pub tcp: bool,
    pub peer_tag: Vec<u8>,
}

/// The engine abstraction. The real [`NtgcallsEngine`] runs every method on a
/// dedicated worker thread; the fake records calls for headless tests. Every
/// command method is **enqueue-only**: it hands the command to the worker and
/// returns immediately (the only error is a worker that has gone away). The
/// worker reports the outcome asynchronously through a
/// [`CallEngineEvent::CommandDone`] / [`CallEngineEvent::CommandFailed`], so the
/// egui thread never waits on a C call.
pub trait CallEngine: Send {
    /// Open the p2p transport to `user_id` (the NTgCalls counterpart of
    /// `createCall`/`acceptCall`; no network is dialled yet). `is_video` enables
    /// the video lane (the worker attaches the remote external camera source so
    /// incoming frames flow); `camera_on` additionally requests the local camera
    /// capture source when a camera device exists.
    fn create_p2p(&self, user_id: i64, is_video: bool, camera_on: bool) -> Result<(), CallError>;
    /// Toggle the local camera for the call (enqueue-only). The resulting state
    /// is reported asynchronously via `CommandDone(SetCamera { on })`, so it
    /// carries no return value.
    fn set_camera(&self, user_id: i64, on: bool) -> Result<(), CallError>;
    /// Hand the derived DH encryption key to NTgCalls, skipping key exchange.
    fn skip_exchange(&self, user_id: i64, key: &[u8], is_outgoing: bool) -> Result<(), CallError>;
    /// Connect the p2p transport using the negotiated relay servers.
    fn connect_p2p(
        &self,
        user_id: i64,
        servers: &[CallServer],
        versions: &[String],
        allow_p2p: bool,
        custom_parameters: &str,
    ) -> Result<(), CallError>;
    /// Send peer-to-peer signaling bytes to the peer.
    fn send_signaling(&self, user_id: i64, data: &[u8]) -> Result<(), CallError>;
    /// Mute/unmute the microphone. The resulting state is reported asynchronously
    /// via `CommandDone(SetMute { muted })`, so it carries no return value.
    fn set_mute(&self, user_id: i64, muted: bool) -> Result<(), CallError>;
    /// Create a group call room (the NTgCalls counterpart of `createVideoChat` /
    /// join-payload generation). The join payload is delivered asynchronously via
    /// a [`CallEngineEvent::GroupPayload`] event; the command outcome is reported
    /// as `CommandDone(CreateGroup)` / `CommandFailed(CreateGroup)`. `chat_id` is
    /// the connection key NTgCalls uses for group calls (negative for chats).
    fn create_group(&self, chat_id: i64) -> Result<(), CallError>;
    /// Connect the group call transport using the server's join response (the
    /// string TDLib returned for `joinVideoChat`). The resulting connection state
    /// is reported asynchronously via the connection-change event; the command
    /// outcome is reported as `CommandDone(ConnectGroup)` / `CommandFailed(ConnectGroup)`.
    fn connect_group(&self, chat_id: i64, response: &str) -> Result<(), CallError>;
    /// Toggle the local camera for a group video chat (enqueue-only). The chat is
    /// never failed for the camera: a missing device or a worker failure leaves the
    /// camera off and the chat running, reported asynchronously via
    /// `CommandDone(SetGroupCamera { on })` / `CommandFailed(SetGroupCamera { on })`.
    fn set_group_camera(&self, chat_id: i64, on: bool) -> Result<(), CallError>;
    /// Register a group-call participant's incoming video track so its playback
    /// frames, identified by source-group ssrcs, are routed to the session. This is
    /// the engine counterpart of adding a video source for `user_id` under
    /// `endpoint`. `source_groups` is never logged. The outcome is reported
    /// asynchronously via `CommandDone(AddGroupVideo { endpoint })` /
    /// `CommandFailed(AddGroupVideo { endpoint })` (non-fatal).
    fn add_group_video(
        &self,
        chat_id: i64,
        user_id: i64,
        endpoint: &str,
        source_groups: &[VideoSourceGroup],
    ) -> Result<(), CallError>;
    /// Unregister a group-call participant's incoming video track. The outcome is
    /// reported asynchronously via `CommandDone(RemoveGroupVideo { endpoint })` /
    /// `CommandFailed(RemoveGroupVideo { endpoint })` (non-fatal).
    fn remove_group_video(&self, chat_id: i64, endpoint: &str) -> Result<(), CallError>;
    /// Begin a local screen-share presentation for `chat_id` (enqueue-only). The
    /// worker delivers the presentation join payload asynchronously via a
    /// [`CallEngineEvent::PresentationPayload`] event; the command outcome is
    /// reported as `CommandDone(InitPresentation)` / `CommandFailed(InitPresentation)`.
    /// A presentation failure is never fatal to the group video chat.
    fn init_presentation(&self, chat_id: i64) -> Result<(), CallError>;
    /// Connect the presentation transport using the server's response to
    /// `startGroupCallScreenSharing`. The command outcome is reported as
    /// `CommandDone(ConnectPresentation)` / `CommandFailed(ConnectPresentation)`.
    fn connect_presentation(&self, chat_id: i64, response: &str) -> Result<(), CallError>;
    /// End the local screen-share presentation (enqueue-only). The outcome is
    /// reported as `CommandDone(StopPresentation)` / `CommandFailed(StopPresentation)`;
    /// a failure is silent - the share simply ends.
    fn stop_presentation(&self, chat_id: i64) -> Result<(), CallError>;
    /// Stop the call transport (fire-and-forget; never fails the call).
    fn stop(&self, user_id: i64) -> Result<(), CallError>;
    /// Pop the next pending engine event, or `None` when nothing is pending.
    fn try_next_event(&self) -> Option<CallEngineEvent>;
    /// The shared mailbox holding only the latest video frame per source. The
    /// default returns an empty mailbox (used by the fake engine); the real
    /// engine returns its actual shared handle.
    fn frame_views(&self) -> Arc<Mutex<VideoFrames>> {
        Arc::new(Mutex::new(VideoFrames::default()))
    }
    /// Clear both stored video frames (on call end). The default is a no-op.
    fn clear_frames(&self) {}
    /// Whether a local camera device exists (used to decide the initial camera
    /// state). Defaults to `false`; the fake engine may override it.
    fn camera_available(&self) -> bool {
        false
    }
    /// Whether a local screen-capture device exists (gates the "Share screen"
    /// control). Defaults to `false`; never panics on a headless host. The fake
    /// engine may override it.
    fn screen_available(&self) -> bool {
        false
    }
    /// The WebRTC library versions to advertise in `callProtocol`, when the
    /// engine is loaded and has reported them (via `ntg_get_protocol`).
    fn library_versions(&self) -> Option<Vec<String>> {
        None
    }
}

// ---------------------------------------------------------------- request builders

/// Build a `callProtocol` object with the application's supported protocol:
/// UDP p2p + reflectors enabled, API layer 65..92, and the given WebRTC library
/// versions. `min_layer`/`max_layer` follow the TDLib schema comment.
pub fn call_protocol_value(library_versions: &[String]) -> serde_json::Value {
    serde_json::json!({
        "@type": "callProtocol",
        "udp_p2p": true,
        "udp_reflector": true,
        "min_layer": 65,
        "max_layer": 92,
        "library_versions": library_versions,
    })
}

/// Build a `createCall` request for `user_id`.
pub fn create_call_request(
    user_id: i64,
    library_versions: &[String],
    is_video: bool,
    extra: &str,
) -> String {
    let protocol = call_protocol_value(library_versions);
    serde_json::json!({
        "@type": "createCall",
        "user_id": user_id,
        "protocol": protocol,
        "is_video": is_video,
        "@extra": extra,
    })
    .to_string()
}

/// Build an `acceptCall` request for `call_id`.
pub fn accept_call_request(call_id: i32, library_versions: &[String], extra: &str) -> String {
    let protocol = call_protocol_value(library_versions);
    serde_json::json!({
        "@type": "acceptCall",
        "call_id": call_id,
        "protocol": protocol,
        "@extra": extra,
    })
    .to_string()
}

/// Build a `discardCall` request. `is_video` is always false for this 1:1 voice
/// lane; `connection_id` is `0` because NTgCalls does not surface one.
#[allow(clippy::too_many_arguments)]
pub fn discard_call_request(
    call_id: i32,
    is_disconnected: bool,
    duration: i64,
    is_video: bool,
    connection_id: i64,
    invite_link: &str,
    extra: &str,
) -> String {
    serde_json::json!({
        "@type": "discardCall",
        "call_id": call_id,
        "is_disconnected": is_disconnected,
        "invite_link": invite_link,
        "duration": duration,
        "is_video": is_video,
        "connection_id": connection_id,
        "@extra": extra,
    })
    .to_string()
}

/// Build a `sendCallSignalingData` request; `data` is base64-encoded (TDLib
/// `bytes` fields are base64 strings in JSON).
pub fn send_call_signaling_request(call_id: i32, data: &[u8], extra: &str) -> String {
    let encoded = super::base64::encode(data);
    serde_json::json!({
        "@type": "sendCallSignalingData",
        "call_id": call_id,
        "data": encoded,
        "@extra": extra,
    })
    .to_string()
}

// ---------------------------------------------------------------- group call request builders

/// The `audio_source_id` from an NTgCalls group join payload. This must equal
/// the `ssrc` value the library embedded in the payload (the spike verified
/// `audio_source_id = payload.ssrc`). Parsing fails closed to `0` on a
/// malformed/absent `ssrc`, so a join never panics over a bad payload.
pub fn parse_group_audio_source_id(payload: &str) -> i32 {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return 0;
    };
    v.get("ssrc")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0) as i32
}

/// Build a `createVideoChat` request (create a video chat bound to a chat).
/// `title` is empty to use the chat title; the call starts immediately.
pub fn create_video_chat_request(chat_id: i64, title: &str, extra: &str) -> String {
    serde_json::json!({
        "@type": "createVideoChat",
        "chat_id": chat_id,
        "title": title,
        "start_date": 0,
        "is_rtmp_stream": false,
        "@extra": extra,
    })
    .to_string()
}

/// Build a `joinVideoChat` request. `participant_user_id` is the current user's
/// id (the call is joined as that user); `audio_source_id` is the `ssrc` from
/// the NTgCalls join payload, and `payload` is that same payload string. Both
/// are handed to TDLib verbatim in `groupCallJoinParameters`, which is exactly
/// what NTgCalls consumes later via `ntg_connect`.
pub fn join_video_chat_request(
    group_call_id: i32,
    participant_user_id: i64,
    audio_source_id: i32,
    payload: &str,
    is_muted: bool,
    extra: &str,
) -> String {
    serde_json::json!({
        "@type": "joinVideoChat",
        "group_call_id": group_call_id,
        "participant_id": {
            "@type": "messageSenderUser",
            "user_id": participant_user_id,
        },
        "join_parameters": {
            "@type": "groupCallJoinParameters",
            "audio_source_id": audio_source_id,
            "payload": payload,
            "is_muted": is_muted,
            "is_my_video_enabled": false,
        },
        "invite_hash": "",
        "@extra": extra,
    })
    .to_string()
}

/// Build a `toggleGroupCallParticipantIsMuted` request for the current user
/// (`participant_user_id`). Mute state for self is deliberately toggled in both
/// the engine and TDLib (the engine is the source of truth for the UI, but the
/// server must be told too).
pub fn toggle_group_participant_muted_request(
    group_call_id: i32,
    participant_user_id: i64,
    is_muted: bool,
    extra: &str,
) -> String {
    serde_json::json!({
        "@type": "toggleGroupCallParticipantIsMuted",
        "group_call_id": group_call_id,
        "participant_id": {
            "@type": "messageSenderUser",
            "user_id": participant_user_id,
        },
        "is_muted": is_muted,
        "@extra": extra,
    })
    .to_string()
}

/// Build a `leaveGroupCall` request.
pub fn leave_group_call_request(group_call_id: i32, extra: &str) -> String {
    serde_json::json!({
        "@type": "leaveGroupCall",
        "group_call_id": group_call_id,
        "@extra": extra,
    })
    .to_string()
}

/// Build an `endGroupCall` request.
pub fn end_group_call_request(group_call_id: i32, extra: &str) -> String {
    serde_json::json!({
        "@type": "endGroupCall",
        "group_call_id": group_call_id,
        "@extra": extra,
    })
    .to_string()
}

/// Build a `loadGroupCallParticipants` request. Asking TDLib to load the
/// participant list surfaces the rows through `updateGroupCallParticipant`
/// (never through a single reply), so the reply only needs to be correlated.
pub fn load_group_call_participants_request(group_call_id: i32, limit: i32, extra: &str) -> String {
    serde_json::json!({
        "@type": "loadGroupCallParticipants",
        "group_call_id": group_call_id,
        "limit": limit,
        "@extra": extra,
    })
    .to_string()
}

/// Build a `toggleGroupCallIsMyVideoEnabled` request: tell the server whether the
/// local participant's video is toggled on. The engine camera and this server-side
/// flag are toggled together, but the engine is the source of truth for the UI.
pub fn toggle_group_call_video_enabled_request(
    group_call_id: i32,
    is_my_video_enabled: bool,
    extra: &str,
) -> String {
    serde_json::json!({
        "@type": "toggleGroupCallIsMyVideoEnabled",
        "group_call_id": group_call_id,
        "is_my_video_enabled": is_my_video_enabled,
        "@extra": extra,
    })
    .to_string()
}

/// Build a `startGroupCallScreenSharing` request. `audio_source_id` is the
/// `ssrc` parsed from the NTgCalls presentation payload (the library's
/// `audio_source_id`), and `payload` is that same presentation payload string.
/// TDLib replies to this with a `Text` join response, which the session hands
/// to `ntg_connect(chat_id, response, is_presentation = true)`.
pub fn start_group_call_screen_sharing_request(
    group_call_id: i32,
    audio_source_id: i32,
    payload: &str,
    extra: &str,
) -> String {
    serde_json::json!({
        "@type": "startGroupCallScreenSharing",
        "group_call_id": group_call_id,
        "audio_source_id": audio_source_id,
        "payload": payload,
        "@extra": extra,
    })
    .to_string()
}

/// Build an `endGroupCallScreenSharing` request (the server counterpart of
/// stopping the local presentation). TDLib replies with `Ok`, which the app
/// ignores.
pub fn end_group_call_screen_sharing_request(group_call_id: i32, extra: &str) -> String {
    serde_json::json!({
        "@type": "endGroupCallScreenSharing",
        "group_call_id": group_call_id,
        "@extra": extra,
    })
    .to_string()
}

// ---------------------------------------------------------------- call lifecycle

/// The lifecycle of the current 1:1 call. Pure state - the session drives the
/// transitions and renders the corresponding windows.
#[derive(Clone, Debug, PartialEq)]
pub enum Lifecycle {
    /// No call known.
    Idle,
    /// Outgoing dialing, waiting for the peer to accept.
    Dialing {
        peer: i64,
        call_id: i32,
        is_video: bool,
    },
    /// Incoming, awaiting the user's accept/decline.
    Incoming {
        peer: i64,
        call_id: i32,
        is_video: bool,
    },
    /// Exchanging keys / connecting before the transport is established. The ready
    /// emojis are already known and shown while connecting.
    Connecting {
        peer: i64,
        call_id: i32,
        is_outgoing: bool,
        started: Instant,
        emojis: Vec<String>,
        is_video: bool,
    },
    /// An established, in-progress call.
    Live {
        peer: i64,
        call_id: i32,
        is_outgoing: bool,
        started: Instant,
        muted: bool,
        emojis: Vec<String>,
        is_video: bool,
    },
}

impl Lifecycle {
    pub fn peer(&self) -> Option<i64> {
        match self {
            Lifecycle::Idle => None,
            Lifecycle::Dialing { peer, .. }
            | Lifecycle::Incoming { peer, .. }
            | Lifecycle::Connecting { peer, .. }
            | Lifecycle::Live { peer, .. } => Some(*peer),
        }
    }
    pub fn call_id(&self) -> Option<i32> {
        match self {
            Lifecycle::Idle => None,
            Lifecycle::Dialing { call_id, .. }
            | Lifecycle::Incoming { call_id, .. }
            | Lifecycle::Connecting { call_id, .. }
            | Lifecycle::Live { call_id, .. } => Some(*call_id),
        }
    }
    pub fn is_active(&self) -> bool {
        !matches!(self, Lifecycle::Idle)
    }
    /// Whether this is a video call. `false` for `Idle` and for voice calls.
    pub fn is_video(&self) -> bool {
        match self {
            Lifecycle::Dialing { is_video, .. }
            | Lifecycle::Incoming { is_video, .. }
            | Lifecycle::Connecting { is_video, .. }
            | Lifecycle::Live { is_video, .. } => *is_video,
            Lifecycle::Idle => false,
        }
    }
    /// The elapsed call duration in whole seconds, counted only once the call is
    /// actually established (`Live`); `None` while dialing/connecting, so a discard
    /// before the transport connects reports 0.
    pub fn duration_secs(&self, now: Instant) -> Option<u64> {
        match self {
            Lifecycle::Live { started, .. } => {
                Some(now.saturating_duration_since(*started).as_secs())
            }
            _ => None,
        }
    }
}

/// The 1:1 call state machine plus the lazy engine. The session holds exactly one
/// of these; it never creates a second. `available` is set at startup from
/// `ntgcalls::resolve_library_path()` (the path file exists); if it is false the
/// UI hides call affordances. The library itself is loaded lazily on the first
/// call; a load failure latches `failed_loaded` so calls stay hidden for the
/// rest of the session.
pub struct CallSession {
    engine: Option<Box<dyn CallEngine>>,
    lifecycle: Lifecycle,
    extra_next: u64,
    available: bool,
    failed_loaded: bool,
    /// Test-only: when set, `ensure_engine` treats the next lazy load as failing (the
    /// load never touches the filesystem), latching `failed_loaded` exactly like a real
    /// load error. Never toggled in production, so it has no behaviour effect there.
    load_failure: bool,
}

impl CallSession {
    pub fn new(available: bool) -> Self {
        Self {
            engine: None,
            lifecycle: Lifecycle::Idle,
            extra_next: 0,
            available,
            failed_loaded: false,
            load_failure: false,
        }
    }

    /// Whether call affordances may be shown (startup path OK and no load
    /// failure has latched).
    pub fn available(&self) -> bool {
        self.available && !self.failed_loaded
    }

    /// Override the startup availability flag (used by tests to force calls on regardless
    /// of whether the library path exists on the host).
    #[cfg(test)]
    pub fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    /// Test only: simulate a lazy engine load failure. No engine is injected, so the next
    /// `ensure_engine` attempt fails (without touching the filesystem) and latches the
    /// session unavailable, exactly as a real load error would.
    #[cfg(test)]
    pub fn set_engine_load_failure(&mut self) {
        self.load_failure = true;
    }

    /// Whether a call is currently known (dialing/incoming/connecting/live).
    pub fn is_active(&self) -> bool {
        self.lifecycle.is_active()
    }

    pub fn lifecycle(&self) -> &Lifecycle {
        &self.lifecycle
    }

    pub fn set_lifecycle(&mut self, lifecycle: Lifecycle) {
        self.lifecycle = lifecycle;
    }

    /// Update only the mute flag of a live call (no-op for any other lifecycle). Used by the
    /// session after a successful `set_mute` so the UI reflects the engine-confirmed state.
    pub fn set_muted(&mut self, muted: bool) {
        if let Lifecycle::Live { muted: m, .. } = &mut self.lifecycle {
            *m = muted;
        }
    }

    pub fn engine(&self) -> Option<&dyn CallEngine> {
        self.engine.as_deref()
    }

    /// Replace the engine (used by tests to inject a fake).
    #[cfg(test)]
    pub fn set_engine(&mut self, engine: Box<dyn CallEngine>) {
        self.engine = Some(engine);
    }

    /// Lazy-load the NTgCalls library on the first call. Returns `true` when an
    /// engine is available. On a load failure it latches `failed_loaded` so the
    /// UI hides calls for the rest of the session (never panics).
    pub fn ensure_engine(&mut self) -> bool {
        if self.engine.is_some() {
            return true;
        }
        if self.failed_loaded {
            return false;
        }
        // A test seam may force the lazy load to fail without touching the filesystem,
        // exercising the same "load failed -> latch unavailable" path the session uses.
        let load_result = if self.load_failure {
            Err("forced test load failure".to_string())
        } else {
            ntgcalls::resolve_library_path().and_then(|path| Ntgcalls::load(&path))
        };
        match load_result {
            Ok(calls) => {
                self.engine = Some(Box::new(NtgcallsEngine::new(calls)));
                true
            }
            Err(_) => {
                self.failed_loaded = true;
                false
            }
        }
    }

    /// The WebRTC library versions to advertise. When an engine is loaded and
    /// reports them via `ntg_get_protocol`, use those; otherwise fall back to the
    /// stable default list (only ever used before the first call loads).
    pub fn library_versions(&self) -> Vec<String> {
        if let Some(versions) = self
            .engine
            .as_ref()
            .and_then(|engine| engine.library_versions())
        {
            return versions;
        }
        DEFAULT_LIBRARY_VERSIONS
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// A fresh monotonic `fzvc<n>` correlation token for a call request.
    pub fn fresh_extra(&mut self) -> String {
        let seq = self.extra_next;
        self.extra_next = self.extra_next.wrapping_add(1);
        calls_extra(seq)
    }

    /// Discard the active call: best-effort engine stop and clear to Idle.
    pub fn teardown(&mut self) {
        if let Some(engine) = self.engine.as_ref()
            && let Some(peer) = self.lifecycle.peer()
        {
            let _ = engine.stop(peer);
        }
        self.lifecycle = Lifecycle::Idle;
    }
}

// ---------------------------------------------------------------- real engine

/// A command dispatched from the session thread to the NTgCalls worker thread.
/// No reply channel: the worker reports the outcome as a
/// [`CallEngineEvent::CommandDone`] / [`CallEngineEvent::CommandFailed`].
enum Command {
    CreateP2p {
        user_id: i64,
        is_video: bool,
        camera_on: bool,
    },
    SkipExchange {
        user_id: i64,
        key: Vec<u8>,
        is_outgoing: bool,
    },
    ConnectP2p {
        user_id: i64,
        servers: Vec<CallServer>,
        versions: Vec<String>,
        allow_p2p: bool,
        custom_parameters: String,
    },
    SendSignaling {
        user_id: i64,
        data: Vec<u8>,
    },
    SetMute {
        user_id: i64,
        muted: bool,
    },
    SetCamera {
        user_id: i64,
        on: bool,
    },
    CreateGroup {
        chat_id: i64,
    },
    ConnectGroup {
        chat_id: i64,
        response: String,
    },
    SetGroupCamera {
        chat_id: i64,
        on: bool,
    },
    AddGroupVideo {
        chat_id: i64,
        user_id: i64,
        endpoint: String,
        source_groups: Vec<VideoSourceGroup>,
    },
    RemoveGroupVideo {
        chat_id: i64,
        endpoint: String,
    },
    InitPresentation {
        chat_id: i64,
    },
    ConnectPresentation {
        chat_id: i64,
        response: String,
    },
    StopPresentation {
        chat_id: i64,
    },
    Stop {
        user_id: i64,
    },
}

/// The context handed to NTgCalls callbacks as `user_data`. It carries an mpsc
/// sender and the shared video-frame mailbox. Callbacks (which fire on NTgCalls
/// C++ threads) enqueue a typed event and write frames into the mailbox, never
/// touching UI state. It is leaked for the process lifetime so a late callback
/// never dereferences a freed pointer. `pub(crate)` because the C callback
/// trampolines live in [`super::ntgcalls`] (keeping every `unsafe` block in that
/// module) and must reach the sender/mailbox through this context.
pub(crate) struct CallbackCtx {
    pub(crate) tx: Sender<CallEngineEvent>,
    pub(crate) frames: Arc<Mutex<VideoFrames>>,
    /// The ssrc -> endpoint routing table for group-call participant video tracks.
    /// The engine worker maintains it on add/remove; the frames callback reads it.
    pub(crate) routing: Arc<Mutex<VideoRouting>>,
}

/// The real call engine. Commands are sent to one dedicated worker thread (the
/// thread that owns the NTgCalls instance and runs every blocking C call), and
/// events are returned through a separate channel. Each dispatched call waits
/// for its reply under a 10 s guard so a hung C call fails instead of stalling
/// the UI.
pub struct NtgcallsEngine {
    commands: Sender<Command>,
    events: Receiver<CallEngineEvent>,
    worker: Option<JoinHandle<()>>,
    /// The WebRTC library versions reported by `ntg_get_protocol`, cached at
    /// construction. The session reads this to build `callProtocol` before a call;
    /// the worker never re-queries it (the value is stable for the process).
    worker_versions: Option<Vec<String>>,
    /// The shared mailbox keeping only the latest video frame per source. The
    /// worker's frames callback writes to it; the session reads it to render the
    /// remote/self video. Drops older frames, so it is always bounded.
    frames: Arc<Mutex<VideoFrames>>,
    /// The ssrc -> endpoint routing table for group-call participant video tracks
    /// (shared with the worker's callback context). Cleared on group call end /
    /// account switch alongside the frames.
    routing: Arc<Mutex<VideoRouting>>,
    /// Whether a camera device exists, determined during engine setup. The
    /// session uses this to decide the initial camera-on state for a video call.
    camera_available: bool,
    /// Whether a screen-capture device exists, determined during engine setup.
    /// The session uses this to gate the "Share screen" control.
    screen_available: bool,
}

impl NtgcallsEngine {
    pub fn new(calls: Ntgcalls) -> Self {
        // Snapshot the protocol (ntg_get_protocol) once, before the instance is
        // moved to the worker thread. A tiny synchronous C call at engine setup is
        // fine - it is not on a per-frame path.
        let worker_versions = calls
            .protocol()
            .ok()
            .map(|protocol| protocol.library_versions.clone());
        // Enumerate the default media devices once, at setup, so the worker can
        // attach the camera/screen and the session can decide the initial camera
        // state and whether to offer screen sharing. No device on a headless
        // host yields None for each.
        let (mic_name, speaker_name, camera_name, screen_name) =
            calls.default_devices().unwrap_or((None, None, None, None));
        let camera_available = camera_name.is_some();
        let screen_available = screen_name.is_some();
        let frames = Arc::new(Mutex::new(VideoFrames::default()));
        let routing = Arc::new(Mutex::new(VideoRouting::default()));
        let (events_tx, events_rx) = mpsc::channel();
        let (commands_tx, commands_rx) = mpsc::channel();
        // Leak the callback context: it must outlive the NTgCalls instance (and any of
        // its worker threads). Since NTgCalls threads may outlive a call, a leaked
        // (process-lifetime) context guarantees the user_data pointer handed to the C
        // callbacks never dangles. The sender stays valid for as long as the context
        // is leaked; the receiver is the engine's `events` channel. The shared frame
        // mailbox is cloned in so the frames callback can write to it.
        let ctx = Arc::new(CallbackCtx {
            tx: events_tx.clone(),
            frames: Arc::clone(&frames),
            routing: Arc::clone(&routing),
        });
        let worker = std::thread::Builder::new()
            .name("fzvc".to_string())
            .spawn(move || {
                worker_loop(
                    calls,
                    commands_rx,
                    events_tx,
                    ctx,
                    mic_name,
                    speaker_name,
                    camera_name,
                    screen_name,
                )
            })
            .expect("spawn the call engine worker thread");
        Self {
            commands: commands_tx,
            events: events_rx,
            worker: Some(worker),
            worker_versions,
            frames,
            routing,
            camera_available,
            screen_available,
        }
    }

    /// Enqueue a `Command` for the worker and return immediately. The worker owns
    /// every blocking C call; this thread only hands the command over. The only error
    /// is a worker that has already gone away (drop of the engine).
    fn dispatch(&self, command: Command) -> Result<(), CallError> {
        if self.commands.send(command).is_err() {
            return Err(CallError::new("call engine worker stopped"));
        }
        Ok(())
    }
}

impl Drop for NtgcallsEngine {
    fn drop(&mut self) {
        // The command sender is dropped after this method returns, which makes the
        // worker's `commands.recv()` return `Err`, ending its loop. Dropping the
        // `JoinHandle` detaches the thread; it exits on its own (never blocks us).
        if let Some(worker) = self.worker.take() {
            drop(worker);
        }
    }
}

impl CallEngine for NtgcallsEngine {
    fn create_p2p(&self, user_id: i64, is_video: bool, camera_on: bool) -> Result<(), CallError> {
        self.dispatch(Command::CreateP2p {
            user_id,
            is_video,
            camera_on,
        })
    }
    fn set_camera(&self, user_id: i64, on: bool) -> Result<(), CallError> {
        self.dispatch(Command::SetCamera { user_id, on })
    }
    fn skip_exchange(&self, user_id: i64, key: &[u8], is_outgoing: bool) -> Result<(), CallError> {
        self.dispatch(Command::SkipExchange {
            user_id,
            key: key.to_vec(),
            is_outgoing,
        })
    }
    fn connect_p2p(
        &self,
        user_id: i64,
        servers: &[CallServer],
        versions: &[String],
        allow_p2p: bool,
        custom_parameters: &str,
    ) -> Result<(), CallError> {
        self.dispatch(Command::ConnectP2p {
            user_id,
            servers: servers.to_vec(),
            versions: versions.to_vec(),
            allow_p2p,
            custom_parameters: custom_parameters.to_string(),
        })
    }
    fn send_signaling(&self, user_id: i64, data: &[u8]) -> Result<(), CallError> {
        self.dispatch(Command::SendSignaling {
            user_id,
            data: data.to_vec(),
        })
    }
    fn set_mute(&self, user_id: i64, muted: bool) -> Result<(), CallError> {
        self.dispatch(Command::SetMute { user_id, muted })
    }
    fn create_group(&self, chat_id: i64) -> Result<(), CallError> {
        self.dispatch(Command::CreateGroup { chat_id })
    }
    fn connect_group(&self, chat_id: i64, response: &str) -> Result<(), CallError> {
        self.dispatch(Command::ConnectGroup {
            chat_id,
            response: response.to_string(),
        })
    }
    fn set_group_camera(&self, chat_id: i64, on: bool) -> Result<(), CallError> {
        self.dispatch(Command::SetGroupCamera { chat_id, on })
    }
    fn add_group_video(
        &self,
        chat_id: i64,
        user_id: i64,
        endpoint: &str,
        source_groups: &[VideoSourceGroup],
    ) -> Result<(), CallError> {
        self.dispatch(Command::AddGroupVideo {
            chat_id,
            user_id,
            endpoint: endpoint.to_string(),
            source_groups: source_groups.to_vec(),
        })
    }
    fn remove_group_video(&self, chat_id: i64, endpoint: &str) -> Result<(), CallError> {
        self.dispatch(Command::RemoveGroupVideo {
            chat_id,
            endpoint: endpoint.to_string(),
        })
    }
    fn init_presentation(&self, chat_id: i64) -> Result<(), CallError> {
        self.dispatch(Command::InitPresentation { chat_id })
    }
    fn connect_presentation(&self, chat_id: i64, response: &str) -> Result<(), CallError> {
        self.dispatch(Command::ConnectPresentation {
            chat_id,
            response: response.to_string(),
        })
    }
    fn stop_presentation(&self, chat_id: i64) -> Result<(), CallError> {
        self.dispatch(Command::StopPresentation { chat_id })
    }
    fn stop(&self, user_id: i64) -> Result<(), CallError> {
        self.dispatch(Command::Stop { user_id })
    }
    fn try_next_event(&self) -> Option<CallEngineEvent> {
        self.events.try_recv().ok()
    }
    fn frame_views(&self) -> Arc<Mutex<VideoFrames>> {
        Arc::clone(&self.frames)
    }
    fn clear_frames(&self) {
        // Recover a poisoned mailbox in place; clearing the frames is always safe.
        let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        frames.remote = None;
        frames.self_view = None;
        frames.group.clear();
        // Drop the mailbox guard before locking the routing table (the frames
        // callback acquires them in this same order: routing first, then frames,
        // so never hold one while acquiring the other in the opposite order).
        drop(frames);
        let mut routing = self.routing.lock().unwrap_or_else(|e| e.into_inner());
        routing.clear();
    }
    fn camera_available(&self) -> bool {
        self.camera_available
    }
    fn screen_available(&self) -> bool {
        self.screen_available
    }
    fn library_versions(&self) -> Option<Vec<String>> {
        self.worker_versions.as_ref().cloned()
    }
}

// ---------------------------------------------------------------- worker thread

/// Send a `CommandDone`/`CommandFailed` outcome for `op` on the events channel.
fn emit_cmd_result(events_tx: &Sender<CallEngineEvent>, op: CallOp, result: Result<(), CallError>) {
    match result {
        Ok(()) => {
            let _ = events_tx.send(CallEngineEvent::CommandDone { op });
        }
        Err(_) => {
            let _ = events_tx.send(CallEngineEvent::CommandFailed { op });
        }
    }
}

/// The NTgCalls worker thread. Owns the instance, registers the callbacks,
/// builds the device CStrings from the pre-enumerated default devices, and
/// processes every command in order. All blocking `ntg_*` calls happen here,
/// never on the UI thread. Each command's outcome is reported back asynchronously
/// (a `CommandDone`/`CommandFailed`), so the UI thread never waits.
#[allow(clippy::too_many_arguments)]
fn worker_loop(
    calls: Ntgcalls,
    commands: Receiver<Command>,
    events_tx: Sender<CallEngineEvent>,
    ctx: Arc<CallbackCtx>,
    mic_name: Option<String>,
    speaker_name: Option<String>,
    camera_name: Option<String>,
    screen_name: Option<String>,
) {
    // Leak one Arc for the C callbacks: they must stay valid for the process lifetime
    // (NTgCalls worker threads may fire long after the engine is dropped). The worker's
    // own `ctx` Arc is dropped on exit, leaving only this leaked reference, so the
    // context is never freed.
    let callback_ctx = Arc::into_raw(Arc::clone(&ctx)) as *mut c_void;
    // Register the signaling-data, connection-change and frames callbacks. Errors
    // here are non-fatal (a missing callback means we just don't receive events).
    let _ = calls.on_signaling_data_callback(ntgcalls::signaling_cb, callback_ctx);
    let _ = calls.on_connection_change_callback(ntgcalls::connection_cb, callback_ctx);
    let _ = calls.on_frames_callback(ntgcalls::frames_cb, callback_ctx);

    // Build the device-name CStrings (the engine already enumerated the default
    // devices at setup; the names are re-encoded here and kept alive for the
    // duration of every call this worker drives).
    let mic_c = mic_name
        .as_deref()
        .map(|name| CString::new(name).unwrap_or_default());
    let speaker_c = speaker_name
        .as_deref()
        .map(|name| CString::new(name).unwrap_or_default());
    let camera_c = camera_name
        .as_deref()
        .map(|name| CString::new(name).unwrap_or_default());
    let screen_c = screen_name
        .as_deref()
        .map(|name| CString::new(name).unwrap_or_default());

    // The per-chat capture intent for group calls. Updated only on a confirmed command
    // outcome, so the lane never drops a source that is actually in use.
    let mut capture_states: HashMap<i64, GroupCaptureState> = HashMap::new();

    while let Ok(command) = commands.recv() {
        match command {
            Command::CreateP2p {
                user_id,
                is_video,
                camera_on,
            } => {
                let result: Result<(), CallError> = (|| {
                    calls.create_p2p_call(user_id).map_err(CallError::new)?;
                    // Attach the default microphone/speaker sources. Camera is
                    // attached only for a video call with the camera switched on
                    // and a camera device present (never for voice, so a stray
                    // camera_on flag cannot enable the capture camera on voice).
                    let mic = mic_c
                        .as_ref()
                        .map(|name| AudioDescription::device(name.as_ptr() as *mut c_char));
                    let speaker = speaker_c
                        .as_ref()
                        .map(|name| AudioDescription::device(name.as_ptr() as *mut c_char));
                    let with_camera = is_video && camera_on;
                    let camera = if with_camera {
                        camera_c
                            .as_ref()
                            .map(|name| VideoDescription::camera(name.as_ptr() as *mut c_char))
                    } else {
                        None
                    };
                    let mut capture = MediaDescription::capture(
                        mic.as_ref()
                            .map(|a| a as *const AudioDescription as *mut AudioDescription),
                        speaker
                            .as_ref()
                            .map(|a| a as *const AudioDescription as *mut AudioDescription),
                        camera
                            .as_ref()
                            .map(|v| v as *const VideoDescription as *mut VideoDescription),
                    );
                    // Bring the capture lane up with the camera. If the camera device
                    // fails to open, retry once without it: the audio still works and
                    // the call proceeds with the camera off (never fail the whole call).
                    let mut camera_open_failed = false;
                    let mut rc = calls
                        .set_stream_sources(user_id, ntgcalls::NTG_STREAM_MODE_CAPTURE, capture)
                        .map_err(CallError::new);
                    if rc.is_err() && with_camera {
                        camera_open_failed = true;
                        capture = MediaDescription::capture(
                            mic.as_ref()
                                .map(|a| a as *const AudioDescription as *mut AudioDescription),
                            speaker
                                .as_ref()
                                .map(|a| a as *const AudioDescription as *mut AudioDescription),
                            None,
                        );
                        rc = calls
                            .set_stream_sources(user_id, ntgcalls::NTG_STREAM_MODE_CAPTURE, capture)
                            .map_err(CallError::new);
                    }
                    rc?;
                    if is_video {
                        // Configure the playback camera as an external source so
                        // NTgCalls delivers remote video frames to the frames
                        // callback (which stores only the latest per source).
                        let external = VideoDescription::external();
                        let playback = MediaDescription::playback_external_camera(
                            &external as *const VideoDescription as *mut VideoDescription,
                        );
                        calls
                            .set_stream_sources(
                                user_id,
                                ntgcalls::NTG_STREAM_MODE_PLAYBACK,
                                playback,
                            )
                            .map_err(CallError::new)?;
                    }
                    if camera_open_failed {
                        // Report the camera as unavailable, non-fatally, BEFORE the
                        // CreateP2p CommandDone. The session's bookkeeping treats an
                        // unsolicited SetCamera failure as harmless (see
                        // on_call_command_failed) and the call continues without a camera.
                        let _ = events_tx.send(CallEngineEvent::CommandFailed {
                            op: CallOp::SetCamera { on: true },
                        });
                    }
                    Ok(())
                })();
                emit_cmd_result(&events_tx, CallOp::CreateP2p, result);
            }
            Command::SkipExchange {
                user_id,
                key,
                is_outgoing,
            } => {
                let result = calls
                    .skip_exchange(user_id, &key, is_outgoing)
                    .map_err(CallError::new);
                emit_cmd_result(&events_tx, CallOp::SkipExchange, result);
            }
            Command::ConnectP2p {
                user_id,
                servers,
                versions,
                allow_p2p,
                custom_parameters,
            } => {
                let result: Result<(), CallError> = {
                    let mut rtc_servers = Vec::with_capacity(servers.len());
                    // Keep every CString/tag alive across the connect call.
                    let mut keep: Vec<CString> = Vec::new();
                    let mut keep_tags: Vec<Vec<u8>> = Vec::new();
                    for server in &servers {
                        let ipv4 = CString::new(server.ipv4.clone()).unwrap_or_default();
                        let ipv6 = CString::new(server.ipv6.clone()).unwrap_or_default();
                        let username = server
                            .username
                            .as_deref()
                            .map(|u| CString::new(u).unwrap_or_default());
                        let password = server
                            .password
                            .as_deref()
                            .map(|p| CString::new(p).unwrap_or_default());
                        let mut tag = server.peer_tag.clone();
                        let tag_ptr = if tag.is_empty() {
                            std::ptr::null_mut()
                        } else {
                            tag.as_mut_ptr()
                        };
                        let tag_len = tag.len();
                        rtc_servers.push(RtcServer {
                            id: server.id,
                            ipv4: ipv4.as_ptr() as *mut c_char,
                            ipv6: ipv6.as_ptr() as *mut c_char,
                            port: server.port,
                            username: username
                                .as_ref()
                                .map(|c| c.as_ptr() as *mut c_char)
                                .unwrap_or(std::ptr::null_mut()),
                            password: password
                                .as_ref()
                                .map(|c| c.as_ptr() as *mut c_char)
                                .unwrap_or(std::ptr::null_mut()),
                            turn: server.turn,
                            stun: server.stun,
                            tcp: server.tcp,
                            peer_tag: tag_ptr,
                            peer_tag_len: tag_len,
                        });
                        keep.push(ipv4);
                        keep.push(ipv6);
                        if let Some(u) = username {
                            keep.push(u);
                        }
                        if let Some(p) = password {
                            keep.push(p);
                        }
                        keep_tags.push(tag);
                    }
                    let version_cstrings: Vec<CString> = versions
                        .iter()
                        .map(|v| CString::new(v.as_str()).unwrap_or_default())
                        .collect();
                    calls
                        .connect_p2p(
                            user_id,
                            &rtc_servers,
                            &version_cstrings,
                            allow_p2p,
                            &custom_parameters,
                        )
                        .map_err(CallError::new)
                };
                emit_cmd_result(&events_tx, CallOp::ConnectP2p, result);
            }
            Command::SendSignaling { user_id, data } => {
                let result = calls
                    .send_signaling_data(user_id, &data)
                    .map_err(CallError::new);
                emit_cmd_result(&events_tx, CallOp::SendSignaling, result);
            }
            Command::SetMute { user_id, muted } => {
                let result: Result<bool, CallError> = if muted {
                    calls.mute(user_id).map_err(CallError::new)
                } else {
                    calls.unmute(user_id).map_err(CallError::new)
                };
                match result {
                    Ok(actual) => {
                        let _ = events_tx.send(CallEngineEvent::CommandDone {
                            op: CallOp::SetMute { muted: actual },
                        });
                    }
                    Err(_) => {
                        let _ = events_tx.send(CallEngineEvent::CommandFailed {
                            op: CallOp::SetMute { muted },
                        });
                    }
                }
            }
            Command::SetCamera { user_id, on } => {
                // Re-run the capture source configuration with the camera attached
                // or detached. This is `ntg_set_stream_sources` on the CAPTURE lane
                // (NOT `ntg_pause`/`ntg_resume`, which would pause every capture
                // stream including the microphone). It does not touch the playback
                // source, so remote video keeps flowing.
                // A block (not an immediately-invoked closure) scopes the device
                // descriptions so they outlive the synchronous `set_stream_sources`.
                let result: Result<(), CallError> = {
                    let mic = mic_c
                        .as_ref()
                        .map(|name| AudioDescription::device(name.as_ptr() as *mut c_char));
                    let speaker = speaker_c
                        .as_ref()
                        .map(|name| AudioDescription::device(name.as_ptr() as *mut c_char));
                    let camera = if on {
                        camera_c
                            .as_ref()
                            .map(|name| VideoDescription::camera(name.as_ptr() as *mut c_char))
                    } else {
                        None
                    };
                    let capture = MediaDescription::capture(
                        mic.as_ref()
                            .map(|a| a as *const AudioDescription as *mut AudioDescription),
                        speaker
                            .as_ref()
                            .map(|a| a as *const AudioDescription as *mut AudioDescription),
                        camera
                            .as_ref()
                            .map(|v| v as *const VideoDescription as *mut VideoDescription),
                    );
                    calls
                        .set_stream_sources(user_id, ntgcalls::NTG_STREAM_MODE_CAPTURE, capture)
                        .map_err(CallError::new)
                };
                emit_cmd_result(&events_tx, CallOp::SetCamera { on }, result);
            }
            Command::CreateGroup { chat_id } => {
                // The library returns the join payload directly (it is the NTgCalls
                // counterpart of the join-payload generation). Deliver the payload
                // as an event so the session can hand it to `joinVideoChat`, then
                // report the command outcome.
                let result: Result<(), CallError> = match calls.create_group_call(chat_id) {
                    Ok(payload) => {
                        let _ = events_tx.send(CallEngineEvent::GroupPayload { chat_id, payload });
                        Ok(())
                    }
                    Err(e) => Err(CallError::new(e)),
                };
                emit_cmd_result(&events_tx, CallOp::CreateGroup, result);
            }
            Command::ConnectGroup { chat_id, response } => {
                // `ntg_connect` consumes the server's join response string. The
                // `is_presentation` flag is always false for the voice lane.
                let result = calls
                    .connect(chat_id, &response, false)
                    .map_err(CallError::new);
                emit_cmd_result(&events_tx, CallOp::ConnectGroup, result);
            }
            Command::SetGroupCamera { chat_id, on } => {
                // Re-run the capture source configuration for the group call with the
                // camera attached or detached (never `ntg_pause`/`ntg_resume`, which
                // would pause every capture stream including the microphone). The screen
                // source, if a presentation is active, is kept (a camera toggle must not
                // silently take the screen down). The intended camera flag flips only on a
                // success, so a failure cannot leave the lane in a state the toggle did
                // not actually reach.
                let screen_on = capture_states
                    .get(&chat_id)
                    .map(|s| s.screen_on)
                    .unwrap_or(false);
                let result = set_group_capture(
                    &calls, chat_id, &mic_c, &speaker_c, &camera_c, &screen_c, on, screen_on,
                );
                if result.is_ok() {
                    capture_states.entry(chat_id).or_default().camera_on = on;
                }
                emit_cmd_result(&events_tx, CallOp::SetGroupCamera { on }, result);
            }
            Command::AddGroupVideo {
                chat_id,
                user_id,
                endpoint,
                source_groups,
            } => {
                // Register one participant's incoming video track: build the C
                // `ntg_ssrc_group` array from the parsed source groups, then hand
                // it to the library. On success the ssrc -> endpoint routing is
                // updated so the frames callback routes playback frames to this
                // participant. The assigned `out` ssrc is not used for routing (the
                // routing is keyed by the declared source ids), but the call is
                // still made so NTgCalls starts delivering the track.
                let result: Result<(), CallError> = (|| {
                    let mut keep_cstrings: Vec<CString> = Vec::with_capacity(source_groups.len());
                    let mut keep_ssrcs: Vec<Vec<u32>> = Vec::with_capacity(source_groups.len());
                    let mut groups: Vec<ntgcalls::SsrcGroup> =
                        Vec::with_capacity(source_groups.len());
                    for group in &source_groups {
                        let semantics = CString::new(group.semantics.clone()).unwrap_or_default();
                        let ssrcs = group.source_ids.clone();
                        groups.push(ntgcalls::SsrcGroup {
                            semantics: semantics.as_ptr() as *mut c_char,
                            ssrcs: ssrcs.as_ptr() as *mut u32,
                            ssrcs_len: ssrcs.len(),
                        });
                        keep_cstrings.push(semantics);
                        keep_ssrcs.push(ssrcs);
                    }
                    calls
                        .add_incoming_video(chat_id, user_id, &endpoint, &groups)
                        .map_err(CallError::new)?;
                    // Register the routes and pre-create a no-op mailbox slot so the
                    // session can start showing a "Waiting for video..." tile.
                    let mut routing = ctx.routing.lock().unwrap_or_else(|e| e.into_inner());
                    routing.add_endpoint(&endpoint, &source_groups);
                    Ok(())
                })();
                emit_cmd_result(&events_tx, CallOp::AddGroupVideo { endpoint }, result);
            }
            Command::RemoveGroupVideo { chat_id, endpoint } => {
                let result = calls
                    .remove_incoming_video(chat_id, &endpoint)
                    .map_err(CallError::new)
                    .map(|_| ());
                if result.is_ok() {
                    // Lock ordering: routing first, then frames, matching the frames
                    // callback. Drop the stale mailbox frame so the tile's texture is
                    // not kept showing a frame that no longer arrives.
                    let mut routing = ctx.routing.lock().unwrap_or_else(|e| e.into_inner());
                    routing.remove_endpoint(&endpoint);
                    let mut frames = ctx.frames.lock().unwrap_or_else(|e| e.into_inner());
                    frames.group.remove(&endpoint);
                }
                emit_cmd_result(&events_tx, CallOp::RemoveGroupVideo { endpoint }, result);
            }
            Command::InitPresentation { chat_id } => {
                // Begin a local screen-share presentation: reconfigure the capture lane
                // with the screen source ADDED (the camera stays on if it was on), then
                // ask the library for the presentation payload. The payload is delivered
                // as a `PresentationPayload` event before the outcome. A missing screen
                // device yields a capture with no screen, which succeeds (the share fails
                // closed but the chat continues). If the presentation fails to start after
                // the sources were re-set, the lane is reverted to the no-screen capture
                // (camera kept, screen dropped) before the failure is reported.
                let camera_on = capture_states
                    .get(&chat_id)
                    .map(|s| s.camera_on)
                    .unwrap_or(false);
                let result: Result<(), CallError> = (|| {
                    set_group_capture(
                        &calls, chat_id, &mic_c, &speaker_c, &camera_c, &screen_c, camera_on, true,
                    )?;
                    let payload = calls.init_presentation(chat_id).map_err(CallError::new)?;
                    let _ =
                        events_tx.send(CallEngineEvent::PresentationPayload { chat_id, payload });
                    Ok(())
                })();
                if result.is_err() {
                    // Revert to the pre-share capture (camera kept, screen dropped) so a
                    // failed init cannot leave the screen source installed.
                    let _ = set_group_capture(
                        &calls, chat_id, &mic_c, &speaker_c, &camera_c, &screen_c, camera_on, false,
                    );
                }
                if result.is_ok() {
                    capture_states.entry(chat_id).or_default().screen_on = true;
                }
                emit_cmd_result(&events_tx, CallOp::InitPresentation, result);
            }
            Command::ConnectPresentation { chat_id, response } => {
                // `ntg_connect` consumes the server's startGroupCallScreenSharing
                // response string. The `is_presentation` flag is true: this lanes
                // carries the screen-share stream, not the voice/video lane.
                let result = calls
                    .connect(chat_id, &response, true)
                    .map_err(CallError::new);
                emit_cmd_result(&events_tx, CallOp::ConnectPresentation, result);
            }
            Command::StopPresentation { chat_id } => {
                // End the local screen-share presentation: drop the screen source from the
                // capture lane (the camera is kept if it was on), then stop the
                // presentation. A failure is silent - the session ends the share either
                // way. The screen flag is cleared only on a confirmed stop.
                let camera_on = capture_states
                    .get(&chat_id)
                    .map(|s| s.camera_on)
                    .unwrap_or(false);
                // Re-set the capture lane without the screen (best-effort: the call may
                // already be gone), keeping the camera if it was on.
                let _ = set_group_capture(
                    &calls, chat_id, &mic_c, &speaker_c, &camera_c, &screen_c, camera_on, false,
                );
                let result = calls.stop_presentation(chat_id).map_err(CallError::new);
                if result.is_ok() {
                    capture_states.entry(chat_id).or_default().screen_on = false;
                }
                emit_cmd_result(&events_tx, CallOp::StopPresentation, result);
            }
            Command::Stop { user_id } => {
                let result = calls.stop(user_id).map_err(CallError::new);
                emit_cmd_result(&events_tx, CallOp::Stop, result);
            }
        }
    }
    // All send commands were dropped (engine dropped): the worker exits, dropping
    // the NTgCalls instance (its Drop destroys the handle).
}

/// The current capture-source intent for a group call, tracked per chat in the worker. A
/// flag is flipped only when the corresponding command succeeds, so the capture lane never
/// drops the camera or screen that is actually in use (a camera toggle cannot silently take
/// the screen down, an init failure cannot leave the screen installed, and a stop cannot
/// take the camera down).
#[derive(Default, Clone, Copy)]
struct GroupCaptureState {
    camera_on: bool,
    screen_on: bool,
}

/// Decide which capture sources to attach given the intended on/off flags and whether the
/// corresponding devices exist. A source is attached only when it is both intended AND its
/// device is available; otherwise it is omitted (the chat continues with that source off).
/// Returns `(use_camera, use_screen)`.
fn capture_plan(
    camera_on: bool,
    camera_device: bool,
    screen_on: bool,
    screen_device: bool,
) -> (bool, bool) {
    (camera_on && camera_device, screen_on && screen_device)
}

/// Configure the group-call capture lane from the intended camera/screen on/off flags. The
/// microphone and speaker are always attached when a device is present; the camera and
/// screen are attached only when both intended and available (see [`capture_plan`]). A
/// missing device never fails the call - the source is simply left off. The descriptions
/// are created here and outlive the synchronous `set_stream_sources`, so no pointer is
/// dangling when the C call copies the config.
#[allow(clippy::too_many_arguments)]
fn set_group_capture(
    calls: &Ntgcalls,
    chat_id: i64,
    mic_c: &Option<CString>,
    speaker_c: &Option<CString>,
    camera_c: &Option<CString>,
    screen_c: &Option<CString>,
    camera_on: bool,
    screen_on: bool,
) -> Result<(), CallError> {
    let plan = capture_plan(camera_on, camera_c.is_some(), screen_on, screen_c.is_some());
    let mic = mic_c
        .as_ref()
        .map(|name| AudioDescription::device(name.as_ptr() as *mut c_char));
    let speaker = speaker_c
        .as_ref()
        .map(|name| AudioDescription::device(name.as_ptr() as *mut c_char));
    let camera = if plan.0 {
        camera_c
            .as_ref()
            .map(|name| VideoDescription::camera(name.as_ptr() as *mut c_char))
    } else {
        None
    };
    let screen = if plan.1 {
        screen_c
            .as_ref()
            .map(|name| VideoDescription::screen(name.as_ptr() as *mut c_char))
    } else {
        None
    };
    let capture = MediaDescription::capture_with_video(
        mic.as_ref()
            .map(|a| a as *const AudioDescription as *mut AudioDescription),
        speaker
            .as_ref()
            .map(|a| a as *const AudioDescription as *mut AudioDescription),
        camera
            .as_ref()
            .map(|v| v as *const VideoDescription as *mut VideoDescription),
        screen
            .as_ref()
            .map(|v| v as *const VideoDescription as *mut VideoDescription),
    );
    calls
        .set_stream_sources(chat_id, ntgcalls::NTG_STREAM_MODE_CAPTURE, capture)
        .map_err(CallError::new)
}

// ---------------------------------------------------------------- fake engine

#[cfg(test)]
use std::collections::VecDeque;

/// A headless [`CallEngine`] for tests. It records every dispatched call and can
/// inject events. No NTgCalls/TDLib involved. Set a failure to have every command
/// return `Err` (for the "call failed" paths). Uses `Arc<Mutex<...>>` internally so a
/// test can keep a handle to inspect the recorded ops after the engine is moved into
/// a `Box<dyn CallEngine>` (the trait is `Send`, so `Rc`/`RefCell` would not fit).
#[cfg(test)]
pub struct FakeCallEngine {
    records: Arc<Mutex<Vec<FakeOp>>>,
    events: Arc<Mutex<VecDeque<CallEngineEvent>>>,
    fail: Option<String>,
    /// Whether command methods auto-emit a `CommandDone`/`CommandFailed` outcome. A
    /// test may hold back acks to assert that no state changes before the worker
    /// reports back; it then injects the outcome itself via [`FakeCallEngine::push_event`].
    ack: bool,
    library_versions: Vec<String>,
    /// Whether a camera device is reported as available (mirrors the real engine's
    /// `ntg_get_media_devices` result). Defaults to `false`.
    camera_available: bool,
    /// Whether a screen-capture device is reported as available (mirrors the real
    /// engine's `ntg_get_media_devices` result). Defaults to `false`.
    screen_available: bool,
    /// The shared video-frame mailbox (mirrors the real engine's shared handle).
    frames: Arc<Mutex<VideoFrames>>,
    /// The shared ssrc -> endpoint routing table (mirrors the real engine's). The
    /// real worker maintains it on group add/remove; the fake mirrors the same
    /// updates so group-frame injection is consistent.
    routing: Arc<Mutex<VideoRouting>>,
}

/// A recorded fake-engine operation and its arguments (for assertions).
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub enum FakeOp {
    CreateP2p {
        user_id: i64,
        is_video: bool,
        camera_on: bool,
    },
    SkipExchange {
        user_id: i64,
        is_outgoing: bool,
    },
    ConnectP2p {
        user_id: i64,
        servers: usize,
        versions: usize,
        allow_p2p: bool,
        custom_parameters: String,
    },
    SendSignaling(i64),
    SetMute {
        user_id: i64,
        muted: bool,
    },
    SetCamera {
        user_id: i64,
        on: bool,
    },
    CreateGroup {
        chat_id: i64,
    },
    ConnectGroup {
        chat_id: i64,
        /// The server's join response text handed verbatim to `ntg_connect`.
        response: String,
    },
    SetGroupCamera {
        chat_id: i64,
        on: bool,
    },
    AddGroupVideo {
        chat_id: i64,
        user_id: i64,
        /// The internal endpoint id (never logged).
        endpoint: String,
        /// The number of source groups declared (never logged as ids).
        source_groups: usize,
    },
    RemoveGroupVideo {
        chat_id: i64,
        /// The internal endpoint id (never logged).
        endpoint: String,
    },
    InitPresentation {
        chat_id: i64,
    },
    ConnectPresentation {
        chat_id: i64,
        /// The server's startGroupCallScreenSharing response text handed verbatim
        /// to `ntg_connect`.
        response: String,
    },
    StopPresentation {
        chat_id: i64,
    },
    Stop(i64),
}

/// The join payload injected by [`FakeCallEngine::create_group`]. It is a real
/// JSON NTgCalls join payload so the session's `audio_source_id = payload.ssrc`
/// derivation is exercised end to end (never a placeholder string).
#[cfg(test)]
pub(crate) const FAKE_GROUP_PAYLOAD: &str =
    r#"{"ufrag":"u","pwd":"p","fingerprints":[],"ssrc":12345,"ssrc-groups":[]}"#;

/// The presentation payload injected by [`FakeCallEngine::init_presentation`]. It
/// is a real JSON NTgCalls presentation payload carrying a fixed positive `ssrc`
/// (which becomes `audio_source_id = payload.ssrc`), so the session's screen-share
/// flow is exercised end to end (never a placeholder string).
#[cfg(test)]
pub(crate) const FAKE_PRESENTATION_PAYLOAD: &str =
    r#"{"ufrag":"u","pwd":"p","fingerprints":[],"ssrc":11111,"ssrc-groups":[]}"#;

#[cfg(test)]
impl FakeCallEngine {
    pub fn new() -> Self {
        Self {
            records: Arc::new(Mutex::new(Vec::new())),
            events: Arc::new(Mutex::new(VecDeque::new())),
            fail: None,
            ack: true,
            library_versions: DEFAULT_LIBRARY_VERSIONS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            camera_available: false,
            screen_available: false,
            frames: Arc::new(Mutex::new(VideoFrames::default())),
            routing: Arc::new(Mutex::new(VideoRouting::default())),
        }
    }
    /// Mark whether a camera device is available (used by video-call tests).
    pub fn set_camera_available(&mut self, available: bool) {
        self.camera_available = available;
    }
    /// Mark whether a screen-capture device is available (used by screen-share
    /// tests; defaults to `false` so headless tests never gate the control on).
    pub fn set_screen_available(&mut self, available: bool) {
        self.screen_available = available;
    }
    /// Inject a decoded video frame into the mailbox, as the real frames callback
    /// would. `remote`/`self_view`/`Group(endpoint)` select which source the frame
    /// is stored under.
    pub fn push_frame(&self, source: VideoSource, frame: VideoFrame) {
        // Recover a poisoned mailbox in place so a test can keep injecting frames.
        let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        match source {
            VideoSource::Remote => frames.remote = Some(frame),
            VideoSource::SelfView => frames.self_view = Some(frame),
            VideoSource::Group(endpoint) => {
                frames.group.insert(endpoint, frame);
            }
        }
    }
    /// A shared handle to the recorded ops, kept before the engine is boxed so a test can
    /// assert on the sequence even though the engine itself is moved into the session.
    pub fn records_handle(&self) -> Arc<Mutex<Vec<FakeOp>>> {
        Arc::clone(&self.records)
    }
    /// A shared handle to the injectable event queue.
    pub fn events_handle(&self) -> Arc<Mutex<VecDeque<CallEngineEvent>>> {
        Arc::clone(&self.events)
    }
    /// A shared handle to the ssrc -> endpoint routing table, so a test can inspect
    /// that a group call end / account switch cleared every registered endpoint.
    pub fn routing_handle(&self) -> Arc<Mutex<VideoRouting>> {
        Arc::clone(&self.routing)
    }
    pub fn records(&self) -> Vec<FakeOp> {
        self.records.lock().unwrap().clone()
    }
    pub fn push_event(&self, event: CallEngineEvent) {
        self.events.lock().unwrap().push_back(event);
    }
    pub fn set_fail(&mut self, fail: Option<String>) {
        self.fail = fail;
    }
    /// Set whether command methods auto-emit an outcome event (`true`, the default) or
    /// hold their ack back so a test can inject the outcome manually.
    pub fn set_ack(&mut self, ack: bool) {
        self.ack = ack;
    }
    /// Record a fake engine op and return its configured outcome.
    fn record(&self, op: FakeOp) -> Result<(), CallError> {
        self.records.lock().unwrap().push(op);
        match &self.fail {
            Some(msg) => Err(CallError::new(msg.clone())),
            None => Ok(()),
        }
    }
    /// Emit the command outcome when acks are enabled.
    fn ack_outcome(&self, op: CallOp, result: &Result<(), CallError>) {
        if !self.ack {
            return;
        }
        let event = match result {
            Ok(()) => CallEngineEvent::CommandDone { op },
            Err(_) => CallEngineEvent::CommandFailed { op },
        };
        self.events.lock().unwrap().push_back(event);
    }
    /// Record an op, then (when acks are enabled) push the matching outcome.
    fn run(&self, op: CallOp, record: FakeOp) -> Result<(), CallError> {
        let result = self.record(record);
        self.ack_outcome(op, &result);
        result
    }
}

#[cfg(test)]
impl CallEngine for FakeCallEngine {
    fn create_p2p(&self, user_id: i64, is_video: bool, camera_on: bool) -> Result<(), CallError> {
        self.run(
            CallOp::CreateP2p,
            FakeOp::CreateP2p {
                user_id,
                is_video,
                camera_on,
            },
        )
    }
    fn set_camera(&self, user_id: i64, on: bool) -> Result<(), CallError> {
        // Enqueue-only, matching the real `NtgcallsEngine`: the synchronous call never
        // fails. The worker reports success/failure through a `CommandDone`/`CommandFailed`
        // event, which the session treats as non-fatal for the camera (the call continues
        // with the camera off). Returning `Err` here would wrongly make `engine_enqueue_call_cmd`
        // conclude the worker is gone and end the call.
        let result = self.record(FakeOp::SetCamera { user_id, on });
        self.ack_outcome(CallOp::SetCamera { on }, &result);
        Ok(())
    }
    fn skip_exchange(&self, user_id: i64, _key: &[u8], is_outgoing: bool) -> Result<(), CallError> {
        self.run(
            CallOp::SkipExchange,
            FakeOp::SkipExchange {
                user_id,
                is_outgoing,
            },
        )
    }
    fn connect_p2p(
        &self,
        user_id: i64,
        servers: &[CallServer],
        versions: &[String],
        allow_p2p: bool,
        custom_parameters: &str,
    ) -> Result<(), CallError> {
        self.run(
            CallOp::ConnectP2p,
            FakeOp::ConnectP2p {
                user_id,
                servers: servers.len(),
                versions: versions.len(),
                allow_p2p,
                custom_parameters: custom_parameters.to_string(),
            },
        )
    }
    fn send_signaling(&self, user_id: i64, _data: &[u8]) -> Result<(), CallError> {
        self.run(CallOp::SendSignaling, FakeOp::SendSignaling(user_id))
    }
    fn set_mute(&self, user_id: i64, muted: bool) -> Result<(), CallError> {
        let result = self.record(FakeOp::SetMute { user_id, muted });
        if self.ack {
            let event = match &result {
                Ok(()) => CallEngineEvent::CommandDone {
                    op: CallOp::SetMute { muted },
                },
                Err(_) => CallEngineEvent::CommandFailed {
                    op: CallOp::SetMute { muted },
                },
            };
            self.events.lock().unwrap().push_back(event);
        }
        result
    }
    fn create_group(&self, chat_id: i64) -> Result<(), CallError> {
        let result = self.record(FakeOp::CreateGroup { chat_id });
        // The real engine emits a GroupPayload event before the command outcome; the
        // fake mirrors that so the session join flow can be exercised headlessly.
        // With acks held back, the test injects its own GroupPayload/outcome. The fake
        // payload is a real JSON join payload carrying a fixed `ssrc`, so the session's
        // `audio_source_id` derivation (payload.ssrc) is exercised end to end.
        if self.ack && result.is_ok() {
            self.events
                .lock()
                .unwrap()
                .push_back(CallEngineEvent::GroupPayload {
                    chat_id,
                    payload: FAKE_GROUP_PAYLOAD.to_string(),
                });
        }
        self.ack_outcome(CallOp::CreateGroup, &result);
        result
    }
    fn connect_group(&self, chat_id: i64, response: &str) -> Result<(), CallError> {
        self.run(
            CallOp::ConnectGroup,
            FakeOp::ConnectGroup {
                chat_id,
                response: response.to_string(),
            },
        )
    }
    fn set_group_camera(&self, chat_id: i64, on: bool) -> Result<(), CallError> {
        // Enqueue-only, mirroring the real engine: the synchronous call never fails,
        // and the worker reports the outcome asynchronously (non-fatal for the camera).
        let result = self.record(FakeOp::SetGroupCamera { chat_id, on });
        self.ack_outcome(CallOp::SetGroupCamera { on }, &result);
        Ok(())
    }
    fn add_group_video(
        &self,
        chat_id: i64,
        user_id: i64,
        endpoint: &str,
        source_groups: &[VideoSourceGroup],
    ) -> Result<(), CallError> {
        let result = self.record(FakeOp::AddGroupVideo {
            chat_id,
            user_id,
            endpoint: endpoint.to_string(),
            source_groups: source_groups.len(),
        });
        if result.is_ok() {
            // Mirror the real worker: register the ssrc -> endpoint routing so
            // group-frame injection is consistent with the real engine.
            let mut routing = self.routing.lock().unwrap_or_else(|e| e.into_inner());
            routing.add_endpoint(endpoint, source_groups);
        }
        self.ack_outcome(
            CallOp::AddGroupVideo {
                endpoint: endpoint.to_string(),
            },
            &result,
        );
        result
    }
    fn remove_group_video(&self, chat_id: i64, endpoint: &str) -> Result<(), CallError> {
        let result = self.record(FakeOp::RemoveGroupVideo {
            chat_id,
            endpoint: endpoint.to_string(),
        });
        if result.is_ok() {
            let mut routing = self.routing.lock().unwrap_or_else(|e| e.into_inner());
            routing.remove_endpoint(endpoint);
        }
        self.ack_outcome(
            CallOp::RemoveGroupVideo {
                endpoint: endpoint.to_string(),
            },
            &result,
        );
        result
    }
    fn init_presentation(&self, chat_id: i64) -> Result<(), CallError> {
        let result = self.record(FakeOp::InitPresentation { chat_id });
        // The real worker emits a PresentationPayload event before the command
        // outcome; the fake mirrors that (a real JSON presentation payload carrying
        // a fixed positive `ssrc`), so the session's `audio_source_id` derivation is
        // exercised end to end. With acks held back, the test injects its own event.
        if self.ack && result.is_ok() {
            self.events
                .lock()
                .unwrap()
                .push_back(CallEngineEvent::PresentationPayload {
                    chat_id,
                    payload: FAKE_PRESENTATION_PAYLOAD.to_string(),
                });
        }
        self.ack_outcome(CallOp::InitPresentation, &result);
        result
    }
    fn connect_presentation(&self, chat_id: i64, response: &str) -> Result<(), CallError> {
        self.run(
            CallOp::ConnectPresentation,
            FakeOp::ConnectPresentation {
                chat_id,
                response: response.to_string(),
            },
        )
    }
    fn stop_presentation(&self, chat_id: i64) -> Result<(), CallError> {
        self.run(
            CallOp::StopPresentation,
            FakeOp::StopPresentation { chat_id },
        )
    }
    fn stop(&self, user_id: i64) -> Result<(), CallError> {
        self.run(CallOp::Stop, FakeOp::Stop(user_id))
    }
    fn try_next_event(&self) -> Option<CallEngineEvent> {
        self.events.lock().unwrap().pop_front()
    }
    fn library_versions(&self) -> Option<Vec<String>> {
        Some(self.library_versions.clone())
    }
    fn frame_views(&self) -> Arc<Mutex<VideoFrames>> {
        Arc::clone(&self.frames)
    }
    fn clear_frames(&self) {
        // Recover a poisoned mailbox in place; clearing the frames is always safe.
        let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        frames.remote = None;
        frames.self_view = None;
        frames.group.clear();
        drop(frames);
        let mut routing = self.routing.lock().unwrap_or_else(|e| e.into_inner());
        routing.clear();
    }
    fn camera_available(&self) -> bool {
        self.camera_available
    }
    fn screen_available(&self) -> bool {
        self.screen_available
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_protocol_advertises_udp_p2p_and_layers() {
        let versions: Vec<String> = vec!["8.0.0".to_string(), "13.0.0".to_string()];
        let v = call_protocol_value(&versions);
        assert_eq!(v["udp_p2p"], true);
        assert_eq!(v["udp_reflector"], true);
        assert_eq!(v["min_layer"], 65);
        assert_eq!(v["max_layer"], 92);
        assert_eq!(
            v["library_versions"],
            serde_json::json!(["8.0.0", "13.0.0"])
        );
    }

    #[test]
    fn call_capture_plan_keeps_camera_and_screen() {
        // A source is attached only when BOTH intended and its device exists.
        assert_eq!(capture_plan(true, true, true, true), (true, true));
        // The camera and screen are independent: turning one off never disables the other.
        assert_eq!(capture_plan(true, true, false, true), (true, false));
        assert_eq!(capture_plan(false, true, true, true), (false, true));
        // A missing device drops that source only.
        assert_eq!(capture_plan(true, false, true, true), (false, true));
        assert_eq!(capture_plan(true, true, true, false), (true, false));
        // Intent without a device cannot attach it.
        assert_eq!(capture_plan(true, false, true, false), (false, false));
        // Everything off, or intent off with devices present, yields no capture source.
        assert_eq!(capture_plan(false, false, false, false), (false, false));
        assert_eq!(capture_plan(false, true, false, true), (false, false));
    }

    #[test]
    fn request_builders_carry_exact_fields_and_extra() {
        // createCall
        let versions: Vec<String> = vec!["8.0.0".to_string()];
        let req = create_call_request(123, &versions, false, "fzvc0");
        let v: serde_json::Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "createCall");
        assert_eq!(v["user_id"], 123);
        assert_eq!(v["is_video"], false);
        assert_eq!(v["@extra"], "fzvc0");
        assert_eq!(v["protocol"]["library_versions"][0], "8.0.0");
        assert_eq!(v["protocol"]["min_layer"], 65);

        // acceptCall
        let req = accept_call_request(7, &versions, "fzvc1");
        let v: serde_json::Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "acceptCall");
        assert_eq!(v["call_id"], 7);
        assert_eq!(v["@extra"], "fzvc1");

        // discardCall: 1:1 voice -> is_video false, connection_id 0.
        let req = discard_call_request(7, false, 42, false, 0, "", "fzvc2");
        let v: serde_json::Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "discardCall");
        assert_eq!(v["call_id"], 7);
        assert_eq!(v["is_disconnected"], false);
        assert_eq!(v["duration"], 42);
        assert_eq!(v["is_video"], false);
        assert_eq!(v["connection_id"], 0);
        assert_eq!(v["@extra"], "fzvc2");

        // sendCallSignalingData: data must be base64 (TDLib `bytes`).
        let req = send_call_signaling_request(7, b"hello", "fzvc3");
        let v: serde_json::Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "sendCallSignalingData");
        assert_eq!(v["call_id"], 7);
        assert_eq!(v["data"], super::super::base64::encode(b"hello"));
        assert_eq!(v["@extra"], "fzvc3");
    }

    #[test]
    fn lifecycle_duration_seconds_and_peers() {
        let now = Instant::now();
        let live = Lifecycle::Live {
            peer: 9,
            call_id: 1,
            is_outgoing: true,
            started: now - Duration::from_secs(65),
            muted: false,
            emojis: vec![],
            is_video: false,
        };
        assert_eq!(live.peer(), Some(9));
        assert_eq!(live.call_id(), Some(1));
        assert!(live.is_active());
        assert_eq!(live.duration_secs(now), Some(65));
        assert_eq!(Lifecycle::Idle.duration_secs(now), None);
        assert_eq!(Lifecycle::Idle.peer(), None);
        assert!(!Lifecycle::Idle.is_active());
    }

    #[test]
    fn call_session_extra_tokens_monotonic_and_prefixed() {
        let mut session = CallSession::new(true);
        let a = session.fresh_extra();
        let b = session.fresh_extra();
        assert!(a.starts_with("fzvc"));
        assert_eq!(a, "fzvc0");
        assert_eq!(b, "fzvc1");
    }

    #[test]
    fn call_session_falls_back_to_default_versions_before_engine_loads() {
        let session = CallSession::new(true);
        assert_eq!(session.library_versions(), DEFAULT_LIBRARY_VERSIONS);
    }

    #[test]
    fn call_session_unavailable_when_startup_path_missing() {
        let session = CallSession::new(false);
        assert!(!session.available());
        assert!(!session.is_active());
    }

    #[test]
    fn fake_engine_records_and_reports_library_versions() {
        let engine = FakeCallEngine::new();
        engine.create_p2p(11, false, false).unwrap();
        assert_eq!(
            engine.records(),
            vec![FakeOp::CreateP2p {
                user_id: 11,
                is_video: false,
                camera_on: false,
            }]
        );
        assert_eq!(
            engine.library_versions(),
            Some(
                DEFAULT_LIBRARY_VERSIONS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            )
        );
    }

    #[test]
    fn fake_engine_injects_events_and_can_be_set_to_fail() {
        let mut engine = FakeCallEngine::new();
        // Hold back auto-acks so the injected event below is the first drained event (a
        // failed command under default ack would otherwise emit a CommandFailed).
        engine.set_ack(false);
        engine.set_fail(Some("boom".to_string()));
        assert_eq!(
            engine.create_p2p(1, false, false),
            Err(CallError::new("boom"))
        );
        // Clearing the failure restores normal behaviour; injected events are drained.
        engine.set_fail(None);
        engine.push_event(CallEngineEvent::SignalingOut {
            chat_id: 3,
            data: b"x".to_vec(),
        });
        assert_eq!(
            engine.try_next_event(),
            Some(CallEngineEvent::SignalingOut {
                chat_id: 3,
                data: b"x".to_vec()
            })
        );
        assert_eq!(engine.try_next_event(), None);
    }

    #[test]
    fn fake_engine_camera_available_mailbox_and_set_camera() {
        let mut engine = FakeCallEngine::new();
        // Default: no camera device.
        assert!(!engine.camera_available());
        engine.set_camera_available(true);
        assert!(engine.camera_available());
        // A decoded frame is kept per source; only the latest survives.
        engine.push_frame(
            VideoSource::Remote,
            VideoFrame {
                width: 2,
                height: 2,
                rgba: vec![0; 16],
            },
        );
        let views = engine.frame_views();
        let views = views.lock().unwrap_or_else(|e| e.into_inner());
        assert!(views.remote.is_some());
        assert!(views.self_view.is_none());
        assert_eq!(views.remote.as_ref().unwrap().width, 2);
        assert_eq!(
            video_frame_byte_len(2, 2),
            views.remote.as_ref().unwrap().rgba.len()
        );
    }

    #[test]
    fn fake_engine_clear_frames_empties_mailbox() {
        let engine = FakeCallEngine::new();
        engine.push_frame(
            VideoSource::Remote,
            VideoFrame {
                width: 4,
                height: 4,
                rgba: vec![0; 64],
            },
        );
        engine.push_frame(
            VideoSource::SelfView,
            VideoFrame {
                width: 2,
                height: 2,
                rgba: vec![0; 16],
            },
        );
        engine.clear_frames();
        let views = engine.frame_views();
        let views = views.lock().unwrap_or_else(|e| e.into_inner());
        assert!(views.remote.is_none());
        assert!(views.self_view.is_none());
    }

    #[test]
    fn set_camera_records_op_and_acks() {
        let engine = FakeCallEngine::new();
        let records = engine.records_handle();
        let events = engine.events_handle();
        engine.set_camera(7, true).unwrap();
        assert_eq!(
            records.lock().unwrap().clone(),
            vec![FakeOp::SetCamera {
                user_id: 7,
                on: true
            }]
        );
        // The auto-ack is a CommandDone carrying the requested state.
        let event = events.lock().unwrap().pop_front().unwrap();
        assert_eq!(
            event,
            CallEngineEvent::CommandDone {
                op: CallOp::SetCamera { on: true }
            }
        );
    }

    #[test]
    fn video_frame_byte_len_matches_rgba_bytes() {
        assert_eq!(video_frame_byte_len(1, 1), 4);
        assert_eq!(video_frame_byte_len(0, 0), 0);
        assert_eq!(video_frame_byte_len(3, 2), 24);
    }

    #[test]
    fn fake_engine_group_video_add_remove_routes_and_stores_group_frames() {
        let engine = FakeCallEngine::new();
        let records = engine.records_handle();
        let source_groups = vec![VideoSourceGroup {
            semantics: "S".to_string(),
            source_ids: vec![101u32, 102u32],
        }];
        // Register an incoming participant track and inject a group frame for it.
        engine
            .add_group_video(-1001, 7, "ep-a", &source_groups)
            .unwrap();
        engine.push_frame(
            VideoSource::Group("ep-a".to_string()),
            VideoFrame {
                width: 2,
                height: 2,
                rgba: vec![0; 16],
            },
        );
        {
            let views = engine.frame_views();
            let guard = views.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(guard.group.len(), 1);
            assert_eq!(guard.group.get("ep-a").map(|f| f.width), Some(2));
        }
        // Unregister the track; the fake clears routing (the session drains the frame
        // on the CommandDone), so the mailbox entry itself may still be present.
        engine.remove_group_video(-1001, "ep-a").unwrap();
        assert!(records.lock().unwrap().contains(&FakeOp::AddGroupVideo {
            chat_id: -1001,
            user_id: 7,
            endpoint: "ep-a".to_string(),
            source_groups: 1,
        }));
        assert!(records.lock().unwrap().contains(&FakeOp::RemoveGroupVideo {
            chat_id: -1001,
            endpoint: "ep-a".to_string(),
        }));
    }

    #[test]
    fn fake_engine_mailbox_keeps_only_latest_and_take_empties() {
        let engine = FakeCallEngine::new();
        // Two stores to the same source: only the latest survives (never unbounded).
        engine.push_frame(
            VideoSource::Remote,
            VideoFrame {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            },
        );
        engine.push_frame(
            VideoSource::Remote,
            VideoFrame {
                width: 4,
                height: 4,
                rgba: vec![0; 64],
            },
        );
        let views = engine.frame_views();
        let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(guard.remote.as_ref().unwrap().width, 4);
        // A `take()` (as the upload path does) leaves the slot empty.
        let remote = guard.remote.take();
        assert!(remote.is_some());
        assert!(guard.remote.is_none());
        assert!(guard.self_view.is_none());
    }

    #[test]
    fn fake_engine_group_call_records_ops_and_emits_payload() {
        let engine = FakeCallEngine::new();
        // With acks on (default), create_group records the op, emits the GroupPayload
        // event, and then emits the command outcome.
        engine.create_group(-1005).unwrap();
        let records = engine.records();
        assert_eq!(records, vec![FakeOp::CreateGroup { chat_id: -1005 }]);
        let first = engine
            .try_next_event()
            .expect("a GroupPayload event must be emitted");
        match first {
            CallEngineEvent::GroupPayload { chat_id, payload } => {
                assert_eq!(chat_id, -1005);
                assert_eq!(
                    payload, FAKE_GROUP_PAYLOAD,
                    "the fake injects the JSON payload"
                );
            }
            other => panic!("expected GroupPayload, got {other:?}"),
        }
        // The command outcome follows the payload so a caller always gets the payload first.
        let second = engine
            .try_next_event()
            .expect("a command outcome must be emitted");
        assert!(matches!(
            second,
            CallEngineEvent::CommandDone {
                op: CallOp::CreateGroup
            }
        ));
        assert_eq!(engine.try_next_event(), None);

        // connect_group records the op (with the server join response text, verbatim) and
        // reports the outcome; the response is what gets handed to ntg_connect.
        engine.records_handle().lock().unwrap().clear();
        engine.connect_group(-1005, "{\"ufrag\":\"x\"}").unwrap();
        assert_eq!(
            engine.records(),
            vec![FakeOp::ConnectGroup {
                chat_id: -1005,
                response: "{\"ufrag\":\"x\"}".to_string(),
            }]
        );
        assert!(matches!(
            engine.try_next_event(),
            Some(CallEngineEvent::CommandDone {
                op: CallOp::ConnectGroup
            })
        ));
    }

    #[test]
    fn fake_engine_holding_back_acks_injects_group_payload() {
        let mut engine = FakeCallEngine::new();
        engine.set_ack(false);
        // With acks held back, create_group still records the op but emits no GroupPayload
        // (a test injects its own), so the session join flow can be driven manually.
        engine.create_group(-7).unwrap();
        assert_eq!(engine.records(), vec![FakeOp::CreateGroup { chat_id: -7 }]);
        assert_eq!(engine.try_next_event(), None);
        // The test injects the payload and its own outcome.
        engine.push_event(CallEngineEvent::GroupPayload {
            chat_id: -7,
            payload: "{\"ssrc\":123}".to_string(),
        });
        assert!(matches!(
            engine.try_next_event(),
            Some(CallEngineEvent::GroupPayload { chat_id: -7, .. })
        ));
        assert_eq!(engine.try_next_event(), None);
    }

    #[test]
    fn group_extra_prefix_is_disjoint_and_correlates() {
        // `fzvg` is never a prefix of, nor prefixed by, the 1:1 `fzvc` call lane (the two
        // names share the `fzv` stem but are each length 4), so a group reply can never be
        // misclaimed by the 1:1 lane, nor vice versa. Full disjointness against every lane
        // is asserted in the parse.rs prefix tests; here we pin the 1:1/group pair.
        assert!(
            !is_group_extra("fzvc0"),
            "a 1:1 call extra must not be a group extra"
        );
        assert!(
            !is_calls_extra("fzvg0"),
            "a group extra must not be a 1:1 call extra"
        );
        assert!(is_group_extra("fzvg0"));
        assert!(!is_calls_extra("fzvg0"));
        assert!(is_calls_extra("fzvc0"));
        let e1 = group_extra(3);
        let e2 = group_extra(4);
        assert_ne!(e1, e2, "group extras must be monotonic-unique");
        assert!(e1.starts_with(GROUP_EXTRA_PREFIX) && e2.starts_with(GROUP_EXTRA_PREFIX));
        assert!(e1.starts_with("fzvg") && e2.starts_with("fzvg"));
    }
}
