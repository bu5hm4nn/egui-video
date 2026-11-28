//! Apple Silicon macOS system playback through an ordinary egui texture.

mod controls;
mod frame;
#[cfg(feature = "native-frame-import")]
mod parity;
mod playback;
mod session;

use egui::{Color32, Rect, Response, Sense, Ui, Vec2};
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

// Private, opt-in plumbing for file-player. A lease identifies an egui User texture and
// the renderer owns registration, retirement and any GPU synchronization behind it.
#[cfg(feature = "native-frame-import")]
/// An owned registration of an externally provided egui texture.
pub trait NativeFrameTexture {
    /// User texture ID; the lease must defer external storage reuse until GPU completion.
    fn id(&self) -> egui::TextureId;
}

#[cfg(feature = "native-frame-import")]
/// Main-thread hook for the file-player experiment.
pub trait NativeFrameImporter {
    /// Import a fresh frame that passed the library's BGRA parity preflight.
    fn import(
        &self,
        pixel: &objc2_core_video::CVPixelBuffer,
        texture_limit: usize,
    ) -> NativeFrameImport;

    /// Terminal renderer failure, if known. CPU textures cannot revive a lost renderer.
    #[doc(hidden)]
    fn renderer_error(&self) -> Option<&'static str> {
        None
    }

    /// Fault injection for the private screen regression: model a silent experimental output.
    #[doc(hidden)]
    fn suppress_experimental_samples(&self) -> bool {
        false
    }
}

#[cfg(feature = "native-frame-import")]
/// Decision from the private renderer integration.
pub enum NativeFrameImport {
    /// Successfully registered the external picture.
    Imported(Box<dyn NativeFrameTexture>),
    /// This picture is still usable with the CPU converter (e.g. at lease saturation).
    UseCpuFrame,
    /// Discard this picture and retry with a fresh CPU-only AVPlayer output.
    RetryCpuOutput(&'static str),
    /// The renderer cannot present any texture; CPU conversion would not help.
    RendererUnavailable(&'static str),
}

#[cfg(feature = "native-frame-import")]
#[derive(Clone, Copy, Debug, Default)]
/// Frame decisions since the start of the current session. Not compositor counters.
pub struct NativeFrameStats {
    /// Successful CPU texture updates.
    pub cpu: u64,
    /// Successful external texture registrations.
    pub imported: u64,
    /// CPU updates in an import session, including after output renegotiation.
    pub fallback: u64,
    /// Explicit blank output events from AVFoundation.
    pub blank: u64,
    /// CPU-only AVPlayer video output replacements (at most one per session).
    pub output_retries: u64,
    /// Saved clock target for a position-preserving CPU output replacement.
    pub retry_target: Option<f64>,
    /// First accepted CPU picture after output replacement: (frame PTS, actual clock).
    pub first_retry_picture: Option<(f64, f64)>,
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
    #[cfg(feature = "native-frame-import")]
    importer: Option<std::rc::Rc<dyn NativeFrameImporter>>,
    #[cfg(feature = "native-frame-import")]
    require_import: bool,
    volume: f32,
    muted: bool,
    scrub: Option<f64>,
    queued_overlay_seek: Option<f64>,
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
            #[cfg(feature = "native-frame-import")]
            importer: None,
            #[cfg(feature = "native-frame-import")]
            require_import: false,
            volume: 1.0,
            muted: false,
            scrub: None,
            queued_overlay_seek: None,
            pending_error: None,
        })
    }

    /// File-player experiment. Set only before `play()` on a freshly created player.
    #[cfg(feature = "native-frame-import")]
    #[doc(hidden)]
    pub fn with_frame_importer(mut self, importer: std::rc::Rc<dyn NativeFrameImporter>) -> Self {
        assert!(self.session.is_none());
        self.importer = Some(importer);
        self
    }

    #[cfg(feature = "native-frame-import")]
    #[doc(hidden)]
    pub fn frame_stats(&self) -> NativeFrameStats {
        self.display.stats
    }

    /// Benchmark only: fail playback rather than converting on the CPU.
    #[cfg(feature = "native-frame-import")]
    #[doc(hidden)]
    pub fn require_frame_import(mut self) -> Self {
        assert!(self.session.is_none() && self.importer.is_some());
        self.require_import = true;
        self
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
                    Session::new(
                        &self.path,
                        self.mtm,
                        self.volume,
                        self.muted,
                        #[cfg(feature = "native-frame-import")]
                        self.importer.is_some(),
                        #[cfg(feature = "native-frame-import")]
                        self.require_import,
                    )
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

    fn visible(ui: &Ui, rect: Rect) -> bool {
        rect.is_positive()
            && rect.is_finite()
            && ui.is_rect_visible(rect)
            && ui.clip_rect().intersect(rect).is_positive()
    }

    fn picture(&mut self, ui: &Ui, rect: Rect) -> egui::Shape {
        self.update(ui.ctx());
        self.apply_queued_overlay_seek();
        let mut shapes = vec![egui::Shape::rect_filled(rect, 0.0, Color32::BLACK)];
        if let Some(mesh) = self.display.mesh(rect) {
            shapes.push(mesh.into());
        }
        egui::Shape::Vec(shapes)
    }

    /// Paint black letterboxing and a clipped video image within `rect`, using host-owned
    /// controls. Fully clipped/hidden UIs stop playback. Requests repaint as needed.
    pub fn paint_at(&mut self, ui: &Ui, rect: Rect) {
        if !Self::visible(ui, rect) {
            self.stop();
            return;
        }
        ui.painter()
            .with_clip_rect(rect)
            .add(self.picture(ui, rect));
    }

    /// Allocate a video region in egui points with playback controls over the picture.
    /// Returns the video region's response. For custom layout use [`Self::paint_at`].
    pub fn ui(&mut self, ui: &mut Ui, size: Vec2) -> Response {
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        if !Self::visible(ui, rect) {
            self.stop();
            return response;
        }
        let painter = ui.painter().with_clip_rect(rect);
        // Reserve paint order first, then handle controls before selecting the picture.
        // A stop or seek must not paint the previous texture in this pass.
        let picture = painter.add(egui::Shape::Noop);
        let mut overlay = ui.new_child(egui::UiBuilder::new().id_salt(response.id).max_rect(rect));
        overlay.set_clip_rect(painter.clip_rect());
        crate::overlay::render_ui(self, &mut overlay, &response);
        painter.set(picture, self.picture(ui, rect));
        response
    }

    fn release_session(&mut self) {
        autoreleasepool(|_| {
            self.session = None;
        });
        self.display = VideoDisplay::default();
        self.awaiting_frame = None;
        self.first_poll = None;
        self.scrub = None;
        self.queued_overlay_seek = None;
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
