-- Subsonic / OpenSubsonic remote music server sources (Navidrome, Gonic, etc.)

CREATE TABLE IF NOT EXISTS subsonic_sources (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    base_url TEXT NOT NULL,
    auth_kind TEXT NOT NULL CHECK (auth_kind IN ('token_salt', 'api_key')),
    username TEXT,
    secret TEXT NOT NULL,
    server_type TEXT,
    server_version TEXT,
    open_subsonic INTEGER NOT NULL DEFAULT 0,
    sync_artwork INTEGER NOT NULL DEFAULT 1,
    last_synced_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_subsonic_sources_url ON subsonic_sources(base_url);
