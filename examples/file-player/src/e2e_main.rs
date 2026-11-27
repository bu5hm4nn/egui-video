#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod e2e_backend;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod renderer;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod screen_e2e;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use eframe::egui;
    use std::path::PathBuf;

    let path = std::env::args_os()
        .nth(1)
        .ok_or("usage: file-player-e2e LOCAL_MP4")?;
    let title = std::env::var("EGUI_VIDEO_SCREEN_E2E_TITLE")?;
    let dir =
        std::env::var_os("EGUI_VIDEO_SCREEN_E2E_DIR").ok_or("missing E2E driver directory")?;
    eframe::run_native(
        &title,
        eframe::NativeOptions {
            renderer: renderer::selected(),
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([760.0, 540.0])
                .with_resizable(false),
            ..Default::default()
        },
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            let player = e2e_backend::Player::new(&cc.egui_ctx, PathBuf::from(path))?;
            Ok(Box::new(screen_e2e::Driver::new(
                PathBuf::from(dir),
                player,
                cc.egui_ctx.clone(),
            )))
        }),
    )?;
    Ok(())
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {
    eprintln!("file-player-e2e requires Apple Silicon macOS");
    std::process::exit(77);
}
