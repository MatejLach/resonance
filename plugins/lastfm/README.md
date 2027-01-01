# Last.fm Scrobbler (`org.resonance.observer.lastfm`)

Official standalone `playback_observer` plugin for Resonance. Sends Now Playing updates, scrobbles completed plays with an offline retry queue, and optionally syncs loved tracks to Last.fm using API 2.0.

Because `playback_observer` plugins execute asynchronously outside the audio path (`affects_bit_perfect = false`), enabling this plugin never alters bit-perfect playback.

## Setup

1. Create a Last.fm API account at <https://www.last.fm/api/account/create> to get an **API Key** and **Shared Secret**.
2. In Resonance's Plugins view, open **Last.fm Scrobbler**, paste both values, and save settings.
3. Click **Get Authorization Link**, open the returned URL in your browser, and approve access.
4. Return to Resonance and click **Complete Authorization** to store your session key automatically.
5. Click **Verify Connection** to confirm your account is connected.

## Scrobble Rules

Follows Last.fm's scrobbling specification:

- Tracks shorter than 30 seconds are skipped.
- Tracks skipped early are ignored.
- A play is scrobbled once you have listened to at least the configured threshold (default 50%) or 4 minutes, whichever comes first.
- If Last.fm is unreachable or temporarily rate-limiting, up to 50 pending scrobbles are queued in plugin KV storage and flushed automatically on the next play event.
