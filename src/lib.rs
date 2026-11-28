#![warn(missing_docs)]
//! Video playback for [`egui`]. Select `avfoundation` or `ffmpeg-linked` explicitly.

#[cfg(any(
    feature = "ffmpeg-linked",
    all(
        feature = "auto",
        any(
            target_os = "linux",
            target_os = "windows",
            all(target_os = "macos", target_arch = "x86_64")
        )
    )
))]
mod ffmpeg;
#[cfg(any(
    feature = "ffmpeg-linked",
    all(
        feature = "auto",
        any(
            target_os = "linux",
            target_os = "windows",
            all(target_os = "macos", target_arch = "x86_64")
        )
    )
))]
pub use ffmpeg::Player as FfmpegPlayer;
#[cfg(any(
    feature = "ffmpeg-linked",
    all(
        feature = "auto",
        any(
            target_os = "linux",
            target_os = "windows",
            all(target_os = "macos", target_arch = "x86_64")
        )
    )
))]
pub use ffmpeg::*;

mod player;
pub use player::VideoPlayer;

#[cfg(any(
    any(
        feature = "ffmpeg-linked",
        all(
            feature = "auto",
            any(
                target_os = "linux",
                target_os = "windows",
                all(target_os = "macos", target_arch = "x86_64")
            )
        )
    ),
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

#[cfg(all(
    any(feature = "auto", feature = "ffmpeg-linked"),
    any(
        target_os = "linux",
        target_os = "windows",
        all(target_os = "macos", target_arch = "x86_64")
    )
))]
use egui_video_ffmpeg_desktop::{ffmpeg_next, sdl2};
#[cfg(all(
    feature = "ffmpeg-linked",
    not(any(
        target_os = "linux",
        target_os = "windows",
        all(target_os = "macos", target_arch = "x86_64")
    ))
))]
use {ffmpeg_next, sdl2};

#[cfg(feature = "video-context")]
mod integration;
#[cfg(all(feature = "metal-import", target_os = "macos", target_arch = "aarch64"))]
#[doc(hidden)]
pub mod metal_import;
#[cfg(feature = "video-context")]
pub use integration::{EmbeddedPlayer, VideoContext, VideoError};
