//! Linux direct hardware ALSA exclusive output backend (`hw:X,Y`).
//!
//! Bit-perfect playback to audiophile USB/PCIe/I2S DACs on Linux:
//! - Opens the raw kernel ALSA hardware device (`hw:card,dev`) directly — never `default`,
//!   `plughw`, `dmix`, PulseAudio, or PipeWire software mixers.
//! - Calls `HwParams::set_rate_resample(false)` so `libasound` can never silently resample.
//! - Locks the DAC hardware clock to the exact native sample rate of every track and verifies
//!   `get_rate() == requested_rate`; refuses playback if the DAC cannot lock natively.
//! - Negotiates exact integer PCM format (`S16_LE`, `S24_3LE`, `S24_LE`, `S32_LE`) preserving
//!   every single source bit with zero truncation and zero software volume scaling.

use alsa::card::Iter as CardIter;
use alsa::ctl::{Ctl, DeviceIter};
use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use resonance_core::{
    AudioCodec, AudioFormatSpec, BitPerfectPcmFormat, DeviceCapabilities, RendererKind,
    ResonanceError, Result,
};
use std::ffi::CString;
use tracing::{debug, info, warn};

use crate::platform::{HardwareOutputDevice, HardwareSink, negotiate_bit_perfect_format};

/// Standard audiophile PCM sample rates probed on each hardware DAC.
const PROBE_SAMPLE_RATES: &[u32] = &[
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
];

/// Enumerate all physical ALSA hardware playback devices (`hw:card,device`).
pub fn enumerate_alsa_hardware_devices() -> Vec<HardwareOutputDevice> {
    let mut devices = Vec::new();

    for card_res in CardIter::new() {
        let Ok(card) = card_res else { continue };
        let card_idx = card.get_index();
        let card_name = card
            .get_name()
            .unwrap_or_else(|_| format!("ALSA Card {card_idx}"));
        let card_long = card.get_longname().ok();

        let ctl_name = format!("hw:{card_idx}");
        let Ok(ctl) = Ctl::new(&ctl_name, false) else {
            continue;
        };

        for dev_idx in DeviceIter::new(&ctl) {
            let Ok(pcm_info) = ctl.pcm_info(dev_idx as u32, 0, Direction::Playback) else {
                continue;
            };
            let dev_name = pcm_info
                .get_name()
                .map(|s| s.to_string())
                .unwrap_or_else(|_| format!("Device {dev_idx}"));

            let hw_id = format!("hw:{card_idx},{dev_idx}");
            let display_name = format!("{card_name} — {dev_name} ({hw_id})");
            let (caps, supported_pcm_formats) = probe_hw_capabilities(&hw_id);

            devices.push(HardwareOutputDevice {
                id: format!("alsa:{hw_id}"),
                hw_device_path: hw_id,
                name: display_name,
                manufacturer: card_long.clone(),
                model: Some(dev_name),
                renderer_kind: RendererKind::LocalAlsa,
                capabilities: caps,
                supported_pcm_formats,
            });
        }
    }

    devices
}

/// Probe the exact native sample rates and integer PCM formats supported by `hw:X,Y`.
fn probe_hw_capabilities(hw_id: &str) -> (DeviceCapabilities, Vec<BitPerfectPcmFormat>) {
    let mut supported_rates = Vec::new();
    let mut supported_formats = Vec::new();
    let mut native_bit_depths = Vec::new();

    match PCM::new(hw_id, Direction::Playback, true) {
        Ok(pcm) => {
            if let Ok(hwp) = HwParams::any(&pcm) {
                let _ = hwp.set_rate_resample(false);

                for &rate in PROBE_SAMPLE_RATES {
                    if hwp.test_rate(rate).is_ok() {
                        supported_rates.push(rate);
                    }
                }

                let format_probes = [
                    (Format::S16LE, BitPerfectPcmFormat::S16Le, 16u8),
                    (Format::S243LE, BitPerfectPcmFormat::S24_3Le, 24u8),
                    (Format::S24LE, BitPerfectPcmFormat::S24In32LowLe, 24u8),
                    (Format::S32LE, BitPerfectPcmFormat::S32Le, 32u8),
                ];

                for (alsa_fmt, bp_fmt, bits) in format_probes {
                    if hwp.test_format(alsa_fmt).is_ok() {
                        supported_formats.push(bp_fmt);
                        if bp_fmt == BitPerfectPcmFormat::S32Le {
                            supported_formats.push(BitPerfectPcmFormat::S24In32HighLe);
                            if !native_bit_depths.contains(&24) {
                                native_bit_depths.push(24);
                            }
                        }
                        if !native_bit_depths.contains(&bits) {
                            native_bit_depths.push(bits);
                        }
                    }
                }
            }
        }
        Err(e) => {
            debug!(hw_id, error = %e, "could not open ALSA hw device for probing (may be busy)");
        }
    }

    native_bit_depths.sort_unstable();
    native_bit_depths.dedup();

    let max_sample_rate = supported_rates.iter().copied().max();
    let max_bit_depth = native_bit_depths.iter().copied().max();

    let caps = DeviceCapabilities {
        supported_codecs: vec![
            AudioCodec::Flac,
            AudioCodec::Alac,
            AudioCodec::Wav,
            AudioCodec::Aiff,
            AudioCodec::Mp3,
            AudioCodec::OggVorbis,
            AudioCodec::Aac,
        ],
        native_sample_rates: supported_rates,
        native_bit_depths,
        max_sample_rate,
        max_bit_depth,
        supports_gapless: true,
        supports_seek: true,
        supports_hardware_volume: false,
        exclusive_hardware_path: true,
        protocol_info: vec![format!("alsa-direct-exclusive:{hw_id}")],
    };

    (caps, supported_formats)
}

/// Verify that an opened ALSA PCM handle is backed directly by a kernel hardware driver
/// (`SND_PCM_TYPE_HW`) rather than a `plug`, `dmix`, `softvol`, or `ioplug` software alias.
fn is_direct_kernel_hardware_pcm(pcm: &PCM) -> bool {
    let has_card = pcm.info().map(|i| i.get_card() >= 0).unwrap_or(false);
    if !has_card {
        return false;
    }
    let Ok(mut out) = alsa::Output::buffer_open() else {
        return false;
    };
    if pcm.dump(&mut out).is_err() {
        return false;
    }
    let dump = out.to_string();
    dump.trim_start().starts_with("Hardware PCM")
}

/// Active ALSA hardware output sink locked to a specific native sample rate & format.
pub struct AlsaExclusiveSink {
    pcm: PCM,
    hw_id: String,
    spec: AudioFormatSpec,
    pcm_format: BitPerfectPcmFormat,
    frame_bytes: usize,
    verified_exclusive: bool,
    period_time_us: u32,
}

impl AlsaExclusiveSink {
    /// Open `hw_id` (must be a direct kernel `hw:` device in strict mode) in non-resampling mode
    /// locked to the exact native sample rate and bit depth of `spec`.
    pub fn open(hw_id: &str, spec: &AudioFormatSpec, require_exclusive: bool) -> Result<Self> {
        let is_hw_path = hw_id.starts_with("hw:");
        if require_exclusive && !is_hw_path {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "refusing non-exclusive ALSA device '{hw_id}': strict bit-perfect mode requires direct hardware 'hw:X,Y' to bypass OS mixers"
            )));
        }

        let pcm = PCM::new(hw_id, Direction::Playback, false).map_err(|e| {
            ResonanceError::AudioHardware(format!(
                "failed to open ALSA device '{hw_id}': {e} (is another app holding the DAC?)"
            ))
        })?;

        let verified_exclusive = is_hw_path && is_direct_kernel_hardware_pcm(&pcm);
        if require_exclusive && !verified_exclusive {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "refusing ALSA device '{hw_id}': PCM handle is not a direct kernel hardware device (possible plug/dmix/softvol/PipeWire alias)"
            )));
        }

        let (negotiated_fmt, alsa_fmt, period_time_us) = {
            let hwp = HwParams::any(&pcm).map_err(|e| {
                ResonanceError::AudioHardware(format!("ALSA hw_params_any failed: {e}"))
            })?;

            hwp.set_rate_resample(false).map_err(|e| {
                ResonanceError::BitPerfectBlocked(format!(
                    "failed to disable ALSA resampling on '{hw_id}': {e}"
                ))
            })?;

            hwp.set_access(Access::RWInterleaved).map_err(|e| {
                ResonanceError::AudioHardware(format!("ALSA interleaved access failed: {e}"))
            })?;

            // Constrain channels and exact sample rate before probing formats so DACs whose
            // integer format list depends on sample rate negotiate accurately.
            hwp.set_channels(spec.channels as u32).map_err(|e| {
                ResonanceError::BitPerfectBlocked(format!(
                    "DAC '{hw_id}' does not natively support {} channels: {e}",
                    spec.channels
                ))
            })?;

            hwp.set_rate(spec.sample_rate, ValueOr::Nearest)
                .map_err(|e| {
                    ResonanceError::BitPerfectBlocked(format!(
                        "DAC '{hw_id}' does not natively support {} Hz (refusing resampling): {e}",
                        spec.sample_rate
                    ))
                })?;

            let mut hw_formats = Vec::new();
            if hwp.test_format(Format::S16LE).is_ok() {
                hw_formats.push(BitPerfectPcmFormat::S16Le);
            }
            if hwp.test_format(Format::S243LE).is_ok() {
                hw_formats.push(BitPerfectPcmFormat::S24_3Le);
            }
            if hwp.test_format(Format::S24LE).is_ok() {
                hw_formats.push(BitPerfectPcmFormat::S24In32LowLe);
            }
            if hwp.test_format(Format::S32LE).is_ok() {
                hw_formats.push(BitPerfectPcmFormat::S24In32HighLe);
                hw_formats.push(BitPerfectPcmFormat::S32Le);
            }

            let bp_fmt = negotiate_bit_perfect_format(spec.bit_depth, &hw_formats)?;
            let alsa_fmt = match bp_fmt {
                BitPerfectPcmFormat::S16Le => Format::S16LE,
                BitPerfectPcmFormat::S24_3Le => Format::S243LE,
                BitPerfectPcmFormat::S24In32LowLe => Format::S24LE,
                BitPerfectPcmFormat::S24In32HighLe | BitPerfectPcmFormat::S32Le => Format::S32LE,
            };

            hwp.set_format(alsa_fmt).map_err(|e| {
                ResonanceError::BitPerfectBlocked(format!(
                    "DAC '{hw_id}' rejected bit-perfect integer format {bp_fmt}: {e}"
                ))
            })?;

            let _ = hwp.set_buffer_time_near(60_000, ValueOr::Nearest);
            let _ = hwp.set_period_time_near(15_000, ValueOr::Nearest);

            pcm.hw_params(&hwp).map_err(|e| {
                ResonanceError::AudioHardware(format!(
                    "failed to commit ALSA hardware parameters on '{hw_id}': {e}"
                ))
            })?;

            // Read back committed kernel parameters to verify exact lock.
            let committed = pcm.hw_params_current().map_err(|e| {
                ResonanceError::AudioHardware(format!(
                    "ALSA hw_params_current read-back failed on '{hw_id}': {e}"
                ))
            })?;
            let actual_rate = committed.get_rate().map_err(|e| {
                ResonanceError::AudioHardware(format!("ALSA committed get_rate failed: {e}"))
            })?;
            let actual_channels = committed.get_channels().map_err(|e| {
                ResonanceError::AudioHardware(format!("ALSA committed get_channels failed: {e}"))
            })?;
            let actual_format = committed.get_format().map_err(|e| {
                ResonanceError::AudioHardware(format!("ALSA committed get_format failed: {e}"))
            })?;
            let actual_access = committed.get_access().map_err(|e| {
                ResonanceError::AudioHardware(format!("ALSA committed get_access failed: {e}"))
            })?;

            if actual_rate != spec.sample_rate {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "DAC '{hw_id}' locked to {actual_rate} Hz instead of exact native {} Hz",
                    spec.sample_rate
                )));
            }
            if actual_channels != spec.channels as u32 {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "DAC '{hw_id}' locked to {actual_channels} channels instead of {}",
                    spec.channels
                )));
            }
            if actual_format != alsa_fmt || actual_access != Access::RWInterleaved {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "DAC '{hw_id}' committed unexpected PCM format ({actual_format:?} / {actual_access:?}) instead of {alsa_fmt:?}"
                )));
            }
            if committed.get_rate_resample().unwrap_or(false) {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "ALSA device '{hw_id}' re-enabled software resampling"
                )));
            }

            let period_frames = committed.get_period_size().ok().filter(|&f| f > 0);
            let period_time_us = period_frames
                .map(|frames| {
                    ((frames as u64 * 1_000_000) / actual_rate.max(1) as u64)
                        .min(u32::MAX as u64) as u32
                })
                .unwrap_or(15_000);
            if let Ok(swp) = pcm.sw_params_current() {
                if let Some(pf) = period_frames {
                    let _ = swp.set_start_threshold(pf);
                }
                let _ = swp.set_tstamp_mode(true);
                let _ = swp.set_tstamp_type(alsa::pcm::TstampType::MonotonicRaw);
                let _ = pcm.sw_params(&swp);
            }
            (bp_fmt, alsa_fmt, period_time_us)
        };

        pcm.prepare().map_err(|e| {
            ResonanceError::AudioHardware(format!("ALSA prepare failed on '{hw_id}': {e}"))
        })?;

        info!(
            device = %hw_id,
            rate_hz = spec.sample_rate,
            source_bits = spec.bit_depth,
            hw_format = %negotiated_fmt,
            alsa_format = ?alsa_fmt,
            channels = spec.channels,
            verified_exclusive,
            "locked ALSA hardware DAC (resample=OFF)"
        );

        let frame_bytes = negotiated_fmt.bytes_per_sample() * spec.channels as usize;

        Ok(Self {
            pcm,
            hw_id: hw_id.to_string(),
            spec: spec.clone(),
            pcm_format: negotiated_fmt,
            frame_bytes,
            verified_exclusive,
            period_time_us,
        })
    }
}

impl HardwareSink for AlsaExclusiveSink {
    fn negotiated_format(&self) -> BitPerfectPcmFormat {
        self.pcm_format
    }

    fn locked_sample_rate(&self) -> u32 {
        self.spec.sample_rate
    }

    fn device_description(&self) -> String {
        if self.verified_exclusive {
            format!(
                "ALSA Exclusive Direct Hardware {} ({}, {} Hz, resample=OFF)",
                self.hw_id, self.pcm_format, self.spec.sample_rate
            )
        } else {
            format!(
                "ALSA Shared PCM {} ({}, {} Hz)",
                self.hw_id, self.pcm_format, self.spec.sample_rate
            )
        }
    }

    fn is_verified_exclusive(&self) -> bool {
        self.verified_exclusive
    }

    fn write_interleaved_bytes(&mut self, data: &[u8]) -> Result<()> {
        if self.frame_bytes == 0 {
            return Err(ResonanceError::AudioHardware(format!(
                "ALSA device '{}' has zero frame size",
                self.hw_id
            )));
        }
        let aligned_len = data.len() - (data.len() % self.frame_bytes);
        let io = self.pcm.io_bytes();
        let mut offset = 0usize;
        let mut zero_writes = 0u32;

        while offset < aligned_len {
            match io.writei(&data[offset..aligned_len]) {
                Ok(0) => {
                    zero_writes += 1;
                    if zero_writes >= 32 {
                        return Err(ResonanceError::AudioHardware(format!(
                            "ALSA write made no progress on '{}'",
                            self.hw_id
                        )));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Ok(frames_written) => {
                    zero_writes = 0;
                    offset = offset.saturating_add(frames_written.saturating_mul(self.frame_bytes));
                }
                Err(e) => {
                    zero_writes = 0;
                    // Recover cleanly from XRUN (underrun) or suspend without losing exclusive lock
                    warn!(device = %self.hw_id, error = %e, "ALSA write error, attempting XRUN recovery");
                    self.pcm.try_recover(e, false).map_err(|re| {
                        ResonanceError::AudioHardware(format!(
                            "ALSA unrecoverable hardware error on '{}': {re}",
                            self.hw_id
                        ))
                    })?;
                }
            }
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        self.pcm
            .drain()
            .map_err(|e| ResonanceError::AudioHardware(format!("ALSA drain failed: {e}")))
    }

    fn drop_immediately(&mut self) -> Result<()> {
        self.pcm
            .drop()
            .map_err(|e| ResonanceError::AudioHardware(format!("ALSA drop failed: {e}")))
    }

    fn flush_for_reuse(&mut self) -> Result<()> {
        self.pcm
            .drop()
            .map_err(|e| ResonanceError::AudioHardware(format!("ALSA drop failed: {e}")))?;
        self.pcm
            .prepare()
            .map_err(|e| ResonanceError::AudioHardware(format!("ALSA prepare failed: {e}")))
    }

    fn queued_delay_frames(&self) -> Option<u64> {
        self.pcm
            .delay()
            .ok()
            .filter(|&frames| frames >= 0)
            .map(|frames| frames as u64)
    }

    fn startup_latency_ms(&self) -> u32 {
        (self.period_time_us / 1_000).clamp(5, 120)
    }
}

// Keep CString import clean if mixer bindings are extended later
#[allow(dead_code)]
fn _check_cstring(_: &CString) {}
