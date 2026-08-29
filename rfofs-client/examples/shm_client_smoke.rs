//! Manual end-to-end smoke test for the shared-memory control plane.
//!
//! Run `cargo run --release` in the rfofs crate first (starts the JACK
//! process and creates the control-plane shm segment), then in a second
//! terminal run:
//!
//!   cargo run --release -p rfofs-client --example shm_client_smoke
//!
//! This connects, submits a FOF (audible if rfofs's JACK ports are routed
//! to an output), submits a kill for a tracked id, and prints live stats.
//! Run it *without* rfofs running first to confirm rfofs_connect() fails
//! gracefully (returns null) instead of crashing.

use rfofs_client::{
    rfofs_add_fof, rfofs_block_size, rfofs_clock_mode, rfofs_connect, rfofs_disconnect,
    rfofs_get_stats, rfofs_kill, rfofs_next_block_sample, rfofs_reset_stats, rfofs_sample_rate,
    rfofs_set_clock_mode, rfofs_stats_enabled, ClientHandle, RfofsStats,
    RFOFS_CLOCK_JACK_FRAME_TIME, RFOFS_CLOCK_JACK_TRANSPORT, RFOFS_MAX_SLOTS,
};

/// `*mut ClientHandle` isn't `Send` on its own (raw pointers never are), but
/// `rfofs_add_fof`/`rfofs_kill` are documented as safe to call concurrently
/// from multiple threads on the same handle (see the crate doc comment) —
/// this thin wrapper just asserts that to the type system for this example.
struct SendHandle(*mut ClientHandle);
unsafe impl Send for SendHandle {}

fn main() {
    let handle = rfofs_connect();
    if handle.is_null() {
        eprintln!("rfofs_connect failed — is rfofs running (cargo run --release)?");
        std::process::exit(1);
    }
    println!("connected to running rfofs");
    let sample_rate = unsafe { rfofs_sample_rate(handle) };
    let block_size = unsafe { rfofs_block_size(handle) };
    let clock_mode = unsafe { rfofs_clock_mode(handle) };
    let clock_mode_name = match clock_mode {
        RFOFS_CLOCK_JACK_FRAME_TIME => "jack-frame-time",
        RFOFS_CLOCK_JACK_TRANSPORT => "jack-transport",
        _ => "unknown",
    };
    println!(
        "server sample_rate={sample_rate} block_size={block_size} clock_mode={clock_mode} ({clock_mode_name})"
    );

    // Flip the clock mode and back, to demonstrate a client can switch it
    // live (not just read it back) — see rfofs::shm::SharedControlBlock::
    // set_clock_mode. Takes effect on the server's next process block.
    let other_mode = if clock_mode == RFOFS_CLOCK_JACK_FRAME_TIME {
        RFOFS_CLOCK_JACK_TRANSPORT
    } else {
        RFOFS_CLOCK_JACK_FRAME_TIME
    };
    let rc = unsafe { rfofs_set_clock_mode(handle, other_mode) };
    println!("rfofs_set_clock_mode({other_mode}) -> {rc}");
    let rc = unsafe { rfofs_set_clock_mode(handle, clock_mode) };
    println!("rfofs_set_clock_mode({clock_mode}) (restored) -> {rc}");

    // start_sample is an absolute sample count on the *server's* clock, not
    // relative to when this client connects — the server has typically been
    // running for a while already, so submitting start_sample=0 lands the
    // FOF in the wheel long after that deadline has passed (rejected as
    // too_late). Anchor off the server's live clock instead, with enough
    // headroom (~0.2s) to absorb the bridging thread's poll latency.
    let now = unsafe { rfofs_next_block_sample(handle) };
    let headroom = (sample_rate * 0.2) as u64;
    let start_sample = now + headroom;

    // Fire-and-forget FOF, audible ~0.2s from now if routed to an output.
    let rc = unsafe {
        rfofs_add_fof(
            handle, 0, /* id */
            start_sample,
            440.0, 0.0, 0.0, 0.5, 10.0, 0.01, 0.001, 0.01, 0.0, 0.0, 1.0,
        )
    };
    println!("rfofs_add_fof (fire-and-forget) -> {rc}");

    // Tracked FOF (id = 42) immediately followed by a kill request.
    let rc = unsafe {
        rfofs_add_fof(
            handle, 42, start_sample, 220.0, 0.0, 0.0, 0.5, 2.0, 0.01, 0.001, 0.01, 0.0, 0.0, 1.0,
        )
    };
    println!("rfofs_add_fof (id=42) -> {rc}");
    let rc = unsafe { rfofs_kill(handle, 42, 0.05) };
    println!("rfofs_kill (id=42) -> {rc}");

    // Concurrent submission from multiple threads on the same handle — the
    // scenario this crate's push locks + the server's FofReorderQueue exist
    // for (see the crate doc comment). Each thread computes its own
    // start_sample independently, so arrival order at the shm ring is not
    // guaranteed to match start_sample order; that's expected to be
    // corrected server-side, not by this client.
    let send_handle = SendHandle(handle);
    let threads: Vec<_> = (0..4)
        .map(|t| {
            let send_handle = SendHandle(send_handle.0);
            std::thread::spawn(move || {
                // Rebind the whole value first so the closure captures
                // `send_handle` as a unit (relying on `SendHandle`'s `Send`
                // impl) rather than Rust 2021's disjoint field capture
                // reaching straight through to the non-Send raw pointer.
                let send_handle = send_handle;
                let handle = send_handle.0;
                for i in 0..20u64 {
                    let start = start_sample + headroom + (t * 20 + i) * 100;
                    let rc = unsafe {
                        rfofs_add_fof(
                            handle, 0, /* id */
                            start, 330.0, 0.0, 0.0, 0.2, 5.0, 0.01, 0.001, 0.01, 0.0, 0.0, 1.0,
                        )
                    };
                    if rc != 0 {
                        eprintln!("thread {t} rfofs_add_fof({i}) -> {rc}");
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    println!("concurrent submission from 4 threads completed (80 FOFs total)");

    std::thread::sleep(std::time::Duration::from_millis(400));

    let stats_enabled = unsafe { rfofs_stats_enabled(handle) };
    println!("rfofs_stats_enabled -> {stats_enabled}");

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
    let rc = unsafe { rfofs_get_stats(handle, &mut stats, std::mem::size_of::<RfofsStats>()) };
    println!(
        "rfofs_get_stats -> {rc}: too_late={} too_early={} slot_full={} queue_size={} \
         add_fof_calls={} n_slots={} max_slot_occupancy={} ingress_max_usage={} reorder_rejected={}",
        stats.too_late,
        stats.too_early,
        stats.slot_full,
        stats.queue_size,
        stats.add_fof_calls,
        stats.n_slots,
        stats.max_slot_occupancy,
        stats.ingress_max_usage,
        stats.reorder_rejected
    );
    // Only print non-zero buckets — most of the histogram's RFOFS_MAX_SLOTS
    // buckets will be empty for a smoke test this short.
    for (i, count) in stats.slot_offset_histogram.iter().enumerate() {
        if *count > 0 {
            println!("  slot_offset_histogram[{i}] = {count}");
        }
    }

    let rc = unsafe { rfofs_reset_stats(handle) };
    println!("rfofs_reset_stats -> {rc}");
    let rc = unsafe { rfofs_get_stats(handle, &mut stats, std::mem::size_of::<RfofsStats>()) };
    println!(
        "rfofs_get_stats (post-reset) -> {rc}: too_late={} too_early={} slot_full={} \
         queue_size={} add_fof_calls={} n_slots={}",
        stats.too_late,
        stats.too_early,
        stats.slot_full,
        stats.queue_size,
        stats.add_fof_calls,
        stats.n_slots
    );

    unsafe { rfofs_disconnect(handle) };
    println!("disconnected");
}
