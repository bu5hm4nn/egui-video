#[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
mod avfoundation;
#[cfg(feature = "diagnostics")]
mod bench;
#[cfg(feature = "ffmpeg-linked")]
mod cli;
#[cfg(feature = "feed-fixture")]
mod feed;
#[cfg(feature = "ffmpeg-linked")]
mod ffmpeg;
mod file_toolbar;
#[cfg(all(
    feature = "avfoundation",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod native_bench;
#[cfg(all(
    feature = "avfoundation",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod native_metal;
mod renderer;
#[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
mod visibility;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
    return avfoundation::run().map_err(Into::into);

    #[cfg(all(
        not(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64")),
        feature = "ffmpeg-linked"
    ))]
    return ffmpeg::run();

    #[cfg(not(any(
        feature = "ffmpeg-linked",
        all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64")
    )))]
    Err("Build file-player with `ffmpeg-linked` or, on Apple Silicon macOS, `avfoundation`".into())
}
