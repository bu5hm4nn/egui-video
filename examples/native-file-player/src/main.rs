#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod app;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod visibility;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> eframe::Result {
    app::run()
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {
    eprintln!("native-file-player requires Apple Silicon macOS");
}
