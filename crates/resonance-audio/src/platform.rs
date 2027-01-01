//! Cross-platform hardware audio output abstraction and strict bit-perfect format negotiation.

use resonance_core::{
    AudioFormatSpec, BitPerfectPcmFormat, DeviceCapabilities, RendererKind, ResonanceError, Result,
};
use std::sync::{Arc, Mutex};

/// A discovered physical local audio output device capable of exclusive bit-perfect playback.
#[derive(Debug, Clone)]
pub struct HardwareOutputDevice {
    pub id: String,
    pub hw_device_path: String,
    pub name: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub renderer_kind: RendererKind,
    pub capabilities: DeviceCapabilities,
    pub supported_pcm_formats: Vec<BitPerfectPcmFormat>,
}

/// Trait implemented by every local hardware audio sink.
pub trait HardwareSink: Send {
    fn negotiated_format(&self) -> BitPerfectPcmFormat;
    fn locked_sample_rate(&self) -> u32;
    fn device_description(&self) -> String;
    /// Returns `true` only when the sink has verified direct hardware exclusive access
    /// bypassing OS software mixers.
    fn is_verified_exclusive(&self) -> bool;
    /// Returns `true` only when no OS or hardware mixer attenuation/mute is active on the endpoint.
    fn is_unity_volume(&self) -> bool {
        true
    }
    fn write_interleaved_bytes(&mut self, data: &[u8]) -> Result<()>;
    fn drain(&mut self) -> Result<()>;
    fn drop_immediately(&mut self) -> Result<()>;
    /// Flush queued hardware samples and re-arm the sink for immediate reuse without closing
    /// the exclusive DAC handle. Backends that cannot safely reuse return an error and fall back
    /// to closing and reopening.
    fn flush_for_reuse(&mut self) -> Result<()> {
        Err(ResonanceError::AudioHardware(
            "sink reuse not supported on this backend".into(),
        ))
    }
    /// Frames currently buffered in the OS/hardware DMA ring waiting to reach the DAC output.
    fn queued_delay_frames(&self) -> Option<u64> {
        None
    }
    /// Nominal delay in milliseconds from the first PCM write on a prepared sink until
    /// sample 0 reaches the DAC output.
    fn startup_latency_ms(&self) -> u32 {
        18
    }
}

/// Choose the tightest bit-exact hardware integer PCM format supported by the DAC
/// that preserves every single bit of `source_bit_depth` without truncation.
pub fn negotiate_bit_perfect_format(
    source_bit_depth: u8,
    hardware_formats: &[BitPerfectPcmFormat],
) -> Result<BitPerfectPcmFormat> {
    let preference_order: &[BitPerfectPcmFormat] = match source_bit_depth {
        1..=16 => &[
            BitPerfectPcmFormat::S16Le,
            BitPerfectPcmFormat::S24_3Le,
            BitPerfectPcmFormat::S24In32LowLe,
            BitPerfectPcmFormat::S24In32HighLe,
            BitPerfectPcmFormat::S32Le,
        ],
        17..=24 => &[
            BitPerfectPcmFormat::S24_3Le,
            BitPerfectPcmFormat::S24In32LowLe,
            BitPerfectPcmFormat::S24In32HighLe,
            BitPerfectPcmFormat::S32Le,
        ],
        25..=32 => &[BitPerfectPcmFormat::S32Le],
        other => {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "unsupported source PCM bit depth: {other}"
            )));
        }
    };

    for candidate in preference_order {
        if hardware_formats.contains(candidate) && candidate.preserves_bit_depth(source_bit_depth) {
            return Ok(*candidate);
        }
    }

    Err(ResonanceError::BitPerfectBlocked(format!(
        "DAC supports {:?}, none of which can transport {source_bit_depth}-bit PCM without bit truncation",
        hardware_formats
    )))
}

/// Enumerate all physical local hardware DACs on the current operating system.
pub fn enumerate_local_hardware_devices() -> Vec<HardwareOutputDevice> {
    #[cfg(target_os = "linux")]
    {
        crate::alsa_backend::enumerate_alsa_hardware_devices()
    }

    #[cfg(target_os = "macos")]
    {
        crate::coreaudio_backend::enumerate_coreaudio_hardware_devices()
    }

    #[cfg(target_os = "windows")]
    {
        crate::wasapi_backend::enumerate_wasapi_hardware_devices()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Open an exclusive bit-perfect hardware sink for `hw_device_path` locked to `spec`.
pub fn open_hardware_sink(
    hw_device_path: &str,
    spec: &AudioFormatSpec,
    require_exclusive: bool,
) -> Result<Box<dyn HardwareSink>> {
    #[cfg(test)]
    if let Some(rest) = hw_device_path.strip_prefix("null://") {
        let verified_exclusive = !rest.starts_with("shared");
        let unity_volume = !rest.starts_with("attenuated");
        let paced = rest.starts_with("paced");
        if require_exclusive && !verified_exclusive {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "refusing non-exclusive test sink '{hw_device_path}'"
            )));
        }
        let mut sink = NullBitPerfectSink::new(
            spec.clone(),
            &[
                BitPerfectPcmFormat::S16Le,
                BitPerfectPcmFormat::S24_3Le,
                BitPerfectPcmFormat::S32Le,
            ],
        )?;
        sink.verified_exclusive = verified_exclusive;
        sink.unity_volume = unity_volume;
        sink.paced = paced;
        return Ok(Box::new(sink));
    }

    #[cfg(target_os = "linux")]
    {
        let sink =
            crate::alsa_backend::AlsaExclusiveSink::open(hw_device_path, spec, require_exclusive)?;
        Ok(Box::new(sink))
    }

    #[cfg(target_os = "macos")]
    {
        let sink = crate::coreaudio_backend::CoreAudioExclusiveSink::open(
            hw_device_path,
            spec,
            require_exclusive,
        )?;
        Ok(Box::new(sink))
    }

    #[cfg(target_os = "windows")]
    {
        let sink = crate::wasapi_backend::WasapiExclusiveSink::open(
            hw_device_path,
            spec,
            require_exclusive,
        )?;
        Ok(Box::new(sink))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (hw_device_path, spec, require_exclusive);
        Err(ResonanceError::AudioHardware(
            "exclusive local hardware backend is supported on Linux (ALSA), macOS (CoreAudio Hog/Integer), and Windows (WASAPI Exclusive)".to_string(),
        ))
    }
}

/// In-memory bit-exact hardware sink used for automated verification tests.
/// Captures every raw byte sent to the DAC so tests can assert bit-for-bit equality.
pub struct NullBitPerfectSink {
    pub captured: Arc<Mutex<Vec<u8>>>,
    pub spec: AudioFormatSpec,
    pub format: BitPerfectPcmFormat,
    pub verified_exclusive: bool,
    pub unity_volume: bool,
    pub paced: bool,
    next_write_deadline: Option<std::time::Instant>,
}

impl NullBitPerfectSink {
    pub fn new(spec: AudioFormatSpec, supported_formats: &[BitPerfectPcmFormat]) -> Result<Self> {
        let format = negotiate_bit_perfect_format(spec.bit_depth, supported_formats)?;
        Ok(Self {
            captured: Arc::new(Mutex::new(Vec::new())),
            spec,
            format,
            verified_exclusive: true,
            unity_volume: true,
            paced: false,
            next_write_deadline: None,
        })
    }
}

impl HardwareSink for NullBitPerfectSink {
    fn negotiated_format(&self) -> BitPerfectPcmFormat {
        self.format
    }

    fn locked_sample_rate(&self) -> u32 {
        self.spec.sample_rate
    }

    fn device_description(&self) -> String {
        format!(
            "Reference Sink ({}, {} Hz, {})",
            self.format,
            self.spec.sample_rate,
            if self.verified_exclusive {
                "exclusive"
            } else {
                "shared"
            }
        )
    }

    fn is_verified_exclusive(&self) -> bool {
        self.verified_exclusive
    }

    fn is_unity_volume(&self) -> bool {
        self.unity_volume
    }

    fn write_interleaved_bytes(&mut self, data: &[u8]) -> Result<()> {
        if self.paced {
            let frame_bytes =
                (self.format.bytes_per_sample() * self.spec.channels.max(1) as usize).max(1);
            let frames = (data.len() / frame_bytes) as u128;
            let sr = self.spec.sample_rate.max(1) as u128;
            let slice_dur = std::time::Duration::from_nanos(((frames * 1_000_000_000) / sr) as u64);
            let now = std::time::Instant::now();
            let base = self.next_write_deadline.unwrap_or(now).max(now);
            let deadline = base + slice_dur;
            self.next_write_deadline = Some(deadline);
            if let Some(wait) = deadline.checked_duration_since(now)
                && !wait.is_zero()
            {
                std::thread::sleep(wait);
            }
        } else if let Ok(mut guard) = self.captured.lock() {
            guard.extend_from_slice(data);
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        self.next_write_deadline = None;
        Ok(())
    }

    fn drop_immediately(&mut self) -> Result<()> {
        self.next_write_deadline = None;
        Ok(())
    }

    fn flush_for_reuse(&mut self) -> Result<()> {
        self.next_write_deadline = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_negotiation_never_truncates() {
        // DAC only supports 16-bit -> must block 24-bit source
        let err = negotiate_bit_perfect_format(24, &[BitPerfectPcmFormat::S16Le]).unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));

        // DAC supports S32_LE (common for XMOS USB DACs) -> picks S24In32HighLe for 24-bit
        let fmt = negotiate_bit_perfect_format(
            24,
            &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S24In32HighLe, BitPerfectPcmFormat::S32Le],
        )
        .unwrap();
        assert_eq!(fmt, BitPerfectPcmFormat::S24In32HighLe);

        // DAC supports S16Le and S32Le -> picks tightest S16Le for 16-bit CD audio
        let fmt16 = negotiate_bit_perfect_format(
            16,
            &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S32Le],
        )
        .unwrap();
        assert_eq!(fmt16, BitPerfectPcmFormat::S16Le);
    }
}
