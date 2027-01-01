use serde::{Deserialize, Serialize};
use std::path::Path;

/// Supported audio codecs with lossless classification and DLNA/UPnP metadata helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Flac,
    Alac,
    Wav,
    Aiff,
    Dsd,
    WavPack,
    Mp3,
    Aac,
    OggVorbis,
    Opus,
    Unknown,
}

impl AudioCodec {
    pub fn is_lossless(self) -> bool {
        matches!(
            self,
            Self::Flac | Self::Alac | Self::Wav | Self::Aiff | Self::Dsd | Self::WavPack
        )
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Flac => "FLAC",
            Self::Alac => "ALAC",
            Self::Wav => "WAV",
            Self::Aiff => "AIFF",
            Self::Dsd => "DSD",
            Self::WavPack => "WavPack",
            Self::Mp3 => "MP3",
            Self::Aac => "AAC",
            Self::OggVorbis => "Vorbis",
            Self::Opus => "Opus",
            Self::Unknown => "Unknown",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Flac => "audio/flac",
            Self::Alac => "audio/mp4",
            Self::Wav => "audio/wav",
            Self::Aiff => "audio/aiff",
            Self::Dsd => "audio/x-dsd",
            Self::WavPack => "audio/x-wavpack",
            Self::Mp3 => "audio/mpeg",
            Self::Aac => "audio/aac",
            Self::OggVorbis => "audio/ogg",
            Self::Opus => "audio/opus",
            Self::Unknown => "application/octet-stream",
        }
    }

    pub fn file_extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Alac => "m4a",
            Self::Wav => "wav",
            Self::Aiff => "aiff",
            Self::Dsd => "dsf",
            Self::WavPack => "wv",
            Self::Mp3 => "mp3",
            Self::Aac => "aac",
            Self::OggVorbis => "ogg",
            Self::Opus => "opus",
            Self::Unknown => "bin",
        }
    }

    pub fn from_extension(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("flac") => Self::Flac,
            Some("wav" | "wave") => Self::Wav,
            Some("aif" | "aiff" | "aifc") => Self::Aiff,
            Some("m4a" | "alac") => Self::Alac,
            Some("dsf" | "dff") => Self::Dsd,
            Some("wv") => Self::WavPack,
            Some("mp3") => Self::Mp3,
            Some("aac") => Self::Aac,
            Some("ogg" | "oga") => Self::OggVorbis,
            Some("opus") => Self::Opus,
            _ => Self::Unknown,
        }
    }

    /// Classify codec from a file suffix (e.g. `"flac"`) and/or MIME type (e.g. `"audio/flac"`).
    pub fn from_suffix_or_mime(suffix: Option<&str>, content_type: Option<&str>) -> Self {
        if let Some(suf) = suffix {
            let lower = suf.trim().trim_start_matches('.').to_ascii_lowercase();
            match lower.as_str() {
                "flac" => return Self::Flac,
                "wav" | "wave" => return Self::Wav,
                "aif" | "aiff" | "aifc" => return Self::Aiff,
                "alac" => return Self::Alac,
                "m4a" | "mp4" => {
                    // Distinguish ALAC vs AAC when content-type hints AAC explicitly
                    if let Some(ct) = content_type {
                        let ctl = ct.to_ascii_lowercase();
                        if ctl.contains("aac") {
                            return Self::Aac;
                        }
                    }
                    return Self::Alac;
                }
                "dsf" | "dff" => return Self::Dsd,
                "wv" => return Self::WavPack,
                "mp3" => return Self::Mp3,
                "aac" => return Self::Aac,
                "ogg" | "oga" => return Self::OggVorbis,
                "opus" => return Self::Opus,
                _ => {}
            }
        }
        if let Some(ct) = content_type {
            let base = ct
                .split(';')
                .next()
                .unwrap_or(ct)
                .trim()
                .to_ascii_lowercase();
            match base.as_str() {
                "audio/flac" | "audio/x-flac" => return Self::Flac,
                "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => return Self::Wav,
                "audio/aiff" | "audio/x-aiff" => return Self::Aiff,
                "audio/mp4" | "audio/x-m4a" | "audio/alac" => return Self::Alac,
                "audio/x-dsd" | "audio/dsd" | "audio/x-dsf" | "audio/x-dff" => return Self::Dsd,
                "audio/x-wavpack" | "audio/wavpack" => return Self::WavPack,
                "audio/mpeg" | "audio/mp3" => return Self::Mp3,
                "audio/aac" | "audio/aacp" => return Self::Aac,
                "audio/ogg" | "audio/vorbis" => return Self::OggVorbis,
                "audio/opus" => return Self::Opus,
                _ => {}
            }
        }
        Self::Unknown
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Alac => "alac",
            Self::Wav => "wav",
            Self::Aiff => "aiff",
            Self::Dsd => "dsd",
            Self::WavPack => "wavpack",
            Self::Mp3 => "mp3",
            Self::Aac => "aac",
            Self::OggVorbis => "ogg_vorbis",
            Self::Opus => "opus",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "flac" => Self::Flac,
            "alac" => Self::Alac,
            "wav" => Self::Wav,
            "aiff" => Self::Aiff,
            "dsd" => Self::Dsd,
            "wavpack" | "wav_pack" => Self::WavPack,
            "mp3" => Self::Mp3,
            "aac" => Self::Aac,
            "ogg_vorbis" => Self::OggVorbis,
            "opus" => Self::Opus,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub sort_name: Option<String>,
    pub musicbrainz_id: Option<String>,
    /// Local library album cover fallback (pseudo-randomly selected from the artist's albums/tracks).
    #[serde(default)]
    pub artwork_id: Option<String>,
    /// Artist/band photo media ID from an enabled metadata provider plugin (served via `/api/v1/plugin-media/{id}`).
    #[serde(default)]
    pub photo_media_id: Option<String>,
    pub album_count: i64,
    pub track_count: i64,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub album_artist_id: Option<String>,
    pub album_artist_name: Option<String>,
    pub release_date: Option<String>,
    pub genre: Option<String>,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub artwork_id: Option<String>,
    pub track_count: i64,
    pub total_duration_ms: i64,
    /// Highest-resolution / primary format badge on the album (e.g. FLAC 24/192).
    pub primary_codec: Option<AudioCodec>,
    pub max_sample_rate: Option<u32>,
    pub max_bit_depth: Option<u8>,
    pub created_at: i64,
}

impl Album {
    pub fn format_badge(&self) -> String {
        match (self.primary_codec, self.max_bit_depth, self.max_sample_rate) {
            (Some(codec), Some(bits), Some(rate)) => {
                let khz = rate as f64 / 1000.0;
                if khz.fract().abs() < 1e-6 {
                    format!("{} {}/{:.0}", codec.display_name(), bits, khz)
                } else {
                    format!("{} {}/{:.1}", codec.display_name(), bits, khz)
                }
            }
            (Some(codec), _, _) => codec.display_name().to_string(),
            _ => String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub id: String,
    pub album_id: Option<String>,
    pub album_title: Option<String>,
    pub artist_id: Option<String>,
    pub artist_name: Option<String>,
    pub title: String,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub duration_ms: u64,
    pub composer: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i32>,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u8,
    pub file_path: String,
    pub file_size_bytes: u64,
    pub artwork_id: Option<String>,
    #[serde(default)]
    pub created_at: i64,
}

impl Track {
    pub fn format_badge(&self) -> String {
        let khz = self.sample_rate as f64 / 1000.0;
        let rate = if khz.fract().abs() < 1e-6 {
            format!("{:.0} kHz", khz)
        } else {
            format!("{:.1} kHz", khz)
        };
        format!("{} {}-bit / {}", self.codec.display_name(), self.bit_depth, rate)
    }

    pub fn format_duration(&self) -> String {
        let total_secs = self.duration_ms / 1000;
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{}:{:02}", mins, secs)
    }

    /// Human-readable origin label for this track (e.g. `Local`, `Subsonic`, `Plex`, `Jellyfin`, `Emby`).
    pub fn source_label(&self) -> String {
        if let Some(parsed) = crate::plugins::PluginTrackUri::parse(&self.file_path) {
            return match parsed.plugin_id.as_str() {
                "org.resonance.source.subsonic" => "Subsonic".to_string(),
                "org.resonance.source.plex" => "Plex".to_string(),
                "org.resonance.source.jellyfin" => "Jellyfin".to_string(),
                "org.resonance.source.emby" => "Emby".to_string(),
                other => {
                    let seg = other.rsplit('.').next().unwrap_or(other);
                    let mut chars = seg.chars();
                    match chars.next() {
                        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                        None => "Plugin".to_string(),
                    }
                }
            };
        }
        "Local".to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumDetail {
    pub album: Album,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistDetail {
    pub artist: Artist,
    pub albums: Vec<Album>,
}

/// Response from `GET /api/v1/artists/{id}/photo` resolving an enabled metadata plugin band photo
/// with the artist's local album cover fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistPhotoResponse {
    pub artist_id: String,
    #[serde(default)]
    pub photo_media_id: Option<String>,
    #[serde(default)]
    pub artwork_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryStats {
    pub total_tracks: i64,
    pub total_albums: i64,
    pub total_artists: i64,
    pub lossless_tracks: i64,
    pub hi_res_tracks: i64,
    pub total_duration_ms: i64,
    pub music_folders: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchResults {
    pub query: String,
    pub artists: Vec<Artist>,
    pub albums: Vec<Album>,
    pub tracks: Vec<Track>,
}

/// Library Focus filter for narrowing down the local lossless collection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusFilter {
    pub codec: Option<AudioCodec>,
    pub min_sample_rate: Option<u32>,
    pub min_bit_depth: Option<u8>,
    pub genre: Option<String>,
    pub lossless_only: bool,
    pub query: Option<String>,
}

/// Maximum individual error messages stored in a [`ScanReport`] before overflowing into
/// `suppressed_errors` so massive unreadable directories cannot blow up RAM or JSON responses.
pub const MAX_SCAN_REPORT_ERRORS: usize = 256;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanReport {
    pub scanned_files: usize,
    pub added_tracks: usize,
    pub updated_tracks: usize,
    pub removed_tracks: usize,
    pub skipped_unchanged: usize,
    pub errors: Vec<String>,
    #[serde(default)]
    pub suppressed_errors: usize,
    pub duration_ms: u64,
}

impl ScanReport {
    /// Record a scan error while capping `self.errors` at [`MAX_SCAN_REPORT_ERRORS`].
    pub fn record_error(&mut self, msg: impl Into<String>) {
        if self.errors.len() < MAX_SCAN_REPORT_ERRORS {
            self.errors.push(msg.into());
        } else {
            self.suppressed_errors = self.suppressed_errors.saturating_add(1);
        }
    }

    /// Total number of errors encountered during the scan (stored + suppressed).
    pub fn total_errors(&self) -> usize {
        self.errors.len().saturating_add(self.suppressed_errors)
    }
}

/// Live status of an active or most recently completed local/NAS library scan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibraryScanStatus {
    pub scanning: bool,
    pub phase: String,
    pub target_label: Option<String>,
    pub scanned_files: usize,
    pub added_tracks: usize,
    pub updated_tracks: usize,
    pub skipped_unchanged: usize,
    pub error_count: usize,
    pub current_path: Option<String>,
    pub last_report: Option<ScanReport>,
}

impl Default for LibraryScanStatus {
    fn default() -> Self {
        Self {
            scanning: false,
            phase: "idle".to_string(),
            target_label: None,
            scanned_files: 0,
            added_tracks: 0,
            updated_tracks: 0,
            skipped_unchanged: 0,
            error_count: 0,
            current_path: None,
            last_report: None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Optional parameters when triggering a library or NAS share scan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanRequest {
    /// When true, re-read and re-index all files even when mtime and size are unchanged.
    #[serde(default)]
    pub full: bool,
    /// When true (default), run the scan asynchronously in the background and return immediately.
    #[serde(default = "default_true")]
    pub background: bool,
}

impl Default for ScanRequest {
    fn default() -> Self {
        Self {
            full: false,
            background: true,
        }
    }
}
