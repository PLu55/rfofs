/// Global panning mode, set at startup, uniform for all FOFs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanMode {
    Mono,

    /// Equal-power stereo panning using azimuth only.
    Stereo,

    /// Ambisonics: order `n`, dimensions `m` (2 or 3), optional reverb bus of
    /// order `k` (0 or 1).
    ///
    /// Notation: ambOnDmRk  e.g. amb O1 D3 R1 = first-order 3D plus a
    /// first-order reverb bus; amb O2 D3 R0 = second-order 3D plus a mono
    /// reverb bus. When the `R` token is omitted entirely there is no
    /// reverb bus at all (channel count is just the direct signal's).
    ///
    /// The reverb bus's *size* is fixed by `k` alone — it does not scale
    /// with the main signal's `order` (`k == 0` is always 1 mono channel,
    /// `k == 1` is always the 4 (3D) / 3 (2D) first-order channels, even if
    /// `order` is higher). See `encode_ambisonics`/`pan_sample` for what
    /// feeds it: a distance-independent send, muted entirely below
    /// distance 1.0.
    ///
    /// Output format is AmbiX: ACN channel ordering, SN3D normalisation, no
    /// Condon–Shortley phase (W, Y, Z, X, V, T, R, S, U, … for 3D). 2D
    /// (`dims == 2`) keeps only the sectoral (`|m| == l`) components in
    /// ascending ACN order (W, Y, X, V, U, …), still SN3D-weighted. Azimuth
    /// follows the AmbiX convention — positive is counter-clockwise, i.e.
    /// toward the *left* (the opposite of `Stereo`, where positive is right);
    /// elevation positive is up. The reverb bus uses the same format.
    Ambisonic {
        order: u8,
        dims: u8,           // 2 = horizontal only, 3 = full sphere
        reverb: Option<u8>, // None = no reverb bus; Some(0) = mono; Some(1) = first-order
    },
}

impl PanMode {
    /// Number of output channels this mode produces.
    pub fn channel_count(&self) -> usize {
        match self {
            PanMode::Mono => 1,
            PanMode::Stereo => 2,
            PanMode::Ambisonic { order, dims, reverb } => {
                let direct = ambisonic_direct_channel_count(*order, *dims);
                let rev = match reverb {
                    None => 0,
                    Some(0) => 1, // mono reverb bus
                    Some(_) => ambisonic_direct_channel_count(1, *dims), // first-order reverb bus
                };
                direct + rev
            }
        }
    }

    /// Parse the unspaced notation of the server's `-m`/`--mode` option:
    /// `mono`, `stereo`, or `ambiO<n>D<2|3>[R<0|1>]` (e.g. `ambiO1D3`,
    /// `ambiO2D3R1`). This is a stricter sibling of [`parse`](Self::parse)'s
    /// "amb O2 D3 R1" notation, purpose-built for shell arguments and for
    /// callers across the C ABI. Returns None if the string is not
    /// recognised.
    pub fn parse_cli(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("mono") {
            return Some(PanMode::Mono);
        }
        if s.eq_ignore_ascii_case("stereo") {
            return Some(PanMode::Stereo);
        }

        let rest = s.strip_prefix("ambi")?;
        let rest = rest.strip_prefix('O')?;
        let d_pos = rest.find('D')?;
        let order: u8 = rest[..d_pos].parse().ok()?;

        let after_d = &rest[d_pos + 1..];
        let (dims_str, reverb_str) = match after_d.find('R') {
            Some(r_pos) => (&after_d[..r_pos], Some(&after_d[r_pos + 1..])),
            None => (after_d, None),
        };
        let dims: u8 = dims_str.parse().ok()?;
        if dims != 2 && dims != 3 {
            return None;
        }

        let reverb = match reverb_str {
            None => None,
            Some(r) => {
                let k: u8 = r.parse().ok()?;
                if k != 0 && k != 1 {
                    return None;
                }
                Some(k)
            }
        };

        Some(PanMode::Ambisonic { order, dims, reverb })
    }

    /// Parse the ambOnDmRk notation string, e.g. "amb O2 D3 R1" or "amb O1 D2".
    /// Returns None if the string is not recognised.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("mono") {
            return Some(PanMode::Mono);
        }
        if s.eq_ignore_ascii_case("stereo") {
            return Some(PanMode::Stereo);
        }
        // Expect prefix "amb" then tokens like O<n> D<m> [R<k>]
        let rest = s.strip_prefix("amb")
            .or_else(|| s.strip_prefix("Amb"))
            .or_else(|| s.strip_prefix("AMB"))?
            .trim();

        let mut order = None::<u8>;
        let mut dims  = None::<u8>;
        let mut reverb = None::<u8>;

        for token in rest.split_whitespace() {
            let upper = token.to_ascii_uppercase();
            if let Some(n) = upper.strip_prefix('O') {
                order = n.parse().ok();
            } else if let Some(m) = upper.strip_prefix('D') {
                dims = m.parse().ok();
            } else if let Some(k) = upper.strip_prefix('R') {
                reverb = Some(k.parse().unwrap_or(0));
            }
        }

        Some(PanMode::Ambisonic {
            order:  order?,
            dims:   dims?,
            reverb,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────

/// Compute per-channel gain weights for a FOF at the given spatial position.
///
/// `gains` must have length `mode.channel_count()` and be pre-zeroed.
/// Multiply each output sample by `gains[ch]` and accumulate into the channel.
#[inline]
pub fn pan_gains(azm: f32, elev: f32, distance: f32, mode: PanMode, gains: &mut [f32]) {
    pan_sample(1.0, azm, elev, distance, mode, gains);
}

/// Apply panning to a mono FOF sample, accumulating into `out`.
///
/// `out` must have exactly `mode.channel_count()` channels worth of space
/// for this sample position.  The caller provides a flat slice per-channel:
/// `out[ch]` is the buffer for channel `ch`.
#[inline]
fn pan_sample(
    sample: f32,
    azm: f32,
    elev: f32,
    distance: f32,
    mode: PanMode,
    out: &mut [f32],
) {
    // Distance attenuation — simple 1/d model, clamped.
    let dist_gain = if distance > 0.0 { 1.0 / distance.max(0.01) } else { 1.0 };
    let s = sample * dist_gain;

    match mode {
        PanMode::Mono => {
            out[0] += s;
        }

        PanMode::Stereo => {
            // Equal-power pan: azm = 0 → centre, ±π/2 → hard L/R
            let angle = (azm.clamp(-std::f32::consts::FRAC_PI_2,
                                    std::f32::consts::FRAC_PI_2)
                         + std::f32::consts::FRAC_PI_2)
                        * 0.5; // map to [0, π/2]
            let (sin_a, cos_a) = angle.sin_cos();
            out[0] += s * cos_a; // left
            out[1] += s * sin_a; // right
        }

        PanMode::Ambisonic { order, dims, reverb } => {
            // AmbiX encoding (ACN order, SN3D, any order).  For order 1 (3D):
            //   W = s
            //   Y = s · cos(elev) · sin(azm)
            //   Z = s · sin(elev)
            //   X = s · cos(elev) · cos(azm)
            // See `encode_ambisonics` for the general case and the 2D layout.
            let direct = ambisonic_direct_channel_count(order, dims);
            let (direct_out, rev_out) = out.split_at_mut(direct);
            encode_ambisonics(s, azm, elev, order, dims, direct_out);

            // Reverb bus: a distance-independent send (`sample`, not the
            // distance-attenuated `s`) — its level doesn't fall off with
            // distance the way the direct signal does — muted entirely for
            // sources closer than the reference distance. See
            // `PanMode::Ambisonic`'s doc comment.
            if let Some(reverb_order) = reverb
                && distance >= 1.0
            {
                if reverb_order == 0 {
                    if let Some(mono) = rev_out.first_mut() {
                        *mono += sample; // the reverb's W; SN3D W = 1
                    }
                } else {
                    if reverb_order > 1 {
                        log::warn!(
                            "Ambisonic reverb order > 1 not yet implemented; only order-1 reverb encoded."
                        );
                    }
                    encode_ambisonics(sample, azm, elev, 1, dims, rev_out);
                }
            }
        }
    }
}

/// Direct (non-reverb) ambisonic channel count for `order`/`dims` — shared
/// by [`PanMode::channel_count`] and [`pan_sample`] so they can't drift
/// apart on the direct/reverb split point.
fn ambisonic_direct_channel_count(order: u8, dims: u8) -> usize {
    let n = order as usize;
    match dims {
        2 => 2 * n + 1,         // horizontal: (2n+1) channels
        _ => (n + 1) * (n + 1), // 3D: (n+1)² channels
    }
}

/// Encode a sample into AmbiX channels: ACN channel ordering, SN3D
/// normalisation, no Condon–Shortley phase. Azimuth is counter-clockwise
/// (positive = left), elevation positive = up.
///
/// - `dims == 3`: `out` is ACN-ordered, channel `l² + l + m`, length
///   `(order + 1)²`.
/// - `dims == 2`: only the sectoral (`|m| == l`) components, in ascending
///   ACN order — `[W, Y, X, V, U, …]`, i.e. `out[2l − 1]` is `m = −l` and
///   `out[2l]` is `m = +l` — length `2·order + 1`, still SN3D-weighted.
///
/// Uses the normalised associated-Legendre recursion on
/// `Q_l^m = sqrt((l−m)!/(l+m)!) · P_l^m(sin e)`, so it stays finite for any
/// order without factorials, and allocates nothing (runs on the audio thread
/// via `pan_gains`).
fn encode_ambisonics(s: f32, azm: f32, elev: f32, order: u8, dims: u8, out: &mut [f32]) {
    #[inline]
    fn add(out: &mut [f32], i: usize, v: f64) {
        if let Some(o) = out.get_mut(i) {
            *o += v as f32;
        }
    }

    let s = s as f64;
    let (x, c) = (elev as f64).sin_cos();
    let (sin_a, cos_a) = (azm as f64).sin_cos();
    let order = order as usize;

    // Q_m^m and cos/sin(m·a), advanced once per m.
    let mut q_mm = 1.0f64;
    let (mut cos_ma, mut sin_ma) = (1.0f64, 0.0f64);

    for m in 0..=order {
        if m > 0 {
            let mf = m as f64;
            q_mm *= c * ((2.0 * mf - 1.0) / (2.0 * mf)).sqrt();
            let next_cos = cos_ma * cos_a - sin_ma * sin_a;
            sin_ma = sin_ma * cos_a + cos_ma * sin_a;
            cos_ma = next_cos;
        }
        // SN3D: sqrt(2 − δ_m0)
        let norm = if m == 0 { 1.0 } else { std::f64::consts::SQRT_2 };

        if dims == 2 {
            let g = s * norm * q_mm;
            if m == 0 {
                add(out, 0, g);
            } else {
                add(out, 2 * m - 1, g * sin_ma);
                add(out, 2 * m, g * cos_ma);
            }
            continue;
        }

        let mf = m as f64;
        let mut q_prev = 0.0f64; // Q_{l−2}^m (Q_{m−1}^m = 0)
        let mut q = q_mm; // Q_l^m
        for l in m..=order {
            if l > m {
                let lf = l as f64;
                let q_next = ((2.0 * lf - 1.0) * x * q
                    - ((lf - 1.0) * (lf - 1.0) - mf * mf).sqrt() * q_prev)
                    / (lf * lf - mf * mf).sqrt();
                q_prev = q;
                q = q_next;
            }
            let g = s * norm * q;
            let acn = l * l + l;
            add(out, acn + m, g * cos_ma);
            if m > 0 {
                add(out, acn - m, g * sin_ma);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mono() {
        assert_eq!(PanMode::parse("mono"), Some(PanMode::Mono));
    }

    #[test]
    fn parse_stereo() {
        assert_eq!(PanMode::parse("stereo"), Some(PanMode::Stereo));
    }

    #[test]
    fn parse_amb_o1_d2() {
        assert_eq!(
            PanMode::parse("amb O1 D2"),
            Some(PanMode::Ambisonic { order: 1, dims: 2, reverb: None })
        );
    }

    #[test]
    fn parse_amb_o1_d3_r0() {
        assert_eq!(
            PanMode::parse("amb O1 D3 R0"),
            Some(PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(0) })
        );
    }

    #[test]
    fn parse_amb_o3_d3_r1() {
        assert_eq!(
            PanMode::parse("amb O3 D3 R1"),
            Some(PanMode::Ambisonic { order: 3, dims: 3, reverb: Some(1) })
        );
    }

    #[test]
    fn channel_count_stereo() {
        assert_eq!(PanMode::Stereo.channel_count(), 2);
    }

    #[test]
    fn channel_count_amb_o1_d3() {
        // (1+1)² = 4, no reverb bus (no R token at all)
        assert_eq!(
            PanMode::Ambisonic { order: 1, dims: 3, reverb: None }.channel_count(),
            4
        );
    }

    #[test]
    fn channel_count_amb_o1_d3_r0() {
        // 4 direct + 1 mono reverb = 5
        assert_eq!(
            PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(0) }.channel_count(),
            5
        );
    }

    #[test]
    fn channel_count_amb_o1_d3_r1() {
        // 4 direct + 4 (first-order) reverb = 8
        assert_eq!(
            PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(1) }.channel_count(),
            8
        );
    }

    #[test]
    fn channel_count_reverb_bus_size_independent_of_main_order() {
        // Main order 2 -> 9 direct channels, but an R1 reverb bus is always
        // first-order (4 channels), never mirroring the main order.
        assert_eq!(
            PanMode::Ambisonic { order: 2, dims: 3, reverb: Some(1) }.channel_count(),
            13
        );
    }

    #[test]
    fn reverb_bus_muted_below_reference_distance() {
        let mode = PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(1) };
        let mut gains = vec![0.0; mode.channel_count()];
        pan_gains(0.0, 0.0, 0.5, mode, &mut gains); // distance < 1.0
        assert_eq!(&gains[4..8], &[0.0; 4]);
    }

    #[test]
    fn reverb_bus_active_at_reference_distance() {
        let mode = PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(1) };
        let mut gains = vec![0.0; mode.channel_count()];
        pan_gains(0.0, 0.0, 1.0, mode, &mut gains); // distance == 1.0, not muted
        assert!(gains[4] != 0.0);
    }

    #[test]
    fn reverb_bus_mono_is_constant_level_regardless_of_distance() {
        let mode = PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(0) };
        let mut near = vec![0.0; mode.channel_count()];
        let mut far = vec![0.0; mode.channel_count()];
        pan_gains(0.0, 0.0, 1.0, mode, &mut near);
        pan_gains(0.0, 0.0, 100.0, mode, &mut far);
        assert_eq!(near[4], far[4]);
        assert!((near[4] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn reverb_bus_first_order_matches_direct_at_reference_distance() {
        // Main is already first-order, and at distance == 1.0 the direct
        // signal is undistanced too, so the reverb bus exactly matches the
        // direct channels ("just a copy if main is first order").
        let mode = PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(1) };
        let mut gains = vec![0.0; mode.channel_count()];
        pan_gains(0.3, 0.2, 1.0, mode, &mut gains);
        assert_eq!(gains[0..4], gains[4..8]);
    }

    #[test]
    fn reverb_bus_first_order_independent_of_distance_beyond_reference() {
        let mode = PanMode::Ambisonic { order: 1, dims: 3, reverb: Some(1) };
        let mut near = vec![0.0; mode.channel_count()];
        let mut far = vec![0.0; mode.channel_count()];
        pan_gains(0.3, 0.2, 1.0, mode, &mut near);
        pan_gains(0.3, 0.2, 50.0, mode, &mut far);
        // Direct channels shrink with distance...
        assert!(near[0] > far[0]);
        // ...but the reverb bus doesn't.
        assert_eq!(near[4..8], far[4..8]);
    }

    #[test]
    fn reverb_bus_first_order_fixed_size_even_with_higher_main_order() {
        // order 2 -> 9 direct channels, reverb bus is still just 4.
        let mode = PanMode::Ambisonic { order: 2, dims: 3, reverb: Some(1) };
        let mut gains = vec![0.0; mode.channel_count()];
        pan_gains(0.0, 0.0, 1.0, mode, &mut gains);
        assert_eq!(gains.len(), 13);
        assert!(gains[9] != 0.0); // reverb W landed right after the 9 direct channels
    }

    fn amb_gains(order: u8, dims: u8, azm: f32, elev: f32) -> Vec<f32> {
        let mode = PanMode::Ambisonic { order, dims, reverb: None };
        let mut gains = vec![0.0; mode.channel_count()];
        pan_gains(azm, elev, 1.0, mode, &mut gains);
        gains
    }

    fn assert_close(actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len());
        for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
            assert!((a - e).abs() < 1e-5, "channel {i}: got {a}, expected {e}");
        }
    }

    #[test]
    fn ambix_first_order_acn_placement() {
        use std::f32::consts::FRAC_PI_2;
        // [W, Y, Z, X]
        assert_close(&amb_gains(1, 3, 0.0, 0.0), &[1.0, 0.0, 0.0, 1.0]); // front
        assert_close(&amb_gains(1, 3, FRAC_PI_2, 0.0), &[1.0, 1.0, 0.0, 0.0]); // left
        assert_close(&amb_gains(1, 3, 0.0, FRAC_PI_2), &[1.0, 0.0, 1.0, 0.0]); // up
    }

    #[test]
    fn ambix_second_order_matches_closed_form_sn3d() {
        let (a, e) = (0.7f32, 0.4f32);
        let (sa, ca, se, ce) = (a.sin(), a.cos(), e.sin(), e.cos());
        let h = 3f32.sqrt() / 2.0;
        let expected = [
            1.0,                             // W
            ce * sa,                         // Y
            se,                              // Z
            ce * ca,                         // X
            h * ce * ce * (2.0 * a).sin(),   // V
            h * (2.0 * e).sin() * sa,        // T
            (3.0 * se * se - 1.0) / 2.0,     // R
            h * (2.0 * e).sin() * ca,        // S
            h * ce * ce * (2.0 * a).cos(),   // U
        ];
        assert_close(&amb_gains(2, 3, a, e), &expected);
    }

    #[test]
    fn ambix_third_order_spot_checks() {
        let (a, e) = (-1.1f32, 0.3f32);
        let (se, ce) = (e.sin(), e.cos());
        let g = amb_gains(3, 3, a, e);
        assert_eq!(g.len(), 16);
        // ACN 9: sqrt(5/8) · cos³e · sin 3a
        assert!((g[9] - (5.0f32 / 8.0).sqrt() * ce.powi(3) * (3.0 * a).sin()).abs() < 1e-5);
        // ACN 12: sin e · (5 sin²e − 3) / 2
        assert!((g[12] - se * (5.0 * se * se - 3.0) / 2.0).abs() < 1e-5);
        // ACN 15: sqrt(5/8) · cos³e · cos 3a
        assert!((g[15] - (5.0f32 / 8.0).sqrt() * ce.powi(3) * (3.0 * a).cos()).abs() < 1e-5);
    }

    #[test]
    fn ambix_2d_is_sectoral_acn_subset() {
        let (a, e) = (2.3f32, 0.25f32);
        let full = amb_gains(2, 3, a, e);
        let horiz = amb_gains(2, 2, a, e);
        // [W, Y, X, V, U] = ACN [0, 1, 3, 4, 8]
        assert_close(&horiz, &[full[0], full[1], full[3], full[4], full[8]]);
    }

    #[test]
    fn ambix_sn3d_per_order_energy_is_unity() {
        // SN3D addition theorem: for every direction, the squares of the
        // 2l + 1 components of order l sum to exactly 1.
        let order = 6u8;
        for &(a, e) in &[(0.0f32, 0.0f32), (0.9, -0.6), (-2.5, 1.2), (3.0, 1.45)] {
            let g = amb_gains(order, 3, a, e);
            for l in 0..=order as usize {
                let sum: f32 = g[l * l..(l + 1) * (l + 1)].iter().map(|v| v * v).sum();
                assert!((sum - 1.0).abs() < 1e-4, "order {l} at ({a}, {e}): {sum}");
            }
        }
    }
}
