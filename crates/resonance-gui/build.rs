//! Embeds the Resonance multi-resolution Windows icon and PE version metadata into `resonance.exe`.

fn main() {
    #[cfg(target_os = "windows")]
    {
        let ico_path = std::path::Path::new("../../packaging/windows/resonance.ico");
        println!("cargo:rerun-if-changed={}", ico_path.display());

        let mut res = winresource::WindowsResource::new();
        if ico_path.exists() {
            res.set_icon(ico_path.to_str().expect("valid UTF-8 icon path"));
        }
        let is_all_in_one = std::env::var_os("CARGO_FEATURE_EMBEDDED_SERVER").is_some();
        let product_name = if is_all_in_one {
            "Resonance"
        } else {
            "Resonance Remote Client"
        };
        let description = if is_all_in_one {
            "Resonance — Audiophile Bit-Perfect Music Player & Server"
        } else {
            "Resonance — Remote Desktop Client (Local DAC Output)"
        };
        res.set("ProductName", product_name);
        res.set("FileDescription", description);
        res.set("CompanyName", "Matej Ľach & contributors");
        res.set("LegalCopyright", "Copyright (C) Matej Ľach & contributors — GNU AGPL-3.0-or-later");
        res.set("OriginalFilename", "resonance.exe");
        res.set("InternalName", "resonance");
        if let Err(err) = res.compile() {
            panic!("failed to compile Windows icon/version resources: {err}");
        }
    }
}
