-- Server-side metadata & lyrics enrichment tables (LRCLIB + MusicBrainz)
-- Holds enriched lyrics, biographies, liner notes, release credits, and MBIDs
-- strictly server-side in SQLite so audio files on disk remain completely untouched
-- unless the user explicitly enables opt-in file tag enrichment.

CREATE TABLE IF NOT EXISTS server_settings (
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS track_enrichment (
    track_id TEXT PRIMARY KEY,
    lyrics_text TEXT,
    lyrics_synced INTEGER NOT NULL DEFAULT 0,
    lyrics_source TEXT,
    lrclib_status TEXT,
    musicbrainz_status TEXT,
    musicbrainz_recording_id TEXT,
    musicbrainz_release_id TEXT,
    musicbrainz_artist_id TEXT,
    isrc TEXT,
    enriched_composer TEXT,
    enriched_genre TEXT,
    enriched_year INTEGER,
    enriched_release_date TEXT,
    enriched_label TEXT,
    enriched_catalog_number TEXT,
    enriched_at INTEGER NOT NULL,
    disk_written_at INTEGER,
    FOREIGN KEY(track_id) REFERENCES tracks(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS album_enrichment (
    album_id TEXT PRIMARY KEY,
    musicbrainz_release_id TEXT,
    musicbrainz_release_group_id TEXT,
    album_notes TEXT,
    release_date TEXT,
    record_label TEXT,
    catalog_number TEXT,
    genre TEXT,
    country TEXT,
    enriched_at INTEGER NOT NULL,
    FOREIGN KEY(album_id) REFERENCES albums(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS artist_enrichment (
    artist_id TEXT PRIMARY KEY,
    musicbrainz_artist_id TEXT,
    artist_bio TEXT,
    artist_type TEXT,
    area TEXT,
    life_span TEXT,
    disambiguation TEXT,
    tags_json TEXT,
    enriched_at INTEGER NOT NULL,
    FOREIGN KEY(artist_id) REFERENCES artists(id) ON DELETE CASCADE
);
