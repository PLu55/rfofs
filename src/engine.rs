use std::collections::HashMap;
use slab::Slab;

use crate::fof::{fof_group, FofKillRequest, FofParams, FofPhase, FofState, KILL_BY_GROUP};
use crate::pan::{pan_gains, PanMode};
use crate::queue::{KillQueueConsumer, TimeWheelConsumer};

// ─────────────────────────────────────────────────────────────────────────────

/// How many killed groups the engine remembers at once. A group kill also
/// drops grains of that group that start later; a remembered group is
/// forgotten after [`KILLED_GROUP_HOLD_SECONDS`], or earlier when this many
/// newer groups have been killed since.
pub const KILLED_GROUP_CAPACITY: usize = 64;

/// How long, in seconds, the engine keeps dropping grains of a killed group.
/// It must outlast the time-wheel horizon (about 1.4 s at 48 kHz with the
/// server's defaults), so a grain queued before the kill but starting after
/// it is dropped, plus the time a client may still be sending grains of the
/// group after it asked for the kill.
pub const KILLED_GROUP_HOLD_SECONDS: f32 = 10.0;

/// A killed group and the sample from which it is forgotten.
#[derive(Clone, Copy)]
struct KilledGroup {
    group: u64,
    until_sample: u64,
}

/// Whether grains of `group` are being dropped at sample `now`.
fn is_killed_group(killed: &[KilledGroup], group: u64, now: u64) -> bool {
    group != 0 && killed.iter().any(|k| k.group == group && now < k.until_sample)
}

/// The core audio-thread engine.
///
/// # Ownership model
/// `RfofsEngine` is owned exclusively by the JACK/Pipewire process callback.
/// It must never be shared across threads; all cross-thread communication
/// goes through the lock-free queues.
pub struct RfofsEngine {
    /// Sample rate (Hz).
    sample_rate: f32,

    /// Global panning mode — set at startup, uniform for all FOFs.
    pan_mode: PanMode,

    /// Active FOF pool.  Slab gives O(1) insert/remove with stable indices.
    active: Slab<FofState>,

    /// id → slab index map.  Only contains entries where id != 0.
    id_map: HashMap<u64, usize>,

    /// Scratch buffer for params drained from the time-wheel this block.
    incoming: Vec<FofParams>,

    /// Scratch buffer for kill requests drained this block.
    kill_requests: Vec<FofKillRequest>,

    /// Mono synthesis scratch (length = max_block_size). Reused across FOFs.
    mono_buf: Vec<f32>,

    /// Per-channel pan gain scratch (length = pan_mode.channel_count()).
    gains_buf: Vec<f32>,

    /// Reusable slab-key list — avoids per-block Vec allocation.
    active_keys: Vec<usize>,

    /// Reusable dead-FOF collection buffer.
    dead_keys: Vec<(usize, u64)>,

    /// Absolute sample counter — incremented by block_size each block.
    sample_clock: u64,

    /// Time-wheel consumers (one per producer thread).
    wheels: Vec<TimeWheelConsumer>,

    /// Kill queue consumer.
    kill_rx: KillQueueConsumer,

    /// Recently killed groups, a ring of [`KILLED_GROUP_CAPACITY`] entries;
    /// incoming grains of these groups are dropped. Preallocated, so a
    /// group kill does not allocate on the audio thread.
    killed_groups: Vec<KilledGroup>,

    /// Where the next killed group goes in `killed_groups`.
    killed_groups_next: usize,
}

impl RfofsEngine {
    pub fn new(
        sample_rate: f32,
        pan_mode: PanMode,
        initial_capacity: usize,
        max_block_size: usize,
        wheels: Vec<TimeWheelConsumer>,
        kill_rx: KillQueueConsumer,
    ) -> Self {
        RfofsEngine {
            sample_rate,
            pan_mode,
            active: Slab::with_capacity(initial_capacity),
            id_map: HashMap::with_capacity(256),
            incoming: Vec::with_capacity(256),
            kill_requests: Vec::with_capacity(64),
            mono_buf: vec![0.0f32; max_block_size],
            gains_buf: vec![0.0f32; pan_mode.channel_count()],
            active_keys: Vec::with_capacity(initial_capacity),
            dead_keys: Vec::with_capacity(initial_capacity),
            sample_clock: 0,
            wheels,
            kill_rx,
            killed_groups: Vec::with_capacity(KILLED_GROUP_CAPACITY),
            killed_groups_next: 0,
        }
    }

    /// Process one block of audio.
    ///
    /// `outputs` is a flat slice of per-channel buffers, each of length
    /// `block_size`.  The caller must zero them before this call, or pass
    /// buffers that are already zeroed.
    ///
    /// Layout: `outputs[ch][sample]`.
    pub fn process_block(&mut self, outputs: &mut [&mut [f32]], block_size: usize) {
        let block_start = self.sample_clock;
        let block_end = block_start + block_size as u64;

        // ── 1. Drain queues ───────────────────────────────────────────────
        self.drain_wheels(block_start, block_size as u64);
        self.drain_kills();

        // ── 2. Spawn incoming FOFs ────────────────────────────────────────
        for params in self.incoming.drain(..) {
            if is_killed_group(&self.killed_groups, fof_group(params.id), block_start) {
                continue;
            }
            let idx = self.active.insert(FofState::spawn(params, self.sample_rate));
            if params.id != 0 {
                self.id_map.insert(params.id, idx);
            }
        }

        // ── 3. Process kills ──────────────────────────────────────────────
        for i in 0..self.kill_requests.len() {
            let req = self.kill_requests[i];
            if req.kind == KILL_BY_GROUP {
                self.kill_group(req.id, req.fade_dur, block_start);
            } else if let Some(&idx) = self.id_map.get(&req.id) {
                self.active[idx].trigger_fade_out(req.fade_dur);
            }
        }
        self.kill_requests.clear();

        // ── 4. Block-level DSP ───────────────────────────────────────────────
        if block_size > self.mono_buf.len() {
            self.mono_buf.resize(block_size, 0.0);
        }

        self.active_keys.clear();
        self.active_keys.extend(self.active.iter().map(|(k, _)| k));

        let sample_rate = self.sample_rate;
        let pan_mode    = self.pan_mode;
        let n_ch        = outputs.len();

        for &key in &self.active_keys {
            // 4a. Zero mono scratch for this FOF.
            let mono = &mut self.mono_buf[..block_size];
            for x in mono.iter_mut() { *x = 0.0; }

            // 4b. Fill mono block (handles sub-block start and mid-block Dead).
            self.active[key].fill_block(sample_rate, block_start, mono);

            // 4c. Compute static pan gains once per FOF.
            for x in self.gains_buf.iter_mut() { *x = 0.0; }
            let p = &self.active[key].params;
            pan_gains(p.azm, p.elev, p.distance, pan_mode, &mut self.gains_buf);

            // 4d. Scatter mono block into output channels.
            let mono = &self.mono_buf[..block_size];
            for (ch, &gain) in self.gains_buf.iter().enumerate().take(n_ch) {
                for (out_s, &m) in outputs[ch].iter_mut().zip(mono.iter()) {
                    *out_s += m * gain;
                }
            }
        }

        // ── 5. Remove dead FOFs ───────────────────────────────────────────
        self.dead_keys.clear();
        for (key, fof) in self.active.iter() {
            if fof.phase == FofPhase::Dead {
                self.dead_keys.push((key, fof.params.id));
            }
        }
        for (key, id) in self.dead_keys.drain(..) {
            self.active.remove(key);
            if id != 0 {
                self.id_map.remove(&id);
            }
        }

        // ── 6. Advance clock ──────────────────────────────────────────────
        self.sample_clock = block_end;
    }

    /// Current count of active FOFs.
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Current absolute sample clock (start of the next block).
    pub fn sample_clock(&self) -> u64 {
        self.sample_clock
    }

    /// Override the sample clock ahead of the next `process_block` call.
    ///
    /// Used by the JACK-mode caller to resync `sample_clock` to an external
    /// JACK time source (`jack_frame_time()` or the transport position)
    /// each cycle instead of relying purely on internal `block_size`
    /// accumulation — see `src/clock.rs`. Not used by `OfflineRenderer`,
    /// which has no JACK clock to sync to and relies on the free-running
    /// accumulation `process_block` already does.
    pub fn set_sample_clock(&mut self, sample: u64) {
        self.sample_clock = sample;
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn drain_wheels(&mut self, block_start: u64, block_size: u64) {
        for wheel in self.wheels.iter_mut() {
            wheel.drain_block_safe(block_start, block_size, &mut self.incoming);
        }
    }

    fn drain_kills(&mut self) {
        self.kill_rx.drain_all(&mut self.kill_requests);
    }

    /// Fade out every active grain of `group` and remember the group, so
    /// grains of it that start later are dropped. Group 0 is no group.
    fn kill_group(&mut self, group: u64, fade_dur: f32, now: u64) {
        if group == 0 {
            return;
        }
        for (_, fof) in self.active.iter_mut() {
            if fof_group(fof.params.id) == group {
                fof.trigger_fade_out(fade_dur);
            }
        }
        let entry = KilledGroup {
            group,
            until_sample: now + (KILLED_GROUP_HOLD_SECONDS * self.sample_rate) as u64,
        };
        if self.killed_groups.len() < KILLED_GROUP_CAPACITY {
            self.killed_groups.push(entry);
        } else {
            self.killed_groups[self.killed_groups_next] = entry;
        }
        self.killed_groups_next = (self.killed_groups_next + 1) % KILLED_GROUP_CAPACITY;
    }

}

// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fof::FOF_GROUP_SHIFT;
    use crate::queue::{kill_queue, time_wheel, KillQueueProducer, TimeWheelProducer};

    const SR: f32 = 48_000.0;
    const BLOCK: usize = 256;

    fn engine() -> (RfofsEngine, TimeWheelProducer, KillQueueProducer) {
        let (wheel_tx, wheel_rx) = time_wheel(4096, 256, BLOCK as u64, 64);
        let (kill_tx, kill_rx) = kill_queue(256);
        let engine = RfofsEngine::new(SR, PanMode::Mono, 256, BLOCK, vec![wheel_rx], kill_rx);
        (engine, wheel_tx, kill_tx)
    }

    /// A grain that rings for seconds unless killed.
    fn grain(id: u64, start_sample: u64) -> FofParams {
        FofParams {
            id,
            start_sample,
            f: 440.0,
            gliss: 0.0,
            phi: 0.0,
            amp: 0.1,
            alpha: 1.0,
            beta: 0.001,
            fade_level: 0.001,
            fade_dur: 0.01,
            azm: 0.0,
            elev: 0.0,
            distance: 1.0,
        }
    }

    fn id(group: u64, seq: u64) -> u64 {
        (group << FOF_GROUP_SHIFT) | seq
    }

    /// Run `n` blocks; return the peak absolute output of the last block.
    fn run(engine: &mut RfofsEngine, n: usize) -> f32 {
        let mut buf = vec![0.0f32; BLOCK];
        let mut peak = 0.0f32;
        for _ in 0..n {
            for x in buf.iter_mut() {
                *x = 0.0;
            }
            let mut outs = [&mut buf[..]];
            engine.process_block(&mut outs, BLOCK);
            peak = buf.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        }
        peak
    }

    // 10 ms fade = 480 samples, so 4 blocks after the kill the grain is gone.
    const FADE: f32 = 0.01;
    const AFTER_FADE: usize = 4;

    #[test]
    fn group_kill_fades_only_that_group() {
        let (mut engine, mut wheel, mut kills) = engine();
        wheel.push(grain(id(1, 1), 0)).unwrap();
        wheel.push(grain(id(1, 2), 0)).unwrap();
        wheel.push(grain(id(2, 3), 0)).unwrap();
        run(&mut engine, 4);
        assert_eq!(engine.active_count(), 3);

        kills.push(FofKillRequest::group(1, FADE)).unwrap();
        run(&mut engine, 1 + AFTER_FADE);
        assert_eq!(engine.active_count(), 1, "only the grain of group 2 is left");
    }

    #[test]
    fn grain_of_a_killed_group_starting_later_is_dropped() {
        let (mut engine, mut wheel, mut kills) = engine();
        // Queued before the kill, starting 20 blocks after it.
        wheel.push(grain(id(5, 1), 20 * BLOCK as u64)).unwrap();
        kills.push(FofKillRequest::group(5, FADE)).unwrap();
        run(&mut engine, 2);
        // Sent after the kill.
        wheel.push(grain(id(5, 2), 4 * BLOCK as u64)).unwrap();
        // A grain of another group is not affected.
        wheel.push(grain(id(6, 3), 4 * BLOCK as u64)).unwrap();

        let peak = run(&mut engine, 30);
        assert_eq!(engine.active_count(), 1);
        assert!(peak > 0.0, "the grain of group 6 sounds");
    }

    #[test]
    fn killed_group_is_forgotten_after_the_hold() {
        let (mut engine, mut wheel, mut kills) = engine();
        kills.push(FofKillRequest::group(7, FADE)).unwrap();
        run(&mut engine, 1);
        let hold = (KILLED_GROUP_HOLD_SECONDS * SR) as u64;
        engine.set_sample_clock(hold + BLOCK as u64);
        wheel.push(grain(id(7, 1), hold + 2 * BLOCK as u64)).unwrap();
        run(&mut engine, 3);
        assert_eq!(engine.active_count(), 1);
    }

    #[test]
    fn grains_without_a_group_are_not_killed_by_group_zero() {
        let (mut engine, mut wheel, mut kills) = engine();
        wheel.push(grain(1, 0)).unwrap();
        run(&mut engine, 1);
        kills.push(FofKillRequest::group(0, FADE)).unwrap();
        run(&mut engine, 1 + AFTER_FADE);
        assert_eq!(engine.active_count(), 1);
    }

    #[test]
    fn kill_by_id_still_works() {
        let (mut engine, mut wheel, mut kills) = engine();
        wheel.push(grain(id(3, 1), 0)).unwrap();
        wheel.push(grain(id(3, 2), 0)).unwrap();
        run(&mut engine, 1);
        kills.push(FofKillRequest::id(id(3, 1), FADE)).unwrap();
        run(&mut engine, 1 + AFTER_FADE);
        assert_eq!(engine.active_count(), 1);
    }
}
