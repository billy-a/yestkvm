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

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "Yest KVM");
        res.set("FileDescription", "Yest KVM - Local LAN Software KVM");
        res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        res.set("LegalCopyright", "GPL-3.0-or-later");
        res.set_icon("assets/yest-kvm.ico");
        res.compile().expect("embed Windows PE version metadata");
    }
}
