//! Album art color palette extraction, sidecar/embedded LRC lyrics reading,
//! and local tag liner-notes extraction.

use image::imageops::FilterType;
use lofty::file::TaggedFileExt;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use resonance_core::{ArtworkPalette, Track, TrackLyrics, parse_lrc_text};
use std::path::Path;

/// Extract a harmonious dark-mode audiophile color palette directly from album cover bytes.
///
/// Downscales the image to 48×48 and accumulates a chroma-weighted 36-bin hue histogram
/// (10° per bin) so vibrant cover colors dominate while near-black/near-white borders
/// are ignored cleanly.
pub fn extract_palette_from_image_bytes(bytes: &[u8]) -> Option<ArtworkPalette> {
    let transcoded;
    let effective = if crate::detect_image_mime(bytes) == Some("image/avif") {
        transcoded = crate::transcode_avif_to_jpeg_or_png(bytes).ok()?.0;
        transcoded.as_slice()
    } else {
        bytes
    };
    let img = image::load_from_memory(effective).ok()?;
    let small = img.resize_exact(48, 48, FilterType::Triangle).to_rgb8();

    // 36 hue bins (each 10 degrees) storing (weight, weighted_hue_sum, weighted_sat_sum)
    let mut bins = [(0.0f32, 0.0f32, 0.0f32); 36];
    let mut total_chroma_weight = 0.0f32;

    for pixel in small.pixels() {
        let r = pixel[0] as f32 / 255.0;
        let g = pixel[1] as f32 / 255.0;
        let b = pixel[2] as f32 / 255.0;

        let (h, s, l) = rgb_to_hsl(r, g, b);
        // Skip very dark, very bright, or nearly gray pixels for vibrant color picking
        if s < 0.14 || l < 0.08 || l > 0.92 {
            continue;
        }

        // Favor rich, saturated mid-tone pixels over muddy extremes
        let lum_weight = 1.0 - (2.0 * l - 1.0).abs();
        let weight = s * s * (0.35 + 0.65 * lum_weight);
        let idx = ((h / 10.0).floor() as usize).min(35);
        bins[idx].0 += weight;
        bins[idx].1 += h * weight;
        bins[idx].2 += s * weight;
        total_chroma_weight += weight;
    }

    // Monochrome / B&W album cover -> elegant cool silver-obsidian palette
    if total_chroma_weight < 1.5 {
        return Some(ArtworkPalette {
            dominant_hex: 0x3b4252,
            accent_hex: 0xd8dee9,
            secondary_hex: 0x88c0d0,
            background_top_hex: 0x242933,
            background_bottom_hex: 0x0b0d12,
            surface_hex: 0x181c24,
            glow_hex: 0x64748b,
        });
    }

    // Find primary dominant chromatic bin
    let mut primary_idx = 0usize;
    for i in 1..36 {
        if bins[i].0 > bins[primary_idx].0 {
            primary_idx = i;
        }
    }
    let primary_hue = bins[primary_idx].1 / bins[primary_idx].0.max(1e-5);
    let primary_sat = bins[primary_idx].2 / bins[primary_idx].0.max(1e-5);

    // Find strongest distinct secondary chromatic bin separated by at least 40°
    let mut best_sec: Option<(usize, f32)> = None;
    for (i, bin) in bins.iter().enumerate() {
        if bin.0 <= 0.0 {
            continue;
        }
        let h = bin.1 / bin.0;
        let diff = angular_distance_deg(primary_hue, h);
        if diff >= 40.0
            && best_sec.is_none_or(|(_, best_w)| bin.0 > best_w)
        {
            best_sec = Some((i, bin.0));
        }
    }

    let secondary_hue = match best_sec {
        Some((idx, w)) if w >= bins[primary_idx].0 * 0.12 => bins[idx].1 / w,
        _ => (primary_hue + 38.0) % 360.0,
    };

    Some(ArtworkPalette::from_hsl_seeds(
        primary_hue,
        primary_sat,
        secondary_hue,
    ))
}

fn angular_distance_deg(a: f32, b: f32) -> f32 {
    let d = (a - b).abs() % 360.0;
    if d > 180.0 { 360.0 - d } else { d }
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if (max - r).abs() < 1e-6 {
        ((g - b) / d + if g < b { 6.0 } else { 0.0 }) * 60.0
    } else if (max - g).abs() < 1e-6 {
        ((b - r) / d + 2.0) * 60.0
    } else {
        ((r - g) / d + 4.0) * 60.0
    };
    (h % 360.0, s, l)
}

/// Extract synchronized (`.lrc`) or embedded tag lyrics for a local/NAS audio file.
pub fn extract_local_track_lyrics(track: &Track) -> Option<TrackLyrics> {
    let audio_path = Path::new(&track.file_path);

    // Check sidecar `.lrc` file right next to the audio file
    let lrc_path = audio_path.with_extension("lrc");
    if lrc_path.is_file()
        && let Ok(text) = std::fs::read_to_string(&lrc_path)
    {
        let (synced, lines) = parse_lrc_text(&text);
        if !lines.is_empty() {
            return Some(TrackLyrics {
                track_id: track.id.clone(),
                synced,
                lines,
                source: "sidecar-lrc".into(),
            });
        }
    }

    // Fallback to embedded lyrics tags via lofty (FLAC, ALAC, MP3 USLT, Ogg, WAV)
    if audio_path.is_file()
        && let Ok(probe) = Probe::open(audio_path)
        && let Ok(tagged) = probe.read()
        && let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag())
        && let Some(raw_lyrics) = tag.get_string(&ItemKey::Lyrics)
    {
        let (synced, lines) = parse_lrc_text(raw_lyrics);
        if !lines.is_empty() {
            return Some(TrackLyrics {
                track_id: track.id.clone(),
                synced,
                lines,
                source: "embedded-tag".into(),
            });
        }
    }

    None
}

/// Extract embedded comment / liner-notes metadata from a local/NAS audio file.
pub fn extract_local_track_notes(track: &Track) -> Option<String> {
    let audio_path = Path::new(&track.file_path);
    if !audio_path.is_file() {
        return None;
    }
    let tagged = Probe::open(audio_path).ok()?.read().ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    tag.get_string(&ItemKey::Comment)
        .or_else(|| tag.get_string(&ItemKey::Description))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Extract sidecar/embedded lyrics and liner notes with a single `lofty` probe of the audio file.
pub fn extract_local_track_lyrics_and_notes(track: &Track) -> (Option<TrackLyrics>, Option<String>) {
    let audio_path = Path::new(&track.file_path);
    let mut lyrics = None;
    let lrc_path = audio_path.with_extension("lrc");
    if lrc_path.is_file()
        && let Ok(text) = std::fs::read_to_string(&lrc_path)
    {
        let (synced, lines) = parse_lrc_text(&text);
        if !lines.is_empty() {
            lyrics = Some(TrackLyrics {
                track_id: track.id.clone(),
                synced,
                lines,
                source: "sidecar-lrc".into(),
            });
        }
    }

    let mut notes = None;
    if audio_path.is_file()
        && let Ok(probe) = Probe::open(audio_path)
        && let Ok(tagged) = probe.read()
        && let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag())
    {
        if lyrics.is_none()
            && let Some(raw_lyrics) = tag.get_string(&ItemKey::Lyrics)
        {
            let (synced, lines) = parse_lrc_text(raw_lyrics);
            if !lines.is_empty() {
                lyrics = Some(TrackLyrics {
                    track_id: track.id.clone(),
                    synced,
                    lines,
                    source: "embedded-tag".into(),
                });
            }
        }
        notes = tag
            .get_string(&ItemKey::Comment)
            .or_else(|| tag.get_string(&ItemKey::Description))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }

    (lyrics, notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};
    use std::io::Cursor;

    #[test]
    fn test_extract_palette_captures_dominant_and_secondary_cover_colors() {
        // Create a 32x32 synthetic album cover: top half vivid crimson-red, bottom half cyan-blue
        let mut img = ImageBuffer::<Rgb<u8>, Vec<u8>>::new(32, 32);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let _ = x;
            if y < 20 {
                *px = Rgb([215, 35, 55]); // Vivid crimson (dominant)
            } else {
                *px = Rgb([25, 165, 225]); // Vivid cyan (secondary)
            }
        }
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        let pal = extract_palette_from_image_bytes(&png_bytes).expect("palette extracted");
        // Dominant should be strongly reddish (R > G and R > B)
        let dr = (pal.dominant_hex >> 16) & 0xff;
        let dg = (pal.dominant_hex >> 8) & 0xff;
        let db = pal.dominant_hex & 0xff;
        assert!(dr > dg + 30 && dr > db + 20, "expected red-dominant hex, got #{:06x}", pal.dominant_hex);

        // Secondary should be bluish/cyan (B > R)
        let sr = (pal.secondary_hex >> 16) & 0xff;
        let sb = pal.secondary_hex & 0xff;
        assert!(sb > sr + 30, "expected cyan/blue secondary hex, got #{:06x}", pal.secondary_hex);
    }

    #[test]
    fn test_extract_sidecar_lrc_synced_lyrics() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("01_track.wav");
        let lrc = tmp.path().join("01_track.lrc");
        std::fs::write(&audio, b"dummy").unwrap();
        std::fs::write(&lrc, "[00:01.20]Hello audiophile world\n[00:04.50]Bit-perfect sound\n")
            .unwrap();

        let tr = Track {
            id: "tr-lrc-1".into(),
            album_id: None,
            album_title: None,
            artist_id: None,
            artist_name: None,
            title: "Track".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 10_000,
            composer: None,
            genre: None,
            year: None,
            codec: resonance_core::AudioCodec::Wav,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: audio.to_string_lossy().to_string(),
            file_size_bytes: 5,
            artwork_id: None,
            created_at: 0,
        };

        let lyrics = extract_local_track_lyrics(&tr).expect("found sidecar lrc");
        assert!(lyrics.synced);
        assert_eq!(lyrics.source, "sidecar-lrc");
        assert_eq!(lyrics.lines.len(), 2);
        assert_eq!(lyrics.lines[0].time_ms, Some(1_200));
        assert_eq!(lyrics.lines[1].text, "Bit-perfect sound");
    }
}
