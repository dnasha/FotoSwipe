//! Embeds the app icon, and copies vendor/mpv/libmpv-2.dll next to the built exe so video
//! works out of the box.
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("FileDescription", "FotoSwipe");
        res.set("ProductName", "FotoSwipe");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon not embedded: {e}");
        }
    }

    println!("cargo:rerun-if-changed=vendor/mpv/libmpv-2.dll");
    let src = PathBuf::from("vendor/mpv/libmpv-2.dll");
    let Ok(out) = std::env::var("OUT_DIR") else { return };
    // OUT_DIR is somewhere under target/<profile>/build/; the exe lives in target/<profile>.
    let out = PathBuf::from(out);
    let Some(build_dir) = out.ancestors().find(|p| p.file_name().is_some_and(|n| n == "build")) else { return };
    let Some(profile_dir) = build_dir.parent() else { return };
    let dst = profile_dir.join("libmpv-2.dll");
    if src.exists() {
        let stale = match (std::fs::metadata(&src), std::fs::metadata(&dst)) {
            (Ok(s), Ok(d)) => s.len() != d.len(),
            _ => true,
        };
        if stale {
            let _ = std::fs::copy(&src, &dst);
        }
    }
}
