//! C-ABI client library for controlling a running `rfofs` process over its
//! shared-memory control plane (`rfofs::shm`). Meant to be loaded by an
//! external process — e.g. Racket via `ffi/unsafe` — to submit new FOF
//! onsets, request early fade-outs (kills), and read live queue stats.
//!
//! Every function here takes an opaque `*mut ClientHandle` obtained from
//! [`rfofs_connect`]. All functions are safe to call from any thread, but
//! (per the scope of `rfofs::shm`) only one client process is expected to
//! be attached to a given `rfofs` instance at a time.

use std::sync::Mutex;
use std::time::Instant;

use rfofs::fof::{FofKillRequest, FofParams};
use rfofs::shm::ClientShm;

/// Drive the server's sample clock from `jack_frame_time()` (the default).
/// Mirrors `rfofs::clock::RFOFS_CLOCK_JACK_FRAME_TIME` — kept as a separate
/// constant here since C-ABI consumers of this cdylib don't link against
/// the `rfofs` crate directly.
pub const RFOFS_CLOCK_JACK_FRAME_TIME: u32 = rfofs::clock::RFOFS_CLOCK_JACK_FRAME_TIME;
/// Drive the server's sample clock from `jack_transport_query()`. Mirrors
/// `rfofs::clock::RFOFS_CLOCK_JACK_TRANSPORT`.
pub const RFOFS_CLOCK_JACK_TRANSPORT: u32 = rfofs::clock::RFOFS_CLOCK_JACK_TRANSPORT;

/// Upper bound on the server's `--n-slots`, and width of
/// `RfofsStats::slot_offset_histogram`. Mirrors `rfofs::queue::MAX_SLOTS` —
/// kept as a separate constant here since C-ABI consumers of this cdylib
/// don't link against the `rfofs` crate directly.
pub const RFOFS_MAX_SLOTS: usize = rfofs::queue::MAX_SLOTS;

/// A (sample, wall-clock-time) pair `rfofs_estimated_current_sample`
/// extrapolates forward from — see that function's doc comment.
struct ClockAnchor {
    sample: u64,
    at: Instant,
}

/// Opaque handle returned by [`rfofs_connect`].
pub struct ClientHandle {
    shm: ClientShm,
    /// `None` until the first call to `rfofs_estimated_current_sample`.
    /// Private to this handle — not shared across handles or processes, so
    /// every fresh connection starts its extrapolation from scratch.
    clock_anchor: Mutex<Option<ClockAnchor>>,
}

/// Snapshot of the queue stats living in the shared control block.
#[repr(C)]
pub struct RfofsStats {
    pub too_late: u64,
    pub too_early: u64,
    pub slot_full: u64,
    /// Number of FOF onsets currently admitted into the wheel and pending
    /// (not yet drained into the engine), sampled once per block after
    /// draining — i.e. the wheel's live occupancy, not a cumulative counter.
    pub queue_size: u64,
    /// Total number of [`rfofs_add_fof`] calls made against this server
    /// (i.e. reaching the shared control block), counted regardless of
    /// whether the call then succeeded or failed with a full ring. Compare
    /// against `too_late + too_early + slot_full` plus the histogram's sum
    /// to see how many submitted onsets never made it into the wheel at
    /// all — e.g. the server's bridging thread silently dropping an entry
    /// when its own ingress ring is full, which has no counter of its own.
    pub add_fof_calls: u64,
    /// Number of slots (`N`) configured for the server's onset time wheel
    /// (`--n-slots` at startup, capped at `RFOFS_MAX_SLOTS`). Fixed for the
    /// server's lifetime, unlike the other fields here — included so a
    /// reader can interpret `slot_offset_histogram` against the wheel's
    /// actual size rather than assuming it always spans `RFOFS_MAX_SLOTS`.
    pub n_slots: u64,
    /// Histogram of how many slots ahead of the wheel's current slot each
    /// admitted FOF landed in at scheduling time — bucket `i` counts
    /// `slot_delta == i` events, except the last bucket
    /// (`RFOFS_MAX_SLOTS - 1`), which is an overflow for everything at or
    /// beyond that many slots ahead. See `rfofs::queue::MAX_SLOTS`.
    pub slot_offset_histogram: [u64; RFOFS_MAX_SLOTS],
    /// High-water mark of how many FOFs have ever occupied a single wheel
    /// slot at once, since the server started or the last
    /// [`rfofs_reset_stats`] call — never decreases on its own. Compare
    /// against the slot capacity `M` (not currently exposed here) or
    /// against `slot_full` to see how close scheduling has come to
    /// rejecting onsets outright. See
    /// `rfofs::queue::QueueStats::max_slot_occupancy`.
    pub max_slot_occupancy: u64,
}

/// Attempt to attach to an already-running `rfofs`'s control plane.
///
/// Returns null if no running `rfofs` was found, or if the segment found
/// doesn't match this build's wire format (magic/version mismatch).
#[unsafe(no_mangle)]
pub extern "C" fn rfofs_connect() -> *mut ClientHandle {
    match ClientShm::attach() {
        Ok(shm) => Box::into_raw(Box::new(ClientHandle { shm, clock_anchor: Mutex::new(None) })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// The audio server's sample rate, in Hz. Returns 0.0 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_sample_rate(handle: *mut ClientHandle) -> f32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return 0.0 };
    handle.shm.block().sample_rate()
}

/// The audio server's nominal buffer size, in frames. Individual process
/// callbacks may report fewer frames than this; it's the value to plan
/// around (e.g. for scheduling headroom). Returns 0 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_block_size(handle: *mut ClientHandle) -> u32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return 0 };
    handle.shm.block().block_size()
}

/// The server's currently active clock mode — `RFOFS_CLOCK_JACK_FRAME_TIME`
/// or `RFOFS_CLOCK_JACK_TRANSPORT` (see those constants). This is whatever
/// the server was started with, or a later value set by any client via
/// [`rfofs_set_clock_mode`] — it is not fixed for the server's lifetime.
/// Returns 0 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_clock_mode(handle: *mut ClientHandle) -> u32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return 0 };
    handle.shm.block().clock_mode()
}

/// Switch which JACK time source drives the server's sample clock. Takes
/// effect on the server's next process block after the write is observed —
/// there is no explicit acknowledgment, poll [`rfofs_clock_mode`] if you
/// need to confirm it landed.
///
/// `mode` must be `RFOFS_CLOCK_JACK_FRAME_TIME` or `RFOFS_CLOCK_JACK_TRANSPORT`.
///
/// Returns 0 on success, -1 if `handle` is null, -2 if `mode` isn't one of
/// the known constants (the previous mode is left in place).
///
/// Caution: switching to a source reporting a *smaller* sample count than
/// the one currently active (e.g. away from frame-time, which only grows,
/// to a transport that's stopped or was just relocated) can silently stall
/// new FOF admission until the new source's value grows back past where
/// the server's scheduler had already reached. Switching to a
/// larger-valued source is always safe.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_set_clock_mode(handle: *mut ClientHandle, mode: u32) -> i32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return -1 };
    if handle.shm.block().set_clock_mode(mode) { 0 } else { -2 }
}

/// The engine's current absolute sample clock. Callers must submit
/// `start_sample` values at or beyond this (plus some future headroom to
/// absorb the bridging thread's poll latency) — `start_sample` is an
/// absolute sample count since the server started, not relative to the
/// client's connection time. Returns 0 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_next_block_sample(handle: *mut ClientHandle) -> u64 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return 0 };
    handle.shm.block().next_block_sample()
}

/// A continuously-advancing *estimate* of the server's current absolute
/// sample clock, extrapolated between [`rfofs_next_block_sample`]'s
/// block-quantized updates using wall-clock elapsed time — the same
/// technique JACK's own `jack_frame_time()` uses to interpolate between
/// `jack_last_frame_time()`'s exact-but-quantized updates.
///
/// [`rfofs_next_block_sample`] only changes once per server process block
/// (every `rfofs_block_size()` samples, i.e. roughly once per JACK period).
/// This function re-reads it on every call; whenever the value has moved
/// since the last call (in either direction — including backwards, if the
/// active clock source is relocated, e.g. via [`rfofs_set_clock_mode`]),
/// it re-anchors to that (sample, wall-clock-time) pair and returns the
/// sample exactly. Between anchor-refreshing calls, it instead
/// extrapolates forward from the last anchor by
/// `elapsed_wall_clock_time * rfofs_sample_rate()`, so repeated calls
/// within the same server block return a smoothly increasing value rather
/// than the same frozen one.
///
/// This is an estimate, not an exact reading — it drifts with real
/// scheduling jitter between calls, only ever re-syncing when the
/// underlying block boundary is next observed to move. It exists for
/// callers that want a smoother "now" than the raw block-quantized value,
/// e.g. for UI display or for shaving down the headroom added before
/// submitting a `start_sample` to [`rfofs_add_fof`]. For scheduling a
/// future onset, submitting relative to the exact
/// [`rfofs_next_block_sample`] plus explicit headroom remains the more
/// robust choice — this trades that exactness for smoothness.
///
/// The extrapolation anchor lives on `handle`, not shared across handles
/// or processes, so the first call after [`rfofs_connect`] always returns
/// [`rfofs_next_block_sample`]'s exact value with no extrapolation yet.
/// Returns 0 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_estimated_current_sample(handle: *mut ClientHandle) -> u64 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return 0 };
    let block_sample = handle.shm.block().next_block_sample();
    let sample_rate = handle.shm.block().sample_rate() as f64;
    let now = Instant::now();

    let mut anchor = handle.clock_anchor.lock().unwrap_or_else(|e| e.into_inner());
    let stale = !matches!(&*anchor, Some(a) if a.sample == block_sample);
    if stale {
        *anchor = Some(ClockAnchor { sample: block_sample, at: now });
        return block_sample;
    }
    let a = anchor.as_ref().unwrap();
    let elapsed_secs = now.duration_since(a.at).as_secs_f64();
    a.sample + (elapsed_secs * sample_rate) as u64
}

/// Release a handle obtained from [`rfofs_connect`]. `handle` must not be
/// used again after this call. A null `handle` is a no-op.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't already been passed to `rfofs_disconnect` (no double-free).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_disconnect(handle: *mut ClientHandle) {
    if handle.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(handle) });
}

/// Submit a new FOF onset. Field meanings match `rfofs::fof::FofParams`
/// exactly (see that type's doc comments): `id == 0` is fire-and-forget,
/// nonzero ids are individually killable via [`rfofs_kill`].
///
/// Returns 0 on success, -1 if `handle` is null, -2 if the shared request
/// ring is full (the caller is submitting faster than rfofs can drain it —
/// retry later).
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn rfofs_add_fof(
    handle: *mut ClientHandle,
    id: u64,
    start_sample: u64,
    f: f32,
    gliss: f32,
    phi: f32,
    amp: f32,
    alpha: f32,
    beta: f32,
    fade_level: f32,
    fade_dur: f32,
    azm: f32,
    elev: f32,
    distance: f32,
) -> i32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return -1 };
    let params = FofParams {
        id,
        start_sample,
        f,
        gliss,
        phi,
        amp,
        alpha,
        beta,
        fade_level,
        fade_dur,
        azm,
        elev,
        distance,
    };
    match handle.shm.block().try_push_fof(params) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// Request an early fade-out on a tracked (nonzero-id) FOF. No-op on the
/// engine side if `id` doesn't match any currently active FOF.
///
/// Returns 0 on success, -1 if `handle` is null, -2 if the shared kill ring
/// is full.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_kill(handle: *mut ClientHandle, id: u64, fade_dur: f32) -> i32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return -1 };
    match handle.shm.block().try_push_kill(FofKillRequest { id, fade_dur }) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// Whether the connected server was built with the `statistics` feature —
/// i.e. whether the counts read back by [`rfofs_get_stats`] are actually
/// being tracked. When this returns `false`, `rfofs_get_stats` still
/// succeeds but every field reads back as 0 regardless of real scheduling
/// activity. Returns `false` if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_stats_enabled(handle: *mut ClientHandle) -> bool {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return false };
    handle.shm.block().stats_enabled()
}

/// Read a live snapshot of the queue stats into `*out`.
///
/// Returns 0 on success, -1 if `handle` or `out` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`]. `out` must be null
/// or a valid, properly aligned pointer, writable for a whole `RfofsStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_get_stats(handle: *mut ClientHandle, out: *mut RfofsStats) -> i32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return -1 };
    if out.is_null() {
        return -1;
    }
    let stats = &handle.shm.block().stats;
    let mut slot_offset_histogram = [0u64; RFOFS_MAX_SLOTS];
    for (dst, src) in slot_offset_histogram.iter_mut().zip(stats.slot_offset_histogram.iter()) {
        *dst = src.load(std::sync::atomic::Ordering::Relaxed);
    }
    let snapshot = RfofsStats {
        too_late: stats.too_late.load(std::sync::atomic::Ordering::Relaxed),
        too_early: stats.too_early.load(std::sync::atomic::Ordering::Relaxed),
        slot_full: stats.slot_full.load(std::sync::atomic::Ordering::Relaxed),
        queue_size: stats.queue_size.load(std::sync::atomic::Ordering::Relaxed),
        add_fof_calls: stats.add_fof_calls.load(std::sync::atomic::Ordering::Relaxed),
        n_slots: handle.shm.block().n_slots() as u64,
        slot_offset_histogram,
        max_slot_occupancy: stats.max_slot_occupancy.load(std::sync::atomic::Ordering::Relaxed),
    };
    unsafe { out.write(snapshot) };
    0
}

/// Zero every counter read back by [`rfofs_get_stats`] — including
/// `add_fof_calls`, which (unlike the others) this client's own past calls
/// to [`rfofs_add_fof`] contributed to directly. Lets a caller start a fresh
/// measurement window without disconnecting/reconnecting.
///
/// Returns 0 on success, -1 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`rfofs_connect`]
/// that hasn't yet been passed to [`rfofs_disconnect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_reset_stats(handle: *mut ClientHandle) -> i32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return -1 };
    handle.shm.block().reset_stats();
    0
}
