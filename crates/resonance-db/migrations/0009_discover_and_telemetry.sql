-- Local playback telemetry, user discovery feedback, pure-Rust acoustic features,
-- and cached opt-in ListenBrainz Labs artist similarity.

CREATE TABLE IF NOT EXISTS play_events (
    id TEXT PRIMARY KEY,
    track_id TEXT NOT NULL,
    zone_id TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    listened_ms INTEGER NOT NULL,
    track_duration_ms INTEGER NOT NULL,
    completed INTEGER NOT NULL DEFAULT 0,
    skipped_early INTEGER NOT NULL DEFAULT 0,
    explicit_start INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY(track_id) REFERENCES tracks(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_play_events_track_started
    ON play_events(track_id, started_at DESC);

CREATE INDEX IF NOT EXISTS idx_play_events_started
    ON play_events(started_at DESC);

CREATE TABLE IF NOT EXISTS track_stats (
    track_id TEXT PRIMARY KEY,
    play_count INTEGER NOT NULL DEFAULT 0,
    complete_count INTEGER NOT NULL DEFAULT 0,
    skip_count INTEGER NOT NULL DEFAULT 0,
    total_listened_ms INTEGER NOT NULL DEFAULT 0,
    first_played_at INTEGER,
    last_played_at INTEGER,
    loved INTEGER NOT NULL DEFAULT 0,
    dismissed INTEGER NOT NULL DEFAULT 0,
    snoozed_until INTEGER,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY(track_id) REFERENCES tracks(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_track_stats_last_played
    ON track_stats(last_played_at);

CREATE TABLE IF NOT EXISTS track_audio_features (
    track_id TEXT PRIMARY KEY,
    file_mtime INTEGER NOT NULL,
    bpm REAL,
    spectral_centroid_hz REAL NOT NULL,
    spectral_rolloff_hz REAL NOT NULL,
    zero_crossing_rate REAL NOT NULL,
    rms_db REAL NOT NULL,
    peak_db REAL NOT NULL,
    dynamic_range_db REAL NOT NULL,
    energy REAL NOT NULL,
    warmth REAL NOT NULL,
    analyzed_at INTEGER NOT NULL,
    FOREIGN KEY(track_id) REFERENCES tracks(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS listenbrainz_similar_artists (
    source_artist_mbid TEXT NOT NULL,
    similar_artist_mbid TEXT NOT NULL,
    similar_artist_name TEXT,
    score REAL NOT NULL,
    fetched_at INTEGER NOT NULL,
    PRIMARY KEY (source_artist_mbid, similar_artist_mbid)
);

CREATE INDEX IF NOT EXISTS idx_lb_similar_target
    ON listenbrainz_similar_artists(similar_artist_mbid);

CREATE TABLE IF NOT EXISTS listenbrainz_artist_fetch_state (
    artist_mbid TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);
