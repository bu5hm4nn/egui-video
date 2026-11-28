#![warn(missing_docs)]
//! Video playback for [`egui`]. Select `native-macos` or `video-ffmpeg` explicitly.

#[cfg(feature = "video-ffmpeg")]
mod ffmpeg;
#[cfg(feature = "video-ffmpeg")]
pub use ffmpeg::*;

mod player;
pub use player::VideoPlayer;

#[cfg(any(
    feature = "video-ffmpeg",
    all(feature = "native-macos", target_os = "macos", target_arch = "aarch64")
))]
mod overlay;

/// Whether this build includes the native AVFoundation backend (Apple Silicon macOS only).
///
/// This tracks compiled backend availability, not GUI/audio release signoff.
pub const NATIVE_MACOS_AVAILABLE: bool = cfg!(all(
    feature = "native-macos",
    target_os = "macos",
    target_arch = "aarch64"
));

#[cfg(all(feature = "native-macos", target_os = "macos", target_arch = "aarch64"))]
mod native;
#[cfg(all(
    feature = "native-frame-import",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[doc(hidden)]
pub use native::{NativeFrameImport, NativeFrameImporter, NativeFrameStats, NativeFrameTexture};
#[cfg(all(feature = "native-macos", target_os = "macos", target_arch = "aarch64"))]
pub use native::{NativePlaybackState, NativePlayer, NativeVideoError};
