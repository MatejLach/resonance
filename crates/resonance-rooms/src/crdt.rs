//! Deterministic conflict-free replicated data type (CRDT) for collaborative
//! Resonance room playlists.
//!
//! Uses a Lamport clock `(lamport, peer_id)` total order combined with base-62
//! fractional indexing keys so concurrent adds, reorders, deletes, and room
//! renames across any number of servers converge to the exact same ordered list
//! regardless of delivery order or duplicate ops after offline reconnects.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const ORDER_ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Source-independent metadata descriptor synced between peers in a Room.
///
/// Audio files are never transferred; each peer's `resonance-rooms` daemon matches
/// these descriptors against its own local Resonance library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableTrackDescriptor {
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub track_number: Option<u32>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub musicbrainz_recording_id: Option<String>,
}

/// Totally ordered Lamport timestamp with peer ID tie-breaker.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OpClock {
    pub lamport: u64,
    pub peer_id: String,
}

impl OpClock {
    pub fn zero() -> Self {
        Self {
            lamport: 0,
            peer_id: String::new(),
        }
    }
}

/// Operation payload inside a signed `RoomOp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RoomOpKind {
    SetMetadata {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        description: Option<String>,
    },
    AddTrack {
        entry_id: String,
        track: PortableTrackDescriptor,
        order_key: String,
        added_by: String,
        added_at: i64,
    },
    MoveTrack {
        entry_id: String,
        order_key: String,
    },
    DeleteTrack {
        entry_id: String,
    },
    AnnouncePeer {
        peer_id: String,
        display_name: String,
        #[serde(default)]
        relay_url: Option<String>,
        #[serde(default)]
        direct_addrs: Vec<String>,
    },
}

/// Atomic CRDT operation authored by a room participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomOp {
    pub op_id: String,
    pub room_id: String,
    pub clock: OpClock,
    pub author_peer_id: String,
    pub kind: RoomOpKind,
}

/// Materialized entry inside a collaborative room playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomTrackEntry {
    pub entry_id: String,
    pub track: PortableTrackDescriptor,
    pub added_by: String,
    pub added_at: i64,
    pub order_key: String,
    pub order_clock: OpClock,
    pub deleted: bool,
    pub deleted_clock: OpClock,
}

/// Known peer endpoint announced in a room for direct P2P mesh connectivity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownRoomPeer {
    pub peer_id: String,
    pub display_name: String,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub clock: OpClock,
}

/// Replicated state of a collaborative playlist room, deterministically derived
/// from applying its set of `RoomOp`s in any order.
#[derive(Debug, Clone)]
pub struct RoomState {
    pub room_id: String,
    pub name: String,
    name_clock: OpClock,
    pub description: Option<String>,
    description_clock: OpClock,
    pub entries: BTreeMap<String, RoomTrackEntry>,
    pub known_peers: BTreeMap<String, KnownRoomPeer>,
    pub applied_op_ids: BTreeSet<String>,
    pub max_lamport: u64,
}

impl RoomState {
    pub fn new(room_id: impl Into<String>, initial_name: impl Into<String>) -> Self {
        Self {
            room_id: room_id.into(),
            name: initial_name.into(),
            name_clock: OpClock::zero(),
            description: None,
            description_clock: OpClock::zero(),
            entries: BTreeMap::new(),
            known_peers: BTreeMap::new(),
            applied_op_ids: BTreeSet::new(),
            max_lamport: 0,
        }
    }

    pub fn next_clock(&mut self, local_peer_id: &str) -> OpClock {
        self.max_lamport = self.max_lamport.saturating_add(1);
        OpClock {
            lamport: self.max_lamport,
            peer_id: local_peer_id.to_string(),
        }
    }

    /// Apply a `RoomOp` idempotently. Returns `true` if the op was newly applied.
    pub fn apply(&mut self, op: &RoomOp) -> bool {
        if op.room_id != self.room_id {
            return false;
        }
        if !self.applied_op_ids.insert(op.op_id.clone()) {
            return false;
        }
        if op.clock.lamport > self.max_lamport {
            self.max_lamport = op.clock.lamport;
        }

        match &op.kind {
            RoomOpKind::SetMetadata { name, description } => {
                if let Some(next_name) = name
                    && !next_name.trim().is_empty()
                    && op.clock > self.name_clock
                {
                    self.name = next_name.trim().to_string();
                    self.name_clock = op.clock.clone();
                }
                if let Some(next_desc) = description
                    && op.clock > self.description_clock
                {
                    let trimmed = next_desc.trim();
                    self.description = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    self.description_clock = op.clock.clone();
                }
            }
            RoomOpKind::AddTrack {
                entry_id,
                track,
                order_key,
                added_by,
                added_at,
            } => {
                match self.entries.get_mut(entry_id) {
                    Some(existing) => {
                        // Entry may have been pre-created as a placeholder if Move/Delete arrived before Add
                        if existing.track.title.is_empty() {
                            existing.track = track.clone();
                            existing.added_by = added_by.clone();
                            existing.added_at = *added_at;
                        }
                        if op.clock > existing.order_clock {
                            existing.order_key = order_key.clone();
                            existing.order_clock = op.clock.clone();
                        }
                    }
                    None => {
                        self.entries.insert(
                            entry_id.clone(),
                            RoomTrackEntry {
                                entry_id: entry_id.clone(),
                                track: track.clone(),
                                added_by: added_by.clone(),
                                added_at: *added_at,
                                order_key: order_key.clone(),
                                order_clock: op.clock.clone(),
                                deleted: false,
                                deleted_clock: OpClock::zero(),
                            },
                        );
                    }
                }
            }
            RoomOpKind::MoveTrack {
                entry_id,
                order_key,
            } => {
                let entry = self
                    .entries
                    .entry(entry_id.clone())
                    .or_insert_with(|| RoomTrackEntry {
                        entry_id: entry_id.clone(),
                        track: PortableTrackDescriptor {
                            title: String::new(),
                            artist: String::new(),
                            album: None,
                            duration_ms: 0,
                            track_number: None,
                            year: None,
                            isrc: None,
                            musicbrainz_recording_id: None,
                        },
                        added_by: String::new(),
                        added_at: 0,
                        order_key: order_key.clone(),
                        order_clock: OpClock::zero(),
                        deleted: false,
                        deleted_clock: OpClock::zero(),
                    });
                if op.clock > entry.order_clock {
                    entry.order_key = order_key.clone();
                    entry.order_clock = op.clock.clone();
                }
            }
            RoomOpKind::DeleteTrack { entry_id } => {
                let entry = self
                    .entries
                    .entry(entry_id.clone())
                    .or_insert_with(|| RoomTrackEntry {
                        entry_id: entry_id.clone(),
                        track: PortableTrackDescriptor {
                            title: String::new(),
                            artist: String::new(),
                            album: None,
                            duration_ms: 0,
                            track_number: None,
                            year: None,
                            isrc: None,
                            musicbrainz_recording_id: None,
                        },
                        added_by: String::new(),
                        added_at: 0,
                        order_key: String::new(),
                        order_clock: OpClock::zero(),
                        deleted: true,
                        deleted_clock: OpClock::zero(),
                    });
                if op.clock > entry.deleted_clock {
                    entry.deleted = true;
                    entry.deleted_clock = op.clock.clone();
                }
            }
            RoomOpKind::AnnouncePeer {
                peer_id,
                display_name,
                relay_url,
                direct_addrs,
            } => {
                let replace = self
                    .known_peers
                    .get(peer_id)
                    .is_none_or(|existing| op.clock > existing.clock);
                if replace {
                    self.known_peers.insert(
                        peer_id.clone(),
                        KnownRoomPeer {
                            peer_id: peer_id.clone(),
                            display_name: display_name.clone(),
                            relay_url: relay_url.clone(),
                            direct_addrs: direct_addrs.clone(),
                            clock: op.clock.clone(),
                        },
                    );
                }
            }
        }

        true
    }

    /// Return all non-deleted playlist entries in exact deterministic room order.
    pub fn visible_entries(&self) -> Vec<&RoomTrackEntry> {
        let mut list: Vec<&RoomTrackEntry> = self
            .entries
            .values()
            .filter(|e| !e.deleted && !e.track.title.is_empty())
            .collect();
        list.sort_by(|a, b| {
            a.order_key
                .cmp(&b.order_key)
                .then_with(|| a.entry_id.cmp(&b.entry_id))
        });
        list
    }

    /// Generate a fractional order key that places a new item at the end of the playlist.
    pub fn next_append_order_key(&self) -> String {
        let last = self.visible_entries().last().map(|e| e.order_key.as_str());
        order_key_between(last, None)
    }

    /// Generate a fractional order key that places an item at `target_index` among visible items.
    pub fn order_key_for_position(&self, target_index: usize) -> String {
        let vis = self.visible_entries();
        if vis.is_empty() {
            return order_key_between(None, None);
        }
        let clamped = target_index.min(vis.len());
        let prev = clamped.checked_sub(1).and_then(|i| vis.get(i)).map(|e| e.order_key.as_str());
        let next = vis.get(clamped).map(|e| e.order_key.as_str());
        order_key_between(prev, next)
    }
}

/// Maximum byte length of a valid base-62 fractional order key.
pub const MAX_ORDER_KEY_LEN: usize = 256;

/// Returns `true` if `key` is a valid base-62 fractional order key (non-empty,
/// bounded length, strictly within `ORDER_ALPHABET`, and not ending in `'0'`).
pub fn is_valid_order_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_ORDER_KEY_LEN
        && !key.ends_with('0')
        && key
            .bytes()
            .all(|b| ORDER_ALPHABET.binary_search(&b).is_ok())
}

fn fallback_order_key(prev: Option<&str>, next: Option<&str>, prefix: &[u8]) -> String {
    if let Some(p) = prev
        && is_valid_order_key(p)
    {
        return p.to_string();
    }
    if let Some(n) = next
        && is_valid_order_key(n)
    {
        return n.to_string();
    }
    let mut trimmed: Vec<u8> = prefix.iter().copied().take(MAX_ORDER_KEY_LEN).collect();
    while trimmed.last() == Some(&ORDER_ALPHABET[0]) {
        trimmed.pop();
    }
    if trimmed.is_empty() {
        "V".to_string()
    } else {
        String::from_utf8(trimmed).unwrap_or_else(|_| "V".to_string())
    }
}

/// Compute a lexicographically ordered base-62 fractional key strictly between `prev` and `next`.
///
/// Guarantees `prev < result < next` whenever `prev < next` with valid fractional keys
/// (or unbounded on either end), and terminates cleanly with a valid bounded key on
/// degenerate inputs (such as concurrent duplicate keys `prev == next` or trailing `'0'`).
pub fn order_key_between(prev: Option<&str>, next: Option<&str>) -> String {
    let a = prev.unwrap_or("").as_bytes();
    let b = next.unwrap_or("").as_bytes();
    let max_idx = ORDER_ALPHABET.len() - 1;
    let mid_idx = ORDER_ALPHABET.len() / 2;

    if !a.is_empty() && !b.is_empty() && a >= b {
        return fallback_order_key(prev, next, &[]);
    }

    let max_steps = a.len().max(b.len()).min(MAX_ORDER_KEY_LEN);
    let mut out = Vec::with_capacity((max_steps + 2).min(MAX_ORDER_KEY_LEN));
    let mut i = 0usize;

    loop {
        if (i >= max_steps && !b.is_empty()) || out.len() >= MAX_ORDER_KEY_LEN {
            return fallback_order_key(prev, next, &out);
        }

        let lo = if i < a.len() {
            alphabet_index(a[i])
        } else {
            0
        };
        let hi = if !b.is_empty() {
            if i < b.len() {
                alphabet_index(b[i])
            } else {
                0
            }
        } else {
            max_idx + 1
        };

        if lo == hi {
            out.push(ORDER_ALPHABET[lo]);
            i += 1;
            continue;
        }

        if hi < lo {
            return fallback_order_key(prev, next, &out);
        }

        if hi > lo + 1 {
            let mid = lo + (hi - lo) / 2;
            out.push(ORDER_ALPHABET[mid]);
            return String::from_utf8(out).expect("ASCII alphabet");
        }

        // Adjacent digits (hi == lo + 1): keep `lo` and pick a suffix strictly greater than `a[i+1..]`
        out.push(ORDER_ALPHABET[lo]);
        i += 1;
        while i < a.len() && out.len() + 1 < MAX_ORDER_KEY_LEN {
            let tail_lo = alphabet_index(a[i]);
            if tail_lo < max_idx {
                let mid = tail_lo + (max_idx - tail_lo).div_ceil(2);
                out.push(ORDER_ALPHABET[mid]);
                return String::from_utf8(out).expect("ASCII alphabet");
            }
            out.push(ORDER_ALPHABET[max_idx]);
            i += 1;
        }
        if out.len() < MAX_ORDER_KEY_LEN {
            out.push(ORDER_ALPHABET[mid_idx]);
        } else if let Some(last) = out.last_mut()
            && *last == ORDER_ALPHABET[0]
        {
            *last = ORDER_ALPHABET[mid_idx];
        }
        return String::from_utf8(out).expect("ASCII alphabet");
    }
}

fn alphabet_index(ch: u8) -> usize {
    ORDER_ALPHABET
        .binary_search(&ch)
        .unwrap_or(ORDER_ALPHABET.len() / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(title: &str) -> PortableTrackDescriptor {
        PortableTrackDescriptor {
            title: title.into(),
            artist: "Miles Davis".into(),
            album: Some("Kind of Blue".into()),
            duration_ms: 300_000,
            track_number: Some(1),
            year: Some(1959),
            isrc: None,
            musicbrainz_recording_id: None,
        }
    }

    #[test]
    fn test_order_key_between_invariants_under_repeated_bisection() {
        let mut keys = vec![order_key_between(None, None)];
        for _ in 0..40 {
            let next = order_key_between(keys.last().map(String::as_str), None);
            assert!(next.as_str() > keys.last().unwrap().as_str());
            keys.push(next);
        }
        for _ in 0..40 {
            let first = order_key_between(None, keys.first().map(String::as_str));
            assert!(first.as_str() < keys.first().unwrap().as_str());
            keys.insert(0, first);
        }
        // Repeatedly bisect between two adjacent keys to verify arbitrary depth
        let mut lo = keys[10].clone();
        let hi = keys[11].clone();
        for _ in 0..64 {
            let mid = order_key_between(Some(&lo), Some(&hi));
            assert!(lo < mid && mid < hi, "failed: {lo:?} < {mid:?} < {hi:?}");
            lo = mid;
        }
    }

    #[test]
    fn test_crdt_convergence_under_out_of_order_and_concurrent_edits() {
        let ops = vec![
            RoomOp {
                op_id: "op-1".into(),
                room_id: "room-1".into(),
                clock: OpClock {
                    lamport: 1,
                    peer_id: "peer-a".into(),
                },
                author_peer_id: "peer-a".into(),
                kind: RoomOpKind::AddTrack {
                    entry_id: "e1".into(),
                    track: sample_track("So What"),
                    order_key: "V".into(),
                    added_by: "Alice".into(),
                    added_at: 100,
                },
            },
            RoomOp {
                op_id: "op-2".into(),
                room_id: "room-1".into(),
                clock: OpClock {
                    lamport: 2,
                    peer_id: "peer-b".into(),
                },
                author_peer_id: "peer-b".into(),
                kind: RoomOpKind::AddTrack {
                    entry_id: "e2".into(),
                    track: sample_track("Blue in Green"),
                    order_key: "k".into(),
                    added_by: "Bob".into(),
                    added_at: 101,
                },
            },
            RoomOp {
                op_id: "op-3".into(),
                room_id: "room-1".into(),
                clock: OpClock {
                    lamport: 3,
                    peer_id: "peer-a".into(),
                },
                author_peer_id: "peer-a".into(),
                kind: RoomOpKind::MoveTrack {
                    entry_id: "e2".into(),
                    order_key: "F".into(),
                },
            },
            RoomOp {
                op_id: "op-4".into(),
                room_id: "room-1".into(),
                clock: OpClock {
                    lamport: 3,
                    peer_id: "peer-c".into(),
                },
                author_peer_id: "peer-c".into(),
                kind: RoomOpKind::AddTrack {
                    entry_id: "e3".into(),
                    track: sample_track("All Blues"),
                    order_key: "z".into(),
                    added_by: "Carol".into(),
                    added_at: 102,
                },
            },
            RoomOp {
                op_id: "op-5".into(),
                room_id: "room-1".into(),
                clock: OpClock {
                    lamport: 4,
                    peer_id: "peer-b".into(),
                },
                author_peer_id: "peer-b".into(),
                kind: RoomOpKind::DeleteTrack {
                    entry_id: "e1".into(),
                },
            },
        ];

        // Peer 1 applies forward; Peer 2 applies completely reversed + duplicated!
        let mut s1 = RoomState::new("room-1", "Shared Jazz");
        for op in &ops {
            assert!(s1.apply(op));
        }

        let mut s2 = RoomState::new("room-1", "Shared Jazz");
        for op in ops.iter().rev() {
            assert!(s2.apply(op));
        }
        // Duplicate application must be idempotent no-ops
        for op in &ops {
            assert!(!s2.apply(op));
        }

        let t1: Vec<&str> = s1.visible_entries().iter().map(|e| e.track.title.as_str()).collect();
        let t2: Vec<&str> = s2.visible_entries().iter().map(|e| e.track.title.as_str()).collect();
        assert_eq!(t1, vec!["Blue in Green", "All Blues"]);
        assert_eq!(t1, t2);
    }

    #[test]
    fn test_order_key_between_degenerate_inputs_and_random_pairs_fuzz() {
        let oversized = "a".repeat(400);
        let degenerate_cases: Vec<(Option<&str>, Option<&str>)> = vec![
            (Some("V"), Some("V")),
            (None, Some("0")),
            (Some("a"), Some("a0")),
            (Some("z"), Some("a")),
            (Some("0"), Some("0")),
            (Some("bad!@#"), Some("~~~")),
            (Some("🎵"), Some("🎶")),
            (Some(&oversized), None),
            (None, Some(&oversized)),
            (Some(&oversized), Some(&oversized)),
        ];
        for (prev, next) in degenerate_cases {
            let k = order_key_between(prev, next);
            assert!(
                is_valid_order_key(&k),
                "degenerate ({prev:?}, {next:?}) produced invalid key '{k}'"
            );
        }

        // Deterministic PRNG over 1,000 random valid key pairs verifying strict ordering & validity.
        let mut seed: u64 = 0x5EED_CAFE_1234_ABCD;
        let mut next_u64 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };
        let gen_valid_key = |rng: &mut dyn FnMut() -> u64| {
            let len = ((rng() % 12) + 1) as usize;
            let mut bytes = Vec::with_capacity(len);
            for idx in 0..len {
                let b = if idx + 1 == len {
                    // Never end with '0'
                    ORDER_ALPHABET[1 + (rng() as usize % (ORDER_ALPHABET.len() - 1))]
                } else {
                    ORDER_ALPHABET[rng() as usize % ORDER_ALPHABET.len()]
                };
                bytes.push(b);
            }
            String::from_utf8(bytes).unwrap()
        };

        for _ in 0..1_000 {
            let mut a = gen_valid_key(&mut next_u64);
            let mut b = gen_valid_key(&mut next_u64);
            if a == b {
                let k = order_key_between(Some(&a), Some(&b));
                assert!(is_valid_order_key(&k));
                continue;
            }
            if a > b {
                std::mem::swap(&mut a, &mut b);
            }
            let mid = order_key_between(Some(&a), Some(&b));
            assert!(is_valid_order_key(&mid), "invalid mid '{mid}' for ({a}, {b})");
            assert!(
                a < mid && mid < b,
                "ordering violated: '{a}' < '{mid}' < '{b}'"
            );
        }
    }
}

