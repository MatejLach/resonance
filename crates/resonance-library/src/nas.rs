//! Network Attached Storage (NAS) manager supporting SMB/CIFS and NFS shares
//! (both authenticated and guest/unauthenticated).
//!
//! Security & Reliability:
//! - SMB credentials are never passed on the command line (argv). Instead, a temporary
//!   `0o600` credentials file is created for `mount -t cifs -o credentials=...` and
//!   automatically wiped on drop via RAII (`TempCredentialsFile`).
//! - Defaults to read-only (`ro`) mounts so audiophile lossless masters cannot be modified.
//! - Uses a clean `MountDriver` trait so production OS mounts (`SystemMountDriver`) and
//!   automated integration tests (`MockMountDriver`) share the exact same manager logic.

use async_trait::async_trait;
use resonance_core::{
    CreateNetworkShareRequest, NetworkShare, NetworkShareProtocol, NfsSecurity, ResonanceError,
    Result, ScanReport, ServerEvent, ShareMountStatus, ShareTestResult,
};
use resonance_db::{Database, StoredNetworkShare};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{RwLock, broadcast};
use tracing::{info, warn};
use uuid::Uuid;

use crate::LibraryScanner;

/// Structured command plan for OS mount invocation (unit-testable without root privileges).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountCommandPlan {
    pub program: String,
    pub args: Vec<String>,
}

/// Abstract OS mount backend implemented by `SystemMountDriver` (Linux/macOS/Windows)
/// and `MockMountDriver` (automated test suite).
#[async_trait]
pub trait MountDriver: Send + Sync {
    async fn mount(&self, stored: &StoredNetworkShare) -> Result<()>;
    async fn unmount(&self, mount_point: &Path) -> Result<()>;
    async fn is_mounted(&self, mount_point: &Path) -> Result<bool>;
    async fn test_connection(&self, stored: &StoredNetworkShare) -> Result<ShareTestResult>;

    fn default_mount_point(
        &self,
        id: &str,
        _req: &CreateNetworkShareRequest,
        mounts_base_dir: &Path,
    ) -> String {
        mounts_base_dir.join(id).to_string_lossy().to_string()
    }
}

/// RAII temporary CIFS credentials file with strict `0o600` permissions on Unix.
/// Always deleted on drop so credentials never linger on disk.
pub struct TempCredentialsFile {
    path: PathBuf,
}

impl TempCredentialsFile {
    pub fn create(
        username: &str,
        password: Option<&str>,
        domain: Option<&str>,
    ) -> Result<Self> {
        let dir = std::env::temp_dir();
        let file_name = format!("resonance-cifs-cred-{}.tmp", Uuid::new_v4());
        let path = dir.join(file_name);

        let mut content = String::new();
        content.push_str("username=");
        content.push_str(username);
        content.push('\n');
        content.push_str("password=");
        content.push_str(password.unwrap_or(""));
        content.push('\n');
        if let Some(dom) = domain.filter(|d| !d.trim().is_empty()) {
            content.push_str("domain=");
            content.push_str(dom);
            content.push('\n');
        }

        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }

        #[cfg(not(unix))]
        {
            std::fs::write(&path, content.as_bytes())?;
        }

        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCredentialsFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Build the exact Linux `mount` command plan for an SMB/CIFS or NFS share.
///
/// Guarantees:
/// - SMB passwords are never placed in command-line arguments.
/// - Authenticated SMB uses `credentials=<0600-tempfile>`.
/// - Guest SMB uses `guest` (unauthenticated).
/// - Unauthenticated NFS uses `sec=sys`.
/// - Authenticated NFS uses Kerberos (`sec=krb5` / `sec=krb5i` / `sec=krb5p`).
pub fn build_linux_mount_plan(
    stored: &StoredNetworkShare,
    cifs_cred_file: Option<&Path>,
) -> Result<MountCommandPlan> {
    let share = &stored.share;
    if share.host.trim().starts_with('-') || share.mount_point.trim().starts_with('-') {
        return Err(ResonanceError::InvalidArgument(
            "NAS host and mount_point cannot start with '-'".into(),
        ));
    }
    let source = share.remote_source();
    let mut opts: Vec<String> = Vec::new();
    let safe_extra = match share.extra_options.as_deref().map(str::trim) {
        Some(e) if !e.is_empty() => Some(resonance_core::validate_safe_extra_mount_options(e)?),
        _ => None,
    };

    match share.protocol {
        NetworkShareProtocol::Smb => {
            if share.authenticated {
                let cred_path = cifs_cred_file.ok_or_else(|| {
                    ResonanceError::Config(
                        "authenticated SMB mount requires a 0600 credentials file".into(),
                    )
                })?;
                opts.push(format!("credentials={}", cred_path.display()));
            } else {
                opts.push("guest".into());
            }

            opts.push(if share.read_only { "ro" } else { "rw" }.into());
            opts.push("nosuid".into());
            opts.push("nodev".into());
            opts.push("noexec".into());
            opts.push("iocharset=utf8".into());
            opts.push("noserverino".into());

            if let Some(ref ver) = share.protocol_version {
                opts.push(format!("vers={ver}"));
            }
            if let Some(extra) = safe_extra {
                opts.push(extra);
            }

            Ok(MountCommandPlan {
                program: "mount".into(),
                args: vec![
                    "-t".into(),
                    "cifs".into(),
                    "-o".into(),
                    opts.join(","),
                    "--".into(),
                    source,
                    share.mount_point.clone(),
                ],
            })
        }
        NetworkShareProtocol::Nfs => {
            let sec = if share.authenticated {
                share.nfs_security.unwrap_or(NfsSecurity::Krb5i)
            } else {
                NfsSecurity::Sys
            };
            opts.push(format!("sec={}", sec.as_mount_opt()));
            opts.push(if share.read_only { "ro" } else { "rw" }.into());
            opts.push("nosuid".into());
            opts.push("nodev".into());
            opts.push("noexec".into());
            opts.push("soft".into());
            opts.push("timeo=30".into());

            let is_v3 = share
                .protocol_version
                .as_deref()
                .is_some_and(|v| v.starts_with('3'));
            if is_v3 {
                opts.push("nolock".into());
            }
            if let Some(ref ver) = share.protocol_version {
                opts.push(format!("vers={ver}"));
            }
            if let Some(extra) = safe_extra {
                opts.push(extra);
            }

            Ok(MountCommandPlan {
                program: "mount".into(),
                args: vec![
                    "-t".into(),
                    "nfs".into(),
                    "-o".into(),
                    opts.join(","),
                    "--".into(),
                    source,
                    share.mount_point.clone(),
                ],
            })
        }
    }
}

/// Parse Linux `/proc/mounts` contents to check whether `target` is actively mounted.
/// Properly unescapes `/proc/mounts` octal escapes (`\040` for space, `\011` for tab, `\134` for `\`).
pub fn is_path_in_proc_mounts(proc_mounts: &str, target: &Path) -> bool {
    let target_str = target.to_string_lossy();
    let normalized_target = target_str.trim_end_matches('/');

    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let _device = fields.next();
        let Some(raw_mount_point) = fields.next() else {
            continue;
        };
        let unescaped = raw_mount_point
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\134", "\\");
        if unescaped.trim_end_matches('/') == normalized_target {
            return true;
        }
    }
    false
}

/// Linux privilege strategy for mounting and unmounting NAS shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxMountPrivilegeMode {
    /// Running as root (`euid == 0`): invoke `mount` / `umount` directly.
    DirectCommand,
    /// Running as a non-root service with `CAP_SYS_ADMIN` (for example
    /// `resonance-server.service` with `AmbientCapabilities=CAP_SYS_ADMIN`):
    /// invoke Linux `mount(2)` / `umount2(2)` directly because util-linux
    /// `mount(8)` restricts options whenever `ruid != 0`.
    DirectSyscall,
    /// Running as an unprivileged desktop user: elevate only the `mount` /
    /// `umount` invocation via Polkit (`pkexec`).
    PolkitPkexec { pkexec_path: PathBuf },
    /// Unprivileged headless execution without `CAP_SYS_ADMIN` or `pkexec`:
    /// attempt `mount` / `umount` directly (succeeds if an `/etc/fstab` user
    /// entry exists) and return a clear error otherwise.
    UnprivilegedFallback,
}

/// Bit position of `CAP_SYS_ADMIN` in Linux capability bitmasks.
const CAP_SYS_ADMIN_BIT: u32 = 21;

/// Parse Linux `/proc/self/status` and report whether `CapEff` includes `CAP_SYS_ADMIN`.
pub fn parse_cap_eff_has_sys_admin(proc_status: &str) -> bool {
    for line in proc_status.lines() {
        let Some(rest) = line.strip_prefix("CapEff:") else {
            continue;
        };
        let hex = rest.trim();
        if let Ok(mask) = u64::from_str_radix(hex, 16) {
            return (mask & (1u64 << CAP_SYS_ADMIN_BIT)) != 0;
        }
    }
    false
}

/// Choose how Linux mount/unmount operations should obtain kernel privilege.
pub fn select_linux_privilege_mode(
    euid: u32,
    has_cap_sys_admin: bool,
    has_gui_session: bool,
    pkexec_path: Option<PathBuf>,
) -> LinuxMountPrivilegeMode {
    if euid == 0 {
        LinuxMountPrivilegeMode::DirectCommand
    } else if has_cap_sys_admin {
        LinuxMountPrivilegeMode::DirectSyscall
    } else if has_gui_session {
        match pkexec_path {
            Some(path) => LinuxMountPrivilegeMode::PolkitPkexec { pkexec_path: path },
            None => LinuxMountPrivilegeMode::UnprivilegedFallback,
        }
    } else {
        LinuxMountPrivilegeMode::UnprivilegedFallback
    }
}

/// Wrap a `mount` or `umount` command plan with `pkexec` using an absolute helper path.
///
/// For SMB/CIFS mounts invoked via `pkexec`, appends `uid=<uid>,gid=<gid>` unless the
/// caller already provided `uid=` or `gid=` in `extra_options`, ensuring the desktop user
/// has readable ownership over the mounted share.
pub fn wrap_plan_for_pkexec(
    plan: &MountCommandPlan,
    pkexec_path: &Path,
    resolved_program: &Path,
    cifs_uid_gid: Option<(u32, u32)>,
) -> MountCommandPlan {
    let mut wrapped_args = Vec::with_capacity(plan.args.len() + 1);
    wrapped_args.push(resolved_program.to_string_lossy().into_owned());

    let is_cifs = plan
        .args
        .windows(2)
        .any(|w| w[0] == "-t" && w[1] == "cifs");

    let mut i = 0;
    while i < plan.args.len() {
        if is_cifs && plan.args[i] == "-o" && i + 1 < plan.args.len() {
            wrapped_args.push(plan.args[i].clone());
            let mut opt_str = plan.args[i + 1].clone();
            if let Some((uid, gid)) = cifs_uid_gid {
                let has_uid = opt_str.split(',').any(|o| o.starts_with("uid="));
                let has_gid = opt_str.split(',').any(|o| o.starts_with("gid="));
                if !has_uid {
                    if !opt_str.is_empty() {
                        opt_str.push(',');
                    }
                    opt_str.push_str(&format!("uid={uid}"));
                }
                if !has_gid {
                    if !opt_str.is_empty() {
                        opt_str.push(',');
                    }
                    opt_str.push_str(&format!("gid={gid}"));
                }
            }
            wrapped_args.push(opt_str);
            i += 2;
        } else {
            wrapped_args.push(plan.args[i].clone());
            i += 1;
        }
    }

    MountCommandPlan {
        program: pkexec_path.to_string_lossy().into_owned(),
        args: wrapped_args,
    }
}

/// Detect Polkit dismissal or authentication-agent failures from `pkexec` exit codes.
pub fn classify_pkexec_failure(code: Option<i32>, stderr: &str, action: &str) -> Option<String> {
    let lower = stderr.to_ascii_lowercase();
    if code == Some(126) || lower.contains("request dismissed") || lower.contains("dismissed") {
        return Some(format!(
            "{action} canceled: administrator authentication was dismissed."
        ));
    }
    if code == Some(127)
        && (lower.contains("not authorized")
            || lower.contains("authentication agent")
            || lower.contains("error executing command as another user")
            || stderr.trim().is_empty())
    {
        return Some(format!(
            "{action} failed: Polkit authentication is unavailable or was denied (ensure a desktop Polkit agent is running)."
        ));
    }
    None
}

/// Name of the Linux filesystem mount helper required by `mount -t <fs>`.
pub fn linux_mount_helper_name(protocol: NetworkShareProtocol) -> &'static str {
    match protocol {
        NetworkShareProtocol::Nfs => "mount.nfs",
        NetworkShareProtocol::Smb => "mount.cifs",
    }
}

/// Validate that the required Linux mount helper (`mount.nfs` / `mount.cifs`) is installed
/// before prompting for Polkit administrator authentication.
pub fn check_linux_mount_helper(protocol: NetworkShareProtocol, helper_found: bool) -> Result<()> {
    if helper_found {
        return Ok(());
    }
    let msg = match protocol {
        NetworkShareProtocol::Nfs => "NFS mounting requires `nfs-utils` (mount.nfs not found)",
        NetworkShareProtocol::Smb => "SMB mounting requires `cifs-utils` (mount.cifs not found)",
    };
    Err(ResonanceError::Network(msg.into()))
}

/// Parameters passed to the Linux `mount(2)` syscall when running with `CAP_SYS_ADMIN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelMountSpec {
    pub source: String,
    pub target: String,
    pub fstype: String,
    pub flags: u64,
    pub data: String,
}

/// Linux `MS_*` mount flags mirrored as constants so option builders stay testable on all platforms.
const LINUX_MS_RDONLY: u64 = 1;
const LINUX_MS_NOSUID: u64 = 2;
const LINUX_MS_NODEV: u64 = 4;
const LINUX_MS_NOEXEC: u64 = 8;

/// Build kernel `mount(2)` arguments for Linux headless services holding `CAP_SYS_ADMIN`.
pub fn build_linux_kernel_mount_spec(
    stored: &StoredNetworkShare,
    resolved_ip: IpAddr,
    uid_gid: (u32, u32),
) -> Result<KernelMountSpec> {
    let share = &stored.share;
    let mut flags = LINUX_MS_NOSUID | LINUX_MS_NODEV | LINUX_MS_NOEXEC;
    if share.read_only {
        flags |= LINUX_MS_RDONLY;
    }

    match share.protocol {
        NetworkShareProtocol::Nfs => {
            if let Some(ref ver) = share.protocol_version
                && ver.starts_with('3')
            {
                return Err(ResonanceError::Network(
                    "NFSv3 requires userspace mount.nfs (RPC mountd); use NFSv4 (default or vers=4.2) for headless CAP_SYS_ADMIN mounts, or mount via /etc/fstab"
                        .into(),
                ));
            }

            let sec = if share.authenticated {
                share.nfs_security.unwrap_or(NfsSecurity::Krb5i)
            } else {
                NfsSecurity::Sys
            };
            let vers = share.protocol_version.as_deref().unwrap_or("4.2");

            let mut opts = vec![
                format!("addr={resolved_ip}"),
                format!("vers={vers}"),
                format!("sec={}", sec.as_mount_opt()),
                "soft".into(),
                "timeo=30".into(),
            ];
            if let Some(ref extra) = share.extra_options
                && !extra.trim().is_empty()
            {
                opts.push(resonance_core::validate_safe_extra_mount_options(extra.trim())?);
            }

            Ok(KernelMountSpec {
                source: share.remote_source(),
                target: share.mount_point.clone(),
                fstype: "nfs4".into(),
                flags,
                data: opts.join(","),
            })
        }
        NetworkShareProtocol::Smb => {
            let mut opts = vec![format!("ip={resolved_ip}")];
            if share.authenticated {
                let user = share.username.as_deref().ok_or_else(|| {
                    ResonanceError::InvalidArgument(
                        "authenticated SMB share missing username".into(),
                    )
                })?;
                if user.contains(['\0', ','])
                    || stored.password.as_deref().unwrap_or("").contains('\0')
                    || share.domain.as_deref().unwrap_or("").contains(['\0', ','])
                {
                    return Err(ResonanceError::InvalidArgument(
                        "SMB credentials contain disallowed control or separator characters".into(),
                    ));
                }
                opts.push(format!("username={user}"));
                let escaped_pass = stored.password.as_deref().unwrap_or("").replace(',', ",,");
                opts.push(format!("password={escaped_pass}"));
                if let Some(ref dom) = share.domain
                    && !dom.trim().is_empty()
                {
                    opts.push(format!("domain={}", dom.trim()));
                }
            } else {
                opts.push("guest".into());
            }

            opts.push("iocharset=utf8".into());
            opts.push("noserverino".into());

            let safe_extra = match share.extra_options.as_deref().map(str::trim) {
                Some(e) if !e.is_empty() => Some(resonance_core::validate_safe_extra_mount_options(e)?),
                _ => None,
            };
            let extra_str = safe_extra.as_deref().unwrap_or("");
            if !extra_str.split(',').any(|o| o.trim().starts_with("uid=")) {
                opts.push(format!("uid={}", uid_gid.0));
            }
            if !extra_str.split(',').any(|o| o.trim().starts_with("gid=")) {
                opts.push(format!("gid={}", uid_gid.1));
            }
            if let Some(ref ver) = share.protocol_version {
                opts.push(format!("vers={ver}"));
            }
            if !extra_str.is_empty() {
                opts.push(extra_str.to_string());
            }

            Ok(KernelMountSpec {
                source: share.remote_source(),
                target: share.mount_point.clone(),
                fstype: "cifs".into(),
                flags,
                data: opts.join(","),
            })
        }
    }
}

#[cfg(target_os = "linux")]
fn find_linux_executable(name: &str) -> Option<PathBuf> {
    let standard_dirs = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
    for dir in standard_dirs {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn has_graphical_desktop_session() -> bool {
    let has_display = std::env::var_os("DISPLAY")
        .is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if has_display {
        return true;
    }
    std::env::var("XDG_SESSION_TYPE")
        .map(|s| matches!(s.as_str(), "wayland" | "x11"))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn current_linux_uid_gid() -> (u32, u32) {
    // SAFETY: geteuid and getegid are thread-safe POSIX getters with no preconditions.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

#[cfg(target_os = "linux")]
fn detect_linux_privilege_mode() -> LinuxMountPrivilegeMode {
    let (euid, _) = current_linux_uid_gid();
    let has_cap_sys_admin = std::fs::read_to_string("/proc/self/status")
        .map(|s| parse_cap_eff_has_sys_admin(&s))
        .unwrap_or(false);
    let has_gui = has_graphical_desktop_session();
    let pkexec_path = if has_gui {
        find_linux_executable("pkexec")
    } else {
        None
    };
    select_linux_privilege_mode(euid, has_cap_sys_admin, has_gui, pkexec_path)
}

#[cfg(target_os = "linux")]
async fn resolve_share_ip(host: &str, protocol: NetworkShareProtocol) -> Result<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    let port = protocol.default_port();
    let addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| ResonanceError::Network(format!("failed to resolve host '{host}': {e}")))?
        .collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .map(|a| a.ip())
        .ok_or_else(|| ResonanceError::Network(format!("no IP addresses resolved for '{host}'")))
}

#[cfg(target_os = "linux")]
async fn linux_kernel_mount(spec: KernelMountSpec) -> Result<()> {
    use std::ffi::CString;

    tokio::task::spawn_blocking(move || {
        let source = CString::new(spec.source.as_str()).map_err(|_| {
            ResonanceError::InvalidArgument("mount source contains NUL byte".into())
        })?;
        let target = CString::new(spec.target.as_str()).map_err(|_| {
            ResonanceError::InvalidArgument("mount target contains NUL byte".into())
        })?;
        let fstype = CString::new(spec.fstype.as_str()).map_err(|_| {
            ResonanceError::InvalidArgument("mount fstype contains NUL byte".into())
        })?;
        let data = CString::new(spec.data.as_str()).map_err(|_| {
            ResonanceError::InvalidArgument("mount options contain NUL byte".into())
        })?;

        // SAFETY: All CStrings remain alive for the duration of the syscall and are valid NUL-terminated pointers.
        let rc = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                fstype.as_ptr(),
                spec.flags as libc::c_ulong,
                data.as_ptr() as *const libc::c_void,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(ResonanceError::Network(format!(
                "mount {} failed: {err}",
                spec.source
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| ResonanceError::Io(std::io::Error::other(format!("mount worker panicked: {e}"))))?
}

#[cfg(target_os = "linux")]
async fn linux_kernel_umount(mount_point: PathBuf) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    tokio::task::spawn_blocking(move || {
        let target = CString::new(mount_point.as_os_str().as_bytes()).map_err(|_| {
            ResonanceError::InvalidArgument("mount point contains NUL byte".into())
        })?;

        // SAFETY: target is a valid NUL-terminated path string for the duration of umount2.
        let rc = unsafe { libc::umount2(target.as_ptr(), 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EBUSY) {
                let lazy_rc = unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) };
                if lazy_rc == 0 {
                    return Ok(());
                }
                let lazy_err = std::io::Error::last_os_error();
                return Err(ResonanceError::Io(std::io::Error::other(format!(
                    "failed to unmount {}: {lazy_err}",
                    mount_point.display()
                ))));
            }
            return Err(ResonanceError::Io(std::io::Error::other(format!(
                "failed to unmount {}: {err}",
                mount_point.display()
            ))));
        }
        Ok(())
    })
    .await
    .map_err(|e| ResonanceError::Io(std::io::Error::other(format!("umount worker panicked: {e}"))))?
}

// -----------------------------------------------------------------------------
// macOS Native Mount Backend (`mount_smbfs`, `mount_nfs`, `statfs`, `umount`)
// -----------------------------------------------------------------------------

/// Percent-encode a single SMB URL userinfo or path segment for macOS `mount_smbfs`.
pub fn percent_encode_smb_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Build the macOS `mount_smbfs` or `mount_nfs` command plan.
///
/// - SMB (`mount_smbfs`): works unprivileged onto user-owned mount directories (`-N` prevents
///   interactive prompts; `rdonly,nobrowse,nosuid,nodev` protects read-only libraries).
/// - NFS (`mount_nfs`): defaults to unprivileged non-reserved ports; pass `use_resvport = true`
///   when retrying with administrator privileges against exports that require privileged ports.
pub fn build_macos_mount_plan(
    stored: &StoredNetworkShare,
    use_resvport: bool,
) -> Result<MountCommandPlan> {
    let share = &stored.share;
    if share.host.trim().starts_with('-') || share.mount_point.trim().starts_with('-') {
        return Err(ResonanceError::InvalidArgument(
            "NAS host and mount_point cannot start with '-'".into(),
        ));
    }
    let safe_extra = match share.extra_options.as_deref().map(str::trim) {
        Some(e) if !e.is_empty() => Some(resonance_core::validate_safe_extra_mount_options(e)?),
        _ => None,
    };
    match share.protocol {
        NetworkShareProtocol::Smb => {
            let mut opts: Vec<String> = Vec::new();
            if share.read_only {
                opts.push("rdonly".into());
            }
            opts.push("nobrowse".into());
            opts.push("nosuid".into());
            opts.push("nodev".into());
            if let Some(extra) = safe_extra {
                opts.push(extra);
            }

            let share_subpath = share
                .share_path
                .trim_matches(|c| c == '/' || c == '\\')
                .split(['/', '\\'])
                .filter(|s| !s.is_empty())
                .map(percent_encode_smb_component)
                .collect::<Vec<_>>()
                .join("/");

            let url = if share.authenticated {
                let user = share.username.as_deref().ok_or_else(|| {
                    ResonanceError::InvalidArgument(
                        "authenticated SMB share missing username".into(),
                    )
                })?;
                let enc_user = percent_encode_smb_component(user);
                let domain_prefix = share
                    .domain
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(|d| format!("{};", percent_encode_smb_component(d)))
                    .unwrap_or_default();
                let pass_suffix = stored
                    .password
                    .as_deref()
                    .map(|p| format!(":{}", percent_encode_smb_component(p)))
                    .unwrap_or_default();
                format!(
                    "//{domain_prefix}{enc_user}{pass_suffix}@{}/{share_subpath}",
                    share.host.trim()
                )
            } else {
                format!("//guest@{}/{share_subpath}", share.host.trim())
            };

            Ok(MountCommandPlan {
                program: "/sbin/mount_smbfs".into(),
                args: vec![
                    "-N".into(),
                    "-o".into(),
                    opts.join(","),
                    "--".into(),
                    url,
                    share.mount_point.clone(),
                ],
            })
        }
        NetworkShareProtocol::Nfs => {
            let sec = if share.authenticated {
                share.nfs_security.unwrap_or(NfsSecurity::Krb5i)
            } else {
                NfsSecurity::Sys
            };
            let mut opts = vec![
                if share.read_only { "ro" } else { "rw" }.into(),
                "soft".into(),
                "timeo=30".into(),
                "nobrowse".into(),
                "nosuid".into(),
                "nodev".into(),
                format!("sec={}", sec.as_mount_opt()),
            ];
            if use_resvport {
                opts.push("resvport".into());
            }
            if let Some(ref ver) = share.protocol_version {
                let trimmed = ver.trim();
                if trimmed.starts_with('3') {
                    opts.push("vers=3".into());
                    opts.push("nolocks".into());
                } else if trimmed.starts_with('4') {
                    // macOS mount_nfs accepts `vers=4` (rejects minor versions like `vers=4.2`)
                    opts.push("vers=4".into());
                } else if !trimmed.is_empty() {
                    opts.push(format!("vers={trimmed}"));
                }
            }
            if let Some(extra) = safe_extra {
                opts.push(extra);
            }

            Ok(MountCommandPlan {
                program: "/sbin/mount_nfs".into(),
                args: vec![
                    "-o".into(),
                    opts.join(","),
                    "--".into(),
                    share.remote_source(),
                    share.mount_point.clone(),
                ],
            })
        }
    }
}

/// Parse macOS `/sbin/mount` output (`<device> on <mount_point> (<fstype>, ...)`) to check
/// whether `target` is actively mounted.
pub fn is_path_in_macos_mount_output(mount_output: &str, target: &Path) -> bool {
    let target_str = target.to_string_lossy();
    let normalized_target = target_str.trim_end_matches('/');
    let private_prefixed = format!("/private{normalized_target}");

    for line in mount_output.lines() {
        let Some((_, rest)) = line.split_once(" on ") else {
            continue;
        };
        let Some((mount_pt, _)) = rest.rsplit_once(" (") else {
            continue;
        };
        let normalized_mp = mount_pt.trim_end_matches('/');
        if normalized_mp == normalized_target || normalized_mp == private_prefixed {
            return true;
        }
    }
    false
}

/// POSIX single-quote escaping safe for arbitrary arguments passed into `sh`.
pub fn shell_single_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Build an AppleScript `do shell script ... with administrator privileges` snippet for
/// elevating a single `mount_nfs` or `umount` command on macOS without shell injection.
pub fn build_macos_osascript_admin_script(plan: &MountCommandPlan) -> Result<String> {
    if plan.program.contains('\0') || plan.args.iter().any(|a| a.contains('\0')) {
        return Err(ResonanceError::InvalidArgument(
            "mount command cannot contain NUL bytes".into(),
        ));
    }
    let mut parts = Vec::with_capacity(1 + plan.args.len());
    parts.push(shell_single_quote(&plan.program));
    for arg in &plan.args {
        parts.push(shell_single_quote(arg));
    }
    let shell_cmd = parts.join(" ");
    let escaped_for_applescript = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!(
        "do shell script \"{escaped_for_applescript}\" with administrator privileges"
    ))
}

/// Detect macOS administrator prompt dismissal (`User canceled. (-128)`).
pub fn classify_macos_osascript_failure(stderr: &str, action: &str) -> Option<String> {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("-128") || lower.contains("user canceled") || lower.contains("user cancelled") {
        return Some(format!(
            "{action} canceled: administrator authentication was dismissed."
        ));
    }
    None
}

// -----------------------------------------------------------------------------
// Windows Native Mount Backend (`net.exe use`, Client for NFS `mount.exe`)
// -----------------------------------------------------------------------------

/// Normalize an SMB share into a Windows UNC path (`\\host\share`).
pub fn build_windows_unc_source(host: &str, share_path: &str) -> String {
    let clean_host = host.trim().trim_matches(|c| c == '/' || c == '\\');
    let clean_share = share_path
        .trim()
        .trim_matches(|c| c == '/' || c == '\\')
        .replace('/', "\\");
    format!("\\\\{clean_host}\\{clean_share}")
}

/// Parse and normalize a Windows drive letter (`"z:"`, `"Z:\\"` -> `Some("Z:")`).
pub fn normalize_windows_drive_letter(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

/// Pick the highest unused Windows drive letter from `Z:` down to `D:`.
pub fn pick_free_windows_drive_letter<F>(mut is_used: F) -> Option<String>
where
    F: FnMut(char) -> bool,
{
    for letter in ('D'..='Z').rev() {
        if !is_used(letter) {
            return Some(format!("{letter}:"));
        }
    }
    None
}

/// Build the Windows `net.exe use` (SMB) or Client for NFS `mount.exe` (NFS) command plan.
pub fn build_windows_mount_plan(stored: &StoredNetworkShare) -> Result<MountCommandPlan> {
    let share = &stored.share;
    match share.protocol {
        NetworkShareProtocol::Smb => {
            let unc = build_windows_unc_source(&share.host, &share.share_path);
            let mut args = vec!["use".to_string()];
            if let Some(drive) = normalize_windows_drive_letter(&share.mount_point) {
                args.push(drive);
            }
            args.push(unc);

            if share.authenticated {
                let user = share.username.as_deref().ok_or_else(|| {
                    ResonanceError::InvalidArgument(
                        "authenticated SMB share missing username".into(),
                    )
                })?;
                args.push(stored.password.clone().unwrap_or_default());
                let qualified_user = match share.domain.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                    Some(dom) => format!("{dom}\\{user}"),
                    None => user.to_string(),
                };
                args.push(format!("/user:{qualified_user}"));
            }
            args.push("/persistent:no".into());

            Ok(MountCommandPlan {
                program: "net.exe".into(),
                args,
            })
        }
        NetworkShareProtocol::Nfs => {
            let drive = normalize_windows_drive_letter(&share.mount_point).ok_or_else(|| {
                ResonanceError::InvalidArgument(format!(
                    "Windows Client for NFS requires a drive letter mount point (e.g. Z:), got '{}'",
                    share.mount_point
                ))
            })?;

            let mut opts: Vec<String> = Vec::new();
            if share.authenticated {
                let sec = share.nfs_security.unwrap_or(NfsSecurity::Krb5i);
                opts.push(format!("sec={}", sec.as_mount_opt()));
            } else {
                opts.push("anon".into());
            }
            opts.push("mtype=soft".into());
            opts.push("timeout=30".into());
            opts.push("nolock".into());

            if let Some(ref extra) = share.extra_options
                && !extra.trim().is_empty()
            {
                resonance_core::validate_safe_extra_mount_options(extra)?;
                opts.push(extra.trim().to_string());
            }

            Ok(MountCommandPlan {
                program: "mount.exe".into(),
                args: vec![
                    "-o".into(),
                    opts.join(","),
                    share.remote_source(),
                    drive,
                ],
            })
        }
    }
}

/// Build the Windows unmount command plan (`umount.exe` for NFS drive letters, `net.exe use /delete` for SMB).
pub fn build_windows_unmount_plan(mount_point: &Path, is_nfs_mount: bool, force: bool) -> MountCommandPlan {
    let raw = mount_point.to_string_lossy();
    let target = normalize_windows_drive_letter(&raw)
        .unwrap_or_else(|| raw.trim().trim_end_matches(['\\', '/']).to_string());

    if is_nfs_mount {
        let mut args = Vec::new();
        if force {
            args.push("-f".into());
        }
        args.push(target);
        MountCommandPlan {
            program: "umount.exe".into(),
            args,
        }
    } else {
        MountCommandPlan {
            program: "net.exe".into(),
            args: vec!["use".into(), target, "/delete".into(), "/y".into()],
        }
    }
}

/// Parse Windows `net.exe use` stdout to check whether a UNC path or drive letter is connected.
pub fn is_path_in_windows_net_use(net_use_output: &str, target: &Path) -> bool {
    let raw = target.to_string_lossy();
    let normalized = normalize_windows_drive_letter(&raw)
        .unwrap_or_else(|| raw.trim().trim_end_matches(['\\', '/']).replace('/', "\\"))
        .to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }

    for line in net_use_output.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("unavailable") || lower.contains("disconnected") {
            continue;
        }
        for token in lower.split_whitespace() {
            let clean = token.trim_end_matches('\\');
            if clean == normalized {
                return true;
            }
        }
    }
    false
}

/// Parse Windows Client for NFS `mount.exe` stdout to check whether a drive letter is mounted.
pub fn is_path_in_windows_nfs_mount_output(mount_output: &str, target: &Path) -> bool {
    let Some(drive) = normalize_windows_drive_letter(&target.to_string_lossy()) else {
        return false;
    };
    let drive_lower = drive.to_ascii_lowercase();
    for line in mount_output.lines() {
        if let Some(first_tok) = line.split_whitespace().next()
            && first_tok.trim_end_matches('\\').to_ascii_lowercase() == drive_lower
        {
            return true;
        }
    }
    false
}

// -----------------------------------------------------------------------------
// Platform-Specific Runtime Helpers for `SystemMountDriver`
// -----------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn macos_statfs_is_mounted(mount_point: &Path) -> Option<bool> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let canonical = std::fs::canonicalize(mount_point).ok()?;
    let c_path = CString::new(canonical.as_os_str().as_bytes()).ok()?;
    // SAFETY: zero-initialized libc::statfs passed to statfs(2); f_mntonname read only when rc == 0.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    // SAFETY: kernel NUL-terminates f_mntonname inside the fixed-size array.
    let mnt_on = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) }
        .to_string_lossy()
        .trim_end_matches('/')
        .to_string();
    let target = canonical.to_string_lossy().trim_end_matches('/').to_string();
    Some(mnt_on == target)
}

async fn run_nas_command_with_timeout(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("command '{program}' timed out after {}s", timeout.as_secs()),
        )),
    }
}

pub(crate) fn scrub_secret_from_error(msg: &str, password: Option<&str>) -> String {
    let mut cleaned = msg.to_string();
    if let Some(pw) = password.filter(|p| !p.is_empty()) {
        cleaned = cleaned.replace(pw, "***");
        let encoded = percent_encode_smb_component(pw);
        if !encoded.is_empty() {
            cleaned = cleaned.replace(&encoded, "***");
        }
    }
    cleaned
}

#[cfg(target_os = "macos")]
async fn macos_is_mounted(mount_point: &Path) -> Result<bool> {
    if let Some(mounted) = macos_statfs_is_mounted(mount_point) {
        return Ok(mounted);
    }
    if let Ok(output) = run_nas_command_with_timeout("/sbin/mount", &[], Duration::from_secs(15)).await
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(is_path_in_macos_mount_output(&stdout, mount_point));
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn macos_is_permission_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("operation not permitted")
        || lower.contains("permission denied")
        || lower.contains("must be superuser")
        || lower.contains("authentication error")
}

#[cfg(target_os = "macos")]
async fn macos_run_admin_plan(plan: &MountCommandPlan, action: &str) -> Result<std::process::Output> {
    let script = build_macos_osascript_admin_script(plan)?;
    let args = vec!["-e".to_string(), script];
    let output = run_nas_command_with_timeout("/usr/bin/osascript", &args, Duration::from_secs(120))
        .await
        .map_err(|e| {
            ResonanceError::Io(std::io::Error::other(format!(
                "failed to launch macOS administrator prompt ({action}): {e}"
            )))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if let Some(msg) = classify_macos_osascript_failure(&stderr, action) {
            return Err(ResonanceError::Network(msg));
        }
    }
    Ok(output)
}

#[cfg(target_os = "macos")]
async fn macos_mount(stored: &StoredNetworkShare) -> Result<()> {
    let mount_path = PathBuf::from(&stored.share.mount_point);
    std::fs::create_dir_all(&mount_path)?;

    if macos_is_mounted(&mount_path).await? {
        return Ok(());
    }

    let plan = build_macos_mount_plan(stored, false)?;
    let output = run_nas_command_with_timeout(&plan.program, &plan.args, Duration::from_secs(30))
        .await
        .map_err(|e| {
            ResonanceError::Io(std::io::Error::other(format!(
                "failed to execute '{}': {e}",
                plan.program
            )))
        })?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = scrub_secret_from_error(
        String::from_utf8_lossy(&output.stderr).trim(),
        stored.password.as_deref(),
    );

    // If an unprivileged NFS mount failed because the server requires a reserved source port (<1024),
    // retry once via macOS administrator authentication prompt with `resvport`.
    let euid = unsafe { libc::geteuid() };
    if stored.share.protocol == NetworkShareProtocol::Nfs
        && euid != 0
        && macos_is_permission_error(&stderr)
    {
        let admin_plan = build_macos_mount_plan(stored, true)?;
        let admin_out = macos_run_admin_plan(&admin_plan, "Mount").await?;
        if admin_out.status.success() {
            return Ok(());
        }
        let admin_err = scrub_secret_from_error(
            String::from_utf8_lossy(&admin_out.stderr).trim(),
            stored.password.as_deref(),
        );
        return Err(ResonanceError::Network(format!(
            "mount {} failed: {admin_err}",
            stored.share.remote_source()
        )));
    }

    Err(ResonanceError::Network(format!(
        "mount {} failed: {stderr}",
        stored.share.remote_source()
    )))
}

#[cfg(target_os = "macos")]
async fn macos_unmount(mount_point: &Path) -> Result<()> {
    if !macos_is_mounted(mount_point).await? {
        return Ok(());
    }

    let mp_str = mount_point.to_string_lossy().into_owned();
    let args = vec!["--".to_string(), mp_str.clone()];
    let output = run_nas_command_with_timeout("/sbin/umount", &args, Duration::from_secs(30))
        .await
        .map_err(|e| ResonanceError::Io(std::io::Error::other(format!("umount failed: {e}"))))?;

    if output.status.success() {
        return Ok(());
    }

    let first_stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let euid = unsafe { libc::geteuid() };
    if euid != 0 && macos_is_permission_error(&first_stderr) {
        let admin_plan = MountCommandPlan {
            program: "/sbin/umount".into(),
            args: vec!["--".into(), mp_str.clone()],
        };
        let admin_out = macos_run_admin_plan(&admin_plan, "Unmount").await?;
        if admin_out.status.success() {
            return Ok(());
        }
        let admin_err = String::from_utf8_lossy(&admin_out.stderr).trim().to_string();
        return Err(ResonanceError::Io(std::io::Error::other(format!(
            "failed to unmount {}: {admin_err}",
            mount_point.display()
        ))));
    }

    // Retry force unmount if a file handle recently closed
    let force_args = vec!["-f".to_string(), "--".to_string(), mp_str];
    let force_out = run_nas_command_with_timeout("/sbin/umount", &force_args, Duration::from_secs(30))
        .await?;
    if !force_out.status.success() {
        let stderr = String::from_utf8_lossy(&force_out.stderr).trim().to_string();
        return Err(ResonanceError::Io(std::io::Error::other(format!(
            "failed to unmount {}: {stderr}",
            mount_point.display()
        ))));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn windows_default_mount_point(req: &CreateNetworkShareRequest) -> String {
    match req.protocol {
        NetworkShareProtocol::Smb => build_windows_unc_source(&req.host, &req.share_path),
        NetworkShareProtocol::Nfs => {
            pick_free_windows_drive_letter(|letter| Path::new(&format!("{letter}:\\")).exists())
                .unwrap_or_else(|| "Z:".into())
        }
    }
}

#[cfg(target_os = "windows")]
async fn windows_is_nfs_mounted(mount_point: &Path) -> bool {
    if normalize_windows_drive_letter(&mount_point.to_string_lossy()).is_none() {
        return false;
    }
    if let Ok(output) = run_nas_command_with_timeout("mount.exe", &[], Duration::from_secs(15)).await
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        return is_path_in_windows_nfs_mount_output(&stdout, mount_point);
    }
    false
}

#[cfg(target_os = "windows")]
async fn windows_is_mounted(mount_point: &Path) -> Result<bool> {
    let args = vec!["use".to_string()];
    if let Ok(output) = run_nas_command_with_timeout("net.exe", &args, Duration::from_secs(15)).await
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if is_path_in_windows_net_use(&stdout, mount_point) {
            return Ok(true);
        }
    }
    if windows_is_nfs_mounted(mount_point).await {
        return Ok(true);
    }
    Ok(false)
}

#[cfg(target_os = "windows")]
async fn windows_mount(stored: &StoredNetworkShare) -> Result<()> {
    let mount_path = PathBuf::from(&stored.share.mount_point);
    if windows_is_mounted(&mount_path).await? {
        return Ok(());
    }

    let plan = build_windows_mount_plan(stored)?;
    let output = run_nas_command_with_timeout(&plan.program, &plan.args, Duration::from_secs(30))
        .await
        .map_err(|e| {
            if stored.share.protocol == NetworkShareProtocol::Nfs
                && e.kind() == std::io::ErrorKind::NotFound
            {
                ResonanceError::Network(
                    "Windows Client for NFS (mount.exe) is not installed; enable 'Client for NFS' in Windows Features (Pro/Enterprise) or use SMB"
                        .into(),
                )
            } else {
                ResonanceError::Io(std::io::Error::other(format!(
                    "failed to execute '{}': {e}",
                    plan.program
                )))
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = scrub_secret_from_error(
            if !stderr.is_empty() { &stderr } else { &stdout },
            stored.password.as_deref(),
        );
        return Err(ResonanceError::Network(format!(
            "mount {} failed: {detail}",
            stored.share.remote_source()
        )));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
async fn windows_unmount(mount_point: &Path) -> Result<()> {
    let is_nfs = windows_is_nfs_mounted(mount_point).await;
    if !is_nfs && !windows_is_mounted(mount_point).await? {
        return Ok(());
    }

    let plan = build_windows_unmount_plan(mount_point, is_nfs, false);
    let output = run_nas_command_with_timeout(&plan.program, &plan.args, Duration::from_secs(30))
        .await
        .map_err(|e| {
            ResonanceError::Io(std::io::Error::other(format!(
                "failed to execute '{}': {e}",
                plan.program
            )))
        })?;

    if !output.status.success() {
        if is_nfs {
            let force_plan = build_windows_unmount_plan(mount_point, true, true);
            let force_out = run_nas_command_with_timeout(
                &force_plan.program,
                &force_plan.args,
                Duration::from_secs(30),
            )
            .await?;
            if force_out.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&force_out.stderr).trim().to_string();
            return Err(ResonanceError::Io(std::io::Error::other(format!(
                "failed to unmount {}: {stderr}",
                mount_point.display()
            ))));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ResonanceError::Io(std::io::Error::other(format!(
            "failed to disconnect {}: {stderr}",
            mount_point.display()
        ))));
    }
    Ok(())
}

/// Production OS mount driver supporting Linux (`mount` with Polkit `pkexec` / `CAP_SYS_ADMIN`
/// direct syscalls), macOS (`mount_smbfs` / `mount_nfs` + `statfs`), and Windows (`net.exe use`
/// / Client for NFS `mount.exe`).
#[derive(Debug, Default)]
pub struct SystemMountDriver;

#[async_trait]
impl MountDriver for SystemMountDriver {
    fn default_mount_point(
        &self,
        id: &str,
        req: &CreateNetworkShareRequest,
        mounts_base_dir: &Path,
    ) -> String {
        #[cfg(target_os = "windows")]
        {
            let _ = (id, mounts_base_dir);
            windows_default_mount_point(req)
        }

        #[cfg(not(target_os = "windows"))]
        {
            let _ = req;
            mounts_base_dir.join(id).to_string_lossy().to_string()
        }
    }

    async fn mount(&self, stored: &StoredNetworkShare) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            return macos_mount(stored).await;
        }

        #[cfg(target_os = "windows")]
        {
            return windows_mount(stored).await;
        }

        #[cfg(target_os = "linux")]
        {
            let mount_path = PathBuf::from(&stored.share.mount_point);
            std::fs::create_dir_all(&mount_path)?;

            if self.is_mounted(&mount_path).await? {
                return Ok(());
            }

            let privilege_mode = detect_linux_privilege_mode();

            if privilege_mode == LinuxMountPrivilegeMode::DirectSyscall {
                let resolved_ip =
                    resolve_share_ip(&stored.share.host, stored.share.protocol).await?;
                let uid_gid = current_linux_uid_gid();
                let spec = build_linux_kernel_mount_spec(stored, resolved_ip, uid_gid)?;
                return linux_kernel_mount(spec).await;
            }

            let helper = linux_mount_helper_name(stored.share.protocol);
            check_linux_mount_helper(
                stored.share.protocol,
                find_linux_executable(helper).is_some(),
            )?;

            // Keep temporary 0600 CIFS credentials alive strictly for the duration of `mount`
            let _cred_guard = if stored.share.protocol == NetworkShareProtocol::Smb
                && stored.share.authenticated
            {
                let user = stored.share.username.as_deref().ok_or_else(|| {
                    ResonanceError::InvalidArgument(
                        "authenticated SMB share missing username".into(),
                    )
                })?;
                Some(TempCredentialsFile::create(
                    user,
                    stored.password.as_deref(),
                    stored.share.domain.as_deref(),
                )?)
            } else {
                None
            };

            let base_plan =
                build_linux_mount_plan(stored, _cred_guard.as_ref().map(|c| c.path()))?;

            let (plan, used_pkexec) = match privilege_mode {
                LinuxMountPrivilegeMode::PolkitPkexec { ref pkexec_path } => {
                    let mount_bin = find_linux_executable("mount")
                        .unwrap_or_else(|| PathBuf::from("/usr/bin/mount"));
                    let cifs_uid_gid = (stored.share.protocol == NetworkShareProtocol::Smb)
                        .then(current_linux_uid_gid);
                    (
                        wrap_plan_for_pkexec(&base_plan, pkexec_path, &mount_bin, cifs_uid_gid),
                        true,
                    )
                }
                _ => (base_plan, false),
            };

            let timeout = if used_pkexec {
                Duration::from_secs(120)
            } else {
                Duration::from_secs(30)
            };
            let output = run_nas_command_with_timeout(&plan.program, &plan.args, timeout)
                .await
                .map_err(|e| {
                    ResonanceError::Io(std::io::Error::other(format!(
                        "failed to execute '{}': {e} (ensure cifs-utils / nfs-utils are installed)",
                        plan.program
                    )))
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                if used_pkexec
                    && let Some(msg) =
                        classify_pkexec_failure(output.status.code(), &stderr, "Mount")
                {
                    return Err(ResonanceError::Network(msg));
                }
                let hint = match stored.share.protocol {
                    NetworkShareProtocol::Smb => {
                        "ensure `cifs-utils` is installed; on desktop install `polkit`, or on headless servers run via `resonance-server.service` / `/etc/fstab`"
                    }
                    NetworkShareProtocol::Nfs => {
                        "ensure `nfs-utils` is installed; on desktop install `polkit`, or on headless servers run via `resonance-server.service` / `/etc/fstab`"
                    }
                };
                return Err(ResonanceError::Network(format!(
                    "mount {} failed: {stderr} ({hint})",
                    stored.share.remote_source()
                )));
            }

            Ok(())
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = stored;
            Err(ResonanceError::Network(
                "NAS mounting is not supported on this operating system".into(),
            ))
        }
    }

    async fn unmount(&self, mount_point: &Path) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            return macos_unmount(mount_point).await;
        }

        #[cfg(target_os = "windows")]
        {
            return windows_unmount(mount_point).await;
        }

        #[cfg(target_os = "linux")]
        {
            if !self.is_mounted(mount_point).await? {
                return Ok(());
            }

            let privilege_mode = detect_linux_privilege_mode();

            if privilege_mode == LinuxMountPrivilegeMode::DirectSyscall {
                return linux_kernel_umount(mount_point.to_path_buf()).await;
            }

            let make_umount_plan = |lazy: bool| -> (MountCommandPlan, bool) {
                let mut args = Vec::new();
                if lazy {
                    args.push("-l".to_string());
                }
                args.push("--".to_string());
                args.push(mount_point.to_string_lossy().into_owned());
                let base = MountCommandPlan {
                    program: "umount".into(),
                    args,
                };
                if let LinuxMountPrivilegeMode::PolkitPkexec { ref pkexec_path } = privilege_mode {
                    let umount_bin = find_linux_executable("umount")
                        .unwrap_or_else(|| PathBuf::from("/usr/bin/umount"));
                    return (
                        wrap_plan_for_pkexec(&base, pkexec_path, &umount_bin, None),
                        true,
                    );
                }
                (base, false)
            };

            let (plan, used_pkexec) = make_umount_plan(false);
            let timeout = if used_pkexec {
                Duration::from_secs(120)
            } else {
                Duration::from_secs(30)
            };
            let output = run_nas_command_with_timeout(&plan.program, &plan.args, timeout)
                .await
                .map_err(|e| {
                    ResonanceError::Io(std::io::Error::other(format!("umount failed: {e}")))
                })?;

            if !output.status.success() {
                let first_stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                // Never prompt a second Polkit dialog if the user canceled or denied the first one
                if used_pkexec
                    && let Some(msg) =
                        classify_pkexec_failure(output.status.code(), &first_stderr, "Unmount")
                {
                    return Err(ResonanceError::Network(msg));
                }

                // Attempt lazy unmount if a reader recently closed
                let (lazy_plan, _) = make_umount_plan(true);
                let lazy = run_nas_command_with_timeout(&lazy_plan.program, &lazy_plan.args, timeout)
                    .await?;
                if !lazy.status.success() {
                    let stderr = String::from_utf8_lossy(&lazy.stderr).trim().to_string();
                    if used_pkexec
                        && let Some(msg) =
                            classify_pkexec_failure(lazy.status.code(), &stderr, "Unmount")
                    {
                        return Err(ResonanceError::Network(msg));
                    }
                    return Err(ResonanceError::Io(std::io::Error::other(format!(
                        "failed to unmount {}: {stderr}",
                        mount_point.display()
                    ))));
                }
            }
            Ok(())
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = mount_point;
            Ok(())
        }
    }

    async fn is_mounted(&self, mount_point: &Path) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            if let Ok(mounts) = tokio::fs::read_to_string("/proc/mounts").await {
                return Ok(is_path_in_proc_mounts(&mounts, mount_point));
            }
            Ok(false)
        }

        #[cfg(target_os = "macos")]
        {
            macos_is_mounted(mount_point).await
        }

        #[cfg(target_os = "windows")]
        {
            windows_is_mounted(mount_point).await
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = mount_point;
            Ok(false)
        }
    }

    async fn test_connection(&self, stored: &StoredNetworkShare) -> Result<ShareTestResult> {
        let port = stored.share.protocol.default_port();
        let addr = format!("{}:{port}", stored.share.host);
        let reachable = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(&addr))
            .await
            .is_ok_and(|res| res.is_ok());

        let mounted = self
            .is_mounted(Path::new(&stored.share.mount_point))
            .await
            .unwrap_or(false);

        let message = if reachable && mounted {
            format!(
                "NAS {} reachable on port {port} and share is mounted at {}",
                stored.share.host, stored.share.mount_point
            )
        } else if reachable {
            format!(
                "NAS {} reachable on port {port} ({} ready to mount)",
                stored.share.host,
                stored.share.protocol.display_name()
            )
        } else {
            format!(
                "Cannot reach NAS {} on TCP port {port} ({})",
                stored.share.host,
                stored.share.protocol.display_name()
            )
        };

        Ok(ShareTestResult {
            reachable,
            mounted,
            protocol: stored.share.protocol,
            remote_source: stored.share.remote_source(),
            message,
        })
    }
}

/// High-level NAS share manager integrating SQLite persistence, mounting, live mount status,
/// library folder registration, and automatic lossless library scanning.
#[derive(Clone)]
pub struct NasManager {
    db: Database,
    scanner: LibraryScanner,
    driver: Arc<dyn MountDriver>,
    mounts_base_dir: PathBuf,
    events: broadcast::Sender<ServerEvent>,
    last_errors: Arc<RwLock<HashMap<String, String>>>,
    share_locks: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl NasManager {
    pub fn new(
        db: Database,
        scanner: LibraryScanner,
        driver: Arc<dyn MountDriver>,
        mounts_base_dir: PathBuf,
        events: broadcast::Sender<ServerEvent>,
    ) -> Self {
        Self {
            db,
            scanner,
            driver,
            mounts_base_dir,
            events,
            last_errors: Arc::new(RwLock::new(HashMap::new())),
            share_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    async fn share_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.share_locks.lock().await;
        locks
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn prune_share_lock_if_unused(&self, id: &str) {
        let mut locks = self.share_locks.lock().await;
        if locks.get(id).is_some_and(|l| Arc::strong_count(l) == 1) {
            locks.remove(id);
        }
    }

    /// Mount all shares configured with `auto_mount = true` on server startup.
    pub async fn mount_auto_shares(&self) -> Vec<NetworkShare> {
        let Ok(stored_shares) = self.db.list_network_shares().await else {
            return Vec::new();
        };

        let mut results = Vec::new();
        for stored in stored_shares {
            if stored.share.auto_mount {
                match self.mount_share(&stored.share.id, false).await {
                    Ok((share, _)) => results.push(share),
                    Err(e) => {
                        warn!(
                            share = %stored.share.name,
                            remote = %stored.share.remote_source(),
                            error = %e,
                            "auto-mount NAS share failed on startup"
                        );
                    }
                }
            }
        }
        results
    }

    /// List all configured NAS shares with live mount status.
    pub async fn list_shares(&self) -> Result<Vec<NetworkShare>> {
        let stored = self.db.list_network_shares().await?;
        let errors = self.last_errors.read().await.clone();
        let mut out = Vec::with_capacity(stored.len());

        for mut item in stored {
            let mounted = self
                .driver
                .is_mounted(Path::new(&item.share.mount_point))
                .await
                .unwrap_or(false);
            item.share.status = if mounted {
                ShareMountStatus::Mounted
            } else if let Some(msg) = errors.get(&item.share.id) {
                ShareMountStatus::Error {
                    message: msg.clone(),
                }
            } else {
                ShareMountStatus::Unmounted
            };
            out.push(item.share);
        }

        Ok(out)
    }

    fn ensure_managed_mount_point(&self, mount_path: &Path) -> Result<()> {
        if mount_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(ResonanceError::InvalidArgument(
                "NAS mount_point cannot contain '..' segments".into(),
            ));
        }
        #[cfg(not(target_os = "windows"))]
        {
            if !mount_path.starts_with(&self.mounts_base_dir) || mount_path == self.mounts_base_dir
            {
                return Err(ResonanceError::InvalidArgument(
                    "NAS mount_point must reside strictly beneath Resonance's managed mounts directory"
                        .into(),
                ));
            }
            if let Ok(meta) = std::fs::symlink_metadata(mount_path)
                && meta.file_type().is_symlink()
            {
                return Err(ResonanceError::InvalidArgument(
                    "NAS mount_point cannot be a symlink".into(),
                ));
            }
        }
        Ok(())
    }

    /// Validate, persist, optionally mount, register as a music folder, and scan a new NAS share.
    pub async fn add_share(
        &self,
        mut req: CreateNetworkShareRequest,
    ) -> Result<(NetworkShare, Option<ScanReport>)> {
        req.validate()?;

        let id = Uuid::new_v4().to_string();
        let mount_point = self
            .driver
            .default_mount_point(&id, &req, &self.mounts_base_dir);
        self.ensure_managed_mount_point(Path::new(&mount_point))?;

        let stored = self.db.insert_network_share(&id, &req, &mount_point).await?;

        if req.mount_now {
            match self.mount_share(&id, true).await {
                Ok((share, report)) => Ok((share, report)),
                Err(e) => {
                    let _ = self.db.delete_network_share(&id).await;
                    let _ = self.last_errors.write().await.remove(&id);
                    self.prune_share_lock_if_unused(&id).await;
                    let mp = PathBuf::from(&mount_point);
                    if mp.starts_with(&self.mounts_base_dir) {
                        let _ = std::fs::remove_dir(&mp);
                    }
                    Err(e)
                }
            }
        } else {
            Ok((stored.share, None))
        }
    }

    /// Mount an existing share, add its mount point to the library folders, and optionally scan it.
    pub async fn mount_share(
        &self,
        id: &str,
        scan_after_mount: bool,
    ) -> Result<(NetworkShare, Option<ScanReport>)> {
        let lock = self.share_lock(id).await;
        let share_guard = lock.lock().await;

        let mut stored = self.db.get_network_share(id).await?;
        let mount_path = PathBuf::from(&stored.share.mount_point);
        self.ensure_managed_mount_point(&mount_path)?;
        let share_label = format!("{} ({})", stored.share.name, stored.share.remote_source());
        self.scanner.set_mounting_status(share_label).await;

        if let Err(e) = self.driver.mount(&stored).await {
            self.scanner.clear_mounting_status(true).await;
            let msg = scrub_secret_from_error(&e.to_string(), stored.password.as_deref());
            self.last_errors
                .write()
                .await
                .insert(id.to_string(), msg.clone());
            let _ = self.events.send(ServerEvent::NetworkShareError {
                share_id: id.to_string(),
                error: msg.clone(),
            });
            return Err(ResonanceError::Network(msg));
        }

        self.last_errors.write().await.remove(id);
        stored.share.status = ShareMountStatus::Mounted;

        // Register mounted NAS directory in SQLite music_folders so rescans include it
        if let Err(e) = self.db.add_music_folder(&stored.share.mount_point).await {
            self.scanner.clear_mounting_status(true).await;
            return Err(e);
        }

        info!(
            share = %stored.share.name,
            protocol = %stored.share.protocol,
            remote = %stored.share.remote_source(),
            mount_point = %stored.share.mount_point,
            authenticated = stored.share.authenticated,
            "mounted NAS music share"
        );

        let _ = self.events.send(ServerEvent::NetworkShareMounted {
            share: stored.share.clone(),
        });

        drop(share_guard);

        let report = if scan_after_mount {
            let folders: Vec<PathBuf> = self
                .db
                .list_music_folders()
                .await?
                .into_iter()
                .map(PathBuf::from)
                .collect();
            let scan_targets = if folders.is_empty() {
                vec![mount_path]
            } else {
                folders
            };
            Some(self.scanner.scan_folders(&scan_targets).await?)
        } else {
            self.scanner.clear_mounting_status(false).await;
            None
        };

        Ok((stored.share, report))
    }

    /// Scan a specific mounted NAS share (incremental by default, or full re-parse when `full_rescan` is true).
    pub async fn scan_share(&self, id: &str, full_rescan: bool) -> Result<ScanReport> {
        let stored = self.db.get_network_share(id).await?;
        let mount_path = PathBuf::from(&stored.share.mount_point);
        if !self.driver.is_mounted(&mount_path).await.unwrap_or(false) {
            return Err(ResonanceError::InvalidArgument(format!(
                "NAS share '{}' is not mounted; mount it first before scanning",
                stored.share.name
            )));
        }
        let label = format!("{} ({})", stored.share.name, stored.share.remote_source());
        self.scanner.set_target_label(label).await;
        // Never prune tracks belonging to other folders/shares during a single-share scan
        self.scanner
            .scan_folders_with_options(&[mount_path], full_rescan, false)
            .await
    }

    /// Unmount a NAS share cleanly without deleting its saved configuration.
    pub async fn unmount_share(&self, id: &str) -> Result<NetworkShare> {
        let lock = self.share_lock(id).await;
        let _share_guard = lock.lock().await;

        let mut stored = self.db.get_network_share(id).await?;
        let mount_path = Path::new(&stored.share.mount_point);
        self.ensure_managed_mount_point(mount_path)?;
        self.driver.unmount(mount_path).await?;
        self.last_errors.write().await.remove(id);
        stored.share.status = ShareMountStatus::Unmounted;

        let _ = self.events.send(ServerEvent::NetworkShareUnmounted {
            share_id: id.to_string(),
        });

        Ok(stored.share)
    }

    /// Unmount (if mounted), remove from library folders, delete from SQLite, and prune removed tracks.
    pub async fn remove_share(&self, id: &str) -> Result<()> {
        let lock = self.share_lock(id).await;
        let result = {
            let _share_guard = lock.lock().await;

            let stored = self.db.get_network_share(id).await?;
            let mount_path = PathBuf::from(&stored.share.mount_point);
            self.ensure_managed_mount_point(&mount_path)?;

            let scan_status = self.scanner.scan_status().await;
            if scan_status.scanning
                && scan_status.target_label.as_deref().is_some_and(|label| {
                    label.contains(&stored.share.name)
                        || label.contains(&stored.share.remote_source())
                })
            {
                let _ = self.scanner.stop_scan().await;
            }

            if self.driver.is_mounted(&mount_path).await.unwrap_or(false) {
                self.driver.unmount(&mount_path).await?;
                let _ = self.events.send(ServerEvent::NetworkShareUnmounted {
                    share_id: id.to_string(),
                });
            }

            let _ = self.db.remove_music_folder(&stored.share.mount_point).await;
            self.db.delete_network_share(id).await?;
            self.last_errors.write().await.remove(id);

            if mount_path.starts_with(&self.mounts_base_dir) {
                let _ = std::fs::remove_dir(&mount_path);
            }

            let remaining_folders = self.db.list_music_folders().await?;
            let removed = self
                .db
                .delete_tracks_under_prefix_excluding(
                    &stored.share.mount_point,
                    &remaining_folders,
                )
                .await
                .unwrap_or(0);
            if removed > 0 {
                let _ = self
                    .db
                    .prune_orphaned_artwork_files(self.scanner.artwork_cache_dir())
                    .await;
            }

            Ok(())
        };
        drop(lock);
        self.prune_share_lock_if_unused(id).await;
        result
    }

    /// Run a connectivity and mount-state diagnostic check for a configured share.
    pub async fn test_share(&self, id: &str) -> Result<ShareTestResult> {
        let stored = self.db.get_network_share(id).await?;
        self.driver.test_connection(&stored).await
    }
}

// =============================================================================
// MockMountDriver for Deterministic Automated Testing (SMB & NFS, Auth & Guest)
// =============================================================================

/// Simulated export registered inside `MockMountDriver`.
#[derive(Debug, Clone)]
pub struct MockNasExport {
    pub protocol: NetworkShareProtocol,
    pub host: String,
    pub share_path: String,
    /// `None` = guest/unauthenticated export; `Some((user, pass, domain))` = authenticated SMB export.
    pub expected_smb_auth: Option<(String, String, Option<String>)>,
    /// For NFS exports: if `true`, requires Kerberos (`krb5`/`krb5i`/`krb5p`); if `false`, allows `sec=sys`.
    pub require_nfs_kerberos: bool,
    /// Map of relative file path -> exact file bytes hosted on this virtual NAS share.
    pub files: HashMap<String, Vec<u8>>,
}

/// Deterministic in-process SMB/NFS mount driver for unit and end-to-end integration tests.
/// Validates guest vs authenticated access rules and materializes real lossless audio files
/// into the mount point directory on mount, cleaning them up on unmount.
#[derive(Default)]
pub struct MockMountDriver {
    exports: Mutex<Vec<MockNasExport>>,
    mounted_paths: Mutex<HashMap<PathBuf, String>>,
}

impl MockMountDriver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_export(&self, export: MockNasExport) {
        self.exports.lock().unwrap().push(export);
    }

    fn find_export(&self, share: &NetworkShare) -> Option<MockNasExport> {
        let guard = self.exports.lock().unwrap();
        guard
            .iter()
            .find(|e| {
                e.protocol == share.protocol
                    && e.host == share.host
                    && e.share_path == share.share_path
            })
            .cloned()
    }
}

#[async_trait]
impl MountDriver for MockMountDriver {
    async fn mount(&self, stored: &StoredNetworkShare) -> Result<()> {
        let share = &stored.share;
        let export = self.find_export(share).ok_or_else(|| {
            ResonanceError::Network(format!(
                "NAS export not found: {} ({})",
                share.remote_source(),
                share.protocol
            ))
        })?;

        match share.protocol {
            NetworkShareProtocol::Smb => match (&export.expected_smb_auth, share.authenticated) {
                (Some((exp_user, exp_pass, exp_dom)), true) => {
                    let user_ok = share.username.as_deref() == Some(exp_user.as_str());
                    let pass_ok = stored.password.as_deref() == Some(exp_pass.as_str());
                    let dom_ok = match exp_dom {
                        Some(d) => share.domain.as_deref() == Some(d.as_str()),
                        None => true,
                    };
                    if !(user_ok && pass_ok && dom_ok) {
                        return Err(ResonanceError::Network(format!(
                            "SMB authentication failed for {} (NT_STATUS_LOGON_FAILURE)",
                            share.remote_source()
                        )));
                    }
                }
                (Some(_), false) => {
                    return Err(ResonanceError::Network(format!(
                        "SMB share {} requires authentication (guest access denied)",
                        share.remote_source()
                    )));
                }
                (None, false) | (None, true) => {
                    // Guest share allows unauthenticated (and permissive) access
                }
            },
            NetworkShareProtocol::Nfs => {
                if export.require_nfs_kerberos {
                    let sec = share.nfs_security.unwrap_or(NfsSecurity::Sys);
                    if !share.authenticated || !sec.is_authenticated() {
                        return Err(ResonanceError::Network(format!(
                            "NFS export {} requires Kerberos authentication (sec=krb5/krb5i/krb5p)",
                            share.remote_source()
                        )));
                    }
                }
            }
        }

        let mount_path = PathBuf::from(&share.mount_point);
        std::fs::create_dir_all(&mount_path)?;
        for (rel_path, bytes) in &export.files {
            let full = mount_path.join(rel_path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&full, bytes)?;
        }

        self.mounted_paths
            .lock()
            .unwrap()
            .insert(mount_path, share.remote_source());
        Ok(())
    }

    async fn unmount(&self, mount_point: &Path) -> Result<()> {
        let removed = self.mounted_paths.lock().unwrap().remove(mount_point);
        if removed.is_some() && mount_point.exists() {
            // Remove materialized virtual NAS files to accurately simulate unmount
            for entry in std::fs::read_dir(mount_point)?.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let _ = std::fs::remove_dir_all(p);
                } else {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        Ok(())
    }

    async fn is_mounted(&self, mount_point: &Path) -> Result<bool> {
        Ok(self.mounted_paths.lock().unwrap().contains_key(mount_point))
    }

    async fn test_connection(&self, stored: &StoredNetworkShare) -> Result<ShareTestResult> {
        let found = self.find_export(&stored.share).is_some();
        let mounted = self
            .is_mounted(Path::new(&stored.share.mount_point))
            .await?;
        Ok(ShareTestResult {
            reachable: found,
            mounted,
            protocol: stored.share.protocol,
            remote_source: stored.share.remote_source(),
            message: if found {
                format!("Mock NAS export {} reachable", stored.share.remote_source())
            } else {
                format!("Mock NAS export {} not found", stored.share.remote_source())
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_wav_bytes(sample_rate: u32, bits: u16, frames: usize) -> Vec<u8> {
        let channels: u16 = 2;
        let block_align = channels * (bits / 8);
        let byte_rate = sample_rate * block_align as u32;
        let data_size = (frames * block_align as usize) as u32;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize(44 + data_size as usize, 0x2A);
        buf
    }

    #[test]
    fn test_linux_mount_plans_smb_and_nfs_auth_and_guest() {
        // Guest SMB plan
        let guest_smb = StoredNetworkShare {
            share: NetworkShare {
                id: "s1".into(),
                name: "Guest SMB".into(),
                protocol: NetworkShareProtocol::Smb,
                host: "192.168.1.20".into(),
                share_path: "music".into(),
                mount_point: "/var/lib/resonance/mounts/s1".into(),
                authenticated: false,
                username: None,
                domain: None,
                read_only: true,
                protocol_version: Some("3.0".into()),
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                status: ShareMountStatus::Unmounted,
                created_at: 0,
                updated_at: 0,
            },
            password: None,
        };
        let plan = build_linux_mount_plan(&guest_smb, None).unwrap();
        assert_eq!(plan.program, "mount");
        assert_eq!(plan.args[0..3], ["-t", "cifs", "-o"]);
        assert_eq!(
            plan.args[4..7],
            ["--", "//192.168.1.20/music", "/var/lib/resonance/mounts/s1"]
        );
        assert!(plan.args[3].contains("guest"));
        assert!(plan.args[3].contains("ro"));
        assert!(plan.args[3].contains("nosuid"));
        assert!(plan.args[3].contains("nodev"));
        assert!(plan.args[3].contains("noexec"));
        assert!(plan.args[3].contains("vers=3.0"));

        // Authenticated SMB plan uses credentials=<file> and never leaks password in argv
        let auth_smb = StoredNetworkShare {
            share: NetworkShare {
                authenticated: true,
                username: Some("matej".into()),
                domain: Some("WORKGROUP".into()),
                ..guest_smb.share.clone()
            },
            password: Some("UltraSecretPassword123!".into()),
        };
        let cred = TempCredentialsFile::create(
            "matej",
            Some("UltraSecretPassword123!"),
            Some("WORKGROUP"),
        )
        .unwrap();
        let cred_path = cred.path().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cred_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "CIFS credentials file MUST be chmod 0600");
        }
        let auth_plan = build_linux_mount_plan(&auth_smb, Some(&cred_path)).unwrap();
        assert!(
            !auth_plan.args.join(" ").contains("UltraSecretPassword123!"),
            "SMB password MUST NEVER appear in mount command argv"
        );
        assert!(auth_plan.args[3].contains(&format!("credentials={}", cred_path.display())));
        drop(cred);
        assert!(!cred_path.exists(), "TempCredentialsFile MUST self-delete on drop");

        // Unauthenticated NFSv3 plan
        let guest_nfs = StoredNetworkShare {
            share: NetworkShare {
                id: "n1".into(),
                name: "NFS Guest".into(),
                protocol: NetworkShareProtocol::Nfs,
                host: "192.168.1.30".into(),
                share_path: "/mnt/pool/flac".into(),
                mount_point: "/var/lib/resonance/mounts/n1".into(),
                authenticated: false,
                username: None,
                domain: None,
                read_only: true,
                protocol_version: Some("3".into()),
                nfs_security: Some(NfsSecurity::Sys),
                extra_options: None,
                auto_mount: true,
                status: ShareMountStatus::Unmounted,
                created_at: 0,
                updated_at: 0,
            },
            password: None,
        };
        let nfs_plan = build_linux_mount_plan(&guest_nfs, None).unwrap();
        assert_eq!(nfs_plan.args[0..3], ["-t", "nfs", "-o"]);
        assert_eq!(
            nfs_plan.args[4..7],
            ["--", "192.168.1.30:/mnt/pool/flac", "/var/lib/resonance/mounts/n1"]
        );
        assert!(nfs_plan.args[3].contains("sec=sys"));
        assert!(nfs_plan.args[3].contains("nosuid"));
        assert!(nfs_plan.args[3].contains("nodev"));
        assert!(nfs_plan.args[3].contains("noexec"));
        assert!(nfs_plan.args[3].contains("nolock"));
        assert!(nfs_plan.args[3].contains("vers=3"));

        // Authenticated NFSv4.2 Kerberos plan
        let auth_nfs = StoredNetworkShare {
            share: NetworkShare {
                authenticated: true,
                protocol_version: Some("4.2".into()),
                nfs_security: Some(NfsSecurity::Krb5p),
                ..guest_nfs.share.clone()
            },
            password: None,
        };
        let nfs_auth_plan = build_linux_mount_plan(&auth_nfs, None).unwrap();
        assert!(nfs_auth_plan.args[3].contains("sec=krb5p"));
        assert!(nfs_auth_plan.args[3].contains("vers=4.2"));
        assert!(!nfs_auth_plan.args[3].contains("nolock"));
    }

    #[test]
    fn test_proc_mounts_parser_handles_escaped_spaces() {
        let sample = "\
//192.168.1.20/music /var/lib/resonance/mounts/my\\040nas cifs ro,relatime 0 0
192.168.1.30:/volume1/flac /mnt/nfs_flac nfs4 ro,sec=krb5i 0 0
";
        assert!(is_path_in_proc_mounts(
            sample,
            Path::new("/var/lib/resonance/mounts/my nas")
        ));
        assert!(is_path_in_proc_mounts(sample, Path::new("/mnt/nfs_flac/")));
        assert!(!is_path_in_proc_mounts(sample, Path::new("/mnt/other")));
    }

    #[tokio::test]
    async fn test_nas_manager_smb_guest_auth_and_nfs_guest_auth() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::connect_in_memory().await.unwrap();
        let (tx, _rx) = broadcast::channel(64);
        let scanner = LibraryScanner::new(db.clone(), tmp.path().join("art"), tx.clone());

        let mock = Arc::new(MockMountDriver::new());

        // Register 4 virtual NAS exports: SMB guest, SMB auth, NFS unauth, NFS Kerberos auth
        let mut smb_guest_files = HashMap::new();
        smb_guest_files.insert("Jazz/01_Guest_SMB.wav".into(), make_wav_bytes(96_000, 24, 960));
        mock.add_export(MockNasExport {
            protocol: NetworkShareProtocol::Smb,
            host: "192.168.1.20".into(),
            share_path: "public_music".into(),
            expected_smb_auth: None,
            require_nfs_kerberos: false,
            files: smb_guest_files,
        });

        let mut smb_auth_files = HashMap::new();
        smb_auth_files.insert("Masters/02_Auth_SMB.wav".into(), make_wav_bytes(192_000, 24, 960));
        mock.add_export(MockNasExport {
            protocol: NetworkShareProtocol::Smb,
            host: "192.168.1.20".into(),
            share_path: "private_masters".into(),
            expected_smb_auth: Some(("audiophile".into(), "flac24192".into(), Some("HOME".into()))),
            require_nfs_kerberos: false,
            files: smb_auth_files,
        });

        let mut nfs_guest_files = HashMap::new();
        nfs_guest_files.insert("Classical/03_Guest_NFS.wav".into(), make_wav_bytes(44_100, 16, 441));
        mock.add_export(MockNasExport {
            protocol: NetworkShareProtocol::Nfs,
            host: "192.168.1.30".into(),
            share_path: "/export/music".into(),
            expected_smb_auth: None,
            require_nfs_kerberos: false,
            files: nfs_guest_files,
        });

        let mut nfs_auth_files = HashMap::new();
        nfs_auth_files.insert("Studio/04_Krb5_NFS.wav".into(), make_wav_bytes(176_400, 24, 882));
        mock.add_export(MockNasExport {
            protocol: NetworkShareProtocol::Nfs,
            host: "192.168.1.30".into(),
            share_path: "/export/secure".into(),
            expected_smb_auth: None,
            require_nfs_kerberos: true,
            files: nfs_auth_files,
        });

        let manager = NasManager::new(
            db.clone(),
            scanner,
            mock,
            tmp.path().join("mounts"),
            tx,
        );

        // Mount & scan Guest SMB share
        let (s_guest, rep1) = manager
            .add_share(CreateNetworkShareRequest {
                name: "Synology Public".into(),
                protocol: NetworkShareProtocol::Smb,
                host: "192.168.1.20".into(),
                share_path: "public_music".into(),
                mount_point: None,
                authenticated: false,
                username: None,
                password: None,
                domain: None,
                read_only: true,
                protocol_version: Some("3.0".into()),
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            })
            .await
            .unwrap();
        assert_eq!(s_guest.status, ShareMountStatus::Mounted);
        assert_eq!(rep1.unwrap().added_tracks, 1);

        // Authenticated SMB with WRONG password must fail and roll back
        let bad_smb = manager
            .add_share(CreateNetworkShareRequest {
                name: "Synology Private".into(),
                protocol: NetworkShareProtocol::Smb,
                host: "192.168.1.20".into(),
                share_path: "private_masters".into(),
                mount_point: None,
                authenticated: true,
                username: Some("audiophile".into()),
                password: Some("WRONG".into()),
                domain: Some("HOME".into()),
                read_only: true,
                protocol_version: Some("3.1.1".into()),
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            })
            .await;
        assert!(bad_smb.is_err());

        // Authenticated SMB with VALID credentials succeeds & indexes 24/192 track
        let (s_auth, rep2) = manager
            .add_share(CreateNetworkShareRequest {
                name: "Synology Private".into(),
                protocol: NetworkShareProtocol::Smb,
                host: "192.168.1.20".into(),
                share_path: "private_masters".into(),
                mount_point: None,
                authenticated: true,
                username: Some("audiophile".into()),
                password: Some("flac24192".into()),
                domain: Some("HOME".into()),
                read_only: true,
                protocol_version: Some("3.1.1".into()),
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            })
            .await
            .unwrap();
        assert_eq!(s_auth.status, ShareMountStatus::Mounted);
        assert_eq!(rep2.unwrap().added_tracks, 1);

        // Unauthenticated NFS share succeeds & indexes 16/44.1 track
        let (n_guest, rep3) = manager
            .add_share(CreateNetworkShareRequest {
                name: "TrueNAS Public NFS".into(),
                protocol: NetworkShareProtocol::Nfs,
                host: "192.168.1.30".into(),
                share_path: "/export/music".into(),
                mount_point: None,
                authenticated: false,
                username: None,
                password: None,
                domain: None,
                read_only: true,
                protocol_version: Some("4.2".into()),
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            })
            .await
            .unwrap();
        assert_eq!(n_guest.status, ShareMountStatus::Mounted);
        assert_eq!(rep3.unwrap().added_tracks, 1);

        // Authenticated NFS export rejected when requested as unauthenticated
        let bad_nfs = manager
            .add_share(CreateNetworkShareRequest {
                name: "TrueNAS Secure NFS".into(),
                protocol: NetworkShareProtocol::Nfs,
                host: "192.168.1.30".into(),
                share_path: "/export/secure".into(),
                mount_point: None,
                authenticated: false,
                username: None,
                password: None,
                domain: None,
                read_only: true,
                protocol_version: Some("4.2".into()),
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            })
            .await;
        assert!(bad_nfs.is_err());

        // Authenticated NFS (Kerberos krb5i) succeeds & indexes 24/176.4 track
        let (n_auth, rep4) = manager
            .add_share(CreateNetworkShareRequest {
                name: "TrueNAS Secure NFS".into(),
                protocol: NetworkShareProtocol::Nfs,
                host: "192.168.1.30".into(),
                share_path: "/export/secure".into(),
                mount_point: None,
                authenticated: true,
                username: None,
                password: None,
                domain: None,
                read_only: true,
                protocol_version: Some("4.2".into()),
                nfs_security: Some(NfsSecurity::Krb5i),
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            })
            .await
            .unwrap();
        assert_eq!(n_auth.status, ShareMountStatus::Mounted);
        assert_eq!(rep4.unwrap().added_tracks, 1);

        // All 4 NAS shares mounted and all 4 lossless tracks indexed
        let stats = db.library_stats().await.unwrap();
        assert_eq!(stats.total_tracks, 4);
        assert_eq!(stats.hi_res_tracks, 3);

        // Unmount & remove one share -> remaining tracks pruned cleanly to 3
        let unmounted = manager.unmount_share(&s_guest.id).await.unwrap();
        assert_eq!(unmounted.status, ShareMountStatus::Unmounted);
        manager.remove_share(&s_guest.id).await.unwrap();
        assert_eq!(manager.list_shares().await.unwrap().len(), 3);
        assert_eq!(db.library_stats().await.unwrap().total_tracks, 3);
    }

    #[test]
    fn test_parse_cap_eff_has_sys_admin() {
        let with_sys_admin = "Name:\tresonance-server\nCapPrm:\t0000000000200400\nCapEff:\t0000000000200400\n";
        assert!(parse_cap_eff_has_sys_admin(with_sys_admin));

        let without_sys_admin = "Name:\tresonance\nCapPrm:\t0000000000000400\nCapEff:\t0000000000000400\n";
        assert!(!parse_cap_eff_has_sys_admin(without_sys_admin));

        let full_root = "CapEff:\t000001ffffffffff\n";
        assert!(parse_cap_eff_has_sys_admin(full_root));

        assert!(!parse_cap_eff_has_sys_admin("CapEff:\tnot_hex\n"));
        assert!(!parse_cap_eff_has_sys_admin("Name:\tnone\n"));
    }

    #[test]
    fn test_select_linux_privilege_mode_gui_headless_and_root() {
        let pkexec = Some(PathBuf::from("/usr/bin/pkexec"));

        assert_eq!(
            select_linux_privilege_mode(0, false, true, pkexec.clone()),
            LinuxMountPrivilegeMode::DirectCommand
        );
        assert_eq!(
            select_linux_privilege_mode(980, true, false, None),
            LinuxMountPrivilegeMode::DirectSyscall
        );
        assert_eq!(
            select_linux_privilege_mode(980, true, true, pkexec.clone()),
            LinuxMountPrivilegeMode::DirectSyscall
        );
        assert_eq!(
            select_linux_privilege_mode(1000, false, true, pkexec.clone()),
            LinuxMountPrivilegeMode::PolkitPkexec {
                pkexec_path: PathBuf::from("/usr/bin/pkexec")
            }
        );
        assert_eq!(
            select_linux_privilege_mode(1000, false, true, None),
            LinuxMountPrivilegeMode::UnprivilegedFallback
        );
        assert_eq!(
            select_linux_privilege_mode(980, false, false, pkexec),
            LinuxMountPrivilegeMode::UnprivilegedFallback
        );
    }

    #[test]
    fn test_wrap_plan_for_pkexec_nfs_cifs_and_umount() {
        let pkexec = Path::new("/usr/bin/pkexec");
        let mount_bin = Path::new("/usr/bin/mount");
        let umount_bin = Path::new("/usr/bin/umount");

        // NFS mount wrapped with pkexec
        let nfs_plan = MountCommandPlan {
            program: "mount".into(),
            args: vec![
                "-t".into(),
                "nfs".into(),
                "mtl-devserve:/FLACMusic".into(),
                "/home/user/.local/share/resonance/mounts/n1".into(),
                "-o".into(),
                "sec=sys,ro,soft,timeo=30".into(),
            ],
        };
        let wrapped_nfs = wrap_plan_for_pkexec(&nfs_plan, pkexec, mount_bin, None);
        assert_eq!(wrapped_nfs.program, "/usr/bin/pkexec");
        assert_eq!(wrapped_nfs.args[0], "/usr/bin/mount");
        assert_eq!(wrapped_nfs.args[1..], nfs_plan.args[..]);

        // CIFS mount gets invoking user's uid/gid automatically
        let cifs_plan = MountCommandPlan {
            program: "mount".into(),
            args: vec![
                "-t".into(),
                "cifs".into(),
                "//nas/music".into(),
                "/home/user/.local/share/resonance/mounts/s1".into(),
                "-o".into(),
                "guest,ro,iocharset=utf8,noserverino".into(),
            ],
        };
        let wrapped_cifs = wrap_plan_for_pkexec(&cifs_plan, pkexec, mount_bin, Some((1000, 1000)));
        assert_eq!(wrapped_cifs.program, "/usr/bin/pkexec");
        assert_eq!(wrapped_cifs.args[0], "/usr/bin/mount");
        assert!(wrapped_cifs.args[6].contains("uid=1000"));
        assert!(wrapped_cifs.args[6].contains("gid=1000"));

        // Explicit uid/gid in extra_options is preserved without duplication
        let custom_cifs = MountCommandPlan {
            program: "mount".into(),
            args: vec![
                "-t".into(),
                "cifs".into(),
                "//nas/music".into(),
                "/mnt/s2".into(),
                "-o".into(),
                "guest,ro,uid=2000,gid=2000".into(),
            ],
        };
        let wrapped_custom =
            wrap_plan_for_pkexec(&custom_cifs, pkexec, mount_bin, Some((1000, 1000)));
        assert!(wrapped_custom.args[6].contains("uid=2000"));
        assert!(!wrapped_custom.args[6].contains("uid=1000"));

        // umount wrapping
        let umount_plan = MountCommandPlan {
            program: "umount".into(),
            args: vec!["-l".into(), "/home/user/.local/share/resonance/mounts/n1".into()],
        };
        let wrapped_umount = wrap_plan_for_pkexec(&umount_plan, pkexec, umount_bin, None);
        assert_eq!(wrapped_umount.program, "/usr/bin/pkexec");
        assert_eq!(
            wrapped_umount.args,
            vec!["/usr/bin/umount", "-l", "/home/user/.local/share/resonance/mounts/n1"]
        );
    }

    #[test]
    fn test_classify_pkexec_failure() {
        let dismissed = classify_pkexec_failure(
            Some(126),
            "Error executing command as another user: Request dismissed",
            "Mount",
        )
        .unwrap();
        assert!(dismissed.contains("canceled"));

        let no_agent = classify_pkexec_failure(
            Some(127),
            "Error executing command as another user: No authentication agent found.",
            "Unmount",
        )
        .unwrap();
        assert!(no_agent.contains("Polkit"));

        // Regular mount errors (e.g. exit code 32) are not misclassified as Polkit failures
        assert!(classify_pkexec_failure(Some(32), "mount.nfs: access denied by server", "Mount").is_none());
    }

    #[test]
    fn test_build_linux_kernel_mount_spec_nfs4_cifs_and_nfsv3_rejection() {
        let ip: IpAddr = "192.168.1.30".parse().unwrap();

        let nfs_default = StoredNetworkShare {
            share: NetworkShare {
                id: "n1".into(),
                name: "NFS4".into(),
                protocol: NetworkShareProtocol::Nfs,
                host: "mtl-devserve".into(),
                share_path: "/FLACMusic".into(),
                mount_point: "/var/lib/resonance/.local/share/resonance/mounts/n1".into(),
                authenticated: false,
                username: None,
                domain: None,
                read_only: true,
                protocol_version: None,
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                status: ShareMountStatus::Unmounted,
                created_at: 0,
                updated_at: 0,
            },
            password: None,
        };
        let nfs_spec = build_linux_kernel_mount_spec(&nfs_default, ip, (980, 995)).unwrap();
        assert_eq!(nfs_spec.fstype, "nfs4");
        assert_eq!(nfs_spec.source, "mtl-devserve:/FLACMusic");
        assert_eq!(
            nfs_spec.flags,
            LINUX_MS_RDONLY | LINUX_MS_NOSUID | LINUX_MS_NODEV | LINUX_MS_NOEXEC
        );
        assert!(nfs_spec.data.contains("addr=192.168.1.30"));
        assert!(nfs_spec.data.contains("vers=4.2"));
        assert!(nfs_spec.data.contains("sec=sys"));

        // Explicit NFSv3 is rejected with clear guidance under CAP_SYS_ADMIN syscall mode
        let mut nfs_v3 = nfs_default.clone();
        nfs_v3.share.protocol_version = Some("3".into());
        let err = build_linux_kernel_mount_spec(&nfs_v3, ip, (980, 995)).unwrap_err();
        assert!(err.to_string().contains("NFSv3"));

        // Authenticated CIFS escapes commas in passwords and sets ip/uid/gid
        let smb_auth = StoredNetworkShare {
            share: NetworkShare {
                id: "s1".into(),
                name: "SMB".into(),
                protocol: NetworkShareProtocol::Smb,
                host: "nas.local".into(),
                share_path: "music".into(),
                mount_point: "/var/lib/resonance/.local/share/resonance/mounts/s1".into(),
                authenticated: true,
                username: Some("resonance".into()),
                domain: Some("HOME".into()),
                read_only: false,
                protocol_version: Some("3.1.1".into()),
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                status: ShareMountStatus::Unmounted,
                created_at: 0,
                updated_at: 0,
            },
            password: Some("pass,with,commas".into()),
        };
        let smb_spec = build_linux_kernel_mount_spec(&smb_auth, ip, (980, 995)).unwrap();
        assert_eq!(smb_spec.fstype, "cifs");
        assert_eq!(smb_spec.source, "//nas.local/music");
        assert_eq!(smb_spec.flags, LINUX_MS_NOSUID | LINUX_MS_NODEV | LINUX_MS_NOEXEC);
        assert!(smb_spec.data.contains("ip=192.168.1.30"));
        assert!(smb_spec.data.contains("username=resonance"));
        assert!(smb_spec.data.contains("password=pass,,with,,commas"));
        assert!(smb_spec.data.contains("domain=HOME"));
        assert!(smb_spec.data.contains("uid=980"));
        assert!(smb_spec.data.contains("gid=995"));
        assert!(smb_spec.data.contains("vers=3.1.1"));
    }

    #[test]
    fn test_macos_mount_plans_smb_nfs_and_percent_encoding() {
        let base_smb = StoredNetworkShare {
            share: NetworkShare {
                id: "m1".into(),
                name: "Mac SMB".into(),
                protocol: NetworkShareProtocol::Smb,
                host: "nas.local".into(),
                share_path: "FLAC Music/Lossless".into(),
                mount_point: "/Users/alice/Library/Application Support/resonance/mounts/m1".into(),
                authenticated: false,
                username: None,
                domain: None,
                read_only: true,
                protocol_version: None,
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                status: ShareMountStatus::Unmounted,
                created_at: 0,
                updated_at: 0,
            },
            password: None,
        };

        let guest_plan = build_macos_mount_plan(&base_smb, false).unwrap();
        assert_eq!(guest_plan.program, "/sbin/mount_smbfs");
        assert_eq!(guest_plan.args[0], "-N");
        assert_eq!(guest_plan.args[1], "-o");
        assert!(guest_plan.args[2].contains("rdonly"));
        assert!(guest_plan.args[2].contains("nobrowse"));
        assert_eq!(guest_plan.args[3], "--");
        assert_eq!(guest_plan.args[4], "//guest@nas.local/FLAC%20Music/Lossless");
        assert_eq!(guest_plan.args[5], base_smb.share.mount_point);

        let auth_smb = StoredNetworkShare {
            share: NetworkShare {
                authenticated: true,
                username: Some("alice".into()),
                domain: Some("WORK GROUP".into()),
                read_only: false,
                ..base_smb.share.clone()
            },
            password: Some("p@ss:w%rd/1".into()),
        };
        let auth_plan = build_macos_mount_plan(&auth_smb, false).unwrap();
        assert!(!auth_plan.args[2].contains("rdonly"));
        assert_eq!(auth_plan.args[3], "--");
        assert_eq!(
            auth_plan.args[4],
            "//WORK%20GROUP;alice:p%40ss%3Aw%25rd%2F1@nas.local/FLAC%20Music/Lossless"
        );

        let nfs_v4 = StoredNetworkShare {
            share: NetworkShare {
                protocol: NetworkShareProtocol::Nfs,
                share_path: "/FLACMusic".into(),
                protocol_version: Some("4.2".into()),
                nfs_security: Some(NfsSecurity::Krb5i),
                authenticated: true,
                read_only: true,
                ..base_smb.share.clone()
            },
            password: None,
        };
        let nfs_unpriv = build_macos_mount_plan(&nfs_v4, false).unwrap();
        assert_eq!(nfs_unpriv.program, "/sbin/mount_nfs");
        assert!(nfs_unpriv.args[1].contains("vers=4"));
        assert!(!nfs_unpriv.args[1].contains("vers=4.2"));
        assert!(nfs_unpriv.args[1].contains("sec=krb5i"));
        assert!(!nfs_unpriv.args[1].contains("resvport"));
        assert_eq!(nfs_unpriv.args[2], "--");
        assert_eq!(nfs_unpriv.args[3], "nas.local:/FLACMusic");

        let nfs_resv = build_macos_mount_plan(&nfs_v4, true).unwrap();
        assert!(nfs_resv.args[1].contains("resvport"));

        // Verify dangerous mount options and secret scrubbing
        assert!(resonance_core::validate_safe_extra_mount_options("noserverino,uid=1000").is_ok());
        assert!(resonance_core::validate_safe_extra_mount_options("rw,exec").is_err());
        assert!(resonance_core::validate_safe_extra_mount_options("credentials=/etc/shadow").is_err());
        assert!(resonance_core::validate_safe_extra_mount_options("bind").is_err());
        let scrubbed = scrub_secret_from_error(
            "mount_smbfs: failed for //alice:p%40ss@nas/music (p@ss)",
            Some("p@ss"),
        );
        assert!(!scrubbed.contains("p@ss"));
        assert!(!scrubbed.contains("p%40ss"));

        let mut nfs_v3 = nfs_v4.clone();
        nfs_v3.share.protocol_version = Some("3".into());
        nfs_v3.share.authenticated = false;
        let nfs_v3_plan = build_macos_mount_plan(&nfs_v3, false).unwrap();
        assert!(nfs_v3_plan.args[1].contains("vers=3"));
        assert!(nfs_v3_plan.args[1].contains("nolocks"));
        assert!(nfs_v3_plan.args[1].contains("sec=sys"));
    }

    #[test]
    fn test_macos_mount_output_parser_and_osascript_escaping() {
        let mount_out = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
//guest@nas.local/FLAC%20Music on /Users/alice/Library/Application Support/resonance/mounts/m1 (smbfs, nodev, nosuid, nobrowse, mounted by alice)
mtl-devserve:/FLACMusic on /private/tmp/res_nfs (nfs, nodev, nosuid, read-only)
";
        assert!(is_path_in_macos_mount_output(
            mount_out,
            Path::new("/Users/alice/Library/Application Support/resonance/mounts/m1")
        ));
        assert!(is_path_in_macos_mount_output(
            mount_out,
            Path::new("/tmp/res_nfs/")
        ));
        assert!(!is_path_in_macos_mount_output(
            mount_out,
            Path::new("/Users/alice/other")
        ));

        let tricky_plan = MountCommandPlan {
            program: "/sbin/mount_nfs".into(),
            args: vec![
                "-o".into(),
                "ro,resvport".into(),
                "nas:/export".into(),
                "/Users/o'connor/\"$(whoami)\"\\music".into(),
            ],
        };
        assert_eq!(shell_single_quote("o'connor"), r"'o'\''connor'");
        let script = build_macos_osascript_admin_script(&tricky_plan).unwrap();
        assert!(script.starts_with("do shell script \""));
        assert!(script.ends_with("\" with administrator privileges"));
        assert!(script.contains(r"'\\''"));
        assert!(script.contains(r#"\""#));

        let bad_plan = MountCommandPlan {
            program: "/sbin/mount_nfs".into(),
            args: vec!["bad\0arg".into()],
        };
        assert!(build_macos_osascript_admin_script(&bad_plan).is_err());

        assert!(
            classify_macos_osascript_failure("execution error: User canceled. (-128)", "Mount")
                .unwrap()
                .contains("canceled")
        );
        assert!(classify_macos_osascript_failure("mount_nfs: can't mount", "Mount").is_none());
    }

    #[test]
    fn test_windows_mount_and_unmount_plans_smb_and_nfs() {
        assert_eq!(
            build_windows_unc_source("192.168.1.20", "/media/flac/"),
            r"\\192.168.1.20\media\flac"
        );
        assert_eq!(normalize_windows_drive_letter("z:\\"), Some("Z:".into()));
        assert_eq!(normalize_windows_drive_letter("m:"), Some("M:".into()));
        assert_eq!(normalize_windows_drive_letter(r"\\nas\music"), None);
        assert_eq!(
            pick_free_windows_drive_letter(|c| matches!(c, 'Z' | 'Y')),
            Some("X:".into())
        );

        let unc_smb = StoredNetworkShare {
            share: NetworkShare {
                id: "w1".into(),
                name: "Win SMB".into(),
                protocol: NetworkShareProtocol::Smb,
                host: "192.168.1.20".into(),
                share_path: "music/flac".into(),
                mount_point: r"\\192.168.1.20\music\flac".into(),
                authenticated: false,
                username: None,
                domain: None,
                read_only: true,
                protocol_version: None,
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                status: ShareMountStatus::Unmounted,
                created_at: 0,
                updated_at: 0,
            },
            password: None,
        };
        let guest_win = build_windows_mount_plan(&unc_smb).unwrap();
        assert_eq!(guest_win.program, "net.exe");
        assert_eq!(
            guest_win.args,
            vec!["use", r"\\192.168.1.20\music\flac", "/persistent:no"]
        );

        let auth_drive_smb = StoredNetworkShare {
            share: NetworkShare {
                mount_point: "m:\\".into(),
                authenticated: true,
                username: Some("matej".into()),
                domain: Some("HOME".into()),
                ..unc_smb.share.clone()
            },
            password: Some("secret!".into()),
        };
        let auth_win = build_windows_mount_plan(&auth_drive_smb).unwrap();
        assert_eq!(auth_win.program, "net.exe");
        assert_eq!(
            auth_win.args,
            vec![
                "use",
                "M:",
                r"\\192.168.1.20\music\flac",
                "secret!",
                "/user:HOME\\matej",
                "/persistent:no",
            ]
        );

        let win_nfs = StoredNetworkShare {
            share: NetworkShare {
                protocol: NetworkShareProtocol::Nfs,
                host: "mtl-devserve".into(),
                share_path: "/FLACMusic".into(),
                mount_point: "z:\\".into(),
                authenticated: false,
                ..unc_smb.share.clone()
            },
            password: None,
        };
        let nfs_plan = build_windows_mount_plan(&win_nfs).unwrap();
        assert_eq!(nfs_plan.program, "mount.exe");
        assert_eq!(
            nfs_plan.args,
            vec![
                "-o",
                "anon,mtype=soft,timeout=30,nolock",
                "mtl-devserve:/FLACMusic",
                "Z:",
            ]
        );

        let unsafe_win_nfs = StoredNetworkShare {
            share: NetworkShare {
                extra_options: Some("exec,suid".into()),
                ..win_nfs.share.clone()
            },
            password: None,
        };
        assert!(build_windows_mount_plan(&unsafe_win_nfs).is_err());

        // Non-drive mount point for Windows NFS is rejected clearly
        let mut bad_nfs = win_nfs.clone();
        bad_nfs.share.mount_point = r"C:\Users\alice\mounts\n1".into();
        assert!(build_windows_mount_plan(&bad_nfs).is_err());

        // Unmount plans
        let smb_unmount =
            build_windows_unmount_plan(Path::new(r"\\192.168.1.20\music\flac\"), false, false);
        assert_eq!(smb_unmount.program, "net.exe");
        assert_eq!(
            smb_unmount.args,
            vec!["use", r"\\192.168.1.20\music\flac", "/delete", "/y"]
        );

        let nfs_unmount = build_windows_unmount_plan(Path::new("z:\\"), true, true);
        assert_eq!(nfs_unmount.program, "umount.exe");
        assert_eq!(nfs_unmount.args, vec!["-f", "Z:"]);
    }

    #[test]
    fn test_windows_net_use_and_nfs_mount_output_parsers() {
        let net_use_out = "\
New connections will be remembered.

Status       Local     Remote                    Network
-------------------------------------------------------------------------------
OK                     \\\\192.168.1.20\\music\\flac Microsoft Windows Network
OK           M:        \\\\nas.local\\lossless     Microsoft Windows Network
Unavailable  X:        \\\\old-nas\\archive        Microsoft Windows Network
The command completed successfully.
";
        assert!(is_path_in_windows_net_use(
            net_use_out,
            Path::new(r"\\192.168.1.20\music\flac")
        ));
        assert!(is_path_in_windows_net_use(net_use_out, Path::new("m:\\")));
        assert!(!is_path_in_windows_net_use(net_use_out, Path::new("X:")));
        assert!(!is_path_in_windows_net_use(net_use_out, Path::new("Z:")));

        let nfs_mount_out = "\
Local    Remote                                 Properties
-------------------------------------------------------------------------------
Z:       mtl-devserve:/FLACMusic                UID=-2, GID=-2
";
        assert!(is_path_in_windows_nfs_mount_output(
            nfs_mount_out,
            Path::new("z:")
        ));
        assert!(!is_path_in_windows_nfs_mount_output(
            nfs_mount_out,
            Path::new("Y:")
        ));
    }

    #[test]
    fn test_linux_mount_helper_precheck() {
        assert_eq!(linux_mount_helper_name(NetworkShareProtocol::Nfs), "mount.nfs");
        assert_eq!(linux_mount_helper_name(NetworkShareProtocol::Smb), "mount.cifs");

        assert!(check_linux_mount_helper(NetworkShareProtocol::Nfs, true).is_ok());
        assert!(check_linux_mount_helper(NetworkShareProtocol::Smb, true).is_ok());

        let nfs_err = check_linux_mount_helper(NetworkShareProtocol::Nfs, false)
            .unwrap_err()
            .to_string();
        assert!(nfs_err.contains("nfs-utils"));
        assert!(nfs_err.contains("mount.nfs"));

        let smb_err = check_linux_mount_helper(NetworkShareProtocol::Smb, false)
            .unwrap_err()
            .to_string();
        assert!(smb_err.contains("cifs-utils"));
        assert!(smb_err.contains("mount.cifs"));
    }

    #[tokio::test]
    async fn test_concurrent_mount_and_remove_share_serializes_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let art_dir = tmp.path().join("art");
        let mounts_dir = tmp.path().join("mounts");
        std::fs::create_dir_all(&mounts_dir).unwrap();

        let db = Database::connect_in_memory().await.unwrap();
        let (tx, _rx) = broadcast::channel(32);
        let scanner = LibraryScanner::new(db.clone(), art_dir, tx.clone());
        let driver = Arc::new(MockMountDriver::new());
        driver.add_export(MockNasExport {
            protocol: NetworkShareProtocol::Smb,
            host: "192.168.1.99".into(),
            share_path: "music/lossless".into(),
            expected_smb_auth: None,
            require_nfs_kerberos: false,
            files: HashMap::new(),
        });

        let nas = NasManager::new(db.clone(), scanner, driver.clone(), mounts_dir, tx);
        let (share, _) = nas
            .add_share(CreateNetworkShareRequest {
                name: "Race NAS".into(),
                protocol: NetworkShareProtocol::Smb,
                protocol_version: None,
                host: "192.168.1.99".into(),
                share_path: "music/lossless".into(),
                mount_point: None,
                authenticated: false,
                username: None,
                password: None,
                domain: None,
                nfs_security: None,
                extra_options: None,
                auto_mount: false,
                mount_now: false,
                read_only: true,
            })
            .await
            .unwrap();

        let nas_m = nas.clone();
        let nas_r = nas.clone();
        let id_m = share.id.clone();
        let id_r = share.id.clone();

        let (res_mount, res_remove) = tokio::join!(
            tokio::spawn(async move { nas_m.mount_share(&id_m, false).await }),
            tokio::spawn(async move { nas_r.remove_share(&id_r).await }),
        );
        let _ = res_mount.unwrap();
        res_remove.unwrap().unwrap();

        // After remove_share completes, the share must be absent from DB, unmounted, and absent from music_folders.
        assert!(db.list_network_shares().await.unwrap().is_empty());
        assert!(
            !driver
                .is_mounted(Path::new(&share.mount_point))
                .await
                .unwrap()
        );
        assert!(
            !db.list_music_folders()
                .await
                .unwrap()
                .contains(&share.mount_point)
        );
    }
}
