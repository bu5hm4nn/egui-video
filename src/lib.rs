#![warn(missing_docs)]
//! Video playback for [`egui`]. Select `avfoundation` or `ffmpeg-linked` explicitly.

#[cfg(feature = "ffmpeg-linked")]
mod ffmpeg;
#[cfg(feature = "ffmpeg-linked")]
pub use ffmpeg::Player as FfmpegPlayer;
#[cfg(feature = "ffmpeg-linked")]
pub use ffmpeg::*;

mod player;
pub use player::VideoPlayer;

#[cfg(any(
    feature = "ffmpeg-linked",
    all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64")
))]
mod overlay;

/// Whether this build includes the native AVFoundation backend (Apple Silicon macOS only).
///
/// This tracks compiled backend availability, not GUI/audio release signoff.
pub const AVFOUNDATION_AVAILABLE: bool = cfg!(all(
    feature = "avfoundation",
    target_os = "macos",
    target_arch = "aarch64"
));

#[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
mod avfoundation;
#[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
pub use avfoundation::{AvFoundationError, AvFoundationPlaybackState, AvFoundationPlayer};
#[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
#[doc(hidden)]
pub use avfoundation::{
    NativeFrameImport, NativeFrameImporter, NativeFrameStats, NativeFrameTexture,
};
