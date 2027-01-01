# Mastodon Music Discovery (`org.resonance.discover.mastodon`)

Official standalone `discover_provider` plugin for Resonance. Reads public (or token-authenticated) hashtag timelines such as `#NowPlaying` and `#MusicDiscovery` from any Mastodon or compatible Fediverse instance and turns music posts into a recommendation shelf on the Discover screen.

When an artist, album, or track mentioned on Mastodon already exists in your Resonance library, the server matches it automatically so you can jump straight to it.

## Configuration

- **Mastodon Instance URL** (`server_url`): Any public HTTPS Mastodon instance (default `https://mastodon.social`). Resonance dynamically allowlists the configured public hostname while continuing to block private/LAN addresses and cloud metadata endpoints.
- **Hashtags** (`hashtags`): Comma-separated list of hashtags without `#` (default `NowPlaying,MusicDiscovery`, up to 4 tags).
- **Access Token** (`access_token`): Optional. Leave blank for instances that expose public hashtag timelines, or paste a read-only personal token for closed instances.
- **Max Recommendations** (`max_items`): Number of parsed recommendations to surface per refresh (4–24, default 12).
