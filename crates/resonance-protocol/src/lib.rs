//! Protocol-agnostic [`Renderer`] trait, [`SyncGroupDomain`] hardware grouping contract,
//! [`ProtocolPlugin`] trait, strict bit-perfect network stream decision engine, and the
//! [`rasp`] (Resonance Audio Synchronization Protocol) wire protocol & Kalman clock discipline.

pub mod rasp;

use async_trait::async_trait;
use resonance_core::{
    AudioCodec, AudioFormatSpec, BitPerfectPolicy, BitPerfectVerdict, DeviceCapabilities,
    DiscoveredDevice, PlaybackStatus, RendererKind, ResonanceError, Result, SignalPath,
    SignalPathStage, SignalStageStatus, Track,
};

/// Everything a network or local renderer needs to start playing a track.
#[derive(Debug, Clone)]
pub struct PlayableStream {
    pub track: Track,
    /// HTTP URL serving the exact unmodified source file bytes (e.g. `http://192.168.1.5:8765/stream/track/{id}.flac`).
    pub raw_stream_url: String,
    /// HTTP URL serving a bit-exact uncompressed WAV unpack at identical sample rate & bit depth.
    pub lossless_wav_url: String,
    /// Optional HTTP URL to album cover art.
    pub artwork_url: Option<String>,
}

/// Bit-perfect transport decision for a network renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamTransportPlan {
    /// Stream the exact original file bytes unmodified.
    OriginalPassThrough {
        url: String,
        codec: AudioCodec,
        mime_type: &'static str,
    },
    /// Unpack lossless container (e.g. FLAC/ALAC) to uncompressed linear PCM WAV
    /// at the **exact** same sample rate, bit depth, and channels (zero resampling/DSP).
    BitExactLosslessWavUnpack {
        url: String,
        sample_rate: u32,
        bit_depth: u8,
        channels: u8,
    },
}

/// Lightweight live status polled from a renderer.
#[derive(Debug, Clone)]
pub struct RendererTransportSnapshot {
    pub status: PlaybackStatus,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub hardware_volume: Option<u8>,
    pub muted: bool,
    pub track_finished: bool,
    /// True when the renderer has seamlessly transitioned on its own to the track
    /// previously queued via [`Renderer::preload_next`], so `PlaybackManager` should
    /// advance queue/metadata state in place without re-sending `load_and_play`.
    pub gapless_advanced: bool,
    /// Optional clock sample bracketed strictly around the underlying position query
    /// inside [`Renderer::poll_state`] (for example OpenHome `OH_TIME:Time`, UPnP
    /// `GetPositionInfo`, MPD `status`, SlimProto `STAT` arrival, or local DAC delay).
    /// When `None`, callers derive a sample from `status`, `position_ms`, and outer poll timing.
    pub clock_sample: Option<RendererClockSample>,
    /// True when the renderer could not obtain a valid position reading during this poll
    /// (for example a transient `OH_TIME:Time` or `GetPositionInfo` timeout while playing),
    /// preventing callers from feeding a synthetic `0 ms` into the acoustic clock estimator.
    pub position_unavailable: bool,
}

/// Nominal click-free micro-phase slew rate (ms of phase shift per second of audio)
/// achieved by dropping or duplicating one zero-crossing frame every 833 source frames
/// (~1,200 ppm, invariant across sample rates).
pub const PHASE_NUDGE_SLEW_RATE_MS_PER_SEC: f64 = 1.2;

/// Timestamped acoustic playback clock sample returned by [`Renderer::poll_clock`].
#[derive(Debug, Clone)]
pub struct RendererClockSample {
    pub status: PlaybackStatus,
    /// Raw playback position reported by the renderer (milliseconds).
    pub position_ms: u64,
    /// Output buffer/pipeline delay (milliseconds) between `position_ms` and acoustic output.
    pub output_buffer_delay_ms: u32,
    /// Server monotonic instant at which `position_ms` was valid.
    pub sampled_at: std::time::Instant,
    /// Round-trip latency of the clock probe in milliseconds (`0` for local DACs).
    pub rtt_ms: u32,
}

impl RendererClockSample {
    /// True acoustic playback position (milliseconds) emerging from the speakers at `sampled_at`.
    pub fn acoustic_position_ms(&self) -> u64 {
        self.position_ms
            .saturating_sub(self.output_buffer_delay_ms as u64)
    }
}

/// Hardware-synchronized multi-room grouping domain supported by a [`Renderer`].
///
/// Multi-room zone groups are permitted only when every member advertises the exact same
/// [`SyncGroupDomain`]. Protocols without native hardware clock locking (OpenHome, UPnP/DLNA,
/// MPD Direct, SlimProto, AirPlay 1, Google Cast) return `None` and cannot be grouped.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SyncGroupDomain {
    /// Resonance Audio Synchronization Protocol (local hardware DACs, desktop client
    /// embedded bridges, standalone `resonance-bridge`, and the Volumio 4 plugin).
    Rasp,
    /// Native ecosystem hardware grouping coordinated by a renderer protocol plugin
    /// (for example Sonos `x-rincon:` hardware coordinator/follower bonding).
    NativeEcosystem {
        /// Stable protocol/plugin domain identifier (e.g. `"org.resonance.renderer.sonos"`).
        domain_id: String,
        /// Human-readable label shown in Signal Path and diagnostics (e.g. `"Sonos"`).
        display_name: String,
    },
}

impl SyncGroupDomain {
    pub fn display_name(&self) -> &str {
        match self {
            Self::Rasp => "RASP",
            Self::NativeEcosystem { display_name, .. } => display_name.as_str(),
        }
    }
}

/// Unified asynchronous abstraction implemented by local hardware DACs (ALSA, CoreAudio, WASAPI),
/// Resonance Bridge, UPnP/DLNA, OpenHome, SlimProto, MPD, and WASM renderer protocol plugins.
#[async_trait]
pub trait Renderer: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn kind(&self) -> RendererKind;
    fn capabilities(&self) -> DeviceCapabilities;

    /// Load and start playing `stream` strictly respecting `policy`.
    /// Returns the verified `SignalPath` on success, or `Err(ResonanceError::BitPerfectBlocked)`
    /// if the device cannot play the track bit-perfectly.
    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath>;

    /// Phase 1 of optional split prepare/trigger playback (unused by RASP / native-bonded groups).
    async fn prepare(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        // Default fallback for renderers without split prepare/trigger support.
        self.load_and_play(stream, policy).await
    }

    /// Phase 2 of optional split prepare/trigger playback (unused by RASP / native-bonded groups).
    async fn trigger_prepared_at(&self, start_at: std::time::Instant) -> Result<()> {
        sleep_until_precise(start_at).await;
        Ok(())
    }

    /// Resume a paused stream at the exact monotonic `start_at` instant.
    async fn resume_at(&self, start_at: std::time::Instant) -> Result<()> {
        sleep_until_precise(start_at).await;
        self.resume().await
    }

    /// True if this renderer executes `trigger_prepared_at` directly on a dedicated audio
    /// thread with sub-millisecond hardware release precision.
    fn supports_sub_ms_scheduled_start(&self) -> bool {
        false
    }

    /// Resolution in milliseconds of `poll_state().position_ms` (e.g. `1` for local DACs,
    /// Bridge, and SlimProto; `20` as overridden by `MpdRenderer` for decoded chunk steps;
    /// `1000` for integer-second OpenHome/UPnP renderers).
    fn position_resolution_ms(&self) -> u32 {
        match self.kind() {
            RendererKind::LocalAlsa
            | RendererKind::LocalCoreAudio
            | RendererKind::LocalWasapi
            | RendererKind::ResonanceBridge
            | RendererKind::Mpd
            | RendererKind::SlimProto => 1,
            RendererKind::OpenHome | RendererKind::UpnpAv | RendererKind::Plugin => 1_000,
        }
    }

    /// Resolution in milliseconds of `seek(position_ms)` (e.g. `1` for local DACs,
    /// Bridge, MPD, and SlimProto; `1000` for whole-second OpenHome/UPnP renderers).
    fn seek_resolution_ms(&self) -> u32 {
        match self.kind() {
            RendererKind::LocalAlsa
            | RendererKind::LocalCoreAudio
            | RendererKind::LocalWasapi
            | RendererKind::ResonanceBridge
            | RendererKind::Mpd
            | RendererKind::SlimProto => 1,
            RendererKind::OpenHome | RendererKind::UpnpAv | RendererKind::Plugin => 1_000,
        }
    }

    /// Known fixed receiver/buffer startup latency in milliseconds reported by the renderer protocol
    /// (e.g. AirPlay 1 RAOP `Audio-Latency`, ~2,000 ms).
    fn output_latency_ms(&self) -> u32 {
        0
    }

    /// Static pipeline lead (milliseconds) by which `poll_state().position_ms` leads actual
    /// acoustic output at the speaker cone (for example, MPD 0.21+'s ~900 ms combined ALSA
    /// kernel buffer + output ring buffer when `elapsed` tracks chunks handed to the output
    /// plugin rather than drained DAC samples). Renderers that already subtract live hardware
    /// delay in `poll_state`/`poll_clock` return `0`.
    fn position_reporting_lead_ms(&self) -> u32 {
        0
    }

    /// Optionally preload the next track for hardware gapless transitions (UPnP `SetNextAVTransportURI` / OpenHome).
    async fn preload_next(
        &self,
        _stream: &PlayableStream,
        _policy: &BitPerfectPolicy,
    ) -> Result<()> {
        Ok(())
    }

    async fn pause(&self) -> Result<()>;
    async fn resume(&self) -> Result<()>;
    async fn stop(&self) -> Result<()>;
    async fn seek(&self, position_ms: u64) -> Result<()>;

    /// Set hardware/renderer volume (0..=100). Returns error if device only supports fixed output.
    async fn set_volume(&self, volume: u8) -> Result<()>;
    async fn set_mute(&self, muted: bool) -> Result<()>;

    /// Query current transport position and state from the device.
    async fn poll_state(&self) -> Result<RendererTransportSnapshot>;

    /// Lightweight clock-only poll reporting acoustic buffer delay and sample timestamp.
    async fn poll_clock(&self) -> Result<RendererClockSample> {
        let t0 = std::time::Instant::now();
        let snap = self.poll_state().await?;
        if let Some(sample) = snap.clock_sample {
            return Ok(sample);
        }
        let elapsed = t0.elapsed();
        let rtt_ms = elapsed.as_millis().min(5_000) as u32;
        Ok(RendererClockSample {
            status: snap.status,
            position_ms: snap.position_ms,
            output_buffer_delay_ms: self.position_reporting_lead_ms(),
            sampled_at: t0 + elapsed / 2,
            rtt_ms,
        })
    }

    /// Refresh shared clock discipline on endpoints that maintain a separate network clock.
    async fn sync_clock(&self) -> Result<()> {
        Ok(())
    }

    /// Apply a click-free micro-phase adjustment in milliseconds (+ advances playout, - delays).
    /// Returns `Ok(true)` if handled natively by the renderer, or `Ok(false)` if unsupported.
    async fn adjust_phase_ms(&self, _delta_ms: f64) -> Result<bool> {
        Ok(false)
    }

    /// Expected slew rate (ms of phase shift per second of playback) for [`Self::adjust_phase_ms`].
    fn phase_nudge_slew_rate_ms_per_sec(&self) -> Option<f64> {
        None
    }

    /// Read-only real-time stereo VU / spectrum snapshot (when supported by a local PCM tap).
    fn meter_snapshot(&self) -> resonance_core::AudioMeterSnapshot {
        resonance_core::AudioMeterSnapshot::default()
    }

    /// Optional live SignalPath snapshot when the renderer updates its signal path dynamically
    /// (for example when DSP plugins or Bit-Perfect Mode are toggled during active playback).
    fn current_signal_path(&self) -> Option<SignalPath> {
        None
    }

    /// Optional RASP (Resonance Audio Synchronization Protocol) network endpoint descriptor
    /// for remote `resonance-bridge` DACs supporting binary UDP clock sync and TCP streaming.
    fn rasp_remote_descriptor(&self) -> Option<crate::rasp::RaspRemoteDescriptor> {
        None
    }

    /// Optional direct local hardware DAC path (`hw:X,Y`, CoreAudio, WASAPI) when this
    /// renderer can participate directly in an in-process RASP synchronized clock domain.
    fn rasp_local_hardware_path(&self) -> Option<String> {
        None
    }

    /// Hardware-synchronized multi-room grouping domain supported by this renderer, or `None`
    /// if this protocol does not support hardware-locked multi-room sync.
    fn sync_group_domain(&self) -> Option<SyncGroupDomain> {
        if self.rasp_local_hardware_path().is_some() || self.rasp_remote_descriptor().is_some() {
            Some(SyncGroupDomain::Rasp)
        } else {
            None
        }
    }

    /// Protocol-native member identifier passed to [`Self::join_native_group`] when bonding
    /// speakers inside a [`SyncGroupDomain::NativeEcosystem`] group (for example Sonos UDN
    /// `uuid:RINCON_...`).
    fn native_group_member_id(&self) -> Option<String> {
        None
    }

    /// Bond this endpoint in hardware as a follower of `coordinator_member_id`
    /// (for example Sonos `AVTransport:1::SetAVTransportURI("x-rincon:<RINCON>")`).
    async fn join_native_group(&self, _coordinator_member_id: &str) -> Result<()> {
        Err(ResonanceError::InvalidArgument(format!(
            "renderer '{}' does not support native hardware group bonding",
            self.name()
        )))
    }

    /// Release this endpoint back to standalone coordinator ownership
    /// (for example Sonos `AVTransport:1::BecomeCoordinatorOfStandaloneGroup`).
    async fn leave_native_group(&self) -> Result<()> {
        Ok(())
    }
}

/// Async precision wait until monotonic `target` instant (coarse sleep until 2 ms prior,
/// followed by tight yield/spin for sub-millisecond release jitter).
pub async fn sleep_until_precise(target: std::time::Instant) {
    let spin_margin = std::time::Duration::from_millis(2);
    loop {
        let now = std::time::Instant::now();
        if now >= target {
            break;
        }
        let remaining = target.duration_since(now);
        if remaining > spin_margin {
            tokio::time::sleep(remaining - spin_margin).await;
        } else {
            while std::time::Instant::now() < target {
                std::hint::spin_loop();
            }
            break;
        }
    }
}

/// Extensible plugin trait for protocol discovery & renderer construction.
#[async_trait]
pub trait ProtocolPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    async fn discover(&self) -> Result<Vec<DiscoveredDevice>>;
}

/// Evaluate whether `track` can be streamed bit-perfectly to a network renderer with `caps`.
///
/// Guarantees:
/// - never resamples: rejects if `track.sample_rate` is unsupported by renderer.
/// - never truncates bit depth: rejects if `track.bit_depth` exceeds renderer's native bit depth.
/// - Prefers raw unmodified byte-exact file pass-through (`OriginalPassThrough`).
/// - Falls back only to bit-exact uncompressed WAV/LPCM at identical rate & bit depth when
///   `policy.allow_lossless_container_unpack` is true and the renderer supports WAV.
pub fn decide_bit_perfect_stream(
    stream: &PlayableStream,
    caps: &DeviceCapabilities,
    policy: &BitPerfectPolicy,
    renderer_name: &str,
    protocol_label: &str,
) -> Result<(StreamTransportPlan, SignalPath)> {
    let track = &stream.track;
    let source_spec = AudioFormatSpec {
        codec: track.codec,
        sample_rate: track.sample_rate,
        bit_depth: track.bit_depth,
        channels: track.channels,
    };

    if track.codec == AudioCodec::Unknown {
        return Err(ResonanceError::BitPerfectBlocked(
            "source audio codec is unknown — refusing unverified playback".into(),
        ));
    }
    if track.sample_rate == 0 || track.bit_depth == 0 || track.channels == 0 {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "source track has incomplete audio format metadata ({} Hz / {}-bit / {} ch)",
            track.sample_rate, track.bit_depth, track.channels
        )));
    }
    if policy.require_hardware_exclusive && !caps.exclusive_hardware_path {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "renderer '{renderer_name}' routes through a shared mixer (non-exclusive output)"
        )));
    }

    if !caps.supports_sample_rate(track.sample_rate) {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "renderer '{renderer_name}' does not natively support {} Hz (max {:?} Hz) — refusing resampling to guarantee bit-perfect playback",
            track.sample_rate, caps.max_sample_rate
        )));
    }

    if !caps.supports_bit_depth(track.bit_depth) {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "renderer '{renderer_name}' does not natively support {}-bit audio (max {:?}-bit) — refusing bit-depth truncation",
            track.bit_depth, caps.max_bit_depth
        )));
    }

    let is_dsp_stream = stream.raw_stream_url.contains("/dsp.wav")
        || stream.lossless_wav_url.contains("/dsp.wav");

    if caps.supports_codec(track.codec) {
        let plan = StreamTransportPlan::OriginalPassThrough {
            url: stream.raw_stream_url.clone(),
            codec: track.codec,
            mime_type: track.codec.mime_type(),
        };
        let is_lossless = source_spec.is_lossless();
        let stage_status = if is_dsp_stream {
            SignalStageStatus::Enhanced
        } else if is_lossless {
            SignalStageStatus::BitPerfect
        } else {
            SignalStageStatus::NonBitPerfect
        };
        let verdict = if is_dsp_stream {
            BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: vec!["Server DSP".into()],
            }
        } else if is_lossless {
            BitPerfectVerdict::VerifiedBitPerfect
        } else {
            BitPerfectVerdict::NonBitPerfect {
                reason: format!("Lossy source codec ({})", track.codec.display_name()),
            }
        };
        let mut path = SignalPath {
            verdict,
            source_format: source_spec.clone(),
            output_format: source_spec.clone(),
            exclusive_mode: caps.exclusive_hardware_path,
            software_volume_bypassed: !is_dsp_stream && policy.forbid_software_volume,
            hardware_clock_rate_hz: track.sample_rate,
            stages: vec![
                SignalPathStage {
                    name: "Source File".into(),
                    detail: if is_lossless {
                        format!("{} ({})", source_spec.display_badge(), track.title)
                    } else {
                        format!("{} ({}, lossy)", source_spec.display_badge(), track.title)
                    },
                    status: if is_lossless {
                        SignalStageStatus::BitPerfect
                    } else {
                        SignalStageStatus::NonBitPerfect
                    },
                },
                SignalPathStage {
                    name: if is_dsp_stream {
                        "HTTP Processed PCM Stream".into()
                    } else {
                        "HTTP Byte-Exact Pass-Through".into()
                    },
                    detail: if is_dsp_stream {
                        format!(
                            "Server-side DSP processed {} stream served over LAN (not bit-perfect)",
                            track.codec.display_name()
                        )
                    } else {
                        format!(
                            "Original unmodified {} bytes served over LAN (zero transcoding, zero DSP)",
                            track.codec.display_name()
                        )
                    },
                    status: stage_status,
                },
                SignalPathStage {
                    name: format!("{protocol_label} Network Renderer"),
                    detail: format!(
                        "{renderer_name} — native {} @ {} Hz",
                        track.codec.display_name(),
                        track.sample_rate
                    ),
                    status: if caps.exclusive_hardware_path {
                        SignalStageStatus::HardwareExclusive
                    } else {
                        SignalStageStatus::NonBitPerfect
                    },
                },
            ],
            dsp_telemetry: None,
        };
        path.enforce_bit_perfect_invariants();
        return Ok((plan, path));
    }

    // Lossless PCM container unpack only (never DSD, which cannot be unpacked as linear PCM WAV)
    if policy.allow_lossless_container_unpack
        && track.codec.is_lossless()
        && track.codec != AudioCodec::Dsd
        && caps.supports_codec(AudioCodec::Wav)
    {
        let output_spec = AudioFormatSpec {
            codec: AudioCodec::Wav,
            sample_rate: track.sample_rate,
            bit_depth: track.bit_depth,
            channels: track.channels,
        };
        let plan = StreamTransportPlan::BitExactLosslessWavUnpack {
            url: stream.lossless_wav_url.clone(),
            sample_rate: track.sample_rate,
            bit_depth: track.bit_depth,
            channels: track.channels,
        };
        let mut path = SignalPath {
            verdict: BitPerfectVerdict::VerifiedBitPerfectUnpacked,
            source_format: source_spec.clone(),
            output_format: output_spec.clone(),
            exclusive_mode: caps.exclusive_hardware_path,
            software_volume_bypassed: policy.forbid_software_volume,
            hardware_clock_rate_hz: track.sample_rate,
            stages: vec![
                SignalPathStage {
                    name: "Source File".into(),
                    detail: format!("{} ({})", source_spec.display_badge(), track.title),
                    status: SignalStageStatus::BitPerfect,
                },
                SignalPathStage {
                    name: "Bit-Exact Lossless Container Unpack".into(),
                    detail: format!(
                        "{} -> Uncompressed Linear PCM WAV ({}-bit / {} Hz, sample-for-sample identical, zero resampling)",
                        track.codec.display_name(),
                        track.bit_depth,
                        track.sample_rate
                    ),
                    status: SignalStageStatus::BitPerfect,
                },
                SignalPathStage {
                    name: format!("{protocol_label} Network Renderer"),
                    detail: format!(
                        "{renderer_name} — native WAV PCM @ {} Hz",
                        track.sample_rate
                    ),
                    status: if caps.exclusive_hardware_path {
                        SignalStageStatus::HardwareExclusive
                    } else {
                        SignalStageStatus::NonBitPerfect
                    },
                },
            ],
            dsp_telemetry: None,
        };
        path.enforce_bit_perfect_invariants();
        return Ok((plan, path));
    }

    Err(ResonanceError::BitPerfectBlocked(format!(
        "renderer '{renderer_name}' does not support {} (supported: {:?}) and bit-exact lossless fallback is unavailable",
        track.codec.display_name(),
        caps.supported_codecs
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(codec: AudioCodec, sample_rate: u32, bit_depth: u8) -> Track {
        Track {
            id: "t1".into(),
            album_id: None,
            album_title: Some("Test Album".into()),
            artist_id: None,
            artist_name: Some("Test Artist".into()),
            title: "Test Track".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 180_000,
            composer: None,
            genre: None,
            year: Some(2024),
            codec,
            sample_rate,
            bit_depth,
            channels: 2,
            file_path: "/music/test.flac".into(),
            file_size_bytes: 50_000_000,
            artwork_id: None,
            created_at: 0,
        }
    }

    #[test]
    fn test_bit_perfect_decision_blocks_resampling_and_truncation() {
        let caps = DeviceCapabilities {
            supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
            native_sample_rates: vec![44_100, 48_000, 88_200, 96_000],
            native_bit_depths: vec![16, 24],
            max_sample_rate: Some(96_000),
            max_bit_depth: Some(24),
            ..Default::default()
        };
        let policy = BitPerfectPolicy::default();

        let stream_192 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 192_000, 24),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1.flac".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        assert!(matches!(
            decide_bit_perfect_stream(&stream_192, &caps, &policy, "DAC", "UPnP"),
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        let stream_96 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 96_000, 24),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1.flac".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        let (plan, path) =
            decide_bit_perfect_stream(&stream_96, &caps, &policy, "Eversolo", "UPnP").unwrap();
        assert!(matches!(plan, StreamTransportPlan::OriginalPassThrough { .. }));
        assert_eq!(path.verdict, BitPerfectVerdict::VerifiedBitPerfect);

        let stream_alac = PlayableStream {
            track: sample_track(AudioCodec::Alac, 96_000, 24),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1.m4a".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        let (plan2, path2) =
            decide_bit_perfect_stream(&stream_alac, &caps, &policy, "Volumio", "OpenHome").unwrap();
        assert!(matches!(
            plan2,
            StreamTransportPlan::BitExactLosslessWavUnpack {
                sample_rate: 96_000,
                bit_depth: 24,
                channels: 2,
                ..
            }
        ));
        assert_eq!(path2.verdict, BitPerfectVerdict::VerifiedBitPerfectUnpacked);
    }

    #[test]
    fn test_bit_perfect_decision_lossy_dsd_and_non_exclusive_guards() {
        let caps = DeviceCapabilities {
            supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav, AudioCodec::Mp3],
            native_sample_rates: vec![44_100, 48_000, 96_000],
            native_bit_depths: vec![16, 24],
            max_sample_rate: Some(96_000),
            max_bit_depth: Some(24),
            ..Default::default()
        };
        let policy = BitPerfectPolicy::default();

        // Lossy MP3 pass-through must never report VerifiedBitPerfect
        let mp3_stream = PlayableStream {
            track: sample_track(AudioCodec::Mp3, 44_100, 16),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1.mp3".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        let (_, mp3_path) =
            decide_bit_perfect_stream(&mp3_stream, &caps, &policy, "Streamer", "UPnP").unwrap();
        assert!(mp3_path.verdict.is_non_bit_perfect());

        // DSD must never fall back to /lossless.wav unpack
        let dsd_stream = PlayableStream {
            track: sample_track(AudioCodec::Dsd, 44_100, 16),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1.dsf".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        assert!(matches!(
            decide_bit_perfect_stream(&dsd_stream, &caps, &policy, "Streamer", "UPnP"),
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // Non-exclusive renderer is blocked in strict mode, NonBitPerfect when relaxed
        let mut shared_caps = caps.clone();
        shared_caps.exclusive_hardware_path = false;
        let flac_stream = PlayableStream {
            track: sample_track(AudioCodec::Flac, 44_100, 16),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1.flac".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        assert!(matches!(
            decide_bit_perfect_stream(&flac_stream, &shared_caps, &policy, "Shared", "UPnP"),
            Err(ResonanceError::BitPerfectBlocked(_))
        ));
        let relaxed = BitPerfectPolicy {
            require_hardware_exclusive: false,
            ..BitPerfectPolicy::default()
        };
        let (_, shared_path) =
            decide_bit_perfect_stream(&flac_stream, &shared_caps, &relaxed, "Shared", "UPnP")
                .unwrap();
        assert!(!shared_path.exclusive_mode);
        assert!(shared_path.verdict.is_non_bit_perfect());

        // Unknown codec or zero sample rate must be blocked
        let bad_stream = PlayableStream {
            track: sample_track(AudioCodec::Unknown, 44_100, 16),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1.bin".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        assert!(matches!(
            decide_bit_perfect_stream(&bad_stream, &caps, &policy, "DAC", "UPnP"),
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // Server-processed /dsp.wav streams must never claim VerifiedBitPerfect
        let dsp_stream = PlayableStream {
            track: sample_track(AudioCodec::Wav, 44_100, 16),
            raw_stream_url: "http://192.168.1.5:8765/stream/track/t1/dsp.wav?zone_id=z1".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/t1/dsp.wav?zone_id=z1".into(),
            artwork_url: None,
        };
        let (_, dsp_path) =
            decide_bit_perfect_stream(&dsp_stream, &caps, &policy, "OpenHome DAC", "OpenHome")
                .unwrap();
        assert!(dsp_path.verdict.is_enhanced());
        assert!(!dsp_path.verdict.is_bit_perfect());
    }
}
