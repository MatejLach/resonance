//! macOS CoreAudio HAL Exclusive **Hog Mode** + **Integer Mode** bit-perfect backend.
//!
//! Bit-perfect playback to audiophile USB/Thunderbolt/HDMI DACs on macOS:
//! - Acquires exclusive **Hog Mode** (`kAudioDevicePropertyHogMode = getpid()`), preventing
//!   `coreaudiod` and other macOS applications from mixing into the DAC.
//! - Queries the DAC's hardware physical stream formats (`kAudioStreamPropertyAvailablePhysicalFormats`)
//!   and switches directly into **Integer Mode** (`kAudioStreamPropertyPhysicalFormat`) using signed
//!   integer linear PCM (`kAudioFormatFlagIsSignedInteger`) — **never** floating-point (`IS_FLOAT`).
//! - Switches the hardware clock (`kAudioDevicePropertyNominalSampleRate`) to the exact native
//!   sample rate of each track and verifies lock; blocks playback (`BitPerfectBlocked`) rather than
//!   allowing CoreAudio SRC (sample-rate conversion).
//! - Streams raw integer PCM bytes through a lock-free [`PcmRingBuffer`](crate::ring_buffer::PcmRingBuffer)
//!   into the real-time `AudioDeviceIOProc` with zero gain scaling, zero allocation, and zero locks.
//! - Restores the previous physical format and releases Hog Mode (`pid = -1`) cleanly on drop.
//!
//! The pure-Rust CoreAudio ASBD format classifier, physical-format selector, and capability
//! extractor are compiled and unit-tested on **all** platforms (including Linux CI), while the
//! direct `CoreAudio.framework` / `CoreFoundation.framework` HAL calls compile under
//! `#[cfg(target_os = "macos")]`.

use resonance_core::{
    AudioCodec, AudioFormatSpec, BitPerfectPcmFormat, DeviceCapabilities, ResonanceError, Result,
};

use crate::platform::negotiate_bit_perfect_format;

/// Standard audiophile PCM sample rates probed on macOS hardware DACs.
pub const COREAUDIO_PROBE_SAMPLE_RATES: &[u32] = &[
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
];

/// FourCC helper matching Apple's CoreAudio big-endian `AudioObjectPropertySelector` encoding.
pub const fn fourcc(bytes: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*bytes)
}

pub const K_AUDIO_FORMAT_LINEAR_PCM: u32 = fourcc(b"lpcm");
pub const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
pub const K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
pub const K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
pub const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
pub const K_AUDIO_FORMAT_FLAG_IS_ALIGNED_HIGH: u32 = 1 << 4;
pub const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;
/// Apple CoreAudio Integer Mode flag indicating a non-mixable hardware-exclusive PCM stream.
pub const K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE: u32 = 1 << 6;

/// Exact C-ABI mirror of Apple's `AudioValueRange`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioValueRange {
    pub m_minimum: f64,
    pub m_maximum: f64,
}

impl AudioValueRange {
    pub fn contains_rate(&self, rate_hz: u32) -> bool {
        let r = rate_hz as f64;
        r >= self.m_minimum - 0.5 && r <= self.m_maximum + 0.5
    }
}

/// Exact C-ABI mirror of Apple's `AudioStreamBasicDescription` (40 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioStreamBasicDescription {
    pub m_sample_rate: f64,
    pub m_format_id: u32,
    pub m_format_flags: u32,
    pub m_bytes_per_packet: u32,
    pub m_frames_per_packet: u32,
    pub m_bytes_per_frame: u32,
    pub m_channels_per_frame: u32,
    pub m_bits_per_channel: u32,
    pub m_reserved: u32,
}

/// Exact C-ABI mirror of Apple's `AudioStreamRangedDescription` (56 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioStreamRangedDescription {
    pub m_format: AudioStreamBasicDescription,
    pub m_sample_rate_range: AudioValueRange,
}

/// Validate and strip the `coreaudio:` prefix from a hardware device path.
pub fn parse_coreaudio_hw_path(hw_device_path: &str, require_exclusive: bool) -> Result<&str> {
    if let Some(uid) = hw_device_path.strip_prefix("coreaudio:") {
        let trimmed = uid.trim();
        if trimmed.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "CoreAudio device path 'coreaudio:' is missing a device UID".into(),
            ));
        }
        Ok(trimmed)
    } else if require_exclusive {
        Err(ResonanceError::BitPerfectBlocked(format!(
            "refusing non-exclusive CoreAudio device '{hw_device_path}': strict bit-perfect mode requires direct hardware 'coreaudio:<uid>' in Hog + Integer Mode"
        )))
    } else {
        Ok(hw_device_path.trim())
    }
}

/// Classify a CoreAudio `AudioStreamBasicDescription` into a verified bit-perfect integer PCM
/// format.
///
/// Strictly rejects:
/// - Floating-point formats (`kAudioFormatFlagIsFloat`) — macOS software mixer path
/// - Non-PCM / compressed formats (`m_format_id != 'lpcm'`)
/// - Big-endian or non-interleaved formats
/// - Unsupported container widths or frames-per-packet != 1
pub fn classify_coreaudio_asbd(asbd: &AudioStreamBasicDescription) -> Option<BitPerfectPcmFormat> {
    if asbd.m_format_id != K_AUDIO_FORMAT_LINEAR_PCM {
        return None;
    }
    if asbd.m_frames_per_packet != 1 || asbd.m_channels_per_frame == 0 {
        return None;
    }

    let flags = asbd.m_format_flags;
    // Reject float, big-endian, non-interleaved, or unsigned PCM immediately
    if (flags & K_AUDIO_FORMAT_FLAG_IS_FLOAT) != 0
        || (flags & K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN) != 0
        || (flags & K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED) != 0
        || (flags & K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER) == 0
    {
        return None;
    }

    if !asbd.m_bytes_per_frame.is_multiple_of(asbd.m_channels_per_frame) {
        return None;
    }
    let bytes_per_sample = asbd.m_bytes_per_frame / asbd.m_channels_per_frame;
    let is_high = (flags & K_AUDIO_FORMAT_FLAG_IS_ALIGNED_HIGH) != 0;

    match (asbd.m_bits_per_channel, bytes_per_sample) {
        (16, 2) => Some(BitPerfectPcmFormat::S16Le),
        (24, 3) => Some(BitPerfectPcmFormat::S24_3Le),
        (24, 4) if is_high => Some(BitPerfectPcmFormat::S24In32HighLe),
        (24, 4) => Some(BitPerfectPcmFormat::S24In32LowLe),
        (32, 4) => Some(BitPerfectPcmFormat::S32Le),
        _ => None,
    }
}

/// Select the tightest bit-perfect Integer Mode physical stream format matching `spec` from the
/// DAC's `kAudioStreamPropertyAvailablePhysicalFormats` list.
///
/// When `require_non_mixable` is `true`, only `kAudioFormatFlagIsNonMixable` (true macOS Hardware
/// Integer Mode) formats are accepted so CoreAudio's float mixer and virtual-stream conversion
/// cannot silently engage.
pub fn select_best_coreaudio_physical_format(
    spec: &AudioFormatSpec,
    available: &[AudioStreamRangedDescription],
    require_non_mixable: bool,
) -> Result<(AudioStreamBasicDescription, BitPerfectPcmFormat, bool)> {
    let mut matching: Vec<(AudioStreamBasicDescription, BitPerfectPcmFormat, bool)> = Vec::new();
    let mut candidate_formats: Vec<BitPerfectPcmFormat> = Vec::new();

    for ranged in available {
        let asbd = ranged.m_format;
        if asbd.m_channels_per_frame != spec.channels as u32 {
            continue;
        }
        let rate_ok = ranged.m_sample_rate_range.contains_rate(spec.sample_rate)
            || (asbd.m_sample_rate > 0.0
                && (asbd.m_sample_rate - spec.sample_rate as f64).abs() < 0.5);
        if !rate_ok {
            continue;
        }
        let Some(bp_fmt) = classify_coreaudio_asbd(&asbd) else {
            continue;
        };

        let is_non_mixable = (asbd.m_format_flags & K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE) != 0;
        if require_non_mixable && !is_non_mixable {
            continue;
        }
        let mut concrete = asbd;
        concrete.m_sample_rate = spec.sample_rate as f64;
        if !candidate_formats.contains(&bp_fmt) {
            candidate_formats.push(bp_fmt);
        }
        matching.push((concrete, bp_fmt, is_non_mixable));
    }

    if matching.is_empty() {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "CoreAudio DAC exposes no {} integer PCM physical format at {} Hz / {} ch (refusing float mixer & resampling)",
            if require_non_mixable {
                "non-mixable Integer Mode"
            } else {
                "native"
            },
            spec.sample_rate,
            spec.channels
        )));
    }

    let chosen_fmt = negotiate_bit_perfect_format(spec.bit_depth, &candidate_formats)?;

    let (chosen_asbd, _, is_non_mixable) = matching
        .iter()
        .find(|(_, fmt, non_mixable)| *fmt == chosen_fmt && *non_mixable)
        .or_else(|| matching.iter().find(|(_, fmt, _)| *fmt == chosen_fmt))
        .copied()
        .ok_or_else(|| {
            ResonanceError::BitPerfectBlocked(format!(
                "CoreAudio DAC physical format selection failed for {chosen_fmt}"
            ))
        })?;

    Ok((chosen_asbd, chosen_fmt, is_non_mixable))
}

/// Derive Resonance `DeviceCapabilities` and supported `BitPerfectPcmFormat`s from probed
/// CoreAudio nominal sample-rate ranges and physical stream formats.
pub fn extract_coreaudio_capabilities(
    uid: &str,
    rate_ranges: &[AudioValueRange],
    physical_formats: &[AudioStreamRangedDescription],
) -> (DeviceCapabilities, Vec<BitPerfectPcmFormat>) {
    let mut supported_formats = Vec::new();
    let mut native_bit_depths = Vec::new();
    let mut supported_rates = Vec::new();

    for ranged in physical_formats {
        if let Some(bp_fmt) = classify_coreaudio_asbd(&ranged.m_format) {
            if !supported_formats.contains(&bp_fmt) {
                supported_formats.push(bp_fmt);
            }
            if bp_fmt == BitPerfectPcmFormat::S32Le {
                if !supported_formats.contains(&BitPerfectPcmFormat::S24In32HighLe) {
                    supported_formats.push(BitPerfectPcmFormat::S24In32HighLe);
                }
                if !native_bit_depths.contains(&24) {
                    native_bit_depths.push(24);
                }
            }
            let bits = bp_fmt.significant_bits();
            if !native_bit_depths.contains(&bits) {
                native_bit_depths.push(bits);
            }
        }
    }

    for &rate in COREAUDIO_PROBE_SAMPLE_RATES {
        let in_device_rates = rate_ranges.iter().any(|r| r.contains_rate(rate));
        let in_phys_formats = physical_formats.iter().any(|f| {
            classify_coreaudio_asbd(&f.m_format).is_some()
                && (f.m_sample_rate_range.contains_rate(rate)
                    || (f.m_format.m_sample_rate - rate as f64).abs() < 0.5)
        });
        if in_device_rates && (physical_formats.is_empty() || in_phys_formats) {
            supported_rates.push(rate);
        }
    }

    native_bit_depths.sort_unstable();
    native_bit_depths.dedup();
    supported_rates.sort_unstable();
    supported_rates.dedup();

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
        protocol_info: vec![format!("coreaudio-hog-integer:{uid}")],
    };

    (caps, supported_formats)
}

// =============================================================================
// macOS CoreAudio HAL Native FFI Implementation
// =============================================================================

#[cfg(target_os = "macos")]
mod macos_hal {
    use super::*;
    use crate::platform::{HardwareOutputDevice, HardwareSink};
    use crate::ring_buffer::PcmRingBuffer;
    use resonance_core::RendererKind;
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};
    use tracing::{debug, info, warn};

    type AudioObjectID = u32;
    type AudioDeviceID = u32;
    type AudioStreamID = u32;
    type AudioDeviceIOProcID = *mut c_void;
    type OSStatus = i32;
    type CFStringRef = *const c_void;
    type CFTypeRef = *const c_void;
    type CFIndex = isize;

    const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = fourcc(b"glob");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: u32 = fourcc(b"outp");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = fourcc(b"dev#");
    const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: u32 = fourcc(b"uid ");
    const K_AUDIO_OBJECT_PROPERTY_NAME: u32 = fourcc(b"lnam");
    const K_AUDIO_OBJECT_PROPERTY_MANUFACTURER: u32 = fourcc(b"lmak");
    const K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION: u32 = fourcc(b"slay");
    const K_AUDIO_DEVICE_PROPERTY_STREAMS: u32 = fourcc(b"stm#");
    const K_AUDIO_DEVICE_PROPERTY_AVAILABLE_NOMINAL_SAMPLE_RATES: u32 = fourcc(b"nsr#");
    const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: u32 = fourcc(b"nsrt");
    const K_AUDIO_DEVICE_PROPERTY_HOG_MODE: u32 = fourcc(b"oink");
    const K_AUDIO_STREAM_PROPERTY_PHYSICAL_FORMAT: u32 = fourcc(b"pft ");
    const K_AUDIO_STREAM_PROPERTY_VIRTUAL_FORMAT: u32 = fourcc(b"sfmt");
    const K_AUDIO_STREAM_PROPERTY_AVAILABLE_PHYSICAL_FORMATS: u32 = fourcc(b"pfta");
    const K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR: u32 = fourcc(b"volm");
    const K_AUDIO_DEVICE_PROPERTY_MUTE: u32 = fourcc(b"mute");

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioObjectPropertyAddress {
        m_selector: u32,
        m_scope: u32,
        m_element: u32,
    }

    #[repr(C)]
    struct AudioBuffer {
        m_number_channels: u32,
        m_data_byte_size: u32,
        m_data: *mut c_void,
    }

    #[repr(C)]
    struct AudioBufferList {
        m_number_buffers: u32,
        m_buffers: [AudioBuffer; 1],
    }

    type AudioDeviceIOProc = unsafe extern "C" fn(
        in_device: AudioDeviceID,
        in_now: *const c_void,
        in_input_data: *const AudioBufferList,
        in_input_time: *const c_void,
        out_output_data: *mut AudioBufferList,
        in_output_time: *const c_void,
        in_client_data: *mut c_void,
    ) -> OSStatus;

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectHasProperty(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
        ) -> u8;

        fn AudioObjectGetPropertyDataSize(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            out_data_size: *mut u32,
        ) -> OSStatus;

        fn AudioObjectGetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OSStatus;

        fn AudioObjectSetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> OSStatus;

        fn AudioDeviceCreateIOProcID(
            in_device: AudioDeviceID,
            in_proc: AudioDeviceIOProc,
            in_client_data: *mut c_void,
            out_io_proc_id: *mut AudioDeviceIOProcID,
        ) -> OSStatus;

        fn AudioDeviceDestroyIOProcID(
            in_device: AudioDeviceID,
            in_io_proc_id: AudioDeviceIOProcID,
        ) -> OSStatus;

        fn AudioDeviceStart(
            in_device: AudioDeviceID,
            in_proc_id: AudioDeviceIOProcID,
        ) -> OSStatus;

        fn AudioDeviceStop(
            in_device: AudioDeviceID,
            in_proc_id: AudioDeviceIOProcID,
        ) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    unsafe extern "C" {
        fn getpid() -> i32;
    }

    fn prop_addr(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            m_selector: selector,
            m_scope: scope,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        }
    }

    fn get_property_vec<T: Copy>(obj: AudioObjectID, addr: AudioObjectPropertyAddress) -> Option<Vec<T>> {
        let mut size: u32 = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(obj, &addr, 0, ptr::null(), &mut size)
        };
        if status != 0 || size == 0 || (size as usize) % std::mem::size_of::<T>() != 0 {
            return None;
        }
        let count = (size as usize) / std::mem::size_of::<T>();
        let mut buf: Vec<T> = Vec::with_capacity(count);
        let status = unsafe {
            AudioObjectGetPropertyData(
                obj,
                &addr,
                0,
                ptr::null(),
                &mut size,
                buf.as_mut_ptr() as *mut c_void,
            )
        };
        if status != 0 {
            return None;
        }
        let actual_count = ((size as usize) / std::mem::size_of::<T>()).min(count);
        unsafe { buf.set_len(actual_count) };
        Some(buf)
    }

    fn get_cfstring_property(obj: AudioObjectID, addr: AudioObjectPropertyAddress) -> Option<String> {
        let mut cf_ref: CFStringRef = ptr::null();
        let mut size = std::mem::size_of::<CFStringRef>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                obj,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut cf_ref as *mut CFStringRef) as *mut c_void,
            )
        };
        if status != 0 || cf_ref.is_null() {
            return None;
        }
        let result = unsafe {
            let len = CFStringGetLength(cf_ref);
            let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
            let mut cbuf = vec![0u8; max_size.max(1) as usize];
            let ok = CFStringGetCString(
                cf_ref,
                cbuf.as_mut_ptr() as *mut c_char,
                cbuf.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
            );
            CFRelease(cf_ref);
            if ok != 0 {
                CStr::from_ptr(cbuf.as_ptr() as *const c_char)
                    .to_string_lossy()
                    .into_owned()
            } else {
                return None;
            }
        };
        Some(result)
    }

    fn device_has_output_channels(dev: AudioDeviceID) -> bool {
        let addr = prop_addr(
            K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
        );
        let mut size: u32 = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(dev, &addr, 0, ptr::null(), &mut size)
        };
        if status != 0 || (size as usize) < std::mem::size_of::<u32>() {
            return false;
        }
        let alloc_size = size as usize;
        let mut raw = vec![0u8; alloc_size];
        let status = unsafe {
            AudioObjectGetPropertyData(
                dev,
                &addr,
                0,
                ptr::null(),
                &mut size,
                raw.as_mut_ptr() as *mut c_void,
            )
        };
        let returned_bytes = (size as usize).min(alloc_size);
        let header_offset = std::mem::offset_of!(AudioBufferList, m_buffers);
        if status != 0 || returned_bytes < header_offset {
            return false;
        }
        let list_ptr = raw.as_ptr() as *const AudioBufferList;
        let num_buffers = unsafe { (*list_ptr).m_number_buffers as usize };
        if num_buffers == 0 {
            return false;
        }
        let max_safe_buffers =
            (returned_bytes - header_offset) / std::mem::size_of::<AudioBuffer>();
        let safe_buffers = num_buffers.min(max_safe_buffers);
        let buffers_ptr = unsafe { (*list_ptr).m_buffers.as_ptr() };
        let mut total_ch = 0u32;
        for i in 0..safe_buffers {
            total_ch = total_ch.saturating_add(unsafe { (*buffers_ptr.add(i)).m_number_channels });
        }
        total_ch > 0
    }

    fn output_streams(dev: AudioDeviceID) -> Vec<AudioStreamID> {
        get_property_vec::<AudioStreamID>(
            dev,
            prop_addr(K_AUDIO_DEVICE_PROPERTY_STREAMS, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT),
        )
        .unwrap_or_default()
    }

    fn stream_available_physical_formats(stream: AudioStreamID) -> Vec<AudioStreamRangedDescription> {
        get_property_vec::<AudioStreamRangedDescription>(
            stream,
            prop_addr(
                K_AUDIO_STREAM_PROPERTY_AVAILABLE_PHYSICAL_FORMATS,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            ),
        )
        .unwrap_or_default()
    }

    fn device_available_rates(dev: AudioDeviceID) -> Vec<AudioValueRange> {
        get_property_vec::<AudioValueRange>(
            dev,
            prop_addr(
                K_AUDIO_DEVICE_PROPERTY_AVAILABLE_NOMINAL_SAMPLE_RATES,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            ),
        )
        .unwrap_or_default()
    }

    fn get_nominal_sample_rate(dev: AudioDeviceID) -> Option<f64> {
        let addr = prop_addr(
            K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        );
        let mut rate: f64 = 0.0;
        let mut size = std::mem::size_of::<f64>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                dev,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut rate as *mut f64) as *mut c_void,
            )
        };
        if status == 0 { Some(rate) } else { None }
    }

    fn get_physical_format(stream: AudioStreamID) -> Option<AudioStreamBasicDescription> {
        let addr = prop_addr(
            K_AUDIO_STREAM_PROPERTY_PHYSICAL_FORMAT,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        );
        let mut asbd = AudioStreamBasicDescription {
            m_sample_rate: 0.0,
            m_format_id: 0,
            m_format_flags: 0,
            m_bytes_per_packet: 0,
            m_frames_per_packet: 0,
            m_bytes_per_frame: 0,
            m_channels_per_frame: 0,
            m_bits_per_channel: 0,
            m_reserved: 0,
        };
        let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                stream,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut asbd as *mut AudioStreamBasicDescription) as *mut c_void,
            )
        };
        if status == 0 { Some(asbd) } else { None }
    }

    /// Enumerate all physical output-capable CoreAudio hardware DACs on macOS.
    pub fn enumerate_coreaudio_hardware_devices() -> Vec<HardwareOutputDevice> {
        let mut out = Vec::new();
        let dev_ids = get_property_vec::<AudioDeviceID>(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            prop_addr(
                K_AUDIO_HARDWARE_PROPERTY_DEVICES,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            ),
        )
        .unwrap_or_default();

        for dev in dev_ids {
            if !device_has_output_channels(dev) {
                continue;
            }
            let Some(uid) = get_cfstring_property(
                dev,
                prop_addr(
                    K_AUDIO_DEVICE_PROPERTY_DEVICE_UID,
                    K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                ),
            ) else {
                continue;
            };
            let name = get_cfstring_property(
                dev,
                prop_addr(
                    K_AUDIO_OBJECT_PROPERTY_NAME,
                    K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                ),
            )
            .unwrap_or_else(|| format!("CoreAudio Device {dev}"));
            let manufacturer = get_cfstring_property(
                dev,
                prop_addr(
                    K_AUDIO_OBJECT_PROPERTY_MANUFACTURER,
                    K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                ),
            );

            let rate_ranges = device_available_rates(dev);
            let mut phys_formats = Vec::new();
            for st in output_streams(dev) {
                phys_formats.extend(stream_available_physical_formats(st));
            }
            let (caps, supported_pcm_formats) =
                extract_coreaudio_capabilities(&uid, &rate_ranges, &phys_formats);

            let hw_path = format!("coreaudio:{uid}");
            out.push(HardwareOutputDevice {
                id: hw_path.clone(),
                hw_device_path: hw_path,
                name: format!("{name} (CoreAudio Hog/Integer)"),
                manufacturer,
                model: Some(name),
                renderer_kind: RendererKind::LocalCoreAudio,
                capabilities: caps,
                supported_pcm_formats,
            });
        }

        out
    }

    fn find_device_by_uid(target_uid: &str) -> Result<AudioDeviceID> {
        let dev_ids = get_property_vec::<AudioDeviceID>(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            prop_addr(
                K_AUDIO_HARDWARE_PROPERTY_DEVICES,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            ),
        )
        .unwrap_or_default();

        for dev in dev_ids {
            if let Some(uid) = get_cfstring_property(
                dev,
                prop_addr(
                    K_AUDIO_DEVICE_PROPERTY_DEVICE_UID,
                    K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                ),
            ) && uid == target_uid
            {
                return Ok(dev);
            }
        }

        Err(ResonanceError::DeviceNotFound(format!(
            "CoreAudio hardware DAC with UID '{target_uid}' is not connected"
        )))
    }

    fn get_virtual_format(stream: AudioStreamID) -> Option<AudioStreamBasicDescription> {
        let addr = prop_addr(
            K_AUDIO_STREAM_PROPERTY_VIRTUAL_FORMAT,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        );
        let mut asbd = AudioStreamBasicDescription {
            m_sample_rate: 0.0,
            m_format_id: 0,
            m_format_flags: 0,
            m_bytes_per_packet: 0,
            m_frames_per_packet: 0,
            m_bytes_per_frame: 0,
            m_channels_per_frame: 0,
            m_bits_per_channel: 0,
            m_reserved: 0,
        };
        let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                stream,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut asbd as *mut AudioStreamBasicDescription) as *mut c_void,
            )
        };
        if status == 0 { Some(asbd) } else { None }
    }

    fn is_coreaudio_output_unity_volume(dev: AudioDeviceID, channels: u8) -> bool {
        let elements: Vec<u32> = std::iter::once(0u32)
            .chain(1u32..=(channels as u32))
            .collect();
        for elem in elements {
            let mute_addr = AudioObjectPropertyAddress {
                m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
                m_element: elem,
            };
            if unsafe { AudioObjectHasProperty(dev, &mute_addr) != 0 } {
                let mut muted: u32 = 0;
                let mut size = std::mem::size_of::<u32>() as u32;
                let st = unsafe {
                    AudioObjectGetPropertyData(
                        dev,
                        &mute_addr,
                        0,
                        ptr::null(),
                        &mut size,
                        (&mut muted as *mut u32) as *mut c_void,
                    )
                };
                if st == 0 && muted != 0 {
                    return false;
                }
            }
            let vol_addr = AudioObjectPropertyAddress {
                m_selector: K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
                m_element: elem,
            };
            if unsafe { AudioObjectHasProperty(dev, &vol_addr) != 0 } {
                let mut scalar: f32 = 1.0;
                let mut size = std::mem::size_of::<f32>() as u32;
                let st = unsafe {
                    AudioObjectGetPropertyData(
                        dev,
                        &vol_addr,
                        0,
                        ptr::null(),
                        &mut size,
                        (&mut scalar as *mut f32) as *mut c_void,
                    )
                };
                if st == 0 && scalar < 0.999 {
                    return false;
                }
            }
        }
        true
    }

    struct CallbackContext {
        ring: Arc<PcmRingBuffer>,
        target_buffer_index: usize,
    }

    unsafe extern "C" fn coreaudio_io_proc(
        _in_device: AudioDeviceID,
        _in_now: *const c_void,
        _in_input_data: *const AudioBufferList,
        _in_input_time: *const c_void,
        out_output_data: *mut AudioBufferList,
        _in_output_time: *const c_void,
        in_client_data: *mut c_void,
    ) -> OSStatus {
        if out_output_data.is_null() || in_client_data.is_null() {
            return 0;
        }
        let ctx = unsafe { &*(in_client_data as *const CallbackContext) };
        let num_buffers = unsafe { (*out_output_data).m_number_buffers as usize };
        let buffers_ptr = unsafe { (*out_output_data).m_buffers.as_mut_ptr() };
        for i in 0..num_buffers {
            let buf = unsafe { &mut *buffers_ptr.add(i) };
            if !buf.m_data.is_null() && buf.m_data_byte_size > 0 {
                let dst = unsafe {
                    std::slice::from_raw_parts_mut(
                        buf.m_data as *mut u8,
                        buf.m_data_byte_size as usize,
                    )
                };
                if i == ctx.target_buffer_index {
                    let _ = ctx.ring.pop_or_silence(dst);
                } else {
                    dst.fill(0);
                }
            }
        }
        0
    }

    /// Active macOS CoreAudio HAL sink locked in Hog Mode + Integer Mode.
    pub struct CoreAudioExclusiveSink {
        device_id: AudioDeviceID,
        stream_id: AudioStreamID,
        uid: String,
        spec: AudioFormatSpec,
        pcm_format: BitPerfectPcmFormat,
        ring: Arc<PcmRingBuffer>,
        io_proc_id: AudioDeviceIOProcID,
        callback_ctx: *mut CallbackContext,
        hog_acquired: bool,
        verified_exclusive: bool,
        unity_volume: bool,
        previous_physical_format: Option<AudioStreamBasicDescription>,
        started: bool,
    }

    // SAFETY: `CoreAudioExclusiveSink` is exclusively owned by a single Resonance audio worker thread.
    unsafe impl Send for CoreAudioExclusiveSink {}

    impl CoreAudioExclusiveSink {
        pub fn open(
            hw_device_path: &str,
            spec: &AudioFormatSpec,
            require_exclusive: bool,
        ) -> Result<Self> {
            let uid = parse_coreaudio_hw_path(hw_device_path, require_exclusive)?;
            let device_id = find_device_by_uid(uid)?;

            let hog_addr = prop_addr(
                K_AUDIO_DEVICE_PROPERTY_HOG_MODE,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            );
            let mut hog_acquired = false;
            if require_exclusive {
                let has_hog = unsafe { AudioObjectHasProperty(device_id, &hog_addr) != 0 };
                if !has_hog {
                    return Err(ResonanceError::BitPerfectBlocked(format!(
                        "CoreAudio device '{uid}' does not support exclusive Hog Mode"
                    )));
                }
                let my_pid = unsafe { getpid() };
                let mut pid_val = my_pid;
                let st = unsafe {
                    AudioObjectSetPropertyData(
                        device_id,
                        &hog_addr,
                        0,
                        ptr::null(),
                        std::mem::size_of::<i32>() as u32,
                        (&pid_val as *const i32) as *const c_void,
                    )
                };
                if st != 0 {
                    return Err(ResonanceError::AudioHardware(format!(
                        "failed to acquire CoreAudio Hog Mode on '{uid}' (OSStatus {st}; is another app holding the DAC?)"
                    )));
                }
                let mut sz = std::mem::size_of::<i32>() as u32;
                let st2 = unsafe {
                    AudioObjectGetPropertyData(
                        device_id,
                        &hog_addr,
                        0,
                        ptr::null(),
                        &mut sz,
                        (&mut pid_val as *mut i32) as *mut c_void,
                    )
                };
                if st2 != 0 || pid_val != my_pid {
                    return Err(ResonanceError::BitPerfectBlocked(format!(
                        "CoreAudio Hog Mode on '{uid}' is held by another process (pid {pid_val})"
                    )));
                }
                hog_acquired = true;
            }

            let release_hog = |acquired: bool| {
                if acquired {
                    let release_pid: i32 = -1;
                    unsafe {
                        let _ = AudioObjectSetPropertyData(
                            device_id,
                            &hog_addr,
                            0,
                            ptr::null(),
                            std::mem::size_of::<i32>() as u32,
                            (&release_pid as *const i32) as *const c_void,
                        );
                    }
                }
            };

            let streams = output_streams(device_id);
            let mut chosen: Option<(
                usize,
                AudioStreamID,
                AudioStreamBasicDescription,
                BitPerfectPcmFormat,
                bool,
            )> = None;
            let mut last_err = None;
            for (idx, st_id) in streams.into_iter().enumerate() {
                let avail = stream_available_physical_formats(st_id);
                match select_best_coreaudio_physical_format(spec, &avail, require_exclusive) {
                    Ok((asbd, bp_fmt, is_non_mixable)) => {
                        chosen = Some((idx, st_id, asbd, bp_fmt, is_non_mixable));
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            let (stream_index, stream_id, target_asbd, pcm_format, selected_non_mixable) =
                match chosen {
                    Some(c) => c,
                    None => {
                        release_hog(hog_acquired);
                        return Err(last_err.unwrap_or_else(|| {
                            ResonanceError::BitPerfectBlocked(format!(
                                "CoreAudio DAC '{uid}' has no integer output streams matching {} Hz / {}-bit",
                                spec.sample_rate, spec.bit_depth
                            ))
                        }));
                    }
                };

            let previous_physical_format = get_physical_format(stream_id);
            let phys_addr = prop_addr(
                K_AUDIO_STREAM_PROPERTY_PHYSICAL_FORMAT,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            );
            let restore_previous_format = || {
                if let Some(prev) = previous_physical_format {
                    unsafe {
                        let _ = AudioObjectSetPropertyData(
                            stream_id,
                            &phys_addr,
                            0,
                            ptr::null(),
                            std::mem::size_of::<AudioStreamBasicDescription>() as u32,
                            (&prev as *const AudioStreamBasicDescription) as *const c_void,
                        );
                    }
                }
            };

            // Lock hardware nominal sample rate first so setting the physical format afterward
            // does not get reset by a subsequent sample-rate transition.
            let rate_addr = prop_addr(
                K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            );
            let target_rate = spec.sample_rate as f64;
            let _ = unsafe {
                AudioObjectSetPropertyData(
                    device_id,
                    &rate_addr,
                    0,
                    ptr::null(),
                    std::mem::size_of::<f64>() as u32,
                    (&target_rate as *const f64) as *const c_void,
                )
            };

            let deadline = Instant::now() + Duration::from_secs(2);
            let mut locked_ok = false;
            let mut observed_rate = 0.0f64;
            while Instant::now() < deadline {
                if let Some(cur) = get_nominal_sample_rate(device_id) {
                    observed_rate = cur;
                    if (cur - target_rate).abs() < 0.5 {
                        locked_ok = true;
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(15));
            }
            if !locked_ok {
                release_hog(hog_acquired);
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "CoreAudio DAC '{uid}' failed to lock native clock to {} Hz (stayed at {observed_rate:.1} Hz) — aborting to prevent resampling",
                    spec.sample_rate
                )));
            }

            let set_phys = unsafe {
                AudioObjectSetPropertyData(
                    stream_id,
                    &phys_addr,
                    0,
                    ptr::null(),
                    std::mem::size_of::<AudioStreamBasicDescription>() as u32,
                    (&target_asbd as *const AudioStreamBasicDescription) as *const c_void,
                )
            };
            if set_phys != 0 {
                release_hog(hog_acquired);
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "CoreAudio DAC '{uid}' rejected Integer Mode format {pcm_format} @ {} Hz (OSStatus {set_phys})",
                    spec.sample_rate
                )));
            }

            // Read back both physical and virtual stream formats to confirm the IOProc receives
            // integer PCM rather than CoreAudio's Float32 mixable stream format.
            let fmt_deadline = Instant::now() + Duration::from_millis(600);
            let mut verified_integer_stream = false;
            let mut verified_non_mixable = false;
            while Instant::now() < fmt_deadline {
                let phys_cur = get_physical_format(stream_id);
                let virt_cur = get_virtual_format(stream_id);
                if let (Some(p), Some(v)) = (phys_cur, virt_cur) {
                    let phys_ok = classify_coreaudio_asbd(&p) == Some(pcm_format)
                        && (p.m_sample_rate - target_rate).abs() < 0.5
                        && p.m_channels_per_frame == spec.channels as u32;
                    let virt_ok = classify_coreaudio_asbd(&v) == Some(pcm_format)
                        && (v.m_sample_rate - target_rate).abs() < 0.5
                        && v.m_channels_per_frame == spec.channels as u32;
                    let non_mix = (p.m_format_flags & K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE) != 0;
                    if phys_ok && virt_ok && (!require_exclusive || non_mix) {
                        verified_integer_stream = true;
                        verified_non_mixable = non_mix;
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(15));
            }
            if !verified_integer_stream {
                restore_previous_format();
                release_hog(hog_acquired);
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "CoreAudio DAC '{uid}' did not commit non-mixable integer physical/virtual stream format {pcm_format} @ {} Hz",
                    spec.sample_rate
                )));
            }

            let unity_volume = is_coreaudio_output_unity_volume(device_id, spec.channels);
            let verified_exclusive = hog_acquired && selected_non_mixable && verified_non_mixable;

            let frame_bytes = spec.channels as usize * pcm_format.bytes_per_sample();
            let bytes_per_sec = spec.sample_rate as usize * frame_bytes;
            let ring = Arc::new(PcmRingBuffer::with_capacity_at_least(
                (bytes_per_sec / 4).max(65_536),
                frame_bytes,
            ));
            let callback_ctx = Box::into_raw(Box::new(CallbackContext {
                ring: Arc::clone(&ring),
                target_buffer_index: stream_index,
            }));

            let mut io_proc_id: AudioDeviceIOProcID = ptr::null_mut();
            let create_st = unsafe {
                AudioDeviceCreateIOProcID(
                    device_id,
                    coreaudio_io_proc,
                    callback_ctx as *mut c_void,
                    &mut io_proc_id,
                )
            };
            if create_st != 0 {
                unsafe { drop(Box::from_raw(callback_ctx)) };
                restore_previous_format();
                release_hog(hog_acquired);
                return Err(ResonanceError::AudioHardware(format!(
                    "CoreAudio AudioDeviceCreateIOProcID failed on '{uid}' (OSStatus {create_st})"
                )));
            }

            let start_st = unsafe { AudioDeviceStart(device_id, io_proc_id) };
            if start_st != 0 {
                unsafe {
                    let _ = AudioDeviceDestroyIOProcID(device_id, io_proc_id);
                    drop(Box::from_raw(callback_ctx));
                }
                restore_previous_format();
                release_hog(hog_acquired);
                return Err(ResonanceError::AudioHardware(format!(
                    "CoreAudio AudioDeviceStart failed on '{uid}' (OSStatus {start_st})"
                )));
            }

            info!(
                device = %uid,
                rate_hz = spec.sample_rate,
                source_bits = spec.bit_depth,
                hw_format = %pcm_format,
                channels = spec.channels,
                stream_index,
                verified_exclusive,
                unity_volume,
                "locked macOS CoreAudio DAC"
            );

            Ok(Self {
                device_id,
                stream_id,
                uid: uid.to_string(),
                spec: spec.clone(),
                pcm_format,
                ring,
                io_proc_id,
                callback_ctx,
                hog_acquired,
                verified_exclusive,
                unity_volume,
                previous_physical_format,
                started: true,
            })
        }
    }

    impl HardwareSink for CoreAudioExclusiveSink {
        fn negotiated_format(&self) -> BitPerfectPcmFormat {
            self.pcm_format
        }

        fn locked_sample_rate(&self) -> u32 {
            self.spec.sample_rate
        }

        fn device_description(&self) -> String {
            if self.verified_exclusive {
                format!(
                    "CoreAudio Exclusive Hog + Integer Mode ({}, {}, {} Hz)",
                    self.uid, self.pcm_format, self.spec.sample_rate
                )
            } else {
                format!(
                    "CoreAudio Shared Mode ({}, {}, {} Hz)",
                    self.uid, self.pcm_format, self.spec.sample_rate
                )
            }
        }

        fn is_verified_exclusive(&self) -> bool {
            self.verified_exclusive
        }

        fn is_unity_volume(&self) -> bool {
            self.unity_volume
        }

        fn write_interleaved_bytes(&mut self, data: &[u8]) -> Result<()> {
            let frame_bytes =
                (self.pcm_format.bytes_per_sample() * self.spec.channels.max(1) as usize).max(1);
            let aligned_len = data.len() - (data.len() % frame_bytes);
            if aligned_len == 0 {
                return Ok(());
            }
            if !self.started {
                let start_st = unsafe { AudioDeviceStart(self.device_id, self.io_proc_id) };
                if start_st != 0 {
                    return Err(ResonanceError::AudioHardware(format!(
                        "CoreAudio AudioDeviceStart failed on '{}' (OSStatus {start_st})",
                        self.uid
                    )));
                }
                self.started = true;
            }
            let slice = &data[..aligned_len];
            let mut offset = 0usize;
            let mut last_progress = Instant::now();
            while offset < slice.len() {
                let n = self.ring.push_slice(&slice[offset..]);
                if n > 0 {
                    offset += n;
                    last_progress = Instant::now();
                } else {
                    if last_progress.elapsed() >= Duration::from_secs(3) {
                        return Err(ResonanceError::AudioHardware(format!(
                            "CoreAudio DAC '{}' stopped consuming audio frames (device disconnected or stalled)",
                            self.uid
                        )));
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(())
        }

        fn drain(&mut self) -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(3);
            while self.ring.available_read() > 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            // Wait one extra hardware buffer quantum (~25 ms) so final samples reach the DAC
            thread::sleep(Duration::from_millis(25));
            Ok(())
        }

        fn drop_immediately(&mut self) -> Result<()> {
            self.ring.request_flush();
            if self.started {
                let st = unsafe { AudioDeviceStop(self.device_id, self.io_proc_id) };
                if st != 0 {
                    debug!(device = %self.uid, status = st, "CoreAudio AudioDeviceStop returned non-zero");
                }
                self.started = false;
            }
            self.ring.reset_when_stopped();
            Ok(())
        }

        fn queued_delay_frames(&self) -> Option<u64> {
            if !self.started {
                return Some(0);
            }
            let frame_bytes =
                (self.pcm_format.bytes_per_sample() * self.spec.channels.max(1) as usize).max(1);
            let ring_frames = (self.ring.available_read() / frame_bytes) as u64;
            // Account for one hardware IO buffer (~10 ms) beyond the lock-free ring buffer.
            let io_frames = (self.spec.sample_rate as u64) / 100;
            Some(ring_frames.saturating_add(io_frames))
        }

        fn startup_latency_ms(&self) -> u32 {
            20
        }
    }

    impl Drop for CoreAudioExclusiveSink {
        fn drop(&mut self) {
            if self.started {
                unsafe {
                    let _ = AudioDeviceStop(self.device_id, self.io_proc_id);
                }
                self.started = false;
            }
            if !self.io_proc_id.is_null() {
                unsafe {
                    let _ = AudioDeviceDestroyIOProcID(self.device_id, self.io_proc_id);
                }
                self.io_proc_id = ptr::null_mut();
            }
            if !self.callback_ctx.is_null() {
                unsafe {
                    drop(Box::from_raw(self.callback_ctx));
                }
                self.callback_ctx = ptr::null_mut();
            }
            if let Some(prev) = self.previous_physical_format.take() {
                let phys_addr = prop_addr(
                    K_AUDIO_STREAM_PROPERTY_PHYSICAL_FORMAT,
                    K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                );
                unsafe {
                    let _ = AudioObjectSetPropertyData(
                        self.stream_id,
                        &phys_addr,
                        0,
                        ptr::null(),
                        std::mem::size_of::<AudioStreamBasicDescription>() as u32,
                        (&prev as *const AudioStreamBasicDescription) as *const c_void,
                    );
                }
            }
            if self.hog_acquired {
                let hog_addr = prop_addr(
                    K_AUDIO_DEVICE_PROPERTY_HOG_MODE,
                    K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                );
                let release_pid: i32 = -1;
                let st = unsafe {
                    AudioObjectSetPropertyData(
                        self.device_id,
                        &hog_addr,
                        0,
                        ptr::null(),
                        std::mem::size_of::<i32>() as u32,
                        (&release_pid as *const i32) as *const c_void,
                    )
                };
                if st != 0 {
                    warn!(device = %self.uid, status = st, "failed to release CoreAudio Hog Mode on drop");
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_hal::{CoreAudioExclusiveSink, enumerate_coreaudio_hardware_devices};

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_ranged(
        min_rate: f64,
        max_rate: f64,
        flags: u32,
        bits: u32,
        bytes_per_sample: u32,
        channels: u32,
    ) -> AudioStreamRangedDescription {
        let bpf = bytes_per_sample * channels;
        AudioStreamRangedDescription {
            m_format: AudioStreamBasicDescription {
                m_sample_rate: max_rate,
                m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
                m_format_flags: flags,
                m_bytes_per_packet: bpf,
                m_frames_per_packet: 1,
                m_bytes_per_frame: bpf,
                m_channels_per_frame: channels,
                m_bits_per_channel: bits,
                m_reserved: 0,
            },
            m_sample_rate_range: AudioValueRange {
                m_minimum: min_rate,
                m_maximum: max_rate,
            },
        }
    }

    #[test]
    fn test_coreaudio_asbd_rejects_float_and_maps_exact_integer_layouts() {
        let float_asbd = mk_ranged(
            44_100.0,
            192_000.0,
            K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
            32,
            4,
            2,
        )
        .m_format;
        assert_eq!(
            classify_coreaudio_asbd(&float_asbd),
            None,
            "floating-point CoreAudio mixer stream MUST be rejected"
        );

        let be_asbd = mk_ranged(
            44_100.0,
            44_100.0,
            K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER
                | K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN
                | K_AUDIO_FORMAT_FLAG_IS_PACKED,
            16,
            2,
            2,
        )
        .m_format;
        assert_eq!(classify_coreaudio_asbd(&be_asbd), None);

        let s16 = mk_ranged(
            44_100.0,
            44_100.0,
            K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER
                | K_AUDIO_FORMAT_FLAG_IS_PACKED
                | K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE,
            16,
            2,
            2,
        )
        .m_format;
        assert_eq!(classify_coreaudio_asbd(&s16), Some(BitPerfectPcmFormat::S16Le));

        let s24_3 = mk_ranged(
            96_000.0,
            96_000.0,
            K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER
                | K_AUDIO_FORMAT_FLAG_IS_PACKED
                | K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE,
            24,
            3,
            2,
        )
        .m_format;
        assert_eq!(
            classify_coreaudio_asbd(&s24_3),
            Some(BitPerfectPcmFormat::S24_3Le)
        );

        let s24_high = mk_ranged(
            192_000.0,
            192_000.0,
            K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER | K_AUDIO_FORMAT_FLAG_IS_ALIGNED_HIGH,
            24,
            4,
            2,
        )
        .m_format;
        assert_eq!(
            classify_coreaudio_asbd(&s24_high),
            Some(BitPerfectPcmFormat::S24In32HighLe)
        );

        let s24_low = mk_ranged(
            192_000.0,
            192_000.0,
            K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER,
            24,
            4,
            2,
        )
        .m_format;
        assert_eq!(
            classify_coreaudio_asbd(&s24_low),
            Some(BitPerfectPcmFormat::S24In32LowLe)
        );

        let s32 = mk_ranged(
            384_000.0,
            384_000.0,
            K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER
                | K_AUDIO_FORMAT_FLAG_IS_PACKED
                | K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE,
            32,
            4,
            2,
        )
        .m_format;
        assert_eq!(classify_coreaudio_asbd(&s32), Some(BitPerfectPcmFormat::S32Le));
    }

    #[test]
    fn test_coreaudio_physical_format_prefers_non_mixable_integer_and_blocks_mismatch() {
        let int_flags = K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER | K_AUDIO_FORMAT_FLAG_IS_PACKED;
        let non_mixable = int_flags | K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE;
        let available = vec![
            // Mixable float (must be ignored)
            mk_ranged(
                44_100.0,
                192_000.0,
                K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
                32,
                4,
                2,
            ),
            // Mixable 24-bit integer
            mk_ranged(44_100.0, 96_000.0, int_flags, 24, 3, 2),
            // True non-mixable Integer Mode 24-bit
            mk_ranged(44_100.0, 96_000.0, non_mixable, 24, 3, 2),
            // 16-bit Integer Mode
            mk_ranged(44_100.0, 48_000.0, non_mixable, 16, 2, 2),
        ];

        // 24/96 selects non-mixable 24-bit Integer Mode at exact 96000 Hz
        let spec_24_96 = AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
        };
        let (asbd, fmt, non_mix) =
            select_best_coreaudio_physical_format(&spec_24_96, &available, true).unwrap();
        assert_eq!(fmt, BitPerfectPcmFormat::S24_3Le);
        assert!(non_mix);
        assert_eq!(asbd.m_sample_rate, 96_000.0);
        assert_ne!(asbd.m_format_flags & K_AUDIO_FORMAT_FLAG_IS_NON_MIXABLE, 0);

        // Mixable-only integer formats must be rejected when exclusive Integer Mode is required
        let mixable_only = vec![mk_ranged(44_100.0, 96_000.0, int_flags, 24, 3, 2)];
        assert!(matches!(
            select_best_coreaudio_physical_format(&spec_24_96, &mixable_only, true).unwrap_err(),
            ResonanceError::BitPerfectBlocked(_)
        ));

        // 24/192 must be blocked (only float exists at 192 kHz, no integer format)
        let spec_24_192 = AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 192_000,
            bit_depth: 24,
            channels: 2,
        };
        let err = select_best_coreaudio_physical_format(&spec_24_192, &available, true).unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));

        // 32/96 must be blocked (DAC max integer depth is 24-bit; never truncate)
        let spec_32_96 = AudioFormatSpec {
            codec: AudioCodec::Wav,
            sample_rate: 96_000,
            bit_depth: 32,
            channels: 2,
        };
        let err32 = select_best_coreaudio_physical_format(&spec_32_96, &available, true).unwrap_err();
        assert!(matches!(err32, ResonanceError::BitPerfectBlocked(_)));

        // Strict exclusive path validation
        assert_eq!(
            parse_coreaudio_hw_path("coreaudio:AppleUSBAudioEngine:Topping:D90", true).unwrap(),
            "AppleUSBAudioEngine:Topping:D90"
        );
        assert!(matches!(
            parse_coreaudio_hw_path("default", true).unwrap_err(),
            ResonanceError::BitPerfectBlocked(_)
        ));
    }
}
