fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-changed=ui/icons.slint");
    println!("cargo:rerun-if-changed=ui/overlay.slint");
    println!("cargo:rerun-if-changed=ui/settings.slint");
    println!("cargo:rerun-if-changed=ui/app.slint");

    slint_build::compile("ui/app.slint").expect("compile Slint yestkvm UI");

    #[cfg(all(windows, target_env = "msvc"))]
    {
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "yestkvm");
        res.set("FileDescription", "yestkvm — Open-Source Software KVM");
        res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        res.set("LegalCopyright", "GPL-3.0-or-later");
        res.compile().expect("embed Windows PE version metadata");
    }
}
