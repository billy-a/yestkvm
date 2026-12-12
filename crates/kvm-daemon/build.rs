fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(all(windows, target_env = "msvc"))]
    {
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "yestkvm");
        res.set("FileDescription", "yestkvm Local-First Software KVM Daemon");
        res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        res.set("LegalCopyright", "GPL-3.0-or-later");
        res.compile().expect("embed Windows PE version metadata");
    }
}
