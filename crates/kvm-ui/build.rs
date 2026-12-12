fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=ui/overlay.slint");

    slint_build::compile("ui/overlay.slint").expect("compile Slint UnifiedOverlay UI");

    #[cfg(all(windows, target_env = "msvc"))]
    {
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "yestkvm");
        res.set("FileDescription", "yestkvm Unified Alt+Tab Overlay");
        res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        res.set("LegalCopyright", "GPL-3.0-or-later");
        res.compile().expect("embed Windows PE version metadata");
    }
}
