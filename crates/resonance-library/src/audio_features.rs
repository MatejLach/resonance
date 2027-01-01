//! Lightweight, strictly local, pure-Rust audio feature extractor.
//!
//! Decodes a representative window of a local audio file read-only via `symphonia`
//! and computes compact acoustic descriptors for in-library Sonic Neighbors & Hidden Gems
//! discovery:
//! - Estimated tempo (BPM) via positive spectral-flux onset autocorrelation
//! - Spectral centroid (brightness in Hz) & 85% spectral rolloff (Hz) via radix-2 FFT
//! - Zero-crossing rate (percussive / noisy vs. harmonic texture)
//! - RMS loudness (dBFS), peak level (dBFS), and dynamic range (DR estimate in dB)
//! - Normalized acoustic energy (`0.0..=1.0`) and tonal warmth (`0.0..=1.0`)
//!
//! Never modifies audio files on disk and makes zero network requests. Can be toggled off
//! in settings (`discover.enable_audio_analysis = false`) to reduce CPU/I/O usage.

use chrono::Utc;
use resonance_core::{
    AudioAnalysisReport, AudioAnalysisStatus, DiscoverConfig, PluginTrackUri, ResonanceError,
    Result, TrackAudioFeatures,
};
use resonance_db::Database;
use std::f32::consts::PI;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

/// Target analysis sample rate (~22.05 kHz is ample up to 11 kHz brightness & BPM onset flux
/// while keeping CPU usage tiny even on 192 kHz / 24-bit hi-res files).
const TARGET_ANALYSIS_SR: u32 = 22_050;
/// Analyze up to 45 seconds of representative audio per track.
const MAX_ANALYSIS_SECONDS: f32 = 45.0;
/// Skip up to the first 15 seconds on longer tracks so intros don't skew tempo/loudness.
const INTRO_SKIP_SECONDS: f32 = 15.0;
const FFT_SIZE: usize = 1024;
const FFT_HOP: usize = 512;

/// Purely mathematical acoustic descriptor output for a mono `f32` PCM buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct RawAudioFeatures {
    pub bpm: Option<f32>,
    pub spectral_centroid_hz: f32,
    pub spectral_rolloff_hz: f32,
    pub zero_crossing_rate: f32,
    pub rms_db: f32,
    pub peak_db: f32,
    pub dynamic_range_db: f32,
    pub energy: f32,
    pub warmth: f32,
}

/// Extract acoustic descriptors directly from a local audio file (read-only).
pub fn extract_audio_features_from_file(
    track_id: &str,
    path: &Path,
) -> Result<TrackAudioFeatures> {
    let (mono, effective_sr) = decode_representative_mono_window(path)?;
    let raw = analyze_mono_samples(&mono, effective_sr)?;
    Ok(TrackAudioFeatures {
        track_id: track_id.to_string(),
        bpm: raw.bpm,
        spectral_centroid_hz: raw.spectral_centroid_hz,
        spectral_rolloff_hz: raw.spectral_rolloff_hz,
        zero_crossing_rate: raw.zero_crossing_rate,
        rms_db: raw.rms_db,
        peak_db: raw.peak_db,
        dynamic_range_db: raw.dynamic_range_db,
        energy: raw.energy,
        warmth: raw.warmth,
        analyzed_at: Utc::now().timestamp(),
    })
}

/// Decode up to `MAX_ANALYSIS_SECONDS` of mono `f32` samples from `path`, decimated cleanly
/// down to ~22 kHz so hi-res files analyze quickly with low memory overhead.
fn decode_representative_mono_window(path: &Path) -> Result<(Vec<f32>, f32)> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
    }))
    .map_err(|_| {
        ResonanceError::Decode(format!(
            "corrupt audio container header while probing {}",
            path.display()
        ))
    })?
    .map_err(|e| ResonanceError::Decode(format!("probe failed for {}: {e}", path.display())))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| ResonanceError::Decode("no audio track found".into()))?;
    let track_id = track.id;
    let src_sr = track.codec_params.sample_rate.unwrap_or(44_100).max(8_000);
    let total_frames_est = track.codec_params.n_frames;

    // Integer decimation stride so we land near ~22 kHz without heavy polyphase resampling
    let stride = (src_sr / TARGET_ANALYSIS_SR).max(1) as usize;
    let effective_sr = (src_sr as f32) / (stride as f32);

    // Skip intro on tracks longer than ~55 seconds so analysis reflects the body of the song
    let skip_frames: usize = match total_frames_est {
        Some(n) if (n as f32 / src_sr as f32) > (MAX_ANALYSIS_SECONDS + INTRO_SKIP_SECONDS) => {
            (INTRO_SKIP_SECONDS * src_sr as f32) as usize
        }
        _ => 0,
    };

    let target_mono_samples = (MAX_ANALYSIS_SECONDS * effective_sr) as usize;
    let mut mono = Vec::with_capacity(target_mono_samples.min(1_200_000));

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| ResonanceError::Decode(format!("decoder init failed: {e}")))?;

    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut frames_seen: usize = 0;

    if skip_frames > 0 {
        let seek_secs = INTRO_SKIP_SECONDS as u64;
        if format
            .seek(
                symphonia::core::formats::SeekMode::Coarse,
                symphonia::core::formats::SeekTo::Time {
                    time: symphonia::core::units::Time::new(seek_secs, 0.0),
                    track_id: Some(track_id),
                },
            )
            .is_ok()
        {
            decoder.reset();
            frames_seen = skip_frames;
        }
    }

    while mono.len() < target_mono_samples {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(ref ioe))
                if ioe.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(_) => break,
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };

        let spec = *decoded.spec();
        let channels = spec.channels.count();
        let frames_in_pkt = decoded.frames();
        if channels == 0 || frames_in_pkt == 0 {
            continue;
        }

        // Fast-skip packets entirely within the intro skip window
        if frames_seen + frames_in_pkt <= skip_frames {
            frames_seen += frames_in_pkt;
            continue;
        }

        let buf = sample_buf.get_or_insert_with(|| {
            SampleBuffer::<f32>::new(decoded.capacity() as u64, spec)
        });
        if buf.capacity() < frames_in_pkt.saturating_mul(channels) {
            *buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();

        let start_frame = skip_frames.saturating_sub(frames_seen);
        let mut f = start_frame;
        while f < frames_in_pkt && mono.len() < target_mono_samples {
            if (frames_seen + f).is_multiple_of(stride) {
                let base = f * channels;
                if base.saturating_add(channels) <= samples.len() {
                    let mut sum = 0.0f32;
                    for c in 0..channels {
                        sum += samples[base + c];
                    }
                    mono.push(sum / (channels as f32));
                }
            }
            f += 1;
        }
        frames_seen += frames_in_pkt;
    }

    if mono.len() < FFT_SIZE {
        return Err(ResonanceError::Decode(
            "audio file too short for feature extraction".into(),
        ));
    }

    Ok((mono, effective_sr))
}

/// Pure-Rust acoustic analysis on normalized mono `f32` PCM (`-1.0..=1.0`).
pub fn analyze_mono_samples(samples: &[f32], sample_rate: f32) -> Result<RawAudioFeatures> {
    if samples.len() < FFT_SIZE || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return Err(ResonanceError::Decode(
            "insufficient audio samples for acoustic feature extraction".into(),
        ));
    }

    let mut sum_sq = 0.0f64;
    let mut peak = 0.0f32;
    let mut zc_count = 0usize;
    let mut prev_sign = samples[0] >= 0.0;
    for &s in samples {
        let a = s.abs();
        sum_sq += (s as f64) * (s as f64);
        if a > peak {
            peak = a;
        }
        let sign = s >= 0.0;
        if sign != prev_sign {
            zc_count += 1;
            prev_sign = sign;
        }
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    let rms_db = linear_to_db(rms);
    let peak_db = linear_to_db(peak);
    let zero_crossing_rate = (zc_count as f32) / (samples.len().saturating_sub(1).max(1) as f32);

    // 50 ms frame loudness spread blended with crest factor for dynamic range
    let block_len = ((sample_rate * 0.05) as usize).max(256);
    let mut active_block_dbs = Vec::with_capacity(samples.len() / block_len + 1);
    for chunk in samples.chunks_exact(block_len) {
        let mut b_sq = 0.0f64;
        for &s in chunk {
            b_sq += (s as f64) * (s as f64);
        }
        let b_rms = (b_sq / block_len as f64).sqrt() as f32;
        if b_rms > 1e-4 {
            active_block_dbs.push(linear_to_db(b_rms));
        }
    }
    let dynamic_range_db = if active_block_dbs.len() >= 8 {
        active_block_dbs.sort_by(|a, b| a.total_cmp(b));
        let p95 = active_block_dbs[(active_block_dbs.len() * 95) / 100];
        let p30 = active_block_dbs[(active_block_dbs.len() * 30) / 100];
        let spread = (p95 - p30).clamp(0.0, 30.0);
        let crest = (peak_db - rms_db).clamp(0.0, 30.0);
        (0.55 * crest + 0.45 * spread).clamp(1.0, 30.0)
    } else {
        (peak_db - rms_db).clamp(1.0, 30.0)
    };

    // Short-time Fourier transform (Hann window, 1024-pt FFT, 512 hop)
    let hann: Vec<f32> = (0..FFT_SIZE)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (FFT_SIZE as f32 - 1.0)).cos()))
        .collect();

    let half_bins = FFT_SIZE / 2;
    let bin_hz = sample_rate / (FFT_SIZE as f32);
    let mut prev_mag = vec![0.0f32; half_bins];
    let mut onset_flux = Vec::with_capacity(samples.len() / FFT_HOP);

    let mut centroid_acc = 0.0f64;
    let mut rolloff_acc = 0.0f64;
    let mut low_band_acc = 0.0f64;
    let mut high_band_acc = 0.0f64;
    let mut active_spec_frames = 0usize;

    let mut re = vec![0.0f32; FFT_SIZE];
    let mut im = vec![0.0f32; FFT_SIZE];

    let mut pos = 0usize;
    while pos + FFT_SIZE <= samples.len() {
        for i in 0..FFT_SIZE {
            re[i] = samples[pos + i] * hann[i];
            im[i] = 0.0;
        }
        fft_in_place(&mut re, &mut im);

        let mut total_mag = 0.0f64;
        let mut weighted_freq = 0.0f64;
        let mut frame_flux = 0.0f32;
        let mut low_e = 0.0f64;
        let mut high_e = 0.0f64;

        let mut mags = [0.0f32; FFT_SIZE / 2];
        for k in 1..half_bins {
            let mag = (re[k] * re[k] + im[k] * im[k]).sqrt();
            mags[k] = mag;
            let freq = k as f32 * bin_hz;

            let diff = mag - prev_mag[k];
            if diff > 0.0 {
                // Weight 40..3000 Hz higher for beat tracking
                let w = if (40.0..=3_000.0).contains(&freq) {
                    1.35
                } else {
                    0.65
                };
                frame_flux += diff * w;
            }
            prev_mag[k] = mag;

            total_mag += mag as f64;
            weighted_freq += (mag as f64) * (freq as f64);

            if freq <= 500.0 {
                low_e += (mag as f64) * (mag as f64);
            } else if freq >= 2_000.0 {
                high_e += (mag as f64) * (mag as f64);
            }
        }
        onset_flux.push(frame_flux);

        if total_mag > 1e-4 {
            centroid_acc += weighted_freq / total_mag;

            let target = total_mag * 0.85;
            let mut cum = 0.0f64;
            let mut rolloff_hz = (half_bins - 1) as f32 * bin_hz;
            for (k, &mag) in mags.iter().enumerate().take(half_bins).skip(1) {
                cum += mag as f64;
                if cum >= target {
                    rolloff_hz = k as f32 * bin_hz;
                    break;
                }
            }
            rolloff_acc += rolloff_hz as f64;
            low_band_acc += low_e;
            high_band_acc += high_e;
            active_spec_frames += 1;
        }

        pos += FFT_HOP;
    }

    let denom = active_spec_frames.max(1) as f64;
    let spectral_centroid_hz = (centroid_acc / denom) as f32;
    let spectral_rolloff_hz = (rolloff_acc / denom) as f32;
    let warmth = {
        let total_lh = low_band_acc + high_band_acc;
        if total_lh > 1e-9 {
            (low_band_acc / total_lh).clamp(0.0, 1.0) as f32
        } else {
            0.5
        }
    };

    let flux_rate = sample_rate / (FFT_HOP as f32);
    let bpm = estimate_bpm_from_onset_flux(&onset_flux, flux_rate);

    let loudness_norm = ((rms_db + 42.0) / 36.0).clamp(0.0, 1.0);
    let flux_mean = if onset_flux.is_empty() {
        0.0
    } else {
        onset_flux.iter().sum::<f32>() / (onset_flux.len() as f32)
    };
    let flux_norm = (flux_mean / (flux_mean + 8.0)).clamp(0.0, 1.0);
    let energy = (0.65 * loudness_norm + 0.35 * flux_norm).clamp(0.0, 1.0);

    Ok(RawAudioFeatures {
        bpm,
        spectral_centroid_hz: spectral_centroid_hz.clamp(0.0, sample_rate * 0.5),
        spectral_rolloff_hz: spectral_rolloff_hz.clamp(0.0, sample_rate * 0.5),
        zero_crossing_rate: zero_crossing_rate.clamp(0.0, 1.0),
        rms_db: rms_db.clamp(-96.0, 0.0),
        peak_db: peak_db.clamp(-96.0, 0.0),
        dynamic_range_db,
        energy,
        warmth,
    })
}

/// Estimate tempo in BPM (58..=195) using locally normalized onset-flux autocorrelation.
fn estimate_bpm_from_onset_flux(flux: &[f32], flux_rate_hz: f32) -> Option<f32> {
    if flux.len() < 48 || !flux_rate_hz.is_finite() || flux_rate_hz <= 0.0 {
        return None;
    }

    // Subtract moving average (~0.75s window) so steady tones don't create false peaks
    let win = ((flux_rate_hz * 0.75) as usize).clamp(5, 64);
    let mut norm = vec![0.0f32; flux.len()];
    let mut max_val = 0.0f32;
    for i in 0..flux.len() {
        let lo = i.saturating_sub(win / 2);
        let hi = (i + win / 2 + 1).min(flux.len());
        let mean = flux[lo..hi].iter().sum::<f32>() / ((hi - lo) as f32);
        let v = (flux[i] - mean).max(0.0);
        norm[i] = v;
        if v > max_val {
            max_val = v;
        }
    }
    if max_val < 1e-4 {
        return None;
    }
    for v in &mut norm {
        *v /= max_val;
    }

    // Light 3-tap smoothing prevents fractional-bin lag peaks (e.g. lag 21.5 for 120 BPM)
    // from losing energy to integer double-period lags (lag 43.0 for 60 BPM).
    let mut smooth = vec![0.0f32; norm.len()];
    let mut smooth_max = 0.0f32;
    for i in 0..norm.len() {
        let prev = if i > 0 { norm[i - 1] } else { 0.0 };
        let next = if i + 1 < norm.len() { norm[i + 1] } else { 0.0 };
        let v = 0.25 * prev + 0.5 * norm[i] + 0.25 * next;
        smooth[i] = v;
        if v > smooth_max {
            smooth_max = v;
        }
    }
    if smooth_max > 1e-5 {
        for v in &mut smooth {
            *v /= smooth_max;
        }
    }

    let min_bpm = 58.0f32;
    let max_bpm = 195.0f32;
    let min_lag = ((60.0 * flux_rate_hz) / max_bpm).floor().max(2.0) as usize;
    let max_lag = ((60.0 * flux_rate_hz) / min_bpm)
        .ceil()
        .min((smooth.len() / 2) as f32) as usize;
    if max_lag <= min_lag + 2 {
        return None;
    }

    let mut ac = vec![0.0f32; max_lag + 1];
    let mut zero_lag_energy = 0.0f64;
    for &v in &smooth {
        zero_lag_energy += (v as f64) * (v as f64);
    }
    if zero_lag_energy < 1e-5 {
        return None;
    }

    let mut best_lag = 0usize;
    let mut best_score = 0.0f32;

    for lag in min_lag..=max_lag {
        let mut sum = 0.0f64;
        let n = smooth.len() - lag;
        for i in 0..n {
            sum += (smooth[i] as f64) * (smooth[i + lag] as f64);
        }
        // Normalize by overlap length
        let corr = (sum / (n as f64)) as f32;
        ac[lag] = corr;
    }

    // Score each lag with gentle perceptual tempo prior around ~118 BPM + harmonic reinforcement.
    // If half-lag (double BPM, still <= 185 BPM) already has strong correlation, this
    // lag is a double-period sub-harmonic (e.g. 60 BPM for a 120 BPM pulse) and is damped.
    let mut best_raw_corr = 0.0f32;
    for lag in min_lag..=max_lag {
        let bpm = (60.0 * flux_rate_hz) / (lag as f32);
        let log_dist = (bpm / 118.0).ln();
        let prior = (-0.5 * (log_dist / 0.45).powi(2)).exp();
        let double_lag_harm = ac.get(lag * 2).copied().unwrap_or(0.0);
        let half_lag = lag / 2;
        let subharmonic_damp = if half_lag >= min_lag && bpm < 95.0 {
            let half_peak = ac[half_lag.saturating_sub(1)..=(half_lag + 1).min(max_lag)]
                .iter()
                .copied()
                .fold(0.0f32, f32::max);
            if half_peak >= ac[lag] * 0.72 {
                0.45
            } else {
                1.0
            }
        } else {
            1.0
        };
        let score =
            (ac[lag] + 0.35 * double_lag_harm) * (0.55 + 0.45 * prior) * subharmonic_damp;
        if score > best_score {
            best_score = score;
            best_lag = lag;
            best_raw_corr = ac[lag];
        }
    }

    // Require clear periodicity so ambient / beatless tracks honestly return None
    let mean_corr: f32 = ac[min_lag..=max_lag].iter().sum::<f32>()
        / ((max_lag - min_lag + 1) as f32);
    if best_lag == 0 || best_raw_corr <= mean_corr * 1.25 || best_raw_corr < 0.004 {
        return None;
    }

    // Parabolic interpolation around best_lag for sub-bin BPM precision
    let refined_lag = if best_lag > min_lag && best_lag < max_lag {
        let y0 = ac[best_lag - 1];
        let y1 = ac[best_lag];
        let y2 = ac[best_lag + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom.abs() > 1e-7 {
            let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
            best_lag as f32 + delta
        } else {
            best_lag as f32
        }
    } else {
        best_lag as f32
    };

    let mut bpm = (60.0 * flux_rate_hz) / refined_lag;
    while bpm < 60.0 {
        bpm *= 2.0;
    }
    while bpm > 195.0 {
        bpm *= 0.5;
    }
    Some((bpm * 10.0).round() / 10.0)
}

/// Standard in-place iterative radix-2 Cooley-Tukey FFT (`re.len() == im.len()`, power of 2).
fn fft_in_place(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);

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

    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = -2.0 * PI / (len as f32);
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        for start in (0..n).step_by(len) {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..half {
                let u_re = re[start + k];
                let u_im = im[start + k];
                let v_re = re[start + k + half] * w_re - im[start + k + half] * w_im;
                let v_im = re[start + k + half] * w_im + im[start + k + half] * w_re;
                re[start + k] = u_re + v_re;
                im[start + k] = u_im + v_im;
                re[start + k + half] = u_re - v_re;
                im[start + k + half] = u_im - v_im;
                let next_w_re = w_re * wlen_re - w_im * wlen_im;
                let next_w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_w_re;
                w_im = next_w_im;
            }
        }
        len <<= 1;
    }
}

fn linear_to_db(v: f32) -> f32 {
    if v <= 1e-6 {
        -96.0
    } else {
        (20.0 * v.log10()).clamp(-96.0, 0.0)
    }
}

/// Server-side background coordinator for pure-Rust local acoustic feature extraction.
#[derive(Clone)]
pub struct AudioFeatureAnalyzer {
    db: Database,
    config: Arc<RwLock<DiscoverConfig>>,
    status: Arc<RwLock<AudioAnalysisStatus>>,
    run_lock: Arc<Mutex<()>>,
}

impl AudioFeatureAnalyzer {
    pub fn new(db: Database, config: Arc<RwLock<DiscoverConfig>>) -> Self {
        Self {
            db,
            config,
            status: Arc::new(RwLock::new(AudioAnalysisStatus::default())),
            run_lock: Arc::new(Mutex::new(())),
        }
    }

    pub async fn status(&self) -> AudioAnalysisStatus {
        let mut st = self.status.read().await.clone();
        if let Ok((analyzed, total)) = self.db.count_analyzed_audio_tracks().await {
            st.analyzed_tracks = analyzed;
            st.total_tracks = total;
            st.pending_tracks = total.saturating_sub(analyzed);
        }
        st
    }

    /// Analyze pending local tracks (or specific `only_ids`). Respects `enable_audio_analysis`
    /// unless `force` is explicitly requested by the user.
    pub async fn analyze_tracks(
        &self,
        only_ids: Option<&[String]>,
        force: bool,
    ) -> Result<AudioAnalysisReport> {
        let cfg = self.config.read().await.clone();
        if !cfg.enable_audio_analysis && !force {
            return Ok(AudioAnalysisReport::default());
        }

        let _guard = self.run_lock.lock().await;
        let started = Instant::now();
        let targets = self
            .db
            .list_tracks_needing_audio_analysis(force, only_ids)
            .await?;

        let (initial_analyzed, total_tracks) = self
            .db
            .count_analyzed_audio_tracks()
            .await
            .unwrap_or((0, targets.len()));

        {
            let mut st = self.status.write().await;
            st.in_progress = true;
            st.analyzed_tracks = initial_analyzed;
            st.total_tracks = total_tracks;
            st.pending_tracks = targets.len();
            st.current_track = None;
        }

        let mut report = AudioAnalysisReport {
            analyzed_tracks: 0,
            skipped_cached: if force { 0 } else { initial_analyzed },
            skipped_remote: 0,
            failed_tracks: 0,
            duration_ms: 0,
        };

        let worker_limit = std::thread::available_parallelism()
            .map(|n| n.get() / 2)
            .unwrap_or(2)
            .clamp(1, 4);
        const DB_BATCH_SIZE: usize = 16;

        let mut join_set: tokio::task::JoinSet<(
            String,
            i64,
            std::result::Result<TrackAudioFeatures, ResonanceError>,
        )> = tokio::task::JoinSet::new();
        let mut pending_writes: Vec<(TrackAudioFeatures, i64)> =
            Vec::with_capacity(DB_BATCH_SIZE);
        let mut completed_count = 0usize;

        let flush_batch = async |db: &Database,
                                 status: &Arc<RwLock<AudioAnalysisStatus>>,
                                 pending: &mut Vec<(TrackAudioFeatures, i64)>,
                                 report: &mut AudioAnalysisReport| {
            if pending.is_empty() {
                return;
            }
            let batch = std::mem::take(pending);
            let n = batch.len();
            if let Err(e) = db.upsert_track_audio_features_batch(&batch).await {
                warn!(count = n, error = %e, "failed to save audio features batch");
                report.failed_tracks += n;
            } else {
                report.analyzed_tracks += n;
                let mut st = status.write().await;
                st.analyzed_tracks = st.analyzed_tracks.saturating_add(n);
            }
        };

        for target in &targets {
            if !force && !self.config.read().await.enable_audio_analysis {
                debug!("local audio feature extraction disabled mid-run; stopping cleanly");
                join_set.abort_all();
                break;
            }

            if PluginTrackUri::is_plugin_uri(&target.file_path) {
                report.skipped_remote += 1;
                completed_count += 1;
                continue;
            }

            let tid = target.track_id.clone();
            let title = target.title.clone();
            let path = std::path::PathBuf::from(&target.file_path);
            let mtime = target.file_modified_at;

            join_set.spawn_blocking(move || {
                let res = extract_audio_features_from_file(&tid, &path);
                (title, mtime, res)
            });

            if join_set.len() >= worker_limit
                && let Some(joined) = join_set.join_next().await
            {
                completed_count += 1;
                match joined {
                    Ok((title, mtime, Ok(features))) => {
                        pending_writes.push((features, mtime));
                        let mut st = self.status.write().await;
                        st.current_track = Some(title);
                        st.pending_tracks = targets.len().saturating_sub(completed_count);
                    }
                    Ok((title, _, Err(e))) => {
                        debug!(track = %title, error = %e, "audio feature extraction skipped");
                        report.failed_tracks += 1;
                    }
                    Err(e) => {
                        warn!(error = %e, "audio feature worker panicked");
                        report.failed_tracks += 1;
                    }
                }
                if pending_writes.len() >= DB_BATCH_SIZE {
                    flush_batch(&self.db, &self.status, &mut pending_writes, &mut report).await;
                }
            }
        }

        while let Some(joined) = join_set.join_next().await {
            completed_count += 1;
            match joined {
                Ok((title, mtime, Ok(features))) => {
                    pending_writes.push((features, mtime));
                    let mut st = self.status.write().await;
                    st.current_track = Some(title);
                    st.pending_tracks = targets.len().saturating_sub(completed_count);
                }
                Ok((title, _, Err(e))) => {
                    debug!(track = %title, error = %e, "audio feature extraction skipped");
                    report.failed_tracks += 1;
                }
                Err(e) => {
                    warn!(error = %e, "audio feature worker panicked");
                    report.failed_tracks += 1;
                }
            }
            if pending_writes.len() >= DB_BATCH_SIZE {
                flush_batch(&self.db, &self.status, &mut pending_writes, &mut report).await;
            }
        }
        flush_batch(&self.db, &self.status, &mut pending_writes, &mut report).await;

        report.duration_ms = started.elapsed().as_millis() as u64;

        let (final_analyzed, final_total) = self
            .db
            .count_analyzed_audio_tracks()
            .await
            .unwrap_or((initial_analyzed + report.analyzed_tracks, total_tracks));
        {
            let mut st = self.status.write().await;
            st.in_progress = false;
            st.analyzed_tracks = final_analyzed;
            st.total_tracks = final_total;
            st.pending_tracks = final_total.saturating_sub(final_analyzed);
            st.current_track = None;
            st.last_run_at = Some(Utc::now().timestamp());
        }

        if report.analyzed_tracks > 0 {
            info!(
                analyzed = report.analyzed_tracks,
                failed = report.failed_tracks,
                duration_ms = report.duration_ms,
                "local audio feature extraction finished"
            );
        }

        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_click_track(bpm: f32, sr: f32, seconds: f32, tone_hz: f32, dynamic: bool) -> Vec<f32> {
        let total = (sr * seconds) as usize;
        let beat_interval = (sr * 60.0 / bpm) as usize;
        let mut out = vec![0.0f32; total];
        for (i, sample) in out.iter_mut().enumerate() {
            let t = i as f32 / sr;
            let in_beat = i % beat_interval;
            let env = if dynamic {
                if in_beat < (sr * 0.06) as usize {
                    (-((in_beat as f32) / (sr * 0.02))).exp()
                } else {
                    0.04
                }
            } else {
                // Brickwalled / compressed envelope with subtle beat pulse
                if in_beat < (sr * 0.08) as usize {
                    0.95
                } else {
                    0.78
                }
            };
            *sample = env * (2.0 * PI * tone_hz * t).sin();
        }
        out
    }

    #[test]
    fn test_pure_rust_extractor_measures_bpm_brightness_warmth_and_dynamic_range() {
        let sr = 22_050.0;
        let warm_dynamic = synth_click_track(120.0, sr, 12.0, 220.0, true);
        let bright_compressed = synth_click_track(96.0, sr, 12.0, 3200.0, false);

        let f_warm = analyze_mono_samples(&warm_dynamic, sr).expect("analyze warm track");
        let f_bright = analyze_mono_samples(&bright_compressed, sr).expect("analyze bright track");

        // BPM detection within +/- 3 BPM
        let bpm_warm = f_warm.bpm.expect("120 BPM detected");
        assert!(
            (bpm_warm - 120.0).abs() <= 3.0,
            "expected ~120 BPM, got {bpm_warm}"
        );
        let bpm_bright = f_bright.bpm.expect("96 BPM detected");
        assert!(
            (bpm_bright - 96.0).abs() <= 3.0,
            "expected ~96 BPM, got {bpm_bright}"
        );

        // Spectral centroid & warmth cleanly separate dark/warm vs. bright tones
        assert!(
            f_bright.spectral_centroid_hz > f_warm.spectral_centroid_hz * 5.0,
            "bright centroid ({}) should exceed warm ({})",
            f_bright.spectral_centroid_hz,
            f_warm.spectral_centroid_hz
        );
        assert!(
            f_warm.warmth > 0.7 && f_bright.warmth < 0.2,
            "warmth mismatch: warm={}, bright={}",
            f_warm.warmth,
            f_bright.warmth
        );

        // Dynamic track has much higher DR than brickwalled track
        assert!(
            f_warm.dynamic_range_db > f_bright.dynamic_range_db + 4.0,
            "expected higher DR for dynamic track: warm={} vs bright={}",
            f_warm.dynamic_range_db,
            f_bright.dynamic_range_db
        );
    }

    #[test]
    fn test_wav_file_roundtrip_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let wav_path = dir.path().join("groove.wav");

        // Write a tiny valid 16-bit mono PCM WAV (8 seconds @ 22050 Hz, 110 BPM pulse)
        let sr = 22_050u32;
        let samples = synth_click_track(110.0, sr as f32, 8.0, 440.0, true);
        let data_bytes = (samples.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&(sr * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for s in samples {
            let i = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            wav.extend_from_slice(&i.to_le_bytes());
        }
        std::fs::write(&wav_path, &wav).unwrap();

        let extracted = extract_audio_features_from_file("track-1", &wav_path).unwrap();
        assert_eq!(extracted.track_id, "track-1");
        let bpm = extracted.bpm.expect("BPM from WAV");
        assert!((bpm - 110.0).abs() <= 3.0, "expected ~110 BPM, got {bpm}");
        assert!(extracted.spectral_centroid_hz > 250.0);
        assert!(extracted.dynamic_range_db > 5.0);
    }

    #[test]
    fn test_analyze_mono_samples_rejects_non_finite_sample_rate() {
        let samples = vec![0.1f32; FFT_SIZE * 4];
        for bad_rate in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -44_100.0] {
            assert!(
                analyze_mono_samples(&samples, bad_rate).is_err(),
                "bad sample rate {bad_rate:?} must return Err without panicking"
            );
        }
    }
}
