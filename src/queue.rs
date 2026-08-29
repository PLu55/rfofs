use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, Ordering};

use rtrb::{Consumer, Producer, PushError, RingBuffer};
use crate::fof::{FofParams, FofKillRequest};

// ─────────────────────────────────────────────────────────────────────────────
// Time-wheel
// ─────────────────────────────────────────────────────────────────────────────

/// A single-level timing wheel: `N` slots, each spanning a fixed duration
/// `D` (samples) and holding up to `M` events. The wheel's horizon —
/// the furthest deadline it can currently accept — is `N * D`.
///
/// An event's deadline maps it into slot
/// `(current_slot + (deadline - now) / D) % N`. When the wheel's clock
/// advances past a slot's boundary, every event in that slot fires
/// together. Events deadlined beyond the horizon, or already in the past
/// relative to the wheel's clock, are rejected — there is no overflow list
/// or wraparound handling yet.
///
/// Slot boundaries are anchored to the remainder of the first absolute
/// `now` this wheel ever observes (see `Wheel::origin`), not to absolute
/// zero — needed so a caller whose sample clock doesn't start at a
/// multiple of `D` still gets every slot boundary aligned with its actual
/// block boundaries.
///
/// The wheel's clock is not assumed to be monotonic: a discontinuity in
/// either direction re-anchors that grid to the relocated clock and
/// discards whatever was still scheduled against the old one. See
/// [`Wheel::advance`] for why the callers' clock sources jump, and
/// [`Wheel::reanchor`] for what re-anchoring does.
///
/// All `N` slots are preallocated to capacity `M` at construction so that
/// `schedule` never allocates on the hot (real-time) path.
/// Why [`Wheel::schedule`] rejected an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    /// `deadline` was already behind the wheel's clock.
    TooLate,
    /// `deadline` is at or beyond the wheel's current horizon — too far in
    /// the future for the wheel to accept yet.
    TooEarly,
    /// The event's target slot is already at capacity `M`.
    SlotFull,
}

struct Wheel<T> {
    slots: Vec<Vec<T>>,
    slot_duration: u64,
    slot_capacity: usize,
    /// Slot counter relative to `origin` (not reduced modulo `n_slots`).
    /// `slot_index % n_slots` gives the array index of the slot currently
    /// at the wheel's read head.
    slot_index: u64,
    /// `(first `now` ever passed to `advance`) % slot_duration`, lazily
    /// captured on that first call (`None` beforehand, treated as `0`) and
    /// re-captured from the new clock by [`Wheel::reanchor`] whenever
    /// `advance` sees a discontinuity.
    ///
    /// Slot boundaries are defined relative to this origin rather than
    /// absolute zero — i.e. slot `k`'s true sample range is
    /// `[origin + k*slot_duration, origin + (k+1)*slot_duration)`, not
    /// `[k*slot_duration, (k+1)*slot_duration)`. This matters because
    /// callers don't all start their absolute sample clock at a multiple of
    /// `slot_duration`: `OfflineRenderer` and `ClockMode::JackTransport`
    /// (located to 0 before starting) do, but `ClockMode::JackFrameTime`'s
    /// very first `block_start` is `jack_last_frame_time()`'s value at
    /// server startup — an arbitrary sample count relative to
    /// `slot_duration`, since it reflects real JACK server uptime, not
    /// anything related to this wheel's own construction.
    ///
    /// Without this origin, slot `k`'s absolute-zero-anchored range
    /// `[k*D, (k+1)*D)` silently disagrees with the *actual* block being
    /// processed whenever that block covers `[block_start, block_start+D)`
    /// for a `block_start` that isn't itself a multiple of `D` — every
    /// block's `D`-sample span then straddles two absolute-zero-anchored
    /// slot boundaries instead of matching one exactly. A deadline landing
    /// in the later of those two commonly ends up scheduled into the slot
    /// that fires one block *after* the block that actually contains it:
    /// `fill_block` (`src/fof.rs`) then finds `start_sample < block_start`,
    /// clamps its start offset to 0, and the grain's audible onset silently
    /// shifts forward by up to `slot_duration - 1` samples. Anchoring to
    /// the caller's own first `now` (rather than an assumed absolute zero)
    /// eliminates this: slot boundaries then align exactly with this run's
    /// actual block boundaries regardless of where its absolute clock
    /// happens to start.
    origin: Option<u64>,
}

impl<T> Wheel<T> {
    fn new(n_slots: usize, slot_duration: u64, slot_capacity: usize) -> Self {
        assert!(n_slots > 0, "n_slots must be > 0");
        assert!(slot_duration > 0, "slot_duration must be > 0");
        Wheel {
            slots: (0..n_slots).map(|_| Vec::with_capacity(slot_capacity)).collect(),
            slot_duration,
            slot_capacity,
            slot_index: 0,
            origin: None,
        }
    }

    fn n_slots(&self) -> usize {
        self.slots.len()
    }

    /// Total number of events currently sitting in the wheel's slots,
    /// scheduled but not yet fired. O(`n_slots`); only called once per
    /// audio block (from `drain_block_safe`), so this is negligible. Only
    /// used when the `statistics` feature is enabled (plus its own unit
    /// test), hence the `dead_code` allowance for builds without it.
    #[cfg_attr(not(feature = "statistics"), allow(dead_code))]
    fn len(&self) -> usize {
        self.slots.iter().map(Vec::len).sum()
    }

    /// Start-of-interval absolute time of the slot currently at the read
    /// head — see `origin`'s doc comment for why this isn't simply
    /// `slot_index * slot_duration`.
    fn wheel_time(&self) -> u64 {
        self.origin.unwrap_or(0) + self.slot_index * self.slot_duration
    }

    /// Furthest deadline (exclusive) the wheel can currently accept.
    fn horizon(&self) -> u64 {
        self.n_slots() as u64 * self.slot_duration
    }

    /// Schedule `event` to fire when the wheel's clock reaches `deadline`.
    ///
    /// On success, returns `(slot_delta, slot_len)` — `slot_delta` is how
    /// many slots ahead of the wheel's current slot the event landed in (0
    /// means the currently active slot); `slot_len` is that slot's
    /// occupancy immediately after this push (i.e. including `event`),
    /// handed back so a caller tracking a high-water mark (see
    /// `QueueStats::max_slot_occupancy`) doesn't need a second `Vec::len()`
    /// call of its own. Rejects (returning the event back) if `deadline` is
    /// already behind the wheel's clock, at or beyond the horizon, or its
    /// target slot is already at capacity `M`.
    fn schedule(&mut self, event: T, deadline: u64) -> Result<(u64, usize), (T, RejectReason)> {
        let now = self.wheel_time();
        if deadline < now {
            return Err((event, RejectReason::TooLate)); // overdue — ignored
        }
        let offset = deadline - now;
        if offset >= self.horizon() {
            return Err((event, RejectReason::TooEarly)); // beyond horizon — ignored
        }
        let slot_delta = offset / self.slot_duration;
        let n_slots = self.n_slots() as u64;
        let idx = ((self.slot_index + slot_delta) % n_slots) as usize;
        let slot = &mut self.slots[idx];
        if slot.len() >= self.slot_capacity {
            return Err((event, RejectReason::SlotFull)); // slot full — ignored
        }
        slot.push(event);
        Ok((slot_delta, slot.len()))
    }

    /// Advance the wheel's clock to `now`, firing (draining, in order)
    /// every slot whose interval fully elapsed along the way.
    ///
    /// On the very first call, this also lazily establishes `origin` from
    /// `now % slot_duration` (see its doc comment) — every slot boundary
    /// for the rest of this wheel's life is defined relative to that
    /// remainder rather than absolute zero.
    ///
    /// `now` is normally only ever a `block_size` or so past the wheel's
    /// current clock, so this is normally O(1). But callers may also resync
    /// the wheel's clock to an external, absolute time source (see
    /// `RfofsEngine::set_sample_clock`, used for `ClockMode::JackFrameTime`)
    /// whose zero point predates the wheel's — e.g. `jack_last_frame_time()`
    /// counts from when the *JACK server* started, not from when this wheel
    /// was constructed, so the very first resync can jump `now` forward by
    /// billions of samples. Once the gap spans a full rotation
    /// (`n_slots` slots), every slot must still be drained once (any of
    /// them could hold a stale-but-undrained event), but no slot needs
    /// visiting more than once — anything further back than one rotation
    /// could only have fired already — so we jump `slot_index` straight to
    /// its target instead of stepping through the gap one slot at a time.
    ///
    /// # Clock discontinuities
    ///
    /// None of the callers' clock sources is reliably monotonic, so `now`
    /// can also *relocate* rather than advance:
    ///
    /// - `ClockMode::JackTransport` follows the shared JACK transport,
    ///   which can be stopped and repositioned — including backwards — at
    ///   any time by any client.
    /// - `ClockMode::JackFrameTime`'s `jack_last_frame_time()` is monotonic
    ///   under a real jackd, but not under pipewire-jack, where PipeWire
    ///   swaps the underlying counter whenever it reassigns the graph's
    ///   driver. `clock::FrameTimeMonotonizer` repairs that ahead of the
    ///   engine, so in practice the wheel no longer sees those jumps —
    ///   handling them here is the backstop for anything that slips past
    ///   it, and for a live switch between clock modes.
    ///
    /// A backwards jump is the damaging one, and left unhandled it wedges
    /// the wheel for as long as the new clock takes to grow back past where
    /// the old one had reached — which for an observed driver reassignment
    /// was 49 minutes, i.e. never in practice. `target_index` stays below
    /// `slot_index`, so no slot ever fires again; and because `wheel_time`
    /// is stranded in the future, `schedule` rejects every fresh onset as
    /// [`RejectReason::TooLate`]. The engine goes silent with no path back.
    ///
    /// So a discontinuity in either direction re-anchors the grid to the
    /// new clock instead (see [`Wheel::reanchor`]). The threshold for
    /// "forward" is *strictly more* than one full rotation: a gap of
    /// exactly `n_slots` slots elapses every slot exactly once, loses
    /// nothing, and is the ordinary catch-up path above. Beyond that the
    /// `min(n_slots)` clamp means we can no longer tell how stale any
    /// slot's contents are, only that everything is overdue by more than a
    /// whole horizon — so there is no longer a catch-up to perform.
    fn advance(&mut self, now: u64, out: &mut Vec<T>) {
        let n_slots = self.n_slots() as u64;
        let origin = match self.origin {
            // Very first call: establish the grid. `slot_index` jumping
            // from 0 to wherever `now` lands is grid establishment, not a
            // relocation, so it deliberately skips the check below.
            None => *self.origin.insert(now % self.slot_duration),
            Some(origin) => {
                let wheel_time = origin + self.slot_index * self.slot_duration;
                if now < wheel_time || (now - wheel_time) / self.slot_duration > n_slots {
                    self.reanchor(now);
                    return;
                }
                origin
            }
        };
        let target_index = (now - origin) / self.slot_duration;
        if target_index <= self.slot_index {
            return;
        }
        let steps = (target_index - self.slot_index).min(n_slots);
        for i in 0..steps {
            let idx = ((self.slot_index + i) % n_slots) as usize;
            out.append(&mut self.slots[idx]);
        }
        self.slot_index = target_index;
    }

    /// Re-anchor the slot grid onto a relocated clock, so that
    /// `wheel_time()` reads exactly `now` again and subsequent slot
    /// boundaries line up with the new clock's block boundaries — the same
    /// alignment `origin` establishes at startup, rebuilt for the timeline
    /// the caller has just moved to.
    ///
    /// Everything still scheduled is discarded. Those deadlines are
    /// absolute sample positions on the *old* timeline, so after a
    /// relocation there is no moment at which firing them would be right:
    /// keeping them would strand them permanently (backwards jump) or dump
    /// a whole horizon's worth of stale onsets into a single block as one
    /// cluster (forward jump). Dropping them costs at most one horizon of
    /// grains — the producer keeps supplying onsets computed off the new
    /// clock, which are admitted normally from the next block on.
    ///
    /// `Vec::clear` keeps each slot's preallocated capacity, so this stays
    /// allocation-free and safe to call from the audio thread.
    fn reanchor(&mut self, now: u64) {
        for slot in self.slots.iter_mut() {
            slot.clear();
        }
        self.origin = Some(now % self.slot_duration);
        self.slot_index = now / self.slot_duration;
    }
}

/// Upper bound on a [`Wheel`]'s `n_slots`, enforced by `main.rs` against the
/// CLI-configurable `--n-slots` (the wheel itself doesn't hard-enforce this —
/// see [`Wheel::new`]) so it stays a real cap rather than just documentation.
/// Doing double duty, it's also the fixed compile-time width of
/// [`QueueStats::slot_offset_histogram`], so the histogram can be embedded
/// directly in the shared-memory control block and — because it matches the
/// enforced cap — is always wide enough to cover every slot offset a
/// CLI-configured wheel can actually produce, with no overflow bucket ever
/// hit in practice. Bucket `i` counts events admitted exactly `i` slots
/// ahead of the wheel's current slot, for `i < MAX_SLOTS - 1`; the last
/// bucket is an overflow counting everything `>= MAX_SLOTS - 1` slots ahead
/// (reachable only for a wheel constructed with `n_slots > MAX_SLOTS`
/// directly, bypassing the CLI).
pub const MAX_SLOTS: usize = 256;

/// Lock-free counters tracking [`TimeWheelConsumer`] admission/scheduling
/// outcomes, plus current wheel occupancy. `#[repr(C)]` so it can be
/// embedded directly inside a shared-memory segment (see `shm.rs`) and read
/// by an external process without any locking or copying — the audio
/// thread updates these in place from [`TimeWheelConsumer::drain_block_safe`]
/// (`add_fof_calls` is the one exception — see its own doc comment).
#[repr(C)]
pub struct QueueStats {
    /// Count of events rejected because their deadline had already passed
    /// (see [`RejectReason::TooLate`]).
    pub too_late: AtomicU64,
    /// Count of events rejected because their deadline was beyond the
    /// wheel's current horizon (see [`RejectReason::TooEarly`]). In
    /// practice this stays at 0 via [`TimeWheelConsumer::drain_block_safe`]:
    /// its `admit_before` pre-filter already excludes anything beyond
    /// horizon before `Wheel::schedule` is ever called, so this branch is
    /// only reachable if something calls `Wheel::schedule` directly.
    pub too_early: AtomicU64,
    /// Count of events rejected because their target slot was already at
    /// capacity `M` (see [`RejectReason::SlotFull`]).
    pub slot_full: AtomicU64,
    /// Number of events currently scheduled in the wheel, not yet fired.
    pub queue_size: AtomicU64,
    /// Total number of `rfofs_add_fof` calls a client has made against this
    /// server — i.e. `SharedControlBlock::try_push_fof` invocations,
    /// counted regardless of whether the push into `fof_ring` then succeeded
    /// or failed (ring full). Unlike every other field here, this is
    /// incremented from `try_push_fof` on the *client's* side of the
    /// process boundary, not by the audio thread — see that method's doc
    /// comment in `shm.rs`. Comparing this against `too_late`/`too_early`/
    /// `slot_full`/successfully-admitted counts (the histogram's sum) shows
    /// how many submitted onsets never even made it into the wheel — e.g.
    /// `main.rs`'s bridging thread silently dropping an entry when the
    /// wheel's ingress ring is full (see `ingress_max_usage` for that
    /// ring's occupancy, though not this specific drop count).
    pub add_fof_calls: AtomicU64,
    /// Histogram of how many slots ahead of the wheel's current slot each
    /// successfully admitted event landed in — see [`MAX_SLOTS`]. Lets an
    /// external reader see whether onsets tend to arrive just-in-time (mass
    /// near bucket 0) or scheduled well ahead (mass in higher buckets, or
    /// the overflow one).
    pub slot_offset_histogram: [AtomicU64; MAX_SLOTS],
    /// High-water mark of how many FOFs have ever occupied a single wheel
    /// slot at once. Updated with a single `fetch_max` against the slot
    /// length `Wheel::schedule` already computed for its own capacity
    /// check — no extra pass over the wheel — so this stays as cheap as any
    /// other counter here. Unlike `queue_size`, this never decreases (short
    /// of an explicit [`QueueStats::reset`]): it's a peak, not a live
    /// gauge, letting an external reader see how close slots have come to
    /// `slot_capacity` (`M`) without having to catch it in the act. Compare
    /// against `slot_full` — a slot approaching capacity but never actually
    /// full is a warning sign this counter alone would miss.
    pub max_slot_occupancy: AtomicU64,
    /// High-water mark of how many entries have ever sat in the SPSC
    /// ingress ring (`main.rs`'s `--ingress-capacity`, the ring
    /// `TimeWheelProducer`/`TimeWheelConsumer` wrap — see `time_wheel`) at
    /// once, sampled once per [`TimeWheelConsumer::drain_block_safe`] call,
    /// right before that call drains anything. Since the ring only ever
    /// fills between consecutive `drain_block_safe` calls (only the
    /// bridging thread pushes; only `drain_block_safe` pops) and is only
    /// ever drained *during* one, sampling at that exact moment is the true
    /// local peak for the interval since the previous call — no polling in
    /// between is needed to avoid missing a spike. A single `Consumer::
    /// slots()` read (one atomic load) plus a `fetch_max`, so this costs
    /// about the same as `max_slot_occupancy`. Like that field, this is a
    /// peak, not a live gauge — it never decreases short of an explicit
    /// [`QueueStats::reset`].
    pub ingress_max_usage: AtomicU64,
    /// Count of FOFs rejected by a [`FofReorderQueue`] because it was
    /// already at capacity when pushed — i.e. more entries were awaiting
    /// admission into the wheel (buffered off the audio thread to absorb
    /// out-of-order arrival from concurrent client threads/processes, see
    /// `FofReorderQueue`) than it was configured to hold at once. Written
    /// from `main.rs`'s bridging thread, not the audio thread — same
    /// cross-thread-write shape as `add_fof_calls`.
    pub reorder_rejected: AtomicU64,
}

impl Default for QueueStats {
    fn default() -> Self {
        QueueStats {
            too_late: AtomicU64::new(0),
            too_early: AtomicU64::new(0),
            slot_full: AtomicU64::new(0),
            queue_size: AtomicU64::new(0),
            add_fof_calls: AtomicU64::new(0),
            slot_offset_histogram: std::array::from_fn(|_| AtomicU64::new(0)),
            max_slot_occupancy: AtomicU64::new(0),
            ingress_max_usage: AtomicU64::new(0),
            reorder_rejected: AtomicU64::new(0),
        }
    }
}

impl QueueStats {
    /// Zero every counter in place (`queue_size` included, even though it's
    /// a live gauge rather than a cumulative counter — the next
    /// [`TimeWheelConsumer::drain_block_safe`] call overwrites it with the
    /// wheel's actual occupancy regardless, so resetting it here is
    /// harmless). Safe to call while the audio thread and/or a client are
    /// concurrently incrementing other counters: each store is independently
    /// atomic, but nothing here is a consistent snapshot-and-clear — a
    /// concurrent increment landing between this method's stores can still
    /// be observed afterwards, same as any other `Relaxed` counter reset.
    pub fn reset(&self) {
        self.too_late.store(0, Ordering::Relaxed);
        self.too_early.store(0, Ordering::Relaxed);
        self.slot_full.store(0, Ordering::Relaxed);
        self.queue_size.store(0, Ordering::Relaxed);
        self.add_fof_calls.store(0, Ordering::Relaxed);
        for bucket in &self.slot_offset_histogram {
            bucket.store(0, Ordering::Relaxed);
        }
        self.max_slot_occupancy.store(0, Ordering::Relaxed);
        self.ingress_max_usage.store(0, Ordering::Relaxed);
        self.reorder_rejected.store(0, Ordering::Relaxed);
    }
}

/// Producer handle for a [`Wheel`]-backed FOF schedule.
///
/// Feeds a lock-free SPSC ring buffer (`rtrb`) — the cross-thread
/// transport — which the paired [`TimeWheelConsumer`] drains into its
/// internal `Wheel` as its clock advances. The producer must submit
/// `FofParams` in non-decreasing `start_sample` order: the consumer stops
/// draining the ring buffer as soon as it sees an entry beyond its current
/// admission window, assuming everything behind it is further out still.
/// [`FofReorderQueue`] exists specifically to satisfy this by construction
/// when the real upstream order can't be trusted (e.g. multiple client
/// threads/processes submitting concurrently) — route through it rather
/// than pushing here directly whenever that's the case.
pub struct TimeWheelProducer {
    tx: Producer<FofParams>,
}

/// Consumer handle for a [`Wheel`]-backed FOF schedule.
///
/// Owned by the audio thread. Each block, [`drain_block_safe`] admits
/// newly-ready entries from the ring buffer into the wheel and fires every
/// slot whose deadline has now elapsed.
///
/// [`drain_block_safe`]: TimeWheelConsumer::drain_block_safe
pub struct TimeWheelConsumer {
    rx: Consumer<FofParams>,
    wheel: Wheel<FofParams>,
    /// Optional stats sink, attached post-construction via [`attach_stats`]
    /// so [`time_wheel`]'s signature (and every existing caller/test) stays
    /// unchanged for callers that don't need stats tracking. Only present
    /// when the `statistics` feature is enabled — see [`attach_stats`].
    ///
    /// [`attach_stats`]: TimeWheelConsumer::attach_stats
    #[cfg(feature = "statistics")]
    stats: Option<&'static QueueStats>,
}

/// Create a matched producer/consumer pair.
///
/// - `ingress_capacity`: capacity of the SPSC ring buffer used to carry
///   raw `FofParams` from the producer thread to the consumer.
/// - `n_slots` / `slot_duration` / `slot_capacity`: the wheel's `N`, `D`
///   (samples), and `M` — see [`Wheel`]. Horizon is `n_slots * slot_duration`.
pub fn time_wheel(
    ingress_capacity: usize,
    n_slots: usize,
    slot_duration: u64,
    slot_capacity: usize,
) -> (TimeWheelProducer, TimeWheelConsumer) {
    let (tx, rx) = RingBuffer::new(ingress_capacity);
    (
        TimeWheelProducer { tx },
        TimeWheelConsumer {
            rx,
            wheel: Wheel::new(n_slots, slot_duration, slot_capacity),
            #[cfg(feature = "statistics")]
            stats: None,
        },
    )
}

impl TimeWheelProducer {
    /// Enqueue a FOF for scheduling.  Returns Err(params) if the buffer is full.
    pub fn push(&mut self, params: FofParams) -> Result<(), FofParams> {
        self.tx.push(params).map_err(|PushError::Full(v)| v)
    }

    /// Available write slots.
    pub fn slots_available(&self) -> usize {
        self.tx.slots()
    }
}

impl TimeWheelConsumer {
    /// Attach a stats sink — subsequent [`drain_block_safe`] calls will
    /// record admission/rejection counts and current queue occupancy into
    /// it. Typically points at a `QueueStats` embedded in a shared-memory
    /// segment (see `shm.rs`) so an external process can read it live.
    ///
    /// No-op when the `statistics` feature is disabled, so callers (e.g.
    /// `main.rs`) don't need to `cfg`-gate the call site.
    ///
    /// [`drain_block_safe`]: TimeWheelConsumer::drain_block_safe
    #[cfg(feature = "statistics")]
    pub fn attach_stats(&mut self, stats: &'static QueueStats) {
        self.stats = Some(stats);
    }

    #[cfg(not(feature = "statistics"))]
    pub fn attach_stats(&mut self, _stats: &'static QueueStats) {}

    /// Admit ready entries from the ring buffer into the wheel, then
    /// advance the wheel's clock to `block_start + block_size`, appending
    /// every FOF fired along the way to `out`.
    ///
    /// An entry is "ready" once its `start_sample` falls within the
    /// wheel's current admission window (i.e. it would not be rejected as
    /// beyond-horizon). Entries still further out are left in the ring
    /// buffer for a later call — they are deferred, not dropped. This
    /// relies on the producer's non-decreasing `start_sample` ordering:
    /// draining stops at the first not-yet-ready entry.
    ///
    /// Resolves the wheel's clock to `block_start` *before* admitting
    /// anything, rather than only advancing (and potentially re-anchoring,
    /// see [`Wheel::advance`]) at the end against `block_start +
    /// block_size`. For contiguous blocks `block_start` already matches the
    /// wheel's clock, so this is a no-op. But when the caller's clock has
    /// just relocated — most commonly backwards, see `Wheel::advance` — a
    /// fresh onset computed off the *new* clock can arrive in this same
    /// call. Resolving the relocation first means the admission loop below
    /// checks it against the just-reanchored (current) clock; deferring
    /// reanchoring to the trailing advance instead left admission running
    /// against the stale, pre-relocation `wheel_time()`, which for a
    /// backward jump is now far in the future — reliably misclassifying a
    /// perfectly valid onset as [`RejectReason::TooLate`].
    pub fn drain_block_safe(&mut self, block_start: u64, block_size: u64, out: &mut Vec<FofParams>) {
        // Sampled before draining anything: the ring only fills between
        // `drain_block_safe` calls (the bridging thread is the sole
        // producer) and only empties during one (this method is the sole
        // consumer), so its occupancy right now is exactly the peak for the
        // interval since the previous call — no mid-interval polling needed.
        #[cfg(feature = "statistics")]
        if let Some(stats) = self.stats {
            stats.ingress_max_usage.fetch_max(self.rx.slots() as u64, Ordering::Relaxed);
        }

        self.wheel.advance(block_start, out);

        let admit_before = self.wheel.wheel_time() + self.wheel.horizon();
        while let Ok(chunk) = self.rx.read_chunk(1) {
            // SAFETY: chunk always has exactly 1 element.
            let params = *chunk.as_slices().0.first().unwrap();
            if params.start_sample < admit_before {
                chunk.commit_all(); // consume
                #[cfg_attr(not(feature = "statistics"), allow(unused_variables))]
                let result = self.wheel.schedule(params, params.start_sample);
                #[cfg(feature = "statistics")]
                if let Some(stats) = self.stats {
                    match result {
                        Ok((slot_delta, slot_len)) => {
                            let bucket = (slot_delta as usize).min(MAX_SLOTS - 1);
                            stats.slot_offset_histogram[bucket].fetch_add(1, Ordering::Relaxed);
                            stats.max_slot_occupancy.fetch_max(slot_len as u64, Ordering::Relaxed);
                        }
                        Err((_, reason)) => {
                            let counter = match reason {
                                RejectReason::TooLate => &stats.too_late,
                                RejectReason::TooEarly => &stats.too_early,
                                RejectReason::SlotFull => &stats.slot_full,
                            };
                            counter.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            } else {
                // Not yet within the admission window — leave in buffer.
                // Dropping chunk without committing returns the slot.
                break;
            }
        }
        let block_end = block_start + block_size;
        self.wheel.advance(block_end, out);
        #[cfg(feature = "statistics")]
        if let Some(stats) = self.stats {
            stats.queue_size.store(self.wheel.len() as u64, Ordering::Relaxed);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FOF reorder queue
// ─────────────────────────────────────────────────────────────────────────────

/// Wraps a [`FofParams`] so a [`BinaryHeap`] can order entries by
/// `start_sample` alone — `FofParams` itself has no `Ord`/`Eq` (its other
/// fields, e.g. `f32`s, aren't totally ordered, and there's no reason to
/// compare on them here). `Ord` is reversed against `start_sample` so the
/// heap (a max-heap by default) pops the *smallest* `start_sample` first.
struct HeapEntry(FofParams);

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.0.start_sample == other.0.start_sample
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.0.start_sample.cmp(&self.0.start_sample)
    }
}

/// Buffers FOFs that may have arrived out of `start_sample` order — e.g.
/// from multiple client threads/processes racing to submit concurrently
/// (see `rfofs-client`'s per-`ClientHandle` push locks, which only make
/// concurrent submission memory-safe, not ordered) — and hands them to a
/// [`TimeWheelProducer`] in guaranteed non-decreasing order regardless of
/// arrival order. That producer's ordering contract
/// (`TimeWheelProducer`'s own doc comment) is then satisfied by
/// construction: this is the only thing that ever calls its `push`.
///
/// Not audio-thread code — meant to live on a non-realtime thread (e.g.
/// `main.rs`'s control-plane bridging thread), so an ordinary heap
/// allocation here is fine.
///
/// Bounded to `capacity` entries; [`push`](Self::push) rejects
/// (returning the entry back, and counting it via
/// [`QueueStats::reorder_rejected`] if a stats sink is attached) once full,
/// so a burst of far-future submissions can't grow this without limit.
pub struct FofReorderQueue {
    heap: BinaryHeap<HeapEntry>,
    capacity: usize,
    /// Matches the paired [`Wheel`]'s own horizon (`n_slots *
    /// slot_duration`) — [`drain_ready`](Self::drain_ready) only forwards
    /// entries within that same admission window ahead of whatever `now` it's
    /// given, mirroring `drain_block_safe`'s own `admit_before` computation.
    horizon: u64,
    #[cfg(feature = "statistics")]
    stats: Option<&'static QueueStats>,
}

impl FofReorderQueue {
    pub fn new(capacity: usize, horizon: u64) -> Self {
        FofReorderQueue {
            heap: BinaryHeap::with_capacity(capacity),
            capacity,
            horizon,
            #[cfg(feature = "statistics")]
            stats: None,
        }
    }

    /// Attach a stats sink — see [`TimeWheelConsumer::attach_stats`], same
    /// shape. No-op when the `statistics` feature is disabled.
    #[cfg(feature = "statistics")]
    pub fn attach_stats(&mut self, stats: &'static QueueStats) {
        self.stats = Some(stats);
    }

    #[cfg(not(feature = "statistics"))]
    pub fn attach_stats(&mut self, _stats: &'static QueueStats) {}

    /// Buffer `params` for later admission via [`drain_ready`](Self::drain_ready).
    /// Rejects (returning it back) once `capacity` entries are already
    /// buffered.
    pub fn push(&mut self, params: FofParams) -> Result<(), FofParams> {
        if self.heap.len() >= self.capacity {
            #[cfg(feature = "statistics")]
            if let Some(stats) = self.stats {
                stats.reorder_rejected.fetch_add(1, Ordering::Relaxed);
            }
            return Err(params);
        }
        self.heap.push(HeapEntry(params));
        Ok(())
    }

    /// Forward every buffered entry whose `start_sample` is within `now +
    /// horizon` to `producer`, in increasing `start_sample` order — the
    /// heap guarantees this regardless of the order entries were pushed in.
    /// Entries still further out stay buffered for a later call.
    ///
    /// If `producer`'s own ring is full, the entry is put back and draining
    /// stops for this call (retried on the next one) rather than losing it
    /// or skipping ahead to a later entry out of order.
    pub fn drain_ready(&mut self, now: u64, producer: &mut TimeWheelProducer) {
        let admit_before = now + self.horizon;
        while let Some(entry) = self.heap.peek() {
            if entry.0.start_sample >= admit_before {
                break;
            }
            // SAFETY-free: just popping what we peeked.
            let HeapEntry(params) = self.heap.pop().unwrap();
            if let Err(params) = producer.push(params) {
                self.heap.push(HeapEntry(params));
                break;
            }
        }
    }

    /// Current number of buffered (not yet admitted) entries.
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Kill queue
// ─────────────────────────────────────────────────────────────────────────────

pub struct KillQueueProducer {
    tx: Producer<FofKillRequest>,
}

pub struct KillQueueConsumer {
    rx: Consumer<FofKillRequest>,
}

pub fn kill_queue(capacity: usize) -> (KillQueueProducer, KillQueueConsumer) {
    let (tx, rx) = RingBuffer::new(capacity);
    (KillQueueProducer { tx }, KillQueueConsumer { rx })
}

impl KillQueueProducer {
    pub fn push(&mut self, req: FofKillRequest) -> Result<(), FofKillRequest> {
        self.tx.push(req).map_err(|PushError::Full(v)| v)
    }
}

impl KillQueueConsumer {
    /// Drain all pending kill requests into `out`.
    pub fn drain_all(&mut self, out: &mut Vec<FofKillRequest>) {
        while let Ok(req) = self.rx.pop() {
            out.push(req);
        }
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

    fn kill(id: u64) -> FofKillRequest {
        FofKillRequest { id, fade_dur: 100.0 }
    }

    // ── Wheel<T> ─────────────────────────────────────────────────────────────

    #[test]
    fn wheel_event_not_fired_before_its_slot_border() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        w.schedule(1, 25).unwrap(); // slot 2: [20, 30)

        let mut out = Vec::new();
        w.advance(20, &mut out); // clock reaches 20, slot 2 not yet elapsed
        assert!(out.is_empty());
    }

    #[test]
    fn wheel_event_fires_once_its_slot_border_is_crossed() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        w.schedule(1, 25).unwrap(); // slot 2: [20, 30)

        let mut out = Vec::new();
        w.advance(30, &mut out); // clock reaches 30, slot 2 fully elapsed
        assert_eq!(out, vec![1]);
    }

    #[test]
    fn wheel_multiple_events_in_same_slot_fire_together_in_order() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        w.schedule(1, 21).unwrap();
        w.schedule(2, 25).unwrap();
        w.schedule(3, 29).unwrap();

        let mut out = Vec::new();
        w.advance(30, &mut out);
        assert_eq!(out, vec![1, 2, 3]);
    }

    #[test]
    fn wheel_advance_spanning_multiple_borders_fires_oldest_slot_first() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        w.schedule(1, 5).unwrap();   // slot 0: [0, 10)
        w.schedule(2, 15).unwrap();  // slot 1: [10, 20)
        w.schedule(3, 25).unwrap();  // slot 2: [20, 30)

        let mut out = Vec::new();
        w.advance(30, &mut out);
        assert_eq!(out, vec![1, 2, 3]);
    }

    #[test]
    fn wheel_rejects_event_beyond_horizon() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8); // horizon = 40
        let (event, reason) = w.schedule(1, 40).unwrap_err();
        assert_eq!(event, 1);
        assert_eq!(reason, RejectReason::TooEarly);
    }

    #[test]
    fn wheel_accepts_event_at_last_valid_instant() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8); // horizon = 40
        assert!(w.schedule(1, 39).is_ok());
    }

    #[test]
    fn wheel_rejects_overdue_event() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        let mut out = Vec::new();
        w.advance(15, &mut out); // wheel_time now 10
        let (event, reason) = w.schedule(1, 5).unwrap_err();
        assert_eq!(event, 1);
        assert_eq!(reason, RejectReason::TooLate);
    }

    #[test]
    fn wheel_rejects_push_into_full_slot_without_disturbing_existing() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 2);
        w.schedule(1, 1).unwrap();
        w.schedule(2, 2).unwrap();
        let (event, reason) = w.schedule(3, 3).unwrap_err();
        assert_eq!(event, 3);
        assert_eq!(reason, RejectReason::SlotFull);

        let mut out = Vec::new();
        w.advance(10, &mut out);
        assert_eq!(out, vec![1, 2]);
    }

    #[test]
    fn wheel_wraparound_reuses_slot_index_correctly() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        let mut out = Vec::new();
        // Advance clock past several full loops around the wheel (4 slots).
        w.advance(90, &mut out); // wheel_time now 90, slot_index 9
        out.clear();

        w.schedule(1, 95).unwrap(); // slot 9 % 4 == 1: [90, 100)
        w.advance(100, &mut out);
        assert_eq!(out, vec![1]);
    }

    #[test]
    fn wheel_len_tracks_scheduled_and_fired_events() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        assert_eq!(w.len(), 0);
        w.schedule(1, 5).unwrap();
        w.schedule(2, 15).unwrap();
        assert_eq!(w.len(), 2);

        let mut out = Vec::new();
        w.advance(10, &mut out); // fires slot 0 (event 1)
        assert_eq!(out, vec![1]);
        assert_eq!(w.len(), 1);
    }

    // ── Wheel<T> clock discontinuities ───────────────────────────────────────

    #[test]
    fn wheel_first_advance_is_grid_establishment_not_a_relocation() {
        // The first advance jumps slot_index from 0 to wherever `now` lands,
        // which is arbitrarily far in for a JackFrameTime clock. That must
        // still fire (not discard) anything admitted before it ran.
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        w.schedule(1, 5).unwrap(); // scheduled while origin is still None

        let mut out = Vec::new();
        w.advance(1000, &mut out);
        assert_eq!(out, vec![1]);
    }

    #[test]
    fn wheel_backwards_clock_jump_does_not_wedge_the_wheel() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        let mut out = Vec::new();
        w.advance(1000, &mut out); // wheel_time 1000

        // Clock relocates far backwards (pipewire-jack driver reassignment).
        w.advance(200, &mut out);
        assert!(out.is_empty());

        // Deadlines on the relocated clock must be accepted and fire —
        // before re-anchoring both of these failed: schedule returned
        // TooLate and advance never moved again.
        assert!(w.schedule(1, 205).is_ok());
        w.advance(215, &mut out);
        assert_eq!(out, vec![1]);
    }

    #[test]
    fn wheel_backwards_clock_jump_discards_stale_events() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        let mut out = Vec::new();
        w.advance(1000, &mut out);
        w.schedule(1, 1005).unwrap();
        w.schedule(2, 1015).unwrap();
        assert_eq!(w.len(), 2);

        w.advance(200, &mut out); // relocation
        assert!(out.is_empty(), "stale events must not fire as a burst");
        assert_eq!(w.len(), 0, "stale events must not be left stranded");
    }

    #[test]
    fn wheel_reanchors_its_slot_grid_onto_the_relocated_clock() {
        // The relocated clock is not a multiple of slot_duration, so this
        // also pins that re-anchoring restores the startup alignment
        // property: a slot boundary sits exactly at `now`.
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8);
        let mut out = Vec::new();
        w.advance(1000, &mut out);
        w.advance(207, &mut out); // relocation

        // wheel_time is exactly 207 again.
        assert_eq!(w.schedule(1, 206).unwrap_err().1, RejectReason::TooLate);
        assert!(w.schedule(2, 207).is_ok());

        // ...and the next slot boundary is one full slot later, at 217.
        w.advance(216, &mut out);
        assert!(out.is_empty());
        w.advance(217, &mut out);
        assert_eq!(out, vec![2]);
    }

    #[test]
    fn wheel_forward_jump_of_exactly_one_rotation_still_fires_everything() {
        // Guards the relocation threshold's lower edge: a gap of exactly
        // n_slots slots is the ordinary catch-up path, not a discontinuity.
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8); // horizon = 40
        let mut out = Vec::new();
        w.advance(100, &mut out); // wheel_time 100
        w.schedule(1, 105).unwrap();
        w.schedule(2, 135).unwrap(); // last slot inside the horizon

        w.advance(140, &mut out); // exactly one rotation
        assert_eq!(out, vec![1, 2]);
    }

    #[test]
    fn wheel_forward_jump_beyond_one_rotation_reanchors() {
        let mut w: Wheel<u64> = Wheel::new(4, 10, 8); // horizon = 40
        let mut out = Vec::new();
        w.advance(100, &mut out);
        w.schedule(1, 105).unwrap();

        w.advance(150, &mut out); // one slot more than a full rotation
        assert!(out.is_empty());
        assert_eq!(w.len(), 0);

        // The wheel keeps working on the relocated clock.
        assert!(w.schedule(2, 155).is_ok());
        w.advance(160, &mut out);
        assert_eq!(out, vec![2]);
    }

    // ── TimeWheelProducer ────────────────────────────────────────────────────

    #[test]
    fn push_ok_when_space_available() {
        let (mut tx, _rx) = time_wheel(4, 4, 10, 8);
        assert!(tx.push(params(0)).is_ok());
    }

    #[test]
    fn push_err_when_full_returns_params() {
        let (mut tx, _rx) = time_wheel(2, 4, 10, 8);
        tx.push(params(1)).unwrap();
        tx.push(params(2)).unwrap();
        let err = tx.push(params(99)).unwrap_err();
        assert_eq!(err.start_sample, 99);
    }

    #[test]
    fn slots_available_decreases_on_push() {
        let (mut tx, _rx) = time_wheel(4, 4, 10, 8);
        let before = tx.slots_available();
        tx.push(params(0)).unwrap();
        assert_eq!(tx.slots_available(), before - 1);
    }

    // ── drain_block_safe ─────────────────────────────────────────────────────

    #[test]
    fn drain_block_safe_empties_items_within_window() {
        let (mut tx, mut rx) = time_wheel(8, 8, 16, 8); // horizon = 128
        tx.push(params(0)).unwrap();
        tx.push(params(64)).unwrap();
        tx.push(params(127)).unwrap();

        let mut out = Vec::new();
        rx.drain_block_safe(0, 128, &mut out);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn drain_block_safe_upper_bound_is_exclusive() {
        let (mut tx, mut rx) = time_wheel(8, 16, 10, 8); // D=10, horizon = 160
        tx.push(params(99)).unwrap();
        tx.push(params(100)).unwrap(); // == block_end, must NOT be included yet

        let mut out = Vec::new();
        rx.drain_block_safe(0, 100, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].start_sample, 99);
    }

    #[test]
    fn drain_block_safe_on_empty_produces_nothing() {
        let (_tx, mut rx) = time_wheel(4, 4, 10, 8);
        let mut out = Vec::new();
        rx.drain_block_safe(0, 128, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn drain_block_safe_consecutive_blocks() {
        let (mut tx, mut rx) = time_wheel(16, 16, 32, 8); // D=32, horizon=512
        for s in [0u64, 64, 128, 192] {
            tx.push(params(s)).unwrap();
        }

        let mut out = Vec::new();
        rx.drain_block_safe(0, 128, &mut out); // [0, 128)
        assert_eq!(
            out.iter().map(|p| p.start_sample).collect::<Vec<_>>(),
            [0, 64]
        );

        out.clear();
        rx.drain_block_safe(128, 128, &mut out); // [128, 256)
        assert_eq!(
            out.iter().map(|p| p.start_sample).collect::<Vec<_>>(),
            [128, 192]
        );
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn drain_block_safe_tracks_queue_size_when_stats_attached() {
        let (mut tx, mut rx) = time_wheel(8, 8, 16, 8); // horizon = 128
        let stats: &'static QueueStats = Box::leak(Box::default());
        rx.attach_stats(stats);
        tx.push(params(0)).unwrap();
        tx.push(params(64)).unwrap();

        let mut out = Vec::new();
        rx.drain_block_safe(0, 16, &mut out); // only params(0) fires this block
        assert_eq!(out.len(), 1);
        assert_eq!(stats.queue_size.load(Ordering::Relaxed), 1); // params(64) still pending
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn drain_block_safe_counts_slot_full_rejections_when_stats_attached() {
        let (mut tx, mut rx) = time_wheel(16, 4, 10, 2); // slot_capacity = 2
        let stats: &'static QueueStats = Box::leak(Box::default());
        rx.attach_stats(stats);
        // Three events land in the same slot ([0,10)); only 2 fit.
        tx.push(params(1)).unwrap();
        tx.push(params(2)).unwrap();
        tx.push(params(3)).unwrap();

        let mut out = Vec::new();
        rx.drain_block_safe(0, 10, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(stats.slot_full.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn drain_block_safe_tracks_max_slot_occupancy_high_water_mark() {
        let (mut tx, mut rx) = time_wheel(16, 4, 10, 8); // slot_capacity = 8
        let stats: &'static QueueStats = Box::leak(Box::default());
        rx.attach_stats(stats);

        // Two events land in the same slot ([0,10)).
        tx.push(params(1)).unwrap();
        tx.push(params(2)).unwrap();
        let mut out = Vec::new();
        rx.drain_block_safe(0, 10, &mut out);
        assert_eq!(stats.max_slot_occupancy.load(Ordering::Relaxed), 2);

        // A later slot only ever holds one event — the high-water mark must
        // not drop back down to match it.
        tx.push(params(11)).unwrap();
        out.clear();
        rx.drain_block_safe(10, 10, &mut out);
        assert_eq!(stats.max_slot_occupancy.load(Ordering::Relaxed), 2);
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn drain_block_safe_tracks_ingress_max_usage_high_water_mark() {
        let (mut tx, mut rx) = time_wheel(16, 8, 16, 8); // ingress_capacity=16, horizon=128
        let stats: &'static QueueStats = Box::leak(Box::default());
        rx.attach_stats(stats);

        // Three entries sit in the ingress ring before the first drain.
        tx.push(params(1)).unwrap();
        tx.push(params(2)).unwrap();
        tx.push(params(3)).unwrap();
        let mut out = Vec::new();
        rx.drain_block_safe(0, 16, &mut out);
        assert_eq!(stats.ingress_max_usage.load(Ordering::Relaxed), 3);

        // Only one entry sits in the ring before the second drain — the
        // high-water mark must not drop back down to match it.
        tx.push(params(17)).unwrap();
        out.clear();
        rx.drain_block_safe(16, 16, &mut out);
        assert_eq!(stats.ingress_max_usage.load(Ordering::Relaxed), 3);
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn drain_block_safe_tracks_slot_offset_histogram_when_stats_attached() {
        let (mut tx, mut rx) = time_wheel(8, 8, 16, 8); // n_slots=8, D=16 -> horizon=128
        let stats: &'static QueueStats = Box::leak(Box::default());
        rx.attach_stats(stats);
        tx.push(params(0)).unwrap(); // lands in the current slot: slot_delta 0
        tx.push(params(32)).unwrap(); // 2 slots ahead: slot_delta 2

        let mut out = Vec::new();
        rx.drain_block_safe(0, 16, &mut out); // scheduling happens before the wheel advances
        assert_eq!(stats.slot_offset_histogram[0].load(Ordering::Relaxed), 1);
        assert_eq!(stats.slot_offset_histogram[2].load(Ordering::Relaxed), 1);
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn drain_block_safe_clamps_far_slot_offsets_into_the_overflow_bucket() {
        // n_slots=300 deliberately exceeds MAX_SLOTS — only reachable by
        // constructing a wheel directly (bypassing main.rs's CLI cap) — so
        // the histogram's fixed width is actually exercised.
        let (mut tx, mut rx) = time_wheel(8, 300, 1, 8); // n_slots=300, D=1 -> horizon=300
        let stats: &'static QueueStats = Box::leak(Box::default());
        rx.attach_stats(stats);
        tx.push(params(280)).unwrap(); // slot_delta 280, far past the histogram's width

        let mut out = Vec::new();
        rx.drain_block_safe(0, 1, &mut out);
        assert_eq!(
            stats.slot_offset_histogram[MAX_SLOTS - 1].load(Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn drain_block_safe_defers_entries_beyond_current_horizon_instead_of_dropping() {
        // Small horizon (n_slots=4, D=16 -> horizon=64) but an entry far
        // beyond it is queued up-front, as e.g. the process_block bench does
        // when it pre-loads all FOFs before any block runs.
        let (mut tx, mut rx) = time_wheel(8, 4, 16, 8);
        tx.push(params(10)).unwrap();
        tx.push(params(500)).unwrap(); // far beyond initial horizon of 64

        let mut out = Vec::new();
        rx.drain_block_safe(0, 64, &mut out);
        // Only the in-horizon entry fires; the far one is deferred, not lost.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].start_sample, 10);

        // Keep advancing the wheel's clock in block-sized steps until it
        // reaches the deferred entry's admission window.
        let mut block_start = 64u64;
        loop {
            out.clear();
            rx.drain_block_safe(block_start, 64, &mut out);
            if !out.is_empty() {
                break;
            }
            block_start += 64;
            assert!(block_start < 10_000, "deferred entry was lost, not just delayed");
        }
        assert_eq!(out[0].start_sample, 500);
    }

    #[test]
    fn drain_block_safe_recovers_after_a_backwards_clock_jump() {
        // End-to-end shape of the pipewire-jack driver reassignment: the
        // engine's block_start drops far below where the wheel's clock had
        // reached. Before re-anchoring this wedged the wheel permanently —
        // every later block admitted onsets and then rejected them all as
        // TooLate against a wheel_time stranded in the future.
        let (mut tx, mut rx) = time_wheel(8, 4, 16, 8); // D=16, horizon=64
        let mut out = Vec::new();

        // Prime the grid at a high clock value, as JackFrameTime does.
        rx.drain_block_safe(1_000, 16, &mut out);
        assert!(out.is_empty());

        // Normal operation on that clock.
        tx.push(params(1_020)).unwrap();
        rx.drain_block_safe(1_016, 16, &mut out);
        assert_eq!(
            out.iter().map(|p| p.start_sample).collect::<Vec<_>>(),
            [1_020]
        );

        // The clock relocates backwards.
        out.clear();
        rx.drain_block_safe(200, 16, &mut out);
        assert!(out.is_empty());

        // Onsets computed off the new clock are admitted and fire normally.
        tx.push(params(220)).unwrap();
        out.clear();
        rx.drain_block_safe(216, 16, &mut out);
        assert_eq!(out.iter().map(|p| p.start_sample).collect::<Vec<_>>(), [220]);
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn drain_block_safe_does_not_misreport_too_late_for_a_same_block_relocation() {
        // A fresh onset computed off the *new* clock can arrive in the very
        // same drain_block_safe call that first observes a backward
        // relocation. Before resolving the relocation ahead of admission,
        // that onset was checked against the stale pre-relocation
        // wheel_time (now far in the future) and misreported as TooLate,
        // even though it is perfectly valid on the new clock.
        let (mut tx, mut rx) = time_wheel(8, 4, 16, 8); // D=16, horizon=64
        let stats: &'static QueueStats = Box::leak(Box::default());
        rx.attach_stats(stats);
        let mut out = Vec::new();

        rx.drain_block_safe(1_000, 16, &mut out);
        tx.push(params(1_020)).unwrap();
        rx.drain_block_safe(1_016, 16, &mut out);

        // Clock relocates backward AND a fresh onset computed off the new
        // clock arrives in the same block.
        tx.push(params(220)).unwrap();
        out.clear();
        rx.drain_block_safe(200, 16, &mut out);

        assert_eq!(
            stats.too_late.load(Ordering::Relaxed),
            0,
            "onset valid on the new clock was wrongly rejected as TooLate"
        );
        assert!(out.is_empty(), "220 is still ahead of this block's [200, 216) window");

        // ...and it fires normally once the wheel's clock reaches it.
        rx.drain_block_safe(216, 16, &mut out);
        assert_eq!(out.iter().map(|p| p.start_sample).collect::<Vec<_>>(), [220]);
    }

    // ── FofReorderQueue ──────────────────────────────────────────────────────

    #[test]
    fn reorder_queue_drains_in_sorted_order_regardless_of_push_order() {
        let (mut tx, mut rx) = time_wheel(8, 400, 16, 8); // horizon=6400, big enough
        let mut q = FofReorderQueue::new(8, 6400);
        // Pushed deliberately out of start_sample order.
        q.push(params(50)).unwrap();
        q.push(params(10)).unwrap();
        q.push(params(30)).unwrap();

        q.drain_ready(0, &mut tx);
        assert_eq!(q.len(), 0);

        // What landed in tx must be in sorted order regardless of push
        // order — drain it back out via the wheel to observe it.
        let mut out = Vec::new();
        rx.drain_block_safe(0, 64, &mut out);
        assert_eq!(
            out.iter().map(|p| p.start_sample).collect::<Vec<_>>(),
            [10, 30, 50]
        );
    }

    #[test]
    fn reorder_queue_defers_entries_beyond_horizon() {
        let mut q = FofReorderQueue::new(8, 100); // horizon = 100
        let (mut tx, _rx) = time_wheel(8, 4, 16, 8);
        q.push(params(50)).unwrap(); // within [0, 100)
        q.push(params(150)).unwrap(); // beyond horizon

        q.drain_ready(0, &mut tx);
        assert_eq!(q.len(), 1, "the far entry must stay buffered, not be dropped");
        assert_eq!(tx.slots_available(), 7); // exactly one entry forwarded

        // Once `now` advances far enough, the deferred entry is admitted too.
        q.drain_ready(60, &mut tx);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn reorder_queue_rejects_push_beyond_capacity() {
        let mut q = FofReorderQueue::new(2, 1000);
        q.push(params(1)).unwrap();
        q.push(params(2)).unwrap();
        let err = q.push(params(3)).unwrap_err();
        assert_eq!(err.start_sample, 3);
        assert_eq!(q.len(), 2);
    }

    #[test]
    #[cfg(feature = "statistics")]
    fn reorder_queue_counts_capacity_rejections_when_stats_attached() {
        let mut q = FofReorderQueue::new(1, 1000);
        let stats: &'static QueueStats = Box::leak(Box::default());
        q.attach_stats(stats);

        q.push(params(1)).unwrap();
        assert!(q.push(params(2)).is_err());
        assert_eq!(stats.reorder_rejected.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn reorder_queue_retries_failed_producer_push_on_next_call() {
        // Downstream ring capacity 1, so the second admission fails.
        let mut q = FofReorderQueue::new(8, 1000);
        let (mut tx, mut rx) = time_wheel(1, 4, 16, 8);
        q.push(params(1)).unwrap();
        q.push(params(2)).unwrap();

        q.drain_ready(0, &mut tx); // only one fits in tx's ring
        assert_eq!(q.len(), 1, "the entry that couldn't be forwarded stays buffered");

        // Drain tx's ring downstream, freeing space, then retry.
        let mut out = Vec::new();
        rx.drain_block_safe(0, 16, &mut out);
        q.drain_ready(0, &mut tx);
        assert_eq!(q.len(), 0);
    }

    // ── KillQueue ────────────────────────────────────────────────────────────

    #[test]
    fn kill_push_ok_when_space_available() {
        let (mut tx, _rx) = kill_queue(4);
        assert!(tx.push(kill(1)).is_ok());
    }

    #[test]
    fn kill_push_err_when_full_returns_request() {
        let (mut tx, _rx) = kill_queue(1);
        tx.push(kill(1)).unwrap();
        let err = tx.push(kill(99)).unwrap_err();
        assert_eq!(err.id, 99);
    }

    #[test]
    fn kill_drain_all_returns_all_in_order() {
        let (mut tx, mut rx) = kill_queue(8);
        tx.push(kill(1)).unwrap();
        tx.push(kill(2)).unwrap();
        tx.push(kill(3)).unwrap();

        let mut out = Vec::new();
        rx.drain_all(&mut out);
        assert_eq!(out.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn kill_drain_all_on_empty_produces_nothing() {
        let (_tx, mut rx) = kill_queue(4);
        let mut out = Vec::new();
        rx.drain_all(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn kill_drain_all_appends_to_existing_vec() {
        let (mut tx, mut rx) = kill_queue(4);
        tx.push(kill(10)).unwrap();

        let mut out = vec![kill(99)];
        rx.drain_all(&mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].id, 10);
    }
}
