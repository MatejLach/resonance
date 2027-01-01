//! Embedded SVG brand icons and wordmarks for the Resonance desktop client.
//!
//! All SVGs are compiled into the binary from `assets/` and cached lazily as
//! `Arc<gpui_kit::Image>` (`ImageFormat::Svg`) so full multi-color gradients and
//! translucent echo layers render crisply at any HiDPI scale factor.

use gpui_kit::{Image, ImageFormat};
use std::sync::{Arc, OnceLock};

const APP_ICON_SVG: &[u8] = include_bytes!("../../../assets/icons/resonance-app-icon.svg");
const ICON_DARK_SVG: &[u8] = include_bytes!("../../../assets/icons/resonance-icon-dark.svg");
const WORDMARK_DARK_SVG: &[u8] =
    include_bytes!("../../../assets/readme/resonance-wordmark-dark.svg");
const WORDMARK_STACKED_DARK_SVG: &[u8] =
    include_bytes!("../../../assets/readme/resonance-wordmark-stacked-dark.svg");

fn adapt_svg_for_light_surface(dark_svg: &[u8]) -> Vec<u8> {
    let text = std::str::from_utf8(dark_svg).unwrap_or_default();
    text.replace("fill=\"#FFFFFF\"", "fill=\"#0F172A\"")
        .replace("stroke=\"#5B86B8\"", "stroke=\"#64748B\"")
        .into_bytes()
}

/// Rounded obsidian app icon (`512x512`) — crisp on both dark and light backgrounds.
pub(crate) fn app_icon_image() -> Arc<Image> {
    static CACHE: OnceLock<Arc<Image>> = OnceLock::new();
    Arc::clone(CACHE.get_or_init(|| {
        Arc::new(Image::from_bytes(ImageFormat::Svg, APP_ICON_SVG.to_vec()))
    }))
}

/// Standalone transparent Resonance emblem (`512x512`).
pub(crate) fn icon_image(light_surface: bool) -> Arc<Image> {
    static DARK_CACHE: OnceLock<Arc<Image>> = OnceLock::new();
    static LIGHT_CACHE: OnceLock<Arc<Image>> = OnceLock::new();
    if light_surface {
        Arc::clone(LIGHT_CACHE.get_or_init(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Svg,
                adapt_svg_for_light_surface(ICON_DARK_SVG),
            ))
        }))
    } else {
        Arc::clone(DARK_CACHE.get_or_init(|| {
            Arc::new(Image::from_bytes(ImageFormat::Svg, ICON_DARK_SVG.to_vec()))
        }))
    }
}

/// Horizontal Resonance wordmark lockup (`1020x320`), adapting lettering contrast to theme polarity.
pub(crate) fn wordmark_image(light_surface: bool) -> Arc<Image> {
    static DARK_CACHE: OnceLock<Arc<Image>> = OnceLock::new();
    static LIGHT_CACHE: OnceLock<Arc<Image>> = OnceLock::new();
    if light_surface {
        Arc::clone(LIGHT_CACHE.get_or_init(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Svg,
                adapt_svg_for_light_surface(WORDMARK_DARK_SVG),
            ))
        }))
    } else {
        Arc::clone(DARK_CACHE.get_or_init(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Svg,
                WORDMARK_DARK_SVG.to_vec(),
            ))
        }))
    }
}

/// Vertical stacked Resonance hero lockup (`680x610`).
#[allow(dead_code)]
pub(crate) fn wordmark_stacked_image(light_surface: bool) -> Arc<Image> {
    static DARK_CACHE: OnceLock<Arc<Image>> = OnceLock::new();
    static LIGHT_CACHE: OnceLock<Arc<Image>> = OnceLock::new();
    if light_surface {
        Arc::clone(LIGHT_CACHE.get_or_init(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Svg,
                adapt_svg_for_light_surface(WORDMARK_STACKED_DARK_SVG),
            ))
        }))
    } else {
        Arc::clone(DARK_CACHE.get_or_init(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Svg,
                WORDMARK_STACKED_DARK_SVG.to_vec(),
            ))
        }))
    }
}

/// Build a Freedesktop `.desktop` entry referencing an absolute SVG icon path so
/// Wayland/X11 compositors (KDE Plasma, GNOME, Hyprland, etc.) match `app_id = "resonance"`
/// immediately even when running a locally built binary.
#[cfg(any(target_os = "linux", test))]
fn build_user_desktop_entry(exec_cmd: &str, icon_path: &std::path::Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Resonance\n\
         GenericName=Lossless Music Player\n\
         Comment=Audiophile music player, streamer-aware music server & library manager\n\
         Exec={exec_cmd}\n\
         Icon={}\n\
         Terminal=false\n\
         Categories=AudioVideo;Audio;Player;Music;\n\
         StartupWMClass=resonance\n",
        icon_path.display()
    )
}

/// Ensure the Resonance SVG icon and `resonance.desktop` entry exist in `$XDG_DATA_HOME`
/// on Linux whenever the system package icon isn't installed yet.
///
/// Wayland compositors such as KWin resolve window titlebar and taskbar icons by matching
/// `xdg_toplevel::set_app_id("resonance")` against `resonance.desktop`; installing the
/// user-local SVG icon before creating the window replaces the generic Wayland placeholder.
#[cfg(target_os = "linux")]
pub(crate) fn ensure_linux_desktop_icon() {
    use std::path::Path;

    let system_icon = Path::new("/usr/share/icons/hicolor/scalable/apps/resonance.svg");
    let system_desktop = Path::new("/usr/share/applications/resonance.desktop");
    if system_icon.exists()
        && std::fs::read_to_string(system_desktop)
            .map(|s| s.contains("Icon=resonance"))
            .unwrap_or(false)
    {
        return;
    }

    let Some(data_dir) = dirs::data_local_dir() else {
        return;
    };

    let icons_dir = data_dir.join("icons/hicolor/scalable/apps");
    let icon_path = icons_dir.join("resonance.svg");
    let mut updated = false;

    if std::fs::create_dir_all(&icons_dir).is_ok() {
        let needs_icon = std::fs::read(&icon_path)
            .map(|existing| existing.as_slice() != APP_ICON_SVG)
            .unwrap_or(true);
        if needs_icon && std::fs::write(&icon_path, APP_ICON_SVG).is_ok() {
            updated = true;
        }
    }

    let apps_dir = data_dir.join("applications");
    let desktop_path = apps_dir.join("resonance.desktop");
    if std::fs::create_dir_all(&apps_dir).is_ok() {
        let exec_cmd = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(ToString::to_string))
            .unwrap_or_else(|| "resonance".to_string());
        let expected_icon_line = format!("Icon={}", icon_path.display());
        let needs_desktop = std::fs::read_to_string(&desktop_path)
            .map(|existing| {
                !existing.contains(&expected_icon_line)
                    || !existing.contains("StartupWMClass=resonance")
            })
            .unwrap_or(true);
        if needs_desktop {
            let content = build_user_desktop_entry(&exec_cmd, &icon_path);
            if std::fs::write(&desktop_path, content).is_ok() {
                updated = true;
            }
        }
    }

    if updated {
        // Best-effort refresh of KDE Plasma 6 desktop cache so KWin picks up the icon immediately
        let _ = std::process::Command::new("kbuildsycoca6")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new("update-desktop-database")
            .arg(&apps_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_svgs_are_valid_and_adapt_for_light_surfaces() {
        for raw in [
            APP_ICON_SVG,
            ICON_DARK_SVG,
            WORDMARK_DARK_SVG,
            WORDMARK_STACKED_DARK_SVG,
        ] {
            let s = std::str::from_utf8(raw).expect("valid utf-8 svg");
            assert!(s.contains("<svg"), "missing <svg root element");
            assert!(s.contains("</svg>"), "missing </svg> closing tag");
        }

        let light_wm = String::from_utf8(adapt_svg_for_light_surface(WORDMARK_DARK_SVG)).unwrap();
        assert!(light_wm.contains("fill=\"#0F172A\""));
        assert!(!light_wm.contains("fill=\"#FFFFFF\""));
        assert!(light_wm.contains("stroke=\"#64748B\""));

        assert_eq!(app_icon_image().format(), ImageFormat::Svg);
        assert_eq!(icon_image(false).format(), ImageFormat::Svg);
        assert_eq!(icon_image(true).format(), ImageFormat::Svg);
        assert_eq!(wordmark_image(false).format(), ImageFormat::Svg);
        assert_eq!(wordmark_image(true).format(), ImageFormat::Svg);
        assert_eq!(wordmark_stacked_image(false).format(), ImageFormat::Svg);
        assert_eq!(wordmark_stacked_image(true).format(), ImageFormat::Svg);

        let desktop = build_user_desktop_entry(
            "/usr/bin/resonance",
            std::path::Path::new("/tmp/resonance.svg"),
        );
        assert!(desktop.contains("Icon=/tmp/resonance.svg"));
        assert!(desktop.contains("StartupWMClass=resonance"));
    }
}
