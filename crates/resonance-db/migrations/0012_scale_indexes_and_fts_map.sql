-- Scale indexes for 50k-100k+ track libraries and O(log N) FTS5 rowid mapping.

CREATE INDEX IF NOT EXISTS idx_tracks_artwork_id
    ON tracks(artwork_id) WHERE artwork_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_albums_artwork_id
    ON albums(artwork_id) WHERE artwork_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tracks_album_order
    ON tracks(album_id, disc_number, track_number, title);
CREATE INDEX IF NOT EXISTS idx_tracks_title_lower
    ON tracks(LOWER(title));

CREATE TABLE IF NOT EXISTS search_index_map (
    entity_type TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    fts_rowid INTEGER NOT NULL,
    PRIMARY KEY (entity_type, entity_id)
);

CREATE INDEX IF NOT EXISTS idx_search_index_map_rowid
    ON search_index_map(fts_rowid);

INSERT OR REPLACE INTO search_index_map (entity_type, entity_id, fts_rowid)
SELECT entity_type, entity_id, rowid FROM search_index;
