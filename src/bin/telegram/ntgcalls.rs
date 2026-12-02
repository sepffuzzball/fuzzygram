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
//! model. Nothing here wires calls into the UI yet - only enough is bound to
//! prove loading works and that a group-call join payload can be produced.
//!
//! Only the symbols the spike needs are bound; each FFI call is wrapped and
//! maps errors through `ntg_last_error`. The instance is destroyed in `Drop`.
//! Upstream provenance: `ntgcalls/ntgcalls.h` at tag v3.0.7 (generated from
//! `schema/ntgcalls.ntl`); the repository stores no copy of the header, the
//! signatures below are transcribed from it.
//!
//! Environment: `FUZZYGRAM_NTGCALLS` must be an absolute path to
//! `libntgcalls.so`. Without it (and with no default present) path resolution
//! returns a clean error naming the variable - the app should then hide the
//! call feature rather than panic.
//!
//! Not wired into the UI yet, so nothing in the binary calls into this module
//! (only tests and the future session do); silence the resulting dead-code
//! warnings rather than force a placeholder reference.
#![allow(dead_code)]

use std::ffi::{CStr, OsStr, c_char, c_int, c_void};
use std::path::{Path, PathBuf};

use libloading::Library;

/// Default library location used when `FUZZYGRAM_NTGCALLS` is unset. This
/// mirrors how libtdjson's path is resolved by its caller: `raw.rs` takes an
/// explicit absolute path and `td_hub`/`fuzzygram` fall back to a hard-coded
/// default path, never searching `PATH`.
pub const DEFAULT_NTGCALLS_PATH: &str = "/usr/local/lib/libntgcalls.so";

const NTG_OK: c_int = 0;
/// `ntg_stream_mode::NTG_STREAM_MODE_CAPTURE` (see ntgcalls.h).
const NTG_STREAM_MODE_CAPTURE: c_int = 0;

/// Mirrors the by-value C struct `ntg_media_description` from ntgcalls.h.
/// Each field is a pointer to a description struct; a NULL field means "no
/// source for that stream". The all-NULL value therefore requests streams that
/// need no device and no ffmpeg (an audio-only call with the microphone
/// effectively "none"). We never construct the pointed-to descriptions here,
/// only pass NULL, so AudioDescription/VideoDescription are not transcribed.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MediaDescription {
    microphone: *mut c_void,
    speaker: *mut c_void,
    camera: *mut c_void,
    screen: *mut c_void,
}

type CreateInstance = unsafe extern "C" fn() -> *mut c_void;
type Destroy = unsafe extern "C" fn(*mut c_void);
type GetVersion = unsafe extern "C" fn() -> *const c_char;
type CreateCall = unsafe extern "C" fn(*mut c_void, i64, *mut *mut c_char) -> c_int;
type SetStreamSources = unsafe extern "C" fn(*mut c_void, i64, c_int, MediaDescription) -> c_int;
type Stop = unsafe extern "C" fn(*mut c_void, i64) -> c_int;
type StringFree = unsafe extern "C" fn(*mut c_char);
type LastError = unsafe extern "C" fn() -> *const c_char;

/// A loaded NTgCalls instance handle plus the C functions used for the spike.
/// The [`Library`] is leaked (never `dlclose`d) so the NTgCalls worker threads
/// that outlive the call never run into unmapped code - matching `raw.rs`,
/// which keeps the tdjson library mapped for the process lifetime.
pub struct Ntgcalls {
    // `libloading::Library` is Send+Sync but the C `*mut c_void` instance is
    // single-threaded per handle; the spike holds it on one thread only.
    _library: &'static Library,
    instance: *mut c_void,
    create_call: CreateCall,
    set_stream_sources: SetStreamSources,
    stop: Stop,
    string_free: StringFree,
    destroy: Destroy,
    last_error: LastError,
    version: String,
}

impl Ntgcalls {
    /// Load `libntgcalls.so` from an explicit trusted absolute path and bind
    /// the symbols the spike needs. Opening a native library executes its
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
    ///
    /// Blocks until the C call produces the payload; the C API is synchronous.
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
    /// ffmpeg child are required - the "no microphone" spike path.
    pub fn set_stream_sources(&self, chat_id: i64, media: MediaDescription) -> Result<(), String> {
        // SAFETY: signature matches ntgcalls.h; media is passed by value and the
        // all-NULL pointers are read as "no source", needing no device.
        let rc = unsafe {
            (self.set_stream_sources)(self.instance, chat_id, NTG_STREAM_MODE_CAPTURE, media)
        };
        if rc != NTG_OK {
            return Err(self.map_error(rc));
        }
        Ok(())
    }

    /// Stop a group call. After this the call can no longer be joined.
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
        // audio_source_id (groupCallJoinParameters.audio_source_id) is the
        // payload's "ssrc", as documented ("received from tgcalls").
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
}
