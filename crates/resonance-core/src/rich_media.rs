use serde::{Deserialize, Serialize};

use crate::library::{Album, Track};

/// A single line of song lyrics, optionally time-synchronized in milliseconds (LRC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricLine {
    /// Timestamp in milliseconds from start of track (`None` for unsynchronized lyrics).
    pub time_ms: Option<u64>,
    pub text: String,
}

/// Complete lyrics payload for a track (synced LRC, embedded tags, or cached enrichment).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackLyrics {
    pub track_id: String,
    pub synced: bool,
    pub lines: Vec<LyricLine>,
    /// Origin label such as `"sidecar-lrc"`, `"embedded-tag"`, or `"lrclib"`.
    pub source: String,
}

impl TrackLyrics {
    /// Find the index of the currently active synchronized lyric line for `position_ms`.
    pub fn active_line_index(&self, position_ms: u64) -> Option<usize> {
        if !self.synced || self.lines.is_empty() {
            return None;
        }
        let mut active = None;
        for (i, line) in self.lines.iter().enumerate() {
            if let Some(t) = line.time_ms {
                if t <= position_ms {
                    active = Some(i);
                } else {
                    break;
                }
            }
        }
        active
    }
}

/// Parse standard & enhanced LRC text (`[mm:ss.xx]`, `[mm:ss.xxx]`, or multiple tags per line
/// such as `[00:12.00][01:04.50] Chorus`) into sorted `LyricLine` entries.
///
/// Returns `(is_synced, lines)`. If no timestamps are present, falls back cleanly to unsynced lines.
pub fn parse_lrc_text(raw: &str) -> (bool, Vec<LyricLine>) {
    let mut timed: Vec<(u64, String)> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    let mut global_offset_ms: i64 = 0;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Handle LRC metadata tags like `[offset:+500]`, `[ar:Artist]`, `[ti:Title]`
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if let Some(off_str) = inner.strip_prefix("offset:")
                && let Ok(off) = off_str.trim().parse::<i64>()
            {
                global_offset_ms = off;
                continue;
            }
            if matches!(
                inner.split(':').next(),
                Some("ar" | "ti" | "al" | "by" | "length" | "re" | "ve")
            ) {
                continue;
            }
        }

        let mut rest = line;
        let mut timestamps = Vec::new();
        while let Some(after_open) = rest.strip_prefix('[') {
            if let Some((tag, after_close)) = after_open.split_once(']')
                && let Some(ms) = parse_lrc_timestamp(tag)
            {
                timestamps.push(ms);
                rest = after_close;
            } else {
                break;
            }
        }

        let text = rest.trim().to_string();
        if !timestamps.is_empty() {
            for ts in timestamps {
                let adjusted = (ts.min(i64::MAX as u64) as i64)
                    .saturating_add(global_offset_ms)
                    .max(0) as u64;
                timed.push((adjusted, text.clone()));
            }
        } else if !text.is_empty() {
            plain.push(text);
        }
    }

    if !timed.is_empty() {
        timed.sort_by_key(|(t, _)| *t);
        let lines = timed
            .into_iter()
            .map(|(t, text)| LyricLine {
                time_ms: Some(t),
                text,
            })
            .collect();
        (true, lines)
    } else {
        let lines = plain
            .into_iter()
            .map(|text| LyricLine {
                time_ms: None,
                text,
            })
            .collect();
        (false, lines)
    }
}

fn parse_lrc_timestamp(tag: &str) -> Option<u64> {
    let (min_str, sec_part) = tag.trim().split_once(':')?;
    let mins: u64 = min_str.parse().ok()?;
    let (sec_str, frac_ms) = if let Some((s, frac)) = sec_part.split_once('.') {
        let frac = frac.trim();
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // Take only the leading 3 fractional digits so arbitrarily long fractions can never overflow or divide by zero.
        let b = frac.as_bytes();
        let d0 = (b[0] - b'0') as u64;
        let d1 = b.get(1).map(|&c| (c - b'0') as u64).unwrap_or(0);
        let d2 = b.get(2).map(|&c| (c - b'0') as u64).unwrap_or(0);
        (s, d0 * 100 + d1 * 10 + d2)
    } else if let Some((s, frac)) = sec_part.split_once(':') {
        let f_val: u64 = frac.parse().ok()?;
        (s, f_val.saturating_mul(10))
    } else {
        (sec_part, 0)
    };
    let secs: u64 = sec_str.parse().ok()?;
    mins.checked_mul(60_000)?
        .checked_add(secs.checked_mul(1_000)?)?
        .checked_add(frac_ms)
}

/// Harmonious dark-mode audiophile color palette extracted directly from album cover art.
///
/// Colors are encoded as 24-bit `0xRRGGBB` integers so GPUI can feed them directly to `rgb(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtworkPalette {
    pub dominant_hex: u32,
    pub accent_hex: u32,
    pub secondary_hex: u32,
    pub background_top_hex: u32,
    pub background_bottom_hex: u32,
    pub surface_hex: u32,
    pub glow_hex: u32,
}

impl Default for ArtworkPalette {
    fn default() -> Self {
        Self::default_obsidian()
    }
}

impl ArtworkPalette {
    /// Rich audiophile default palette when a track has no album cover art.
    pub fn default_obsidian() -> Self {
        Self {
            dominant_hex: 0x3b2366,
            accent_hex: 0xc084fc,
            secondary_hex: 0x38bdf8,
            background_top_hex: 0x1d1333,
            background_bottom_hex: 0x0b0c12,
            surface_hex: 0x171426,
            glow_hex: 0x7c3aed,
        }
    }

    /// Deterministic rich jewel-tone palette derived from album/artist name when no cover art exists.
    pub fn from_seed(seed: &str) -> Self {
        let hash = seed.bytes().fold(0x811c_9dc5u32, |acc, b| {
            acc.wrapping_mul(0x0100_0193) ^ (b as u32)
        });
        let hue = (hash % 360) as f32;
        Self::from_hsl_seeds(hue, 0.62, (hue + 38.0) % 360.0)
    }

    /// Build a harmonious dark-mode audiophile backdrop palette from primary & secondary hues.
    pub fn from_hsl_seeds(primary_hue: f32, primary_sat: f32, secondary_hue: f32) -> Self {
        let sat = primary_sat.clamp(0.32, 0.85);
        let dominant_hex = hsl_to_rgb_hex(primary_hue, sat, 0.34);
        let accent_hex = hsl_to_rgb_hex(primary_hue, (sat + 0.16).min(0.92), 0.68);
        let secondary_hex = hsl_to_rgb_hex(secondary_hue, (sat + 0.10).min(0.88), 0.62);
        let background_top_hex = hsl_to_rgb_hex(primary_hue, (sat * 0.85).clamp(0.24, 0.68), 0.17);
        let background_bottom_hex = hsl_to_rgb_hex(secondary_hue, (sat * 0.55).clamp(0.16, 0.45), 0.06);
        let surface_hex = hsl_to_rgb_hex(primary_hue, (sat * 0.60).clamp(0.18, 0.48), 0.12);
        let glow_hex = hsl_to_rgb_hex(primary_hue, (sat + 0.15).min(0.95), 0.50);

        Self {
            dominant_hex,
            accent_hex,
            secondary_hex,
            background_top_hex,
            background_bottom_hex,
            surface_hex,
            glow_hex,
        }
    }
}

/// Convert HSL (`h: 0..360`, `s: 0..1`, `l: 0..1`) to packed `0xRRGGBB`.
pub fn hsl_to_rgb_hex(h: f32, s: f32, l: f32) -> u32 {
    let h = ((h % 360.0) + 360.0) % 360.0;
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;

    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };

    let r = ((r1 + m).clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = ((g1 + m).clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = ((b1 + m).clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

/// Attributed plain-text editorial section supplied by a metadata provider plugin (e.g. Wikipedia).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorialSection {
    /// Plugin ID or provider identifier (e.g. `"org.example.wikipedia"`).
    pub provider_id: String,
    /// Display name of the provider (e.g. `"Wikipedia"`).
    pub provider_name: String,
    /// Plain-text section heading (e.g. `"Biography"`, `"History"`).
    pub title: String,
    /// Sanitized plain-text body (HTML and control characters stripped).
    pub body: String,
    /// Optional external reference URL (`http://` or `https://` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Optional credit or license text (e.g. `"Wikipedia · CC BY-SA 4.0"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
}

/// Sanitized, host-cached gallery image supplied by a metadata provider plugin.
///
/// Raw external bytes are never served directly to clients; the server validates the URL against
/// the plugin's `allowed_hosts`, decodes and re-encodes raster pixels (stripping EXIF/scripts),
/// and serves the clean asset from an isolated cache at `GET /api/v1/plugin-media/{media_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorialImage {
    /// Content-addressed ID served by `GET /api/v1/plugin-media/{media_id}`.
    pub media_id: String,
    /// Plugin ID that supplied this image.
    pub provider_id: String,
    /// Display name of the provider (e.g. `"Wikimedia Commons"`).
    pub provider_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    pub width: u32,
    pub height: u32,
}

/// Summary of a lyrics provider available for a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsProviderInfo {
    /// Provider identifier (`"sidecar-lrc"`, `"embedded-tag"`, `"lrclib"`, or a plugin ID).
    pub id: String,
    /// Human-readable provider label (e.g. `"Local .lrc"`, `"LRCLIB"`, `"Genius"`).
    pub name: String,
    /// One of `"local"`, `"builtin"`, or `"plugin"`.
    pub kind: String,
    pub enabled: bool,
    pub has_lyrics: bool,
    pub synced: bool,
}

/// Full lyrics result returned by a single provider for `GET /api/v1/tracks/{id}/lyrics`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsProviderEntry {
    pub provider_id: String,
    pub provider_name: String,
    pub synced: bool,
    pub lines: Vec<LyricLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

/// Response returned by `GET /api/v1/tracks/{id}/lyrics` (with optional `?provider=` filter).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackLyricsResponse {
    pub track_id: String,
    /// Active lyrics selection (either the requested provider or highest-priority match).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyrics: Option<TrackLyrics>,
    /// All matching lyrics results returned by local sources, LRCLIB, and enabled plugins.
    #[serde(default)]
    pub providers: Vec<LyricsProviderEntry>,
    /// Summary of all local, built-in, and enabled plugin lyrics providers.
    #[serde(default)]
    pub available_providers: Vec<LyricsProviderInfo>,
}

/// Rich editorial & contextual metadata for the Now Playing showcase view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NowPlayingMetadata {
    pub track_id: String,
    pub lyrics: Option<TrackLyrics>,
    pub palette: ArtworkPalette,
    pub album_notes: Option<String>,
    pub artist_bio: Option<String>,
    pub similar_artists: Vec<String>,
    pub other_albums_by_artist: Vec<Album>,
    pub album_tracks: Vec<Track>,
    pub record_label: Option<String>,
    pub catalog_number: Option<String>,
    pub release_date: Option<String>,
    #[serde(default)]
    pub lyrics_providers: Vec<LyricsProviderInfo>,
    #[serde(default)]
    pub editorial_sections: Vec<EditorialSection>,
    #[serde(default)]
    pub artist_gallery: Vec<EditorialImage>,
}

/// Read-only real-time stereo audio metering & spectrum snapshot for VU meters and visualizers.
///
/// Computed passively from a read-only sample slice before hardware output — **zero samples
/// are ever modified, resampled, or attenuated**.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioMeterSnapshot {
    /// Left channel RMS level in dBFS (`-60.0..=0.0`).
    pub left_rms_db: f32,
    /// Right channel RMS level in dBFS (`-60.0..=0.0`).
    pub right_rms_db: f32,
    /// Left channel instantaneous peak in dBFS (`-60.0..=0.0`).
    pub left_peak_db: f32,
    /// Right channel instantaneous peak in dBFS (`-60.0..=0.0`).
    pub right_peak_db: f32,
    /// Decaying peak-hold level for Left channel (`-60.0..=0.0`).
    pub left_peak_hold_db: f32,
    /// Decaying peak-hold level for Right channel (`-60.0..=0.0`).
    pub right_peak_hold_db: f32,
    /// 24 logarithmically spaced frequency band energies (`0.0..=1.0`, ~32 Hz to 20 kHz).
    pub spectrum_bands: Vec<f32>,
    /// 48 decimated stereo waveform samples (`-1.0..=1.0`) for oscilloscope / Lissajous scope.
    pub waveform_left: Vec<f32>,
    pub waveform_right: Vec<f32>,
    /// True when sourced directly from a passive read-only PCM tap on a local DAC.
    pub live_hardware_tap: bool,
}

impl Default for AudioMeterSnapshot {
    fn default() -> Self {
        Self {
            left_rms_db: -60.0,
            right_rms_db: -60.0,
            left_peak_db: -60.0,
            right_peak_db: -60.0,
            left_peak_hold_db: -60.0,
            right_peak_hold_db: -60.0,
            spectrum_bands: vec![0.0; 24],
            waveform_left: vec![0.0; 48],
            waveform_right: vec![0.0; 48],
            live_hardware_tap: false,
        }
    }
}

/// Request payload for triggering server-side open metadata & lyrics enrichment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnrichLibraryRequest {
    /// Re-query tracks that were already enriched previously (e.g. after turning on on-disk file writing).
    #[serde(default)]
    pub force: bool,
    /// Optional explicit subset of track IDs to enrich (if empty, enriches library tracks).
    #[serde(default)]
    pub track_ids: Vec<String>,
}

/// Summary report returned after running server-side LRCLIB + MusicBrainz enrichment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnrichmentReport {
    pub tracks_processed: usize,
    pub lyrics_fetched: usize,
    pub musicbrainz_matched: usize,
    pub db_records_enriched: usize,
    pub files_written_on_disk: usize,
    pub skipped_already_enriched: usize,
    /// Number of lookups satisfied directly from server-side SQLite cache (avoiding duplicate network calls).
    #[serde(default)]
    pub cache_hits: usize,
    /// Providers that temporarily rate-limited requests (e.g. `["MusicBrainz"]`).
    #[serde(default)]
    pub rate_limited_providers: Vec<String>,
    /// Human-friendly status notice safe for display directly in UI banners (never raw HTTP error dumps).
    #[serde(default)]
    pub friendly_notice: Option<String>,
    pub errors: Vec<String>,
}

/// Live progress & rate-limit cooldown snapshot for displaying spin wheels and friendly notices in GUI/CLI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnrichmentStatus {
    pub in_progress: bool,
    pub current_track: Option<String>,
    pub completed_tracks: usize,
    pub total_tracks: usize,
    /// Remaining cooldown seconds if LRCLIB recently rate-limited requests.
    pub lrclib_rate_limited_secs: Option<u64>,
    /// Remaining cooldown seconds if MusicBrainz recently rate-limited requests.
    pub musicbrainz_rate_limited_secs: Option<u64>,
    /// Friendly human-readable notice (never raw HTTP errors).
    pub notice: Option<String>,
    pub last_report: Option<EnrichmentReport>,
}

/// Server-side cached enrichment record for a track (stored in SQLite without touching on-disk files by default).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackEnrichmentRecord {
    pub track_id: String,
    pub lyrics_text: Option<String>,
    pub lyrics_synced: bool,
    pub lyrics_source: Option<String>,
    /// Per-provider cache state for LRCLIB (`"found"`, `"not_found"`, `"local_synced"`, `"rate_limited"`, `"unavailable"`).
    #[serde(default)]
    pub lrclib_status: Option<String>,
    /// Per-provider cache state for MusicBrainz (`"found"`, `"not_found"`, `"rate_limited"`, `"unavailable"`).
    #[serde(default)]
    pub musicbrainz_status: Option<String>,
    pub musicbrainz_recording_id: Option<String>,
    pub musicbrainz_release_id: Option<String>,
    pub musicbrainz_artist_id: Option<String>,
    pub isrc: Option<String>,
    pub enriched_composer: Option<String>,
    pub enriched_genre: Option<String>,
    pub enriched_year: Option<i32>,
    pub enriched_release_date: Option<String>,
    pub enriched_label: Option<String>,
    pub enriched_catalog_number: Option<String>,
    pub enriched_at: i64,
    pub disk_written_at: Option<i64>,
}

/// Server-side cached MusicBrainz enrichment record for an album.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumEnrichmentRecord {
    pub album_id: String,
    pub musicbrainz_release_id: Option<String>,
    pub musicbrainz_release_group_id: Option<String>,
    pub album_notes: Option<String>,
    pub release_date: Option<String>,
    pub record_label: Option<String>,
    pub catalog_number: Option<String>,
    pub genre: Option<String>,
    pub country: Option<String>,
    pub enriched_at: i64,
}

/// Server-side cached MusicBrainz enrichment record for an artist / band.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistEnrichmentRecord {
    pub artist_id: String,
    pub musicbrainz_artist_id: Option<String>,
    pub artist_bio: Option<String>,
    pub artist_type: Option<String>,
    pub area: Option<String>,
    pub life_span: Option<String>,
    pub disambiguation: Option<String>,
    pub tags: Vec<String>,
    pub enriched_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lrc_parser_synced_multi_timestamp_and_offset() {
        let lrc = "\
[ar:Miles Davis]
[ti:Blue in Green]
[offset:100]
[00:05.50]First line appears
[00:10.00][00:30.25]Repeated chorus line
[00:18.125]Third line with ms precision
";
        let (synced, lines) = parse_lrc_text(lrc);
        assert!(synced);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].time_ms, Some(5_600));
        assert_eq!(lines[0].text, "First line appears");
        assert_eq!(lines[1].time_ms, Some(10_100));
        assert_eq!(lines[1].text, "Repeated chorus line");
        assert_eq!(lines[2].time_ms, Some(18_225));
        assert_eq!(lines[3].time_ms, Some(30_350));
        assert_eq!(lines[3].text, "Repeated chorus line");

        let lyrics = TrackLyrics {
            track_id: "t1".into(),
            synced,
            lines,
            source: "sidecar-lrc".into(),
        };
        assert_eq!(lyrics.active_line_index(1_000), None);
        assert_eq!(lyrics.active_line_index(6_000), Some(0));
        assert_eq!(lyrics.active_line_index(15_000), Some(1));
        assert_eq!(lyrics.active_line_index(31_000), Some(3));
    }

    #[test]
    fn test_lrc_parser_unsynced_fallback() {
        let plain = "Line one without timestamps\nLine two plain text\n";
        let (synced, lines) = parse_lrc_text(plain);
        assert!(!synced);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].time_ms, None);
    }

    #[test]
    fn test_lrc_parser_extreme_fractions_and_offsets() {
        // Previously 10u64.pow(>=64) wrapped to 0 in release and divided by zero.
        for frac_len in [1, 2, 3, 19, 20, 64, 67, 128, 512] {
            let frac: String = "9".repeat(frac_len);
            let lrc = format!("[00:12.{frac}]Line {frac_len}\n");
            let (synced, lines) = parse_lrc_text(&lrc);
            assert!(synced);
            assert_eq!(lines.len(), 1);
            let expected_frac = match frac_len {
                1 => 900,
                2 => 990,
                _ => 999,
            };
            assert_eq!(lines[0].time_ms, Some(12_000 + expected_frac));
        }

        // Extreme positive/negative global offsets and huge minutes must saturate cleanly, never panic.
        let extreme = format!(
            "[offset:{}]\n[99999999999999999:59.999]Huge\n[00:01.00]Small\n[offset:{}]\n[00:01.00]Neg\n",
            i64::MAX,
            i64::MIN
        );
        let (synced, lines) = parse_lrc_text(&extreme);
        assert!(synced);
        assert!(!lines.is_empty());
        assert_eq!(lines[0].time_ms, Some(0));
    }
}
