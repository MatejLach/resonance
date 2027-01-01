//! Room-level cryptographic isolation, invite codes, and Ed25519 operation signing.
//!
//! Layers three independent protections on top of iroh's QUIC TLS 1.3 transport:
//! - Dedicated ALPN (`/resonance/rooms/1`) rejects any non-Resonance iroh traffic at handshake.
//! - Keyed BLAKE3 room authentication bound to the QUIC-authenticated peer `EndpointId` proves
//!   possession of the 256-bit room secret without transmitting it in plaintext.
//! - Every CRDT operation is signed with the author's Ed25519 `SecretKey` and encrypted in
//!   transit with ChaCha20-Poly1305 AEAD keyed from the room secret (`AAD = room_id`).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use iroh::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use crate::crdt::RoomOp;
use crate::store::SignedRoomOp;

/// Dedicated QUIC ALPN so non-Resonance iroh apps are rejected at the TLS handshake.
pub const ROOMS_ALPN: &[u8] = b"/resonance/rooms/1";

pub const INVITE_PREFIX: &str = "resonance-room://v1/";

const AUTH_KEY_CONTEXT: &str = "resonance-rooms/v1/auth-key";
const AEAD_KEY_CONTEXT: &str = "resonance-rooms/v1/aead-key";

/// 256-bit room secret shared out-of-band via a `resonance-room://v1/...` invite code.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomSecret([u8; 32]);

impl fmt::Debug for RoomSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RoomSecret([REDACTED])")
    }
}

impl RoomSecret {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        fill_random(&mut bytes);
        Self(bytes)
    }

    pub fn to_base64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn from_base64(encoded: &str) -> Result<Self, String> {
        let raw = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .map_err(|e| format!("invalid room secret encoding: {e}"))?;
        let arr: [u8; 32] = raw
            .try_into()
            .map_err(|_| "room secret must be exactly 32 bytes".to_string())?;
        Ok(Self(arr))
    }

    fn derive_auth_key(&self) -> [u8; 32] {
        blake3::derive_key(AUTH_KEY_CONTEXT, &self.0)
    }

    fn derive_aead_key(&self) -> [u8; 32] {
        blake3::derive_key(AEAD_KEY_CONTEXT, &self.0)
    }

    /// Compute keyed BLAKE3 proof binding `room_id`, QUIC-authenticated `peer_id`, and `nonce`.
    pub fn compute_join_mac(&self, room_id: &str, peer_id: &str, nonce: &[u8; 24]) -> [u8; 32] {
        let key = self.derive_auth_key();
        let mut hasher = blake3::Hasher::new_keyed(&key);
        hasher.update(room_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(peer_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(nonce);
        *hasher.finalize().as_bytes()
    }

    /// Constant-time verification of a peer's room membership proof.
    pub fn verify_join_mac(
        &self,
        room_id: &str,
        peer_id: &str,
        nonce: &[u8; 24],
        claimed_mac: &[u8; 32],
    ) -> bool {
        let expected = blake3::Hash::from_bytes(self.compute_join_mac(room_id, peer_id, nonce));
        let actual = blake3::Hash::from_bytes(*claimed_mac);
        expected == actual
    }

    /// AEAD-encrypt arbitrary room wire bytes with ChaCha20-Poly1305 (`AAD = room_id`).
    pub fn encrypt(&self, room_id: &str, plaintext: &[u8]) -> Result<EncryptedFrame, String> {
        let key = self.derive_aead_key();
        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|e| format!("cipher init failed: {e}"))?;
        let mut nonce_bytes = [0u8; 12];
        fill_random(&mut nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: room_id.as_bytes(),
                },
            )
            .map_err(|e| format!("AEAD encrypt failed: {e}"))?;
        Ok(EncryptedFrame {
            nonce_b64: URL_SAFE_NO_PAD.encode(nonce_bytes),
            ciphertext_b64: URL_SAFE_NO_PAD.encode(ciphertext),
        })
    }

    /// Authenticate and decrypt a `ChaCha20Poly1305` room wire frame.
    pub fn decrypt(&self, room_id: &str, frame: &EncryptedFrame) -> Result<Vec<u8>, String> {
        let key = self.derive_aead_key();
        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|e| format!("cipher init failed: {e}"))?;
        let nonce_raw = URL_SAFE_NO_PAD
            .decode(frame.nonce_b64.trim())
            .map_err(|e| format!("invalid nonce base64: {e}"))?;
        if nonce_raw.len() != 12 {
            return Err("invalid AEAD nonce length".into());
        }
        let ciphertext = URL_SAFE_NO_PAD
            .decode(frame.ciphertext_b64.trim())
            .map_err(|e| format!("invalid ciphertext base64: {e}"))?;
        cipher
            .decrypt(
                Nonce::from_slice(&nonce_raw),
                Payload {
                    msg: &ciphertext,
                    aad: room_id.as_bytes(),
                },
            )
            .map_err(|_| "AEAD authentication failed (wrong room secret or tampered frame)".into())
    }
}

/// Encrypted envelope carried over QUIC streams between room peers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedFrame {
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// Out-of-band invite token shared with friends/family to join a collaborative room.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomInvite {
    pub version: u8,
    pub room_id: String,
    pub room_name: String,
    pub room_secret_b64: String,
    pub peer_id: String,
    pub peer_name: String,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
}

impl RoomInvite {
    pub fn encode_uri(&self) -> Result<String, String> {
        let json = serde_json::to_vec(self).map_err(|e| format!("encode invite: {e}"))?;
        Ok(format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
    }

    pub fn decode_uri(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let encoded = trimmed
            .strip_prefix(INVITE_PREFIX)
            .ok_or_else(|| format!("invite code must start with '{INVITE_PREFIX}'"))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|e| format!("invalid invite encoding: {e}"))?;
        let invite: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid invite payload: {e}"))?;
        if invite.version != 1 {
            return Err(format!("unsupported invite version {}", invite.version));
        }
        if invite.room_id.is_empty()
            || invite.room_id.len() > 128
            || !invite.room_id.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("invalid room_id in invite".into());
        }
        let _ = RoomSecret::from_base64(&invite.room_secret_b64)?;
        let _ = PublicKey::from_str(&invite.peer_id)
            .map_err(|e| format!("invalid inviter peer_id: {e}"))?;
        Ok(invite)
    }
}

/// Canonical signing payload for a `RoomOp` so every peer verifies the exact op bytes.
fn op_signing_bytes(op: &RoomOp) -> Result<Vec<u8>, String> {
    let mut bytes = b"resonance-rooms/v1/op\0".to_vec();
    let body = serde_json::to_vec(op).map_err(|e| format!("serialize op for signing: {e}"))?;
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

/// Sign a `RoomOp` with the local peer's Ed25519 `SecretKey`.
pub fn sign_room_op(secret_key: &SecretKey, op: RoomOp) -> Result<SignedRoomOp, String> {
    let payload = op_signing_bytes(&op)?;
    let sig = secret_key.sign(&payload);
    Ok(SignedRoomOp {
        op,
        signature_hex: data_encoding::HEXLOWER.encode(&sig.to_bytes()),
    })
}

/// Verify that a `SignedRoomOp` carries a valid Ed25519 signature matching `op.author_peer_id`.
pub fn verify_signed_op(signed: &SignedRoomOp) -> Result<(), String> {
    let pubkey = PublicKey::from_str(&signed.op.author_peer_id)
        .map_err(|e| format!("invalid author_peer_id '{}': {e}", signed.op.author_peer_id))?;
    let sig_bytes = data_encoding::HEXLOWER_PERMISSIVE
        .decode(signed.signature_hex.as_bytes())
        .map_err(|e| format!("invalid op signature hex: {e}"))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "invalid Ed25519 signature length".to_string())?;
    let sig = Signature::from_bytes(&sig_arr);
    let payload = op_signing_bytes(&signed.op)?;
    pubkey
        .verify(&payload, &sig)
        .map_err(|e| format!("invalid Ed25519 op signature: {e}"))
}

/// Load or generate a persistent Ed25519 identity keypair at `path` (0600 on Unix).
pub fn load_or_create_secret_key(path: &Path) -> Result<SecretKey, String> {
    if path.exists() {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read identity key '{}': {e}", path.display()))?;
        let bytes = data_encoding::HEXLOWER_PERMISSIVE
            .decode(raw.trim().as_bytes())
            .map_err(|e| format!("decode identity key: {e}"))?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "identity key file must contain 32 bytes (64 hex chars)".to_string())?;
        return Ok(SecretKey::from_bytes(&arr));
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("create identity dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let key = SecretKey::generate();
    let encoded = data_encoding::HEXLOWER.encode(&key.to_bytes());
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(path)
            .map_err(|e| format!("create identity key '{}': {e}", path.display()))?;
        f.write_all(encoded.as_bytes())
            .map_err(|e| format!("write identity key '{}': {e}", path.display()))?;
    }
    Ok(key)
}

pub fn random_nonce_24() -> [u8; 24] {
    let mut out = [0u8; 24];
    fill_random(&mut out);
    out
}

fn fill_random(buf: &mut [u8]) {
    // Combine OS CSPRNG from iroh's Ed25519 SecretKey::generate() via BLAKE3 XOF
    let seed = SecretKey::generate().to_bytes();
    let mut xof = blake3::Hasher::new_keyed(&seed).finalize_xof();
    xof.fill(buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crdt::{OpClock, RoomOpKind};

    #[test]
    fn test_room_secret_mac_aead_invite_and_op_signature() {
        let secret = RoomSecret::generate();
        let wrong_secret = RoomSecret::generate();
        let key = SecretKey::generate();
        let peer_id = key.public().to_string();

        // Join MAC verification
        let nonce = random_nonce_24();
        let mac = secret.compute_join_mac("room-abc", &peer_id, &nonce);
        assert!(secret.verify_join_mac("room-abc", &peer_id, &nonce, &mac));
        assert!(!wrong_secret.verify_join_mac("room-abc", &peer_id, &nonce, &mac));
        assert!(!secret.verify_join_mac("room-other", &peer_id, &nonce, &mac));

        // AEAD encryption & tamper rejection
        let frame = secret.encrypt("room-abc", b"hello room").unwrap();
        assert_eq!(secret.decrypt("room-abc", &frame).unwrap(), b"hello room");
        assert!(wrong_secret.decrypt("room-abc", &frame).is_err());
        assert!(secret.decrypt("room-other", &frame).is_err());

        // Invite URI round-trip
        let invite = RoomInvite {
            version: 1,
            room_id: "room-abc".into(),
            room_name: "Friday Vinyl".into(),
            room_secret_b64: secret.to_base64(),
            peer_id: peer_id.clone(),
            peer_name: "Alice".into(),
            relay_url: Some("https://relay.example.com".into()),
            direct_addrs: vec!["127.0.0.1:4567".into()],
        };
        let uri = invite.encode_uri().unwrap();
        assert!(uri.starts_with(INVITE_PREFIX));
        let decoded = RoomInvite::decode_uri(&uri).unwrap();
        assert_eq!(decoded.room_id, "room-abc");
        assert_eq!(decoded.room_name, "Friday Vinyl");

        // Ed25519 op signing & tamper detection
        let op = RoomOp {
            op_id: "op-1".into(),
            room_id: "room-abc".into(),
            clock: OpClock {
                lamport: 1,
                peer_id: peer_id.clone(),
            },
            author_peer_id: peer_id,
            kind: RoomOpKind::DeleteTrack {
                entry_id: "e1".into(),
            },
        };
        let mut signed = sign_room_op(&key, op).unwrap();
        verify_signed_op(&signed).unwrap();
        signed.op.room_id = "tampered".into();
        assert!(verify_signed_op(&signed).is_err());
    }

    #[test]
    fn test_room_invite_rejects_malformed_room_ids() {
        let secret = RoomSecret::generate();
        let key = SecretKey::generate();
        let peer_id = key.public().to_string();
        let oversized = "r".repeat(200);

        for bad_room_id in ["", "   ", "room with space", "room\nnewline", "🎵room", &oversized] {
            let invite = RoomInvite {
                version: 1,
                room_id: bad_room_id.into(),
                room_name: "Test".into(),
                room_secret_b64: secret.to_base64(),
                peer_id: peer_id.clone(),
                peer_name: "Alice".into(),
                relay_url: None,
                direct_addrs: vec![],
            };
            let uri = invite.encode_uri().unwrap();
            assert!(
                RoomInvite::decode_uri(&uri).is_err(),
                "expected invite with bad room_id '{bad_room_id}' to fail decode"
            );
        }
    }
}

