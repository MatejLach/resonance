//! Server-side lyrics and metadata enrichment (LRCLIB and MusicBrainz).
//!
//! Lookups are cached in SQLite (`track_enrichment`, `album_enrichment`, `artist_enrichment`)
//! to avoid repeat requests. Local audio files are left read-only unless
//! `MetadataConfig::write_enriched_metadata_to_files` is enabled.

use chrono::Utc;
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::id3::v2::Id3v2Tag;
use lofty::probe::Probe;
use lofty::tag::{ItemKey, ItemValue, Tag, TagExt, TagItem, TagType};
use reqwest::Client;
use resonance_core::{
    AlbumEnrichmentRecord, ArtistEnrichmentRecord, EnrichmentReport, EnrichmentStatus,
    MetadataConfig, PluginTrackUri, ResonanceError, Result, ServerEvent, Track,
    TrackEnrichmentRecord, parse_lrc_text,
};
use resonance_db::Database;
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::{debug, info, warn};

use crate::media_info::extract_local_track_lyrics;

const USER_AGENT: &str = concat!(
    "Resonance/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/MatejLach/resonance)"
);

const STATUS_FOUND: &str = "found";
const STATUS_NOT_FOUND: &str = "not_found";
const STATUS_LOCAL_SYNCED: &str = "local_synced";
const STATUS_RATE_LIMITED: &str = "rate_limited";
const STATUS_UNAVAILABLE: &str = "unavailable";

fn is_settled_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some(STATUS_FOUND | STATUS_NOT_FOUND | STATUS_LOCAL_SYNCED)
    )
}

fn is_found_status(status: Option<&str>) -> bool {
    matches!(status, Some(STATUS_FOUND | STATUS_LOCAL_SYNCED))
}

#[derive(Debug, Default)]
struct ThrottleState {
    last_request: Option<Instant>,
    cooldown_until: Option<Instant>,
}

/// Per-provider rate limiter and HTTP 429/503 cooldown breaker.
#[derive(Clone)]
struct ProviderThrottle {
    provider_name: &'static str,
    min_public_gap: Duration,
    default_public_cooldown_secs: u64,
    state: Arc<Mutex<ThrottleState>>,
}

enum FetchOutcome {
    Ok(reqwest::Response),
    BadRequest,
    NotFound,
    RateLimited,
    Unavailable,
}

impl ProviderThrottle {
    fn new(
        provider_name: &'static str,
        min_public_gap: Duration,
        default_public_cooldown_secs: u64,
    ) -> Self {
        Self {
            provider_name,
            min_public_gap,
            default_public_cooldown_secs,
            state: Arc::new(Mutex::new(ThrottleState::default())),
        }
    }

    async fn cooldown_remaining_secs(&self) -> Option<u64> {
        let mut g = self.state.lock().await;
        if let Some(until) = g.cooldown_until {
            let now = Instant::now();
            if now < until {
                let rem = until.duration_since(now).as_secs().max(1);
                return Some(rem);
            }
            g.cooldown_until = None;
        }
        None
    }

    async fn trip_cooldown(&self, secs: u64) -> u64 {
        let clamped = secs.clamp(2, 180);
        let mut g = self.state.lock().await;
        g.cooldown_until = Some(Instant::now() + Duration::from_secs(clamped));
        clamped
    }

    async fn get_json_with_backoff(
        &self,
        http: &Client,
        base_url: &str,
        url: &str,
        query: &[(&str, &str)],
        accept_json: bool,
    ) -> FetchOutcome {
        let is_local_mock = base_url.contains("127.0.0.1") || base_url.contains("localhost");

        if let Some(rem) = self.cooldown_remaining_secs().await {
            debug!(
                provider = self.provider_name,
                cooldown_secs = rem,
                "skipping request while provider rate-limit cooldown is active"
            );
            return FetchOutcome::RateLimited;
        }

        for attempt in 0..2 {
            if !is_local_mock {
                let wait = {
                    let mut g = self.state.lock().await;
                    let now = Instant::now();
                    let next_slot = match g.last_request {
                        Some(prev) => (prev + self.min_public_gap).max(now),
                        None => now,
                    };
                    g.last_request = Some(next_slot);
                    next_slot.saturating_duration_since(now)
                };
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
            }

            let mut req = http.get(url).query(query);
            if accept_json {
                req = req.header(reqwest::header::ACCEPT, "application/json");
            }

            match req.send().await {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    if resp.status().is_success() {
                        return FetchOutcome::Ok(resp);
                    }
                    if code == 400 {
                        debug!(
                            provider = self.provider_name,
                            url = %url,
                            "provider returned 400 Bad Request; falling back to alternate query"
                        );
                        return FetchOutcome::BadRequest;
                    }
                    if code == 404 {
                        return FetchOutcome::NotFound;
                    }
                    // MusicBrainz uses 503 for rate limiting; LRCLIB uses 429.
                    if code == 429 || code == 503 {
                        let retry_after = resp
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.trim().parse::<u64>().ok());

                        if attempt == 0 && retry_after.is_some_and(|s| s <= 2) {
                            let wait_ms = if is_local_mock {
                                40
                            } else {
                                retry_after.unwrap_or(1) * 1000
                            };
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            continue;
                        }

                        let cooldown_secs = retry_after.unwrap_or(if is_local_mock {
                            5
                        } else {
                            self.default_public_cooldown_secs
                        });
                        let active = self.trip_cooldown(cooldown_secs).await;
                        warn!(
                            provider = self.provider_name,
                            http_status = code,
                            cooldown_secs = active,
                            "provider rate-limited request; entering cooldown"
                        );
                        return FetchOutcome::RateLimited;
                    }
                    debug!(
                        provider = self.provider_name,
                        http_status = code,
                        "provider returned non-success status"
                    );
                    return FetchOutcome::Unavailable;
                }
                Err(e) => {
                    debug!(
                        provider = self.provider_name,
                        error = %e,
                        "provider network request failed"
                    );
                    return FetchOutcome::Unavailable;
                }
            }
        }

        let _ = self
            .trip_cooldown(if is_local_mock {
                5
            } else {
                self.default_public_cooldown_secs
            })
            .await;
        FetchOutcome::RateLimited
    }
}

/// Coordinates server-side LRCLIB lyrics lookups, MusicBrainz WS/2 metadata enrichment,
/// strict SQLite deduplication/caching, graceful rate-limit backoff, live progress status,
/// and optional opt-in on-disk file tag writing.
#[derive(Clone)]
pub struct MetadataEnricher {
    db: Database,
    config: Arc<RwLock<MetadataConfig>>,
    http: Client,
    lrclib_throttle: ProviderThrottle,
    mb_throttle: ProviderThrottle,
    live_status: Arc<RwLock<EnrichmentStatus>>,
    run_lock: Arc<Mutex<()>>,
    _events: broadcast::Sender<ServerEvent>,
}

enum LrcFetchResult {
    Found(String, bool),
    NotFound,
    RateLimited,
    Unavailable,
}

enum MbFetchResult {
    Found(Box<MusicBrainzData>),
    NotFound,
    RateLimited,
    Unavailable,
}

#[derive(Debug, Default)]
struct MusicBrainzData {
    recording_id: Option<String>,
    release_id: Option<String>,
    release_group_id: Option<String>,
    artist_id: Option<String>,
    isrc: Option<String>,
    composer: Option<String>,
    genre: Option<String>,
    year: Option<i32>,
    release_date: Option<String>,
    label: Option<String>,
    catalog_number: Option<String>,
    country: Option<String>,
    album_notes: Option<String>,
    artist_bio: Option<String>,
    artist_type: Option<String>,
    artist_area: Option<String>,
    artist_life_span: Option<String>,
    artist_disambiguation: Option<String>,
    artist_tags: Vec<String>,
    album_cache_hit: bool,
    artist_cache_hit: bool,
}

#[derive(Debug, Default)]
struct OnDiskEnrichmentCandidate {
    lyrics_text: Option<String>,
    lyrics_synced: bool,
    genre: Option<String>,
    composer: Option<String>,
    release_date: Option<String>,
    year: Option<i32>,
    label: Option<String>,
    catalog_number: Option<String>,
    album_notes: Option<String>,
    mb_recording_id: Option<String>,
    mb_release_id: Option<String>,
    mb_release_group_id: Option<String>,
    mb_artist_id: Option<String>,
    isrc: Option<String>,
}

impl MetadataEnricher {
    pub fn new(
        db: Database,
        initial_config: MetadataConfig,
        events: broadcast::Sender<ServerEvent>,
    ) -> Self {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(12))
            .redirect(crate::provider_redirect_policy())
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            db,
            config: Arc::new(RwLock::new(initial_config)),
            http,
            lrclib_throttle: ProviderThrottle::new("LRCLIB", Duration::from_millis(700), 20),
            mb_throttle: ProviderThrottle::new("MusicBrainz", Duration::from_millis(1150), 30),
            live_status: Arc::new(RwLock::new(EnrichmentStatus::default())),
            run_lock: Arc::new(Mutex::new(())),
            _events: events,
        }
    }

    pub async fn get_config(&self) -> MetadataConfig {
        self.config.read().await.clone()
    }

    /// Return current live enrichment progress, active rate-limit cooldowns, and friendly notice.
    pub async fn get_status(&self) -> EnrichmentStatus {
        let mut st = self.live_status.read().await.clone();
        st.lrclib_rate_limited_secs = self.lrclib_throttle.cooldown_remaining_secs().await;
        st.musicbrainz_rate_limited_secs = self.mb_throttle.cooldown_remaining_secs().await;
        if !st.in_progress {
            if let Some(mb_s) = st.musicbrainz_rate_limited_secs {
                st.notice = Some(format!(
                    "MusicBrainz is temporarily rate-limiting lookups (pausing for ~{mb_s}s). Cached library metadata remains active and remaining tracks will retry cleanly later."
                ));
            } else if let Some(lrc_s) = st.lrclib_rate_limited_secs {
                st.notice = Some(format!(
                    "LRCLIB is temporarily busy (pausing for ~{lrc_s}s). Cached lyrics remain available and missing tracks will retry cleanly later."
                ));
            }
        }
        st
    }

    pub async fn update_config(&self, mut next: MetadataConfig) -> Result<MetadataConfig> {
        let lrclib_raw = next.lrclib_base_url.trim();
        next.lrclib_base_url = if lrclib_raw.is_empty() {
            "https://lrclib.net".to_string()
        } else {
            crate::validate_provider_base_url(lrclib_raw, "lrclib_base_url")?
        };
        let mb_raw = next.musicbrainz_base_url.trim();
        next.musicbrainz_base_url = if mb_raw.is_empty() {
            "https://musicbrainz.org".to_string()
        } else {
            crate::validate_provider_base_url(mb_raw, "musicbrainz_base_url")?
        };

        self.db.save_metadata_config_override(&next).await?;
        *self.config.write().await = next.clone();
        info!(
            enrich_on_import = next.enrich_on_import,
            lrclib = next.enable_lrclib_lyrics,
            musicbrainz = next.enable_musicbrainz,
            write_to_files = next.write_enriched_metadata_to_files,
            "updated server metadata enrichment settings"
        );
        Ok(next)
    }

    /// Restore default in-memory metadata settings without writing a database override row.
    pub async fn reset_in_memory_config(&self) {
        *self.config.write().await = MetadataConfig::default();
    }

    /// Enrich a list of specific track IDs (e.g. newly imported tracks).
    pub async fn enrich_track_ids(
        &self,
        track_ids: &[String],
        force: bool,
    ) -> Result<EnrichmentReport> {
        let tracks = self.db.get_tracks_by_ids(track_ids).await?;
        self.enrich_tracks(&tracks, force).await
    }

    /// On-demand LRCLIB lyrics lookup for a single track (used when a track is played
    /// before batch enrichment has visited it, including tracks from source plugins).
    /// Respects SQLite caching and never clobbers existing MusicBrainz fields or batch status.
    pub async fn enrich_track_lyrics_on_demand(
        &self,
        track: &Track,
    ) -> Result<Option<TrackEnrichmentRecord>> {
        let cfg = self.get_config().await;
        let existing = self.db.get_track_enrichment(&track.id).await.ok().flatten();
        if !cfg.enable_lrclib_lyrics {
            return Ok(existing);
        }

        if let Some(ref ex) = existing
            && (is_settled_status(ex.lrclib_status.as_deref())
                || (ex.lyrics_synced && ex.lyrics_text.is_some()))
        {
            return Ok(existing);
        }

        // Reuse cross-track signature cache if another copy of the same song already resolved
        let sig_cache = self
            .db
            .find_cached_enrichment_by_signature(
                &track.title,
                track.artist_name.as_deref(),
                track.album_title.as_deref(),
                &track.id,
            )
            .await
            .ok()
            .flatten();

        let mut lyrics_text = existing.as_ref().and_then(|e| e.lyrics_text.clone());
        let mut lyrics_synced = existing.as_ref().is_some_and(|e| e.lyrics_synced);
        let mut lyrics_source = existing.as_ref().and_then(|e| e.lyrics_source.clone());

        let lrclib_status = if let Some(ref sc) = sig_cache
            && is_settled_status(sc.lrclib_status.as_deref())
        {
            if let Some(ref txt) = sc.lyrics_text
                && (lyrics_text.is_none() || (!lyrics_synced && sc.lyrics_synced))
            {
                lyrics_text = Some(txt.clone());
                lyrics_synced = sc.lyrics_synced;
                lyrics_source = sc.lyrics_source.clone();
            }
            sc.lrclib_status.clone()
        } else {
            match self.fetch_lrclib_lyrics(&cfg.lrclib_base_url, track).await {
                LrcFetchResult::Found(fetched_raw, fetched_synced) => {
                    if lyrics_text.is_none() || (!lyrics_synced && fetched_synced) {
                        lyrics_text = Some(fetched_raw);
                        lyrics_synced = fetched_synced;
                        lyrics_source = Some("lrclib".to_string());
                    }
                    Some(STATUS_FOUND.to_string())
                }
                LrcFetchResult::NotFound => Some(STATUS_NOT_FOUND.to_string()),
                LrcFetchResult::RateLimited => Some(STATUS_RATE_LIMITED.to_string()),
                LrcFetchResult::Unavailable => Some(STATUS_UNAVAILABLE.to_string()),
            }
        };

        let now = Utc::now().timestamp();
        let rec = TrackEnrichmentRecord {
            track_id: track.id.clone(),
            lyrics_text,
            lyrics_synced,
            lyrics_source,
            lrclib_status,
            musicbrainz_status: existing.as_ref().and_then(|e| e.musicbrainz_status.clone()),
            musicbrainz_recording_id: existing
                .as_ref()
                .and_then(|e| e.musicbrainz_recording_id.clone()),
            musicbrainz_release_id: existing
                .as_ref()
                .and_then(|e| e.musicbrainz_release_id.clone()),
            musicbrainz_artist_id: existing
                .as_ref()
                .and_then(|e| e.musicbrainz_artist_id.clone()),
            isrc: existing.as_ref().and_then(|e| e.isrc.clone()),
            enriched_composer: existing.as_ref().and_then(|e| e.enriched_composer.clone()),
            enriched_genre: existing.as_ref().and_then(|e| e.enriched_genre.clone()),
            enriched_year: existing.as_ref().and_then(|e| e.enriched_year),
            enriched_release_date: existing
                .as_ref()
                .and_then(|e| e.enriched_release_date.clone()),
            enriched_label: existing.as_ref().and_then(|e| e.enriched_label.clone()),
            enriched_catalog_number: existing
                .as_ref()
                .and_then(|e| e.enriched_catalog_number.clone()),
            enriched_at: now,
            disk_written_at: existing.as_ref().and_then(|e| e.disk_written_at),
        };
        self.db.upsert_track_enrichment(&rec).await?;
        Ok(Some(rec))
    }

    /// Enrich tracks in the library that have not yet been fully enriched (or previously hit
    /// temporary rate-limit/network cooldowns), or re-check all tracks when `force == true`.
    /// Already-found server-side cache entries are reused so the same song is never fetched twice.
    pub async fn enrich_library(&self, force: bool, limit: i64) -> Result<EnrichmentReport> {
        let tracks = self.db.list_tracks_for_enrichment(force, limit).await?;
        self.enrich_tracks(&tracks, force).await
    }

    /// Enrich tracks via LRCLIB and MusicBrainz, caching results in SQLite and backing off on rate limits.
    pub async fn enrich_tracks(&self, tracks: &[Track], force: bool) -> Result<EnrichmentReport> {
        let _run_guard = self.run_lock.lock().await;
        let cfg = self.get_config().await;
        let mut report = EnrichmentReport::default();

        if !cfg.enable_lrclib_lyrics && !cfg.enable_musicbrainz {
            report.friendly_notice =
                Some("Both LRCLIB and MusicBrainz enrichment are currently turned off in Settings.".into());
            return Ok(report);
        }

        let total = tracks.len();
        {
            let mut st = self.live_status.write().await;
            st.in_progress = true;
            st.completed_tracks = 0;
            st.total_tracks = total;
            st.current_track = None;
            st.notice = Some(format!(
                "Enriching {total} track(s) with server-side caching..."
            ));
        }

        let mut lrclib_rate_limited = false;
        let mut mb_rate_limited = false;
        let mut any_unavailable = false;

        for (idx, track) in tracks.iter().enumerate() {
            {
                let mut st = self.live_status.write().await;
                st.completed_tracks = idx;
                st.current_track = Some(track.title.clone());
                st.lrclib_rate_limited_secs = self.lrclib_throttle.cooldown_remaining_secs().await;
                st.musicbrainz_rate_limited_secs = self.mb_throttle.cooldown_remaining_secs().await;
            }

            let existing = self.db.get_track_enrichment(&track.id).await.ok().flatten();

            // Check whether this track is already completely settled in SQLite cache.
            // If write_enriched_metadata_to_files is OFF (default), settled tracks are skipped
            // immediately with zero network requests
            let lrclib_settled = !cfg.enable_lrclib_lyrics
                || existing
                    .as_ref()
                    .is_some_and(|e| is_settled_status(e.lrclib_status.as_deref()));
            let mb_settled = !cfg.enable_musicbrainz
                || existing
                    .as_ref()
                    .is_some_and(|e| is_settled_status(e.musicbrainz_status.as_deref()));
            let needs_disk_write = cfg.write_enriched_metadata_to_files
                && !PluginTrackUri::is_plugin_uri(&track.file_path)
                && existing.as_ref().is_none_or(|e| e.disk_written_at.is_none());

            if lrclib_settled && mb_settled && !force && !needs_disk_write {
                report.skipped_already_enriched += 1;
                report.cache_hits += 1;
                continue;
            }

            report.tracks_processed += 1;
            match self
                .enrich_single_track(track, &cfg, existing.as_ref(), force)
                .await
            {
                Ok(outcome) => {
                    if outcome.lyrics_fetched {
                        report.lyrics_fetched += 1;
                    }
                    if outcome.musicbrainz_matched {
                        report.musicbrainz_matched += 1;
                    }
                    if outcome.db_enriched {
                        report.db_records_enriched += 1;
                    }
                    if outcome.file_written {
                        report.files_written_on_disk += 1;
                    }
                    report.cache_hits += outcome.cache_hits;
                    if outcome.lrclib_rate_limited {
                        lrclib_rate_limited = true;
                    }
                    if outcome.mb_rate_limited {
                        mb_rate_limited = true;
                    }
                    if outcome.provider_unavailable {
                        any_unavailable = true;
                    }
                }
                Err(e) => {
                    // Never expose raw technical/HTTP errors to end users; log internally and record a clean message
                    warn!(track = %track.title, error = %e, "metadata enrichment error for track");
                    report.errors.push(format!(
                        "Could not finish enriching '{}' right now; existing library data was kept intact.",
                        track.title
                    ));
                }
            }
        }

        if mb_rate_limited {
            report.rate_limited_providers.push("MusicBrainz".into());
        }
        if lrclib_rate_limited {
            report.rate_limited_providers.push("LRCLIB".into());
        }

        let mb_rem = self.mb_throttle.cooldown_remaining_secs().await;
        let lrc_rem = self.lrclib_throttle.cooldown_remaining_secs().await;

        report.friendly_notice = if mb_rate_limited && lrclib_rate_limited {
            Some(
                "MusicBrainz and LRCLIB are temporarily rate-limiting requests. Already-fetched data is safely cached in your server database; remaining tracks can be retried shortly."
                    .into(),
            )
        } else if mb_rate_limited {
            let secs = mb_rem.unwrap_or(30);
            Some(format!(
                "MusicBrainz is temporarily rate-limiting lookups (cooling down for ~{secs}s). Already-fetched metadata & lyrics are safely saved in your server DB and remaining tracks will retry cleanly later."
            ))
        } else if lrclib_rate_limited {
            let secs = lrc_rem.unwrap_or(20);
            Some(format!(
                "LRCLIB is temporarily busy (cooling down for ~{secs}s). Cached lyrics remain available and remaining tracks will retry cleanly later."
            ))
        } else if any_unavailable {
            Some(
                "One of the online metadata services could not be reached right now. Your local library and cached server metadata are unaffected."
                    .into(),
            )
        } else {
            None
        };

        {
            let mut st = self.live_status.write().await;
            st.in_progress = false;
            st.completed_tracks = total;
            st.current_track = None;
            st.lrclib_rate_limited_secs = lrc_rem;
            st.musicbrainz_rate_limited_secs = mb_rem;
            st.notice = report.friendly_notice.clone();
            st.last_report = Some(report.clone());
        }

        Ok(report)
    }

    async fn enrich_single_track(
        &self,
        track: &Track,
        cfg: &MetadataConfig,
        existing: Option<&TrackEnrichmentRecord>,
        force: bool,
    ) -> Result<SingleEnrichOutcome> {
        let mut outcome = SingleEnrichOutcome::default();
        let is_local = !PluginTrackUri::is_plugin_uri(&track.file_path);

        // Cross-track signature deduplication: if the exact same (title, artist, album) was
        //    already fetched and cached for another track in our server DB, reuse it immediately
        let sig_cache = if existing.is_none() {
            self.db
                .find_cached_enrichment_by_signature(
                    &track.title,
                    track.artist_name.as_deref(),
                    track.album_title.as_deref(),
                    &track.id,
                )
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        let base_cache = existing.or(sig_cache.as_ref());
        if sig_cache.is_some() {
            outcome.cache_hits += 1;
        }

        // Check whether the local file already has attached synchronized lyrics (sidecar or embedded)
        let local_lyrics = if is_local {
            let tc = track.clone();
            tokio::task::spawn_blocking(move || extract_local_track_lyrics(&tc))
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        // LRCLIB Lyrics Resolution (never re-fetch a song whose LRCLIB result is already cached)
        let mut lyrics_text = base_cache.and_then(|e| e.lyrics_text.clone());
        let mut lyrics_synced = base_cache.is_some_and(|e| e.lyrics_synced);
        let mut lyrics_source = base_cache.and_then(|e| e.lyrics_source.clone());
        let mut lrclib_status = base_cache.and_then(|e| e.lrclib_status.clone());

        if local_lyrics.as_ref().is_some_and(|l| l.synced) {
            lrclib_status = Some(STATUS_LOCAL_SYNCED.to_string());
        }

        let lrclib_already_found = is_found_status(lrclib_status.as_deref())
            || (lyrics_synced && lyrics_text.is_some());
        let lrclib_already_settled = is_settled_status(lrclib_status.as_deref());

        let should_query_lrclib = cfg.enable_lrclib_lyrics
            && !lrclib_already_found
            && (!lrclib_already_settled || (force && lrclib_status.as_deref() != Some(STATUS_FOUND)));

        if cfg.enable_lrclib_lyrics && !should_query_lrclib {
            outcome.cache_hits += 1;
        }

        let now = Utc::now().timestamp();
        let mut musicbrainz_status = base_cache.and_then(|e| e.musicbrainz_status.clone());
        let mut mb_rec_id = base_cache.and_then(|e| e.musicbrainz_recording_id.clone());
        let mut mb_rel_id = base_cache.and_then(|e| e.musicbrainz_release_id.clone());
        let mut mb_rel_grp_id: Option<String> = None;
        let mut mb_art_id = base_cache.and_then(|e| e.musicbrainz_artist_id.clone());
        let mut isrc = base_cache.and_then(|e| e.isrc.clone());
        let mut enriched_composer = base_cache.and_then(|e| e.enriched_composer.clone());
        let mut enriched_genre = base_cache.and_then(|e| e.enriched_genre.clone());
        let mut enriched_year = base_cache.and_then(|e| e.enriched_year);
        let mut enriched_release_date = base_cache.and_then(|e| e.enriched_release_date.clone());
        let mut enriched_label = base_cache.and_then(|e| e.enriched_label.clone());
        let mut enriched_catalog = base_cache.and_then(|e| e.enriched_catalog_number.clone());
        let mut album_notes: Option<String> = None;

        let cached_album_enrich = if let Some(ref album_id) = track.album_id {
            self.db.get_album_enrichment(album_id).await.ok().flatten()
        } else {
            None
        };
        if let Some(ref cae) = cached_album_enrich {
            mb_rel_id = mb_rel_id.or_else(|| cae.musicbrainz_release_id.clone());
            mb_rel_grp_id = cae.musicbrainz_release_group_id.clone();
            album_notes = cae.album_notes.clone();
            enriched_release_date = enriched_release_date.or_else(|| cae.release_date.clone());
            enriched_label = enriched_label.or_else(|| cae.record_label.clone());
            enriched_catalog = enriched_catalog.or_else(|| cae.catalog_number.clone());
            enriched_genre = enriched_genre.or_else(|| cae.genre.clone());
        }

        let mb_already_found = musicbrainz_status.as_deref() == Some(STATUS_FOUND)
            || mb_rec_id.is_some();
        let mb_already_settled = is_settled_status(musicbrainz_status.as_deref());

        let should_query_mb = cfg.enable_musicbrainz
            && !mb_already_found
            && (!mb_already_settled || (force && musicbrainz_status.as_deref() != Some(STATUS_FOUND)));

        if cfg.enable_musicbrainz && !should_query_mb {
            outcome.cache_hits += 1;
        }

        let (lrc_result, mb_result) = tokio::join!(
            async {
                if should_query_lrclib {
                    Some(self.fetch_lrclib_lyrics(&cfg.lrclib_base_url, track).await)
                } else {
                    None
                }
            },
            async {
                if should_query_mb {
                    Some(
                        self.fetch_musicbrainz_metadata(
                            &cfg.musicbrainz_base_url,
                            track,
                            cached_album_enrich.as_ref(),
                        )
                        .await,
                    )
                } else {
                    None
                }
            }
        );

        if let Some(res) = lrc_result {
            match res {
                LrcFetchResult::Found(fetched_raw, fetched_synced) => {
                    let should_adopt = match (&local_lyrics, &lyrics_text) {
                        (Some(loc), _) if loc.synced => false,
                        (Some(_), _) => fetched_synced,
                        (None, Some(_)) => fetched_synced && !lyrics_synced,
                        (None, None) => true,
                    };
                    if should_adopt {
                        lyrics_text = Some(fetched_raw);
                        lyrics_synced = fetched_synced;
                        lyrics_source = Some("lrclib".to_string());
                        outcome.lyrics_fetched = true;
                    }
                    lrclib_status = Some(STATUS_FOUND.to_string());
                }
                LrcFetchResult::NotFound => {
                    lrclib_status = Some(STATUS_NOT_FOUND.to_string());
                }
                LrcFetchResult::RateLimited => {
                    lrclib_status = Some(STATUS_RATE_LIMITED.to_string());
                    outcome.lrclib_rate_limited = true;
                }
                LrcFetchResult::Unavailable => {
                    lrclib_status = Some(STATUS_UNAVAILABLE.to_string());
                    outcome.provider_unavailable = true;
                }
            }
        }

        if let Some(res) = mb_result {
            match res {
                MbFetchResult::Found(mb_data) => {
                    outcome.musicbrainz_matched = true;
                    if mb_data.album_cache_hit {
                        outcome.cache_hits += 1;
                    }
                    if mb_data.artist_cache_hit {
                        outcome.cache_hits += 1;
                    }
                    musicbrainz_status = Some(STATUS_FOUND.to_string());
                    mb_rec_id = mb_data.recording_id.or(mb_rec_id);
                    mb_rel_id = mb_data.release_id.or(mb_rel_id);
                    mb_rel_grp_id = mb_data.release_group_id.or(mb_rel_grp_id);
                    mb_art_id = mb_data.artist_id.or(mb_art_id);
                    isrc = mb_data.isrc.or(isrc);
                    enriched_composer = mb_data.composer.or(enriched_composer);
                    enriched_genre = mb_data.genre.or(enriched_genre);
                    enriched_year = mb_data.year.or(enriched_year);
                    enriched_release_date = mb_data.release_date.or(enriched_release_date);
                    enriched_label = mb_data.label.or(enriched_label);
                    enriched_catalog = mb_data.catalog_number.or(enriched_catalog);
                    album_notes = mb_data.album_notes.clone().or(album_notes);

                    if let Some(ref album_id) = track.album_id
                        && !mb_data.album_cache_hit
                    {
                        let al_rec = AlbumEnrichmentRecord {
                            album_id: album_id.clone(),
                            musicbrainz_release_id: mb_rel_id.clone(),
                            musicbrainz_release_group_id: mb_rel_grp_id.clone(),
                            album_notes: album_notes.clone(),
                            release_date: enriched_release_date.clone(),
                            record_label: enriched_label.clone(),
                            catalog_number: enriched_catalog.clone(),
                            genre: enriched_genre.clone(),
                            country: mb_data.country.clone(),
                            enriched_at: now,
                        };
                        self.db.upsert_album_enrichment(&al_rec).await?;
                    }

                    if let Some(ref artist_id) = track.artist_id
                        && !mb_data.artist_cache_hit
                        && (mb_art_id.is_some() || mb_data.artist_bio.is_some())
                    {
                        let ar_rec = ArtistEnrichmentRecord {
                            artist_id: artist_id.clone(),
                            musicbrainz_artist_id: mb_art_id.clone(),
                            artist_bio: mb_data.artist_bio.clone(),
                            artist_type: mb_data.artist_type.clone(),
                            area: mb_data.artist_area.clone(),
                            life_span: mb_data.artist_life_span.clone(),
                            disambiguation: mb_data.artist_disambiguation.clone(),
                            tags: mb_data.artist_tags.clone(),
                            enriched_at: now,
                        };
                        self.db.upsert_artist_enrichment(&ar_rec).await?;
                    }
                }
                MbFetchResult::NotFound => {
                    musicbrainz_status = Some(STATUS_NOT_FOUND.to_string());
                }
                MbFetchResult::RateLimited => {
                    musicbrainz_status = Some(STATUS_RATE_LIMITED.to_string());
                    outcome.mb_rate_limited = true;
                }
                MbFetchResult::Unavailable => {
                    musicbrainz_status = Some(STATUS_UNAVAILABLE.to_string());
                    outcome.provider_unavailable = true;
                }
            }
        }

        // Merge richer MusicBrainz metadata into SQLite tracks/albums/artists (never touches files)
        let db_changed = self
            .db
            .apply_db_enrichment_if_richer(
                track,
                enriched_composer.as_deref(),
                enriched_genre.as_deref(),
                enriched_year,
                enriched_release_date.as_deref(),
                enriched_label.as_deref(),
                enriched_catalog.as_deref(),
                mb_rel_id.as_deref(),
                mb_art_id.as_deref(),
            )
            .await?;

        if db_changed || outcome.lyrics_fetched || outcome.musicbrainz_matched || sig_cache.is_some()
        {
            outcome.db_enriched = true;
        }

        // OPT-IN only: Write strictly richer tags from our cached DB data back into the local
        //    audio file on disk. When `write_enriched_metadata_to_files == false` (the default),
        //    files on disk are never opened for writing or modified in any way.
        let mut disk_written_at = existing.and_then(|e| e.disk_written_at);
        if cfg.write_enriched_metadata_to_files && is_local {
            let file_path = track.file_path.clone();
            let candidate = OnDiskEnrichmentCandidate {
                lyrics_text: lyrics_text.clone(),
                lyrics_synced,
                genre: enriched_genre.clone(),
                composer: enriched_composer.clone(),
                release_date: enriched_release_date.clone(),
                year: enriched_year,
                label: enriched_label.clone(),
                catalog_number: enriched_catalog.clone(),
                album_notes: album_notes.clone(),
                mb_recording_id: mb_rec_id.clone(),
                mb_release_id: mb_rel_id.clone(),
                mb_release_group_id: mb_rel_grp_id.clone(),
                mb_artist_id: mb_art_id.clone(),
                isrc: isrc.clone(),
            };

            let write_res = tokio::task::spawn_blocking(move || {
                enrich_audio_file_on_disk_if_richer(Path::new(&file_path), &candidate)
            })
            .await
            .map_err(|e| ResonanceError::Io(std::io::Error::other(e.to_string())))?;

            match write_res {
                Ok(Some((new_size, new_mtime))) => {
                    outcome.file_written = true;
                    disk_written_at = Some(now);
                    let _ = self
                        .db
                        .update_track_file_stat(&track.id, new_size, new_mtime)
                        .await;
                    info!(
                        path = %track.file_path,
                        "wrote strictly richer enriched metadata/lyrics to local file on disk (opt-in enabled)"
                    );
                }
                Ok(None) => {
                    debug!(
                        path = %track.file_path,
                        "on-disk file tags already as rich or richer; no disk write needed"
                    );
                }
                Err(e) => {
                    warn!(
                        path = %track.file_path,
                        error = %e,
                        "failed to write enriched metadata tags to disk (server DB enrichment preserved)"
                    );
                }
            }
        }

        // Persist track-level enrichment & per-provider cache state in SQLite
        let tr_rec = TrackEnrichmentRecord {
            track_id: track.id.clone(),
            lyrics_text,
            lyrics_synced,
            lyrics_source,
            lrclib_status,
            musicbrainz_status,
            musicbrainz_recording_id: mb_rec_id,
            musicbrainz_release_id: mb_rel_id,
            musicbrainz_artist_id: mb_art_id,
            isrc,
            enriched_composer,
            enriched_genre,
            enriched_year,
            enriched_release_date,
            enriched_label,
            enriched_catalog_number: enriched_catalog,
            enriched_at: now,
            disk_written_at,
        };
        self.db.upsert_track_enrichment(&tr_rec).await?;

        Ok(outcome)
    }

    // -------------------------------------------------------------------------
    // LRCLIB Open Lyrics Client (https://lrclib.net)
    // -------------------------------------------------------------------------

    async fn fetch_lrclib_lyrics(&self, base_url: &str, track: &Track) -> LrcFetchResult {
        let Some(artist) = track.artist_name.as_deref().map(str::trim) else {
            return LrcFetchResult::NotFound;
        };
        let title = track.title.trim();
        if artist.is_empty() || title.is_empty() || artist.eq_ignore_ascii_case("Unknown Artist") {
            return LrcFetchResult::NotFound;
        }

        let base = base_url.trim_end_matches('/');
        let duration_secs = (track.duration_ms as f64 / 1000.0).round() as u64;
        let dur_str = duration_secs.to_string();
        let album_clean = track
            .album_title
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case("Unknown Album"));

        // LRCLIB /api/get requires duration in 1..=3600 (otherwise returns 400).
        let mut params: Vec<(&str, &str)> = vec![("artist_name", artist), ("track_name", title)];
        if let Some(al) = album_clean {
            params.push(("album_name", al));
        }
        if (1..=3600).contains(&duration_secs) {
            params.push(("duration", &dur_str));
        }

        match self
            .lrclib_throttle
            .get_json_with_backoff(&self.http, base, &format!("{base}/api/get"), &params, true)
            .await
        {
            FetchOutcome::Ok(resp) => match crate::read_json_bounded::<LrcLibRecord>(
                resp,
                crate::MAX_PROVIDER_JSON_BYTES,
            )
            .await
            {
                Ok(record) => {
                    if let Some((raw, synced)) = extract_best_lrclib_lyrics(&record) {
                        return LrcFetchResult::Found(raw, synced);
                    }
                }
                Err(e) => {
                    warn!(
                        artist = %artist,
                        title = %title,
                        error = %e,
                        "failed to parse LRCLIB /api/get JSON response; falling back to /api/search"
                    );
                }
            },
            FetchOutcome::RateLimited => return LrcFetchResult::RateLimited,
            FetchOutcome::Unavailable => return LrcFetchResult::Unavailable,
            FetchOutcome::NotFound | FetchOutcome::BadRequest => {}
        }

        match self
            .search_lrclib(
                base,
                &[("track_name", title), ("artist_name", artist)],
                artist,
                title,
                album_clean,
                duration_secs,
                false,
            )
            .await
        {
            LrcFetchResult::NotFound => {}
            other => return other,
        }

        let clean_title = clean_track_title_for_lyrics(title);
        let clean_artist = clean_artist_for_lyrics(artist);
        if !clean_title.is_empty()
            && !clean_artist.is_empty()
            && (clean_title != title || clean_artist != artist)
        {
            match self
                .search_lrclib(
                    base,
                    &[
                        ("track_name", clean_title.as_str()),
                        ("artist_name", clean_artist.as_str()),
                    ],
                    &clean_artist,
                    &clean_title,
                    album_clean,
                    duration_secs,
                    true,
                )
                .await
            {
                LrcFetchResult::NotFound => {}
                other => return other,
            }
        }

        let match_artist = if clean_artist.is_empty() {
            artist
        } else {
            clean_artist.as_str()
        };
        let match_title = if clean_title.is_empty() {
            title
        } else {
            clean_title.as_str()
        };
        let q = format!("{match_artist} {match_title}");
        self.search_lrclib(
            base,
            &[("q", q.as_str())],
            match_artist,
            match_title,
            album_clean,
            duration_secs,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn search_lrclib(
        &self,
        base: &str,
        query: &[(&str, &str)],
        artist: &str,
        title: &str,
        album_clean: Option<&str>,
        duration_secs: u64,
        strict_match: bool,
    ) -> LrcFetchResult {
        match self
            .lrclib_throttle
            .get_json_with_backoff(&self.http, base, &format!("{base}/api/search"), query, true)
            .await
        {
            FetchOutcome::Ok(resp) => match crate::read_json_bounded::<Vec<LrcLibRecord>>(
                resp,
                crate::MAX_PROVIDER_JSON_BYTES,
            )
            .await
            {
                Ok(records) => {
                    if let Some((raw, synced)) = pick_best_lrclib_match(
                        &records,
                        artist,
                        title,
                        album_clean,
                        duration_secs,
                        strict_match,
                    ) {
                        return LrcFetchResult::Found(raw, synced);
                    }
                    LrcFetchResult::NotFound
                }
                Err(e) => {
                    warn!(
                        artist = %artist,
                        title = %title,
                        error = %e,
                        "failed to parse LRCLIB /api/search JSON response"
                    );
                    LrcFetchResult::NotFound
                }
            },
            FetchOutcome::NotFound | FetchOutcome::BadRequest => LrcFetchResult::NotFound,
            FetchOutcome::RateLimited => LrcFetchResult::RateLimited,
            FetchOutcome::Unavailable => LrcFetchResult::Unavailable,
        }
    }

    // -------------------------------------------------------------------------
    // MusicBrainz WS/2 Client (https://musicbrainz.org)
    // -------------------------------------------------------------------------

    async fn fetch_musicbrainz_metadata(
        &self,
        base_url: &str,
        track: &Track,
        cached_album: Option<&AlbumEnrichmentRecord>,
    ) -> MbFetchResult {
        let Some(artist) = track.artist_name.as_deref().map(str::trim) else {
            return MbFetchResult::NotFound;
        };
        let title = track.title.trim();
        if artist.is_empty() || title.is_empty() || artist.eq_ignore_ascii_case("Unknown Artist") {
            return MbFetchResult::NotFound;
        }

        let base = base_url.trim_end_matches('/');
        let mut query = format!(
            "recording:\"{}\" AND artist:\"{}\"",
            escape_lucene(title),
            escape_lucene(artist)
        );
        if let Some(ref album) = track.album_title
            && !album.trim().is_empty()
            && !album.eq_ignore_ascii_case("Unknown Album")
        {
            query.push_str(&format!(" AND release:\"{}\"", escape_lucene(album.trim())));
        }

        let search_resp = match self
            .mb_throttle
            .get_json_with_backoff(
                &self.http,
                base,
                &format!("{base}/ws/2/recording"),
                &[("query", query.as_str()), ("fmt", "json"), ("limit", "5")],
                true,
            )
            .await
        {
            FetchOutcome::Ok(r) => r,
            FetchOutcome::NotFound | FetchOutcome::BadRequest => return MbFetchResult::NotFound,
            FetchOutcome::RateLimited => return MbFetchResult::RateLimited,
            FetchOutcome::Unavailable => return MbFetchResult::Unavailable,
        };

        let Ok(parsed) = crate::read_json_bounded::<MbRecordingSearchResponse>(
            search_resp,
            crate::MAX_PROVIDER_JSON_BYTES,
        )
        .await
        else {
            return MbFetchResult::Unavailable;
        };
        let Some(best_rec) = parsed
            .recordings
            .into_iter()
            .find(|r| r.score.unwrap_or(100) >= 70)
        else {
            return MbFetchResult::NotFound;
        };

        let mut data = MusicBrainzData {
            recording_id: non_empty(Some(best_rec.id)),
            isrc: best_rec
                .isrcs
                .as_ref()
                .and_then(|v| v.first())
                .cloned()
                .filter(|s| !s.trim().is_empty()),
            ..Default::default()
        };

        if let Some(ref ac) = best_rec.artist_credit
            && let Some(first) = ac.first()
        {
            data.artist_id = non_empty(Some(first.artist.id.clone()));
        }

        if let Some(ref tags) = best_rec.tags {
            data.genre = pick_top_mb_tag(tags);
        }

        let chosen_release = best_rec.releases.as_ref().and_then(|rels| {
            if let Some(ref al) = track.album_title {
                let target = al.trim().to_ascii_lowercase();
                rels.iter()
                    .find(|r| r.title.trim().to_ascii_lowercase() == target)
                    .or_else(|| rels.first())
            } else {
                rels.first()
            }
        });

        if let Some(rel) = chosen_release {
            data.release_id = non_empty(Some(rel.id.clone()));
            data.release_date = non_empty(rel.date.clone());
            data.country = non_empty(rel.country.clone());
            if let Some(ref rg) = rel.release_group {
                data.release_group_id = non_empty(Some(rg.id.clone()));
            }
        }
        if data.release_date.is_none() {
            data.release_date = non_empty(best_rec.first_release_date.clone());
        }
        if let Some(ref d) = data.release_date {
            data.year = parse_year_prefix(d);
        }

        // Release detail lookup — strictly DEDUPLICATED via `album_enrichment` cache
        // Tracks 2..N on the same album reuse the cached SQLite album dossier with zero network calls.
        if let Some(cae) = cached_album {
            data.album_cache_hit = true;
            data.release_id = cae.musicbrainz_release_id.clone().or(data.release_id);
            data.release_group_id = cae
                .musicbrainz_release_group_id
                .clone()
                .or(data.release_group_id);
            data.label = cae.record_label.clone();
            data.catalog_number = cae.catalog_number.clone();
            data.album_notes = cae.album_notes.clone();
            data.country = cae.country.clone().or(data.country);
            if let Some(ref rd) = cae.release_date
                && is_richer_date(data.release_date.as_deref(), rd)
            {
                data.year = parse_year_prefix(rd).or(data.year);
                data.release_date = Some(rd.clone());
            }
            if data.genre.is_none() {
                data.genre = cae.genre.clone();
            }
        } else if let Some(ref rel_id) = data.release_id {
            match self
                .mb_throttle
                .get_json_with_backoff(
                    &self.http,
                    base,
                    &format!("{base}/ws/2/release/{rel_id}"),
                    &[
                        ("inc", "labels+release-groups+artist-credits+tags+annotation"),
                        ("fmt", "json"),
                    ],
                    true,
                )
                .await
            {
                FetchOutcome::Ok(resp) => {
                    if let Ok(rel_detail) = crate::read_json_bounded::<MbReleaseDetail>(
                        resp,
                        crate::MAX_PROVIDER_JSON_BYTES,
                    )
                    .await
                    {
                        if let Some(rd) = non_empty(rel_detail.date)
                            && is_richer_date(data.release_date.as_deref(), &rd)
                        {
                            data.year = parse_year_prefix(&rd).or(data.year);
                            data.release_date = Some(rd);
                        }
                        if data.country.is_none() {
                            data.country = non_empty(rel_detail.country);
                        }
                        if let Some(label_info) =
                            rel_detail.label_info.as_ref().and_then(|v| v.first())
                        {
                            data.catalog_number = non_empty(label_info.catalog_number.clone());
                            if let Some(ref lbl) = label_info.label {
                                data.label = non_empty(Some(lbl.name.clone()));
                            }
                        }
                        if let Some(ref rg) = rel_detail.release_group {
                            if data.release_group_id.is_none() {
                                data.release_group_id = non_empty(Some(rg.id.clone()));
                            }
                            if data.genre.is_none()
                                && let Some(ref tags) = rg.tags
                            {
                                data.genre = pick_top_mb_tag(tags);
                            }
                            if data.album_notes.is_none() {
                                data.album_notes = non_empty(rg.annotation.clone())
                                    .or_else(|| non_empty(rg.disambiguation.clone()));
                            }
                        }
                        if data.genre.is_none()
                            && let Some(ref tags) = rel_detail.tags
                        {
                            data.genre = pick_top_mb_tag(tags);
                        }
                        if let Some(ann) = non_empty(rel_detail.annotation) {
                            data.album_notes = Some(ann);
                        }
                    }
                }
                FetchOutcome::RateLimited
                | FetchOutcome::NotFound
                | FetchOutcome::BadRequest
                | FetchOutcome::Unavailable => {
                    // Keep partial recording metadata.
                }
            }
        }

        // Composer / work credit lookup on recording (skips cleanly if MB just entered cooldown)
        if let Some(ref rec_id) = data.recording_id
            && self.mb_throttle.cooldown_remaining_secs().await.is_none()
            && let FetchOutcome::Ok(resp) = self
                .mb_throttle
                .get_json_with_backoff(
                    &self.http,
                    base,
                    &format!("{base}/ws/2/recording/{rec_id}"),
                    &[("inc", "artist-rels+work-rels+tags"), ("fmt", "json")],
                    true,
                )
                .await
            && let Ok(rec_detail) = crate::read_json_bounded::<MbRecordingDetail>(
                resp,
                crate::MAX_PROVIDER_JSON_BYTES,
            )
            .await
        {
            if data.genre.is_none()
                && let Some(ref tags) = rec_detail.tags
            {
                data.genre = pick_top_mb_tag(tags);
            }
            if let Some(rels) = rec_detail.relations {
                for r in rels {
                    if r.rel_type.eq_ignore_ascii_case("composer")
                        && let Some(ar) = r.artist
                    {
                        data.composer = non_empty(Some(ar.name));
                        break;
                    }
                }
            }
        }

        // Artist dossier lookup — strictly DEDUPLICATED via `artist_enrichment` cache
        let cached_artist = if let Some(ref aid) = track.artist_id {
            self.db.get_artist_enrichment(aid).await.ok().flatten()
        } else {
            None
        };

        if cached_artist.is_some() {
            data.artist_cache_hit = true;
        } else if let Some(ref mb_aid) = data.artist_id
            && self.mb_throttle.cooldown_remaining_secs().await.is_none()
            && let FetchOutcome::Ok(resp) = self
                .mb_throttle
                .get_json_with_backoff(
                    &self.http,
                    base,
                    &format!("{base}/ws/2/artist/{mb_aid}"),
                    &[("inc", "tags+annotation"), ("fmt", "json")],
                    true,
                )
                .await
            && let Ok(ar_detail) = crate::read_json_bounded::<MbArtistDetail>(
                resp,
                crate::MAX_PROVIDER_JSON_BYTES,
            )
            .await
        {
            data.artist_type = non_empty(ar_detail.artist_type);
            data.artist_disambiguation = non_empty(ar_detail.disambiguation);
            data.artist_area = ar_detail
                .begin_area
                .as_ref()
                .map(|a| a.name.clone())
                .or_else(|| ar_detail.area.as_ref().map(|a| a.name.clone()))
                .filter(|s| !s.trim().is_empty());
            if let Some(ref ls) = ar_detail.life_span {
                data.artist_life_span = format_life_span(ls);
            }
            if let Some(ref tags) = ar_detail.tags {
                let mut sorted: Vec<_> = tags.iter().collect();
                sorted.sort_by_key(|a| std::cmp::Reverse(a.count.unwrap_or(0)));
                data.artist_tags = sorted
                    .into_iter()
                    .take(6)
                    .map(|t| title_case_tag(&t.name))
                    .collect();
                if data.genre.is_none() {
                    data.genre = data.artist_tags.first().cloned();
                }
            }
            data.artist_bio = build_musicbrainz_artist_bio(
                &ar_detail.name,
                non_empty(ar_detail.annotation).as_deref(),
                data.artist_type.as_deref(),
                data.artist_area.as_deref(),
                data.artist_life_span.as_deref(),
                data.artist_disambiguation.as_deref(),
                &data.artist_tags,
            );
        }

        MbFetchResult::Found(Box::new(data))
    }
}

#[derive(Default)]
struct SingleEnrichOutcome {
    lyrics_fetched: bool,
    musicbrainz_matched: bool,
    db_enriched: bool,
    file_written: bool,
    cache_hits: usize,
    lrclib_rate_limited: bool,
    mb_rate_limited: bool,
    provider_unavailable: bool,
}

// -----------------------------------------------------------------------------
// Strict Richness Rules & Opt-In On-Disk Tag Writer
// -----------------------------------------------------------------------------

/// Returns `true` only if candidate lyrics are strictly richer than what the file already holds:
/// - File has no lyrics at all, OR
/// - File only has unsynchronized lyrics and the candidate provides time-synchronized LRC lyrics.
pub fn is_richer_lyrics(
    existing: Option<&str>,
    candidate: &str,
    candidate_synced: bool,
) -> bool {
    let cand = candidate.trim();
    if cand.is_empty() {
        return false;
    }
    match existing.map(str::trim) {
        None | Some("") => true,
        Some(ex) => {
            let (existing_synced, existing_lines) = parse_lrc_text(ex);
            if existing_synced {
                false
            } else {
                candidate_synced || (existing_lines.is_empty() && !cand.is_empty())
            }
        }
    }
}

/// Returns `true` if `candidate` date is present and strictly more detailed than `existing`
/// (e.g. `1959-08-17` vs `1959` or missing).
pub fn is_richer_date(existing: Option<&str>, candidate: &str) -> bool {
    let cand = candidate.trim();
    if cand.is_empty() {
        return false;
    }
    match existing.map(str::trim) {
        None | Some("") => true,
        Some(ex) => cand.len() > ex.len() && cand.starts_with(ex),
    }
}

/// Returns `true` only when `existing` is missing/empty and `candidate` is non-empty,
/// ensuring user-curated on-disk tags are never clobbered.
pub fn is_richer_text(existing: Option<&str>, candidate: &str) -> bool {
    !candidate.trim().is_empty() && existing.is_none_or(|s| s.trim().is_empty())
}

/// Write strictly richer lyrics & MusicBrainz metadata tags into a local audio file on disk
/// using `lofty` without altering any audio samples.
///
/// Returns `Ok(Some((new_size_bytes, new_mtime_secs)))` if tags were updated and saved,
/// or `Ok(None)` if the on-disk file was already as rich or richer (no write performed).
fn enrich_audio_file_on_disk_if_richer(
    path: &Path,
    cand: &OnDiskEnrichmentCandidate,
) -> Result<Option<(u64, i64)>> {
    if !path.exists() {
        return Ok(None);
    }

    let mut tagged_file = Probe::open(path)
        .map_err(|e| ResonanceError::Decode(format!("failed opening file for tag read: {e}")))?
        .read()
        .map_err(|e| ResonanceError::Decode(format!("failed reading audio tags: {e}")))?;

    let primary_type = tagged_file.primary_tag_type();
    let tag_exists = tagged_file.tag(primary_type).is_some() || tagged_file.first_tag().is_some();

    let (
        ex_lyrics,
        ex_genre,
        ex_composer,
        ex_date,
        ex_year,
        ex_label,
        ex_catalog,
        ex_comment,
        ex_mb_rec,
        ex_mb_rel,
        ex_mb_rg,
        ex_mb_art,
        ex_isrc,
    ) = if let Some(t) = tagged_file.primary_tag().or_else(|| tagged_file.first_tag()) {
        (
            t.get_string(&ItemKey::Lyrics).map(str::to_string),
            t.get_string(&ItemKey::Genre).map(str::to_string),
            t.get_string(&ItemKey::Composer).map(str::to_string),
            t.get_string(&ItemKey::RecordingDate).map(str::to_string),
            t.get_string(&ItemKey::Year).map(str::to_string),
            t.get_string(&ItemKey::Label).map(str::to_string),
            t.get_string(&ItemKey::CatalogNumber).map(str::to_string),
            t.get_string(&ItemKey::Comment).map(str::to_string),
            t.get_string(&ItemKey::MusicBrainzRecordingId)
                .map(str::to_string),
            t.get_string(&ItemKey::MusicBrainzReleaseId)
                .map(str::to_string),
            t.get_string(&ItemKey::MusicBrainzReleaseGroupId)
                .map(str::to_string),
            t.get_string(&ItemKey::MusicBrainzArtistId)
                .map(str::to_string),
            t.get_string(&ItemKey::Isrc).map(str::to_string),
        )
    } else {
        (
            None, None, None, None, None, None, None, None, None, None, None, None, None,
        )
    };

    let mut updates: Vec<(ItemKey, String)> = Vec::new();

    if let Some(ref lyr) = cand.lyrics_text
        && is_richer_lyrics(ex_lyrics.as_deref(), lyr, cand.lyrics_synced)
    {
        updates.push((ItemKey::Lyrics, lyr.clone()));
    }
    if let Some(ref g) = cand.genre
        && is_richer_text(ex_genre.as_deref(), g)
    {
        updates.push((ItemKey::Genre, g.clone()));
    }
    if let Some(ref c) = cand.composer
        && is_richer_text(ex_composer.as_deref(), c)
    {
        updates.push((ItemKey::Composer, c.clone()));
    }
    let existing_date = ex_date.as_deref().or(ex_year.as_deref());
    if let Some(ref rd) = cand.release_date
        && is_richer_date(existing_date, rd)
    {
        updates.push((ItemKey::RecordingDate, rd.clone()));
        if ex_year.as_deref().is_none_or(|s| s.trim().is_empty())
            && let Some(y) = cand.year.or_else(|| parse_year_prefix(rd))
        {
            updates.push((ItemKey::Year, y.to_string()));
        }
    } else if let Some(y) = cand.year
        && existing_date.is_none_or(|s| s.trim().is_empty())
    {
        updates.push((ItemKey::Year, y.to_string()));
    }
    if let Some(ref lbl) = cand.label
        && is_richer_text(ex_label.as_deref(), lbl)
    {
        updates.push((ItemKey::Label, lbl.clone()));
    }
    if let Some(ref cat) = cand.catalog_number
        && is_richer_text(ex_catalog.as_deref(), cat)
    {
        updates.push((ItemKey::CatalogNumber, cat.clone()));
    }
    if let Some(ref notes) = cand.album_notes
        && is_richer_text(ex_comment.as_deref(), notes)
    {
        updates.push((ItemKey::Comment, notes.clone()));
    }
    if let Some(ref id) = cand.mb_recording_id
        && is_richer_text(ex_mb_rec.as_deref(), id)
    {
        updates.push((ItemKey::MusicBrainzRecordingId, id.clone()));
    }
    if let Some(ref id) = cand.mb_release_id
        && is_richer_text(ex_mb_rel.as_deref(), id)
    {
        updates.push((ItemKey::MusicBrainzReleaseId, id.clone()));
    }
    if let Some(ref id) = cand.mb_release_group_id
        && is_richer_text(ex_mb_rg.as_deref(), id)
    {
        updates.push((ItemKey::MusicBrainzReleaseGroupId, id.clone()));
    }
    if let Some(ref id) = cand.mb_artist_id
        && is_richer_text(ex_mb_art.as_deref(), id)
    {
        updates.push((ItemKey::MusicBrainzArtistId, id.clone()));
    }
    if let Some(ref isrc) = cand.isrc
        && is_richer_text(ex_isrc.as_deref(), isrc)
    {
        updates.push((ItemKey::Isrc, isrc.clone()));
    }

    if updates.is_empty() {
        return Ok(None);
    }

    if !tag_exists {
        tagged_file.insert_tag(Tag::new(primary_type));
    }

    let tag = if tagged_file.primary_tag().is_some() {
        tagged_file.primary_tag_mut()
    } else {
        tagged_file.first_tag_mut()
    }
    .ok_or_else(|| ResonanceError::Decode("unable to acquire writable tag container".into()))?;

    let is_id3v2 = tag.tag_type() == TagType::Id3v2;
    let mut any_inserted = false;
    for (key, val) in updates {
        if is_id3v2 && key == ItemKey::MusicBrainzRecordingId && val.is_ascii() {
            // In lofty 0.22, ID3v2 maps MusicBrainzRecordingId to a standard Picard UFID frame
            // (`http://musicbrainz.org`) during `Id3v2Tag::from(Tag)` conversion.
            tag.insert_unchecked(TagItem::new(key, ItemValue::Text(val)));
            any_inserted = true;
        } else if tag.insert_text(key, val) {
            any_inserted = true;
        }
    }

    if !any_inserted {
        return Ok(None);
    }

    if is_id3v2 {
        let id3v2: Id3v2Tag = tag.clone().into();
        id3v2
            .save_to_path(path, WriteOptions::default())
            .map_err(|e| {
                ResonanceError::Io(std::io::Error::other(format!("tag write failed: {e}")))
            })?;
    } else {
        tagged_file
            .save_to_path(path, WriteOptions::default())
            .map_err(|e| {
                ResonanceError::Io(std::io::Error::other(format!("tag write failed: {e}")))
            })?;
    }

    let meta = std::fs::metadata(path)?;
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    Ok(Some((size, mtime)))
}

// -----------------------------------------------------------------------------
// API Wire Models & Helpers
// -----------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrcLibRecord {
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: Option<bool>,
}

impl LrcLibRecord {
    fn resolved_track_name(&self) -> Option<&str> {
        self.track_name
            .as_deref()
            .or(self.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn is_instrumental(&self) -> bool {
        self.instrumental.unwrap_or(false)
    }
}

fn extract_best_lrclib_lyrics(rec: &LrcLibRecord) -> Option<(String, bool)> {
    if let Some(ref synced) = rec.synced_lyrics {
        let trimmed = synced.trim();
        if !trimmed.is_empty() {
            let (is_synced, lines) = parse_lrc_text(trimmed);
            if !lines.is_empty() {
                return Some((trimmed.to_string(), is_synced));
            }
        }
    }
    if !rec.is_instrumental()
        && let Some(ref plain) = rec.plain_lyrics
    {
        let trimmed = plain.trim();
        if !trimmed.is_empty() {
            return Some((trimmed.to_string(), false));
        }
    }
    None
}

fn extract_plain_lrclib_lyrics(rec: &LrcLibRecord) -> Option<String> {
    if rec.is_instrumental() {
        return None;
    }
    if let Some(ref plain) = rec.plain_lyrics {
        let trimmed = plain.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(ref synced) = rec.synced_lyrics {
        let trimmed = synced.trim();
        if !trimmed.is_empty() {
            let (_, lines) = parse_lrc_text(trimmed);
            let joined = lines
                .into_iter()
                .map(|l| l.text.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !joined.is_empty() {
                return Some(joined);
            }
        }
    }
    None
}

fn is_noise_edition_phrase(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.len() == 4
        && lower.chars().all(|c| c.is_ascii_digit())
        && (1900..=2100).contains(&lower.parse::<u32>().unwrap_or(0))
    {
        return true;
    }
    const NOISE_KEYWORDS: &[&str] = &[
        "remaster",
        "deluxe",
        "explicit",
        "clean",
        "album version",
        "single version",
        "radio edit",
        "bonus",
        "mono",
        "stereo",
        "original",
        "anniversary",
        "expanded",
        "edition",
        "version",
        "feat.",
        "feat ",
        "ft.",
        "ft ",
        "featuring",
        "with ",
        "official",
        "audio",
        "24-bit",
        "lossless",
        "flac",
        "edit",
    ];
    NOISE_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn strip_leading_track_number(title: &str) -> &str {
    let trimmed = title.trim();
    let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 || digit_len > 3 || digit_len == trimmed.len() {
        return trimmed;
    }
    let rest = &trimmed[digit_len..];
    let after_sep = if let Some(r) = rest.strip_prefix('.') {
        r
    } else if let Some(r) = rest.strip_prefix(')') {
        r
    } else if let Some(r) = rest.strip_prefix(" - ") {
        r
    } else if let Some(r) = rest.strip_prefix(" – ") {
        r
    } else if let Some(r) = rest.strip_prefix('-') {
        r
    } else {
        return trimmed;
    };
    let candidate = after_sep.trim_start_matches([' ', '-', '–']).trim();
    if candidate.is_empty() {
        trimmed
    } else {
        candidate
    }
}

fn clean_track_title_for_lyrics(title: &str) -> String {
    let mut s = strip_leading_track_number(title).to_string();

    loop {
        let next = {
            let trimmed = s.trim_end();
            let mut stripped: Option<String> = None;

            for (open, close) in [('(', ')'), ('[', ']')] {
                if trimmed.ends_with(close)
                    && let Some(open_idx) = trimmed.rfind(open)
                    && open_idx > 0
                {
                    let inner = &trimmed[open_idx + 1..trimmed.len() - 1];
                    let before = trimmed[..open_idx].trim_end();
                    if !before.is_empty() && is_noise_edition_phrase(inner) {
                        stripped = Some(before.to_string());
                        break;
                    }
                }
            }

            if stripped.is_none() {
                for sep in [" - ", " – ", " — "] {
                    if let Some(idx) = trimmed.rfind(sep)
                        && idx > 0
                    {
                        let before = trimmed[..idx].trim_end();
                        let after = trimmed[idx + sep.len()..].trim();
                        if !before.is_empty() && is_noise_edition_phrase(after) {
                            stripped = Some(before.to_string());
                            break;
                        }
                    }
                }
            }
            stripped
        };

        if let Some(updated) = next {
            s = updated;
        } else {
            break;
        }
    }

    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_artist_for_lyrics(artist: &str) -> String {
    let trimmed = artist.trim();
    let lower = trimmed.to_ascii_lowercase();
    for marker in [
        " (feat.",
        " (ft.",
        " (featuring ",
        " [feat.",
        " [ft.",
        " feat.",
        " feat ",
        " ft.",
        " ft ",
        " featuring ",
    ] {
        if let Some(idx) = lower.find(marker)
            && idx > 0
        {
            let candidate = trimmed[..idx].trim();
            if !candidate.is_empty() {
                return candidate.split_whitespace().collect::<Vec<_>>().join(" ");
            }
        }
    }
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_for_match(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalized_text_matches(candidate: &str, expected: &str) -> bool {
    let c = normalize_for_match(candidate);
    let e = normalize_for_match(expected);
    if c.is_empty() || e.is_empty() {
        return false;
    }
    if c == e {
        return true;
    }
    let c_words: Vec<&str> = c.split_whitespace().collect();
    let e_words: Vec<&str> = e.split_whitespace().collect();
    let (shorter, longer) = if c_words.len() <= e_words.len() {
        (&c_words, &e_words)
    } else {
        (&e_words, &c_words)
    };
    let overlap = shorter.iter().filter(|w| longer.contains(w)).count();
    overlap == shorter.len() && (overlap * 100 / longer.len()) >= 50
}

fn record_matches_track(rec: &LrcLibRecord, artist: &str, title: &str) -> bool {
    let artist_ok = match rec.artist_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(rec_artist) => {
            normalized_text_matches(rec_artist, artist)
                || normalized_text_matches(
                    &clean_artist_for_lyrics(rec_artist),
                    &clean_artist_for_lyrics(artist),
                )
        }
        None => true,
    };
    let title_ok = match rec.resolved_track_name() {
        Some(rec_title) => {
            normalized_text_matches(rec_title, title)
                || normalized_text_matches(
                    &clean_track_title_for_lyrics(rec_title),
                    &clean_track_title_for_lyrics(title),
                )
        }
        None => true,
    };
    artist_ok && title_ok
}

fn pick_best_lrclib_match(
    records: &[LrcLibRecord],
    artist: &str,
    title: &str,
    album_clean: Option<&str>,
    duration_secs: u64,
    strict_match: bool,
) -> Option<(String, bool)> {
    let mut best: Option<(i64, String, bool)> = None;
    let album_norm = album_clean.map(normalize_for_match);

    for rec in records {
        if rec.is_instrumental() {
            continue;
        }
        let has_metadata = rec.artist_name.is_some() || rec.resolved_track_name().is_some();
        if (strict_match || has_metadata) && !record_matches_track(rec, artist, title) {
            continue;
        }

        let dur_diff = match (duration_secs > 0, rec.duration) {
            (true, Some(d)) if d > 0.0 => Some((d.round() as i64 - duration_secs as i64).abs()),
            _ => None,
        };
        let album_bonus = match (&album_norm, rec.album_name.as_deref()) {
            (Some(want), Some(got)) if !want.is_empty() && normalized_text_matches(got, want) => {
                150
            }
            _ => 0,
        };

        let close_duration = dur_diff.is_none_or(|d| d <= 15);
        let candidate = if close_duration {
            extract_best_lrclib_lyrics(rec).map(|(raw, synced)| {
                let d = dur_diff.unwrap_or(0);
                let score = if synced {
                    10_000 + album_bonus - d * 50
                } else {
                    2_000 + album_bonus - d * 20
                };
                (score, raw, synced)
            })
        } else {
            // Duration differs by > 15s (e.g., radio edit vs album cut or inaccurate file duration):
            // fall back to unsynced plain lyrics so timestamps never drift while still showing lyrics.
            extract_plain_lrclib_lyrics(rec).map(|plain| {
                let penalty = dur_diff.unwrap_or(0).min(400);
                (500 + album_bonus - penalty, plain, false)
            })
        };

        if let Some((score, raw, synced)) = candidate
            && best.as_ref().is_none_or(|(b_score, _, _)| score > *b_score)
        {
            best = Some((score, raw, synced));
        }
    }

    best.map(|(_, raw, synced)| (raw, synced))
}

#[derive(Debug, Deserialize)]
struct MbRecordingSearchResponse {
    #[serde(default)]
    recordings: Vec<MbRecordingItem>,
}

#[derive(Debug, Deserialize)]
struct MbRecordingItem {
    id: String,
    score: Option<u32>,
    #[serde(rename = "first-release-date")]
    first_release_date: Option<String>,
    #[serde(rename = "artist-credit")]
    artist_credit: Option<Vec<MbArtistCredit>>,
    releases: Option<Vec<MbReleaseSummary>>,
    isrcs: Option<Vec<String>>,
    tags: Option<Vec<MbTag>>,
}

#[derive(Debug, Deserialize)]
struct MbArtistCredit {
    artist: MbArtistStub,
}

#[derive(Debug, Deserialize)]
struct MbArtistStub {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct MbReleaseSummary {
    id: String,
    title: String,
    date: Option<String>,
    country: Option<String>,
    #[serde(rename = "release-group")]
    release_group: Option<MbReleaseGroupSummary>,
}

#[derive(Debug, Deserialize)]
struct MbReleaseGroupSummary {
    id: String,
    annotation: Option<String>,
    disambiguation: Option<String>,
    tags: Option<Vec<MbTag>>,
}

#[derive(Debug, Deserialize)]
struct MbReleaseDetail {
    date: Option<String>,
    country: Option<String>,
    annotation: Option<String>,
    #[serde(rename = "label-info")]
    label_info: Option<Vec<MbLabelInfo>>,
    #[serde(rename = "release-group")]
    release_group: Option<MbReleaseGroupSummary>,
    tags: Option<Vec<MbTag>>,
}

#[derive(Debug, Deserialize)]
struct MbLabelInfo {
    #[serde(rename = "catalog-number")]
    catalog_number: Option<String>,
    label: Option<MbLabel>,
}

#[derive(Debug, Deserialize)]
struct MbLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct MbRecordingDetail {
    tags: Option<Vec<MbTag>>,
    relations: Option<Vec<MbRelation>>,
}

#[derive(Debug, Deserialize)]
struct MbRelation {
    #[serde(rename = "type")]
    rel_type: String,
    artist: Option<MbArtistStub>,
}

#[derive(Debug, Deserialize)]
struct MbArtistDetail {
    name: String,
    #[serde(rename = "type")]
    artist_type: Option<String>,
    disambiguation: Option<String>,
    annotation: Option<String>,
    area: Option<MbArea>,
    #[serde(rename = "begin-area")]
    begin_area: Option<MbArea>,
    #[serde(rename = "life-span")]
    life_span: Option<MbLifeSpan>,
    tags: Option<Vec<MbTag>>,
}

#[derive(Debug, Deserialize)]
struct MbArea {
    name: String,
}

#[derive(Debug, Deserialize)]
struct MbLifeSpan {
    begin: Option<String>,
    end: Option<String>,
    #[serde(default)]
    ended: bool,
}

#[derive(Debug, Deserialize)]
struct MbTag {
    name: String,
    count: Option<i64>,
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn escape_lucene(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(
            ch,
            '+' | '-' | '&' | '|' | '!' | '(' | ')' | '{' | '}' | '[' | ']' | '^' | '"' | '~' | '*' | '?' | ':' | '\\' | '/'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn parse_year_prefix(date_str: &str) -> Option<i32> {
    date_str.trim().get(0..4)?.parse::<i32>().ok()
}

fn pick_top_mb_tag(tags: &[MbTag]) -> Option<String> {
    tags.iter()
        .filter(|t| !t.name.trim().is_empty())
        .max_by_key(|t| t.count.unwrap_or(0))
        .map(|t| title_case_tag(&t.name))
}

fn title_case_tag(tag: &str) -> String {
    tag.split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_life_span(ls: &MbLifeSpan) -> Option<String> {
    let begin = ls.begin.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let end = ls.end.as_deref().map(str::trim).filter(|s| !s.is_empty());
    match (begin, end, ls.ended) {
        (Some(b), Some(e), _) => Some(format!("{b} – {e}")),
        (Some(b), None, false) => Some(format!("{b} – present")),
        (Some(b), None, true) => Some(b.to_string()),
        _ => None,
    }
}

fn build_musicbrainz_artist_bio(
    name: &str,
    annotation: Option<&str>,
    artist_type: Option<&str>,
    area: Option<&str>,
    life_span: Option<&str>,
    disambiguation: Option<&str>,
    tags: &[String],
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut header = String::new();
    if let Some(ty) = artist_type {
        header.push_str(&format!("{name} ({ty})"));
    } else {
        header.push_str(name);
    }
    if let Some(a) = area {
        header.push_str(&format!(" from {a}"));
    }
    if let Some(ls) = life_span {
        header.push_str(&format!(", active {ls}"));
    }
    if let Some(dis) = disambiguation {
        header.push_str(&format!(" — {dis}"));
    }
    if !header.is_empty() && header != name {
        parts.push(format!("{header}."));
    }
    if let Some(ann) = annotation {
        parts.push(ann.to_string());
    }
    if !tags.is_empty() {
        parts.push(format!("Styles: {}.", tags.join(", ")));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::file::TaggedFileExt;

    fn write_minimal_wav(path: &Path) -> Vec<u8> {
        let sample_rate = 44_100u32;
        let channels = 2u16;
        let bits = 16u16;
        let frames = 256usize;
        let data_bytes = (frames * channels as usize * (bits as usize / 8)) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        let byte_rate = sample_rate * channels as u32 * (bits as u32 / 8);
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&(channels * (bits / 8)).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let s = ((i as f32 * 0.1).sin() * 12_000.0) as i16;
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, &out).unwrap();
        out
    }

    #[test]
    fn test_richness_rules_never_downgrade_existing_tags() {
        assert!(is_richer_lyrics(None, "[00:01.00]Hello", true));
        assert!(is_richer_lyrics(
            Some("Plain unsynced text"),
            "[00:01.00]Synced",
            true
        ));
        assert!(!is_richer_lyrics(
            Some("Plain unsynced text"),
            "Other plain text",
            false
        ));
        assert!(!is_richer_lyrics(
            Some("[00:01.00]Already synced"),
            "[00:01.00]Replacement",
            true
        ));

        assert!(is_richer_date(None, "1959-08-17"));
        assert!(is_richer_date(Some("1959"), "1959-08-17"));
        assert!(!is_richer_date(Some("1959-08-17"), "1959"));
        assert!(!is_richer_date(Some("1960"), "1959-08-17"));

        assert!(is_richer_text(None, "Blue Note Records"));
        assert!(is_richer_text(Some("   "), "Blue Note Records"));
        assert!(!is_richer_text(Some("Columbia"), "Blue Note Records"));
    }

    #[test]
    fn test_opt_in_disk_tag_writer_enriches_richer_tags_and_preserves_curated_tags() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("track.wav");
        let original_wav = write_minimal_wav(&wav);
        let original_pcm = original_wav[44..].to_vec();

        let cand = OnDiskEnrichmentCandidate {
            lyrics_text: Some("[00:01.00]Synced verse one\n[00:05.00]Synced verse two".into()),
            lyrics_synced: true,
            genre: Some("Modal Jazz".into()),
            composer: Some("Miles Davis".into()),
            release_date: Some("1959-08-17".into()),
            year: Some(1959),
            label: Some("Columbia".into()),
            catalog_number: Some("CS 8163".into()),
            album_notes: Some("Recorded at 30th Street Studio.".into()),
            mb_recording_id: Some("rec-mbid-1".into()),
            mb_release_id: Some("rel-mbid-1".into()),
            mb_release_group_id: Some("rg-mbid-1".into()),
            mb_artist_id: Some("art-mbid-1".into()),
            isrc: Some("USSM15900123".into()),
        };

        let first = enrich_audio_file_on_disk_if_richer(&wav, &cand).unwrap();
        assert!(first.is_some());

        let read_back = Probe::open(&wav).unwrap().read().unwrap();
        let tag = read_back
            .primary_tag()
            .or_else(|| read_back.first_tag())
            .unwrap();
        assert_eq!(
            tag.get_string(&ItemKey::Lyrics),
            Some("[00:01.00]Synced verse one\n[00:05.00]Synced verse two")
        );
        assert_eq!(tag.get_string(&ItemKey::Genre), Some("Modal Jazz"));
        assert_eq!(tag.get_string(&ItemKey::Composer), Some("Miles Davis"));
        assert_eq!(tag.get_string(&ItemKey::Label), Some("Columbia"));
        assert_eq!(tag.get_string(&ItemKey::CatalogNumber), Some("CS 8163"));
        assert_eq!(
            tag.get_string(&ItemKey::MusicBrainzRecordingId),
            Some("rec-mbid-1")
        );

        let updated_bytes = std::fs::read(&wav).unwrap();
        let data_pos = updated_bytes
            .windows(4)
            .position(|w| w == b"data")
            .expect("WAV data chunk must exist");
        let pcm_start = data_pos + 8;
        assert_eq!(
            &updated_bytes[pcm_start..pcm_start + original_pcm.len()],
            original_pcm.as_slice(),
            "opt-in tag writing MUST NEVER alter a single PCM audio byte!"
        );

        let weaker = OnDiskEnrichmentCandidate {
            lyrics_text: Some("Unsynced replacement".into()),
            lyrics_synced: false,
            genre: Some("Different Genre".into()),
            label: Some("Different Label".into()),
            release_date: Some("1959".into()),
            ..Default::default()
        };
        let second = enrich_audio_file_on_disk_if_richer(&wav, &weaker).unwrap();
        assert!(second.is_none());
    }

    #[test]
    fn test_lrclib_title_and_artist_cleaning_handles_editions_and_preserves_real_titles() {
        assert_eq!(clean_track_title_for_lyrics("Nightmare"), "Nightmare");
        assert_eq!(
            clean_track_title_for_lyrics("Nightmare (Explicit)"),
            "Nightmare"
        );
        assert_eq!(
            clean_track_title_for_lyrics("01 - Nightmare [Deluxe Edition]"),
            "Nightmare"
        );
        assert_eq!(
            clean_track_title_for_lyrics("01. Nightmare - 2010 Remaster"),
            "Nightmare"
        );
        // Must not mangle leading parens or numeric song titles
        assert_eq!(
            clean_track_title_for_lyrics("(Don't Fear) The Reaper"),
            "(Don't Fear) The Reaper"
        );
        assert_eq!(clean_track_title_for_lyrics("22"), "22");
        assert_eq!(clean_track_title_for_lyrics("1979"), "1979");
        assert_eq!(
            clean_artist_for_lyrics("Avenged Sevenfold feat. Guest"),
            "Avenged Sevenfold"
        );
    }

    #[test]
    fn test_lrclib_record_null_safe_and_candidate_scoring_fallbacks() {
        // Null instrumental field must deserialize cleanly instead of failing the response
        let raw = r#"{
            "trackName": "Nightmare",
            "artistName": "Avenged Sevenfold",
            "albumName": "Nightmare",
            "duration": 375.0,
            "instrumental": null,
            "syncedLyrics": "[00:20.00]Nightmare\n[00:25.00]Now your nightmare comes to life",
            "plainLyrics": "Nightmare\nNow your nightmare comes to life"
        }"#;
        let parsed: LrcLibRecord = serde_json::from_str(raw).unwrap();
        assert!(!parsed.is_instrumental());

        let wrong_song = LrcLibRecord {
            track_name: Some("Different Song".into()),
            name: None,
            artist_name: Some("Other Band".into()),
            album_name: Some("Other Album".into()),
            synced_lyrics: Some("[00:01.00]Wrong lyrics".into()),
            plain_lyrics: Some("Wrong lyrics".into()),
            duration: Some(375.0),
            instrumental: Some(false),
        };
        let radio_edit_plain = LrcLibRecord {
            track_name: Some("Nightmare".into()),
            name: None,
            artist_name: Some("Avenged Sevenfold".into()),
            album_name: Some("Nightmare (Single)".into()),
            synced_lyrics: Some("[00:10.00]Short edit".into()),
            plain_lyrics: Some("Nightmare\nPlain fallback lyrics".into()),
            duration: Some(230.0),
            instrumental: Some(false),
        };

        // Strict match rejects unrelated tracks even when duration matches
        let none = pick_best_lrclib_match(
            &[wrong_song],
            "Avenged Sevenfold",
            "Nightmare",
            Some("Nightmare"),
            375,
            true,
        );
        assert!(none.is_none());

        // Close-duration album match picks synced lyrics
        let matched_synced = pick_best_lrclib_match(
            &[parsed],
            "Avenged Sevenfold",
            "Nightmare",
            Some("Nightmare"),
            374,
            true,
        )
        .expect("should match synced lyrics");
        assert!(matched_synced.1);
        assert!(matched_synced.0.contains("Now your nightmare comes to life"));

        // Large duration mismatch (>15s) falls back to unsynced plain lyrics instead of NotFound
        let matched_plain = pick_best_lrclib_match(
            &[radio_edit_plain],
            "Avenged Sevenfold",
            "Nightmare",
            Some("Nightmare"),
            375,
            true,
        )
        .expect("should fall back to plain lyrics when duration differs");
        assert!(!matched_plain.1);
        assert!(matched_plain.0.contains("Plain fallback lyrics"));
    }
}
