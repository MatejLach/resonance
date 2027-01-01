//! Optional external Audio DSP hook and safe integer <-> 64-bit float PCM conversion.
//!
//! # Bit-Perfect Bypass Invariant
//! Resonance Core itself implements **zero** software volume, EQ, crossfeed, or resampling.
//! When no DSP plugins are enabled (`AudioDspPipeline::active_stages()` is empty), this
//! module is completely bypassed and integer PCM frames flow bit-for-bit untouched from
//! decoder to hardware DAC.
//!
//! When a user explicitly enables one or more sandboxed DSP plugins, audio packets are
//! converted to normalized 64-bit IEEE-754 floating-point samples (`[-1.0, 1.0]`), processed
//! inside isolated plugin sandboxes, sanitized against NaN/Inf/overload (speaker protection),
//! and quantized back to the DAC's exact native integer format — while updating the
//! transparent `SignalPath` to `BitPerfectVerdict::EnhancedByPlugins`.

use resonance_core::{BitPerfectPcmFormat, DspTelemetry, Result};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::decoder::BitPerfectDecoder;

/// Human-readable description of one active DSP plugin stage for the Signal Path display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DspStageSummary {
    pub plugin_id: String,
    pub plugin_name: String,
    pub detail: String,
}

/// Output stream format negotiated by an active DSP chain (supports SRC & Procedural EQ).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DspOutputFormat {
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: u8,
}

/// Clipping and peak-level telemetry produced during float-to-integer quantization.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct QuantizeStats {
    pub clipped_samples: u64,
    pub peak_abs: f64,
}

/// Hook implemented by `resonance-plugins` and injected optionally into `LocalBitPerfectPlayer`
/// and `PlaybackManager`.
pub trait AudioDspPipeline: Send + Sync {
    /// Currently active DSP plugin stages in execution order.
    /// Empty means strict bit-perfect bypass (zero conversion, zero processing).
    fn active_stages(&self) -> Vec<DspStageSummary>;

    /// Monotonically incremented whenever active DSP plugins or their settings change.
    fn revision(&self) -> u64;

    /// Negotiate the output audio format produced by this DSP chain for the given input format.
    ///
    /// Chains without Sample Rate Conversion or channel-layout plugins return the input format
    /// unchanged. Chains containing a transform plugin may return an upsampled rate
    /// or transformed channel count so the DAC clock locks to the exact output format.
    fn negotiate_output_format(
        &self,
        sample_rate: u32,
        channels: u8,
        bit_depth: u8,
    ) -> Result<DspOutputFormat> {
        Ok(DspOutputFormat {
            sample_rate,
            channels,
            bit_depth,
        })
    }

    /// Notify active DSP plugins of stream parameters (sample rate, channels, bit depth).
    fn prepare_stream(&self, sample_rate: u32, channels: u8, bit_depth: u8) -> Result<()>;

    /// Reset internal DSP delay lines / filter state (called on seek or track change).
    fn reset(&self);

    /// Process interleaved normalized `f64` samples (`[-1.0, 1.0]`) in-place through all
    /// active DSP plugins in priority order (same sample rate and channel count).
    fn process_interleaved_f64(
        &self,
        samples: &mut [f64],
        channels: u8,
        sample_rate: u32,
    ) -> Result<()>;

    /// Process or transform interleaved normalized `f64` samples (`[-1.0, 1.0]`) through all
    /// active DSP plugins, supporting variable frame counts (SRC) and channel counts
    /// (Procedural EQ / channel matrixing).
    ///
    /// Returns `(output_channels, output_sample_rate)` describing `output`.
    fn process_or_transform_f64(
        &self,
        input: &[f64],
        in_channels: u8,
        in_sample_rate: u32,
        output: &mut Vec<f64>,
    ) -> Result<(u8, u32)> {
        output.clear();
        output.extend_from_slice(input);
        self.process_interleaved_f64(output, in_channels, in_sample_rate)?;
        Ok((in_channels, in_sample_rate))
    }

    /// Record speaker-protection quantization clipping & peak level telemetry for this chain.
    fn record_quantize_stats(&self, _clipped_samples: u64, _peak_abs: f64) {}

    /// Live DSP telemetry (processing speed multiplier `Nx`, clipped sample count, peak dBFS).
    fn telemetry(&self) -> Option<DspTelemetry> {
        None
    }

    /// Obtain a zone-scoped pipeline handle if this implementation supports per-zone DSP chains.
    fn for_zone(&self, _zone_id: &str) -> Option<Arc<dyn AudioDspPipeline>> {
        None
    }

    /// Create an isolated per-stream DSP pipeline session with independent filter/delay-line
    /// state so concurrent streams never corrupt each other's stateful filters or contend on a
    /// shared pipeline lock.
    fn new_stream_session(&self) -> Option<Arc<dyn AudioDspPipeline>> {
        None
    }

    /// Current software volume percentage (`0..=100`) if a Software Volume plugin is active.
    fn software_volume(&self) -> Option<u8> {
        None
    }

    /// Update software volume percentage (`0..=100`) on an active Software Volume plugin.
    /// Returns `Ok(true)` if handled by a plugin, `Ok(false)` if no software volume plugin is active.
    fn set_software_volume(&self, _volume: u8) -> Result<bool> {
        Ok(false)
    }

    /// Current software mute state if a Software Volume plugin is active.
    fn software_muted(&self) -> Option<bool> {
        None
    }

    /// Update software mute state on an active Software Volume plugin.
    fn set_software_mute(&self, _muted: bool) -> Result<bool> {
        Ok(false)
    }
}

/// Convert packed integer PCM bytes into normalized 64-bit floating-point samples in `[-1.0, 1.0]`.
pub fn decode_pcm_bytes_to_f64(bytes: &[u8], fmt: BitPerfectPcmFormat, out: &mut Vec<f64>) {
    out.clear();
    let bps = fmt.bytes_per_sample();
    let sample_count = bytes.len() / bps;
    out.reserve(sample_count);

    match fmt {
        BitPerfectPcmFormat::S16Le => {
            const SCALE: f64 = 1.0 / 32_768.0;
            for chunk in bytes.as_chunks::<2>().0 {
                let v = i16::from_le_bytes(*chunk) as f64;
                out.push(v * SCALE);
            }
        }
        BitPerfectPcmFormat::S24_3Le => {
            const SCALE: f64 = 1.0 / 8_388_608.0;
            for chunk in bytes.as_chunks::<3>().0 {
                let raw = (chunk[0] as i32)
                    | ((chunk[1] as i32) << 8)
                    | (((chunk[2] as i8) as i32) << 16);
                out.push(raw as f64 * SCALE);
            }
        }
        BitPerfectPcmFormat::S24In32LowLe => {
            const SCALE: f64 = 1.0 / 8_388_608.0;
            for chunk in bytes.as_chunks::<4>().0 {
                let raw = i32::from_le_bytes(*chunk);
                // Sign-extend from 24 bits in low bits
                let s24 = (raw << 8) >> 8;
                out.push(s24 as f64 * SCALE);
            }
        }
        BitPerfectPcmFormat::S24In32HighLe => {
            const SCALE: f64 = 1.0 / 2_147_483_648.0;
            for chunk in bytes.as_chunks::<4>().0 {
                let raw = i32::from_le_bytes(*chunk);
                out.push(raw as f64 * SCALE);
            }
        }
        BitPerfectPcmFormat::S32Le => {
            const SCALE: f64 = 1.0 / 2_147_483_648.0;
            for chunk in bytes.as_chunks::<4>().0 {
                let raw = i32::from_le_bytes(*chunk);
                out.push(raw as f64 * SCALE);
            }
        }
    }
}

/// Speaker-protection sanitizer: replaces NaN/Inf with silence (`0.0`) and hard-limits to `[-1.0, 1.0]`.
#[inline]
pub fn sanitize_f64_sample(s: f64) -> f64 {
    if !s.is_finite() {
        0.0
    } else {
        s.clamp(-1.0, 1.0)
    }
}

/// Convert normalized `f64` samples back into packed integer PCM bytes with speaker protection,
/// returning peak level and clipped-sample telemetry.
pub fn encode_f64_to_pcm_bytes_with_stats(
    samples: &[f64],
    fmt: BitPerfectPcmFormat,
    out: &mut Vec<u8>,
) -> QuantizeStats {
    out.clear();
    out.reserve(samples.len() * fmt.bytes_per_sample());

    let mut stats = QuantizeStats::default();
    let mut inspect = |s: f64| -> f64 {
        if !s.is_finite() {
            stats.clipped_samples += 1;
            return 0.0;
        }
        let abs = s.abs();
        if abs > stats.peak_abs {
            stats.peak_abs = abs;
        }
        if abs > 1.0 {
            stats.clipped_samples += 1;
            s.clamp(-1.0, 1.0)
        } else {
            s
        }
    };

    match fmt {
        BitPerfectPcmFormat::S16Le => {
            for &s in samples {
                let clamped = inspect(s);
                let scaled = (clamped * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
                out.extend_from_slice(&scaled.to_le_bytes());
            }
        }
        BitPerfectPcmFormat::S24_3Le => {
            for &s in samples {
                let clamped = inspect(s);
                let scaled = (clamped * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                let b = scaled.to_le_bytes();
                out.extend_from_slice(&[b[0], b[1], b[2]]);
            }
        }
        BitPerfectPcmFormat::S24In32LowLe => {
            for &s in samples {
                let clamped = inspect(s);
                let scaled = (clamped * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                out.extend_from_slice(&scaled.to_le_bytes());
            }
        }
        BitPerfectPcmFormat::S24In32HighLe => {
            for &s in samples {
                let clamped = inspect(s);
                let scaled24 = (clamped * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                let high = scaled24 << 8;
                out.extend_from_slice(&high.to_le_bytes());
            }
        }
        BitPerfectPcmFormat::S32Le => {
            for &s in samples {
                let clamped = inspect(s);
                let scaled = (clamped * 2_147_483_648.0)
                    .round()
                    .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
                out.extend_from_slice(&scaled.to_le_bytes());
            }
        }
    }

    stats
}

/// Convert normalized `f64` samples back into packed integer PCM bytes with speaker protection.
pub fn encode_f64_to_pcm_bytes(samples: &[f64], fmt: BitPerfectPcmFormat, out: &mut Vec<u8>) {
    let _ = encode_f64_to_pcm_bytes_with_stats(samples, fmt, out);
}

/// Decode a local file, run all active DSP plugins on its integer PCM packets, and emit
/// an uncompressed WAV stream at the negotiated output sample rate, channels, and bit depth.
pub fn unpack_file_to_dsp_wav<W: Write>(
    path: &Path,
    dsp: &dyn AudioDspPipeline,
    writer: &mut W,
) -> Result<()> {
    let decoder = BitPerfectDecoder::open(path)?;
    unpack_decoder_to_dsp_wav(decoder, dsp, writer)
}

/// Decode in-memory lossless audio bytes, run all active DSP plugins, and emit WAV.
pub fn unpack_bytes_to_dsp_wav<W: Write>(
    bytes: Vec<u8>,
    codec: resonance_core::AudioCodec,
    label: &str,
    dsp: &dyn AudioDspPipeline,
    writer: &mut W,
) -> Result<()> {
    let decoder = BitPerfectDecoder::open_bytes(bytes, codec, label)?;
    unpack_decoder_to_dsp_wav(decoder, dsp, writer)
}

fn pcm_format_for_bit_depth(bit_depth: u8) -> BitPerfectPcmFormat {
    match bit_depth {
        1..=16 => BitPerfectPcmFormat::S16Le,
        17..=24 => BitPerfectPcmFormat::S24_3Le,
        _ => BitPerfectPcmFormat::S32Le,
    }
}

fn unpack_decoder_to_dsp_wav<W: Write>(
    mut decoder: BitPerfectDecoder,
    dsp: &dyn AudioDspPipeline,
    writer: &mut W,
) -> Result<()> {
    let spec = decoder.spec.clone();
    let in_pcm_fmt = pcm_format_for_bit_depth(spec.bit_depth);
    if !dsp.active_stages().is_empty() {
        dsp.prepare_stream(spec.sample_rate, spec.channels, spec.bit_depth)?;
        dsp.reset();
    }
    let dsp_active = !dsp.active_stages().is_empty();
    let out_fmt = if dsp_active {
        dsp.negotiate_output_format(spec.sample_rate, spec.channels, spec.bit_depth)?
    } else {
        DspOutputFormat {
            sample_rate: spec.sample_rate,
            channels: spec.channels,
            bit_depth: spec.bit_depth,
        }
    };
    let out_pcm_fmt = if dsp_active {
        pcm_format_for_bit_depth(out_fmt.bit_depth)
    } else {
        in_pcm_fmt
    };

    let mut all_pcm = Vec::new();
    let mut f64_in = Vec::new();
    let mut f64_out = Vec::new();
    let mut out_pkt = Vec::new();
    let mut actual_channels = if dsp_active {
        out_fmt.channels
    } else {
        spec.channels
    };
    let mut actual_rate = if dsp_active {
        out_fmt.sample_rate
    } else {
        spec.sample_rate
    };
    let mut committed_fmt: Option<(u8, u32)> = None;

    while let Some(pkt) = decoder.next_packet(in_pcm_fmt)? {
        if !dsp_active || dsp.active_stages().is_empty() {
            if let Some((c_ch, c_sr)) = committed_fmt
                && (c_ch != spec.channels || c_sr != spec.sample_rate)
            {
                return Err(resonance_core::ResonanceError::Plugin(
                    "DSP format-transform plugin was disabled mid-decode".into(),
                ));
            }
            if out_pcm_fmt == in_pcm_fmt {
                all_pcm.extend_from_slice(&pkt.bytes);
            } else {
                decode_pcm_bytes_to_f64(&pkt.bytes, in_pcm_fmt, &mut f64_in);
                encode_f64_to_pcm_bytes(&f64_in, out_pcm_fmt, &mut out_pkt);
                all_pcm.extend_from_slice(&out_pkt);
            }
            actual_channels = spec.channels;
            actual_rate = spec.sample_rate;
            committed_fmt.get_or_insert((actual_channels, actual_rate));
        } else {
            decode_pcm_bytes_to_f64(&pkt.bytes, in_pcm_fmt, &mut f64_in);
            if let Ok((ch, sr)) =
                dsp.process_or_transform_f64(&f64_in, spec.channels, spec.sample_rate, &mut f64_out)
            {
                if let Some((c_ch, c_sr)) = committed_fmt
                    && (c_ch != ch || c_sr != sr)
                {
                    return Err(resonance_core::ResonanceError::Plugin(format!(
                        "DSP output format ({ch}ch / {sr} Hz) changed mid-decode from {c_ch}ch / {c_sr} Hz"
                    )));
                }
                actual_channels = ch;
                actual_rate = sr;
                committed_fmt.get_or_insert((actual_channels, actual_rate));
                let stats = encode_f64_to_pcm_bytes_with_stats(&f64_out, out_pcm_fmt, &mut out_pkt);
                dsp.record_quantize_stats(stats.clipped_samples, stats.peak_abs);
                all_pcm.extend_from_slice(&out_pkt);
            } else {
                if let Some((c_ch, c_sr)) = committed_fmt
                    && (c_ch != spec.channels || c_sr != spec.sample_rate)
                {
                    return Err(resonance_core::ResonanceError::Plugin(
                        "DSP format-transform plugin faulted mid-decode".into(),
                    ));
                }
                // Fail-safe pass-through re-encoded to out_pcm_fmt so the WAV data chunk stays format-consistent.
                actual_channels = spec.channels;
                actual_rate = spec.sample_rate;
                committed_fmt.get_or_insert((actual_channels, actual_rate));
                encode_f64_to_pcm_bytes(&f64_in, out_pcm_fmt, &mut out_pkt);
                all_pcm.extend_from_slice(&out_pkt);
            }
        }
    }

    let bytes_per_sample = out_pcm_fmt.bytes_per_sample() as u16;
    let bits_per_sample = bytes_per_sample.saturating_mul(8);
    let channels = actual_channels as u16;
    let block_align = channels.saturating_mul(bytes_per_sample);
    let byte_rate = actual_rate.saturating_mul(block_align as u32);
    let data_len = all_pcm.len().min(u32::MAX as usize) as u32;
    let riff_len = 36u32.saturating_add(data_len);

    writer.write_all(b"RIFF")?;
    writer.write_all(&riff_len.to_le_bytes())?;
    writer.write_all(b"WAVE")?;
    writer.write_all(b"fmt ")?;
    writer.write_all(&16u32.to_le_bytes())?;
    writer.write_all(&1u16.to_le_bytes())?; // PCM integer
    writer.write_all(&channels.to_le_bytes())?;
    writer.write_all(&actual_rate.to_le_bytes())?;
    writer.write_all(&byte_rate.to_le_bytes())?;
    writer.write_all(&block_align.to_le_bytes())?;
    writer.write_all(&bits_per_sample.to_le_bytes())?;
    writer.write_all(b"data")?;
    writer.write_all(&data_len.to_le_bytes())?;
    writer.write_all(&all_pcm)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pcm_f64_roundtrip_and_speaker_protection() {
        // 16-bit exact roundtrip
        let samples_i16: [i16; 4] = [-32768, -12345, 0, 32767];
        let mut raw = Vec::new();
        for s in samples_i16 {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let mut f64_buf = Vec::new();
        decode_pcm_bytes_to_f64(&raw, BitPerfectPcmFormat::S16Le, &mut f64_buf);
        let mut reencoded = Vec::new();
        encode_f64_to_pcm_bytes(&f64_buf, BitPerfectPcmFormat::S16Le, &mut reencoded);
        assert_eq!(raw, reencoded);

        // Speaker protection against NaN, +Inf, -Inf, and huge overdrive
        let dangerous = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 9999.0, -9999.0];
        let mut safe_bytes = Vec::new();
        encode_f64_to_pcm_bytes(&dangerous, BitPerfectPcmFormat::S16Le, &mut safe_bytes);
        let out: Vec<i16> = safe_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();
        assert_eq!(out, vec![0, 0, 0, 32767, -32768]);
    }

    #[test]
    fn test_pcm_format_bit_depth_mapping_and_midstream_dsp_fault_wav_consistency() {
        assert_eq!(pcm_format_for_bit_depth(8), BitPerfectPcmFormat::S16Le);
        assert_eq!(pcm_format_for_bit_depth(16), BitPerfectPcmFormat::S16Le);
        assert_eq!(pcm_format_for_bit_depth(20), BitPerfectPcmFormat::S24_3Le);
        assert_eq!(pcm_format_for_bit_depth(24), BitPerfectPcmFormat::S24_3Le);
        assert_eq!(pcm_format_for_bit_depth(32), BitPerfectPcmFormat::S32Le);

        // Build a 16-bit 44.1 kHz stereo WAV and feed it through a DSP pipeline that negotiates
        // 24-bit output and faults mid-stream; emitted WAV header & data chunk must stay consistent.
        let frames = 256usize;
        let data_bytes = (frames * 2 * 2) as u32;
        let mut src_wav = Vec::with_capacity(44 + data_bytes as usize);
        src_wav.extend_from_slice(b"RIFF");
        src_wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        src_wav.extend_from_slice(b"WAVEfmt ");
        src_wav.extend_from_slice(&16u32.to_le_bytes());
        src_wav.extend_from_slice(&1u16.to_le_bytes());
        src_wav.extend_from_slice(&2u16.to_le_bytes());
        src_wav.extend_from_slice(&44_100u32.to_le_bytes());
        src_wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        src_wav.extend_from_slice(&4u16.to_le_bytes());
        src_wav.extend_from_slice(&16u16.to_le_bytes());
        src_wav.extend_from_slice(b"data");
        src_wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..(frames * 2) {
            src_wav.extend_from_slice(&((i as i16).wrapping_mul(17)).to_le_bytes());
        }

        struct Faulting24BitDsp;
        impl AudioDspPipeline for Faulting24BitDsp {
            fn active_stages(&self) -> Vec<DspStageSummary> {
                vec![DspStageSummary {
                    plugin_id: "org.test.faulting".into(),
                    plugin_name: "Faulting DSP".into(),
                    detail: "24-bit test stage".into(),
                }]
            }
            fn revision(&self) -> u64 {
                1
            }
            fn negotiate_output_format(
                &self,
                in_rate: u32,
                in_channels: u8,
                _in_bit_depth: u8,
            ) -> Result<DspOutputFormat> {
                Ok(DspOutputFormat {
                    sample_rate: in_rate,
                    channels: in_channels,
                    bit_depth: 24,
                })
            }
            fn prepare_stream(&self, _sample_rate: u32, _channels: u8, _bit_depth: u8) -> Result<()> {
                Ok(())
            }
            fn reset(&self) {}
            fn process_interleaved_f64(
                &self,
                _samples: &mut [f64],
                _channels: u8,
                _sample_rate: u32,
            ) -> Result<()> {
                Err(resonance_core::ResonanceError::Plugin("simulated DSP trap".into()))
            }
        }

        let mut out_wav = Vec::new();
        unpack_bytes_to_dsp_wav(
            src_wav,
            resonance_core::AudioCodec::Wav,
            "test.wav",
            &Faulting24BitDsp,
            &mut out_wav,
        )
        .unwrap();
        assert_eq!(&out_wav[0..4], b"RIFF");
        assert_eq!(&out_wav[8..12], b"WAVE");
        let out_channels = u16::from_le_bytes([out_wav[22], out_wav[23]]);
        let out_bits = u16::from_le_bytes([out_wav[34], out_wav[35]]);
        let out_block_align = u16::from_le_bytes([out_wav[32], out_wav[33]]);
        let out_data_len = u32::from_le_bytes([out_wav[40], out_wav[41], out_wav[42], out_wav[43]]) as usize;
        assert_eq!(out_channels, 2);
        assert_eq!(out_bits, 24);
        assert_eq!(out_block_align, 6);
        assert_eq!(out_data_len, frames * 6);
        assert_eq!(out_wav.len(), 44 + out_data_len);
    }
}

