//! Runtime-loaded NTgCalls media engine (v3.0.7), the C ABI from
//! `include/ntgcalls.h` in the official `pytgcalls/ntgcalls` release tag
//! **v3.0.7**. NTgCalls is the WebRTC-based media stack that carries actual
//! audio/video for Telegram calls; TDLib only handles call signalling and
//! hands us the negotiated keys/servers as JSON. Mirroring `raw.rs`, the
//! shared library is loaded at runtime with `libloading`, so there is no
//! build-time native dependency and no link-time `-lntgcalls`.
//!
//! NTgCalls is LGPL-3.0; runtime loading of its shared object from a
//! differently-licensed (MIT/Apache) binary is the intended LGPL dynamic-link
//! model.
//!
//! Only the symbols the 1:1 call lane and the spike need are bound; each FFI
//! call is wrapped and maps errors through `ntg_last_error`. The instance is
//! destroyed in `Drop`. Upstream provenance: `ntgcalls/ntgcalls.h` at tag
//! v3.0.7 (generated from `schema/ntgcalls.ntl`); the repository stores no copy
//! of the header, the structs and signatures below are transcribed from it
//! exactly (see the `// ntgcalls.h v3.0.7` comments).
//!
//! Environment: `FUZZYGRAM_NTGCALLS` must be an absolute path to
//! `libntgcalls.so`. Without it (and with no default present) path resolution
//! returns a clean error naming the variable - the app should then hide the
//! call feature rather than panic.
//!
//! `unsafe` is confined to this module. Each block carries a `SAFETY` comment
//! explaining the pointer/lifetime invariant it relies on.
#![allow(dead_code)]

use std::ffi::{CStr, OsStr, c_char, c_int, c_void};
use std::path::{Path, PathBuf};

use super::calls::VideoFrame;
use super::calls::{CallEngineEvent, CallbackCtx, ConnectionKind};
use libloading::Library;

/// Default library location used when `FUZZYGRAM_NTGCALLS` is unset. This
/// mirrors how libtdjson's path is resolved by its caller: `raw.rs` takes an
/// explicit absolute path and `td_hub`/`fuzzygram` fall back to a hard-coded
/// default path, never searching `PATH`.
pub const DEFAULT_NTGCALLS_PATH: &str = "/usr/local/lib/libntgcalls.so";

const NTG_OK: c_int = 0;
/// `ntg_stream_mode::NTG_STREAM_MODE_CAPTURE` (see ntgcalls.h). `pub(crate)` so the call
/// engine can select the capture lane when configuring the video camera source.
pub(crate) const NTG_STREAM_MODE_CAPTURE: c_int = 0;
/// `ntg_stream_mode::NTG_STREAM_MODE_PLAYBACK` (see ntgcalls.h). `pub(crate)` so the call
/// engine can select the playback lane when attaching the remote external camera source.
pub(crate) const NTG_STREAM_MODE_PLAYBACK: c_int = 1;
/// `ntg_stream_device::NTG_STREAM_DEVICE_CAMERA` (see ntgcalls.h). Only camera
/// frames are surfaced to the 1:1 video lane; microphone/speaker frames do not
/// reach the frames callback.
const NTG_STREAM_DEVICE_CAMERA: c_int = 2;
/// `ntg_stream_device::NTG_STREAM_DEVICE_SCREEN` (see ntgcalls.h). Screen frames
/// (both a local share's capture frames and a remote participant's presentation
/// frames) are surfaced to the frames callback, exactly as camera frames are.
const NTG_STREAM_DEVICE_SCREEN: c_int = 3;
/// `ntg_media_source::NTG_MEDIA_SOURCE_DEVICE` (see ntgcalls.h): an actual
/// capture device (microphone/speaker/camera) named by `input`.
#[allow(dead_code)]
const NTG_MEDIA_SOURCE_DEVICE: c_int = 4;
/// `ntg_media_source::NTG_MEDIA_SOURCE_DESKTOP` (see ntgcalls.h): a screen
/// (desktop) capture source, used for the screen-share presentation lane.
const NTG_MEDIA_SOURCE_DESKTOP: c_int = 5;
/// `ntg_media_source::NTG_MEDIA_SOURCE_EXTERNAL` (see ntgcalls.h): the peer
/// pushes frames into the receiver; `input` is unused. Setting the playback
/// camera description to this source is what makes remote video frames flow to
/// the frames callback.
const NTG_MEDIA_SOURCE_EXTERNAL: c_int = 6;
/// `ntg_video_rotation::NTG_VIDEO_ROTATION_VIDEO_ROTATION_90` (see ntgcalls.h).
const NTG_VIDEO_ROTATION_90: c_int = 1;
/// `ntg_video_rotation::NTG_VIDEO_ROTATION_VIDEO_ROTATION_180` (see ntgcalls.h).
const NTG_VIDEO_ROTATION_180: c_int = 2;
/// `ntg_video_rotation::NTG_VIDEO_ROTATION_VIDEO_ROTATION_270` (see ntgcalls.h).
const NTG_VIDEO_ROTATION_270: c_int = 3;
/// The maximum video resolution the UI can show. Frames wider than 1280 or
/// taller than 720 are downscaled (nearest-neighbour) to fit, preserving aspect
/// ratio; they are never rejected. The cap is applied before the YUV->RGB
/// conversion so the UI never allocates more than 1280x720x4 bytes per source.
const VIDEO_MAX_WIDTH: u32 = 1280;
const VIDEO_MAX_HEIGHT: u32 = 720;
/// The hard cap on distinct group-call participant video endpoints the frame
/// mailbox will hold at once. Only the (at most 4) shown participant tiles are
/// ever registered, so this is a safety bound never reached in normal use;
/// frames for any endpoint beyond it are dropped rather than growing unbounded.
#[allow(dead_code)]
const GROUP_VIDEO_SLOTS: usize = 8;
/// `ntg_connection_state` constants (see ntgcalls.h). Public so the call engine
/// maps a C state into a typed lifecycle event.
#[allow(dead_code)]
pub const NTG_CONNECTION_STATE_CONNECTED: c_int = 1;
#[allow(dead_code)]
pub const NTG_CONNECTION_STATE_FAILED: c_int = 2;
#[allow(dead_code)]
pub const NTG_CONNECTION_STATE_TIMEOUT: c_int = 3;
#[allow(dead_code)]
pub const NTG_CONNECTION_STATE_CLOSED: c_int = 4;

/// `ntg_audio_description` (see ntgcalls.h v3.0.7): a device/ffmpeg/file
/// audio source. For a microphone/speaker we use `NTG_MEDIA_SOURCE_DEVICE`
/// and point `input` at a NUL-terminated device name that must stay alive
/// for the duration of the call that reads it. Transcribed `#[repr(C)]` so it
/// matches the C layout exactly.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioDescription {
    media_source: c_int,
    sample_rate: u32,
    channel_count: u8,
    input: *mut c_char,
    keep_open: bool,
}

impl AudioDescription {
    /// A default-device capture/playback description. `input` points to the
    /// (already NUL-terminated) device name; the caller keeps the bytes alive
    /// until the call that uses it is stopped.
    pub fn device(input: *mut c_char) -> Self {
        Self {
            media_source: NTG_MEDIA_SOURCE_DEVICE,
            sample_rate: 48000,
            channel_count: 1,
            input,
            keep_open: false,
        }
    }
}

/// `ntg_video_description` (see ntgcalls.h v3.0.7): a camera/screen video
/// source. For a camera we use `NTG_MEDIA_SOURCE_DEVICE` and point `input` at a
/// NUL-terminated device name that must stay alive for the duration of the call.
/// For the playback (remote) camera we use `NTG_MEDIA_SOURCE_EXTERNAL` (see
/// [`VideoDescription::external`]); that is how NTgCalls is told to deliver
/// remote video frames to the frames callback instead of writing them out.
/// `width`/`height`/`fps` of 0 request auto-resolution. Transcribed `#[repr(C)]`
/// so it matches the C layout exactly.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VideoDescription {
    media_source: c_int,
    width: i16,
    height: i16,
    fps: u8,
    input: *mut c_char,
    keep_open: bool,
}

impl VideoDescription {
    /// A camera device description. `input` points to the (already
    /// NUL-terminated) device name; the caller keeps the bytes alive until the
    /// call that uses it is stopped. Auto-resolution is requested.
    pub fn camera(input: *mut c_char) -> Self {
        Self {
            media_source: NTG_MEDIA_SOURCE_DEVICE,
            width: 0,
            height: 0,
            fps: 0,
            input,
            keep_open: false,
        }
    }

    /// An external (non-`input`) video source used to receive remote video
    /// frames via the frames callback. `input` is not read.
    pub fn external() -> Self {
        Self {
            media_source: NTG_MEDIA_SOURCE_EXTERNAL,
            width: 0,
            height: 0,
            fps: 0,
            input: std::ptr::null_mut(),
            keep_open: false,
        }
    }

    /// A screen-capture device description (the presentation source). `input`
    /// points to the (already NUL-terminated) screen name from
    /// `ntg_get_media_devices`; the caller keeps the bytes alive until the call
    /// that uses it is stopped. A desktop source is used (not a capture device),
    /// so NTgCalls captures the screen and delivers frames to the frames callback.
    /// Auto-resolution is requested.
    pub fn screen(input: *mut c_char) -> Self {
        Self {
            media_source: NTG_MEDIA_SOURCE_DESKTOP,
            width: 0,
            height: 0,
            fps: 0,
            input,
            keep_open: false,
        }
    }
}

/// Mirrors the by-value C struct `ntg_media_description` from ntgcalls.h. Each
/// field is a pointer to a description struct; a NULL field means "no source
/// for that stream". An all-NULL value requests streams that need no device and
/// no ffmpeg (the "audio none" fallback used when no default device exists).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MediaDescription {
    microphone: *mut AudioDescription,
    speaker: *mut AudioDescription,
    camera: *mut VideoDescription,
    screen: *mut VideoDescription,
}

impl MediaDescription {
    /// A media description carrying a capture (microphone) and playback
    /// (speaker) description from the given default devices. Passing `None` for
    /// either device leaves that stream with no source.
    pub fn with_devices(
        mic: Option<*mut AudioDescription>,
        speaker: Option<*mut AudioDescription>,
    ) -> Self {
        Self::capture(mic, speaker, None)
    }

    /// A capture media description from the given devices. `camera` is `None`
    /// for a voice call or when the camera is off; `Some(camera)` attaches the
    /// camera as a capture source. `screen` is never used by this lane.
    pub fn capture(
        mic: Option<*mut AudioDescription>,
        speaker: Option<*mut AudioDescription>,
        camera: Option<*mut VideoDescription>,
    ) -> Self {
        Self {
            microphone: mic.unwrap_or(std::ptr::null_mut()),
            speaker: speaker.unwrap_or(std::ptr::null_mut()),
            camera: camera.unwrap_or(std::ptr::null_mut()),
            screen: std::ptr::null_mut(),
        }
    }

    /// A capture media description that attaches a screen source instead of a
    /// camera (the screen-share lane). The camera slot stays empty and the
    /// screen slot carries the presentation source; audio is unchanged.
    pub fn capture_screen(
        mic: Option<*mut AudioDescription>,
        speaker: Option<*mut AudioDescription>,
        screen: Option<*mut VideoDescription>,
    ) -> Self {
        Self {
            microphone: mic.unwrap_or(std::ptr::null_mut()),
            speaker: speaker.unwrap_or(std::ptr::null_mut()),
            camera: std::ptr::null_mut(),
            screen: screen.unwrap_or(std::ptr::null_mut()),
        }
    }

    /// A capture media description that may carry BOTH a camera and a screen source
    /// (the group-call capture lane keeps the camera while a screen share is active).
    /// Either video slot may be `None` to leave that source out; the audio slots carry
    /// the microphone/speaker as before.
    pub fn capture_with_video(
        mic: Option<*mut AudioDescription>,
        speaker: Option<*mut AudioDescription>,
        camera: Option<*mut VideoDescription>,
        screen: Option<*mut VideoDescription>,
    ) -> Self {
        Self {
            microphone: mic.unwrap_or(std::ptr::null_mut()),
            speaker: speaker.unwrap_or(std::ptr::null_mut()),
            camera: camera.unwrap_or(std::ptr::null_mut()),
            screen: screen.unwrap_or(std::ptr::null_mut()),
        }
    }

    /// A playback media description with only an external camera source. This is
    /// what tells NTgCalls to surface remote video frames to the frames callback
    /// for a 1:1 video call; microphone/speaker playback stays unused.
    pub fn playback_external_camera(camera: *mut VideoDescription) -> Self {
        Self {
            microphone: std::ptr::null_mut(),
            speaker: std::ptr::null_mut(),
            camera,
            screen: std::ptr::null_mut(),
        }
    }
}

/// `ntg_rtc_server` (see ntgcalls.h v3.0.7): a relay server the peer may use
/// for the p2p connection. String/byte fields are NUL-terminated / raw byte
/// arrays owned by the caller for the duration of `ntg_connect_p2p`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtcServer {
    pub id: u64,
    pub ipv4: *mut c_char,
    pub ipv6: *mut c_char,
    pub port: u16,
    pub username: *mut c_char,
    pub password: *mut c_char,
    pub turn: bool,
    pub stun: bool,
    pub tcp: bool,
    pub peer_tag: *mut u8,
    pub peer_tag_len: usize,
}

impl Default for RtcServer {
    fn default() -> Self {
        Self {
            id: 0,
            ipv4: std::ptr::null_mut(),
            ipv6: std::ptr::null_mut(),
            port: 0,
            username: std::ptr::null_mut(),
            password: std::ptr::null_mut(),
            turn: false,
            stun: false,
            tcp: false,
            peer_tag: std::ptr::null_mut(),
            peer_tag_len: 0,
        }
    }
}

/// `ntg_protocol` (see ntgcalls.h v3.0.7): the library's supported protocol
/// layers/versions. `library_versions` is a pointer to an array of NUL-terminated
/// strings; the whole struct must be released via `ntg_protocol_free`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Protocol {
    pub min_layer: i32,
    pub max_layer: i32,
    pub udp_p2p: bool,
    pub udp_reflector: bool,
    pub library_versions: *mut *mut c_char,
    pub library_versions_len: usize,
}

/// The Rust-side view of a protocol read from [`Protocol`], with the version
/// strings copied out (so the C struct can be freed immediately).
pub struct ProtocolInfo {
    pub min_layer: i32,
    pub max_layer: i32,
    pub udp_p2p: bool,
    pub udp_reflector: bool,
    pub library_versions: Vec<String>,
}

/// `ntg_connection_info` (see ntgcalls.h v3.0.7): the state conveyed to the
/// connection-change callback. Values match the `ntg_connection_state` enum.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConnectionInfo {
    pub state: c_int,
    pub kind: c_int,
}

/// `ntg_device_info` (see ntgcalls.h v3.0.7): a discovered audio/video device.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DeviceInfo {
    pub name: *mut c_char,
    pub metadata: *mut c_char,
}

/// `ntg_media_devices` (see ntgcalls.h v3.0.7): the device enumeration result.
/// All pointer/length fields must be released via `ntg_media_devices_free`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MediaDevices {
    pub microphone: *mut DeviceInfo,
    pub microphone_len: usize,
    pub speaker: *mut DeviceInfo,
    pub speaker_len: usize,
    pub camera: *mut DeviceInfo,
    pub camera_len: usize,
    pub screen: *mut DeviceInfo,
    pub screen_len: usize,
}

/// `ntg_connection_change_callback_cb` (see ntgcalls.h v3.0.7). Fires on an
/// NTgCalls worker thread; it must not touch the UI, only enqueue an event.
pub type ConnectionCb = unsafe extern "C" fn(*mut c_void, i64, ConnectionInfo, *mut c_void);
/// `ntg_signaling_data_callback_cb` (see ntgcalls.h v3.0.7). Fires on an NTgCalls
/// worker thread; it must only copy the bytes and enqueue an event.
pub type SignalingCb = unsafe extern "C" fn(*mut c_void, i64, *const u8, usize, *mut c_void);

/// `ntg_video_rotation` (see ntgcalls.h v3.0.7) is carried as an `int` on the C
/// side; the Rust callback maps it before converting. Kept private because no
/// external module needs the raw enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VideoRotation {
    Zero = 0,
    Ninety = 1,
    OneEighty = 2,
    TwoSeventy = 3,
}

/// `ntg_frame_data` (see ntgcalls.h v3.0.7): per-frame metadata. `rotation`
/// tells us how the frame must be rotated for display; `width`/`height` are the
/// dimensions of the raw I420 buffer the frame data points to. Transcribed
/// `#[repr(C)]` so it matches the C layout exactly.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct FrameData {
    pub(crate) absolute_capture_timestamp_ms: i64,
    pub(crate) rotation: c_int,
    pub(crate) width: u16,
    pub(crate) height: u16,
}

/// `ntg_frame` (see ntgcalls.h v3.0.7): a single video frame. `data` points to
/// `data_len` bytes of I420 (`YUV420p`) pixel data owned by NTgCalls for the
/// duration of the frames callback, so it must be converted/copied before the
/// callback returns. Transcribed `#[repr(C)]` so it matches the C layout.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Frame {
    pub(crate) ssrc: i64,
    pub(crate) data: *mut u8,
    pub(crate) data_len: usize,
    pub(crate) frame_data: FrameData,
}

/// `ntg_ssrc_group` (see ntgcalls.h v3.0.7): one source group describing an
/// incoming group-call video track - a semantics tag (e.g. `"FID"`, `"SIM"`)
/// and the raw ssrc ids that make the group up. Handed to
/// `ntg_add_incoming_video`; the string and array pointers are owned by the
/// caller (the engine worker) for the duration of that call only. Transcribed
/// `#[repr(C)]` so it matches the C layout exactly.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct SsrcGroup {
    pub(crate) semantics: *mut c_char,
    pub(crate) ssrcs: *mut u32,
    pub(crate) ssrcs_len: usize,
}

/// The owned (non-FFI) form of one source group from a participant's
/// `video_info`. The engine worker owns the semantics string and the raw ssrc
/// array; it builds the [`SsrcGroup`] C token pointing at them only for the
/// duration of the synchronous `ntg_add_incoming_video` call. Sent across the
/// command channel (so it must own its data), and never logged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VideoSourceGroup {
    pub(crate) semantics: String,
    pub(crate) source_ids: Vec<u32>,
}

/// `ntg_frames_callback_cb` (see ntgcalls.h v3.0.7). Fires on an NTgCalls worker
/// thread with an array of in-flight frames; it converts the I420 frames to RGBA
/// (off the UI thread), caps the resolution, and stores only the latest frame per
/// source in the shared mailbox, never touching UI state.
pub type FramesCb =
    unsafe extern "C" fn(*mut c_void, i64, c_int, c_int, *const Frame, usize, *mut c_void);

type CreateInstance = unsafe extern "C" fn() -> *mut c_void;
type Destroy = unsafe extern "C" fn(*mut c_void);
type GetVersion = unsafe extern "C" fn() -> *const c_char;
type CreateCall = unsafe extern "C" fn(*mut c_void, i64, *mut *mut c_char) -> c_int;
/// `ntg_init_presentation(handle, chat_id, char** out)` (see ntgcalls.h v3.0.7):
/// begin a local screen-share presentation and return its join payload in `out`.
type InitPresentation = unsafe extern "C" fn(*mut c_void, i64, *mut *mut c_char) -> c_int;
/// `ntg_stop_presentation(handle, chat_id)` (see ntgcalls.h v3.0.7): end the
/// local screen-share presentation.
type StopPresentation = unsafe extern "C" fn(*mut c_void, i64) -> c_int;
type SetStreamSources = unsafe extern "C" fn(*mut c_void, i64, c_int, MediaDescription) -> c_int;
type Stop = unsafe extern "C" fn(*mut c_void, i64) -> c_int;
type StringFree = unsafe extern "C" fn(*mut c_char);
type LastError = unsafe extern "C" fn() -> *const c_char;
type CreateP2pCall = unsafe extern "C" fn(*mut c_void, i64) -> c_int;
type SkipExchange = unsafe extern "C" fn(*mut c_void, i64, *const u8, usize, bool) -> c_int;
type ConnectP2p = unsafe extern "C" fn(
    *mut c_void,
    i64,
    *const RtcServer,
    usize,
    *const *const c_char,
    usize,
    bool,
    *const c_char,
) -> c_int;
type GetProtocol = unsafe extern "C" fn(*mut Protocol) -> c_int;
type SendSignalingData = unsafe extern "C" fn(*mut c_void, i64, *const u8, usize) -> c_int;
type OnSignalingDataCallback = unsafe extern "C" fn(*mut c_void, SignalingCb, *mut c_void) -> c_int;
type OnConnectionChangeCallback =
    unsafe extern "C" fn(*mut c_void, ConnectionCb, *mut c_void) -> c_int;
type Mute = unsafe extern "C" fn(*mut c_void, i64, *mut bool) -> c_int;
type Unmute = unsafe extern "C" fn(*mut c_void, i64, *mut bool) -> c_int;
/// `ntg_connect(handle, chat_id, params, is_presentation)` (see ntgcalls.h
/// v3.0.7): connect a group call using the server's join response. Returns an
/// `ntg_result` (0 = OK). The `is_presentation` flag is a C `bool`.
type Connect = unsafe extern "C" fn(*mut c_void, i64, *const c_char, bool) -> c_int;
type GetMediaDevices = unsafe extern "C" fn(*mut MediaDevices) -> c_int;
type ProtocolFree = unsafe extern "C" fn(*mut Protocol);
type MediaDevicesFree = unsafe extern "C" fn(*mut MediaDevices);
type OnFramesCallback = unsafe extern "C" fn(*mut c_void, FramesCb, *mut c_void) -> c_int;
/// `ntg_add_incoming_video` (see ntgcalls.h v3.0.7): register an incoming
/// group-call video track, returning the ssrc NTgCalls assigned for it in `out`.
type AddIncomingVideo = unsafe extern "C" fn(
    *mut c_void,
    i64,
    i64,
    *const c_char,
    *const SsrcGroup,
    usize,
    *mut u32,
) -> c_int;
/// `ntg_remove_incoming_video` (see ntgcalls.h v3.0.7): unregister an incoming
/// group-call video track by endpoint, returning whether it was removed in `out`.
type RemoveIncomingVideo =
    unsafe extern "C" fn(*mut c_void, i64, *const c_char, *mut bool) -> c_int;

/// The (microphone, speaker, camera, screen) device names reported by the
/// library's first matching entries, each `None` when that device kind is
/// absent. Factored into a type alias so `default_devices` keeps a readable
/// signature.
type DefaultDevices = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// A loaded NTgCalls instance handle plus the C functions the call lane uses.
/// The [`Library`] is leaked (never `dlclose`d) so the NTgCalls worker threads
/// that outlive the call never run into unmapped code - matching `raw.rs`,
/// which keeps the tdjson library mapped for the process lifetime.
pub struct Ntgcalls {
    // `libloading::Library` is Send+Sync but the C `*mut c_void` instance is
    // single-threaded per handle; the worker thread owns every `ntg_*` call.
    _library: &'static Library,
    instance: *mut c_void,
    create_call: CreateCall,
    init_presentation: InitPresentation,
    stop_presentation: StopPresentation,
    set_stream_sources: SetStreamSources,
    stop: Stop,
    string_free: StringFree,
    destroy: Destroy,
    last_error: LastError,
    create_p2p_call: CreateP2pCall,
    skip_exchange: SkipExchange,
    connect_p2p: ConnectP2p,
    get_protocol: GetProtocol,
    send_signaling_data: SendSignalingData,
    on_signaling_data_callback: OnSignalingDataCallback,
    on_connection_change_callback: OnConnectionChangeCallback,
    on_frames_callback: OnFramesCallback,
    mute: Mute,
    unmute: Unmute,
    connect: Connect,
    add_incoming_video: AddIncomingVideo,
    remove_incoming_video: RemoveIncomingVideo,
    get_media_devices: GetMediaDevices,
    protocol_free: ProtocolFree,
    media_devices_free: MediaDevicesFree,
    version: String,
}

/// SAFETY: `Ntgcalls` owns a raw C instance plus fn pointers. The instance is only ever
/// called from the single dedicated worker thread that owns this value (see
/// `calls::NtgcallsEngine`), never concurrently, so moving it to that thread is safe.
unsafe impl Send for Ntgcalls {}

impl Ntgcalls {
    /// Load `libntgcalls.so` from an explicit trusted absolute path and bind
    /// the symbols the call lane needs. Opening a native library executes its
    /// initializers, so callers pass an explicit path (never a search name).
    pub fn load(path: &Path) -> Result<Self, String> {
        // SAFETY: Library::new dlopens the shared object and runs its
        // initializers; the caller supplies an explicit trusted absolute path
        // (from FUZZYGRAM_NTGCALLS), never a PATH search name.
        let library = unsafe { Library::new(path) }
            .map_err(|err| format!("Cannot load ntgcalls at '{}': {err}", path.display()))?;
        // NTgCalls spawns WebRTC worker threads that outlive any single call. If
        // this Library were dropped (dlclose) while such a thread is still
        // running, its PC jumps into unmapped code and the process segfaults at
        // exit. Leak it for the process lifetime, exactly as raw.rs leaks the
        // tdjson library, so those threads always find the .so mapped.
        let library: &'static Library = Box::leak(Box::new(library));
        let missing = |_| "ntgcalls does not export the required modern C ABI.".to_owned();
        let (
            create_call,
            init_presentation,
            stop_presentation,
            set_stream_sources,
            stop,
            string_free,
            destroy,
            last_error,
            create_instance,
            get_version,
            create_p2p_call,
            skip_exchange,
            connect_p2p,
            get_protocol,
            send_signaling_data,
            on_signaling_data_callback,
            on_connection_change_callback,
            mute,
            unmute,
            connect,
            add_incoming_video,
            remove_incoming_video,
            get_media_devices,
            protocol_free,
            media_devices_free,
            on_frames_callback,
            // SAFETY: each fn-pointer type alias is transcribed from ntgcalls.h
            // v3.0.7 and must match the exported signature; library.get
            // dereferences the symbol address and yields a fn pointer. The
            // copied fn pointers stay valid for the process lifetime because
            // `library` is leaked as &'static (never unloaded).
        ) = unsafe {
            (
                *library
                    .get::<CreateCall>(b"ntg_create_call\0")
                    .map_err(missing)?,
                *library
                    .get::<InitPresentation>(b"ntg_init_presentation\0")
                    .map_err(missing)?,
                *library
                    .get::<StopPresentation>(b"ntg_stop_presentation\0")
                    .map_err(missing)?,
                *library
                    .get::<SetStreamSources>(b"ntg_set_stream_sources\0")
                    .map_err(missing)?,
                *library.get::<Stop>(b"ntg_stop\0").map_err(missing)?,
                *library
                    .get::<StringFree>(b"ntg_string_free\0")
                    .map_err(missing)?,
                *library
                    .get::<Destroy>(b"ntg_instance_destroy\0")
                    .map_err(missing)?,
                *library
                    .get::<LastError>(b"ntg_last_error\0")
                    .map_err(missing)?,
                *library
                    .get::<CreateInstance>(b"ntg_instance_create\0")
                    .map_err(missing)?,
                *library
                    .get::<GetVersion>(b"ntg_get_version\0")
                    .map_err(missing)?,
                *library
                    .get::<CreateP2pCall>(b"ntg_create_p2p_call\0")
                    .map_err(missing)?,
                *library
                    .get::<SkipExchange>(b"ntg_skip_exchange\0")
                    .map_err(missing)?,
                *library
                    .get::<ConnectP2p>(b"ntg_connect_p2p\0")
                    .map_err(missing)?,
                *library
                    .get::<GetProtocol>(b"ntg_get_protocol\0")
                    .map_err(missing)?,
                *library
                    .get::<SendSignalingData>(b"ntg_send_signaling_data\0")
                    .map_err(missing)?,
                *library
                    .get::<OnSignalingDataCallback>(b"ntg_on_signaling_data_callback\0")
                    .map_err(missing)?,
                *library
                    .get::<OnConnectionChangeCallback>(b"ntg_on_connection_change_callback\0")
                    .map_err(missing)?,
                *library.get::<Mute>(b"ntg_mute\0").map_err(missing)?,
                *library.get::<Unmute>(b"ntg_unmute\0").map_err(missing)?,
                *library.get::<Connect>(b"ntg_connect\0").map_err(missing)?,
                *library
                    .get::<AddIncomingVideo>(b"ntg_add_incoming_video\0")
                    .map_err(missing)?,
                *library
                    .get::<RemoveIncomingVideo>(b"ntg_remove_incoming_video\0")
                    .map_err(missing)?,
                *library
                    .get::<GetMediaDevices>(b"ntg_get_media_devices\0")
                    .map_err(missing)?,
                *library
                    .get::<ProtocolFree>(b"ntg_protocol_free\0")
                    .map_err(missing)?,
                *library
                    .get::<MediaDevicesFree>(b"ntg_media_devices_free\0")
                    .map_err(missing)?,
                *library
                    .get::<OnFramesCallback>(b"ntg_on_frames_callback\0")
                    .map_err(missing)?,
            )
        };

        // SAFETY: ntg_instance_create takes no arguments and returns a new heap
        // instance; we must release it exactly once via ntg_instance_destroy.
        let instance = unsafe { (create_instance)() };
        if instance.is_null() {
            return Err("ntg_instance_create returned a null handle.".to_owned());
        }

        // SAFETY: ntg_get_version returns a static NUL-terminated string owned by
        // the library, valid for the library's lifetime; copy before use.
        let version = unsafe {
            let p = (get_version)();
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };

        Ok(Self {
            _library: library,
            instance,
            create_call,
            init_presentation,
            stop_presentation,
            set_stream_sources,
            stop,
            string_free,
            destroy,
            last_error,
            create_p2p_call,
            skip_exchange,
            connect_p2p,
            get_protocol,
            send_signaling_data,
            on_signaling_data_callback,
            on_connection_change_callback,
            on_frames_callback,
            mute,
            unmute,
            connect,
            add_incoming_video,
            remove_incoming_video,
            get_media_devices,
            protocol_free,
            media_devices_free,
            version,
        })
    }

    /// The version string reported by `ntg_get_version` (e.g. "3.0.7").
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Create a group call room and return its join payload. This is the string
    /// TDLib places into `groupCallJoinParameters.payload`. The `chat_id` is the
    /// connection key NTgCalls uses for the group call (negative for chats).
    pub fn create_group_call(&self, chat_id: i64) -> Result<String, String> {
        let mut out: *mut c_char = std::ptr::null_mut();
        // SAFETY: the function signature matches ntgcalls.h. The library allocates
        // a NUL-terminated string into `out` which must be freed via string_free.
        let rc = unsafe { (self.create_call)(self.instance, chat_id, &mut out) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        if out.is_null() {
            return Err("ntg_create_call returned a null payload.".to_owned());
        }
        // SAFETY: out points to a NUL-terminated string the library owns; copy it
        // into Rust before the single string_free call below.
        let payload = unsafe { CStr::from_ptr(out) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: out was allocated by the library and is freed exactly once, here.
        unsafe { (self.string_free)(out) };
        Ok(payload)
    }

    /// Begin a local screen-share presentation for the group call and return its
    /// join payload (the string TDLib places into
    /// `startGroupCallScreenSharing.payload`; its `ssrc` becomes
    /// `audio_source_id`). The `chat_id` is the group-call connection key. The
    /// caller hands the payload to TDLib and, on the server's `Text` response,
    /// connects the presentation lane with [`Self::connect`] and
    /// `is_presentation = true`.
    pub fn init_presentation(&self, chat_id: i64) -> Result<String, String> {
        let mut out: *mut c_char = std::ptr::null_mut();
        // SAFETY: the function signature matches ntgcalls.h. The library allocates
        // a NUL-terminated string into `out` which must be freed via string_free.
        let rc = unsafe { (self.init_presentation)(self.instance, chat_id, &mut out) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        if out.is_null() {
            return Err("ntg_init_presentation returned a null payload.".to_owned());
        }
        // SAFETY: out points to a NUL-terminated string the library owns; copy it
        // into Rust before the single string_free call below.
        let payload = unsafe { CStr::from_ptr(out) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: out was allocated by the library and is freed exactly once, here.
        unsafe { (self.string_free)(out) };
        Ok(payload)
    }

    /// End the local screen-share presentation for the group call (the engine
    /// counterpart of `endGroupCallScreenSharing`).
    pub fn stop_presentation(&self, chat_id: i64) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; takes only the handle and chat_id.
        let rc = unsafe { (self.stop_presentation)(self.instance, chat_id) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Connect a group call using the server's join response. This is the
    /// NTgCalls counterpart of joining a video chat: `params` is the join
    /// response string TDLib returned (`joinVideoChat`'s `Text`, or the
    /// `GroupCallInfo.join_payload` for `createGroupCall`/`joinGroupCall`),
    /// which NTgCalls consumes to establish the media transport. `is_presentation`
    /// is true only when the user joins as a screen-share presenter (always false
    /// for the voice lane); for a standard join it is false.
    pub fn connect(&self, chat_id: i64, params: &str, is_presentation: bool) -> Result<(), String> {
        let params_c = std::ffi::CString::new(params).unwrap_or_default();
        // SAFETY: signature matches ntgcalls.h. params points to a NUL-terminated
        // string the caller keeps alive for this call; NTgCalls reads it
        // synchronously and does not retain it after returning.
        let rc =
            unsafe { (self.connect)(self.instance, chat_id, params_c.as_ptr(), is_presentation) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Register an incoming group-call video track for `user_id` at `endpoint`,
    /// handing NTgCalls the `ssrc_groups` that identify the track. `ssrc_groups`
    /// is a borrowed slice the caller keeps alive for the duration of this single
    /// call (NTgCalls copies what it needs). On success `out` receives the ssrc
    /// NTgCalls assigned for the new track, which the caller must remember so it
    /// can map incoming frames back to this participant.
    pub fn add_incoming_video(
        &self,
        chat_id: i64,
        user_id: i64,
        endpoint: &str,
        ssrc_groups: &[SsrcGroup],
    ) -> Result<u32, String> {
        let endpoint_c = std::ffi::CString::new(endpoint).unwrap_or_default();
        let mut out: u32 = 0;
        // SAFETY: signature matches ntgcalls.h. `endpoint_c` points to a
        // NUL-terminated string and `ssrc_groups` to a borrowed array, both kept
        // alive by the caller for this call; the library reads them synchronously
        // and does not retain the pointers after returning. `out` is written by
        // the library and read here only after the call returned.
        let rc = unsafe {
            (self.add_incoming_video)(
                self.instance,
                chat_id,
                user_id,
                endpoint_c.as_ptr(),
                ssrc_groups.as_ptr(),
                ssrc_groups.len(),
                &mut out,
            )
        };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(out)
    }

    /// Stop receiving an incoming group-call video track at `endpoint`. `out`
    /// reports whether a track was actually removed (the library may already have
    /// dropped it if the track ended on its own, in which case this is a no-op).
    pub fn remove_incoming_video(&self, chat_id: i64, endpoint: &str) -> Result<bool, String> {
        let endpoint_c = std::ffi::CString::new(endpoint).unwrap_or_default();
        let mut out: bool = false;
        // SAFETY: signature matches ntgcalls.h. `endpoint_c` is a NUL-terminated
        // string the caller keeps alive for this call; the library reads it
        // synchronously and does not retain it. `out` is written by the library
        // and read here only after the call returned.
        let rc = unsafe {
            (self.remove_incoming_video)(self.instance, chat_id, endpoint_c.as_ptr(), &mut out)
        };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(out)
    }

    /// Set stream sources for a call in the given `mode` (`NTG_STREAM_MODE_CAPTURE`
    /// to configure what we send, `NTG_STREAM_MODE_PLAYBACK` to configure what we
    /// receive). An all-NULL [`MediaDescription`] means no source for any stream.
    /// Callers keep any `AudioDescription`/`VideoDescription`/device-name byte
    /// buffers alive for the duration of the call.
    pub fn set_stream_sources(
        &self,
        chat_id: i64,
        mode: c_int,
        media: MediaDescription,
    ) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; media is passed by value. The
        // audio/video-description pointers are read synchronously by the library,
        // and the caller guarantees they stay alive for the call's lifetime.
        let rc = unsafe { (self.set_stream_sources)(self.instance, chat_id, mode, media) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Create a 1:1 p2p call with the peer `user_id`. This is the NTgCalls
    /// counterpart of TDLib's `createCall`/`acceptCall`: it opens the WebRTC
    /// transport for the call (no network is dialled yet).
    pub fn create_p2p_call(&self, user_id: i64) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; takes only the handle and user id.
        let rc = unsafe { (self.create_p2p_call)(self.instance, user_id) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Give NTgCalls the already-derived DH encryption key and skip the key
    /// exchange. `is_outgoing` tells the library which side of the exchange we
    /// are, matching the direction of the call.
    pub fn skip_exchange(&self, user_id: i64, key: &[u8], is_outgoing: bool) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; key is borrowed for the call and
        // NTgCalls copies it (it does not retain the pointer after returning).
        let rc = unsafe {
            (self.skip_exchange)(self.instance, user_id, key.as_ptr(), key.len(), is_outgoing)
        };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Connect the p2p call using the negotiated relay servers. `servers` is a
    /// call-time-only array (NTgCalls reads it synchronously and does not retain
    /// it); `versions` are the WebRTC library versions to advertise (each a
    /// NUL-terminated C string); `custom_parameters` is an optional extra JSON
    /// string (may be empty/NULL). The caller keeps all byte buffers alive for
    /// the duration of this call.
    pub fn connect_p2p(
        &self,
        user_id: i64,
        servers: &[RtcServer],
        versions: &[std::ffi::CString],
        allow_p2p: bool,
        custom_parameters: &str,
    ) -> Result<(), String> {
        let version_ptrs: Vec<*const c_char> = versions
            .iter()
            .map(|v| v.as_ptr() as *const c_char)
            .collect();
        let custom = std::ffi::CString::new(custom_parameters).unwrap_or_default();
        // SAFETY: signature matches ntgcalls.h; servers/versions pointers are valid
        // for this call, custom_parameters stays alive for the call, and neither
        // array is retained by NTgCalls after it returns.
        let rc = unsafe {
            (self.connect_p2p)(
                self.instance,
                user_id,
                servers.as_ptr(),
                servers.len(),
                version_ptrs.as_ptr(),
                version_ptrs.len(),
                allow_p2p,
                custom.as_ptr(),
            )
        };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Read the library's supported call protocol: layer bounds and the WebRTC
    /// library versions TDLib's `callProtocol.library_versions` should carry.
    pub fn protocol(&self) -> Result<ProtocolInfo, String> {
        let mut proto = Protocol {
            min_layer: 0,
            max_layer: 0,
            udp_p2p: false,
            udp_reflector: false,
            library_versions: std::ptr::null_mut(),
            library_versions_len: 0,
        };
        // SAFETY: the library fills `proto`; we must release it via protocol_free.
        let rc = unsafe { (self.get_protocol)(&mut proto) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        // SAFETY: proto.library_versions points to an array of NUL-terminated
        // strings owned by the library; copy each before the single free below.
        let mut library_versions = Vec::with_capacity(proto.library_versions_len);
        for i in 0..proto.library_versions_len {
            let p = unsafe { *proto.library_versions.add(i) };
            if p.is_null() {
                continue;
            }
            // SAFETY: p is a NUL-terminated string owned by the library, valid
            // until protocol_free is called; copy before it is freed.
            let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
            library_versions.push(s);
        }
        let info = ProtocolInfo {
            min_layer: proto.min_layer,
            max_layer: proto.max_layer,
            udp_p2p: proto.udp_p2p,
            udp_reflector: proto.udp_reflector,
            library_versions,
        };
        // SAFETY: proto was allocated/filled by the library and is released exactly
        // once here (this frees the version strings too).
        unsafe { (self.protocol_free)(&mut proto) };
        Ok(info)
    }

    /// Send peer-to-peer signaling bytes to the other side (from TDLib's
    /// `updateNewCallSignalingData`). The bytes are required to stay valid only
    /// for the duration of this call.
    pub fn send_signaling_data(&self, user_id: i64, data: &[u8]) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; data is copied/consumed by the
        // library within this call, so the borrow lives long enough.
        let rc = unsafe {
            (self.send_signaling_data)(self.instance, user_id, data.as_ptr(), data.len())
        };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Register the RAW signaling-data callback. `cb` fires on an NTgCalls
    /// worker thread; `user_data` is handed back verbatim and must outlive the
    /// instance (see the engine's leaked context in `calls.rs`).
    pub fn on_signaling_data_callback(
        &self,
        cb: SignalingCb,
        user_data: *mut c_void,
    ) -> Result<(), String> {
        // SAFETY: registration signature matches ntgcalls.h; user_data validity is
        // documented by the caller (engine) and must outlive this instance.
        let rc = unsafe { (self.on_signaling_data_callback)(self.instance, cb, user_data) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Register the connection-change callback. `cb` fires on an NTgCalls
    /// worker thread; `user_data` is handed back verbatim and must outlive the
    /// instance (see the engine's leaked context in `calls.rs`).
    pub fn on_connection_change_callback(
        &self,
        cb: ConnectionCb,
        user_data: *mut c_void,
    ) -> Result<(), String> {
        // SAFETY: registration signature matches ntgcalls.h; user_data validity is
        // documented by the caller (engine) and must outlive this instance.
        let rc = unsafe { (self.on_connection_change_callback)(self.instance, cb, user_data) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Register the frames callback. `cb` fires on an NTgCalls worker thread with
    /// in-flight video frames; `user_data` is handed back verbatim and must
    /// outlive the instance (see the engine's leaked context in `calls.rs`).
    pub fn on_frames_callback(&self, cb: FramesCb, user_data: *mut c_void) -> Result<(), String> {
        // SAFETY: registration signature matches ntgcalls.h; user_data validity is
        // documented by the caller (engine) and must outlive this instance.
        let rc = unsafe { (self.on_frames_callback)(self.instance, cb, user_data) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Mute the microphone for the call. Returns the new mute state written to
    /// `out` (the library reports the actual state it set).
    pub fn mute(&self, user_id: i64) -> Result<bool, String> {
        let mut out = false;
        // SAFETY: signature matches ntgcalls.h; out is filled by the library.
        let rc = unsafe { (self.mute)(self.instance, user_id, &mut out) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(out)
    }

    /// Unmute the microphone for the call. Returns the new mute state written
    /// to `out`.
    pub fn unmute(&self, user_id: i64) -> Result<bool, String> {
        let mut out = false;
        // SAFETY: signature matches ntgcalls.h; out is filled by the library.
        let rc = unsafe { (self.unmute)(self.instance, user_id, &mut out) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(out)
    }

    /// Enumerate audio+videos devices and return the names of the first
    /// microphone, first speaker, first camera, and first screen (the system
    /// defaults we use). A `None` element means no such device was found.
    pub fn default_devices(&self) -> Result<DefaultDevices, String> {
        let mut devices = MediaDevices {
            microphone: std::ptr::null_mut(),
            microphone_len: 0,
            speaker: std::ptr::null_mut(),
            speaker_len: 0,
            camera: std::ptr::null_mut(),
            camera_len: 0,
            screen: std::ptr::null_mut(),
            screen_len: 0,
        };
        // SAFETY: the library fills `devices`; we must release it via media_devices_free.
        let rc = unsafe { (self.get_media_devices)(&mut devices) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        // SAFETY: inside the array the individual DeviceInfo.name pointers are
        // NUL-terminated strings owned by the library; copy before the free.
        let first = |arr: *mut DeviceInfo, len: usize| -> Option<String> {
            if arr.is_null() || len == 0 {
                return None;
            }
            let name = unsafe { *arr }.name;
            if name.is_null() {
                None
            } else {
                Some(
                    unsafe { CStr::from_ptr(name) }
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        };
        let mic = first(devices.microphone, devices.microphone_len);
        let speaker = first(devices.speaker, devices.speaker_len);
        let camera = first(devices.camera, devices.camera_len);
        let screen = first(devices.screen, devices.screen_len);
        // SAFETY: devices was allocated/filled by the library and is released exactly
        // once here.
        unsafe { (self.media_devices_free)(&mut devices) };
        Ok((mic, speaker, camera, screen))
    }

    /// Enumerate audio devices and return the names of the first microphone and
    /// first speaker (the system defaults we use). A `None` element means no
    /// such device was found.
    pub fn default_audio_devices(&self) -> Result<(Option<String>, Option<String>), String> {
        self.default_devices()
            .map(|(mic, speaker, _camera, _screen)| (mic, speaker))
    }

    /// Stop a call. After this the call can no longer be used.
    pub fn stop(&self, chat_id: i64) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; takes only the handle and chat_id.
        let rc = unsafe { (self.stop)(self.instance, chat_id) };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Turn a non-zero `ntg_result` into a human-readable error using
    /// `ntg_last_error()` when the library exposes a detail string.
    fn map_error(&self, code: c_int) -> String {
        // SAFETY: ntg_last_error returns a NUL-terminated string owned by the
        // library, valid until the next library call; copy it before returning.
        let detail = unsafe {
            let p = (self.last_error)();
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        if detail.is_empty() {
            format!("ntgcalls call failed with code {code}")
        } else {
            format!("ntgcalls call failed with code {code}: {detail}")
        }
    }
}

impl Drop for Ntgcalls {
    fn drop(&mut self) {
        // SAFETY: the instance was returned by ntg_instance_create and is
        // destroyed exactly once, here. The leaked Library keeps the .so mapped
        // while ntg_instance_destroy and any NTgCalls worker thread run.
        unsafe { (self.destroy)(self.instance) };
    }
}

/// Resolve the `libntgcalls.so` path: `FUZZYGRAM_NTGCALLS` wins (and must be
/// absolute), otherwise a bundled `libntgcalls` next to the executable, otherwise
/// the documented default. The result is only ever logged when it is wrong, so the
/// helper returns an error rather than panicking; callers decide what to show.
pub fn resolve_library_path() -> Result<PathBuf, String> {
    let env = std::env::var_os("FUZZYGRAM_NTGCALLS");
    if env.is_some() {
        return resolve_from(env.as_deref(), Path::new(DEFAULT_NTGCALLS_PATH));
    }
    if let Some(bundled) = crate::telegram::app_paths::bundled_ntgcalls() {
        return Ok(bundled);
    }
    resolve_from(None, Path::new(DEFAULT_NTGCALLS_PATH))
}

/// Pure resolver used by [`resolve_library_path`] and by unit tests. An env path
/// must be absolute (NTgCalls wants an explicit path, never PATH search).
fn resolve_from(env: Option<&OsStr>, default: &Path) -> Result<PathBuf, String> {
    if let Some(p) = env {
        let path = PathBuf::from(p);
        if !path.is_absolute() {
            return Err(format!(
                "FUZZYGRAM_NTGCALLS must be an absolute path: '{}'",
                path.display()
            ));
        }
        return Ok(path);
    }
    if default.is_file() {
        return Ok(default.to_path_buf());
    }
    Err(format!(
        "FUZZYGRAM_NTGCALLS is not set and the default library is missing at '{}'; set FUZZYGRAM_NTGCALLS to the absolute path of libntgcalls.so",
        default.display()
    ))
}

/// NTgCalls signaling-data callback. Fires on an NTgCalls C++ thread; it only
/// copies `len` bytes and enqueues a [`CallEngineEvent::SignalingOut`] onto the
/// leaked [`CallbackCtx`] sender, so the session poll loop drains it. Defined here
/// (not in `calls`) so every `unsafe` block stays in this module.
///
/// # SAFETY
/// `user_data` must be the leaked [`CallbackCtx`] (never null, valid for the
/// process lifetime). `data` is a valid pointer to `len` bytes owned by NTgCalls
/// for the duration of this callback.
pub(crate) unsafe extern "C" fn signaling_cb(
    _handle: *mut c_void,
    chat_id: i64,
    data: *const u8,
    len: usize,
    user_data: *mut c_void,
) {
    if user_data.is_null() || data.is_null() || len == 0 {
        return;
    }
    // SAFETY: user_data is the leaked CallbackCtx, valid for the process lifetime.
    let ctx = unsafe { &*(user_data as *const CallbackCtx) };
    // SAFETY: data points to len bytes owned by NTgCalls for this callback.
    let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    let _ = ctx.tx.send(CallEngineEvent::SignalingOut {
        chat_id,
        data: bytes,
    });
}

/// NTgCalls connection-change callback. Fires on an NTgCalls C++ thread; it only
/// maps the C state to a [`ConnectionKind`] and enqueues a
/// [`CallEngineEvent::Connection`]. Defined here so every `unsafe` block stays in
/// this module.
///
/// # SAFETY
/// `user_data` must be the leaked [`CallbackCtx`] (never null, valid for the
/// process lifetime). `info` is passed by value, so no borrowed memory is read.
pub(crate) unsafe extern "C" fn connection_cb(
    _handle: *mut c_void,
    chat_id: i64,
    info: ConnectionInfo,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: user_data is the leaked CallbackCtx, valid for the process lifetime.
    let ctx = unsafe { &*(user_data as *const CallbackCtx) };
    let state = match info.state {
        NTG_CONNECTION_STATE_CONNECTED => ConnectionKind::Connected,
        NTG_CONNECTION_STATE_FAILED => ConnectionKind::Failed,
        NTG_CONNECTION_STATE_TIMEOUT => ConnectionKind::Timeout,
        NTG_CONNECTION_STATE_CLOSED => ConnectionKind::Closed,
        _ => return,
    };
    let _ = ctx.tx.send(CallEngineEvent::Connection { chat_id, state });
}

/// NTgCalls frames callback. Fires on an NTgCalls C++ thread as video frames are
/// produced; it only converts the I420 pixels to RGBA (capped to 1280x720) and
/// stores the latest frame per source in the shared mailbox, never touching UI
/// state. Defined here so every `unsafe` block stays in this module.
///
/// # SAFETY
/// `user_data` must be the leaked [`CallbackCtx`] (never null, valid for the
/// process lifetime). `frames` points to `frames_len` contiguous [`Frame`]s and
/// each `Frame.data` to `data_len` bytes owned by NTgCalls for the duration of
/// this callback; both are read before the callback returns.
pub(crate) unsafe extern "C" fn frames_cb(
    _handle: *mut c_void,
    _chat_id: i64,
    mode: c_int,
    device: c_int,
    frames: *const Frame,
    frames_len: usize,
    user_data: *mut c_void,
) {
    if user_data.is_null() || frames.is_null() || frames_len == 0 {
        return;
    }
    // Only camera and screen video frames matter for the video/screen lanes.
    // NTgCalls does not surface microphone/speaker frames. Camera frames drive
    // the 1:1/group video lane; screen frames drive the presentation lane (a
    // local share's capture frames and a remote participant's screen frames).
    if device != NTG_STREAM_DEVICE_CAMERA && device != NTG_STREAM_DEVICE_SCREEN {
        return;
    }
    let is_self = mode == NTG_STREAM_MODE_CAPTURE;
    // SAFETY: user_data is the leaked CallbackCtx, valid for the process lifetime.
    let ctx = unsafe { &*(user_data as *const CallbackCtx) };
    // SAFETY: frames points to frames_len contiguous Frame values (ntgcalls.h
    // documents this), and each Frame.data points to frame.data_len bytes owned
    // by NTgCalls for the duration of this callback. We convert before returning.
    //
    // Every frame is converted to RGBA *before* the mailbox lock is taken: the
    // conversion is the expensive and potentially fallible step, so keeping it
    // out of the critical section minimizes lock hold-time and ensures a panic
    // during conversion can neither block other callbacks nor poison the lock.
    let mut converted: Vec<(i64, VideoFrame)> = Vec::new();
    for i in 0..frames_len {
        let frame = unsafe { &*frames.add(i) };
        if frame.data.is_null() || frame.data_len == 0 {
            continue;
        }
        let width = frame.frame_data.width as u32;
        let height = frame.frame_data.height as u32;
        // SAFETY: frame.data is a valid pointer to frame.data_len bytes, as
        // documented above; the slice lives only for this callback.
        let data = unsafe { std::slice::from_raw_parts(frame.data, frame.data_len) };
        if let Some((out_w, out_h, rgba)) =
            convert_i420_to_rgba(data, width, height, frame.frame_data.rotation)
        {
            converted.push((
                frame.ssrc,
                VideoFrame {
                    width: out_w,
                    height: out_h,
                    rgba,
                },
            ));
        }
    }
    if converted.is_empty() {
        return;
    }
    // A panic must never cross the FFI boundary, so a poisoned mailbox is recovered
    // in-place rather than unwrapped (the frames themselves are always valid). The
    // lock is taken only after conversion, and the last frame per source wins.
    //
    // Lock ordering: the routing table is locked first, then the frame mailbox,
    // matching the engine worker's add/remove path. The routing lock is held only
    // to read the ssrc->endpoint mapping for this batch and is dropped together
    // with the mailbox guard at the end of this scope.
    let routing = ctx.routing.lock().unwrap_or_else(|e| e.into_inner());
    let mut mailbox = ctx.frames.lock().unwrap_or_else(|e| e.into_inner());
    for (ssrc, video) in converted {
        if is_self {
            mailbox.self_view = Some(video);
        } else if let Some(endpoint) = routing.get(&ssrc) {
            // A group-call playback frame for a registered participant video track.
            // Route it under the participant's endpoint (bounded by
            // GROUP_VIDEO_SLOTS: a new endpoint is only stored when there is room;
            // endpoints already present are updated in place). The endpoint string
            // is cloned because the mailbox outlives the routing lock.
            let endpoint = endpoint.to_string();
            if mailbox.group.contains_key(&endpoint) || mailbox.group.len() < GROUP_VIDEO_SLOTS {
                mailbox.group.insert(endpoint, video);
            }
        } else {
            // No routing for this playback ssrc: it is either the 1:1 remote peer
            // or an unmatched frame - keep only the latest (never unbounded).
            mailbox.remote = Some(video);
        }
    }
}

/// Convert an I420 (`YUV420p`) frame to RGBA, capping the resolution at
/// 1280x720 before conversion. The source is never upscaled; if it is larger
/// than the cap it is downscaled (nearest-neighbour) preserving aspect ratio.
/// `rotation` carries the C `ntg_video_rotation` value, and 90/270 degree
/// rotations swap the output dimensions and transpose the pixels so the UI never
/// has to rotate the texture. Returns `None` for degenerate input.
fn convert_i420_to_rgba(
    data: &[u8],
    src_w: u32,
    src_h: u32,
    rotation: c_int,
) -> Option<(u32, u32, Vec<u8>)> {
    if src_w == 0 || src_h == 0 || data.is_empty() {
        return None;
    }
    // Resolve the C rotation enum to a typed value; anything unknown is 0.
    let rotation = match rotation {
        NTG_VIDEO_ROTATION_90 => VideoRotation::Ninety,
        NTG_VIDEO_ROTATION_180 => VideoRotation::OneEighty,
        NTG_VIDEO_ROTATION_270 => VideoRotation::TwoSeventy,
        _ => VideoRotation::Zero,
    };
    // Downscale to fit the cap, preserving aspect ratio; never upscale.
    let scale = (VIDEO_MAX_WIDTH as f32 / src_w as f32)
        .min(VIDEO_MAX_HEIGHT as f32 / src_h as f32)
        .min(1.0);
    let cap_w = ((src_w as f32 * scale).floor() as u32).max(1);
    let cap_h = ((src_h as f32 * scale).floor() as u32).max(1);
    let (out_w, out_h) = match rotation {
        VideoRotation::Ninety | VideoRotation::TwoSeventy => (cap_h, cap_w),
        _ => (cap_w, cap_h),
    };
    let y_size = (src_w as usize) * (src_h as usize);
    let uv_w = (src_w as usize / 2).max(1);
    let uv_h = (src_h as usize / 2).max(1);
    let uv_size = uv_w * uv_h;
    let needed = y_size + 2 * uv_size;
    if data.len() < needed {
        return None;
    }
    let mut rgba = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    for oy in 0..out_h {
        for ox in 0..out_w {
            // Map the output pixel to the capture-space coordinate.
            let (cx, cy) = match rotation {
                VideoRotation::Zero => (ox, oy),
                VideoRotation::Ninety => (oy, cap_h - 1 - ox),
                VideoRotation::OneEighty => (cap_w - 1 - ox, cap_h - 1 - oy),
                VideoRotation::TwoSeventy => (cap_w - 1 - oy, ox),
            };
            // Map the capture-space coordinate back to the source (downscale sample).
            let sx = ((cx as u64 * src_w as u64) / cap_w as u64).min(src_w as u64 - 1) as usize;
            let sy = ((cy as u64 * src_h as u64) / cap_h as u64).min(src_h as u64 - 1) as usize;
            let y = data[sy * (src_w as usize) + sx] as f32;
            let ux = (sx / 2).min(uv_w - 1);
            let uy = (sy / 2).min(uv_h - 1);
            let u = data[y_size + uy * uv_w + ux] as f32;
            let v = data[y_size + uv_size + uy * uv_w + ux] as f32;
            // BT.601 limited-range YUV->RGB (libyuv-style).
            let c = y - 16.0;
            let d = u - 128.0;
            let e = v - 128.0;
            let r = (1.164 * c + 1.596 * e).clamp(0.0, 255.0) as u8;
            let g = (1.164 * c - 0.392 * d - 0.813 * e).clamp(0.0, 255.0) as u8;
            let b = (1.164 * c + 2.017 * d).clamp(0.0, 255.0) as u8;
            let idx = (oy as usize * out_w as usize + ox as usize) * 4;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    Some((out_w, out_h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::calls::{VideoFrames, VideoRouting};
    use std::ffi::CString;
    use std::path::Path;

    #[test]
    fn missing_library_is_a_clean_error() {
        let path = Path::new("/tmp/opencode/ntgcalls-does-not-exist.so");
        let err = match Ntgcalls::load(path) {
            Err(e) => e,
            Ok(_) => panic!("loading a missing .so must return Err, not panic"),
        };
        assert!(
            err.contains("ntgcalls"),
            "error should mention the library: {err}"
        );
        assert!(
            err.contains(path.to_str().unwrap()),
            "error should name the missing path: {err}"
        );
    }

    #[test]
    fn resolve_rejects_a_relative_env_path() {
        let err = resolve_from(
            Some(OsStr::new("lib/libntgcalls.so")),
            Path::new(DEFAULT_NTGCALLS_PATH),
        )
        .expect_err("a relative env path must be rejected");
        assert!(
            err.contains("FUZZYGRAM_NTGCALLS"),
            "error should name the variable: {err}"
        );
    }

    #[test]
    fn resolve_prefers_an_absolute_env_path() {
        let env = crate::telegram::test_abs("/opt/ntgcalls/lib/libntgcalls.so");
        let got = resolve_from(Some(env.as_os_str()), Path::new(DEFAULT_NTGCALLS_PATH))
            .expect("an absolute env path must win");
        assert_eq!(got, env);
    }

    #[test]
    fn resolve_falls_back_to_default_when_present() {
        let default =
            std::env::temp_dir().join(format!("fz-ntgcalls-default-{}", std::process::id()));
        std::fs::write(&default, b"x").expect("write temp default");
        let got =
            resolve_from(None, &default).expect("an existing default is used when env is unset");
        assert_eq!(got, default);
        let _ = std::fs::remove_file(&default);
    }

    #[test]
    fn resolve_errors_when_env_and_default_missing() {
        let default = Path::new("/tmp/opencode/ntgcalls-no-default.so");
        let err = resolve_from(None, default).expect_err("a missing default must be a clean error");
        assert!(
            err.contains("FUZZYGRAM_NTGCALLS"),
            "error should name the variable: {err}"
        );
    }

    /// Requires FUZZYGRAM_NTGCALLS to point at the v3.0.7 libntgcalls.so and a
    /// working audio stack (or none at all for the no-device media source). No
    /// network or credentials are needed - we only generate the join payload.
    #[test]
    #[ignore = "requires FUZZYGRAM_NTGCALLS pointing at the v3.0.7 libntgcalls.so; no network or credentials"]
    fn ntgcalls_spike_loads_and_builds_group_join_payload() {
        // Without FUZZYGRAM_NTGCALLS, resolve_library_path() returns a clean error
        // naming the variable; expect() turns that into a panic naming it too.
        let path = resolve_library_path()
            .expect("set FUZZYGRAM_NTGCALLS to the absolute path of the v3.0.7 libntgcalls.so");
        let calls = Ntgcalls::load(&path).expect("load the NTgCalls shared library");
        assert_eq!(calls.version(), "3.0.7", "unexpected ntgcalls version");

        // Group calls in NTgCalls are keyed by chat id (negative for chats).
        let chat_id: i64 = -1001755228712;
        let payload = calls
            .create_group_call(chat_id)
            .expect("create a group call join payload");
        assert!(!payload.is_empty(), "the join payload must not be empty");

        // The payload must carry the fields TDLib copies verbatim into
        // groupCallJoinParameters.payload: ufrag/pwd/fingerprints/ssrc/ssrc-groups.
        let value: serde_json::Value =
            serde_json::from_str(&payload).expect("the join payload must be valid JSON");
        let obj = value
            .as_object()
            .expect("the join payload must be a JSON object");
        for key in ["ufrag", "pwd", "fingerprints", "ssrc", "ssrc-groups"] {
            assert!(
                obj.contains_key(key),
                "join payload is missing the expected key '{key}': {payload}"
            );
        }
        let ssrc = obj
            .get("ssrc")
            .and_then(|v| v.as_i64())
            .expect("'ssrc' must be an integer");
        assert!(
            ssrc > 0,
            "audio_source_id must be a positive ssrc, got {ssrc}"
        );

        // No-microphone media source: an all-NULL ntg_media_description. NTgCalls
        // reads NULL as "no source for that stream", so this needs no device and
        // no ffmpeg child.
        calls
            .set_stream_sources(
                chat_id,
                NTG_STREAM_MODE_CAPTURE,
                MediaDescription::default(),
            )
            .expect("set no-microphone capture sources");
        calls.stop(chat_id).expect("stop the group call");
    }

    /// Requires FUZZYGRAM_NTGCALLS to point at the v3.0.7 libntgcalls.so. No
    /// network and no credentials: `ntg_connect` consumes the server's join
    /// response string, so a malformed/foreign value must surface as a clean `Err`
    /// (never a panic or a segfault). We create a group room, feed a bogus response
    /// to `connect`, assert the mapped error, and stop the call.
    #[test]
    #[ignore = "requires FUZZYGRAM_NTGCALLS pointing at the v3.0.7 libntgcalls.so; no network"]
    fn ntgcalls_group_spike_connect_rejects_bad_response() {
        let path = resolve_library_path()
            .expect("set FUZZYGRAM_NTGCALLS to the absolute path of the v3.0.7 libntgcalls.so");
        let calls = Ntgcalls::load(&path).expect("load the NTgCalls shared library");
        let chat_id: i64 = -1001755228712;
        let _payload = calls
            .create_group_call(chat_id)
            .expect("create a group call join payload");
        // A join response that is neither valid JSON nor a known SDP join string:
        // NTgCalls must reject it with a mapped native error rather than crash.
        let bad_response = "not-a-real-join-response";
        let err = calls
            .connect(chat_id, bad_response, false)
            .expect_err("a bogus join response must fail to connect");
        assert!(
            !err.is_empty(),
            "the native error must be mapped to a message"
        );
        calls.stop(chat_id).expect("stop the group call");
    }

    /// Requires FUZZYGRAM_NTGCALLS to point at the v3.0.7 libntgcalls.so. No
    /// network and no credentials: we create a group room, register an incoming
    /// video track (a `FID` source group with two ssrc ids) for a placeholder
    /// participant, remove it, and stop. This exercises the
    /// `ntg_add_incoming_video` / `ntg_remove_incoming_video` ABI exactly as the
    /// app's participant-video tiles do: register the endpoint + source groups,
    /// then unregister by endpoint. The returned ssrc (the track ssrc NTgCalls
    /// assigns) is discarded here, but the calls must not panic or return an
    /// error.
    #[test]
    #[ignore = "requires FUZZYGRAM_NTGCALLS pointing at the v3.0.7 libntgcalls.so; no network or credentials"]
    fn ntgcalls_group_video_spike_adds_and_removes_incoming_video() {
        let path = resolve_library_path()
            .expect("set FUZZYGRAM_NTGCALLS to the absolute path of the v3.0.7 libntgcalls.so");
        let calls = Ntgcalls::load(&path).expect("load the NTgCalls shared library");
        let chat_id: i64 = -1001755228712;
        let _payload = calls
            .create_group_call(chat_id)
            .expect("create a group call join payload");
        // Surface any incoming video to the frames callback (playback external
        // camera) and keep the capture lane deviceless.
        calls
            .set_stream_sources(
                chat_id,
                NTG_STREAM_MODE_CAPTURE,
                MediaDescription::default(),
            )
            .expect("set no-device capture sources");
        let external = VideoDescription::external();
        calls
            .set_stream_sources(
                chat_id,
                NTG_STREAM_MODE_PLAYBACK,
                MediaDescription::playback_external_camera(
                    &external as *const VideoDescription as *mut VideoDescription,
                ),
            )
            .expect("set playback external camera");

        // A participant video track: one `FID` source group with two ssrc ids.
        // The C-string and ssrc array must outlive the synchronous call only.
        let semantics = CString::new("FID").expect("build the semantics string");
        let ssrcs: Vec<u32> = vec![100_001, 100_002];
        let group = SsrcGroup {
            semantics: semantics.as_ptr() as *mut c_char,
            ssrcs: ssrcs.as_ptr() as *mut u32,
            ssrcs_len: ssrcs.len(),
        };
        let endpoint = "participant-endpoint";
        let _assigned = calls
            .add_incoming_video(chat_id, 987654321, endpoint, &[group])
            .expect("register the incoming video track");
        let removed = calls
            .remove_incoming_video(chat_id, endpoint)
            .expect("unregister the incoming video track");
        assert!(removed, "removing a registered track must report removal");
        calls.stop(chat_id).expect("stop the group call");
    }

    /// Requires FUZZYGRAM_NTGCALLS to point at the v3.0.7 libntgcalls.so. No
    /// network and no credentials: we create a group room, begin a screen-share
    /// presentation (`ntg_init_presentation`), assert the returned payload is a
    /// real join payload carrying a positive `ssrc` (the `audio_source_id`),
    /// end the presentation (`ntg_stop_presentation`), and stop the call. This
    /// exercises the screen-sharing ABI exactly as the app's "Share screen"
    /// flow does; it does not need a screen device to succeed
    /// (`ntg_init_presentation` produces a payload regardless of enumeration).
    #[test]
    #[ignore = "requires FUZZYGRAM_NTGCALLS pointing at the v3.0.7 libntgcalls.so; no network or credentials"]
    fn ntgcalls_screen_spike_init_presentation_and_stop() {
        let path = resolve_library_path()
            .expect("set FUZZYGRAM_NTGCALLS to the absolute path of the v3.0.7 libntgcalls.so");
        let calls = Ntgcalls::load(&path).expect("load the NTgCalls shared library");
        let chat_id: i64 = -1001755228712;
        let _payload = calls
            .create_group_call(chat_id)
            .expect("create a group call join payload");
        // Attach a screen-capture source on the capture lane so the outgoing video
        // channel has a real source (WebRTC aborts with `source == nullptr`
        // otherwise). We only need the first screen's name; a desktop source is
        // requested (not a device), so NTgCalls captures the screen. Report only
        // whether a screen exists, never its name.
        let (_mic, _speaker, _camera, screen_name) = calls
            .default_devices()
            .expect("enumerate the media devices");
        // Report only whether a screen exists, never its name.
        println!(
            "screen available = {}/1",
            if screen_name.is_some() { 1 } else { 0 }
        );
        let screen_c = screen_name
            .as_deref()
            .map(|name| CString::new(name).unwrap_or_default());
        let screen_desc = screen_c
            .as_ref()
            .map(|c| VideoDescription::screen(c.as_ptr() as *mut c_char));
        let media = MediaDescription::capture_screen(
            None,
            None,
            screen_desc
                .as_ref()
                .map(|v| v as *const VideoDescription as *mut VideoDescription),
        );
        calls
            .set_stream_sources(chat_id, NTG_STREAM_MODE_CAPTURE, media)
            .expect("set capture sources with a screen description");
        // A presentation needs the RTC transport up first, so establish it with the
        // group-call join response (a no-network ICE config; the connection state may
        // stay "connecting" but the transport object exists). The response is the
        // WebRTC answer TDLib returns for `joinGroupCall`/`joinVideoChat`: it carries
        // a `transport` with remote ICE params/fingerprint/candidates, plus the audio
        // and video media configs. The media configs must advertise at least one
        // audio and one video codec, otherwise no send stream is negotiated and
        // WebRTC aborts (`source == nullptr`). We use a single host candidate and
        // no real media: no network, no credentials, nothing to actually transcode.
        let connect_params = r#"{
                "transport": {
                    "ufrag": "u",
                    "pwd": "p",
                    "candidates": [],
                    "fingerprints": [
                        {
                            "hash": "sha-256",
                            "setup": "passive",
                            "fingerprint": "00:11:22:33:44:55:66:77:88:99:00:11:22:33:44:55:66:77:88:99:00:11:22:33:44:55:66:77:88:99:00:11"
                        }
                    ]
                },
                "audio": {
                    "payload-types": [
                        {"id": 111, "name": "opus", "clockrate": 48000, "channels": 2}
                    ],
                    "rtp-hdrexts": []
                },
                "video": {
                    "payload-types": [
                        {"id": 96, "name": "H264", "clockrate": 90000}
                    ],
                    "rtp-hdrexts": []
                }
            }"#
        .to_string();
        calls
            .connect(chat_id, &connect_params, false)
            .expect("establish the group-call RTC transport");
        // Begin the screen-share presentation and collect its join payload.
        let screen_payload = calls
            .init_presentation(chat_id)
            .expect("init a screen-share presentation");
        assert!(
            !screen_payload.is_empty(),
            "the screen payload must not be empty"
        );
        let value: serde_json::Value =
            serde_json::from_str(&screen_payload).expect("the screen payload must be valid JSON");
        let ssrc = value
            .get("ssrc")
            .and_then(|v| v.as_i64())
            .expect("'ssrc' must be an integer");
        assert!(
            ssrc > 0,
            "audio_source_id must be a positive ssrc, got {ssrc}"
        );
        calls
            .stop_presentation(chat_id)
            .expect("stop the screen-share presentation");
        calls.stop(chat_id).expect("stop the group call");
    }

    /// Requires FUZZYGRAM_NTGCALLS to point at the v3.0.7 libntgcalls.so. No
    /// network and no credentials: we read the protocol versions, create a p2p
    /// call with a no-device media source, and stop it.
    #[test]
    #[ignore = "requires FUZZYGRAM_NTGCALLS pointing at the v3.0.7 libntgcalls.so; no network"]
    fn ntgcalls_p2p_spike_builds_protocol_and_stops() {
        let path = resolve_library_path()
            .expect("set FUZZYGRAM_NTGCALLS to the absolute path of the v3.0.7 libntgcalls.so");
        let calls = Ntgcalls::load(&path).expect("load the NTgCalls shared library");
        let info = calls.protocol().expect("read the ntgcalls protocol");
        assert!(
            !info.library_versions.is_empty(),
            "the library must advertise at least one WebRTC version"
        );
        assert!(
            info.udp_p2p && info.udp_reflector,
            "the protocol must support p2p and reflectors"
        );
        let user_id: i64 = 123456789;
        calls.create_p2p_call(user_id).expect("create a p2p call");
        calls
            .set_stream_sources(
                user_id,
                NTG_STREAM_MODE_CAPTURE,
                MediaDescription::default(),
            )
            .expect("set no-device source on the p2p call");
        calls.stop(user_id).expect("stop the p2p call");
    }

    /// Requires FUZZYGRAM_NTGCALLS to point at the v3.0.7 libntgcalls.so. No
    /// network and no credentials: enumerates the camera devices (printing only
    /// the count, never a device name), creates a p2p call with a video camera
    /// description when a camera exists (otherwise without), attaches it on the
    /// capture lane, stops, and reports success. Exercises the actual `is_video`
    /// path through the real shared library.
    #[test]
    #[ignore = "requires FUZZYGRAM_NTGCALLS pointing at the v3.0.7 libntgcalls.so; no network"]
    fn ntgcalls_video_spike_enumerates_cameras_and_stops() {
        let path = resolve_library_path()
            .expect("set FUZZYGRAM_NTGCALLS to the absolute path of the v3.0.7 libntgcalls.so");
        let calls = Ntgcalls::load(&path).expect("load the NTgCalls shared library");
        let (_, _, camera_name, _) = calls
            .default_devices()
            .expect("enumerate the media devices");
        if let Some(name) = &camera_name {
            // Report the count only; never log the device name (it may be a
            // hardware identifier not meaningful to the user).
            println!("camera available = 1/1 ({} bytes of name)", name.len());
        } else {
            println!("camera available = 0/1");
        }
        let user_id: i64 = 987654321;
        calls.create_p2p_call(user_id).expect("create a p2p call");
        // Attach the camera when it exists (is_video path); otherwise create the
        // call without a camera source, as the session does when none is present.
        // Keep the CString and the VideoDescription alive across the synchronous
        // set_stream_sources call.
        let camera_c = camera_name
            .as_deref()
            .map(|name| CString::new(name).unwrap_or_default());
        let camera_desc = camera_c
            .as_ref()
            .map(|c| VideoDescription::camera(c.as_ptr() as *mut c_char));
        let media = MediaDescription::capture(
            None,
            None,
            camera_desc
                .as_ref()
                .map(|v| v as *const VideoDescription as *mut VideoDescription),
        );
        calls
            .set_stream_sources(user_id, NTG_STREAM_MODE_CAPTURE, media)
            .expect("set capture sources on the video p2p call");
        calls
            .set_stream_sources(
                user_id,
                NTG_STREAM_MODE_PLAYBACK,
                MediaDescription::playback_external_camera(&VideoDescription::external()
                    as *const VideoDescription
                    as *mut VideoDescription),
            )
            .expect("set playback external camera for the video p2p call");
        calls
            .skip_exchange(user_id, &[], false)
            .expect("skip exchange on the video p2p call");
        calls.stop(user_id).expect("stop the video p2p call");
    }

    #[test]
    fn i420_conversion_black_frame_preserves_dims() {
        // A 2x2 I420 frame: Y plane 4 bytes, U and V planes 1 byte each.
        // Y=16, U=128, V=128 is the limited-range black point.
        let data = [16u8, 16, 16, 16, 128, 128];
        let (w, h, rgba) = convert_i420_to_rgba(&data, 2, 2, 0).expect("convert the frame");
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgba.len(), 2 * 2 * 4);
        assert!(rgba.iter().all(|&b| b == 0 || b == 255));
        // Each pixel is opaque black (RGBA) => all RGB bytes 0, alpha 255.
        for px in rgba.as_chunks::<4>().0.iter() {
            assert_eq!(&px[0..3], &[0, 0, 0]);
            assert_eq!(px[3], 255);
        }
    }

    #[test]
    fn i420_conversion_swaps_dims_on_90_rotation() {
        // 4x2 source; a 90 degree rotation must swap width/height.
        let data = vec![0u8; 4 * 2 + 2 * 2];
        let (w, h, rgba) = convert_i420_to_rgba(&data, 4, 2, 1).expect("convert the frame");
        assert_eq!((w, h), (2, 4));
        assert_eq!(rgba.len(), 2 * 4 * 4);
    }

    #[test]
    fn i420_conversion_downscales_to_cap_and_keeps_aspect() {
        // 2560x720 is above the 1280x720 cap; it must be downscaled (never
        // rejected), preserving the aspect ratio to 1280x360.
        let src_w = 2560u32;
        let src_h = 720u32;
        let y_size = (src_w * src_h) as usize;
        let uv_w = (src_w / 2) as usize;
        let uv_h = (src_h / 2) as usize;
        let uv_size = uv_w * uv_h;
        let mut data = vec![0u8; y_size + 2 * uv_size];
        // Black point.
        for b in data.iter_mut() {
            *b = 16;
        }
        for b in data[y_size..].iter_mut() {
            *b = 128;
        }
        let (w, h, rgba) = convert_i420_to_rgba(&data, src_w, src_h, 0).expect("convert the frame");
        assert_eq!((w, h), (1280, 360));
        assert_eq!(rgba.len(), (1280 * 360 * 4) as usize);
    }

    #[test]
    fn i420_conversion_2560x1440_downscales_within_cap_keeping_aspect() {
        // 2560x1440 (16:9) is above the cap; it must be downscaled to at most 1280x720,
        // preserving the aspect ratio exactly.
        let src_w = 2560u32;
        let src_h = 1440u32;
        let y_size = (src_w * src_h) as usize;
        let uv_w = (src_w / 2) as usize;
        let uv_h = (src_h / 2) as usize;
        let uv_size = uv_w * uv_h;
        let mut data = vec![0u8; y_size + 2 * uv_size];
        // Black point so every RGB byte is 0 and alpha 255; the dims are what matters.
        for b in data.iter_mut() {
            *b = 16;
        }
        for b in data[y_size..].iter_mut() {
            *b = 128;
        }
        let (w, h, rgba) = convert_i420_to_rgba(&data, src_w, src_h, 0).expect("convert the frame");
        assert_eq!((w, h), (1280, 720));
        assert_eq!(rgba.len(), (1280 * 720 * 4) as usize);
    }

    #[test]
    fn i420_conversion_rejects_degenerate_input() {
        // A zero-dimension frame (even with data) is rejected as None.
        assert!(convert_i420_to_rgba(&[0u8; 4], 0, 0, 0).is_none());
        assert!(convert_i420_to_rgba(&[], 0, 0, 0).is_none());
        // Too-short buffer for the claimed dimensions.
        assert!(convert_i420_to_rgba(&[0u8; 3], 4, 4, 0).is_none());
    }

    #[test]
    fn group_frames_mailbox_latest_wins_unknown_dropped_capped_at_8() {
        use std::sync::{Arc, Mutex};

        // Build a 4x4 I420 buffer and the FFI `Frame` token pointing at it; the buffer
        // must outlive the `frames_cb` call, so callers keep both alive together.
        fn make_frame(ssrc: i64, value: u8) -> (Frame, Vec<u8>) {
            let w: u16 = 4;
            let h: u16 = 4;
            let y_size = (w as usize) * (h as usize);
            let uv_w = (w as usize / 2).max(1);
            let uv_h = (h as usize / 2).max(1);
            let uv_size = uv_w * uv_h;
            let mut buf = vec![value; y_size + 2 * uv_size];
            // Neutral chroma so the conversion succeeds to a grayscale RGBA frame.
            for b in buf[y_size..].iter_mut() {
                *b = 128;
            }
            let frame = Frame {
                ssrc,
                data: buf.as_mut_ptr(),
                data_len: buf.len(),
                frame_data: FrameData {
                    absolute_capture_timestamp_ms: 0,
                    rotation: 0,
                    width: w,
                    height: h,
                },
            };
            (frame, buf)
        }

        let (tx, _rx) = std::sync::mpsc::channel();
        let frames = Arc::new(Mutex::new(VideoFrames::default()));
        let routing = Arc::new(Mutex::new(VideoRouting::default()));
        // Register nine participant endpoints (ssrc 1000..1008); the mailbox caps at eight,
        // so the ninth is pushed out of the routed set.
        for i in 0..9u32 {
            routing.lock().unwrap().add_endpoint(
                &format!("ep-{i}"),
                &[VideoSourceGroup {
                    semantics: "FID".to_string(),
                    source_ids: vec![1000 + i],
                }],
            );
        }
        let ctx = CallbackCtx {
            tx,
            frames: Arc::clone(&frames),
            routing,
        };

        // One playback frame per registered endpoint, plus an unknown ssrc (9999) that must
        // never be routed into the group map.
        let mut buffers: Vec<Vec<u8>> = Vec::new();
        let mut frame_vec: Vec<Frame> = Vec::new();
        for i in 0..9u32 {
            let (f, buf) = make_frame(1000 + i as i64, (i as u8) + 1);
            buffers.push(buf);
            frame_vec.push(f);
        }
        let (f, buf) = make_frame(9999, 100);
        buffers.push(buf);
        frame_vec.push(f);

        unsafe {
            frames_cb(
                std::ptr::null_mut(),
                0,
                NTG_STREAM_MODE_PLAYBACK,
                NTG_STREAM_DEVICE_CAMERA,
                frame_vec.as_ptr(),
                frame_vec.len(),
                &ctx as *const CallbackCtx as *mut c_void,
            );
        }

        // The group mailbox is capped at GROUP_VIDEO_SLOTS: only the first eight endpoints
        // are stored; the ninth (ep-8) is dropped. The unknown ssrc goes to `remote`.
        {
            let guard = frames.lock().unwrap();
            assert_eq!(guard.group.len(), 8);
            assert!(guard.group.len() <= GROUP_VIDEO_SLOTS);
            for i in 0..8u32 {
                assert!(guard.group.contains_key(&format!("ep-{i}")));
            }
            assert!(!guard.group.contains_key("ep-8"));
            assert!(guard.remote.is_some());
        }

        // A second batch updates endpoints in place (latest wins): ep-0 and ep-4 are
        // overwritten, not duplicated, so the group map stays at eight entries.
        let (f, buf) = make_frame(1000, 200);
        buffers.push(buf);
        let mut second: Vec<Frame> = vec![f];
        let (f2, buf2) = make_frame(1004, 210);
        buffers.push(buf2);
        second.push(f2);
        let (f3, buf3) = make_frame(9999, 220);
        buffers.push(buf3);
        second.push(f3);
        unsafe {
            frames_cb(
                std::ptr::null_mut(),
                0,
                NTG_STREAM_MODE_PLAYBACK,
                NTG_STREAM_DEVICE_CAMERA,
                second.as_ptr(),
                second.len(),
                &ctx as *const CallbackCtx as *mut c_void,
            );
        }
        {
            let guard = frames.lock().unwrap();
            assert_eq!(
                guard.group.len(),
                8,
                "endpoints update in place, never duplicated"
            );
            assert!(guard.group.contains_key("ep-0"));
            assert!(guard.group.contains_key("ep-4"));
            assert!(!guard.group.contains_key("ep-8"));
            assert!(guard.remote.is_some());
        }

        // Taking every group frame empties the map (the UI reads the latest then drains),
        // leaving only the remote slot's single latest frame.
        {
            let mut guard = frames.lock().unwrap();
            assert_eq!(guard.group.drain().count(), 8);
            assert!(guard.group.is_empty());
            assert!(guard.remote.is_some());
        }
    }
}
