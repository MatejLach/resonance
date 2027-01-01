//! MPD (Music Player Daemon) Direct TCP protocol controller & `Renderer` implementation.
//!
//! Supported natively by **Volumio**, **Moode**, **DietPi**, **Archphile**, **GentooPlayer**,
//! and DIY Raspberry Pi / Linux audiophile streamers running MPD directly against ALSA `hw:X,Y`.
//!
//! Guarantees strict bit-perfect playback:
//! - Feeds Resonance's unmodified HTTP stream URLs directly to MPD (`addid "<url>"` + `playid`).
//! - Probes MPD's native `decoders` list for lossless FLAC/ALAC/WAV/AIFF/DSD support up to
//!   **32-bit / 768 kHz**, with native gapless transitions via `preload_next` (`addid`).

use async_trait::async_trait;
use resonance_core::{
    AudioCodec, BitPerfectPolicy, DeviceCapabilities, DeviceStatus, DiscoveredDevice,
    PlaybackStatus, RendererKind, ResonanceError, Result, SignalPath,
};
use resonance_protocol::{
    PlayableStream, Renderer, RendererTransportSnapshot, StreamTransportPlan,
    decide_bit_perfect_stream, sleep_until_precise,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::mdns::{MdnsServiceRecord, discover_mdns_services};

pub const DEFAULT_MPD_PORT: u16 = 6600;

/// Effective resolution (ms) of MPD's `status` `elapsed` field.
///
/// MPD advances `elapsed` once per decoded music chunk handed to its outputs, which is roughly
/// 23 ms at 44.1 kHz / 16-bit stereo and only a few ms at high sample rates.
pub const MPD_ELAPSED_RESOLUTION_MS: u32 = 20;

/// Pipeline lead (ms) for MPD >= 0.21 using its non-blocking ALSA output plugin.
///
/// `MultipleOutputs::CheckPipe()` advances `elapsed_time` as soon as a chunk is pushed into
/// `AlsaOutput::Play()`. Downstream sit BOTH `AlsaOutput::ring_buffer` (`4 * period_size`,
/// ~485–500 ms at default `buffer_time = 500_000 us` / `period_time = 125_000 us`) AND the
/// ALSA kernel DMA buffer (`375–500 ms`, mean ~437.5 ms), plus DAC FIFO (~15–25 ms).
pub const MPD_MODERN_ALSA_LEAD_MS: u32 = 900;

/// Pipeline lead (ms) for legacy MPD < 0.21 (blocking ALSA without `AlsaOutput::ring_buffer`).
pub const MPD_LEGACY_ALSA_LEAD_MS: u32 = 500;

/// Estimate MPD `status` `elapsed` pipeline lead (ms) from its protocol version and enabled
/// audio output plugin(s).
pub fn mpd_lead_ms_for_endpoint(version_or_model: Option<&str>, protocol_info: &[String]) -> u32 {
    let mut saw_output = false;
    let mut has_alsa = false;
    let mut non_alsa_lead: Option<u32> = None;
    for entry in protocol_info {
        let low = entry.to_ascii_lowercase();
        let Some(plugin) = low.strip_prefix("mpd-output:") else {
            continue;
        };
        saw_output = true;
        match plugin {
            "alsa" => has_alsa = true,
            "pipewire" => non_alsa_lead = Some(non_alsa_lead.unwrap_or(0).max(200)),
            "pulse" | "coreaudio" | "wasapi" => {
                non_alsa_lead = Some(non_alsa_lead.unwrap_or(0).max(250));
            }
            "oss" | "jack" => non_alsa_lead = Some(non_alsa_lead.unwrap_or(0).max(300)),
            "null" => non_alsa_lead = Some(non_alsa_lead.unwrap_or(0)),
            _ => {}
        }
    }
    if saw_output
        && !has_alsa
        && let Some(lead) = non_alsa_lead
    {
        return lead;
    }

    if let Some(raw) = version_or_model {
        let trimmed = raw
            .trim()
            .strip_prefix("MPD ")
            .or_else(|| raw.trim().strip_prefix("mpd "))
            .unwrap_or(raw.trim());
        let mut parts = trimmed.split('.');
        if let (Some(maj_s), Some(min_s)) = (parts.next(), parts.next())
            && let (Ok(maj), Ok(min)) = (maj_s.parse::<u32>(), min_s.parse::<u32>())
            && maj == 0
            && min < 21
        {
            return MPD_LEGACY_ALSA_LEAD_MS;
        }
    }
    MPD_MODERN_ALSA_LEAD_MS
}

/// True when an MPD queue entry `file` refers to the same HTTP stream as `uri`.
///
/// Matches exactly, or by identical path and query when the host spelling differs (for example
/// a hostname versus an IP literal rewritten by an intermediate UPnP/OpenHome bridge).
pub fn mpd_stream_uris_match(file: &str, uri: &str) -> bool {
    if file == uri {
        return true;
    }
    match (url::Url::parse(file), url::Url::parse(uri)) {
        (Ok(a), Ok(b)) => {
            matches!(a.scheme(), "http" | "https")
                && a.scheme() == b.scheme()
                && a.path() == b.path()
                && a.query() == b.query()
                && a.path().len() > 1
        }
        _ => false,
    }
}

/// Escape an MPD command argument inside double quotes (`\` and `"` escaped; control/newlines stripped).
pub fn quote_mpd_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        if matches!(ch, '\r' | '\n' | '\0') {
            continue;
        }
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

const MAX_MPD_LINE_BYTES: u64 = 64 * 1024;
const MAX_MPD_RESPONSE_LINES: usize = 16_384;

/// Low-level async MPD TCP connection speaking the line-oriented MPD protocol.
struct MpdConn {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
    version: String,
}

impl MpdConn {
    async fn read_bounded_line(&mut self, timeout: Duration, label: &str) -> Result<Option<String>> {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let n = tokio::time::timeout(
            timeout,
            (&mut self.reader).take(MAX_MPD_LINE_BYTES + 1).read_until(b'\n', &mut buf),
        )
        .await
        .map_err(|_| ResonanceError::Network(format!("MPD timeout on {label}")))?
        .map_err(|e| ResonanceError::Network(format!("MPD read failed on {label}: {e}")))?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() as u64 > MAX_MPD_LINE_BYTES {
            return Err(ResonanceError::Protocol {
                protocol: "MPD".into(),
                message: format!("MPD response line exceeded {MAX_MPD_LINE_BYTES} bytes"),
            });
        }
        Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
    }

    async fn connect(host: &str, port: u16, password: Option<&str>) -> Result<Self> {
        let addr = format!("{host}:{port}");
        let tcp = tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(&addr))
            .await
            .map_err(|_| ResonanceError::Network(format!("MPD connect timeout to {addr}")))?
            .map_err(|e| ResonanceError::Network(format!("MPD connect failed to {addr}: {e}")))?;
        let _ = tcp.set_nodelay(true);
        let (r, w) = tcp.into_split();
        let mut conn = Self {
            reader: BufReader::new(r),
            writer: w,
            version: String::new(),
        };

        let greeting = conn
            .read_bounded_line(Duration::from_secs(4), "greeting")
            .await?
            .ok_or_else(|| ResonanceError::Network("MPD closed connection during greeting".into()))?;

        let trimmed = greeting.trim();
        let Some(ver) = trimmed.strip_prefix("OK MPD ") else {
            return Err(ResonanceError::Protocol {
                protocol: "MPD".into(),
                message: format!("unexpected MPD greeting: {trimmed}"),
            });
        };
        conn.version = ver.to_string();

        if let Some(pw) = password
            && !pw.is_empty()
        {
            conn.command(&format!("password {}", quote_mpd_arg(pw)))
                .await?;
        }

        Ok(conn)
    }

    async fn command(&mut self, cmd: &str) -> Result<Vec<(String, String)>> {
        let mut line_out = String::with_capacity(cmd.len() + 1);
        line_out.push_str(cmd);
        line_out.push('\n');

        self.writer
            .write_all(line_out.as_bytes())
            .await
            .map_err(|e| ResonanceError::Network(format!("MPD write failed: {e}")))?;
        self.writer
            .flush()
            .await
            .map_err(|e| ResonanceError::Network(format!("MPD flush failed: {e}")))?;

        let mut pairs = Vec::new();
        for _ in 0..MAX_MPD_RESPONSE_LINES {
            let Some(line) = self
                .read_bounded_line(Duration::from_secs(5), cmd)
                .await?
            else {
                return Err(ResonanceError::Network("MPD closed connection".into()));
            };
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed == "OK" {
                return Ok(pairs);
            }
            if let Some(err_msg) = trimmed.strip_prefix("ACK ") {
                return Err(ResonanceError::Protocol {
                    protocol: "MPD".into(),
                    message: err_msg.to_string(),
                });
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                pairs.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        Err(ResonanceError::Protocol {
            protocol: "MPD".into(),
            message: format!("MPD response for '{cmd}' exceeded {MAX_MPD_RESPONSE_LINES} lines"),
        })
    }
}

/// MPD Direct lossless network renderer.
pub struct MpdRenderer {
    device: DiscoveredDevice,
    host: String,
    port: u16,
    password: Option<String>,
    conn: Mutex<Option<MpdConn>>,
    prepared_song_id: Mutex<Option<String>>,
    current_song_id: Mutex<Option<String>>,
    preloaded_song_id: Mutex<Option<String>>,
    preloaded_base_signal_path: Mutex<Option<SignalPath>>,
    last_status: Mutex<PlaybackStatus>,
    base_signal_path: Mutex<Option<SignalPath>>,
    current_path: std::sync::RwLock<Option<SignalPath>>,
    pre_mute_volume: Mutex<u8>,
    position_lead_ms: std::sync::atomic::AtomicU32,
}

/// Parsed MPD `status` `audio:` field (`<sample_rate>:<bits>:<channels>`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MpdAudioFormat {
    sample_rate: u32,
    bits: Option<u8>,
    is_float: bool,
    channels: u8,
}

fn parse_mpd_audio_line(raw: &str) -> Option<MpdAudioFormat> {
    let mut parts = raw.trim().split(':');
    let sr: u32 = parts.next()?.parse().ok()?;
    let bits_str = parts.next()?;
    let ch: u8 = parts.next()?.parse().ok()?;
    let is_float = bits_str.eq_ignore_ascii_case("f");
    let bits = if is_float || bits_str.to_ascii_lowercase().starts_with("dsd") {
        None
    } else {
        bits_str.parse::<u8>().ok()
    };
    Some(MpdAudioFormat {
        sample_rate: sr,
        bits,
        is_float,
        channels: ch,
    })
}

fn apply_mpd_runtime_checks(
    base: &SignalPath,
    volume: Option<u8>,
    audio: Option<&MpdAudioFormat>,
) -> SignalPath {
    let mut path = base.clone();

    if let Some(v) = volume
        && v < 100
    {
        path.software_volume_bypassed = false;
        path.stages.push(resonance_core::SignalPathStage {
            name: "MPD Mixer Volume".into(),
            detail: format!("MPD volume attenuated to {v}% (non-unity mixer)"),
            status: resonance_core::SignalStageStatus::NonBitPerfect,
        });
    }

    if let Some(a) = audio {
        let rate_mismatch = a.sample_rate > 0 && a.sample_rate != path.source_format.sample_rate;
        let depth_narrowed = a
            .bits
            .is_some_and(|b| b > 0 && b < path.source_format.bit_depth);
        let channel_mismatch = a.channels > 0 && a.channels != path.source_format.channels;

        if a.sample_rate > 0 {
            path.output_format.sample_rate = a.sample_rate;
            path.hardware_clock_rate_hz = a.sample_rate;
        }
        if let Some(b) = a.bits.filter(|&b| b > 0) {
            path.output_format.bit_depth = b;
        }
        if a.channels > 0 {
            path.output_format.channels = a.channels;
        }

        if a.is_float || rate_mismatch || depth_narrowed || channel_mismatch {
            let detail = if a.is_float {
                format!(
                    "MPD output converted stream to floating-point ({} Hz / {} ch)",
                    a.sample_rate, a.channels
                )
            } else {
                format!(
                    "MPD output format ({} Hz / {}-bit / {} ch) differs from source ({} Hz / {}-bit / {} ch)",
                    a.sample_rate,
                    a.bits.unwrap_or(path.output_format.bit_depth),
                    a.channels,
                    path.source_format.sample_rate,
                    path.source_format.bit_depth,
                    path.source_format.channels,
                )
            };
            path.stages.push(resonance_core::SignalPathStage {
                name: "MPD Audio Output".into(),
                detail,
                status: resonance_core::SignalStageStatus::NonBitPerfect,
            });
        }
    }

    path.enforce_bit_perfect_invariants();
    path
}

impl MpdRenderer {
    pub fn new(
        device: DiscoveredDevice,
        host: String,
        port: u16,
        password: Option<String>,
    ) -> Self {
        let initial_lead_ms =
            mpd_lead_ms_for_endpoint(device.model.as_deref(), &device.capabilities.protocol_info);
        Self {
            device,
            host,
            port,
            password,
            conn: Mutex::new(None),
            prepared_song_id: Mutex::new(None),
            current_song_id: Mutex::new(None),
            preloaded_song_id: Mutex::new(None),
            preloaded_base_signal_path: Mutex::new(None),
            last_status: Mutex::new(PlaybackStatus::Stopped),
            base_signal_path: Mutex::new(None),
            current_path: std::sync::RwLock::new(None),
            pre_mute_volume: Mutex::new(100),
            position_lead_ms: std::sync::atomic::AtomicU32::new(initial_lead_ms),
        }
    }

    async fn exec(&self, cmd: &str) -> Result<Vec<(String, String)>> {
        self.exec_timed(cmd).await.map(|(pairs, _, _)| pairs)
    }

    async fn exec_timed(&self, cmd: &str) -> Result<(Vec<(String, String)>, Instant, Duration)> {
        let mut guard = self.conn.lock().await;
        if guard.is_none() {
            let conn = MpdConn::connect(&self.host, self.port, self.password.as_deref()).await?;
            let refined_lead = mpd_lead_ms_for_endpoint(
                Some(&conn.version),
                &self.device.capabilities.protocol_info,
            );
            self.position_lead_ms
                .store(refined_lead, std::sync::atomic::Ordering::Relaxed);
            *guard = Some(conn);
        }
        let t0 = Instant::now();
        let res = guard.as_mut().unwrap().command(cmd).await;
        match res {
            Ok(pairs) => Ok((pairs, t0, t0.elapsed())),
            Err(ResonanceError::Network(_)) => {
                let conn = MpdConn::connect(&self.host, self.port, self.password.as_deref()).await?;
                let refined_lead = mpd_lead_ms_for_endpoint(
                    Some(&conn.version),
                    &self.device.capabilities.protocol_info,
                );
                self.position_lead_ms
                    .store(refined_lead, std::sync::atomic::Ordering::Relaxed);
                *guard = Some(conn);
                let retry_t0 = Instant::now();
                let pairs = guard.as_mut().unwrap().command(cmd).await?;
                Ok((pairs, retry_t0, retry_t0.elapsed()))
            }
            Err(e) => Err(e),
        }
    }

    /// Best-effort disable of MPD's internal ReplayGain, crossfade, and mixramp processing so
    /// MPD does not alter PCM samples before the DAC.
    async fn enforce_bit_perfect_mpd_settings(&self) {
        for cmd in [
            "replay_gain_mode off",
            "crossfade 0",
            "mixrampdb 0",
            "mixrampdelay 0",
        ] {
            let _ = self.exec(cmd).await;
        }
    }

    async fn query_mpd_volume_and_audio(&self) -> (Option<u8>, Option<MpdAudioFormat>) {
        let Ok(pairs) = self.exec("status").await else {
            return (None, None);
        };
        let mut volume = None;
        let mut audio = None;
        for (k, v) in pairs {
            if k.eq_ignore_ascii_case("volume")
                && let Ok(n) = v.trim().parse::<i32>()
                && (0..=100).contains(&n)
            {
                volume = Some(n as u8);
            } else if k.eq_ignore_ascii_case("audio") {
                audio = parse_mpd_audio_line(&v);
            }
        }
        (volume, audio)
    }

    async fn queue_stream_uri(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
        clear_first: bool,
    ) -> Result<(String, SignalPath)> {
        let (plan, signal_path) = decide_bit_perfect_stream(
            stream,
            &self.device.capabilities,
            policy,
            &self.device.name,
            "MPD Direct",
        )?;

        let url = match &plan {
            StreamTransportPlan::OriginalPassThrough { url, .. } => url.as_str(),
            StreamTransportPlan::BitExactLosslessWavUnpack { url, .. } => url.as_str(),
        };

        if clear_first {
            self.enforce_bit_perfect_mpd_settings().await;
            self.exec("clear").await?;
        }
        let resp = self
            .exec(&format!("addid {}", quote_mpd_arg(url)))
            .await?;
        let song_id = resp
            .into_iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Id"))
            .map(|(_, v)| v)
            .unwrap_or_else(|| "0".to_string());

        Ok((song_id, signal_path))
    }

    async fn timed_status_sample(&self) -> Result<resonance_protocol::RendererClockSample> {
        let (pairs, t0, elapsed) = self.exec_timed("status").await?;
        let mut status = PlaybackStatus::Stopped;
        let mut position_ms = 0u64;
        for (k, v) in pairs {
            if k.eq_ignore_ascii_case("state") {
                status = match v.as_str() {
                    "play" => PlaybackStatus::Playing,
                    "pause" => PlaybackStatus::Paused,
                    _ => PlaybackStatus::Stopped,
                };
            } else if k.eq_ignore_ascii_case("elapsed")
                && let Ok(sec) = v.parse::<f64>()
            {
                position_ms = (sec.max(0.0) * 1000.0).round() as u64;
            }
        }
        Ok(resonance_protocol::RendererClockSample {
            status,
            position_ms,
            output_buffer_delay_ms: self.position_reporting_lead_ms(),
            sampled_at: t0 + elapsed / 2,
            rtt_ms: elapsed.as_millis().min(5_000) as u32,
        })
    }

    /// Timestamped `status` clock sample, returned only while MPD's current song is one of
    /// `expected_uris`.
    ///
    /// Lets an OpenHome or UPnP AV renderer backed by this MPD instance (for example upmpdcli on
    /// Volumio or moOde) read MPD's sub-second `elapsed` instead of its own whole-second clock.
    /// Returns `Ok(None)` when MPD's current song is something else.
    pub async fn clock_sample_if_current(
        &self,
        expected_uris: &[String],
    ) -> Result<Option<resonance_protocol::RendererClockSample>> {
        let song = self.exec("currentsong").await?;
        let matches = song.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("file")
                && expected_uris.iter().any(|u| mpd_stream_uris_match(v, u))
        });
        if !matches {
            return Ok(None);
        }
        self.timed_status_sample().await.map(Some)
    }
}

#[async_trait]
impl Renderer for MpdRenderer {
    fn id(&self) -> &str {
        &self.device.id
    }

    fn name(&self) -> &str {
        &self.device.name
    }

    fn kind(&self) -> RendererKind {
        RendererKind::Mpd
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.device.capabilities.clone()
    }

    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (song_id, base_path) = self.queue_stream_uri(stream, policy, true).await?;
        self.exec(&format!("playid {song_id}")).await?;
        *self.current_song_id.lock().await = Some(song_id);
        *self.preloaded_song_id.lock().await = None;
        *self.preloaded_base_signal_path.lock().await = None;
        *self.last_status.lock().await = PlaybackStatus::Playing;
        let (vol, audio) = self.query_mpd_volume_and_audio().await;
        let verified_path = apply_mpd_runtime_checks(&base_path, vol, audio.as_ref());
        *self.base_signal_path.lock().await = Some(base_path);
        *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(verified_path.clone());
        Ok(verified_path)
    }

    async fn prepare(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (song_id, base_path) = self.queue_stream_uri(stream, policy, true).await?;
        *self.prepared_song_id.lock().await = Some(song_id.clone());
        *self.current_song_id.lock().await = Some(song_id);
        *self.preloaded_song_id.lock().await = None;
        *self.preloaded_base_signal_path.lock().await = None;
        let (vol, audio) = self.query_mpd_volume_and_audio().await;
        let verified_path = apply_mpd_runtime_checks(&base_path, vol, audio.as_ref());
        *self.base_signal_path.lock().await = Some(base_path);
        *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(verified_path.clone());
        Ok(verified_path)
    }

    async fn trigger_prepared_at(&self, start_at: Instant) -> Result<()> {
        let song_id = self.prepared_song_id.lock().await.take();
        sleep_until_precise(start_at).await;
        match song_id {
            Some(id) => self.exec(&format!("playid {id}")).await?,
            None => self.exec("play 0").await?,
        };
        *self.last_status.lock().await = PlaybackStatus::Playing;
        Ok(())
    }

    async fn preload_next(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<()> {
        let (song_id, next_base_path) = self.queue_stream_uri(stream, policy, false).await?;
        *self.preloaded_song_id.lock().await = Some(song_id);
        *self.preloaded_base_signal_path.lock().await = Some(next_base_path);
        Ok(())
    }

    async fn pause(&self) -> Result<()> {
        self.exec("pause 1").await?;
        *self.last_status.lock().await = PlaybackStatus::Paused;
        Ok(())
    }

    async fn resume(&self) -> Result<()> {
        self.exec("pause 0").await?;
        *self.last_status.lock().await = PlaybackStatus::Playing;
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        *self.last_status.lock().await = PlaybackStatus::Stopped;
        *self.preloaded_song_id.lock().await = None;
        *self.preloaded_base_signal_path.lock().await = None;
        self.exec("stop").await?;
        Ok(())
    }

    async fn seek(&self, position_ms: u64) -> Result<()> {
        let secs = (position_ms as f64) / 1000.0;
        self.exec(&format!("seekcur {secs:.3}")).await?;
        Ok(())
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        let v = volume.min(100);
        self.exec(&format!("setvol {v}")).await?;
        if v > 0 {
            *self.pre_mute_volume.lock().await = v;
        }
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            let updated = apply_mpd_runtime_checks(&base, Some(v), None);
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(updated);
        }
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        let target_vol = if muted {
            if let (Some(cur), _) = self.query_mpd_volume_and_audio().await
                && cur > 0
            {
                *self.pre_mute_volume.lock().await = cur;
            }
            0u8
        } else {
            (*self.pre_mute_volume.lock().await).max(1)
        };
        self.exec(&format!("setvol {target_vol}")).await?;
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            let updated = apply_mpd_runtime_checks(&base, Some(target_vol), None);
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(updated);
        }
        Ok(())
    }

    fn position_reporting_lead_ms(&self) -> u32 {
        self.position_lead_ms
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn position_resolution_ms(&self) -> u32 {
        MPD_ELAPSED_RESOLUTION_MS
    }

    async fn poll_clock(&self) -> Result<resonance_protocol::RendererClockSample> {
        self.timed_status_sample().await
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        let (pairs, t0, elapsed) = self.exec_timed("status").await?;
        let map: HashMap<String, String> = pairs
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();

        let status = match map.get("state").map(String::as_str).unwrap_or("stop") {
            "play" => PlaybackStatus::Playing,
            "pause" => PlaybackStatus::Paused,
            _ => PlaybackStatus::Stopped,
        };

        let position_ms = map
            .get("elapsed")
            .and_then(|s| s.parse::<f64>().ok())
            .map(|sec| (sec.max(0.0) * 1000.0).round() as u64)
            .unwrap_or(0);
        let duration_ms = map
            .get("duration")
            .and_then(|s| s.parse::<f64>().ok())
            .map(|sec| (sec.max(0.0) * 1000.0).round() as u64)
            .unwrap_or(0);
        let hardware_volume = map
            .get("volume")
            .and_then(|s| s.parse::<i32>().ok())
            .and_then(|v| (0..=100).contains(&v).then_some(v as u8));
        let live_audio = map.get("audio").and_then(|s| parse_mpd_audio_line(s));

        let mut gapless_advanced = false;
        if status != PlaybackStatus::Stopped
            && let Some(live_song_id) = map.get("songid").map(String::as_str)
        {
            let mut pre_guard = self.preloaded_song_id.lock().await;
            if pre_guard.as_deref() == Some(live_song_id) {
                let promoted = pre_guard.take();
                drop(pre_guard);
                *self.current_song_id.lock().await = promoted;
                if let Some(next_base) = self.preloaded_base_signal_path.lock().await.take() {
                    *self.base_signal_path.lock().await = Some(next_base);
                }
                gapless_advanced = true;
            }
        }

        if let Some(base) = self.base_signal_path.lock().await.clone() {
            let updated = apply_mpd_runtime_checks(&base, hardware_volume, live_audio.as_ref());
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(updated);
        }

        let mut prev = self.last_status.lock().await;
        let track_finished = !gapless_advanced
            && *prev == PlaybackStatus::Playing
            && status == PlaybackStatus::Stopped;
        *prev = status;

        let clock_sample = Some(resonance_protocol::RendererClockSample {
            status,
            position_ms,
            output_buffer_delay_ms: self.position_reporting_lead_ms(),
            sampled_at: t0 + elapsed / 2,
            rtt_ms: elapsed.as_millis().min(5_000) as u32,
        });

        Ok(RendererTransportSnapshot {
            status,
            position_ms,
            duration_ms,
            hardware_volume,
            muted: hardware_volume == Some(0),
            track_finished,
            gapless_advanced,
            clock_sample,
            position_unavailable: false,
        })
    }

    fn current_signal_path(&self) -> Option<SignalPath> {
        self.current_path.read().ok().and_then(|g| g.clone())
    }
}

/// Probe an MPD endpoint's greeting, decoders, and audio outputs to build an accurate [`DiscoveredDevice`].
pub async fn inspect_mpd_endpoint(
    host: &str,
    port: u16,
    password: Option<&str>,
    friendly_name: Option<String>,
    discovery_method: &str,
) -> Result<DiscoveredDevice> {
    let mut conn = MpdConn::connect(host, port, password).await?;
    let version = conn.version.clone();

    let mut codecs: Vec<AudioCodec> = Vec::new();
    let mut raw_decoders = Vec::new();
    if let Ok(dec) = conn.command("decoders").await {
        let mut current_plugin = String::new();
        for (k, v) in dec {
            let low = v.to_ascii_lowercase();
            if k.eq_ignore_ascii_case("plugin") {
                current_plugin = low.clone();
                raw_decoders.push(low.clone());
            }
            if k.eq_ignore_ascii_case("suffix") || k.eq_ignore_ascii_case("plugin") {
                let mapped = match low.as_str() {
                    "flac" => Some(AudioCodec::Flac),
                    "wav" | "wave" | "pcm" => Some(AudioCodec::Wav),
                    "aif" | "aiff" => Some(AudioCodec::Aiff),
                    "alac" => Some(AudioCodec::Alac),
                    "m4a" | "mp4" => {
                        if current_plugin == "ffmpeg" || current_plugin == "alac" {
                            Some(AudioCodec::Alac)
                        } else {
                            Some(AudioCodec::Aac)
                        }
                    }
                    "dsf" | "dff" | "dsdiff" => Some(AudioCodec::Dsd),
                    "mp3" => Some(AudioCodec::Mp3),
                    "ogg" | "vorbis" => Some(AudioCodec::OggVorbis),
                    "opus" => Some(AudioCodec::Opus),
                    "aac" => Some(AudioCodec::Aac),
                    _ => None,
                };
                if let Some(c) = mapped
                    && !codecs.contains(&c)
                {
                    codecs.push(c);
                }
            }
        }
    }
    if codecs.is_empty() {
        codecs = vec![
            AudioCodec::Flac,
            AudioCodec::Wav,
            AudioCodec::Aiff,
            AudioCodec::Alac,
            AudioCodec::Dsd,
        ];
    }

    let mut has_volume = false;
    if let Ok(status) = conn.command("status").await {
        has_volume = status.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("volume")
                && v.trim().parse::<i32>().is_ok_and(|n| n >= 0)
        });
    } else if let Ok(vol_resp) = conn.command("getvol").await {
        has_volume = vol_resp.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("volume")
                && v.trim().parse::<i32>().is_ok_and(|n| n >= 0)
        });
    }

    if let Ok(outputs) = conn.command("outputs").await {
        let mut cur_plugin: Option<String> = None;
        for (k, v) in outputs {
            if k.eq_ignore_ascii_case("outputid") {
                cur_plugin = None;
            } else if k.eq_ignore_ascii_case("plugin") {
                cur_plugin = Some(v.trim().to_ascii_lowercase());
            } else if k.eq_ignore_ascii_case("outputenabled")
                && v.trim() == "1"
                && let Some(ref plugin) = cur_plugin
                && !plugin.is_empty()
            {
                let tag = format!("mpd-output:{plugin}");
                if !raw_decoders.contains(&tag) {
                    raw_decoders.push(tag);
                }
            }
        }
    }

    let name = friendly_name.unwrap_or_else(|| format!("MPD Streamer ({host}:{port})"));
    let mut dev = build_mpd_device(
        format!("mpd:{host}:{port}"),
        name,
        Some(format!("MPD {version}")),
        host.to_string(),
        port,
        password,
        discovery_method,
    );
    dev.capabilities.supported_codecs = codecs;
    dev.capabilities.supports_hardware_volume = has_volume;
    dev.capabilities.protocol_info = raw_decoders;
    Ok(dev)
}

pub fn build_mpd_device(
    id: String,
    friendly_name: String,
    model: Option<String>,
    host: String,
    port: u16,
    password: Option<&str>,
    discovery_method: &str,
) -> DiscoveredDevice {
    let host_addr = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let control_url = match password.filter(|p| !p.is_empty()) {
        Some(pw) => format!("mpd://:{pw}@{host_addr}:{port}"),
        None => format!("mpd://{host_addr}:{port}"),
    };
    DiscoveredDevice {
        id,
        name: friendly_name,
        manufacturer: Some("Music Player Daemon".into()),
        model,
        address: format!("{host_addr}:{port}"),
        renderer_kind: RendererKind::Mpd,
        status: DeviceStatus::Online,
        capabilities: DeviceCapabilities {
            supported_codecs: vec![
                AudioCodec::Flac,
                AudioCodec::Wav,
                AudioCodec::Aiff,
                AudioCodec::Alac,
                AudioCodec::Dsd,
            ],
            native_sample_rates: vec![
                44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600,
                768_000,
            ],
            native_bit_depths: vec![16, 24, 32],
            max_sample_rate: Some(768_000),
            max_bit_depth: Some(32),
            supports_gapless: true,
            supports_seek: true,
            supports_hardware_volume: false,
            exclusive_hardware_path: true,
            protocol_info: vec!["mpd-direct-tcp".into()],
        },
        discovery_method: discovery_method.into(),
        control_url: Some(control_url),
        rendering_control_url: None,
        connection_manager_url: None,
        openhome_playlist_url: None,
        openhome_volume_url: None,
        openhome_time_url: None,
        last_error: None,
    }
}

pub async fn mpd_device_from_mdns(rec: &MdnsServiceRecord) -> DiscoveredDevice {
    let host = rec.ip.to_string();
    match inspect_mpd_endpoint(&host, rec.port, None, Some(rec.instance_name.clone()), "mdns-mpd")
        .await
    {
        Ok(dev) => dev,
        Err(_) => build_mpd_device(
            format!("mpd:{host}:{}", rec.port),
            rec.instance_name.clone(),
            Some("MPD".into()),
            host,
            rec.port,
            None,
            "mdns-mpd",
        ),
    }
}

/// Browse LAN for MPD audio servers via `_mpd._tcp.local`.
pub async fn discover_mpd_devices(timeout: Duration) -> Vec<DiscoveredDevice> {
    let records = discover_mdns_services(&["_mpd._tcp.local"], timeout).await;
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(6));
    let mut set = tokio::task::JoinSet::new();
    for rec in records {
        let permit_sem = std::sync::Arc::clone(&sem);
        set.spawn(async move {
            let Ok(_permit) = permit_sem.acquire_owned().await else {
                return None;
            };
            Some(mpd_device_from_mdns(&rec).await)
        });
    }
    let mut out = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some(dev)) = res {
            out.push(dev);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::{BitPerfectVerdict, Track};
    use tokio::net::TcpListener;

    fn sample_track(codec: AudioCodec, sample_rate: u32, bit_depth: u8) -> Track {
        Track {
            id: "t-mpd".into(),
            album_id: None,
            album_title: Some("Volumio Hi-Res".into()),
            artist_id: None,
            artist_name: Some("Studio Ensemble".into()),
            title: "Direct ALSA via MPD".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 300_000,
            composer: None,
            genre: None,
            year: Some(2025),
            codec,
            sample_rate,
            bit_depth,
            channels: 2,
            file_path: "/music/hires.flac".into(),
            file_size_bytes: 95_000_000,
            artwork_id: None,
            created_at: 0,
        }
    }

    #[test]
    fn test_mpd_argument_quoting() {
        assert_eq!(
            quote_mpd_arg(r#"http://192.168.1.5:8765/stream/a "b"\c.flac"#),
            r#""http://192.168.1.5:8765/stream/a \"b\"\\c.flac""#
        );
    }

    #[tokio::test]
    async fn test_mpd_end_to_end_password_decoder_probe_hires_and_gapless() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut commands_log = Vec::new();
            // Accept up to 2 connections (1 for inspect_mpd_endpoint, 1 for MpdRenderer)
            for _ in 0..2 {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let (r, mut w) = sock.into_split();
                let mut reader = BufReader::new(r);
                w.write_all(b"OK MPD 0.23.15\n").await.unwrap();

                let mut state = "stop";
                let mut volume = 100i32;
                let mut elapsed = 0.0f64;
                let mut next_id = 1u32;

                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim().to_string();
                    commands_log.push(cmd.clone());

                    if cmd.starts_with("password ") {
                        if cmd == r#"password "secret""# {
                            w.write_all(b"OK\n").await.unwrap();
                        } else {
                            w.write_all(b"ACK [3@0] {password} incorrect password\n")
                                .await
                                .unwrap();
                        }
                    } else if cmd == "decoders" {
                        w.write_all(
                            b"plugin: flac\nsuffix: flac\nplugin: pcm\nsuffix: wav\nplugin: dsdiff\nsuffix: dff\nOK\n",
                        )
                        .await
                        .unwrap();
                    } else if cmd == "clear" {
                        state = "stop";
                        w.write_all(b"OK\n").await.unwrap();
                    } else if cmd.starts_with("addid ") {
                        let id = next_id;
                        next_id += 1;
                        w.write_all(format!("Id: {id}\nOK\n").as_bytes())
                            .await
                            .unwrap();
                    } else if cmd.starts_with("playid ") {
                        state = "play";
                        elapsed = 2.5;
                        w.write_all(b"OK\n").await.unwrap();
                    } else if cmd == "pause 1" {
                        state = "pause";
                        w.write_all(b"OK\n").await.unwrap();
                    } else if cmd == "pause 0" {
                        state = "play";
                        w.write_all(b"OK\n").await.unwrap();
                    } else if cmd == "stop" {
                        state = "stop";
                        w.write_all(b"OK\n").await.unwrap();
                    } else if let Some(sec) = cmd.strip_prefix("seekcur ") {
                        elapsed = sec.parse().unwrap_or(0.0);
                        w.write_all(b"OK\n").await.unwrap();
                    } else if let Some(v) = cmd.strip_prefix("setvol ") {
                        volume = v.parse().unwrap_or(100);
                        w.write_all(b"OK\n").await.unwrap();
                    } else if cmd == "status" {
                        let resp = format!(
                            "volume: {volume}\nstate: {state}\nelapsed: {elapsed:.3}\nduration: 300.000\nOK\n"
                        );
                        w.write_all(resp.as_bytes()).await.unwrap();
                    } else {
                        w.write_all(b"OK\n").await.unwrap();
                    }
                }
            }
            commands_log
        });

        let dev = inspect_mpd_endpoint(
            "127.0.0.1",
            addr.port(),
            Some("secret"),
            Some("Volumio Pi4".into()),
            "test",
        )
        .await
        .expect("inspect MPD endpoint");

        assert_eq!(dev.renderer_kind, RendererKind::Mpd);
        assert_eq!(dev.model.as_deref(), Some("MPD 0.23.15"));
        assert!(dev.capabilities.supports_codec(AudioCodec::Flac));
        assert!(dev.capabilities.supports_codec(AudioCodec::Wav));
        assert!(dev.capabilities.supports_codec(AudioCodec::Dsd));
        assert!(dev.capabilities.supports_gapless);

        let renderer = MpdRenderer::new(
            dev,
            "127.0.0.1".into(),
            addr.port(),
            Some("secret".into()),
        );
        let policy = BitPerfectPolicy::default();

        // 24-bit/192 kHz FLAC plays bit-perfectly
        let stream_192 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 192_000, 24),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t192.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t192/lossless.wav".into(),
            artwork_url: None,
        };
        let path = renderer.load_and_play(&stream_192, &policy).await.unwrap();
        assert_eq!(path.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert_eq!(path.hardware_clock_rate_hz, 192_000);

        // Preload next track gaplessly (`addid` without clearing)
        let stream_next = PlayableStream {
            track: sample_track(AudioCodec::Flac, 192_000, 24),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t192-next.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t192-next/lossless.wav".into(),
            artwork_url: None,
        };
        renderer.preload_next(&stream_next, &policy).await.unwrap();

        renderer.pause().await.unwrap();
        assert_eq!(renderer.poll_state().await.unwrap().status, PlaybackStatus::Paused);

        renderer.resume().await.unwrap();
        renderer.seek(61_500).await.unwrap();
        renderer.set_volume(82).await.unwrap();
        let snap = renderer.poll_state().await.unwrap();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert_eq!(snap.position_ms, 61_500);
        assert_eq!(snap.hardware_volume, Some(82));

        renderer.stop().await.unwrap();
        drop(renderer);

        let log = server_task.await.unwrap();
        assert!(log.iter().any(|c| c.contains("t192.flac")));
        assert!(log.iter().any(|c| c.contains("t192-next.flac")));
        assert!(log.contains(&"replay_gain_mode off".to_string()));
        assert!(log.contains(&"crossfade 0".to_string()));
        assert!(log.contains(&"playid 1".to_string()));
        assert!(log.contains(&"setvol 82".to_string()));
    }

    #[test]
    fn test_mpd_runtime_checks_downgrade_attenuated_volume_and_audio_mismatch() {
        let fmt = resonance_core::AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 192_000,
            bit_depth: 24,
            channels: 2,
        };
        let base = SignalPath {
            verdict: BitPerfectVerdict::VerifiedBitPerfect,
            source_format: fmt.clone(),
            output_format: fmt,
            exclusive_mode: true,
            software_volume_bypassed: true,
            hardware_clock_rate_hz: 192_000,
            stages: Vec::new(),
            dsp_telemetry: None,
        };

        let unity = apply_mpd_runtime_checks(&base, Some(100), parse_mpd_audio_line("192000:24:2").as_ref());
        assert_eq!(unity.verdict, BitPerfectVerdict::VerifiedBitPerfect);

        let att = apply_mpd_runtime_checks(&base, Some(80), parse_mpd_audio_line("192000:24:2").as_ref());
        assert!(att.verdict.is_non_bit_perfect());
        assert!(!att.software_volume_bypassed);

        let resampled = apply_mpd_runtime_checks(&base, Some(100), parse_mpd_audio_line("48000:24:2").as_ref());
        assert!(resampled.verdict.is_non_bit_perfect());
        assert_eq!(resampled.output_format.sample_rate, 48_000);

        let float_out = apply_mpd_runtime_checks(&base, Some(100), parse_mpd_audio_line("192000:f:2").as_ref());
        assert!(float_out.verdict.is_non_bit_perfect());

        let narrowed = apply_mpd_runtime_checks(&base, Some(100), parse_mpd_audio_line("192000:16:2").as_ref());
        assert!(narrowed.verdict.is_non_bit_perfect());
    }

    #[tokio::test]
    async fn test_mpd_probe_detects_fixed_output_when_volume_omitted_or_negative() {
        async fn spawn_mock_mpd(status_body: &'static str) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                if let Ok((sock, _)) = listener.accept().await {
                    let (r, mut w) = sock.into_split();
                    let mut reader = BufReader::new(r);
                    w.write_all(b"OK MPD 0.23.15\n").await.unwrap();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let cmd = line.trim();
                        if cmd == "decoders" {
                            w.write_all(b"plugin: flac\nsuffix: flac\nOK\n").await.unwrap();
                        } else if cmd == "status" {
                            w.write_all(status_body.as_bytes()).await.unwrap();
                        } else {
                            w.write_all(b"OK\n").await.unwrap();
                        }
                    }
                }
            });
            port
        }

        // MPD 0.21+ with mixer_type "none" omits `volume:` completely
        let port_omitted = spawn_mock_mpd("state: stop\nrepeat: 0\nOK\n").await;
        let dev_omitted = inspect_mpd_endpoint("127.0.0.1", port_omitted, None, None, "test")
            .await
            .unwrap();
        assert!(!dev_omitted.capabilities.supports_hardware_volume);

        // Legacy MPD with mixer_type "none" returns `volume: -1`
        let port_neg = spawn_mock_mpd("volume: -1\nstate: stop\nOK\n").await;
        let dev_neg = inspect_mpd_endpoint("127.0.0.1", port_neg, None, None, "test")
            .await
            .unwrap();
        assert!(!dev_neg.capabilities.supports_hardware_volume);

        // MPD with an active hardware/mixer volume returns `volume: 75`
        let port_hw = spawn_mock_mpd("volume: 75\nstate: stop\nOK\n").await;
        let dev_hw = inspect_mpd_endpoint("127.0.0.1", port_hw, None, None, "test")
            .await
            .unwrap();
        assert!(dev_hw.capabilities.supports_hardware_volume);
    }

    #[test]
    fn test_quote_mpd_arg_strips_control_chars() {
        let quoted = quote_mpd_arg("http://127.0.0.1/a.flac\r\nkill\0\"quoted\"\\x");
        assert!(!quoted.contains('\r'));
        assert!(!quoted.contains('\n'));
        assert!(!quoted.contains('\0'));
        assert!(quoted.starts_with('"') && quoted.ends_with('"'));
    }

    #[test]
    fn test_build_mpd_device_brackets_ipv6_host() {
        let dev = build_mpd_device(
            "mpd:ipv6".into(),
            "Volumio IPv6".into(),
            None,
            "fe80::1234:5678".into(),
            6600,
            None,
            "mdns",
        );
        assert_eq!(dev.address, "[fe80::1234:5678]:6600");
        assert_eq!(
            dev.control_url.as_deref(),
            Some("mpd://[fe80::1234:5678]:6600")
        );
    }

    #[test]
    fn test_mpd_stream_uris_match_ignores_host_but_not_path_or_query() {
        let ours = "http://192.168.1.5:8765/stream/track/abc.flac";
        assert!(mpd_stream_uris_match(ours, ours));
        assert!(mpd_stream_uris_match(
            "http://resonance.local:8765/stream/track/abc.flac",
            ours
        ));
        assert!(!mpd_stream_uris_match(
            "http://192.168.1.5:8765/stream/track/xyz.flac",
            ours
        ));
        assert!(!mpd_stream_uris_match(
            "http://192.168.1.5:8765/stream/track/abc.flac?v=2",
            ours
        ));
        assert!(!mpd_stream_uris_match(
            "https://192.168.1.5:8765/stream/track/abc.flac",
            ours
        ));
        assert!(!mpd_stream_uris_match("http://a/", "http://b/"));
        assert!(!mpd_stream_uris_match("NAS/Music/abc.flac", ours));
    }

    #[tokio::test]
    async fn test_mpd_gapless_advance_detection_and_signal_path_promotion() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};

        let active_song_id = Arc::new(AtomicU32::new(1));
        let active_audio = Arc::new(Mutex::new("44100:16:2".to_string()));
        let active_elapsed = Arc::new(Mutex::new("12.000".to_string()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let song_srv = Arc::clone(&active_song_id);
        let audio_srv = Arc::clone(&active_audio);
        let elapsed_srv = Arc::clone(&active_elapsed);
        let srv = tokio::spawn(async move {
            let mut next_addid = 1u32;
            while let Ok((sock, _)) = listener.accept().await {
                let (r, mut w) = sock.into_split();
                let mut reader = BufReader::new(r);
                let _ = w.write_all(b"OK MPD 0.23.15\n").await;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim();
                    if cmd.starts_with("addid ") {
                        let id = next_addid;
                        next_addid += 1;
                        let _ = w.write_all(format!("Id: {id}\nOK\n").as_bytes()).await;
                    } else if cmd == "status" {
                        let sid = song_srv.load(Ordering::SeqCst);
                        let aud = audio_srv.lock().unwrap().clone();
                        let el = elapsed_srv.lock().unwrap().clone();
                        let resp = format!(
                            "volume: 100\nstate: play\nsongid: {sid}\nelapsed: {el}\nduration: 180.000\naudio: {aud}\nOK\n"
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                    } else {
                        let _ = w.write_all(b"OK\n").await;
                    }
                }
            }
        });

        let mut dev = build_mpd_device(
            "mpd:gapless".into(),
            "Volumio MPD".into(),
            None,
            "127.0.0.1".into(),
            port,
            None,
            "test",
        );
        dev.capabilities.supported_codecs = vec![AudioCodec::Flac, AudioCodec::Wav];
        dev.capabilities.max_sample_rate = Some(192_000);
        dev.capabilities.max_bit_depth = Some(24);
        let renderer = MpdRenderer::new(dev, "127.0.0.1".into(), port, None);
        let policy = BitPerfectPolicy::default();

        let s1 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 44_100, 16),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t1.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };
        let s2 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 96_000, 24),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t2.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t2/lossless.wav".into(),
            artwork_url: None,
        };

        renderer.load_and_play(&s1, &policy).await.unwrap();
        renderer.preload_next(&s2, &policy).await.unwrap();

        let snap1 = renderer.poll_state().await.unwrap();
        assert!(!snap1.gapless_advanced);
        assert!(!snap1.track_finished);
        assert_eq!(renderer.current_signal_path().unwrap().output_format.sample_rate, 44_100);

        // MPD advances gaplessly from songid 1 to preloaded songid 2 at 96 kHz / 24-bit.
        active_song_id.store(2, Ordering::SeqCst);
        *active_audio.lock().unwrap() = "96000:24:2".into();
        *active_elapsed.lock().unwrap() = "0.400".into();

        let snap2 = renderer.poll_state().await.unwrap();
        assert!(snap2.gapless_advanced);
        assert!(!snap2.track_finished);
        assert_eq!(snap2.position_ms, 400);
        assert_eq!(renderer.current_signal_path().unwrap().output_format.sample_rate, 96_000);
        assert_eq!(
            renderer.current_signal_path().unwrap().verdict,
            BitPerfectVerdict::VerifiedBitPerfect
        );

        // Next poll on songid 2 must not re-fire gapless_advanced.
        assert!(!renderer.poll_state().await.unwrap().gapless_advanced);

        srv.abort();
    }

    #[test]
    fn test_mpd_lead_ms_models_modern_alsa_double_buffer_legacy_and_non_alsa_outputs() {
        assert_eq!(mpd_lead_ms_for_endpoint(Some("MPD 0.23.15"), &[]), 900);
        assert_eq!(mpd_lead_ms_for_endpoint(Some("0.21.0"), &[]), 900);
        assert_eq!(mpd_lead_ms_for_endpoint(None, &[]), 900);
        assert_eq!(mpd_lead_ms_for_endpoint(Some("MPD 0.20.23"), &[]), 500);
        assert_eq!(
            mpd_lead_ms_for_endpoint(Some("MPD 0.23.15"), &["mpd-output:alsa".into()]),
            900
        );
        assert_eq!(
            mpd_lead_ms_for_endpoint(Some("MPD 0.23.15"), &["mpd-output:pipewire".into()]),
            200
        );
        assert_eq!(
            mpd_lead_ms_for_endpoint(Some("MPD 0.23.15"), &["mpd-output:pulse".into()]),
            250
        );
        // When both ALSA and another output are enabled, preserve ALSA double-buffer lead.
        assert_eq!(
            mpd_lead_ms_for_endpoint(
                Some("MPD 0.23.15"),
                &["mpd-output:pipewire".into(), "mpd-output:alsa".into()]
            ),
            900
        );
    }
}
