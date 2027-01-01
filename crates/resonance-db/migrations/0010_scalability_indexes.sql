-- Additional indexes for 100,000+ track libraries: fast artist/album aggregations,
-- date-added sorting, and highest-quality codec lookup per album.

CREATE INDEX IF NOT EXISTS idx_albums_artist ON albums(album_artist_id);
CREATE INDEX IF NOT EXISTS idx_albums_created_at ON albums(created_at DESC, title ASC);
CREATE INDEX IF NOT EXISTS idx_tracks_created_at ON tracks(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_tracks_album_quality ON tracks(album_id, sample_rate DESC, bit_depth DESC);
CREATE INDEX IF NOT EXISTS idx_artists_sort ON artists(COALESCE(sort_name, name));
