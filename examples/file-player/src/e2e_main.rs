#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod e2e_backend;
#[cfg(all(
    feature = "avfoundation",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod e2e_lifecycle;
#[cfg(all(
    feature = "avfoundation",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
use egui_video::metal_import as native_metal;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod renderer;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod screen_e2e;
#[cfg(all(
    feature = "avfoundation",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod visibility;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use eframe::egui;
    use std::path::PathBuf;

    let path = std::env::args_os()
        .nth(1)
        .ok_or("usage: file-player-e2e LOCAL_MP4")?;
    #[cfg(all(feature = "avfoundation", feature = "wgpu"))]
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--metal-lifecycle")) {
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let result = passed.clone();
        eframe::run_native(
            "Metal lifecycle test",
            eframe::NativeOptions {
                renderer: renderer::selected(),
                viewport: egui::ViewportBuilder::default().with_inner_size([460.0, 540.0]),
                ..Default::default()
            },
            Box::new(move |cc| {
                Ok(Box::new(e2e_lifecycle::Lifecycle::new(
                    cc,
                    PathBuf::from(path),
                    result,
                )?))
            }),
        )?;
        return if passed.get() {
            Ok(())
        } else {
            Err("Metal lifecycle test did not complete".into())
        };
    }
    let title = std::env::var("EGUI_VIDEO_SCREEN_E2E_TITLE")?;
    let motion = std::env::var_os("EGUI_VIDEO_SCREEN_E2E_MOTION").is_some();
    let dir =
        std::env::var_os("EGUI_VIDEO_SCREEN_E2E_DIR").ok_or("missing E2E driver directory")?;
    eframe::run_native(
        &title,
        eframe::NativeOptions {
            renderer: renderer::selected(),
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([760.0, 540.0])
                .with_position([64.0, 64.0])
                .with_resizable(motion),
            ..Default::default()
        },
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            let player = e2e_backend::Player::new(cc, PathBuf::from(path))?;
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
