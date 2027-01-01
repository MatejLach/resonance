//! Bit-perfect HTTP audio streaming and artwork serving for UPnP/DLNA & OpenHome renderers.
//!
//! - `/stream/track/{id}.{ext}` streams the exact original unmodified file bytes with
//!   full HTTP `Range` (206 Partial Content) support and DLNA streaming headers.
//! - `/stream/track/{id}/lossless.wav` unpacks a lossless file (FLAC/ALAC/AIFF) into
//!   uncompressed linear PCM WAV at the **exact** native sample rate, bit depth, and channels.

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use resonance_audio::{
    BitPerfectDecoder, build_pcm_wav_header, decode_pcm_bytes_to_f64,
    encode_f64_to_pcm_bytes_with_stats,
};
use resonance_core::{BitPerfectPcmFormat, PluginTrackUri, ResonanceError};
use std::path::PathBuf;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

use crate::AppState;
use crate::api::ApiError;

const FILE_STREAM_CHUNK_BYTES: usize = 64 * 1024;

fn range_not_satisfiable_response(total_len: u64) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    let h = resp.headers_mut();
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total_len}")) {
        h.insert(header::CONTENT_RANGE, val);
    }
    resp
}

fn body_from_file_range(file: File, remaining: u64) -> Body {
    let stream = futures_util::stream::unfold(
        (file, remaining),
        |(mut file, mut rem)| async move {
            if rem == 0 {
                return None;
            }
            let want = (rem as usize).min(FILE_STREAM_CHUNK_BYTES);
            let mut buf = vec![0u8; want];
            match file.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    rem = rem.saturating_sub(n as u64);
                    Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), (file, rem)))
                }
                Err(e) => Some((Err(e), (file, 0))),
            }
        },
    );
    Body::from_stream(stream)
}

fn body_from_chunk_rx(rx: tokio::sync::mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>) -> Body {
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Body::from_stream(stream)
}

/// Stream unmodified audio bytes for local/NAS files or `music_source` plugin tracks.
pub async fn stream_raw_track(
    State(state): State<AppState>,
    Path(id_with_ext): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // Strip optional `.flac`/`.wav`/`.m4a` extension appended for strict DLNA renderers
    let track_id = id_with_ext
        .split('.')
        .next()
        .unwrap_or(&id_with_ext);

    let track = state.db.get_track(track_id).await?;
    let mime = track.codec.mime_type();
    let dlna_features = "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

    let (mut file, total_len) = if PluginTrackUri::is_plugin_uri(&track.file_path) {
        let cached = state.plugins.fetch_plugin_track_file(&track).await?;
        let std_file = cached.reopen()?;
        (File::from_std(std_file), cached.total_len())
    } else {
        let f = File::open(&track.file_path)
            .await
            .map_err(ResonanceError::from)?;
        let meta = f.metadata().await.map_err(ResonanceError::from)?;
        (f, meta.len())
    };

    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        let Some((start, end)) = parse_byte_range(range_hdr, total_len) else {
            return Ok(range_not_satisfiable_response(total_len));
        };
        let chunk_len = end - start + 1;
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(ResonanceError::from)?;

        let mut resp = Response::new(body_from_file_range(file, chunk_len));
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
        let h = resp.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(chunk_len));
        if let Ok(val) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total_len}")) {
            h.insert(header::CONTENT_RANGE, val);
        }
        h.insert(
            HeaderName::from_static("transfermode.dlna.org"),
            HeaderValue::from_static("Streaming"),
        );
        h.insert(
            HeaderName::from_static("contentfeatures.dlna.org"),
            HeaderValue::from_static(dlna_features),
        );
        return Ok(resp);
    }

    let mut resp = Response::new(body_from_file_range(file, total_len));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(total_len));
    h.insert(
        HeaderName::from_static("transfermode.dlna.org"),
        HeaderValue::from_static("Streaming"),
    );
    h.insert(
        HeaderName::from_static("contentfeatures.dlna.org"),
        HeaderValue::from_static(dlna_features),
    );
    Ok(resp)
}

/// Optional query parameters for `/stream/track/{id}/lossless.wav`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct LosslessWavQuery {
    /// When set and > 0, seeks the decoder to the exact millisecond before emitting the WAV header
    /// so players without HTTP byte-range seeking (such as SlimProto/Squeezelite) can perform
    /// bit-exact forward and backward absolute seeks.
    #[serde(default)]
    pub start_ms: Option<u64>,
}

/// Bit-exact lossless container unpack into uncompressed linear PCM WAV at identical native rate & bit depth.
pub async fn stream_lossless_wav(
    State(state): State<AppState>,
    Path(track_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<LosslessWavQuery>,
) -> Result<Response, ApiError> {
    let track = state.db.get_track(&track_id).await?;
    let start_ms = query.start_ms.unwrap_or(0);

    let mut decoder = if PluginTrackUri::is_plugin_uri(&track.file_path) {
        let cached = state.plugins.fetch_plugin_track_file(&track).await?;
        let std_file = cached.reopen()?;
        let label = cached.label().to_string();
        let codec = track.codec;
        tokio::task::spawn_blocking(move || -> resonance_core::Result<BitPerfectDecoder> {
            let mut dec = BitPerfectDecoder::open_media_source(
                Box::new(std_file),
                Some(codec.file_extension()),
                codec,
                &label,
            )?;
            if start_ms > 0 {
                dec.seek_ms(start_ms)?;
            }
            Ok(dec)
        })
        .await
        .map_err(|e| ResonanceError::Decode(format!("WAV unpack task failed: {e}")))??
    } else {
        let path = PathBuf::from(&track.file_path);
        tokio::task::spawn_blocking(move || -> resonance_core::Result<BitPerfectDecoder> {
            let mut dec = BitPerfectDecoder::open(&path)?;
            if start_ms > 0 {
                dec.seek_ms(start_ms)?;
            }
            Ok(dec)
        })
        .await
        .map_err(|e| ResonanceError::Decode(format!("WAV unpack task failed: {e}")))??
    };

    if !decoder.is_bit_exact_integer_source() {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "cannot serve non-integer or lossy source ({}) on /lossless.wav",
            decoder.spec.codec.display_name()
        ))
        .into());
    }

    let spec = decoder.spec.clone();
    let pcm_fmt = match spec.bit_depth {
        1..=16 => BitPerfectPcmFormat::S16Le,
        17..=24 => BitPerfectPcmFormat::S24_3Le,
        _ => BitPerfectPcmFormat::S32Le,
    };
    let bits_per_sample = (pcm_fmt.bytes_per_sample() * 8) as u16;
    let channels = spec.channels as u16;
    let block_align = channels as u64 * pcm_fmt.bytes_per_sample() as u64;
    let start_frame = decoder.current_frame_position();
    let known_data_len: Option<u32> = decoder
        .total_frames
        .map(|frames| frames.saturating_sub(start_frame))
        .and_then(|frames| frames.checked_mul(block_align))
        .and_then(|bytes| u32::try_from(bytes).ok());

    let wav_hdr = build_pcm_wav_header(channels, spec.sample_rate, bits_per_sample, known_data_len);
    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<Bytes, std::io::Error>>(8);

    tokio::task::spawn_blocking(move || {
        if tx.blocking_send(Ok(Bytes::copy_from_slice(&wav_hdr))).is_err() {
            return;
        }
        let mut scratch = Vec::with_capacity(FILE_STREAM_CHUNK_BYTES);
        loop {
            match decoder.next_packet_into(pcm_fmt, &mut scratch) {
                Ok(Some(_)) => {
                    if !scratch.is_empty()
                        && tx
                            .blocking_send(Ok(Bytes::copy_from_slice(&scratch)))
                            .is_err()
                    {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
                    break;
                }
            }
        }
    });

    let mut resp = Response::new(body_from_chunk_rx(rx));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
    if let Some(data_len) = known_data_len {
        let total_len = (data_len as u64) + 44;
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(total_len));
    }
    h.insert(
        HeaderName::from_static("transfermode.dlna.org"),
        HeaderValue::from_static("Streaming"),
    );
    Ok(resp)
}

/// Optional query parameters for `/stream/track/{id}/dsp.wav`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct DspWavQuery {
    /// When set, runs that specific zone's independent DSP chain instead of the global fallback chain.
    #[serde(default)]
    pub zone_id: Option<String>,
    /// Optional starting seek offset in milliseconds before emitting the WAV header.
    #[serde(default)]
    pub start_ms: Option<u64>,
}

/// Stream uncompressed linear PCM WAV processed through active DSP plugins (per-zone when `?zone_id=` is provided).
/// Note: Unlike `/stream/track/{id}.{ext}` and `/lossless.wav`, this endpoint applies active
/// DSP plugins (software volume, crossfeed, EQ, SRC, convolution) and is intentionally not bit-perfect when DSP is active.
pub async fn stream_dsp_wav(
    State(state): State<AppState>,
    Path(track_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<DspWavQuery>,
) -> Result<Response, ApiError> {
    let track = state.db.get_track(&track_id).await?;
    let start_ms = query.start_ms.unwrap_or(0);
    let dsp: std::sync::Arc<dyn resonance_audio::AudioDspPipeline> = match query.zone_id.as_deref() {
        Some(zid) if !zid.trim().is_empty() => state.plugins.zone_pipeline(zid.trim()),
        _ => std::sync::Arc::new(state.plugins.clone()),
    };

    let mut decoder = if PluginTrackUri::is_plugin_uri(&track.file_path) {
        let cached = state.plugins.fetch_plugin_track_file(&track).await?;
        let std_file = cached.reopen()?;
        let label = cached.label().to_string();
        let codec = track.codec;
        tokio::task::spawn_blocking(move || -> resonance_core::Result<BitPerfectDecoder> {
            let mut dec = BitPerfectDecoder::open_media_source(
                Box::new(std_file),
                Some(codec.file_extension()),
                codec,
                &label,
            )?;
            if start_ms > 0 {
                dec.seek_ms(start_ms)?;
            }
            Ok(dec)
        })
        .await
        .map_err(|e| ResonanceError::Decode(format!("DSP WAV task failed: {e}")))??
    } else {
        let path = PathBuf::from(&track.file_path);
        tokio::task::spawn_blocking(move || -> resonance_core::Result<BitPerfectDecoder> {
            let mut dec = BitPerfectDecoder::open(&path)?;
            if start_ms > 0 {
                dec.seek_ms(start_ms)?;
            }
            Ok(dec)
        })
        .await
        .map_err(|e| ResonanceError::Decode(format!("DSP WAV task failed: {e}")))??
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<Bytes, std::io::Error>>(8);

    // Prepare an isolated per-stream DSP session and decode the first packet before returning
    // headers so any DSP sample-rate or channel-count transform is reflected accurately in the
    // WAV header and concurrent streams never corrupt each other's filter state.
    let init_res = tokio::task::spawn_blocking(move || {
        let dsp = dsp.new_stream_session().unwrap_or(dsp);
        let spec = decoder.spec.clone();
        let start_frame = decoder.current_frame_position();
        let in_pcm_fmt = match spec.bit_depth {
            1..=16 => BitPerfectPcmFormat::S16Le,
            17..=24 => BitPerfectPcmFormat::S24_3Le,
            _ => BitPerfectPcmFormat::S32Le,
        };
        dsp.prepare_stream(spec.sample_rate, spec.channels, spec.bit_depth)?;
        dsp.reset();
        let initial_dsp_rev = dsp.revision();
        let out_fmt = if dsp.active_stages().is_empty() {
            resonance_audio::DspOutputFormat {
                sample_rate: spec.sample_rate,
                channels: spec.channels,
                bit_depth: spec.bit_depth,
            }
        } else {
            dsp.negotiate_output_format(spec.sample_rate, spec.channels, spec.bit_depth)
                .unwrap_or(resonance_audio::DspOutputFormat {
                    sample_rate: spec.sample_rate,
                    channels: spec.channels,
                    bit_depth: spec.bit_depth,
                })
        };
        let mut out_pcm_fmt = match out_fmt.bit_depth {
            1..=16 => BitPerfectPcmFormat::S16Le,
            17..=24 => BitPerfectPcmFormat::S24_3Le,
            _ => BitPerfectPcmFormat::S32Le,
        };

        let mut scratch = Vec::with_capacity(FILE_STREAM_CHUNK_BYTES);
        let mut f64_in = Vec::new();
        let mut f64_out = Vec::new();
        let mut out_pkt = Vec::new();
        let mut actual_channels = out_fmt.channels;
        let mut actual_rate = out_fmt.sample_rate;
        let mut first_chunk: Option<Vec<u8>> = None;

        if decoder.next_packet_into(in_pcm_fmt, &mut scratch)?.is_some() {
            if dsp.active_stages().is_empty() {
                actual_channels = spec.channels;
                actual_rate = spec.sample_rate;
                out_pcm_fmt = in_pcm_fmt;
                first_chunk = Some(scratch.clone());
            } else {
                decode_pcm_bytes_to_f64(&scratch, in_pcm_fmt, &mut f64_in);
                if let Ok((ch, sr)) = dsp.process_or_transform_f64(
                    &f64_in,
                    spec.channels,
                    spec.sample_rate,
                    &mut f64_out,
                ) {
                    actual_channels = ch;
                    actual_rate = sr;
                    let stats =
                        encode_f64_to_pcm_bytes_with_stats(&f64_out, out_pcm_fmt, &mut out_pkt);
                    dsp.record_quantize_stats(stats.clipped_samples, stats.peak_abs);
                    first_chunk = Some(out_pkt.clone());
                } else {
                    actual_channels = spec.channels;
                    actual_rate = spec.sample_rate;
                    out_pcm_fmt = in_pcm_fmt;
                    first_chunk = Some(scratch.clone());
                }
            }
        }

        let bits_per_sample = (out_pcm_fmt.bytes_per_sample() * 8) as u16;
        let known_data_len: Option<u32> = if actual_rate == spec.sample_rate
            && actual_channels == spec.channels
        {
            let block_align = actual_channels as u64 * out_pcm_fmt.bytes_per_sample() as u64;
            decoder
                .total_frames
                .map(|frames| frames.saturating_sub(start_frame))
                .and_then(|frames| frames.checked_mul(block_align))
                .and_then(|bytes| u32::try_from(bytes).ok())
        } else {
            None
        };
        let wav_hdr = build_pcm_wav_header(
            actual_channels as u16,
            actual_rate,
            bits_per_sample,
            known_data_len,
        );

        Ok::<_, ResonanceError>((
            decoder,
            dsp,
            initial_dsp_rev,
            spec,
            in_pcm_fmt,
            out_pcm_fmt,
            actual_channels,
            actual_rate,
            wav_hdr,
            known_data_len,
            first_chunk,
            scratch,
            f64_in,
            f64_out,
            out_pkt,
        ))
    })
    .await
    .map_err(|e| ResonanceError::Decode(format!("DSP WAV task failed: {e}")))??;

    let (
        mut decoder,
        dsp,
        mut last_dsp_rev,
        spec,
        in_pcm_fmt,
        out_pcm_fmt,
        header_channels,
        header_rate,
        wav_hdr,
        known_data_len,
        first_chunk,
        mut scratch,
        mut f64_in,
        mut f64_out,
        mut out_pkt,
    ) = init_res;

    tokio::task::spawn_blocking(move || {
        if tx.blocking_send(Ok(Bytes::copy_from_slice(&wav_hdr))).is_err() {
            return;
        }
        if let Some(chunk) = first_chunk
            && !chunk.is_empty()
            && tx.blocking_send(Ok(Bytes::from(chunk))).is_err()
        {
            return;
        }
        loop {
            match decoder.next_packet_into(in_pcm_fmt, &mut scratch) {
                Ok(Some(_)) => {
                    let cur_rev = dsp.revision();
                    if cur_rev != last_dsp_rev {
                        if !dsp.active_stages().is_empty() {
                            let _ = dsp.prepare_stream(
                                spec.sample_rate,
                                spec.channels,
                                spec.bit_depth,
                            );
                        }
                        last_dsp_rev = dsp.revision();
                    }
                    let bytes_to_send: &[u8] = if dsp.active_stages().is_empty() {
                        if header_channels != spec.channels || header_rate != spec.sample_rate {
                            let _ = tx.blocking_send(Err(std::io::Error::other(
                                "DSP format-transform plugin was disabled mid-stream; closing WAV stream to avoid sample-rate mismatch",
                            )));
                            break;
                        }
                        if in_pcm_fmt == out_pcm_fmt {
                            &scratch
                        } else {
                            decode_pcm_bytes_to_f64(&scratch, in_pcm_fmt, &mut f64_in);
                            let _ =
                                encode_f64_to_pcm_bytes_with_stats(&f64_in, out_pcm_fmt, &mut out_pkt);
                            &out_pkt
                        }
                    } else {
                        decode_pcm_bytes_to_f64(&scratch, in_pcm_fmt, &mut f64_in);
                        match dsp.process_or_transform_f64(
                            &f64_in,
                            spec.channels,
                            spec.sample_rate,
                            &mut f64_out,
                        ) {
                            Ok((ch, sr)) if ch == header_channels && sr == header_rate => {
                                let stats = encode_f64_to_pcm_bytes_with_stats(
                                    &f64_out,
                                    out_pcm_fmt,
                                    &mut out_pkt,
                                );
                                dsp.record_quantize_stats(stats.clipped_samples, stats.peak_abs);
                                &out_pkt
                            }
                            Ok((ch, sr)) => {
                                let _ = tx.blocking_send(Err(std::io::Error::other(format!(
                                    "DSP output format ({ch}ch / {sr} Hz) diverged from emitted WAV header ({header_channels}ch / {header_rate} Hz)"
                                ))));
                                break;
                            }
                            Err(_) => {
                                if header_channels != spec.channels
                                    || header_rate != spec.sample_rate
                                {
                                    let _ = tx.blocking_send(Err(std::io::Error::other(
                                        "DSP transform plugin faulted mid-stream; closing WAV stream",
                                    )));
                                    break;
                                }
                                if in_pcm_fmt == out_pcm_fmt {
                                    &scratch
                                } else {
                                    let _ = encode_f64_to_pcm_bytes_with_stats(
                                        &f64_in,
                                        out_pcm_fmt,
                                        &mut out_pkt,
                                    );
                                    &out_pkt
                                }
                            }
                        }
                    };
                    if !bytes_to_send.is_empty()
                        && tx
                            .blocking_send(Ok(Bytes::copy_from_slice(bytes_to_send)))
                            .is_err()
                    {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
                    break;
                }
            }
        }
    });

    let mut resp = Response::new(body_from_chunk_rx(rx));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
    if let Some(data_len) = known_data_len {
        let total_len = (data_len as u64) + 44;
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(total_len));
    }
    h.insert(
        HeaderName::from_static("transfermode.dlna.org"),
        HeaderValue::from_static("Streaming"),
    );
    Ok(resp)
}

static AVIF_TRANSCODE_LIMIT: std::sync::OnceLock<tokio::sync::Semaphore> =
    std::sync::OnceLock::new();
static AVIF_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Serve cached embedded or folder cover art by artwork ID.
/// Previously cached AVIF payloads are transcoded once to JPEG/PNG and persisted in place.
pub async fn serve_artwork(
    State(state): State<AppState>,
    Path(artwork_id): Path<String>,
) -> Result<Response, ApiError> {
    let Some((mime, file_path)) = state.db.get_artwork(&artwork_id).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let mut bytes = match tokio::fs::read(&file_path).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        Err(e) => return Err(ResonanceError::from(e).into()),
    };

    let mut effective_mime = resonance_library::detect_image_mime(&bytes)
        .unwrap_or(&mime)
        .to_string();

    if effective_mime == "image/avif" {
        let sem = AVIF_TRANSCODE_LIMIT.get_or_init(|| tokio::sync::Semaphore::new(2));
        let _permit = sem
            .acquire()
            .await
            .map_err(|_| ResonanceError::Io(std::io::Error::other("transcode limiter closed")))?;

        if let Ok(re_read) = tokio::fs::read(&file_path).await
            && let Some(m) = resonance_library::detect_image_mime(&re_read)
            && m != "image/avif"
        {
            bytes = re_read;
            effective_mime = m.to_string();
        } else {
            let path_for_write = PathBuf::from(&file_path);
            let raw = bytes.clone();
            let transcoded = tokio::task::spawn_blocking(move || {
                let (out, out_mime) = resonance_library::transcode_avif_to_jpeg_or_png(&raw)?;
                if let Some(parent) = path_for_write.parent() {
                    let seq = AVIF_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let tmp = parent.join(format!(".avif.{}.{seq}.tmp", std::process::id()));
                    if std::fs::write(&tmp, &out).is_err()
                        || std::fs::rename(&tmp, &path_for_write).is_err()
                    {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
                Ok::<(Vec<u8>, &'static str), std::io::Error>((out, out_mime))
            })
            .await;

            if let Ok(Ok((out_bytes, out_mime))) = transcoded {
                let _ = state.db.upsert_artwork(&artwork_id, out_mime, &file_path).await;
                bytes = out_bytes;
                effective_mime = out_mime.to_string();
            }
        }
    }

    let safe_mime = match effective_mime.as_str() {
        "image/png" => HeaderValue::from_static("image/png"),
        "image/webp" => HeaderValue::from_static("image/webp"),
        "image/gif" => HeaderValue::from_static("image/gif"),
        _ => HeaderValue::from_static("image/jpeg"),
    };
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut().insert(header::CONTENT_TYPE, safe_mime);
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    Ok(resp)
}

/// Serve a sanitized, re-encoded gallery image from the isolated plugin metadata cache.
pub async fn serve_plugin_media(
    State(state): State<AppState>,
    Path(media_id): Path<String>,
) -> Result<Response, ApiError> {
    let Some((mime, bytes)) = state.plugins.get_plugin_media(&media_id).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let safe_mime = match mime.as_str() {
        "image/png" => HeaderValue::from_static("image/png"),
        _ => HeaderValue::from_static("image/jpeg"),
    };
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut().insert(header::CONTENT_TYPE, safe_mime);
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    Ok(resp)
}

fn parse_byte_range(header_val: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = header_val.strip_prefix("bytes=")?;
    let (start_str, end_str) = spec.split_once('-')?;
    let (start, end) = if start_str.is_empty() {
        let suffix: u64 = end_str.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        (total_len.saturating_sub(suffix), total_len - 1)
    } else {
        let s: u64 = start_str.parse().ok()?;
        let e: u64 = if end_str.is_empty() {
            total_len - 1
        } else {
            end_str.parse::<u64>().ok()?.min(total_len - 1)
        };
        (s, e)
    };
    if start <= end && end < total_len {
        Some((start, end))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_byte_range_handles_standard_open_and_suffix_ranges() {
        assert_eq!(parse_byte_range("bytes=0-99", 1_000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1_000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=500-5000", 1_000), Some((500, 999)));
        // Suffix ranges must return the last N bytes ending at total_len - 1.
        assert_eq!(parse_byte_range("bytes=-500", 1_000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-500", 600), Some((100, 599)));
        assert_eq!(parse_byte_range("bytes=-2000", 600), Some((0, 599)));
        assert_eq!(parse_byte_range("bytes=-0", 1_000), None);
        assert_eq!(parse_byte_range("bytes=1000-1005", 1_000), None);
        assert_eq!(parse_byte_range("bytes=0-10", 0), None);
    }
}
