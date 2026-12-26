//! Icon, version information and manifest for the setup program.

use std::env;

fn main() {
    let icon = "../app/assets/icon/simplebrowser.ico";
    println!("cargo:rerun-if-changed={icon}");
    println!("cargo:rerun-if-changed=setup.manifest");
    let version = env::var("CARGO_PKG_VERSION").expect("package version");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Imports are only resolved from System32, never from the folder the file was downloaded to.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");

    let mut parts = version.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    let number = next() << 48 | next() << 32 | next() << 16;

    winresource::WindowsResource::new()
        .set_icon(icon)
        .set_manifest_file("setup.manifest")
        .set_language(0x041D)
        .set("ProductName", "SimpleBrowser")
        .set("FileDescription", "SimpleBrowser Setup")
        .set("CompanyName", "SimpleBrowser")
        .set("OriginalFilename", "SimpleBrowser-Setup.exe")
        .set("InternalName", "SimpleBrowser-Setup")
        .set("FileVersion", &version)
        .set("ProductVersion", &version)
        .set_version_info(winresource::VersionInfo::FILEVERSION, number)
        .set_version_info(winresource::VersionInfo::PRODUCTVERSION, number)
        .compile()
        .expect("resources");
}
