# Reading `rfofs`'s scheduling statistics

`rfofs` can track a set of counters describing how well FOF onsets are
flowing through its admission pipeline — the shared ingress ring, the
per-block admission window, and the timing wheel that holds scheduled-but-
not-yet-fired onsets (see `src/queue.rs`'s `Wheel`/`TimeWheelConsumer` for
the mechanics). This document explains what each counter means and how to
read them together to diagnose scheduling problems and performance. It's aimed at anyone
calling `rfofs_get_stats` from `rfofs-client` — the field names below match
`RfofsStats` in [`rfofs_client.h`](rfofs_client.h) exactly.

## Turning stats on

Tracking is off by default so the audio thread never pays for counter
upkeep. Build with the `statistics` feature to enable it:

    cargo build --release --workspace --features statistics

Call `rfofs_stats_enabled` to check whether the server you're attached to
was actually built this way — if not, `rfofs_get_stats` still succeeds but
every field reads back as 0, which looks identical to "nothing has happened
yet." Always check `rfofs_stats_enabled` before trusting a snapshot.

## The pipeline these counters describe

An onset submitted via `rfofs_add_fof` travels through three stages before
it ever fires:

1. **The shared ingress ring** — `rfofs_add_fof` pushes into a small SPSC
   ring that a non-realtime bridging thread drains.
2. **Admission into the wheel** — the bridging thread hands each entry to
   the audio thread's timing wheel once its `start_sample` falls within the
   wheel's current horizon. This is where `too_late`, `too_early`, and
   `slot_full` are decided.
3. **The wheel itself** — admitted onsets sit in a slot (a bucket of
   onsets sharing a `block_size`-sized time window) until the wheel's clock
   reaches it, at which point the whole slot fires together.

Every counter below belongs to one of these stages.

## Field-by-field

- **`add_fof_calls`** — total number of `rfofs_add_fof` calls that reached
  the server, regardless of what happened next. This is the only counter
  updated by the *client* side rather than the server's audio thread
  (`rfofs-client` increments it directly), so it's live even before the
  bridging thread has drained anything. Treat it as the denominator for
  everything else: compare it against `too_late + too_early + slot_full`
  plus the histogram's sum (§ below) to see how many submitted onsets never
  made it into the wheel at all — e.g. the bridging thread silently
  dropping an entry because its own ingress ring was full, which has no
  counter of its own.

- **`too_late`** — count of onsets rejected because their `start_sample`
  had already fallen behind the wheel's clock by the time they were
  admitted. A nonzero, growing value usually means the caller isn't leaving
  enough headroom between computing a `start_sample` and calling
  `rfofs_add_fof` — see `rfofs_next_block_sample`/
  `rfofs_estimated_current_sample` for scheduling a safe margin ahead.

- **`too_early`** — count of onsets rejected because their `start_sample`
  was beyond the wheel's current horizon (`n_slots * block_size` samples
  ahead). In practice this should stay at 0: the bridging thread's own
  pre-filter defers (doesn't drop) anything beyond horizon rather than
  handing it to the wheel to reject, so a nonzero count here points at
  something calling the wheel's admission path directly rather than the
  normal client flow.

- **`slot_full`** — count of onsets rejected because the specific slot
  their deadline landed in already held `slot_capacity` (`M`, the server's
  `--slot-capacity`, default 64) entries. This is the one rejection reason
  that means "the wheel really is out of room," as opposed to a timing
  mismatch. See `max_slot_occupancy` below for the leading indicator that
  usually precedes this.

- **`queue_size`** — number of onsets currently sitting in the wheel,
  admitted but not yet fired. Unlike the others, this is a live gauge
  re-sampled every block, not a cumulative counter — it goes up and down
  with normal operation and doesn't need resetting to be meaningful.

- **`n_slots`** — the server's configured wheel width (`--n-slots` at
  startup, capped at `RFOFS_MAX_SLOTS` = 256). Fixed for the server's
  lifetime. Included so you can interpret `slot_offset_histogram` against
  the wheel's actual size instead of assuming it always spans the full
  `RFOFS_MAX_SLOTS`.

- **`slot_offset_histogram[i]`** — count of onsets admitted exactly `i`
  slots ahead of the wheel's current slot at the moment they were
  scheduled (bucket 0 = the currently active slot), except the last bucket
  (`RFOFS_MAX_SLOTS - 1`), which is an overflow catching everything at or
  beyond that many slots ahead. Mass concentrated near bucket 0 means
  onsets tend to arrive just-in-time; mass in higher buckets means callers
  are scheduling well ahead of when things actually fire. Shape matters
  more than any single bucket's value.

- **`max_slot_occupancy`** — high-water mark of how many onsets have ever
  occupied a *single* slot at once, across the whole run (or since the
  last `rfofs_reset_stats`). Unlike `queue_size`, this never drops back
  down on its own — it's a peak, not a live reading — so it's the field to
  check when you want to know "how close has any one slot come to being
  full" without having to catch it in the exact block where it happened.
  Read it alongside `slot_capacity` (the server's `--slot-capacity`, not
  itself exposed in `RfofsStats` — you need to know what the server was
  launched with) and `slot_full`: a `max_slot_occupancy` approaching
  `slot_capacity` with `slot_full` still at 0 is an early warning that a
  burst of simultaneous onsets is about to start being rejected, even
  though none have been yet.

## Resetting

`rfofs_reset_stats` zeroes every field above (`add_fof_calls` included,
even though it's driven by the client's own past calls) in place, so you
can start a fresh measurement window without disconnecting and
reconnecting. `queue_size` gets zeroed too, but the next `rfofs_get_stats`
call after any further server activity overwrites it with the wheel's
actual live occupancy regardless, since it isn't a cumulative counter.

Nothing here is a consistent snapshot-and-clear: the audio thread can be
concurrently incrementing a counter while a reset is in flight, so a
counter bumped in that narrow window can still show up read back
afterwards. That's fine for the diagnostic use this data is meant for —
just don't treat any single read as atomic across all fields.
