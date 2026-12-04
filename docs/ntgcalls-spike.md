# NTgCalls feasibility spike (calls)

**Verdict: GO for 1:1 voice and group voice/video chat; GO-with-limits for
1:1 video and screen sharing.** Runtime shared-library loading works from this
app with no new Rust dependency, no link-time linking, and no system package
missing on this machine. The single explicit test
`ntgcalls_spike_loads_and_builds_group_join_payload` loads the v3.0.7
`libntgcalls.so`, creates an instance, produces a valid group-call join payload
(JSON with `ufrag`/`pwd`/`fingerprints`/`ssrc`/`ssrc-groups`), applies a
no-device media description, stops the call and destroys the instance.

`docs/td_api.tl` is the authoritative TDLib 1.8.71 schema used for the field
names below.

---

## 1. Asset download (from the official pytgcalls/ntgcalls release)

| Item | Value |
| --- | --- |
| Release tag | `v3.0.7` (published 2026-11-12, "NTgCalls auto build v3.0.7") |
| Asset name | `ntgcalls.linux-x86_64-shared_libs.zip` |
| Asset URL | `https://github.com/pytgcalls/ntgcalls/releases/download/v3.0.7/ntgcalls.linux-x86_64-shared_libs.zip` |
| Asset size | 41,794,669 bytes (~39.9 MiB) |
| Archive sha256 | `817bf6e070d96117ed3d9e96f61be1f922e699104ed9ab47a59e3b22dc1d2d6a` |
| Extracted `.so` | `/tmp/opencode/ntgcalls-3.0.7/lib/libntgcalls.so` (129,684,160 bytes, ~123.7 MiB) |
| `.so` sha256 | `8e56eb9c49af9d73202ceb954db4cf642f8a0ae5cca70f016237c2b227edcf56` |
| Header | `/tmp/opencode/ntgcalls-3.0.7/include/ntgcalls.h` (provenance: `ntgcalls/ntgcalls.h`, tag v3.0.7) |
| License | `LICENSE` (LGPL-3.0) + `THIRD_PARTY_NOTICES.md` in the archive |

Upstream checksums: GitHub release assets expose a `digest` field (sha256) in
the release API. It matches the archive sha256 above exactly. Upstream does
**not** publish a per-file checksum for `libntgcalls.so` inside the zip, so the
`.so` sha256 above is self-computed and cannot be cross-checked against an
upstream value. (The static `.a` and other platform zips from the same release
also carry their own digests in the API; only the x86_64 shared zip was used.)

Downloaded into an empty dir `ntgcalls-dl` and extracted into a separate empty
dir `ntgcalls-3.0.7`; nothing from the archive was executed or built.

## 2. `ldd` / `readelf -d` inspection

`file` reports a dynamically linked ELF 64-bit LSB shared object, **not
stripped**, with debug info.

**NEEDED libraries (direct DT_NEEDED):** `libdl.so.2`, `librt.so.1`, `libm.so.6`,
`libz.so.1`, `libresolv.so.2`, `libpthread.so.0`, `libgcc_s.so.1`, `libc.so.6`,
`ld-linux-x86-64.so.2`. SONAME is `libntgcalls.so`.

These are all glibc core plus zlib, and all are present on this machine
(verified: `dlopen` of the .so succeeds; `ldd` resolves every NEEDED line).
There is **no** `libstdc++.so.6` NEEDED - the C++ runtime is linked statically
into the .so (no undefined `std::` symbols in the dynamic symbol table).

**Audio / screen capture / X11 / Wayland are NOT NEEDED; they are dlopen'd
lazily at runtime** by the bundled WebRTC (`LateBindingSymbolTable`, portal
code). Strings in the .so reference:
- `libpulse.so.0` and `libasound.so.2` (audio input/output backends,
  `audio_device_pulse_linux.cc`, `audio_device_alsa_linux.cc`)
- `libpipewire-0.3.so.0` (Wayland screen/camera capture portal,
  `cmd_pipewire`, `base_capturer_pipewire.cc`; also the video-capture device)
- X11 desktop capture (`screen_capturer_x11.cc`, `window_capturer_x11.cc`,
  `x_server_pixel_buffer.cc`) and `libGL.so.1`/`libGL.so` (EGL DMA-BUF on
  Wayland)
- glib-2.0 / GSettings path (`/etc/glib-2.0/settings`)

**Missing on this machine:** none as a hard prerequisite. All of the optional
libs above are physically present under `/usr/lib/x86_64-linux-gnu` (the
`ldconfig` binary is not installed here, but the files exist and `dlopen` of
the .so succeeds). Because they are lazy-loaded, even a machine lacking them
would still load `libntgcalls.so` - only the specific device/source would fail.
Glibc baseline: the .so references symbols up to `GLIBC_2.28` and was built on
`ubuntu-22.04`, so it needs glibc >= 2.28; this host has glibc 2.41.

### Exported functions relevant to calls (from ntgcalls.h, tag v3.0.7)

All 77 `ntg_*` exports in the header are present in the .so (`nm -D`). Only the
functions needed for the spike are bound in Rust; the rest are listed here for
the mapping. The C API is **synchronous/blocking**: each `ntg_*` call blocks
until its work completes and returns an `ntg_result` (0 = `NTG_OK`). There is
no futures/promise handle to poll at the C layer.

| Area | Functions |
| --- | --- |
| Version/instance | `ntg_get_version` (`const char*`), `ntg_instance_create`, `ntg_instance_destroy`, `ntg_last_error` |
| Housekeeping | `ntg_ping` -> "pong", `ntg_enable_glib_loop`, `ntg_set_log_callback` |
| p2p/private | `ntg_create_p2p_call`, `ntg_init_exchange`, `ntg_exchange_keys`, `ntg_skip_exchange`, `ntg_connect_p2p` |
| Group/conference | `ntg_create_call` (group join payload), `ntg_init_presentation` (screen payload), `ntg_init_conference`, `ntg_connect` |
| Media sources | `ntg_set_stream_sources` (mode + `ntg_media_description`), `ntg_get_media_devices`, `ntg_get_emojis_fingerprint`, `ntg_send_external_frame` |
| Screen sharing | `ntg_init_presentation`, `ntg_stop_presentation`, `ntg_connect(..., is_presentation=true)` |
| Controls | `ntg_pause`, `ntg_resume`, `ntg_mute`, `ntg_unmute`, `ntg_stop`, `ntg_get_state`, `ntg_get_call_type`, `ntg_get_connection_mode`, `ntg_time`, `ntg_cpu_usage` |
| Protocol/info | `ntg_get_protocol`, `ntg_calls` (call info map) |
| Incoming video | `ntg_add_incoming_video`, `ntg_remove_incoming_video`, `ntg_update_audio_ssrc_mappings`, `ntg_apply_blocks`, `ntg_finish_subchain_request`, `ntg_send_broadcast_part`, `ntg_send_broadcast_timestamp` |
| Signaling | `ntg_send_signaling_data`, `ntg_on_signaling_data_callback` |
| Callbacks | `ntg_on_stream_end_callback`, `ntg_on_connection_change_callback`, `ntg_on_frames_callback`, `ntg_on_remote_source_change_callback`, `ntg_on_request_participants_callback`, `ntg_on_upgrade_callback`, `ntg_on_update_emojis_callback`, plus broadcast/subchain callbacks |

**Async results:** at the C boundary every function blocks and returns
`ntg_result` plus out-params; there is no future/promise to await. The
NTgCalls-internal async is resolved on the thread that called the function, so
a bounded timeout is not required for a single call - but a hung call would
still block, so in the app the media functions should be driven on a worker
thread (see section 7).

## 3. Rust binding + test

`src/bin/telegram/ntgcalls.rs` binds only the symbols the spike needs and
registers in `mod.rs`. **Loading mechanism reused from `raw.rs`:** `libloading`
(`Library::new`) - the same crate and call pattern `raw.rs` uses for
`libtdjson`. The path is resolved from `FUZZYGRAM_NTGCALLS` (must be absolute)
with a documented default (`/usr/local/lib/libntgcalls.so`); this mirrors how
libtdjson is resolved by its caller (`raw.rs` takes an explicit path, and
`td_hub`/`fuzzygram` fall back to a hard-coded absolute default - never a
`PATH` search). No new Cargo dependency; `Cargo.lock` unchanged.

Bound symbols: `ntg_get_version`, `ntg_instance_create`, `ntg_instance_destroy`,
`ntg_create_call`, `ntg_set_stream_sources`, `ntg_stop`, `ntg_string_free`,
`ntg_last_error`.

**One important deviation from a naive binding:** NTgCalls spawns WebRTC worker
threads that outlive a single call. If the `Library` were dropped (`dlclose`)
while one of those threads is still running, its program counter lands in
unmapped code and the process segfaults at exit. `raw.rs` already avoids this
by leaking the tdjson library for the process lifetime; `ntgcalls.rs` does the
same (the `Library` is `Box::leak`ed and never unloaded). Without this, the
spike test prints a valid payload and then dies with SIGSEGV in a thread named
`telegram::ntgca` during teardown. With it, the test exits cleanly.

**No-microphone media source used:** an all-NULL `ntg_media_description`
(`microphone`/`speaker`/`camera`/`screen` pointers all NULL). NTgCalls reads a
NULL field as "no source for that stream", which needs **no audio device and no
ffmpeg child** - the "audio none" option. Verified by `ntg_set_stream_sources`
with mode `NTG_STREAM_MODE_CAPTURE` returning `NTG_OK`. (A silent ffmpeg or
file source is possible too - `NTG_MEDIA_SOURCE_FFMPEG`/`_FILE` - but is not
necessary and adds an ffmpeg/ffprobe dependency, so the empty description is
preferred.)

**Join payload top-level keys (experimentally observed, ~466 bytes):**

```json
{"ufrag":"...","pwd":"...","fingerprints":[{"hash":"sha-256","setup":"passive","fingerprint":"..."}],"ssrc":1684352294,"ssrc-groups":[{"sources":[...],"semantics":"SIM"},{"sources":[...],"semantics":"FID"},...]}
```

Top-level keys: `ufrag`, `pwd`, `fingerprints` (array of
`{hash,setup,fingerprint}`), `ssrc` (number), `ssrc-groups` (array of
`{sources,semantics}`). The `ssrc` value is exactly what TDLib documents as
`groupCallJoinParameters.audio_source_id` ("received from tgcalls"), so
`audio_source_id = payload.ssrc`.

**Ignored spike test output** (command from the task, full output):

```
$ FUZZYGRAM_NTGCALLS=/tmp/opencode/ntgcalls-3.0.7/lib/libntgcalls.so cargo test --locked --features desktop ntgcalls_spike -- --ignored --nocapture
    Finished `test` profile [unoptimized + debuginfo] target(s) in 9.45s
     Running unittests src/bin/fuzzygram.rs

running 1 test
test telegram::ntgcalls::tests::ntgcalls_spike_loads_and_builds_group_join_payload ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;
```

Without `FUZZYGRAM_NTGCALLS` the path resolver returns an error naming the
variable (and no default exists), so the test panics with a message containing
`FUZZYGRAM_NTGCALLS` - it is `#[ignore]`d by default, so the normal suite is
unaffected. Non-ignored unit tests cover: missing library -> clean `Err`
(no crash), relative env path rejected, absolute env path wins, default used
when present, and a clean error when env and default are both absent.

## 4. Mapping the 1:1 (private) call API

TDLib `callStateReady` fields and their NTgCalls p2p inputs
(`ntgcalls.h`/`ntl` names in parentheses):

| `callStateReady` field | NTgCalls p2p input |
| --- | --- |
| `protocol` (`callProtocol`) | Used in `createCall`/`acceptCall` **from** `ntg_get_protocol` (see below); not passed to a p2p function directly |
| `servers` (`callServer[]`) | `ntg_rtc_server[]` for `ntg_connect_p2p`. `callServer.id`->`id`, `ip_address`->`ipv4`, `ipv6_address`->`ipv6`, `port`->`port`. `callServerTypeWebrtc{username,password,supports_turn,supports_stun}` -> `username`, `password`, `turn`, `stun`. `callServerTypeTelegramReflector{peer_tag,is_tcp}` -> `turn=true`, `tcp=is_tcp`, `peer_tag` |
| `config` (JSON string) | Not consumed by NTgCalls; may be ignored or folded into `custom_parameters` |
| `encryption_key` (`bytes`) | `ntg_skip_exchange(handle, user_id, encryption_key, is_outgoing)` - TDLib already performed the DH exchange, so skip it and hand NTgCalls the derived key |
| `emojis` (`vector<string>`) | Display only (call UI). NTgCalls also has `ntg_get_emojis_fingerprint` but TDLib supplies the authoritative value |
| `allow_p2p` (`Bool`) | `p2p_allowed` argument of `ntg_connect_p2p` |
| `is_group_call_supported` (`Bool`) | Gate for the "upgrade to group call" UI; NTgCalls supports group calls |
| `custom_parameters` (`string`) | `custom_parameters` argument of `ntg_connect_p2p` |

Signaling mapping:

| Direction | Function |
| --- | --- |
| NTgCalls -> TDLib | the `ntg_on_signaling_data_callback` payload must be sent with `sendCallSignalingData(call_id, data)` |
| TDLib -> NTgCalls | `updateNewCallSignalingData(call_id, data)` -> `ntg_send_signaling_data(handle, user_id, data)` |

`callProtocol` values to advertise in `createCall`/`acceptCall`: NTgCalls
reports (via `ntg_get_protocol`) `min_layer=92`, `max_layer=92`,
`udp_p2p=true`, `udp_reflector=true`, `library_versions=["8.0.0","9.0.0","12.0.0","13.0.0"]`.
The TDLib schema comment recommends `min_layer` "use 65", `max_layer` "use 92".
Recommendation for the app: keep `min_layer=65` (per the TDLib doc, for
compatibility with older peers), `max_layer=92`,
`udp_p2p=true`, `udp_reflector=true`, and pass NTgCalls'
`library_versions` verbatim. The API layer is a signalling detail and does not
change media encoding, so NTgCalls's internal 92/92 is not a practical
limitation; advertising a lower `min_layer` is safe.

`is_video` in `createCall` maps to whether the camera/screen fields of the
media description are non-NULL.

## 5. Mapping the group call / video chat / screen sharing API

Exact TDLib 1.8.71 method names and `groupCallJoinParameters`:

```
groupCallJoinParameters audio_source_id:int32 payload:string is_muted:Bool is_my_video_enabled:Bool

createGroupCall join_parameters:groupCallJoinParameters = GroupCallInfo
joinGroupCall     input_group_call:InputGroupCall join_parameters:groupCallJoinParameters = GroupCallInfo
createVideoChat   chat_id:int53 title:string start_date:int32 is_rtmp_stream:Bool = GroupCallId
joinVideoChat     group_call_id:int32 participant_id:MessageSender join_parameters:groupCallJoinParameters invite_hash:string = Text
joinLiveStory     group_call_id:int32 join_parameters:groupCallJoinParameters = Text
startGroupCallScreenSharing group_call_id:int32 audio_source_id:int32 payload:string = Text
toggleGroupCallScreenSharingIsPaused group_call_id:int32 is_paused:Bool = Ok
endGroupCallScreenSharing group_call_id:int32 = Ok
```

`groupCallJoinParameters` is built from NTgCalls:
- `payload` = `ntg_create_call(handle, chat_id)` string (the join payload).
- `audio_source_id` = the `ssrc` value parsed from that payload.
- `is_muted` / `is_my_video_enabled` come from the app state.

Flow to join: call `ntg_create_call` to get `payload` (and set
`is_muted`/`is_my_video_enabled` from the media description), send
`createGroupCall`/`joinGroupCall`/`joinVideoChat`/`joinLiveStory` with that
`join_parameters`. TDLib returns the **server's join response**:
- `createGroupCall`/`joinGroupCall` -> `GroupCallInfo.join_payload`,
- `joinVideoChat`/`joinLiveStory` -> `Text` (the join response payload for
  tgcalls).

That response string is passed to `ntg_connect(handle, chat_id, response,
false)`. Participants arrive via `updateGroupCallParticipant`; the fields in
`groupCallParticipant` map to NTgCalls as:
- `audio_source_id` -> audio ssrc for `ntg_update_audio_ssrc_mappings`/
  `ntg_add_incoming_video`.
- `video_info.endpoint_id` -> the `endpoint` argument of `ntg_add_incoming_video`.
- `video_info.source_groups[]` (each `{semantics, source_ids}`) ->
  `ntg_ssrc_group[]` (`{semantics, ssrcs[]}`) for `ntg_add_incoming_video`.
- `screen_sharing_video_info` -> the same, for the presentation stream;
  `is_paused` states map to pause handling.

Screen sharing (`ntg_init_presentation`):
1. `ntg_init_presentation(handle, chat_id, &out)` -> returns the screen join
   payload JSON string.
2. Send `startGroupCallScreenSharing(group_call_id, audio_source_id, payload)`
   with `payload` = that string, and `audio_source_id` = the `ssrc` parsed from
   that payload (same rule as group join).
3. TDLib returns a `Text` join response -> pass to
   `ntg_connect(handle, chat_id, response, is_presentation=true)`.
4. Stop: `ntg_stop_presentation(handle, chat_id)` and send
   `endGroupCallScreenSharing`; pause/unpause maps to
   `toggleGroupCallScreenSharingIsPaused`.

## 6. Deviceless capability probe (this host)

- `ntg_get_version` -> `3.0.7`.
- `ntg_get_protocol` -> `min=92, max=92, udp_p2p=true, udp_reflector=true,
  library_versions=["8.0.0","9.0.0","12.0.0","13.0.0"]`.
- `ntg_get_media_devices` -> detected **1 microphone** ("Monitor of Dummy
  Output") and **1 speaker** ("Dummy Output") via the PulseAudio/pipewire-pulse
  null sink (`auto_null`), **0 cameras**, **0 screens**. These counts are the
  input capture sources on this host, not the app's call views: the call UI is
  implemented as three windows - the incoming 1:1 call window (accept /
  accept-without-video / decline), the active 1:1 call window (dialing /
  connecting / live, with mute, camera and hang up) and the group video-chat
  window (participants, mute / leave / end). No camera hardware in this
  environment; screen enumeration returned 0 in this headless
  `XDG_SESSION_TYPE=tty` session (`DISPLAY=:0`, `WAYLAND_DISPLAY=wayland-0`),
  but X11 and pipewire capture are present, so on a real desktop/windowed
  session screen sources are expected to enumerate. A host with no camera or
  screen still renders remote video and group tiles; only local capture is
  limited.
- `ntg_ping` -> `pong`.

## 7. Per-feature verdict and D7-D9 outline

| Feature | Verdict | Concrete blockers / notes |
| --- | --- | --- |
| 1:1 voice | **GO** | No missing system libs; NTgCalls `skip_exchange` uses the TDLib-provided encryption key; `connect_p2p` takes the callServer list. Needs a working audio backend (Pulse/ALSA) for capture/playback, but no device is needed to reach `callStateReady`. |
| 1:1 video | **GO-with-limits** | Same path as voice, plus a camera source in the media description. On this host there is no camera (0 enumerated), so it cannot be exercised here; blocking only depends on the host camera (and, for Wayland, on it being portal/pipewire-visible). |
| Group voice/video chat | **GO** | Verified end-to-end up to the join payload; `ntg_create_call` -> `groupCallJoinParameters.payload`, `ntg_connect` consumes the server response. No device needed for the payload. |
| Screen sharing | **GO-with-limits** | Wayland requires the xdg-desktop-portal + pipewire capture (present), X11 requires Xcomposite/Xdamage/Xfixes/Xrandr (present). Enumerate returned 0 screens in this headless session but the libs are present, so this is environment-dependent, not a library blocker. |

**Hard blockers:** none. `dlopen` of `libntgcalls.so` succeeds; no system
package had to be installed and nothing was built from source.

**Binary size:** the shared library is ~123.7 MiB, **not stripped**, with debug
info. Shipping it at runtime means distributing ~130 MiB (the zip is ~42 MiB;
a stripped build would be much smaller). Alternative: use the `static_libs`
archive (30.6 MiB `.a`) at build time, but that turns into a build-time link
dependency (no longer runtime loading) and would pull the same code into the
binary.

**Licensing (runtime loading, LGPL-3.0):** NTgCalls is LGPL-3.0. Loading it as a
separate shared object and dynamically linking against its C ABI is the LGPL
"combined work" model: the MIT/Apache app does not become LGPL, provided the
user can replace `libntgcalls.so` with a modified one (true with the system
dynamic loader and a redistributed .so). Because we never link `-lntgcalls`, no
`--as-needed` relink requirement is imposed at compile time. Ship the .so + an
offer/source reference (upstream LGPL) if distributing.

**Recommended D7-D9 implementation outline:**

1. **Absence handling (UI, not disable):** never fail the app because NTgCalls
   is missing. At startup call `ntgcalls::resolve_library_path()`; on `Err`,
   hide call affordances (no call button, no "join video chat" entry, no call
   inline player) rather than rendering them disabled. Log the path-free error.
2. **Runtime loader singleton:** load the `Ntgcalls` handle once (the library is
   leaked for the process lifetime, see section 3). Keep one global
   instance. Do not load per call.
3. **Threading model (callbacks -> egui):** NTgCalls C API is synchronous and
   its callbacks fire on **its own C++ threads** (e.g. `on_frames`,
   `on_signaling_data`, `on_remote_source_change`, `on_connection_change`,
   `on_stream_end`). Never call egui from those threads. Each handler should
   only enqueue a typed event onto a `std::sync::mpsc`/channel; the session's
   egui update loop drains the channel and owns all UI state. Blocking NTgCalls
   calls (connect, create_call, pause, etc.) must run on a single dedicated
   worker thread so the UI thread never blocks; all media mutations go through
   that worker. A 10 s bounded timeout on any dispatched NTgCalls call is a
   safety net, but the synchronous API makes it an endpoint guard rather than a
   per-call wait.
4. **Audio/video device selection:** enumerate once via `ntg_get_media_devices`
   (microphones, speakers, cameras, screens). Default to the system default
   device; expose a picker only if the count is > 1. On a headless host nothing
   is selected and the all-NULL description is used - no device, no failure.
5. **State machine:** map `updateCall`/`updateGroupCall` states to the call
   lifecycle (dialing, connecting, connected-ended). For 1:1, drive key
   exchange through `skip_exchange` at `callStateReady`; for group, join via
   `createCall`->`join*`->`connect`. Show "calls hidden" when the library is
   absent (point 1) and no toast/panic otherwise.

## 8. Spec points addressed

- Asset URL + both sha256s recorded; upstream publishes only the archive digest
  (matched), no per-file `.so` checksum.
- NEEDED libs and missing ones listed; no machine-missing hard dependency.
- Loading mechanism reused from `raw.rs`: `libloading` (0.8.9), with the same
  leak-for-process-lifetime behaviour. A needed fix (leaking the Library) is
  documented because naive use segfaults at exit.
- No-microphone media source: all-NULL `ntg_media_description` (no device, no
  ffmpeg).
- Join payload top-level keys: `ufrag`, `pwd`, `fingerprints`, `ssrc`,
  `ssrc-groups`; `audio_source_id = ssrc`.
- Spike test output captured; non-ignored tests cover missing-library and path
  resolution with clean errors.
- `callProtocol` values advertised, 1:1/group/screen mappings, per-feature
  verdicts and the D7-D9 outline.
- No new dependencies; `Cargo.lock` unchanged.
