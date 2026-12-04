//! Runtime-loaded modern TDLib JSON ABI. The hub owns the single receive loop.

use std::ffi::{CStr, CString, c_char, c_double, c_int};
use std::path::Path;

use libloading::Library;
use serde_json::Value;

type Create = unsafe extern "C" fn() -> c_int;
type Send = unsafe extern "C" fn(c_int, *const c_char);
type Receive = unsafe extern "C" fn(c_double) -> *const c_char;
type Execute = unsafe extern "C" fn(*const c_char) -> *const c_char;

pub(crate) const SCHEMA_VERSION: &str = "1.8.71";

pub struct TdJson {
    _library: Library,
    create: Create,
    send: Send,
    receive: Receive,
    execute: Execute,
}

impl TdJson {
    pub fn load(path: &Path) -> Result<&'static Self, String> {
        // TDLib owns process-wide native runtime state, and the loads are cheap
        // (mapping the same pinned .so again shares the global ABI). The hub owns
        // the single receive loop, so multiple tests may each load a fresh handle
        // without conflicting. Keep the library mapped even if a receive loop
        // exits before a close completes.
        let api = Self::load_validated(path)?;
        Ok(Box::leak(Box::new(api)))
    }

    fn load_validated(path: &Path) -> Result<Self, String> {
        // Opening a native library executes code; the caller provides an
        // explicit trusted absolute path rather than using a search name.
        let library = unsafe { Library::new(path) }
            .map_err(|err| format!("Cannot load TDLib at '{}': {err}", path.display()))?;
        let missing = |_| "TDLib does not export the required modern JSON ABI.".to_owned();
        let (create, send, receive, execute) = unsafe {
            (
                *library
                    .get::<Create>(b"td_create_client_id\0")
                    .map_err(missing)?,
                *library.get::<Send>(b"td_send\0").map_err(missing)?,
                *library.get::<Receive>(b"td_receive\0").map_err(missing)?,
                *library.get::<Execute>(b"td_execute\0").map_err(missing)?,
            )
        };
        let api = Self {
            create,
            send,
            receive,
            execute,
            _library: library,
        };
        let quiet = api.execute(c"{\"@type\":\"setLogVerbosityLevel\",\"new_verbosity_level\":0}");
        if quiet.as_ref().and_then(|v| v["@type"].as_str()) != Some("ok") {
            return Err("Could not configure TDLib logging.".into());
        }
        let version = api.execute(c"{\"@type\":\"getOption\",\"name\":\"version\"}");
        if version.as_ref().and_then(|v| v["value"].as_str()) != Some(SCHEMA_VERSION) {
            return Err(format!("This build requires TDLib {SCHEMA_VERSION}."));
        }
        Ok(api)
    }

    pub fn create(&self) -> Option<c_int> {
        let id = unsafe { (self.create)() };
        (id > 0).then_some(id)
    }

    pub fn send(&self, id: c_int, request: &str) {
        if let Ok(request) = CString::new(request) {
            unsafe { (self.send)(id, request.as_ptr()) };
        }
    }

    pub fn receive(&self, timeout: f64) -> Option<String> {
        copy_result(unsafe { (self.receive)(timeout) })
    }

    pub(crate) fn execute(&self, request: &CStr) -> Option<Value> {
        let reply = copy_result(unsafe { (self.execute)(request.as_ptr()) })?;
        serde_json::from_str(&reply).ok()
    }
}

fn copy_result(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // TDLib keeps the pointer valid until the next receive/execute on this
    // thread. Copy it before any further calls.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_owned)
}
