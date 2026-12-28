use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Opts into Windows 10/11's Segment Heap so transient video-player bursts do not leave
/// fragmented 16 MiB legacy NT heap segments pinned in commit and working set.
const APP_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly manifestVersion="1.0" xmlns="urn:schemas-microsoft-com:asm.v1">
  <application>
    <windowsSettings>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
</assembly>
"#;

fn main() {
    slint_build::compile("ui/main.slint").expect("Failed to compile Slint UI");

    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-changed=ui/toolbar.slint");
    println!("cargo:rerun-if-changed=ui/twitch/theme.slint");
    println!("cargo:rerun-if-changed=ui/popup.slint");
    println!("cargo:rerun-if-changed=ui/settings_page.slint");
    println!("cargo:rerun-if-changed=ui/update.slint");
    println!("cargo:rerun-if-changed=ui/downloads_page.slint");
    println!("cargo:rerun-if-changed=ui/twitch/types.slint");
    println!("cargo:rerun-if-changed=ui/twitch/shell.slint");
    println!("cargo:rerun-if-changed=ui/twitch/login_panel.slint");
    println!("cargo:rerun-if-changed=ui/twitch/cards.slint");
    println!("cargo:rerun-if-changed=ui/twitch/chat.slint");
    println!("cargo:rerun-if-changed=ui/twitch/channel_page.slint");
    println!("cargo:rerun-if-changed=ui/twitch/home_page.slint");
    println!("cargo:rerun-if-changed=ui/twitch/hover_card.slint");
    println!("cargo:rerun-if-changed=ui/twitch/icons/twitch-logo.svg");
    println!("cargo:rerun-if-changed=ui/fonts/Inter-Regular.ttf");
    println!("cargo:rerun-if-changed=ui/fonts/Inter-SemiBold.ttf");
    println!("cargo:rerun-if-changed=ui/fonts/Inter-Bold.ttf");
    println!("cargo:rerun-if-changed=ui/icons/shield.svg");
    println!("cargo:rerun-if-changed=ui/icons/shield-off.svg");
    println!("cargo:rerun-if-changed=assets/simplebrowser-filters.txt");
    println!("cargo:rerun-if-changed=assets/icon/simplebrowser.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
        let mut parts = version.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        let mut next = || parts.next().unwrap_or(0);
        let number = (next() << 48) | (next() << 32) | (next() << 16);

        winresource::WindowsResource::new()
            .set_icon("assets/icon/simplebrowser.ico")
            .set_language(0x041D)
            .set("ProductName", "SimpleBrowser")
            .set("FileDescription", "SimpleBrowser")
            .set("CompanyName", "SimpleBrowser")
            .set("OriginalFilename", "simplebrowser.exe")
            .set("InternalName", "simplebrowser")
            .set("FileVersion", &version)
            .set("ProductVersion", &version)
            .set_version_info(winresource::VersionInfo::FILEVERSION, number)
            .set_version_info(winresource::VersionInfo::PRODUCTVERSION, number)
            .set_manifest(APP_MANIFEST)
            .compile()
            .expect("Failed to compile Windows icon/version resources");
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let dll_src = manifest_dir
        .join("..")
        .join("..")
        .join("third_party")
        .join("mpv")
        .join("libmpv-2.dll");

    println!("cargo:rerun-if-changed={}", dll_src.display());

    if dll_src.is_file()
        && let Some(profile_dir) = target_profile_dir()
    {
        let dll_dst = profile_dir.join("libmpv-2.dll");
        if should_copy(&dll_src, &dll_dst)
            && let Err(err) = fs::copy(&dll_src, &dll_dst)
        {
            println!(
                "cargo:warning=Could not copy libmpv-2.dll to {}: {err}",
                dll_dst.display()
            );
        }
    }
}

fn target_profile_dir() -> Option<PathBuf> {
    // OUT_DIR is <target>/<profile>/build/<pkg>-<hash>/out or <target>/<profile>/build/<pkg>/<hash>/out.
    let out_dir = PathBuf::from(env::var("OUT_DIR").ok()?);
    for ancestor in out_dir.ancestors() {
        if ancestor.file_name().is_some_and(|name| name == "build") {
            return ancestor.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn should_copy(src: &Path, dst: &Path) -> bool {
    let Ok(src_meta) = fs::metadata(src) else {
        return false;
    };
    let Ok(dst_meta) = fs::metadata(dst) else {
        return true;
    };
    if src_meta.len() != dst_meta.len() {
        return true;
    }
    match (src_meta.modified(), dst_meta.modified()) {
        (Ok(s), Ok(d)) => s > d,
        _ => true,
    }
}
