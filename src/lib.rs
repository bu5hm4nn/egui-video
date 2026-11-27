#![warn(missing_docs)]
//! Video playback for [`egui`]. Select `native-macos` or `video-ffmpeg` explicitly.

#[cfg(feature = "video-ffmpeg")]
mod legacy;
#[cfg(feature = "video-ffmpeg")]
pub use legacy::*;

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
#[cfg(all(feature = "native-macos", target_os = "macos", target_arch = "aarch64"))]
pub use native::{NativePlaybackState, NativePlayer, NativeVideoError};
