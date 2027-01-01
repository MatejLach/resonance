-- Network Attached Storage (NAS) SMB/CIFS and NFS shares

CREATE TABLE IF NOT EXISTS network_shares (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    protocol TEXT NOT NULL,
    host TEXT NOT NULL,
    share_path TEXT NOT NULL,
    mount_point TEXT NOT NULL UNIQUE,
    authenticated INTEGER NOT NULL DEFAULT 0,
    username TEXT,
    password TEXT,
    domain TEXT,
    read_only INTEGER NOT NULL DEFAULT 1,
    protocol_version TEXT,
    nfs_security TEXT,
    extra_options TEXT,
    auto_mount INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_network_shares_protocol ON network_shares(protocol);
