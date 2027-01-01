//! Passive read-only stereo VU, peak-hold, 24-band spectrum, and oscilloscope analyzer.
//!
//! **Bit-Perfect Invariant**: Operates exclusively on read-only borrows of decoded PCM
//! frames or an independent read-only decode pass for remote network renderers. Not a
//! single sample bit sent to the hardware DAC or network streamer is ever altered.

use resonance_core::{AudioMeterSnapshot, BitPerfectPcmFormat};
use std::f32::consts::PI;
use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tracing::debug;

/// 24 logarithmically spaced center frequencies from 32 Hz sub-bass to 18.5 kHz air.
const BAND_FREQS_HZ: [f32; 24] = [
    32.0, 45.0, 63.0, 90.0, 125.0, 175.0, 250.0, 350.0, 500.0, 700.0, 1000.0, 1400.0, 2000.0,
    2800.0, 3600.0, 4500.0, 5600.0, 7000.0, 8800.0, 10500.0, 12500.0, 14500.0, 16500.0, 18500.0,
];

/// Time resolution (in milliseconds) of each pre-analyzed frame in `TrackMeterTimeline`.
pub const TIMELINE_FRAME_MS: u64 = 50;

/// Cap timeline memory (~20 MB max) to prevent runaway allocations on malformed streams.
const MAX_TIMELINE_FRAMES: usize = 144_000;

/// Reusable read-only stereo meter analyzer that caches the Hann window and scratch buffers
/// across frames to eliminate per-block heap allocations and repeated trig evaluations on the
/// audio playback and timeline decode hot paths.
#[derive(Debug, Default)]
pub struct MeterAnalyzer {
    left_buf: Vec<f32>,
    right_buf: Vec<f32>,
    mono_buf: Vec<f32>,
    cached_hann: Vec<f32>,
}

impl MeterAnalyzer {
    /// Create a new reusable read-only meter analyzer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Compute a real-time stereo VU / peak-hold / 24-band spectrum / waveform snapshot
    /// from read-only interleaved integer PCM bytes while reusing internal scratch buffers.
    pub fn analyze_interleaved_pcm_readonly(
        &mut self,
        bytes: &[u8],
        fmt: BitPerfectPcmFormat,
        channels: u8,
        sample_rate: u32,
        prev: &AudioMeterSnapshot,
    ) -> AudioMeterSnapshot {
        let ch = (channels.max(1)) as usize;
        let bps = fmt.bytes_per_sample();
        let frame_stride = ch * bps;
        if frame_stride == 0 || bytes.len() < frame_stride {
            return prev.clone();
        }

        let total_frames = bytes.len() / frame_stride;
        self.left_buf.clear();
        self.right_buf.clear();
        if self.left_buf.capacity() < total_frames {
            self.left_buf
                .reserve(total_frames - self.left_buf.capacity());
        }
        if self.right_buf.capacity() < total_frames {
            self.right_buf
                .reserve(total_frames - self.right_buf.capacity());
        }

        for f in 0..total_frames {
            let base = f * frame_stride;
            let l = read_normalized_sample(&bytes[base..base + bps], fmt);
            let r = if ch >= 2 {
                read_normalized_sample(&bytes[base + bps..base + 2 * bps], fmt)
            } else {
                l
            };
            self.left_buf.push(l);
            self.right_buf.push(r);
        }

        analyze_stereo_with_scratch(
            &self.left_buf,
            &self.right_buf,
            sample_rate,
            prev,
            true,
            &mut self.mono_buf,
            &mut self.cached_hann,
        )
    }

    /// Core read-only stereo meter calculation reusing cached Hann weights and mono buffer.
    pub fn analyze_stereo_f32_readonly(
        &mut self,
        left: &[f32],
        right: &[f32],
        sample_rate: u32,
        prev: &AudioMeterSnapshot,
        live_hardware_tap: bool,
    ) -> AudioMeterSnapshot {
        analyze_stereo_with_scratch(
            left,
            right,
            sample_rate,
            prev,
            live_hardware_tap,
            &mut self.mono_buf,
            &mut self.cached_hann,
        )
    }
}

/// Compute a real-time stereo VU / peak-hold / 24-band spectrum / waveform snapshot
/// from read-only interleaved integer PCM bytes.
pub fn analyze_interleaved_pcm_readonly(
    bytes: &[u8],
    fmt: BitPerfectPcmFormat,
    channels: u8,
    sample_rate: u32,
    prev: &AudioMeterSnapshot,
) -> AudioMeterSnapshot {
    let mut analyzer = MeterAnalyzer::new();
    analyzer.analyze_interleaved_pcm_readonly(bytes, fmt, channels, sample_rate, prev)
}

/// Core read-only stereo meter calculation shared by live DAC taps and `TrackMeterTimeline`.
pub fn analyze_stereo_f32_readonly(
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
    prev: &AudioMeterSnapshot,
    live_hardware_tap: bool,
) -> AudioMeterSnapshot {
    let mut mono_buf = Vec::new();
    let mut cached_hann = Vec::new();
    analyze_stereo_with_scratch(
        left,
        right,
        sample_rate,
        prev,
        live_hardware_tap,
        &mut mono_buf,
        &mut cached_hann,
    )
}

fn analyze_stereo_with_scratch(
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
    prev: &AudioMeterSnapshot,
    live_hardware_tap: bool,
    mono_buf: &mut Vec<f32>,
    cached_hann: &mut Vec<f32>,
) -> AudioMeterSnapshot {
    let total_frames = left.len().min(right.len());
    if total_frames == 0 {
        return prev.clone();
    }

    let mut sum_sq_l = 0.0f64;
    let mut sum_sq_r = 0.0f64;
    let mut peak_l = 0.0f32;
    let mut peak_r = 0.0f32;

    for f in 0..total_frames {
        let l = left[f];
        let r = right[f];
        sum_sq_l += (l as f64) * (l as f64);
        sum_sq_r += (r as f64) * (r as f64);
        peak_l = peak_l.max(l.abs());
        peak_r = peak_r.max(r.abs());
    }

    let wave_n = 48usize;
    let mut waveform_left = Vec::with_capacity(wave_n);
    let mut waveform_right = Vec::with_capacity(wave_n);
    for i in 0..wave_n {
        let idx = ((i * total_frames) / wave_n).min(total_frames - 1);
        waveform_left.push(left[idx]);
        waveform_right.push(right[idx]);
    }

    let rms_l = (sum_sq_l / total_frames as f64).sqrt() as f32;
    let rms_r = (sum_sq_r / total_frames as f64).sqrt() as f32;

    let left_rms_db = linear_to_db(rms_l);
    let right_rms_db = linear_to_db(rms_r);
    let left_peak_db = linear_to_db(peak_l);
    let right_peak_db = linear_to_db(peak_r);

    let smooth_l_rms = smooth_ballistic(prev.left_rms_db, left_rms_db, 0.42, 0.18);
    let smooth_r_rms = smooth_ballistic(prev.right_rms_db, right_rms_db, 0.42, 0.18);

    let left_peak_hold_db = left_peak_db.max((prev.left_peak_hold_db - 1.2).max(-60.0));
    let right_peak_hold_db = right_peak_db.max((prev.right_peak_hold_db - 1.2).max(-60.0));

    // Use a contiguous window at native sample rate so all 24 bands stay free of aliasing.
    let sr = sample_rate.max(8_000) as f32;
    let target_win = ((sample_rate as usize) / 40).clamp(512, 2048);
    let spec_len = total_frames.min(target_win);
    let spec_start = total_frames - spec_len;
    mono_buf.clear();
    if mono_buf.capacity() < spec_len {
        mono_buf.reserve(spec_len - mono_buf.capacity());
    }
    for f in spec_start..total_frames {
        mono_buf.push((left[f] + right[f]) * 0.5);
    }

    if mono_buf.len() >= 16 {
        let len = mono_buf.len();
        if cached_hann.len() != len {
            cached_hann.clear();
            cached_hann.reserve(len);
            let n = len as f32;
            for idx in 0..len {
                cached_hann.push(0.5 * (1.0 - (2.0 * PI * idx as f32 / n).cos()));
            }
        }
        for (sample, &win) in mono_buf.iter_mut().zip(cached_hann.iter()) {
            *sample *= win;
        }
    }

    let mut spectrum_bands = Vec::with_capacity(BAND_FREQS_HZ.len());
    for (i, &freq) in BAND_FREQS_HZ.iter().enumerate() {
        let mag = if freq < sr * 0.48 && mono_buf.len() >= 16 {
            goertzel_magnitude_windowed(mono_buf, freq, sr)
        } else {
            0.0
        };
        // Hann coherent gain is 0.5, so mag * 2.0 yields true sinusoid amplitude (0 dBFS at full scale).
        let db = linear_to_db(mag * 2.0);
        let lin = ((db + 54.0) / 54.0).clamp(0.0, 1.0);
        let norm = lin.powf(1.65);
        let prev_val = prev.spectrum_bands.get(i).copied().unwrap_or(0.0);
        let mut smoothed = if norm >= prev_val {
            prev_val + (norm - prev_val) * 0.65
        } else {
            (prev_val * 0.78).max(norm)
        };
        if smoothed < 0.002 {
            smoothed = 0.0;
        }
        spectrum_bands.push(smoothed);
    }

    AudioMeterSnapshot {
        left_rms_db: smooth_l_rms,
        right_rms_db: smooth_r_rms,
        left_peak_db,
        right_peak_db,
        left_peak_hold_db,
        right_peak_hold_db,
        spectrum_bands,
        waveform_left,
        waveform_right,
        live_hardware_tap,
    }
}

/// Compact fixed-size representation of one `TIMELINE_FRAME_MS` meter frame (144 bytes).
#[derive(Clone, Copy)]
struct CompactMeterFrame {
    left_rms_db: f32,
    right_rms_db: f32,
    left_peak_db: f32,
    right_peak_db: f32,
    left_peak_hold_db: f32,
    right_peak_hold_db: f32,
    spectrum_bands: [u8; 24],
    waveform_left: [i8; 48],
    waveform_right: [i8; 48],
}

impl CompactMeterFrame {
    fn from_snapshot(snap: &AudioMeterSnapshot) -> Self {
        let mut spectrum_bands = [0u8; 24];
        for (dst, src) in spectrum_bands.iter_mut().zip(snap.spectrum_bands.iter()) {
            *dst = (src.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
        let mut waveform_left = [0i8; 48];
        for (dst, src) in waveform_left.iter_mut().zip(snap.waveform_left.iter()) {
            *dst = (src.clamp(-1.0, 1.0) * 127.0).round() as i8;
        }
        let mut waveform_right = [0i8; 48];
        for (dst, src) in waveform_right.iter_mut().zip(snap.waveform_right.iter()) {
            *dst = (src.clamp(-1.0, 1.0) * 127.0).round() as i8;
        }
        Self {
            left_rms_db: snap.left_rms_db,
            right_rms_db: snap.right_rms_db,
            left_peak_db: snap.left_peak_db,
            right_peak_db: snap.right_peak_db,
            left_peak_hold_db: snap.left_peak_hold_db,
            right_peak_hold_db: snap.right_peak_hold_db,
            spectrum_bands,
            waveform_left,
            waveform_right,
        }
    }

    fn to_snapshot(self) -> AudioMeterSnapshot {
        AudioMeterSnapshot {
            left_rms_db: self.left_rms_db,
            right_rms_db: self.right_rms_db,
            left_peak_db: self.left_peak_db,
            right_peak_db: self.right_peak_db,
            left_peak_hold_db: self.left_peak_hold_db,
            right_peak_hold_db: self.right_peak_hold_db,
            spectrum_bands: self
                .spectrum_bands
                .iter()
                .map(|&v| v as f32 / 255.0)
                .collect(),
            waveform_left: self
                .waveform_left
                .iter()
                .map(|&v| v as f32 / 127.0)
                .collect(),
            waveform_right: self
                .waveform_right
                .iter()
                .map(|&v| v as f32 / 127.0)
                .collect(),
            live_hardware_tap: false,
        }
    }
}

/// Position-indexed, read-only PCM meter timeline computed lazily for network renderers
/// that decode audio remotely (UPnP/DLNA, OpenHome, Cast, AirPlay, MPD, Sonos, SlimProto).
pub struct TrackMeterTimeline {
    frames: Arc<RwLock<Vec<CompactMeterFrame>>>,
    cancel: Arc<AtomicBool>,
    completed: Arc<AtomicBool>,
}

impl TrackMeterTimeline {
    /// Start an asynchronous read-only decode pass over a local/NAS audio file.
    pub fn start_from_path(path: PathBuf) -> Arc<Self> {
        let timeline = Arc::new(Self {
            frames: Arc::new(RwLock::new(Vec::new())),
            cancel: Arc::new(AtomicBool::new(false)),
            completed: Arc::new(AtomicBool::new(false)),
        });

        let frames = Arc::clone(&timeline.frames);
        let cancel = Arc::clone(&timeline.cancel);
        let completed = Arc::clone(&timeline.completed);

        spawn_background_decode(move || {
            let label = path.display().to_string();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_string());
            match File::open(&path) {
                Ok(file) => {
                    decode_timeline_worker(
                        Box::new(file),
                        ext.as_deref(),
                        &label,
                        &frames,
                        &cancel,
                    );
                }
                Err(e) => {
                    debug!(path = %label, error = %e, "meter timeline could not open audio file");
                }
            }
            completed.store(true, Ordering::Release);
        });

        timeline
    }

    /// Start an asynchronous read-only decode pass over in-memory audio bytes (e.g. plugin tracks).
    pub fn start_from_bytes(bytes: Vec<u8>, ext_hint: Option<String>, label: String) -> Arc<Self> {
        let timeline = Arc::new(Self {
            frames: Arc::new(RwLock::new(Vec::new())),
            cancel: Arc::new(AtomicBool::new(false)),
            completed: Arc::new(AtomicBool::new(false)),
        });

        let frames = Arc::clone(&timeline.frames);
        let cancel = Arc::clone(&timeline.cancel);
        let completed = Arc::clone(&timeline.completed);

        spawn_background_decode(move || {
            decode_timeline_worker(
                Box::new(Cursor::new(bytes)),
                ext_hint.as_deref(),
                &label,
                &frames,
                &cancel,
            );
            completed.store(true, Ordering::Release);
        });

        timeline
    }

    /// Start an asynchronous read-only decode pass over an already-opened disk-backed audio file
    /// (such as a cached remote plugin temp file) without buffering the full track in RAM.
    pub fn start_from_file(file: File, ext_hint: Option<String>, label: String) -> Arc<Self> {
        let timeline = Arc::new(Self {
            frames: Arc::new(RwLock::new(Vec::new())),
            cancel: Arc::new(AtomicBool::new(false)),
            completed: Arc::new(AtomicBool::new(false)),
        });

        let frames = Arc::clone(&timeline.frames);
        let cancel = Arc::clone(&timeline.cancel);
        let completed = Arc::clone(&timeline.completed);

        spawn_background_decode(move || {
            decode_timeline_worker(
                Box::new(file),
                ext_hint.as_deref(),
                &label,
                &frames,
                &cancel,
            );
            completed.store(true, Ordering::Release);
        });

        timeline
    }

    /// Synchronously build a complete timeline for a local file (useful in tests).
    pub fn build_from_path_sync(path: &Path) -> Self {
        let frames = Arc::new(RwLock::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let completed = Arc::new(AtomicBool::new(false));
        let label = path.display().to_string();
        let ext = path.extension().and_then(|e| e.to_str());
        if let Ok(file) = File::open(path) {
            decode_timeline_worker(Box::new(file), ext, &label, &frames, &cancel);
        }
        completed.store(true, Ordering::Release);
        Self {
            frames,
            cancel,
            completed,
        }
    }

    /// Look up the real PCM meter snapshot at acoustic playback position `position_ms`.
    ///
    /// Frame `k` summarizes audio in `[k * TIMELINE_FRAME_MS, (k + 1) * TIMELINE_FRAME_MS)`
    /// with its spectrum window taken over the tail of that interval. To keep meters strictly
    /// causal (never reacting to audio before it emerges from the speakers), frame `k` is
    /// exposed only once `position_ms` reaches `(k + 1) * TIMELINE_FRAME_MS`.
    pub fn snapshot_at_ms(&self, position_ms: u64) -> Option<AudioMeterSnapshot> {
        let guard = self.frames.read().ok()?;
        if position_ms < TIMELINE_FRAME_MS {
            if !guard.is_empty() || self.completed.load(Ordering::Acquire) {
                return Some(AudioMeterSnapshot::default());
            }
            return None;
        }
        let idx = ((position_ms - TIMELINE_FRAME_MS) / TIMELINE_FRAME_MS) as usize;
        if let Some(&frame) = guard.get(idx) {
            return Some(frame.to_snapshot());
        }
        if self.completed.load(Ordering::Acquire) {
            return Some(AudioMeterSnapshot::default());
        }
        None
    }

    /// Signal any in-progress background decode to stop immediately.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Returns true once the background decode pass has finished or been cancelled.
    pub fn is_complete(&self) -> bool {
        self.completed.load(Ordering::Acquire)
    }
}

impl Drop for TrackMeterTimeline {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn spawn_background_decode<F: FnOnce() + Send + 'static>(work: F) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(work);
    } else {
        let _ = std::thread::Builder::new()
            .name("meter-timeline".into())
            .spawn(work);
    }
}

fn decode_timeline_worker(
    source: Box<dyn MediaSource>,
    ext_hint: Option<&str>,
    label: &str,
    frames_out: &Arc<RwLock<Vec<CompactMeterFrame>>>,
    cancel: &AtomicBool,
) {
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        hint.with_extension(ext);
    }

    let probed = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
    })) {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            debug!(source = %label, error = %e, "meter timeline skipped unsupported format");
            return;
        }
        Err(_) => {
            debug!(source = %label, "meter timeline skipped corrupt container header");
            return;
        }
    };

    let mut format = probed.format;
    let track = match format
        .default_track()
        .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .or_else(|| {
            format
                .tracks()
                .iter()
                .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        }) {
        Some(t) => t,
        None => return,
    };

    let track_id = track.id;
    let sample_rate = track
        .codec_params
        .sample_rate
        .unwrap_or(44_100)
        .clamp(8_000, 1_536_000);
    let mut decoder = match symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
    {
        Ok(d) => d,
        Err(e) => {
            debug!(source = %label, error = %e, "meter timeline could not open decoder");
            return;
        }
    };

    let window_frames = ((sample_rate as u64 * TIMELINE_FRAME_MS) / 1000).max(64) as usize;
    let mut acc_l: Vec<f32> = Vec::with_capacity(window_frames * 2);
    let mut acc_r: Vec<f32> = Vec::with_capacity(window_frames * 2);
    let mut batch: Vec<CompactMeterFrame> = Vec::with_capacity(20);
    let mut prev_snap = AudioMeterSnapshot::default();
    let mut analyzer = MeterAnalyzer::new();
    let mut emitted_frames = 0usize;

    while !cancel.load(Ordering::Relaxed) && emitted_frames < MAX_TIMELINE_FRAMES {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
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

        append_decoded_stereo_f32(&decoded, &mut acc_l, &mut acc_r);

        let mut consumed = 0usize;
        while acc_l.len() - consumed >= window_frames && emitted_frames < MAX_TIMELINE_FRAMES {
            let end = consumed + window_frames;
            let snap = analyzer.analyze_stereo_f32_readonly(
                &acc_l[consumed..end],
                &acc_r[consumed..end],
                sample_rate,
                &prev_snap,
                false,
            );
            batch.push(CompactMeterFrame::from_snapshot(&snap));
            prev_snap = snap;
            consumed = end;
            emitted_frames += 1;

            if batch.len() >= 20 {
                if let Ok(mut guard) = frames_out.write() {
                    guard.extend_from_slice(&batch);
                }
                batch.clear();
            }
        }

        if consumed > 0 {
            acc_l.drain(..consumed);
            acc_r.drain(..consumed);
        }
    }

    if !cancel.load(Ordering::Relaxed) && !acc_l.is_empty() && emitted_frames < MAX_TIMELINE_FRAMES {
        let snap = analyzer.analyze_stereo_f32_readonly(&acc_l, &acc_r, sample_rate, &prev_snap, false);
        batch.push(CompactMeterFrame::from_snapshot(&snap));
    }

    if !batch.is_empty()
        && !cancel.load(Ordering::Relaxed)
        && let Ok(mut guard) = frames_out.write()
    {
        guard.extend_from_slice(&batch);
    }
}

fn append_decoded_stereo_f32(decoded: &AudioBufferRef<'_>, out_l: &mut Vec<f32>, out_r: &mut Vec<f32>) {
    let ch = decoded.spec().channels.count();
    if ch == 0 {
        return;
    }
    let frames = decoded.frames();
    out_l.reserve(frames);
    out_r.reserve(frames);

    macro_rules! push_channels {
        ($buf:expr, $conv:expr) => {{
            let c0 = $buf.chan(0);
            if ch >= 2 {
                let c1 = $buf.chan(1);
                for (&l, &r) in c0.iter().zip(c1.iter()) {
                    out_l.push($conv(l));
                    out_r.push($conv(r));
                }
            } else {
                for &s in c0 {
                    let v = $conv(s);
                    out_l.push(v);
                    out_r.push(v);
                }
            }
        }};
    }

    match decoded {
        AudioBufferRef::U8(b) => push_channels!(b, |s: u8| (s as f32 - 128.0) / 128.0),
        AudioBufferRef::U16(b) => push_channels!(b, |s: u16| (s as f32 - 32_768.0) / 32_768.0),
        AudioBufferRef::U24(b) => {
            push_channels!(b, |s: symphonia::core::sample::u24| (s.inner() as f32
                - 8_388_608.0)
                / 8_388_608.0)
        }
        AudioBufferRef::U32(b) => {
            push_channels!(b, |s: u32| ((s as f64 - 2_147_483_648.0) / 2_147_483_648.0)
                as f32)
        }
        AudioBufferRef::S8(b) => push_channels!(b, |s: i8| s as f32 / 128.0),
        AudioBufferRef::S16(b) => push_channels!(b, |s: i16| s as f32 / 32_768.0),
        AudioBufferRef::S24(b) => {
            push_channels!(b, |s: symphonia::core::sample::i24| s.inner() as f32
                / 8_388_608.0)
        }
        AudioBufferRef::S32(b) => push_channels!(b, |s: i32| s as f32 / 2_147_483_648.0),
        AudioBufferRef::F32(b) => push_channels!(b, |s: f32| s.clamp(-1.0, 1.0)),
        AudioBufferRef::F64(b) => push_channels!(b, |s: f64| (s as f32).clamp(-1.0, 1.0)),
    }
}

fn read_normalized_sample(slice: &[u8], fmt: BitPerfectPcmFormat) -> f32 {
    match fmt {
        BitPerfectPcmFormat::S16Le => {
            let s = i16::from_le_bytes([slice[0], slice[1]]) as f32;
            s / 32_768.0
        }
        BitPerfectPcmFormat::S24_3Le => {
            let sign = if slice[2] & 0x80 != 0 { 0xff } else { 0x00 };
            let s = i32::from_le_bytes([slice[0], slice[1], slice[2], sign]) as f32;
            s / 8_388_608.0
        }
        BitPerfectPcmFormat::S24In32LowLe => {
            let sign = if slice[2] & 0x80 != 0 { 0xff } else { 0x00 };
            let s = i32::from_le_bytes([slice[0], slice[1], slice[2], sign]) as f32;
            s / 8_388_608.0
        }
        BitPerfectPcmFormat::S24In32HighLe | BitPerfectPcmFormat::S32Le => {
            let s = i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as f32;
            s / 2_147_483_648.0
        }
    }
}

fn linear_to_db(v: f32) -> f32 {
    if v <= 1e-4 {
        -60.0
    } else {
        (20.0 * v.log10()).clamp(-60.0, 0.0)
    }
}

fn smooth_ballistic(prev: f32, target: f32, attack: f32, release: f32) -> f32 {
    if target >= prev {
        prev + (target - prev) * attack
    } else {
        prev + (target - prev) * release
    }
}

fn goertzel_magnitude_windowed(windowed_samples: &[f32], target_freq: f32, sample_rate: f32) -> f32 {
    let n = windowed_samples.len() as f32;
    let k = (0.5 + (n * target_freq) / sample_rate).floor().max(1.0);
    let omega = (2.0 * PI * k) / n;
    let coeff = 2.0 * omega.cos();

    let mut q0;
    let mut q1 = 0.0f32;
    let mut q2 = 0.0f32;

    for &x in windowed_samples {
        q0 = coeff * q1 - q2 + x;
        q2 = q1;
        q1 = q0;
    }

    let power = (q1 * q1 + q2 * q2 - q1 * q2 * coeff).max(0.0);
    (power.sqrt() / (n * 0.5)).min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::build_pcm_wav_header;
    use std::io::Write;

    fn sine_s16_interleaved(
        sr: u32,
        frames: usize,
        freq_hz: f32,
        amp_l: f32,
        amp_r: f32,
    ) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let phase = 2.0 * PI * freq_hz * (i as f32) / (sr as f32);
            let l = (phase.sin() * amp_l * 32767.0).round() as i16;
            let r = (phase.sin() * amp_r * 32767.0).round() as i16;
            bytes.extend_from_slice(&l.to_le_bytes());
            bytes.extend_from_slice(&r.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn test_readonly_pcm_metering_measures_accurate_sine_rms_peak_and_spectrum() {
        let sr = 48_000u32;
        let bytes = sine_s16_interleaved(sr, 1024, 1000.0, 0.5, 0.25);

        let prev = AudioMeterSnapshot::default();
        let snap = analyze_interleaved_pcm_readonly(
            &bytes,
            BitPerfectPcmFormat::S16Le,
            2,
            sr,
            &prev,
        );

        assert!(snap.live_hardware_tap);
        assert!(
            (snap.left_peak_db - (-6.0)).abs() < 0.5,
            "got {}",
            snap.left_peak_db
        );
        assert!(
            (snap.right_peak_db - (-12.0)).abs() < 0.5,
            "got {}",
            snap.right_peak_db
        );
        assert!(snap.left_rms_db > snap.right_rms_db);
        assert_eq!(snap.spectrum_bands.len(), 24);
        assert_eq!(snap.waveform_left.len(), 48);
        assert!(
            snap.spectrum_bands[10] > snap.spectrum_bands[0] + 0.15,
            "1 kHz band ({}) should dominate 32 Hz band ({})",
            snap.spectrum_bands[10],
            snap.spectrum_bands[0]
        );
    }

    #[test]
    fn test_quiet_vs_loud_and_silence_levels_stay_faithful() {
        let sr = 48_000u32;
        let silence = vec![0u8; 2048 * 4];
        // -40 dBFS amplitude = 0.01
        let quiet = sine_s16_interleaved(sr, 2048, 1000.0, 0.01, 0.01);
        // -6 dBFS amplitude = 0.5
        let loud = sine_s16_interleaved(sr, 2048, 1000.0, 0.5, 0.5);

        let mut silent_snap = AudioMeterSnapshot::default();
        let mut quiet_snap = AudioMeterSnapshot::default();
        let mut loud_snap = AudioMeterSnapshot::default();
        for _ in 0..8 {
            silent_snap = analyze_interleaved_pcm_readonly(
                &silence,
                BitPerfectPcmFormat::S16Le,
                2,
                sr,
                &silent_snap,
            );
            quiet_snap = analyze_interleaved_pcm_readonly(
                &quiet,
                BitPerfectPcmFormat::S16Le,
                2,
                sr,
                &quiet_snap,
            );
            loud_snap = analyze_interleaved_pcm_readonly(
                &loud,
                BitPerfectPcmFormat::S16Le,
                2,
                sr,
                &loud_snap,
            );
        }

        assert!(silent_snap.left_rms_db <= -59.9);
        assert!(silent_snap.spectrum_bands.iter().all(|&b| b == 0.0));

        assert!(
            (quiet_snap.left_peak_db - (-40.0)).abs() < 1.0,
            "quiet peak should be ~-40 dBFS, got {}",
            quiet_snap.left_peak_db
        );
        assert!(
            quiet_snap.left_rms_db < -40.0,
            "quiet RMS should stay below -40 dBFS, got {}",
            quiet_snap.left_rms_db
        );
        let quiet_max_band = quiet_snap
            .spectrum_bands
            .iter()
            .copied()
            .fold(0.0f32, f32::max);
        assert!(
            quiet_max_band < 0.16,
            "quiet -40 dBFS signal spectrum should stay very low, got {}",
            quiet_max_band
        );

        assert!(loud_snap.left_rms_db > quiet_snap.left_rms_db + 30.0);
        assert!(loud_snap.spectrum_bands[10] > 0.75);
    }

    #[test]
    fn test_high_frequency_band_in_large_packet_does_not_alias() {
        let sr = 48_000u32;
        // Large 4096-frame packet (typical FLAC block) with a 10.5 kHz sine wave
        let bytes = sine_s16_interleaved(sr, 4096, 10_500.0, 0.5, 0.5);
        let mut snap = AudioMeterSnapshot::default();
        for _ in 0..4 {
            snap = analyze_interleaved_pcm_readonly(
                &bytes,
                BitPerfectPcmFormat::S16Le,
                2,
                sr,
                &snap,
            );
        }

        // Band 19 is 10500 Hz; band 4 is 125 Hz; band 10 is 1000 Hz.
        assert!(
            snap.spectrum_bands[19] > 0.70,
            "10.5 kHz band should detect full energy without decimation aliasing, got {}",
            snap.spectrum_bands[19]
        );
        assert!(
            snap.spectrum_bands[10] < 0.10 && snap.spectrum_bands[4] < 0.10,
            "lower bands should not receive aliased energy (1kHz={}, 125Hz={})",
            snap.spectrum_bands[10],
            snap.spectrum_bands[4]
        );
    }

    #[test]
    fn test_track_meter_timeline_tracks_quiet_then_loud_passages_accurately() {
        let sr = 44_100u32;
        let half_frames = sr as usize; // 1.0s quiet, 1.0s loud
        let mut pcm = Vec::with_capacity(half_frames * 2 * 4);
        // First second: -36 dBFS (~0.0158) 440 Hz tone
        pcm.extend_from_slice(&sine_s16_interleaved(sr, half_frames, 440.0, 0.0158, 0.0158));
        // Second second: -6 dBFS (0.5) 1000 Hz tone
        pcm.extend_from_slice(&sine_s16_interleaved(sr, half_frames, 1000.0, 0.5, 0.5));

        let header = build_pcm_wav_header(2, sr, 16, Some(pcm.len() as u32));
        let tmp = tempfile::NamedTempFile::with_suffix(".wav").unwrap();
        {
            let mut f = tmp.as_file();
            f.write_all(&header).unwrap();
            f.write_all(&pcm).unwrap();
            f.flush().unwrap();
        }

        let timeline = TrackMeterTimeline::build_from_path_sync(tmp.path());
        assert!(timeline.is_complete());

        let quiet = timeline.snapshot_at_ms(500).expect("quiet frame");
        let loud = timeline.snapshot_at_ms(1500).expect("loud frame");

        assert!(!quiet.live_hardware_tap);
        assert!(!loud.live_hardware_tap);
        assert!(
            quiet.left_rms_db < -34.0 && quiet.left_rms_db > -44.0,
            "quiet passage RMS should be around -39 dBFS, got {}",
            quiet.left_rms_db
        );
        assert!(
            loud.left_rms_db > -12.0 && loud.left_rms_db < -6.0,
            "loud passage RMS should be around -9 dBFS, got {}",
            loud.left_rms_db
        );
        assert!(loud.left_rms_db > quiet.left_rms_db + 25.0);
        assert!(loud.spectrum_bands[10] > quiet.spectrum_bands[10] + 0.5);

        // Past end of track settles cleanly to silence floor
        let after_end = timeline.snapshot_at_ms(5000).expect("post-track frame");
        assert!(after_end.left_rms_db <= -59.9);
    }

    #[test]
    fn test_track_meter_timeline_is_strictly_causal_at_transient_boundary() {
        let sr = 44_100u32;
        let one_sec = sr as usize;
        let mut pcm = Vec::with_capacity(one_sec * 2 * 4);
        // [0..1000 ms): pure digital silence; [1000..2000 ms): loud -6 dBFS 1 kHz tone.
        pcm.resize(one_sec * 4, 0u8);
        pcm.extend_from_slice(&sine_s16_interleaved(sr, one_sec, 1000.0, 0.5, 0.5));

        let header = build_pcm_wav_header(2, sr, 16, Some(pcm.len() as u32));
        let tmp = tempfile::NamedTempFile::with_suffix(".wav").unwrap();
        {
            let mut f = tmp.as_file();
            f.write_all(&header).unwrap();
            f.write_all(&pcm).unwrap();
            f.flush().unwrap();
        }

        let timeline = TrackMeterTimeline::build_from_path_sync(tmp.path());
        assert!(timeline.is_complete());

        // Before the first full frame ends (0..49 ms), meters remain at silence floor.
        assert!(timeline.snapshot_at_ms(0).unwrap().left_rms_db <= -59.9);
        assert!(timeline.snapshot_at_ms(49).unwrap().left_rms_db <= -59.9);

        // Up to and including the exact instant the loud tone begins (1000 ms), no future
        // energy from [1000..1050 ms) may leak early into the meters.
        for &pos in &[950u64, 999, 1000] {
            let s = timeline.snapshot_at_ms(pos).unwrap();
            assert!(
                s.left_peak_db <= -59.9,
                "future transient leaked at {pos} ms: peak={} dBFS",
                s.left_peak_db
            );
        }

        // Once the first 50 ms frame of the loud tone has finished playing (1050 ms), peak appears.
        let after = timeline.snapshot_at_ms(1050).unwrap();
        assert!(
            after.left_peak_db > -8.0,
            "expected loud peak once [1000..1050 ms) completed, got {} dBFS",
            after.left_peak_db
        );
    }

    #[test]
    fn test_track_meter_timeline_clamps_corrupt_huge_sample_rate() {
        let pcm = sine_s16_interleaved(44_100, 1024, 440.0, 0.25, 0.25);
        let header = build_pcm_wav_header(2, u32::MAX, 16, Some(pcm.len() as u32));
        let tmp = tempfile::NamedTempFile::with_suffix(".wav").unwrap();
        {
            let mut f = tmp.as_file();
            f.write_all(&header).unwrap();
            f.write_all(&pcm).unwrap();
            f.flush().unwrap();
        }
        // Must clamp sample_rate safely and finish rapidly without a multi-GB allocation.
        let timeline = TrackMeterTimeline::build_from_path_sync(tmp.path());
        assert!(timeline.is_complete());
    }

    #[test]
    fn test_meter_analyzer_matches_stateless_across_frame_sizes() {
        let mut analyzer = MeterAnalyzer::new();
        let mut prev_reused = AudioMeterSnapshot::default();
        let mut prev_stateless = AudioMeterSnapshot::default();

        // Exercise Hann window cache hit + cache resize across varying block lengths.
        for &(frames, freq) in &[(512usize, 440.0f32), (512, 1000.0), (1536, 2000.0), (2048, 250.0), (1024, 700.0)] {
            let pcm = sine_s16_interleaved(44_100, frames, freq, 0.45, 0.25);
            let reused = analyzer.analyze_interleaved_pcm_readonly(
                &pcm,
                BitPerfectPcmFormat::S16Le,
                2,
                44_100,
                &prev_reused,
            );
            let stateless = analyze_interleaved_pcm_readonly(
                &pcm,
                BitPerfectPcmFormat::S16Le,
                2,
                44_100,
                &prev_stateless,
            );
            assert_eq!(reused.left_rms_db.to_bits(), stateless.left_rms_db.to_bits());
            assert_eq!(reused.right_rms_db.to_bits(), stateless.right_rms_db.to_bits());
            assert_eq!(reused.left_peak_db.to_bits(), stateless.left_peak_db.to_bits());
            assert_eq!(reused.right_peak_db.to_bits(), stateless.right_peak_db.to_bits());
            assert_eq!(reused.spectrum_bands, stateless.spectrum_bands);
            assert_eq!(reused.waveform_left, stateless.waveform_left);
            assert_eq!(reused.waveform_right, stateless.waveform_right);
            prev_reused = reused;
            prev_stateless = stateless;
        }
    }
}
