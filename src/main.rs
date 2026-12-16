#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod commit;
mod decode;
mod docs;
mod explorer;
mod index;
mod loader;
mod media;
mod mpv;
mod session;
mod stats;
mod stats_ui;
mod settings_ui;
mod theme;
mod watch;

use std::path::PathBuf;

fn options(renderer: eframe::Renderer) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("FotoSwipe")
        .with_inner_size([1280.0, 860.0])
        .with_min_inner_size([720.0, 540.0])
        .with_drag_and_drop(true);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")) {
        viewport = viewport.with_icon(icon);
    }
    eframe::NativeOptions { viewport, renderer, ..Default::default() }
}

fn main() -> eframe::Result {
    // A folder (or a file inside one) passed on the command line opens directly.
    let initial = std::env::args_os().nth(1).map(PathBuf::from);
    // OpenGL lets mpv render video frames straight into the textures the UI draws (no CPU copies).
    // If the driver has no usable OpenGL, fall back to wgpu (video then uses mpv's software path).
    let force_wgpu = std::env::var_os("FOTOSWIPE_WGPU").is_some();
    if !force_wgpu {
        let first = initial.clone();
        match eframe::run_native("FotoSwipe", options(eframe::Renderer::Glow), Box::new(move |cc| Ok(Box::new(app::FotoSwipe::new(cc, first))))) {
            Ok(()) => return Ok(()),
            Err(e) => eprintln!("OpenGL unavailable ({e}); falling back to wgpu"),
        }
    }
    eframe::run_native("FotoSwipe", options(eframe::Renderer::Wgpu), Box::new(|cc| Ok(Box::new(app::FotoSwipe::new(cc, initial)))))
}
