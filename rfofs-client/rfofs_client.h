/* C-ABI header for librfofs_client — see rfofs-client/src/lib.rs for the
 * canonical doc comments and rfofs-client/README.md for a usage example.
 *
 * Every function except rfofs_amax() (a pure function of its arguments)
 * takes an opaque ClientHandle* obtained from rfofs_connect(). All
 * functions are safe to call from any thread, but only one client process
 * is expected to be attached to a given rfofs instance at a time.
 * A null handle is accepted everywhere and treated as a no-op / error return
 * (see each function's return value below) rather than crashing.
 */

#ifndef RFOFS_CLIENT_H
#define RFOFS_CLIENT_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Clock mode constants — mirror rfofs::clock::RFOFS_CLOCK_* (src/clock.rs).
 * Numeric values are fixed for cross-process compatibility. */
#define RFOFS_CLOCK_JACK_FRAME_TIME 1u
#define RFOFS_CLOCK_JACK_TRANSPORT  2u

/* Upper bound on the server's --n-slots, and width of
 * RfofsStats.slot_offset_histogram — mirrors rfofs::queue::MAX_SLOTS
 * (src/queue.rs). */
#define RFOFS_MAX_SLOTS 256u

/* Opaque handle returned by rfofs_connect(); pass to every other call
 * except rfofs_amax(), which needs no connection. */
typedef struct ClientHandle ClientHandle;

/* Snapshot of the queue stats living in the shared control block.
 * slot_offset_histogram[i] counts FOFs admitted exactly i slots ahead of the
 * wheel's current slot, except the last bucket (RFOFS_MAX_SLOTS - 1), which
 * is an overflow for everything at or beyond that many slots ahead. */
typedef struct RfofsStats {
    uint64_t too_late;
    uint64_t too_early;
    uint64_t slot_full;
    /* Number of FOF onsets currently admitted into the wheel and pending
     * (not yet drained into the engine), sampled once per block after
     * draining — i.e. the wheel's live occupancy, not a cumulative counter. */
    uint64_t queue_size;
    /* Total number of rfofs_add_fof() calls made against this server (i.e.
     * reaching the shared control block), counted regardless of whether the
     * call then succeeded or failed with a full ring. Compare against
     * too_late + too_early + slot_full plus the histogram's sum to see how
     * many submitted onsets never made it into the wheel at all. */
    uint64_t add_fof_calls;
    /* Number of slots (N) configured for the server's onset time wheel
     * (--n-slots at startup, capped at RFOFS_MAX_SLOTS). Fixed for the
     * server's lifetime — included so a reader can interpret
     * slot_offset_histogram against the wheel's actual size rather than
     * assuming it always spans RFOFS_MAX_SLOTS. */
    uint64_t n_slots;
    uint64_t slot_offset_histogram[RFOFS_MAX_SLOTS];
    /* High-water mark of how many FOFs have ever occupied a single wheel
     * slot at once, since the server started or the last rfofs_reset_stats()
     * call — never decreases on its own. Compare against slot_full to see
     * how close scheduling has come to rejecting onsets outright. */
    uint64_t max_slot_occupancy;
    /* High-water mark of how many entries have ever sat in the server's SPSC
     * ingress ring (--ingress-capacity, not itself exposed here) — the ring
     * carrying FOF onsets from the control-plane bridging thread into the
     * onset time wheel — at once, since the server started or the last
     * rfofs_reset_stats() call. A peak, sampled once per audio block, not a
     * live gauge; never decreases on its own. A value approaching
     * --ingress-capacity is an early warning that onsets are arriving faster
     * than the bridging thread can drain them into the wheel. */
    uint64_t ingress_max_usage;
} RfofsStats;

/* Attempt to attach to an already-running rfofs's control plane.
 * Returns NULL if no running rfofs was found, or if the segment found
 * doesn't match this build's wire format (magic/version mismatch). */
ClientHandle* rfofs_connect(void);

/* Release a handle obtained from rfofs_connect(). handle must not be used
 * again after this call. A null handle is a no-op. */
void rfofs_disconnect(ClientHandle* handle);

/* The audio server's sample rate, in Hz. Returns 0.0 if handle is null. */
float rfofs_sample_rate(ClientHandle* handle);

/* The audio server's nominal buffer size, in frames. Individual process
 * callbacks may report fewer frames than this; it's the value to plan
 * around (e.g. for scheduling headroom). Returns 0 if handle is null. */
uint32_t rfofs_block_size(ClientHandle* handle);

/* The server's currently active clock mode — RFOFS_CLOCK_JACK_FRAME_TIME or
 * RFOFS_CLOCK_JACK_TRANSPORT. This is whatever the server was started with,
 * or a later value set by any client via rfofs_set_clock_mode() — it is not
 * fixed for the server's lifetime. Returns 0 if handle is null. */
uint32_t rfofs_clock_mode(ClientHandle* handle);

/* Switch which JACK time source drives the server's sample clock. Takes
 * effect on the server's next process block after the write is observed —
 * there is no explicit acknowledgment, poll rfofs_clock_mode() if you need
 * to confirm it landed. mode must be RFOFS_CLOCK_JACK_FRAME_TIME or
 * RFOFS_CLOCK_JACK_TRANSPORT.
 *
 * Returns 0 on success, -1 if handle is null, -2 if mode isn't one of the
 * known constants (the previous mode is left in place).
 *
 * Caution: switching to a source reporting a smaller sample count than the
 * one currently active (e.g. away from frame-time, which only grows, to a
 * transport that's stopped or was just relocated) can silently stall new
 * FOF admission until the new source's value grows back past where the
 * server's scheduler had already reached. Switching to a larger-valued
 * source is always safe. */
int32_t rfofs_set_clock_mode(ClientHandle* handle, uint32_t mode);

/* The engine's current absolute sample clock. Callers must submit
 * start_sample values at or beyond this (plus some future headroom to
 * absorb the bridging thread's poll latency) — start_sample is an absolute
 * sample count since the server started, not relative to the client's
 * connection time. Returns 0 if handle is null. */
uint64_t rfofs_next_block_sample(ClientHandle* handle);

/* A continuously-advancing *estimate* of the server's current absolute
 * sample clock, extrapolated between rfofs_next_block_sample()'s
 * block-quantized updates using wall-clock elapsed time — the same
 * technique JACK's own jack_frame_time() uses to interpolate between
 * jack_last_frame_time()'s exact-but-quantized updates.
 *
 * rfofs_next_block_sample() only changes once per server process block
 * (roughly once per JACK period). This function re-reads it on every call;
 * whenever the value has moved since the last call (in either direction),
 * it re-anchors to that (sample, wall-clock-time) pair and returns the
 * sample exactly. Between anchor-refreshing calls it instead extrapolates
 * forward from the last anchor by
 * elapsed_wall_clock_time * rfofs_sample_rate(), so repeated calls within
 * the same server block return a smoothly increasing value rather than the
 * same frozen one.
 *
 * This is an estimate, not an exact reading — it drifts with real
 * scheduling jitter between calls. It exists for callers that want a
 * smoother "now" than the raw block-quantized value, e.g. for UI display
 * or for shaving down the headroom added before submitting a start_sample
 * to rfofs_add_fof(). For scheduling a future onset, submitting relative
 * to the exact rfofs_next_block_sample() plus explicit headroom remains
 * the more robust choice.
 *
 * The extrapolation anchor lives on handle, not shared across handles or
 * processes, so the first call after rfofs_connect() always returns
 * rfofs_next_block_sample()'s exact value with no extrapolation yet.
 * Returns 0 if handle is null. */
uint64_t rfofs_estimated_current_sample(ClientHandle* handle);

/* Submit a new FOF onset. id == 0 is fire-and-forget; nonzero ids are
 * individually killable via rfofs_kill().
 *
 * azm/elev are in radians. azm's sign depends on the server's pan mode: in
 * stereo positive is right; in ambisonic modes (AmbiX output: ACN order,
 * SN3D) positive is counter-clockwise, i.e. left. elev is positive up.
 *
 * Returns 0 on success, -1 if handle is null, -2 if the shared request ring
 * is full (the caller is submitting faster than rfofs can drain it — retry
 * later). */
int32_t rfofs_add_fof(ClientHandle* handle,
                       uint64_t id, uint64_t start_sample,
                       float f, float gliss, float phi, float amp,
                       float alpha, float beta, float fade_level, float fade_dur,
                       float azm, float elev, float distance);

/* Peak value of the FOF envelope for a given alpha/beta pair — the same
 * normalisation factor the engine divides by internally so that
 * rfofs_add_fof()'s amp is the grain's true peak amplitude. Returns 1.0
 * when alpha * beta is negligible (no normalisation applied) and 0.0 for
 * the pathological alpha * beta > 10 case, which the engine treats as
 * silence.
 *
 * Takes no handle and touches no shared memory — a pure function of its two
 * arguments, callable before rfofs_connect() and from any thread. */
float rfofs_amax(float alpha, float beta);

/* Request an early fade-out on a tracked (nonzero-id) FOF. No-op on the
 * engine side if id doesn't match any currently active FOF.
 *
 * Returns 0 on success, -1 if handle is null, -2 if the shared kill ring is
 * full. */
int32_t rfofs_kill(ClientHandle* handle, uint64_t id, float fade_dur);

/* A grain's id is (group << RFOFS_GROUP_SHIFT) | seq; group 0 means no
 * group. */
#define RFOFS_GROUP_SHIFT 40

/* Fade out every grain of `group` over fade_dur seconds. Grains of the group
 * that start later, also those already queued, are dropped; the server keeps
 * dropping them for 10 s, then forgets the group, so do not reuse a group
 * soon after killing it. Group 0 is ignored.
 *
 * Returns 0 on success, -1 if handle is null, -2 if the shared kill ring is
 * full. */
int32_t rfofs_kill_group(ClientHandle* handle, uint32_t group, float fade_dur);

/* Whether the connected server was built with the `statistics` feature,
 * i.e. whether the counts read back by rfofs_get_stats() are actually being
 * tracked. When this returns false, rfofs_get_stats() still succeeds but
 * every field reads back as 0 regardless of real scheduling activity.
 * Returns false if handle is null. */
bool rfofs_stats_enabled(ClientHandle* handle);

/* Read a live snapshot of the queue stats into out, writing at most
 * out_size bytes.
 *
 * RfofsStats has grown before (most recently to add max_slot_occupancy) and
 * may grow again — new fields are always appended at the end. If you're
 * calling this from outside Rust (e.g. Racket via ffi/unsafe) with your own
 * hand-rolled mirror of this struct, pass sizeof(your struct) as out_size,
 * not sizeof(RfofsStats) from whichever copy of this header you last
 * looked at — that's exactly the mismatch this parameter protects against.
 * The write is capped at out_size bytes no matter how large this library's
 * own RfofsStats has become, so a stale caller degrades to "missing the
 * newest fields" instead of corrupting memory past its buffer. See
 * STATS.md for a worked example.
 *
 * Returns this library's current sizeof(RfofsStats) on success — compare it
 * against the out_size you passed to detect a stale struct definition on
 * your side (returned value larger than out_size means fields beyond your
 * buffer exist and weren't written). Returns -1 if handle or out is null,
 * or out_size is 0. */
int64_t rfofs_get_stats(ClientHandle* handle, RfofsStats* out, size_t out_size);

/* Zero every counter read back by rfofs_get_stats() — including
 * add_fof_calls, which (unlike the others) this client's own past calls to
 * rfofs_add_fof() contributed to directly. Lets a caller start a fresh
 * measurement window without disconnecting/reconnecting.
 *
 * Returns 0 on success, -1 if handle is null. */
int32_t rfofs_reset_stats(ClientHandle* handle);

#ifdef __cplusplus
}
#endif

#endif /* RFOFS_CLIENT_H */
