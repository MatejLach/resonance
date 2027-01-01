//! Local SQLite persistence for `resonance-rooms` (rooms, signed CRDT op logs, and peer directory).

use crate::crdt::{RoomOp, RoomState};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Row, SqlitePool};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredRoom {
    pub room_id: String,
    pub name: String,
    pub description: Option<String>,
    pub room_secret_b64: String,
    pub local_playlist_id: Option<String>,
    pub relay_url: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedRoomOp {
    pub op: RoomOp,
    pub signature_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPeer {
    pub room_id: String,
    pub peer_id: String,
    pub display_name: String,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub last_seen_at: i64,
}

#[derive(Clone)]
pub struct RoomStore {
    pool: SqlitePool,
}

impl RoomStore {
    pub async fn connect(db_path: &Path) -> Result<Self, String> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| format!("create data dir: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let opts = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .map_err(|e| format!("connect sqlite: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let base = db_path.to_string_lossy();
            for candidate in [
                db_path.to_path_buf(),
                std::path::PathBuf::from(format!("{base}-wal")),
                std::path::PathBuf::from(format!("{base}-shm")),
            ] {
                if candidate.exists() {
                    let _ =
                        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        let store = Self { pool };
        store.init_schema().await?;
        Ok(store)
    }

    pub async fn connect_in_memory() -> Result<Self, String> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|e| e.to_string())?
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .map_err(|e| e.to_string())?;
        let store = Self { pool };
        store.init_schema().await?;
        Ok(store)
    }

    async fn init_schema(&self) -> Result<(), String> {
        let ddl = [
            "CREATE TABLE IF NOT EXISTS rooms (
                room_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT,
                room_secret_b64 TEXT NOT NULL,
                local_playlist_id TEXT,
                relay_url TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS room_ops (
                op_id TEXT PRIMARY KEY,
                room_id TEXT NOT NULL,
                lamport INTEGER NOT NULL,
                author_peer_id TEXT NOT NULL,
                op_json TEXT NOT NULL,
                signature_hex TEXT NOT NULL,
                received_at INTEGER NOT NULL,
                FOREIGN KEY(room_id) REFERENCES rooms(room_id) ON DELETE CASCADE
            )",
            "CREATE INDEX IF NOT EXISTS idx_room_ops_room_lamport
                ON room_ops(room_id, lamport ASC, op_id ASC)",
            "CREATE TABLE IF NOT EXISTS room_peers (
                room_id TEXT NOT NULL,
                peer_id TEXT NOT NULL,
                display_name TEXT NOT NULL,
                relay_url TEXT,
                direct_addrs_json TEXT NOT NULL,
                last_seen_at INTEGER NOT NULL,
                PRIMARY KEY(room_id, peer_id),
                FOREIGN KEY(room_id) REFERENCES rooms(room_id) ON DELETE CASCADE
            )",
        ];
        for stmt in ddl {
            sqlx::query(stmt)
                .execute(&self.pool)
                .await
                .map_err(|e| format!("init schema failed: {e}"))?;
        }
        Ok(())
    }

    pub async fn upsert_room(&self, room: &StoredRoom) -> Result<(), String> {
        sqlx::query(
            "INSERT INTO rooms (room_id, name, description, room_secret_b64, local_playlist_id, relay_url, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(room_id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                local_playlist_id = COALESCE(excluded.local_playlist_id, rooms.local_playlist_id),
                relay_url = COALESCE(excluded.relay_url, rooms.relay_url),
                updated_at = excluded.updated_at",
        )
        .bind(&room.room_id)
        .bind(&room.name)
        .bind(&room.description)
        .bind(&room.room_secret_b64)
        .bind(&room.local_playlist_id)
        .bind(&room.relay_url)
        .bind(room.created_at)
        .bind(room.updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn set_local_playlist_id(
        &self,
        room_id: &str,
        local_playlist_id: Option<&str>,
    ) -> Result<(), String> {
        let now = Utc::now().timestamp();
        sqlx::query("UPDATE rooms SET local_playlist_id = ?, updated_at = ? WHERE room_id = ?")
            .bind(local_playlist_id)
            .bind(now)
            .bind(room_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn list_rooms(&self) -> Result<Vec<StoredRoom>, String> {
        let rows = sqlx::query(
            "SELECT room_id, name, description, room_secret_b64, local_playlist_id, relay_url, created_at, updated_at
             FROM rooms ORDER BY updated_at DESC, name COLLATE NOCASE ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;

        Ok(rows
            .into_iter()
            .map(|r| StoredRoom {
                room_id: r.get("room_id"),
                name: r.get("name"),
                description: r.get("description"),
                room_secret_b64: r.get("room_secret_b64"),
                local_playlist_id: r.get("local_playlist_id"),
                relay_url: r.get("relay_url"),
                created_at: r.get("created_at"),
                updated_at: r.get("updated_at"),
            })
            .collect())
    }

    pub async fn get_room(&self, room_id: &str) -> Result<Option<StoredRoom>, String> {
        let row = sqlx::query(
            "SELECT room_id, name, description, room_secret_b64, local_playlist_id, relay_url, created_at, updated_at
             FROM rooms WHERE room_id = ?",
        )
        .bind(room_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;

        Ok(row.map(|r| StoredRoom {
            room_id: r.get("room_id"),
            name: r.get("name"),
            description: r.get("description"),
            room_secret_b64: r.get("room_secret_b64"),
            local_playlist_id: r.get("local_playlist_id"),
            relay_url: r.get("relay_url"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }))
    }

    pub async fn delete_room(&self, room_id: &str) -> Result<bool, String> {
        let res = sqlx::query("DELETE FROM rooms WHERE room_id = ?")
            .bind(room_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(res.rows_affected() > 0)
    }

    /// Persist a signed CRDT op if not already stored. Returns `true` if newly inserted.
    pub async fn insert_op(&self, signed: &SignedRoomOp) -> Result<bool, String> {
        let op_json = serde_json::to_string(&signed.op).map_err(|e| e.to_string())?;
        let now = Utc::now().timestamp();
        let res = sqlx::query(
            "INSERT OR IGNORE INTO room_ops (op_id, room_id, lamport, author_peer_id, op_json, signature_hex, received_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&signed.op.op_id)
        .bind(&signed.op.room_id)
        .bind(signed.op.clock.lamport as i64)
        .bind(&signed.op.author_peer_id)
        .bind(&op_json)
        .bind(&signed.signature_hex)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;

        if res.rows_affected() > 0 {
            let _ = sqlx::query("UPDATE rooms SET updated_at = ? WHERE room_id = ?")
                .bind(now)
                .bind(&signed.op.room_id)
                .execute(&self.pool)
                .await;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn list_ops(&self, room_id: &str) -> Result<Vec<SignedRoomOp>, String> {
        let rows = sqlx::query(
            "SELECT op_json, signature_hex
             FROM room_ops
             WHERE room_id = ?
             ORDER BY lamport ASC, op_id ASC",
        )
        .bind(room_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let op_json: String = r.get("op_json");
            let signature_hex: String = r.get("signature_hex");
            let op: RoomOp = serde_json::from_str(&op_json).map_err(|e| e.to_string())?;
            out.push(SignedRoomOp { op, signature_hex });
        }
        Ok(out)
    }

    /// Return the set of persisted `op_id`s and the maximum Lamport timestamp for `room_id`
    /// without deserializing any `op_json` payloads.
    pub async fn list_op_ids_and_max_lamport(
        &self,
        room_id: &str,
    ) -> Result<(std::collections::HashSet<String>, u64), String> {
        let rows = sqlx::query("SELECT op_id, lamport FROM room_ops WHERE room_id = ?")
            .bind(room_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;

        let mut ids = std::collections::HashSet::with_capacity(rows.len());
        let mut max_lamport = 0u64;
        for r in rows {
            let op_id: String = r.get("op_id");
            let lamport: i64 = r.get("lamport");
            ids.insert(op_id);
            if lamport > 0 {
                max_lamport = max_lamport.max(lamport as u64);
            }
        }
        Ok((ids, max_lamport))
    }

    pub async fn load_room_state(&self, room_id: &str) -> Result<Option<RoomState>, String> {
        let Some(room) = self.get_room(room_id).await? else {
            return Ok(None);
        };
        let mut state = RoomState::new(&room.room_id, &room.name);
        state.description = room.description;
        for signed in self.list_ops(room_id).await? {
            state.apply(&signed.op);
        }
        Ok(Some(state))
    }

    pub async fn upsert_peer(&self, peer: &StoredPeer) -> Result<(), String> {
        let addrs_json = serde_json::to_string(&peer.direct_addrs).map_err(|e| e.to_string())?;
        sqlx::query(
            "INSERT INTO room_peers (room_id, peer_id, display_name, relay_url, direct_addrs_json, last_seen_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(room_id, peer_id) DO UPDATE SET
                display_name = excluded.display_name,
                relay_url = COALESCE(excluded.relay_url, room_peers.relay_url),
                direct_addrs_json = excluded.direct_addrs_json,
                last_seen_at = excluded.last_seen_at",
        )
        .bind(&peer.room_id)
        .bind(&peer.peer_id)
        .bind(&peer.display_name)
        .bind(&peer.relay_url)
        .bind(&addrs_json)
        .bind(peer.last_seen_at)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn list_peers(&self, room_id: &str) -> Result<Vec<StoredPeer>, String> {
        let rows = sqlx::query(
            "SELECT room_id, peer_id, display_name, relay_url, direct_addrs_json, last_seen_at
             FROM room_peers WHERE room_id = ? ORDER BY last_seen_at DESC",
        )
        .bind(room_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let raw: String = r.get("direct_addrs_json");
                let direct_addrs = serde_json::from_str(&raw).unwrap_or_default();
                StoredPeer {
                    room_id: r.get("room_id"),
                    peer_id: r.get("peer_id"),
                    display_name: r.get("display_name"),
                    relay_url: r.get("relay_url"),
                    direct_addrs,
                    last_seen_at: r.get("last_seen_at"),
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crdt::{OpClock, PortableTrackDescriptor, RoomOpKind};

    #[tokio::test]
    async fn test_room_store_crud_idempotent_ops_peers_and_cascade_delete() {
        let store = RoomStore::connect_in_memory().await.unwrap();
        let room = StoredRoom {
            room_id: "room-1".into(),
            name: "Jazz Club".into(),
            description: Some("Late night".into()),
            room_secret_b64: "c2VjcmV0".into(),
            local_playlist_id: None,
            relay_url: Some("https://relay.example".into()),
            created_at: 1000,
            updated_at: 1000,
        };
        store.upsert_room(&room).await.unwrap();
        assert_eq!(store.list_rooms().await.unwrap().len(), 1);
        store
            .set_local_playlist_id("room-1", Some("pl-99"))
            .await
            .unwrap();
        let fetched = store.get_room("room-1").await.unwrap().unwrap();
        assert_eq!(fetched.local_playlist_id.as_deref(), Some("pl-99"));

        let op = SignedRoomOp {
            op: RoomOp {
                op_id: "op-1".into(),
                room_id: "room-1".into(),
                clock: OpClock {
                    lamport: 1,
                    peer_id: "peer-a".into(),
                },
                author_peer_id: "peer-a".into(),
                kind: RoomOpKind::AddTrack {
                    entry_id: "e1".into(),
                    track: PortableTrackDescriptor {
                        title: "So What".into(),
                        artist: "Miles Davis".into(),
                        album: Some("Kind of Blue".into()),
                        duration_ms: 562_000,
                        track_number: Some(1),
                        year: Some(1959),
                        isrc: None,
                        musicbrainz_recording_id: None,
                    },
                    order_key: "V".into(),
                    added_by: "Alice".into(),
                    added_at: 1001,
                },
            },
            signature_hex: "00".repeat(64),
        };
        assert!(store.insert_op(&op).await.unwrap());
        // Duplicate insert must be idempotent and return false.
        assert!(!store.insert_op(&op).await.unwrap());

        let state = store.load_room_state("room-1").await.unwrap().unwrap();
        assert_eq!(state.visible_entries().len(), 1);
        assert_eq!(state.visible_entries()[0].track.title, "So What");

        store
            .upsert_peer(&StoredPeer {
                room_id: "room-1".into(),
                peer_id: "peer-a".into(),
                display_name: "Alice".into(),
                relay_url: Some("https://relay.example".into()),
                direct_addrs: vec!["127.0.0.1:4444".into()],
                last_seen_at: 1002,
            })
            .await
            .unwrap();
        assert_eq!(store.list_peers("room-1").await.unwrap().len(), 1);

        // Deleting room must cascade-delete ops and peers.
        assert!(store.delete_room("room-1").await.unwrap());
        assert!(!store.delete_room("room-1").await.unwrap());
        assert!(store.get_room("room-1").await.unwrap().is_none());
        assert!(store.list_ops("room-1").await.unwrap().is_empty());
        assert!(store.list_peers("room-1").await.unwrap().is_empty());
    }
}

