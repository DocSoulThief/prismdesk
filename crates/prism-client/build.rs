fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/prismdesk.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=Failed to embed Windows icon: {e}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/mac_tray.m");
        println!("cargo:rerun-if-changed=src/mac_metal_surface.m");
        cc::Build::new()
            .file("src/mac_tray.m")
            .file("src/mac_metal_surface.m")
            .flag("-fobjc-arc")
            .flag("-mmacosx-version-min=12.3")
            .compile("prism_mac_tray");
        println!("cargo:rustc-link-lib=framework=Cocoa");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=Metal");
        println!("cargo:rustc-link-lib=framework=IOSurface");
    }
}
