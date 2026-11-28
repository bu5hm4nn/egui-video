//! Cargo dependency bridge for targets where `auto` selects linked FFmpeg.

#[cfg(feature = "linked")]
pub use {ffmpeg_next, sdl2};
