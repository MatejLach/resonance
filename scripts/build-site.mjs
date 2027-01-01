#!/usr/bin/env node
/**
 * Zero-dependency static site generator for Resonance (https://resonance-player.org).
 *
 * Reads documentation, branding SVGs, OpenAPI 3.1 JSON/YAML specs, config.example.toml,
 * optional screenshots in site/screenshots/, and an optional CI release-manifest.json
 * to build a complete GitHub Pages site into dist/site/.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");
const OUT_DIR = path.resolve(process.env.SITE_OUT_DIR || path.join(ROOT, "dist", "site"));
const REPO_SLUG = process.env.GITHUB_REPOSITORY || "MatejLach/resonance";
const REPO_URL = `https://github.com/${REPO_SLUG}`;
const HOMEPAGE_URL = "https://resonance-player.org";

function readText(relPath) {
  return fs.readFileSync(path.join(ROOT, relPath), "utf8");
}

function readJson(relPath) {
  return JSON.parse(readText(relPath));
}

function escapeHtml(str) {
  return String(str ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function slugify(text) {
  return String(text)
    .toLowerCase()
    .replace(/[`*~]/g, "")
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

function stripMarkdownInline(text) {
  return String(text)
    .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
    .replace(/[`*~]/g, "")
    .replace(/\s+/g, " ")
    .trim();
}

function makeHeadingSlug(rawText, usedSlugs) {
  const plain = stripMarkdownInline(rawText);
  const withoutNumber = plain.replace(/^\d+(?:\.\d+)*\.?\s+/, "").trim();
  const base = slugify(withoutNumber || plain) || "section";
  let slug = base;
  let counter = 2;
  while (usedSlugs.has(slug)) {
    slug = `${base}-${counter}`;
    counter += 1;
  }
  usedSlugs.add(slug);
  return slug;
}

function detectCrateVersion() {
  const toml = readText("Cargo.toml");
  const match = toml.match(/\[workspace\.package\][\s\S]*?^\s*version\s*=\s*"([^"]+)"/m);
  return match ? match[1] : "0.1.0";
}

function formatBytes(bytes) {
  if (!bytes || bytes <= 0) return "";
  const mb = bytes / (1024 * 1024);
  if (mb >= 1) return `${mb.toFixed(1)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

// ============================================================================
// Release Manifest Resolution
// ============================================================================

const DEPLOYMENT_MODES = [
  {
    id: "all-in-one",
    title: "All-in-One Desktop",
    badge: "Recommended",
    badgeClass: "badge-blue",
    prefix: "resonance",
    description:
      "Desktop app with embedded server and resonance-cli. Plays directly to a connected DAC or to streamers on your network.",
    featured: true,
  },
  {
    id: "remote-gui",
    title: "Remote Desktop Client",
    badge: "GUI-Only",
    badgeClass: "badge-emerald",
    prefix: "resonance-gui",
    description:
      "Desktop client for connecting to a remote resonance-server, with local DAC playback support.",
    featured: false,
  },
  {
    id: "headless-server",
    title: "Headless Server + CLI",
    badge: "Server",
    badgeClass: "badge-amber",
    prefix: "resonance-server",
    description:
      "Always-on music server for NAS boxes, home servers, or Raspberry Pis. Holds your library, playlists, plugins, and zone/endpoint configuration so desktop, CLI, and third-party clients can connect. Includes resonance-cli and sample config.",
    featured: false,
  },
  {
    id: "bridge",
    title: "Network DAC Bridge (RASP)",
    badge: "Companion",
    badgeClass: "badge-emerald",
    prefix: "resonance-bridge",
    description:
      "Lightweight headless RASP DAC endpoint with mDNS discovery, exclusive hardware output, and sub-millisecond multi-room sync.",
    featured: false,
  },
  {
    id: "rooms",
    title: "Collaborative Rooms",
    badge: "Companion",
    badgeClass: "badge-blue",
    prefix: "resonance-rooms",
    description:
      "Optional peer-to-peer companion daemon for encrypted shared playlists over QUIC.",
    featured: false,
  },
];

function buildDefaultManifest() {
  const version = detectCrateVersion();
  const tag = process.env.RELEASE_TAG || `v${version}`;
  const releaseBase = `${REPO_URL}/releases/download/${tag}`;
  const mkEntries = (platformSuffix, ext) =>
    DEPLOYMENT_MODES.map((m) => {
      const isWinDesktopSetup =
        platformSuffix === "windows-x86_64" &&
        (m.id === "all-in-one" || m.id === "remote-gui");
      const isMacDesktopDmg =
        platformSuffix === "macos-aarch64" &&
        (m.id === "all-in-one" || m.id === "remote-gui");
      const filename = isWinDesktopSetup
        ? `${m.prefix}-${tag}-${platformSuffix}-setup.exe`
        : isMacDesktopDmg
          ? `${m.prefix}-${tag}-${platformSuffix}.dmg`
          : `${m.prefix}-${tag}-${platformSuffix}.${ext}`;
      return {
        mode: m.id,
        filename,
        url: `${releaseBase}/${filename}`,
        sha256: null,
        size_bytes: null,
      };
    });

  return {
    tag,
    version,
    published_at: process.env.RELEASE_DATE || null,
    is_live_release: Boolean(process.env.RELEASE_MANIFEST_LIVE === "true"),
    release_url: `${REPO_URL}/releases/tag/${tag}`,
    checksums_url: `${releaseBase}/SHA256SUMS.txt`,
    bridge_linux_armv7: {
      filename: `resonance-bridge-${tag}-linux-armv7.tar.gz`,
      url: `${releaseBase}/resonance-bridge-${tag}-linux-armv7.tar.gz`,
      sha256: null,
      size_bytes: null,
    },
    volumio_plugin: {
      filename: `volumio-resonance-bridge-${tag}.zip`,
      url: `${releaseBase}/volumio-resonance-bridge-${tag}.zip`,
      sha256: null,
      size_bytes: null,
    },
    platforms: {
      "linux-x64": mkEntries("linux-x86_64", "tar.gz"),
      "linux-aarch64": mkEntries("linux-aarch64", "tar.gz"),
      "macos-arm64": mkEntries("macos-aarch64", "zip"),
      "windows-x64": mkEntries("windows-x86_64", "zip"),
    },
  };
}

function loadReleaseManifest() {
  const cliIdx = process.argv.indexOf("--manifest");
  const candidate =
    (cliIdx >= 0 && process.argv[cliIdx + 1]) ||
    process.env.RELEASE_MANIFEST ||
    path.join(ROOT, "dist", "release-manifest.json");

  if (candidate && fs.existsSync(candidate)) {
    const parsed = JSON.parse(fs.readFileSync(candidate, "utf8"));
    return {
      ...buildDefaultManifest(),
      ...parsed,
      is_live_release: true,
    };
  }
  return buildDefaultManifest();
}

// ============================================================================
// Markdown -> HTML Renderer
// ============================================================================

function rewriteDocLink(href, context, sourceDir = "", tabId = "") {
  if (!href) return "#";
  if (/^(https?:|mailto:|\.\.?\/#)/.test(href)) return href;
  if (href.startsWith("#")) {
    const rawAnchor = href.slice(1);
    if (tabId && rawAnchor && !rawAnchor.includes("/")) {
      const cleaned = rawAnchor.replace(/^\d+(?:-\d+)*-/, "") || rawAnchor;
      return `#${tabId}/${cleaned}`;
    }
    return href;
  }

  // Split optional #anchor fragment before resolving path
  const [pathPart, hashPart] = href.split("#");
  const resolved = path.posix.normalize(
    sourceDir ? path.posix.join(sourceDir, pathPart) : pathPart.replace(/^\.\//, "")
  );
  const clean = resolved.replace(/^\.\//, "").replace(/^(\.\.\/)+/, "");
  const routeMap = {
    "docs/ARCHITECTURE.md": context === "docs" ? "#architecture" : `${context === "root" ? "./" : "../"}docs/#architecture`,
    "docs/AUDIO_AND_PROTOCOLS.md": context === "docs" ? "#audio-protocols" : `${context === "root" ? "./" : "../"}docs/#audio-protocols`,
    "docs/SOURCES_AND_LIBRARY.md": context === "docs" ? "#sources-library" : `${context === "root" ? "./" : "../"}docs/#sources-library`,
    "docs/BRIDGE.md": context === "docs" ? "#bridge" : `${context === "root" ? "./" : "../"}docs/#bridge`,
    "docs/ROOMS.md": context === "docs" ? "#rooms" : `${context === "root" ? "./" : "../"}docs/#rooms`,
    "plugins/README.md": context === "docs" ? "#plugins" : `${context === "root" ? "./" : "../"}docs/#plugins`,
    "plugins": context === "docs" ? "#plugins" : `${context === "root" ? "./" : "../"}docs/#plugins`,
    "plugins/": context === "docs" ? "#plugins" : `${context === "root" ? "./" : "../"}docs/#plugins`,
    "config.example.toml": context === "docs" ? "#configuration" : `${context === "root" ? "./" : "../"}docs/#configuration`,
    "packaging/arch/README.md": context === "docs" ? "#arch-linux" : `${context === "root" ? "./" : "../"}docs/#arch-linux`,
    "packaging/volumio-resonance-bridge/README.md": context === "docs" ? "#volumio-plugin" : `${context === "root" ? "./" : "../"}docs/#volumio-plugin`,
    "packaging/volumio-resonance-bridge": context === "docs" ? "#volumio-plugin" : `${context === "root" ? "./" : "../"}docs/#volumio-plugin`,
    "packaging/volumio-resonance-bridge/": context === "docs" ? "#volumio-plugin" : `${context === "root" ? "./" : "../"}docs/#volumio-plugin`,
    "docs/PLUGINS.md": context === "developers" ? "#plugins" : `${context === "root" ? "./" : "../"}developers/#plugins`,
    "docs/api/CLIENT_DEVELOPER_GUIDE.md": context === "developers" ? "#client-guide" : `${context === "root" ? "./" : "../"}developers/#client-guide`,
    "docs/api/REST_API.md": context === "developers" ? "#rest-api" : `${context === "root" ? "./" : "../"}developers/#rest-api`,
    "docs/api/WEBSOCKET_EVENTS.md": context === "developers" ? "#websocket-events" : `${context === "root" ? "./" : "../"}developers/#websocket-events`,
    "docs/api/RASP_PROTOCOL.md": context === "developers" ? "#rasp-protocol" : `${context === "root" ? "./" : "../"}developers/#rasp-protocol`,
    "docs/api/openapi.yaml": `${context === "root" ? "./" : "../"}api/openapi.yaml`,
    "docs/api/openapi.json": `${context === "root" ? "./" : "../"}api/openapi.json`,
    "docs/api/bridge-openapi.yaml": `${context === "root" ? "./" : "../"}api/bridge-openapi.yaml`,
    "docs/api/bridge-openapi.json": `${context === "root" ? "./" : "../"}api/bridge-openapi.json`,
  };

  if (routeMap[clean]) {
    if (hashPart && routeMap[clean].includes("#")) {
      const cleanedHash = hashPart.replace(/^\d+(?:-\d+)*-/, "") || hashPart;
      return `${routeMap[clean]}/${cleanedHash}`;
    }
    return routeMap[clean];
  }
  return `${REPO_URL}/blob/main/${clean}${hashPart ? `#${hashPart}` : ""}`;
}

function renderInline(raw, context, sourceDir = "", tabId = "") {
  const codeSpans = [];
  // Stash inline code spans so links, bold, and italics can wrap code cleanly
  const withPlaceholders = String(raw).replace(/`([^`]+)`/g, (_, code) => {
    const idx = codeSpans.length;
    codeSpans.push(`<code>${escapeHtml(code)}</code>`);
    return `@@CODE${idx}@@`;
  });

  let t = escapeHtml(withPlaceholders);

  t = t.replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_, label, href) => {
    const target = rewriteDocLink(href.trim(), context, sourceDir, tabId);
    const isExternal = /^https?:/.test(target);
    const attrs = isExternal ? ` target="_blank" rel="noopener noreferrer"` : "";
    const jumpAttr = target.startsWith("#") ? ` data-doc-jump="${escapeHtml(target.slice(1))}"` : "";
    return `<a href="${escapeHtml(target)}"${attrs}${jumpAttr}>${label}</a>`;
  });

  t = t.replace(/\*\*([^*\n]+?)\*\*/g, "<strong>$1</strong>");
  t = t.replace(/(^|[^*])\*([^*\n]+?)\*(?!\*)/g, "$1<em>$2</em>");

  return t.replace(/@@CODE(\d+)@@/g, (_, idx) => codeSpans[Number(idx)] || "");
}

function splitTableRow(line) {
  return line
    .trim()
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split(/(?<!\\)\|/)
    .map((cell) => cell.trim().replace(/\\\|/g, "|"));
}

function isTableSeparator(line) {
  const t = line.trim();
  return /^\|?[\s:-]+\|[\s|:-]*$/.test(t) && t.includes("-");
}

function renderMarkdown(md, context = "docs", sourceDir = "", state = null) {
  const lines = md.replace(/\r\n/g, "\n").split("\n");
  const html = [];
  const tabId = state?.tabId || "";
  const usedSlugs = state?.usedSlugs || new Set();
  const headings = state?.headings || [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    if (!line.trim()) {
      i += 1;
      continue;
    }

    // Fenced code block
    const fence = line.match(/^\s*```([\w-]*)\s*$/);
    if (fence) {
      const lang = fence[1] || "text";
      const buf = [];
      i += 1;
      while (i < lines.length && !/^\s*```\s*$/.test(lines[i])) {
        buf.push(lines[i]);
        i += 1;
      }
      i += 1;
      const code = escapeHtml(buf.join("\n"));
      if (lang === "mermaid") {
        html.push(`<div class="mermaid-block"><div class="mermaid">${code}</div></div>`);
      } else {
        html.push(
          `<div class="code-block-wrap"><button type="button" class="copy-code-btn">Copy</button><pre><code class="lang-${escapeHtml(lang)}">${code}</code></pre></div>`
        );
      }
      continue;
    }

    // Horizontal rule
    if (/^\s*---+\s*$/.test(line)) {
      html.push("<hr>");
      i += 1;
      continue;
    }

    // Headings
    const heading = line.match(/^(#{1,4})\s+(.+)$/);
    if (heading) {
      const lvl = heading[1].length;
      const text = heading[2].trim();
      const plainText = stripMarkdownInline(text);
      const slug = makeHeadingSlug(text, usedSlugs);
      const domId = tabId ? `${tabId}--${slug}` : slug;

      if (lvl === 1 || !tabId) {
        html.push(
          `<h${lvl} id="${escapeHtml(domId)}">${renderInline(text, context, sourceDir, tabId)}</h${lvl}>`
        );
      } else {
        const hashHref = `#${tabId}/${slug}`;
        if (lvl === 2 || lvl === 3) {
          headings.push({
            level: lvl,
            slug,
            label: plainText.replace(/^\d+(?:\.\d+)*\.?\s+/, "").trim() || plainText,
          });
        }
        html.push(
          `<h${lvl} id="${escapeHtml(domId)}" class="doc-heading" data-section-slug="${escapeHtml(slug)}"><span class="doc-heading-text">${renderInline(text, context, sourceDir, tabId)}</span><a class="heading-anchor" href="${escapeHtml(hashHref)}" data-anchor-copy="${escapeHtml(hashHref)}" title="Copy link to section" aria-label="Copy link to ${escapeHtml(plainText)}">#</a></h${lvl}>`
        );
      }
      i += 1;
      continue;
    }

    // Blockquote
    if (line.trim().startsWith(">")) {
      const qLines = [];
      while (i < lines.length && lines[i].trim().startsWith(">")) {
        qLines.push(lines[i].replace(/^\s*>\s?/, ""));
        i += 1;
      }
      html.push(`<blockquote>${renderMarkdown(qLines.join("\n"), context, sourceDir, state)}</blockquote>`);
      continue;
    }

    // GFM Table
    if (line.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const headers = splitTableRow(line);
      i += 2;
      const rows = [];
      while (i < lines.length && lines[i].trim() && lines[i].includes("|")) {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      const thead = `<thead><tr>${headers.map((h) => `<th>${renderInline(h, context, sourceDir, tabId)}</th>`).join("")}</tr></thead>`;
      const tbody = `<tbody>${rows
        .map(
          (r) =>
            `<tr>${headers.map((_, idx) => `<td>${renderInline(r[idx] ?? "", context, sourceDir, tabId)}</td>`).join("")}</tr>`
        )
        .join("")}</tbody>`;
      html.push(`<div class="table-scroll"><table>${thead}${tbody}</table></div>`);
      continue;
    }

    // Unordered list
    if (/^\s*[-*]\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
        let itemText = lines[i].replace(/^\s*[-*]\s+/, "");
        i += 1;
        while (
          i < lines.length &&
          lines[i].trim() &&
          !/^\s*[-*]\s+/.test(lines[i]) &&
          !/^\s*\d+\.\s+/.test(lines[i]) &&
          !/^#{1,4}\s/.test(lines[i]) &&
          !/^\s*```/.test(lines[i]) &&
          /^\s{2,}/.test(lines[i])
        ) {
          itemText += " " + lines[i].trim();
          i += 1;
        }
        items.push(`<li>${renderInline(itemText, context, sourceDir, tabId)}</li>`);
      }
      html.push(`<ul>${items.join("")}</ul>`);
      continue;
    }

    // Ordered list
    if (/^\s*\d+\.\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        let itemText = lines[i].replace(/^\s*\d+\.\s+/, "");
        const extraBlocks = [];
        i += 1;
        while (i < lines.length) {
          if (!lines[i].trim()) {
            i += 1;
            continue;
          }
          if (/^\s{2,}```/.test(lines[i])) {
            const langMatch = lines[i].match(/^\s*```([\w-]*)/);
            const lang = langMatch ? langMatch[1] || "text" : "text";
            const buf = [];
            i += 1;
            while (i < lines.length && !/^\s*```\s*$/.test(lines[i])) {
              buf.push(lines[i].replace(/^ {2,3}/, ""));
              i += 1;
            }
            i += 1;
            extraBlocks.push(
              `<div class="code-block-wrap"><button type="button" class="copy-code-btn">Copy</button><pre><code class="lang-${escapeHtml(lang)}">${escapeHtml(buf.join("\n"))}</code></pre></div>`
            );
            continue;
          }
          if (/^\s{2,}/.test(lines[i]) && !/^\s*\d+\.\s+/.test(lines[i]) && !/^\s*[-*]\s+/.test(lines[i])) {
            itemText += " " + lines[i].trim();
            i += 1;
            continue;
          }
          break;
        }
        items.push(`<li>${renderInline(itemText, context, sourceDir, tabId)}${extraBlocks.join("")}</li>`);
      }
      html.push(`<ol>${items.join("")}</ol>`);
      continue;
    }

    // Paragraph
    const pLines = [];
    while (
      i < lines.length &&
      lines[i].trim() &&
      !/^#{1,4}\s/.test(lines[i]) &&
      !/^\s*```/.test(lines[i]) &&
      !/^\s*---+\s*$/.test(lines[i]) &&
      !/^\s*[-*]\s+/.test(lines[i]) &&
      !/^\s*\d+\.\s+/.test(lines[i]) &&
      !lines[i].trim().startsWith(">") &&
      !(lines[i].includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1]))
    ) {
      pLines.push(lines[i].trim());
      i += 1;
    }
    html.push(`<p>${renderInline(pLines.join(" "), context, sourceDir, tabId)}</p>`);
  }

  return html.join("\n");
}

function renderDocMarkdown(md, context, sourceDir, tabId) {
  const state = { tabId, usedSlugs: new Set(), headings: [] };
  const html = renderMarkdown(md, context, sourceDir, state);
  return { html, headings: state.headings };
}

// ============================================================================
// Platform SVG Logos & Shared Chrome
// ============================================================================

const PLATFORM_LOGOS = {
  linux: `<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M12.02 2c-2.66 0-4.38 2.02-4.38 4.86 0 1.4.25 2.46-.18 3.55-.64 1.62-2.06 2.84-2.46 4.74-.24 1.13.18 2.2.98 2.86-.56.4-.98.9-.98 1.53 0 1.24 1.54 1.72 3.34 1.72 1.24 0 2.34-.28 2.94-.8.24.06.48.08.74.08.28 0 .54-.03.78-.09.6.52 1.7.81 2.94.81 1.8 0 3.34-.48 3.34-1.72 0-.64-.42-1.15-1-1.55.8-.66 1.22-1.72.98-2.84-.4-1.9-1.82-3.12-2.46-4.74-.43-1.09-.18-2.15-.18-3.55C16.4 4.02 14.68 2 12.02 2Zm-1.55 4.9a.9.9 0 1 1 0 1.8.9.9 0 0 1 0-1.8Zm3.1 0a.9.9 0 1 1 0 1.8.9.9 0 0 1 0-1.8Zm-1.55 2.35c1.1 0 2.02.52 2.02 1.05 0 .48-.98 1.08-2.02 1.08S10 10.78 10 10.3c0-.53.92-1.05 2.02-1.05Zm0 3.25c2.2 0 3.74 1.85 3.74 4.28 0 1.26-.62 2.15-1.58 2.52-.36-.25-.86-.42-1.46-.48a1.9 1.9 0 0 1-.7.14c-.25 0-.49-.05-.7-.14-.6.06-1.1.23-1.46.48-.96-.37-1.58-1.26-1.58-2.52 0-2.43 1.54-4.28 3.74-4.28Z"/></svg>`,
  linuxArm: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="6" y="6" width="12" height="12" rx="2.5"/><path d="M9 2v4M15 2v4M9 18v4M15 18v4M2 9h4M2 15h4M18 9h4M18 15h4"/><text x="12" y="14.2" text-anchor="middle" fill="currentColor" stroke="none" font-family="monospace" font-size="5.5" font-weight="700">ARM</text></svg>`,
  macos: `<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M16.365 1.43c0 1.14-.493 2.27-1.177 3.08-.744.9-1.99 1.57-2.987 1.57-.12 0-.23-.02-.3-.03-.01-.06-.04-.22-.04-.39 0-1.15.572-2.27 1.206-2.98.804-.94 2.142-1.64 3.248-1.68.03.13.05.28.05.43Zm4.565 15.71c-.03.07-.463 1.58-1.518 3.12-.945 1.34-1.94 2.71-3.43 2.71-1.517 0-1.9-.88-3.63-.88-1.698 0-2.302.91-3.67.91-1.377 0-2.332-1.26-3.428-2.8-1.287-1.82-2.323-4.63-2.323-7.28 0-4.28 2.797-6.55 5.552-6.55 1.448 0 2.675.95 3.6.95.865 0 2.222-1.01 3.902-1.01.613 0 2.886.06 4.374 2.19-.13.09-2.383 1.37-2.383 4.19 0 3.26 2.854 4.42 2.955 4.45Z"/></svg>`,
  windows: `<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M2.5 4.6 11.2 3.4v8.1H2.5V4.6Zm9.7-1.35L21.5 2v9.5h-9.3V3.25ZM2.5 12.5h8.7v8.1l-8.7-1.2V12.5Zm9.7 0h9.3V22l-9.3-1.28V12.5Z"/></svg>`,
  github: `<svg viewBox="0 0 24 24" fill="currentColor" width="18" height="18" aria-hidden="true"><path d="M12 .5C5.65.5.5 5.65.5 12c0 5.08 3.29 9.39 7.86 10.91.58.11.79-.25.79-.56 0-.28-.01-1.02-.02-2-3.2.7-3.88-1.54-3.88-1.54-.52-1.33-1.28-1.68-1.28-1.68-1.05-.72.08-.7.08-.7 1.16.08 1.77 1.19 1.77 1.19 1.03 1.76 2.7 1.25 3.36.96.1-.75.4-1.25.73-1.54-2.56-.29-5.25-1.28-5.25-5.7 0-1.26.45-2.29 1.19-3.1-.12-.29-.52-1.46.11-3.05 0 0 .97-.31 3.18 1.18a11.05 11.05 0 0 1 5.78 0c2.21-1.49 3.18-1.18 3.18-1.18.63 1.59.23 2.76.11 3.05.74.81 1.19 1.84 1.19 3.1 0 4.43-2.7 5.41-5.27 5.69.42.36.79 1.07.79 2.15 0 1.55-.01 2.8-.01 3.18 0 .31.21.68.8.56A11.51 11.51 0 0 0 23.5 12C23.5 5.65 18.35.5 12 .5Z"/></svg>`,
  download: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" width="16" height="16" aria-hidden="true"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>`,
};

function renderPageShell({
  title,
  description,
  activeNav,
  assetPrefix,
  manifest,
  bodyHtml,
}) {
  const rel = assetPrefix;
  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>${escapeHtml(title)}</title>
  <meta name="description" content="${escapeHtml(description)}">
  <meta property="og:title" content="${escapeHtml(title)}">
  <meta property="og:description" content="${escapeHtml(description)}">
  <meta property="og:type" content="website">
  <meta property="og:url" content="${HOMEPAGE_URL}">
  <link rel="icon" type="image/svg+xml" href="${rel}assets/resonance-app-icon.svg">
  <link rel="preconnect" href="https://fonts.googleapis.com">
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
  <link href="https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&family=JetBrains+Mono:wght@400;500;600;700&display=swap" rel="stylesheet">
  <link rel="stylesheet" href="${rel}styles.css">
</head>
<body>
  <header class="site-header">
    <div class="header-inner">
      <a href="${rel}" class="brand-link" aria-label="Resonance Home">
        <img src="${rel}assets/resonance-wordmark-dark.svg" alt="Resonance" class="brand-wordmark">
      </a>

      <nav class="site-nav" id="site-nav" aria-label="Primary navigation">
        <a href="${rel}" class="nav-link${activeNav === "home" ? " active" : ""}">Home</a>
        <a href="${rel}#downloads" class="nav-link">Downloads</a>
        <a href="${rel}docs/" class="nav-link${activeNav === "docs" ? " active" : ""}">User Documentation</a>
        <a href="${rel}developers/" class="nav-link${activeNav === "developers" ? " active" : ""}">Developer Documentation</a>
      </nav>

      <div class="header-actions">
        <a href="${escapeHtml(manifest.release_url)}" class="version-chip" target="_blank" rel="noopener noreferrer" title="Latest release tag">${escapeHtml(manifest.tag)}</a>
        <a href="${REPO_URL}" class="icon-link" target="_blank" rel="noopener noreferrer" aria-label="Resonance on GitHub">${PLATFORM_LOGOS.github}</a>
        <button type="button" class="mobile-menu-btn" id="mobile-menu-btn" aria-label="Toggle menu" aria-expanded="false">
          <svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2"><line x1="4" y1="7" x2="20" y2="7"/><line x1="4" y1="12" x2="20" y2="12"/><line x1="4" y1="17" x2="20" y2="17"/></svg>
        </button>
      </div>
    </div>
  </header>

  ${bodyHtml}

  <footer class="site-footer">
    <div class="footer-inner">
      <div class="footer-brand">
        <img src="${rel}assets/resonance-wordmark-dark.svg" alt="Resonance" class="footer-wordmark">
        <p class="footer-meta">Developed by Matej Ľach &amp; contributors · Licensed under <a href="${REPO_URL}/blob/main/LICENSE" target="_blank" rel="noopener noreferrer">GNU AGPL 3+</a></p>
      </div>
      <div class="footer-links">
        <a href="${rel}#downloads">Downloads (${escapeHtml(manifest.tag)})</a>
        <a href="${rel}docs/">User Documentation</a>
        <a href="${rel}developers/">Developer Documentation</a>
        <a href="${rel}api/openapi.yaml">OpenAPI Spec</a>
        <a href="${REPO_URL}" target="_blank" rel="noopener noreferrer">GitHub</a>
      </div>
    </div>
  </footer>

  <div class="copy-toast" id="copy-toast" role="status" aria-live="polite"></div>
  <script src="${rel}app.js" defer></script>
</body>
</html>`;
}

// ============================================================================
// Screenshot Showcase Builder (Auto-embeds Real PNG/WebP/JPG if Present)
// ============================================================================

function findRealScreenshot(file) {
  const dir = path.join(ROOT, "site", "screenshots");
  const base = file.replace(/\.[^.]+$/, "");
  for (const ext of [".png", ".webp", ".jpg", ".jpeg"]) {
    const candidate = path.join(dir, `${base}${ext}`);
    if (fs.existsSync(candidate)) {
      return { absPath: candidate, filename: `${base}${ext}` };
    }
  }
  return null;
}

function renderBuiltInMockup(id) {
  if (id === "now-playing") {
    return `<div class="mock-gui">
      <aside class="mock-sidebar">
        <div>
          <img src="./assets/resonance-wordmark-dark.svg" alt="" class="mock-sidebar-logo">
          <div class="mock-nav-list">
            <div class="mock-nav-item active">Now Playing</div>
            <div class="mock-nav-item">Home</div>
            <div class="mock-nav-item">Artists</div>
            <div class="mock-nav-item">Albums</div>
            <div class="mock-nav-item">Tracks</div>
            <div class="mock-nav-item">Playlists</div>
            <div class="mock-nav-item">Settings</div>
          </div>
        </div>
        <div class="mock-zone-box">
          <div class="mock-zone-kicker">Active Output Zone</div>
          <div class="mock-zone-name">Topping D90 III</div>
          <div class="mock-zone-proto">ALSA hw:1,0 · BIT-PERFECT</div>
        </div>
      </aside>
      <div class="mock-main">
        <div class="mock-content">
          <div class="mock-np-grid">
            <div class="mock-cover">
              <div class="mock-cover-label">FLAC · 24-bit / 96 kHz</div>
            </div>
            <div>
              <h3 class="mock-track-title">So What</h3>
              <p class="mock-track-artist">Miles Davis — Kind of Blue (1959)</p>
              <div class="mock-badges">
                <span class="badge badge-emerald">BIT-PERFECT · 24/96 PCM</span>
                <span class="badge badge-amber">HI-RES LOSSLESS</span>
                <span class="badge badge-blue">FIXED OUTPUT</span>
              </div>
              <div class="mock-lyrics">
                <div class="mock-lyric-past">Exclusive Hardware Clock Locked · 96,000 Hz</div>
                <div class="mock-lyric-active">Synchronized Lyrics, Artist Notes &amp; Live VU Meters</div>
                <div class="mock-lyric-next">Zero Resampling · Zero Software Mixer · Integer PCM</div>
              </div>
            </div>
          </div>
        </div>
        <div class="mock-transport">
          <span class="badge badge-emerald">FIXED</span>
          <div class="mock-progress"><div class="mock-progress-fill"></div></div>
          <span style="font-family:var(--font-mono);font-size:0.76rem;color:#94a3b8;">04:12 / 09:22</span>
        </div>
      </div>
    </div>`;
  }

  if (id === "library") {
    const albums = [
      ["Kind of Blue", "Miles Davis · 24/96 FLAC", "linear-gradient(135deg,#1d4ed8,#0f172a)"],
      ["A Love Supreme", "John Coltrane · 24/192 FLAC", "linear-gradient(135deg,#b45309,#1c1917)"],
      ["In Rainbows", "Radiohead · 16/44.1 FLAC", "linear-gradient(135deg,#0f766e,#111827)"],
      ["Time Out", "Dave Brubeck · 24/88.2 ALAC", "linear-gradient(135deg,#334155,#0f172a)"],
    ];
    return `<div class="mock-gui">
      <aside class="mock-sidebar">
        <div>
          <img src="./assets/resonance-wordmark-dark.svg" alt="" class="mock-sidebar-logo">
          <div class="mock-nav-list">
            <div class="mock-nav-item">Now Playing</div>
            <div class="mock-nav-item">Home</div>
            <div class="mock-nav-item">Artists</div>
            <div class="mock-nav-item active">Albums</div>
            <div class="mock-nav-item">Tracks</div>
            <div class="mock-nav-item">Playlists</div>
          </div>
        </div>
        <div class="mock-zone-box">
          <div class="mock-zone-kicker">Library Sources</div>
          <div class="mock-zone-name">Local · NAS · Subsonic</div>
          <div class="mock-zone-proto">FTS5 Instant Search</div>
        </div>
      </aside>
      <div class="mock-main">
        <div class="mock-content">
          <div style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap;">
            <div>
              <div style="font-size:1.15rem;font-weight:700;">Albums</div>
              <div style="font-size:0.8rem;color:#94a3b8;">Grid, List &amp; Cover Views · Focus Filters (FLAC, Hi-Res, Decade, Source)</div>
            </div>
            <div style="display:flex;gap:8px;">
              <span class="badge badge-blue">Lossless Only</span>
              <span class="badge badge-amber">Hi-Res 24-bit+</span>
            </div>
          </div>
          <div class="mock-album-grid">
            ${albums
              .map(
                ([t, s, bg]) => `<div class="mock-album-card">
                  <div class="mock-album-art" style="background:${bg};border:1px solid rgba(255,255,255,0.08);"></div>
                  <div class="mock-album-title">${t}</div>
                  <div class="mock-album-sub">${s}</div>
                </div>`
              )
              .join("")}
          </div>
        </div>
        <div class="mock-transport">
          <span style="font-family:var(--font-mono);font-size:0.76rem;color:#94a3b8;">Local Folders · SMB/NFS NAS · Subsonic · Plex · Jellyfin · Emby</span>
        </div>
      </div>
    </div>`;
  }

  if (id === "dsp-plugins") {
    return `<div class="mock-gui">
      <aside class="mock-sidebar">
        <div>
          <img src="./assets/resonance-wordmark-dark.svg" alt="" class="mock-sidebar-logo">
          <div class="mock-nav-list">
            <div class="mock-nav-item">Appearance</div>
            <div class="mock-nav-item">Devices &amp; Zones</div>
            <div class="mock-nav-item">Library &amp; Storage</div>
            <div class="mock-nav-item active">Plugins</div>
            <div class="mock-nav-item">About</div>
          </div>
        </div>
        <div class="mock-zone-box">
          <div class="mock-zone-kicker">Sandbox Runtime</div>
          <div class="mock-zone-name">WebAssembly ABI v1</div>
          <div class="mock-zone-proto">Per-Zone Independent Chains</div>
        </div>
      </aside>
      <div class="mock-main">
        <div class="mock-content">
          <div style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap;">
            <div>
              <div style="font-size:1.15rem;font-weight:700;">Per-Zone Audio Processing — Headphone DAC</div>
              <div style="font-size:0.8rem;color:#94a3b8;">10-Band 64-bit Parametric EQ · AutoEQ / REW Import · Living Room DAC remains Bit-Perfect</div>
            </div>
            <span class="badge badge-amber">ENHANCED (THIS ZONE)</span>
          </div>
          <div class="mock-eq-canvas">
            <svg viewBox="0 0 640 160" width="100%" height="150" aria-hidden="true">
              <line x1="0" y1="80" x2="640" y2="80" stroke="#262a38" stroke-dasharray="4 4"/>
              <line x1="120" y1="0" x2="120" y2="160" stroke="#1c1f2b"/>
              <line x1="280" y1="0" x2="280" y2="160" stroke="#1c1f2b"/>
              <line x1="460" y1="0" x2="460" y2="160" stroke="#1c1f2b"/>
              <path d="M 0 92 C 70 90, 95 46, 155 56 C 215 66, 250 110, 320 98 C 395 85, 445 42, 515 58 C 565 70, 600 84, 640 82" fill="none" stroke="#38bdf8" stroke-width="2.6"/>
              <circle cx="145" cy="56" r="6" fill="#3b82f6" stroke="#f8fafc" stroke-width="2"/>
              <circle cx="310" cy="99" r="6" fill="#10b981" stroke="#f8fafc" stroke-width="2"/>
              <circle cx="495" cy="55" r="6" fill="#f59e0b" stroke="#f8fafc" stroke-width="2"/>
            </svg>
          </div>
        </div>
        <div class="mock-transport">
          <span style="font-family:var(--font-mono);font-size:0.76rem;color:#6ee7b7;">One-click Bit-Perfect Mode restore per zone or globally</span>
        </div>
      </div>
    </div>`;
  }

  return `<div class="mock-gui">
    <aside class="mock-sidebar">
      <div>
        <img src="./assets/resonance-wordmark-dark.svg" alt="" class="mock-sidebar-logo">
        <div class="mock-nav-list">
          <div class="mock-nav-item">Now Playing</div>
          <div class="mock-nav-item active">Home</div>
          <div class="mock-nav-item">Albums</div>
          <div class="mock-nav-item">Playlists</div>
        </div>
      </div>
      <div class="mock-zone-box">
        <div class="mock-zone-kicker">Audio Features</div>
        <div class="mock-zone-name">Local Pure-Rust DSP</div>
        <div class="mock-zone-proto">Opt-in ListenBrainz Labs</div>
      </div>
    </aside>
    <div class="mock-main">
      <div class="mock-content">
        <div style="font-size:1.15rem;font-weight:700;">In-Library Discovery</div>
        <div style="font-size:0.8rem;color:#94a3b8;">Surface forgotten favorites, dusty albums, and sonic neighbors inside your own collection</div>
        <div class="mock-discover-grid">
          <div class="mock-lens-card">
            <span class="badge badge-emerald">Hidden Gems</span>
            <div style="font-weight:600;margin:10px 0 4px;">Unplayed Deep Cuts</div>
            <div style="font-size:0.78rem;color:#94a3b8;">Matched by label, composer, and MMR diversity</div>
          </div>
          <div class="mock-lens-card">
            <span class="badge badge-amber">Forgotten Favorites</span>
            <div style="font-weight:600;margin:10px 0 4px;">60+ Days Unplayed</div>
            <div style="font-size:0.78rem;color:#94a3b8;">Previously loved albums you haven't spun recently</div>
          </div>
          <div class="mock-lens-card">
            <span class="badge badge-blue">Sonic Neighbors</span>
            <div style="font-weight:600;margin:10px 0 4px;">Acoustic Similarity</div>
            <div style="font-size:0.78rem;color:#94a3b8;">Tempo, warmth, brightness, and dynamic range</div>
          </div>
        </div>
      </div>
      <div class="mock-transport">
        <span style="font-family:var(--font-mono);font-size:0.76rem;color:#94a3b8;">Play mix immediately or save as a persistent server-side playlist</span>
      </div>
    </div>
  </div>`;
}

function buildShowcaseSection(outDir) {
  const manifestList = readJson("site/screenshots/screenshots.json");
  const outShotsDir = path.join(outDir, "assets", "screenshots");
  fs.mkdirSync(outShotsDir, { recursive: true });

  const tabsHtml = manifestList
    .map(
      (item, idx) =>
        `<button type="button" class="showcase-tab${idx === 0 ? " active" : ""}" data-showcase-tab="${escapeHtml(item.id)}" role="tab" aria-selected="${idx === 0}">${escapeHtml(item.label)}</button>`
    )
    .join("\n          ");

  const slidesHtml = manifestList
    .map((item, idx) => {
      const real = findRealScreenshot(item.file);
      let visual;
      let statusNote;
      if (real) {
        fs.copyFileSync(real.absPath, path.join(outShotsDir, real.filename));
        visual = `<img src="./assets/screenshots/${escapeHtml(real.filename)}" alt="${escapeHtml(item.title)}" class="showcase-real-img" loading="${idx === 0 ? "eager" : "lazy"}">`;
        statusNote = "Click image to inspect full resolution";
      } else {
        visual = renderBuiltInMockup(item.id);
        statusNote = "Interface preview";
      }

      return `<div class="showcase-slide${idx === 0 ? " active" : ""}" data-showcase-slide="${escapeHtml(item.id)}" data-window-title="Resonance — ${escapeHtml(item.label)}">
            ${visual}
            <div class="showcase-caption-bar">
              <span><strong>${escapeHtml(item.title)}:</strong> ${escapeHtml(item.caption)}</span>
              <span style="font-family:var(--font-mono);font-size:0.76rem;color:var(--text-dim);">${escapeHtml(statusNote)}</span>
            </div>
          </div>`;
    })
    .join("\n");

  const firstTitle = manifestList[0] ? `Resonance — ${manifestList[0].label}` : "Resonance";

  return `<section class="showcase-section" id="showcase-section" aria-label="Application showcase">
    <div class="container">
      <div class="showcase-toolbar">
        <div class="showcase-tabs" role="tablist" aria-label="Interface views">
          ${tabsHtml}
        </div>
        <button type="button" class="showcase-autoplay-btn" id="showcase-autoplay-toggle" aria-pressed="false" aria-label="Pause automatic screenshot cycling" title="Pause automatic cycling">
          <svg class="showcase-autoplay-icon" viewBox="0 0 16 16" width="12" height="12" fill="currentColor" aria-hidden="true"><rect x="3" y="2.5" width="3.5" height="11" rx="1"/><rect x="9.5" y="2.5" width="3.5" height="11" rx="1"/></svg>
          <span class="showcase-autoplay-label">Pause</span>
        </button>
      </div>
      <div class="showcase-window">
        <div class="window-chrome">
          <div class="window-dots" aria-hidden="true">
            <span class="window-dot"></span>
            <span class="window-dot"></span>
            <span class="window-dot"></span>
          </div>
          <div class="window-title" id="showcase-window-title">${escapeHtml(firstTitle)}</div>
          <a href="./docs/#installation" class="window-action">Install Guide</a>
        </div>
        <div class="showcase-stage">
          ${slidesHtml}
        </div>
      </div>
    </div>
  </section>

  <div class="lightbox" id="screenshot-lightbox" role="dialog" aria-modal="true" aria-label="Screenshot preview">
    <button type="button" class="lightbox-close" id="lightbox-close" aria-label="Close">&times;</button>
    <img alt="" class="lightbox-img" id="lightbox-img">
  </div>`;
}

// ============================================================================
// Download Center Builder (Platform Logos Above Download Buttons)
// ============================================================================

function findArtifact(list, modeId) {
  return (list || []).find((a) => a.mode === modeId) || null;
}

function renderDownloadRows(entries, archBadge) {
  return DEPLOYMENT_MODES.map((mode) => {
    const art = findArtifact(entries, mode.id);
    if (!art) return "";
    const sizeText = formatBytes(art.size_bytes);
    const shaShort = art.sha256 ? art.sha256.slice(0, 12) : null;
    return `<div class="download-row${mode.featured ? " featured" : ""}">
      <div>
        <div class="download-row-title">
          <span>${escapeHtml(mode.title)}</span>
          <span class="badge ${mode.badgeClass}">${escapeHtml(mode.badge)}</span>
          ${archBadge ? `<span class="badge" style="background:rgba(255,255,255,0.05);color:var(--text-muted);">${escapeHtml(archBadge)}</span>` : ""}
        </div>
        <p class="download-row-desc">${escapeHtml(mode.description)}</p>
        <div class="download-row-file">
          <span>${escapeHtml(art.filename)}</span>
          ${sizeText ? `<span>&middot; ${escapeHtml(sizeText)}</span>` : ""}
          ${shaShort ? `<span>&middot; SHA256 ${escapeHtml(shaShort)}&hellip;</span>` : ""}
        </div>
      </div>
      <div class="download-row-actions">
        ${art.sha256 ? `<button type="button" class="btn btn-ghost btn-sm" data-copy-text="${escapeHtml(art.sha256)}">Copy SHA256</button>` : ""}
        <a href="${escapeHtml(art.url)}" class="btn ${mode.featured ? "btn-primary" : "btn-secondary"} btn-sm" download>${PLATFORM_LOGOS.download} Download</a>
      </div>
    </div>`;
  }).join("\n");
}

function renderExtraDownloadRow(art, { title, badge, badgeClass, archBadge, description }) {
  if (!art) return "";
  const sizeText = formatBytes(art.size_bytes);
  const shaShort = art.sha256 ? art.sha256.slice(0, 12) : null;
  return `<div class="download-row">
      <div>
        <div class="download-row-title">
          <span>${escapeHtml(title)}</span>
          <span class="badge ${badgeClass}">${escapeHtml(badge)}</span>
          ${archBadge ? `<span class="badge" style="background:rgba(255,255,255,0.05);color:var(--text-muted);">${escapeHtml(archBadge)}</span>` : ""}
        </div>
        <p class="download-row-desc">${escapeHtml(description)}</p>
        <div class="download-row-file">
          <span>${escapeHtml(art.filename)}</span>
          ${sizeText ? `<span>&middot; ${escapeHtml(sizeText)}</span>` : ""}
          ${shaShort ? `<span>&middot; SHA256 ${escapeHtml(shaShort)}&hellip;</span>` : ""}
        </div>
      </div>
      <div class="download-row-actions">
        ${art.sha256 ? `<button type="button" class="btn btn-ghost btn-sm" data-copy-text="${escapeHtml(art.sha256)}">Copy SHA256</button>` : ""}
        <a href="${escapeHtml(art.url)}" class="btn btn-secondary btn-sm" download>${PLATFORM_LOGOS.download} Download</a>
      </div>
    </div>`;
}

function buildDownloadCenter(manifest) {
  const linuxX64 = manifest.platforms["linux-x64"] || [];
  const linuxArm64 = manifest.platforms["linux-aarch64"] || [];
  const macArm64 = manifest.platforms["macos-arm64"] || [];
  const winX64 = manifest.platforms["windows-x64"] || [];

  const linuxX64Primary = findArtifact(linuxX64, "all-in-one");
  const linuxArmPrimary = findArtifact(linuxArm64, "all-in-one");
  const macArmPrimary = findArtifact(macArm64, "all-in-one");
  const winPrimary = findArtifact(winX64, "all-in-one");

  const volumioRow = renderExtraDownloadRow(manifest.volumio_plugin, {
    title: "Volumio 4 Plugin (RASP)",
    badge: "Plugin",
    badgeClass: "badge-emerald",
    archBadge: "armhf · arm64 · amd64",
    description:
      "Self-contained Volumio 4 (Debian Bookworm) plugin bundling resonance-bridge for direct ALSA output, Volumio volatile handoff, and sub-millisecond RASP multi-room sync.",
  });

  const armv7BridgeRow = renderExtraDownloadRow(manifest.bridge_linux_armv7, {
    title: "Network DAC Bridge (32-bit ARM)",
    badge: "Companion",
    badgeClass: "badge-emerald",
    archBadge: "armv7 / armhf",
    description:
      "Headless RASP DAC bridge for 32-bit ARM Linux hosts (Raspberry Pi OS 32-bit and Debian Bookworm armhf).",
  });

  const platformCards = [
    {
      key: "linux-x64",
      name: "Linux",
      arch: "x86_64 · Generic Tarball",
      logo: PLATFORM_LOGOS.linux,
      primaryUrl: linuxX64Primary ? linuxX64Primary.url : manifest.release_url,
      primaryLabel: "Download Linux x64",
    },
    {
      key: "linux-aarch64",
      name: "Linux ARM",
      arch: "aarch64 & armv7 · Pi & Volumio",
      logo: PLATFORM_LOGOS.linuxArm,
      primaryUrl: linuxArmPrimary ? linuxArmPrimary.url : manifest.release_url,
      primaryLabel: "Download Linux aarch64",
    },
    {
      key: "macos",
      name: "macOS",
      arch: "Apple Silicon · DMG & ZIP",
      logo: PLATFORM_LOGOS.macos,
      primaryUrl: macArmPrimary ? macArmPrimary.url : manifest.release_url,
      primaryLabel: "Download macOS",
    },
    {
      key: "windows-x64",
      name: "Windows",
      arch: "x86_64 · Installer & ZIP",
      logo: PLATFORM_LOGOS.windows,
      primaryUrl: winPrimary ? winPrimary.url : manifest.release_url,
      primaryLabel: "Download Windows",
    },
  ];

  const publishedMeta = manifest.published_at
    ? `Released ${manifest.published_at.slice(0, 10)}`
    : "Built from the latest release tag";

  return `<section class="section section-divider" id="downloads">
    <div class="container">
      <div class="section-header">
        <p class="section-eyebrow">Downloads</p>
        <h2 class="section-title">Download Resonance ${escapeHtml(manifest.tag)}</h2>
        <p class="section-lead">
          Pre-built binaries for Linux (x86_64, aarch64, plus armv7 Bridge &amp; Volumio 4 plugin), macOS (Apple Silicon), and Windows across every deployment mode. Pick your platform below for component archives and checksums.
        </p>
      </div>

      <div class="release-bar">
        <div class="release-bar-info">
          <span class="release-tag">${escapeHtml(manifest.tag)}</span>
          <span class="badge badge-emerald">API v1 · RASP v1 · Plugin ABI v1</span>
          <span class="release-meta">${escapeHtml(publishedMeta)}</span>
          <span class="release-meta" id="detected-platform-hint"></span>
        </div>
        <div style="display:flex;flex-wrap:wrap;gap:10px;align-items:center;">
          <a href="${escapeHtml(manifest.checksums_url)}" class="btn btn-ghost btn-sm" target="_blank" rel="noopener noreferrer">SHA256SUMS.txt</a>
          <a href="${escapeHtml(manifest.release_url)}" class="btn btn-secondary btn-sm" target="_blank" rel="noopener noreferrer">Release Notes</a>
        </div>
      </div>

      <div class="platform-grid" role="tablist" aria-label="Target platform">
        ${platformCards
          .map(
            (p) => `<div class="platform-card" role="tab" tabindex="0" data-platform-tab="${p.key}" aria-selected="false">
            <div class="platform-logo-wrap">${p.logo}</div>
            <h3 class="platform-name">${escapeHtml(p.name)}</h3>
            <p class="platform-arch">${escapeHtml(p.arch)}</p>
            <a href="${escapeHtml(p.primaryUrl)}" class="btn btn-primary btn-sm platform-card-cta" download>${PLATFORM_LOGOS.download} ${escapeHtml(p.primaryLabel)}</a>
          </div>`
          )
          .join("\n        ")}
      </div>

      <!-- Linux x86_64 Panel -->
      <div class="download-panel" data-platform-panel="linux-x64">
        <div class="download-panel-header">
          <div class="download-panel-title-wrap">
            <div class="platform-logo-wrap">${PLATFORM_LOGOS.linux}</div>
            <div>
              <h3 class="download-panel-title">Linux (x86_64)</h3>
              <p class="download-panel-sub">Release tarballs with direct ALSA hardware output (systemd units are available in the Arch packages and source repo).</p>
            </div>
          </div>
          <a href="./docs/#installation/linux-x86-64-aarch64-armv7-release-binaries" class="btn btn-ghost btn-sm">Install Guide</a>
        </div>
        <div class="download-list">
          ${renderDownloadRows(linuxX64, "x86_64")}
          ${volumioRow}
        </div>
        <div class="download-footnote">
          <span>On Arch Linux? Split <code>PKGBUILD</code>s (<code>makepkg -si</code>) are available for each component.</span>
          <a href="./docs/#arch-linux">Arch Linux Packages &rarr;</a>
        </div>
      </div>

      <!-- Linux ARM Panel -->
      <div class="download-panel" data-platform-panel="linux-aarch64" hidden>
        <div class="download-panel-header">
          <div class="download-panel-title-wrap">
            <div class="platform-logo-wrap">${PLATFORM_LOGOS.linuxArm}</div>
            <div>
              <h3 class="download-panel-title">Linux ARM (aarch64 &amp; armv7 / Volumio 4)</h3>
              <p class="download-panel-sub">Native ARM64 binaries for Raspberry Pi and ARM servers, plus 32-bit armv7 Bridge and the Volumio 4 plugin.</p>
            </div>
          </div>
          <a href="./docs/#installation/linux-x86-64-aarch64-armv7-release-binaries" class="btn btn-ghost btn-sm">Install Guide</a>
        </div>
        <div class="download-list">
          ${renderDownloadRows(linuxArm64, "aarch64")}
          ${armv7BridgeRow}
          ${volumioRow}
        </div>
        <div class="download-footnote">
          <span>Running Volumio 4 on a Raspberry Pi or x86 player? Install the official Resonance Bridge plugin for sub-millisecond RASP sync.</span>
          <a href="./docs/#volumio-plugin">Volumio 4 Plugin Guide &rarr;</a>
        </div>
      </div>

      <!-- macOS Panel -->
      <div class="download-panel" data-platform-panel="macos" hidden>
        <div class="download-panel-header">
          <div class="download-panel-title-wrap">
            <div class="platform-logo-wrap">${PLATFORM_LOGOS.macos}</div>
            <div>
              <h3 class="download-panel-title">macOS (Apple Silicon)</h3>
              <p class="download-panel-sub">CoreAudio Exclusive Hog and Integer Mode with automatic per-track sample-rate switching.</p>
            </div>
          </div>
          <a href="./docs/#installation/macos-apple-silicon" class="btn btn-ghost btn-sm">Install Guide</a>
        </div>
        <div class="download-list">
          ${renderDownloadRows(macArm64, "aarch64")}
        </div>
        <div class="download-footnote">
          <span>Official macOS builds target Apple Silicon (desktop requires macOS 15+; Intel Macs can compile from source).</span>
          <a href="./docs/#audio-protocols/macos-coreaudio-exclusive-hog-mode-integer-mode">CoreAudio Setup &rarr;</a>
        </div>
      </div>

      <!-- Windows Panel -->
      <div class="download-panel" data-platform-panel="windows-x64" hidden>
        <div class="download-panel-header">
          <div class="download-panel-title-wrap">
            <div class="platform-logo-wrap">${PLATFORM_LOGOS.windows}</div>
            <div>
              <h3 class="download-panel-title">Windows (x86_64)</h3>
              <p class="download-panel-sub">Event-driven WASAPI Exclusive Mode that bypasses the Windows audio mixer.</p>
            </div>
          </div>
          <a href="./docs/#installation/windows-x86-64" class="btn btn-ghost btn-sm">Install Guide</a>
        </div>
        <div class="download-list">
          ${renderDownloadRows(winX64, "x86_64")}
        </div>
        <div class="download-footnote">
          <span>Requires 64-bit Windows 10 or Windows 11. Desktop modes ship as native Windows installers (.exe); headless companions ship as portable .zip archives.</span>
          <a href="./docs/#audio-protocols/windows-wasapi-exclusive-mode">WASAPI Exclusive Setup &rarr;</a>
        </div>
      </div>
    </div>
  </section>`;
}

// ============================================================================
// Homepage Builder
// ============================================================================

function buildHomePage(manifest, outDir) {
  const showcaseHtml = buildShowcaseSection(outDir);
  const downloadsHtml = buildDownloadCenter(manifest);

  const body = `<main>
    <section class="hero">
      <div class="container">
        <div class="hero-layout">
          <div class="hero-copy">
            <div class="hero-stage-header">
              <div class="hero-ecosystem-hub" aria-label="Resonance sends bit-perfect audio to USB DACs, Bridge, Volumio, Eversolo, WiiM, Sonos, OpenHome, SlimProto, MPD, UPnP, AirPlay, and Google Cast">
                <svg class="hub-traces" viewBox="0 0 464 196" fill="none" aria-hidden="true">
                  <defs>
                    <radialGradient id="hub-glow" cx="50%" cy="54%" r="44%">
                      <stop offset="0%" stop-color="#3b82f6" stop-opacity="0.22"/>
                      <stop offset="55%" stop-color="#22d3ee" stop-opacity="0.07"/>
                      <stop offset="100%" stop-color="#0d0e13" stop-opacity="0"/>
                    </radialGradient>
                    <linearGradient id="trace-left" x1="0" y1="0" x2="1" y2="0">
                      <stop offset="0%" stop-color="#38bdf8" stop-opacity="0.45"/>
                      <stop offset="100%" stop-color="#3b82f6" stop-opacity="0.16"/>
                    </linearGradient>
                    <linearGradient id="trace-right" x1="0" y1="0" x2="1" y2="0">
                      <stop offset="0%" stop-color="#3b82f6" stop-opacity="0.16"/>
                      <stop offset="100%" stop-color="#22d3ee" stop-opacity="0.45"/>
                    </linearGradient>
                    <linearGradient id="trace-amber" x1="0" y1="0" x2="1" y2="0">
                      <stop offset="0%" stop-color="#3b82f6" stop-opacity="0.16"/>
                      <stop offset="100%" stop-color="#f59e0b" stop-opacity="0.5"/>
                    </linearGradient>
                  </defs>
                  <circle cx="228" cy="108" r="88" fill="url(#hub-glow)"/>
                  <circle cx="228" cy="108" r="68" stroke="rgba(148,163,184,0.12)" stroke-width="1" stroke-dasharray="3 5"/>
                  <circle cx="228" cy="108" r="92" stroke="rgba(59,130,246,0.08)" stroke-width="1"/>

                  <path d="M 228 54 L 228 28" stroke="rgba(16,185,129,0.45)" stroke-width="1.35"/>
                  <circle cx="228" cy="28" r="2.5" fill="#10b981"/>

                  <path d="M 182 82 C 154 68, 134 44, 108 42" stroke="url(#trace-left)" stroke-width="1.35"/>
                  <path d="M 174 98 C 146 94, 126 84, 96 84" stroke="url(#trace-left)" stroke-width="1.35"/>
                  <path d="M 174 118 C 146 122, 126 128, 96 128" stroke="url(#trace-left)" stroke-width="1.35"/>
                  <path d="M 184 138 C 158 152, 136 168, 108 170" stroke="url(#trace-left)" stroke-width="1.35"/>

                  <path d="M 274 82 C 302 68, 322 44, 348 42" stroke="url(#trace-right)" stroke-width="1.35"/>
                  <path d="M 282 98 C 310 94, 330 84, 360 84" stroke="url(#trace-right)" stroke-width="1.35"/>
                  <path d="M 282 118 C 310 122, 330 128, 360 128" stroke="url(#trace-right)" stroke-width="1.35"/>
                  <path d="M 272 138 C 298 152, 320 168, 346 170" stroke="url(#trace-amber)" stroke-width="1.35"/>

                  <circle cx="108" cy="42" r="2.4" fill="#38bdf8"/>
                  <circle cx="96" cy="84" r="2.4" fill="#38bdf8"/>
                  <circle cx="96" cy="128" r="2.4" fill="#38bdf8"/>
                  <circle cx="108" cy="170" r="2.4" fill="#38bdf8"/>
                  <circle cx="348" cy="42" r="2.4" fill="#10b981"/>
                  <circle cx="360" cy="84" r="2.4" fill="#10b981"/>
                  <circle cx="360" cy="128" r="2.4" fill="#10b981"/>
                  <circle cx="346" cy="170" r="2.4" fill="#f59e0b"/>
                </svg>

                <div class="hub-core">
                  <img src="./assets/resonance-icon-dark.svg" alt="Resonance" class="hero-emblem-icon" width="112" height="112">
                </div>

                <span class="hub-node hub-node-top"><span class="hub-dot dot-emerald"></span>USB DACs &middot; Bridge</span>

                <span class="hub-node hub-node-l1"><span class="hub-dot dot-cyan"></span>Volumio</span>
                <span class="hub-node hub-node-l2"><span class="hub-dot dot-cyan"></span>Eversolo</span>
                <span class="hub-node hub-node-l3"><span class="hub-dot dot-cyan"></span>WiiM</span>
                <span class="hub-node hub-node-l4"><span class="hub-dot dot-cyan"></span>Sonos</span>

                <span class="hub-node hub-node-r1"><span class="hub-dot dot-emerald"></span>OpenHome</span>
                <span class="hub-node hub-node-r2"><span class="hub-dot dot-emerald"></span>SlimProto</span>
                <span class="hub-node hub-node-r3"><span class="hub-dot dot-emerald"></span>MPD &middot; UPnP</span>
                <span class="hub-node hub-node-r4"><span class="hub-dot dot-amber"></span>AirPlay &middot; Cast</span>
              </div>
              <img src="./assets/hero-listener-right.webp" alt="" aria-hidden="true" class="hero-listener-right" width="641" height="420">
            </div>
            <h1 class="hero-title">Bit-perfect audio in every room.</h1>
            <p class="hero-description">
              Resonance is an audiophile (bit-perfect by default) music player, streamer-aware music server, library manager, and GPU-accelerated desktop client with optional per-zone DSP — written in Rust for Linux, macOS, and Windows.
            </p>
            <div class="hero-cta-row">
              <a href="#downloads" class="btn btn-primary btn-lg">${PLATFORM_LOGOS.download} Download ${escapeHtml(manifest.tag)}</a>
              <a href="./docs/" class="btn btn-secondary btn-lg">User Documentation</a>
              <a href="./developers/" class="btn btn-ghost btn-lg">Developer Documentation</a>
            </div>
            <div class="hero-meta-strip">
              <span class="meta-item"><span class="signal-dot"></span>Bit-Perfect by Default</span>
              <span class="meta-item">Optional Per-Zone DSP</span>
              <span class="meta-item">Extensible via Plugins</span>
              <span class="meta-item">GNU AGPL 3+</span>
            </div>
          </div>

          <div class="hero-signal-panel" aria-label="Example Bit-Perfect Signal Path">
            <div class="signal-panel-header">
              <span class="signal-panel-title">Signal Path · Reference Zone</span>
              <span class="badge badge-emerald">BIT-PERFECT</span>
            </div>
            <div class="signal-chain">
              <div class="signal-step">
                <div class="signal-step-left">
                  <span class="signal-step-name">Source</span>
                  <span class="signal-step-detail">Local folder, NAS share, or music source plugin</span>
                </div>
                <span class="signal-step-spec">FLAC 24-bit / 192 kHz</span>
              </div>
              <div class="signal-step">
                <div class="signal-step-left">
                  <span class="signal-step-name">Audio Pipeline</span>
                  <span class="signal-step-detail">No resampling · OS mixer bypassed</span>
                </div>
                <span class="signal-step-spec">Unmodified PCM</span>
              </div>
              <div class="signal-step">
                <div class="signal-step-left">
                  <span class="signal-step-name">Output &amp; Sync</span>
                  <span class="signal-step-detail">ALSA · CoreAudio · WASAPI · RASP Bridge · SlimProto · OpenHome · MPD</span>
                </div>
                <span class="signal-step-spec">Hardware Clock</span>
              </div>
              <div class="signal-step">
                <div class="signal-step-left">
                  <span class="signal-step-name">Per-Zone DSP</span>
                  <span class="signal-step-detail">Optional WASM plugins (PEQ, Convolution, Crossfeed)</span>
                </div>
                <span class="signal-step-spec" style="color:var(--amber-text);">Off by Default</span>
              </div>
            </div>
          </div>
        </div>
      </div>
    </section>

    ${showcaseHtml}

    <section class="section section-divider" id="overview">
      <div class="container">
        <div class="section-header">
          <p class="section-eyebrow">Overview</p>
          <h2 class="section-title">Built for single desktops and multi-room setups alike</h2>
          <p class="section-lead">
            Run Resonance as a single desktop app, move the server onto a NAS or home server, place Raspberry Pi or Volumio 4 RASP bridges around the house, or build your own clients and plugins.
          </p>
        </div>

        <div class="pillars-grid">
          <article class="pillar-card">
            <p class="pillar-kicker">Audio Engine</p>
            <h3 class="pillar-title">Bit-Perfect Playback &amp; Hardware-Locked Sync</h3>
            <p class="pillar-body">
              Direct ALSA <code>hw:X,Y</code>, CoreAudio Hog + Integer Mode, and WASAPI Exclusive, open streaming over SlimProto, UPnP/OpenHome, and MPD, plus hardware-synchronized multi-room groups via <strong>RASP</strong> (local DACs, <code>resonance-bridge</code>, Volumio 4 plugin) and native <strong>Sonos</strong> bonding (<code>x-rincon:</code>).
            </p>
            <a href="./docs/#audio-protocols" class="pillar-link">Audio &amp; Protocols &rarr;</a>
          </article>

          <article class="pillar-card">
            <p class="pillar-kicker">Deployment Modes</p>
            <h3 class="pillar-title">Flexible Setup for Every Room</h3>
            <p class="pillar-body">
              Use only what your setup needs: the All-in-One desktop app, the remote GUI client with local DAC output, headless <code>resonance-server</code>, <code>resonance-bridge</code> RASP DAC endpoints (including the Volumio 4 plugin), and P2P <code>resonance-rooms</code>.
            </p>
            <a href="./docs/#architecture" class="pillar-link">Architecture &amp; Deployment &rarr;</a>
          </article>

          <article class="pillar-card">
            <p class="pillar-kicker">Plugins</p>
            <h3 class="pillar-title">Sandboxed WebAssembly Plugins</h3>
            <p class="pillar-body">
              Add Subsonic/Navidrome, Plex, Jellyfin, Emby, Sonos, Google Cast, AirPlay, Wikipedia metadata, Mastodon discovery, Last.fm scrobbling, or 64-bit per-zone DSP via single-file <code>.rplugin</code> packages written in Rust, C/C++, Zig, TinyGo, or WAT.
            </p>
            <a href="./developers/#plugins" class="pillar-link">Plugin Development Guide &rarr;</a>
          </article>

          <article class="pillar-card">
            <p class="pillar-kicker">Open APIs</p>
            <h3 class="pillar-title">Documented REST, WebSocket, Bridge &amp; RASP APIs</h3>
            <p class="pillar-body">
              Every desktop feature runs on top of versioned OpenAPI 3.1 endpoints (<code>/api/v1/*</code>, <code>WS /api/v1/events</code>, Bridge API v1, and the RASP v1 binary wire protocol), making third-party clients and DAC appliances straightforward to build.
            </p>
            <a href="./developers/#core-api" class="pillar-link">Explore the APIs &rarr;</a>
          </article>
        </div>
      </div>
    </section>

    ${downloadsHtml}
  </main>`;

  return renderPageShell({
    title: "Resonance — Audiophile Music Player, Server & Desktop Client",
    description:
      "Resonance is an audiophile (bit-perfect by default) music player, streamer-aware music server, library manager, and GPU-accelerated desktop client written in Rust.",
    activeNav: "home",
    assetPrefix: "./",
    manifest,
    bodyHtml: body,
  });
}

// ============================================================================
// Shared Sidebar Renderer (with Collapsible Section Sub-TOC)
// ============================================================================

function renderPortalSidebar(tabs, searchPlaceholder, searchAriaLabel) {
  const groups = [...new Set(tabs.map((t) => t.group))];
  const groupsHtml = groups
    .map(
      (g) => `<p class="sidebar-group-title">${escapeHtml(g)}</p>
      ${tabs
        .filter((t) => t.group === g)
        .map((t) => {
          const headings = (t.headings || []).filter((h) => h.level === 2 || h.level === 3);
          const subTocHtml = headings.length
            ? `<div class="sidebar-subtoc" data-subtoc-for="${escapeHtml(t.id)}" hidden>
          ${headings
            .map(
              (h) =>
                `<a href="#${escapeHtml(t.id)}/${escapeHtml(h.slug)}" class="subtoc-link${h.level === 3 ? " subtoc-h3" : ""}" data-doc-jump="${escapeHtml(t.id)}/${escapeHtml(h.slug)}">${escapeHtml(h.label)}</a>`
            )
            .join("\n          ")}
        </div>`
            : "";
          const headingKeywords = headings.map((h) => h.label).join(" ");
          return `<div class="sidebar-item" data-sidebar-item="${escapeHtml(t.id)}">
        <button type="button" class="sidebar-btn" data-doc-tab="${escapeHtml(t.id)}" data-keywords="${escapeHtml(`${t.keywords} ${headingKeywords}`)}">${escapeHtml(t.label)}</button>
        ${subTocHtml}
      </div>`;
        })
        .join("\n      ")}`
    )
    .join("\n");

  const firstLabel = tabs[0]?.label || "Menu";

  return `<aside class="portal-sidebar" id="portal-sidebar" aria-label="${escapeHtml(searchAriaLabel)}">
      <button type="button" class="portal-sidebar-toggle" id="portal-sidebar-toggle" aria-expanded="false" aria-controls="portal-sidebar-body">
        <span class="portal-sidebar-toggle-label">
          <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><line x1="4" y1="7" x2="20" y2="7"/><line x1="4" y1="12" x2="20" y2="12"/><line x1="4" y1="17" x2="20" y2="17"/></svg>
          <span>Menu: <strong id="portal-sidebar-active-label">${escapeHtml(firstLabel)}</strong></span>
        </span>
        <svg class="portal-sidebar-chevron" viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><polyline points="6 9 12 15 18 9"/></svg>
      </button>
      <div class="portal-sidebar-body" id="portal-sidebar-body">
        <input type="search" id="portal-sidebar-search" class="sidebar-search" placeholder="${escapeHtml(searchPlaceholder)}" aria-label="${escapeHtml(searchAriaLabel)}">
        ${groupsHtml}
      </div>
    </aside>`;
}

// ============================================================================
// User Documentation Portal (/docs/index.html)
// ============================================================================

function buildInstallGuideMarkdown(manifest) {
  const tag = manifest.tag;
  const base = `${REPO_URL}/releases/download/${tag}`;
  return `# Installing Resonance (${tag})

Pre-built release binaries are available for **Linux (x86_64, aarch64, plus armv7 Bridge & Volumio 4 plugin)**, **macOS (Apple Silicon)**, and **Windows (x86_64)**.

Every Resonance setup runs a **server** that holds your music library, artwork cache, playlists, plugins, per-zone DSP settings, and audio endpoint configuration. For a single computer, **All-in-One Desktop** runs that server right inside the app and plays to both connected DACs and network streamers. If you want an always-on setup on a NAS, home server, or Raspberry Pi so playback continues when your laptop is closed and multiple clients share one library, run **Headless Server** and connect with **Remote Desktop Client** or \`resonance-cli\`.

| Deployment Mode | Archive Prefix | Included Binaries | Best For |
|---|---|---|---|
| **All-in-One Desktop** | \`resonance\` | \`resonance\` (embedded server), \`resonance-cli\` | Single computer playing to a connected DAC or streamers on your network |
| **Remote Desktop Client** | \`resonance-gui\` | \`resonance\` (GUI-only, local DAC + embedded RASP bridge) | Connecting to a remote \`resonance-server\` over your network |
| **Headless Server + CLI** | \`resonance-server\` | \`resonance-server\`, \`resonance-cli\`, \`config.example.toml\` | Always-on library, playlists, plugins, and zone hub on a NAS, server, or Pi |
| **Network DAC Bridge (RASP)** | \`resonance-bridge\` | \`resonance-bridge\` | Turning any Linux (\`x86_64\`/\`aarch64\`/\`armv7\`), macOS, or Windows host into a sub-millisecond RASP DAC endpoint |
| **Volumio 4 Plugin (RASP)** | \`volumio-resonance-bridge\` | Self-contained Volumio 4 plugin (\`.zip\`) | Direct ALSA output + sub-millisecond RASP multi-room sync on Volumio 4 (\`armhf\`/\`arm64\`/\`amd64\`) |
| **Collaborative Rooms** | \`resonance-rooms\` | \`resonance-rooms\` | Encrypted P2P shared playlists alongside \`resonance-server\` |

---

## Quick Install Script (Recommended)

The official installer downloads only published tagged releases from GitHub, verifies \`SHA256SUMS.txt\` before extracting, prints the target paths, and asks for confirmation before changing anything.

### Linux & macOS (Apple Silicon)
\`\`\`bash
# All-in-One Desktop (Linux: ~/.local/bin; macOS: ~/Applications/Resonance.app + ~/.local/bin symlinks)
curl -fsSL https://resonance-player.org/install.sh | sh

# Choose a specific mode: server, gui, bridge (also supports 32-bit armv7), or rooms
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode server
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode gui
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode bridge
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode rooms
\`\`\`

### Windows (PowerShell)
\`\`\`powershell
# All-in-One Desktop (default: verifies & launches Resonance Windows Setup)
irm https://resonance-player.org/install.ps1 | iex

# Choose a specific mode: server, gui, bridge, or rooms
$env:RESONANCE_MODE='server'; irm https://resonance-player.org/install.ps1 | iex
\`\`\`

---

## 1. Linux (x86_64, aarch64 & armv7) Release Binaries

Standard Linux tarballs work across Debian, Ubuntu, Fedora, openSUSE, Arch, and other distributions. Replace \`x86_64\` with \`aarch64\` for 64-bit Raspberry Pi or ARM64 hosts (32-bit \`armv7\` is also published for \`resonance-bridge\`).

### All-in-One Desktop
\`\`\`bash
curl -LO ${base}/resonance-${tag}-linux-x86_64.tar.gz
tar -xzf resonance-${tag}-linux-x86_64.tar.gz
./resonance --music-dir /path/to/music
\`\`\`

### Headless Server + CLI
\`\`\`bash
curl -LO ${base}/resonance-server-${tag}-linux-x86_64.tar.gz
tar -xzf resonance-server-${tag}-linux-x86_64.tar.gz
mkdir -p ~/.config/resonance
cp config.example.toml ~/.config/resonance/config.toml
./resonance-server --config ~/.config/resonance/config.toml
\`\`\`

To let remote desktop or CLI clients on your LAN connect to a headless server, set \`enable_lan_api = true\` (and optionally \`auth_token\`) under \`[server]\` in \`~/.config/resonance/config.toml\`.

### Remote Desktop Client (GUI-Only)
\`\`\`bash
curl -LO ${base}/resonance-gui-${tag}-linux-x86_64.tar.gz
tar -xzf resonance-gui-${tag}-linux-x86_64.tar.gz
./resonance --connect http://192.168.1.50:8765
\`\`\`

### Network DAC Bridge (RASP — Raspberry Pi \`aarch64\` / \`armv7\`)
\`\`\`bash
# 64-bit ARM (or replace aarch64 with armv7 for 32-bit Raspberry Pi OS / armhf)
curl -LO ${base}/resonance-bridge-${tag}-linux-aarch64.tar.gz
tar -xzf resonance-bridge-${tag}-linux-aarch64.tar.gz
./resonance-bridge --name "Living Room DAC" --port 8766 --rasp-port 8768
\`\`\`

### Volumio 4 Plugin (RASP)
SSH into your **Volumio 4** (Debian Bookworm) player and install the official plugin:
\`\`\`bash
mkdir -p /tmp/resonance-bridge-plugin && cd /tmp/resonance-bridge-plugin
curl -fsSL -o volumio-resonance-bridge.zip \\
  ${base}/volumio-resonance-bridge-${tag}.zip
unzip volumio-resonance-bridge.zip
volumio plugin install
\`\`\`

See the [Volumio 4 Plugin Guide](./packaging/volumio-resonance-bridge/README.md) for settings, ALSA handoff, and troubleshooting.

### Collaborative Rooms Companion
Run \`resonance-rooms\` on the same machine as your Resonance server — on your NAS/home server in headless mode (so rooms stay online 24/7 and show up as normal server-side playlists on every connected client), or on your desktop in All-in-One mode:

\`\`\`bash
curl -LO ${base}/resonance-rooms-${tag}-linux-x86_64.tar.gz
tar -xzf resonance-rooms-${tag}-linux-x86_64.tar.gz
./resonance-rooms serve --server http://127.0.0.1:8765 --name "Your Name"
\`\`\`

> **Linux Audio & NAS Notes**: Add your user to the \`audio\` group (\`sudo usermod -aG audio $USER\`) for direct ALSA \`hw:X,Y\` access. For SMB or NFS mounts from the GUI, install \`cifs-utils\` or \`nfs-utils\`.

### Arch Linux (\`PKGBUILD\` / \`makepkg -si\`)

If you prefer native pacman packages with \`systemd\` units on Arch Linux, Resonance includes five split \`PKGBUILD\`s under \`packaging/arch/\` (one per component):

\`\`\`bash
git clone https://github.com/MatejLach/resonance.git
cd resonance/packaging/arch/resonance   # or resonance-server / resonance-gui / resonance-bridge / resonance-rooms
makepkg -si
\`\`\`

See [Arch Linux Packages](./packaging/arch/README.md) for service setup and options.

---

## 2. macOS (Apple Silicon)

- **Desktop Modes (All-in-One & Remote Desktop Client)**: Download \`resonance-${tag}-macos-aarch64.dmg\` (or \`resonance-gui-${tag}-macos-aarch64.dmg\`) from [Downloads](../#downloads), open the disk image, and drag \`Resonance.app\` into **Applications**.
  - On first launch of an ad-hoc-signed build, clear macOS Gatekeeper quarantine with:
    \`\`\`bash
    xattr -cr /Applications/Resonance.app
    \`\`\`
  - In All-in-One mode, \`resonance-cli\` is bundled at \`/Applications/Resonance.app/Contents/MacOS/resonance-cli\`.
- **Headless Companions (Server, Bridge, Rooms)**: Download the \`.zip\` archive for your chosen mode, extract it, copy \`config.example.toml\` into macOS's Application Support config directory, and run:

\`\`\`bash
curl -LO ${base}/resonance-server-${tag}-macos-aarch64.zip
unzip resonance-server-${tag}-macos-aarch64.zip
xattr -d com.apple.quarantine ./resonance-server ./resonance-cli
mkdir -p "$HOME/Library/Application Support/resonance"
cp config.example.toml "$HOME/Library/Application Support/resonance/config.toml"
./resonance-server --config "$HOME/Library/Application Support/resonance/config.toml"
\`\`\`

- Uses CoreAudio Exclusive Hog Mode and Integer Mode automatically (see [Audio & Protocols](./docs/AUDIO_AND_PROTOCOLS.md)).
- Official macOS release binaries are built for Apple Silicon (\`aarch64\`) only; Intel Mac users can compile from source using the instructions in the [README](https://github.com/MatejLach/resonance#building-from-source).

---

## 3. Windows (x86_64)

- **Desktop Modes (All-in-One & Remote Desktop Client)**: Download and run \`resonance-${tag}-windows-x86_64-setup.exe\` (or \`resonance-gui-${tag}-windows-x86_64-setup.exe\`) from [Downloads](../#downloads). Both installers add a Start Menu shortcut, optional Desktop shortcut, and per-user (no admin required) or all-users installation; the All-in-One installer adds \`resonance.exe\` and \`resonance-cli.exe\` to \`PATH\` by default (and the GUI-only installer offers an optional \`PATH\` entry for \`resonance.exe\`).
- **Headless Companions (Server, Bridge, Rooms)**: Download the portable \`.zip\` archive from [Downloads](../#downloads), extract it (for example to \`%LOCALAPPDATA%\\Programs\\Resonance\\\`), copy \`config.example.toml\` on first run, and launch:

\`\`\`powershell
# Headless Server (copy config.example.toml first, or omit --config to run with defaults)
New-Item -ItemType Directory -Force "$env:APPDATA\\resonance" | Out-Null
Copy-Item .\\config.example.toml "$env:APPDATA\\resonance\\config.toml"
.\\resonance-server.exe --config "$env:APPDATA\\resonance\\config.toml"

# Network DAC Bridge (RASP)
.\\resonance-bridge.exe --name "Desktop DAC" --port 8766 --rasp-port 8768

# Collaborative Rooms companion
.\\resonance-rooms.exe serve --server http://127.0.0.1:8765 --name "Your Name"
\`\`\`

Make sure **Allow applications to take exclusive control of this device** is checked in your DAC's Windows Sound Properties for WASAPI Exclusive Mode.

---

## 4. Verifying Checksums

Every release publishes a \`SHA256SUMS.txt\` file:

\`\`\`bash
curl -LO ${base}/SHA256SUMS.txt
sha256sum --ignore-missing -c SHA256SUMS.txt
\`\`\`
`;
}

function buildUserDocsPage(manifest) {
  const configExample = readText("config.example.toml");
  const configMd = `# Server Configuration Reference (\`config.example.toml\`)

This reference documents \`ResonanceConfig\`, the TOML configuration file read by **\`resonance-server\`** (headless server) and the **embedded server** inside the All-in-One \`resonance\` desktop app.

- **Default user-scoped / All-in-One config paths** (or pass \`--config /path/to/config.toml\`):
  - **Linux**: \`~/.config/resonance/config.toml\`
  - **macOS**: \`~/Library/Application Support/resonance/config.toml\`
  - **Windows**: \`%APPDATA%\\resonance\\config.toml\`
- **Headless Linux \`systemd\` system service**: \`/etc/resonance/config.toml\` (runtime data under \`/var/lib/resonance/\`).
- **Other components**: The remote desktop client (\`resonance-gui\`), [\`resonance-bridge\`](./docs/BRIDGE.md), and [\`resonance-rooms\`](./docs/ROOMS.md) do **not** read \`config.toml\` — configure them via CLI flags, environment variables, or their systemd service overrides.

Every supported server option is listed below with its default value; omitted keys fall back to safe defaults.

\`\`\`toml
${configExample.trimEnd()}
\`\`\`
`;

  const docsTabs = [
    {
      group: "Getting Started",
      id: "installation",
      label: "Installation",
      keywords: "install download linux x64 aarch64 armv7 volumio macos windows arch pkgbuild makepkg checksum rasp",
      ...renderDocMarkdown(buildInstallGuideMarkdown(manifest), "docs", "", "installation"),
    },
    {
      group: "Getting Started",
      id: "architecture",
      label: "Architecture & Deployment",
      keywords: "architecture deployment all-in-one headless bridge rasp volumio rooms cli",
      ...renderDocMarkdown(readText("docs/ARCHITECTURE.md"), "docs", "docs", "architecture"),
    },
    {
      group: "Guides",
      id: "audio-protocols",
      label: "Audio & Protocols",
      keywords: "alsa coreaudio wasapi exclusive bit-perfect rasp sonos x-rincon slimproto upnp openhome mpd bridge groups volumio",
      ...renderDocMarkdown(readText("docs/AUDIO_AND_PROTOCOLS.md"), "docs", "docs", "audio-protocols"),
    },
    {
      group: "Guides",
      id: "sources-library",
      label: "Library, NAS & Discovery",
      keywords: "smb nfs nas subsonic plex jellyfin emby lrclib musicbrainz playlists discover",
      ...renderDocMarkdown(readText("docs/SOURCES_AND_LIBRARY.md"), "docs", "docs", "sources-library"),
    },
    {
      group: "Guides",
      id: "plugins",
      label: "Official Plugins",
      keywords: "plugins dsp eq convolution crossfeed upsampler volume sonos x-rincon chromecast airplay subsonic plex jellyfin emby wikipedia mastodon last.fm scrobbling",
      ...renderDocMarkdown(readText("plugins/README.md"), "docs", "plugins", "plugins"),
    },
    {
      group: "Guides",
      id: "bridge",
      label: "Network DAC Bridge (RASP)",
      keywords: "bridge rasp 8766 8768 clock rclk dac endpoint raspberry pi armv7 volumio mdns alsa coreaudio wasapi token systemd multi-room",
      ...renderDocMarkdown(readText("docs/BRIDGE.md"), "docs", "docs", "bridge"),
    },
    {
      group: "Guides",
      id: "volumio-plugin",
      label: "Volumio 4 Plugin",
      keywords: "volumio bookworm plugin rasp bridge armhf arm64 amd64 alsa volatile multi-room sync",
      ...renderDocMarkdown(
        readText("packaging/volumio-resonance-bridge/README.md"),
        "docs",
        "packaging/volumio-resonance-bridge",
        "volumio-plugin"
      ),
    },
    {
      group: "Guides",
      id: "rooms",
      label: "Collaborative Rooms",
      keywords: "rooms p2p iroh quic relay invite shared playlist companion systemd",
      ...renderDocMarkdown(readText("docs/ROOMS.md"), "docs", "docs", "rooms"),
    },
    {
      group: "Reference",
      id: "configuration",
      label: "Server Configuration",
      keywords: "server config toml resonance-server headless enable_lan_api auth_token bit_perfect_policy protocols metadata discover plugins",
      ...renderDocMarkdown(configMd, "docs", "", "configuration"),
    },
    {
      group: "Reference",
      id: "arch-linux",
      label: "Arch Linux Packages",
      keywords: "arch linux pkgbuild makepkg systemd user service pacman",
      ...renderDocMarkdown(readText("packaging/arch/README.md"), "docs", "packaging/arch", "arch-linux"),
    },
  ];

  const sidebarHtml = renderPortalSidebar(
    docsTabs,
    "Search documentation...",
    "User documentation navigation"
  );

  const panelsHtml = docsTabs
    .map(
      (t) => `<article class="doc-panel markdown-body" data-doc-panel="${escapeHtml(t.id)}">${t.html}</article>`
    )
    .join("\n");

  const body = `<div class="portal-shell">
    ${sidebarHtml}
    <main class="portal-main">
      <div class="portal-banner">
        <span><strong>User Documentation</strong> · Release <code>${escapeHtml(manifest.tag)}</code></span>
        <a href="../#downloads">Download ${escapeHtml(manifest.tag)} &rarr;</a>
      </div>
      ${panelsHtml}
    </main>
  </div>`;

  return renderPageShell({
    title: `User Documentation (${manifest.tag}) — Resonance`,
    description:
      "Installation steps, deployment modes, bit-perfect hardware audio setup, NAS mounts, plugins, network DAC bridges, collaborative rooms, and configuration for Resonance.",
    activeNav: "docs",
    assetPrefix: "../",
    manifest,
    bodyHtml: body,
  });
}

// ============================================================================
// OpenAPI 3.1 Explorer Renderer
// ============================================================================

function schemaAnchorSlug(name) {
  return `schema-${String(name || "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")}`;
}

function resolveComponentRef(spec, obj) {
  if (!obj || !obj.$ref) return obj;
  const parts = String(obj.$ref).replace(/^#\//, "").split("/");
  let cur = spec;
  for (const part of parts) {
    if (cur && typeof cur === "object" && part in cur) {
      cur = cur[part];
    } else {
      return obj;
    }
  }
  return cur || obj;
}

function collectReferencedSchemaNames(schema, out = new Set()) {
  if (!schema || typeof schema !== "object") return out;
  if (schema.$ref && String(schema.$ref).startsWith("#/components/schemas/")) {
    out.add(String(schema.$ref).split("/").pop());
  }
  if (schema.items) collectReferencedSchemaNames(schema.items, out);
  if (schema.additionalProperties && typeof schema.additionalProperties === "object") {
    collectReferencedSchemaNames(schema.additionalProperties, out);
  }
  for (const key of ["oneOf", "anyOf", "allOf"]) {
    if (Array.isArray(schema[key])) {
      schema[key].forEach((sub) => collectReferencedSchemaNames(sub, out));
    }
  }
  if (schema.properties && typeof schema.properties === "object") {
    Object.values(schema.properties).forEach((sub) => collectReferencedSchemaNames(sub, out));
  }
  return out;
}

function renderSchemaLink(name, tabId, schemaNames) {
  if (schemaNames.has(name)) {
    const slug = schemaAnchorSlug(name);
    const jump = `${tabId}/${slug}`;
    return `<a class="schema-ref-link" href="#${escapeHtml(jump)}" data-schema-jump="${escapeHtml(jump)}" title="View ${escapeHtml(name)} schema definition"><code>${escapeHtml(name)}</code></a>`;
  }
  return `<code>${escapeHtml(name)}</code>`;
}

function renderSchemaTypeHtml(schema, tabId, schemaNames) {
  if (!schema) return "<code>—</code>";
  if (schema.$ref) {
    const name = String(schema.$ref).split("/").pop();
    return renderSchemaLink(name, tabId, schemaNames);
  }
  if (schema.const !== undefined) {
    return `<code>${escapeHtml(JSON.stringify(schema.const))}</code>`;
  }
  if (Array.isArray(schema.oneOf) || Array.isArray(schema.anyOf)) {
    const variants = schema.oneOf || schema.anyOf;
    return variants
      .map((v) => renderSchemaTypeHtml(v, tabId, schemaNames))
      .join(` <span class="schema-sep">|</span> `);
  }
  if (Array.isArray(schema.allOf)) {
    return schema.allOf
      .map((v) => renderSchemaTypeHtml(v, tabId, schemaNames))
      .join(` <span class="schema-sep">&amp;</span> `);
  }
  const types = Array.isArray(schema.type) ? schema.type : schema.type ? [schema.type] : [];
  const isNullable = types.includes("null");
  const primaryType = types.find((t) => t !== "null") || (schema.properties ? "object" : null);

  let baseHtml;
  if (primaryType === "array" && schema.items) {
    baseHtml = `${renderSchemaTypeHtml(schema.items, tabId, schemaNames)}<span class="schema-array-suffix">[]</span>`;
  } else if (
    primaryType === "object" &&
    schema.additionalProperties &&
    typeof schema.additionalProperties === "object" &&
    !schema.properties
  ) {
    baseHtml = `<code>map&lt;string, </code>${renderSchemaTypeHtml(schema.additionalProperties, tabId, schemaNames)}<code>&gt;</code>`;
  } else if (primaryType) {
    const fmt = schema.format ? ` (${schema.format})` : "";
    baseHtml = `<code>${escapeHtml(primaryType + fmt)}</code>`;
  } else {
    baseHtml = `<code>object</code>`;
  }

  return isNullable ? `${baseHtml} <span class="schema-sep">|</span> <code>null</code>` : baseHtml;
}

function renderPropertyDetails(prop) {
  const parts = [];
  if (prop.description) {
    parts.push(renderInline(prop.description, "developers"));
  }
  const meta = [];
  if (prop.default !== undefined) meta.push(`default: <code>${escapeHtml(JSON.stringify(prop.default))}</code>`);
  if (prop.minimum !== undefined) meta.push(`min: <code>${escapeHtml(String(prop.minimum))}</code>`);
  if (prop.maximum !== undefined) meta.push(`max: <code>${escapeHtml(String(prop.maximum))}</code>`);
  if (prop.minLength !== undefined) meta.push(`minLength: <code>${escapeHtml(String(prop.minLength))}</code>`);
  if (prop.maxLength !== undefined) meta.push(`maxLength: <code>${escapeHtml(String(prop.maxLength))}</code>`);
  if (Array.isArray(prop.enum)) {
    meta.push(
      `enum: ${prop.enum.map((v) => `<code>${escapeHtml(JSON.stringify(v))}</code>`).join(", ")}`
    );
  }
  if (prop.example !== undefined) {
    meta.push(`example: <code>${escapeHtml(JSON.stringify(prop.example))}</code>`);
  }
  if (meta.length) {
    parts.push(`<span class="schema-prop-constraints">${meta.join(" · ")}</span>`);
  }
  return parts.join(" ") || `<span class="schema-muted">—</span>`;
}

function renderPropertiesTable(properties, requiredList, tabId, schemaNames) {
  const reqSet = new Set(requiredList || []);
  const rows = Object.entries(properties)
    .map(([propName, propSchema]) => {
      const reqBadge = reqSet.has(propName)
        ? ` <span class="schema-req-badge">required</span>`
        : "";
      return `<tr>
        <td><code>${escapeHtml(propName)}</code>${reqBadge}</td>
        <td>${renderSchemaTypeHtml(propSchema, tabId, schemaNames)}</td>
        <td>${renderPropertyDetails(propSchema)}</td>
      </tr>`;
    })
    .join("\n");

  return `<div class="table-scroll schema-table-wrap">
    <table class="schema-prop-table">
      <thead>
        <tr><th>Field</th><th>Type</th><th>Details</th></tr>
      </thead>
      <tbody>${rows}</tbody>
    </table>
  </div>`;
}

function renderSchemaDefinitionBody(schema, tabId, schemaNames) {
  const chunks = [];
  if (schema.description) {
    chunks.push(`<p class="schema-desc">${renderInline(schema.description, "developers")}</p>`);
  }

  if (Array.isArray(schema.enum)) {
    const chips = schema.enum
      .map((val) => `<code class="schema-enum-chip">${escapeHtml(String(val))}</code>`)
      .join(" ");
    chunks.push(
      `<div class="schema-enum-row"><span class="endpoint-meta-label">Allowed Values</span><div class="schema-enum-list">${chips}</div></div>`
    );
  }

  if (schema.properties && Object.keys(schema.properties).length > 0) {
    chunks.push(renderPropertiesTable(schema.properties, schema.required, tabId, schemaNames));
  } else if (Array.isArray(schema.oneOf) || Array.isArray(schema.anyOf)) {
    const variants = schema.oneOf || schema.anyOf;
    const variantsHtml = variants
      .map((variant, idx) => {
        if (variant.$ref) {
          return `<div class="schema-variant-card"><div class="schema-variant-title">Variant ${idx + 1}: ${renderSchemaTypeHtml(variant, tabId, schemaNames)}</div></div>`;
        }
        const constField = variant.properties
          ? Object.entries(variant.properties).find(([, p]) => p && p.const !== undefined)
          : null;
        const label = constField
          ? `${constField[0]} = ${JSON.stringify(constField[1].const)}`
          : variant.title || `Variant ${idx + 1}`;
        const inner =
          variant.properties && Object.keys(variant.properties).length > 0
            ? renderPropertiesTable(variant.properties, variant.required, tabId, schemaNames)
            : `<div>${renderSchemaTypeHtml(variant, tabId, schemaNames)}</div>`;
        return `<div class="schema-variant-card">
          <div class="schema-variant-title"><code>${escapeHtml(label)}</code></div>
          ${variant.description ? `<p class="schema-desc">${renderInline(variant.description, "developers")}</p>` : ""}
          ${inner}
        </div>`;
      })
      .join("\n");
    chunks.push(`<div class="schema-variants">${variantsHtml}</div>`);
  } else if (!Array.isArray(schema.enum)) {
    chunks.push(
      `<div class="schema-primitive-type">Type: ${renderSchemaTypeHtml(schema, tabId, schemaNames)}</div>`
    );
  }

  return chunks.join("\n");
}

function describeSchemaSummary(schema) {
  if (Array.isArray(schema.enum)) {
    return `enum · ${schema.enum.length} values`;
  }
  if (Array.isArray(schema.oneOf)) {
    return `oneOf · ${schema.oneOf.length} variants`;
  }
  if (Array.isArray(schema.anyOf)) {
    return `anyOf · ${schema.anyOf.length} variants`;
  }
  if (schema.properties) {
    const count = Object.keys(schema.properties).length;
    return `object · ${count} ${count === 1 ? "field" : "fields"}`;
  }
  return Array.isArray(schema.type) ? schema.type.join(" | ") : schema.type || "object";
}

function buildOpenApiExplorer(spec, { id, tabId, title, yamlHref, jsonHref }) {
  const paths = spec.paths || {};
  const schemasObj = spec.components?.schemas || {};
  const schemaEntries = Object.entries(schemasObj).sort(([a], [b]) => a.localeCompare(b));
  const schemaNames = new Set(schemaEntries.map(([name]) => name));
  const byTag = new Map();
  const orderedTags = (spec.tags || []).map((t) => t.name);
  let totalOps = 0;

  for (const [routePath, methodsObj] of Object.entries(paths)) {
    for (const method of ["get", "post", "put", "patch", "delete"]) {
      const op = methodsObj[method];
      if (!op) continue;
      totalOps += 1;
      const tag = (op.tags && op.tags[0]) || "Endpoints";
      if (!byTag.has(tag)) byTag.set(tag, []);
      byTag.get(tag).push({ method: method.toUpperCase(), path: routePath, op });
    }
  }

  const tagList = [
    ...orderedTags.filter((t) => byTag.has(t)),
    ...[...byTag.keys()].filter((t) => !orderedTags.includes(t)),
  ];

  const usedSlugs = new Set();
  const headings = [];

  const pillsHtml = [
    `<button type="button" class="tag-pill active" data-openapi-tag="all">All (${totalOps})</button>`,
    ...tagList.map(
      (t) =>
        `<button type="button" class="tag-pill" data-openapi-tag="${escapeHtml(t)}">${escapeHtml(t)} (${byTag.get(t).length})</button>`
    ),
    ...(schemaEntries.length
      ? [
          `<button type="button" class="tag-pill tag-pill-schemas" data-openapi-tag="Schemas">Schemas (${schemaEntries.length})</button>`,
        ]
      : []),
  ].join("\n");

  const groupsHtml = tagList
    .map((tag) => {
      const ops = byTag.get(tag);
      const slug = makeHeadingSlug(tag, usedSlugs);
      const domId = `${tabId}--${slug}`;
      const hashHref = `#${tabId}/${slug}`;
      headings.push({ level: 2, slug, label: tag });

      const itemsHtml = ops
        .map(({ method, path: routePath, op }) => {
          const summary = op.summary || "";
          const desc = op.description || "";
          const params = (op.parameters || []).map((p) => resolveComponentRef(spec, p));
          const reqContent = op.requestBody?.content?.["application/json"]?.schema;
          const referencedSchemas = new Set();
          if (reqContent) collectReferencedSchemaNames(reqContent, referencedSchemas);

          const responses = Object.entries(op.responses || {}).map(([code, rawResp]) => {
            const r = resolveComponentRef(spec, rawResp);
            const schema = r.content?.["application/json"]?.schema;
            if (schema) collectReferencedSchemaNames(schema, referencedSchemas);
            const schemaLabel = schema
              ? ` · ${renderSchemaTypeHtml(schema, tabId, schemaNames)}`
              : "";
            const rDesc = r.description
              ? ` — ${renderInline(r.description, "developers")}`
              : rawResp.$ref
                ? ` — ${escapeHtml(rawResp.$ref.split("/").pop())}`
                : "";
            return `<div class="endpoint-meta-row"><code>${escapeHtml(code)}</code>${rDesc}${schemaLabel}</div>`;
          });

          const searchHay = `${method} ${routePath} ${summary} ${tag} ${op.operationId || ""} ${[...referencedSchemas].join(" ")}`;

          return `<details class="endpoint-item" data-endpoint-item data-search="${escapeHtml(searchHay)}">
            <summary class="endpoint-summary">
              <span class="http-method method-${method.toLowerCase()}">${escapeHtml(method)}</span>
              <span class="endpoint-path">${escapeHtml(routePath)}</span>
              <span class="endpoint-desc-inline">${renderInline(summary, "developers")}</span>
            </summary>
            <div class="endpoint-body">
              ${desc ? `<p style="margin:0 0 10px;">${renderInline(desc, "developers")}</p>` : ""}
              <div class="endpoint-meta-grid">
                ${
                  params.length
                    ? `<div class="endpoint-meta-box"><div class="endpoint-meta-label">Parameters</div>${params
                        .map((p) => {
                          const name = p.name || "param";
                          const loc = p.in ? ` (${p.in})` : "";
                          const pType = p.schema
                            ? ` · ${renderSchemaTypeHtml(p.schema, tabId, schemaNames)}`
                            : "";
                          return `<div class="endpoint-meta-row"><code>${escapeHtml(name)}</code>${escapeHtml(loc)}${pType}</div>`;
                        })
                        .join("")}</div>`
                    : ""
                }
                ${
                  reqContent
                    ? `<div class="endpoint-meta-box"><div class="endpoint-meta-label">Request JSON</div><div class="endpoint-meta-row">${renderSchemaTypeHtml(reqContent, tabId, schemaNames)}</div></div>`
                    : ""
                }
                <div class="endpoint-meta-box">
                  <div class="endpoint-meta-label">Responses</div>
                  ${responses.join("")}
                </div>
              </div>
            </div>
          </details>`;
        })
        .join("\n");

      return `<section class="endpoint-group" data-endpoint-group="${escapeHtml(tag)}">
        <h3 id="${escapeHtml(domId)}" class="endpoint-group-title doc-heading" data-section-slug="${escapeHtml(slug)}"><span class="doc-heading-text">${escapeHtml(tag)}</span><a class="heading-anchor" href="${escapeHtml(hashHref)}" data-anchor-copy="${escapeHtml(hashHref)}" title="Copy link to section" aria-label="Copy link to ${escapeHtml(tag)}">#</a></h3>
        ${itemsHtml}
      </section>`;
    })
    .join("\n");

  let schemasSectionHtml = "";
  if (schemaEntries.length > 0) {
    const schemasSlug = makeHeadingSlug("Schemas", usedSlugs);
    const schemasDomId = `${tabId}--${schemasSlug}`;
    const schemasHashHref = `#${tabId}/${schemasSlug}`;
    headings.push({ level: 2, slug: schemasSlug, label: "Schemas" });

    const schemaCardsHtml = schemaEntries
      .map(([schemaName, schemaDef]) => {
        const sSlug = schemaAnchorSlug(schemaName);
        const sDomId = `${tabId}--${sSlug}`;
        const sHashHref = `#${tabId}/${sSlug}`;
        const propNames = schemaDef.properties ? Object.keys(schemaDef.properties).join(" ") : "";
        const searchHay = `${schemaName} ${propNames} ${schemaDef.description || ""} schema`;
        return `<details class="schema-card" id="${escapeHtml(sDomId)}" data-endpoint-item data-schema-card data-section-slug="${escapeHtml(sSlug)}" data-search="${escapeHtml(searchHay)}">
          <summary class="schema-card-summary">
            <span class="schema-card-name">${escapeHtml(schemaName)}</span>
            <span class="schema-card-kind">${escapeHtml(describeSchemaSummary(schemaDef))}</span>
            <a class="heading-anchor schema-card-anchor" href="${escapeHtml(sHashHref)}" data-anchor-copy="${escapeHtml(sHashHref)}" title="Copy link to ${escapeHtml(schemaName)}" aria-label="Copy link to ${escapeHtml(schemaName)}">#</a>
          </summary>
          <div class="schema-card-body">
            ${renderSchemaDefinitionBody(schemaDef, tabId, schemaNames)}
          </div>
        </details>`;
      })
      .join("\n");

    schemasSectionHtml = `<section class="endpoint-group schemas-group" data-endpoint-group="Schemas">
      <h3 id="${escapeHtml(schemasDomId)}" class="endpoint-group-title doc-heading" data-section-slug="${escapeHtml(schemasSlug)}"><span class="doc-heading-text">Schemas</span><a class="heading-anchor" href="${escapeHtml(schemasHashHref)}" data-anchor-copy="${escapeHtml(schemasHashHref)}" title="Copy link to section" aria-label="Copy link to Schemas">#</a></h3>
      ${schemaCardsHtml}
    </section>`;
  }

  const schemaCount = schemaEntries.length;

  const html = `<div data-openapi-explorer id="${escapeHtml(id)}">
    <h1>${escapeHtml(title)}</h1>
    <p>
      Generated from the OpenAPI <code>${escapeHtml(spec.openapi)}</code> specification
      (API <code>v${escapeHtml(spec.info?.version || "1.0.0")}</code> · ${totalOps} operations · ${schemaCount} schemas).
      Click any schema type name in a request or response to jump directly to its definition.
    </p>
    <div class="openapi-toolbar">
      <input type="search" class="openapi-search" data-openapi-search placeholder="Filter endpoints or schemas..." aria-label="Filter API endpoints and schemas">
      <div class="openapi-toolbar-actions">
        <a href="${escapeHtml(yamlHref)}" class="btn btn-secondary btn-sm" download>Download YAML</a>
        <a href="${escapeHtml(jsonHref)}" class="btn btn-ghost btn-sm" download>Download JSON</a>
      </div>
    </div>
    <div class="openapi-tag-pills">${pillsHtml}</div>
    ${groupsHtml}
    ${schemasSectionHtml}
  </div>`;

  return { html, headings };
}

// ============================================================================
// Developer Documentation Portal (/developers/index.html)
// ============================================================================

function buildDeveloperPortalPage(manifest) {
  const coreSpec = readJson("docs/api/openapi.json");
  const bridgeSpec = readJson("docs/api/bridge-openapi.json");

  const devTabs = [
    {
      group: "Guides",
      id: "client-guide",
      label: "Client Development Guide",
      keywords: "third-party client mobile web desktop sdk openapi lifecycle 422 volume signal path",
      wide: false,
      ...renderDocMarkdown(readText("docs/api/CLIENT_DEVELOPER_GUIDE.md"), "developers", "docs/api", "client-guide"),
    },
    {
      group: "Guides",
      id: "plugins",
      label: "Plugin Development Guide",
      keywords: "plugin wasm abi v1 rust sdk tinygo go c zig assemblyscript wat dsp source renderer sandbox non-rust",
      wide: false,
      ...renderDocMarkdown(readText("docs/PLUGINS.md"), "developers", "docs", "plugins"),
    },
    {
      group: "API Reference",
      id: "core-api",
      label: "Core API Explorer",
      keywords: "openapi rest endpoints zones albums tracks playlists discover plugins shares health",
      wide: true,
      ...buildOpenApiExplorer(coreSpec, {
        id: "explorer-core",
        tabId: "core-api",
        title: "Resonance Core API v1",
        yamlHref: "../api/openapi.yaml",
        jsonHref: "../api/openapi.json",
      }),
    },
    {
      group: "API Reference",
      id: "bridge-api",
      label: "Bridge API Explorer",
      keywords: "bridge rasp openapi dac endpoint mdns clock rclk 8766 8768 info devices state stop",
      wide: true,
      ...buildOpenApiExplorer(bridgeSpec, {
        id: "explorer-bridge",
        tabId: "bridge-api",
        title: "Resonance Bridge API v1",
        yamlHref: "../api/bridge-openapi.yaml",
        jsonHref: "../api/bridge-openapi.json",
      }),
    },
    {
      group: "API Reference",
      id: "rest-api",
      label: "REST & Streaming Reference",
      keywords: "rest streaming wav range dsp auth bearer cors errors endpoints",
      wide: false,
      ...renderDocMarkdown(readText("docs/api/REST_API.md"), "developers", "docs/api", "rest-api"),
    },
    {
      group: "API Reference",
      id: "websocket-events",
      label: "WebSocket Events",
      keywords: "websocket ws events serverevent zone_state_changed track_position_changed signal_path",
      wide: false,
      ...renderDocMarkdown(readText("docs/api/WEBSOCKET_EVENTS.md"), "developers", "docs/api", "websocket-events"),
    },
    {
      group: "API Reference",
      id: "rasp-protocol",
      label: "RASP v1 Wire Protocol",
      keywords: "rasp binary wire protocol udp tcp rclk 8766 8768 authhello streamsetup streamready audiochunk startat clockanchor telemetry control blake3 pcm micro-asrc",
      wide: false,
      ...renderDocMarkdown(readText("docs/api/RASP_PROTOCOL.md"), "developers", "docs/api", "rasp-protocol"),
    },
  ];

  const sidebarHtml = renderPortalSidebar(
    devTabs,
    "Search documentation...",
    "Developer documentation navigation"
  );

  const panelsHtml = devTabs
    .map(
      (t) =>
        `<article class="doc-panel markdown-body${t.wide ? " wide" : ""}" data-doc-panel="${escapeHtml(t.id)}">${t.html}</article>`
    )
    .join("\n");

  const body = `<div class="portal-shell">
    ${sidebarHtml}
    <main class="portal-main">
      <div class="portal-banner">
        <span><strong>Developer Documentation</strong> · API <code>v${escapeHtml(coreSpec.info?.version || "1.0.0")}</code> · Plugin ABI <code>v1</code> · Release <code>${escapeHtml(manifest.tag)}</code></span>
        <div style="display:flex;gap:12px;">
          <a href="../api/openapi.yaml" download>openapi.yaml</a>
          <a href="../api/bridge-openapi.yaml" download>bridge-openapi.yaml</a>
        </div>
      </div>
      ${panelsHtml}
    </main>
  </div>`;

  return renderPageShell({
    title: `Developer Documentation (API v1 · ${manifest.tag}) — Resonance`,
    description:
      "Build third-party Resonance clients, Bridge endpoints, and sandboxed WebAssembly plugins using OpenAPI 3.1 specs, WebSocket events, and Plugin ABI v1.",
    activeNav: "developers",
    assetPrefix: "../",
    manifest,
    bodyHtml: body,
  });
}

// ============================================================================
// Build Orchestration
// ============================================================================

function main() {
  const manifest = loadReleaseManifest();

  fs.rmSync(OUT_DIR, { recursive: true, force: true });
  fs.mkdirSync(path.join(OUT_DIR, "assets"), { recursive: true });
  fs.mkdirSync(path.join(OUT_DIR, "api"), { recursive: true });
  fs.mkdirSync(path.join(OUT_DIR, "docs"), { recursive: true });
  fs.mkdirSync(path.join(OUT_DIR, "developers"), { recursive: true });

  // Copy static site styles, JS, branding SVGs, installer scripts, and OpenAPI specs
  fs.copyFileSync(path.join(ROOT, "site", "styles.css"), path.join(OUT_DIR, "styles.css"));
  fs.copyFileSync(path.join(ROOT, "site", "app.js"), path.join(OUT_DIR, "app.js"));
  fs.copyFileSync(path.join(ROOT, "scripts", "install.sh"), path.join(OUT_DIR, "install.sh"));
  fs.copyFileSync(path.join(ROOT, "scripts", "install.ps1"), path.join(OUT_DIR, "install.ps1"));
  fs.copyFileSync(
    path.join(ROOT, "assets", "readme", "resonance-wordmark-dark.svg"),
    path.join(OUT_DIR, "assets", "resonance-wordmark-dark.svg")
  );
  fs.copyFileSync(
    path.join(ROOT, "assets", "icons", "resonance-app-icon.svg"),
    path.join(OUT_DIR, "assets", "resonance-app-icon.svg")
  );
  fs.copyFileSync(
    path.join(ROOT, "assets", "icons", "resonance-icon-dark.svg"),
    path.join(OUT_DIR, "assets", "resonance-icon-dark.svg")
  );
  const heroListenerAsset = path.join(ROOT, "site", "assets", "hero-listener-right.webp");
  if (fs.existsSync(heroListenerAsset)) {
    fs.copyFileSync(heroListenerAsset, path.join(OUT_DIR, "assets", "hero-listener-right.webp"));
  }

  for (const specFile of [
    "openapi.yaml",
    "openapi.json",
    "bridge-openapi.yaml",
    "bridge-openapi.json",
  ]) {
    fs.copyFileSync(
      path.join(ROOT, "docs", "api", specFile),
      path.join(OUT_DIR, "api", specFile)
    );
  }

  // Write machine-readable release manifest & .nojekyll for GitHub Pages
  fs.writeFileSync(
    path.join(OUT_DIR, "release-manifest.json"),
    JSON.stringify(manifest, null, 2) + "\n"
  );
  fs.writeFileSync(path.join(OUT_DIR, ".nojekyll"), "");

  // Optional CNAME if configured via env or site/CNAME
  const customDomain = (process.env.PAGES_CUSTOM_DOMAIN || "").trim();
  const cnameFile = path.join(ROOT, "site", "CNAME");
  if (customDomain) {
    fs.writeFileSync(path.join(OUT_DIR, "CNAME"), `${customDomain}\n`);
  } else if (fs.existsSync(cnameFile)) {
    fs.copyFileSync(cnameFile, path.join(OUT_DIR, "CNAME"));
  }

  // Generate pages
  fs.writeFileSync(path.join(OUT_DIR, "index.html"), buildHomePage(manifest, OUT_DIR));
  fs.writeFileSync(path.join(OUT_DIR, "docs", "index.html"), buildUserDocsPage(manifest));
  fs.writeFileSync(
    path.join(OUT_DIR, "developers", "index.html"),
    buildDeveloperPortalPage(manifest)
  );

  console.log(
    `Built Resonance static site -> ${path.relative(ROOT, OUT_DIR)} (tag=${manifest.tag}, live_release=${manifest.is_live_release})`
  );
}

main();
