//! Shared application metadata and version screen formatting for Resonance binaries and UI.

/// Application display name.
pub const APP_NAME: &str = "Resonance";

/// Primary author and contributors attribution.
pub const APP_DEVELOPERS: &str = "Matej Ľach & contributors";

/// Human-readable license summary.
pub const APP_LICENSE: &str = "AGPL 3+ (AGPL-3.0-or-later)";

/// Project homepage URL.
pub const APP_HOMEPAGE_URL: &str = "https://resonance-player.org";

/// Project source code repository URL.
pub const APP_REPOSITORY_URL: &str = "https://github.com/MatejLach/resonance";

/// Multi-line version banner used by clap `-V` / `--version` across Resonance binaries.
pub const CLAP_VERSION_INFO: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\nDeveloped by Matej Ľach & contributors\nLicense: AGPL 3+ (AGPL-3.0-or-later)\nHomepage: https://resonance-player.org\nSource: https://github.com/MatejLach/resonance"
);

/// Resonance Core REST & WebSocket API major version (`/api/v1/...`).
pub const API_VERSION: u32 = 1;

/// Resonance Core REST & WebSocket API specification version (OpenAPI `info.version`).
pub const API_VERSION_STR: &str = "1.0.0";

/// Resonance Bridge endpoint API major version (`/api/v1/...`).
pub const BRIDGE_API_VERSION: u32 = 1;

/// Resonance Rooms companion API major version (`/api/v1/...`).
pub const ROOMS_API_VERSION: u32 = 1;

/// Formats a standalone version screen for CLI subcommands and terminal banners.
pub fn format_version_screen(component: &str, version: &str) -> String {
    format!(
        "{component} {version}\nDeveloped by {APP_DEVELOPERS}\nLicense: {APP_LICENSE}\nHomepage: {APP_HOMEPAGE_URL}\nSource: {APP_REPOSITORY_URL}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_banner_contains_required_project_metadata() {
        assert!(CLAP_VERSION_INFO.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(CLAP_VERSION_INFO.contains("Matej Ľach & contributors"));
        assert!(CLAP_VERSION_INFO.contains("AGPL 3+"));
        assert!(CLAP_VERSION_INFO.contains("https://resonance-player.org"));
        assert!(CLAP_VERSION_INFO.contains("https://github.com/MatejLach/resonance"));
    }

    #[test]
    fn format_version_screen_includes_component_and_metadata() {
        let screen = format_version_screen("resonance-cli", "0.1.0");
        assert!(screen.starts_with("resonance-cli 0.1.0\n"));
        assert!(screen.contains(APP_DEVELOPERS));
        assert!(screen.contains(APP_LICENSE));
        assert!(screen.contains(APP_HOMEPAGE_URL));
        assert!(screen.contains(APP_REPOSITORY_URL));
    }
}
