use serde::{Deserialize, Serialize};
use std::fmt;

use crate::library::AudioCodec;

/// Exact technical specification of an audio stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormatSpec {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u8,
}

impl AudioFormatSpec {
    pub fn is_lossless(&self) -> bool {
        self.codec.is_lossless()
    }

    pub fn is_hi_res(&self) -> bool {
        self.is_lossless() && (self.sample_rate > 48_000 || self.bit_depth > 16)
    }

    /// Human-readable audiophile badge such as `"FLAC 24-bit / 192 kHz"`.
    pub fn display_badge(&self) -> String {
        let rate_khz = self.sample_rate as f64 / 1000.0;
        let rate_str = if (rate_khz.fract()).abs() < 1e-6 {
            format!("{:.0} kHz", rate_khz)
        } else {
            format!("{:.1} kHz", rate_khz)
        };
        format!(
            "{} {}-bit / {}",
            self.codec.display_name(),
            self.bit_depth,
            rate_str
        )
    }
}

/// Bit-perfect enforcement policy.
///
/// Resonance is engineered as a strictly bit-perfect playback engine:
/// resampling, bit-depth truncation, software volume scaling, and DSP
/// alterations are forbidden by invariant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BitPerfectPolicy {
    /// Require direct hardware exclusive output for local playback
    /// (e.g., ALSA `hw:X,Y`, CoreAudio Hog Mode, WASAPI Exclusive).
    /// When true, shared OS software mixers (PulseAudio, PipeWire mixer,
    /// ALSA `default`/`plughw`, WASAPI Shared) are rejected.
    pub require_hardware_exclusive: bool,

    /// Permit bit-exact lossless container unpacking (e.g., FLAC or ALAC
    /// decoded into uncompressed PCM/WAV at the **exact** same sample rate,
    /// bit depth, and channel count) for network renderers that do not
    /// natively parse the source container.
    ///
    /// This never resamples, never changes bit depth, and never alters samples.
    pub allow_lossless_container_unpack: bool,

    /// Forbid software PCM volume attenuation (always true in bit-perfect mode).
    /// Volume control is only permitted when delegated to hardware DAC/amp
    /// mixers or network renderer hardware volume (UPnP RenderingControl / OpenHome Volume).
    pub forbid_software_volume: bool,
}

impl Default for BitPerfectPolicy {
    fn default() -> Self {
        Self {
            require_hardware_exclusive: true,
            allow_lossless_container_unpack: true,
            forbid_software_volume: true,
        }
    }
}

/// Integer PCM wire/hardware sample container formats supported for bit-perfect output.
///
/// Notice that widening a 24-bit signed integer sample into a 32-bit container
/// with zero-filled LSBs (`S24_LE` / `S32_LE` with 8 zero padding bits) is
/// mathematically bit-identical — the DAC receives the exact 24 MSBs unchanged.
/// Narrowing (e.g. 24-bit -> 16-bit) is never permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BitPerfectPcmFormat {
    /// 16-bit signed little-endian integer PCM.
    S16Le,
    /// 24-bit packed signed little-endian integer PCM (3 bytes/sample).
    S24_3Le,
    /// 24-bit signed little-endian integer PCM in low 24 bits of 32-bit word (ALSA S24_LE).
    S24In32LowLe,
    /// 24-bit signed little-endian integer PCM left-aligned in 32-bit word (ALSA S32_LE zero-padded LSB).
    S24In32HighLe,
    /// 32-bit signed little-endian integer PCM.
    S32Le,
}

impl BitPerfectPcmFormat {
    /// Returns the number of significant integer bits preserved without loss.
    pub fn significant_bits(self) -> u8 {
        match self {
            Self::S16Le => 16,
            Self::S24_3Le | Self::S24In32LowLe | Self::S24In32HighLe => 24,
            Self::S32Le => 32,
        }
    }

    /// Returns bytes per sample on the wire / hardware ring buffer.
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::S16Le => 2,
            Self::S24_3Le => 3,
            Self::S24In32LowLe | Self::S24In32HighLe | Self::S32Le => 4,
        }
    }

    /// Returns true if this hardware format can transport `source_bit_depth`
    /// without any bit truncation or loss of precision.
    pub fn preserves_bit_depth(self, source_bit_depth: u8) -> bool {
        self.significant_bits() >= source_bit_depth
    }
}

impl fmt::Display for BitPerfectPcmFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::S16Le => write!(f, "S16_LE (16-bit integer)"),
            Self::S24_3Le => write!(f, "S24_3LE (24-bit packed integer)"),
            Self::S24In32LowLe => write!(f, "S24_LE (24-bit in 32-bit word, zero-padded)"),
            Self::S24In32HighLe => write!(f, "S32_LE (24-bit MSB-aligned, 8-bit zero-padded)"),
            Self::S32Le => write!(f, "S32_LE (32-bit integer)"),
        }
    }
}

/// Overall bit-perfect integrity verdict for a playback session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BitPerfectVerdict {
    /// Source samples reach the DAC/streamer unmodified at native rate & bit depth.
    VerifiedBitPerfect,
    /// Lossless container (e.g. FLAC/ALAC) unpacked bit-for-bit into uncompressed PCM/WAV
    /// at the exact native sample rate, bit depth, and channels with zero DSP.
    VerifiedBitPerfectUnpacked,
    /// Audio samples were intentionally processed by one or more enabled DSP / software-volume
    /// plugins (e.g. Software Volume, Headphone Crossfeed, EQ). Signal is enhanced and no longer
    /// bit-perfect; enabling Bit-Perfect Mode disables all signal-modifying plugins.
    EnhancedByPlugins { plugin_names: Vec<String> },
    /// Playback is active, but the signal path is not bit-perfect (for example: lossy source
    /// codec, floating-point source quantized to integer PCM, shared OS mixer, digital volume
    /// attenuation, or renderer-side rate/bit-depth conversion).
    NonBitPerfect { reason: String },
    /// Playback refused because the target device cannot reproduce the stream bit-perfectly.
    BlockedIncompatible { reason: String },
}

impl BitPerfectVerdict {
    pub fn is_bit_perfect(&self) -> bool {
        matches!(
            self,
            Self::VerifiedBitPerfect | Self::VerifiedBitPerfectUnpacked
        )
    }

    pub fn is_enhanced(&self) -> bool {
        matches!(self, Self::EnhancedByPlugins { .. })
    }

    pub fn is_non_bit_perfect(&self) -> bool {
        matches!(self, Self::NonBitPerfect { .. })
    }
}

/// A single step in the transparent Signal Path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalPathStage {
    pub name: String,
    pub detail: String,
    pub status: SignalStageStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalStageStatus {
    /// Verified bit-exact pass-through or lossless decode.
    BitPerfect,
    /// Hardware exclusive lock / native clock sync.
    HardwareExclusive,
    /// Intentionally modified by an enabled DSP / software-volume plugin (not bit-perfect).
    Enhanced,
    /// Active non-bit-perfect stage (lossy decode, float quantization, shared mixer, or digital volume).
    NonBitPerfect,
    /// Blocked due to hardware/protocol incompatibility.
    Blocked,
}

/// Live DSP engine telemetry reported in the Signal Path while DSP plugins are active.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DspTelemetry {
    /// Real-time processing speed multiplier (e.g. `42.5` means 42.5x faster than real-time).
    /// Values below `1.0` indicate the DSP chain cannot keep up with real-time playback.
    pub processing_speed_x: f64,
    /// Cumulative number of samples clamped by the speaker-protection ceiling (`|sample| > 1.0`).
    pub clipped_samples: u64,
    /// Recent peak output level in dBFS before integer quantization (`0.0` is full scale).
    pub peak_dbfs: f64,
}

/// Complete transparent signal path for the current playback session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalPath {
    pub verdict: BitPerfectVerdict,
    pub source_format: AudioFormatSpec,
    pub output_format: AudioFormatSpec,
    pub exclusive_mode: bool,
    pub software_volume_bypassed: bool,
    pub hardware_clock_rate_hz: u32,
    pub stages: Vec<SignalPathStage>,
    /// Live DSP telemetry (processing speed multiplier, clipping counter, peak dBFS).
    /// Always `None` during bit-perfect playback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsp_telemetry: Option<DspTelemetry>,
}

impl SignalPath {
    /// Returns `true` when the signal path reduces sample rate or bit depth from source to output.
    pub fn is_downsampling(&self) -> bool {
        self.output_format.sample_rate < self.source_format.sample_rate
            || self.output_format.bit_depth < self.source_format.bit_depth
    }

    /// Returns `true` when any audio-processing DSP stage (EQ, volume, crossfeed, etc.) is active.
    pub fn has_dsp_stage(&self) -> bool {
        self.stages
            .iter()
            .any(|s| s.name.starts_with("Plugin DSP:") || s.name.contains("Software Volume"))
    }

    /// Enforce that a `VerifiedBitPerfect` or `VerifiedBitPerfectUnpacked` verdict can only stand
    /// when every measurable property of the signal path satisfies bit-exact lossless delivery.
    /// Any violation downgrades the verdict to `BlockedIncompatible`, `EnhancedByPlugins`, or
    /// `NonBitPerfect` with a descriptive reason.
    pub fn enforce_bit_perfect_invariants(&mut self) {
        if !self.verdict.is_bit_perfect() {
            return;
        }

        if let Some(blocked) = self
            .stages
            .iter()
            .find(|s| s.status == SignalStageStatus::Blocked)
        {
            self.verdict = BitPerfectVerdict::BlockedIncompatible {
                reason: format!("{}: {}", blocked.name, blocked.detail),
            };
            return;
        }

        let enhanced_stages: Vec<String> = self
            .stages
            .iter()
            .filter(|s| {
                s.status == SignalStageStatus::Enhanced
                    || s.name.starts_with("Plugin DSP:")
                    || s.name.contains("Software Volume")
            })
            .map(|s| {
                s.name
                    .strip_prefix("Plugin DSP: ")
                    .unwrap_or(&s.name)
                    .to_string()
            })
            .collect();
        if !enhanced_stages.is_empty() || self.dsp_telemetry.is_some() || self.has_dsp_stage() {
            self.verdict = BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: enhanced_stages,
            };
            return;
        }

        if !self.source_format.is_lossless() {
            self.verdict = BitPerfectVerdict::NonBitPerfect {
                reason: format!(
                    "Lossy source codec ({})",
                    self.source_format.codec.display_name()
                ),
            };
            return;
        }

        if !self.output_format.is_lossless() {
            self.verdict = BitPerfectVerdict::NonBitPerfect {
                reason: format!(
                    "Lossy output codec ({})",
                    self.output_format.codec.display_name()
                ),
            };
            return;
        }

        if let Some(non_bp) = self
            .stages
            .iter()
            .find(|s| s.status == SignalStageStatus::NonBitPerfect)
        {
            self.verdict = BitPerfectVerdict::NonBitPerfect {
                reason: format!("{}: {}", non_bp.name, non_bp.detail),
            };
            return;
        }

        let reason = if self.source_format.sample_rate == 0
            || self.source_format.bit_depth == 0
            || self.source_format.channels == 0
        {
            Some("Incomplete source audio format metadata".to_string())
        } else if self.output_format.sample_rate != self.source_format.sample_rate {
            Some(format!(
                "Sample rate changed ({} Hz -> {} Hz)",
                self.source_format.sample_rate, self.output_format.sample_rate
            ))
        } else if self.output_format.bit_depth < self.source_format.bit_depth {
            Some(format!(
                "Bit depth narrowed ({}-bit -> {}-bit)",
                self.source_format.bit_depth, self.output_format.bit_depth
            ))
        } else if self.output_format.channels != self.source_format.channels {
            Some(format!(
                "Channel layout changed ({}ch -> {}ch)",
                self.source_format.channels, self.output_format.channels
            ))
        } else if self.hardware_clock_rate_hz != self.source_format.sample_rate {
            Some(format!(
                "Hardware clock rate ({} Hz) does not match source ({} Hz)",
                self.hardware_clock_rate_hz, self.source_format.sample_rate
            ))
        } else if !self.exclusive_mode {
            Some("Shared OS audio mixer active (non-exclusive output)".to_string())
        } else if !self.software_volume_bypassed {
            Some("Digital volume attenuation active".to_string())
        } else {
            None
        };

        if let Some(reason) = reason {
            self.verdict = BitPerfectVerdict::NonBitPerfect { reason };
        }
    }

    /// Short one-line summary for transport bars and CLI output.
    pub fn summary(&self) -> String {
        let prefix = match &self.verdict {
            BitPerfectVerdict::VerifiedBitPerfect => "BIT-PERFECT".to_string(),
            BitPerfectVerdict::VerifiedBitPerfectUnpacked => "BIT-PERFECT (PCM)".to_string(),
            BitPerfectVerdict::EnhancedByPlugins { plugin_names } => {
                let kind = if self.is_downsampling() {
                    if self.has_dsp_stage() {
                        "ENHANCED · DOWNSAMPLED"
                    } else {
                        "DOWNSAMPLED"
                    }
                } else {
                    "ENHANCED"
                };
                if plugin_names.is_empty() {
                    kind.to_string()
                } else {
                    format!("{kind} ({})", plugin_names.join(", "))
                }
            }
            BitPerfectVerdict::NonBitPerfect { reason } => {
                if reason.is_empty() {
                    "NON-BIT-PERFECT".to_string()
                } else {
                    format!("NON-BIT-PERFECT ({reason})")
                }
            }
            BitPerfectVerdict::BlockedIncompatible { .. } => "BLOCKED".to_string(),
        };
        format!(
            "{}: {} -> {}",
            prefix,
            self.source_format.display_badge(),
            self.output_format.display_badge()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_bp_path() -> SignalPath {
        let fmt = AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
        };
        SignalPath {
            verdict: BitPerfectVerdict::VerifiedBitPerfect,
            source_format: fmt.clone(),
            output_format: fmt,
            exclusive_mode: true,
            software_volume_bypassed: true,
            hardware_clock_rate_hz: 96_000,
            stages: vec![SignalPathStage {
                name: "DAC".into(),
                detail: "Exclusive".into(),
                status: SignalStageStatus::HardwareExclusive,
            }],
            dsp_telemetry: None,
        }
    }

    #[test]
    fn test_enforce_bit_perfect_invariants_keeps_valid_path() {
        let mut path = valid_bp_path();
        path.enforce_bit_perfect_invariants();
        assert_eq!(path.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    }

    #[test]
    fn test_enforce_bit_perfect_invariants_downgrades_every_violation() {
        let mut lossy = valid_bp_path();
        lossy.source_format.codec = AudioCodec::Mp3;
        lossy.output_format.codec = AudioCodec::Wav;
        lossy.stages.insert(
            0,
            SignalPathStage {
                name: "Source File".into(),
                detail: "MP3 44.1 kHz (Demo, lossy)".into(),
                status: SignalStageStatus::NonBitPerfect,
            },
        );
        lossy.enforce_bit_perfect_invariants();
        assert_eq!(
            lossy.verdict,
            BitPerfectVerdict::NonBitPerfect {
                reason: "Lossy source codec (MP3)".into(),
            }
        );

        let mut resampled = valid_bp_path();
        resampled.output_format.sample_rate = 48_000;
        resampled.enforce_bit_perfect_invariants();
        assert!(resampled.verdict.is_non_bit_perfect());

        let mut truncated = valid_bp_path();
        truncated.output_format.bit_depth = 16;
        truncated.enforce_bit_perfect_invariants();
        assert!(truncated.verdict.is_non_bit_perfect());

        let mut upmixed = valid_bp_path();
        upmixed.source_format.channels = 1;
        upmixed.output_format.channels = 2;
        upmixed.enforce_bit_perfect_invariants();
        assert!(upmixed.verdict.is_non_bit_perfect());

        let mut clock_mismatch = valid_bp_path();
        clock_mismatch.hardware_clock_rate_hz = 48_000;
        clock_mismatch.enforce_bit_perfect_invariants();
        assert!(clock_mismatch.verdict.is_non_bit_perfect());

        let mut shared_mixer = valid_bp_path();
        shared_mixer.exclusive_mode = false;
        shared_mixer.enforce_bit_perfect_invariants();
        assert!(shared_mixer.verdict.is_non_bit_perfect());

        let mut digital_vol = valid_bp_path();
        digital_vol.software_volume_bypassed = false;
        digital_vol.enforce_bit_perfect_invariants();
        assert!(digital_vol.verdict.is_non_bit_perfect());

        let mut non_bp_stage = valid_bp_path();
        non_bp_stage.stages.push(SignalPathStage {
            name: "Decoder".into(),
            detail: "Float PCM quantized".into(),
            status: SignalStageStatus::NonBitPerfect,
        });
        non_bp_stage.enforce_bit_perfect_invariants();
        assert!(non_bp_stage.verdict.is_non_bit_perfect());

        let mut enhanced_stage = valid_bp_path();
        enhanced_stage.stages.push(SignalPathStage {
            name: "Plugin DSP: Parametric EQ".into(),
            detail: "Active".into(),
            status: SignalStageStatus::Enhanced,
        });
        enhanced_stage.enforce_bit_perfect_invariants();
        assert_eq!(
            enhanced_stage.verdict,
            BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: vec!["Parametric EQ".into()]
            }
        );

        let mut zero_rate = valid_bp_path();
        zero_rate.source_format.sample_rate = 0;
        zero_rate.output_format.sample_rate = 0;
        zero_rate.hardware_clock_rate_hz = 0;
        zero_rate.enforce_bit_perfect_invariants();
        assert!(zero_rate.verdict.is_non_bit_perfect());

        // Even if a DSP or Software Volume stage is erroneously labeled BitPerfect, invariants
        // must never allow the overall SignalPath to report VerifiedBitPerfect.
        let mut mislabeled_dsp = valid_bp_path();
        mislabeled_dsp.stages.push(SignalPathStage {
            name: "Plugin DSP: Tone Control".into(),
            detail: "Active".into(),
            status: SignalStageStatus::BitPerfect,
        });
        mislabeled_dsp.enforce_bit_perfect_invariants();
        assert_eq!(
            mislabeled_dsp.verdict,
            BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: vec!["Tone Control".into()]
            }
        );

        let mut mislabeled_sw_vol = valid_bp_path();
        mislabeled_sw_vol.stages.push(SignalPathStage {
            name: "Software Volume".into(),
            detail: "Attenuation".into(),
            status: SignalStageStatus::BitPerfect,
        });
        mislabeled_sw_vol.enforce_bit_perfect_invariants();
        assert!(!mislabeled_sw_vol.verdict.is_bit_perfect());
    }
}
