-- Expression index accelerating cross-track signature enrichment lookups.
CREATE INDEX IF NOT EXISTS idx_tracks_title_norm ON tracks(LOWER(TRIM(title)));
