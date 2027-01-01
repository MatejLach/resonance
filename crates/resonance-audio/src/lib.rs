//! Bit-perfect-by-default local audio decoding, exclusive hardware output,
//! RASP continuous-clock streaming (`rasp_sink`), optional server-side DSP (`dsp`),
//! lossless container unpacking, passive acoustic metering (`metering`), and Signal Path verification.
//!
//! # Bit-Perfect Invariants (Default Mode)
//! - **Zero resampling**: Hardware clock is switched to the exact native sample rate of
//!   every track. If the DAC cannot lock to the exact sample rate, playback is refused.
//! - **Zero bit-depth truncation**: Integer PCM samples are decoded directly as integers
//!   and packed into a hardware integer format of equal or greater bit width (zero-padded
//!   LSBs only when required by the DAC transport).
//! - **Zero unsolicited DSP or software volume**: By default samples are never multiplied by a gain
//!   factor or passed through floating-point mixers. Optional user-enabled DSP stages
//!   (`AudioDspPipeline`) and multi-room RASP follower Micro-ASRC are always disclosed transparently
//!   in the `SignalPath`.
//! - **Exclusive hardware access**:
//!   - **Linux (primary)**: Direct ALSA `hw:X,Y` devices with `set_rate_resample(false)`,
//!     completely bypassing PulseAudio, PipeWire mixers, and `dmix`.
//!   - **macOS**: CoreAudio HAL **Hog Mode** + **Integer Mode** (`kAudioDevicePropertyHogMode` +
//!     `kAudioStreamPropertyPhysicalFormat` signed-integer PCM), bypassing `coreaudiod` mixing
//!     and floating-point SRC.
//!   - **Windows**: Event-driven **WASAPI Exclusive Mode** (`AUDCLNT_SHAREMODE_EXCLUSIVE`) with
//!     `WAVEFORMATEXTENSIBLE` `KSDATAFORMAT_SUBTYPE_PCM` integer formats and MMCSS `"Pro Audio"`,
//!     completely bypassing the Windows Audio Engine mixer and APOs.

#[cfg(target_os = "linux")]
pub mod alsa_backend;
pub mod coreaudio_backend;
pub mod decoder;
pub mod dsp;
pub mod metering;
pub mod platform;
pub mod player;
pub mod rasp_sink;
pub mod ring_buffer;
pub mod wasapi_backend;

pub use decoder::{
    BitPerfectDecoder, DecodedPcmPacket, ProgressiveCancelHandle, ProgressiveMediaSource,
    ProgressiveWriter, build_pcm_wav_header, finalize_wav_header_sizes,
    finalize_wav_header_sizes_in_file, unpack_bytes_to_bit_perfect_wav,
    unpack_file_to_bit_perfect_wav,
};
pub use dsp::{
    AudioDspPipeline, DspOutputFormat, DspStageSummary, QuantizeStats, decode_pcm_bytes_to_f64,
    encode_f64_to_pcm_bytes, encode_f64_to_pcm_bytes_with_stats, sanitize_f64_sample,
    unpack_bytes_to_dsp_wav, unpack_file_to_dsp_wav,
};
pub use metering::{
    MeterAnalyzer, TIMELINE_FRAME_MS, TrackMeterTimeline, analyze_interleaved_pcm_readonly,
    analyze_stereo_f32_readonly,
};
pub use platform::{
    HardwareOutputDevice, HardwareSink, NullBitPerfectSink, enumerate_local_hardware_devices,
    negotiate_bit_perfect_format, open_hardware_sink,
};
pub use player::LocalBitPerfectPlayer;
pub use rasp_sink::{
    RaspEndpointHandle, RaspSinkFactory, VirtualAcousticLog, VirtualClockSink, repack_integer_pcm,
};
pub use ring_buffer::PcmRingBuffer;
