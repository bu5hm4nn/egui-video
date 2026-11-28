#[cfg(feature = "diagnostics")]
mod bench;
#[cfg(feature = "ffmpeg")]
mod cli;
#[cfg(feature = "feed-fixture")]
mod feed;
#[cfg(feature = "ffmpeg")]
mod ffmpeg;
mod file_toolbar;
#[cfg(all(feature = "native-macos", target_os = "macos", target_arch = "aarch64"))]
mod native;
#[cfg(all(
    feature = "native-macos",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod native_bench;
#[cfg(all(
    feature = "native-macos",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod native_metal;
mod renderer;
#[cfg(all(feature = "native-macos", target_os = "macos", target_arch = "aarch64"))]
mod visibility;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(feature = "native-macos", target_os = "macos", target_arch = "aarch64"))]
    return native::run().map_err(Into::into);

    #[cfg(all(
        not(all(feature = "native-macos", target_os = "macos", target_arch = "aarch64")),
        feature = "ffmpeg"
    ))]
    return ffmpeg::run();

    #[cfg(not(any(
        feature = "ffmpeg",
        all(feature = "native-macos", target_os = "macos", target_arch = "aarch64")
    )))]
    Err("Build file-player with `ffmpeg` or, on Apple Silicon macOS, `native-macos`".into())
}
