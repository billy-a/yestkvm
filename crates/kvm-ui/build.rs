fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-changed=ui/icons.slint");
    println!("cargo:rerun-if-changed=ui/overlay.slint");
    println!("cargo:rerun-if-changed=ui/settings.slint");
    println!("cargo:rerun-if-changed=ui/app.slint");
    println!("cargo:rerun-if-changed=assets/yest-logo-light.png");
    println!("cargo:rerun-if-changed=assets/yest-logo-light-32.png");
    println!("cargo:rerun-if-changed=assets/yest-logo-32.png");
    println!("cargo:rerun-if-changed=assets/yest-app-icon-48.png");
    println!("cargo:rerun-if-changed=assets/yest-kvm.ico");

    slint_build::compile("ui/app.slint").expect("compile Slint yestkvm UI");

    // `cfg(windows)` is the machine building this; the resource is only for Windows targets.
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "Yest KVM");
        res.set("FileDescription", "Yest KVM - Local LAN Software KVM");
        res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        res.set("LegalCopyright", "GPL-3.0-or-later");
        res.set_icon("assets/yest-kvm.ico");
        // The installer only replaces an exe with a lower file version, so betas count up to the
        // release: 0.1.0-beta.2 is 0.1.0.2 and 0.1.0 is 0.1.0.65535.
        let part = |name: &str| std::env::var(name).unwrap_or_default();
        let number = |name: &str| part(name).parse::<u64>().unwrap_or(0);
        let pre = part("CARGO_PKG_VERSION_PRE");
        let build = if pre.is_empty() {
            65_535
        } else {
            pre.rsplit('.')
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        };
        res.set_version_info(
            winresource::VersionInfo::FILEVERSION,
            number("CARGO_PKG_VERSION_MAJOR") << 48
                | number("CARGO_PKG_VERSION_MINOR") << 32
                | number("CARGO_PKG_VERSION_PATCH") << 16
                | build,
        );
        res.compile().expect("embed Windows PE version metadata");
    }
}
