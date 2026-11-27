use eframe::egui;
use std::path::PathBuf;

type Error = Box<dyn std::error::Error + Send + Sync>;

#[cfg(feature = "native-macos")]
pub struct Player(egui_video::NativePlayer);

#[cfg(feature = "native-macos")]
impl Player {
    pub fn new(_: &egui::Context, path: PathBuf) -> Result<Self, Error> {
        let mut player = egui_video::NativePlayer::new(path)?;
        player.set_muted(true);
        Ok(Self(player))
    }

    pub fn play(&mut self) {
        self.0.play();
    }
    pub fn pause(&mut self) {
        self.0.pause();
    }
    pub fn seek(&mut self, seconds: f64) -> bool {
        self.0.seek(seconds)
    }
    pub fn ui(&mut self, ui: &mut egui::Ui, size: egui::Vec2) {
        // Keep image-oracle captures free of controls; the UI overlay is tested separately.
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        self.0.paint_at(ui, rect);
    }
    pub fn status(&mut self) -> (String, Option<f64>, bool) {
        (
            format!("{:?}", self.0.state()),
            self.0.position(),
            self.0.aspect_ratio().is_some(),
        )
    }
}

#[cfg(all(not(feature = "native-macos"), feature = "ffmpeg"))]
pub struct Player(egui_video::Player);

#[cfg(all(not(feature = "native-macos"), feature = "ffmpeg"))]
impl Player {
    pub fn new(ctx: &egui::Context, path: PathBuf) -> Result<Self, Error> {
        ffmpeg_next::init()?;
        let path = path
            .into_os_string()
            .into_string()
            .map_err(|_| "FFmpeg requires a UTF-8 path")?;
        // Screen capture only: deliberately do not open an SDL audio device.
        Ok(Self(egui_video::Player::new(ctx, &path)?))
    }

    pub fn play(&mut self) {
        use egui_video::PlayerState::*;
        match self.0.player_state.get_updated() {
            Paused => self.0.unpause(),
            Stopped | EndOfFile => self.0.start(),
            _ => (),
        }
    }
    pub fn pause(&mut self) {
        self.0.pause();
    }
    pub fn seek(&mut self, seconds: f64) -> bool {
        self.0.seek(seconds)
    }
    pub fn ui(&mut self, ui: &mut egui::Ui, size: egui::Vec2) {
        let response = self.0.ui(ui, size.into());
        if !ui.is_rect_visible(response.rect) {
            self.0.stop();
        }
    }
    pub fn status(&mut self) -> (String, Option<f64>, bool) {
        use egui_video::PlayerState::*;
        let state = match self.0.player_state.get_updated() {
            Seeking(_) => "Seeking",
            EndOfFile => "Ended",
            Playing => "Playing",
            Paused => "Paused",
            Stopped => "Stopped",
        };
        (
            state.into(),
            Some(self.0.position()),
            self.0.width != 0 && self.0.height != 0,
        )
    }
}

#[cfg(not(any(feature = "native-macos", feature = "ffmpeg")))]
compile_error!("Enable `ffmpeg` or `native-macos` for file-player-e2e");
