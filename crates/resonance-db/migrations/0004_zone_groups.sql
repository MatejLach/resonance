-- Persisted synchronized multi-zone groups and per-member millisecond delay offsets

CREATE TABLE IF NOT EXISTS zone_groups (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS zone_group_members (
    group_id TEXT NOT NULL REFERENCES zone_groups(id) ON DELETE CASCADE,
    member_zone_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    sync_offset_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (group_id, member_zone_id)
);

CREATE INDEX IF NOT EXISTS idx_zone_group_members_group ON zone_group_members(group_id, position);
