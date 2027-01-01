//! Factory reset domain types and strictly scoped local cleanup helpers.
//!
//! Only removes Resonance's own configuration, cache, plugin, and database files.
//! User music directories and mounted network shares are never modified or traversed.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::Result;

/// Request payload for `POST /api/v1/system/factory-reset`.
///
/// The server refuses the request unless `confirm` is explicitly `true`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactoryResetRequest {
    pub confirm: bool,
}

/// Summary returned after `POST /api/v1/system/factory-reset` completes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FactoryResetReport {
    pub cleared_tracks: usize,
    pub cleared_playlists: usize,
    pub uninstalled_plugins: usize,
    pub unmounted_shares: usize,
    pub removed_artwork_files: usize,
    pub removed_config_file: bool,
    pub removed_paths: Vec<String>,
}

/// Summary of local filesystem paths removed during an offline or client factory reset.
#[derive(Debug, Clone, Default)]
pub struct LocalFactoryResetReport {
    pub removed_paths: Vec<String>,
    pub skipped_mounted_paths: Vec<String>,
}

/// Default Resonance user configuration directory (`<config_dir>/resonance`).
pub fn default_resonance_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("resonance")
}

/// Default Resonance user data directory (`<data_local_dir>/resonance`).
pub fn default_resonance_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("resonance")
}

/// Interactive terminal confirmation prompt for destructive factory reset actions.
///
/// Returns `Ok(true)` only when the user explicitly enters `RESET`.
pub fn prompt_factory_reset_confirmation(scope_label: &str) -> io::Result<bool> {
    let mut stderr = io::stderr();
    writeln!(stderr, "\nWARNING: Factory Reset ({scope_label})")?;
    writeln!(
        stderr,
        "This will permanently erase Resonance settings, themes, sidebar layout, library index,"
    )?;
    writeln!(
        stderr,
        "playlists, listening history, NAS share settings, saved devices/zones, cached artwork,"
    )?;
    writeln!(stderr, "and all installed plugins.")?;
    writeln!(
        stderr,
        "\nYour music files and folders on disk or on NAS devices will NOT be touched."
    )?;
    write!(
        stderr,
        "\nType RESET to confirm (anything else cancels): "
    )?;
    stderr.flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(input.trim() == "RESET")
}

/// Remove only GUI/client preference files inside Resonance's config directory
/// (`theme.json`, `sidebar.json`, `views.json`, `zone_prefs.json`, and `themes/`).
pub fn perform_local_client_reset(config_dir: &Path) -> Result<LocalFactoryResetReport> {
    let mut report = LocalFactoryResetReport::default();
    let mounts = load_active_mount_points();

    for file_name in ["theme.json", "sidebar.json", "views.json", "zone_prefs.json"] {
        let p = config_dir.join(file_name);
        if safe_remove_file(&p)? {
            report.removed_paths.push(p.display().to_string());
        }
    }

    let themes_dir = config_dir.join("themes");
    if safe_remove_managed_dir(&themes_dir, &mounts, &mut report.skipped_mounted_paths)? {
        report.removed_paths.push(themes_dir.display().to_string());
    }

    Ok(report)
}

/// Perform a full local factory reset across Resonance's managed config and data directories.
///
/// Safety guarantees:
/// - Only touches known Resonance files/directories (`config.toml`, `theme.json`, `sidebar.json`,
///   `themes/`, `resonance.db*`, `artwork/`, `plugins/`, `rooms/`, and empty unmounted `mounts/`).
/// - Never follows symlinks into external directories.
/// - Never deletes files inside mounted filesystems or non-empty mount directories.
pub fn perform_local_factory_reset(
    config_dir: &Path,
    data_dir: &Path,
    custom_config_file: Option<&Path>,
) -> Result<LocalFactoryResetReport> {
    let mut report = perform_local_client_reset(config_dir)?;
    let mounts = load_active_mount_points();

    let default_cfg = config_dir.join("config.toml");
    if safe_remove_file(&default_cfg)? {
        report.removed_paths.push(default_cfg.display().to_string());
    }

    if let Some(custom_cfg) = custom_config_file
        && custom_cfg != default_cfg
        && custom_cfg
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        && safe_remove_file(custom_cfg)?
    {
        report.removed_paths.push(custom_cfg.display().to_string());
    }

    for db_file in ["resonance.db", "resonance.db-wal", "resonance.db-shm"] {
        let p = data_dir.join(db_file);
        if safe_remove_file(&p)? {
            report.removed_paths.push(p.display().to_string());
        }
    }

    for managed_sub in ["artwork", "plugins", "rooms"] {
        let sub = data_dir.join(managed_sub);
        if safe_remove_managed_dir(&sub, &mounts, &mut report.skipped_mounted_paths)? {
            report.removed_paths.push(sub.display().to_string());
        }
    }

    // For `mounts/`, NEVER recursively delete contents (which could belong to a mounted NAS).
    // Only remove empty, unmounted mountpoint subdirectories.
    let mounts_dir = data_dir.join("mounts");
    if let Ok(meta) = std::fs::symlink_metadata(&mounts_dir)
        && meta.is_dir()
        && !meta.file_type().is_symlink()
        && !is_active_mount(&mounts_dir, &mounts)
        && let Ok(entries) = std::fs::read_dir(&mounts_dir)
    {
        for entry in entries.flatten() {
            let child = entry.path();
            if is_active_mount(&child, &mounts) {
                report.skipped_mounted_paths.push(child.display().to_string());
                continue;
            }
            if let Ok(cmeta) = std::fs::symlink_metadata(&child)
                && cmeta.is_dir()
                && !cmeta.file_type().is_symlink()
            {
                // `remove_dir` succeeds ONLY if the directory is completely empty.
                if std::fs::remove_dir(&child).is_ok() {
                    report.removed_paths.push(child.display().to_string());
                } else {
                    report.skipped_mounted_paths.push(child.display().to_string());
                }
            }
        }
        let _ = std::fs::remove_dir(&mounts_dir);
    }

    Ok(report)
}

/// Safely delete regular files strictly inside `dir` (never following symlinks or mount points),
/// returning the number of removed files.
pub fn safe_clear_files_in_dir(dir: &Path) -> Result<usize> {
    let mounts = load_active_mount_points();
    let mut skipped = Vec::new();
    safe_clear_dir_contents(dir, &mounts, &mut skipped)
}

fn safe_remove_file(path: &Path) -> Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if meta.is_file() || meta.file_type().is_symlink() {
        std::fs::remove_file(path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn safe_remove_managed_dir(
    dir: &Path,
    mounts: &HashSet<PathBuf>,
    skipped_mounts: &mut Vec<String>,
) -> Result<bool> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() {
        // Unlink the symlink itself without touching its target.
        std::fs::remove_file(dir)?;
        return Ok(true);
    }
    if !meta.is_dir() {
        return Ok(false);
    }
    if is_active_mount(dir, mounts) {
        skipped_mounts.push(dir.display().to_string());
        return Ok(false);
    }
    let _ = safe_clear_dir_contents(dir, mounts, skipped_mounts)?;
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(true),
        Err(_) => Ok(false),
    }
}

fn safe_clear_dir_contents(
    dir: &Path,
    mounts: &HashSet<PathBuf>,
    skipped_mounts: &mut Vec<String>,
) -> Result<usize> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_dir() || meta.file_type().is_symlink() || is_active_mount(dir, mounts) {
        if is_active_mount(dir, mounts) {
            skipped_mounts.push(dir.display().to_string());
        }
        return Ok(0);
    }

    let mut removed = 0usize;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let emeta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if emeta.file_type().is_symlink() || emeta.is_file() {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        } else if emeta.is_dir() {
            if is_active_mount(&path, mounts) {
                skipped_mounts.push(path.display().to_string());
                continue;
            }
            removed += safe_clear_dir_contents(&path, mounts, skipped_mounts)?;
            let _ = std::fs::remove_dir(&path);
        }
    }
    Ok(removed)
}

fn load_active_mount_points() -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    #[cfg(target_os = "linux")]
    if let Ok(raw) = std::fs::read_to_string("/proc/mounts") {
        for line in raw.lines() {
            if let Some(mp) = line.split_whitespace().nth(1) {
                let unescaped = mp
                    .replace("\\040", " ")
                    .replace("\\011", "\t")
                    .replace("\\012", "\n")
                    .replace("\\134", "\\");
                set.insert(PathBuf::from(unescaped));
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("/sbin/mount").output()
        && out.status.success()
    {
        let raw = String::from_utf8_lossy(&out.stdout);
        for line in raw.lines() {
            if let Some((_, rest)) = line.split_once(" on ")
                && let Some((mp, _)) = rest.rsplit_once(" (")
            {
                let trimmed = mp.trim();
                if !trimmed.is_empty() {
                    set.insert(PathBuf::from(trimmed));
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(out) = std::process::Command::new("mount.exe").output()
            && out.status.success()
        {
            let raw = String::from_utf8_lossy(&out.stdout);
            for line in raw.lines() {
                let mut cols = line.split_whitespace();
                let Some(first) = cols.next() else { continue };
                if first.len() == 2 && first.ends_with(':') {
                    set.insert(PathBuf::from(format!("{first}\\")));
                }
            }
        }
    }
    set
}

fn is_active_mount(path: &Path, mounts: &HashSet<PathBuf>) -> bool {
    if mounts.contains(path) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path)
        && mounts.contains(&canon)
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_factory_reset_wipes_resonance_state_and_never_touches_external_music() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config").join("resonance");
        let data_dir = root.path().join("data").join("resonance");
        let user_music_dir = root.path().join("user_music");

        std::fs::create_dir_all(config_dir.join("themes")).unwrap();
        std::fs::create_dir_all(data_dir.join("artwork")).unwrap();
        std::fs::create_dir_all(data_dir.join("plugins")).unwrap();
        std::fs::create_dir_all(data_dir.join("rooms")).unwrap();
        std::fs::create_dir_all(data_dir.join("mounts").join("empty-share")).unwrap();
        std::fs::create_dir_all(data_dir.join("mounts").join("populated-share")).unwrap();
        std::fs::create_dir_all(&user_music_dir).unwrap();

        // Resonance-managed files
        std::fs::write(config_dir.join("config.toml"), "port = 8765").unwrap();
        std::fs::write(config_dir.join("theme.json"), "{}").unwrap();
        std::fs::write(config_dir.join("sidebar.json"), "[]").unwrap();
        std::fs::write(config_dir.join("themes").join("custom.json"), "{}").unwrap();
        std::fs::write(data_dir.join("resonance.db"), "sqlite").unwrap();
        std::fs::write(data_dir.join("resonance.db-wal"), "wal").unwrap();
        std::fs::write(data_dir.join("artwork").join("cover.jpg"), "jpg").unwrap();
        std::fs::write(data_dir.join("plugins").join("eq.rplugin"), "zip").unwrap();
        std::fs::write(data_dir.join("rooms").join("rooms.db"), "rooms").unwrap();

        // Untouchable user files: external music library + file inside a non-empty mount dir
        let music_file = user_music_dir.join("kind_of_blue.flac");
        std::fs::write(&music_file, "precious-flac-bytes").unwrap();
        let nas_file = data_dir
            .join("mounts")
            .join("populated-share")
            .join("nas_album.flac");
        std::fs::write(&nas_file, "nas-audio-bytes").unwrap();

        // Symlink inside artwork pointing to user music dir must NOT delete the music dir
        #[cfg(unix)]
        std::os::unix::fs::symlink(&user_music_dir, data_dir.join("artwork").join("link_to_music"))
            .unwrap();

        let report = perform_local_factory_reset(&config_dir, &data_dir, None).unwrap();
        assert!(!report.removed_paths.is_empty());

        // All Resonance state is gone
        assert!(!config_dir.join("config.toml").exists());
        assert!(!config_dir.join("theme.json").exists());
        assert!(!config_dir.join("sidebar.json").exists());
        assert!(!config_dir.join("themes").exists());
        assert!(!data_dir.join("resonance.db").exists());
        assert!(!data_dir.join("resonance.db-wal").exists());
        assert!(!data_dir.join("artwork").exists());
        assert!(!data_dir.join("plugins").exists());
        assert!(!data_dir.join("rooms").exists());
        assert!(!data_dir.join("mounts").join("empty-share").exists());

        // External music and non-empty mount directory are completely untouched
        assert_eq!(std::fs::read(&music_file).unwrap(), b"precious-flac-bytes");
        assert_eq!(std::fs::read(&nas_file).unwrap(), b"nas-audio-bytes");
        assert!(
            report
                .skipped_mounted_paths
                .iter()
                .any(|p| p.contains("populated-share"))
        );
    }
}
