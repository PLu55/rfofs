//! Benchmark for the client-side cost of [`rfofs_add_fof`] itself — the
//! null check, `FofParams` construction, and the underlying shared-memory
//! `Ring::try_push` — in isolation from the server (no real `rfofs`/JACK
//! process is spawned; a private control-plane segment is created directly
//! via `rfofs::shm::ServerShm::create`, the same segment `rfofs_connect`
//! attaches to).
//!
//! Two groups:
//!
//!  1. `single_threaded` — one thread calling `rfofs_add_fof` back to back,
//!     the uncontended baseline cost.
//!  2. `contended` — `N` threads calling `rfofs_add_fof` concurrently on
//!     the *same* handle, across a few values of `N`, to show how aggregate
//!     throughput scales with concurrent producers on `rfofs::shm`'s
//!     lock-free multi-producer `Ring`.
//!
//! This bench originally existed to diagnose a real regression: an earlier
//! version of `rfofs-client` serialized concurrent calls through a
//! per-`ClientHandle` mutex (`Ring` was single-producer-only at the time),
//! and this `contended` group caught aggregate throughput *dropping* as
//! thread count rose (63.2 Melem/s at N=1 down to 8.9 at N=8) — real
//! mutex/futex contention, not thread-spawn overhead. `Ring` is now a
//! lock-free multi-producer queue (see its doc comment in `rfofs::shm`) and
//! this group is the regression guard for that: aggregate throughput should
//! not regress with thread count the way it did under the mutex.
//!
//! Both fully drain the shm ring once *before* each measured batch, then
//! push a bounded number of items — small enough to always fit within the
//! ring's fixed capacity for every case tested — with nothing draining
//! concurrently, rather than draining continuously alongside producers
//! during the timed region itself. The latter was tried first and had two
//! problems: at high thread counts the single drainer thread couldn't keep
//! up with several producers racing at once, so the numbers ended up
//! measuring drain-side throughput instead of producer-side `Ring`
//! contention; and it introduced real deadlock risk (a panicking producer
//! thread could leave the drainer's stop signal never set, and
//! `std::thread::scope` can't finish unwinding a panic until every spawned
//! thread — including a still-spinning drainer — has been joined).

use std::ffi::CString;
use std::time::{Duration, Instant};

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rfofs::clock::RFOFS_CLOCK_JACK_FRAME_TIME;
use rfofs::shm::{ServerShm, SHM_NAME_ENV};
use rfofs_client::{rfofs_add_fof, rfofs_connect, rfofs_disconnect, ClientHandle};

/// `shm_unlink`s the private control-plane segment on drop — POSIX shared
/// memory outlives the process that created it, so a fixed name reused
/// across bench runs would otherwise accumulate in `/dev/shm`.
struct ShmCleanup(CString);

impl Drop for ShmCleanup {
    fn drop(&mut self) {
        unsafe { libc::shm_unlink(self.0.as_ptr()) };
    }
}

/// Creates a private control-plane segment (no JACK/real `rfofs` process
/// needed — `ServerShm::create` is just `shm_open`+`mmap`) and a real
/// `ClientHandle` attached to it, exactly as `rfofs_connect()` would after
/// a real `rfofs` published it.
fn setup(label: &str) -> (ShmCleanup, ServerShm, *mut ClientHandle) {
    let shm_name = format!("/rfofs_ctl_bench_add_fof_{label}_{}", std::process::id());
    let cleanup = ShmCleanup(CString::new(shm_name.clone()).unwrap());
    // SAFETY: each bench function calls this once, and criterion runs
    // bench functions within one process sequentially, not concurrently.
    unsafe { std::env::set_var(SHM_NAME_ENV, &shm_name) };

    let server = ServerShm::create(48_000.0, 256, RFOFS_CLOCK_JACK_FRAME_TIME, 8)
        .expect("failed to create private control-plane segment");

    let handle = rfofs_connect();
    assert!(!handle.is_null(), "rfofs_connect failed against a freshly-created private segment");

    (cleanup, server, handle)
}

#[allow(clippy::too_many_arguments)]
unsafe fn add_fof(handle: *mut ClientHandle, i: u64) -> i32 {
    unsafe {
        rfofs_add_fof(
            handle, 0, /* id: fire-and-forget */
            black_box(i), 440.0, 0.0, 0.0, 0.5, 10.0, 0.01, 0.001, 0.01, 0.0, 0.0, 1.0,
        )
    }
}

const FOF_SIZES: &[usize] = &[100];

/// Uncontended baseline: one thread, back-to-back calls.
fn bench_single_threaded(c: &mut Criterion) {
    let (_cleanup, server, handle) = setup("single");

    let mut group = c.benchmark_group("rfofs_add_fof/single_threaded");
    for &n in FOF_SIZES {
        group.throughput(Throughput::Elements(n as u64));
        group.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, &n| {
            // Explicit `iter_custom` rather than `iter_batched`: with
            // `BatchSize::SmallInput`/`LargeInput`, criterion is free to
            // group several `n`-item routine calls under one `setup()`
            // call to amortize measurement overhead — which silently let
            // the ring (capacity 4096) actually fill after ~41 reps and
            // start hitting the much cheaper "full" fast-reject path
            // instead of a real push for the rest of the sample (caught by
            // the `assert_eq!` below during development). Switching to
            // `BatchSize::PerIteration` "fixed" that but made criterion
            // time every individual iteration's wall-clock cost separately
            // — at this call's tens-of-nanoseconds real cost, the
            // `Instant::now()` overhead of doing that dominates and blew
            // calibration up to a de-facto hang. `iter_custom` sidesteps
            // both: full control over exactly one drain-then-push cycle per
            // loop iteration, with one `Instant` pair timing the whole
            // batch of `n` pushes together (matching `bench_contended`,
            // which already uses this same pattern for the same reason).
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    while server.block().try_pop_fof().is_some() {}
                    let start = Instant::now();
                    for i in 0..n as u64 {
                        let rc = black_box(unsafe { add_fof(handle, i) });
                        assert_eq!(rc, 0, "ring unexpectedly full mid-batch — measuring the wrong path");
                    }
                    total += start.elapsed();
                }
                total
            })
        });
    }
    group.finish();

    unsafe { rfofs_disconnect(handle) };
}

const THREAD_COUNTS: &[usize] = &[1, 2, 4, 8];
// Sized so `n_threads * CALLS_PER_THREAD` always fits well within the
// ring's fixed capacity (4096, private to `shm.rs`) for every
// `THREAD_COUNTS` value tested (8 * 500 = 4000) — so nothing needs to drain
// *during* the timed region at all. An earlier version of this bench tried
// to keep draining continuously (via a background thread) while producers
// ran, to allow an unbounded call count per thread; that measured how fast
// a single consumer thread could keep up with `N` producers instead of the
// producer-side contention this bench actually wants to show (aggregate
// throughput was consumer-drain-rate-bound, not `Ring`-claim-bound), and
// carried real deadlock risk (a panic in a producer thread before the
// drainer's stop signal was set meant `thread::scope` could never finish
// joining the still-spinning drainer). Draining once before each iteration
// and letting producers race with nothing concurrently popping sidesteps
// both problems and directly isolates producer-side `Ring` contention.
const CALLS_PER_THREAD: u64 = 500;

/// `N` threads calling `rfofs_add_fof` concurrently on the same handle —
/// exercising `rfofs::shm`'s lock-free multi-producer `Ring`. Reports
/// aggregate throughput (all `N` threads' calls combined) per `N`, so
/// scaling can be read off directly against the single-threaded baseline
/// above (`N=1` here is a cross-check against it, modulo thread spawn/join
/// overhead — see `single_threaded`'s much larger per-batch call count for
/// why that overhead doesn't dominate there but is more visible here).
fn bench_contended(c: &mut Criterion) {
    let (_cleanup, server, handle) = setup("contended");
    let handle_addr = handle as usize;

    let mut group = c.benchmark_group("rfofs_add_fof/contended");
    for &n_threads in THREAD_COUNTS {
        group.throughput(Throughput::Elements(n_threads as u64 * CALLS_PER_THREAD));
        group.bench_with_input(BenchmarkId::from_parameter(n_threads), &n_threads, |b, &n_threads| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    while server.block().try_pop_fof().is_some() {}

                    let elapsed = std::thread::scope(|scope| {
                        let start = Instant::now();
                        let producers: Vec<_> = (0..n_threads)
                            .map(|_| {
                                scope.spawn(move || {
                                    // Raw pointers aren't Send; a plain
                                    // usize round-trip sidesteps that —
                                    // rfofs_add_fof is documented safe to
                                    // call concurrently from multiple
                                    // threads on the same handle.
                                    let handle = handle_addr as *mut ClientHandle;
                                    for i in 0..CALLS_PER_THREAD {
                                        let rc = black_box(unsafe { add_fof(handle, i) });
                                        assert_eq!(
                                            rc, 0,
                                            "ring unexpectedly full — CALLS_PER_THREAD * \
                                             THREAD_COUNTS must stay within the ring's capacity"
                                        );
                                    }
                                })
                            })
                            .collect();
                        for p in producers {
                            p.join().unwrap();
                        }
                        start.elapsed()
                    });
                    total += elapsed;
                }
                total
            });
        });
    }
    group.finish();

    unsafe { rfofs_disconnect(handle) };
}

criterion_group!(benches, bench_single_threaded, bench_contended);
criterion_main!(benches);
