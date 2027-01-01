use serde::{Deserialize, Serialize};

use crate::library::{Album, Artist, Track};

/// Discovery lens controlling how in-library recommendations are scored and framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverLens {
    /// Tracks you previously enjoyed that have gone unplayed for a long time.
    ForgottenFavorites,
    /// Unplayed or rarely played tracks connected to your taste via metadata,
    /// acoustic profile, and optional ListenBrainz similarity.
    #[default]
    HiddenGems,
    /// Full albums sitting untouched or long-unplayed in your library.
    DustyAlbums,
    /// Tracks sharing tempo, brightness, energy, and dynamic character with your listening.
    SonicNeighbors,
    /// Focused session exploring one under-played label, decade, genre, or artist.
    DeepDive,
    /// Balanced mix blending a few familiar anchors with forgotten and unplayed tracks.
    FreshMix,
}

impl DiscoverLens {
    pub const ALL: [Self; 6] = [
        Self::HiddenGems,
        Self::ForgottenFavorites,
        Self::FreshMix,
        Self::SonicNeighbors,
        Self::DeepDive,
        Self::DustyAlbums,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForgottenFavorites => "forgotten_favorites",
            Self::HiddenGems => "hidden_gems",
            Self::DustyAlbums => "dusty_albums",
            Self::SonicNeighbors => "sonic_neighbors",
            Self::DeepDive => "deep_dive",
            Self::FreshMix => "fresh_mix",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "forgotten_favorites" | "forgotten" => Some(Self::ForgottenFavorites),
            "hidden_gems" | "gems" => Some(Self::HiddenGems),
            "dusty_albums" | "dusty" => Some(Self::DustyAlbums),
            "sonic_neighbors" | "sonic" => Some(Self::SonicNeighbors),
            "deep_dive" | "spotlight" => Some(Self::DeepDive),
            "fresh_mix" | "mix" => Some(Self::FreshMix),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ForgottenFavorites => "Forgotten Favorites",
            Self::HiddenGems => "Hidden Gems",
            Self::DustyAlbums => "Dusty Albums",
            Self::SonicNeighbors => "Sonic Neighbors",
            Self::DeepDive => "Deep Dive",
            Self::FreshMix => "Fresh Mix",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::ForgottenFavorites => "Tracks you used to finish often that have gone quiet.",
            Self::HiddenGems => {
                "Unplayed and overlooked tracks connected to your favorite artists, labels, and sound."
            }
            Self::DustyAlbums => "Full records sitting untouched or long-unplayed in your shelves.",
            Self::SonicNeighbors => {
                "Tracks matching the tempo, warmth, brightness, and dynamics of your listening."
            }
            Self::DeepDive => {
                "A cohesive spotlight on an under-explored label, scene, or era you own."
            }
            Self::FreshMix => {
                "Familiar anchors paired with rediscovered favorites and unplayed cuts."
            }
        }
    }
}

/// User feedback on a recommended track to refine future Discovery runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverFeedbackAction {
    Love,
    Dismiss,
    Snooze,
    Clear,
}

/// Aggregated local listening telemetry and user feedback for a single track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackListeningStats {
    pub track_id: String,
    pub play_count: u32,
    pub complete_count: u32,
    pub skip_count: u32,
    pub total_listened_ms: u64,
    pub first_played_at: Option<i64>,
    pub last_played_at: Option<i64>,
    pub loved: bool,
    pub dismissed: bool,
    pub snoozed_until: Option<i64>,
}

/// Purely local acoustic features extracted from a track's audio stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackAudioFeatures {
    pub track_id: String,
    pub bpm: Option<f32>,
    pub spectral_centroid_hz: f32,
    pub spectral_rolloff_hz: f32,
    pub zero_crossing_rate: f32,
    pub rms_db: f32,
    pub peak_db: f32,
    pub dynamic_range_db: f32,
    pub energy: f32,
    pub warmth: f32,
    pub analyzed_at: i64,
}

/// A recommended track paired with its score, listening context, and concise reasons.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverTrackPick {
    pub track: Track,
    pub score: f32,
    pub reasons: Vec<String>,
    pub play_count: u32,
    pub last_played_at: Option<i64>,
    pub loved: bool,
    pub bpm: Option<f32>,
    pub dynamic_range_db: Option<f32>,
}

/// A recommended album to revisit or listen to for the first time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverAlbumPick {
    pub album: Album,
    pub score: f32,
    pub reasons: Vec<String>,
    pub unplayed_track_count: usize,
    pub last_played_at: Option<i64>,
}

/// An under-played or dormant artist worth revisiting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverArtistPick {
    pub artist: Artist,
    pub score: f32,
    pub reasons: Vec<String>,
    pub unplayed_album_count: usize,
    pub last_played_at: Option<i64>,
}

/// Focused cluster spotlight (e.g. a record label, decade, or genre in the library).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverSpotlight {
    pub title: String,
    pub subtitle: String,
    pub tracks: Vec<DiscoverTrackPick>,
}

/// Ranked smart playlist generated for a specific discovery lens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverMix {
    pub lens: DiscoverLens,
    pub title: String,
    pub description: String,
    pub tracks: Vec<DiscoverTrackPick>,
}

/// Compact summary of local telemetry, audio analysis coverage, and similarity cache.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoverTelemetrySummary {
    pub total_plays: u64,
    pub unique_tracks_played: usize,
    pub unplayed_tracks: usize,
    pub analyzed_tracks: usize,
    pub total_tracks: usize,
    pub audio_analysis_enabled: bool,
    pub audio_analysis_in_progress: bool,
    pub listenbrainz_enabled: bool,
    pub listenbrainz_cached_artists: usize,
    pub notice: Option<String>,
}

/// A single recommendation item surfaced by an enabled `discover_provider` plugin
/// (such as a Mastodon `#NowPlaying` mention or external chart), optionally matched
/// against an artist, album, or track already in the user's library.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDiscoverItem {
    pub provider_id: String,
    pub provider_name: String,
    pub artist: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub media_id: Option<String>,
    #[serde(default)]
    pub matched_artist_id: Option<String>,
    #[serde(default)]
    pub matched_album_id: Option<String>,
    #[serde(default)]
    pub matched_track_id: Option<String>,
    #[serde(default)]
    pub matched_artwork_id: Option<String>,
}

/// A shelf of recommendations contributed by an enabled `discover_provider` plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDiscoverShelf {
    pub provider_id: String,
    pub provider_name: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    pub items: Vec<PluginDiscoverItem>,
}

/// Complete payload returned by `GET /api/v1/discover`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverOverview {
    pub generated_at: i64,
    pub seed: u64,
    pub active_lens: DiscoverLens,
    pub mix: DiscoverMix,
    pub forgotten_albums: Vec<DiscoverAlbumPick>,
    pub rediscover_artists: Vec<DiscoverArtistPick>,
    pub spotlight: Option<DiscoverSpotlight>,
    pub telemetry_summary: DiscoverTelemetrySummary,
    #[serde(default)]
    pub plugin_shelves: Vec<PluginDiscoverShelf>,
}

/// Request payload for `POST /api/v1/discover/feedback`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverFeedbackRequest {
    pub track_id: String,
    pub action: DiscoverFeedbackAction,
    #[serde(default)]
    pub snooze_days: Option<u32>,
}

/// Request payload for `POST /api/v1/discover/save-playlist`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveDiscoverPlaylistRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub track_ids: Vec<String>,
}

/// Live progress snapshot of background local audio feature extraction.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioAnalysisStatus {
    pub in_progress: bool,
    pub analyzed_tracks: usize,
    pub pending_tracks: usize,
    pub total_tracks: usize,
    pub current_track: Option<String>,
    pub last_run_at: Option<i64>,
}

/// Summary report returned after an explicit audio feature analysis run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioAnalysisReport {
    pub analyzed_tracks: usize,
    pub skipped_cached: usize,
    pub skipped_remote: usize,
    pub failed_tracks: usize,
    pub duration_ms: u64,
}

/// Default number of tracks appended per Autoplay batch once the user's queue finishes.
pub const DEFAULT_AUTOPLAY_BATCH_SIZE: usize = 5;
/// Upper bound on tracks returned in a single Autoplay recommendation call.
pub const MAX_AUTOPLAY_BATCH_SIZE: usize = 25;

fn default_autoplay_batch_size() -> usize {
    DEFAULT_AUTOPLAY_BATCH_SIZE
}

/// Request payload for `POST /api/v1/discover/autoplay-recommendations`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoplayRecommendationsRequest {
    /// Chronological track IDs listened to in the user's queue before it finished (most recent last).
    #[serde(default)]
    pub seed_track_ids: Vec<String>,
    /// Track IDs already present in the queue or previously auto-queued in this session.
    #[serde(default)]
    pub excluded_track_ids: Vec<String>,
    /// Canonical artist keys (`canonical_artist_key`) already added to the auto-generated queue
    /// during the current session (strictly avoided while any unseen artist remains).
    #[serde(default)]
    pub excluded_artist_keys: Vec<String>,
    /// Canonical artist keys from the user's just-finished queue (deprioritized/avoided first
    /// so Autoplay explores other artists before ever falling back to seed artists).
    #[serde(default)]
    pub seed_artist_keys: Vec<String>,
    /// Number of tracks to recommend (clamped to `1..=25`, default `5`).
    #[serde(default = "default_autoplay_batch_size")]
    pub count: usize,
    /// Optional RNG seed for reproducible testing; when omitted or `0`, fresh entropy is used.
    #[serde(default)]
    pub seed: Option<u64>,
}

impl Default for AutoplayRecommendationsRequest {
    fn default() -> Self {
        Self {
            seed_track_ids: Vec::new(),
            excluded_track_ids: Vec::new(),
            excluded_artist_keys: Vec::new(),
            seed_artist_keys: Vec::new(),
            count: DEFAULT_AUTOPLAY_BATCH_SIZE,
            seed: None,
        }
    }
}

/// Response payload for `POST /api/v1/discover/autoplay-recommendations`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoplayRecommendationsResponse {
    pub seed: u64,
    pub tracks: Vec<DiscoverTrackPick>,
}
