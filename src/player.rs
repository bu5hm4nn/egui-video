//! Backend-independent playback operations for egui hosts.

/// Common playback interface. Construct a backend-specific player, then render and
/// control it through this trait without branching on the chosen backend.
pub trait VideoPlayer {
    /// Draw the picture and shared controls in a box measured in egui points.
    fn ui(&mut self, ui: &mut egui::Ui, size: [f32; 2]) -> egui::Response;
    /// Start, resume, or replay.
    fn play(&mut self);
    /// Pause playback.
    fn pause(&mut self);
    /// Stop playback.
    fn stop(&mut self);
    /// Current media position in seconds, if known.
    fn position(&mut self) -> Option<f64>;
    /// Request a seek in seconds. Returns false if the backend is not ready.
    fn seek(&mut self, seconds: f64) -> bool;
}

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
impl VideoPlayer for crate::FfmpegPlayer {
    fn ui(&mut self, ui: &mut egui::Ui, size: [f32; 2]) -> egui::Response {
        Self::ui(self, ui, size)
    }
    fn play(&mut self) {
        use crate::PlayerState::*;
        match self.player_state.get_updated() {
            Stopped | EndOfFile => self.start(),
            Paused => self.unpause(),
            _ => {}
        }
    }
    fn pause(&mut self) {
        Self::pause(self);
    }
    fn stop(&mut self) {
        Self::stop(self);
    }
    fn position(&mut self) -> Option<f64> {
        Some(Self::position(self))
    }
    fn seek(&mut self, seconds: f64) -> bool {
        Self::seek(self, seconds)
    }
}

#[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
impl VideoPlayer for crate::AvFoundationPlayer {
    fn ui(&mut self, ui: &mut egui::Ui, size: [f32; 2]) -> egui::Response {
        Self::ui(self, ui, size.into())
    }
    fn play(&mut self) {
        Self::play(self);
    }
    fn pause(&mut self) {
        Self::pause(self);
    }
    fn stop(&mut self) {
        Self::stop(self);
    }
    fn position(&mut self) -> Option<f64> {
        Self::position(self)
    }
    fn seek(&mut self, seconds: f64) -> bool {
        Self::seek(self, seconds)
    }
}
