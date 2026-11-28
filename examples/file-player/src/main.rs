#[cfg(feature = "diagnostics")]
mod bench;
#[cfg(feature = "ffmpeg-linked")]
mod cli;
#[cfg(all(
    not(feature = "ffmpeg-linked"),
    any(
        feature = "auto",
        all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64")
    )
))]
mod embedded;
#[cfg(feature = "feed-fixture")]
mod feed;
#[cfg(feature = "ffmpeg-linked")]
mod ffmpeg;
mod file_toolbar;
#[cfg(all(
    not(feature = "ffmpeg-linked"),
    feature = "avfoundation",
    feature = "wgpu",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod native_bench;
mod renderer;
#[cfg(all(
    not(feature = "ffmpeg-linked"),
    feature = "avfoundation",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod visibility;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Explicit FFmpeg builds retain the legacy CLI, benchmarks and renderer overrides.
    #[cfg(feature = "ffmpeg-linked")]
    return ffmpeg::run();

    #[cfg(all(
        not(feature = "ffmpeg-linked"),
        any(
            feature = "auto",
            all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64")
        )
    ))]
    return embedded::run().map_err(Into::into);

    #[cfg(not(any(
        feature = "ffmpeg-linked",
        feature = "auto",
        all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64")
    )))]
    Err("Build file-player with `auto`, `ffmpeg-linked`, or Apple Silicon `avfoundation`".into())
}
