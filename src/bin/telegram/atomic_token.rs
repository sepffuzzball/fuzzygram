//! Atomic monotonic token allocation shared by the per-module `@extra` /
//! `@extra-ref` counters used across the Telegram session.
//!
//! Each coordinator owns its own `static AtomicU64` counter and needs to
//! allocate a fresh, strictly-increasing token by incrementing it, failing
//! closed (returning `None`) once the counter reaches `u64::MAX`. The increment
//! was originally written with `AtomicU64::fetch_update`, which newer stable
//! toolchains deprecated in favour of `try_update`. To keep the crate building
//! on both older and current stable we instead use an explicit
//! `load`/`compare_exchange_weak` loop, which every stable toolchain supports.
//! The orderings stay exactly as they were (both `Relaxed`).

use std::sync::atomic::{AtomicU64, Ordering};

/// Atomically fetch the next monotonic token from `counter`.
///
/// Returns `Some(previous)` and leaves `counter` at `previous + 1` on success,
/// or `None` if the counter is already `u64::MAX` (fail closed, mirroring the
/// previous `fetch_update` plus `checked_add(1)` behaviour). It never wraps,
/// so a token is never recycled. Uses a `compare_exchange_weak` loop so it
/// compiles on stable toolchains that no longer provide `fetch_update`.
pub fn alloc_next(counter: &AtomicU64) -> Option<u64> {
    let mut previous = counter.load(Ordering::Relaxed);
    loop {
        let next = previous.checked_add(1)?;
        match counter.compare_exchange_weak(previous, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(previous),
            Err(actual) => previous = actual,
        }
    }
}
