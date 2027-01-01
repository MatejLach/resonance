-- Per-zone DSP filter chains and binary blob storage (e.g. .wav impulse responses for convolution).

CREATE TABLE IF NOT EXISTS zone_dsp_configs (
    zone_id TEXT PRIMARY KEY NOT NULL,
    bit_perfect_mode INTEGER NOT NULL DEFAULT 1,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS zone_dsp_instances (
    instance_id TEXT PRIMARY KEY NOT NULL,
    zone_id TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    label TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    position INTEGER NOT NULL DEFAULT 0,
    settings_json TEXT NOT NULL DEFAULT '{}',
    fault_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at INTEGER NOT NULL,
    FOREIGN KEY (plugin_id) REFERENCES plugins(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_zone_dsp_instances_zone_pos
    ON zone_dsp_instances(zone_id, position, created_at);

CREATE TABLE IF NOT EXISTS plugin_blobs (
    scope_id TEXT NOT NULL,
    key TEXT NOT NULL,
    filename TEXT NOT NULL,
    data BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (scope_id, key)
);
