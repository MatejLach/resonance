//! Pure-integer lossless audio decoder and bit-exact PCM packer.
//!
//! Decodes FLAC, ALAC (M4A), WAV, AIFF, etc. directly from Symphonia's integer
//! `AudioBufferRef` variants into raw interleaved little-endian integer bytes
//! without floating-point conversion, dithering, resampling, or volume scaling.

use resonance_core::{
    AudioCodec, AudioFormatSpec, BitPerfectPcmFormat, ResonanceError, Result,
};
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{
    CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP1, CODEC_TYPE_MP2,
    CODEC_TYPE_MP3, CODEC_TYPE_NULL, CODEC_TYPE_OPUS, CODEC_TYPE_PCM_F32BE,
    CODEC_TYPE_PCM_F32BE_PLANAR, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F32LE_PLANAR,
    CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64BE_PLANAR, CODEC_TYPE_PCM_F64LE,
    CODEC_TYPE_PCM_F64LE_PLANAR, CODEC_TYPE_PCM_S16BE, CODEC_TYPE_PCM_S16BE_PLANAR,
    CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S16LE_PLANAR, CODEC_TYPE_PCM_S24BE,
    CODEC_TYPE_PCM_S24BE_PLANAR, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S24LE_PLANAR,
    CODEC_TYPE_PCM_S32BE, CODEC_TYPE_PCM_S32BE_PLANAR, CODEC_TYPE_PCM_S32LE,
    CODEC_TYPE_PCM_S32LE_PLANAR, CODEC_TYPE_PCM_S8, CODEC_TYPE_PCM_S8_PLANAR,
    CODEC_TYPE_PCM_U16BE, CODEC_TYPE_PCM_U16BE_PLANAR, CODEC_TYPE_PCM_U16LE,
    CODEC_TYPE_PCM_U16LE_PLANAR, CODEC_TYPE_PCM_U24BE, CODEC_TYPE_PCM_U24BE_PLANAR,
    CODEC_TYPE_PCM_U24LE, CODEC_TYPE_PCM_U24LE_PLANAR, CODEC_TYPE_PCM_U32BE,
    CODEC_TYPE_PCM_U32BE_PLANAR, CODEC_TYPE_PCM_U32LE, CODEC_TYPE_PCM_U32LE_PLANAR,
    CODEC_TYPE_PCM_U8, CODEC_TYPE_PCM_U8_PLANAR, CODEC_TYPE_VORBIS, CODEC_TYPE_WAVPACK,
    CodecType, Decoder, DecoderOptions,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

const PROGRESSIVE_RAM_SPILL_THRESHOLD: usize = 16 * 1024 * 1024;
const PROGRESSIVE_MAX_STREAM_BYTES: u64 = 1024 * 1024 * 1024;
const PROGRESSIVE_READ_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

enum ProgressiveBacking {
    Ram(Vec<u8>),
    File { file: File, len: u64 },
}

impl ProgressiveBacking {
    fn len(&self) -> u64 {
        match self {
            Self::Ram(v) => v.len() as u64,
            Self::File { len, .. } => *len,
        }
    }
}

struct ProgressiveState {
    backing: ProgressiveBacking,
    ram_spill_threshold: usize,
    max_stream_bytes: u64,
    read_wait_timeout: std::time::Duration,
    known_len: Option<u64>,
    eof: bool,
    error: Option<String>,
    cancelled: bool,
}

/// Thread-safe handle that cancels an active [`ProgressiveMediaSource`] and immediately wakes
/// any audio worker thread blocked in `Read::read` or `Seek::seek`.
#[derive(Clone)]
pub struct ProgressiveCancelHandle {
    shared: Arc<(Mutex<ProgressiveState>, Condvar)>,
}

impl ProgressiveCancelHandle {
    /// Cancel the stream and wake all waiting readers/producers immediately.
    pub fn cancel(&self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.cancelled = true;
            cv.notify_all();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared
            .0
            .lock()
            .map(|st| st.cancelled)
            .unwrap_or(true)
    }
}

/// Producer handle feeding streamed HTTP bytes into a [`ProgressiveMediaSource`].
pub struct ProgressiveWriter {
    shared: Arc<(Mutex<ProgressiveState>, Condvar)>,
}

impl ProgressiveWriter {
    /// Obtain a cloneable handle that can cancel this progressive stream from another task.
    pub fn cancel_handle(&self) -> ProgressiveCancelHandle {
        ProgressiveCancelHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Append `chunk` to the progressive buffer. Returns `false` if the consumer dropped or
    /// cancelled (e.g. the user skipped tracks), or if the stream exceeded its maximum byte limit.
    pub fn push_chunk(&self, chunk: &[u8]) -> bool {
        let (lock, cv) = &*self.shared;
        let mut st = match lock.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        if st.cancelled {
            return false;
        }
        let cur_len = st.backing.len();
        let next_len = cur_len.saturating_add(chunk.len() as u64);
        if next_len > st.max_stream_bytes {
            st.error = Some(format!(
                "progressive stream exceeded maximum allowed size ({} bytes)",
                st.max_stream_bytes
            ));
            st.eof = true;
            cv.notify_all();
            return false;
        }

        let spill_threshold = st.ram_spill_threshold;
        let need_known_len = st.known_len.is_none();
        let mut inferred_len: Option<u64> = None;
        let mut spill_file: Option<(File, u64)> = None;
        let mut write_err: Option<String> = None;

        match &mut st.backing {
            ProgressiveBacking::Ram(buf) => {
                if buf.len().saturating_add(chunk.len()) > spill_threshold {
                    match tempfile::tempfile().and_then(|mut f| {
                        f.write_all(buf)?;
                        f.write_all(chunk)?;
                        Ok(f)
                    }) {
                        Ok(file) => {
                            if need_known_len
                                && buf.len() >= 44
                                && &buf[0..4] == b"RIFF"
                                && &buf[8..12] == b"WAVE"
                            {
                                let riff_size =
                                    u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                                if riff_size != 0xFFFF_FFFF && riff_size >= 36 {
                                    inferred_len = Some(u64::from(riff_size) + 8);
                                }
                            }
                            let new_len = (buf.len() as u64).saturating_add(chunk.len() as u64);
                            spill_file = Some((file, new_len));
                        }
                        Err(err) => {
                            write_err = Some(format!(
                                "progressive stream temp-file spill failed: {err}"
                            ));
                        }
                    }
                } else {
                    buf.extend_from_slice(chunk);
                    if need_known_len
                        && buf.len() >= 44
                        && &buf[0..4] == b"RIFF"
                        && &buf[8..12] == b"WAVE"
                    {
                        let riff_size = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                        if riff_size != 0xFFFF_FFFF && riff_size >= 36 {
                            inferred_len = Some(u64::from(riff_size) + 8);
                        }
                    }
                }
            }
            ProgressiveBacking::File { file, len } => {
                if let Err(err) = file
                    .seek(SeekFrom::End(0))
                    .and_then(|_| file.write_all(chunk))
                {
                    write_err = Some(format!("progressive stream temp-file write failed: {err}"));
                } else {
                    *len = len.saturating_add(chunk.len() as u64);
                }
            }
        }

        if let Some((file, len)) = spill_file {
            st.backing = ProgressiveBacking::File { file, len };
        }
        if let Some(len) = inferred_len {
            st.known_len = Some(len);
        }
        if let Some(err) = write_err {
            st.error = Some(err);
            st.eof = true;
            cv.notify_all();
            return false;
        }
        cv.notify_all();
        true
    }

    pub fn finish(&self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.eof = true;
            st.known_len = Some(st.backing.len());
            cv.notify_all();
        }
    }

    pub fn fail(&self, message: String) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.error = Some(message);
            st.eof = true;
            cv.notify_all();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared
            .0
            .lock()
            .map(|st| st.cancelled)
            .unwrap_or(true)
    }
}

impl Drop for ProgressiveWriter {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock()
            && !st.eof
        {
            st.eof = true;
            if st.known_len.is_none() {
                st.known_len = Some(st.backing.len());
            }
            cv.notify_all();
        }
    }
}

/// Progressive `MediaSource` that lets Symphonia start decoding after the first chunk arrives
/// while remaining bytes stream in the background. Small streams stay in memory; streams above
/// 16 MiB transparently spill into an anonymous temp file so high-res WAV streams stay bounded.
pub struct ProgressiveMediaSource {
    shared: Arc<(Mutex<ProgressiveState>, Condvar)>,
    pos: u64,
}

impl ProgressiveMediaSource {
    pub fn new_pair(known_len: Option<u64>) -> (ProgressiveWriter, Self) {
        Self::new_pair_with_limits(
            known_len,
            PROGRESSIVE_RAM_SPILL_THRESHOLD,
            PROGRESSIVE_MAX_STREAM_BYTES,
            PROGRESSIVE_READ_WAIT_TIMEOUT,
        )
    }

    pub(crate) fn new_pair_with_limits(
        known_len: Option<u64>,
        ram_spill_threshold: usize,
        max_stream_bytes: u64,
        read_wait_timeout: std::time::Duration,
    ) -> (ProgressiveWriter, Self) {
        let initial_cap = known_len
            .map(|l| (l as usize).min(256 * 1024).min(ram_spill_threshold))
            .unwrap_or(64 * 1024);
        let shared = Arc::new((
            Mutex::new(ProgressiveState {
                backing: ProgressiveBacking::Ram(Vec::with_capacity(initial_cap)),
                ram_spill_threshold,
                max_stream_bytes,
                read_wait_timeout,
                known_len,
                eof: false,
                error: None,
                cancelled: false,
            }),
            Condvar::new(),
        ));
        (
            ProgressiveWriter {
                shared: Arc::clone(&shared),
            },
            Self { shared, pos: 0 },
        )
    }

    /// Obtain a cloneable handle that can cancel this progressive stream from another task.
    pub fn cancel_handle(&self) -> ProgressiveCancelHandle {
        ProgressiveCancelHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Returns `true` if this stream has spilled from RAM to a temporary file on disk.
    pub fn is_file_backed(&self) -> bool {
        self.shared
            .0
            .lock()
            .map(|st| matches!(st.backing, ProgressiveBacking::File { .. }))
            .unwrap_or(false)
    }
}

impl Drop for ProgressiveMediaSource {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.cancelled = true;
            cv.notify_all();
        }
    }
}

impl Read for ProgressiveMediaSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock
            .lock()
            .map_err(|_| io::Error::other("progressive stream lock poisoned"))?;
        let wait_timeout = st.read_wait_timeout;
        while self.pos >= st.backing.len() {
            if let Some(ref err) = st.error {
                return Err(io::Error::other(err.clone()));
            }
            if st.eof || st.cancelled {
                return Ok(0);
            }
            let (next_st, timeout_res) = cv
                .wait_timeout(st, wait_timeout)
                .map_err(|_| io::Error::other("progressive stream wait poisoned"))?;
            st = next_st;
            if timeout_res.timed_out()
                && self.pos >= st.backing.len()
                && !st.eof
                && !st.cancelled
                && st.error.is_none()
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "progressive audio stream stalled",
                ));
            }
        }
        let count = match &mut st.backing {
            ProgressiveBacking::Ram(buf) => {
                let start = self.pos as usize;
                let avail = buf.len() - start;
                let count = avail.min(out.len());
                out[..count].copy_from_slice(&buf[start..start + count]);
                count
            }
            ProgressiveBacking::File { file, len } => {
                let avail = (*len - self.pos).min(out.len() as u64) as usize;
                file.seek(SeekFrom::Start(self.pos))?;
                file.read(&mut out[..avail])?
            }
        };
        self.pos += count as u64;
        Ok(count)
    }
}

impl Seek for ProgressiveMediaSource {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next_pos: i128 = match style {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(delta) => (self.pos as i128) + (delta as i128),
            SeekFrom::End(delta) => {
                let (lock, cv) = &*self.shared;
                let mut st = lock
                    .lock()
                    .map_err(|_| io::Error::other("progressive stream lock poisoned"))?;
                let wait_timeout = st.read_wait_timeout;
                while st.known_len.is_none() && !st.eof && !st.cancelled {
                    let (next_st, timeout_res) = cv
                        .wait_timeout(st, wait_timeout)
                        .map_err(|_| io::Error::other("progressive stream wait poisoned"))?;
                    st = next_st;
                    if timeout_res.timed_out() && st.known_len.is_none() && !st.eof && !st.cancelled
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "progressive audio stream seek stalled",
                        ));
                    }
                }
                let total = st.known_len.unwrap_or_else(|| st.backing.len());
                (total as i128) + (delta as i128)
            }
        };
        if next_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of stream",
            ));
        }
        self.pos = next_pos as u64;
        Ok(self.pos)
    }
}

impl MediaSource for ProgressiveMediaSource {
    fn is_seekable(&self) -> bool {
        self.shared
            .0
            .lock()
            .map(|st| st.known_len.is_some() || st.eof)
            .unwrap_or(false)
    }

    fn byte_len(&self) -> Option<u64> {
        self.shared
            .0
            .lock()
            .ok()
            .and_then(|st| st.known_len.or_else(|| st.eof.then_some(st.backing.len())))
    }
}

/// One decoded chunk of raw interleaved integer PCM frames.
#[derive(Debug, Clone)]
pub struct DecodedPcmPacket {
    /// Raw interleaved integer bytes packed according to `format`.
    pub bytes: Vec<u8>,
    /// Number of multi-channel audio frames contained in `bytes`.
    pub frames: usize,
    /// Presentation timestamp in milliseconds.
    pub position_ms: u64,
}

/// Pure-integer bit-perfect decoder wrapping Symphonia's demuxer and codec decoder.
pub struct BitPerfectDecoder {
    format_reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<symphonia::core::units::TimeBase>,
    pub spec: AudioFormatSpec,
    pub duration_ms: u64,
    pub total_frames: Option<u64>,
    frames_decoded: u64,
    pending_trim_frames: u64,
    is_float_source: bool,
    saw_float_packet: bool,
    label: String,
}

fn pcm_container_codec(initial_codec: AudioCodec) -> AudioCodec {
    match initial_codec {
        AudioCodec::Aiff => AudioCodec::Aiff,
        _ => AudioCodec::Wav,
    }
}

/// Map a Symphonia `CodecType` to Resonance's `AudioCodec`, whether the source uses IEEE float
/// samples (which must be quantized to integer PCM for DAC output), and an inherent bit depth
/// when fixed by the codec type.
fn classify_symphonia_codec(
    codec_type: CodecType,
    initial_codec: AudioCodec,
) -> (AudioCodec, bool, Option<u8>) {
    match codec_type {
        CODEC_TYPE_FLAC => (AudioCodec::Flac, false, None),
        CODEC_TYPE_ALAC => (AudioCodec::Alac, false, None),
        CODEC_TYPE_WAVPACK => (AudioCodec::WavPack, false, None),
        CODEC_TYPE_MP1 | CODEC_TYPE_MP2 | CODEC_TYPE_MP3 => (AudioCodec::Mp3, false, None),
        CODEC_TYPE_AAC => (AudioCodec::Aac, false, None),
        CODEC_TYPE_VORBIS => (AudioCodec::OggVorbis, false, None),
        CODEC_TYPE_OPUS => (AudioCodec::Opus, false, None),
        CODEC_TYPE_PCM_F32LE
        | CODEC_TYPE_PCM_F32LE_PLANAR
        | CODEC_TYPE_PCM_F32BE
        | CODEC_TYPE_PCM_F32BE_PLANAR
        | CODEC_TYPE_PCM_F64LE
        | CODEC_TYPE_PCM_F64LE_PLANAR
        | CODEC_TYPE_PCM_F64BE
        | CODEC_TYPE_PCM_F64BE_PLANAR => (pcm_container_codec(initial_codec), true, Some(32)),
        CODEC_TYPE_PCM_S8
        | CODEC_TYPE_PCM_S8_PLANAR
        | CODEC_TYPE_PCM_U8
        | CODEC_TYPE_PCM_U8_PLANAR => (pcm_container_codec(initial_codec), false, Some(8)),
        CODEC_TYPE_PCM_S16LE
        | CODEC_TYPE_PCM_S16LE_PLANAR
        | CODEC_TYPE_PCM_S16BE
        | CODEC_TYPE_PCM_S16BE_PLANAR
        | CODEC_TYPE_PCM_U16LE
        | CODEC_TYPE_PCM_U16LE_PLANAR
        | CODEC_TYPE_PCM_U16BE
        | CODEC_TYPE_PCM_U16BE_PLANAR => (pcm_container_codec(initial_codec), false, Some(16)),
        CODEC_TYPE_PCM_S24LE
        | CODEC_TYPE_PCM_S24LE_PLANAR
        | CODEC_TYPE_PCM_S24BE
        | CODEC_TYPE_PCM_S24BE_PLANAR
        | CODEC_TYPE_PCM_U24LE
        | CODEC_TYPE_PCM_U24LE_PLANAR
        | CODEC_TYPE_PCM_U24BE
        | CODEC_TYPE_PCM_U24BE_PLANAR => (pcm_container_codec(initial_codec), false, Some(24)),
        CODEC_TYPE_PCM_S32LE
        | CODEC_TYPE_PCM_S32LE_PLANAR
        | CODEC_TYPE_PCM_S32BE
        | CODEC_TYPE_PCM_S32BE_PLANAR
        | CODEC_TYPE_PCM_U32LE
        | CODEC_TYPE_PCM_U32LE_PLANAR
        | CODEC_TYPE_PCM_U32BE
        | CODEC_TYPE_PCM_U32BE_PLANAR => (pcm_container_codec(initial_codec), false, Some(32)),
        // ADPCM, G.711 (A-law / u-law), and unrecognized codecs are never treated as lossless.
        _ => (AudioCodec::Unknown, false, None),
    }
}

/// Parse an ALAC `ALACSpecificConfig` magic cookie (raw 24-byte config, 28-byte versioned box
/// payload, or 36-byte full `alac` atom) returning `(sample_rate, bit_depth, channels)`.
pub(crate) fn parse_alac_magic_cookie(extra_data: &[u8]) -> Option<(u32, u8, u8)> {
    let config = if extra_data.len() >= 36 && &extra_data[4..8] == b"alac" {
        &extra_data[12..36]
    } else if extra_data.len() == 28 && extra_data[0..4] == [0, 0, 0, 0] {
        &extra_data[4..28]
    } else if extra_data.len() >= 24 {
        &extra_data[0..24]
    } else {
        return None;
    };

    let bit_depth = config[5];
    let channels = config[9];
    let sample_rate = u32::from_be_bytes([config[20], config[21], config[22], config[23]]);

    if !matches!(bit_depth, 16 | 20 | 24 | 32) || !(1..=8).contains(&channels) || sample_rate < 8_000
    {
        return None;
    }
    Some((sample_rate, bit_depth, channels))
}

impl BitPerfectDecoder {
    /// Open a local audio file and probe its exact native sample rate, bit depth, and channels.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let ext = path.extension().and_then(|e| e.to_str());
        let codec_hint = AudioCodec::from_extension(path);
        let label = path.display().to_string();
        Self::open_media_source(Box::new(file), ext, codec_hint, &label)
    }

    /// Open exact unmodified audio file bytes fetched over HTTP from a remote Resonance Core
    /// server for bit-perfect local DAC playback on a GUI-only client machine.
    pub fn open_bytes(bytes: Vec<u8>, codec: AudioCodec, label: &str) -> Result<Self> {
        let ext = codec.file_extension();
        Self::open_media_source(Box::new(Cursor::new(bytes)), Some(ext), codec, label)
    }

    /// Open any seekable `MediaSource` (local file or remote HTTP byte stream) and probe its
    /// exact native sample rate, integer bit depth, and channel layout.
    pub fn open_media_source(
        source: Box<dyn MediaSource>,
        ext_hint: Option<&str>,
        initial_codec: AudioCodec,
        label: &str,
    ) -> Result<Self> {
        let mss = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = ext_hint {
            hint.with_extension(ext);
        }

        let probed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            symphonia::default::get_probe().format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
        }))
        .map_err(|_| {
            ResonanceError::Decode(format!(
                "corrupt audio container header while probing {label}"
            ))
        })?
        .map_err(|e| ResonanceError::Decode(format!("failed to probe {label}: {e}")))?;

        let format_reader = probed.format;
        let track = format_reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| {
                ResonanceError::UnsupportedFormat(format!(
                    "no supported audio track found in {label}"
                ))
            })?;

        let track_id = track.id;
        let params = &track.codec_params;

        let (codec, is_float_source, inherent_bits) =
            classify_symphonia_codec(params.codec, initial_codec);

        let alac_cookie = if params.codec == CODEC_TYPE_ALAC {
            params.extra_data.as_deref().and_then(parse_alac_magic_cookie)
        } else {
            None
        };

        let sample_rate = params
            .sample_rate
            .filter(|&sr| sr > 0)
            .or_else(|| alac_cookie.map(|(sr, _, _)| sr).filter(|&sr| sr > 0))
            .ok_or_else(|| {
                ResonanceError::Decode(format!("missing or zero native sample rate in {label}"))
            })?;
        let channels = params
            .channels
            .map(|c| c.count() as u8)
            .filter(|&ch| ch > 0)
            .or_else(|| alac_cookie.map(|(_, _, ch)| ch).filter(|&ch| ch > 0))
            .ok_or_else(|| {
                ResonanceError::Decode(format!("missing or zero channel layout in {label}"))
            })?;

        let bit_depth = if is_float_source {
            32
        } else if let Some(b) = params.bits_per_sample.filter(|&b| b > 0) {
            b as u8
        } else if let Some((_, b, _)) = alac_cookie {
            b
        } else if let Some(b) = inherent_bits {
            b
        } else if codec.is_lossless() {
            return Err(ResonanceError::Decode(format!(
                "missing native bit depth for lossless stream {label}"
            )));
        } else {
            16
        };

        let total_frames = params.n_frames;
        let duration_ms = total_frames
            .map(|n| n.saturating_mul(1000) / sample_rate as u64)
            .unwrap_or(0);

        let time_base = params.time_base;
        let decoder = symphonia::default::get_codecs()
            .make(params, &DecoderOptions { verify: true })
            .map_err(|e| {
                ResonanceError::UnsupportedFormat(format!(
                    "cannot create decoder for {label}: {e}"
                ))
            })?;

        Ok(Self {
            format_reader,
            decoder,
            track_id,
            time_base,
            spec: AudioFormatSpec {
                codec,
                sample_rate,
                bit_depth,
                channels,
            },
            duration_ms,
            total_frames,
            frames_decoded: 0,
            pending_trim_frames: 0,
            is_float_source,
            saw_float_packet: false,
            label: label.to_string(),
        })
    }

    /// Returns `true` only when the source is an integer lossless codec and no floating-point
    /// packet quantization has occurred.
    pub fn is_bit_exact_integer_source(&self) -> bool {
        self.spec.is_lossless() && !self.is_float_source && !self.saw_float_packet
    }

    /// Returns `true` when the source container stores IEEE floating-point samples.
    pub fn is_float_source(&self) -> bool {
        self.is_float_source
    }

    /// Current logical frame position in the track (including any queued pre-roll trim after seek).
    pub fn current_frame_position(&self) -> u64 {
        self.frames_decoded.saturating_add(self.pending_trim_frames)
    }

    fn ts_to_frames(&self, ts: u64) -> u64 {
        match self.time_base {
            Some(tb) if tb.numer == 1 && tb.denom == self.spec.sample_rate => ts,
            Some(tb) => {
                let t = tb.calc_time(ts);
                let sr = self.spec.sample_rate as u64;
                t.seconds
                    .saturating_mul(sr)
                    .saturating_add((t.frac * sr as f64).round() as u64)
            }
            None => ts,
        }
    }

    /// Seek to an exact millisecond timestamp, trimming any packet-boundary pre-roll so the first
    /// emitted integer sample aligns to the requested millisecond on codecs like FLAC and ALAC.
    pub fn seek_ms(&mut self, position_ms: u64) -> Result<()> {
        let secs = position_ms / 1000;
        let frac = (position_ms % 1000) as f64 / 1000.0;
        let seek_to = SeekTo::Time {
            time: Time::new(secs, frac),
            track_id: Some(self.track_id),
        };
        let seeked = match self.format_reader.seek(SeekMode::Accurate, seek_to) {
            Ok(s) => s,
            Err(_) => self
                .format_reader
                .seek(
                    SeekMode::Coarse,
                    SeekTo::Time {
                        time: Time::new(secs, frac),
                        track_id: Some(self.track_id),
                    },
                )
                .map_err(|e| ResonanceError::Decode(format!("seek failed: {e}")))?,
        };

        self.decoder.reset();
        let actual_frames = self.ts_to_frames(seeked.actual_ts);
        let required_frames = self.ts_to_frames(seeked.required_ts);
        self.frames_decoded = actual_frames;
        let max_trim = (self.spec.sample_rate as u64).saturating_mul(5);
        self.pending_trim_frames = required_frames.saturating_sub(actual_frames).min(max_trim);
        Ok(())
    }

    /// Decode the next packet and pack it bit-identically into `target_format`.
    ///
    /// Returns `Ok(None)` at clean end-of-stream.
    /// Returns `Err(ResonanceError::BitPerfectBlocked)` if `target_format` would truncate
    /// a lossless integer source.
    pub fn next_packet(
        &mut self,
        target_format: BitPerfectPcmFormat,
    ) -> Result<Option<DecodedPcmPacket>> {
        let mut bytes = Vec::new();
        let Some((frames, position_ms)) = self.next_packet_into(target_format, &mut bytes)? else {
            return Ok(None);
        };
        Ok(Some(DecodedPcmPacket {
            bytes,
            frames,
            position_ms,
        }))
    }

    /// Decode the next packet bit-identically into a caller-owned scratch buffer.
    /// Returns `Ok(Some((frames, position_ms)))`, or `Ok(None)` at clean end-of-stream.
    pub fn next_packet_into(
        &mut self,
        target_format: BitPerfectPcmFormat,
        out: &mut Vec<u8>,
    ) -> Result<Option<(usize, u64)>> {
        if self.is_bit_exact_integer_source()
            && !target_format.preserves_bit_depth(self.spec.bit_depth)
        {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "refusing bit-depth truncation: source is {}-bit, target format {} only preserves {}-bit",
                self.spec.bit_depth,
                target_format,
                target_format.significant_bits()
            )));
        }

        loop {
            let packet = match self.format_reader.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::IoError(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    let fin = self.decoder.finalize();
                    if fin.verify_ok == Some(false) {
                        tracing::warn!(
                            source = %self.label,
                            "lossless stream checksum verification failed at EOF"
                        );
                    }
                    return Ok(None);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(e) => return Err(ResonanceError::Decode(format!("demux error: {e}"))),
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(SymphoniaError::DecodeError(msg)) => {
                    return Err(ResonanceError::Decode(format!("codec decode error: {msg}")));
                }
                Err(SymphoniaError::IoError(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    let fin = self.decoder.finalize();
                    if fin.verify_ok == Some(false) {
                        tracing::warn!(
                            source = %self.label,
                            "lossless stream checksum verification failed at EOF"
                        );
                    }
                    return Ok(None);
                }
                Err(e) => return Err(ResonanceError::Decode(format!("decode error: {e}"))),
            };

            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }

            if matches!(decoded, AudioBufferRef::F32(_) | AudioBufferRef::F64(_)) {
                self.saw_float_packet = true;
            }

            if self.pending_trim_frames >= frames as u64 {
                self.pending_trim_frames -= frames as u64;
                self.frames_decoded += frames as u64;
                continue;
            }

            pack_audio_buffer_bit_exact_into(&decoded, self.spec.bit_depth, target_format, out)?;
            let emitted_frames = if self.pending_trim_frames > 0 {
                let trim = self.pending_trim_frames as usize;
                let frame_bytes =
                    target_format.bytes_per_sample() * self.spec.channels.max(1) as usize;
                let trim_bytes = trim.saturating_mul(frame_bytes).min(out.len());
                out.drain(..trim_bytes);
                self.pending_trim_frames = 0;
                frames.saturating_sub(trim)
            } else {
                frames
            };
            self.frames_decoded += frames as u64;
            if emitted_frames == 0 {
                continue;
            }
            let position_ms =
                self.frames_decoded.saturating_mul(1000) / self.spec.sample_rate.max(1) as u64;

            return Ok(Some((emitted_frames, position_ms)));
        }
    }
}

/// Build a standard 44-byte linear integer PCM RIFF/WAVE header.
/// Pass `None` for `data_size_bytes` when streaming unknown-length audio (uses the standard
/// `0xFFFF_FFFF` streaming chunk-size sentinel).
pub fn build_pcm_wav_header(
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    data_size_bytes: Option<u32>,
) -> [u8; 44] {
    let bytes_per_sample = (bits_per_sample / 8).max(1);
    let block_align = channels.saturating_mul(bytes_per_sample);
    let byte_rate = sample_rate.saturating_mul(block_align as u32);
    let (riff_size, data_size) = match data_size_bytes {
        Some(len) => (len.saturating_add(36), len),
        None => (u32::MAX, u32::MAX),
    };
    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes());
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits_per_sample.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_size.to_le_bytes());
    hdr
}

/// Patch the RIFF and `data` chunk lengths in a standard 44-byte PCM WAV buffer to match its
/// exact in-memory byte length so Symphonia reports exact duration and seeks accurately even when
/// the stream originally used unknown-length `0xFFFF_FFFF` chunk sizes.
pub fn finalize_wav_header_sizes(bytes: &mut [u8]) {
    if bytes.len() < 44 {
        return;
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" || &bytes[36..40] != b"data" {
        return;
    }
    let Ok(data_len) = u32::try_from(bytes.len() - 44) else {
        return;
    };
    let riff_len = data_len.saturating_add(36);
    bytes[4..8].copy_from_slice(&riff_len.to_le_bytes());
    bytes[40..44].copy_from_slice(&data_len.to_le_bytes());
}

/// Patch the RIFF and `data` chunk lengths directly in a seekable WAV file on disk and rewind to
/// offset 0 so file-backed streaming paths (such as `resonance-bridge`) enable exact duration and
/// mid-track seeking without loading the full WAV into RAM.
pub fn finalize_wav_header_sizes_in_file(file: &mut File) -> io::Result<()> {
    let total_len = file.metadata()?.len();
    if total_len < 44 {
        file.seek(SeekFrom::Start(0))?;
        return Ok(());
    }
    file.seek(SeekFrom::Start(0))?;
    let mut hdr = [0u8; 44];
    file.read_exact(&mut hdr)?;
    if &hdr[0..4] == b"RIFF" && &hdr[8..12] == b"WAVE" && &hdr[36..40] == b"data"
        && let Ok(data_len) = u32::try_from(total_len - 44)
    {
        let riff_len = data_len.saturating_add(36);
        file.seek(SeekFrom::Start(4))?;
        file.write_all(&riff_len.to_le_bytes())?;
        file.seek(SeekFrom::Start(40))?;
        file.write_all(&data_len.to_le_bytes())?;
        file.flush()?;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(())
}

/// Bit-exact integer sample packing from Symphonia's planar `AudioBufferRef` into interleaved
/// little-endian hardware integer PCM bytes.
///
/// No floating-point math, no scaling, no dithering, and no bit truncation is performed
/// on integer lossless sources.
pub fn pack_audio_buffer_bit_exact(
    buf: &AudioBufferRef<'_>,
    source_bit_depth: u8,
    target: BitPerfectPcmFormat,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    pack_audio_buffer_bit_exact_into(buf, source_bit_depth, target, &mut out)?;
    Ok(out)
}

#[inline]
fn write_float_sample(out: &mut Vec<u8>, sample: f64, target: BitPerfectPcmFormat) {
    let clamped = sample.clamp(-1.0, 1.0);
    match target {
        BitPerfectPcmFormat::S16Le => {
            let s = (clamped * 32_767.0).round() as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
        BitPerfectPcmFormat::S24_3Le => {
            let s = (clamped * 8_388_607.0).round() as i32;
            let bytes = s.to_le_bytes();
            out.extend_from_slice(&bytes[0..3]);
        }
        BitPerfectPcmFormat::S24In32LowLe => {
            let s = (clamped * 8_388_607.0).round() as i32;
            out.extend_from_slice(&s.to_le_bytes());
        }
        BitPerfectPcmFormat::S24In32HighLe => {
            let s = ((clamped * 8_388_607.0).round() as i32) << 8;
            out.extend_from_slice(&s.to_le_bytes());
        }
        BitPerfectPcmFormat::S32Le => {
            let s = (clamped * 2_147_483_647.0).round() as i32;
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
}

pub fn pack_audio_buffer_bit_exact_into(
    buf: &AudioBufferRef<'_>,
    source_bit_depth: u8,
    target: BitPerfectPcmFormat,
    out: &mut Vec<u8>,
) -> Result<()> {
    let frames = buf.frames();
    let channels = buf.spec().channels.count();
    let needed = frames * channels * target.bytes_per_sample();
    out.clear();
    if out.capacity() < needed {
        out.reserve(needed - out.capacity());
    }

    match buf {
        AudioBufferRef::S16(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    let s = b.chan(ch)[f];
                    write_signed_sample_bit_exact(out, s as i32, 16, target)?;
                }
            }
        }
        AudioBufferRef::S24(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    let s = b.chan(ch)[f].inner();
                    write_signed_sample_bit_exact(out, s, 24, target)?;
                }
            }
        }
        AudioBufferRef::S32(b) => {
            // Symphonia's FLAC/ALAC decoders emit 8..32-bit samples inside `AudioBufferRef::S32`
            // left-shifted to fill the top bits of `i32`.
            if source_bit_depth == 0 || source_bit_depth > 32 {
                return Err(ResonanceError::Decode(format!(
                    "invalid integer source bit depth: {source_bit_depth}"
                )));
            }
            let shift = 32 - source_bit_depth;
            for f in 0..frames {
                for ch in 0..channels {
                    let raw = b.chan(ch)[f];
                    let native = if shift > 0 { raw >> shift } else { raw };
                    write_signed_sample_bit_exact(out, native, source_bit_depth, target)?;
                }
            }
        }
        AudioBufferRef::U8(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    let s = ((b.chan(ch)[f] as i16) - 128) << 8;
                    write_signed_sample_bit_exact(out, s as i32, 16, target)?;
                }
            }
        }
        AudioBufferRef::U16(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    let s = (b.chan(ch)[f] as i32) - 32_768;
                    write_signed_sample_bit_exact(out, s, 16, target)?;
                }
            }
        }
        AudioBufferRef::U24(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    let s = (b.chan(ch)[f].inner() as i32) - 8_388_608;
                    write_signed_sample_bit_exact(out, s, 24, target)?;
                }
            }
        }
        AudioBufferRef::S8(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    let s = (b.chan(ch)[f] as i32) << 8;
                    write_signed_sample_bit_exact(out, s, 16, target)?;
                }
            }
        }
        AudioBufferRef::F32(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    write_float_sample(out, b.chan(ch)[f] as f64, target);
                }
            }
        }
        AudioBufferRef::F64(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    write_float_sample(out, b.chan(ch)[f], target);
                }
            }
        }
        AudioBufferRef::U32(b) => {
            for f in 0..frames {
                for ch in 0..channels {
                    let s = b.chan(ch)[f].wrapping_sub(0x8000_0000) as i32;
                    write_signed_sample_bit_exact(out, s, 32, target)?;
                }
            }
        }
    }

    Ok(())
}

/// Write a single signed native integer sample (`src_bits` wide, sign-extended in `i32`)
/// into `out` in `target` format with zero loss of precision.
#[inline]
fn write_signed_sample_bit_exact(
    out: &mut Vec<u8>,
    sample: i32,
    src_bits: u8,
    target: BitPerfectPcmFormat,
) -> Result<()> {
    if src_bits == 0 || src_bits > 32 {
        return Err(ResonanceError::Decode(format!(
            "invalid integer sample bit depth: {src_bits}"
        )));
    }
    match target {
        BitPerfectPcmFormat::S16Le => {
            if src_bits > 16 {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "cannot pack {src_bits}-bit sample into S16_LE without truncation"
                )));
            }
            let shifted = sample << (16 - src_bits);
            let s = (shifted as i16).to_le_bytes();
            out.extend_from_slice(&s);
        }
        BitPerfectPcmFormat::S24_3Le => {
            if src_bits > 24 {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "cannot pack {src_bits}-bit sample into S24_3LE without truncation"
                )));
            }
            let shifted = sample << (24 - src_bits);
            let b = shifted.to_le_bytes();
            out.extend_from_slice(&b[0..3]);
        }
        BitPerfectPcmFormat::S24In32LowLe => {
            if src_bits > 24 {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "cannot pack {src_bits}-bit sample into S24_LE without truncation"
                )));
            }
            let shifted = sample << (24 - src_bits);
            out.extend_from_slice(&shifted.to_le_bytes());
        }
        BitPerfectPcmFormat::S24In32HighLe => {
            if src_bits > 24 {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "cannot pack {src_bits}-bit sample into S24-in-S32_LE without truncation"
                )));
            }
            let shifted = sample << (32 - src_bits);
            out.extend_from_slice(&shifted.to_le_bytes());
        }
        BitPerfectPcmFormat::S32Le => {
            let shifted = sample << (32 - src_bits);
            out.extend_from_slice(&shifted.to_le_bytes());
        }
    }
    Ok(())
}

/// Bit-exact lossless container unpacker: decodes a lossless integer file (e.g. FLAC or ALAC)
/// into an uncompressed RIFF/WAV byte stream at the exact native sample rate,
/// native bit depth (16/24/32), and channel count with zero resampling or DSP.
///
/// Refuses lossy codecs and floating-point PCM sources.
pub fn unpack_file_to_bit_perfect_wav<W: Write>(
    path: &Path,
    writer: W,
) -> Result<AudioFormatSpec> {
    let decoder = BitPerfectDecoder::open(path)?;
    unpack_decoder_to_bit_perfect_wav(decoder, writer)
}

/// Bit-exact lossless container unpack from raw unmodified audio bytes into uncompressed linear
/// integer PCM WAV at the exact native sample rate, bit depth, and channel count.
pub fn unpack_bytes_to_bit_perfect_wav<W: Write>(
    bytes: Vec<u8>,
    codec: AudioCodec,
    label: &str,
    writer: W,
) -> Result<AudioFormatSpec> {
    let decoder = BitPerfectDecoder::open_bytes(bytes, codec, label)?;
    unpack_decoder_to_bit_perfect_wav(decoder, writer)
}

fn unpack_decoder_to_bit_perfect_wav<W: Write>(
    mut decoder: BitPerfectDecoder,
    mut writer: W,
) -> Result<AudioFormatSpec> {
    if !decoder.is_bit_exact_integer_source() {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "cannot unpack non-integer or lossy source ({}) as bit-perfect linear integer WAV",
            decoder.spec.codec.display_name()
        )));
    }

    let spec = decoder.spec.clone();

    let pcm_fmt = match spec.bit_depth {
        1..=16 => BitPerfectPcmFormat::S16Le,
        17..=24 => BitPerfectPcmFormat::S24_3Le,
        25..=32 => BitPerfectPcmFormat::S32Le,
        other => {
            return Err(ResonanceError::UnsupportedFormat(format!(
                "unsupported integer PCM bit depth: {other}"
            )));
        }
    };

    let bits_per_sample = pcm_fmt.significant_bits() as u16;
    let bytes_per_sample = pcm_fmt.bytes_per_sample() as u16;
    let channels = spec.channels as u16;
    let block_align = channels * bytes_per_sample;
    let byte_rate = spec.sample_rate * block_align as u32;

    let mut pcm_data = Vec::new();
    while let Some(pkt) = decoder.next_packet(pcm_fmt)? {
        pcm_data.extend_from_slice(&pkt.bytes);
    }

    if !decoder.is_bit_exact_integer_source() {
        return Err(ResonanceError::BitPerfectBlocked(
            "source emitted floating-point packets during bit-perfect WAV unpack".into(),
        ));
    }

    let data_size = u32::try_from(pcm_data.len()).unwrap_or(u32::MAX - 36);
    let riff_size = data_size.saturating_add(36);

    writer.write_all(b"RIFF")?;
    writer.write_all(&riff_size.to_le_bytes())?;
    writer.write_all(b"WAVE")?;
    writer.write_all(b"fmt ")?;
    writer.write_all(&16u32.to_le_bytes())?;
    writer.write_all(&1u16.to_le_bytes())?;
    writer.write_all(&channels.to_le_bytes())?;
    writer.write_all(&spec.sample_rate.to_le_bytes())?;
    writer.write_all(&byte_rate.to_le_bytes())?;
    writer.write_all(&block_align.to_le_bytes())?;
    writer.write_all(&bits_per_sample.to_le_bytes())?;
    writer.write_all(b"data")?;
    writer.write_all(&data_size.to_le_bytes())?;
    writer.write_all(&pcm_data)?;
    writer.flush()?;

    Ok(AudioFormatSpec {
        codec: AudioCodec::Wav,
        sample_rate: spec.sample_rate,
        bit_depth: bits_per_sample as u8,
        channels: spec.channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_wav_with_samples_16(path: &Path, sample_rate: u32, samples: &[i16]) {
        let channels: u16 = 2;
        let bits: u16 = 16;
        let data_size = (samples.len() * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, buf).unwrap();
    }

    fn write_wav_with_samples_24(path: &Path, sample_rate: u32, samples: &[i32]) {
        let channels: u16 = 2;
        let bits: u16 = 24;
        let data_size = (samples.len() * 3) as u32;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * 6).to_le_bytes());
        buf.extend_from_slice(&6u16.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for s in samples {
            let b = s.to_le_bytes();
            buf.extend_from_slice(&b[0..3]);
        }
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn test_bit_exact_16bit_decode_every_sample_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bitexact_16_44100.wav");
        // Extreme & arbitrary 16-bit values including MIN, MAX, -1, 0, +1, odd bit patterns
        let expected: Vec<i16> = vec![
            i16::MIN,
            i16::MAX,
            -1,
            0,
            1,
            0x5555,
            -0x2AAA,
            12345,
            -23456,
            32766,
            -32767,
            42,
        ];
        write_wav_with_samples_16(&path, 44_100, &expected);

        let mut dec = BitPerfectDecoder::open(&path).unwrap();
        assert_eq!(dec.spec.sample_rate, 44_100);
        assert_eq!(dec.spec.bit_depth, 16);

        let mut got_bytes = Vec::new();
        while let Some(pkt) = dec.next_packet(BitPerfectPcmFormat::S16Le).unwrap() {
            got_bytes.extend_from_slice(&pkt.bytes);
        }

        let got: Vec<i16> = got_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();
        assert_eq!(got, expected, "16-bit samples MUST be bit-for-bit identical");
    }

    #[test]
    fn test_bit_exact_24bit_decode_and_truncation_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bitexact_24_192000.wav");
        let expected: Vec<i32> = vec![
            -8_388_608, // 24-bit signed min
            8_388_607,  // 24-bit signed max
            0x123456,
            -0x123456,
            1,
            -1,
            0,
            0x55AA33,
        ];
        write_wav_with_samples_24(&path, 192_000, &expected);

        // Refusal check: trying to output 24-bit source to 16-bit S16Le must be blocked
        let mut dec_blocked = BitPerfectDecoder::open(&path).unwrap();
        let err = dec_blocked
            .next_packet(BitPerfectPcmFormat::S16Le)
            .unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));

        // Bit-exact packed 24-bit S24_3LE verification
        let mut dec = BitPerfectDecoder::open(&path).unwrap();
        assert_eq!(dec.spec.sample_rate, 192_000);
        assert_eq!(dec.spec.bit_depth, 24);
        let mut got_bytes = Vec::new();
        while let Some(pkt) = dec.next_packet(BitPerfectPcmFormat::S24_3Le).unwrap() {
            got_bytes.extend_from_slice(&pkt.bytes);
        }
        let got: Vec<i32> = got_bytes
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| {
                // Sign-extend 24-bit LE to i32
                let sign = if c[2] & 0x80 != 0 { 0xFF } else { 0x00 };
                i32::from_le_bytes([c[0], c[1], c[2], sign])
            })
            .collect();
        assert_eq!(got, expected, "24-bit samples MUST be bit-for-bit identical");

        // Bit-exact 24-bit MSB-aligned in 32-bit word (ALSA S32_LE for USB DACs)
        let mut dec32 = BitPerfectDecoder::open(&path).unwrap();
        let mut got_32 = Vec::new();
        while let Some(pkt) = dec32.next_packet(BitPerfectPcmFormat::S24In32HighLe).unwrap() {
            got_32.extend_from_slice(&pkt.bytes);
        }
        let unpacked_from_32: Vec<i32> = got_32
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| {
                // Lowest 8 bits must be zero padding
                assert_eq!(c[0], 0, "LSB padding byte must be strictly zero");
                i32::from_le_bytes(*c) >> 8
            })
            .collect();
        assert_eq!(unpacked_from_32, expected);
    }

    #[test]
    fn test_bit_exact_lossless_wav_unpacker() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("src_24_96.wav");
        let expected: Vec<i32> = vec![0x7F0001, -0x7F0001, 0x010203, -0x040506];
        write_wav_with_samples_24(&path, 96_000, &expected);

        let mut wav_out = Vec::new();
        let out_spec = unpack_file_to_bit_perfect_wav(&path, &mut wav_out).unwrap();
        assert_eq!(out_spec.sample_rate, 96_000);
        assert_eq!(out_spec.bit_depth, 24);
        assert_eq!(out_spec.channels, 2);
        // Header is 44 bytes; payload must match the source file byte-for-byte
        let original = std::fs::read(&path).unwrap();
        assert_eq!(wav_out, original);
    }

    #[test]
    fn test_bit_exact_24bit_decode_from_remote_stream_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("remote_24_192.wav");
        let expected: Vec<i32> = vec![-8_388_608, 8_388_607, 0x334455, -0x667788, 1, -1, 0, 42];
        write_wav_with_samples_24(&path, 192_000, &expected);

        // Simulate bytes fetched over HTTP from a remote resonance-server
        let wire_bytes = std::fs::read(&path).unwrap();
        let mut dec =
            BitPerfectDecoder::open_bytes(wire_bytes, AudioCodec::Wav, "http://server/track.wav")
                .unwrap();
        assert_eq!(dec.spec.sample_rate, 192_000);
        assert_eq!(dec.spec.bit_depth, 24);

        let mut got_bytes = Vec::new();
        while let Some(pkt) = dec.next_packet(BitPerfectPcmFormat::S24_3Le).unwrap() {
            got_bytes.extend_from_slice(&pkt.bytes);
        }
        let got: Vec<i32> = got_bytes
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| {
                let sign = if c[2] & 0x80 != 0 { 0xFF } else { 0x00 };
                i32::from_le_bytes([c[0], c[1], c[2], sign])
            })
            .collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn test_parse_alac_magic_cookie_raw_and_atom_24bit_96k() {
        let mut cfg = [0u8; 24];
        cfg[0..4].copy_from_slice(&4096u32.to_be_bytes());
        cfg[5] = 24; // bitDepth
        cfg[9] = 2; // channels
        cfg[20..24].copy_from_slice(&96_000u32.to_be_bytes());
        assert_eq!(parse_alac_magic_cookie(&cfg), Some((96_000, 24, 2)));

        let mut full_atom = Vec::with_capacity(36);
        full_atom.extend_from_slice(&36u32.to_be_bytes());
        full_atom.extend_from_slice(b"alac");
        full_atom.extend_from_slice(&0u32.to_be_bytes());
        full_atom.extend_from_slice(&cfg);
        assert_eq!(parse_alac_magic_cookie(&full_atom), Some((96_000, 24, 2)));

        assert_eq!(parse_alac_magic_cookie(&[0u8; 10]), None);
    }

    fn write_float_wav(path: &Path, sample_rate: u32, bits: u16, data: &[u8]) {
        let channels: u16 = 2;
        let block_align = channels * (bits / 8);
        let byte_rate = sample_rate * block_align as u32;
        let data_size = data.len() as u32;
        let mut buf = Vec::with_capacity(44 + data.len());
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.extend_from_slice(data);
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn test_float_wav_marked_non_bit_exact_and_f64_packs_without_crashing() {
        let tmp = tempfile::tempdir().unwrap();

        let p32 = tmp.path().join("float32.wav");
        let mut d32 = Vec::new();
        for s in [0.0f32, 0.5, -0.5, 1.0, -1.0, 0.25] {
            d32.extend_from_slice(&s.to_le_bytes());
        }
        write_float_wav(&p32, 48_000, 32, &d32);

        let mut dec32 = BitPerfectDecoder::open(&p32).unwrap();
        assert!(dec32.is_float_source());
        assert!(!dec32.is_bit_exact_integer_source());
        let pkt32 = dec32.next_packet(BitPerfectPcmFormat::S16Le).unwrap().unwrap();
        assert!(!pkt32.bytes.is_empty());
        assert!(matches!(
            unpack_file_to_bit_perfect_wav(&p32, Vec::new()),
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        let p64 = tmp.path().join("float64.wav");
        let mut d64 = Vec::new();
        for s in [0.0f64, 0.5, -0.5, 1.0, -1.0, 0.25] {
            d64.extend_from_slice(&s.to_le_bytes());
        }
        write_float_wav(&p64, 48_000, 64, &d64);

        let mut dec64 = BitPerfectDecoder::open(&p64).unwrap();
        assert!(dec64.is_float_source());
        assert!(!dec64.is_bit_exact_integer_source());
        // Packing f64 into S16Le and S24_3Le must convert cleanly rather than failing bit-depth check
        let pkt64 = dec64.next_packet(BitPerfectPcmFormat::S16Le).unwrap().unwrap();
        assert_eq!(pkt64.bytes.len(), 6 * 2);
        let mut dec64_24 = BitPerfectDecoder::open(&p64).unwrap();
        let pkt64_24 = dec64_24.next_packet(BitPerfectPcmFormat::S24_3Le).unwrap().unwrap();
        assert_eq!(pkt64_24.bytes.len(), 6 * 3);
    }

    #[test]
    fn test_sub_16bit_integer_shift_and_zero_bit_guard() {
        let mut out = Vec::new();
        // 12-bit signed max (+2047 = 0x7FF) shifted left by 4 fills top 12 MSBs of S16Le (0x7FF0)
        write_signed_sample_bit_exact(&mut out, 0x07FF, 12, BitPerfectPcmFormat::S16Le).unwrap();
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 0x7FF0);

        let mut bad = Vec::new();
        assert!(write_signed_sample_bit_exact(&mut bad, 0, 0, BitPerfectPcmFormat::S16Le).is_err());
    }

    #[test]
    fn test_ulaw_wav_classified_as_non_lossless() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ulaw.wav");
        let channels: u16 = 1;
        let sample_rate: u32 = 8_000;
        let data = [0xFFu8; 32];
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(38 + data.len() as u32).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&18u32.to_le_bytes());
        buf.extend_from_slice(&7u16.to_le_bytes()); // WAVE_FORMAT_MULAW
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&8u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // cbSize
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&data);
        std::fs::write(&path, buf).unwrap();

        let dec = BitPerfectDecoder::open(&path).unwrap();
        assert!(!dec.spec.is_lossless());
        assert!(!dec.is_bit_exact_integer_source());
    }

    #[test]
    fn test_finalize_wav_header_sizes_enables_mid_track_seek() {
        let channels: u16 = 2;
        let sample_rate: u32 = 44_100;
        let bits_per_sample: u16 = 16;
        let total_frames = sample_rate as usize * 3;
        let mut wav = build_pcm_wav_header(channels, sample_rate, bits_per_sample, None).to_vec();
        wav.reserve(total_frames * 4);
        for frame in 0..total_frames {
            let val = (frame % 2000) as i16;
            wav.extend_from_slice(&val.to_le_bytes());
            wav.extend_from_slice(&(-val).to_le_bytes());
        }
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 0xFFFF_FFFF);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 0xFFFF_FFFF);

        finalize_wav_header_sizes(&mut wav);
        let expected_data = (total_frames * 4) as u32;
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), expected_data);
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), expected_data + 36);

        let mut dec = BitPerfectDecoder::open_bytes(wav, AudioCodec::Wav, "dsp.wav").unwrap();
        dec.seek_ms(1_500).unwrap();
        let landed_ms = (dec.frames_decoded * 1_000) / u64::from(sample_rate);
        assert!(
            (1_400..=1_600).contains(&landed_ms),
            "expected seek near 1500 ms, got {landed_ms} ms"
        );
        let pkt = dec.next_packet(BitPerfectPcmFormat::S16Le).unwrap().unwrap();
        assert!(!pkt.bytes.is_empty());
    }

    #[test]
    fn test_progressive_media_source_streams_before_eof_and_cancels_on_drop() {
        let channels: u16 = 2;
        let sample_rate: u32 = 44_100;
        let bits_per_sample: u16 = 16;
        let total_frames = sample_rate as usize * 2;
        let data_len = (total_frames * 4) as u32;
        let mut wav =
            build_pcm_wav_header(channels, sample_rate, bits_per_sample, Some(data_len)).to_vec();
        wav.reserve(total_frames * 4);
        for frame in 0..total_frames {
            let val = (frame % 1000) as i16;
            wav.extend_from_slice(&val.to_le_bytes());
            wav.extend_from_slice(&(-val).to_le_bytes());
        }

        // Start with unknown Content-Length (as chunked /dsp.wav does) and feed only the first 24 KB.
        let (writer, source) = ProgressiveMediaSource::new_pair(None);
        assert!(writer.push_chunk(&wav[..24 * 1024]));
        assert!(source.is_seekable(), "WAV RIFF size in header must make stream seekable immediately");
        assert_eq!(source.byte_len(), Some(wav.len() as u64));

        // Probe and decode the first PCM packet BEFORE the remaining 90%+ of the file is pushed!
        let mut dec = BitPerfectDecoder::open_media_source(
            Box::new(source),
            Some("wav"),
            AudioCodec::Wav,
            "progressive.wav",
        )
        .unwrap();
        let pkt = dec.next_packet(BitPerfectPcmFormat::S16Le).unwrap().unwrap();
        assert!(!pkt.bytes.is_empty());
        assert!(!writer.is_cancelled());

        // Dropping the decoder (e.g. user clicked Next) must immediately signal cancellation to the writer.
        drop(dec);
        assert!(writer.is_cancelled());
        assert!(!writer.push_chunk(&wav[24 * 1024..32 * 1024]));
    }

    #[test]
    fn test_decoder_rejects_zero_sample_rate_and_zero_channels_wav() {
        for (channels, sample_rate) in [(2u16, 0u32), (0u16, 44_100u32), (0u16, 0u32)] {
            let mut wav = build_pcm_wav_header(channels, sample_rate, 16, Some(16)).to_vec();
            wav.extend_from_slice(&[0u8; 16]);
            let res = BitPerfectDecoder::open_bytes(wav, AudioCodec::Wav, "corrupt.wav");
            assert!(
                res.is_err(),
                "expected clean error for corrupt WAV (channels={channels}, sample_rate={sample_rate})"
            );
        }
    }

    #[test]
    fn test_progressive_media_source_cancel_unblocks_reader_and_spills_to_tempfile() {
        // 1. Cancel handle unblocks a reader thread waiting on an idle writer immediately.
        let (writer, mut source) = ProgressiveMediaSource::new_pair_with_limits(
            None,
            64,
            4096,
            std::time::Duration::from_secs(5),
        );
        let cancel = source.cancel_handle();
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 32];
            source.read(&mut buf)
        });
        std::thread::sleep(std::time::Duration::from_millis(25));
        let t0 = std::time::Instant::now();
        cancel.cancel();
        let read_res = reader_thread.join().unwrap().unwrap();
        assert_eq!(read_res, 0);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "cancel() must wake blocked reader immediately"
        );
        assert!(writer.is_cancelled());
        assert!(!writer.push_chunk(b"late bytes"));

        // 2. Transparent spill from RAM to temp file preserves exact bytes and random seeks.
        let (writer, mut source) = ProgressiveMediaSource::new_pair_with_limits(
            None,
            64,
            512,
            std::time::Duration::from_secs(2),
        );
        let payload: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        assert!(writer.push_chunk(&payload[..48]));
        assert!(!source.is_file_backed());
        assert!(writer.push_chunk(&payload[48..200]));
        assert!(source.is_file_backed(), "stream above threshold must spill to temp file");
        assert!(writer.push_chunk(&payload[200..]));
        writer.finish();

        let mut read_back = Vec::new();
        source.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, payload);

        // Seek back into the spilled file and verify exact slice.
        source.seek(SeekFrom::Start(120)).unwrap();
        let mut mid = [0u8; 32];
        source.read_exact(&mut mid).unwrap();
        assert_eq!(&mid[..], &payload[120..152]);

        // 3. Exceeding max_stream_bytes fails cleanly without unbounded allocation.
        let (writer, mut source) = ProgressiveMediaSource::new_pair_with_limits(
            None,
            64,
            128,
            std::time::Duration::from_secs(2),
        );
        assert!(writer.push_chunk(&[1u8; 80]));
        assert!(!writer.push_chunk(&[2u8; 80]));
        let mut sink = Vec::new();
        let err = source.read_to_end(&mut sink).unwrap_err();
        assert!(err.to_string().contains("exceeded maximum allowed size"));

        // 4. Stalled writer triggers TimedOut instead of hanging forever.
        let (_writer, mut source) = ProgressiveMediaSource::new_pair_with_limits(
            None,
            64,
            512,
            std::time::Duration::from_millis(40),
        );
        let mut buf = [0u8; 16];
        let err = source.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}
