//! Timing-accuracy test of the online JACK server path under
//! `--clock-mode transport` (see `src/clock.rs`) — the `ClockMode::JackTransport`
//! companion to `tests/onset_timing_accuracy.rs`, which covers the default
//! `frame-time` mode. Submits a long run of FOFs spaced at a fixed
//! sample-domain interval (`DT_SAMPLES` = 480 samples) to a real `rfofs`
//! server, records the output via `jack_probe`, recovers each grain's onset
//! from the recorded audio, and checks that consecutive onsets land exactly
//! `DT_SAMPLES` apart.
//!
//! Each FOF uses `beta: 0.0` (no attack) and `phi: pi/2`: with no attack
//! phase, `FofState::spawn`'s `attack_end` is 0, so the very first sample
//! synthesized for the grain is already in `Decay` at its full peak envelope
//! (`d^0 == 1.0`), multiplied by `sin(pi/2) == 1` — i.e. the grain's first
//! sample jumps straight to full amplitude rather than ramping up from zero
//! (see `src/fof.rs`). That makes "first non-zero sample" an unambiguous,
//! sample-accurate proxy for the true onset instant, with no attack-slope
//! threshold-crossing fuzz to account for. `alpha: 2765.0` is combined with
//! a `fade_level` computed so the grain has decayed to silence within about
//! `DT_SAMPLES / 2` samples — comfortably before the next grain begins —
//! keeping onsets non-overlapping and cleanly separable in the recording.
//!
//! Onset recovery is a coarse, streaming-friendly scan: find the first
//! sample (on either channel) whose magnitude clears a noise floor — that's
//! an onset — then jump ahead `DT_SAMPLES - 10` samples (short of the full
//! expected gap, so it can't skip past the real next onset) and repeat from
//! there until the recording is exhausted.
//!
//! This exists as a regression companion, not because transport mode is
//! expected to be any less accurate than frame-time: both drive
//! `RfofsEngine::sample_clock` through the same `Wheel` (`src/queue.rs`),
//! whose slot grid is now anchored to the remainder of the first `now` it
//! observes (see `Wheel::origin`'s doc comment) rather than assuming either
//! clock source starts at a multiple of the slot duration. Locating
//! transport to 0 before starting happens to make that remainder exactly 0
//! for this test, but the fix doesn't depend on that — this test just keeps
//! both clock-source paths under direct timing-accuracy coverage so a
//! regression in either is caught by its own test rather than only showing
//! up as an unrelated failure in the other.
//!
//! Since transport is shared, global JACK state (not scoped to this test's
//! private shm segment), this test must not run concurrently with anything
//! else that rolls transport on the same JACK server — see `SERIAL_TESTS` in
//! `tests/jack_server_fof.rs` for the same caveat there; this file has no
//! other tests to race against itself, but a full `cargo test` run does
//! execute test *binaries* concurrently, so this could still race against
//! that file's transport variants if run against the same live JACK server
//! at the same time.
//!
//! Not hermetic — like `tests/jack_server_fof.rs`, this requires a real JACK
//! server already running in the test environment.

use std::ffi::CString;
use std::f32::consts::FRAC_PI_2;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rfofs::fof::FofParams;
use rfofs::shm::{ClientShm, SHM_NAME_ENV};
use sndfile::{OpenOptions, ReadOptions, SndFileIO};

// ─────────────────────────────────────────────────────────────────────────────
// Harness plumbing — local copies of the patterns in tests/jack_server_fof.rs
// (can't be shared across test binaries without a tests/support/mod.rs).
// ─────────────────────────────────────────────────────────────────────────────

fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

/// Kills the wrapped child on drop, so a failing assertion (which unwinds
/// past any explicit cleanup) doesn't leak a JACK client / server process.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `shm_unlink`s the private control-plane segment on drop.
struct ShmCleanup(CString);

impl Drop for ShmCleanup {
    fn drop(&mut self) {
        unsafe { libc::shm_unlink(self.0.as_ptr()) };
    }
}

/// Stops the JACK transport on drop, so this test doesn't leave the shared,
/// system-wide transport rolling for other JACK clients afterwards.
struct StopTransportOnDrop<'a>(&'a jack::Client);

impl Drop for StopTransportOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.0.transport().stop();
    }
}

/// Polls `client`'s output ports matching `pattern` until at least two are
/// present that weren't in `existing` (i.e. belong to a newly-spawned
/// `rfofs`, however JACK ended up naming it if `rfofs` was already taken).
fn wait_for_new_ports(
    client: &jack::Client,
    pattern: &str,
    existing: &[String],
    timeout: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let found = client.ports(Some(pattern), None, jack::PortFlags::IS_OUTPUT);
        let new: Vec<String> = found.into_iter().filter(|p| !existing.contains(p)).collect();
        if new.len() >= 2 {
            return new;
        }
        if Instant::now() > deadline {
            panic!(
                "timed out waiting for a new rfofs's output ports matching {pattern:?}; \
                 only found {new:?} beyond the pre-existing {existing:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Scenario configuration
// ─────────────────────────────────────────────────────────────────────────────

/// Fixed onset-to-onset spacing, in samples — matches the task's "dt = 480
/// sample" spec directly rather than deriving it from wall-clock time, since
/// onset placement in this engine is entirely sample-domain (see
/// `FofParams::start_sample`'s doc comment in `src/fof.rs`).
const DT_SAMPLES: u64 = 480;

/// How many seconds' worth of onsets (at DT_SAMPLES spacing) to push.
const RECORD_SECS: f64 = 5.0;

/// How far short of the full expected gap the onset scanner jumps ahead
/// after recording a hit, per the task spec.
const JUMP_BACKOFF: u64 = 10;

/// Detection floor for "non-zero" — well above float rounding noise (silent
/// samples in this engine are exact `0.0`, see `RfofsEngine::process_block`'s
/// pre-zeroed scratch buffer) and well below a grain's full-amplitude first
/// sample.
const ONSET_THRESHOLD: f32 = 1e-3;

// ─────────────────────────────────────────────────────────────────────────────
// Onset detection
// ─────────────────────────────────────────────────────────────────────────────

/// Scans `samples` (interleaved, `n_channels` channels) for onsets: the
/// first frame whose magnitude exceeds `threshold` on any channel is
/// recorded, the scan resumes `jump` frames ahead of it, and this repeats
/// until the recording is exhausted. Returns the recorded frame indices, in
/// order.
fn find_onsets(samples: &[f32], n_channels: usize, threshold: f32, jump: usize) -> Vec<usize> {
    let n_frames = samples.len() / n_channels;
    let mut onsets = Vec::new();
    let mut search_from = 0usize;
    while search_from < n_frames {
        let hit = (search_from..n_frames)
            .find(|&fr| (0..n_channels).any(|ch| samples[fr * n_channels + ch].abs() > threshold));
        let Some(fr) = hit else { break };
        onsets.push(fr);
        search_from = fr + jump;
    }
    onsets
}

// ─────────────────────────────────────────────────────────────────────────────
// Test
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn fof_onsets_land_at_exact_sample_spacing_with_transport_clock_mode() {
    let _serial = serial_guard();

    let shm_name = format!("/rfofs_ctl_test_onset_timing_transport_{}", std::process::id());
    let _shm_cleanup = ShmCleanup(CString::new(shm_name.clone()).unwrap());
    // SAFETY: serialized by `serial_guard()` — no concurrent access to the
    // process environment from other tests in this binary.
    unsafe { std::env::set_var(SHM_NAME_ENV, &shm_name) };

    let (harness_client, _status) = jack::Client::new(
        "rfofs_test_harness_onset_timing_transport",
        jack::ClientOptions::NO_START_SERVER,
    )
    .expect("failed to open JACK client — is a JACK server running?");
    let existing_ports =
        harness_client.ports(Some("^rfofs.*:out_.*$"), None, jack::PortFlags::IS_OUTPUT);

    // Piped (not null) stdin: main.rs blocks on a final `read_line` to stay
    // alive, and closing/EOF-ing that would make it exit immediately.
    let _server = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_rfofs"))
            .env(SHM_NAME_ENV, &shm_name)
            .args(["--clock-mode", "transport"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn rfofs server"),
    );

    let mut new_ports = wait_for_new_ports(
        &harness_client,
        "^rfofs.*:out_.*$",
        &existing_ports,
        Duration::from_secs(10),
    );
    new_ports.sort();
    let client_name = new_ports[0].split(':').next().unwrap().to_string();

    let client_shm = ClientShm::attach().expect("failed to attach to rfofs control plane");
    let block = client_shm.block();
    let sample_rate = block.sample_rate();

    // `--clock-mode transport` only advances RfofsEngine::sample_clock while
    // transport is rolling (see src/clock.rs) — start it here, and stop it
    // again on return/panic so this test doesn't leave the shared, global
    // transport rolling afterwards.
    harness_client.transport().locate(0).expect("failed to locate transport");
    harness_client.transport().start().expect("failed to start transport");
    let _stop_transport = StopTransportOnDrop(&harness_client);

    // `alpha` fixed per spec; `fade_level` is derived so the envelope decays
    // to silence in about DT_SAMPLES / 2 samples, at whatever the server's
    // actual sample rate turns out to be (env(t) = exp(-alpha/sr * t), so
    // fade_level = exp(-alpha * target_decay_secs)).
    let alpha = 2765.0f32;
    let target_decay_secs = (DT_SAMPLES as f64 / 2.0) / sample_rate as f64;
    let fade_level = (-(alpha as f64) * target_decay_secs).exp() as f32;

    let n_fofs = (RECORD_SECS * sample_rate as f64 / DT_SAMPLES as f64).floor() as u64;
    assert!(n_fofs > 10, "sanity: expected a substantial number of FOFs, got {n_fofs}");

    let wav_path = format!(
        "{}/jack_probe_onset_timing_transport_{}.wav",
        env!("CARGO_TARGET_TMPDIR"),
        std::process::id()
    );
    let lead_secs = 0.3f64;
    let probe_duration_secs = lead_secs + RECORD_SECS + 0.5; // margin for the last grain's tail

    let probe = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_jack_probe"))
            .args([
                "--pattern",
                &format!("{client_name}:out_.*"),
                "--count",
                "2",
                "--duration",
                &probe_duration_secs.to_string(),
                "--output",
                &wav_path,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn jack_probe"),
    );

    // Let jack_probe finish registering + connecting its input ports (and
    // the transport actually start rolling) before scheduling onsets, so
    // recording has already started by the time the first one fires.
    std::thread::sleep(Duration::from_millis(300));

    // All n_fofs onsets are pushed up front, in increasing start_sample
    // order (satisfying queue.rs's producer contract) — this is safe even
    // though it's far beyond the wheel's admission horizon, because
    // `TimeWheelConsumer::drain_block_safe` defers (never drops) entries
    // that aren't yet within the admission window; they get admitted as the
    // server's live clock catches up to each one (see src/queue.rs). The
    // shm ring and wheel ingress ring (4096 slots each by default) both have
    // ample headroom for the few hundred entries this pushes.
    let t0 = block.next_block_sample() + (sample_rate as f64 * lead_secs) as u64;
    for i in 0..n_fofs {
        let start_sample = t0 + i * DT_SAMPLES;
        block
            .try_push_fof(FofParams {
                id: 0,
                start_sample,
                f: 1000.0,
                gliss: 0.0,
                phi: FRAC_PI_2,
                amp: 1.0,
                alpha,
                beta: 0.0,
                fade_level,
                fade_dur: 0.001,
                azm: 0.0,
                elev: 0.0,
                distance: 1.0,
            })
            .expect("fof request ring full — unexpected for a small, front-loaded push");
    }

    // jack_probe exits on its own once --duration elapses.
    let mut probe = probe;
    let status = probe.0.wait().expect("failed to wait on jack_probe");
    assert!(status.success(), "jack_probe exited with {status}");

    let mut snd = OpenOptions::ReadOnly(ReadOptions::Auto)
        .from_path(&wav_path)
        .expect("failed to open jack_probe's recorded wav");
    let n_channels = snd.get_channels();
    assert_eq!(n_channels, 2);
    let samples: Vec<f32> =
        SndFileIO::<f32>::read_all_to_vec(&mut snd).expect("failed to read recorded samples");
    let _ = std::fs::remove_file(&wav_path);

    assert!(!samples.is_empty(), "recorded wav should contain samples");
    assert!(
        samples.iter().all(|s| s.is_finite()),
        "recorded audio contains a non-finite sample (NaN/Inf)"
    );

    let jump = (DT_SAMPLES - JUMP_BACKOFF) as usize;
    let onsets = find_onsets(&samples, n_channels, ONSET_THRESHOLD, jump);

    println!(
        "fof_onsets_land_at_exact_sample_spacing_with_transport_clock_mode: pushed {n_fofs} FOFs, detected {} onsets",
        onsets.len()
    );
    assert_eq!(
        onsets.len(),
        n_fofs as usize,
        "expected exactly {n_fofs} onsets (one per pushed FOF) — a mismatch means grains were \
         dropped/merged (admission rejection) or spuriously detected (decay overlap)"
    );

    let diffs: Vec<i64> = onsets.windows(2).map(|w| w[1] as i64 - w[0] as i64).collect();
    let max_error = diffs.iter().map(|&d| (d - DT_SAMPLES as i64).abs()).max().unwrap_or(0);
    let mean_error: f64 =
        diffs.iter().map(|&d| (d - DT_SAMPLES as i64).abs() as f64).sum::<f64>() / diffs.len() as f64;
    println!(
        "fof_onsets_land_at_exact_sample_spacing_with_transport_clock_mode: max_error={max_error} samples, mean_error={mean_error:.4} samples"
    );

    for (i, &d) in diffs.iter().enumerate() {
        assert_eq!(
            d, DT_SAMPLES as i64,
            "onset spacing error between onsets {i} and {}: expected {DT_SAMPLES} samples, got {d} \
             (onset[{i}]={}, onset[{}]={})",
            i + 1,
            onsets[i],
            i + 1,
            onsets[i + 1]
        );
    }
}
