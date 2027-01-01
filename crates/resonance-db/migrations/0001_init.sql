-- Initial Resonance SQLite schema with FTS5 instant search

CREATE TABLE IF NOT EXISTS artists (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    sort_name TEXT,
    musicbrainz_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS artwork (
    id TEXT PRIMARY KEY,
    mime_type TEXT NOT NULL,
    file_path TEXT NOT NULL,
    width INTEGER,
    height INTEGER,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS albums (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    album_artist_id TEXT,
    release_date TEXT,
    genre TEXT,
    label TEXT,
    catalog_number TEXT,
    musicbrainz_release_id TEXT,
    artwork_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE(title, album_artist_id),
    FOREIGN KEY(album_artist_id) REFERENCES artists(id) ON DELETE SET NULL,
    FOREIGN KEY(artwork_id) REFERENCES artwork(id) ON DELETE SET NULL
);

CREATE TABLE IF NOT EXISTS tracks (
    id TEXT PRIMARY KEY,
    album_id TEXT,
    artist_id TEXT,
    title TEXT NOT NULL,
    track_number INTEGER,
    disc_number INTEGER,
    duration_ms INTEGER NOT NULL,
    composer TEXT,
    genre TEXT,
    year INTEGER,
    codec TEXT NOT NULL,
    sample_rate INTEGER NOT NULL,
    bit_depth INTEGER NOT NULL,
    channels INTEGER NOT NULL,
    file_path TEXT NOT NULL UNIQUE,
    file_size_bytes INTEGER NOT NULL,
    file_modified_at INTEGER NOT NULL,
    content_hash TEXT,
    artwork_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY(album_id) REFERENCES albums(id) ON DELETE CASCADE,
    FOREIGN KEY(artist_id) REFERENCES artists(id) ON DELETE SET NULL,
    FOREIGN KEY(artwork_id) REFERENCES artwork(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS idx_tracks_album ON tracks(album_id, disc_number, track_number);
CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks(artist_id);
CREATE INDEX IF NOT EXISTS idx_tracks_codec ON tracks(codec);
CREATE INDEX IF NOT EXISTS idx_tracks_sample_rate ON tracks(sample_rate);
CREATE INDEX IF NOT EXISTS idx_tracks_file_path ON tracks(file_path);

CREATE TABLE IF NOT EXISTS music_folders (
    path TEXT PRIMARY KEY,
    added_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS saved_devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    renderer_kind TEXT NOT NULL,
    address TEXT NOT NULL,
    control_url TEXT,
    capabilities_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS search_index USING fts5(
    entity_type UNINDEXED,
    entity_id UNINDEXED,
    title,
    artist,
    album,
    composer,
    genre
);
