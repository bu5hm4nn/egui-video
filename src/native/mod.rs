//! Apple Silicon macOS system playback through an ordinary egui texture.

mod frame;
mod playback;
mod session;

use egui::{Color32, Rect, Response, Sense, Slider, Ui, Vec2};
use objc2::{rc::autoreleasepool, MainThreadMarker};
use playback::{FrameWait, VideoDisplay};
use session::Session;
use std::{
    fmt,
    path::{Path, PathBuf},
    time::Instant,
};

/// A native playback error suitable for displaying alongside the host's fallback link.
#[derive(Debug)]
pub struct NativeVideoError(String);

impl fmt::Display for NativeVideoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NativeVideoError {}

fn error(message: impl Into<String>) -> NativeVideoError {
    NativeVideoError(message.into())
}

/// The current state of a [`NativePlayer`], updated when the visible player is painted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativePlaybackState {
    /// No attached player or video texture.
    Stopped,
    /// Opening the local file and waiting for the first frame.
    Loading,
    /// AVPlayer is playing or waiting to play.
    Playing,
    /// AVPlayer is paused; the last frame is retained.
    Paused,
    /// Waiting for the latest seek and a frame on its new timeline.
    Seeking,
    /// Playback ended; `play` will replay from the start.
    Ended,
    /// Unrecoverable error. The host should offer its own fallback.
    Failed,
}

/// Main-thread-only local video player. AVPlayer owns audio, seeking, and the media clock.
///
/// Use [`Self::ui`] or [`Self::paint_at`] each visible UI pass. Both stop the player when
/// the video rectangle is fully clipped. If the host *omits* the widget (collapsed, hidden,
/// virtualized, etc.), it must call [`Self::stop`] or drop the player itself.
pub struct NativePlayer {
    mtm: MainThreadMarker,
    path: PathBuf,
    session: Option<Session>,
    #[cfg(feature = "from_bytes")]
    temp_file: Option<tempfile::NamedTempFile>,
    state: NativePlaybackState,
    wants_playing: bool,
    awaiting_frame: Option<FrameWait>,
    first_poll: Option<Instant>,
    display: VideoDisplay,
    volume: f32,
    muted: bool,
    scrub: Option<f64>,
    pending_error: Option<NativeVideoError>,
}

impl NativePlayer {
    /// Prepare a local, downloaded file. Does not attach AVPlayer or start playback yet.
    /// Call on the macOS main thread. The caller must keep the file available for the
    /// player's lifetime, including across stops/replays. URLs are not accepted.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, NativeVideoError> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| error("NativePlayer must be created on the macOS main thread"))?;
        let path = path
            .as_ref()
            .canonicalize()
            .map_err(|e| error(format!("Cannot open local video file: {e}")))?;
        if !path.is_file() {
            return Err(error("NativePlayer requires a local regular file"));
        }
        Ok(Self {
            mtm,
            path,
            session: None,
            #[cfg(feature = "from_bytes")]
            temp_file: None,
            state: NativePlaybackState::Stopped,
            wants_playing: false,
            awaiting_frame: None,
            first_poll: None,
            display: VideoDisplay::default(),
            volume: 1.0,
            muted: false,
            scrub: None,
            pending_error: None,
        })
    }

    /// Write already downloaded MP4 bytes to a private temporary file, removed on failure
    /// or drop. The file is retained across `stop` so the same player can be replayed.
    /// Available with `from_bytes`; use `new` if the host already has a suitable local file.
    #[cfg(feature = "from_bytes")]
    pub fn new_from_bytes(bytes: &[u8]) -> Result<Self, NativeVideoError> {
        use std::io::Write;
        MainThreadMarker::new()
            .ok_or_else(|| error("NativePlayer must be created on the macOS main thread"))?;
        let mut file = tempfile::Builder::new()
            .prefix("egui-video-")
            .suffix(".mp4")
            .tempfile()
            .map_err(|e| error(format!("Cannot create private video file: {e}")))?;
        file.write_all(bytes)
            .map_err(|e| error(format!("Cannot write private video file: {e}")))?;
        let mut player = Self::new(file.path())?;
        player.temp_file = Some(file);
        Ok(player)
    }

    /// Start, resume, or replay. A failed player is terminal and will not retry.
    /// Call from the visible UI, then continue painting to drive frame delivery.
    pub fn play(&mut self) {
        if self.state == NativePlaybackState::Failed {
            return;
        }
        self.wants_playing = true;
        if let Some(wait) = &mut self.awaiting_frame {
            wait.set_playing(true, Instant::now());
        }
        match self.state {
            NativePlaybackState::Stopped | NativePlaybackState::Ended => {
                // A new timeline for replay; no retained end texture or pending callbacks.
                self.release_session();
                match autoreleasepool(|_| {
                    Session::new(&self.path, self.mtm, self.volume, self.muted)
                }) {
                    Ok(session) => {
                        self.session = Some(session);
                        self.state = NativePlaybackState::Loading;
                        self.awaiting_frame = Some(FrameWait::startup(Instant::now()));
                    }
                    Err(err) => self.fail(err),
                }
            }
            NativePlaybackState::Paused => {
                self.state = NativePlaybackState::Playing;
                if let Some(session) = &mut self.session {
                    session.wants_playing(true);
                }
            }
            _ => {}
        }
    }

    /// Pause sound/playback immediately, keeping the last frame. During opening or a seek,
    /// the player can still acquire a frame at the paused position. The startup deadline
    /// is suspended while paused, including if the video starts later in the timeline.
    pub fn pause(&mut self) {
        self.wants_playing = false;
        if let Some(wait) = &mut self.awaiting_frame {
            wait.set_playing(false, Instant::now());
        }
        if let Some(session) = &mut self.session {
            session.wants_playing(false);
        }
        if self.state == NativePlaybackState::Playing {
            self.state = NativePlaybackState::Paused;
        }
    }

    /// Stop and release AVPlayer, its item/output, and the full-size texture. Next play
    /// begins at zero. Idempotent; volume, mute, and the local source are kept for replay.
    pub fn stop(&mut self) {
        self.wants_playing = false;
        self.release_session();
        if self.state != NativePlaybackState::Failed {
            self.state = NativePlaybackState::Stopped;
        }
    }

    /// Seek to seconds from the start, clamped to the duration. Returns false if the
    /// item is not ready or seconds is not finite. A newer seek supersedes an older one.
    pub fn seek(&mut self, seconds: f64) -> bool {
        if !seconds.is_finite()
            || matches!(
                self.state,
                NativePlaybackState::Stopped
                    | NativePlaybackState::Loading
                    | NativePlaybackState::Failed
            )
        {
            return false;
        }
        let Some(duration) = self.duration() else {
            return false;
        };
        let session = self.session.as_mut().unwrap();
        autoreleasepool(|_| session.seek(seconds.clamp(0.0, duration), seconds >= duration));
        self.state = NativePlaybackState::Seeking;
        self.awaiting_frame = Some(FrameWait::Required(Instant::now()));
        self.display.blank();
        true
    }

    /// Current playback state. See [`NativePlaybackState`].
    pub fn state(&self) -> NativePlaybackState {
        self.state
    }

    /// Current item time in seconds, or the requested seek position while seeking.
    pub fn position(&self) -> Option<f64> {
        self.session.as_ref()?.position()
    }

    /// Duration in seconds, once known.
    pub fn duration(&self) -> Option<f64> {
        self.session.as_ref()?.duration()
    }

    /// Width divided by height after applying the track's transform and display aspect.
    /// Available after the first frame and reset by stop.
    pub fn aspect_ratio(&self) -> Option<f32> {
        self.display.aspect_ratio()
    }

    /// AVPlayer volume (0–1), independent of mute.
    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Set AVPlayer volume (clamped to 0–1; non-finite input is ignored).
    pub fn set_volume(&mut self, volume: f32) {
        if volume.is_finite() {
            self.volume = volume.clamp(0.0, 1.0);
            if let Some(session) = &self.session {
                session.set_volume(self.volume);
            }
        }
    }

    /// Whether AVPlayer is muted.
    pub fn is_muted(&self) -> bool {
        self.muted
    }

    /// Set AVPlayer mute without losing the configured volume.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(session) = &self.session {
            session.set_muted(muted);
        }
    }

    /// Take the terminal playback error once. No logging, remote loading, or backend
    /// fallback is performed. The host can persist/display the error and offer its link.
    /// Construction errors are returned directly instead.
    pub fn take_error(&mut self) -> Option<NativeVideoError> {
        self.pending_error.take()
    }

    /// Paint black letterboxing and a clipped video image within `rect`, using host-owned
    /// controls. Fully clipped/hidden UIs stop playback. Requests repaint as needed.
    pub fn paint_at(&mut self, ui: &Ui, rect: Rect) {
        if !rect.is_positive()
            || !rect.is_finite()
            || !ui.is_rect_visible(rect)
            || !ui.clip_rect().intersect(rect).is_positive()
        {
            self.stop();
            return;
        }
        self.update(ui.ctx());
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, 0.0, Color32::BLACK);
        self.display.paint(&painter, rect);
    }

    /// Allocate a video region in egui points and add simple playback controls below it.
    /// Returns the video region's response. For custom layout use [`Self::paint_at`].
    pub fn ui(&mut self, ui: &mut Ui, size: Vec2) -> Response {
        let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
        // Process controls before drawing, so a stop or seek can't paint the old image
        // on the same pass. Do not offer Play for an offscreen video.
        if rect.is_positive()
            && rect.is_finite()
            && ui.is_rect_visible(rect)
            && ui.clip_rect().intersect(rect).is_positive()
        {
            self.controls(ui);
        }
        self.paint_at(ui, rect);
        response
    }

    fn controls(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            let failed = self.state == NativePlaybackState::Failed;
            let label = if self.wants_playing {
                "Pause"
            } else if self.state == NativePlaybackState::Ended {
                "Replay"
            } else {
                "Play"
            };
            if ui.add_enabled(!failed, egui::Button::new(label)).clicked() {
                if self.wants_playing {
                    self.pause();
                } else {
                    self.play();
                }
            }
            if ui
                .add_enabled(self.session.is_some(), egui::Button::new("Stop"))
                .clicked()
            {
                self.stop();
            }
            let mut muted = self.muted;
            if ui.checkbox(&mut muted, "Mute").changed() {
                self.set_muted(muted);
            }
            let mut volume = self.volume;
            if ui
                .add(Slider::new(&mut volume, 0.0..=1.0).text("Volume"))
                .changed()
            {
                self.set_volume(volume);
            }
        });
        if let (Some(duration), Some(position)) = (self.duration(), self.position()) {
            let mut value = self.scrub.unwrap_or(position);
            let slider = ui.add_enabled(
                self.state != NativePlaybackState::Loading,
                Slider::new(&mut value, 0.0..=duration).suffix(" s"),
            );
            if slider.dragged() {
                self.scrub = Some(value);
            } else if slider.drag_stopped() || slider.changed() {
                self.scrub = None;
                self.seek(value);
            }
        }
        match self.state {
            NativePlaybackState::Loading => {
                ui.label("Opening video…");
            }
            NativePlaybackState::Seeking => {
                ui.label("Seeking…");
            }
            NativePlaybackState::Failed => {
                ui.label("Video unavailable");
            }
            _ => {}
        }
    }

    fn release_session(&mut self) {
        autoreleasepool(|_| {
            self.session = None;
        });
        self.display = VideoDisplay::default();
        self.awaiting_frame = None;
        self.first_poll = None;
        self.scrub = None;
    }

    fn fail(&mut self, err: NativeVideoError) {
        self.stop();
        #[cfg(feature = "from_bytes")]
        {
            self.temp_file = None;
        }
        self.state = NativePlaybackState::Failed;
        self.pending_error = Some(err);
    }
}

impl Drop for NativePlayer {
    fn drop(&mut self) {
        self.stop();
    }
}
