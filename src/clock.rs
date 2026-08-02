//! Selects which JACK time source drives the engine's absolute sample
//! clock each process cycle: the free-running `jack_frame_time()` counter,
//! or the shared JACK transport position (`jack_transport_query()`), which
//! can be started/stopped/relocated independently of wall-clock frame
//! count. Selectable from the CLI (`src/main.rs`) and mirrored as numeric
//! constants for `rfofs-client`'s FFI consumers.
//!
//! Also home to [`FrameTimeMonotonizer`], which repairs the frame-time
//! counter's monotonicity before it reaches the engine — see its docs.

/// Drive the clock from `jack_frame_time()` — a free-running estimate of
/// frames elapsed since the JACK server started. This is the default.
pub const RFOFS_CLOCK_JACK_FRAME_TIME: u32 = 1;
/// Drive the clock from `jack_transport_query()`'s reported frame — follows
/// the shared JACK transport, so FOF scheduling tracks transport
/// start/stop/relocate instead of raw uptime.
pub const RFOFS_CLOCK_JACK_TRANSPORT: u32 = 2;

/// Which JACK time source supplies `RfofsEngine`'s `sample_clock` each
/// block. See the module-level docs for what each mode means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClockMode {
    #[default]
    JackFrameTime,
    JackTransport,
}

impl ClockMode {
    /// The wire/CLI-numeric value for this mode (stable for compatibility
    /// with earlier systems — do not renumber).
    pub fn as_u32(self) -> u32 {
        match self {
            ClockMode::JackFrameTime => RFOFS_CLOCK_JACK_FRAME_TIME,
            ClockMode::JackTransport => RFOFS_CLOCK_JACK_TRANSPORT,
        }
    }

    /// Recover a mode from its numeric value. `None` if `v` isn't one of
    /// the two known constants.
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            RFOFS_CLOCK_JACK_FRAME_TIME => Some(ClockMode::JackFrameTime),
            RFOFS_CLOCK_JACK_TRANSPORT => Some(ClockMode::JackTransport),
            _ => None,
        }
    }

    /// Parse a CLI argument: either a name (`"frame-time"`/`"transport"`)
    /// or the raw numeric value (`"1"`/`"2"`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "frame-time" | "jack-frame-time" => Some(ClockMode::JackFrameTime),
            "transport" | "jack-transport" => Some(ClockMode::JackTransport),
            _ => s.parse::<u32>().ok().and_then(Self::from_u32),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────

/// Repairs `jack_last_frame_time()`'s monotonicity for
/// [`ClockMode::JackFrameTime`], so everything downstream sees a clock that
/// only ever counts elapsed samples.
///
/// JACK documents the frame-time counter as monotonic, and under a real
/// jackd it is. Under pipewire-jack it is not: it reports the *current graph
/// driver's* frame counter, and PipeWire reassigns the driver whenever the
/// graph's topology changes. Linking a downstream DAW's output to an audio
/// interface migrates the whole connected group off `Dummy-Driver` onto the
/// ALSA device node, whose counter is unrelated to the one that was in
/// effect a block earlier. Measured with a passive probe on one such setup,
/// a single `pw-link` moved `jack_last_frame_time()` backwards by
/// 141,810,123 frames (≈49 minutes at 48 kHz); unlinking moved it forward
/// by the same amount.
///
/// Nothing about the audio actually stopped across that switch, so the jump
/// is an artifact of *which counter is being read*, not of elapsed time —
/// and elapsed samples, which is what every consumer actually wants, really
/// is continuous. So a relocation is absorbed into `offset` such that the
/// reported clock picks up exactly where the previous block left it, and
/// the discontinuity never becomes visible: not to the time wheel (which
/// would otherwise re-anchor and drop a horizon of onsets), not to
/// `next_block_sample` in the shared control block, and therefore not to a
/// client scheduling against it — plums drives its whole event timeline off
/// that value, so a jump there strands every running voice.
///
/// A *genuine* xrun is deliberately not absorbed: real time did pass, and
/// following the counter is what keeps engine time from drifting away from
/// wall time. The two are told apart by magnitude, since the audio thread
/// gets no notification of a driver switch:
///
/// - Any backwards step is always an artifact — the counter is defined as
///   monotonic, so there is no such thing as a backwards xrun.
/// - A forward step beyond `max_xrun_frames` is treated as an artifact too.
///   The threshold is one second, which is orders of magnitude above any
///   real xrun (single-digit milliseconds even when severe) and orders of
///   magnitude below a driver switch. The asymmetry is deliberate: wrongly
///   absorbing a long stall just leaves engine time lagging wall time,
///   while wrongly following a relocation takes the engine out for the rest
///   of the session.
///
/// [`ClockMode::JackFrameTime`]: ClockMode::JackFrameTime
pub struct FrameTimeMonotonizer {
    /// Largest forward step still attributed to a genuine xrun rather than
    /// to the counter being swapped underneath us.
    max_xrun_frames: u64,
    /// Raw counter value seen last block; `None` before the first.
    prev_raw: Option<u64>,
    /// Added to the raw counter to produce the reported clock. Only ever
    /// changes when a relocation is absorbed.
    offset: i64,
    /// Where the reported clock is expected to start the next block, i.e.
    /// the value a relocation is made to continue from.
    next_expected: u64,
}

impl FrameTimeMonotonizer {
    /// `sample_rate` in Hz — sets the one-second xrun threshold described
    /// above.
    pub fn new(sample_rate: f32) -> Self {
        FrameTimeMonotonizer {
            max_xrun_frames: sample_rate.max(1.0) as u64,
            prev_raw: None,
            offset: 0,
            next_expected: 0,
        }
    }

    /// Map this block's raw `jack_last_frame_time()` to a monotonic clock,
    /// absorbing a relocation if one just happened. `block_size` is this
    /// block's frame count, used to predict where the next block should
    /// start.
    pub fn map(&mut self, raw: u64, block_size: u64) -> u64 {
        if let Some(prev_raw) = self.prev_raw
            && (raw < prev_raw || raw - prev_raw > self.max_xrun_frames)
        {
            // Continue from where the previous block left off, as if the
            // counter had never been swapped.
            self.offset = self.next_expected as i64 - raw as i64;
        }
        let now = (raw as i64 + self.offset).max(0) as u64;
        self.prev_raw = Some(raw);
        self.next_expected = now + block_size;
        now
    }

    /// Forget the counter's history, so the next [`map`] starts a fresh
    /// mapping at the raw value. Used when frame time stops driving the
    /// clock (a live switch to transport mode), since the counter keeps
    /// running unobserved meanwhile and any accumulated offset no longer
    /// describes anything.
    ///
    /// [`map`]: FrameTimeMonotonizer::map
    pub fn reset(&mut self) {
        self.prev_raw = None;
        self.offset = 0;
        self.next_expected = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_values_are_stable_for_compatibility() {
        assert_eq!(RFOFS_CLOCK_JACK_FRAME_TIME, 1);
        assert_eq!(RFOFS_CLOCK_JACK_TRANSPORT, 2);
    }

    #[test]
    fn roundtrips_through_numeric_value() {
        for mode in [ClockMode::JackFrameTime, ClockMode::JackTransport] {
            assert_eq!(ClockMode::from_u32(mode.as_u32()), Some(mode));
        }
    }

    #[test]
    fn parses_names_and_numbers() {
        assert_eq!(ClockMode::parse("frame-time"), Some(ClockMode::JackFrameTime));
        assert_eq!(ClockMode::parse("jack-frame-time"), Some(ClockMode::JackFrameTime));
        assert_eq!(ClockMode::parse("transport"), Some(ClockMode::JackTransport));
        assert_eq!(ClockMode::parse("jack-transport"), Some(ClockMode::JackTransport));
        assert_eq!(ClockMode::parse("1"), Some(ClockMode::JackFrameTime));
        assert_eq!(ClockMode::parse("2"), Some(ClockMode::JackTransport));
        assert_eq!(ClockMode::parse("bogus"), None);
    }

    #[test]
    fn default_is_frame_time() {
        assert_eq!(ClockMode::default(), ClockMode::JackFrameTime);
    }

    // ── FrameTimeMonotonizer ─────────────────────────────────────────────────

    const SR: f32 = 48_000.0;
    const BLOCK: u64 = 256;

    #[test]
    fn frame_time_first_block_is_never_treated_as_a_relocation() {
        // The counter starts at JACK server uptime, arbitrarily large. That
        // is simply where the clock begins, not a jump to absorb.
        let mut m = FrameTimeMonotonizer::new(SR);
        assert_eq!(m.map(161_222_603, BLOCK), 161_222_603);
    }

    #[test]
    fn frame_time_passes_a_continuous_counter_through_unchanged() {
        let mut m = FrameTimeMonotonizer::new(SR);
        let mut raw = 161_222_603u64;
        for _ in 0..10 {
            assert_eq!(m.map(raw, BLOCK), raw);
            raw += BLOCK;
        }
    }

    #[test]
    fn frame_time_absorbs_a_backwards_driver_relocation_seamlessly() {
        // The measured pipewire-jack case: running on Dummy-Driver's
        // counter, then a pw-link moves the group onto the ALSA device's.
        let mut m = FrameTimeMonotonizer::new(SR);
        assert_eq!(m.map(161_450_699, BLOCK), 161_450_699);
        // -141,810,123 frames between one block and the next.
        assert_eq!(m.map(19_640_576, BLOCK), 161_450_955);
        // ...and it keeps counting from there, one block at a time.
        assert_eq!(m.map(19_640_832, BLOCK), 161_451_211);
    }

    #[test]
    fn frame_time_absorbs_a_forward_driver_relocation() {
        // Unlinking again moves the group back onto the other counter.
        let mut m = FrameTimeMonotonizer::new(SR);
        assert_eq!(m.map(19_640_576, BLOCK), 19_640_576);
        assert_eq!(m.map(161_450_699, BLOCK), 19_640_832);
        assert_eq!(m.map(161_450_955, BLOCK), 19_641_088);
    }

    #[test]
    fn frame_time_follows_a_genuine_xrun_rather_than_absorbing_it() {
        // Real time passed, so following the counter is what keeps engine
        // time from drifting away from wall time.
        let mut m = FrameTimeMonotonizer::new(SR);
        assert_eq!(m.map(1_000_000, BLOCK), 1_000_000);
        let after_100ms_stall = 1_000_000 + BLOCK + 4_800;
        assert_eq!(m.map(after_100ms_stall, BLOCK), after_100ms_stall);
    }

    #[test]
    fn frame_time_xrun_threshold_is_one_second_of_frames() {
        // Exactly one second forward is still attributed to an xrun...
        let mut m = FrameTimeMonotonizer::new(SR);
        m.map(1_000_000, BLOCK);
        assert_eq!(m.map(1_048_000, BLOCK), 1_048_000);

        // ...one frame beyond it is a relocation, continuing from where the
        // previous block left the clock.
        let mut m = FrameTimeMonotonizer::new(SR);
        m.map(1_000_000, BLOCK);
        assert_eq!(m.map(1_048_001, BLOCK), 1_000_256);
    }

    #[test]
    fn frame_time_reset_starts_a_fresh_mapping_at_the_raw_value() {
        let mut m = FrameTimeMonotonizer::new(SR);
        m.map(161_450_699, BLOCK);
        m.map(19_640_576, BLOCK); // absorbed, so an offset is now in effect
        m.reset();
        assert_eq!(m.map(19_641_000, BLOCK), 19_641_000);
    }
}
