# Wikipedia (`org.resonance.metadata.wikipedia`)

Official standalone `metadata_provider` plugin for **Resonance**.

Fetches artist and album photo galleries and encyclopedia summaries from **Wikipedia** and **Wikimedia Commons** for the **Now Playing → About** screen.

## Features

- **Photo Galleries**: Pulls lead portraits and article photos from Wikipedia / Wikimedia Commons with captions, photographer credits, and Creative Commons license attribution.
- **Music-Aware Disambiguation**: Prioritizes band, musician, and album articles over homonyms (cities, films, people) and skips disambiguation pages.
- **Smart Icon & Junk Filtering**: Filters out SVGs, flags, Wikipedia UI icons, logos, signatures, and low-resolution badges before requesting image metadata.
- **Polite Rate-Limit Handling**: Identifies itself with a Wikimedia-compliant `User-Agent`, batches image metadata queries into a single MediaWiki request, and honors `HTTP 429` / `503` `Retry-After` cooldowns cleanly without poisoning caches.
- **Strict Security Isolation**:
  - `allow_lan = false` — cannot access your local network.
  - Only allowed to contact `*.wikipedia.org`, `upload.wikimedia.org`, and `commons.wikimedia.org`.
  - All fetched images are decoded, stripped of EXIF/embedded metadata, re-encoded, and stored in Resonance's isolated plugin media cache separate from your core library database.

## Building from Source

```bash
./scripts/build-wasm-plugins.sh
resonance-cli plugin pack plugins/wikipedia dist/wikipedia.rplugin
```
