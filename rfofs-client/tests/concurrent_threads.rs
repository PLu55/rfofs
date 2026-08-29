//! Integration test proving `rfofs::shm`'s lock-free multi-producer `Ring`
//! plus the server's `FofReorderQueue` (see `rfofs::queue`) together make
//! concurrent [`rfofs_add_fof`] calls from multiple threads on one handle
//! safe — the scenario a client with several independently-scheduling
//! threads (e.g. Plums) needs.
//!
//! Spawns a private `rfofs` server, then hammers it with `rfofs_add_fof`
//! calls from several threads at once, each computing its own
//! `start_sample` independently (so arrival order at the shared-memory ring
//! is not guaranteed to match `start_sample` order — exactly the condition
//! that used to risk both memory corruption and spurious `TooLate`
//! rejections). Not crashing/hanging is the baseline guarantee; when the
//! spawned server was built with `--features statistics`, this also
//! verifies every submitted FOF was admitted exactly once with zero
//! spurious rejections.
//!
//! Like `tests/jack_server_fof.rs` in the `rfofs` package, this is **not**
//! hermetic: it requires a real JACK server already running in the test
//! environment — the spawned `rfofs` binary opens its own JACK client
//! regardless of what this test does.

use std::ffi::CString;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rfofs::shm::SHM_NAME_ENV;
use rfofs_client::{
    rfofs_add_fof, rfofs_connect, rfofs_disconnect, rfofs_get_stats, rfofs_next_block_sample,
    rfofs_sample_rate, rfofs_stats_enabled, ClientHandle, RfofsStats, RFOFS_MAX_SLOTS,
};

/// Kills the spawned server on drop, so a failing assertion doesn't leak a
/// JACK client / server process.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `shm_unlink`s the private control-plane segment on drop — POSIX shared
/// memory outlives the process that created it, so this test's uniquely-
/// named segment would otherwise accumulate in `/dev/shm` across runs.
struct ShmCleanup(CString);

impl Drop for ShmCleanup {
    fn drop(&mut self) {
        unsafe { libc::shm_unlink(self.0.as_ptr()) };
    }
}

/// `*mut ClientHandle` isn't `Send` on its own (raw pointers never are), but
/// `rfofs_add_fof` is documented safe to call concurrently from multiple
/// threads on the same handle — this thin wrapper asserts that to the type
/// system, same as `rfofs-client/examples/shm_client_smoke.rs`.
struct SendHandle(*mut ClientHandle);
unsafe impl Send for SendHandle {}

/// Locates the `rfofs` binary built alongside this test.
///
/// `env!("CARGO_BIN_EXE_rfofs")` (as `tests/jack_server_fof.rs` in the
/// `rfofs` package itself uses) only works for binaries of the *same*
/// package as the test — `rfofs` is a dependency of `rfofs-client`, not
/// this package, so Cargo doesn't set that variable here. Both packages
/// share one workspace `target/` directory, though, so the binary sits
/// right next to this test's own executable once you step out of `deps/`.
fn rfofs_bin_path() -> std::path::PathBuf {
    let mut path = std::env::current_exe().expect("failed to resolve current test executable path");
    path.pop(); // this test binary's own file name
    if path.ends_with("deps") {
        path.pop(); // .../target/<profile>/deps -> .../target/<profile>
    }
    path.push(if cfg!(windows) { "rfofs.exe" } else { "rfofs" });
    path
}

#[test]
fn concurrent_threads_submit_fofs_without_corruption_or_loss() {
    let shm_name = format!("/rfofs_ctl_test_concurrent_{}", std::process::id());
    let _shm_cleanup = ShmCleanup(CString::new(shm_name.clone()).unwrap());
    // SAFETY: this test binary has exactly one test, so there's no
    // concurrent access to the process environment from a sibling test.
    unsafe { std::env::set_var(SHM_NAME_ENV, &shm_name) };

    // A generous --slot-capacity: this test's ~400 FOFs land within a
    // narrow start_sample spread (see below), which — at a small JACK
    // block size — could otherwise concentrate more onsets into one wheel
    // slot than the CLI default (64) allows, rejecting some as SlotFull
    // for a reason unrelated to what this test is actually checking.
    let _server = KillOnDrop(
        Command::new(rfofs_bin_path())
            .env(SHM_NAME_ENV, &shm_name)
            .args(["--slot-capacity", "512"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn rfofs server — did `cargo build --bin rfofs` run first?"),
    );

    let handle = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let h = rfofs_connect();
            if !h.is_null() {
                break h;
            }
            assert!(Instant::now() < deadline, "timed out connecting to spawned rfofs");
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let sample_rate = unsafe { rfofs_sample_rate(handle) };
    let now = unsafe { rfofs_next_block_sample(handle) };
    // Generous headroom vs. the time it takes ~400 IPC calls to complete,
    // plus the bridging thread's poll latency — same order of magnitude as
    // tests/jack_server_fof.rs's single-onset headroom.
    let headroom = (sample_rate * 0.5) as u64;

    const N_THREADS: u64 = 8;
    const PER_THREAD: u64 = 50;
    const TOTAL: u64 = N_THREADS * PER_THREAD;

    let send_handle = SendHandle(handle);
    let threads: Vec<_> = (0..N_THREADS)
        .map(|t| {
            let send_handle = SendHandle(send_handle.0);
            std::thread::spawn(move || {
                // Rebind the whole value first so the closure captures
                // `send_handle` as a unit (relying on `SendHandle`'s `Send`
                // impl) rather than Rust 2021's disjoint field capture
                // reaching straight through to the non-Send raw pointer.
                let send_handle = send_handle;
                let handle = send_handle.0;
                for i in 0..PER_THREAD {
                    // Interleaved across threads: thread t's i-th onset and
                    // thread (t+1)'s i-th onset land close together in
                    // start_sample regardless of which thread's OS
                    // scheduling slot actually runs first — the condition
                    // that used to risk both ring corruption and spurious
                    // TooLate admission failures.
                    let start = now + headroom + i * (N_THREADS * 4) + t * 4;
                    let rc = unsafe {
                        rfofs_add_fof(
                            handle, 0, /* id: fire-and-forget */
                            start, 440.0, 0.0, 0.0, 0.2, 8.0, 0.01, 0.001, 0.01, 0.0, 0.0, 1.0,
                        )
                    };
                    assert_eq!(rc, 0, "thread {t} rfofs_add_fof({i}) failed: {rc}");
                }
            })
        })
        .collect();
    for t in threads {
        t.join().expect("submitting thread panicked");
    }

    // Give the bridging thread's FofReorderQueue time to drain everything
    // into the wheel — horizon-bound, so this settles quickly.
    std::thread::sleep(Duration::from_millis(500));

    if unsafe { rfofs_stats_enabled(handle) } {
        let mut stats = RfofsStats {
            too_late: 0,
            too_early: 0,
            slot_full: 0,
            queue_size: 0,
            add_fof_calls: 0,
            n_slots: 0,
            slot_offset_histogram: [0; RFOFS_MAX_SLOTS],
            max_slot_occupancy: 0,
            ingress_max_usage: 0,
            reorder_rejected: 0,
        };
        unsafe { rfofs_get_stats(handle, &mut stats, std::mem::size_of::<RfofsStats>()) };

        assert_eq!(
            stats.add_fof_calls, TOTAL,
            "every rfofs_add_fof call must reach the server's counter exactly once — a lower \
             count would indicate the shared-memory ring lost a concurrent write"
        );
        assert_eq!(
            stats.too_late, 0,
            "no onset should be misclassified as too_late from out-of-order arrival — this is \
             exactly what FofReorderQueue exists to prevent"
        );
        assert_eq!(stats.too_early, 0, "all onsets were scheduled well within the wheel's horizon");
        assert_eq!(stats.slot_full, 0, "--slot-capacity 512 comfortably covers this test's load");
        assert_eq!(
            stats.reorder_rejected, 0,
            "the reorder queue's capacity (--ingress-capacity) comfortably covers this test's load"
        );

        let admitted: u64 = stats.slot_offset_histogram.iter().sum();
        assert_eq!(
            admitted, TOTAL,
            "every submitted FOF must be admitted into the wheel exactly once — a mismatch here \
             would indicate lost or duplicated entries from a concurrent-writer race"
        );
    } else {
        eprintln!(
            "rfofs was built without --features statistics; skipping stats-based assertions \
             (the concurrent submission above still exercised the code path without crashing \
             or hanging, which is this test's baseline guarantee either way)"
        );
    }

    unsafe { rfofs_disconnect(handle) };
}
