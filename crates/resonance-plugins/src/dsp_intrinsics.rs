//! Native host-accelerated 64-bit DSP mathematical primitives for sandboxed plugins.
//!
//! These primitives execute in compiled native Rust outside the WASM interpreter while
//! maintaining strict sandbox boundaries (bounds-checked linear memory copies, hard size
//! ceilings, and deterministic fuel accounting). They have zero ambient authority.

use resonance_core::{ResonanceError, Result};
use std::f64::consts::PI;

/// Maximum single FFT length permitted by `resonance.dsp_fft_f64` (65,536 points).
pub const MAX_FFT_LEN: usize = 65_536;
/// Maximum combined convolution output length (`in_len + ir_len - 1`) for `resonance.dsp_convolve_f64`.
pub const MAX_CONVOLVE_OUT_LEN: usize = 131_072;

/// In-place radix-2 Cooley-Tukey complex FFT in 64-bit IEEE-754 floating point.
///
/// - `re` and `im` must have equal power-of-two length `1 <= len <= MAX_FFT_LEN`.
/// - When `inverse == false`, computes `X[k] = sum_n x[n] * exp(-2*pi*i*k*n / N)`.
/// - When `inverse == true`, computes `x[n] = (1/N) * sum_k X[k] * exp(+2*pi*i*k*n / N)`.
pub fn fft_f64_in_place(re: &mut [f64], im: &mut [f64], inverse: bool) -> Result<()> {
    let n = re.len();
    if n != im.len() || n == 0 || !n.is_power_of_two() || n > MAX_FFT_LEN {
        return Err(ResonanceError::Plugin(format!(
            "invalid FFT length {n}: must be a power of two in 1..={MAX_FFT_LEN} with matching re/im"
        )));
    }
    if n == 1 {
        return Ok(());
    }

    // Bit-reversal permutation
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    // Iterative radix-2 butterfly stages
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = sign * (2.0 * PI) / (len as f64);
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();

        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0_f64;
            let mut w_im = 0.0_f64;
            for k in 0..half {
                let u_idx = i + k;
                let v_idx = u_idx + half;

                let u_re = re[u_idx];
                let u_im = im[u_idx];

                let v_re = re[v_idx] * w_re - im[v_idx] * w_im;
                let v_im = re[v_idx] * w_im + im[v_idx] * w_re;

                re[u_idx] = u_re + v_re;
                im[u_idx] = u_im + v_im;
                re[v_idx] = u_re - v_re;
                im[v_idx] = u_im - v_im;

                let next_w_re = w_re * wlen_re - w_im * wlen_im;
                let next_w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_w_re;
                w_im = next_w_im;
            }
            i += len;
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / (n as f64);
        for v in re.iter_mut() {
            *v *= inv_n;
        }
        for v in im.iter_mut() {
            *v *= inv_n;
        }
    }

    Ok(())
}

/// Real-valued 64-bit linear convolution: `out[n] = sum_k input[k] * ir[n - k]`.
///
/// Produces `out_len = input.len() + ir.len() - 1` samples into `out[..out_len]`.
/// Uses direct time-domain convolution for short kernels (`ir.len() <= 32`) and
/// zero-padded radix-2 FFT fast convolution for long room/headphone impulse responses.
pub fn convolve_f64(input: &[f64], ir: &[f64], out: &mut [f64]) -> Result<usize> {
    if input.is_empty() || ir.is_empty() {
        return Err(ResonanceError::Plugin(
            "convolve_f64 requires non-empty input and impulse response".into(),
        ));
    }
    let out_len = input
        .len()
        .checked_add(ir.len())
        .and_then(|v| v.checked_sub(1))
        .ok_or_else(|| ResonanceError::Plugin("convolution length overflow".into()))?;
    if out_len > MAX_CONVOLVE_OUT_LEN {
        return Err(ResonanceError::Plugin(format!(
            "convolution output length {out_len} exceeds safety ceiling {MAX_CONVOLVE_OUT_LEN}"
        )));
    }
    if out.len() < out_len {
        return Err(ResonanceError::Plugin(format!(
            "convolution output buffer too small ({} < {out_len})",
            out.len()
        )));
    }

    // Fast path for short kernels (zero allocations, exact)
    if ir.len() <= 32 || input.len() <= 32 {
        out[..out_len].fill(0.0);
        for (i, &x) in input.iter().enumerate() {
            for (k, &h) in ir.iter().enumerate() {
                out[i + k] += x * h;
            }
        }
        return Ok(out_len);
    }

    // FFT-accelerated fast convolution (handles up to 65,536-point FFTs; partitioned if needed)
    let fft_len = out_len.next_power_of_two();
    if fft_len <= MAX_FFT_LEN {
        let mut a_re = vec![0.0_f64; fft_len];
        let mut a_im = vec![0.0_f64; fft_len];
        let mut b_re = vec![0.0_f64; fft_len];
        let mut b_im = vec![0.0_f64; fft_len];

        a_re[..input.len()].copy_from_slice(input);
        b_re[..ir.len()].copy_from_slice(ir);

        fft_f64_in_place(&mut a_re, &mut a_im, false)?;
        fft_f64_in_place(&mut b_re, &mut b_im, false)?;

        for i in 0..fft_len {
            let ar = a_re[i];
            let ai = a_im[i];
            let br = b_re[i];
            let bi = b_im[i];
            a_re[i] = ar * br - ai * bi;
            a_im[i] = ar * bi + ai * br;
        }

        fft_f64_in_place(&mut a_re, &mut a_im, true)?;
        out[..out_len].copy_from_slice(&a_re[..out_len]);
        return Ok(out_len);
    }

    // Partitioned overlap-add for very long impulse responses (> 32k + block > 65k)
    out[..out_len].fill(0.0);
    let part_len = (MAX_FFT_LEN / 2).min(ir.len());
    let block_len = (MAX_FFT_LEN - part_len).max(1);
    let mut part_out = vec![0.0_f64; block_len + part_len - 1];

    let mut in_off = 0;
    while in_off < input.len() {
        let in_end = (in_off + block_len).min(input.len());
        let x_chunk = &input[in_off..in_end];

        let mut ir_off = 0;
        while ir_off < ir.len() {
            let ir_end = (ir_off + part_len).min(ir.len());
            let h_chunk = &ir[ir_off..ir_end];
            let n = convolve_f64(x_chunk, h_chunk, &mut part_out)?;
            let dst_off = in_off + ir_off;
            for k in 0..n {
                out[dst_off + k] += part_out[k];
            }
            ir_off = ir_end;
        }
        in_off = in_end;
    }

    Ok(out_len)
}

/// Deterministic fuel cost charged to a plugin for calling `dsp_fft_f64`.
pub fn fft_fuel_cost(len: usize) -> u64 {
    let log2 = (usize::BITS - len.leading_zeros()).max(1) as u64;
    (len as u64).saturating_mul(log2).saturating_mul(2).max(64)
}

/// Deterministic fuel cost charged to a plugin for calling `dsp_convolve_f64`.
pub fn convolve_fuel_cost(in_len: usize, ir_len: usize) -> u64 {
    let out_len = in_len.saturating_add(ir_len);
    fft_fuel_cost(out_len.next_power_of_two().min(MAX_FFT_LEN)).saturating_mul(3)
}

/// Maximum number of cascaded biquad sections accepted in one `dsp_biquad_response` call.
pub const MAX_BIQUAD_SECTIONS: usize = 64;
/// Maximum number of frequency points evaluated in one `dsp_biquad_response` call.
pub const MAX_RESPONSE_FREQS: usize = 2048;

/// Compute normalized 64-bit Audio EQ Cookbook biquad coefficients `[b0, b1, b2, a1, a2]`.
///
/// Filter `kind` mapping:
/// - `0`: Peaking EQ
/// - `1`: Low Shelf
/// - `2`: High Shelf
/// - `3`: Low-Pass (2nd-order)
/// - `4`: High-Pass (2nd-order)
/// - `5`: Notch (Band-Stop)
/// - `6`: Band-Pass (constant 0 dB peak gain)
/// - `7`: All-Pass
pub fn biquad_coeffs_f64(
    kind: i32,
    sample_rate: f64,
    freq_hz: f64,
    gain_db: f64,
    q: f64,
) -> Result<[f64; 5]> {
    if !sample_rate.is_finite() || sample_rate < 4_000.0 || sample_rate > 1_536_000.0 {
        return Err(ResonanceError::Plugin(format!(
            "invalid biquad sample_rate {sample_rate}"
        )));
    }
    if !freq_hz.is_finite() || !gain_db.is_finite() || !q.is_finite() {
        return Err(ResonanceError::Plugin(
            "biquad parameters must be finite numbers".into(),
        ));
    }

    let nyquist = sample_rate * 0.495;
    let fc = freq_hz.clamp(5.0, nyquist);
    let q_safe = q.clamp(0.05, 40.0);
    let gain_safe = gain_db.clamp(-48.0, 48.0);

    let w0 = 2.0 * PI * fc / sample_rate;
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();
    let alpha = sin_w0 / (2.0 * q_safe);
    let a_lin = 10.0_f64.powf(gain_safe / 40.0); // sqrt(10^(dB/20))

    let (b0, b1, b2, a0, a1, a2) = match kind {
        0 => {
            // Peaking EQ
            (
                1.0 + alpha * a_lin,
                -2.0 * cos_w0,
                1.0 - alpha * a_lin,
                1.0 + alpha / a_lin,
                -2.0 * cos_w0,
                1.0 - alpha / a_lin,
            )
        }
        1 => {
            // Low Shelf (Q controls shelf slope cleanly)
            let two_sqrt_a_alpha = 2.0 * a_lin.sqrt() * alpha;
            (
                a_lin * ((a_lin + 1.0) - (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha),
                2.0 * a_lin * ((a_lin - 1.0) - (a_lin + 1.0) * cos_w0),
                a_lin * ((a_lin + 1.0) - (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha),
                (a_lin + 1.0) + (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha,
                -2.0 * ((a_lin - 1.0) + (a_lin + 1.0) * cos_w0),
                (a_lin + 1.0) + (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha,
            )
        }
        2 => {
            // High Shelf
            let two_sqrt_a_alpha = 2.0 * a_lin.sqrt() * alpha;
            (
                a_lin * ((a_lin + 1.0) + (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha),
                -2.0 * a_lin * ((a_lin - 1.0) + (a_lin + 1.0) * cos_w0),
                a_lin * ((a_lin + 1.0) + (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha),
                (a_lin + 1.0) - (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha,
                2.0 * ((a_lin - 1.0) - (a_lin + 1.0) * cos_w0),
                (a_lin + 1.0) - (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha,
            )
        }
        3 => {
            // Low-Pass
            let one_minus_cos = 1.0 - cos_w0;
            (
                one_minus_cos * 0.5,
                one_minus_cos,
                one_minus_cos * 0.5,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            )
        }
        4 => {
            // High-Pass
            let one_plus_cos = 1.0 + cos_w0;
            (
                one_plus_cos * 0.5,
                -one_plus_cos,
                one_plus_cos * 0.5,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            )
        }
        5 => {
            // Notch
            (
                1.0,
                -2.0 * cos_w0,
                1.0,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            )
        }
        6 => {
            // Band-Pass (constant 0 dB peak gain)
            (
                alpha,
                0.0,
                -alpha,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            )
        }
        7 => {
            // All-Pass
            (
                1.0 - alpha,
                -2.0 * cos_w0,
                1.0 + alpha,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            )
        }
        _ => {
            return Err(ResonanceError::Plugin(format!(
                "unknown biquad filter kind {kind} (expected 0..=7)"
            )));
        }
    };

    if !a0.is_finite() || a0.abs() < 1e-18 {
        return Ok([1.0, 0.0, 0.0, 0.0, 0.0]);
    }
    let inv_a0 = 1.0 / a0;
    Ok([
        b0 * inv_a0,
        b1 * inv_a0,
        b2 * inv_a0,
        a1 * inv_a0,
        a2 * inv_a0,
    ])
}

/// Evaluate the exact combined magnitude response in dB of `sections` (each `[b0, b1, b2, a1, a2]`)
/// at every frequency in `freqs_hz`.
pub fn biquad_response_db_f64(
    sections: &[[f64; 5]],
    sample_rate: f64,
    freqs_hz: &[f64],
    out_db: &mut [f64],
) -> Result<()> {
    if !sample_rate.is_finite() || sample_rate < 4_000.0 || sample_rate > 1_536_000.0 {
        return Err(ResonanceError::Plugin(format!(
            "invalid sample_rate {sample_rate} for biquad_response_db_f64"
        )));
    }
    if sections.len() > MAX_BIQUAD_SECTIONS {
        return Err(ResonanceError::Plugin(format!(
            "too many biquad sections ({} > {MAX_BIQUAD_SECTIONS})",
            sections.len()
        )));
    }
    if freqs_hz.len() > MAX_RESPONSE_FREQS || out_db.len() < freqs_hz.len() {
        return Err(ResonanceError::Plugin(
            "invalid frequency array length for biquad_response_db_f64".into(),
        ));
    }

    for (idx, &f) in freqs_hz.iter().enumerate() {
        let w = 2.0 * PI * f.clamp(1.0, sample_rate * 0.4999) / sample_rate;
        let cos1 = w.cos();
        let sin1 = w.sin();
        let cos2 = (2.0 * w).cos();
        let sin2 = (2.0 * w).sin();

        let mut total_db = 0.0_f64;
        for &[b0, b1, b2, a1, a2] in sections {
            let num_re = b0 + b1 * cos1 + b2 * cos2;
            let num_im = -(b1 * sin1 + b2 * sin2);
            let den_re = 1.0 + a1 * cos1 + a2 * cos2;
            let den_im = -(a1 * sin1 + a2 * sin2);
            let num_sq = num_re * num_re + num_im * num_im;
            let den_sq = (den_re * den_re + den_im * den_im).max(1e-30);
            let mag_sq = (num_sq / den_sq).max(1e-18);
            total_db += 10.0 * mag_sq.log10();
        }
        out_db[idx] = if total_db.is_finite() {
            total_db.clamp(-96.0, 96.0)
        } else {
            0.0
        };
    }
    Ok(())
}

/// Deterministic fuel cost for `dsp_biquad_response`.
pub fn biquad_response_fuel_cost(num_sections: usize, num_freqs: usize) -> u64 {
    (num_sections.max(1) as u64)
        .saturating_mul(num_freqs.max(1) as u64)
        .saturating_mul(4)
        .max(64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fft_roundtrip_and_parseval_accuracy() {
        let n = 1024;
        let orig_re: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / n as f64;
                0.6 * (2.0 * PI * 7.0 * t).sin() + 0.3 * (2.0 * PI * 31.0 * t).cos()
            })
            .collect();
        let mut re = orig_re.clone();
        let mut im = vec![0.0_f64; n];

        let time_energy: f64 = re.iter().map(|x| x * x).sum();
        fft_f64_in_place(&mut re, &mut im, false).unwrap();

        // Parseval's theorem: sum |x[n]|^2 == (1/N) * sum |X[k]|^2
        let freq_energy: f64 = re
            .iter()
            .zip(im.iter())
            .map(|(r, i)| r * r + i * i)
            .sum::<f64>()
            / (n as f64);
        assert!(
            (time_energy - freq_energy).abs() < 1e-10,
            "Parseval mismatch: {time_energy} vs {freq_energy}"
        );

        // Inverse FFT recovers original samples to < 1e-12
        fft_f64_in_place(&mut re, &mut im, true).unwrap();
        for i in 0..n {
            assert!(
                (re[i] - orig_re[i]).abs() < 1e-12,
                "sample {i} mismatch: {} vs {}",
                re[i],
                orig_re[i]
            );
            assert!(im[i].abs() < 1e-12);
        }
    }

    #[test]
    fn test_fft_convolution_matches_direct_convolution_exactly() {
        let input: Vec<f64> = (0..256)
            .map(|i| ((i as f64) * 0.13).sin() * 0.7)
            .collect();
        let ir: Vec<f64> = (0..129)
            .map(|k| {
                let decay = (-0.03 * k as f64).exp();
                decay * ((k as f64) * 0.41).cos() * 0.25
            })
            .collect();

        let out_len = input.len() + ir.len() - 1;
        let mut expected = vec![0.0_f64; out_len];
        for (i, &x) in input.iter().enumerate() {
            for (k, &h) in ir.iter().enumerate() {
                expected[i + k] += x * h;
            }
        }

        let mut actual = vec![0.0_f64; out_len];
        let written = convolve_f64(&input, &ir, &mut actual).unwrap();
        assert_eq!(written, out_len);

        for i in 0..out_len {
            assert!(
                (actual[i] - expected[i]).abs() < 1e-11,
                "sample {i} mismatch: actual={} expected={}",
                actual[i],
                expected[i]
            );
        }
    }

    #[test]
    fn test_biquad_peaking_shelf_and_frequency_response() {
        let sr = 48_000.0;
        // +6 dB peaking EQ at 1000 Hz, Q = 1.414
        let peak = biquad_coeffs_f64(0, sr, 1000.0, 6.0, 1.414).unwrap();
        let freqs = [20.0, 100.0, 1000.0, 10_000.0];
        let mut db = [0.0_f64; 4];
        biquad_response_db_f64(&[peak], sr, &freqs, &mut db).unwrap();

        assert!(db[0].abs() < 0.05, "20 Hz should be ~0 dB, got {}", db[0]);
        assert!(
            (db[2] - 6.0).abs() < 0.02,
            "1 kHz peak must be +6.0 dB, got {}",
            db[2]
        );
        assert!(db[3].abs() < 0.1, "10 kHz should be ~0 dB, got {}", db[3]);

        // 2nd-order Low-Pass at 500 Hz, Q = 0.7071 -> -3 dB at 500 Hz, strongly attenuated at 4 kHz
        let lp = biquad_coeffs_f64(3, sr, 500.0, 0.0, std::f64::consts::FRAC_1_SQRT_2).unwrap();
        let lp_freqs = [50.0, 500.0, 4000.0];
        let mut lp_db = [0.0_f64; 3];
        biquad_response_db_f64(&[lp], sr, &lp_freqs, &mut lp_db).unwrap();
        assert!(lp_db[0].abs() < 0.1);
        assert!((lp_db[1] + 3.01).abs() < 0.15, "LP -3dB corner got {}", lp_db[1]);
        assert!(lp_db[2] < -30.0, "4 kHz should be < -30 dB, got {}", lp_db[2]);
    }
}
