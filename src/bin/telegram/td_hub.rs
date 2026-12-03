//! Shared multi-client TDLib transport.
//!
//! TDLib's modern JSON ABI is process-wide: a single call to `td_receive` returns
//! events for every client this process created, each tagged with `@client_id`.
//! Only one thread may call `td_receive` at a time, so this module owns exactly one
//! receive thread and routes each raw event string into the per-client channel
//! whose registration matches `@client_id`. Events for an unknown or unregistered
//! id are dropped (without logging their content).
//!
//! * [`TdHub`] loads the library once (via [`TdJson`]), runs the single receive
//!   thread, and hands out per-client [`TdClient`]s.
//! * Each [`TdClient`] owns a private worker thread that reads its routed raw
//!   events and reuses the per-client logic (initialization parameters, archive
//!   fan-out, typed parsing, graceful close). It never calls `td_receive` itself;
//!   the hub's receive thread is the only receiver in the process.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::Value;

use crate::telegram::client::{TdClient, TdConfig};
use crate::telegram::raw::TdJson;

/// Process-wide guard: exactly one [`TdHub`] may be alive per process. TDLib's event
/// delivery is process-wide — a single `td_receive` returns events for every client,
/// so only one receive thread may exist. `TdHub::start` refuses to start a second hub
/// (returning an error) and releases this guard when the last hub is dropped.
static HUB_ALIVE: AtomicBool = AtomicBool::new(false);

/// Per-process routing state shared between the hub and its receive thread. The
/// receive thread holds this by `Arc` directly (never an `Arc<TdHub>`) so the hub
/// is dropped once the last client is gone without creating a reference cycle.
#[derive(Default)]
struct HubShared {
    /// Live routes: TDLib client id -> channel carrying that client's raw events.
    routes: Mutex<HashMap<i32, Sender<String>>>,
    shutdown: AtomicBool,
}

impl HubShared {
    /// Route one raw event string into the channel registered for its `@client_id`.
    /// Events with no `@client_id`, or whose id is no longer registered, are
    /// dropped silently. This is deliberately a pure function of the route table so
    /// it can be exercised in tests with a fake receive source (no libtdjson).
    fn route(&self, raw: &str) {
        let Ok(event) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(id) = event
            .get("@client_id")
            .and_then(Value::as_i64)
            .map(|id| id as i32)
        else {
            return;
        };
        let routes = self.routes.lock().unwrap();
        if let Some(tx) = routes.get(&id) {
            let _ = tx.send(raw.to_string());
        }
    }
}

/// The single process-wide receive loop. It is owned by [`TdHub::start`] and exits
/// when [`HubShared::shutdown`] is set (which happens when the hub is dropped).
fn receive_loop(tdjson: &'static TdJson, shared: Arc<HubShared>) {
    while !shared.shutdown.load(Ordering::Acquire) {
        if let Some(raw) = tdjson.receive(0.1) {
            shared.route(&raw);
        }
    }
}

/// Multi-client transport: loads TDLib once and conducts exactly one receive
/// thread that fans events out to per-client channels by `@client_id`.
pub struct TdHub {
    tdjson: &'static TdJson,
    wake: Arc<dyn Fn() + Send + Sync>,
    shared: Arc<HubShared>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TdHub {
    /// Load the pinned TDLib library (validating its schema) and start the single
    /// process-wide receive thread. `wake` is invoked by each client worker to
    /// request a UI repaint; it is stored so every client created on this hub
    /// shares it.
    ///
    /// Only one hub may be alive per process (TDLib's event delivery is process-wide);
    /// calling this while another hub is running returns an error. The guard is
    /// released when the last [`Arc<TdHub>`] is dropped.
    pub fn start(
        tdlib_path: &Path,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Arc<Self>, String> {
        // Acquire the process-wide single-hub guard before doing any work.
        if HUB_ALIVE.swap(true, Ordering::SeqCst) {
            return Err("A TDLib hub is already running in this process.".into());
        }
        let started = (|| {
            let tdjson = TdJson::load(tdlib_path)?;
            let shared = Arc::new(HubShared::default());
            let thread_shared = shared.clone();
            let thread = thread::Builder::new()
                .name("tdhub-receive".to_string())
                .spawn(move || receive_loop(tdjson, thread_shared))
                .map_err(|e| e.to_string())?;
            Ok(Arc::new(Self {
                tdjson,
                wake,
                shared,
                thread: Some(thread),
            }))
        })();
        if started.is_err() {
            // Release the guard so a later start can succeed.
            HUB_ALIVE.store(false, Ordering::SeqCst);
        }
        started
    }

    /// Create one connected TDLib client on this hub. The returned client must be
    /// kept alive by its owner; dropping it unregisters it from the hub's routing
    /// table and, when it is the last client, stops the receive thread.
    /// Create a single TdLib client on this hub for `slot`, optionally installing a
    /// notification tap (see [`TdClient::from_hub`]).
    pub fn create_client(
        self: &Arc<Self>,
        config: &TdConfig,
        slot: u32,
        tap: Option<crate::telegram::notify_service::NotifyTap>,
    ) -> Result<TdClient, String> {
        TdClient::from_hub(self, config, slot, tap)
    }

    /// Stop the receive thread and wait for it to join. Called when the last
    /// [`Arc<TdHub>`] is dropped; deliberately private so clients are the only
    /// thing that keeps a hub alive.
    fn shutdown(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    // ---------------------------------------------------------- pub(crate) glue
    /// The process-wide library handle, used by [`TdClient::from_hub`] to create
    /// clients and send requests.
    pub(crate) fn tdjson(&self) -> &'static TdJson {
        self.tdjson
    }

    /// The repaint callback shared by every client worker on this hub.
    pub(crate) fn wake(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.wake.clone()
    }

    /// Register a live route for `client_id`. Called before any request is sent, so
    /// the first update (the authorization state) is delivered rather than dropped.
    pub(crate) fn register(&self, client_id: i32, tx: Sender<String>) {
        let mut routes = self.shared.routes.lock().unwrap();
        routes.insert(client_id, tx);
    }

    /// Remove the route for `client_id`. Future events for that id are dropped.
    pub(crate) fn unregister(&self, client_id: i32) {
        let mut routes = self.shared.routes.lock().unwrap();
        routes.remove(&client_id);
    }
}

impl Drop for TdHub {
    fn drop(&mut self) {
        self.shutdown();
        // Release the process-wide single-hub guard so a new hub can start.
        HUB_ALIVE.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::telegram::client::TgClient;
    use crate::telegram::model::{AuthState, TgEvent};

    fn event(client_id: i32) -> String {
        serde_json::json!({
            "@type": "updateAuthorizationState",
            "@client_id": client_id,
            "authorization_state": {"@type": "authorizationStateReady"},
        })
        .to_string()
    }

    #[test]
    fn routes_interleaved_events_to_the_matching_client() {
        let shared = Arc::new(HubShared::default());
        let (tx0, rx0) = channel();
        let (tx1, rx1) = channel();
        {
            let mut routes = shared.routes.lock().unwrap();
            routes.insert(7, tx0);
            routes.insert(9, tx1);
        }
        // Interleaved events from a fake receive source.
        shared.route(&event(7));
        shared.route(&event(9));
        shared.route(&event(7));
        assert_eq!(rx0.try_recv().unwrap(), event(7));
        assert_eq!(rx1.try_recv().unwrap(), event(9));
        assert_eq!(rx0.try_recv().unwrap(), event(7));
        assert!(
            rx0.try_recv().is_err(),
            "client 0 should have no further events"
        );
        assert!(
            rx1.try_recv().is_err(),
            "client 1 should have no further events"
        );
    }

    #[test]
    fn unknown_client_id_events_are_dropped_silently() {
        let shared = Arc::new(HubShared::default());
        let (tx0, rx0) = channel();
        shared.routes.lock().unwrap().insert(7, tx0);
        shared.route(&event(7));
        shared.route(&event(42)); // never registered
        assert_eq!(rx0.try_recv().unwrap(), event(7));
        assert!(
            rx0.try_recv().is_err(),
            "only the registered client receives anything"
        );
    }

    #[test]
    fn unregister_stops_delivery_to_that_client() {
        let shared = Arc::new(HubShared::default());
        let (tx0, rx0) = channel();
        shared.routes.lock().unwrap().insert(7, tx0);
        shared.route(&event(7));
        shared.routes.lock().unwrap().remove(&7);
        shared.route(&event(7));
        assert_eq!(rx0.try_recv().unwrap(), event(7));
        assert!(rx0.try_recv().is_err(), "no delivery after unregister");
    }

    #[test]
    fn malformed_and_idless_events_do_not_panic() {
        let shared = Arc::new(HubShared::default());
        shared.route("not json");
        shared.route(r#"{"@type":"updateNewChat"}"#); // no @client_id
        // Reaching here without a panic is the assertion.
    }

    /// End-to-end smoke test against the real pinned native library: create two
    /// clients and verify each independently receives its own authorization state.
    /// No credentials or network are required — the first state is always
    /// `authorizationStateWaitTdlibParameters`.
    #[test]
    #[ignore = "requires the pinned native library; no credentials or network"]
    fn native_two_clients_each_receive_their_own_auth_state() {
        let path = std::env::var_os("FUZZYGRAM_TDLIB")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from("/tmp/opencode/fuzzygram-tdlib.8wGLRd/build/libtdjson.so")
            });
        assert!(path.is_absolute(), "libtdjson path must be absolute");
        let hub = TdHub::start(&path, Arc::new(|| {})).expect("start hub");
        let sessions = std::env::temp_dir().join(format!("fz-hub-smoke-{}", std::process::id()));
        let mut clients = Vec::new();
        for name in ["a", "b"] {
            let session_dir = sessions.join(name);
            std::fs::create_dir_all(&session_dir).expect("create session dir");
            let config = TdConfig {
                tdlib_path: path.clone(),
                session_dir,
                api_id: 2040,
                api_hash: "0123456789abcdef0123456789abcdef".to_string(),
                db_key: "fuzzygram".to_string(),
            };
            clients.push(hub.create_client(&config, 0, None).expect("create client"));
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seen = [false, false];
        while Instant::now() < deadline && !(seen[0] && seen[1]) {
            for (i, client) in clients.iter().enumerate() {
                if !seen[i]
                    && let Some(TgEvent::Auth(state, _)) = client.try_next()
                {
                    seen[i] = true;
                    assert_eq!(state, AuthState::WaitTdlibParameters);
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            seen[0] && seen[1],
            "both clients must receive their own auth state"
        );
    }
}
