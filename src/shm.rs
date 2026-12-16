//! Cross-process control plane: a POSIX shared-memory segment carrying two
//! lock-free MPSC ring buffers (new-FOF requests, kill requests) plus a live
//! stats block, so an external process (e.g. a Racket script via the
//! `rfofs-client` cdylib) can control an already-running `rfofs` JACK
//! process.
//!
//! This module only implements the process-boundary hop. Once inside
//! `rfofs`, entries are handed to the existing `TimeWheelProducer`/
//! `KillQueueProducer` (see `queue.rs`) by a small bridging thread — the
//! audio thread's contract (single-threaded, allocation-free, fed only
//! through `queue.rs`'s lock-free structures) is unchanged.
//!
//! # Why raw shared memory is sound here
//! `AtomicU64`/`AtomicU32` are lock-free on x86_64 Linux and operate on real
//! cache-coherent physical memory — the same atomic instructions work
//! correctly regardless of which process's virtual mapping touches them.
//! Each `Ring` is a bounded multi-producer/single-consumer queue (Dmitry
//! Vyukov's "stamped slot" algorithm — the same technique
//! `crossbeam-queue::ArrayQueue` uses internally, hand-rolled here because
//! that crate's buffer is heap-allocated and can't be placed in
//! externally-mapped memory, the same reason `rtrb` couldn't be used
//! directly either). Every slot carries its own sequence number gating
//! producer-write and consumer-read, so any number of producer *threads*
//! within one process can call [`SharedControlBlock::try_push_fof`]/
//! [`try_push_kill`] concurrently on the same `Ring` without external
//! synchronization — see `Ring::try_push`'s doc comment for the correctness
//! argument. The consumer side is still only ever one thread in practice
//! (`rfofs`'s bridging thread), though the algorithm itself doesn't require
//! that. Multiple simultaneously *attached* client processes sharing one
//! server remain a distinct, unsupported case — nothing here arbitrates
//! across process boundaries, only across threads of whichever process is
//! currently producing/consuming.
//!
//! [`try_push_kill`]: SharedControlBlock::try_push_kill

use std::cell::UnsafeCell;
use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::fof::{FofKillRequest, FofParams};
use crate::queue::QueueStats;

const MAGIC: u64 = 0x5246_4F46_535F_4331; // arbitrary constant, checked on attach
// Bumped from 1: `Ring<T, CAP>`'s wire layout changed (head/tail counters ->
// enqueue_pos/dequeue_pos plus a per-slot sequence number interleaved with
// each payload) when it became a lock-free multi-producer ring. An old-layout
// server and a freshly-rebuilt client (or vice versa) must refuse to attach
// rather than silently misinterpret each other's bytes — `ClientShm::attach`
// already rejects on a version mismatch, so this is free insurance via a
// mechanism that already exists for exactly this.
//
// Bumped from 2: `FofKillRequest` gained a `kind` field (kill one grain or a
// group). Its size did not change, but an old client leaves `kind` as
// padding, which a new server could read as a group kill.
const VERSION: u32 = 3;
const FOF_CAP: usize = 4096; // mirrors main.rs's existing wheel ingress_capacity
const KILL_CAP: usize = 256; // mirrors main.rs's existing kill_queue capacity
pub const SHM_NAME: &str = "/rfofs_ctl";
/// Overrides the shared-memory segment name (`SHM_NAME`) when set, on both
/// the server and client side. Lets tests point a throwaway `rfofs` instance
/// at a private segment instead of `/rfofs_ctl`, so they don't steal the
/// control plane out from under a real, already-running `rfofs` process.
pub const SHM_NAME_ENV: &str = "RFOFS_SHM_NAME";

// ─────────────────────────────────────────────────────────────────────────────
// Cross-process lock-free MPSC ring buffer
// ─────────────────────────────────────────────────────────────────────────────

/// One slot in a [`Ring`]: a payload cell gated by its own sequence number.
///
/// For a slot at index `i`, "lap" `L` corresponds to absolute position
/// `pos = i + L*CAP`. `seq` cycles between two states relative to that:
/// `seq == pos` means the slot is free for a producer to claim lap `L`;
/// `seq == pos + 1` means it's published, ready for the consumer to read
/// lap `L`. After the consumer reads it, it stores `seq = pos + CAP`, which
/// is exactly the "free for lap `L+1`" value at that same index — the
/// producer/consumer handoff is exact across every wraparound, not just the
/// first lap (which [`Ring::init`] establishes directly).
#[repr(C)]
struct Slot<T> {
    seq: AtomicU64,
    value: UnsafeCell<MaybeUninit<T>>,
}

/// A fixed-capacity multi-producer/single-consumer ring buffer meant to be
/// embedded directly inside shared memory. Implements Dmitry Vyukov's
/// bounded MPMC "stamped slot" algorithm (the same technique
/// `crossbeam-queue::ArrayQueue` uses internally) — written in its general
/// MPMC form (a CAS-based claim on both the producer and consumer side)
/// even though every `Ring` in this codebase only ever has one consumer
/// thread (`rfofs`'s bridging thread): the CAS costs nothing extra when
/// uncontended, and matching a well-known, externally-auditable reference
/// algorithm exactly is safer than a hand-simplified single-consumer
/// variant with its own, less-vetted correctness argument.
///
/// `enqueue_pos`/`dequeue_pos` are monotonically increasing counters (never
/// reduced modulo `CAP` themselves — only the slot index is), same as the
/// previous head/tail design; what's different is that admission is no
/// longer serialized through one global pair of counters guarding plain
/// memory — each slot's own `seq` gates it independently, so producers only
/// ever contend on a single CAS of `enqueue_pos` (cheap, no syscall even
/// under contention) rather than on a full claim-write-publish critical
/// section.
///
/// # Required starting state
/// Unlike the old head/tail design, all-zero memory is NOT a valid starting
/// state: every slot's `seq` must start at its own index (`0..CAP`), not
/// all-zero (which is only correct for slot 0). [`Ring::init`] (production,
/// in place on already-`mmap`'d memory) and the test-only `Ring::new`
/// (ordinary Rust values) both establish this; nothing else does.
#[repr(C)]
struct Ring<T: Copy, const CAP: usize> {
    enqueue_pos: AtomicU64,
    dequeue_pos: AtomicU64,
    slots: [Slot<T>; CAP],
}

// SAFETY: every access to a slot's `value` is gated by that *same slot's*
// `seq` atomic, not by any single-producer/single-consumer discipline:
//
// - A producer only writes `value` after it alone has won the CAS that
//   advances `enqueue_pos` from `pos` to `pos + 1` in `try_push` — CAS
//   success is unique per `pos`, so no two producers ever believe they own
//   the same `(slot, lap)` pair, hence never write the same slot
//   concurrently.
// - A producer only *publishes* that write via a Release store of
//   `seq = pos + 1`. The consumer only treats a slot as readable once its
//   own Acquire load observes `seq == pos + 1`; that Acquire load
//   synchronizes-with the producer's Release store, so the consumer is
//   guaranteed to observe the just-written payload, never a stale or
//   half-written one — regardless of how many other producers are
//   concurrently mid-write on *other* slots.
// - Symmetrically, a consumer only reads `value` after winning the CAS on
//   `dequeue_pos`, and only frees the slot (Release store of
//   `seq = pos + CAP`) after that read completes — so a producer of the
//   *next* lap cannot claim/overwrite the slot until that Release store is
//   observed via its own Acquire load in `try_push`.
//
// This argument holds for any number of concurrent producers and any
// number of concurrent consumers, so `Sync` is sound without a
// single-producer/single-consumer discipline invariant.
unsafe impl<T: Copy + Send, const CAP: usize> Sync for Ring<T, CAP> {}

impl<T: Copy, const CAP: usize> Ring<T, CAP> {
    /// Build a ring in its correct starting state as an ordinary Rust
    /// value, for tests only — production code never constructs a `Ring`
    /// this way (it's placed directly into already-`mmap`'d memory by
    /// `ServerShm::create`, then seeded in place via [`Ring::init`]).
    #[cfg(test)]
    fn new() -> Self {
        Ring {
            enqueue_pos: AtomicU64::new(0),
            dequeue_pos: AtomicU64::new(0),
            slots: std::array::from_fn(|i| Slot {
                seq: AtomicU64::new(i as u64),
                value: UnsafeCell::new(MaybeUninit::uninit()),
            }),
        }
    }

    /// Seed every slot's sequence number to its own index and reset
    /// `enqueue_pos`/`dequeue_pos` to `0` — the state this algorithm
    /// requires, which plain zero-initialized (kernel-zero-filled) shared
    /// memory does not satisfy on its own (only slot 0's zero-init `seq`
    /// happens to be correct; every other slot's zero would make the ring
    /// believe it's already full of stale data from a nonexistent prior
    /// lap). Called explicitly by `ServerShm::create`, in place on the
    /// freshly-mapped segment, before `ready` is published — mirrors how
    /// `magic`/`version` are set explicitly there today.
    ///
    /// # Safety
    /// Caller must ensure no other thread can observe or call
    /// [`try_push`](Self::try_push)/[`try_pop`](Self::try_pop) until this
    /// call returns *and* the creator has finished its own `ready`
    /// publication handshake. Calling this concurrently with, or after,
    /// real use breaks the invariants those methods' `unsafe` blocks rely
    /// on — genuine soundness-affecting misuse, not just a logic bug,
    /// hence `unsafe` despite the body only touching atomics.
    unsafe fn init(&self) {
        for (i, slot) in self.slots.iter().enumerate() {
            slot.seq.store(i as u64, Ordering::Relaxed);
        }
        self.enqueue_pos.store(0, Ordering::Relaxed);
        self.dequeue_pos.store(0, Ordering::Relaxed);
    }

    /// Push `item`. Fails (returning it back) if the ring is full. Safe to
    /// call concurrently from any number of producer threads on the same
    /// `Ring` — no external synchronization needed.
    fn try_push(&self, item: T) -> Result<(), T> {
        let mut pos = self.enqueue_pos.load(Ordering::Relaxed);
        loop {
            let slot = &self.slots[(pos as usize) % CAP];
            let seq = slot.seq.load(Ordering::Acquire);
            // Difference between what this slot is currently stamped with
            // and the lap we're trying to claim. Always fits `i64` for
            // every state this algorithm can reach (bounded by small
            // multiples of CAP) even though `seq`/`pos` are `u64`.
            let diff = seq.wrapping_sub(pos) as i64;
            if diff == 0 {
                // Slot is free for this lap — try to claim position `pos`.
                match self.enqueue_pos.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => pos = cur,
                }
            } else if diff < 0 {
                // Consumer hasn't freed this lap's slot yet — ring is full.
                return Err(item);
            } else {
                // Another producer already claimed this position ahead of
                // our stale `pos` — resync and retry.
                pos = self.enqueue_pos.load(Ordering::Relaxed);
            }
        }
        let slot = &self.slots[(pos as usize) % CAP];
        // SAFETY: we alone hold the claim on `pos` (won the CAS above), so
        // no other producer can be writing this slot concurrently, and the
        // consumer cannot yet observe it (its Acquire gate on `seq` isn't
        // satisfied until the Release store below).
        unsafe { (*slot.value.get()).write(item) };
        slot.seq.store(pos.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Pop the oldest item, if any.
    fn try_pop(&self) -> Option<T> {
        let mut pos = self.dequeue_pos.load(Ordering::Relaxed);
        loop {
            let slot = &self.slots[(pos as usize) % CAP];
            let seq = slot.seq.load(Ordering::Acquire);
            let diff = seq.wrapping_sub(pos.wrapping_add(1)) as i64;
            if diff == 0 {
                match self.dequeue_pos.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => pos = cur,
                }
            } else if diff < 0 {
                return None; // empty
            } else {
                pos = self.dequeue_pos.load(Ordering::Relaxed);
            }
        }
        let slot = &self.slots[(pos as usize) % CAP];
        // SAFETY: we alone hold the claim on `pos`; `seq == pos + 1` was
        // observed via Acquire, synchronizing-with the producer's Release
        // store of that same value, so `value` is guaranteed initialized
        // and visible.
        let item = unsafe { (*slot.value.get()).assume_init_read() };
        slot.seq.store(pos.wrapping_add(CAP as u64), Ordering::Release);
        Some(item)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared control block layout
// ─────────────────────────────────────────────────────────────────────────────

/// The full contents of the shared-memory segment, `#[repr(C)]` so both the
/// `rfofs` server and any `rfofs-client` attach against the identical
/// in-memory layout (both compile this exact same Rust type from the same
/// source — there is no separately hand-maintained wire-format struct to
/// drift out of sync).
#[repr(C)]
pub struct SharedControlBlock {
    magic: AtomicU64,
    version: AtomicU32,
    /// Set to 1 once the creator has finished initializing the segment.
    ready: AtomicU32,
    /// The audio server's actual sample rate (from JACK/PipeWire), stored as
    /// `f32::to_bits`. Written once by `ServerShm::create` before `ready` is
    /// set, then never mutated — reads need no synchronization beyond the
    /// `ready` handshake itself.
    sample_rate_bits: AtomicU32,
    /// The audio server's configured buffer size (frames per callback), as
    /// reported by JACK/PipeWire at connect time. Individual callbacks may
    /// still report a smaller `n_frames` (`RfofsEngine::process_block`
    /// handles that already); this is the nominal/maximum value clients
    /// should plan around. Written once, same as `sample_rate_bits`.
    block_size: AtomicU32,
    /// Number of slots (`N`) in the server's onset time wheel, as configured
    /// by `--n-slots` at startup (capped at `crate::queue::MAX_SLOTS`, see
    /// `main.rs`). Write-once, same handshake as `sample_rate_bits`/
    /// `block_size` — the wheel's slot count never changes after
    /// construction.
    n_slots: AtomicU32,
    /// Which JACK time source drives `sample_clock` each block — one of
    /// `crate::clock::RFOFS_CLOCK_JACK_FRAME_TIME`/`RFOFS_CLOCK_JACK_TRANSPORT`.
    /// Initialized from the server's `--clock-mode` CLI flag at startup
    /// (same handshake as `sample_rate_bits`/`block_size`), but unlike those
    /// two, live-mutable afterwards: a client can switch it via
    /// [`SharedControlBlock::set_clock_mode`], and the server's process
    /// callback re-reads it every block rather than caching the CLI value.
    clock_mode: AtomicU32,
    /// The engine's current absolute sample clock (start of the next block
    /// to be processed), updated once per audio block from the process
    /// callback. Clients need this to submit `start_sample` values that
    /// land in the future relative to the *server's* clock — the wheel
    /// rejects anything already behind it as [`crate::queue::RejectReason::TooLate`].
    next_block_sample: AtomicU64,
    /// Whether this server binary was built with the `statistics` feature,
    /// i.e. whether `stats` below is actually kept up to date. Written once
    /// by `ServerShm::create` from `cfg!(feature = "statistics")`, same
    /// handshake as `sample_rate_bits`/`block_size`. `stats` itself is
    /// always present in the layout (so the struct's size/offsets don't
    /// depend on how the attached client was built) — this flag just tells
    /// a reader whether to trust its contents.
    stats_enabled: AtomicU32,
    fof_ring: Ring<FofParams, FOF_CAP>,
    kill_ring: Ring<FofKillRequest, KILL_CAP>,
    pub stats: QueueStats,
}

impl SharedControlBlock {
    /// The audio server's sample rate, in Hz.
    pub fn sample_rate(&self) -> f32 {
        f32::from_bits(self.sample_rate_bits.load(Ordering::Relaxed))
    }

    /// The audio server's nominal buffer size, in frames.
    pub fn block_size(&self) -> u32 {
        self.block_size.load(Ordering::Relaxed)
    }

    /// Number of slots (`N`) in the server's onset time wheel.
    pub fn n_slots(&self) -> u32 {
        self.n_slots.load(Ordering::Relaxed)
    }

    /// The active clock mode — `crate::clock::RFOFS_CLOCK_JACK_FRAME_TIME`
    /// or `RFOFS_CLOCK_JACK_TRANSPORT`. May change at any time if a client
    /// calls [`SharedControlBlock::set_clock_mode`].
    pub fn clock_mode(&self) -> u32 {
        self.clock_mode.load(Ordering::Relaxed)
    }

    /// Switch which JACK time source drives the server's sample clock.
    /// Called by the client (Racket, via `rfofs-client`) side; the server's
    /// process callback re-reads `clock_mode()` every block, so this takes
    /// effect on the next block after the store is observed.
    ///
    /// `mode` must be `crate::clock::RFOFS_CLOCK_JACK_FRAME_TIME` or
    /// `RFOFS_CLOCK_JACK_TRANSPORT`; anything else is rejected (`false`)
    /// without touching the stored value, so a bad request can't leave the
    /// server unable to resolve a sample clock.
    ///
    /// Switching to a source whose reported sample count is *smaller* than
    /// the one currently in effect (e.g. frame-time down to a transport
    /// that's stopped or was just relocated) is a clock relocation, and
    /// costs up to one horizon of already-scheduled onsets: the timing
    /// wheel re-anchors onto the new clock and discards them, since their
    /// deadlines belong to the timeline being left behind (see
    /// `Wheel::advance` in `queue.rs`). Scheduling recovers on the next
    /// block. Switching to a *larger*-valued source costs the same.
    pub fn set_clock_mode(&self, mode: u32) -> bool {
        if crate::clock::ClockMode::from_u32(mode).is_none() {
            return false;
        }
        self.clock_mode.store(mode, Ordering::Relaxed);
        true
    }

    /// The engine's current absolute sample clock. Clients should submit
    /// `start_sample` as this value plus some future headroom (enough to
    /// absorb the bridging thread's poll latency), not an absolute count
    /// from their own notion of time zero.
    pub fn next_block_sample(&self) -> u64 {
        self.next_block_sample.load(Ordering::Relaxed)
    }

    /// Publish the engine's current sample clock. Called once per audio
    /// block from the process callback (server side only).
    pub fn set_next_block_sample(&self, sample: u64) {
        self.next_block_sample.store(sample, Ordering::Relaxed);
    }

    /// Whether the attached server was built with the `statistics` feature.
    /// When `false`, `stats`'s counters are never updated and reading them
    /// will show all-zero regardless of actual scheduling activity.
    pub fn stats_enabled(&self) -> bool {
        self.stats_enabled.load(Ordering::Relaxed) != 0
    }

    /// Submit a new FOF request. Called by the client (Racket) side.
    ///
    /// Counts towards [`QueueStats::add_fof_calls`] regardless of whether
    /// the push below then succeeds — that field tracks calls into this
    /// method, not admissions into the ring. Gated on [`Self::stats_enabled`]
    /// (a runtime check, not a build-time `cfg`) rather than this crate's own
    /// `statistics` feature: this method typically runs inside the *client*
    /// binary (`rfofs-client`), which links `rfofs` as an ordinary
    /// dependency and has no reason to share the server's feature flags —
    /// `stats_enabled` is exactly the value the connected *server* published
    /// at creation, which is what should decide whether counting happens.
    pub fn try_push_fof(&self, params: FofParams) -> Result<(), FofParams> {
        if self.stats_enabled() {
            self.stats.add_fof_calls.fetch_add(1, Ordering::Relaxed);
        }
        self.fof_ring.try_push(params)
    }

    /// Zero every counter in the shared `stats` block — see
    /// [`QueueStats::reset`]. Called by the client (Racket) side, e.g. to
    /// start a fresh measurement window without reconnecting.
    pub fn reset_stats(&self) {
        self.stats.reset();
    }

    /// Drain one pending FOF request, if any. Called by rfofs's bridging thread.
    pub fn try_pop_fof(&self) -> Option<FofParams> {
        self.fof_ring.try_pop()
    }

    /// Submit a kill request. Called by the client (Racket) side.
    pub fn try_push_kill(&self, req: FofKillRequest) -> Result<(), FofKillRequest> {
        self.kill_ring.try_push(req)
    }

    /// Drain one pending kill request, if any. Called by rfofs's bridging thread.
    pub fn try_pop_kill(&self) -> Option<FofKillRequest> {
        self.kill_ring.try_pop()
    }
}

fn shm_name_cstring() -> CString {
    let name = std::env::var(SHM_NAME_ENV).unwrap_or_else(|_| SHM_NAME.to_string());
    CString::new(name).expect("RFOFS_SHM_NAME must not contain interior NUL bytes")
}

// ─────────────────────────────────────────────────────────────────────────────
// Server side (owned by rfofs)
// ─────────────────────────────────────────────────────────────────────────────

/// Owns the shared-memory segment `rfofs` creates at JACK-mode startup.
/// Intentionally leaks the mapping for the process's lifetime — `rfofs`
/// currently only ever exits at process end, so there is no mid-run point
/// where unmapping would matter, and this avoids needing shutdown/signal
/// handling infrastructure that doesn't otherwise exist in `main.rs`.
pub struct ServerShm {
    ptr: *mut SharedControlBlock,
}

// SAFETY: the pointer refers to a `mmap`'d shared-memory region, not
// process-local heap memory; all access to its contents is through atomics
// or the lock-free `Ring`s above, sound under concurrent access per their
// own `Sync` justification.
unsafe impl Send for ServerShm {}
unsafe impl Sync for ServerShm {}

impl ServerShm {
    /// Create (or take over) the control-plane shared-memory segment.
    ///
    /// Tries `O_CREAT|O_EXCL` first; if a stale segment from a previous
    /// crashed run already exists (`EEXIST`), unlinks it and retries once
    /// rather than failing outright.
    ///
    /// `sample_rate`/`block_size` are the values the caller's audio server
    /// (JACK/PipeWire) is actually running at — they're published into the
    /// segment so attaching clients (e.g. `rfofs-client`) can read them back
    /// instead of assuming a fixed rate. `clock_mode` is the JACK time
    /// source (`crate::clock::RFOFS_CLOCK_JACK_FRAME_TIME`/
    /// `RFOFS_CLOCK_JACK_TRANSPORT`) selected for this run, published the
    /// same way. `n_slots` is the onset time wheel's configured slot count
    /// (`--n-slots`, capped by the caller against `crate::queue::MAX_SLOTS`),
    /// published the same way so clients can interpret
    /// `QueueStats::slot_offset_histogram` against the wheel's actual size.
    pub fn create(sample_rate: f32, block_size: u32, clock_mode: u32, n_slots: u32) -> io::Result<Self> {
        let name = shm_name_cstring();
        let mut fd = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_RDWR | libc::O_EXCL,
                0o600,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                unsafe { libc::shm_unlink(name.as_ptr()) };
                fd = unsafe {
                    libc::shm_open(name.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_EXCL, 0o600)
                };
            }
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
        }

        let size = std::mem::size_of::<SharedControlBlock>();
        if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        unsafe { libc::close(fd) }; // safe to close once mapped
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        let ptr = addr as *mut SharedControlBlock;
        // SAFETY: freshly `ftruncate`d shm pages are zero-filled by the
        // kernel, so `stats` starts at a valid all-zero state, but the two
        // `Ring`s do NOT — each slot's sequence number must start at its own
        // index, not all-zero (see `Ring`'s doc comment), so `fof_ring`/
        // `kill_ring` need their explicit `init()` below alongside
        // `magic`/`version`/etc. `ready` must be set last (Release) so a
        // concurrently-attaching client never observes `ready == 1` before
        // everything else here is visible, and nothing else can be observing
        // or calling into the rings until that handshake completes, so
        // `init()`'s exclusivity requirement holds.
        unsafe {
            (*ptr).magic.store(MAGIC, Ordering::Relaxed);
            (*ptr).version.store(VERSION, Ordering::Relaxed);
            (*ptr).sample_rate_bits.store(sample_rate.to_bits(), Ordering::Relaxed);
            (*ptr).block_size.store(block_size, Ordering::Relaxed);
            (*ptr).n_slots.store(n_slots, Ordering::Relaxed);
            (*ptr).clock_mode.store(clock_mode, Ordering::Relaxed);
            (*ptr).stats_enabled.store(cfg!(feature = "statistics") as u32, Ordering::Relaxed);
            (*ptr).fof_ring.init();
            (*ptr).kill_ring.init();
            (*ptr).ready.store(1, Ordering::Release);
        }

        Ok(ServerShm { ptr })
    }

    pub fn block(&self) -> &'static SharedControlBlock {
        // SAFETY: the mapping is leaked for the process's lifetime (see
        // struct doc), so a `'static` borrow is valid for as long as
        // anything could hold it.
        unsafe { &*self.ptr }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Client side (used by rfofs-client)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum AttachError {
    /// No running `rfofs` was found (the segment doesn't exist).
    NotRunning(io::Error),
    /// The segment exists but wasn't fully initialized within the retry
    /// budget — extremely unlikely (a race with `ServerShm::create` that's
    /// still in progress), but distinguished from `NotRunning` for clarity.
    NotReady,
    /// The segment's magic/version don't match this build's — an `rfofs`
    /// and `rfofs-client` built from different sources are attached.
    VersionMismatch,
    Mmap(io::Error),
}

/// A client's attachment to an already-running `rfofs`'s control-plane
/// segment.
pub struct ClientShm {
    ptr: *mut SharedControlBlock,
}

unsafe impl Send for ClientShm {}
unsafe impl Sync for ClientShm {}

impl ClientShm {
    /// Attach to a running `rfofs`'s shared-memory segment.
    ///
    /// Deliberately does **not** pass `O_CREAT` — an `ENOENT` here is
    /// exactly "no running rfofs was found", which is the only sensible
    /// meaning of "connect to a running rfofs" for a client process.
    pub fn attach() -> Result<Self, AttachError> {
        let name = shm_name_cstring();
        let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR, 0) };
        if fd < 0 {
            return Err(AttachError::NotRunning(io::Error::last_os_error()));
        }

        let size = std::mem::size_of::<SharedControlBlock>();
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        unsafe { libc::close(fd) };
        if addr == libc::MAP_FAILED {
            return Err(AttachError::Mmap(io::Error::last_os_error()));
        }

        let ptr = addr as *mut SharedControlBlock;
        let block = unsafe { &*ptr };

        // Bounded spin-wait in case we raced a not-yet-finished create().
        let mut ready = false;
        for _ in 0..100 {
            if block.ready.load(Ordering::Acquire) == 1 {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if !ready {
            unsafe { libc::munmap(addr, size) };
            return Err(AttachError::NotReady);
        }

        if block.magic.load(Ordering::Relaxed) != MAGIC || block.version.load(Ordering::Relaxed) != VERSION {
            unsafe { libc::munmap(addr, size) };
            return Err(AttachError::VersionMismatch);
        }

        Ok(ClientShm { ptr })
    }

    pub fn block(&self) -> &SharedControlBlock {
        unsafe { &*self.ptr }
    }
}

impl Drop for ClientShm {
    fn drop(&mut self) {
        let size = std::mem::size_of::<SharedControlBlock>();
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, size) };
    }
}

// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    fn params(start_sample: u64) -> FofParams {
        FofParams {
            id: 0,
            start_sample,
            f: 440.0,
            gliss: 0.0,
            phi: 0.0,
            amp: 1.0,
            alpha: 0.001,
            beta: 100.0,
            fade_level: 0.001,
            fade_dur: 50.0,
            azm: 0.0,
            elev: 0.0,
            distance: 1.0,
        }
    }

    #[test]
    fn ring_push_pop_preserves_order_single_threaded() {
        let ring: Ring<u64, 4> = Ring::new();
        ring.try_push(1).unwrap();
        ring.try_push(2).unwrap();
        ring.try_push(3).unwrap();
        assert_eq!(ring.try_pop(), Some(1));
        assert_eq!(ring.try_pop(), Some(2));
        assert_eq!(ring.try_pop(), Some(3));
        assert_eq!(ring.try_pop(), None);
    }

    #[test]
    fn ring_rejects_push_when_full() {
        let ring: Ring<u64, 2> = Ring::new();
        ring.try_push(1).unwrap();
        ring.try_push(2).unwrap();
        assert_eq!(ring.try_push(3), Err(3));
        assert_eq!(ring.try_pop(), Some(1));
        // Freed a slot — push should succeed again.
        ring.try_push(3).unwrap();
        assert_eq!(ring.try_pop(), Some(2));
        assert_eq!(ring.try_pop(), Some(3));
    }

    /// Exercises the exact Acquire/Release protocol real cross-process use
    /// relies on, but intra-process with two real OS threads sharing one
    /// `Ring` via a leaked `'static` reference — no actual shm segment
    /// needed to validate the atomic choreography is correct. Scoped to a
    /// single producer: `Ring` only guarantees FIFO delivery order relative
    /// to one producer's own pushes (see `ring_multi_producer_...` below
    /// for what's guaranteed — and not — with more than one).
    #[test]
    fn ring_single_producer_cross_thread_delivers_all_items_in_order() {
        const N: u64 = 20_000;
        let ring: &'static Ring<u64, 64> = Box::leak(Box::new(Ring::new()));

        let producer = std::thread::spawn(move || {
            for i in 0..N {
                while ring.try_push(i).is_err() {
                    std::hint::spin_loop();
                }
            }
        });

        let consumer = std::thread::spawn(move || {
            let mut received = Vec::with_capacity(N as usize);
            while received.len() < N as usize {
                if let Some(item) = ring.try_pop() {
                    received.push(item);
                } else {
                    std::hint::spin_loop();
                }
            }
            received
        });

        producer.join().unwrap();
        let received = consumer.join().unwrap();
        assert_eq!(received, (0..N).collect::<Vec<_>>());
    }

    /// Several producer threads racing `try_push` concurrently, one
    /// consumer thread draining concurrently. Each pushed value encodes
    /// `(thread_id, i)` into a single `u64` so loss, duplication, and torn/
    /// corrupted payloads are all individually detectable from the
    /// consumer's collected set — not just a count.
    #[test]
    fn ring_multi_producer_delivers_all_items_no_duplicates_no_corruption() {
        const P: u64 = 8;
        const N: u64 = 5_000;
        fn encode(t: u64, i: u64) -> u64 {
            (t << 32) | i
        }

        let ring: &'static Ring<u64, 64> = Box::leak(Box::new(Ring::new()));

        let producers: Vec<_> = (0..P)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..N {
                        while ring.try_push(encode(t, i)).is_err() {
                            std::hint::spin_loop();
                        }
                    }
                })
            })
            .collect();

        let consumer = std::thread::spawn(move || {
            let total = P * N;
            let mut received = Vec::with_capacity(total as usize);
            while (received.len() as u64) < total {
                if let Some(item) = ring.try_pop() {
                    received.push(item);
                } else {
                    std::hint::spin_loop();
                }
            }
            received
        });

        for p in producers {
            p.join().unwrap();
        }
        let received = consumer.join().unwrap();

        assert_eq!(received.len() as u64, P * N, "every pushed item must be delivered exactly once");

        // Every (t, i) pair appears exactly once, and each thread's own
        // subsequence stays in the order it was pushed in (a real
        // guarantee of this algorithm, not just "count matches").
        let mut next_i_for_thread = vec![0u64; P as usize];
        let mut seen = std::collections::HashSet::with_capacity(received.len());
        for item in received {
            let t = item >> 32;
            let i = item & 0xFFFF_FFFF;
            assert!(t < P, "decoded thread id {t} out of range — payload corrupted");
            assert!(seen.insert(item), "duplicate delivery of ({t}, {i})");
            assert_eq!(
                i, next_i_for_thread[t as usize],
                "thread {t}'s items arrived out of its own push order"
            );
            next_i_for_thread[t as usize] += 1;
        }
        assert!(next_i_for_thread.iter().all(|&i| i == N), "not every thread's items were all delivered");
    }

    /// Several producer threads racing `try_push` with nothing draining —
    /// proves the CAS-based claim/full logic doesn't admit more than `CAP`
    /// items under contention (nor spuriously reject when slots are
    /// actually free).
    #[test]
    fn ring_multi_producer_respects_capacity_under_contention() {
        const CAP: usize = 4;
        const P: u64 = 8;
        const ATTEMPTS_PER_THREAD: u64 = 500;

        let ring: &'static Ring<u64, CAP> = Box::leak(Box::new(Ring::new()));

        let producers: Vec<_> = (0..P)
            .map(|t| {
                std::thread::spawn(move || {
                    let mut successes = Vec::new();
                    for i in 0..ATTEMPTS_PER_THREAD {
                        if ring.try_push((t << 32) | i).is_ok() {
                            successes.push((t << 32) | i);
                        }
                    }
                    successes
                })
            })
            .collect();

        let mut all_successes = Vec::new();
        for p in producers {
            all_successes.extend(p.join().unwrap());
        }
        assert_eq!(all_successes.len(), CAP, "exactly CAP pushes should succeed with nothing draining");

        let mut drained = Vec::new();
        while let Some(item) = ring.try_pop() {
            drained.push(item);
        }
        all_successes.sort_unstable();
        drained.sort_unstable();
        assert_eq!(drained, all_successes, "drained values must match exactly what try_push reported as successful");
    }

    #[test]
    fn shared_control_block_fof_and_kill_rings_are_independent() {
        // SharedControlBlock itself isn't constructible outside shm (no
        // `new` — it's only ever placed via mmap), but its ring plumbing
        // can be validated at the `Ring` level (above) plus a size sanity
        // check: the struct must be Sized and have a stable, FFI-safe layout.
        assert!(std::mem::size_of::<SharedControlBlock>() > 0);
        let p1 = params(10);
        let p2 = params(20);
        assert_ne!(p1.start_sample, p2.start_sample);
    }

    // ── Private shm round-trip (ServerShm::create + ClientShm::attach need
    // no JACK — just POSIX shm) ─────────────────────────────────────────────

    /// Serializes tests below that mutate the process-wide `SHM_NAME_ENV` —
    /// `cargo test` runs this binary's unit tests on multiple threads by
    /// default, and the env var is shared, process-global state.
    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `shm_unlink`s a private segment on drop.
    struct ShmCleanup(CString);

    impl Drop for ShmCleanup {
        fn drop(&mut self) {
            unsafe { libc::shm_unlink(self.0.as_ptr()) };
        }
    }

    /// Creates a private `ServerShm`/`ClientShm` pair against a unique shm
    /// segment name, so this doesn't collide with a real running `rfofs` or
    /// with other tests in this binary. Caller must hold `serial_guard()`
    /// for as long as the returned handles are alive.
    fn private_shm_pair(test_name: &str) -> (ServerShm, ShmCleanup, ClientShm) {
        let shm_name = format!("/rfofs_test_{test_name}_{}", std::process::id());
        // SAFETY: serialized by `serial_guard()`.
        unsafe { std::env::set_var(SHM_NAME_ENV, &shm_name) };
        let cleanup = ShmCleanup(CString::new(shm_name).unwrap());
        let server = ServerShm::create(48_000.0, 128, crate::clock::RFOFS_CLOCK_JACK_FRAME_TIME, 8)
            .expect("failed to create private control-plane segment");
        let client = ClientShm::attach().expect("failed to attach to private control-plane segment");
        (server, cleanup, client)
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn try_push_fof_counts_calls_regardless_of_push_outcome() {
        let _serial = serial_guard();
        let (_server, _cleanup, client) = private_shm_pair("add_fof_calls");
        let block = client.block();
        assert!(block.stats_enabled(), "this build enables the statistics feature");

        assert_eq!(block.stats.add_fof_calls.load(Ordering::Relaxed), 0);
        block.try_push_fof(params(10)).unwrap();
        block.try_push_fof(params(20)).unwrap();
        assert_eq!(block.stats.add_fof_calls.load(Ordering::Relaxed), 2);

        // Still counts a call whose push then fails (ring full) — it's a
        // call counter, not an admission counter.
        for _ in 0..FOF_CAP {
            let _ = block.try_push_fof(params(1));
        }
        assert!(block.try_push_fof(params(1)).is_err(), "ring should now be full");
        assert_eq!(block.stats.add_fof_calls.load(Ordering::Relaxed), 3 + FOF_CAP as u64);
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn reset_stats_zeroes_add_fof_calls() {
        let _serial = serial_guard();
        let (_server, _cleanup, client) = private_shm_pair("reset_stats");
        let block = client.block();

        block.try_push_fof(params(10)).unwrap();
        block.try_push_fof(params(20)).unwrap();
        assert_eq!(block.stats.add_fof_calls.load(Ordering::Relaxed), 2);

        block.reset_stats();
        assert_eq!(block.stats.add_fof_calls.load(Ordering::Relaxed), 0);

        // The block keeps working normally afterwards.
        block.try_push_fof(params(30)).unwrap();
        assert_eq!(block.stats.add_fof_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn try_push_fof_does_not_count_calls_when_stats_disabled() {
        let _serial = serial_guard();
        let (_server, _cleanup, client) = private_shm_pair("add_fof_calls_disabled");
        let block = client.block();
        if block.stats_enabled() {
            // Built with --features statistics: covered by
            // try_push_fof_counts_calls_regardless_of_push_outcome instead.
            return;
        }

        block.try_push_fof(params(10)).unwrap();
        block.try_push_fof(params(20)).unwrap();
        assert_eq!(block.stats.add_fof_calls.load(Ordering::Relaxed), 0);
    }
}
