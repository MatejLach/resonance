//! Catalog & on-demand `.rplugin` packager for official standalone Resonance plugins.
//!
//! All official standalone plugin sources (`manifest.toml`, `plugin.wat`, `README.md`) live
//! outside the core application crates in the top-level `plugins/` directory of the repository,
//! using the exact same public WebAssembly ABI available to third-party developers.

use resonance_core::{ResonanceError, Result};

use crate::package::build_rplugin_bytes;

/// Catalog descriptor for an official standalone `.rplugin` package under `plugins/<dir>/`.
#[derive(Debug, Clone)]
pub struct ReferencePluginSpec {
    pub id: &'static str,
    pub dir: &'static str,
    pub filename: &'static str,
    pub name: &'static str,
    pub summary: &'static str,
}

/// Official standalone plugins located in the top-level `plugins/` directory.
pub const REFERENCE_PLUGIN_CATALOG: &[ReferencePluginSpec] = &[
    ReferencePluginSpec {
        id: "org.resonance.source.subsonic",
        dir: "subsonic",
        filename: "subsonic.rplugin",
        name: "Subsonic / OpenSubsonic",
        summary: "Lossless raw streaming from Navidrome, Gonic, and other Subsonic-compatible servers.",
    },
    ReferencePluginSpec {
        id: "org.resonance.source.jellyfin",
        dir: "jellyfin",
        filename: "jellyfin.rplugin",
        name: "Jellyfin",
        summary: "Lossless streaming from Jellyfin via password or Quick Connect.",
    },
    ReferencePluginSpec {
        id: "org.resonance.source.emby",
        dir: "emby",
        filename: "emby.rplugin",
        name: "Emby",
        summary: "Lossless streaming from Emby Server using your Emby account.",
    },
    ReferencePluginSpec {
        id: "org.resonance.source.plex",
        dir: "plex",
        filename: "plex.rplugin",
        name: "Plex Media Server",
        summary: "Lossless streaming from Plex Media Server via plex.tv PIN sign-in.",
    },
    ReferencePluginSpec {
        id: "org.resonance.renderer.sonos",
        dir: "sonos",
        filename: "sonos.rplugin",
        name: "Sonos",
        summary: "Lossless FLAC, ALAC, WAV, and AIFF playback to Sonos speakers (S2 up to 24/48, S1 up to 16/48).",
    },
    ReferencePluginSpec {
        id: "org.resonance.renderer.chromecast",
        dir: "chromecast",
        filename: "chromecast.rplugin",
        name: "Google Cast / Chromecast",
        summary: "Lossless FLAC and WAV streaming up to 24-bit/96 kHz for Chromecast and Cast receivers.",
    },
    ReferencePluginSpec {
        id: "org.resonance.renderer.airplay",
        dir: "airplay",
        filename: "airplay.rplugin",
        name: "AirPlay",
        summary: "Lossless 16-bit/44.1 kHz ALAC over AirPlay 1 (RAOP) with optional hi-res downsampling to CD quality.",
    },
    ReferencePluginSpec {
        id: "org.resonance.metadata.wikipedia",
        dir: "wikipedia",
        filename: "wikipedia.rplugin",
        name: "Wikipedia",
        summary: "Artist and album photo galleries and encyclopedia summaries from Wikipedia and Wikimedia Commons.",
    },
    ReferencePluginSpec {
        id: "org.resonance.discover.mastodon",
        dir: "mastodon-discover",
        filename: "mastodon-discover.rplugin",
        name: "Mastodon Music Discovery",
        summary: "Surfaces #NowPlaying and #MusicDiscovery recommendations from any Mastodon instance on Discover.",
    },
    ReferencePluginSpec {
        id: "org.resonance.observer.lastfm",
        dir: "lastfm",
        filename: "lastfm.rplugin",
        name: "Last.fm Scrobbler",
        summary: "Scrobbles completed plays, updates Now Playing, and syncs loved tracks to Last.fm with offline retry.",
    },
    ReferencePluginSpec {
        id: "org.resonance.dsp.software-volume",
        dir: "software-volume",
        filename: "software-volume.rplugin",
        name: "Software Volume & Balance",
        summary: "64-bit software volume control (0-100%), mute, and left/right balance.",
    },
    ReferencePluginSpec {
        id: "org.resonance.dsp.headphone-crossfeed",
        dir: "headphone-crossfeed",
        filename: "headphone-crossfeed.rplugin",
        name: "Headphone Crossfeed (BS2B)",
        summary: "Simulates stereo speaker presentation on headphones via BS2B crossfeed.",
    },
    ReferencePluginSpec {
        id: "org.resonance.dsp.tone-eq",
        dir: "tone-eq",
        filename: "tone-eq.rplugin",
        name: "2-Band Tone EQ",
        summary: "64-bit bass and treble shelving with headroom preamp.",
    },
    ReferencePluginSpec {
        id: "org.resonance.dsp.upsampler",
        dir: "upsampler",
        filename: "upsampler.rplugin",
        name: "2x Linear-Phase Upsampler",
        summary: "64-bit linear-phase 2x integer sample-rate upsampler.",
    },
    ReferencePluginSpec {
        id: "org.resonance.dsp.convolution",
        dir: "convolution",
        filename: "convolution.rplugin",
        name: "FIR Convolution",
        summary: "64-bit overlap-add FIR convolution for .wav room and headphone impulse responses.",
    },
    ReferencePluginSpec {
        id: "org.resonance.dsp.parametric-eq",
        dir: "parametric-eq",
        filename: "parametric-eq.rplugin",
        name: "10-Band Parametric EQ",
        summary: "64-bit 10-band parametric EQ with interactive response curve, headroom preamp, and AutoEQ/REW import.",
    },
];

fn pack_embedded_plugin(
    slug: &str,
    manifest_toml: &str,
    wat_src: &str,
    readme_md: &str,
) -> Result<Vec<u8>> {
    let wasm = wat::parse_str(wat_src).map_err(|e| {
        ResonanceError::Plugin(format!("failed assembling plugins/{slug}/plugin.wat: {e}"))
    })?;
    build_rplugin_bytes(manifest_toml, &wasm, &[("README.md", readme_md.as_bytes())])
}

fn pack_embedded_wasm_plugin(
    manifest_toml: &str,
    wasm_bytes: &[u8],
    readme_md: &str,
) -> Result<Vec<u8>> {
    build_rplugin_bytes(
        manifest_toml,
        wasm_bytes,
        &[("README.md", readme_md.as_bytes())],
    )
}

/// Build one of the official standalone `.rplugin` archives by ID.
pub fn build_reference_rplugin_by_id(id: &str) -> Result<Option<(&'static str, Vec<u8>)>> {
    match id {
        "org.resonance.source.subsonic" => Ok(Some(("subsonic.rplugin", subsonic_rplugin()?))),
        "org.resonance.source.jellyfin" => Ok(Some(("jellyfin.rplugin", jellyfin_rplugin()?))),
        "org.resonance.source.emby" => Ok(Some(("emby.rplugin", emby_rplugin()?))),
        "org.resonance.source.plex" => Ok(Some(("plex.rplugin", plex_rplugin()?))),
        "org.resonance.renderer.sonos" => Ok(Some(("sonos.rplugin", sonos_rplugin()?))),
        "org.resonance.renderer.chromecast" => {
            Ok(Some(("chromecast.rplugin", chromecast_rplugin()?)))
        }
        "org.resonance.renderer.airplay" => Ok(Some(("airplay.rplugin", airplay_rplugin()?))),
        "org.resonance.metadata.wikipedia" => {
            Ok(Some(("wikipedia.rplugin", wikipedia_rplugin()?)))
        }
        "org.resonance.discover.mastodon" => Ok(Some((
            "mastodon-discover.rplugin",
            mastodon_discover_rplugin()?,
        ))),
        "org.resonance.observer.lastfm" => Ok(Some(("lastfm.rplugin", lastfm_rplugin()?))),
        "org.resonance.dsp.software-volume" => {
            Ok(Some(("software-volume.rplugin", software_volume_rplugin()?)))
        }
        "org.resonance.dsp.headphone-crossfeed" => Ok(Some((
            "headphone-crossfeed.rplugin",
            headphone_crossfeed_rplugin()?,
        ))),
        "org.resonance.dsp.tone-eq" => Ok(Some(("tone-eq.rplugin", tone_eq_rplugin()?))),
        "org.resonance.dsp.upsampler" => Ok(Some(("upsampler.rplugin", upsampler_rplugin()?))),
        "org.resonance.dsp.convolution" => {
            Ok(Some(("convolution.rplugin", convolution_rplugin()?)))
        }
        "org.resonance.dsp.parametric-eq" => {
            Ok(Some(("parametric-eq.rplugin", parametric_eq_rplugin()?)))
        }
        _ => Ok(None),
    }
}

/// Package `plugins/subsonic/` into a standalone `.rplugin` archive.
pub fn subsonic_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/subsonic/manifest.toml"),
        include_bytes!("../../../plugins/subsonic/plugin.wasm"),
        include_str!("../../../plugins/subsonic/README.md"),
    )
}

/// Package `plugins/jellyfin/` into a standalone `.rplugin` archive.
pub fn jellyfin_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/jellyfin/manifest.toml"),
        include_bytes!("../../../plugins/jellyfin/plugin.wasm"),
        include_str!("../../../plugins/jellyfin/README.md"),
    )
}

/// Package `plugins/emby/` into a standalone `.rplugin` archive.
pub fn emby_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/emby/manifest.toml"),
        include_bytes!("../../../plugins/emby/plugin.wasm"),
        include_str!("../../../plugins/emby/README.md"),
    )
}

/// Package `plugins/plex/` into a standalone `.rplugin` archive.
pub fn plex_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/plex/manifest.toml"),
        include_bytes!("../../../plugins/plex/plugin.wasm"),
        include_str!("../../../plugins/plex/README.md"),
    )
}

/// Package `plugins/sonos/` into a standalone `.rplugin` archive.
pub fn sonos_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/sonos/manifest.toml"),
        include_bytes!("../../../plugins/sonos/plugin.wasm"),
        include_str!("../../../plugins/sonos/README.md"),
    )
}

/// Package `plugins/chromecast/` into a standalone `.rplugin` archive.
pub fn chromecast_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/chromecast/manifest.toml"),
        include_bytes!("../../../plugins/chromecast/plugin.wasm"),
        include_str!("../../../plugins/chromecast/README.md"),
    )
}

/// Package `plugins/airplay/` into a standalone `.rplugin` archive.
pub fn airplay_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/airplay/manifest.toml"),
        include_bytes!("../../../plugins/airplay/plugin.wasm"),
        include_str!("../../../plugins/airplay/README.md"),
    )
}

/// Package `plugins/wikipedia/` into a standalone `.rplugin` archive.
pub fn wikipedia_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/wikipedia/manifest.toml"),
        include_bytes!("../../../plugins/wikipedia/plugin.wasm"),
        include_str!("../../../plugins/wikipedia/README.md"),
    )
}

/// Package `plugins/mastodon-discover/` into a standalone `.rplugin` archive.
pub fn mastodon_discover_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/mastodon-discover/manifest.toml"),
        include_bytes!("../../../plugins/mastodon-discover/plugin.wasm"),
        include_str!("../../../plugins/mastodon-discover/README.md"),
    )
}

/// Package `plugins/lastfm/` into a standalone `.rplugin` archive.
pub fn lastfm_rplugin() -> Result<Vec<u8>> {
    pack_embedded_wasm_plugin(
        include_str!("../../../plugins/lastfm/manifest.toml"),
        include_bytes!("../../../plugins/lastfm/plugin.wasm"),
        include_str!("../../../plugins/lastfm/README.md"),
    )
}

/// Package `plugins/software-volume/` into a standalone `.rplugin` archive.
pub fn software_volume_rplugin() -> Result<Vec<u8>> {
    pack_embedded_plugin(
        "software-volume",
        include_str!("../../../plugins/software-volume/manifest.toml"),
        include_str!("../../../plugins/software-volume/plugin.wat"),
        include_str!("../../../plugins/software-volume/README.md"),
    )
}

/// Package `plugins/headphone-crossfeed/` into a standalone `.rplugin` archive.
pub fn headphone_crossfeed_rplugin() -> Result<Vec<u8>> {
    pack_embedded_plugin(
        "headphone-crossfeed",
        include_str!("../../../plugins/headphone-crossfeed/manifest.toml"),
        include_str!("../../../plugins/headphone-crossfeed/plugin.wat"),
        include_str!("../../../plugins/headphone-crossfeed/README.md"),
    )
}

/// Package `plugins/tone-eq/` into a standalone `.rplugin` archive.
pub fn tone_eq_rplugin() -> Result<Vec<u8>> {
    pack_embedded_plugin(
        "tone-eq",
        include_str!("../../../plugins/tone-eq/manifest.toml"),
        include_str!("../../../plugins/tone-eq/plugin.wat"),
        include_str!("../../../plugins/tone-eq/README.md"),
    )
}

/// Package `plugins/upsampler/` into a standalone `.rplugin` archive.
pub fn upsampler_rplugin() -> Result<Vec<u8>> {
    pack_embedded_plugin(
        "upsampler",
        include_str!("../../../plugins/upsampler/manifest.toml"),
        include_str!("../../../plugins/upsampler/plugin.wat"),
        include_str!("../../../plugins/upsampler/README.md"),
    )
}

/// Package `plugins/convolution/` into a standalone `.rplugin` archive.
pub fn convolution_rplugin() -> Result<Vec<u8>> {
    pack_embedded_plugin(
        "convolution",
        include_str!("../../../plugins/convolution/manifest.toml"),
        include_str!("../../../plugins/convolution/plugin.wat"),
        include_str!("../../../plugins/convolution/README.md"),
    )
}

/// Package `plugins/parametric-eq/` into a standalone `.rplugin` archive.
pub fn parametric_eq_rplugin() -> Result<Vec<u8>> {
    pack_embedded_plugin(
        "parametric-eq",
        include_str!("../../../plugins/parametric-eq/manifest.toml"),
        include_str!("../../../plugins/parametric-eq/plugin.wat"),
        include_str!("../../../plugins/parametric-eq/README.md"),
    )
}
