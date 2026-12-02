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

use super::calls::{CallEngineEvent, CallbackCtx, ConnectionKind};
use libloading::Library;

/// Default library location used when `FUZZYGRAM_NTGCALLS` is unset. This
/// mirrors how libtdjson's path is resolved by its caller: `raw.rs` takes an
/// explicit absolute path and `td_hub`/`fuzzygram` fall back to a hard-coded
/// default path, never searching `PATH`.
pub const DEFAULT_NTGCALLS_PATH: &str = "/usr/local/lib/libntgcalls.so";

const NTG_OK: c_int = 0;
/// `ntg_stream_mode::NTG_STREAM_MODE_CAPTURE` (see ntgcalls.h).
const NTG_STREAM_MODE_CAPTURE: c_int = 0;
/// `ntg_media_source::NTG_MEDIA_SOURCE_DEVICE` (see ntgcalls.h).
#[allow(dead_code)]
const NTG_MEDIA_SOURCE_DEVICE: c_int = 5;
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

/// Mirrors the by-value C struct `ntg_media_description` from ntgcalls.h. Each
/// field is a pointer to a description struct; a NULL field means "no source
/// for that stream". An all-NULL value requests streams that need no device and
/// no ffmpeg (the "audio none" fallback used when no default device exists).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MediaDescription {
    microphone: *mut AudioDescription,
    speaker: *mut AudioDescription,
    camera: *mut c_void,
    screen: *mut c_void,
}

impl MediaDescription {
    /// A media description carrying a capture (microphone) and playback
    /// (speaker) description from the given default devices. Passing `None` for
    /// either device leaves that stream with no source.
    pub fn with_devices(
        mic: Option<*mut AudioDescription>,
        speaker: Option<*mut AudioDescription>,
    ) -> Self {
        Self {
            microphone: mic.unwrap_or(std::ptr::null_mut()),
            speaker: speaker.unwrap_or(std::ptr::null_mut()),
            camera: std::ptr::null_mut(),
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

type CreateInstance = unsafe extern "C" fn() -> *mut c_void;
type Destroy = unsafe extern "C" fn(*mut c_void);
type GetVersion = unsafe extern "C" fn() -> *const c_char;
type CreateCall = unsafe extern "C" fn(*mut c_void, i64, *mut *mut c_char) -> c_int;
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
type GetMediaDevices = unsafe extern "C" fn(*mut MediaDevices) -> c_int;
type ProtocolFree = unsafe extern "C" fn(*mut Protocol);
type MediaDevicesFree = unsafe extern "C" fn(*mut MediaDevices);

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
    mute: Mute,
    unmute: Unmute,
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
            get_media_devices,
            protocol_free,
            media_devices_free,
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
                *library
                    .get::<GetMediaDevices>(b"ntg_get_media_devices\0")
                    .map_err(missing)?,
                *library
                    .get::<ProtocolFree>(b"ntg_protocol_free\0")
                    .map_err(missing)?,
                *library
                    .get::<MediaDevicesFree>(b"ntg_media_devices_free\0")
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
            mute,
            unmute,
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

    /// Set capture sources for a call. An all-NULL [`MediaDescription`] means no
    /// microphone/speaker/camera/screen is attached, so no audio device and no
    /// ffmpeg child are required. Callers keep any `AudioDescription`/device-name
    /// byte buffers alive for the duration of the call.
    pub fn set_stream_sources(&self, chat_id: i64, media: MediaDescription) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; media is passed by value. The
        // audio-description pointers are read synchronously by the library, and
        // the caller guarantees they stay alive for the call's lifetime.
        let rc = unsafe {
            (self.set_stream_sources)(self.instance, chat_id, NTG_STREAM_MODE_CAPTURE, media)
        };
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

    /// Enumerate audio devices and return the names of the first microphone and
    /// first speaker (the system defaults we use). A `None` element means no
    /// such device was found.
    pub fn default_audio_devices(&self) -> Result<(Option<String>, Option<String>), String> {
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
        // SAFETY: devices was allocated/filled by the library and is released exactly
        // once here.
        unsafe { (self.media_devices_free)(&mut devices) };
        Ok((mic, speaker))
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

/// Resolve the `libntgcalls.so` path: `FUZZYGRAM_NTGCALLS` wins, otherwise the
/// documented default. The result is only ever logged when it is wrong, so the
/// helper returns an error rather than panicking; callers decide what to show.
pub fn resolve_library_path() -> Result<PathBuf, String> {
    resolve_from(
        std::env::var_os("FUZZYGRAM_NTGCALLS").as_deref(),
        Path::new(DEFAULT_NTGCALLS_PATH),
    )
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

#[cfg(test)]
mod tests {
    use super::*;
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
        let env = Path::new("/opt/ntgcalls/lib/libntgcalls.so");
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
            .set_stream_sources(chat_id, MediaDescription::default())
            .expect("set no-microphone capture sources");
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
            .set_stream_sources(user_id, MediaDescription::default())
            .expect("set no-device source on the p2p call");
        calls.stop(user_id).expect("stop the p2p call");
    }
}
