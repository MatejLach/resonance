//! Single-file `.rplugin` package reader, validator, and packager.
//!
//! A `.rplugin` file is a standard ZIP archive containing:
//! - `manifest.toml` (required, UTF-8, `<= 256 KiB`)
//! - `plugin.wasm` (or the `entry` file declared in `manifest.toml`, `<= 16 MiB`)
//! - Optional `README.md`, `LICENSE`, `icon.png`
//!
//! All archives are checked against ZIP bombs, path traversal, and invalid manifests
//! before any bytecode is ever compiled or persisted.

use resonance_core::{PluginManifest, ResonanceError, Result};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Hard size and entry limits for untrusted `.rplugin` packages.
pub const MAX_ARCHIVE_COMPRESSED_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024; // 256 KiB
pub const MAX_WASM_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
pub const MAX_ARCHIVE_ENTRIES: usize = 64;

/// Parsed, validated contents of a `.rplugin` archive ready for sandbox verification.
#[derive(Debug, Clone)]
pub struct LoadedPluginPackage {
    pub manifest: PluginManifest,
    pub wasm_bytes: Vec<u8>,
    pub digest_blake3: String,
    pub archive_bytes: Vec<u8>,
}

/// Inspect, sanitize, and parse a `.rplugin` archive from raw bytes.
pub fn parse_rplugin_bytes(archive_bytes: &[u8]) -> Result<LoadedPluginPackage> {
    if archive_bytes.is_empty() {
        return Err(ResonanceError::Plugin("empty .rplugin archive".into()));
    }
    if archive_bytes.len() > MAX_ARCHIVE_COMPRESSED_BYTES {
        return Err(ResonanceError::Plugin(format!(
            ".rplugin archive exceeds {} MiB limit",
            MAX_ARCHIVE_COMPRESSED_BYTES / (1024 * 1024)
        )));
    }

    let digest_blake3 = blake3::hash(archive_bytes).to_hex().to_string();
    let cursor = Cursor::new(archive_bytes);
    let mut zip = ZipArchive::new(cursor)
        .map_err(|e| ResonanceError::Plugin(format!("invalid .rplugin ZIP archive: {e}")))?;

    if zip.len() > MAX_ARCHIVE_ENTRIES {
        return Err(ResonanceError::Plugin(format!(
            ".rplugin archive has too many entries ({} > {MAX_ARCHIVE_ENTRIES})",
            zip.len()
        )));
    }

    // First pass: check every entry name for path traversal and total uncompressed size (ZIP bomb defense)
    let mut total_uncompressed: u64 = 0;
    for i in 0..zip.len() {
        let entry = zip
            .by_index(i)
            .map_err(|e| ResonanceError::Plugin(format!("failed reading archive entry: {e}")))?;
        let name = entry
            .name()
            .map_err(|e| ResonanceError::Plugin(format!("invalid archive entry name: {e}")))?;
        if !is_safe_archive_entry_name(&name) {
            return Err(ResonanceError::Plugin(format!(
                "unsafe path in .rplugin archive: '{name}'"
            )));
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
            return Err(ResonanceError::Plugin(
                ".rplugin archive uncompressed size exceeds 32 MiB safety ceiling".into(),
            ));
        }
    }

    let manifest_raw = read_zip_entry_capped(&mut zip, "manifest.toml", MAX_MANIFEST_BYTES)?;
    let manifest_str = String::from_utf8(manifest_raw)
        .map_err(|e| ResonanceError::Plugin(format!("manifest.toml is not valid UTF-8: {e}")))?;
    let manifest: PluginManifest = toml::from_str(&manifest_str)
        .map_err(|e| ResonanceError::Plugin(format!("invalid manifest.toml: {e}")))?;
    manifest.validate()?;

    let wasm_bytes = read_zip_entry_capped(&mut zip, &manifest.entry, MAX_WASM_BYTES)?;
    if wasm_bytes.len() < 8 || &wasm_bytes[0..4] != b"\0asm" {
        return Err(ResonanceError::Plugin(format!(
            "plugin entry '{}' is not a valid WebAssembly binary (missing \\0asm magic)",
            manifest.entry
        )));
    }

    Ok(LoadedPluginPackage {
        manifest,
        wasm_bytes,
        digest_blake3,
        archive_bytes: archive_bytes.to_vec(),
    })
}

/// Inspect and parse a `.rplugin` archive from disk with strict size bounds before buffering.
pub fn parse_rplugin_file(path: &Path) -> Result<LoadedPluginPackage> {
    let file = std::fs::File::open(path).map_err(|e| {
        ResonanceError::Plugin(format!(
            "failed to open plugin package '{}': {e}",
            path.display()
        ))
    })?;
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_ARCHIVE_COMPRESSED_BYTES as u64
    {
        return Err(ResonanceError::Plugin(format!(
            ".rplugin archive '{}' exceeds {} MiB limit",
            path.display(),
            MAX_ARCHIVE_COMPRESSED_BYTES / (1024 * 1024)
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ARCHIVE_COMPRESSED_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            ResonanceError::Plugin(format!(
                "failed to read plugin package '{}': {e}",
                path.display()
            ))
        })?;
    parse_rplugin_bytes(&bytes)
}

/// Package a `manifest.toml` string and compiled `.wasm` bytecode (plus optional extra files)
/// into a single portable `.rplugin` ZIP archive in memory.
pub fn build_rplugin_bytes(
    manifest_toml: &str,
    wasm_bytes: &[u8],
    extra_files: &[(&str, &[u8])],
) -> Result<Vec<u8>> {
    // Validate manifest first so we never build a broken package
    let manifest: PluginManifest = toml::from_str(manifest_toml)
        .map_err(|e| ResonanceError::Plugin(format!("invalid manifest.toml: {e}")))?;
    manifest.validate()?;

    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        writer
            .start_file("manifest.toml", opts)
            .map_err(|e| ResonanceError::Plugin(e.to_string()))?;
        writer.write_all(manifest_toml.as_bytes())?;

        writer
            .start_file(&manifest.entry, opts)
            .map_err(|e| ResonanceError::Plugin(e.to_string()))?;
        writer.write_all(wasm_bytes)?;

        for (name, data) in extra_files {
            if !is_safe_archive_entry_name(name) {
                return Err(ResonanceError::Plugin(format!(
                    "unsafe extra file path '{name}'"
                )));
            }
            writer
                .start_file(*name, opts)
                .map_err(|e| ResonanceError::Plugin(e.to_string()))?;
            writer.write_all(data)?;
        }

        writer
            .finish()
            .map_err(|e| ResonanceError::Plugin(e.to_string()))?;
    }

    Ok(buf.into_inner())
}

/// Pack a plugin source directory (containing `manifest.toml` and either compiled `plugin.wasm`
/// or WebAssembly Text `plugin.wat`, plus optional `README.md`/`LICENSE`/`icon.png`) into a
/// single shareable `.rplugin` archive on disk.
pub fn pack_plugin_directory(dir: &Path, output_file: &Path) -> Result<LoadedPluginPackage> {
    let manifest_path = dir.join("manifest.toml");
    let manifest_toml = std::fs::read_to_string(&manifest_path).map_err(|e| {
        ResonanceError::Plugin(format!(
            "missing or unreadable manifest.toml in '{}': {e}",
            dir.display()
        ))
    })?;
    let manifest: PluginManifest = toml::from_str(&manifest_toml)
        .map_err(|e| ResonanceError::Plugin(format!("invalid manifest.toml: {e}")))?;
    manifest.validate()?;

    let wasm_path = dir.join(&manifest.entry);
    let wasm_bytes = if wasm_path.is_file() {
        std::fs::read(&wasm_path).map_err(|e| {
            ResonanceError::Plugin(format!(
                "unreadable WASM binary '{}': {e}",
                wasm_path.display()
            ))
        })?
    } else {
        let wat_path = dir.join(Path::new(&manifest.entry).with_extension("wat"));
        if wat_path.is_file() {
            let wat_src = std::fs::read_to_string(&wat_path).map_err(|e| {
                ResonanceError::Plugin(format!(
                    "unreadable WAT source '{}': {e}",
                    wat_path.display()
                ))
            })?;
            wat::parse_str(&wat_src).map_err(|e| {
                ResonanceError::Plugin(format!(
                    "failed assembling '{}': {e}",
                    wat_path.display()
                ))
            })?
        } else {
            return Err(ResonanceError::Plugin(format!(
                "missing WASM entry '{}' (and no fallback '{}') in '{}'",
                manifest.entry,
                wat_path.file_name().and_then(|n| n.to_str()).unwrap_or("plugin.wat"),
                dir.display()
            )));
        }
    };

    let mut extras: Vec<(String, Vec<u8>)> = Vec::new();
    for optional in ["README.md", "LICENSE", "icon.png"] {
        let p = dir.join(optional);
        if p.is_file()
            && let Ok(bytes) = std::fs::read(&p)
        {
            extras.push((optional.to_string(), bytes));
        }
    }
    let extra_refs: Vec<(&str, &[u8])> = extras
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();

    let archive_bytes = build_rplugin_bytes(&manifest_toml, &wasm_bytes, &extra_refs)?;
    let parsed = parse_rplugin_bytes(&archive_bytes)?;

    if let Some(parent) = output_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(output_file, &archive_bytes)?;
    Ok(parsed)
}

fn is_safe_archive_entry_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains(':')
    {
        return false;
    }
    !name.split('/').any(|seg| seg == "..")
}

fn read_zip_entry_capped<R: Read + std::io::Seek>(
    zip: &mut ZipArchive<R>,
    name: &str,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let entry = zip.by_name(name).map_err(|_| {
        ResonanceError::Plugin(format!("missing required entry '{name}' in .rplugin archive"))
    })?;
    if entry.size() > max_bytes {
        return Err(ResonanceError::Plugin(format!(
            "archive entry '{name}' exceeds {max_bytes} byte limit"
        )));
    }
    let mut out = Vec::new();
    let mut limited = entry.take(max_bytes + 1);
    limited.read_to_end(&mut out)?;
    if out.len() as u64 > max_bytes {
        return Err(ResonanceError::Plugin(format!(
            "archive entry '{name}' decompressed beyond {max_bytes} byte limit (ZIP bomb rejected)"
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_rplugin_file_rejects_oversized_file_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized.rplugin");
        let file = std::fs::File::create(&path).unwrap();
        // Sparse file larger than MAX_ARCHIVE_COMPRESSED_BYTES: instant on ext4/tmpfs, zero RAM read.
        file.set_len((MAX_ARCHIVE_COMPRESSED_BYTES + 4096) as u64)
            .unwrap();
        let err = parse_rplugin_file(&path).unwrap_err();
        assert!(
            err.to_string().contains("exceeds"),
            "expected size limit error, got: {err}"
        );
    }
}
