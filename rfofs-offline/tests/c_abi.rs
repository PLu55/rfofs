//! Integration tests of the C ABI: render through `rfofs_offline_*` and read
//! the file back.

use std::ffi::CString;

use rfofs_offline::{
    rfofs_offline_add_fof, rfofs_offline_channels, rfofs_offline_close, rfofs_offline_open,
    rfofs_offline_version,
};
use sndfile::{OpenOptions, ReadOptions, SndFileIO};

const SAMPLE_RATE: usize = 48_000;
const BLOCK_SIZE: u32 = 512;

fn tmp_path(name: &str) -> String {
    format!("{}/{name}", env!("CARGO_TARGET_TMPDIR"))
}

/// Reads `path` back as (channel count, per-channel samples).
fn read_channels(path: &str) -> (usize, Vec<Vec<f32>>) {
    let mut snd = OpenOptions::ReadOnly(ReadOptions::Auto).from_path(path).expect("reopen wav");
    assert_eq!(snd.get_samplerate(), SAMPLE_RATE);
    let n = snd.get_channels();
    let interleaved: Vec<f32> = SndFileIO::<f32>::read_all_to_vec(&mut snd).expect("read wav");
    let mut channels = vec![Vec::new(); n];
    for frame in interleaved.chunks(n) {
        for (ch, s) in frame.iter().enumerate() {
            channels[ch].push(*s);
        }
    }
    (n, channels)
}

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

/// Adds a short FOF straight ahead (azm = elev = 0) at `start_sample`.
unsafe fn add(handle: *mut rfofs_offline::OfflineHandle, start_sample: u64, f: f32) -> i32 {
    unsafe {
        rfofs_offline_add_fof(
            handle, start_sample, f, 0.0, 0.0, 0.5, 30.0, 0.005, 0.001, 0.01, 0.0, 0.0, 0.0,
        )
    }
}

#[test]
fn version_names_the_library() {
    let version = unsafe { std::ffi::CStr::from_ptr(rfofs_offline_version()) };
    assert!(version.to_str().unwrap().starts_with("rfofs-offline "));
}

#[test]
fn renders_out_of_order_fofs_as_ambix() {
    let path = tmp_path("c_abi_ambix.wav");
    let c_path = CString::new(path.clone()).unwrap();
    let mode = CString::new("ambiO1D3R1").unwrap();

    let handle = unsafe { rfofs_offline_open(c_path.as_ptr(), SAMPLE_RATE as f32, mode.as_ptr(), BLOCK_SIZE) };
    assert!(!handle.is_null());
    assert_eq!(unsafe { rfofs_offline_channels(handle) }, 8);

    // Latest first: the job sorts them.
    for start in [72_000u64, 24_000, 48_000, 0] {
        assert_eq!(unsafe { add(handle, start, 440.0) }, 0);
    }
    assert_eq!(unsafe { rfofs_offline_close(handle, 0) }, 0);

    let (n, channels) = read_channels(&path);
    assert_eq!(n, 8);
    // Every FOF is in the file: sound around each start.
    for start in [0usize, 24_000, 48_000, 72_000] {
        assert!(rms(&channels[0][start..start + 2_400]) > 0.01, "silent at {start}");
    }
    // AmbiX (ACN, SN3D), straight ahead: W and X carry the signal alike,
    // Y and Z nothing.
    let (w, y, z, x) = (rms(&channels[0]), rms(&channels[1]), rms(&channels[2]), rms(&channels[3]));
    assert!(w > 0.001);
    assert!((w - x).abs() < 1e-6 * w.max(1.0), "W {w} != X {x}");
    assert!(y < 1e-6 && z < 1e-6, "Y {y}, Z {z}");
}

#[test]
fn file_is_at_least_min_samples_long() {
    let path = tmp_path("c_abi_min_samples.wav");
    let c_path = CString::new(path.clone()).unwrap();
    let mode = CString::new("stereo").unwrap();

    let handle = unsafe { rfofs_offline_open(c_path.as_ptr(), SAMPLE_RATE as f32, mode.as_ptr(), BLOCK_SIZE) };
    assert!(!handle.is_null());
    assert_eq!(unsafe { add(handle, 0, 440.0) }, 0);
    assert_eq!(unsafe { rfofs_offline_close(handle, 96_000) }, 0);

    let (n, channels) = read_channels(&path);
    assert_eq!(n, 2);
    assert!(channels[0].len() >= 96_000);
    assert!(channels[0].len() < 96_000 + 2 * BLOCK_SIZE as usize);
}

#[test]
fn bad_arguments_are_refused() {
    let c_path = CString::new(tmp_path("c_abi_bad.wav")).unwrap();
    let stereo = CString::new("stereo").unwrap();
    let unknown = CString::new("quad").unwrap();
    let nowhere = CString::new("/nonexistent-dir/x.wav").unwrap();

    unsafe {
        assert!(rfofs_offline_open(c_path.as_ptr(), 48_000.0, unknown.as_ptr(), BLOCK_SIZE).is_null());
        assert!(rfofs_offline_open(std::ptr::null(), 48_000.0, stereo.as_ptr(), BLOCK_SIZE).is_null());
        assert!(rfofs_offline_open(c_path.as_ptr(), 48_000.0, stereo.as_ptr(), 0).is_null());
        assert!(rfofs_offline_open(nowhere.as_ptr(), 48_000.0, stereo.as_ptr(), BLOCK_SIZE).is_null());

        assert_eq!(rfofs_offline_channels(std::ptr::null_mut()), 0);
        assert_eq!(add(std::ptr::null_mut(), 0, 440.0), -1);
        assert_eq!(rfofs_offline_close(std::ptr::null_mut(), 0), -1);
    }
}
