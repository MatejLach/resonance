//! Open lossless network playback protocols for Resonance:
//!
//! - [`mdns`]: Pure-Rust RFC 6762 / RFC 6763 DNS-SD mDNS querier & advertiser.
//! - [`slimproto`]: SlimProto (Squeezelite) server & renderer — hi-res bit-perfect up to 32-bit/768 kHz, gapless (Eversolo, WiiM, Volumio, piCorePlayer, Moode, Holo Red, Innuos).
//! - [`mpd`]: MPD Direct TCP controller for hi-res bit-perfect gapless playback (Volumio, Moode, Archphile, Raspberry Pi).
//! - [`bridge_client`]: Resonance Bridge HTTP v1 discovery/inspection client for RASP DAC endpoints.
//! - [`rasp_client`]: RASP binary UDP clock discipline & TCP sample-indexed audio/telemetry client.
//!
//! Proprietary protocols (Sonos, Google Cast / Chromecast, AirPlay) are provided separately as
//! isolated standalone `.rplugin` packages in the top-level `plugins/` directory.

pub mod bridge_client;
pub mod mdns;
pub mod mpd;
pub mod rasp_client;
pub mod slimproto;

pub use bridge_client::{
    BridgeClient, BridgeDeviceInfo, BridgeErrorBody, BridgeInfoResponse, BridgeStateResponse,
    discover_bridge_devices, inspect_bridge_endpoint,
};
pub use mdns::{MdnsAdvertiser, MdnsServiceRecord, discover_mdns_services};
pub use mpd::{MpdRenderer, build_mpd_device, discover_mpd_devices, inspect_mpd_endpoint};
pub use rasp_client::{RaspEndpointInfo, RaspRemoteConnection, RaspUdpClockClient};
pub use slimproto::{
    SlimProtoCapabilities, SlimProtoEvent, SlimProtoPlayerInfo, SlimProtoRenderer,
    SlimProtoServer,
};
