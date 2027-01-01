//! Hybrid in-library music Discovery engine for Resonance.
//!
//! Combines four complementary signals to uncover forgotten favorites and hidden gems
//! already inside the user's library:
//! - **Local Listening Telemetry**: completion ratio, explicit plays, loved tracks, skip
//!   penalties, and a spaced-repetition forgetting curve over time since last play.
//! - **Metadata & Knowledge-Graph Proximity**: TF-IDF weighted MusicBrainz community tags,
//!   record labels, composers, eras/decades, areas/countries, and partial-album/artist neglect.
//! - **Local Pure-Rust Acoustic Profile**: cosine similarity over BPM, brightness, rolloff,
//!   zero-crossing rate, dynamic range, energy, and tonal warmth (on by default, toggleable off).
//! - **Opt-In ListenBrainz Labs Similarity**: MBID-keyed similar-artist graph cached in SQLite
//!   with rate-limit throttling and fallback (off by default).
//!
//! Candidate pools are re-ranked with **Maximal Marginal Relevance (MMR)** so mixes stay
//! varied across artists, albums, and textures rather than clustering on one record.

use chrono::Utc;
use reqwest::Client;
use resonance_core::{
    Album, Artist, AudioAnalysisReport, AudioAnalysisStatus, AutoplayRecommendationsRequest,
    AutoplayRecommendationsResponse, DiscoverAlbumPick, DiscoverArtistPick, DiscoverConfig,
    DiscoverFeedbackAction, DiscoverLens, DiscoverMix, DiscoverOverview, DiscoverSpotlight,
    DiscoverTelemetrySummary, DiscoverTrackPick, MAX_AUTOPLAY_BATCH_SIZE, Result, Track,
    TrackAudioFeatures, TrackListeningStats, canonical_artist_key,
};
use resonance_db::{Database, DiscoverEnrichmentSnapshot, StoredListenBrainzSimilarity};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, RwLock};
use tracing::debug;

use crate::audio_features::AudioFeatureAnalyzer;

const USER_AGENT: &str = concat!(
    "Resonance/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/MatejLach/resonance)"
);

/// ListenBrainz Labs public similar-artists algorithm identifier.
const LB_SIMILAR_ARTISTS_ALGORITHM: &str =
    "session_based_days_7500_session_300_contribution_5_threshold_10_limit_100_filter_true_skip_30";

/// Cache settled ListenBrainz artist similarity lookups for 30 days.
const LB_CACHE_TTL_SECS: i64 = 30 * 86_400;
/// Limit external ListenBrainz requests per Discover call so the UI stays snappy.
const LB_MAX_FETCHES_PER_RUN: usize = 4;

#[derive(Debug, Default)]
struct LbThrottleState {
    last_request: Option<Instant>,
    cooldown_until: Option<Instant>,
    last_notice: Option<String>,
}

const DISCOVER_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_DISCOVER_CACHE_ENTRIES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DiscoverCacheKey {
    lens: DiscoverLens,
    limit: usize,
    seed: u64,
    seed_track_id: Option<String>,
}

struct CachedDiscoverOverview {
    overview: DiscoverOverview,
    library_version: u64,
    config_gen: u64,
    built_at: Instant,
    last_used_seq: u64,
}

type DiscoverFlightResult = std::result::Result<DiscoverOverview, String>;

#[derive(Default)]
struct DiscoverCacheState {
    config_gen: u64,
    seq: u64,
    entries: HashMap<DiscoverCacheKey, CachedDiscoverOverview>,
    in_flight: HashMap<
        DiscoverCacheKey,
        (u64, tokio::sync::watch::Receiver<Option<DiscoverFlightResult>>),
    >,
}

enum DiscoverCachePlan {
    Hit(Box<DiscoverOverview>),
    Wait(tokio::sync::watch::Receiver<Option<DiscoverFlightResult>>),
    Lead {
        flight_gen: u64,
        tx: tokio::sync::watch::Sender<Option<DiscoverFlightResult>>,
    },
}

/// Server-side Discovery coordinator combining telemetry, metadata graph, local audio features,
/// and opt-in ListenBrainz Labs similarity.
#[derive(Clone)]
pub struct DiscoverEngine {
    db: Database,
    config: Arc<RwLock<DiscoverConfig>>,
    analyzer: AudioFeatureAnalyzer,
    http: Client,
    lb_throttle: Arc<Mutex<LbThrottleState>>,
    overview_cache: Arc<Mutex<DiscoverCacheState>>,
}

impl DiscoverEngine {
    pub fn new(db: Database, initial_config: DiscoverConfig) -> Self {
        let config = Arc::new(RwLock::new(initial_config));
        let analyzer = AudioFeatureAnalyzer::new(db.clone(), Arc::clone(&config));
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(8))
            .redirect(crate::provider_redirect_policy())
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            db,
            config,
            analyzer,
            http,
            lb_throttle: Arc::new(Mutex::new(LbThrottleState::default())),
            overview_cache: Arc::new(Mutex::new(DiscoverCacheState::default())),
        }
    }

    pub fn analyzer(&self) -> AudioFeatureAnalyzer {
        self.analyzer.clone()
    }

    pub async fn get_config(&self) -> DiscoverConfig {
        self.config.read().await.clone()
    }

    /// Clear all cached Discover overviews and invalidate any in-flight computations.
    pub async fn invalidate_cache(&self) {
        let mut st = self.overview_cache.lock().await;
        st.config_gen = st.config_gen.wrapping_add(1);
        st.entries.clear();
        st.in_flight.clear();
    }

    pub async fn update_config(&self, next: DiscoverConfig) -> Result<DiscoverConfig> {
        let mut sanitized = next;
        sanitized.forgotten_days_threshold = sanitized.forgotten_days_threshold.clamp(7, 730);
        let lb_raw = sanitized.listenbrainz_labs_base_url.trim();
        sanitized.listenbrainz_labs_base_url = if lb_raw.is_empty() {
            "https://labs.api.listenbrainz.org".to_string()
        } else {
            crate::validate_provider_base_url(lb_raw, "listenbrainz_labs_base_url")?
        };
        self.db.save_discover_config_override(&sanitized).await?;
        *self.config.write().await = sanitized.clone();
        self.invalidate_cache().await;
        Ok(sanitized)
    }

    /// Restore default in-memory discovery settings without writing a database override row.
    pub async fn reset_in_memory_config(&self) {
        *self.config.write().await = DiscoverConfig::default();
        *self.lb_throttle.lock().await = LbThrottleState::default();
        self.invalidate_cache().await;
    }

    pub async fn audio_analysis_status(&self) -> AudioAnalysisStatus {
        self.analyzer.status().await
    }

    pub async fn trigger_audio_analysis(
        &self,
        only_ids: Option<&[String]>,
        force: bool,
    ) -> Result<AudioAnalysisReport> {
        let report = self.analyzer.analyze_tracks(only_ids, force).await?;
        self.invalidate_cache().await;
        Ok(report)
    }

    pub async fn record_feedback(
        &self,
        track_id: &str,
        action: DiscoverFeedbackAction,
        snooze_days: Option<u32>,
    ) -> Result<TrackListeningStats> {
        let stats = self
            .db
            .set_track_discover_feedback(track_id, action, snooze_days)
            .await?;
        self.invalidate_cache().await;
        Ok(stats)
    }

    /// Generate a full Discover overview for the requested lens, mix size, and optional seed,
    /// reusing a library-version-validated cached overview when still fresh.
    pub async fn generate_overview(
        &self,
        lens: DiscoverLens,
        limit: usize,
        seed: Option<u64>,
        seed_track_id: Option<&str>,
    ) -> Result<DiscoverOverview> {
        self.generate_overview_with_refresh(lens, limit, seed, seed_track_id, false)
            .await
    }

    /// Generate a Discover overview with an explicit `force_refresh` flag to bypass the TTL cache.
    pub async fn generate_overview_with_refresh(
        &self,
        lens: DiscoverLens,
        limit: usize,
        seed: Option<u64>,
        seed_track_id: Option<&str>,
        force_refresh: bool,
    ) -> Result<DiscoverOverview> {
        let now = Utc::now().timestamp();
        let limit = limit.clamp(5, 60);
        let seed_val = seed.unwrap_or_else(|| (now / 3600).max(1) as u64);
        let lib_ver = self.db.library_version();
        let cache_key = DiscoverCacheKey {
            lens,
            limit,
            seed: seed_val,
            seed_track_id: seed_track_id.map(str::to_string),
        };

        if !force_refresh {
            let plan = {
                let mut st = self.overview_cache.lock().await;
                let cur_cfg_gen = st.config_gen;
                if let Some(hit) = st.entries.get(&cache_key)
                    && hit.library_version == lib_ver
                    && hit.config_gen == cur_cfg_gen
                    && hit.built_at.elapsed() < DISCOVER_CACHE_TTL
                {
                    let seq = st.seq.wrapping_add(1);
                    st.seq = seq;
                    let entry = st.entries.get_mut(&cache_key).unwrap();
                    entry.last_used_seq = seq;
                    DiscoverCachePlan::Hit(Box::new(entry.overview.clone()))
                } else if let Some((_, rx)) = st.in_flight.get(&cache_key) {
                    DiscoverCachePlan::Wait(rx.clone())
                } else {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    let flight_gen = cur_cfg_gen;
                    st.in_flight.insert(cache_key.clone(), (flight_gen, rx));
                    DiscoverCachePlan::Lead { flight_gen, tx }
                }
            };

            match plan {
                DiscoverCachePlan::Hit(overview) => return Ok(*overview),
                DiscoverCachePlan::Wait(mut rx) => {
                    loop {
                        if let Some(done) = rx.borrow().clone() {
                            return done.map_err(resonance_core::ResonanceError::Database);
                        }
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                    // Leader was cancelled; fall through and compute fresh below.
                }
                DiscoverCachePlan::Lead { flight_gen, tx } => {
                    struct FlightCleanupGuard {
                        cache: Arc<Mutex<DiscoverCacheState>>,
                        key: DiscoverCacheKey,
                        flight_gen: u64,
                        completed: bool,
                    }
                    impl Drop for FlightCleanupGuard {
                        fn drop(&mut self) {
                            if !self.completed {
                                let cache = Arc::clone(&self.cache);
                                let key = self.key.clone();
                                let fg = self.flight_gen;
                                if let Ok(h) = tokio::runtime::Handle::try_current() {
                                    h.spawn(async move {
                                        let mut st = cache.lock().await;
                                        if st.in_flight.get(&key).is_some_and(|(g, _)| *g == fg) {
                                            st.in_flight.remove(&key);
                                        }
                                    });
                                }
                            }
                        }
                    }
                    let mut guard = FlightCleanupGuard {
                        cache: Arc::clone(&self.overview_cache),
                        key: cache_key.clone(),
                        flight_gen,
                        completed: false,
                    };
                    let res = self
                        .compute_overview_uncached(lens, limit, seed_val, seed_track_id, now)
                        .await;
                    let post_lib_ver = self.db.library_version();
                    {
                        let mut st = self.overview_cache.lock().await;
                        if st
                            .in_flight
                            .get(&cache_key)
                            .is_some_and(|(g, _)| *g == flight_gen)
                        {
                            st.in_flight.remove(&cache_key);
                        }
                        match &res {
                            Ok(overview) => {
                                if st.config_gen == flight_gen && post_lib_ver == lib_ver {
                                    st.seq = st.seq.wrapping_add(1);
                                    let seq = st.seq;
                                    st.entries.insert(
                                        cache_key.clone(),
                                        CachedDiscoverOverview {
                                            overview: overview.clone(),
                                            library_version: post_lib_ver,
                                            config_gen: flight_gen,
                                            built_at: Instant::now(),
                                            last_used_seq: seq,
                                        },
                                    );
                                    while st.entries.len() > MAX_DISCOVER_CACHE_ENTRIES {
                                        if let Some(oldest) = st
                                            .entries
                                            .iter()
                                            .min_by_key(|(_, e)| e.last_used_seq)
                                            .map(|(k, _)| k.clone())
                                        {
                                            st.entries.remove(&oldest);
                                        } else {
                                            break;
                                        }
                                    }
                                }
                                let _ = tx.send(Some(Ok(overview.clone())));
                            }
                            Err(err) => {
                                let _ = tx.send(Some(Err(err.to_string())));
                            }
                        }
                    }
                    guard.completed = true;
                    return res;
                }
            }
        }

        let overview = self
            .compute_overview_uncached(lens, limit, seed_val, seed_track_id, now)
            .await?;
        let post_lib_ver = self.db.library_version();
        {
            let mut st = self.overview_cache.lock().await;
            if post_lib_ver == lib_ver {
                let cfg_gen = st.config_gen;
                st.seq = st.seq.wrapping_add(1);
                let seq = st.seq;
                st.entries.insert(
                    cache_key,
                    CachedDiscoverOverview {
                        overview: overview.clone(),
                        library_version: post_lib_ver,
                        config_gen: cfg_gen,
                        built_at: Instant::now(),
                        last_used_seq: seq,
                    },
                );
                while st.entries.len() > MAX_DISCOVER_CACHE_ENTRIES {
                    if let Some(oldest) = st
                        .entries
                        .iter()
                        .min_by_key(|(_, e)| e.last_used_seq)
                        .map(|(k, _)| k.clone())
                    {
                        st.entries.remove(&oldest);
                    } else {
                        break;
                    }
                }
            }
        }
        Ok(overview)
    }

    async fn compute_overview_uncached(
        &self,
        lens: DiscoverLens,
        limit: usize,
        seed_val: u64,
        seed_track_id: Option<&str>,
        now: i64,
    ) -> Result<DiscoverOverview> {
        let cfg = self.get_config().await;

        let (tracks, albums, artists, stats_map, features_map, enrichment, added_map) =
            tokio::try_join!(
                self.db.list_all_tracks(),
                self.db.list_albums(None),
                self.db.list_artists(),
                self.db.list_all_track_stats(),
                self.db.list_all_track_audio_features(),
                self.db.load_discover_enrichment_snapshot(),
                self.db.list_track_added_timestamps(),
            )?;

        if cfg.enable_listenbrainz_similarity {
            let _ = tokio::time::timeout(
                Duration::from_millis(2500),
                self.refresh_listenbrainz_for_top_artists(
                    &cfg,
                    &tracks,
                    &stats_map,
                    &enrichment,
                    now,
                ),
            )
            .await;
        }

        let (lb_edges, lb_cached_artists, analysis_status) = tokio::join!(
            async {
                if cfg.enable_listenbrainz_similarity {
                    self.db
                        .list_all_listenbrainz_similar_artists()
                        .await
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            },
            async {
                self.db
                    .count_listenbrainz_cached_artists()
                    .await
                    .unwrap_or(0)
            },
            self.analyzer.status(),
        );
        let lb_notice = if cfg.enable_listenbrainz_similarity {
            self.lb_throttle.lock().await.last_notice.clone()
        } else {
            None
        };

        let seed_track_owned = seed_track_id.map(str::to_string);
        let cfg_clone = cfg.clone();
        let (
            mix,
            forgotten_albums,
            rediscover_artists,
            spotlight,
            total_plays,
            unique_tracks_played,
            total_tracks,
            analyzed_tracks,
        ) = tokio::task::spawn_blocking(move || {
            let ctx = ScoringContext::build(
                now,
                seed_val,
                &cfg_clone,
                &tracks,
                &albums,
                &artists,
                &stats_map,
                &features_map,
                &enrichment,
                &added_map,
                &lb_edges,
                seed_track_owned.as_deref(),
            );
            let mix = ctx.build_mix(lens, limit);
            let forgotten_albums = ctx.rank_forgotten_albums(10);
            let rediscover_artists = ctx.rank_rediscover_artists(8);
            let spotlight = ctx.build_spotlight(10);
            let total_plays: u64 = stats_map.values().map(|s| s.play_count as u64).sum();
            let unique_tracks_played = stats_map.values().filter(|s| s.play_count > 0).count();
            let total_tracks = tracks.len();
            let analyzed_tracks = features_map.len();
            (
                mix,
                forgotten_albums,
                rediscover_artists,
                spotlight,
                total_plays,
                unique_tracks_played,
                total_tracks,
                analyzed_tracks,
            )
        })
        .await
        .map_err(|e| resonance_core::ResonanceError::Io(std::io::Error::other(format!("discover scoring task failed: {e}"))))?;

        let unplayed_tracks = total_tracks.saturating_sub(unique_tracks_played);

        let notice = lb_notice.or_else(|| {
            if total_tracks == 0 {
                Some("Add music folders and run a library scan to start discovering tracks.".into())
            } else if total_plays == 0 && analyzed_tracks == 0 {
                Some(
                    "Play tracks or run local audio analysis to sharpen personal recommendations."
                        .into(),
                )
            } else {
                None
            }
        });

        Ok(DiscoverOverview {
            generated_at: now,
            seed: seed_val,
            active_lens: lens,
            mix,
            forgotten_albums,
            rediscover_artists,
            spotlight,
            telemetry_summary: DiscoverTelemetrySummary {
                total_plays,
                unique_tracks_played,
                unplayed_tracks,
                analyzed_tracks,
                total_tracks,
                audio_analysis_enabled: cfg.enable_audio_analysis,
                audio_analysis_in_progress: analysis_status.in_progress,
                listenbrainz_enabled: cfg.enable_listenbrainz_similarity,
                listenbrainz_cached_artists: lb_cached_artists,
                notice,
            },
            plugin_shelves: Vec::new(),
        })
    }

    /// Generate randomized Autoplay continuation recommendations once a user's queue finishes.
    ///
    /// Blends two strong signals using the same local scoring infrastructure as Discover:
    /// 1. Acoustic & sonic proximity to the tracks the user just finished listening to
    ///    (recency-weighted `AcousticVec` centroid + final-track continuity + session metadata).
    /// 2. Discover feed signals (random tracks from dormant/unplayed albums, Hidden Gems,
    ///    Forgotten Favorites, and Rediscover Artists).
    ///
    /// Strictly enforces unique artists across the automatically generated queue while any
    /// unseen artist remains in the library, without issuing any blocking external HTTP calls.
    pub async fn recommend_autoplay(
        &self,
        req: &AutoplayRecommendationsRequest,
    ) -> Result<AutoplayRecommendationsResponse> {
        let now = Utc::now().timestamp();
        let count = req.count.clamp(1, MAX_AUTOPLAY_BATCH_SIZE);
        let effective_seed = match req.seed.filter(|&s| s != 0) {
            Some(s) => s,
            None => fresh_autoplay_seed(),
        };
        let cfg = self.get_config().await;

        let (tracks, albums, artists, stats_map, features_map, enrichment, added_map) =
            tokio::try_join!(
                self.db.list_all_tracks(),
                self.db.list_albums(None),
                self.db.list_artists(),
                self.db.list_all_track_stats(),
                self.db.list_all_track_audio_features(),
                self.db.load_discover_enrichment_snapshot(),
                self.db.list_track_added_timestamps(),
            )?;

        if tracks.is_empty() {
            return Ok(AutoplayRecommendationsResponse {
                seed: effective_seed,
                tracks: Vec::new(),
            });
        }

        // Reuse already-cached ListenBrainz edges without blocking playback on network calls.
        let lb_edges = if cfg.enable_listenbrainz_similarity {
            self.db
                .list_all_listenbrainz_similar_artists()
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let req_owned = req.clone();
        let cfg_clone = cfg.clone();
        let picks = tokio::task::spawn_blocking(move || {
            let last_seed_id = req_owned.seed_track_ids.last().map(String::as_str);
            let ctx = ScoringContext::build(
                now,
                effective_seed,
                &cfg_clone,
                &tracks,
                &albums,
                &artists,
                &stats_map,
                &features_map,
                &enrichment,
                &added_map,
                &lb_edges,
                last_seed_id,
            );
            ctx.recommend_autoplay(&req_owned, &lb_edges, effective_seed, count)
        })
        .await
        .map_err(|e| {
            resonance_core::ResonanceError::Io(std::io::Error::other(format!(
                "autoplay recommendation task failed: {e}"
            )))
        })?;

        Ok(AutoplayRecommendationsResponse {
            seed: effective_seed,
            tracks: picks,
        })
    }

    /// Opt-in, rate-limited, cached ListenBrainz Labs similar-artist fetcher.
    async fn refresh_listenbrainz_for_top_artists(
        &self,
        cfg: &DiscoverConfig,
        tracks: &[Track],
        stats: &HashMap<String, TrackListeningStats>,
        enrichment: &DiscoverEnrichmentSnapshot,
        now: i64,
    ) {
        // Rank local artists that have a MusicBrainz ID by local affinity (or track count on cold start)
        let mut artist_scores: HashMap<&str, f32> = HashMap::new();
        for t in tracks {
            let Some(ref aid) = t.artist_id else { continue };
            if !enrichment.artist_mbids.contains_key(aid) {
                continue;
            }
            let st = stats.get(&t.id);
            let aff = st.map(track_affinity).unwrap_or(0.0);
            *artist_scores.entry(aid.as_str()).or_insert(0.0) += aff.max(0.0) + 0.05;
        }
        let mut ranked_artists: Vec<(&str, f32)> = artist_scores.into_iter().collect();
        ranked_artists.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));

        let mut fetched_this_run = 0usize;
        for (artist_id, _) in ranked_artists {
            if fetched_this_run >= LB_MAX_FETCHES_PER_RUN {
                break;
            }
            let Some(mbid) = enrichment.artist_mbids.get(artist_id) else {
                continue;
            };
            // Check SQLite cache so settled MBIDs are never refetched unnecessarily
            if let Ok(Some((status, fetched_at))) = self.db.get_listenbrainz_fetch_state(mbid).await
                && matches!(status.as_str(), "found" | "not_found")
                && (now - fetched_at) < LB_CACHE_TTL_SECS
            {
                continue;
            }

            if !self
                .fetch_one_listenbrainz_artist(&cfg.listenbrainz_labs_base_url, mbid)
                .await
            {
                // Stop remaining requests after rate-limit cooldown or network failure.
                break;
            }
            fetched_this_run += 1;
        }
    }

    async fn fetch_one_listenbrainz_artist(&self, base_url: &str, artist_mbid: &str) -> bool {
        let is_local_mock = base_url.contains("127.0.0.1") || base_url.contains("localhost");
        {
            let mut g = self.lb_throttle.lock().await;
            if let Some(until) = g.cooldown_until {
                if Instant::now() < until {
                    return false;
                }
                g.cooldown_until = None;
            }
            if !is_local_mock
                && let Some(last) = g.last_request
            {
                let elapsed = last.elapsed();
                let min_gap = Duration::from_millis(600);
                if elapsed < min_gap {
                    let wait = min_gap - elapsed;
                    drop(g);
                    tokio::time::sleep(wait).await;
                    self.lb_throttle.lock().await.last_request = Some(Instant::now());
                } else {
                    g.last_request = Some(Instant::now());
                }
            } else {
                g.last_request = Some(Instant::now());
            }
        }

        let endpoint = format!(
            "{}/similar-artists/json",
            base_url.trim_end_matches('/')
        );
        let resp = self
            .http
            .get(&endpoint)
            .query(&[
                ("artist_mbids", artist_mbid),
                ("algorithm", LB_SIMILAR_ARTISTS_ALGORITHM),
            ])
            .header("Accept", "application/json")
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                match crate::read_json_bounded::<Vec<LbSimilarArtistRow>>(
                    r,
                    crate::MAX_PROVIDER_JSON_BYTES,
                )
                .await
                {
                    Ok(rows) => {
                        let max_score = rows
                            .iter()
                            .map(|row| row.score)
                            .fold(0.0f32, f32::max)
                            .max(1.0);
                        let mut entries = Vec::new();
                        for row in rows.into_iter().take(40) {
                            let target_mbid = row.artist_mbid.trim().to_string();
                            if target_mbid.is_empty() || target_mbid == artist_mbid {
                                continue;
                            }
                            let norm_score = (row.score / max_score).clamp(0.05, 1.0);
                            let name = row.name.filter(|s| !s.trim().is_empty());
                            entries.push((target_mbid, name, norm_score));
                        }
                        let status = if entries.is_empty() {
                            "not_found"
                        } else {
                            "found"
                        };
                        let _ = self
                            .db
                            .save_listenbrainz_similar_artists(artist_mbid, status, &entries)
                            .await;
                        self.lb_throttle.lock().await.last_notice = None;
                        true
                    }
                    Err(e) => {
                        debug!(error = %e, "unexpected ListenBrainz Labs response format");
                        let _ = self
                            .db
                            .save_listenbrainz_similar_artists(artist_mbid, "not_found", &[])
                            .await;
                        true
                    }
                }
            }
            Ok(r) if r.status().as_u16() == 404 => {
                let _ = self
                    .db
                    .save_listenbrainz_similar_artists(artist_mbid, "not_found", &[])
                    .await;
                true
            }
            Ok(r) if r.status().as_u16() == 429 || r.status().as_u16() == 503 => {
                let wait_secs = if is_local_mock { 2 } else { 60 };
                let mut g = self.lb_throttle.lock().await;
                g.cooldown_until = Some(Instant::now() + Duration::from_secs(wait_secs));
                g.last_notice = Some(
                    "ListenBrainz similarity is cooling down briefly; using cached & local signals."
                        .into(),
                );
                false
            }
            Ok(_) | Err(_) => {
                let wait_secs = if is_local_mock { 2 } else { 45 };
                let mut g = self.lb_throttle.lock().await;
                g.cooldown_until = Some(Instant::now() + Duration::from_secs(wait_secs));
                g.last_notice = Some(
                    "ListenBrainz similarity is temporarily unreachable; using local signals."
                        .into(),
                );
                false
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct LbSimilarArtistRow {
    artist_mbid: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    score: f32,
}

/// Normalized 7-dimensional acoustic vector for fast cosine similarity.
#[derive(Debug, Clone, Copy)]
struct AcousticVec([f32; 7]);

impl AcousticVec {
    fn from_features(f: &TrackAudioFeatures) -> Self {
        let bpm_norm = f
            .bpm
            .map(|b| ((b - 60.0) / 130.0).clamp(0.0, 1.0))
            .unwrap_or(0.45);
        let centroid_norm = ((f.spectral_centroid_hz.max(80.0).ln() - 80.0f32.ln())
            / (6000.0f32.ln() - 80.0f32.ln()))
        .clamp(0.0, 1.0);
        let rolloff_norm = ((f.spectral_rolloff_hz.max(200.0).ln() - 200.0f32.ln())
            / (10000.0f32.ln() - 200.0f32.ln()))
        .clamp(0.0, 1.0);
        let zcr_norm = (f.zero_crossing_rate * 4.0).clamp(0.0, 1.0);
        let dr_norm = ((f.dynamic_range_db - 2.0) / 20.0).clamp(0.0, 1.0);
        let energy_norm = f.energy.clamp(0.0, 1.0);
        let warmth_norm = f.warmth.clamp(0.0, 1.0);
        Self([
            bpm_norm,
            centroid_norm,
            rolloff_norm,
            zcr_norm,
            dr_norm,
            energy_norm,
            warmth_norm,
        ])
    }

    fn cosine(&self, other: &Self) -> f32 {
        let mut dot = 0.0f32;
        let mut na = 0.0f32;
        let mut nb = 0.0f32;
        for i in 0..7 {
            dot += self.0[i] * other.0[i];
            na += self.0[i] * self.0[i];
            nb += other.0[i] * other.0[i];
        }
        let denom = (na * nb).sqrt();
        if denom > 1e-6 {
            (dot / denom).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

fn track_affinity(st: &TrackListeningStats) -> f32 {
    if st.dismissed {
        return -5.0;
    }
    let love_bonus = if st.loved { 3.5 } else { 0.0 };
    let complete_score = (st.complete_count as f32) * 1.4;
    let play_score = (st.play_count as f32) * 0.45;
    let skip_penalty = (st.skip_count as f32) * 1.8;
    (love_bonus + complete_score + play_score - skip_penalty).clamp(-4.0, 16.0)
}

fn norm_key(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

struct TrackMeta<'a> {
    track: &'a Track,
    label: Option<String>,
    composer: Option<String>,
    genre: Option<String>,
    decade: Option<i32>,
    area: Option<String>,
    artist_mbid: Option<String>,
    tags: Vec<String>,
    acoustic: Option<AcousticVec>,
    raw_features: Option<&'a TrackAudioFeatures>,
    stats: Option<&'a TrackListeningStats>,
    added_at: i64,
}

struct ScoredCandidate<'a> {
    idx: usize,
    meta: &'a TrackMeta<'a>,
    score: f32,
    reasons: Vec<String>,
}

struct ScoringContext<'a> {
    now: i64,
    seed: u64,
    forgotten_days: f32,
    tracks_meta: Vec<TrackMeta<'a>>,
    albums: &'a [Album],
    artists: &'a [Artist],
    artist_affinity: HashMap<String, f32>,
    album_affinity: HashMap<String, f32>,
    label_affinity: HashMap<String, f32>,
    composer_affinity: HashMap<String, f32>,
    genre_affinity: HashMap<String, f32>,
    area_affinity: HashMap<String, f32>,
    decade_affinity: HashMap<i32, f32>,
    tag_weights: HashMap<String, f32>,
    tag_idf: HashMap<String, f32>,
    /// Target artist MBID -> (best score, source artist name)
    lb_target_boost: HashMap<String, (f32, String)>,
    taste_acoustic: Option<AcousticVec>,
    has_play_history: bool,
    seed_track_idx: Option<usize>,
}

impl<'a> ScoringContext<'a> {
    #[allow(clippy::too_many_arguments)]
    fn build(
        now: i64,
        seed: u64,
        cfg: &DiscoverConfig,
        tracks: &'a [Track],
        albums: &'a [Album],
        artists: &'a [Artist],
        stats_map: &'a HashMap<String, TrackListeningStats>,
        features_map: &'a HashMap<String, TrackAudioFeatures>,
        enrichment: &'a DiscoverEnrichmentSnapshot,
        added_map: &'a HashMap<String, i64>,
        lb_edges: &'a [StoredListenBrainzSimilarity],
        seed_track_id: Option<&str>,
    ) -> Self {
        let mut tracks_meta = Vec::with_capacity(tracks.len());
        let mut tag_doc_freq: HashMap<String, usize> = HashMap::new();
        let mut seed_track_idx = None;

        for (i, t) in tracks.iter().enumerate() {
            if seed_track_id == Some(t.id.as_str()) {
                seed_track_idx = Some(i);
            }
            let label = enrichment
                .track_labels
                .get(&t.id)
                .cloned()
                .or_else(|| {
                    t.album_id
                        .as_ref()
                        .and_then(|aid| enrichment.album_labels.get(aid))
                        .cloned()
                });
            let composer = enrichment
                .track_composers
                .get(&t.id)
                .cloned()
                .or_else(|| t.composer.clone());
            let genre = enrichment
                .track_genres
                .get(&t.id)
                .cloned()
                .or_else(|| t.genre.clone())
                .or_else(|| {
                    t.album_id
                        .as_ref()
                        .and_then(|aid| enrichment.album_genres.get(aid))
                        .cloned()
                });
            let year = enrichment.track_years.get(&t.id).copied().or(t.year);
            let decade = year.filter(|&y| (1900..=2100).contains(&y)).map(|y| (y / 10) * 10);
            let area = t
                .artist_id
                .as_ref()
                .and_then(|aid| enrichment.artist_areas.get(aid))
                .cloned()
                .or_else(|| {
                    t.album_id
                        .as_ref()
                        .and_then(|aid| enrichment.album_countries.get(aid))
                        .cloned()
                });
            let artist_mbid = t
                .artist_id
                .as_ref()
                .and_then(|aid| enrichment.artist_mbids.get(aid))
                .cloned();

            let mut tags = Vec::new();
            let mut seen_tags = HashSet::new();
            if let Some(ref aid) = t.artist_id
                && let Some(artist_tags) = enrichment.artist_tags.get(aid)
            {
                for tag in artist_tags {
                    let nk = norm_key(tag);
                    if !nk.is_empty() && seen_tags.insert(nk.clone()) {
                        tags.push(nk);
                    }
                }
            }
            if let Some(ref g) = genre {
                for part in g.split(&['/', ';', ','][..]) {
                    let nk = norm_key(part);
                    if !nk.is_empty() && seen_tags.insert(nk.clone()) {
                        tags.push(nk);
                    }
                }
            }
            for tag in &tags {
                *tag_doc_freq.entry(tag.clone()).or_insert(0) += 1;
            }

            let raw_features = features_map.get(&t.id);
            let acoustic = raw_features.map(AcousticVec::from_features);
            let stats = stats_map.get(&t.id);
            let added_at = added_map.get(&t.id).copied().unwrap_or(now);

            tracks_meta.push(TrackMeta {
                track: t,
                label,
                composer,
                genre,
                decade,
                area,
                artist_mbid,
                tags,
                acoustic,
                raw_features,
                stats,
                added_at,
            });
        }

        // Compute TF-IDF inverse document frequency per tag
        let n_docs = tracks_meta.len().max(1) as f32;
        let mut tag_idf = HashMap::with_capacity(tag_doc_freq.len());
        for (tag, df) in tag_doc_freq {
            let idf = ((n_docs + 1.0) / (df as f32 + 1.0)).ln() + 1.0;
            tag_idf.insert(tag, idf);
        }

        // Build taste profile from listening telemetry (loved + completed + played tracks)
        let mut artist_affinity: HashMap<String, f32> = HashMap::new();
        let mut album_affinity: HashMap<String, f32> = HashMap::new();
        let mut label_affinity: HashMap<String, f32> = HashMap::new();
        let mut composer_affinity: HashMap<String, f32> = HashMap::new();
        let mut genre_affinity: HashMap<String, f32> = HashMap::new();
        let mut area_affinity: HashMap<String, f32> = HashMap::new();
        let mut decade_affinity: HashMap<i32, f32> = HashMap::new();
        let mut tag_weights: HashMap<String, f32> = HashMap::new();
        let mut mbid_affinity: HashMap<String, (f32, String)> = HashMap::new();

        let mut acoustic_sum = [0.0f32; 7];
        let mut acoustic_weight = 0.0f32;
        let mut has_play_history = false;

        for tm in &tracks_meta {
            let Some(st) = tm.stats else { continue };
            if st.play_count > 0 || st.loved {
                has_play_history = true;
            }
            let aff = track_affinity(st);
            if aff <= 0.0 {
                continue;
            }
            if let Some(ref aid) = tm.track.artist_id {
                *artist_affinity.entry(aid.clone()).or_insert(0.0) += aff;
            }
            if let Some(ref alid) = tm.track.album_id {
                *album_affinity.entry(alid.clone()).or_insert(0.0) += aff;
            }
            if let Some(ref lbl) = tm.label {
                *label_affinity.entry(norm_key(lbl)).or_insert(0.0) += aff;
            }
            if let Some(ref comp) = tm.composer {
                *composer_affinity.entry(norm_key(comp)).or_insert(0.0) += aff;
            }
            if let Some(ref g) = tm.genre {
                *genre_affinity.entry(norm_key(g)).or_insert(0.0) += aff;
            }
            if let Some(ref ar) = tm.area {
                *area_affinity.entry(norm_key(ar)).or_insert(0.0) += aff;
            }
            if let Some(dec) = tm.decade {
                *decade_affinity.entry(dec).or_insert(0.0) += aff;
            }
            for tag in &tm.tags {
                let idf = tag_idf.get(tag).copied().unwrap_or(1.0);
                *tag_weights.entry(tag.clone()).or_insert(0.0) += aff * idf;
            }
            if let Some(ref mbid) = tm.artist_mbid {
                let name = tm
                    .track
                    .artist_name
                    .clone()
                    .unwrap_or_else(|| "a favorite artist".into());
                let entry = mbid_affinity
                    .entry(mbid.clone())
                    .or_insert_with(|| (0.0, name));
                entry.0 += aff;
            }
            if let Some(vec) = tm.acoustic {
                for k in 0..7 {
                    acoustic_sum[k] += vec.0[k] * aff;
                }
                acoustic_weight += aff;
            }
        }

        // If an explicit seed track was supplied, anchor acoustic vector to that track
        let taste_acoustic = if let Some(sidx) = seed_track_idx
            && let Some(v) = tracks_meta[sidx].acoustic
        {
            Some(v)
        } else if acoustic_weight > 0.0 {
            let mut mean = [0.0f32; 7];
            for k in 0..7 {
                mean[k] = acoustic_sum[k] / acoustic_weight;
            }
            Some(AcousticVec(mean))
        } else {
            None
        };

        // Propagate ListenBrainz Labs similar-artist edges from user's favorite artist MBIDs
        let mut lb_target_boost: HashMap<String, (f32, String)> = HashMap::new();
        for edge in lb_edges {
            let Some((src_aff, src_name)) = mbid_affinity.get(&edge.source_artist_mbid) else {
                continue;
            };
            let strength = (src_aff.ln_1p() * edge.score).clamp(0.0, 4.0);
            lb_target_boost
                .entry(edge.similar_artist_mbid.clone())
                .and_modify(|e| {
                    if strength > e.0 {
                        *e = (strength, src_name.clone());
                    }
                })
                .or_insert_with(|| (strength, src_name.clone()));
        }

        Self {
            now,
            seed,
            forgotten_days: cfg.forgotten_days_threshold.max(7) as f32,
            tracks_meta,
            albums,
            artists,
            artist_affinity,
            album_affinity,
            label_affinity,
            composer_affinity,
            genre_affinity,
            area_affinity,
            decade_affinity,
            tag_weights,
            tag_idf,
            lb_target_boost,
            taste_acoustic,
            has_play_history,
            seed_track_idx,
        }
    }

    fn is_suppressed(&self, tm: &TrackMeta<'_>) -> bool {
        let Some(st) = tm.stats else { return false };
        if st.dismissed {
            return true;
        }
        if let Some(until) = st.snoozed_until
            && until > self.now
        {
            return true;
        }
        false
    }

    fn days_since(&self, ts: i64) -> f32 {
        ((self.now - ts).max(0) as f32) / 86_400.0
    }

    fn deterministic_jitter(&self, id: &str) -> f32 {
        let mut h: u64 = self.seed ^ 0x9e37_79b9_7f4a_7c15;
        for b in id.as_bytes() {
            h = h.wrapping_mul(0x1000_0000_01b3) ^ (*b as u64);
        }
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        ((h % 10_000) as f32) / 10_000.0
    }

    fn graph_similarity(&self, tm: &TrackMeta<'_>) -> (f32, Vec<String>) {
        let mut score = 0.0f32;
        let mut reasons = Vec::new();

        // ListenBrainz Labs collaborative filtering match
        if let Some(ref mbid) = tm.artist_mbid
            && let Some((boost, src_name)) = self.lb_target_boost.get(mbid)
        {
            score += boost * 1.45;
            reasons.push(format!("Similar to {src_name} via ListenBrainz"));
        }

        // Partial-album / familiar-artist neglect
        if let Some(ref alid) = tm.track.album_id
            && let Some(&al_aff) = self.album_affinity.get(alid)
            && al_aff > 0.5
        {
            score += (al_aff.ln_1p()) * 1.1;
            reasons.push("Overlooked track on an album you enjoy".into());
        } else if let Some(ref aid) = tm.track.artist_id
            && let Some(&ar_aff) = self.artist_affinity.get(aid)
            && ar_aff > 0.5
        {
            score += (ar_aff.ln_1p()) * 0.9;
            reasons.push("Less-played cut by a favorite artist".into());
        }

        // Record label affinity
        if let Some(ref lbl) = tm.label
            && let Some(&la) = self.label_affinity.get(&norm_key(lbl))
            && la > 0.5
        {
            score += la.ln_1p() * 0.65;
            reasons.push(format!("Same label: {lbl}"));
        }

        // Composer affinity
        if let Some(ref comp) = tm.composer
            && let Some(&ca) = self.composer_affinity.get(&norm_key(comp))
            && ca > 0.5
        {
            score += ca.ln_1p() * 0.55;
            reasons.push(format!("Composer match: {comp}"));
        }

        // TF-IDF tag proximity
        if !tm.tags.is_empty() && !self.tag_weights.is_empty() {
            let mut tag_sum = 0.0f32;
            let mut best_tag: Option<(&str, f32)> = None;
            for tag in &tm.tags {
                if let Some(&w) = self.tag_weights.get(tag) {
                    let idf = self.tag_idf.get(tag).copied().unwrap_or(1.0);
                    let contrib = w.ln_1p() * idf;
                    tag_sum += contrib;
                    if best_tag.is_none_or(|(_, bw)| contrib > bw) {
                        best_tag = Some((tag.as_str(), contrib));
                    }
                }
            }
            if tag_sum > 0.1 {
                score += (tag_sum * 0.25).min(2.2);
                if let Some((bt, _)) = best_tag {
                    reasons.push(format!("Tag match: {bt}"));
                }
            }
        }

        // Genre & geographic scene affinity
        if let Some(ref g) = tm.genre
            && let Some(&ga) = self.genre_affinity.get(&norm_key(g))
            && ga > 0.5
        {
            score += ga.ln_1p() * 0.2;
        }
        if let Some(ref ar) = tm.area
            && let Some(&aa) = self.area_affinity.get(&norm_key(ar))
            && aa > 1.0
        {
            score += aa.ln_1p() * 0.15;
        }

        // Decade echo
        if let Some(dec) = tm.decade
            && let Some(&da) = self.decade_affinity.get(&dec)
            && da > 0.5
        {
            score += da.ln_1p() * 0.25;
            if reasons.len() < 2 {
                reasons.push(format!("{dec}s favorite era"));
            }
        }

        (score, reasons)
    }

    fn acoustic_similarity(&self, tm: &TrackMeta<'_>) -> (f32, Option<String>) {
        let (Some(target), Some(cand)) = (self.taste_acoustic, tm.acoustic) else {
            return (0.0, None);
        };
        let sim = target.cosine(&cand);
        if sim < 0.72 {
            return (0.0, None);
        }
        let score = ((sim - 0.70) / 0.30).clamp(0.0, 1.0) * 1.9;
        let reason = if let Some(rf) = tm.raw_features {
            if let Some(bpm) = rf.bpm {
                format!(
                    "Sonic match · {:.0} BPM · DR {:.0} dB",
                    bpm, rf.dynamic_range_db
                )
            } else {
                format!(
                    "Matching tonal balance · DR {:.0} dB",
                    rf.dynamic_range_db
                )
            }
        } else {
            "Matching acoustic profile".into()
        };
        (score, Some(reason))
    }

    fn build_mix(&self, lens: DiscoverLens, limit: usize) -> DiscoverMix {
        let mut candidates: Vec<ScoredCandidate<'_>> = match lens {
            DiscoverLens::ForgottenFavorites => self.score_forgotten_favorites(),
            DiscoverLens::HiddenGems => self.score_hidden_gems(),
            DiscoverLens::DustyAlbums => self.score_dusty_album_tracks(),
            DiscoverLens::SonicNeighbors => self.score_sonic_neighbors(),
            DiscoverLens::DeepDive => self.score_deep_dive(),
            DiscoverLens::FreshMix => self.score_fresh_mix(),
        };

        // Fall back if a lens has no matches (e.g. cold start).
        if candidates.is_empty() {
            candidates = self.score_cold_start_gems();
        }

        let lambda = match lens {
            DiscoverLens::DeepDive => 0.78, // Allow tighter artist/label cohesion
            DiscoverLens::DustyAlbums => 0.72,
            _ => 0.62, // Strong MMR diversity across artists & albums
        };
        let selected = self.mmr_rerank(candidates, limit, lambda, lens == DiscoverLens::DeepDive);

        let picks = selected
            .into_iter()
            .map(|c| {
                let st = c.meta.stats;
                let rf = c.meta.raw_features;
                let mut reasons = c.reasons;
                reasons.truncate(3);
                if reasons.is_empty() {
                    reasons.push("Selected from your library".into());
                }
                DiscoverTrackPick {
                    track: c.meta.track.clone(),
                    score: (c.score * 100.0).round() / 100.0,
                    reasons,
                    play_count: st.map(|s| s.play_count).unwrap_or(0),
                    last_played_at: st.and_then(|s| s.last_played_at),
                    loved: st.map(|s| s.loved).unwrap_or(false),
                    bpm: rf.and_then(|f| f.bpm),
                    dynamic_range_db: rf.map(|f| (f.dynamic_range_db * 10.0).round() / 10.0),
                }
            })
            .collect();

        DiscoverMix {
            lens,
            title: lens.label().to_string(),
            description: lens.description().to_string(),
            tracks: picks,
        }
    }

    fn score_forgotten_favorites(&self) -> Vec<ScoredCandidate<'_>> {
        let mut out = Vec::new();
        for (idx, tm) in self.tracks_meta.iter().enumerate() {
            if self.is_suppressed(tm) {
                continue;
            }
            let Some(st) = tm.stats else { continue };
            let aff = track_affinity(st);
            if aff <= 0.25 || st.play_count == 0 {
                continue;
            }
            let Some(last_played) = st.last_played_at else {
                continue;
            };
            let days = self.days_since(last_played);
            // Spaced-repetition forgetting curve: approaches 1.0 as days exceed threshold,
            // heavily dampens tracks played in the last few days.
            let decay = 1.0 - (-days / self.forgotten_days).exp();
            let recency_gate = if days < 3.0 { 0.15 } else { 1.0 };
            let score = aff.ln_1p() * (0.25 + 2.4 * decay) * recency_gate
                + 0.18 * self.deterministic_jitter(&tm.track.id);

            let mut reasons = Vec::new();
            reasons.push(format!(
                "Played {} {} · quiet {}",
                st.play_count,
                if st.play_count == 1 { "time" } else { "times" },
                format_dormant_span(days)
            ));
            if st.loved {
                reasons.push("Loved favorite".into());
            } else if st.complete_count >= 2 {
                reasons.push(format!("Finished {} times", st.complete_count));
            }
            out.push(ScoredCandidate {
                idx,
                meta: tm,
                score,
                reasons,
            });
        }
        out
    }

    fn score_hidden_gems(&self) -> Vec<ScoredCandidate<'_>> {
        let mut out = Vec::new();
        for (idx, tm) in self.tracks_meta.iter().enumerate() {
            if self.is_suppressed(tm) {
                continue;
            }
            let st = tm.stats;
            let play_count = st.map(|s| s.play_count).unwrap_or(0);
            let skip_count = st.map(|s| s.skip_count).unwrap_or(0);
            // Focus on unplayed or barely played tracks, excluding repeatedly skipped tracks
            if play_count > 2 || skip_count >= 2 {
                continue;
            }
            if let Some(lp) = st.and_then(|s| s.last_played_at)
                && self.days_since(lp) < 14.0
            {
                continue;
            }

            let novelty_boost = if play_count == 0 { 1.35 } else { 0.75 };
            let age_days = self.days_since(tm.added_at);
            let shelf_dust = (1.0 - (-age_days / 90.0).exp()) * 0.55;
            let (graph_score, mut reasons) = self.graph_similarity(tm);
            let (sonic_score, sonic_reason) = self.acoustic_similarity(tm);
            if let Some(sr) = sonic_reason {
                reasons.push(sr);
            }

            let skip_penalty = (skip_count as f32) * 0.9;
            let total = novelty_boost
                + shelf_dust
                + graph_score
                + sonic_score
                - skip_penalty
                + 0.28 * self.deterministic_jitter(&tm.track.id);

            if play_count == 0 {
                if age_days >= 30.0 {
                    reasons.push(format!(
                        "Unplayed since added {}",
                        format_dormant_span(age_days)
                    ));
                } else {
                    reasons.push("Unplayed in your library".into());
                }
            }

            out.push(ScoredCandidate {
                idx,
                meta: tm,
                score: total,
                reasons,
            });
        }
        out
    }

    fn score_dusty_album_tracks(&self) -> Vec<ScoredCandidate<'_>> {
        let dusty = self.rank_forgotten_albums(12);
        let album_ranks: HashMap<&str, (f32, &Vec<String>)> = dusty
            .iter()
            .map(|a| (a.album.id.as_str(), (a.score, &a.reasons)))
            .collect();

        let mut out = Vec::new();
        for (idx, tm) in self.tracks_meta.iter().enumerate() {
            if self.is_suppressed(tm) {
                continue;
            }
            let Some(ref aid) = tm.track.album_id else {
                continue;
            };
            let Some((al_score, al_reasons)) = album_ranks.get(aid.as_str()) else {
                continue;
            };
            let plays = tm.stats.map(|s| s.play_count).unwrap_or(0);
            let unplayed_bonus = if plays == 0 { 0.8 } else { 0.1 };
            let track_pos_bonus = match tm.track.track_number {
                Some(1..=3) => 0.35, // Prefer strong opening album cuts for tasting
                _ => 0.1,
            };
            let score = *al_score
                + unplayed_bonus
                + track_pos_bonus
                + 0.22 * self.deterministic_jitter(&tm.track.id);
            out.push(ScoredCandidate {
                idx,
                meta: tm,
                score,
                reasons: (*al_reasons).clone(),
            });
        }
        out
    }

    fn score_sonic_neighbors(&self) -> Vec<ScoredCandidate<'_>> {
        // Pick an acoustic anchor: explicit seed track, or user taste centroid, or a deterministic analyzed track
        let anchor_vec = self.taste_acoustic.or_else(|| {
            let analyzed: Vec<usize> = self
                .tracks_meta
                .iter()
                .enumerate()
                .filter(|(_, tm)| tm.acoustic.is_some() && !self.is_suppressed(tm))
                .map(|(i, _)| i)
                .collect();
            if analyzed.is_empty() {
                return None;
            }
            let pick = analyzed[(self.seed as usize) % analyzed.len()];
            self.tracks_meta[pick].acoustic
        });

        let Some(anchor) = anchor_vec else {
            return self.score_hidden_gems();
        };

        let mut out = Vec::new();
        for (idx, tm) in self.tracks_meta.iter().enumerate() {
            if self.is_suppressed(tm) || self.seed_track_idx == Some(idx) {
                continue;
            }
            let Some(vec) = tm.acoustic else { continue };
            let sim = anchor.cosine(&vec);
            let st = tm.stats;
            let skip_pen = st.map(|s| s.skip_count as f32 * 0.8).unwrap_or(0.0);
            let freshness = match st.and_then(|s| s.last_played_at) {
                None => 0.65,
                Some(lp) => 0.55 * (1.0 - (-self.days_since(lp) / self.forgotten_days).exp()),
            };
            let score = sim * 3.2 + freshness - skip_pen + 0.15 * self.deterministic_jitter(&tm.track.id);
            let mut reasons = Vec::new();
            if let Some(rf) = tm.raw_features {
                if let Some(bpm) = rf.bpm {
                    reasons.push(format!("{:.0} BPM · DR {:.0} dB", bpm, rf.dynamic_range_db));
                } else {
                    reasons.push(format!("DR {:.0} dB · {:.0} Hz brightness", rf.dynamic_range_db, rf.spectral_centroid_hz));
                }
                if rf.warmth >= 0.62 {
                    reasons.push("Warm tonal character".into());
                } else if rf.warmth <= 0.35 {
                    reasons.push("Bright, airy texture".into());
                }
            }
            if st.map(|s| s.play_count).unwrap_or(0) == 0 {
                reasons.push("Unplayed sonic neighbor".into());
            }
            out.push(ScoredCandidate {
                idx,
                meta: tm,
                score,
                reasons,
            });
        }
        out
    }

    fn score_deep_dive(&self) -> Vec<ScoredCandidate<'_>> {
        let Some((_, _, track_indices, label_reason)) = self.select_spotlight_cluster() else {
            return self.score_hidden_gems();
        };
        let mut out = Vec::new();
        for idx in track_indices {
            let tm = &self.tracks_meta[idx];
            if self.is_suppressed(tm) {
                continue;
            }
            let plays = tm.stats.map(|s| s.play_count).unwrap_or(0);
            let novelty = if plays == 0 { 1.0 } else { 0.4 };
            let (graph_s, mut reasons) = self.graph_similarity(tm);
            reasons.insert(0, label_reason.clone());
            out.push(ScoredCandidate {
                idx,
                meta: tm,
                score: 1.5 + novelty + graph_s * 0.4 + 0.2 * self.deterministic_jitter(&tm.track.id),
                reasons,
            });
        }
        out
    }

    fn score_fresh_mix(&self) -> Vec<ScoredCandidate<'_>> {
        let mut by_idx: HashMap<usize, ScoredCandidate<'_>> = HashMap::new();
        for c in self.score_hidden_gems() {
            by_idx.insert(c.idx, c);
        }
        for c in self.score_forgotten_favorites() {
            by_idx
                .entry(c.idx)
                .and_modify(|existing| {
                    if c.score > existing.score {
                        existing.score = c.score;
                        existing.reasons = c.reasons.clone();
                    }
                })
                .or_insert(c);
        }
        // Include a touch of acoustic neighbors if available
        for c in self.score_sonic_neighbors() {
            by_idx
                .entry(c.idx)
                .and_modify(|existing| {
                    existing.score += c.score * 0.25;
                })
                .or_insert_with(|| ScoredCandidate {
                    score: c.score * 0.85,
                    ..c
                });
        }
        by_idx.into_values().collect()
    }

    fn score_cold_start_gems(&self) -> Vec<ScoredCandidate<'_>> {
        self.tracks_meta
            .iter()
            .enumerate()
            .filter(|(_, tm)| !self.is_suppressed(tm))
            .map(|(idx, tm)| {
                let age = self.days_since(tm.added_at);
                let mut reasons = Vec::new();
                if let Some(ref g) = tm.genre {
                    reasons.push(format!("{g} selection"));
                } else {
                    reasons.push("Rediscover from your library".into());
                }
                if let Some(rf) = tm.raw_features
                    && let Some(bpm) = rf.bpm
                {
                    reasons.push(format!("{:.0} BPM · DR {:.0} dB", bpm, rf.dynamic_range_db));
                }
                ScoredCandidate {
                    idx,
                    meta: tm,
                    score: 1.0
                        + (age / 180.0).min(1.0)
                        + 0.45 * self.deterministic_jitter(&tm.track.id),
                    reasons,
                }
            })
            .collect()
    }

    /// Maximal Marginal Relevance (MMR) diversity re-ranking:
    /// greedily selects tracks maximizing `lambda * rel - (1 - lambda) * max_sim_to_selected`.
    fn mmr_rerank(
        &self,
        mut pool: Vec<ScoredCandidate<'a>>,
        limit: usize,
        lambda: f32,
        relaxed_artist_cap: bool,
    ) -> Vec<ScoredCandidate<'a>> {
        if pool.is_empty() || limit == 0 {
            return Vec::new();
        }
        pool.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.meta.track.id.cmp(&b.meta.track.id))
        });
        // Bound pool size for fast O(limit * pool) MMR even on huge 50k+ track libraries
        let max_pool = (limit * 12).clamp(120, 400);
        pool.truncate(max_pool);

        let max_rel = pool
            .iter()
            .map(|c| c.score)
            .fold(f32::NEG_INFINITY, f32::max);
        let min_rel = pool
            .iter()
            .map(|c| c.score)
            .fold(f32::INFINITY, f32::min);
        let span = (max_rel - min_rel).max(1e-4);

        let mut selected: Vec<ScoredCandidate<'a>> = Vec::with_capacity(limit.min(pool.len()));
        let mut artist_counts: HashMap<String, usize> = HashMap::new();
        let mut album_counts: HashMap<String, usize> = HashMap::new();
        let max_per_artist = if relaxed_artist_cap { 4 } else { 2 };
        let max_per_album = if relaxed_artist_cap { 3 } else { 2 };

        while selected.len() < limit && !pool.is_empty() {
            let mut best_pos = None;
            let mut best_mmr = f32::NEG_INFINITY;

            for (pos, cand) in pool.iter().enumerate() {
                let rel = (cand.score - min_rel) / span;
                let artist_k = cand
                    .meta
                    .track
                    .artist_id
                    .as_deref()
                    .or(cand.meta.track.artist_name.as_deref());
                let album_k = cand.meta.track.album_id.as_deref();

                let mut max_sim = 0.0f32;
                for prev in &selected {
                    let sim = pairwise_track_similarity(cand.meta, prev.meta);
                    if sim > max_sim {
                        max_sim = sim;
                    }
                }

                // Soft cap penalties so one artist/album never dominates when alternatives exist
                let mut cap_penalty = 0.0f32;
                if let Some(ak) = artist_k
                    && artist_counts.get(ak).copied().unwrap_or(0) >= max_per_artist
                {
                    cap_penalty += 0.65;
                }
                if let Some(alk) = album_k
                    && album_counts.get(alk).copied().unwrap_or(0) >= max_per_album
                {
                    cap_penalty += 0.65;
                }

                let mmr = lambda * rel - (1.0 - lambda) * max_sim - cap_penalty;
                if mmr > best_mmr {
                    best_mmr = mmr;
                    best_pos = Some(pos);
                }
            }

            let chosen = pool.remove(best_pos.unwrap_or(0));
            if let Some(ak) = chosen
                .meta
                .track
                .artist_id
                .as_deref()
                .or(chosen.meta.track.artist_name.as_deref())
            {
                *artist_counts.entry(ak.to_string()).or_insert(0) += 1;
            }
            if let Some(alk) = chosen.meta.track.album_id.as_deref() {
                *album_counts.entry(alk.to_string()).or_insert(0) += 1;
            }
            selected.push(chosen);
        }

        selected
    }

    fn rank_forgotten_albums(&self, limit: usize) -> Vec<DiscoverAlbumPick> {
        let mut tracks_by_album: HashMap<&str, Vec<&TrackMeta<'_>>> = HashMap::new();
        for tm in &self.tracks_meta {
            if let Some(ref aid) = tm.track.album_id {
                tracks_by_album.entry(aid.as_str()).or_default().push(tm);
            }
        }

        let mut picks = Vec::new();
        for album in self.albums {
            let Some(members) = tracks_by_album.get(album.id.as_str()) else {
                continue;
            };
            if members.is_empty() {
                continue;
            }
            let total = members.len();
            let unplayed = members
                .iter()
                .filter(|tm| tm.stats.map(|s| s.play_count).unwrap_or(0) == 0)
                .count();
            let dismissed_all = members.iter().all(|tm| self.is_suppressed(tm));
            if dismissed_all {
                continue;
            }

            let last_played_at = members
                .iter()
                .filter_map(|tm| tm.stats.and_then(|s| s.last_played_at))
                .max();
            let oldest_added = members.iter().map(|tm| tm.added_at).min().unwrap_or(self.now);

            // Skip albums actively played within the last week when play history exists
            if self.has_play_history
                && let Some(lp) = last_played_at
                && self.days_since(lp) < 7.0
                && unplayed == 0
            {
                continue;
            }

            let unplayed_ratio = (unplayed as f32) / (total as f32);
            let dormancy = match last_played_at {
                Some(lp) => 1.0 - (-self.days_since(lp) / self.forgotten_days).exp(),
                None => 0.75 + 0.35 * (1.0 - (-self.days_since(oldest_added) / 90.0).exp()),
            };

            let mut best_graph = 0.0f32;
            let mut reasons = Vec::new();
            if let Some(first) = members.first() {
                let (gs, mut gr) = self.graph_similarity(first);
                best_graph = gs;
                reasons.append(&mut gr);
            }
            if unplayed == total {
                reasons.insert(0, format!("Untouched album ({total} tracks)"));
            } else if let Some(lp) = last_played_at {
                let days = self.days_since(lp);
                reasons.insert(
                    0,
                    format!(
                        "Last played {} · {} unplayed",
                        format_dormant_span(days),
                        unplayed
                    ),
                );
            } else {
                reasons.insert(0, format!("{unplayed} of {total} tracks unplayed"));
            }
            reasons.truncate(2);

            let score = unplayed_ratio * 1.35
                + dormancy * 1.45
                + best_graph * 0.75
                + 0.25 * self.deterministic_jitter(&album.id);

            picks.push(DiscoverAlbumPick {
                album: album.clone(),
                score: (score * 100.0).round() / 100.0,
                reasons,
                unplayed_track_count: unplayed,
                last_played_at,
            });
        }

        picks.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.album.id.cmp(&b.album.id))
        });
        picks.truncate(limit);
        picks
    }

    fn rank_rediscover_artists(&self, limit: usize) -> Vec<DiscoverArtistPick> {
        let mut tracks_by_artist: HashMap<&str, Vec<&TrackMeta<'_>>> = HashMap::new();
        for tm in &self.tracks_meta {
            if let Some(ref aid) = tm.track.artist_id {
                tracks_by_artist.entry(aid.as_str()).or_default().push(tm);
            }
        }

        let mut picks = Vec::new();
        for artist in self.artists {
            let Some(members) = tracks_by_artist.get(artist.id.as_str()) else {
                continue;
            };
            if members.is_empty() || members.iter().all(|tm| self.is_suppressed(tm)) {
                continue;
            }
            let last_played_at = members
                .iter()
                .filter_map(|tm| tm.stats.and_then(|s| s.last_played_at))
                .max();
            let total_plays: u32 = members
                .iter()
                .map(|tm| tm.stats.map(|s| s.play_count).unwrap_or(0))
                .sum();

            // Count distinct albums with zero plays
            let mut album_played: HashMap<&str, bool> = HashMap::new();
            for tm in members {
                if let Some(ref alid) = tm.track.album_id {
                    let played = tm.stats.map(|s| s.play_count > 0).unwrap_or(false);
                    let entry = album_played.entry(alid.as_str()).or_insert(false);
                    *entry = *entry || played;
                }
            }
            let unplayed_album_count = album_played.values().filter(|&&p| !p).count();

            if self.has_play_history
                && let Some(lp) = last_played_at
                && self.days_since(lp) < 7.0
                && unplayed_album_count == 0
            {
                continue;
            }

            let mut reasons = Vec::new();
            let mut score = 0.0f32;
            if let Some(first) = members.first() {
                let (gs, mut gr) = self.graph_similarity(first);
                score += gs * 0.85;
                reasons.append(&mut gr);
            }

            if total_plays == 0 {
                score += 1.25 + (unplayed_album_count.min(4) as f32) * 0.25;
                reasons.insert(
                    0,
                    if unplayed_album_count > 1 {
                        format!("{unplayed_album_count} unplayed albums in your library")
                    } else {
                        "Unplayed artist in your library".into()
                    },
                );
            } else if let Some(lp) = last_played_at {
                let days = self.days_since(lp);
                let dormancy = 1.0 - (-days / self.forgotten_days).exp();
                score += dormancy * 1.8 + (total_plays as f32).ln_1p() * 0.55;
                reasons.insert(0, format!("Quiet for {}", format_dormant_span(days)));
            }
            if unplayed_album_count > 0 && total_plays > 0 {
                reasons.push(format!("{unplayed_album_count} unplayed album(s)"));
            }
            reasons.truncate(2);

            score += 0.25 * self.deterministic_jitter(&artist.id);
            picks.push(DiscoverArtistPick {
                artist: artist.clone(),
                score: (score * 100.0).round() / 100.0,
                reasons,
                unplayed_album_count,
                last_played_at,
            });
        }

        picks.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.artist.id.cmp(&b.artist.id))
        });
        picks.truncate(limit);
        picks
    }

    fn select_spotlight_cluster(&self) -> Option<(String, String, Vec<usize>, String)> {
        let mut clusters: Vec<(String, String, String, Vec<usize>, f32)> = Vec::new();

        // Candidate clusters by record label
        let mut by_label: HashMap<String, (String, Vec<usize>)> = HashMap::new();
        // Candidate clusters by decade + genre
        let mut by_era_genre: HashMap<String, (String, Vec<usize>)> = HashMap::new();
        // Candidate clusters by genre alone (fallback)
        let mut by_genre: HashMap<String, (String, Vec<usize>)> = HashMap::new();

        for (idx, tm) in self.tracks_meta.iter().enumerate() {
            if self.is_suppressed(tm) {
                continue;
            }
            if let Some(ref lbl) = tm.label {
                by_label
                    .entry(norm_key(lbl))
                    .or_insert_with(|| (lbl.clone(), Vec::new()))
                    .1
                    .push(idx);
            }
            if let (Some(dec), Some(g)) = (tm.decade, tm.genre.as_ref()) {
                let display = format!("{dec}s {g}");
                by_era_genre
                    .entry(norm_key(&display))
                    .or_insert_with(|| (display, Vec::new()))
                    .1
                    .push(idx);
            }
            if let Some(ref g) = tm.genre {
                by_genre
                    .entry(norm_key(g))
                    .or_insert_with(|| (g.clone(), Vec::new()))
                    .1
                    .push(idx);
            }
        }

        for (k, (display, idxs)) in by_label {
            if idxs.len() >= 3 {
                let unplayed = idxs
                    .iter()
                    .filter(|&&i| self.tracks_meta[i].stats.map(|s| s.play_count).unwrap_or(0) == 0)
                    .count();
                let aff = self.label_affinity.get(&k).copied().unwrap_or(0.3).ln_1p();
                let score = 1.4
                    + (unplayed as f32 / idxs.len() as f32)
                    + aff * 0.6
                    + 0.4 * self.deterministic_jitter(&display);
                clusters.push((
                    format!("Label Spotlight: {display}"),
                    format!("{} tracks in your shelves ({unplayed} unplayed)", idxs.len()),
                    format!("{display} catalog"),
                    idxs,
                    score,
                ));
            }
        }

        for (_, (display, idxs)) in by_era_genre {
            if idxs.len() >= 3 {
                let unplayed = idxs
                    .iter()
                    .filter(|&&i| self.tracks_meta[i].stats.map(|s| s.play_count).unwrap_or(0) == 0)
                    .count();
                let score = 1.2
                    + (unplayed as f32 / idxs.len() as f32)
                    + 0.4 * self.deterministic_jitter(&display);
                clusters.push((
                    format!("Era Vault: {display}"),
                    format!("{} tracks ({unplayed} unplayed)", idxs.len()),
                    format!("{display} vault"),
                    idxs,
                    score,
                ));
            }
        }

        if clusters.is_empty() {
            for (_, (display, idxs)) in by_genre {
                if idxs.len() >= 2 {
                    let unplayed = idxs
                        .iter()
                        .filter(|&&i| {
                            self.tracks_meta[i].stats.map(|s| s.play_count).unwrap_or(0) == 0
                        })
                        .count();
                    let score = 1.0 + 0.4 * self.deterministic_jitter(&display);
                    clusters.push((
                        format!("Genre Spotlight: {display}"),
                        format!("{} tracks ({unplayed} unplayed)", idxs.len()),
                        format!("{display} spotlight"),
                        idxs,
                        score,
                    ));
                }
            }
        }

        clusters.sort_by(|a, b| b.4.total_cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
        clusters
            .into_iter()
            .next()
            .map(|(title, subtitle, reason, idxs, _)| (title, subtitle, idxs, reason))
    }

    fn build_spotlight(&self, limit: usize) -> Option<DiscoverSpotlight> {
        let (title, subtitle, idxs, reason_tag) = self.select_spotlight_cluster()?;
        let pool: Vec<ScoredCandidate<'_>> = idxs
            .into_iter()
            .map(|idx| {
                let tm = &self.tracks_meta[idx];
                let plays = tm.stats.map(|s| s.play_count).unwrap_or(0);
                let novelty = if plays == 0 { 1.0 } else { 0.45 };
                let mut reasons = vec![reason_tag.clone()];
                if plays == 0 {
                    reasons.push("Unplayed".into());
                }
                ScoredCandidate {
                    idx,
                    meta: tm,
                    score: 1.0 + novelty + 0.3 * self.deterministic_jitter(&tm.track.id),
                    reasons,
                }
            })
            .collect();
        let selected = self.mmr_rerank(pool, limit, 0.72, true);
        let tracks = selected
            .into_iter()
            .map(|c| {
                let st = c.meta.stats;
                let rf = c.meta.raw_features;
                DiscoverTrackPick {
                    track: c.meta.track.clone(),
                    score: (c.score * 100.0).round() / 100.0,
                    reasons: c.reasons,
                    play_count: st.map(|s| s.play_count).unwrap_or(0),
                    last_played_at: st.and_then(|s| s.last_played_at),
                    loved: st.map(|s| s.loved).unwrap_or(false),
                    bpm: rf.and_then(|f| f.bpm),
                    dynamic_range_db: rf.map(|f| (f.dynamic_range_db * 10.0).round() / 10.0),
                }
            })
            .collect();
        Some(DiscoverSpotlight {
            title,
            subtitle,
            tracks,
        })
    }

    fn recommend_autoplay(
        &self,
        req: &AutoplayRecommendationsRequest,
        lb_edges: &[StoredListenBrainzSimilarity],
        effective_seed: u64,
        count: usize,
    ) -> Vec<DiscoverTrackPick> {
        if self.tracks_meta.is_empty() || count == 0 {
            return Vec::new();
        }

        let mut rng = SplitMix64::new(effective_seed);

        let mut used_tracks: HashSet<String> = req.excluded_track_ids.iter().cloned().collect();
        let mut used_artists: HashSet<String> = req
            .excluded_artist_keys
            .iter()
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        let mut seed_artists: HashSet<String> = req
            .seed_artist_keys
            .iter()
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();

        // Resolve chronological user-listened seed tracks (most recent last).
        let id_to_idx: HashMap<&str, usize> = self
            .tracks_meta
            .iter()
            .enumerate()
            .map(|(i, tm)| (tm.track.id.as_str(), i))
            .collect();
        let mut seed_indices: Vec<usize> = Vec::new();
        let mut seen_seed = HashSet::new();
        for tid in req.seed_track_ids.iter().rev() {
            if let Some(&idx) = id_to_idx.get(tid.as_str())
                && seen_seed.insert(idx)
            {
                seed_indices.push(idx);
                used_tracks.insert(self.tracks_meta[idx].track.id.clone());
                if let Some(ak) = canonical_artist_key(self.tracks_meta[idx].track) {
                    seed_artists.insert(ak);
                }
            }
        }
        seed_indices.reverse();

        let acoustic_pool =
            self.score_autoplay_acoustic_pool(&seed_indices, lb_edges, &used_tracks);
        let discover_pool = self.score_autoplay_discover_pool(&used_tracks, &mut rng);

        // Build a randomized ~50/50 interleaved source schedule so both the finished queue's
        // acoustic/sonic vibe and the Discover feed act as strong, randomly mixed signals.
        let mut slots: Vec<AutoplaySource> = Vec::with_capacity(count);
        let has_acoustic = !acoustic_pool.is_empty();
        let has_discover = !discover_pool.is_empty();
        if has_acoustic && has_discover {
            let acoustic_quota = if count == 1 {
                usize::from(rng.next_bool())
            } else {
                let half = count / 2;
                let extra = usize::from(count % 2 == 1 && rng.next_bool());
                (half + extra).clamp(1, count - 1)
            };
            for _ in 0..acoustic_quota {
                slots.push(AutoplaySource::Acoustic);
            }
            for _ in acoustic_quota..count {
                slots.push(AutoplaySource::Discover);
            }
            rng.shuffle(&mut slots);
        } else if has_acoustic {
            slots.resize(count, AutoplaySource::Acoustic);
        } else {
            slots.resize(count, AutoplaySource::Discover);
        }

        let mut selected: Vec<DiscoverTrackPick> = Vec::with_capacity(count);
        let mut last_artist_key: Option<String> = None;

        for preferred in slots {
            let (primary_pool, primary_temp, secondary_pool, secondary_temp) = match preferred {
                AutoplaySource::Acoustic => (&acoustic_pool, 0.78f32, &discover_pool, 1.15f32),
                AutoplaySource::Discover => (&discover_pool, 1.15f32, &acoustic_pool, 0.78f32),
            };

            let picked = self
                .pick_autoplay_slot(
                    primary_pool,
                    primary_temp,
                    secondary_pool,
                    secondary_temp,
                    &used_tracks,
                    &used_artists,
                    &seed_artists,
                    last_artist_key.as_deref(),
                    &mut rng,
                );

            let Some(chosen) = picked else {
                break;
            };

            used_tracks.insert(chosen.meta.track.id.clone());
            if let Some(ak) = canonical_artist_key(chosen.meta.track) {
                used_artists.insert(ak.clone());
                last_artist_key = Some(ak);
            } else {
                last_artist_key = None;
            }
            selected.push(scored_candidate_to_pick(&chosen));
        }

        selected
    }

    #[allow(clippy::too_many_arguments)]
    fn pick_autoplay_slot<'b>(
        &'b self,
        primary_pool: &[ScoredCandidate<'b>],
        primary_temp: f32,
        secondary_pool: &[ScoredCandidate<'b>],
        secondary_temp: f32,
        used_tracks: &HashSet<String>,
        used_artists: &HashSet<String>,
        seed_artists: &HashSet<String>,
        last_artist_key: Option<&str>,
        rng: &mut SplitMix64,
    ) -> Option<ScoredCandidate<'b>> {
        // Tier 1 (ideal): unseen track, unseen artist, and different from the finished queue's artists.
        let tier1 = |c: &ScoredCandidate<'_>| {
            if used_tracks.contains(&c.meta.track.id) {
                return false;
            }
            match canonical_artist_key(c.meta.track) {
                Some(ak) => !used_artists.contains(&ak) && !seed_artists.contains(&ak),
                None => true,
            }
        };
        if let Some(c) = sample_weighted_candidate(primary_pool, tier1, primary_temp, 28, rng) {
            return Some(c);
        }
        if let Some(c) = sample_weighted_candidate(secondary_pool, tier1, secondary_temp, 28, rng) {
            return Some(c);
        }
        if let Some(c) = self.sample_any_library_track(
            |tm| {
                if self.is_suppressed(tm) || used_tracks.contains(&tm.track.id) {
                    return false;
                }
                match canonical_artist_key(tm.track) {
                    Some(ak) => !used_artists.contains(&ak) && !seed_artists.contains(&ak),
                    None => true,
                }
            },
            "Discover · Library exploration",
            rng,
        ) {
            return Some(c);
        }

        // Tier 2 (small library): allow seed artists once all non-seed artists are used,
        // while STILL keeping every auto-queued artist strictly unique.
        let tier2 = |c: &ScoredCandidate<'_>| {
            if used_tracks.contains(&c.meta.track.id) {
                return false;
            }
            match canonical_artist_key(c.meta.track) {
                Some(ak) => !used_artists.contains(&ak),
                None => true,
            }
        };
        if let Some(c) = sample_weighted_candidate(primary_pool, tier2, primary_temp, 28, rng) {
            return Some(c);
        }
        if let Some(c) = sample_weighted_candidate(secondary_pool, tier2, secondary_temp, 28, rng) {
            return Some(c);
        }
        if let Some(c) = self.sample_any_library_track(
            |tm| {
                if self.is_suppressed(tm) || used_tracks.contains(&tm.track.id) {
                    return false;
                }
                match canonical_artist_key(tm.track) {
                    Some(ak) => !used_artists.contains(&ak),
                    None => true,
                }
            },
            "Discover · Library exploration",
            rng,
        ) {
            return Some(c);
        }

        // Tier 3 (every artist in the library has already appeared in this autoplay session):
        // avoid back-to-back duplicate artists when possible, then fall back to any unqueued track.
        let tier3_no_repeat_last = |c: &ScoredCandidate<'_>| {
            if used_tracks.contains(&c.meta.track.id) {
                return false;
            }
            match (canonical_artist_key(c.meta.track), last_artist_key) {
                (Some(ak), Some(last)) => ak != last,
                _ => true,
            }
        };
        if let Some(c) =
            sample_weighted_candidate(primary_pool, tier3_no_repeat_last, primary_temp, 28, rng)
        {
            return Some(c);
        }
        if let Some(c) =
            sample_weighted_candidate(secondary_pool, tier3_no_repeat_last, secondary_temp, 28, rng)
        {
            return Some(c);
        }
        if let Some(c) = self.sample_any_library_track(
            |tm| {
                if self.is_suppressed(tm) || used_tracks.contains(&tm.track.id) {
                    return false;
                }
                match (canonical_artist_key(tm.track), last_artist_key) {
                    (Some(ak), Some(last)) => ak != last,
                    _ => true,
                }
            },
            "Discover · Library exploration",
            rng,
        ) {
            return Some(c);
        }

        self.sample_any_library_track(
            |tm| !self.is_suppressed(tm) && !used_tracks.contains(&tm.track.id),
            "Discover · Library exploration",
            rng,
        )
    }

    fn sample_any_library_track(
        &self,
        predicate: impl Fn(&TrackMeta<'_>) -> bool,
        reason: &str,
        rng: &mut SplitMix64,
    ) -> Option<ScoredCandidate<'_>> {
        let mut chosen_idx: Option<usize> = None;
        let mut seen = 0u64;
        for (idx, tm) in self.tracks_meta.iter().enumerate() {
            if !predicate(tm) {
                continue;
            }
            seen += 1;
            if rng.next_usize(seen as usize) == 0 {
                chosen_idx = Some(idx);
            }
        }
        chosen_idx.map(|idx| ScoredCandidate {
            idx,
            meta: &self.tracks_meta[idx],
            score: 1.0,
            reasons: vec![reason.to_string()],
        })
    }

    /// Pool 1: Tracks acoustically & sonically similar to what the user just listened to before
    /// their queue finished (reusing `AcousticVec` cosine similarity + session metadata graph).
    fn score_autoplay_acoustic_pool(
        &self,
        seed_indices: &[usize],
        lb_edges: &[StoredListenBrainzSimilarity],
        excluded_tracks: &HashSet<String>,
    ) -> Vec<ScoredCandidate<'_>> {
        let mut acoustic_sum = [0.0f32; 7];
        let mut acoustic_weight = 0.0f32;
        let mut last_seed_acoustic: Option<AcousticVec> = None;

        let mut session_genres: HashMap<String, f32> = HashMap::new();
        let mut session_tags: HashMap<String, f32> = HashMap::new();
        let mut session_labels: HashMap<String, f32> = HashMap::new();
        let mut session_composers: HashMap<String, f32> = HashMap::new();
        let mut session_decades: HashMap<i32, f32> = HashMap::new();
        let mut session_mbids: HashMap<String, (f32, String)> = HashMap::new();

        let total_seeds = seed_indices.len();
        for (pos, &sidx) in seed_indices.iter().enumerate() {
            let tm = &self.tracks_meta[sidx];
            // Recency decay: final track in the user's queue has weight 1.0, earlier tracks 0.78^age.
            let age = (total_seeds - 1 - pos) as i32;
            let w = 0.78f32.powi(age.min(12));
            if let Some(vec) = tm.acoustic {
                for k in 0..7 {
                    acoustic_sum[k] += vec.0[k] * w;
                }
                acoustic_weight += w;
                last_seed_acoustic = Some(vec);
            }
            if let Some(ref g) = tm.genre {
                *session_genres.entry(norm_key(g)).or_insert(0.0) += w;
            }
            for tag in &tm.tags {
                let idf = self.tag_idf.get(tag).copied().unwrap_or(1.0);
                *session_tags.entry(tag.clone()).or_insert(0.0) += w * idf;
            }
            if let Some(ref lbl) = tm.label {
                *session_labels.entry(norm_key(lbl)).or_insert(0.0) += w;
            }
            if let Some(ref comp) = tm.composer {
                *session_composers.entry(norm_key(comp)).or_insert(0.0) += w;
            }
            if let Some(dec) = tm.decade {
                *session_decades.entry(dec).or_insert(0.0) += w;
            }
            if let Some(ref mbid) = tm.artist_mbid {
                let name = tm
                    .track
                    .artist_name
                    .clone()
                    .unwrap_or_else(|| "your queue".into());
                session_mbids
                    .entry(mbid.clone())
                    .and_modify(|e| e.0 += w)
                    .or_insert((w, name));
            }
        }

        let session_acoustic = if acoustic_weight > 0.0 {
            let mut mean = [0.0f32; 7];
            for k in 0..7 {
                mean[k] = acoustic_sum[k] / acoustic_weight;
            }
            Some(AcousticVec(mean))
        } else {
            self.taste_acoustic
        };

        let mut session_lb_boost: HashMap<String, (f32, String)> = HashMap::new();
        if !session_mbids.is_empty() {
            for edge in lb_edges {
                let Some((sw, src_name)) = session_mbids.get(&edge.source_artist_mbid) else {
                    continue;
                };
                let strength = (sw.ln_1p() * edge.score).clamp(0.0, 3.5);
                session_lb_boost
                    .entry(edge.similar_artist_mbid.clone())
                    .and_modify(|e| {
                        if strength > e.0 {
                            *e = (strength, src_name.clone());
                        }
                    })
                    .or_insert_with(|| (strength, src_name.clone()));
            }
        }

        let has_session_metadata = !session_genres.is_empty()
            || !session_tags.is_empty()
            || !session_labels.is_empty()
            || !session_composers.is_empty()
            || !session_decades.is_empty()
            || !session_lb_boost.is_empty();

        if session_acoustic.is_none() && !has_session_metadata {
            return self
                .score_sonic_neighbors()
                .into_iter()
                .filter(|c| !excluded_tracks.contains(&c.meta.track.id))
                .collect();
        }

        let mut out = Vec::new();
        for (idx, tm) in self.tracks_meta.iter().enumerate() {
            if self.is_suppressed(tm) || excluded_tracks.contains(&tm.track.id) {
                continue;
            }

            let mut score = 0.0f32;
            let mut reasons = Vec::new();
            let mut matched_acoustic = false;

            if let (Some(anchor), Some(cand_vec)) = (session_acoustic, tm.acoustic) {
                let centroid_sim = anchor.cosine(&cand_vec);
                let last_sim = last_seed_acoustic
                    .map(|l| l.cosine(&cand_vec))
                    .unwrap_or(centroid_sim);
                let sim = 0.65 * centroid_sim + 0.35 * last_sim;
                if sim >= 0.70 {
                    matched_acoustic = true;
                    score += ((sim - 0.70) / 0.30).clamp(0.0, 1.0) * 4.4;
                    if let Some(rf) = tm.raw_features {
                        if let Some(bpm) = rf.bpm {
                            reasons.push(format!(
                                "Acoustic match · {:.0} BPM · DR {:.0} dB",
                                bpm, rf.dynamic_range_db
                            ));
                        } else {
                            reasons.push(format!(
                                "Acoustic match · DR {:.0} dB",
                                rf.dynamic_range_db
                            ));
                        }
                    } else {
                        reasons.push("Acoustic match to your queue".into());
                    }
                }
            }

            // Session metadata & collaborative filtering similarity
            let mut meta_score = 0.0f32;
            if let Some(ref mbid) = tm.artist_mbid
                && let Some((boost, src_name)) = session_lb_boost.get(mbid)
            {
                meta_score += boost * 1.1;
                reasons.push(format!("Similar to {src_name}"));
            }
            if !tm.tags.is_empty() && !session_tags.is_empty() {
                let mut tag_sum = 0.0f32;
                let mut best_tag: Option<(&str, f32)> = None;
                for tag in &tm.tags {
                    if let Some(&w) = session_tags.get(tag) {
                        let idf = self.tag_idf.get(tag).copied().unwrap_or(1.0);
                        let contrib = w.ln_1p() * idf;
                        tag_sum += contrib;
                        if best_tag.is_none_or(|(_, bw)| contrib > bw) {
                            best_tag = Some((tag.as_str(), contrib));
                        }
                    }
                }
                if tag_sum > 0.1 {
                    meta_score += (tag_sum * 0.25).min(1.6);
                    if reasons.is_empty()
                        && let Some((bt, _)) = best_tag
                    {
                        reasons.push(format!("Similar vibe · {bt}"));
                    }
                }
            }
            if let Some(ref g) = tm.genre
                && let Some(&gw) = session_genres.get(&norm_key(g))
            {
                meta_score += gw.ln_1p() * 0.55;
                if reasons.is_empty() {
                    reasons.push(format!("Matching {g} vibe"));
                }
            }
            if let Some(ref lbl) = tm.label
                && let Some(&lw) = session_labels.get(&norm_key(lbl))
            {
                meta_score += lw.ln_1p() * 0.45;
                if reasons.is_empty() {
                    reasons.push(format!("Same label · {lbl}"));
                }
            }
            if let Some(ref comp) = tm.composer
                && let Some(&cw) = session_composers.get(&norm_key(comp))
            {
                meta_score += cw.ln_1p() * 0.45;
            }
            if let Some(dec) = tm.decade
                && let Some(&dw) = session_decades.get(&dec)
            {
                meta_score += dw.ln_1p() * 0.25;
            }

            if !matched_acoustic && meta_score < 0.25 {
                continue;
            }

            let st = tm.stats;
            let skip_pen = st.map(|s| s.skip_count as f32 * 0.85).unwrap_or(0.0);
            let freshness = match st.and_then(|s| s.last_played_at) {
                None => 0.55,
                Some(lp) => 0.45 * (1.0 - (-self.days_since(lp) / self.forgotten_days).exp()),
            };
            let total = score + meta_score + freshness - skip_pen;
            if reasons.is_empty() {
                reasons.push("Similar to your recent queue".into());
            }

            out.push(ScoredCandidate {
                idx,
                meta: tm,
                score: total,
                reasons,
            });
        }

        out
    }

    /// Pool 2: Discover feed candidates combining random cuts from albums not listened to
    /// recently, Hidden Gems, Forgotten Favorites, and Rediscover Artists.
    fn score_autoplay_discover_pool(
        &self,
        excluded_tracks: &HashSet<String>,
        rng: &mut SplitMix64,
    ) -> Vec<ScoredCandidate<'_>> {
        let mut by_idx: HashMap<usize, ScoredCandidate<'_>> = HashMap::new();

        // Random tracks from dormant / untouched albums (Discover "Dusty Albums").
        let forgotten_albums = self.rank_forgotten_albums(48);
        if !forgotten_albums.is_empty() {
            let mut tracks_by_album: HashMap<&str, Vec<usize>> = HashMap::new();
            for (idx, tm) in self.tracks_meta.iter().enumerate() {
                if self.is_suppressed(tm) || excluded_tracks.contains(&tm.track.id) {
                    continue;
                }
                if let Some(ref aid) = tm.track.album_id {
                    tracks_by_album.entry(aid.as_str()).or_default().push(idx);
                }
            }

            for al_pick in forgotten_albums {
                let Some(mut idxs) = tracks_by_album.remove(al_pick.album.id.as_str()) else {
                    continue;
                };
                if idxs.is_empty() {
                    continue;
                }
                // Pick up to 2 random tracks from each dormant/unplayed album (preferring unplayed).
                rng.shuffle(&mut idxs);
                idxs.sort_by_key(|&i| {
                    usize::from(self.tracks_meta[i].stats.map(|s| s.play_count).unwrap_or(0) > 0)
                });
                let base_reason = al_pick
                    .reasons
                    .first()
                    .map(|r| format!("Discover · {r}"))
                    .unwrap_or_else(|| "Discover · Album not played recently".into());
                for idx in idxs.into_iter().take(2) {
                    let tm = &self.tracks_meta[idx];
                    let plays = tm.stats.map(|s| s.play_count).unwrap_or(0);
                    let unplayed_bonus = if plays == 0 { 0.65 } else { 0.15 };
                    let score = al_pick.score * 1.15 + unplayed_bonus;
                    by_idx.insert(
                        idx,
                        ScoredCandidate {
                            idx,
                            meta: tm,
                            score,
                            reasons: vec![base_reason.clone()],
                        },
                    );
                }
            }
        }

        // Discover Hidden Gems (unplayed / overlooked cuts linked to library taste).
        for mut c in self.score_hidden_gems() {
            if excluded_tracks.contains(&c.meta.track.id) {
                continue;
            }
            if let Some(first) = c.reasons.first_mut()
                && !first.starts_with("Discover")
            {
                *first = format!("Discover · {first}");
            }
            by_idx
                .entry(c.idx)
                .and_modify(|existing| {
                    if c.score > existing.score {
                        existing.score = c.score;
                        existing.reasons = c.reasons.clone();
                    }
                })
                .or_insert(c);
        }

        // Discover Forgotten Favorites (enjoyed before, now quiet).
        for mut c in self.score_forgotten_favorites() {
            if excluded_tracks.contains(&c.meta.track.id) {
                continue;
            }
            if let Some(first) = c.reasons.first_mut()
                && !first.starts_with("Discover")
            {
                *first = format!("Discover · {first}");
            }
            by_idx
                .entry(c.idx)
                .and_modify(|existing| {
                    if c.score > existing.score {
                        existing.score = c.score;
                        existing.reasons = c.reasons.clone();
                    }
                })
                .or_insert(c);
        }

        // Random cut from Rediscover Artists (dormant/unplayed artists in the library).
        let rediscover_artists = self.rank_rediscover_artists(28);
        if !rediscover_artists.is_empty() {
            let mut tracks_by_artist: HashMap<&str, Vec<usize>> = HashMap::new();
            for (idx, tm) in self.tracks_meta.iter().enumerate() {
                if self.is_suppressed(tm) || excluded_tracks.contains(&tm.track.id) {
                    continue;
                }
                if let Some(ref aid) = tm.track.artist_id {
                    tracks_by_artist.entry(aid.as_str()).or_default().push(idx);
                }
            }
            for ar_pick in rediscover_artists {
                let Some(mut idxs) = tracks_by_artist.remove(ar_pick.artist.id.as_str()) else {
                    continue;
                };
                if idxs.is_empty() {
                    continue;
                }
                rng.shuffle(&mut idxs);
                let idx = idxs[0];
                let tm = &self.tracks_meta[idx];
                let reason = ar_pick
                    .reasons
                    .first()
                    .map(|r| format!("Discover · {r}"))
                    .unwrap_or_else(|| "Discover · Rediscover artist".into());
                by_idx.entry(idx).or_insert(ScoredCandidate {
                    idx,
                    meta: tm,
                    score: ar_pick.score * 1.05,
                    reasons: vec![reason],
                });
            }
        }

        // Cold-start fallback for brand-new libraries with zero play history.
        if by_idx.is_empty() {
            for mut c in self.score_cold_start_gems() {
                if excluded_tracks.contains(&c.meta.track.id) {
                    continue;
                }
                if let Some(first) = c.reasons.first_mut()
                    && !first.starts_with("Discover")
                {
                    *first = format!("Discover · {first}");
                }
                by_idx.insert(c.idx, c);
            }
        }

        by_idx.into_values().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoplaySource {
    Acoustic,
    Discover,
}

static AUTOPLAY_SEED_SEQ: AtomicU64 = AtomicU64::new(1);

fn fresh_autoplay_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    let seq = AUTOPLAY_SEED_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut z = nanos ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let out = z ^ (z >> 31);
    if out == 0 { 0x9E37_79B9_7F4A_7C15 } else { out }
}

/// Fast non-cryptographic SplitMix64 PRNG for randomized Autoplay mixing and sampling.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn next_usize(&mut self, upper_exclusive: usize) -> usize {
        if upper_exclusive <= 1 {
            0
        } else {
            (self.next_u64() as usize) % upper_exclusive
        }
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.next_usize(i + 1);
            slice.swap(i, j);
        }
    }
}

fn scored_candidate_to_pick(c: &ScoredCandidate<'_>) -> DiscoverTrackPick {
    let st = c.meta.stats;
    let rf = c.meta.raw_features;
    let mut reasons = c.reasons.clone();
    reasons.truncate(3);
    if reasons.is_empty() {
        reasons.push("Selected from your library".into());
    }
    DiscoverTrackPick {
        track: c.meta.track.clone(),
        score: (c.score * 100.0).round() / 100.0,
        reasons,
        play_count: st.map(|s| s.play_count).unwrap_or(0),
        last_played_at: st.and_then(|s| s.last_played_at),
        loved: st.map(|s| s.loved).unwrap_or(false),
        bpm: rf.and_then(|f| f.bpm),
        dynamic_range_db: rf.map(|f| (f.dynamic_range_db * 10.0).round() / 10.0),
    }
}

/// Temperature-scaled softmax weighted-random sample from the top-`top_k` eligible candidates.
fn sample_weighted_candidate<'a>(
    pool: &[ScoredCandidate<'a>],
    predicate: impl Fn(&ScoredCandidate<'a>) -> bool,
    temperature: f32,
    top_k: usize,
    rng: &mut SplitMix64,
) -> Option<ScoredCandidate<'a>> {
    let mut eligible: Vec<(&ScoredCandidate<'a>, u64)> = pool
        .iter()
        .filter(|c| predicate(c))
        .map(|c| (c, rng.next_u64()))
        .collect();
    if eligible.is_empty() {
        return None;
    }
    eligible.sort_by(|a, b| b.0.score.total_cmp(&a.0.score).then_with(|| a.1.cmp(&b.1)));
    eligible.truncate(top_k.max(1));

    let max_score = eligible[0].0.score;
    let temp = temperature.max(0.15);
    let mut total_w = 0.0f32;
    let mut weights = Vec::with_capacity(eligible.len());
    for (c, _) in &eligible {
        let w = ((c.score - max_score) / temp).clamp(-12.0, 0.0).exp().max(1e-4);
        total_w += w;
        weights.push(w);
    }

    let mut target = rng.next_f32() * total_w;
    let mut chosen = eligible[0].0;
    for ((c, _), w) in eligible.iter().zip(weights) {
        target -= w;
        if target <= 0.0 {
            chosen = *c;
            break;
        }
    }

    Some(ScoredCandidate {
        idx: chosen.idx,
        meta: chosen.meta,
        score: chosen.score,
        reasons: chosen.reasons.clone(),
    })
}

/// Pairwise similarity in `0.0..=1.0` used by MMR to avoid repetitive consecutive picks.
fn pairwise_track_similarity(a: &TrackMeta<'_>, b: &TrackMeta<'_>) -> f32 {
    let mut sim = 0.0f32;
    if a.track.album_id.is_some() && a.track.album_id == b.track.album_id {
        sim += 0.55;
    }
    if a.track.artist_id.is_some() && a.track.artist_id == b.track.artist_id {
        sim += 0.45;
    }
    if !a.tags.is_empty() && !b.tags.is_empty() {
        let overlap = a.tags.iter().filter(|t| b.tags.contains(t)).count();
        let union = (a.tags.len() + b.tags.len()).saturating_sub(overlap).max(1);
        sim += 0.25 * (overlap as f32 / union as f32);
    }
    if let (Some(va), Some(vb)) = (a.acoustic, b.acoustic) {
        sim += 0.20 * va.cosine(&vb);
    }
    sim.clamp(0.0, 1.0)
}

fn format_dormant_span(days: f32) -> String {
    if days >= 365.0 {
        let yrs = (days / 365.0).round().max(1.0) as u32;
        if yrs == 1 {
            "1 year".into()
        } else {
            format!("{yrs} years")
        }
    } else if days >= 30.0 {
        let mos = (days / 30.0).round().max(1.0) as u32;
        if mos == 1 {
            "1 month".into()
        } else {
            format!("{mos} months")
        }
    } else if days >= 1.0 {
        let d = days.round().max(1.0) as u32;
        if d == 1 {
            "1 day".into()
        } else {
            format!("{d} days")
        }
    } else {
        "today".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Query, routing::get};
    use resonance_core::{ArtistEnrichmentRecord, AudioCodec};
    use resonance_db::{PlayEventInput, UpsertTrackInput};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[allow(clippy::too_many_arguments)]
    async fn seed_track(
        db: &Database,
        title: &str,
        album: &str,
        artist: &str,
        genre: &str,
        label: Option<&str>,
        year: i32,
        path: &str,
    ) -> (String, Track) {
        let (id, _) = db
            .upsert_track(&UpsertTrackInput {
                title: title.into(),
                album_title: Some(album.into()),
                artist_name: Some(artist.into()),
                album_artist_name: Some(artist.into()),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 240_000,
                composer: None,
                genre: Some(genre.into()),
                year: Some(year),
                label: label.map(str::to_string),
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: 96_000,
                bit_depth: 24,
                channels: 2,
                file_path: path.into(),
                file_size_bytes: 40_000_000,
                file_modified_at: 1_700_000_000,
                content_hash: None,
                artwork_id: None,
            })
            .await
            .unwrap();
        let t = db.get_track(&id).await.unwrap();
        (id, t)
    }

    #[tokio::test]
    async fn test_forgotten_favorites_and_skip_and_dismiss_filtering() {
        let db = Database::connect_in_memory().await.unwrap();
        let now = Utc::now().timestamp();
        let days_ago = |d: i64| now - d * 86_400;

        let (id_dormant, _) = seed_track(
            &db,
            "Dormant Gem",
            "Old Record",
            "Artist A",
            "Jazz",
            Some("Blue Note"),
            1965,
            "/music/dormant.flac",
        )
        .await;
        let (id_recent, _) = seed_track(
            &db,
            "Played Yesterday",
            "New Record",
            "Artist B",
            "Jazz",
            Some("Blue Note"),
            2022,
            "/music/recent.flac",
        )
        .await;
        let (id_skipped, _) = seed_track(
            &db,
            "Always Skipped",
            "Skip Record",
            "Artist C",
            "Pop",
            None,
            2010,
            "/music/skipped.flac",
        )
        .await;

        // Dormant Gem: finished 4 times, 180 days ago
        for i in 0..4 {
            db.record_play_event(&PlayEventInput {
                track_id: id_dormant.clone(),
                zone_id: Some("z1".into()),
                started_at: days_ago(180 + i),
                ended_at: days_ago(180 + i) + 235,
                listened_ms: 235_000,
                track_duration_ms: 240_000,
                completed: true,
                skipped_early: false,
                explicit_start: true,
            })
            .await
            .unwrap();
        }
        // Recent track: played 4 times yesterday
        for i in 0..4 {
            db.record_play_event(&PlayEventInput {
                track_id: id_recent.clone(),
                zone_id: Some("z1".into()),
                started_at: days_ago(1) - i * 300,
                ended_at: days_ago(1) - i * 300 + 235,
                listened_ms: 235_000,
                track_duration_ms: 240_000,
                completed: true,
                skipped_early: false,
                explicit_start: true,
            })
            .await
            .unwrap();
        }
        // Skipped track: 1 play + 3 early skips
        db.record_play_event(&PlayEventInput {
            track_id: id_skipped.clone(),
            zone_id: Some("z1".into()),
            started_at: days_ago(120),
            ended_at: days_ago(120) + 120,
            listened_ms: 120_000,
            track_duration_ms: 240_000,
            completed: false,
            skipped_early: false,
            explicit_start: false,
        })
        .await
        .unwrap();
        for i in 0..3 {
            db.record_play_event(&PlayEventInput {
                track_id: id_skipped.clone(),
                zone_id: Some("z1".into()),
                started_at: days_ago(100 + i),
                ended_at: days_ago(100 + i) + 8,
                listened_ms: 8_000,
                track_duration_ms: 240_000,
                completed: false,
                skipped_early: true,
                explicit_start: false,
            })
            .await
            .unwrap();
        }

        let engine = DiscoverEngine::new(db.clone(), DiscoverConfig::default());
        let ov = engine
            .generate_overview(DiscoverLens::ForgottenFavorites, 10, Some(42), None)
            .await
            .unwrap();
        assert!(!ov.mix.tracks.is_empty());
        assert_eq!(ov.mix.tracks[0].track.id, id_dormant);
        assert!(
            !ov.mix.tracks.iter().any(|p| p.track.id == id_skipped),
            "repeatedly skipped track must not surface as a Forgotten Favorite"
        );

        // Dismissing dormant gem removes it from recommendations
        engine
            .record_feedback(&id_dormant, DiscoverFeedbackAction::Dismiss, None)
            .await
            .unwrap();
        let ov2 = engine
            .generate_overview(DiscoverLens::ForgottenFavorites, 10, Some(42), None)
            .await
            .unwrap();
        assert!(!ov2.mix.tracks.iter().any(|p| p.track.id == id_dormant));
    }

    #[tokio::test]
    async fn test_opt_in_listenbrainz_similarity_and_caching() {
        let db = Database::connect_in_memory().await.unwrap();
        let now = Utc::now().timestamp();

        let (id_fav, t_fav) = seed_track(
            &db,
            "Favorite Cut",
            "Fav Album",
            "Miles Davis",
            "Jazz",
            Some("Columbia"),
            1959,
            "/music/fav.flac",
        )
        .await;
        let (id_match, t_match) = seed_track(
            &db,
            "Unplayed Connected Gem",
            "Waltz for Debby",
            "Bill Evans",
            "Acoustic",
            Some("Riverside"),
            1961,
            "/music/bill.flac",
        )
        .await;
        let (_id_unrelated, _) = seed_track(
            &db,
            "Unrelated Track",
            "Other Album",
            "Random Band",
            "Metal",
            Some("Other"),
            2005,
            "/music/other.flac",
        )
        .await;

        // Attach MusicBrainz artist IDs via artist_enrichment
        db.upsert_artist_enrichment(&ArtistEnrichmentRecord {
            artist_id: t_fav.artist_id.clone().unwrap(),
            musicbrainz_artist_id: Some("mbid-miles".into()),
            artist_bio: None,
            artist_type: Some("Person".into()),
            area: Some("United States".into()),
            life_span: None,
            disambiguation: None,
            tags: vec!["jazz".into()],
            enriched_at: now,
        })
        .await
        .unwrap();
        db.upsert_artist_enrichment(&ArtistEnrichmentRecord {
            artist_id: t_match.artist_id.clone().unwrap(),
            musicbrainz_artist_id: Some("mbid-bill".into()),
            artist_bio: None,
            artist_type: Some("Person".into()),
            area: Some("United States".into()),
            life_span: None,
            disambiguation: None,
            tags: vec!["piano".into()],
            enriched_at: now,
        })
        .await
        .unwrap();

        // User loved and played Miles Davis heavily
        db.set_track_discover_feedback(&id_fav, DiscoverFeedbackAction::Love, None)
            .await
            .unwrap();
        db.record_play_event(&PlayEventInput {
            track_id: id_fav.clone(),
            zone_id: None,
            started_at: now - 5 * 86_400,
            ended_at: now - 5 * 86_400 + 235,
            listened_ms: 235_000,
            track_duration_ms: 240_000,
            completed: true,
            skipped_early: false,
            explicit_start: true,
        })
        .await
        .unwrap();

        // Boot a local mock ListenBrainz Labs HTTP server and count hits
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let app = Router::new().route(
            "/similar-artists/json",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let hits_inner = Arc::clone(&hits_clone);
                async move {
                    hits_inner.fetch_add(1, Ordering::SeqCst);
                    if params.get("artist_mbids").map(String::as_str) == Some("mbid-miles") {
                        axum::Json(serde_json::json!([
                            { "artist_mbid": "mbid-bill", "name": "Bill Evans", "score": 420.0 }
                        ]))
                    } else {
                        axum::Json(serde_json::json!([]))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut cfg = DiscoverConfig {
            listenbrainz_labs_base_url: format!("http://{addr}"),
            ..DiscoverConfig::default()
        };
        assert!(!cfg.enable_listenbrainz_similarity, "must be opt-in");

        let engine = DiscoverEngine::new(db.clone(), cfg.clone());

        let _ = engine
            .generate_overview(DiscoverLens::HiddenGems, 10, Some(7), None)
            .await
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        cfg.enable_listenbrainz_similarity = true;
        engine.update_config(cfg).await.unwrap();
        let ov = engine
            .generate_overview(DiscoverLens::HiddenGems, 10, Some(7), None)
            .await
            .unwrap();
        let calls_after_first = hits.load(Ordering::SeqCst);
        assert!(calls_after_first >= 1);
        assert_eq!(ov.mix.tracks[0].track.id, id_match);
        assert!(
            ov.mix.tracks[0]
                .reasons
                .iter()
                .any(|r| r.contains("ListenBrainz")),
            "expected ListenBrainz reason, got {:?}",
            ov.mix.tracks[0].reasons
        );

        let _ = engine
            .generate_overview(DiscoverLens::HiddenGems, 10, Some(8), None)
            .await
            .unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            calls_after_first,
            "settled MBIDs must be served from SQLite cache without refetching"
        );
    }

    #[tokio::test]
    async fn test_mmr_diversity_prevents_single_artist_monopoly() {
        let db = Database::connect_in_memory().await.unwrap();
        // 8 tracks by Artist Alpha on the same album, plus 4 tracks by other artists
        for i in 1..=8 {
            seed_track(
                &db,
                &format!("Alpha Track {i}"),
                "Alpha Album",
                "Artist Alpha",
                "Ambient",
                Some("ECM"),
                1990,
                &format!("/music/alpha_{i}.flac"),
            )
            .await;
        }
        for (i, artist) in ["Artist Beta", "Artist Gamma", "Artist Delta", "Artist Epsilon"]
            .iter()
            .enumerate()
        {
            seed_track(
                &db,
                &format!("Other Track {i}"),
                &format!("Album {i}"),
                artist,
                "Ambient",
                Some("ECM"),
                1992,
                &format!("/music/other_{i}.flac"),
            )
            .await;
        }

        let engine = DiscoverEngine::new(db, DiscoverConfig::default());
        let ov = engine
            .generate_overview(DiscoverLens::HiddenGems, 6, Some(99), None)
            .await
            .unwrap();
        assert_eq!(ov.mix.tracks.len(), 6);
        let alpha_count = ov
            .mix
            .tracks
            .iter()
            .filter(|p| p.track.artist_name.as_deref() == Some("Artist Alpha"))
            .count();
        assert!(
            alpha_count <= 2,
            "MMR diversity should cap a single artist at <= 2 in top 6, got {alpha_count}"
        );
    }

    #[tokio::test]
    async fn test_discover_overview_cache_invalidation_and_single_flight() {
        let db = Database::connect_in_memory().await.unwrap();
        for i in 1..=12 {
            seed_track(
                &db,
                &format!("Cache Track {i}"),
                &format!("Cache Album {}", i % 4),
                &format!("Cache Artist {}", i % 6),
                "Jazz",
                Some("Blue Note"),
                1965,
                &format!("/music/cache_{i}.flac"),
            )
            .await;
        }

        let engine = Arc::new(DiscoverEngine::new(db.clone(), DiscoverConfig::default()));

        // 8 concurrent identical requests coalesce via single-flight and return identical results.
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let eng = Arc::clone(&engine);
            tasks.push(tokio::spawn(async move {
                eng.generate_overview_with_refresh(
                    DiscoverLens::HiddenGems,
                    8,
                    Some(777),
                    None,
                    false,
                )
                .await
                .unwrap()
            }));
        }
        let mut overviews = Vec::new();
        for t in tasks {
            overviews.push(t.await.unwrap());
        }
        let first_ts = overviews[0].generated_at;
        let first_ids: Vec<String> = overviews[0]
            .mix
            .tracks
            .iter()
            .map(|p| p.track.id.clone())
            .collect();
        for ov in &overviews[1..] {
            assert_eq!(ov.generated_at, first_ts);
            let ids: Vec<String> = ov.mix.tracks.iter().map(|p| p.track.id.clone()).collect();
            assert_eq!(ids, first_ids);
        }
        assert_eq!(overviews[0].telemetry_summary.total_tracks, 12);

        // Mutating the library bumps db.library_version(), automatically invalidating the cache.
        seed_track(
            &db,
            "Brand New Addition",
            "New Album",
            "New Artist",
            "Jazz",
            Some("Blue Note"),
            2025,
            "/music/cache_new.flac",
        )
        .await;
        let refreshed = engine
            .generate_overview_with_refresh(DiscoverLens::HiddenGems, 8, Some(777), None, false)
            .await
            .unwrap();
        assert_eq!(
            refreshed.telemetry_summary.total_tracks, 13,
            "cache must automatically invalidate when Database::library_version() changes"
        );

        // Explicit force_refresh bypasses the warm cache without error.
        let forced = engine
            .generate_overview_with_refresh(DiscoverLens::HiddenGems, 8, Some(777), None, true)
            .await
            .unwrap();
        assert_eq!(forced.telemetry_summary.total_tracks, 13);
    }

    #[tokio::test]
    async fn test_autoplay_blends_acoustic_neighbors_and_discover_feed_with_strict_artist_uniqueness()
    {
        let db = Database::connect_in_memory().await.unwrap();
        let now = Utc::now().timestamp();
        let days_ago = |d: i64| now - d * 86_400;

        // User's finished queue: 2 warm acoustic jazz tracks by "Seed Quartet".
        let mut seed_ids = Vec::new();
        for i in 0..2 {
            let (id, _) = seed_track(
                &db,
                &format!("Seed Track {i}"),
                "Seed Album",
                "Seed Quartet",
                "Jazz",
                Some("ECM"),
                1978,
                &format!("/music/ap_seed_{i}.flac"),
            )
            .await;
            db.upsert_track_audio_features(&TrackAudioFeatures {
                track_id: id.clone(),
                bpm: Some(90.0),
                spectral_centroid_hz: 700.0,
                spectral_rolloff_hz: 1800.0,
                zero_crossing_rate: 0.04,
                rms_db: -18.0,
                peak_db: -2.0,
                dynamic_range_db: 15.0,
                energy: 0.28,
                warmth: 0.80,
                analyzed_at: now,
            }, 1_700_000_000)
            .await
            .unwrap();
            seed_ids.push(id);
        }

        // 6 acoustically close artists (2 tracks each -> verify no artist repeats!).
        let mut acoustic_artist_names = HashSet::new();
        for a in 0..6 {
            let artist = format!("Sonic Neighbor {a}");
            acoustic_artist_names.insert(artist.clone());
            for t in 0..2 {
                let (id, _) = seed_track(
                    &db,
                    &format!("Warm Cut {a}-{t}"),
                    &format!("Warm LP {a}"),
                    &artist,
                    "Ambient Jazz",
                    Some("ECM"),
                    1981,
                    &format!("/music/ap_sonic_{a}_{t}.flac"),
                )
                .await;
                db.upsert_track_audio_features(&TrackAudioFeatures {
                    track_id: id,
                    bpm: Some(88.0 + a as f32),
                    spectral_centroid_hz: 720.0 + (a * 15) as f32,
                    spectral_rolloff_hz: 1850.0,
                    zero_crossing_rate: 0.045,
                    rms_db: -17.5,
                    peak_db: -2.0,
                    dynamic_range_db: 14.5,
                    energy: 0.30,
                    warmth: 0.78,
                    analyzed_at: now,
                }, 1_700_000_000)
                .await
                .unwrap();
            }
        }

        // 6 dormant/forgotten-album Discover artists with contrasting sonic profiles (2 tracks each).
        let mut discover_artist_names = HashSet::new();
        for d in 0..6 {
            let artist = format!("Dusty Band {d}");
            discover_artist_names.insert(artist.clone());
            for t in 0..2 {
                let (id, _) = seed_track(
                    &db,
                    &format!("Dormant Song {d}-{t}"),
                    &format!("Forgotten LP {d}"),
                    &artist,
                    "Progressive Rock",
                    Some("Warp"),
                    2004,
                    &format!("/music/ap_dusty_{d}_{t}.flac"),
                )
                .await;
                db.upsert_track_audio_features(&TrackAudioFeatures {
                    track_id: id.clone(),
                    bpm: Some(158.0 + d as f32),
                    spectral_centroid_hz: 4200.0,
                    spectral_rolloff_hz: 8400.0,
                    zero_crossing_rate: 0.22,
                    rms_db: -7.5,
                    peak_db: -0.2,
                    dynamic_range_db: 6.0,
                    energy: 0.92,
                    warmth: 0.16,
                    analyzed_at: now,
                }, 1_700_000_000)
                .await
                .unwrap();
                if t == 0 {
                    // Played 180 days ago so the album surfaces strongly as a dormant Discover album.
                    db.record_play_event(&PlayEventInput {
                        track_id: id,
                        zone_id: Some("z1".into()),
                        started_at: days_ago(180),
                        ended_at: days_ago(180) + 240,
                        listened_ms: 240_000,
                        track_duration_ms: 240_000,
                        completed: true,
                        skipped_early: false,
                        explicit_start: true,
                    })
                    .await
                    .unwrap();
                }
            }
        }

        // 1 dismissed track that must NEVER be recommended.
        let (dismissed_id, _) = seed_track(
            &db,
            "Dismissed Track",
            "Dismissed LP",
            "Dismissed Artist",
            "Jazz",
            Some("ECM"),
            1979,
            "/music/ap_dismissed.flac",
        )
        .await;
        db.set_track_discover_feedback(&dismissed_id, DiscoverFeedbackAction::Dismiss, None)
            .await
            .unwrap();

        let engine = DiscoverEngine::new(db, DiscoverConfig::default());

        // Batch 1 (6 tracks): blends Acoustic Neighbors + Discover Feed, all unique artists, no Seed Quartet.
        let req1 = AutoplayRecommendationsRequest {
            seed_track_ids: seed_ids.clone(),
            excluded_track_ids: seed_ids.clone(),
            excluded_artist_keys: Vec::new(),
            seed_artist_keys: vec!["name:seed quartet".into()],
            count: 6,
            seed: Some(42),
        };
        let batch1 = engine.recommend_autoplay(&req1).await.unwrap();
        assert_eq!(batch1.tracks.len(), 6);

        let mut seen_tracks = HashSet::new();
        let mut seen_artists = HashSet::new();
        let mut has_acoustic_pick = false;
        let mut has_discover_pick = false;
        for pick in &batch1.tracks {
            assert_ne!(pick.track.id, dismissed_id);
            assert!(!seed_ids.contains(&pick.track.id));
            let artist_name = pick.track.artist_name.as_deref().unwrap_or("");
            assert_ne!(artist_name, "Seed Quartet");
            if acoustic_artist_names.contains(artist_name) {
                has_acoustic_pick = true;
            }
            if discover_artist_names.contains(artist_name) {
                has_discover_pick = true;
            }
            assert!(
                seen_tracks.insert(pick.track.id.clone()),
                "duplicate track recommended"
            );
            let ak = canonical_artist_key(&pick.track).unwrap();
            assert!(
                seen_artists.insert(ak),
                "duplicate artist recommended within batch 1"
            );
        }
        assert!(
            has_acoustic_pick && has_discover_pick,
            "autoplay batch must blend BOTH acoustic matches and Discover feed picks"
        );

        // Batch 2 (next 6 tracks in the same session): still ZERO artist repeats across all 12 picks!
        let mut excluded_tracks = seed_ids.clone();
        excluded_tracks.extend(seen_tracks.iter().cloned());
        let req2 = AutoplayRecommendationsRequest {
            seed_track_ids: seed_ids.clone(),
            excluded_track_ids: excluded_tracks,
            excluded_artist_keys: seen_artists.iter().cloned().collect(),
            seed_artist_keys: vec!["name:seed quartet".into()],
            count: 6,
            seed: Some(99),
        };
        let batch2 = engine.recommend_autoplay(&req2).await.unwrap();
        assert_eq!(batch2.tracks.len(), 6);
        for pick in &batch2.tracks {
            assert_ne!(pick.track.id, dismissed_id);
            assert_ne!(
                pick.track.artist_name.as_deref(),
                Some("Seed Quartet"),
                "must exhaust all 12 non-seed artists before reusing seed artist"
            );
            assert!(seen_tracks.insert(pick.track.id.clone()));
            let ak = canonical_artist_key(&pick.track).unwrap();
            assert!(
                seen_artists.insert(ak),
                "artist repeated across autoplay batches before queue reset"
            );
        }
        assert_eq!(seen_artists.len(), 12);

        // Different random seeds produce varied sequences rather than one fixed order.
        let mut alt_req = req1.clone();
        alt_req.seed = Some(987_654_321);
        let alt_batch = engine.recommend_autoplay(&alt_req).await.unwrap();
        let ids_a: Vec<&str> = batch1.tracks.iter().map(|p| p.track.id.as_str()).collect();
        let ids_b: Vec<&str> = alt_batch
            .tracks
            .iter()
            .map(|p| p.track.id.as_str())
            .collect();
        assert_ne!(ids_a, ids_b, "autoplay must mix picks randomly across seeds");
    }

    #[tokio::test]
    async fn test_autoplay_small_library_falls_back_gracefully_and_stops_when_exhausted() {
        let db = Database::connect_in_memory().await.unwrap();
        let (s1, _) = seed_track(
            &db,
            "Seed 1",
            "Album A",
            "Artist A",
            "Jazz",
            None,
            1990,
            "/music/small_a1.flac",
        )
        .await;
        let (s2, _) = seed_track(
            &db,
            "Seed 2",
            "Album A",
            "Artist A",
            "Jazz",
            None,
            1990,
            "/music/small_a2.flac",
        )
        .await;
        let (b1, _) = seed_track(
            &db,
            "Other 1",
            "Album B",
            "Artist B",
            "Jazz",
            None,
            1992,
            "/music/small_b1.flac",
        )
        .await;
        let (b2, _) = seed_track(
            &db,
            "Other 2",
            "Album B",
            "Artist B",
            "Jazz",
            None,
            1992,
            "/music/small_b2.flac",
        )
        .await;

        let engine = DiscoverEngine::new(db, DiscoverConfig::default());
        let resp = engine
            .recommend_autoplay(&AutoplayRecommendationsRequest {
                seed_track_ids: vec![s1.clone()],
                excluded_track_ids: vec![s1.clone()],
                excluded_artist_keys: Vec::new(),
                seed_artist_keys: vec!["name:artist a".into()],
                count: 5,
                seed: Some(7),
            })
            .await
            .unwrap();

        // Only 3 unqueued tracks exist in the library (b1, b2, s2); never repeats s1 or duplicates tracks.
        assert_eq!(resp.tracks.len(), 3);
        // First pick MUST be from Artist B (Tier 1: non-seed artist).
        assert_eq!(resp.tracks[0].track.artist_name.as_deref(), Some("Artist B"));
        // Second pick MUST be from Artist A (Tier 2: seed artist, avoiding second Artist B while unseen artist exists).
        assert_eq!(resp.tracks[1].track.artist_name.as_deref(), Some("Artist A"));
        // Third pick uses the final remaining Artist B track (Tier 3: all artists used, no back-to-back repeat).
        assert_eq!(resp.tracks[2].track.artist_name.as_deref(), Some("Artist B"));
        let all_ids: HashSet<&str> = resp.tracks.iter().map(|p| p.track.id.as_str()).collect();
        assert_eq!(all_ids, HashSet::from([s2.as_str(), b1.as_str(), b2.as_str()]));

        // Once every track is already excluded, returns empty cleanly.
        let empty = engine
            .recommend_autoplay(&AutoplayRecommendationsRequest {
                seed_track_ids: vec![s1.clone()],
                excluded_track_ids: vec![s1, s2, b1, b2],
                excluded_artist_keys: vec!["name:artist a".into(), "name:artist b".into()],
                seed_artist_keys: vec!["name:artist a".into()],
                count: 5,
                seed: Some(8),
            })
            .await
            .unwrap();
        assert!(empty.tracks.is_empty());
    }
}
