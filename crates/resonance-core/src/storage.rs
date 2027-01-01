use serde::{Deserialize, Serialize};
use std::fmt;

use crate::error::{ResonanceError, Result};

/// Supported network attached storage (NAS) protocols for remote music libraries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkShareProtocol {
    /// SMB / CIFS (Synology, TrueNAS, Unraid, QNAP, Windows, Samba).
    Smb,
    /// Network File System (NFSv3 / NFSv4 on Linux, TrueNAS, Synology, BSD).
    Nfs,
}

impl NetworkShareProtocol {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Smb => "SMB / CIFS",
            Self::Nfs => "NFS",
        }
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Smb => "smb",
            Self::Nfs => "nfs",
        }
    }

    pub fn from_db_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "smb" | "cifs" => Ok(Self::Smb),
            "nfs" => Ok(Self::Nfs),
            other => Err(ResonanceError::InvalidArgument(format!(
                "unsupported network share protocol: '{other}'"
            ))),
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Smb => 445,
            Self::Nfs => 2049,
        }
    }
}

impl fmt::Display for NetworkShareProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.display_name())
    }
}

/// NFS security flavor (`sec=` mount option).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NfsSecurity {
    /// Standard unauthenticated UID/GID trust (`sec=sys`).
    #[default]
    Sys,
    /// Kerberos v5 authentication (`sec=krb5`).
    Krb5,
    /// Kerberos v5 authentication + integrity protection (`sec=krb5i`).
    Krb5i,
    /// Kerberos v5 authentication + privacy encryption (`sec=krb5p`).
    Krb5p,
}

impl NfsSecurity {
    pub fn as_mount_opt(self) -> &'static str {
        match self {
            Self::Sys => "sys",
            Self::Krb5 => "krb5",
            Self::Krb5i => "krb5i",
            Self::Krb5p => "krb5p",
        }
    }

    pub fn from_str_opt(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "sys" | "none" | "guest" => Ok(Self::Sys),
            "krb5" => Ok(Self::Krb5),
            "krb5i" => Ok(Self::Krb5i),
            "krb5p" => Ok(Self::Krb5p),
            other => Err(ResonanceError::InvalidArgument(format!(
                "unsupported NFS security flavor '{other}' (expected sys, krb5, krb5i, or krb5p)"
            ))),
        }
    }

    pub fn is_authenticated(self) -> bool {
        !matches!(self, Self::Sys)
    }
}

/// Live mount state of a configured NAS share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ShareMountStatus {
    Mounted,
    Unmounted,
    Error { message: String },
}

/// Public representation of a configured SMB/NFS network share.
///
/// Passwords are intentionally excluded from this struct so secrets can never
/// be leaked over REST API responses, WebSocket events, or diagnostic logs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkShare {
    pub id: String,
    pub name: String,
    pub protocol: NetworkShareProtocol,
    pub host: String,
    pub share_path: String,
    pub mount_point: String,
    /// `false` for guest / unauthenticated access; `true` for authenticated SMB/NFS.
    pub authenticated: bool,
    pub username: Option<String>,
    pub domain: Option<String>,
    pub read_only: bool,
    pub protocol_version: Option<String>,
    pub nfs_security: Option<NfsSecurity>,
    pub extra_options: Option<String>,
    pub auto_mount: bool,
    pub status: ShareMountStatus,
    pub created_at: i64,
    pub updated_at: i64,
}

impl NetworkShare {
    /// Canonical remote URI string (e.g. `//192.168.1.20/music` for SMB or `192.168.1.20:/volume1/music` for NFS).
    pub fn remote_source(&self) -> String {
        match self.protocol {
            NetworkShareProtocol::Smb => {
                let clean = self.share_path.trim_start_matches('/');
                format!("//{}/{clean}", self.host)
            }
            NetworkShareProtocol::Nfs => {
                let clean = if self.share_path.starts_with('/') {
                    self.share_path.clone()
                } else {
                    format!("/{}", self.share_path)
                };
                format!("{}:{clean}", self.host)
            }
        }
    }
}

/// Request payload to add and connect a new SMB or NFS NAS share.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateNetworkShareRequest {
    pub name: String,
    pub protocol: NetworkShareProtocol,
    pub host: String,
    pub share_path: String,
    /// Reserved field; must be omitted or `None`. Any non-empty custom `mount_point` is
    /// rejected with `400 Bad Request` because Resonance always allocates `<data_dir>/mounts/<id>`.
    #[serde(default)]
    pub mount_point: Option<String>,
    /// `false` for guest / unauthenticated shares; `true` for authenticated shares.
    #[serde(default)]
    pub authenticated: bool,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    /// Defaults to `true` so audiophile music masters are protected from accidental writes.
    #[serde(default = "default_true")]
    pub read_only: bool,
    /// Optional protocol version (e.g. `"3.0"` / `"3.1.1"` for SMB, `"4.2"` / `"3"` for NFS).
    #[serde(default)]
    pub protocol_version: Option<String>,
    /// Optional NFS security flavor (`sys` for unauthenticated, `krb5`/`krb5i`/`krb5p` for Kerberos).
    #[serde(default)]
    pub nfs_security: Option<NfsSecurity>,
    #[serde(default)]
    pub extra_options: Option<String>,
    #[serde(default = "default_true")]
    pub auto_mount: bool,
    /// Mount and scan immediately upon creation (default: `true`).
    #[serde(default = "default_true")]
    pub mount_now: bool,
}

fn default_true() -> bool {
    true
}

impl CreateNetworkShareRequest {
    /// Validate and normalize host, share path, authentication fields, and mount options
    /// to prevent option injection or malformed mount specifications.
    pub fn validate(&mut self) -> Result<()> {
        self.name = self.name.trim().to_string();
        self.host = self
            .host
            .trim()
            .trim_start_matches("smb://")
            .trim_start_matches("nfs://")
            .trim_start_matches("//")
            .trim_end_matches('/')
            .to_string();
        self.share_path = self.share_path.trim().replace('\\', "/");

        if self.name.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "share name cannot be empty".into(),
            ));
        }
        if self.host.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "NAS host / IP address cannot be empty".into(),
            ));
        }
        if self.host.starts_with('-')
            || self.host.contains(['/', '\\', ',', ' ', '\t', '\n', '\r', '\0'])
        {
            return Err(ResonanceError::InvalidArgument(format!(
                "invalid NAS host '{}': must be a hostname or IP address without leading '-', spaces, or slashes",
                self.host
            )));
        }
        if self.share_path.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "share / export path cannot be empty".into(),
            ));
        }
        if self.share_path.contains(['\n', '\r', '\0']) {
            return Err(ResonanceError::InvalidArgument(
                "share path contains invalid control characters".into(),
            ));
        }

        // Normalize share path by protocol
        match self.protocol {
            NetworkShareProtocol::Smb => {
                self.share_path = self.share_path.trim_matches('/').to_string();
                if self.share_path.is_empty() {
                    return Err(ResonanceError::InvalidArgument(
                        "SMB share name cannot be empty (e.g. 'music' or 'media/flac')".into(),
                    ));
                }
            }
            NetworkShareProtocol::Nfs => {
                if !self.share_path.starts_with('/') {
                    self.share_path = format!("/{}", self.share_path);
                }
            }
        }

        if let Some(ref mp) = self.mount_point
            && !mp.trim().is_empty()
        {
            return Err(ResonanceError::InvalidArgument(
                "custom mount_point paths are not permitted; Resonance manages share mount points automatically".into(),
            ));
        }
        self.mount_point = None;

        // Validate authentication fields cleanly
        if self.authenticated {
            match self.protocol {
                NetworkShareProtocol::Smb => {
                    let user = self
                        .username
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            ResonanceError::InvalidArgument(
                                "authenticated SMB share requires a non-empty username".into(),
                            )
                        })?;
                    if user.contains([',', '\n', '\r', '\0']) {
                        return Err(ResonanceError::InvalidArgument(
                            "SMB username contains invalid control or separator characters".into(),
                        ));
                    }
                    self.username = Some(user.to_string());
                    if let Some(ref pw) = self.password
                        && pw.contains(['\n', '\r', '\0'])
                    {
                        return Err(ResonanceError::InvalidArgument(
                            "SMB password contains invalid newline/NUL characters".into(),
                        ));
                    }
                    if let Some(ref dom) = self.domain {
                        let d = dom.trim();
                        if d.contains([',', '\n', '\r', '\0']) {
                            return Err(ResonanceError::InvalidArgument(
                                "SMB domain contains invalid control or separator characters".into(),
                            ));
                        }
                        self.domain = if d.is_empty() {
                            None
                        } else {
                            Some(d.to_string())
                        };
                    }
                }
                NetworkShareProtocol::Nfs => {
                    // For authenticated NFS, default to Kerberos integrity (`krb5i`) unless user specified krb5/krb5p
                    let sec = self.nfs_security.unwrap_or(NfsSecurity::Krb5i);
                    if !sec.is_authenticated() {
                        return Err(ResonanceError::InvalidArgument(
                            "authenticated NFS share requires Kerberos security (krb5, krb5i, or krb5p); set authenticated=false for standard sec=sys".into(),
                        ));
                    }
                    self.nfs_security = Some(sec);
                }
            }
        } else {
            // Guest / unauthenticated share: clear any accidental credential fields
            self.username = None;
            self.password = None;
            self.domain = None;
            if self.protocol == NetworkShareProtocol::Nfs {
                self.nfs_security = Some(NfsSecurity::Sys);
            }
        }

        if let Some(ref ver) = self.protocol_version {
            let v = ver.trim();
            if v.is_empty() {
                self.protocol_version = None;
            } else if !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
                return Err(ResonanceError::InvalidArgument(format!(
                    "invalid protocol version '{v}'"
                )));
            } else {
                self.protocol_version = Some(v.to_string());
            }
        }

        if let Some(ref extra) = self.extra_options {
            let e = extra.trim();
            if e.is_empty() {
                self.extra_options = None;
            } else {
                self.extra_options = Some(validate_safe_extra_mount_options(e)?);
            }
        }

        Ok(())
    }
}

/// Validate `extra_options` against an explicit allowlist of safe, read-only mount options
/// so callers cannot override `ro`/`nosuid`/`nodev`/`noexec` or inject `credentials=` / `bind`.
pub fn validate_safe_extra_mount_options(raw: &str) -> Result<String> {
    if raw.contains(['\n', '\r', '\0', ';', '`', '$', ' ', '\t']) {
        return Err(ResonanceError::InvalidArgument(
            "extra mount options contain disallowed characters".into(),
        ));
    }
    let mut normalized = Vec::new();
    for token in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if let Some((key, val)) = token.split_once('=') {
            let allowed = match key {
                "uid" | "gid" | "timeo" | "retrans" | "rsize" | "wsize" | "actimeo"
                | "acregmin" | "acregmax" | "acdirmin" | "acdirmax" | "port" | "mountport" => {
                    val.parse::<u32>().is_ok()
                }
                "file_mode" | "dir_mode" => {
                    val.len() <= 4
                        && !val.is_empty()
                        && val.chars().all(|c| matches!(c, '0'..='7'))
                }
                "cache" => matches!(val, "none" | "strict" | "loose"),
                "iocharset" => matches!(val, "utf8" | "utf-8"),
                "proto" => matches!(val, "tcp" | "udp"),
                "sec" => matches!(val, "sys" | "krb5" | "krb5i" | "krb5p" | "ntlmssp" | "ntlmv2"),
                _ => false,
            };
            if !allowed {
                return Err(ResonanceError::InvalidArgument(format!(
                    "mount option '{token}' is not permitted"
                )));
            }
            normalized.push(token.to_string());
        } else {
            let allowed_flag = matches!(
                token,
                "noserverino"
                    | "soft"
                    | "hard"
                    | "intr"
                    | "nolock"
                    | "noatime"
                    | "nodiratime"
                    | "nobrl"
                    | "noperm"
                    | "noacl"
                    | "nocase"
                    | "posix"
                    | "nounix"
                    | "seal"
                    | "mfsymlinks"
                    | "resvport"
                    | "noresvport"
                    | "tcp"
                    | "udp"
                    | "ro"
                    | "nosuid"
                    | "nodev"
                    | "noexec"
            );
            if !allowed_flag {
                return Err(ResonanceError::InvalidArgument(format!(
                    "mount option '{token}' is not permitted"
                )));
            }
            normalized.push(token.to_string());
        }
    }
    Ok(normalized.join(","))
}

/// Diagnostic result returned when testing connectivity/mountability of a NAS share.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareTestResult {
    pub reachable: bool,
    pub mounted: bool,
    pub protocol: NetworkShareProtocol,
    pub remote_source: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_smb_and_nfs_validation_and_secret_exclusion() {
        // Guest SMB normalizes smb:// prefix and backslashes
        let mut guest_smb = CreateNetworkShareRequest {
            name: "Synology Guest".into(),
            protocol: NetworkShareProtocol::Smb,
            host: "smb://192.168.1.20/".into(),
            share_path: "\\music\\flac\\".into(),
            mount_point: None,
            authenticated: false,
            username: Some("should_be_cleared".into()),
            password: Some("secret".into()),
            domain: None,
            read_only: true,
            protocol_version: Some("3.0".into()),
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        };
        guest_smb.validate().unwrap();
        assert_eq!(guest_smb.host, "192.168.1.20");
        assert_eq!(guest_smb.share_path, "music/flac");
        assert!(guest_smb.username.is_none());
        assert!(guest_smb.password.is_none());

        // Authenticated SMB without username must fail
        let mut bad_auth_smb = CreateNetworkShareRequest {
            name: "NAS Auth".into(),
            protocol: NetworkShareProtocol::Smb,
            host: "192.168.1.20".into(),
            share_path: "music".into(),
            mount_point: None,
            authenticated: true,
            username: None,
            password: Some("pass".into()),
            domain: None,
            read_only: true,
            protocol_version: None,
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        };
        assert!(bad_auth_smb.validate().is_err());

        // Option injection in host must fail
        let mut bad_host = guest_smb.clone();
        bad_host.host = "192.168.1.20,exec".into();
        assert!(bad_host.validate().is_err());

        // Authenticated NFS defaults to Kerberos krb5i and normalizes leading slash
        let mut auth_nfs = CreateNetworkShareRequest {
            name: "TrueNAS Kerberos".into(),
            protocol: NetworkShareProtocol::Nfs,
            host: "192.168.1.30".into(),
            share_path: "mnt/tank/music".into(),
            mount_point: None,
            authenticated: true,
            username: None,
            password: None,
            domain: None,
            read_only: true,
            protocol_version: Some("4.2".into()),
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        };
        auth_nfs.validate().unwrap();
        assert_eq!(auth_nfs.share_path, "/mnt/tank/music");
        assert_eq!(auth_nfs.nfs_security, Some(NfsSecurity::Krb5i));

        // Unauthenticated NFS forces sec=sys
        let mut guest_nfs = auth_nfs.clone();
        guest_nfs.authenticated = false;
        guest_nfs.validate().unwrap();
        assert_eq!(guest_nfs.nfs_security, Some(NfsSecurity::Sys));
    }
}
