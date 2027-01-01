# Resonance Website (`resonance-player.org`)

Static site built directly from the repository's Markdown documentation, OpenAPI 3.1 specifications, branding SVGs, and tagged GitHub Release build artifacts.

## Local Preview

```bash
node scripts/build-site.mjs
python3 -m http.server 8080 --directory dist/site
```

Open `http://127.0.0.1:8080` to preview the homepage, User Documentation (`/docs/`), and Developer Documentation (`/developers/`).

## Adding Real App Screenshots

Drop PNG, WebP, or JPEG captures matching the filenames in [`screenshots/screenshots.json`](./screenshots/screenshots.json) into `site/screenshots/`:

- `site/screenshots/now-playing.webp`
- `site/screenshots/lyrics.webp`
- `site/screenshots/library.webp`
- `site/screenshots/devices.webp`
- `site/screenshots/dsp-plugins.webp`
- `site/screenshots/theme-studio.webp`

Re-running `node scripts/build-site.mjs` (or pushing to GitHub) automatically embeds any present screenshots into the homepage gallery with click-to-zoom lightbox support.
