//! Dedicated real-time worker thread for guaranteed bit-perfect local DAC playback.

use resonance_core::{
    AudioFormatSpec, AudioMeterSnapshot, BitPerfectPolicy, BitPerfectVerdict, DspTelemetry,
    PlaybackStatus, ResonanceError, Result, SignalPath, SignalPathStage, SignalStageStatus, Track,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info};

use crate::decoder::{BitPerfectDecoder, DecodedPcmPacket, ProgressiveMediaSource};
use crate::dsp::{
    AudioDspPipeline, DspStageSummary, decode_pcm_bytes_to_f64, encode_f64_to_pcm_bytes_with_stats,
};
use crate::metering::MeterAnalyzer;
use crate::platform::{HardwareSink, open_hardware_sink};

const PAUSE_SINK_RELEASE_GRACE: Duration = Duration::from_secs(10);
const SWITCH_SINK_REUSE_GRACE: Duration = Duration::from_secs(2);
/// Target audio-domain analysis window rate (~33 ms per meter frame) for causal DAC metering.
const METER_WINDOW_RATE_HZ: usize = 30;

enum PlayerCommand {
    LoadAndPlay {
        track: Track,
        policy: BitPerfectPolicy,
        reply: tokio::sync::oneshot::Sender<Result<SignalPath>>,
    },
    LoadAndPlayRemoteBytes {
        track: Track,
        bytes: Vec<u8>,
        source_url: String,
        policy: BitPerfectPolicy,
        start_position_ms: Option<u64>,
        reply: tokio::sync::oneshot::Sender<Result<SignalPath>>,
    },
    LoadAndPlayMediaSource {
        track: Track,
        source: Box<dyn symphonia::core::io::MediaSource>,
        source_url: String,
        policy: BitPerfectPolicy,
        start_position_ms: Option<u64>,
        reply: tokio::sync::oneshot::Sender<Result<SignalPath>>,
    },
    PrepareTrack {
        track: Track,
        policy: BitPerfectPolicy,
        reply: tokio::sync::oneshot::Sender<Result<SignalPath>>,
    },
    PrepareRemoteBytes {
        track: Track,
        bytes: Vec<u8>,
        source_url: String,
        policy: BitPerfectPolicy,
        reply: tokio::sync::oneshot::Sender<Result<SignalPath>>,
    },
    PrepareMediaSource {
        track: Track,
        source: Box<dyn symphonia::core::io::MediaSource>,
        source_url: String,
        policy: BitPerfectPolicy,
        reply: tokio::sync::oneshot::Sender<Result<SignalPath>>,
    },
    StartAt {
        target: Instant,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    ResumeAt {
        target: Instant,
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    },
    Pause {
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    },
    Resume {
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    },
    HaltForSwitch,
    Stop {
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    },
    Seek {
        position_ms: u64,
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    },
    AdjustPhase {
        delta_ms: f64,
    },
    SetDspOverride(Option<Arc<dyn AudioDspPipeline>>),
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct LocalPlayerSnapshot {
    pub status: PlaybackStatus,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub signal_path: Option<SignalPath>,
    pub track_finished: bool,
    pub last_error: Option<String>,
    /// Monotonic instant when the audio worker released the first PCM frame to the hardware sink.
    pub last_started_at: Option<Instant>,
    /// Live passive read-only PCM metering snapshot (VU, Peak, Spectrum, Waveform).
    pub meters: AudioMeterSnapshot,
    /// Current hardware/DMA buffer delay (ms) between written PCM and speaker output.
    pub hw_delay_ms: u32,
    /// Monotonic instant at which `position_ms` and `hw_delay_ms` were captured.
    pub position_sampled_at: Option<Instant>,
    /// Nominal hardware startup delay (ms) from trigger release until sample 0 reaches the DAC.
    pub startup_latency_ms: u32,
}

struct PlayerTxGuard {
    tx: Sender<PlayerCommand>,
}

impl Drop for PlayerTxGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(PlayerCommand::Shutdown);
    }
}

/// Controls a physical local DAC (e.g., Linux ALSA `hw:1,0`) via a dedicated audio thread
/// so async tasks never introduce jitter or buffer underruns.
#[derive(Clone)]
pub struct LocalBitPerfectPlayer {
    hw_device_path: String,
    tx_guard: Arc<PlayerTxGuard>,
    snapshot: Arc<Mutex<LocalPlayerSnapshot>>,
}

impl LocalBitPerfectPlayer {
    pub fn spawn(hw_device_path: String) -> Self {
        Self::spawn_with_dsp(hw_device_path, None)
    }

    pub fn spawn_with_dsp(
        hw_device_path: String,
        dsp: Option<Arc<dyn AudioDspPipeline>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let snapshot = Arc::new(Mutex::new(LocalPlayerSnapshot {
            status: PlaybackStatus::Stopped,
            position_ms: 0,
            duration_ms: 0,
            signal_path: None,
            track_finished: false,
            last_error: None,
            last_started_at: None,
            meters: AudioMeterSnapshot::default(),
            hw_delay_ms: 0,
            position_sampled_at: None,
            startup_latency_ms: 18,
        }));

        let snap_clone = Arc::clone(&snapshot);
        let dev_path = hw_device_path.clone();
        let safe_name: String = dev_path
            .chars()
            .filter(|c| *c != '\0' && !c.is_control())
            .take(32)
            .collect();
        let thread_name = if safe_name.is_empty() {
            "resonance-audio".to_string()
        } else {
            format!("resonance-audio-{safe_name}")
        };

        if let Err(err) = thread::Builder::new()
            .name(thread_name)
            .spawn(move || audio_worker_loop(dev_path, rx, snap_clone, dsp))
        {
            tracing::warn!(device = %hw_device_path, error = %err, "failed to spawn Resonance bit-perfect audio thread");
            if let Ok(mut s) = snapshot.lock() {
                s.last_error = Some(format!("failed to spawn audio worker thread: {err}"));
            }
        }

        Self {
            hw_device_path,
            tx_guard: Arc::new(PlayerTxGuard { tx }),
            snapshot,
        }
    }

    pub fn hw_device_path(&self) -> &str {
        &self.hw_device_path
    }

    /// Override the active DSP pipeline for subsequent solo local playback.
    /// Passing `None` restores the player's default zone DSP pipeline.
    pub fn set_dsp_override(&self, dsp: Option<Arc<dyn AudioDspPipeline>>) {
        let _ = self.tx_guard.tx.send(PlayerCommand::SetDspOverride(dsp));
    }

    pub async fn play_track(
        &self,
        track: Track,
        policy: BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::LoadAndPlay {
                track,
                policy,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;

        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Play exact unmodified lossless bytes fetched over HTTP from a remote Resonance Core
    /// server directly through this machine's exclusive hardware DAC.
    pub async fn play_remote_bytes(
        &self,
        track: Track,
        bytes: Vec<u8>,
        source_url: String,
        policy: BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.play_remote_bytes_at(track, bytes, source_url, policy, None)
            .await
    }

    /// Play verified audio bytes starting at an optional millisecond offset (seeking before
    /// emitting any samples to hardware so live DSP reloads never restart audibly from 0:00).
    pub async fn play_remote_bytes_at(
        &self,
        track: Track,
        bytes: Vec<u8>,
        source_url: String,
        policy: BitPerfectPolicy,
        start_position_ms: Option<u64>,
    ) -> Result<SignalPath> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::LoadAndPlayRemoteBytes {
                track,
                bytes,
                source_url,
                policy,
                start_position_ms,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;

        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Stream audio progressively over HTTP through this machine's hardware DAC so playback
    /// begins as soon as the first chunks arrive instead of buffering the entire file.
    pub async fn play_remote_media_source(
        &self,
        track: Track,
        source: ProgressiveMediaSource,
        source_url: String,
        policy: BitPerfectPolicy,
        start_position_ms: Option<u64>,
    ) -> Result<SignalPath> {
        self.play_boxed_media_source(track, Box::new(source), source_url, policy, start_position_ms)
            .await
    }

    /// Play a verified disk-backed audio file (e.g. a streamed temp file or cached remote track)
    /// directly through this machine's hardware DAC without buffering the full track in RAM.
    pub async fn play_remote_file(
        &self,
        track: Track,
        file: std::fs::File,
        source_url: String,
        policy: BitPerfectPolicy,
        start_position_ms: Option<u64>,
    ) -> Result<SignalPath> {
        self.play_boxed_media_source(track, Box::new(file), source_url, policy, start_position_ms)
            .await
    }

    async fn play_boxed_media_source(
        &self,
        track: Track,
        source: Box<dyn symphonia::core::io::MediaSource>,
        source_url: String,
        policy: BitPerfectPolicy,
        start_position_ms: Option<u64>,
    ) -> Result<SignalPath> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::LoadAndPlayMediaSource {
                track,
                source,
                source_url,
                policy,
                start_position_ms,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;

        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Prepare a local track: open file, lock DAC clock, and pre-decode the first integer PCM
    /// packet without emitting audio yet (multi-room local DAC grouping uses `rasp_sink` directly).
    pub async fn prepare_track(
        &self,
        track: Track,
        policy: BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::PrepareTrack {
                track,
                policy,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;

        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Prepare remote verified raw bytes without emitting audio until [`Self::start_at`].
    pub async fn prepare_remote_bytes(
        &self,
        track: Track,
        bytes: Vec<u8>,
        source_url: String,
        policy: BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::PrepareRemoteBytes {
                track,
                bytes,
                source_url,
                policy,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;

        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Prepare a disk-backed audio file (e.g. a streamed temp file or cached remote track) without
    /// buffering the full track in RAM or emitting audio until [`Self::start_at`].
    pub async fn prepare_remote_file(
        &self,
        track: Track,
        file: std::fs::File,
        source_url: String,
        policy: BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.prepare_boxed_media_source(track, Box::new(file), source_url, policy)
            .await
    }

    /// Phase 1 of playback preparation for a progressive HTTP audio stream.
    pub async fn prepare_remote_media_source(
        &self,
        track: Track,
        source: ProgressiveMediaSource,
        source_url: String,
        policy: BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.prepare_boxed_media_source(track, Box::new(source), source_url, policy)
            .await
    }

    async fn prepare_boxed_media_source(
        &self,
        track: Track,
        source: Box<dyn symphonia::core::io::MediaSource>,
        source_url: String,
        policy: BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::PrepareMediaSource {
                track,
                source,
                source_url,
                policy,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;

        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Release a previously prepared stream at the exact monotonic `target` instant
    /// (sub-millisecond precision on the dedicated audio thread).
    pub async fn start_at(&self, target: Instant) -> Result<()> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::StartAt {
                target,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;

        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Schedule resuming paused playback at the exact monotonic `target` instant.
    pub fn resume_at(&self, target: Instant) {
        let _ = self.tx_guard.tx.send(PlayerCommand::ResumeAt {
            target,
            reply: None,
        });
    }

    /// Schedule resuming paused playback at the exact monotonic `target` instant and wait until
    /// the audio thread has armed the hardware sink.
    pub async fn resume_at_async(&self, target: Instant) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::ResumeAt {
                target,
                reply: Some(tx),
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;
        rx.await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Queue a zero-crossing integer-frame phase nudge (milliseconds) without resampling or pausing.
    /// Positive `delta_ms` advances playout (drops frames); negative delays playout (holds frames).
    /// (Multi-room hardware sync uses `rasp_sink` rather than `LocalBitPerfectPlayer`.)
    pub fn adjust_phase_ms(&self, delta_ms: f64) {
        if delta_ms.is_finite() && delta_ms.abs() >= 0.05 {
            let _ = self.tx_guard.tx.send(PlayerCommand::AdjustPhase { delta_ms });
        }
    }

    pub fn pause(&self) {
        let _ = self.tx_guard.tx.send(PlayerCommand::Pause { reply: None });
    }

    pub async fn pause_async(&self) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::Pause { reply: Some(tx) })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;
        rx.await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    pub fn resume(&self) {
        let _ = self.tx_guard.tx.send(PlayerCommand::Resume { reply: None });
    }

    pub async fn resume_async(&self) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::Resume { reply: Some(tx) })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;
        rx.await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    /// Immediately silence audio for an imminent track switch while keeping the hardware DAC
    /// handle warm briefly so same-format Next/Previous skips avoid USB DAC reopen latency.
    pub fn halt_for_track_switch(&self) {
        let _ = self.tx_guard.tx.send(PlayerCommand::HaltForSwitch);
    }

    pub fn stop(&self) {
        let _ = self.tx_guard.tx.send(PlayerCommand::Stop { reply: None });
    }

    pub async fn stop_async(&self) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::Stop { reply: Some(tx) })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;
        rx.await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    pub fn seek(&self, position_ms: u64) {
        let _ = self.tx_guard.tx.send(PlayerCommand::Seek {
            position_ms,
            reply: None,
        });
    }

    pub async fn seek_async(&self, position_ms: u64) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx_guard
            .tx
            .send(PlayerCommand::Seek {
                position_ms,
                reply: Some(tx),
            })
            .map_err(|_| ResonanceError::AudioHardware("audio worker stopped".into()))?;
        rx.await
            .map_err(|_| ResonanceError::AudioHardware("audio worker dropped reply".into()))?
    }

    pub fn snapshot(&self) -> LocalPlayerSnapshot {
        self.snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or(LocalPlayerSnapshot {
                status: PlaybackStatus::Error,
                position_ms: 0,
                duration_ms: 0,
                signal_path: None,
                track_finished: false,
                last_error: Some("player state mutex poisoned".into()),
                last_started_at: None,
                meters: AudioMeterSnapshot::default(),
                hw_delay_ms: 0,
                position_sampled_at: None,
                startup_latency_ms: 18,
            })
    }

    /// Acknowledge track completion once `PlaybackManager` advances the queue.
    pub fn clear_finished_flag(&self) {
        if let Ok(mut s) = self.snapshot.lock() {
            s.track_finished = false;
        }
    }
}

struct ReusableSink {
    sink: Box<dyn HardwareSink>,
    sample_rate: u32,
    bit_depth: u8,
    channels: u8,
    require_exclusive: bool,
}

impl ReusableSink {
    fn matches(&self, output_spec: &AudioFormatSpec, require_exclusive: bool) -> bool {
        self.sample_rate == output_spec.sample_rate
            && self.bit_depth == output_spec.bit_depth
            && self.channels == output_spec.channels
            && self.require_exclusive == require_exclusive
    }
}

struct ActiveStream {
    decoder: BitPerfectDecoder,
    sink: Option<Box<dyn HardwareSink>>,
    negotiated_format: resonance_core::BitPerfectPcmFormat,
    locked_sample_rate: u32,
    device_description: String,
    verified_exclusive: bool,
    unity_volume: bool,
    paused: bool,
    paused_since: Option<Instant>,
    predecoded_first: Option<DecodedPcmPacket>,
    scheduled_start: Option<Instant>,
    track_title: String,
    remote_url: Option<String>,
    policy: BitPerfectPolicy,
    last_dsp_revision: u64,
    active_dsp_stages: Vec<DspStageSummary>,
    output_spec: AudioFormatSpec,
    last_telemetry_sync: Instant,
    /// Track-timeline frame position (in `output_spec.sample_rate` units) of the latest
    /// sample written to the hardware sink. Subtracting `sink.queued_delay_frames()` yields
    /// the live acoustic playout position at the DAC output.
    frames_written_end: u64,
    /// Pending integer-frame phase adjustment for multi-room crystal drift compensation.
    /// Positive drops 1 frame per `PHASE_STEP_WINDOW_FRAMES` (advances); negative duplicates (delays).
    pending_phase_adjust_frames: i64,
    /// Accumulated source frames since the last single-frame phase step so the slew rate stays
    /// ~1.20 ms/s (~1,200 ppm) across all sample rates and codec packet sizes.
    phase_step_accum_frames: u64,
    /// Nominal hardware startup delay (ms) reported by the active sink.
    startup_latency_ms: u32,
    /// FIFO of live PCM meter snapshots keyed by window end position so published meters
    /// align causally with the DAC's acoustic drain point (`frames_written_end - queued_delay_frames`)
    /// rather than leading by the hardware ring buffer depth or decoded packet length.
    meter_delay_queue: MeterDelayQueue,
    /// Scratch accumulator bundling ~15 ms DAC write slices into ~33 ms audio-domain meter windows.
    meter_accum_buf: Vec<u8>,
}

fn silent_live_meter_snapshot() -> AudioMeterSnapshot {
    AudioMeterSnapshot {
        live_hardware_tap: true,
        ..AudioMeterSnapshot::default()
    }
}

const MAX_DELAYED_METER_SNAPSHOTS: usize = 64;

#[derive(Default)]
struct MeterDelayQueue {
    entries: std::collections::VecDeque<(u64, AudioMeterSnapshot)>,
}

impl MeterDelayQueue {
    fn clear(&mut self) {
        self.entries.clear();
    }

    fn push(&mut self, packet_start_ms: u64, snap: AudioMeterSnapshot) {
        if self.entries.len() >= MAX_DELAYED_METER_SNAPSHOTS {
            self.entries.pop_front();
        }
        self.entries.push_back((packet_start_ms, snap));
    }

    fn snapshot_for_acoustic_pos(
        &mut self,
        acoustic_pos_ms: u64,
        acoustic_started: bool,
        hw_delay_ms: u32,
    ) -> Option<AudioMeterSnapshot> {
        if self.entries.is_empty() {
            return None;
        }
        if !acoustic_started && hw_delay_ms > 0 {
            return Some(AudioMeterSnapshot {
                live_hardware_tap: true,
                ..AudioMeterSnapshot::default()
            });
        }
        while self.entries.len() >= 2 && self.entries[1].0 <= acoustic_pos_ms {
            self.entries.pop_front();
        }
        match self.entries.front() {
            Some(&(ts, ref snap)) if ts <= acoustic_pos_ms || hw_delay_ms == 0 => {
                Some(snap.clone())
            }
            Some(_) => Some(AudioMeterSnapshot {
                live_hardware_tap: true,
                ..AudioMeterSnapshot::default()
            }),
            None => None,
        }
    }
}

/// Drop or duplicate at most one zero-crossing frame per 833 source frames (~1,200 ppm = 1.20 ms/s),
/// independent of sample rate (44.1 kHz through 768 kHz).
const PHASE_STEP_WINDOW_FRAMES: usize = 833;

impl ActiveStream {
    fn release_sink(&mut self) {
        if let Some(mut sink) = self.sink.take() {
            let _ = sink.drop_immediately();
        }
    }

    fn flush_sink_for_pause(&mut self) {
        if let Some(ref mut sink) = self.sink
            && sink.flush_for_reuse().is_err()
        {
            self.release_sink();
        }
    }

    fn take_reusable_sink(&mut self) -> Option<ReusableSink> {
        let mut sink = self.sink.take()?;
        if sink.flush_for_reuse().is_ok() {
            Some(ReusableSink {
                sink,
                sample_rate: self.output_spec.sample_rate,
                bit_depth: self.output_spec.bit_depth,
                channels: self.output_spec.channels,
                require_exclusive: self.policy.require_hardware_exclusive,
            })
        } else {
            let _ = sink.drop_immediately();
            None
        }
    }

    fn ensure_sink(&mut self, hw_device_path: &str) -> Result<&mut Box<dyn HardwareSink>> {
        if self.sink.is_none() {
            let sink = open_hardware_sink(
                hw_device_path,
                &self.output_spec,
                self.policy.require_hardware_exclusive,
            )?;
            let locked = sink.locked_sample_rate();
            if locked != self.output_spec.sample_rate {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "hardware clock mismatch: expected {} Hz, locked {} Hz",
                    self.output_spec.sample_rate, locked
                )));
            }
            self.negotiated_format = sink.negotiated_format();
            self.locked_sample_rate = locked;
            self.device_description = sink.device_description();
            self.verified_exclusive = sink.is_verified_exclusive();
            self.unity_volume = sink.is_unity_volume();
            self.startup_latency_ms = sink.startup_latency_ms();
            self.sink = Some(sink);
        }
        Ok(self.sink.as_mut().expect("sink initialized"))
    }
}

fn read_pcm_sample_norm(bytes: &[u8], fmt: resonance_core::BitPerfectPcmFormat) -> i64 {
    match fmt {
        resonance_core::BitPerfectPcmFormat::S16Le => {
            i16::from_le_bytes([bytes[0], bytes[1]]) as i64 * 65_536
        }
        resonance_core::BitPerfectPcmFormat::S24_3Le => {
            let sign = if (bytes[2] & 0x80) != 0 { 0xFF } else { 0x00 };
            (i32::from_le_bytes([bytes[0], bytes[1], bytes[2], sign]) as i64) << 8
        }
        resonance_core::BitPerfectPcmFormat::S24In32LowLe => {
            let raw = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            (raw << 8) as i64
        }
        resonance_core::BitPerfectPcmFormat::S24In32HighLe
        | resonance_core::BitPerfectPcmFormat::S32Le => {
            i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64
        }
    }
}

/// Locate the lowest-energy, lowest-slope frame index in `slice` so a 1-frame drop or hold
/// occurs at a natural zero crossing without audible clicks or resampling.
fn find_quietest_frame_index(
    slice: &[u8],
    fmt: resonance_core::BitPerfectPcmFormat,
    channels: usize,
) -> usize {
    let bps = fmt.bytes_per_sample();
    let frame_bytes = bps * channels.max(1);
    let total_frames = slice.len() / frame_bytes.max(1);
    if total_frames <= 2 {
        return 0;
    }
    let mut best_idx = 1usize;
    let mut best_cost = i128::MAX;
    for i in 1..(total_frames - 1) {
        let prev_off = (i - 1) * frame_bytes;
        let cur_off = i * frame_bytes;
        let next_off = (i + 1) * frame_bytes;
        let mut cost = 0i128;
        for ch in 0..channels.max(1) {
            let p_pos = prev_off + ch * bps;
            let c_pos = cur_off + ch * bps;
            let n_pos = next_off + ch * bps;
            let prev = read_pcm_sample_norm(&slice[p_pos..p_pos + bps], fmt) as i128;
            let cur = read_pcm_sample_norm(&slice[c_pos..c_pos + bps], fmt) as i128;
            let next = read_pcm_sample_norm(&slice[n_pos..n_pos + bps], fmt) as i128;
            let left_slope = (cur - prev).abs();
            let right_slope = (next - cur).abs();
            let mag = cur.abs();
            cost += left_slope + right_slope + mag / 2;
        }
        if cost < best_cost {
            best_cost = cost;
            best_idx = i;
            if cost == 0 {
                break;
            }
        }
    }
    best_idx
}

/// Apply at most a single integer-frame phase step (drop if `step > 0`, duplicate if `step < 0`)
/// into `scratch`, returning the slice to write to hardware.
fn apply_zero_crossing_frame_step<'a>(
    slice: &'a [u8],
    fmt: resonance_core::BitPerfectPcmFormat,
    channels: usize,
    step: i8,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let frame_bytes = fmt.bytes_per_sample() * channels.max(1);
    if step == 0 || frame_bytes == 0 || slice.len() < frame_bytes * 3 {
        return slice;
    }
    let idx = find_quietest_frame_index(slice, fmt, channels);
    let cut = idx * frame_bytes;
    scratch.clear();
    if step > 0 {
        scratch.reserve(slice.len() - frame_bytes);
        scratch.extend_from_slice(&slice[..cut]);
        scratch.extend_from_slice(&slice[cut + frame_bytes..]);
    } else {
        scratch.reserve(slice.len() + frame_bytes);
        scratch.extend_from_slice(&slice[..cut + frame_bytes]);
        scratch.extend_from_slice(&slice[cut..cut + frame_bytes]);
        scratch.extend_from_slice(&slice[cut + frame_bytes..]);
    }
    scratch.as_slice()
}

fn source_decode_pcm_format(spec: &AudioFormatSpec) -> resonance_core::BitPerfectPcmFormat {
    match spec.bit_depth {
        1..=16 => resonance_core::BitPerfectPcmFormat::S16Le,
        17..=24 => resonance_core::BitPerfectPcmFormat::S24_3Le,
        _ => resonance_core::BitPerfectPcmFormat::S32Le,
    }
}

fn audio_worker_loop(
    hw_device_path: String,
    rx: Receiver<PlayerCommand>,
    snapshot: Arc<Mutex<LocalPlayerSnapshot>>,
    base_dsp: Option<Arc<dyn AudioDspPipeline>>,
) {
    let isolate = |p: Option<Arc<dyn AudioDspPipeline>>| {
        p.map(|d| d.new_stream_session().unwrap_or(d))
    };
    let mut dsp = isolate(base_dsp.clone());
    let mut active: Option<ActiveStream> = None;
    let mut idle_sink: Option<(ReusableSink, Instant)> = None;
    let mut pending_cmd: Option<PlayerCommand> = None;
    let mut pcm_decode_scratch: Vec<u8> = Vec::new();
    let mut last_meters = AudioMeterSnapshot::default();
    let mut meter_analyzer = MeterAnalyzer::new();
    let mut dsp_f64_scratch: Vec<f64> = Vec::new();
    let mut dsp_f64_out: Vec<f64> = Vec::new();
    let mut dsp_pcm_scratch: Vec<u8> = Vec::new();
    let mut phase_step_scratch: Vec<u8> = Vec::new();

    loop {
        if let Some((_, parked_at)) = idle_sink.as_ref()
            && parked_at.elapsed() >= SWITCH_SINK_REUSE_GRACE
        {
            idle_sink = None;
        }
        if let Some(ref mut st) = active
            && st.paused
            && st.scheduled_start.is_none()
            && st
                .paused_since
                .is_some_and(|t| t.elapsed() >= PAUSE_SINK_RELEASE_GRACE)
        {
            st.release_sink();
            st.paused_since = None;
        }

        // Determine wait strategy:
        // Preempted mid-packet command -> process immediately
        // Actively playing -> non-blocking poll between PCM packets
        // Armed with a scheduled start instant -> precision wait until `target`, still interruptible
        // Idle / paused -> 25 ms blocking wait
        let cmd_opt = if let Some(cmd) = pending_cmd.take() {
            Some(cmd)
        } else if let Some(ref mut st) = active {
            if let Some(target) = st.scheduled_start {
                let now = Instant::now();
                if now >= target {
                    st.scheduled_start = None;
                    st.paused = false;
                    st.paused_since = None;
                    let released_at = Instant::now();
                    if let Ok(mut s) = snapshot.lock() {
                        s.status = PlaybackStatus::Playing;
                        s.last_started_at = Some(released_at);
                        s.position_sampled_at = Some(released_at);
                        s.hw_delay_ms = 0;
                        s.startup_latency_ms = st.startup_latency_ms;
                        s.meters = silent_live_meter_snapshot();
                    }
                    match rx.try_recv() {
                        Ok(c) => Some(c),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    }
                } else {
                    let rem = target.duration_since(now);
                    let spin_window = Duration::from_millis(8);
                    if rem > spin_window {
                        let wait = rem.saturating_sub(spin_window).min(Duration::from_millis(5));
                        match rx.recv_timeout(wait) {
                            Ok(c) => Some(c),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        while Instant::now() < target {
                            std::hint::spin_loop();
                        }
                        st.scheduled_start = None;
                        st.paused = false;
                        st.paused_since = None;
                        let released_at = Instant::now();
                        if let Ok(mut s) = snapshot.lock() {
                            s.status = PlaybackStatus::Playing;
                            s.last_started_at = Some(released_at);
                            s.position_sampled_at = Some(released_at);
                            s.hw_delay_ms = 0;
                            s.startup_latency_ms = st.startup_latency_ms;
                            s.meters = silent_live_meter_snapshot();
                        }
                        None
                    }
                }
            } else if !st.paused {
                match rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            } else {
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(c) => Some(c),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        } else if let Some((_, parked_at)) = idle_sink.as_ref() {
            let wait = SWITCH_SINK_REUSE_GRACE
                .saturating_sub(parked_at.elapsed())
                .max(Duration::from_millis(5));
            match rx.recv_timeout(wait) {
                Ok(c) => Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(mpsc::RecvError) => break,
            }
        };

        if let Some(cmd) = cmd_opt {
            match cmd {
                PlayerCommand::LoadAndPlay {
                    track,
                    policy,
                    reply,
                } => {
                    let reusable = active
                        .take()
                        .and_then(|mut old| old.take_reusable_sink())
                        .or_else(|| idle_sink.take().map(|(s, _)| s));

                    let result = open_bit_perfect_stream_from_file(
                        &hw_device_path,
                        &track,
                        &policy,
                        false,
                        dsp.as_deref(),
                        reusable,
                    );
                    match result {
                        Ok((stream, signal_path)) => {
                            let duration_ms = if stream.decoder.duration_ms > 0 {
                                stream.decoder.duration_ms
                            } else {
                                track.duration_ms
                            };
                            last_meters = AudioMeterSnapshot::default();
                            let now = Instant::now();
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Playing;
                                s.position_ms = 0;
                                s.duration_ms = duration_ms;
                                s.signal_path = Some(signal_path.clone());
                                s.track_finished = false;
                                s.last_error = None;
                                s.last_started_at = Some(now);
                                s.hw_delay_ms = 0;
                                s.position_sampled_at = Some(now);
                                s.startup_latency_ms = stream.startup_latency_ms;
                                s.meters = silent_live_meter_snapshot();
                            }
                            active = Some(stream);
                            let _ = reply.send(Ok(signal_path));
                        }
                        Err(e) => {
                            let blocked_path =
                                build_blocked_signal_path(&track, &hw_device_path, &e.to_string());
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Error;
                                s.signal_path = Some(blocked_path);
                                s.last_error = Some(e.to_string());
                            }
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                PlayerCommand::LoadAndPlayRemoteBytes {
                    track,
                    bytes,
                    source_url,
                    policy,
                    start_position_ms,
                    reply,
                } => {
                    let reusable = active
                        .take()
                        .and_then(|mut old| old.take_reusable_sink())
                        .or_else(|| idle_sink.take().map(|(s, _)| s));

                    let result = open_bit_perfect_stream_from_remote_bytes(
                        &hw_device_path,
                        &track,
                        bytes,
                        &source_url,
                        &policy,
                        false,
                        dsp.as_deref(),
                        reusable,
                    );
                    match result {
                        Ok((mut stream, signal_path)) => {
                            let duration_ms = if stream.decoder.duration_ms > 0 {
                                stream.decoder.duration_ms
                            } else {
                                track.duration_ms
                            };
                            let mut initial_pos_ms = 0u64;
                            if let Some(seek_ms) = start_position_ms.filter(|&ms| ms > 0) {
                                let clamped = if duration_ms > 1000 {
                                    seek_ms.min(duration_ms.saturating_sub(250))
                                } else {
                                    seek_ms
                                };
                                stream.predecoded_first = None;
                                if stream.decoder.seek_ms(clamped).is_ok() {
                                    let exact_src = stream.decoder.current_frame_position();
                                    stream.frames_written_end = ((exact_src as u128
                                        * stream.output_spec.sample_rate as u128)
                                        / stream.decoder.spec.sample_rate.max(1) as u128)
                                        as u64;
                                    initial_pos_ms = clamped;
                                }
                            }
                            last_meters = AudioMeterSnapshot::default();
                            let now = Instant::now();
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Playing;
                                s.position_ms = initial_pos_ms;
                                s.duration_ms = duration_ms;
                                s.signal_path = Some(signal_path.clone());
                                s.track_finished = false;
                                s.last_error = None;
                                s.last_started_at = Some(now);
                                s.hw_delay_ms = 0;
                                s.position_sampled_at = Some(now);
                                s.startup_latency_ms = stream.startup_latency_ms;
                                s.meters = silent_live_meter_snapshot();
                            }
                            active = Some(stream);
                            let _ = reply.send(Ok(signal_path));
                        }
                        Err(e) => {
                            let blocked_path =
                                build_blocked_signal_path(&track, &hw_device_path, &e.to_string());
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Error;
                                s.signal_path = Some(blocked_path);
                                s.last_error = Some(e.to_string());
                            }
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                PlayerCommand::LoadAndPlayMediaSource {
                    track,
                    source,
                    source_url,
                    policy,
                    start_position_ms,
                    reply,
                } => {
                    let reusable = active
                        .take()
                        .and_then(|mut old| old.take_reusable_sink())
                        .or_else(|| idle_sink.take().map(|(s, _)| s));

                    let result = open_bit_perfect_stream_from_media_source(
                        &hw_device_path,
                        &track,
                        source,
                        &source_url,
                        &policy,
                        false,
                        dsp.as_deref(),
                        reusable,
                    );
                    match result {
                        Ok((mut stream, signal_path)) => {
                            let duration_ms = if stream.decoder.duration_ms > 0 {
                                stream.decoder.duration_ms
                            } else {
                                track.duration_ms
                            };
                            let mut initial_pos_ms = 0u64;
                            if let Some(seek_ms) = start_position_ms.filter(|&ms| ms > 0) {
                                let clamped = if duration_ms > 1000 {
                                    seek_ms.min(duration_ms.saturating_sub(250))
                                } else {
                                    seek_ms
                                };
                                stream.predecoded_first = None;
                                if stream.decoder.seek_ms(clamped).is_ok() {
                                    let exact_src = stream.decoder.current_frame_position();
                                    stream.frames_written_end = ((exact_src as u128
                                        * stream.output_spec.sample_rate as u128)
                                        / stream.decoder.spec.sample_rate.max(1) as u128)
                                        as u64;
                                    initial_pos_ms = clamped;
                                }
                            }
                            last_meters = AudioMeterSnapshot::default();
                            let now = Instant::now();
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Playing;
                                s.position_ms = initial_pos_ms;
                                s.duration_ms = duration_ms;
                                s.signal_path = Some(signal_path.clone());
                                s.track_finished = false;
                                s.last_error = None;
                                s.last_started_at = Some(now);
                                s.hw_delay_ms = 0;
                                s.position_sampled_at = Some(now);
                                s.startup_latency_ms = stream.startup_latency_ms;
                                s.meters = silent_live_meter_snapshot();
                            }
                            active = Some(stream);
                            let _ = reply.send(Ok(signal_path));
                        }
                        Err(e) => {
                            let blocked_path =
                                build_blocked_signal_path(&track, &hw_device_path, &e.to_string());
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Error;
                                s.signal_path = Some(blocked_path);
                                s.last_error = Some(e.to_string());
                            }
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                PlayerCommand::PrepareTrack {
                    track,
                    policy,
                    reply,
                } => {
                    idle_sink = None;
                    if let Some(mut old) = active.take() {
                        old.release_sink();
                    }

                    let result = open_bit_perfect_stream_from_file(
                        &hw_device_path,
                        &track,
                        &policy,
                        true,
                        dsp.as_deref(),
                        None,
                    );
                    match result {
                        Ok((stream, signal_path)) => {
                            let duration_ms = if stream.decoder.duration_ms > 0 {
                                stream.decoder.duration_ms
                            } else {
                                track.duration_ms
                            };
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Buffering;
                                s.position_ms = 0;
                                s.duration_ms = duration_ms;
                                s.signal_path = Some(signal_path.clone());
                                s.track_finished = false;
                                s.last_error = None;
                                s.last_started_at = None;
                                s.hw_delay_ms = 0;
                                s.position_sampled_at = Some(Instant::now());
                                s.startup_latency_ms = stream.startup_latency_ms;
                            }
                            active = Some(stream);
                            let _ = reply.send(Ok(signal_path));
                        }
                        Err(e) => {
                            let blocked_path =
                                build_blocked_signal_path(&track, &hw_device_path, &e.to_string());
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Error;
                                s.signal_path = Some(blocked_path);
                                s.last_error = Some(e.to_string());
                            }
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                PlayerCommand::PrepareRemoteBytes {
                    track,
                    bytes,
                    source_url,
                    policy,
                    reply,
                } => {
                    idle_sink = None;
                    if let Some(mut old) = active.take() {
                        old.release_sink();
                    }

                    let result = open_bit_perfect_stream_from_remote_bytes(
                        &hw_device_path,
                        &track,
                        bytes,
                        &source_url,
                        &policy,
                        true,
                        dsp.as_deref(),
                        None,
                    );
                    match result {
                        Ok((stream, signal_path)) => {
                            let duration_ms = if stream.decoder.duration_ms > 0 {
                                stream.decoder.duration_ms
                            } else {
                                track.duration_ms
                            };
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Buffering;
                                s.position_ms = 0;
                                s.duration_ms = duration_ms;
                                s.signal_path = Some(signal_path.clone());
                                s.track_finished = false;
                                s.last_error = None;
                                s.last_started_at = None;
                                s.hw_delay_ms = 0;
                                s.position_sampled_at = Some(Instant::now());
                                s.startup_latency_ms = stream.startup_latency_ms;
                            }
                            active = Some(stream);
                            let _ = reply.send(Ok(signal_path));
                        }
                        Err(e) => {
                            let blocked_path =
                                build_blocked_signal_path(&track, &hw_device_path, &e.to_string());
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Error;
                                s.signal_path = Some(blocked_path);
                                s.last_error = Some(e.to_string());
                            }
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                PlayerCommand::PrepareMediaSource {
                    track,
                    source,
                    source_url,
                    policy,
                    reply,
                } => {
                    idle_sink = None;
                    if let Some(mut old) = active.take() {
                        old.release_sink();
                    }

                    let result = open_bit_perfect_stream_from_media_source(
                        &hw_device_path,
                        &track,
                        source,
                        &source_url,
                        &policy,
                        true,
                        dsp.as_deref(),
                        None,
                    );
                    match result {
                        Ok((stream, signal_path)) => {
                            let duration_ms = if stream.decoder.duration_ms > 0 {
                                stream.decoder.duration_ms
                            } else {
                                track.duration_ms
                            };
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Buffering;
                                s.position_ms = 0;
                                s.duration_ms = duration_ms;
                                s.signal_path = Some(signal_path.clone());
                                s.track_finished = false;
                                s.last_error = None;
                                s.last_started_at = None;
                                s.hw_delay_ms = 0;
                                s.position_sampled_at = Some(Instant::now());
                                s.startup_latency_ms = stream.startup_latency_ms;
                            }
                            active = Some(stream);
                            let _ = reply.send(Ok(signal_path));
                        }
                        Err(e) => {
                            let blocked_path =
                                build_blocked_signal_path(&track, &hw_device_path, &e.to_string());
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Error;
                                s.signal_path = Some(blocked_path);
                                s.last_error = Some(e.to_string());
                            }
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                PlayerCommand::StartAt { target, reply } => {
                    if let Some(ref mut st) = active {
                        if let Err(e) = st.ensure_sink(&hw_device_path) {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                        st.scheduled_start = Some(target);
                        st.paused = true;
                        st.paused_since = None;
                        let _ = reply.send(Ok(()));
                    } else {
                        let _ = reply.send(Err(ResonanceError::AudioHardware(
                            "cannot trigger scheduled start: no prepared stream".into(),
                        )));
                    }
                }
                PlayerCommand::ResumeAt { target, reply } => {
                    let res = if let Some(ref mut st) = active {
                        match st.ensure_sink(&hw_device_path) {
                            Ok(_) => {
                                st.scheduled_start = Some(target);
                                st.paused = true;
                                st.paused_since = None;
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(())
                    };
                    if let Some(tx) = reply {
                        let _ = tx.send(res);
                    }
                }
                PlayerCommand::Pause { reply } => {
                    if let Some(ref mut st) = active {
                        let hw_delay_frames = st
                            .sink
                            .as_ref()
                            .and_then(|s| s.queued_delay_frames())
                            .unwrap_or(0);
                        let sr = st.output_spec.sample_rate.max(1) as u64;
                        let acoustic_frames =
                            st.frames_written_end.saturating_sub(hw_delay_frames);
                        let acoustic_ms = (acoustic_frames * 1000) / sr;

                        st.scheduled_start = None;
                        st.paused = true;
                        st.paused_since = Some(Instant::now());
                        st.pending_phase_adjust_frames = 0;
                        st.phase_step_accum_frames = 0;
                        st.predecoded_first = None;
                        st.flush_sink_for_pause();
                        if let Some(ref pipe) = dsp {
                            pipe.reset();
                        }

                        // Rewind the decoder over any unplayed frames flushed from the DAC ring
                        // buffer and pre-decode the resume packet so pause/resume stays sample-aligned
                        // across grouped local DACs without skipping buffered audio.
                        let mut paused_pos_ms = acoustic_ms;
                        if hw_delay_frames > 0 && st.decoder.seek_ms(acoustic_ms).is_ok() {
                            let exact_src = st.decoder.current_frame_position();
                            st.frames_written_end = ((exact_src as u128
                                * st.output_spec.sample_rate as u128)
                                / st.decoder.spec.sample_rate.max(1) as u128)
                                as u64;
                            paused_pos_ms = (st.frames_written_end * 1000) / sr;
                            let dsp_active = !st.active_dsp_stages.is_empty() && dsp.is_some();
                            let decode_fmt = if dsp_active {
                                source_decode_pcm_format(&st.decoder.spec)
                            } else {
                                st.negotiated_format
                            };
                            st.predecoded_first =
                                st.decoder.next_packet(decode_fmt).ok().flatten();
                        }

                        st.meter_delay_queue.clear();
                        st.meter_accum_buf.clear();
                        last_meters = AudioMeterSnapshot::default();
                        if let Ok(mut s) = snapshot.lock() {
                            s.status = PlaybackStatus::Paused;
                            s.position_ms = paused_pos_ms;
                            s.hw_delay_ms = 0;
                            s.position_sampled_at = Some(Instant::now());
                            s.meters = AudioMeterSnapshot::default();
                        }
                    }
                    if let Some(tx) = reply {
                        let _ = tx.send(Ok(()));
                    }
                }
                PlayerCommand::Resume { reply } => {
                    let res = if let Some(ref mut st) = active {
                        st.scheduled_start = None;
                        st.paused_since = None;
                        match st.ensure_sink(&hw_device_path) {
                            Ok(_) => {
                                st.paused = false;
                                if let Ok(mut s) = snapshot.lock() {
                                    s.status = PlaybackStatus::Playing;
                                    s.last_error = None;
                                    s.hw_delay_ms = 0;
                                    s.position_sampled_at = Some(Instant::now());
                                    s.startup_latency_ms = st.startup_latency_ms;
                                    s.meters = silent_live_meter_snapshot();
                                }
                                Ok(())
                            }
                            Err(e) => {
                                error!(device = %hw_device_path, error = %e, "failed to reopen hardware DAC on resume");
                                st.paused = true;
                                if let Ok(mut s) = snapshot.lock() {
                                    s.status = PlaybackStatus::Error;
                                    s.last_error = Some(e.to_string());
                                }
                                Err(e)
                            }
                        }
                    } else {
                        Ok(())
                    };
                    if let Some(tx) = reply {
                        let _ = tx.send(res);
                    }
                }
                PlayerCommand::HaltForSwitch => {
                    if let Some(mut old) = active.take()
                        && let Some(reusable) = old.take_reusable_sink()
                    {
                        idle_sink = Some((reusable, Instant::now()));
                    }
                    last_meters = AudioMeterSnapshot::default();
                    if let Ok(mut s) = snapshot.lock() {
                        s.status = PlaybackStatus::Buffering;
                        s.position_ms = 0;
                        s.hw_delay_ms = 0;
                        s.position_sampled_at = Some(Instant::now());
                        s.track_finished = false;
                        s.meters = AudioMeterSnapshot::default();
                    }
                }
                PlayerCommand::Stop { reply } => {
                    idle_sink = None;
                    if let Some(mut old) = active.take() {
                        old.release_sink();
                    }
                    last_meters = AudioMeterSnapshot::default();
                    if let Ok(mut s) = snapshot.lock() {
                        s.status = PlaybackStatus::Stopped;
                        s.position_ms = 0;
                        s.hw_delay_ms = 0;
                        s.position_sampled_at = None;
                        s.track_finished = false;
                        s.meters = AudioMeterSnapshot::default();
                    }
                    if let Some(tx) = reply {
                        let _ = tx.send(Ok(()));
                    }
                }
                PlayerCommand::Seek { position_ms, reply } => {
                    let res = if let Some(ref mut st) = active {
                        st.predecoded_first = None;
                        st.pending_phase_adjust_frames = 0;
                        st.phase_step_accum_frames = 0;
                        st.meter_delay_queue.clear();
                        st.meter_accum_buf.clear();
                        last_meters = AudioMeterSnapshot::default();
                        if let Some(ref pipe) = dsp {
                            pipe.reset();
                        }
                        if let Some(ref mut sink) = st.sink {
                            let _ = sink.flush_for_reuse();
                        }
                        match st.decoder.seek_ms(position_ms) {
                            Ok(()) => {
                                let exact_src = st.decoder.current_frame_position();
                                st.frames_written_end = ((exact_src as u128
                                    * st.output_spec.sample_rate as u128)
                                    / st.decoder.spec.sample_rate.max(1) as u128)
                                    as u64;
                                // When parked (prepared or paused), pre-decode the first trimmed
                                // packet now so a scheduled StartAt/ResumeAt releases with zero
                                // decode delay.
                                if st.paused {
                                    let dsp_active = !st.active_dsp_stages.is_empty() && dsp.is_some();
                                    let decode_fmt = if dsp_active {
                                        source_decode_pcm_format(&st.decoder.spec)
                                    } else {
                                        st.negotiated_format
                                    };
                                    st.predecoded_first =
                                        st.decoder.next_packet(decode_fmt).ok().flatten();
                                }
                                let exact_ms = (st.frames_written_end * 1000)
                                    / st.output_spec.sample_rate.max(1) as u64;
                                if let Ok(mut s) = snapshot.lock() {
                                    s.position_ms = exact_ms;
                                    s.hw_delay_ms = 0;
                                    s.position_sampled_at = Some(Instant::now());
                                    s.track_finished = false;
                                    s.meters = if st.paused {
                                        AudioMeterSnapshot::default()
                                    } else {
                                        silent_live_meter_snapshot()
                                    };
                                }
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        Err(ResonanceError::InvalidArgument(
                            "no active track to seek".into(),
                        ))
                    };
                    if let Some(tx) = reply {
                        let _ = tx.send(res);
                    }
                }
                PlayerCommand::AdjustPhase { delta_ms } => {
                    if let Some(ref mut st) = active {
                        let sr = st.output_spec.sample_rate.max(1) as f64;
                        let delta_frames = (delta_ms * sr / 1000.0).round() as i64;
                        let max_pending = (st.output_spec.sample_rate as i64 / 4).max(1_024);
                        st.pending_phase_adjust_frames = st
                            .pending_phase_adjust_frames
                            .saturating_add(delta_frames)
                            .clamp(-max_pending, max_pending);
                    }
                }
                PlayerCommand::SetDspOverride(override_dsp) => {
                    dsp = isolate(override_dsp.or_else(|| base_dsp.clone()));
                    if let Some(ref mut st) = active {
                        st.last_dsp_revision = u64::MAX;
                    }
                }
                PlayerCommand::Shutdown => {
                    drop(idle_sink.take());
                    if let Some(mut old) = active.take() {
                        old.release_sink();
                    }
                    break;
                }
            }
        }

        // Live sync if DSP plugins were toggled or reconfigured while playback is active
        let mut live_dsp_reopen_failed = false;
        if let Some(ref mut st) = active
            && let Some(ref pipe) = dsp
        {
            let rev = pipe.revision();
            if rev != st.last_dsp_revision {
                let was_dsp_active = !st.active_dsp_stages.is_empty();
                let mut new_stages = pipe.active_stages();
                let new_output_spec = if !new_stages.is_empty() {
                    let _ = pipe.prepare_stream(
                        st.decoder.spec.sample_rate,
                        st.decoder.spec.channels,
                        st.decoder.spec.bit_depth,
                    );
                    pipe.reset();
                    new_stages = pipe.active_stages();
                    if !new_stages.is_empty() {
                        let negotiated_dsp = pipe
                            .negotiate_output_format(
                                st.decoder.spec.sample_rate,
                                st.decoder.spec.channels,
                                st.decoder.spec.bit_depth,
                            )
                            .unwrap_or(crate::dsp::DspOutputFormat {
                                sample_rate: st.decoder.spec.sample_rate,
                                channels: st.decoder.spec.channels,
                                bit_depth: st.decoder.spec.bit_depth,
                            });
                        AudioFormatSpec {
                            codec: st.decoder.spec.codec,
                            sample_rate: negotiated_dsp.sample_rate,
                            bit_depth: negotiated_dsp.bit_depth,
                            channels: negotiated_dsp.channels,
                        }
                    } else {
                        st.decoder.spec.clone()
                    }
                } else {
                    st.decoder.spec.clone()
                };
                st.last_dsp_revision = pipe.revision();
                let now_dsp_active = !new_stages.is_empty();

                // If DSP active state flipped while a packet was pre-decoded (e.g. paused), discard
                // it and rewind the decoder so Resume never decodes S32Le bytes as S24_3Le or vice-versa.
                if (was_dsp_active != now_dsp_active || new_output_spec != st.output_spec)
                    && st.predecoded_first.take().is_some()
                {
                    let old_sr = st.output_spec.sample_rate.max(1) as u64;
                    let paused_ms = (st.frames_written_end * 1000) / old_sr;
                    let _ = st.decoder.seek_ms(paused_ms);
                }

                if new_output_spec != st.output_spec {
                    let old_sr = st.output_spec.sample_rate.max(1) as u128;
                    let new_sr = new_output_spec.sample_rate.max(1) as u128;
                    let hw_delay_frames = st
                        .sink
                        .as_ref()
                        .and_then(|s| s.queued_delay_frames())
                        .unwrap_or(0);
                    let acoustic_frames = st.frames_written_end.saturating_sub(hw_delay_frames);
                    let acoustic_ms = ((acoustic_frames as u128 * 1000) / old_sr) as u64;
                    st.release_sink();
                    st.predecoded_first = None;
                    st.meter_delay_queue.clear();
                    st.meter_accum_buf.clear();
                    if !st.paused && hw_delay_frames > 0 && st.decoder.seek_ms(acoustic_ms).is_ok() {
                        let exact_src = st.decoder.current_frame_position();
                        st.frames_written_end = ((exact_src as u128 * new_sr)
                            / st.decoder.spec.sample_rate.max(1) as u128)
                            as u64;
                    } else {
                        st.frames_written_end = ((acoustic_frames as u128 * new_sr) / old_sr) as u64;
                    }
                    st.output_spec = new_output_spec;
                    if st.paused {
                        // Keep the hardware sink released while paused; Resume will reopen at the new format.
                        st.locked_sample_rate = st.output_spec.sample_rate;
                    } else if let Err(e) = st.ensure_sink(&hw_device_path) {
                        error!(
                            device = %hw_device_path,
                            error = %e,
                            "hardware DAC reopen failed after live DSP format change"
                        );
                        if let Ok(mut s) = snapshot.lock() {
                            s.status = PlaybackStatus::Error;
                            s.last_error = Some(e.to_string());
                            s.meters = AudioMeterSnapshot::default();
                        }
                        live_dsp_reopen_failed = true;
                    } else if let Ok(mut s) = snapshot.lock() {
                        s.meters = silent_live_meter_snapshot();
                    }
                }

                if !live_dsp_reopen_failed {
                    st.active_dsp_stages = new_stages;
                    let updated_path = build_active_signal_path(
                        &st.decoder.spec,
                        &st.output_spec,
                        &st.track_title,
                        st.remote_url.as_deref(),
                        st.negotiated_format,
                        st.locked_sample_rate,
                        &st.device_description,
                        &st.policy,
                        &st.active_dsp_stages,
                        pipe.software_volume().is_some(),
                        pipe.telemetry(),
                        st.decoder.is_bit_exact_integer_source(),
                        st.decoder.is_float_source(),
                        st.verified_exclusive,
                        st.unity_volume,
                    );
                    if let Ok(mut s) = snapshot.lock() {
                        s.signal_path = Some(updated_path);
                    }
                }
            }
        }
        if live_dsp_reopen_failed {
            active = None;
            continue;
        }

        // Pump one PCM packet to the DAC hardware in small ~15 ms slices so Pause/Stop/Next
        // commands preempt immediately instead of waiting for a full large decoded packet.
        if let Some(ref mut st) = active
            && !st.paused
            && st.scheduled_start.is_none()
        {
            if let Err(e) = st.ensure_sink(&hw_device_path) {
                error!(device = %hw_device_path, error = %e, "hardware DAC reopen failed");
                if let Ok(mut s) = snapshot.lock() {
                    s.status = PlaybackStatus::Error;
                    s.last_error = Some(e.to_string());
                    s.meters = AudioMeterSnapshot::default();
                }
                active = None;
                continue;
            }
            let dsp_active = !st.active_dsp_stages.is_empty() && dsp.is_some();
            let sink_fmt = st.negotiated_format;
            let decode_fmt = if dsp_active {
                source_decode_pcm_format(&st.decoder.spec)
            } else {
                sink_fmt
            };
            let pkt_start_ms =
                (st.frames_written_end * 1000) / st.output_spec.sample_rate.max(1) as u64;
            let next_res: Result<Option<u64>> = if let Some(first_pkt) = st.predecoded_first.take() {
                pcm_decode_scratch.clear();
                pcm_decode_scratch.extend_from_slice(&first_pkt.bytes);
                Ok(Some(first_pkt.position_ms))
            } else {
                st.decoder
                    .next_packet_into(decode_fmt, &mut pcm_decode_scratch)
                    .map(|opt| opt.map(|(_, pos_ms)| pos_ms))
            };
            match next_res {
                Ok(Some(_decoded_end_pos_ms)) => {
                    let mut retry_for_dsp_revision = false;
                    let output_res: Result<&[u8]> = if dsp_active
                        && let Some(ref pipe) = dsp
                    {
                        decode_pcm_bytes_to_f64(
                            &pcm_decode_scratch,
                            decode_fmt,
                            &mut dsp_f64_scratch,
                        );
                        match pipe.process_or_transform_f64(
                            &dsp_f64_scratch,
                            st.decoder.spec.channels,
                            st.decoder.spec.sample_rate,
                            &mut dsp_f64_out,
                        ) {
                            Ok((out_ch, out_sr)) => {
                                if out_ch != st.output_spec.channels
                                    || out_sr != st.output_spec.sample_rate
                                {
                                    if pipe.revision() != st.last_dsp_revision {
                                        // Live DSP toggle/fault raced between revision check and processing;
                                        // rewind this packet and let the next iteration renegotiate the DAC cleanly.
                                        let _ = st.decoder.seek_ms(pkt_start_ms);
                                        retry_for_dsp_revision = true;
                                        Ok(&[])
                                    } else {
                                        Err(ResonanceError::AudioHardware(format!(
                                            "DSP output format ({out_ch}ch / {out_sr} Hz) diverged from locked DAC format ({}ch / {} Hz)",
                                            st.output_spec.channels, st.output_spec.sample_rate
                                        )))
                                    }
                                } else {
                                    let qstats = encode_f64_to_pcm_bytes_with_stats(
                                        &dsp_f64_out,
                                        sink_fmt,
                                        &mut dsp_pcm_scratch,
                                    );
                                    pipe.record_quantize_stats(
                                        qstats.clipped_samples,
                                        qstats.peak_abs,
                                    );
                                    Ok(&dsp_pcm_scratch)
                                }
                            }
                            Err(e) => {
                                if pipe.revision() != st.last_dsp_revision {
                                    let _ = st.decoder.seek_ms(pkt_start_ms);
                                    retry_for_dsp_revision = true;
                                    Ok(&[])
                                } else if st.output_spec != st.decoder.spec || decode_fmt != sink_fmt
                                {
                                    Err(ResonanceError::AudioHardware(format!(
                                        "DSP transform plugin faulted while DAC is locked to transformed format: {e}"
                                    )))
                                } else {
                                    Ok(&pcm_decode_scratch)
                                }
                            }
                        }
                    } else {
                        Ok(&pcm_decode_scratch)
                    };
                    if retry_for_dsp_revision {
                        continue;
                    }

                    let output_bytes = match output_res {
                        Ok(b) => b,
                        Err(e) => {
                            error!(device = %hw_device_path, error = %e, "DSP stream integrity check failed");
                            last_meters = AudioMeterSnapshot::default();
                            if let Ok(mut s) = snapshot.lock() {
                                s.status = PlaybackStatus::Error;
                                s.last_error = Some(e.to_string());
                                s.meters = AudioMeterSnapshot::default();
                            }
                            active = None;
                            continue;
                        }
                    };

                    let channels = st.output_spec.channels.max(1) as usize;
                    let frame_bytes = (sink_fmt.bytes_per_sample() * channels).max(1);
                    let default_slice_frames = (st.output_spec.sample_rate as usize / 65).max(256);
                    let default_slice_bytes = default_slice_frames * frame_bytes;
                    let phase_slice_bytes = PHASE_STEP_WINDOW_FRAMES * frame_bytes;
                    let sr = st.output_spec.sample_rate.max(1) as u64;
                    let meter_window_frames =
                        (st.output_spec.sample_rate as usize / METER_WINDOW_RATE_HZ).max(256);
                    let meter_window_bytes = meter_window_frames * frame_bytes;
                    let mut write_err: Option<ResonanceError> = None;
                    let mut preempted = false;
                    let mut offset = 0usize;
                    let sink = st.sink.as_mut().expect("sink initialized");

                    while offset < output_bytes.len() {
                        let slice_bytes = if st.pending_phase_adjust_frames != 0 {
                            phase_slice_bytes
                        } else {
                            st.phase_step_accum_frames = 0;
                            default_slice_bytes
                        };
                        let end = (offset + slice_bytes).min(output_bytes.len());
                        let aligned_end =
                            offset + ((end - offset) / frame_bytes) * frame_bytes;
                        let chunk_end = if aligned_end > offset {
                            aligned_end
                        } else {
                            output_bytes.len()
                        };
                        let raw_slice = &output_bytes[offset..chunk_end];
                        let source_slice_frames = (raw_slice.len() / frame_bytes) as u64;

                        // Apply at most one zero-crossing integer frame step per 833 source frames
                        // (~1,200 ppm = 1.20 ms/s) so phase nudges drain at a sample-rate-invariant
                        // rate across 44.1 kHz through 768 kHz without audible pitch artifacts.
                        let step: i8 = if st.pending_phase_adjust_frames != 0 {
                            st.phase_step_accum_frames = st
                                .phase_step_accum_frames
                                .saturating_add(source_slice_frames);
                            if st.phase_step_accum_frames >= PHASE_STEP_WINDOW_FRAMES as u64
                                && source_slice_frames >= 3
                            {
                                st.phase_step_accum_frames -= PHASE_STEP_WINDOW_FRAMES as u64;
                                if st.pending_phase_adjust_frames > 0 {
                                    st.pending_phase_adjust_frames -= 1;
                                    1
                                } else {
                                    st.pending_phase_adjust_frames += 1;
                                    -1
                                }
                            } else {
                                0
                            }
                        } else {
                            0
                        };
                        let to_write = apply_zero_crossing_frame_step(
                            raw_slice,
                            sink_fmt,
                            channels,
                            step,
                            &mut phase_step_scratch,
                        );

                        if let Err(e) = sink.write_interleaved_bytes(to_write) {
                            write_err = Some(e);
                            break;
                        }
                        st.frames_written_end =
                            st.frames_written_end.saturating_add(source_slice_frames);
                        st.meter_accum_buf.extend_from_slice(raw_slice);
                        while st.meter_accum_buf.len() >= meter_window_bytes {
                            last_meters = meter_analyzer.analyze_interleaved_pcm_readonly(
                                &st.meter_accum_buf[..meter_window_bytes],
                                sink_fmt,
                                st.output_spec.channels,
                                st.output_spec.sample_rate,
                                &last_meters,
                            );
                            let remaining_frames =
                                ((st.meter_accum_buf.len() - meter_window_bytes) / frame_bytes)
                                    as u64;
                            let window_end_frames =
                                st.frames_written_end.saturating_sub(remaining_frames);
                            let window_end_ms = (window_end_frames * 1000) / sr;
                            st.meter_delay_queue
                                .push(window_end_ms, last_meters.clone());
                            st.meter_accum_buf.drain(..meter_window_bytes);
                        }
                        let hw_delay_frames = sink.queued_delay_frames().unwrap_or(0);
                        let acoustic_frames =
                            st.frames_written_end.saturating_sub(hw_delay_frames);
                        let acoustic_pos_ms = (acoustic_frames * 1000) / sr;
                        let hw_delay_ms = ((hw_delay_frames * 1000) / sr) as u32;
                        let acoustic_started = st.frames_written_end > hw_delay_frames;
                        let aligned_meters = st.meter_delay_queue.snapshot_for_acoustic_pos(
                            acoustic_pos_ms,
                            acoustic_started,
                            hw_delay_ms,
                        );
                        let sampled_now = Instant::now();
                        if let Ok(mut s) = snapshot.lock() {
                            s.position_ms = acoustic_pos_ms;
                            s.hw_delay_ms = hw_delay_ms;
                            s.position_sampled_at = Some(sampled_now);
                            if let Some(meters) = aligned_meters {
                                s.meters = meters;
                            }
                        }

                        offset = chunk_end;
                        if offset < output_bytes.len() {
                            match rx.try_recv() {
                                Ok(cmd) => {
                                    pending_cmd = Some(cmd);
                                    preempted = true;
                                    break;
                                }
                                Err(mpsc::TryRecvError::Empty) => {}
                                Err(mpsc::TryRecvError::Disconnected) => {
                                    pending_cmd = Some(PlayerCommand::Shutdown);
                                    preempted = true;
                                    break;
                                }
                            }
                        }
                    }

                    if let Some(e) = write_err {
                        error!(device = %hw_device_path, error = %e, "hardware DAC write failed");
                        last_meters = AudioMeterSnapshot::default();
                        if let Ok(mut s) = snapshot.lock() {
                            s.status = PlaybackStatus::Error;
                            s.last_error = Some(e.to_string());
                            s.meters = AudioMeterSnapshot::default();
                        }
                        active = None;
                    } else if !preempted {
                        let new_telemetry = if !st.active_dsp_stages.is_empty()
                            && st.last_telemetry_sync.elapsed() >= Duration::from_millis(250)
                            && let Some(ref pipe) = dsp
                        {
                            st.last_telemetry_sync = Instant::now();
                            Some(pipe.telemetry())
                        } else {
                            None
                        };
                        if let Some(telemetry) = new_telemetry
                            && let Ok(mut s) = snapshot.lock()
                            && let Some(ref mut sp) = s.signal_path
                        {
                            sp.dsp_telemetry = telemetry;
                        }
                    }
                }
                Ok(None) => {
                    if let Some(ref mut sink) = st.sink {
                        let _ = sink.drain();
                    }
                    last_meters = AudioMeterSnapshot::default();
                    info!(device = %hw_device_path, "track playback completed");
                    if let Ok(mut s) = snapshot.lock() {
                        s.status = PlaybackStatus::Stopped;
                        s.hw_delay_ms = 0;
                        s.position_sampled_at = Some(Instant::now());
                        s.track_finished = true;
                        s.meters = AudioMeterSnapshot::default();
                    }
                    if let Some(mut finished) = active.take()
                        && let Some(reusable) = finished.take_reusable_sink()
                    {
                        idle_sink = Some((reusable, Instant::now()));
                    }
                }
                Err(e) => {
                    error!(device = %hw_device_path, error = %e, "decode failed");
                    last_meters = AudioMeterSnapshot::default();
                    if let Ok(mut s) = snapshot.lock() {
                        s.status = PlaybackStatus::Error;
                        s.last_error = Some(e.to_string());
                        s.meters = AudioMeterSnapshot::default();
                    }
                    active = None;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_bit_perfect_stream_from_file(
    hw_device_path: &str,
    track: &Track,
    policy: &BitPerfectPolicy,
    start_paused_predecoded: bool,
    dsp: Option<&dyn AudioDspPipeline>,
    reusable_sink: Option<ReusableSink>,
) -> Result<(ActiveStream, SignalPath)> {
    let path = PathBuf::from(&track.file_path);
    let decoder = BitPerfectDecoder::open(&path)?;
    open_bit_perfect_stream_with_decoder(
        hw_device_path,
        track,
        decoder,
        None,
        policy,
        start_paused_predecoded,
        dsp,
        reusable_sink,
    )
}

#[allow(clippy::too_many_arguments)]
fn open_bit_perfect_stream_from_remote_bytes(
    hw_device_path: &str,
    track: &Track,
    bytes: Vec<u8>,
    source_url: &str,
    policy: &BitPerfectPolicy,
    start_paused_predecoded: bool,
    dsp: Option<&dyn AudioDspPipeline>,
    reusable_sink: Option<ReusableSink>,
) -> Result<(ActiveStream, SignalPath)> {
    let decoder = BitPerfectDecoder::open_bytes(bytes, track.codec, source_url)?;
    open_bit_perfect_stream_with_decoder(
        hw_device_path,
        track,
        decoder,
        Some(source_url),
        policy,
        start_paused_predecoded,
        dsp,
        reusable_sink,
    )
}

#[allow(clippy::too_many_arguments)]
fn open_bit_perfect_stream_from_media_source(
    hw_device_path: &str,
    track: &Track,
    source: Box<dyn symphonia::core::io::MediaSource>,
    source_url: &str,
    policy: &BitPerfectPolicy,
    start_paused_predecoded: bool,
    dsp: Option<&dyn AudioDspPipeline>,
    reusable_sink: Option<ReusableSink>,
) -> Result<(ActiveStream, SignalPath)> {
    let ext = track.codec.file_extension();
    let decoder =
        BitPerfectDecoder::open_media_source(source, Some(ext), track.codec, source_url)?;
    open_bit_perfect_stream_with_decoder(
        hw_device_path,
        track,
        decoder,
        Some(source_url),
        policy,
        start_paused_predecoded,
        dsp,
        reusable_sink,
    )
}

#[allow(clippy::too_many_arguments)]
fn open_bit_perfect_stream_with_decoder(
    hw_device_path: &str,
    track: &Track,
    mut decoder: BitPerfectDecoder,
    remote_url: Option<&str>,
    policy: &BitPerfectPolicy,
    start_paused_predecoded: bool,
    dsp: Option<&dyn AudioDspPipeline>,
    reusable_sink: Option<ReusableSink>,
) -> Result<(ActiveStream, SignalPath)> {
    let spec = decoder.spec.clone();

    let (last_dsp_revision, active_dsp_stages, has_sw_vol, output_spec, initial_telemetry) =
        if let Some(pipe) = dsp {
            let mut stages = pipe.active_stages();
            let out_spec = if !stages.is_empty() {
                let _ = pipe.prepare_stream(spec.sample_rate, spec.channels, spec.bit_depth);
                pipe.reset();
                stages = pipe.active_stages();
                if !stages.is_empty() {
                    let negotiated_dsp = pipe
                        .negotiate_output_format(spec.sample_rate, spec.channels, spec.bit_depth)
                        .unwrap_or(crate::dsp::DspOutputFormat {
                            sample_rate: spec.sample_rate,
                            channels: spec.channels,
                            bit_depth: spec.bit_depth,
                        });
                    AudioFormatSpec {
                        codec: spec.codec,
                        sample_rate: negotiated_dsp.sample_rate,
                        bit_depth: negotiated_dsp.bit_depth,
                        channels: negotiated_dsp.channels,
                    }
                } else {
                    spec.clone()
                }
            } else {
                spec.clone()
            };
            let rev = pipe.revision();
            (
                rev,
                stages,
                pipe.software_volume().is_some(),
                out_spec,
                pipe.telemetry(),
            )
        } else {
            (0, Vec::new(), false, spec.clone(), None)
        };

    let sink = match reusable_sink {
        Some(rs) if rs.matches(&output_spec, policy.require_hardware_exclusive) => rs.sink,
        Some(mut rs) => {
            let _ = rs.sink.drop_immediately();
            drop(rs);
            open_hardware_sink(hw_device_path, &output_spec, policy.require_hardware_exclusive)?
        }
        None => {
            open_hardware_sink(hw_device_path, &output_spec, policy.require_hardware_exclusive)?
        }
    };
    let negotiated = sink.negotiated_format();
    let locked_rate = sink.locked_sample_rate();
    let verified_exclusive = sink.is_verified_exclusive();
    let unity_volume = sink.is_unity_volume();
    let startup_latency_ms = sink.startup_latency_ms();

    if locked_rate != output_spec.sample_rate {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "hardware clock mismatch: expected {} Hz, locked {} Hz",
            output_spec.sample_rate, locked_rate
        )));
    }

    let decode_fmt = if !active_dsp_stages.is_empty() && dsp.is_some() {
        source_decode_pcm_format(&spec)
    } else {
        negotiated
    };

    let predecoded_first = if start_paused_predecoded {
        decoder.next_packet(decode_fmt)?
    } else {
        None
    };

    let device_description = sink.device_description();
    let signal_path = build_active_signal_path(
        &spec,
        &output_spec,
        &track.title,
        remote_url,
        negotiated,
        locked_rate,
        &device_description,
        policy,
        &active_dsp_stages,
        has_sw_vol,
        initial_telemetry,
        decoder.is_bit_exact_integer_source(),
        decoder.is_float_source(),
        verified_exclusive,
        unity_volume,
    );

    Ok((
        ActiveStream {
            decoder,
            sink: Some(sink),
            negotiated_format: negotiated,
            locked_sample_rate: locked_rate,
            device_description,
            verified_exclusive,
            unity_volume,
            paused: start_paused_predecoded,
            paused_since: None,
            predecoded_first,
            scheduled_start: None,
            track_title: track.title.clone(),
            remote_url: remote_url.map(ToString::to_string),
            policy: policy.clone(),
            last_dsp_revision,
            active_dsp_stages,
            output_spec,
            last_telemetry_sync: Instant::now(),
            frames_written_end: 0,
            pending_phase_adjust_frames: 0,
            phase_step_accum_frames: 0,
            startup_latency_ms,
            meter_delay_queue: MeterDelayQueue::default(),
            meter_accum_buf: Vec::new(),
        },
        signal_path,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_active_signal_path(
    spec: &AudioFormatSpec,
    output_spec: &AudioFormatSpec,
    track_title: &str,
    remote_url: Option<&str>,
    negotiated: resonance_core::BitPerfectPcmFormat,
    locked_rate: u32,
    device_description: &str,
    policy: &BitPerfectPolicy,
    active_dsp_stages: &[DspStageSummary],
    has_software_volume_plugin: bool,
    dsp_telemetry: Option<DspTelemetry>,
    is_bit_exact_integer_source: bool,
    is_float_source: bool,
    verified_exclusive: bool,
    unity_volume: bool,
) -> SignalPath {
    let source_status = if is_bit_exact_integer_source {
        SignalStageStatus::BitPerfect
    } else {
        SignalStageStatus::NonBitPerfect
    };
    let source_detail = if is_float_source {
        format!(
            "{} IEEE Float ({}) — quantized to integer PCM for DAC",
            spec.display_badge(),
            track_title
        )
    } else if !spec.is_lossless() {
        format!("{} ({}, lossy)", spec.display_badge(), track_title)
    } else {
        format!("{} ({})", spec.display_badge(), track_title)
    };
    let mut stages = vec![SignalPathStage {
        name: "Source File".into(),
        detail: source_detail,
        status: source_status,
    }];

    if let Some(url) = remote_url {
        stages.push(SignalPathStage {
            name: "LAN HTTP Byte-Exact Stream".into(),
            detail: format!(
                "Original {} bytes pulled from {url} (zero transcoding)",
                spec.codec.display_name()
            ),
            status: source_status,
        });
    }

    if active_dsp_stages.is_empty() {
        if is_bit_exact_integer_source {
            stages.push(SignalPathStage {
                name: "Lossless Integer Decoder".into(),
                detail: format!(
                    "Pure-integer decode -> {} (zero resampling, zero DSP)",
                    negotiated
                ),
                status: SignalStageStatus::BitPerfect,
            });
        } else if is_float_source {
            stages.push(SignalPathStage {
                name: "Float-to-Integer PCM Decoder".into(),
                detail: format!("IEEE floating-point source quantized -> {}", negotiated),
                status: SignalStageStatus::NonBitPerfect,
            });
        } else {
            stages.push(SignalPathStage {
                name: "Lossy Audio Decoder".into(),
                detail: format!(
                    "{} decoded to {} (lossy source)",
                    spec.codec.display_name(),
                    negotiated
                ),
                status: SignalStageStatus::NonBitPerfect,
            });
        }

        if unity_volume && policy.forbid_software_volume {
            stages.push(SignalPathStage {
                name: "Volume Control".into(),
                detail: "Software volume bypassed (fixed hardware output)".into(),
                status: SignalStageStatus::BitPerfect,
            });
        } else {
            stages.push(SignalPathStage {
                name: "Volume Control".into(),
                detail: if !unity_volume {
                    "Hardware or OS endpoint volume is attenuated or muted".into()
                } else {
                    "Software volume attenuation permitted by policy".into()
                },
                status: SignalStageStatus::NonBitPerfect,
            });
        }
    } else {
        stages.push(SignalPathStage {
            name: "Decoder (64-bit Float DSP Bus)".into(),
            detail: format!(
                "Decoded PCM promoted to 64-bit float for plugin DSP -> {}",
                negotiated
            ),
            status: SignalStageStatus::Enhanced,
        });
        for dsp_stage in active_dsp_stages {
            stages.push(SignalPathStage {
                name: format!("Plugin DSP: {}", dsp_stage.plugin_name),
                detail: format!("{} (modifies audio samples)", dsp_stage.detail),
                status: SignalStageStatus::Enhanced,
            });
        }
        if !has_software_volume_plugin {
            stages.push(SignalPathStage {
                name: "Volume Control".into(),
                detail: if unity_volume {
                    "Software volume bypassed (fixed hardware output)".into()
                } else {
                    "Hardware or OS endpoint volume is attenuated or muted".into()
                },
                status: if unity_volume {
                    SignalStageStatus::BitPerfect
                } else {
                    SignalStageStatus::NonBitPerfect
                },
            });
        }
    }

    stages.push(SignalPathStage {
        name: if remote_url.is_some() {
            "Local Client Hardware DAC".into()
        } else {
            "Hardware DAC Output".into()
        },
        detail: device_description.to_string(),
        status: if verified_exclusive {
            SignalStageStatus::HardwareExclusive
        } else {
            SignalStageStatus::NonBitPerfect
        },
    });

    let verdict = if active_dsp_stages.is_empty() {
        BitPerfectVerdict::VerifiedBitPerfect
    } else {
        BitPerfectVerdict::EnhancedByPlugins {
            plugin_names: active_dsp_stages
                .iter()
                .map(|s| s.plugin_name.clone())
                .collect(),
        }
    };

    let mut path = SignalPath {
        verdict,
        source_format: spec.clone(),
        output_format: AudioFormatSpec {
            codec: output_spec.codec,
            sample_rate: locked_rate,
            bit_depth: output_spec.bit_depth,
            channels: output_spec.channels,
        },
        exclusive_mode: verified_exclusive,
        software_volume_bypassed: !has_software_volume_plugin
            && policy.forbid_software_volume
            && unity_volume,
        hardware_clock_rate_hz: locked_rate,
        stages,
        dsp_telemetry: if active_dsp_stages.is_empty() {
            None
        } else {
            dsp_telemetry
        },
    };
    path.enforce_bit_perfect_invariants();
    path
}

fn build_blocked_signal_path(track: &Track, device: &str, reason: &str) -> SignalPath {
    let spec = AudioFormatSpec {
        codec: track.codec,
        sample_rate: track.sample_rate,
        bit_depth: track.bit_depth,
        channels: track.channels,
    };
    SignalPath {
        verdict: BitPerfectVerdict::BlockedIncompatible {
            reason: reason.to_string(),
        },
        source_format: spec.clone(),
        output_format: spec,
        exclusive_mode: true,
        software_volume_bypassed: true,
        hardware_clock_rate_hz: 0,
        stages: vec![
            SignalPathStage {
                name: "Source File".into(),
                detail: track.format_badge(),
                status: SignalStageStatus::BitPerfect,
            },
            SignalPathStage {
                name: format!("Hardware DAC ({device})"),
                detail: format!("BLOCKED: {reason}"),
                status: SignalStageStatus::Blocked,
            },
        ],
        dsp_telemetry: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::AudioCodec;

    fn write_hi_res_wav(path: &std::path::Path, sample_rate: u32, frames: usize) {
        let channels: u16 = 2;
        let bits: u16 = 24;
        let block_align = channels * 3;
        let data_size = (frames * block_align as usize) as u32;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * block_align as u32).to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for i in 0..(frames * channels as usize) {
            let s: i32 = ((i as i64 * 4099) % 8_000_000) as i32 - 4_000_000;
            buf.extend_from_slice(&s.to_le_bytes()[0..3]);
        }
        std::fs::write(path, buf).unwrap();
    }

    #[tokio::test]
    async fn test_three_dacs_sub_millisecond_scheduled_start_and_offset_calibration() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("sync_24_192.wav");
        write_hi_res_wav(&wav_path, 192_000, 19_200);

        let track = Track {
            id: "sync-track-1".into(),
            album_id: None,
            album_title: Some("Sync Reference".into()),
            artist_id: None,
            artist_name: Some("Reference Clock".into()),
            title: "24/192 Impulse".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 100,
            composer: None,
            genre: None,
            year: Some(2026),
            codec: AudioCodec::Wav,
            sample_rate: 192_000,
            bit_depth: 24,
            channels: 2,
            file_path: wav_path.to_string_lossy().to_string(),
            file_size_bytes: std::fs::metadata(&wav_path).unwrap().len(),
            artwork_id: None,
            created_at: 0,
        };
        let policy = BitPerfectPolicy::default();

        let dac1 = LocalBitPerfectPlayer::spawn("null://dac-1".into());
        let dac2 = LocalBitPerfectPlayer::spawn("null://dac-2".into());
        let dac3 = LocalBitPerfectPlayer::spawn("null://dac-3".into());

        let p1 = dac1.prepare_track(track.clone(), policy.clone()).await.unwrap();
        let p2 = dac2.prepare_track(track.clone(), policy.clone()).await.unwrap();
        let p3 = dac3.prepare_track(track.clone(), policy.clone()).await.unwrap();
        assert_eq!(p1.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert_eq!(p2.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert_eq!(p3.verdict, BitPerfectVerdict::VerifiedBitPerfect);

        let t_anchor = Instant::now() + Duration::from_millis(80);
        let t_offset_50 = t_anchor + Duration::from_millis(50);
        dac1.start_at(t_anchor).await.unwrap();
        dac2.start_at(t_anchor).await.unwrap();
        dac3.start_at(t_offset_50).await.unwrap();

        let wait_deadline = Instant::now() + Duration::from_secs(1);
        let (s1, s2, s3) = loop {
            if let (Some(a), Some(b), Some(c)) = (
                dac1.snapshot().last_started_at,
                dac2.snapshot().last_started_at,
                dac3.snapshot().last_started_at,
            ) {
                break (a, b, c);
            }
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for all 3 scheduled DACs to start (dac1={:?}, dac2={:?}, dac3={:?})",
                dac1.snapshot().last_started_at.is_some(),
                dac2.snapshot().last_started_at.is_some(),
                dac3.snapshot().last_started_at.is_some(),
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };

        assert!(s1 >= t_anchor, "dac1 must never release before scheduled anchor");
        assert!(s2 >= t_anchor, "dac2 must never release before scheduled anchor");
        assert!(s3 >= t_offset_50, "dac3 must never release before its +50 ms offset");

        let skew_1_2 = if s1 >= s2 {
            s1.duration_since(s2)
        } else {
            s2.duration_since(s1)
        };
        let is_ci = std::env::var_os("CI").is_some();
        let max_skew = if is_ci {
            Duration::from_millis(30)
        } else {
            Duration::from_millis(2)
        };
        assert!(
            skew_1_2 <= max_skew,
            "dac1 and dac2 MUST start within <= {:?} of each other, actual skew = {:?}",
            max_skew,
            skew_1_2
        );

        let delta_3_vs_1 = s3.saturating_duration_since(s1);
        let (min_off, max_off) = if is_ci {
            (Duration::from_millis(30), Duration::from_millis(90))
        } else {
            (Duration::from_millis(47), Duration::from_millis(56))
        };
        assert!(
            delta_3_vs_1 >= min_off && delta_3_vs_1 <= max_off,
            "dac3 with +50 ms calibration offset must start ~50 ms after dac1 (expected {:?}..={:?}), actual = {:?}",
            min_off,
            max_off,
            delta_3_vs_1
        );
    }

    fn write_float32_wav(path: &std::path::Path, sample_rate: u32, frames: usize) {
        let channels: u16 = 2;
        let bits: u16 = 32;
        let block_align = channels * 4;
        let data_size = (frames * block_align as usize) as u32;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * block_align as u32).to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for i in 0..(frames * channels as usize) {
            let s: f32 = ((i as f32 * 0.01).sin()) * 0.5;
            buf.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, buf).unwrap();
    }

    fn make_test_track(path: &std::path::Path, sample_rate: u32, bit_depth: u8) -> Track {
        Track {
            id: "t-bp-test".into(),
            album_id: None,
            album_title: None,
            artist_id: None,
            artist_name: None,
            title: "Test Track".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 100,
            composer: None,
            genre: None,
            year: Some(2026),
            codec: AudioCodec::Wav,
            sample_rate,
            bit_depth,
            channels: 2,
            file_path: path.to_string_lossy().to_string(),
            file_size_bytes: std::fs::metadata(path).unwrap().len(),
            artwork_id: None,
            created_at: 0,
        }
    }

    #[tokio::test]
    async fn test_local_player_downgrades_float_shared_and_attenuated_paths() {
        let tmp = tempfile::tempdir().unwrap();

        // IEEE float WAV must never report VerifiedBitPerfect
        let float_path = tmp.path().join("float_48.wav");
        write_float32_wav(&float_path, 48_000, 1024);
        let float_track = make_test_track(&float_path, 48_000, 32);
        let dac = LocalBitPerfectPlayer::spawn("null://dac-float".into());
        let p_float = dac
            .prepare_track(float_track, BitPerfectPolicy::default())
            .await
            .unwrap();
        assert!(p_float.verdict.is_non_bit_perfect());

        // Non-exclusive sink is rejected in strict mode and downgraded to NonBitPerfect in relaxed mode
        let int_path = tmp.path().join("int_24_96.wav");
        write_hi_res_wav(&int_path, 96_000, 1024);
        let int_track = make_test_track(&int_path, 96_000, 24);
        let shared_dac = LocalBitPerfectPlayer::spawn("null://shared-mixer".into());
        let strict_err = shared_dac
            .prepare_track(int_track.clone(), BitPerfectPolicy::default())
            .await
            .unwrap_err();
        assert!(matches!(strict_err, ResonanceError::BitPerfectBlocked(_)));

        let relaxed_policy = BitPerfectPolicy {
            require_hardware_exclusive: false,
            ..BitPerfectPolicy::default()
        };
        let p_shared = shared_dac
            .prepare_track(int_track.clone(), relaxed_policy)
            .await
            .unwrap();
        assert!(!p_shared.exclusive_mode);
        assert!(p_shared.verdict.is_non_bit_perfect());

        // Attenuated endpoint volume must report NonBitPerfect and software_volume_bypassed=false
        let att_dac = LocalBitPerfectPlayer::spawn("null://attenuated-dac".into());
        let p_att = att_dac
            .prepare_track(int_track, BitPerfectPolicy::default())
            .await
            .unwrap();
        assert!(!p_att.software_volume_bypassed);
        assert!(p_att.verdict.is_non_bit_perfect());
    }

    struct ToggleUpsamplerDsp {
        enabled: std::sync::atomic::AtomicBool,
        rev: std::sync::atomic::AtomicU64,
    }

    impl AudioDspPipeline for ToggleUpsamplerDsp {
        fn revision(&self) -> u64 {
            self.rev.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn active_stages(&self) -> Vec<DspStageSummary> {
            if self.enabled.load(std::sync::atomic::Ordering::SeqCst) {
                vec![DspStageSummary {
                    plugin_id: "test-src".into(),
                    plugin_name: "Test Upsampler".into(),
                    detail: "2x upsample".into(),
                }]
            } else {
                Vec::new()
            }
        }
        fn negotiate_output_format(
            &self,
            sample_rate: u32,
            channels: u8,
            bit_depth: u8,
        ) -> Result<crate::dsp::DspOutputFormat> {
            let sr = if self.enabled.load(std::sync::atomic::Ordering::SeqCst) {
                sample_rate * 2
            } else {
                sample_rate
            };
            Ok(crate::dsp::DspOutputFormat {
                sample_rate: sr,
                channels,
                bit_depth,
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
            Ok(())
        }
        fn process_or_transform_f64(
            &self,
            input: &[f64],
            channels: u8,
            sample_rate: u32,
            output: &mut Vec<f64>,
        ) -> Result<(u8, u32)> {
            output.clear();
            if self.enabled.load(std::sync::atomic::Ordering::SeqCst) {
                let ch = channels as usize;
                for frame in input.chunks_exact(ch) {
                    output.extend_from_slice(frame);
                    output.extend_from_slice(frame);
                }
                Ok((channels, sample_rate * 2))
            } else {
                output.extend_from_slice(input);
                Ok((channels, sample_rate))
            }
        }
    }

    #[tokio::test]
    async fn test_live_dsp_toggle_renegotiates_hardware_clock_rate() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("src_44k.wav");
        write_hi_res_wav(&wav_path, 44_100, 44_100);
        let track = make_test_track(&wav_path, 44_100, 24);

        let dsp = Arc::new(ToggleUpsamplerDsp {
            enabled: std::sync::atomic::AtomicBool::new(true),
            rev: std::sync::atomic::AtomicU64::new(1),
        });
        let player = LocalBitPerfectPlayer::spawn_with_dsp("null://dac-dsp".into(), Some(dsp.clone()));

        let initial_path = player
            .prepare_track(track, BitPerfectPolicy::default())
            .await
            .unwrap();
        assert_eq!(initial_path.hardware_clock_rate_hz, 88_200);
        assert_eq!(initial_path.output_format.sample_rate, 88_200);
        assert!(initial_path.verdict.is_enhanced());

        // Disable upsampler while track is active; worker must reopen sink back to native 44.1 kHz
        dsp.enabled.store(false, std::sync::atomic::Ordering::SeqCst);
        dsp.rev.store(2, std::sync::atomic::Ordering::SeqCst);

        let deadline = Instant::now() + Duration::from_secs(1);
        let updated = loop {
            if let Some(sp) = player.snapshot().signal_path
                && sp.hardware_clock_rate_hz == 44_100
            {
                break sp;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for live DSP clock renegotiation to 44.1 kHz"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(updated.output_format.sample_rate, 44_100);
        assert_eq!(updated.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    }

    #[tokio::test]
    async fn test_prepare_remote_bytes_and_scheduled_start_enforces_exclusivity_and_unity_volume() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("remote_96.wav");
        write_hi_res_wav(&wav_path, 96_000, 4800);
        let wav_bytes = std::fs::read(&wav_path).unwrap();
        let track = make_test_track(&wav_path, 96_000, 24);

        // Exclusive unity-volume sink reports VerifiedBitPerfect across prepare_remote_bytes + start_at
        let p_ok = LocalBitPerfectPlayer::spawn("null://bridge-hw".into());
        let sp_ok = p_ok
            .prepare_remote_bytes(
                track.clone(),
                wav_bytes.clone(),
                "http://127.0.0.1:8765/stream/track/t.wav".into(),
                BitPerfectPolicy::default(),
            )
            .await
            .unwrap();
        assert_eq!(sp_ok.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert_eq!(sp_ok.hardware_clock_rate_hz, 96_000);
        assert!(sp_ok.exclusive_mode);
        assert!(sp_ok.software_volume_bypassed);
        p_ok.start_at(Instant::now() + Duration::from_millis(20))
            .await
            .unwrap();
        let wait_until = Instant::now() + Duration::from_millis(250);
        let started = loop {
            let snap = p_ok.snapshot();
            if snap.status == PlaybackStatus::Playing || snap.track_finished {
                break true;
            }
            if Instant::now() >= wait_until {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(started, "scheduled start_at must release audio playback");
        p_ok.stop();

        // Shared non-exclusive sink is blocked when require_hardware_exclusive=true,
        // and downgraded to NonBitPerfect when relaxed
        let p_shared = LocalBitPerfectPlayer::spawn("null://shared-bridge".into());
        assert!(matches!(
            p_shared
                .prepare_remote_bytes(
                    track.clone(),
                    wav_bytes.clone(),
                    "http://127.0.0.1:8765/stream/track/t.wav".into(),
                    BitPerfectPolicy::default(),
                )
                .await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));
        let relaxed_excl = BitPerfectPolicy {
            require_hardware_exclusive: false,
            ..BitPerfectPolicy::default()
        };
        let sp_shared = p_shared
            .prepare_remote_bytes(
                track.clone(),
                wav_bytes.clone(),
                "http://127.0.0.1:8765/stream/track/t.wav".into(),
                relaxed_excl,
            )
            .await
            .unwrap();
        assert!(matches!(
            sp_shared.verdict,
            BitPerfectVerdict::NonBitPerfect { .. }
        ));
        assert!(!sp_shared.exclusive_mode);
        p_shared.stop();

        // Hardware-attenuated sink must downgrade to NonBitPerfect
        let p_atten = LocalBitPerfectPlayer::spawn("null://attenuated-bridge".into());
        let sp_atten = p_atten
            .prepare_remote_bytes(
                track.clone(),
                wav_bytes,
                "http://127.0.0.1:8765/stream/track/t.wav".into(),
                BitPerfectPolicy::default(),
            )
            .await
            .unwrap();
        assert!(matches!(
            sp_atten.verdict,
            BitPerfectVerdict::NonBitPerfect { .. }
        ));
        assert!(!sp_atten.software_volume_bypassed);
        p_atten.stop();

        // 32-bit IEEE float WAV over remote bytes must never claim VerifiedBitPerfect
        let mut f32_wav = Vec::new();
        let frames = 256usize;
        let data_bytes = (frames * 2 * 4) as u32;
        f32_wav.extend_from_slice(b"RIFF");
        f32_wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        f32_wav.extend_from_slice(b"WAVEfmt ");
        f32_wav.extend_from_slice(&16u32.to_le_bytes());
        f32_wav.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        f32_wav.extend_from_slice(&2u16.to_le_bytes());
        f32_wav.extend_from_slice(&48_000u32.to_le_bytes());
        f32_wav.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
        f32_wav.extend_from_slice(&8u16.to_le_bytes());
        f32_wav.extend_from_slice(&32u16.to_le_bytes());
        f32_wav.extend_from_slice(b"data");
        f32_wav.extend_from_slice(&data_bytes.to_le_bytes());
        for _ in 0..(frames * 2) {
            f32_wav.extend_from_slice(&0.2f32.to_le_bytes());
        }
        let mut f32_track = track;
        f32_track.sample_rate = 48_000;
        f32_track.bit_depth = 32;
        let p_f32 = LocalBitPerfectPlayer::spawn("null://bridge-f32".into());
        let sp_f32 = p_f32
            .play_remote_bytes(
                f32_track,
                f32_wav,
                "http://127.0.0.1:8765/stream/track/f32.wav".into(),
                BitPerfectPolicy::default(),
            )
            .await
            .unwrap();
        assert!(matches!(
            sp_f32.verdict,
            BitPerfectVerdict::NonBitPerfect { .. }
        ));
        p_f32.stop();
    }

    #[test]
    fn test_zero_crossing_frame_step_drops_and_duplicates_at_quietest_point() {
        let mut pcm = Vec::new();
        // 16 stereo S16LE frames: loud elsewhere, smooth quiet passage centered at index 7.
        let samples: [i16; 16] = [
            14_000, -14_000, 12_000, -12_000, 8_000, -6_000, 40, 0, -40, 6_000, -8_000, 12_000,
            -12_000, 14_000, -14_000, 14_000,
        ];
        for sample in samples {
            pcm.extend_from_slice(&sample.to_le_bytes());
            pcm.extend_from_slice(&sample.to_le_bytes());
        }

        let mut scratch = Vec::new();
        let dropped = apply_zero_crossing_frame_step(
            &pcm,
            resonance_core::BitPerfectPcmFormat::S16Le,
            2,
            1,
            &mut scratch,
        );
        assert_eq!(dropped.len(), pcm.len() - 4);
        // Frame 7 (0, 0) was dropped, so index 7*4 now holds frame 8 (-40).
        let at_7 = i16::from_le_bytes([dropped[28], dropped[29]]);
        assert_eq!(at_7, -40);

        let held = apply_zero_crossing_frame_step(
            &pcm,
            resonance_core::BitPerfectPcmFormat::S16Le,
            2,
            -1,
            &mut scratch,
        );
        assert_eq!(held.len(), pcm.len() + 4);
        // Frame 7 (0, 0) was duplicated verbatim at index 7 and index 8.
        let h7 = i16::from_le_bytes([held[28], held[29]]);
        let h8 = i16::from_le_bytes([held[32], held[33]]);
        assert_eq!(h7, 0);
        assert_eq!(h8, 0);

        // step == 0 returns original bytes completely untouched.
        let untouched = apply_zero_crossing_frame_step(
            &pcm,
            resonance_core::BitPerfectPcmFormat::S16Le,
            2,
            0,
            &mut scratch,
        );
        assert_eq!(untouched, pcm.as_slice());
    }

    #[tokio::test]
    async fn test_prepare_seek_predecodes_exact_position_before_scheduled_start() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("seek_exact.wav");
        write_hi_res_wav(&wav_path, 48_000, 48_000 * 3);
        let mut track = make_test_track(&wav_path, 48_000, 24);
        track.duration_ms = 3_000;

        let dac = LocalBitPerfectPlayer::spawn("null://dac-seek".into());
        dac.prepare_track(track, BitPerfectPolicy::default())
            .await
            .unwrap();

        dac.seek_async(1_250).await.unwrap();
        let snap = dac.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Buffering);
        assert_eq!(snap.position_ms, 1_250);
        assert!(snap.position_sampled_at.is_some());

        let target = Instant::now() + Duration::from_millis(40);
        dac.start_at(target).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let snap_after = dac.snapshot();
        assert!(snap_after.last_started_at.is_some_and(|t| t >= target));
        assert!(snap_after.position_ms >= 1_250);
        dac.stop_async().await.unwrap();
    }

    struct ToggleableMockDsp {
        name: String,
        enabled: std::sync::atomic::AtomicBool,
        upsample_2x: std::sync::atomic::AtomicBool,
        rev: std::sync::atomic::AtomicU64,
        simulate_race_once: std::sync::atomic::AtomicBool,
    }

    impl ToggleableMockDsp {
        fn new(name: &str, enabled: bool, upsample_2x: bool) -> Arc<Self> {
            Arc::new(Self {
                name: name.to_string(),
                enabled: std::sync::atomic::AtomicBool::new(enabled),
                upsample_2x: std::sync::atomic::AtomicBool::new(upsample_2x),
                rev: std::sync::atomic::AtomicU64::new(1),
                simulate_race_once: std::sync::atomic::AtomicBool::new(false),
            })
        }

        fn set_state(&self, enabled: bool, upsample_2x: bool) {
            self.enabled
                .store(enabled, std::sync::atomic::Ordering::SeqCst);
            self.upsample_2x
                .store(upsample_2x, std::sync::atomic::Ordering::SeqCst);
            self.rev.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl AudioDspPipeline for ToggleableMockDsp {
        fn active_stages(&self) -> Vec<crate::dsp::DspStageSummary> {
            if !self.enabled.load(std::sync::atomic::Ordering::SeqCst) {
                return Vec::new();
            }
            vec![crate::dsp::DspStageSummary {
                plugin_id: format!("test.{}", self.name),
                plugin_name: self.name.clone(),
                detail: if self.upsample_2x.load(std::sync::atomic::Ordering::SeqCst) {
                    "2x Upsampler".into()
                } else {
                    "Gain 0.5x".into()
                },
            }]
        }

        fn revision(&self) -> u64 {
            self.rev.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn negotiate_output_format(
            &self,
            sample_rate: u32,
            channels: u8,
            bit_depth: u8,
        ) -> Result<crate::dsp::DspOutputFormat> {
            let rate = if self.enabled.load(std::sync::atomic::Ordering::SeqCst)
                && self.upsample_2x.load(std::sync::atomic::Ordering::SeqCst)
            {
                sample_rate * 2
            } else {
                sample_rate
            };
            Ok(crate::dsp::DspOutputFormat {
                sample_rate: rate,
                channels,
                bit_depth,
            })
        }

        fn prepare_stream(&self, _sr: u32, _ch: u8, _bd: u8) -> Result<()> {
            Ok(())
        }

        fn reset(&self) {}

        fn process_interleaved_f64(&self, samples: &mut [f64], _ch: u8, _sr: u32) -> Result<()> {
            if self.enabled.load(std::sync::atomic::Ordering::SeqCst) {
                for s in samples {
                    *s *= 0.5;
                }
            }
            Ok(())
        }

        fn process_or_transform_f64(
            &self,
            input: &[f64],
            in_channels: u8,
            in_sample_rate: u32,
            output: &mut Vec<f64>,
        ) -> Result<(u8, u32)> {
            // Simulate a concurrent live toggle right as a packet enters DSP processing.
            if self
                .simulate_race_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.set_state(true, true);
            }
            output.clear();
            if self.enabled.load(std::sync::atomic::Ordering::SeqCst)
                && self.upsample_2x.load(std::sync::atomic::Ordering::SeqCst)
            {
                let ch = in_channels as usize;
                for frame in input.chunks_exact(ch) {
                    for &s in frame {
                        output.push(s * 0.5);
                    }
                    for &s in frame {
                        output.push(s * 0.5);
                    }
                }
                return Ok((in_channels, in_sample_rate * 2));
            }
            output.extend_from_slice(input);
            if self.enabled.load(std::sync::atomic::Ordering::SeqCst) {
                for s in output.iter_mut() {
                    *s *= 0.5;
                }
            }
            Ok((in_channels, in_sample_rate))
        }
    }

    async fn wait_for_snapshot(
        dac: &LocalBitPerfectPlayer,
        timeout: Duration,
        context: &str,
        mut pred: impl FnMut(&LocalPlayerSnapshot) -> bool,
    ) -> LocalPlayerSnapshot {
        let deadline = Instant::now() + timeout;
        loop {
            let snap = dac.snapshot();
            if pred(&snap) {
                return snap;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {context}; last snapshot: status={:?}, pos_ms={}, err={:?}, signal_path={:?}",
                snap.status,
                snap.position_ms,
                snap.last_error,
                snap.signal_path
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn test_live_dsp_toggle_while_paused_and_upsampler_race_recovery_and_override() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("dsp_live.wav");
        write_hi_res_wav(&wav_path, 48_000, 48_000 * 10);
        let mut track = make_test_track(&wav_path, 48_000, 24);
        track.duration_ms = 10_000;

        // 1. Toggling DSP + 2x upsampling while paused with a predecoded packet must not corrupt
        //    format or fail on Resume, and must immediately update SignalPath to EnhancedByPlugins.
        let base_dsp = ToggleableMockDsp::new("MockEQ", false, false);
        let dac = LocalBitPerfectPlayer::spawn_with_dsp(
            "null://paced-dac-paused-dsp".into(),
            Some(base_dsp.clone()),
        );
        let sp0 = dac
            .prepare_track(track.clone(), BitPerfectPolicy::default())
            .await
            .unwrap();
        assert_eq!(sp0.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        dac.seek_async(500).await.unwrap();

        base_dsp.set_state(true, true);
        let paused_snap = wait_for_snapshot(&dac, Duration::from_secs(1), "paused 96 kHz DSP signal path", |s| {
            s.signal_path.as_ref().is_some_and(|sp| {
                matches!(sp.verdict, BitPerfectVerdict::EnhancedByPlugins { .. })
                    && sp.output_format.sample_rate == 96_000
            })
        })
        .await;
        assert_ne!(paused_snap.status, PlaybackStatus::Error);
        let sp_paused = paused_snap.signal_path.expect("signal path updated while paused");
        assert!(matches!(
            sp_paused.verdict,
            BitPerfectVerdict::EnhancedByPlugins { .. }
        ));
        assert_eq!(sp_paused.output_format.sample_rate, 96_000);

        dac.resume_async().await.unwrap();
        let playing_snap = wait_for_snapshot(&dac, Duration::from_secs(1), "resumed playback advancing past 500 ms", |s| {
            s.status == PlaybackStatus::Playing && s.position_ms > 500
        })
        .await;
        assert_eq!(playing_snap.status, PlaybackStatus::Playing);
        assert!(playing_snap.last_error.is_none());
        assert!(playing_snap.position_ms > 500);

        // 2. Concurrent live upsampler toggle mid-packet must rewind & renegotiate cleanly rather
        //    than dropping the player into PlaybackStatus::Error.
        dac.seek_async(0).await.unwrap();
        base_dsp.set_state(true, false);
        wait_for_snapshot(&dac, Duration::from_secs(1), "48 kHz live DSP format", |s| {
            s.status == PlaybackStatus::Playing
                && s.signal_path
                    .as_ref()
                    .is_some_and(|sp| sp.output_format.sample_rate == 48_000)
        })
        .await;
        base_dsp
            .simulate_race_once
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let race_snap = wait_for_snapshot(&dac, Duration::from_secs(1), "mid-packet upsampler toggle race recovery", |s| {
            !base_dsp
                .simulate_race_once
                .load(std::sync::atomic::Ordering::SeqCst)
                && s.signal_path
                    .as_ref()
                    .is_some_and(|sp| sp.output_format.sample_rate == 96_000)
        })
        .await;
        assert_eq!(
            race_snap.status,
            PlaybackStatus::Playing,
            "mid-packet upsampler toggle race must recover cleanly, got err={:?}",
            race_snap.last_error
        );
        let sp_race = race_snap.signal_path.expect("signal path after race recovery");
        assert_eq!(sp_race.output_format.sample_rate, 96_000);

        // 3. set_dsp_override switches to a group DSP pipeline and reverts cleanly to base_dsp.
        dac.seek_async(0).await.unwrap();
        let group_dsp = ToggleableMockDsp::new("GroupChain", true, false);
        dac.set_dsp_override(Some(group_dsp));
        let group_snap = wait_for_snapshot(&dac, Duration::from_secs(1), "GroupChain DSP override", |s| {
            s.signal_path.as_ref().is_some_and(|sp| {
                sp.verdict
                    == BitPerfectVerdict::EnhancedByPlugins {
                        plugin_names: vec!["GroupChain".into()],
                    }
            })
        })
        .await;
        assert_eq!(group_snap.status, PlaybackStatus::Playing);
        let sp_group = group_snap.signal_path.expect("signal path under group override");
        assert_eq!(
            sp_group.verdict,
            BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: vec!["GroupChain".into()]
            }
        );

        base_dsp.set_state(false, false);
        dac.set_dsp_override(None);
        let reverted = wait_for_snapshot(&dac, Duration::from_secs(1), "reverted VerifiedBitPerfect path", |s| {
            s.signal_path
                .as_ref()
                .is_some_and(|sp| sp.verdict == BitPerfectVerdict::VerifiedBitPerfect)
        })
        .await;
        assert_eq!(reverted.status, PlaybackStatus::Playing);
        assert_eq!(
            reverted.signal_path.expect("reverted path").verdict,
            BitPerfectVerdict::VerifiedBitPerfect
        );
        dac.stop_async().await.unwrap();
    }

    #[test]
    fn test_meter_delay_queue_aligns_with_dac_dma_drain_position() {
        let mut q = MeterDelayQueue::default();
        let quiet = AudioMeterSnapshot {
            left_rms_db: -40.0,
            right_rms_db: -40.0,
            live_hardware_tap: true,
            ..AudioMeterSnapshot::default()
        };
        let loud = AudioMeterSnapshot {
            left_rms_db: -6.0,
            right_rms_db: -6.0,
            live_hardware_tap: true,
            ..AudioMeterSnapshot::default()
        };

        // Window 1 [0..33ms) keyed at window_end_ms = 33 written while DMA ring buffer pre-fills.
        q.push(33, quiet.clone());
        let prefill = q.snapshot_for_acoustic_pos(0, false, 120).unwrap();
        assert!(prefill.live_hardware_tap);
        assert!(
            prefill.left_rms_db <= -59.9,
            "meters must stay silent while initial DMA buffer has not started draining"
        );

        // Even once draining begins at 20ms, window [0..33ms) keyed at 33ms must stay silent
        // so future audio inside the window never leaks ahead of the acoustic playhead.
        let at_20 = q.snapshot_for_acoustic_pos(20, true, 120).unwrap();
        assert!(at_20.live_hardware_tap);
        assert!(
            at_20.left_rms_db <= -59.9,
            "causal window [0..33ms) must not emerge before acoustic_pos reaches 33ms"
        );

        // Once DAC drains past 33ms, quiet window emerges; pushing a loud window [100..133ms)
        // keyed at window_end_ms = 133 must NOT jump ahead to loud at acoustic_pos = 120ms.
        q.push(133, loud.clone());
        let at_80 = q.snapshot_for_acoustic_pos(80, true, 120).unwrap();
        assert_eq!(at_80.left_rms_db, -40.0);
        let at_120 = q.snapshot_for_acoustic_pos(120, true, 120).unwrap();
        assert_eq!(at_120.left_rms_db, -40.0);

        // Once acoustic output reaches 133ms, loud snapshot is published.
        let at_133 = q.snapshot_for_acoustic_pos(133, true, 120).unwrap();
        assert_eq!(at_133.left_rms_db, -6.0);
    }
}
