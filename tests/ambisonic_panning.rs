//! Thorough checks of the ambisonic (AmbiX: ACN / SN3D, no Condon–Shortley
//! phase) panning in `rfofs::pan`, plus an end-to-end check that rendered
//! audio carries exactly those gains.
//!
//! The encoder uses a normalised associated-Legendre recursion; every check
//! here is against something computed a different way — the explicit
//! factorial formula, the SN3D addition theorem, or numerical orthogonality
//! over the sphere — so a shared mistake can't cancel out.

use std::f64::consts::PI;

use rfofs::fof::FofParams;
use rfofs::pan::pan_gains;
use rfofs::{OfflineRenderer, PanMode};
use sndfile::{OpenOptions, ReadOptions, SndFileIO};

// ── Independent reference ────────────────────────────────────────────────────

fn factorial(n: u32) -> f64 {
    (1..=n).map(|k| k as f64).product()
}

fn binomial(n: u32, k: u32) -> f64 {
    factorial(n) / (factorial(k) * factorial(n - k))
}

/// Associated Legendre function P_l^m(x), **without** the Condon–Shortley
/// phase, from the explicit sum
/// `P_l(x) = 2^-l Σ_k (-1)^k C(l,k) C(2l-2k, l) x^(l-2k)`
/// differentiated `m` times term by term, times `(1-x²)^(m/2)`.
fn assoc_legendre(l: u32, m: u32, x: f64) -> f64 {
    let mut sum = 0.0;
    for k in 0..=l / 2 {
        let p = l - 2 * k; // power of x in this term
        if p < m {
            continue;
        }
        let coeff = (-1f64).powi(k as i32) * binomial(l, k) * binomial(2 * l - 2 * k, l);
        let falling = factorial(p) / factorial(p - m); // d^m/dx^m x^p
        sum += coeff * falling * x.powi((p - m) as i32);
    }
    sum / 2f64.powi(l as i32) * (1.0 - x * x).max(0.0).powf(m as f64 / 2.0)
}

/// Real SN3D spherical harmonic for ACN degree `l`, index `m` (−l..=l).
fn sn3d(l: u32, m: i32, azm: f64, elev: f64) -> f64 {
    let am = m.unsigned_abs();
    let delta = if m == 0 { 1.0 } else { 0.0 };
    let norm = ((2.0 - delta) * factorial(l - am) / factorial(l + am)).sqrt();
    let trig = if m >= 0 { (am as f64 * azm).cos() } else { (am as f64 * azm).sin() };
    norm * assoc_legendre(l, am, elev.sin()) * trig
}

/// Legendre polynomial P_l(x) (for the addition theorem).
fn legendre(l: u32, x: f64) -> f64 {
    assoc_legendre(l, 0, x)
}

/// Unit vector for (azm, elev) in the AmbiX frame: +x front, +y **left**,
/// +z up. The convention under test is defined by this function alone.
fn unit(azm: f64, elev: f64) -> [f64; 3] {
    [elev.cos() * azm.cos(), elev.cos() * azm.sin(), elev.sin()]
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn amb(order: u8, dims: u8, reverb: Option<u8>) -> PanMode {
    PanMode::Ambisonic { order, dims, reverb }
}

fn gains(mode: PanMode, azm: f64, elev: f64, distance: f32) -> Vec<f32> {
    let mut g = vec![0.0; mode.channel_count()];
    pan_gains(azm as f32, elev as f32, distance, mode, &mut g);
    g
}

/// Directions covering the awkward cases: poles, ±π, every octant, and
/// some arbitrary values.
fn directions() -> Vec<(f64, f64)> {
    let mut dirs = vec![
        (0.0, 0.0),
        (PI / 2.0, 0.0),
        (-PI / 2.0, 0.0),
        (PI, 0.0),
        (-PI, 0.0),
        (0.0, PI / 2.0),
        (0.0, -PI / 2.0),
        (1.0, PI / 2.0 - 1e-3),
        (0.3, -0.2),
        (-2.7, 1.1),
        (2.2, -1.3),
        (5.0, 0.7), // azimuth beyond π wraps
    ];
    for i in 0..12 {
        for j in 0..7 {
            let a = -PI + 2.0 * PI * (i as f64 + 0.37) / 12.0;
            let e = -PI / 2.0 + PI * (j as f64 + 0.5) / 7.0;
            dirs.push((a, e));
        }
    }
    dirs
}

fn assert_near(actual: f32, expected: f64, tol: f64, what: &str) {
    assert!(
        (actual as f64 - expected).abs() <= tol,
        "{what}: got {actual}, expected {expected}"
    );
}

const MAX_ORDER: u8 = 6;

// ── Encoder correctness ──────────────────────────────────────────────────────

#[test]
fn channel_counts() {
    for n in 0..=MAX_ORDER {
        let n_us = n as usize;
        assert_eq!(amb(n, 3, None).channel_count(), (n_us + 1).pow(2));
        assert_eq!(amb(n, 2, None).channel_count(), 2 * n_us + 1);
        assert_eq!(amb(n, 3, Some(0)).channel_count(), (n_us + 1).pow(2) + 1);
        assert_eq!(amb(n, 3, Some(1)).channel_count(), (n_us + 1).pow(2) + 4);
        assert_eq!(amb(n, 2, Some(0)).channel_count(), 2 * n_us + 2);
        assert_eq!(amb(n, 2, Some(1)).channel_count(), 2 * n_us + 4);
    }
}

#[test]
fn first_order_cardinal_directions() {
    // [W, Y, Z, X]
    let cases: &[(&str, f64, f64, [f64; 4])] = &[
        ("front", 0.0, 0.0, [1.0, 0.0, 0.0, 1.0]),
        ("left", PI / 2.0, 0.0, [1.0, 1.0, 0.0, 0.0]),
        ("right", -PI / 2.0, 0.0, [1.0, -1.0, 0.0, 0.0]),
        ("back", PI, 0.0, [1.0, 0.0, 0.0, -1.0]),
        ("up", 0.0, PI / 2.0, [1.0, 0.0, 1.0, 0.0]),
        ("down", 0.0, -PI / 2.0, [1.0, 0.0, -1.0, 0.0]),
    ];
    for &(name, a, e, expected) in cases {
        let g = gains(amb(1, 3, None), a, e, 1.0);
        for (ch, &want) in expected.iter().enumerate() {
            assert_near(g[ch], want, 1e-6, &format!("{name} ACN {ch}"));
        }
    }
}

#[test]
fn every_3d_channel_matches_explicit_sn3d_formula() {
    for order in 0..=MAX_ORDER {
        for (a, e) in directions() {
            let g = gains(amb(order, 3, None), a, e, 1.0);
            for l in 0..=order as u32 {
                for m in -(l as i32)..=l as i32 {
                    let acn = (l * l + l) as i32 + m;
                    assert_near(
                        g[acn as usize],
                        sn3d(l, m, a, e),
                        2e-5,
                        &format!("order {order} ACN {acn} (l={l}, m={m}) at ({a:.3}, {e:.3})"),
                    );
                }
            }
        }
    }
}

#[test]
fn lower_order_channels_do_not_depend_on_mode_order() {
    // An order-n stream's first (k+1)² channels must equal an order-k stream.
    for (a, e) in directions() {
        let full = gains(amb(MAX_ORDER, 3, None), a, e, 1.0);
        for k in 0..MAX_ORDER {
            let low = gains(amb(k, 3, None), a, e, 1.0);
            assert_eq!(&full[..low.len()], &low[..], "order {k} prefix at ({a}, {e})");
        }
    }
}

#[test]
fn addition_theorem_per_order() {
    // SN3D addition theorem: Σ_m Y_lm(s)·Y_lm(u) = P_l(s·u). This pins down
    // the direction convention (via `unit`) and the normalisation together.
    let dirs = directions();
    for &(a1, e1) in dirs.iter().step_by(7) {
        let g1 = gains(amb(MAX_ORDER, 3, None), a1, e1, 1.0);
        let u1 = unit(a1, e1);
        for &(a2, e2) in dirs.iter().step_by(5) {
            let g2 = gains(amb(MAX_ORDER, 3, None), a2, e2, 1.0);
            let u2 = unit(a2, e2);
            let cos_gamma = (u1[0] * u2[0] + u1[1] * u2[1] + u1[2] * u2[2]).clamp(-1.0, 1.0);
            for l in 0..=MAX_ORDER as usize {
                let dot: f64 = (l * l..(l + 1) * (l + 1))
                    .map(|i| g1[i] as f64 * g2[i] as f64)
                    .sum();
                assert!(
                    (dot - legendre(l as u32, cos_gamma)).abs() < 1e-4,
                    "order {l}: ({a1:.2},{e1:.2})·({a2:.2},{e2:.2}) = {dot}, expected P_l = {}",
                    legendre(l as u32, cos_gamma)
                );
            }
        }
    }
}

#[test]
fn orthogonal_with_sn3d_norms_over_the_sphere() {
    // ∫ Y_i Y_j dΩ = 4π/(2l+1) δ_ij for SN3D. Quadrature: uniform azimuth
    // (exact for these trig degrees) × midpoint rule in x = sin(elev), with
    // dΩ = dx·da.
    let order = 4u8;
    let n = amb(order, 3, None).channel_count();
    let (na, nx) = (32usize, 600usize);
    let weight = (2.0 * PI / na as f64) * (2.0 / nx as f64);
    let mut gram = vec![0.0f64; n * n];
    for ix in 0..nx {
        let x = -1.0 + (ix as f64 + 0.5) * 2.0 / nx as f64;
        let e = x.asin();
        for ia in 0..na {
            let a = 2.0 * PI * ia as f64 / na as f64;
            let g = gains(amb(order, 3, None), a, e, 1.0);
            for i in 0..n {
                for j in 0..n {
                    gram[i * n + j] += g[i] as f64 * g[j] as f64 * weight;
                }
            }
        }
    }
    for i in 0..n {
        let l = (i as f64).sqrt().floor();
        for j in 0..n {
            let expected = if i == j { 4.0 * PI / (2.0 * l + 1.0) } else { 0.0 };
            assert!(
                (gram[i * n + j] - expected).abs() < 2e-3,
                "⟨ACN {i}, ACN {j}⟩ = {}, expected {expected}",
                gram[i * n + j]
            );
        }
    }
}

#[test]
fn basic_decoder_beam_points_at_the_source() {
    // Steer a basic (sampling) decoder around the sphere: its response is
    // Σ_l (2l+1)·P_l(cos γ), maximal exactly at the source direction.
    let order = 3u8;
    for &(sa, se) in &[(0.0, 0.0), (PI / 2.0, 0.0), (-2.0, 0.6), (0.4, -1.0)] {
        let src = gains(amb(order, 3, None), sa, se, 1.0);
        let beam = |a: f64, e: f64| -> f64 {
            let look = gains(amb(order, 3, None), a, e, 1.0);
            src.iter()
                .zip(&look)
                .enumerate()
                .map(|(i, (s, l))| {
                    let deg = (i as f64).sqrt().floor();
                    (2.0 * deg + 1.0) * *s as f64 * *l as f64
                })
                .sum()
        };
        let on_axis = beam(sa, se);
        assert!((on_axis - ((order as f64) + 1.0).powi(2)).abs() < 1e-3);
        for i in 0..36 {
            for j in 0..17 {
                let a = -PI + 2.0 * PI * i as f64 / 36.0;
                let e = -PI / 2.0 + PI * (j as f64 + 0.5) / 17.0;
                assert!(beam(a, e) <= on_axis + 1e-3, "beam larger off-axis at ({a}, {e})");
            }
        }
    }
}

#[test]
fn horizontal_modes_are_the_sectoral_acn_subset() {
    for order in 1..=MAX_ORDER {
        for (a, e) in directions() {
            let full = gains(amb(order, 3, None), a, e, 1.0);
            let horiz = gains(amb(order, 2, None), a, e, 1.0);
            assert_eq!(horiz.len(), 2 * order as usize + 1);
            assert_near(horiz[0], full[0] as f64, 1e-6, "D2 W");
            for l in 1..=order as usize {
                let acn_sin = l * l; // m = −l
                let acn_cos = l * l + 2 * l; // m = +l
                assert_near(horiz[2 * l - 1], full[acn_sin] as f64, 2e-5,
                    &format!("D2 order {order} out_{} (l={l}, m=−l) at ({a:.2},{e:.2})", 2 * l - 1));
                assert_near(horiz[2 * l], full[acn_cos] as f64, 2e-5,
                    &format!("D2 order {order} out_{} (l={l}, m=+l) at ({a:.2},{e:.2})", 2 * l));
            }
        }
    }
}

#[test]
fn horizontal_plane_sectoral_values() {
    // On the horizon: out_{2l−1} = c_l·sin(l·a), out_{2l} = c_l·cos(l·a),
    // with the SN3D sectoral weight c_l = sqrt(2·(2l)!)/(2^l·l!).
    for order in 1..=MAX_ORDER {
        for i in 0..24 {
            let a = -PI + 2.0 * PI * i as f64 / 24.0;
            let g = gains(amb(order, 2, None), a, 0.0, 1.0);
            for l in 1..=order as u32 {
                let c = (2.0 * factorial(2 * l)).sqrt() / (2f64.powi(l as i32) * factorial(l));
                let lf = l as f64;
                assert_near(g[2 * l as usize - 1], c * (lf * a).sin(), 2e-5, "sin term");
                assert_near(g[2 * l as usize], c * (lf * a).cos(), 2e-5, "cos term");
            }
        }
    }
}

#[test]
fn azimuth_is_periodic() {
    for (a, e) in directions() {
        let g0 = gains(amb(4, 3, None), a, e, 1.0);
        let g1 = gains(amb(4, 3, None), a + 2.0 * PI, e, 1.0);
        for (x, y) in g0.iter().zip(&g1) {
            assert!((x - y).abs() < 1e-4);
        }
    }
}

// ── Distance ─────────────────────────────────────────────────────────────────

#[test]
fn distance_scales_direct_channels_by_inverse_distance() {
    let mode = amb(3, 3, None);
    for (a, e) in directions().into_iter().step_by(9) {
        let unity = gains(mode, a, e, 1.0);
        for &d in &[0.25f32, 0.5, 2.0, 3.7, 10.0, 100.0] {
            let g = gains(mode, a, e, d);
            for (ch, (&x, &u)) in g.iter().zip(&unity).enumerate() {
                assert_near(x, u as f64 / d as f64, 1e-5, &format!("ACN {ch} at d={d}"));
            }
        }
        // Clamped below 0.01; d <= 0 means no attenuation.
        let near = gains(mode, a, e, 0.001);
        for (&x, &u) in near.iter().zip(&unity) {
            assert_near(x, u as f64 * 100.0, 1e-3, "clamped at 0.01");
        }
        assert_eq!(gains(mode, a, e, 0.0), unity);
        assert_eq!(gains(mode, a, e, -3.0), unity);
    }
}

// ── Reverb send ──────────────────────────────────────────────────────────────

#[test]
fn reverb_send_layout_level_and_gating() {
    for dims in [2u8, 3] {
        for order in 1..=4u8 {
            let direct_n = amb(order, dims, None).channel_count();
            let first_order = amb(1, dims, None);
            for reverb in [0u8, 1] {
                let mode = amb(order, dims, Some(reverb));
                for (a, e) in directions().into_iter().step_by(11) {
                    for &d in &[0.2f32, 0.99, 1.0, 1.5, 4.0, 50.0] {
                        let g = gains(mode, a, e, d);
                        // Direct part is unaffected by the reverb bus.
                        assert_eq!(&g[..direct_n], &gains(amb(order, dims, None), a, e, d)[..]);

                        let rev = &g[direct_n..];
                        let expected: Vec<f32> = if d < 1.0 {
                            vec![0.0; rev.len()]
                        } else if reverb == 0 {
                            vec![1.0]
                        } else {
                            // First-order AmbiX of the *undistanced* signal.
                            gains(first_order, a, e, 1.0)
                        };
                        assert_eq!(rev.len(), expected.len());
                        for (ch, (&x, &y)) in rev.iter().zip(&expected).enumerate() {
                            assert_near(x, y as f64, 1e-6, &format!(
                                "O{order} D{dims} R{reverb} reverb ch {ch} at d={d}, ({a:.2},{e:.2})"
                            ));
                        }
                    }
                }
            }
        }
    }
}

// ── End to end through the engine ────────────────────────────────────────────

const SR: f32 = 48_000.0;
const BLOCK: usize = 256;

fn grain(start_sample: u64, f: f32, azm: f32, elev: f32, distance: f32) -> FofParams {
    FofParams {
        id: 0,
        start_sample,
        f,
        gliss: 0.0,
        phi: 0.0,
        amp: 0.4,
        alpha: 60.0,
        beta: 0.004,
        fade_level: 0.001,
        fade_dur: 0.005,
        azm,
        elev,
        distance,
    }
}

/// Render `fofs` with `mode`, returning one Vec per channel.
fn render(name: &str, mode: PanMode, fofs: &[FofParams]) -> Vec<Vec<f32>> {
    let path = format!("{}/ambisonic_panning_{name}.wav", env!("CARGO_TARGET_TMPDIR"));
    let mut r = OfflineRenderer::open(&path, SR, mode, BLOCK).expect("open renderer");
    let mut sorted = fofs.to_vec();
    sorted.sort_by_key(|p| p.start_sample);
    for p in sorted {
        r.add_fof(p);
    }
    r.close();

    let mut snd = OpenOptions::ReadOnly(ReadOptions::Auto).from_path(&path).expect("reopen wav");
    let n_ch = snd.get_channels();
    assert_eq!(n_ch, mode.channel_count());
    let interleaved: Vec<f32> = SndFileIO::<f32>::read_all_to_vec(&mut snd).expect("read wav");
    (0..n_ch)
        .map(|ch| interleaved.iter().skip(ch).step_by(n_ch).copied().collect())
        .collect()
}

#[test]
fn rendered_channels_carry_the_panning_gains() {
    // Two overlapping grains at different positions and distances. Each is
    // also rendered alone in mono at unit distance (= its raw signal); the
    // ambisonic render must be Σ gains_k(grain) · raw(grain) on every channel.
    let mode = PanMode::parse("amb O3 D3 R1").expect("mode");
    let a = grain(1_000, 700.0, 0.8, 0.35, 2.0);
    let b = grain(1_700, 1_300.0, -2.4, -0.5, 1.0);

    let raw_a = render("raw_a", PanMode::Mono, &[FofParams { azm: 0.0, elev: 0.0, distance: 1.0, ..a }]);
    let raw_b = render("raw_b", PanMode::Mono, &[FofParams { azm: 0.0, elev: 0.0, distance: 1.0, ..b }]);
    let out = render("o3d3r1", mode, &[a, b]);

    let ga = gains(mode, a.azm as f64, a.elev as f64, a.distance);
    let gb = gains(mode, b.azm as f64, b.elev as f64, b.distance);

    let peak = raw_a[0].iter().chain(&raw_b[0]).fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak > 0.1, "reference renders should not be silent");

    for (ch, samples) in out.iter().enumerate() {
        for (t, &y) in samples.iter().enumerate() {
            let xa = raw_a[0].get(t).copied().unwrap_or(0.0);
            let xb = raw_b[0].get(t).copied().unwrap_or(0.0);
            let expected = ga[ch] as f64 * xa as f64 + gb[ch] as f64 * xb as f64;
            assert!(
                (y as f64 - expected).abs() < 1e-5,
                "channel {ch} sample {t}: got {y}, expected {expected}"
            );
        }
    }
}

#[test]
fn rendered_horizontal_mode_matches_gains() {
    let mode = PanMode::parse("amb O2 D2 R0").expect("mode");
    let g = grain(500, 900.0, 2.0, 0.0, 1.5);
    let raw = render("raw_h", PanMode::Mono, &[FofParams { azm: 0.0, elev: 0.0, distance: 1.0, ..g }]);
    let out = render("o2d2r0", mode, &[g]);
    let k = gains(mode, g.azm as f64, g.elev as f64, g.distance);
    assert_eq!(out.len(), 6); // W Y X V U + mono reverb
    for (ch, samples) in out.iter().enumerate() {
        for (t, &y) in samples.iter().enumerate() {
            let x = raw[0].get(t).copied().unwrap_or(0.0);
            assert!((y - k[ch] * x).abs() < 1e-5, "channel {ch} sample {t}");
        }
    }
}
