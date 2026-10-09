//! C-ABI bindings for `rfofs`'s offline renderer.
//!
//! Lets non-Rust callers (e.g. Racket via FFI) render FOFs to a sound file
//! with the same engine and panning as the live `rfofs` server, without a
//! running server or JACK: see `rfofs::offline::OfflineRenderer`.
//!
//! A job is opened with [`rfofs_offline_open`], fed with
//! [`rfofs_offline_add_fof`] and finished with [`rfofs_offline_close`].
//! FOFs may be added in any order: they are buffered in the job and
//! rendered, sorted by start time, when it is closed — the renderer itself
//! wants them in non-decreasing `start_sample` order. All of the rendering
//! therefore happens in `rfofs_offline_close`.
//!
//! A job is not thread-safe: use it from one thread at a time.

use std::ffi::{CStr, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};

use rfofs::fof::FofParams;
use rfofs::{OfflineAddError, OfflineRenderer, PanMode};

/// Opaque handle returned by [`rfofs_offline_open`].
pub struct OfflineHandle {
    renderer: OfflineRenderer,
    channels: u32,
    fofs: Vec<FofParams>,
}

/// The library's name and version, e.g. `"rfofs-offline 0.2.0"`: a static,
/// NUL-terminated string the caller must not free.
#[unsafe(no_mangle)]
pub extern "C" fn rfofs_offline_version() -> *const c_char {
    concat!("rfofs-offline ", env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Open `path` for writing (WAV, 32-bit float) and start an offline job.
///
/// `mode` is the panning mode in the notation of the server's `-m` option:
/// `mono`, `stereo`, or `ambiO<n>D<2|3>[R<0|1>]` (e.g. `ambiO1D3R1`); it
/// fixes the file's channel count (see [`rfofs_offline_channels`]).
/// Ambisonic output is AmbiX, as the server's. `block_size` is the number of
/// frames rendered at a time.
///
/// Returns null if `path` or `mode` is null or not UTF-8, if `mode` is not
/// a known mode, if `sample_rate` or `block_size` is not positive, or if the
/// file cannot be opened.
///
/// # Safety
/// `path` and `mode` must each be null or point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_offline_open(
    path: *const c_char,
    sample_rate: f32,
    mode: *const c_char,
    block_size: u32,
) -> *mut OfflineHandle {
    if path.is_null() || mode.is_null() || !(sample_rate > 0.0) || block_size == 0 {
        return std::ptr::null_mut();
    }
    let (Ok(path), Ok(mode)) =
        (unsafe { CStr::from_ptr(path) }.to_str(), unsafe { CStr::from_ptr(mode) }.to_str())
    else {
        return std::ptr::null_mut();
    };
    let Some(pan_mode) = PanMode::parse_cli(mode) else { return std::ptr::null_mut() };

    let opened = catch_unwind(|| OfflineRenderer::open(path, sample_rate, pan_mode, block_size as usize));
    match opened {
        Ok(Ok(renderer)) => Box::into_raw(Box::new(OfflineHandle {
            renderer,
            channels: pan_mode.channel_count() as u32,
            fofs: Vec::new(),
        })),
        _ => std::ptr::null_mut(),
    }
}

/// The number of channels of the job's file. Returns 0 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by
/// [`rfofs_offline_open`] that hasn't yet been passed to
/// [`rfofs_offline_close`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_offline_channels(handle: *mut OfflineHandle) -> u32 {
    let Some(handle) = (unsafe { handle.as_ref() }) else { return 0 };
    handle.channels
}

/// Add a FOF to the job. Field meanings match `rfofs::fof::FofParams`
/// exactly (see that type's doc comments), and the argument order is that of
/// `rfofs-client`'s `rfofs_add_fof` without its `id`. `start_sample` counts
/// from the start of the file. FOFs may be added in any order; nothing is
/// rendered until [`rfofs_offline_close`].
///
/// Returns 0 on success, -1 if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by
/// [`rfofs_offline_open`] that hasn't yet been passed to
/// [`rfofs_offline_close`].
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn rfofs_offline_add_fof(
    handle: *mut OfflineHandle,
    start_sample: u64,
    f: f32,
    gliss: f32,
    phi: f32,
    amp: f32,
    alpha: f32,
    beta: f32,
    fade_level: f32,
    fade_dur: f32,
    azm: f32,
    elev: f32,
    distance: f32,
) -> i32 {
    let Some(handle) = (unsafe { handle.as_mut() }) else { return -1 };
    handle.fofs.push(FofParams {
        id: 0,
        start_sample,
        f,
        gliss,
        phi,
        amp,
        alpha,
        beta,
        fade_level,
        fade_dur,
        azm,
        elev,
        distance,
    });
    0
}

/// Render the job's FOFs, close the file and release the handle. `handle`
/// must not be used again after this call.
///
/// The file runs until every FOF has decayed, and is at least `min_samples`
/// frames long (rounded up to a whole block).
///
/// Returns the number of FOFs that were dropped because more of them start
/// within one block than the renderer's queue holds (0 when all were
/// rendered), -1 if `handle` is null, or -2 if rendering failed (e.g. a
/// write error); the file is then incomplete.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by
/// [`rfofs_offline_open`] that hasn't already been passed to
/// `rfofs_offline_close` (no double-free).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rfofs_offline_close(handle: *mut OfflineHandle, min_samples: u64) -> i64 {
    if handle.is_null() {
        return -1;
    }
    let OfflineHandle { mut renderer, mut fofs, .. } = *unsafe { Box::from_raw(handle) };

    // The renderer wants non-decreasing start times; a stable sort keeps
    // FOFs that start together in the order they were added.
    fofs.sort_by_key(|fof| fof.start_sample);

    let rendered = catch_unwind(AssertUnwindSafe(move || {
        let mut dropped = 0i64;
        for fof in fofs {
            match renderer.try_add_fof(fof) {
                Ok(()) => {}
                Err(OfflineAddError::QueueFull) => dropped += 1,
                Err(OfflineAddError::NotMonotonic) => unreachable!("fofs are sorted"),
            }
        }
        renderer.advance_to(min_samples);
        renderer.close();
        dropped
    }));
    rendered.unwrap_or(-2)
}
