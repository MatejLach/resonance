//! Open-protocol UPnP/DLNA and OpenHome discovery & bit-perfect playback controller.
//!
//! Designed for broad compatibility with audiophile LAN streamers such as Volumio,
//! Eversolo (DMP-A6/A8/A10), WiiM, Linn, Lumin, Cambridge Audio, Naim, Denon, Marantz,
//! Yamaha, NAD, and `upmpdcli`/MPD bridges.

pub mod discovery;
pub mod openhome_renderer;
pub mod soap;
pub mod upnp_renderer;

pub use discovery::{
    UpnpDiscoveryPlugin, discover_ssdp_devices, discover_ssdp_devices_unicast,
    inspect_device_description_url, inspect_device_description_url_all,
};
pub use openhome_renderer::OpenHomeRenderer;
pub use soap::{build_didl_lite, format_upnp_duration, parse_upnp_duration};
pub use upnp_renderer::UpnpAvRenderer;
