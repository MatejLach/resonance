#!/usr/bin/env node
/**
 * Scans a directory of built release archives (.tar.gz / .zip), generates SHA256SUMS.txt,
 * and writes release-manifest.json for the Resonance static website.
 *
 * Usage:
 *   node scripts/generate-release-manifest.mjs <artifacts-dir> <tag> [repo-slug]
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const [, , artifactsDirArg, tag, repoSlugArg] = process.argv;
if (!artifactsDirArg || !tag) {
  console.error("Usage: node scripts/generate-release-manifest.mjs <artifacts-dir> <tag> [owner/repo]");
  process.exit(1);
}

const artifactsDir = path.resolve(artifactsDirArg);
const repoSlug = repoSlugArg || process.env.GITHUB_REPOSITORY || "MatejLach/resonance";
const repoUrl = `https://github.com/${repoSlug}`;
const downloadBase = `${repoUrl}/releases/download/${tag}`;

function sha256File(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex");
}

const files = fs
  .readdirSync(artifactsDir)
  .filter(
    (f) =>
      f.endsWith(".tar.gz") ||
      f.endsWith(".zip") ||
      f.endsWith(".exe") ||
      f.endsWith(".dmg")
  )
  .sort();

const checksumLines = [];
const fileMeta = new Map();

for (const filename of files) {
  const full = path.join(artifactsDir, filename);
  const stat = fs.statSync(full);
  const sha256 = sha256File(full);
  checksumLines.push(`${sha256}  ${filename}`);
  fileMeta.set(filename, {
    filename,
    url: `${downloadBase}/${filename}`,
    sha256,
    size_bytes: stat.size,
  });
}

fs.writeFileSync(path.join(artifactsDir, "SHA256SUMS.txt"), checksumLines.join("\n") + "\n");

const modes = [
  { id: "all-in-one", prefix: "resonance", winExt: "setup.exe", macExt: "dmg" },
  { id: "remote-gui", prefix: "resonance-gui", winExt: "setup.exe", macExt: "dmg" },
  { id: "headless-server", prefix: "resonance-server", winExt: "zip", macExt: "zip" },
  { id: "bridge", prefix: "resonance-bridge", winExt: "zip", macExt: "zip" },
  { id: "rooms", prefix: "resonance-rooms", winExt: "zip", macExt: "zip" },
];

const platformSpecs = [
  { key: "linux-x64", suffix: "linux-x86_64", ext: "tar.gz" },
  { key: "linux-aarch64", suffix: "linux-aarch64", ext: "tar.gz" },
  { key: "macos-arm64", suffix: "macos-aarch64", ext: "zip" },
  { key: "windows-x64", suffix: "windows-x86_64", ext: "zip" },
];

const platforms = {};
for (const plat of platformSpecs) {
  platforms[plat.key] = modes.map((m) => {
    const expected =
      plat.key === "windows-x64" && m.winExt === "setup.exe"
        ? `${m.prefix}-${tag}-${plat.suffix}-setup.exe`
        : plat.key === "macos-arm64" && m.macExt === "dmg"
          ? `${m.prefix}-${tag}-${plat.suffix}.dmg`
          : `${m.prefix}-${tag}-${plat.suffix}.${plat.ext}`;
    const meta = fileMeta.get(expected);
    if (!meta) {
      throw new Error(`Missing expected release archive: ${expected}`);
    }
    return { mode: m.id, ...meta };
  });
}

const sourceTarball = fileMeta.get(`resonance-${tag}-src.tar.gz`) || null;
const bridgeArmv7 = fileMeta.get(`resonance-bridge-${tag}-linux-armv7.tar.gz`) || null;
const volumioPlugin = fileMeta.get(`volumio-resonance-bridge-${tag}.zip`) || null;

const manifest = {
  tag,
  version: tag.replace(/^v/, ""),
  commit: process.env.GITHUB_SHA || null,
  published_at: new Date().toISOString(),
  is_live_release: true,
  release_url: `${repoUrl}/releases/tag/${tag}`,
  checksums_url: `${downloadBase}/SHA256SUMS.txt`,
  source_tarball: sourceTarball,
  bridge_linux_armv7: bridgeArmv7,
  volumio_plugin: volumioPlugin,
  platforms,
};

fs.writeFileSync(
  path.join(artifactsDir, "release-manifest.json"),
  JSON.stringify(manifest, null, 2) + "\n"
);

console.log(`Generated SHA256SUMS.txt and release-manifest.json for ${tag} (${files.length} archives)`);
