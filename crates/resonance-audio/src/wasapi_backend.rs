//! Windows WASAPI **Exclusive Mode** (Event-Driven, Integer PCM) bit-perfect backend.
//!
//! Bit-perfect playback to audiophile USB/PCIe/S/PDIF DACs on Windows 10/11:
//! - Opens the physical audio endpoint in **WASAPI Exclusive Mode**
//!   (`AUDCLNT_SHAREMODE_EXCLUSIVE | AUDCLNT_STREAMFLAGS_EVENTCALLBACK`) — completely bypassing
//!   the Windows Audio Engine mixer, APOs, spatializers, and software sample-rate converters.
//! - never passes `AUDCLNT_SHAREMODE_SHARED` or `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`.
//! - Constructs exact `WAVEFORMATEXTENSIBLE` integer PCM descriptors (`KSDATAFORMAT_SUBTYPE_PCM`,
//!   **never** `IEEE_FLOAT`) and probes `IAudioClient::IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE)`
//!   in tightest non-truncating bit-depth order (`S16Le`, `S24_3Le`, `S24In32HighLe`, `S32Le`).
//! - Handles `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` automatically per Microsoft's WASAPI Exclusive
//!   buffer-alignment specification and elevates the audio worker thread via MMCSS `"Pro Audio"`.
//! - Refuses playback (`BitPerfectBlocked`) if the DAC does not natively accept the track's exact
//!   sample rate and non-truncating integer bit depth.
//!
//! All format-building, candidate-ordering, alignment-math, and capability helpers are compiled
//! and unit-tested on **all** platforms (including Linux CI), while the Win32 COM implementation
//! compiles under `#[cfg(target_os = "windows")]`.

use resonance_core::{
    AudioCodec, AudioFormatSpec, BitPerfectPcmFormat, DeviceCapabilities, ResonanceError, Result,
};

/// Standard audiophile PCM sample rates probed on Windows WASAPI Exclusive DAC endpoints.
pub const WASAPI_PROBE_SAMPLE_RATES: &[u32] = &[
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
];

pub const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
pub const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

/// Pure-Rust representation of a Windows `WAVEFORMATEXTENSIBLE` integer PCM descriptor
/// (`KSDATAFORMAT_SUBTYPE_PCM`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WasapiPcmDescriptor {
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub cb_size: u16,
    pub valid_bits_per_sample: u16,
    pub channel_mask: u32,
    /// Always `true` — Resonance never requests `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
    pub is_integer_pcm: bool,
}

/// Validate and strip the `wasapi:` prefix from a Windows endpoint hardware path.
pub fn parse_wasapi_hw_path(hw_device_path: &str, require_exclusive: bool) -> Result<&str> {
    if let Some(ep_id) = hw_device_path.strip_prefix("wasapi:") {
        let trimmed = ep_id.trim();
        if trimmed.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "WASAPI device path 'wasapi:' is missing an endpoint ID".into(),
            ));
        }
        Ok(trimmed)
    } else if require_exclusive {
        Err(ResonanceError::BitPerfectBlocked(format!(
            "refusing non-exclusive Windows device '{hw_device_path}': strict bit-perfect mode requires direct 'wasapi:<endpoint-id>' in WASAPI Exclusive Mode"
        )))
    } else {
        Ok(hw_device_path.trim())
    }
}

/// Standard Microsoft `SPEAKER_*` channel bitmask for `WAVEFORMATEXTENSIBLE::dwChannelMask`.
pub fn wasapi_channel_mask(channels: u8) -> u32 {
    match channels {
        1 => 0x0000_0004, // SPEAKER_FRONT_CENTER
        2 => 0x0000_0003, // SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
        4 => 0x0000_0033, // Quad
        6 => 0x0000_003F, // 5.1
        8 => 0x0000_063F, // 7.1
        n => {
            if n == 0 || n >= 32 {
                0
            } else {
                (1u32 << n) - 1
            }
        }
    }
}

/// Build an exact integer PCM `WAVEFORMATEXTENSIBLE` descriptor for `spec` + `pcm_fmt`.
///
/// Note: Windows WASAPI defines 24-bit integer PCM inside 32-bit containers
/// (`wBitsPerSample = 32, wValidBitsPerSample = 24`) as strictly **MSB-aligned** with
/// zero-padded LSBs — which corresponds bit-for-bit to [`BitPerfectPcmFormat::S24In32HighLe`].
pub fn build_wasapi_pcm_descriptor(
    spec: &AudioFormatSpec,
    pcm_fmt: BitPerfectPcmFormat,
    use_legacy_wave_pcm: bool,
) -> Result<WasapiPcmDescriptor> {
    if spec.channels == 0 {
        return Err(ResonanceError::InvalidArgument(
            "audio stream cannot have 0 channels".into(),
        ));
    }
    if !pcm_fmt.preserves_bit_depth(spec.bit_depth) {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "refusing bit-depth truncation: {}-bit source into {pcm_fmt}",
            spec.bit_depth
        )));
    }

    let (bits_per_sample, valid_bits_per_sample): (u16, u16) = match pcm_fmt {
        BitPerfectPcmFormat::S16Le => (16, 16),
        BitPerfectPcmFormat::S24_3Le => (24, 24),
        BitPerfectPcmFormat::S24In32HighLe => (32, 24),
        BitPerfectPcmFormat::S32Le => (32, 32),
        BitPerfectPcmFormat::S24In32LowLe => {
            return Err(ResonanceError::BitPerfectBlocked(
                "WASAPI 24-in-32 integer PCM is strictly MSB-aligned (S24In32HighLe), not LSB-aligned".into(),
            ));
        }
    };

    let bytes_per_sample = bits_per_sample / 8;
    let block_align = bytes_per_sample.saturating_mul(spec.channels as u16);
    let avg_bytes_per_sec = spec.sample_rate.saturating_mul(block_align as u32);

    if use_legacy_wave_pcm {
        if pcm_fmt != BitPerfectPcmFormat::S16Le || spec.channels > 2 {
            return Err(ResonanceError::InvalidArgument(
                "legacy WAVE_FORMAT_PCM fallback is only valid for 16-bit mono/stereo PCM".into(),
            ));
        }
        return Ok(WasapiPcmDescriptor {
            format_tag: WAVE_FORMAT_PCM_TAG,
            channels: spec.channels as u16,
            sample_rate: spec.sample_rate,
            avg_bytes_per_sec,
            block_align,
            bits_per_sample: 16,
            cb_size: 0,
            valid_bits_per_sample: 16,
            channel_mask: 0,
            is_integer_pcm: true,
        });
    }

    Ok(WasapiPcmDescriptor {
        format_tag: WAVE_FORMAT_EXTENSIBLE_TAG,
        channels: spec.channels as u16,
        sample_rate: spec.sample_rate,
        avg_bytes_per_sec,
        block_align,
        bits_per_sample,
        cb_size: 22,
        valid_bits_per_sample,
        channel_mask: wasapi_channel_mask(spec.channels),
        is_integer_pcm: true,
    })
}

/// Priority-ordered list of strictly non-truncating WASAPI Exclusive integer PCM descriptors
/// to probe via `IAudioClient::IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE)`.
pub fn build_wasapi_candidate_formats(
    spec: &AudioFormatSpec,
) -> Result<Vec<(BitPerfectPcmFormat, WasapiPcmDescriptor)>> {
    let order: &[BitPerfectPcmFormat] = match spec.bit_depth {
        1..=16 => &[
            BitPerfectPcmFormat::S16Le,
            BitPerfectPcmFormat::S24_3Le,
            BitPerfectPcmFormat::S24In32HighLe,
            BitPerfectPcmFormat::S32Le,
        ],
        17..=24 => &[
            BitPerfectPcmFormat::S24_3Le,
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

    let mut out = Vec::new();
    for &fmt in order {
        out.push((fmt, build_wasapi_pcm_descriptor(spec, fmt, false)?));
        if fmt == BitPerfectPcmFormat::S16Le && spec.channels <= 2 {
            // Some USB Audio Class 1.0 drivers accept plain WAVE_FORMAT_PCM for 16-bit stereo
            out.push((fmt, build_wasapi_pcm_descriptor(spec, fmt, true)?));
        }
    }
    Ok(out)
}

/// Compute aligned WASAPI Exclusive buffer duration in 100-nanosecond units (`REFERENCE_TIME`)
/// from a driver's reported aligned frame count (used on `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`).
pub fn aligned_wasapi_period_hns(aligned_frames: u32, sample_rate: u32) -> i64 {
    if aligned_frames == 0 || sample_rate == 0 {
        return 100_000; // 10 ms safe fallback
    }
    ((10_000_000.0 * aligned_frames as f64) / sample_rate as f64 + 0.5) as i64
}

/// Build `DeviceCapabilities` for a Windows WASAPI Exclusive endpoint from its probed
/// native sample rates and supported integer PCM formats.
pub fn build_wasapi_capabilities(
    endpoint_id: &str,
    mut supported_rates: Vec<u32>,
    supported_formats: Vec<BitPerfectPcmFormat>,
) -> (DeviceCapabilities, Vec<BitPerfectPcmFormat>) {
    let mut native_bit_depths = Vec::new();
    for &fmt in &supported_formats {
        let bits = fmt.significant_bits();
        if !native_bit_depths.contains(&bits) {
            native_bit_depths.push(bits);
        }
        if fmt == BitPerfectPcmFormat::S32Le && !native_bit_depths.contains(&24) {
            native_bit_depths.push(24);
        }
    }

    supported_rates.sort_unstable();
    supported_rates.dedup();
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
        protocol_info: vec![format!("wasapi-exclusive:{endpoint_id}")],
    };

    (caps, supported_formats)
}

// =============================================================================
// Windows Native WASAPI Exclusive Mode COM Implementation
// =============================================================================

#[cfg(target_os = "windows")]
mod windows_wasapi {
    use super::*;
    use crate::platform::{HardwareOutputDevice, HardwareSink};
    use resonance_core::RendererKind;
    use std::ptr;
    use std::thread;
    use std::time::Duration;
    use tracing::{debug, info, warn};
    use windows::Win32::Devices::FunctionDiscovery::{
        PKEY_Device_FriendlyName, PKEY_DeviceInterface_FriendlyName,
    };
    use windows::Win32::Foundation::{
        CloseHandle, HANDLE, RPC_E_CHANGED_MODE, S_FALSE, S_OK, WAIT_OBJECT_0,
    };
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
        AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        AUDCLNT_STREAMOPTIONS_RAW, AudioCategory_Media, AudioClientProperties,
        DEVICE_STATE_ACTIVE, IAudioClient, IAudioClient2, IAudioRenderClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
        WAVEFORMATEXTENSIBLE_0, eRender,
    };
    use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM_READ,
    };
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
        WaitForSingleObject,
    };
    use windows::core::{HSTRING, Interface, PCWSTR, w};

    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init() -> Result<Self> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(ResonanceError::AudioHardware(format!(
                    "Windows COM CoInitializeEx failed: {hr:?}"
                )))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    fn to_win32_wfx(desc: &WasapiPcmDescriptor) -> WAVEFORMATEXTENSIBLE {
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: desc.format_tag,
                nChannels: desc.channels,
                nSamplesPerSec: desc.sample_rate,
                nAvgBytesPerSec: desc.avg_bytes_per_sec,
                nBlockAlign: desc.block_align,
                wBitsPerSample: desc.bits_per_sample,
                cbSize: desc.cb_size,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: desc.valid_bits_per_sample,
            },
            dwChannelMask: desc.channel_mask,
            SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
        }
    }

    fn is_exclusive_format_supported(client: &IAudioClient, desc: &WasapiPcmDescriptor) -> bool {
        let wfx = to_win32_wfx(desc);
        let hr = unsafe {
            client.IsFormatSupported(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                &wfx.Format as *const WAVEFORMATEX,
                None,
            )
        };
        hr == S_OK
    }

    fn request_raw_audio_stream(client: &IAudioClient) {
        if let Ok(client2) = client.cast::<IAudioClient2>() {
            let props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: false.into(),
                eCategory: AudioCategory_Media,
                Options: AUDCLNT_STREAMOPTIONS_RAW,
            };
            let _ = unsafe { client2.SetClientProperties(&props) };
        }
    }

    fn is_wasapi_endpoint_unity_volume(device: &IMMDevice) -> bool {
        let Ok(ep_vol) = (unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) })
        else {
            return true;
        };
        if let Ok(muted) = unsafe { ep_vol.GetMute() }
            && muted.as_bool()
        {
            return false;
        }
        if let Ok(scalar) = unsafe { ep_vol.GetMasterVolumeLevelScalar() }
            && scalar < 0.999
        {
            return false;
        }
        true
    }

    fn read_endpoint_id(device: &IMMDevice) -> Option<String> {
        let raw = unsafe { device.GetId() }.ok()?;
        let text = unsafe { raw.to_string() }.ok();
        unsafe { CoTaskMemFree(Some(raw.0 as *const _)) };
        text
    }

    fn read_endpoint_strings(device: &IMMDevice) -> (String, Option<String>) {
        let mut friendly = "Windows Audio Device".to_string();
        let mut iface_name = None;
        if let Ok(store) = unsafe { device.OpenPropertyStore(STGM_READ) } {
            if let Ok(val) = unsafe { store.GetValue(&PKEY_Device_FriendlyName) } {
                let s = val.to_string();
                if !s.trim().is_empty() {
                    friendly = s;
                }
            }
            if let Ok(val) = unsafe { store.GetValue(&PKEY_DeviceInterface_FriendlyName) } {
                let s = val.to_string();
                if !s.trim().is_empty() {
                    iface_name = Some(s);
                }
            }
        }
        (friendly, iface_name)
    }

    fn probe_wasapi_endpoint(
        device: &IMMDevice,
        endpoint_id: &str,
    ) -> (DeviceCapabilities, Vec<BitPerfectPcmFormat>) {
        let mut supported_rates = Vec::new();
        let mut supported_formats = Vec::new();

        match unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
            Ok(client) => {
                let formats_to_test = [
                    BitPerfectPcmFormat::S16Le,
                    BitPerfectPcmFormat::S24_3Le,
                    BitPerfectPcmFormat::S24In32HighLe,
                    BitPerfectPcmFormat::S32Le,
                ];
                for &rate in WASAPI_PROBE_SAMPLE_RATES {
                    let mut rate_ok = false;
                    for &fmt in &formats_to_test {
                        let spec = AudioFormatSpec {
                            codec: AudioCodec::Flac,
                            sample_rate: rate,
                            bit_depth: fmt.significant_bits(),
                            channels: 2,
                        };
                        let ok = build_wasapi_pcm_descriptor(&spec, fmt, false)
                            .map(|d| is_exclusive_format_supported(&client, &d))
                            .unwrap_or(false)
                            || (fmt == BitPerfectPcmFormat::S16Le
                                && build_wasapi_pcm_descriptor(&spec, fmt, true)
                                    .map(|d| is_exclusive_format_supported(&client, &d))
                                    .unwrap_or(false));
                        if ok {
                            rate_ok = true;
                            if !supported_formats.contains(&fmt) {
                                supported_formats.push(fmt);
                            }
                        }
                    }
                    if rate_ok {
                        supported_rates.push(rate);
                    }
                }
            }
            Err(e) => {
                debug!(endpoint_id, error = %e, "could not activate IAudioClient for WASAPI probing");
            }
        }

        build_wasapi_capabilities(endpoint_id, supported_rates, supported_formats)
    }

    /// Enumerate all active Windows render audio endpoints capable of WASAPI Exclusive Mode.
    pub fn enumerate_wasapi_hardware_devices() -> Vec<HardwareOutputDevice> {
        let Ok(_com) = ComGuard::init() else {
            return Vec::new();
        };

        let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
            (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
        else {
            return Vec::new();
        };

        let Ok(collection) =
            (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
        else {
            return Vec::new();
        };

        let count = unsafe { collection.GetCount() }.unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);

        for i in 0..count {
            let Ok(device) = (unsafe { collection.Item(i) }) else {
                continue;
            };
            let Some(ep_id) = read_endpoint_id(&device) else {
                continue;
            };
            let (friendly_name, iface_name) = read_endpoint_strings(&device);
            let (caps, supported_pcm_formats) = probe_wasapi_endpoint(&device, &ep_id);
            let hw_path = format!("wasapi:{ep_id}");

            out.push(HardwareOutputDevice {
                id: hw_path.clone(),
                hw_device_path: hw_path,
                name: format!("{friendly_name} (WASAPI Exclusive)"),
                manufacturer: iface_name,
                model: Some(friendly_name),
                renderer_kind: RendererKind::LocalWasapi,
                capabilities: caps,
                supported_pcm_formats,
            });
        }

        out
    }

    /// Active Windows WASAPI Exclusive Mode (Event-Driven) hardware sink.
    pub struct WasapiExclusiveSink {
        audio_client: IAudioClient,
        render_client: IAudioRenderClient,
        event_handle: HANDLE,
        mmcss_handle: Option<HANDLE>,
        endpoint_id: String,
        friendly_name: String,
        spec: AudioFormatSpec,
        pcm_format: BitPerfectPcmFormat,
        buffer_frames: u32,
        frame_bytes: usize,
        period_bytes: usize,
        period_duration: Duration,
        pending: Vec<u8>,
        period_scratch: Vec<u8>,
        started: bool,
        unity_volume: bool,
        // Must remain the last field so `IAudioClient` and `IAudioRenderClient` are released
        // before `ComGuard::drop` invokes `CoUninitialize`.
        _com: ComGuard,
    }

    // SAFETY: `WasapiExclusiveSink` is created, used, and dropped exclusively on one Resonance
    // dedicated audio worker thread (`COINIT_MULTITHREADED`).
    unsafe impl Send for WasapiExclusiveSink {}

    impl WasapiExclusiveSink {
        pub fn open(
            hw_device_path: &str,
            spec: &AudioFormatSpec,
            require_exclusive: bool,
        ) -> Result<Self> {
            let endpoint_id = parse_wasapi_hw_path(hw_device_path, require_exclusive)?;
            let com = ComGuard::init()?;

            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| {
                    ResonanceError::AudioHardware(format!(
                        "Windows IMMDeviceEnumerator creation failed: {e}"
                    ))
                })?;

            let wide_id = HSTRING::from(endpoint_id);
            let device = unsafe { enumerator.GetDevice(PCWSTR(wide_id.as_ptr())) }.map_err(|e| {
                ResonanceError::DeviceNotFound(format!(
                    "WASAPI audio endpoint '{endpoint_id}' not found: {e}"
                ))
            })?;
            let (friendly_name, _) = read_endpoint_strings(&device);
            let unity_volume = is_wasapi_endpoint_unity_volume(&device);

            let mut audio_client =
                unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }.map_err(|e| {
                    ResonanceError::AudioHardware(format!(
                        "WASAPI Activate(IAudioClient) failed on '{friendly_name}': {e}"
                    ))
                })?;
            request_raw_audio_stream(&audio_client);

            let candidates = build_wasapi_candidate_formats(spec)?;
            let Some((pcm_format, chosen_desc)) = candidates
                .into_iter()
                .find(|(_, desc)| is_exclusive_format_supported(&audio_client, desc))
            else {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "WASAPI Exclusive DAC '{friendly_name}' does not natively support {} Hz / {}-bit integer PCM ({} ch) — refusing Windows shared mixer & resampling",
                    spec.sample_rate, spec.bit_depth, spec.channels
                )));
            };

            let wfx = to_win32_wfx(&chosen_desc);

            let mut default_period: i64 = 0;
            let mut min_period: i64 = 0;
            unsafe {
                audio_client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period))
            }
            .map_err(|e| {
                ResonanceError::AudioHardware(format!("WASAPI GetDevicePeriod failed: {e}"))
            })?;
            let mut period_hns = if default_period > 0 {
                default_period.max(min_period)
            } else {
                min_period.max(100_000)
            };

            let init_res = unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period_hns,
                    period_hns,
                    &wfx.Format as *const WAVEFORMATEX,
                    None,
                )
            };

            if let Err(err) = init_res {
                if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                    let aligned_frames = unsafe { audio_client.GetBufferSize() }.map_err(|e| {
                        ResonanceError::AudioHardware(format!(
                            "WASAPI GetBufferSize after alignment mismatch failed: {e}"
                        ))
                    })?;
                    period_hns = aligned_wasapi_period_hns(aligned_frames, spec.sample_rate);
                    drop(audio_client);
                    audio_client =
                        unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }.map_err(
                            |e| {
                                ResonanceError::AudioHardware(format!(
                                    "WASAPI re-activate failed: {e}"
                                ))
                            },
                        )?;
                    request_raw_audio_stream(&audio_client);
                    unsafe {
                        audio_client.Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            period_hns,
                            period_hns,
                            &wfx.Format as *const WAVEFORMATEX,
                            None,
                        )
                    }
                    .map_err(|e| {
                        ResonanceError::AudioHardware(format!(
                            "WASAPI Exclusive Initialize failed on '{friendly_name}' (after alignment): {e} (is another app holding Exclusive Mode?)"
                        ))
                    })?;
                } else {
                    return Err(ResonanceError::AudioHardware(format!(
                        "WASAPI Exclusive Initialize failed on '{friendly_name}': {err} (is 'Allow applications to take exclusive control' enabled in Windows Sound settings?)"
                    )));
                }
            }

            let buffer_frames = unsafe { audio_client.GetBufferSize() }.map_err(|e| {
                ResonanceError::AudioHardware(format!("WASAPI GetBufferSize failed: {e}"))
            })?;
            let frame_bytes = chosen_desc.block_align as usize;
            let period_bytes = (buffer_frames as usize)
                .checked_mul(frame_bytes)
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    ResonanceError::AudioHardware(format!(
                        "WASAPI driver reported invalid exclusive period geometry on '{friendly_name}' (buffer_frames={buffer_frames}, frame_bytes={frame_bytes})"
                    ))
                })?;

            let event_handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(|e| {
                    ResonanceError::AudioHardware(format!("Win32 CreateEventW failed: {e}"))
                })?;

            if let Err(e) = unsafe { audio_client.SetEventHandle(event_handle) } {
                unsafe {
                    let _ = CloseHandle(event_handle);
                }
                return Err(ResonanceError::AudioHardware(format!(
                    "WASAPI SetEventHandle failed: {e}"
                )));
            }

            let render_client: IAudioRenderClient =
                unsafe { audio_client.GetService() }.map_err(|e| {
                    unsafe {
                        let _ = CloseHandle(event_handle);
                    }
                    ResonanceError::AudioHardware(format!(
                        "WASAPI GetService(IAudioRenderClient) failed: {e}"
                    ))
                })?;

            let mut task_idx = 0u32;
            let mmcss_handle =
                unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_idx) }.ok();

            let cleanup_open_handles = |ev: HANDLE, mmcss: Option<HANDLE>| unsafe {
                if let Some(h) = mmcss {
                    let _ = AvRevertMmThreadCharacteristics(h);
                }
                let _ = CloseHandle(ev);
            };

            unsafe {
                let buf_ptr = render_client.GetBuffer(buffer_frames).map_err(|e| {
                    cleanup_open_handles(event_handle, mmcss_handle);
                    ResonanceError::AudioHardware(format!("WASAPI initial GetBuffer failed: {e}"))
                })?;
                ptr::write_bytes(buf_ptr, 0, period_bytes);
                render_client
                    .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .map_err(|e| {
                        cleanup_open_handles(event_handle, mmcss_handle);
                        ResonanceError::AudioHardware(format!(
                            "WASAPI initial ReleaseBuffer failed: {e}"
                        ))
                    })?;
            }

            unsafe { audio_client.Start() }.map_err(|e| {
                cleanup_open_handles(event_handle, mmcss_handle);
                ResonanceError::AudioHardware(format!("WASAPI Start failed: {e}"))
            })?;

            let period_duration = Duration::from_nanos((period_hns.max(10_000) as u64) * 100);

            info!(
                device = %friendly_name,
                endpoint_id,
                rate_hz = spec.sample_rate,
                source_bits = spec.bit_depth,
                hw_format = %pcm_format,
                channels = spec.channels,
                buffer_frames,
                unity_volume,
                "locked Windows WASAPI DAC in Exclusive Event-Driven mode"
            );

            Ok(Self {
                audio_client,
                render_client,
                event_handle,
                mmcss_handle,
                endpoint_id: endpoint_id.to_string(),
                friendly_name,
                spec: spec.clone(),
                pcm_format,
                buffer_frames,
                frame_bytes,
                period_bytes,
                period_duration,
                pending: Vec::with_capacity(period_bytes.saturating_mul(2)),
                period_scratch: Vec::with_capacity(period_bytes),
                started: true,
                unity_volume,
                _com: com,
            })
        }

        fn prime_silent_buffer(&mut self) -> Result<()> {
            unsafe {
                let buf_ptr = self
                    .render_client
                    .GetBuffer(self.buffer_frames)
                    .map_err(|e| {
                        ResonanceError::AudioHardware(format!("WASAPI prime GetBuffer failed: {e}"))
                    })?;
                ptr::write_bytes(buf_ptr, 0, self.period_bytes);
                self.render_client
                    .ReleaseBuffer(self.buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .map_err(|e| {
                        ResonanceError::AudioHardware(format!(
                            "WASAPI prime ReleaseBuffer failed: {e}"
                        ))
                    })?;
            }
            Ok(())
        }

        fn push_one_period(&mut self, period_slice: &[u8]) -> Result<()> {
            debug_assert_eq!(period_slice.len(), self.period_bytes);
            let wait = unsafe { WaitForSingleObject(self.event_handle, 2_000) };
            if wait != WAIT_OBJECT_0 {
                return Err(ResonanceError::AudioHardware(format!(
                    "WASAPI Exclusive event wait timed out on '{}'",
                    self.friendly_name
                )));
            }
            unsafe {
                let dst = self
                    .render_client
                    .GetBuffer(self.buffer_frames)
                    .map_err(|e| {
                        ResonanceError::AudioHardware(format!("WASAPI GetBuffer failed: {e}"))
                    })?;
                ptr::copy_nonoverlapping(period_slice.as_ptr(), dst, self.period_bytes);
                self.render_client
                    .ReleaseBuffer(self.buffer_frames, 0)
                    .map_err(|e| {
                        ResonanceError::AudioHardware(format!("WASAPI ReleaseBuffer failed: {e}"))
                    })?;
            }
            Ok(())
        }

        fn flush_full_periods(&mut self) -> Result<()> {
            while self.pending.len() >= self.period_bytes {
                self.period_scratch.clear();
                self.period_scratch
                    .extend_from_slice(&self.pending[..self.period_bytes]);
                self.pending.drain(..self.period_bytes);
                let mut scratch = std::mem::take(&mut self.period_scratch);
                let res = self.push_one_period(&scratch);
                scratch.clear();
                self.period_scratch = scratch;
                res?;
            }
            Ok(())
        }
    }

    impl HardwareSink for WasapiExclusiveSink {
        fn negotiated_format(&self) -> BitPerfectPcmFormat {
            self.pcm_format
        }

        fn locked_sample_rate(&self) -> u32 {
            self.spec.sample_rate
        }

        fn device_description(&self) -> String {
            format!(
                "WASAPI Exclusive Mode ({}, {}, {} Hz)",
                self.friendly_name, self.pcm_format, self.spec.sample_rate
            )
        }

        fn is_verified_exclusive(&self) -> bool {
            true
        }

        fn is_unity_volume(&self) -> bool {
            self.unity_volume
        }

        fn write_interleaved_bytes(&mut self, data: &[u8]) -> Result<()> {
            if data.is_empty() {
                return Ok(());
            }
            if !self.started {
                self.prime_silent_buffer()?;
                unsafe { self.audio_client.Start() }.map_err(|e| {
                    ResonanceError::AudioHardware(format!("WASAPI Start failed: {e}"))
                })?;
                self.started = true;
            }

            self.pending.extend_from_slice(data);
            self.flush_full_periods()
        }

        fn drain(&mut self) -> Result<()> {
            if !self.pending.is_empty() {
                if !self.started {
                    self.prime_silent_buffer()?;
                    unsafe { self.audio_client.Start() }.map_err(|e| {
                        ResonanceError::AudioHardware(format!("WASAPI Start failed: {e}"))
                    })?;
                    self.started = true;
                }
                self.flush_full_periods()?;
                if !self.pending.is_empty() {
                    // Pad final partial hardware period with digital silence (0x00) without touching audio bytes
                    self.period_scratch.clear();
                    self.period_scratch.extend_from_slice(&self.pending);
                    self.period_scratch.resize(self.period_bytes, 0u8);
                    self.pending.clear();
                    let mut scratch = std::mem::take(&mut self.period_scratch);
                    let res = self.push_one_period(&scratch);
                    scratch.clear();
                    self.period_scratch = scratch;
                    res?;
                }
            }
            // Wait one full hardware period so the DAC clocks out the final integer frame
            thread::sleep(self.period_duration + Duration::from_millis(10));
            Ok(())
        }

        fn drop_immediately(&mut self) -> Result<()> {
            self.pending.clear();
            if self.started {
                let _ = unsafe { self.audio_client.Stop() };
                let _ = unsafe { self.audio_client.Reset() };
                self.started = false;
            }
            Ok(())
        }

        fn queued_delay_frames(&self) -> Option<u64> {
            let pending_frames = (self.pending.len() / self.frame_bytes.max(1)) as u64;
            let hw_padding = if self.started {
                unsafe { self.audio_client.GetCurrentPadding() }.unwrap_or(0) as u64
            } else {
                0
            };
            Some(pending_frames.saturating_add(hw_padding))
        }

        fn startup_latency_ms(&self) -> u32 {
            self.period_duration.as_millis().clamp(10, 120) as u32
        }
    }

    impl Drop for WasapiExclusiveSink {
        fn drop(&mut self) {
            let _ = self.drop_immediately();
            if let Some(mmcss) = self.mmcss_handle.take() {
                let _ = unsafe { AvRevertMmThreadCharacteristics(mmcss) };
            }
            if !self.event_handle.is_invalid() {
                if let Err(e) = unsafe { CloseHandle(self.event_handle) } {
                    warn!(endpoint = %self.endpoint_id, error = %e, "CloseHandle failed for WASAPI event");
                }
            }
            let _ = self.frame_bytes;
        }
    }
}

#[cfg(target_os = "windows")]
pub use windows_wasapi::{WasapiExclusiveSink, enumerate_wasapi_hardware_devices};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wasapi_pcm_descriptors_are_strictly_integer_and_never_truncate() {
        // 24-bit / 192 kHz stereo: tries S24_3Le -> S24In32HighLe -> S32Le (never 16-bit)
        let spec_24_192 = AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 192_000,
            bit_depth: 24,
            channels: 2,
        };
        let cands = build_wasapi_candidate_formats(&spec_24_192).unwrap();
        let fmts: Vec<BitPerfectPcmFormat> = cands.iter().map(|(f, _)| *f).collect();
        assert_eq!(
            fmts,
            vec![
                BitPerfectPcmFormat::S24_3Le,
                BitPerfectPcmFormat::S24In32HighLe,
                BitPerfectPcmFormat::S32Le,
            ]
        );

        // Verify 24-in-32 descriptor uses WAVE_FORMAT_EXTENSIBLE with 32-bit container & 24 valid MSBs
        let d24_32 = &cands[1].1;
        assert_eq!(d24_32.format_tag, WAVE_FORMAT_EXTENSIBLE_TAG);
        assert_eq!(d24_32.cb_size, 22);
        assert_eq!(d24_32.bits_per_sample, 32);
        assert_eq!(d24_32.valid_bits_per_sample, 24);
        assert_eq!(d24_32.block_align, 8);
        assert_eq!(d24_32.avg_bytes_per_sec, 192_000 * 8);
        assert_eq!(d24_32.channel_mask, 0x3);
        assert!(d24_32.is_integer_pcm);

        // Trying to pack 24-bit into 16-bit must be blocked
        let err =
            build_wasapi_pcm_descriptor(&spec_24_192, BitPerfectPcmFormat::S16Le, false).unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));

        // Trying LSB-aligned 24-in-32 must be rejected (WASAPI mandates MSB-aligned S24In32HighLe)
        let err_low =
            build_wasapi_pcm_descriptor(&spec_24_192, BitPerfectPcmFormat::S24In32LowLe, false)
                .unwrap_err();
        assert!(matches!(err_low, ResonanceError::BitPerfectBlocked(_)));

        // 16-bit / 44.1 kHz stereo includes both WAVEFORMATEXTENSIBLE and legacy WAVE_FORMAT_PCM fallback
        let spec_16_44 = AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
        };
        let cands16 = build_wasapi_candidate_formats(&spec_16_44).unwrap();
        assert_eq!(cands16[0].0, BitPerfectPcmFormat::S16Le);
        assert_eq!(cands16[0].1.format_tag, WAVE_FORMAT_EXTENSIBLE_TAG);
        assert_eq!(cands16[1].0, BitPerfectPcmFormat::S16Le);
        assert_eq!(cands16[1].1.format_tag, WAVE_FORMAT_PCM_TAG);
        assert_eq!(cands16[1].1.cb_size, 0);

        // Buffer alignment duration calculation (e.g. 480 frames @ 48 kHz = 10 ms = 100,000 hns)
        assert_eq!(aligned_wasapi_period_hns(480, 48_000), 100_000);
        assert_eq!(aligned_wasapi_period_hns(1920, 192_000), 100_000);

        // Strict exclusive path validation
        assert_eq!(
            parse_wasapi_hw_path("wasapi:{0.0.0.00000000}.{abc-123}", true).unwrap(),
            "{0.0.0.00000000}.{abc-123}"
        );
        assert!(matches!(
            parse_wasapi_hw_path("shared:default", true).unwrap_err(),
            ResonanceError::BitPerfectBlocked(_)
        ));
    }
}
