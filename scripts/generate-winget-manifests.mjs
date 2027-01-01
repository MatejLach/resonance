#!/usr/bin/env node
/**
 * Generates schema-valid WinGet 1.10.0 multi-file manifests from release-manifest.json
 * for all five Windows x64 Resonance packages:
 *   - MatejLach.Resonance        (Inno Setup .exe, user + machine scope)
 *   - MatejLach.Resonance.GUI    (Inno Setup .exe, user + machine scope)
 *   - MatejLach.Resonance.Server (portable .zip: resonance-server.exe + resonance-cli.exe)
 *   - MatejLach.Resonance.Bridge (portable .zip: resonance-bridge.exe)
 *   - MatejLach.Resonance.Rooms  (portable .zip: resonance-rooms.exe)
 *
 * Usage:
 *   node scripts/generate-winget-manifests.mjs <release-manifest.json> <output-dir>
 */

import fs from "node:fs";
import path from "node:path";

const [, , manifestArg, outDirArg] = process.argv;
if (!manifestArg || !outDirArg) {
  console.error(
    "Usage: node scripts/generate-winget-manifests.mjs <release-manifest.json> <output-dir>"
  );
  process.exit(1);
}

const manifestPath = path.resolve(manifestArg);
const outDir = path.resolve(outDirArg);
const release = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
const winEntries = release.platforms?.["windows-x64"];

if (!Array.isArray(winEntries) || winEntries.length === 0) {
  throw new Error(`No windows-x64 entries found in ${manifestPath}`);
}

const byMode = new Map(winEntries.map((entry) => [entry.mode, entry]));
const version = release.version || String(release.tag || "").replace(/^v/, "");
const tag = release.tag || `v${version}`;
const releaseDate = String(release.published_at || new Date().toISOString()).slice(0, 10);
const repoUrl = "https://github.com/MatejLach/resonance";
const homepageUrl = "https://resonance-player.org";
const licenseUrl = `${repoUrl}/blob/main/LICENSE`;
const releaseNotesUrl = release.release_url || `${repoUrl}/releases/tag/${tag}`;
const manifestVersion = "1.10.0";

const PACKAGES = [
  {
    mode: "all-in-one",
    id: "MatejLach.Resonance",
    name: "Resonance",
    moniker: "resonance",
    shortDescription:
      "Audiophile (bit-perfect by default) music player, streamer-aware music server, library manager, and GPU-accelerated desktop client.",
    description:
      "Resonance is an audiophile (bit-perfect by default) music player, streamer-aware music server, library manager, and GPU-accelerated desktop client with optional per-zone DSP, written in Rust. This All-in-One Desktop package includes the GPU desktop app with an embedded server and resonance-cli.",
    tags: ["audio", "audiophile", "bit-perfect", "flac", "lossless", "music-player", "music-server", "wasapi"],
    commands: ["resonance", "resonance-cli"],
    installerKind: "inno",
    productCode: "{7E8B63E4-69C4-4F6B-9B78-5C5A34C64E10}_is1",
  },
  {
    mode: "remote-gui",
    id: "MatejLach.Resonance.GUI",
    name: "Resonance Remote Client",
    moniker: "resonance-gui",
    shortDescription:
      "GPU-accelerated remote desktop client for Resonance Server with direct local DAC output.",
    description:
      "Resonance Remote Client connects to a headless Resonance Server over your LAN while still supporting direct bit-perfect playback to locally attached USB/DAC hardware via WASAPI Exclusive.",
    tags: ["audio", "audiophile", "bit-perfect", "lossless", "music-player", "wasapi"],
    commands: ["resonance"],
    installerKind: "inno",
    productCode: "{C94A91E2-8B17-4D0A-A394-1F4D872C6E21}_is1",
  },
  {
    mode: "headless-server",
    id: "MatejLach.Resonance.Server",
    name: "Resonance Server",
    moniker: "resonance-server",
    shortDescription:
      "Headless bit-perfect music server and CLI controller for NAS boxes, home servers, and network streamers.",
    description:
      "Headless Resonance music server and resonance-cli. Holds your music library, artwork cache, playlists, plugins, per-zone DSP settings, and network streamer zones without graphics dependencies.",
    tags: ["audio", "audiophile", "bit-perfect", "dlna", "lossless", "music-server", "openhome", "slimproto"],
    commands: ["resonance-server", "resonance-cli"],
    installerKind: "zip-portable",
    nestedFiles: [
      { relativeFilePath: "resonance-server.exe", portableCommandAlias: "resonance-server" },
      { relativeFilePath: "resonance-cli.exe", portableCommandAlias: "resonance-cli" },
    ],
  },
  {
    mode: "bridge",
    id: "MatejLach.Resonance.Bridge",
    name: "Resonance Bridge",
    moniker: "resonance-bridge",
    shortDescription:
      "Lightweight headless RASP network DAC endpoint for bit-perfect WASAPI Exclusive playback and sub-millisecond multi-room sync.",
    description:
      "Resonance Bridge turns any Windows PC into a dedicated, mDNS-discoverable bit-perfect RASP network audio endpoint for Resonance Server with sub-millisecond multi-room synchronization.",
    tags: ["audio", "audiophile", "bit-perfect", "dac", "lossless", "rasp", "wasapi"],
    commands: ["resonance-bridge"],
    installerKind: "zip-portable",
    nestedFiles: [
      { relativeFilePath: "resonance-bridge.exe", portableCommandAlias: "resonance-bridge" },
    ],
  },
  {
    mode: "rooms",
    id: "MatejLach.Resonance.Rooms",
    name: "Resonance Rooms",
    moniker: "resonance-rooms",
    shortDescription:
      "Peer-to-peer collaborative playlist companion daemon for Resonance using encrypted iroh QUIC.",
    description:
      "Resonance Rooms connects independent Resonance servers over encrypted peer-to-peer QUIC so multiple people can collaborate on shared playlists using metadata matching.",
    tags: ["audio", "collaborative", "music", "p2p", "playlists", "quic"],
    commands: ["resonance-rooms"],
    installerKind: "zip-portable",
    nestedFiles: [
      { relativeFilePath: "resonance-rooms.exe", portableCommandAlias: "resonance-rooms" },
    ],
  },
];

function yamlStr(value) {
  return JSON.stringify(String(value));
}

function renderVersionManifest(pkg) {
  return `# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.${manifestVersion}.schema.json

PackageIdentifier: ${pkg.id}
PackageVersion: ${version}
DefaultLocale: en-US
ManifestType: version
ManifestVersion: ${manifestVersion}
`;
}

function renderLocaleManifest(pkg) {
  const tagsYaml = pkg.tags.map((t) => `- ${t}`).join("\n");
  return `# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.${manifestVersion}.schema.json

PackageIdentifier: ${pkg.id}
PackageVersion: ${version}
PackageLocale: en-US
Publisher: Matej Ľach & contributors
PublisherUrl: ${homepageUrl}
PublisherSupportUrl: ${repoUrl}/issues
Author: Matej Ľach
PackageName: ${pkg.name}
PackageUrl: ${homepageUrl}
License: AGPL-3.0-or-later
LicenseUrl: ${licenseUrl}
Copyright: Copyright (c) Matej Ľach & contributors
ShortDescription: ${yamlStr(pkg.shortDescription)}
Description: ${yamlStr(pkg.description)}
Moniker: ${pkg.moniker}
Tags:
${tagsYaml}
ReleaseNotesUrl: ${releaseNotesUrl}
ManifestType: defaultLocale
ManifestVersion: ${manifestVersion}
`;
}

function renderInstallerManifest(pkg, entry) {
  const shaUpper = String(entry.sha256).toUpperCase();
  const commandsYaml = pkg.commands.map((c) => `- ${c}`).join("\n");

  if (pkg.installerKind === "inno") {
    return `# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.${manifestVersion}.schema.json

PackageIdentifier: ${pkg.id}
PackageVersion: ${version}
InstallerLocale: en-US
InstallerType: inno
InstallModes:
- interactive
- silent
- silentWithProgress
UpgradeBehavior: install
Commands:
${commandsYaml}
ReleaseDate: ${releaseDate}
AppsAndFeaturesEntries:
- DisplayName: ${pkg.name}
  Publisher: Matej Ľach & contributors
  ProductCode: '${pkg.productCode}'
  InstallerType: inno
Installers:
- Architecture: x64
  Scope: user
  InstallerUrl: ${entry.url}
  InstallerSha256: ${shaUpper}
  InstallerSwitches:
    Custom: /CURRENTUSER
- Architecture: x64
  Scope: machine
  InstallerUrl: ${entry.url}
  InstallerSha256: ${shaUpper}
  InstallerSwitches:
    Custom: /ALLUSERS
ManifestType: installer
ManifestVersion: ${manifestVersion}
`;
  }

  const nestedYaml = pkg.nestedFiles
    .map(
      (nf) =>
        `  - RelativeFilePath: ${nf.relativeFilePath}\n    PortableCommandAlias: ${nf.portableCommandAlias}`
    )
    .join("\n");

  return `# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.${manifestVersion}.schema.json

PackageIdentifier: ${pkg.id}
PackageVersion: ${version}
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
${nestedYaml}
UpgradeBehavior: install
Commands:
${commandsYaml}
ReleaseDate: ${releaseDate}
Installers:
- Architecture: x64
  InstallerUrl: ${entry.url}
  InstallerSha256: ${shaUpper}
ManifestType: installer
ManifestVersion: ${manifestVersion}
`;
}

let writtenCount = 0;
for (const pkg of PACKAGES) {
  const entry = byMode.get(pkg.mode);
  if (!entry) {
    throw new Error(`Missing windows-x64 release entry for mode '${pkg.mode}'`);
  }
  const parts = pkg.id.split(".");
  const firstLetter = parts[0][0].toLowerCase();
  const pkgDir = path.join(outDir, "manifests", firstLetter, ...parts, version);
  fs.mkdirSync(pkgDir, { recursive: true });

  fs.writeFileSync(path.join(pkgDir, `${pkg.id}.yaml`), renderVersionManifest(pkg));
  fs.writeFileSync(
    path.join(pkgDir, `${pkg.id}.locale.en-US.yaml`),
    renderLocaleManifest(pkg)
  );
  fs.writeFileSync(
    path.join(pkgDir, `${pkg.id}.installer.yaml`),
    renderInstallerManifest(pkg, entry)
  );
  writtenCount += 1;
}

console.log(
  `Generated WinGet ${manifestVersion} manifests for ${writtenCount} packages (${tag}) -> ${outDir}`
);
