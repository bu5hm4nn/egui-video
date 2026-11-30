//! Apple Silicon macOS system playback through an ordinary egui texture.

mod controls;
mod frame;
mod parity;
mod playback;
mod session;

use egui::{Color32, Rect, Response, Sense, Ui, Vec2};
use objc2::{
    rc::{autoreleasepool, Retained},
    MainThreadMarker,
};
use objc2_foundation::{NSString, NSURL};
use playback::{FrameWait, VideoDisplay};
use session::Session;
use std::{ffi::CString, fmt, os::unix::ffi::OsStrExt, path::Path, ptr::NonNull, time::Instant};

/// A native playback error suitable for displaying alongside the host's fallback link.
#[derive(Debug)]
pub struct AvFoundationError(String);

impl fmt::Display for AvFoundationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for AvFoundationError {}

fn error(message: impl Into<String>) -> AvFoundationError {
    AvFoundationError(message.into())
}

/// The current state of a [`AvFoundationPlayer`], updated when the visible player is painted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvFoundationPlaybackState {
    /// No attached player or video texture.
    Stopped,
    /// Opening the media and waiting for the first frame.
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
/// An owned registration of an externally provided egui texture.
pub trait NativeFrameTexture {
    /// User texture ID; the lease must defer external storage reuse until GPU completion.
    fn id(&self) -> egui::TextureId;
}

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

/// Main-thread-only video player. AVPlayer owns I/O, audio, seeking, and the media clock.
///
/// Use [`Self::ui`] or [`Self::paint_at`] each visible UI pass. Both stop the player when
/// the video rectangle is fully clipped. If the host *omits* the widget (collapsed, hidden,
/// virtualized, etc.), it must call [`Self::stop`] or drop the player itself.
pub struct AvFoundationPlayer {
    mtm: MainThreadMarker,
    url: Retained<NSURL>,
    session: Option<Session>,
    #[cfg(feature = "from_bytes")]
    temp_file: Option<tempfile::NamedTempFile>,
    state: AvFoundationPlaybackState,
    wants_playing: bool,
    awaiting_frame: Option<FrameWait>,
    first_poll: Option<Instant>,
    display: VideoDisplay,
    importer: Option<std::rc::Rc<dyn NativeFrameImporter>>,
    require_import: bool,
    volume: f32,
    muted: bool,
    scrub: Option<f64>,
    queued_overlay_seek: Option<f64>,
    pending_error: Option<AvFoundationError>,
}

impl AvFoundationPlayer {
    /// Prepare a local, downloaded file. Does not attach AVPlayer or start playback yet.
    /// Call on the macOS main thread. The caller must keep the file available for the
    /// player's lifetime, including across stops/replays. URLs are not accepted.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, AvFoundationError> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| error("AvFoundationPlayer must be created on the macOS main thread"))?;
        let path = path
            .as_ref()
            .canonicalize()
            .map_err(|e| error(format!("Cannot open local video file: {e}")))?;
        if !path.is_file() {
            return Err(error("AvFoundationPlayer requires a local regular file"));
        }
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| error("Invalid local video path"))?;
        // SAFETY: NSURL consumes a NUL-terminated filesystem representation.
        let url = unsafe {
            NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
                NonNull::from(path.as_c_str()).cast(),
                false,
                None,
            )
        };
        Ok(Self::with_url(mtm, url))
    }

    /// Prepare remote media at an absolute HTTP(S) URL without user information.
    /// Call on the macOS main thread. No network requests are made until [`Self::play`].
    /// AVPlayer manages buffering and range requests; the host must decide whether
    /// contacting the server is allowed. This does not verify the media's hash.
    pub fn new_from_url(url: &str) -> Result<Self, AvFoundationError> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| error("AvFoundationPlayer must be created on the macOS main thread"))?;
        let url = NSURL::URLWithString(&NSString::from_str(url))
            .filter(|url| {
                url.scheme().is_some_and(|scheme| {
                    let scheme = scheme.to_string();
                    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
                }) && url.host().is_some_and(|host| !host.is_empty())
                    && url.user().is_none()
                    && url.password().is_none()
            })
            .ok_or_else(|| error("Expected an absolute HTTP(S) video URL without credentials"))?;
        Ok(Self::with_url(mtm, url))
    }

    fn with_url(mtm: MainThreadMarker, url: Retained<NSURL>) -> Self {
        Self {
            mtm,
            url,
            session: None,
            #[cfg(feature = "from_bytes")]
            temp_file: None,
            state: AvFoundationPlaybackState::Stopped,
            wants_playing: false,
            awaiting_frame: None,
            first_poll: None,
            display: VideoDisplay::default(),
            importer: None,
            require_import: false,
            volume: 1.0,
            muted: false,
            scrub: None,
            queued_overlay_seek: None,
            pending_error: None,
        }
    }

    /// File-player experiment. Set only before `play()` on a freshly created player.
    #[doc(hidden)]
    pub fn with_frame_importer(mut self, importer: std::rc::Rc<dyn NativeFrameImporter>) -> Self {
        assert!(self.session.is_none());
        self.importer = Some(importer);
        self
    }

    #[doc(hidden)]
    pub fn frame_stats(&self) -> NativeFrameStats {
        self.display.stats
    }

    /// Benchmark only: fail playback rather than converting on the CPU.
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
    pub fn new_from_bytes(bytes: &[u8]) -> Result<Self, AvFoundationError> {
        use std::io::Write;
        MainThreadMarker::new()
            .ok_or_else(|| error("AvFoundationPlayer must be created on the macOS main thread"))?;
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
        if self.state == AvFoundationPlaybackState::Failed {
            return;
        }
        self.wants_playing = true;
        if let Some(wait) = &mut self.awaiting_frame {
            wait.set_playing(true, Instant::now());
        }
        match self.state {
            AvFoundationPlaybackState::Stopped | AvFoundationPlaybackState::Ended => {
                // A new timeline for replay; no retained end texture or pending callbacks.
                self.release_session();
                self.session = Some(autoreleasepool(|_| {
                    Session::new(
                        &self.url,
                        self.mtm,
                        self.volume,
                        self.muted,
                        self.importer.is_some(),
                        self.require_import,
                    )
                }));
                self.state = AvFoundationPlaybackState::Loading;
                self.awaiting_frame = Some(FrameWait::startup(Instant::now()));
            }
            AvFoundationPlaybackState::Paused => {
                self.state = AvFoundationPlaybackState::Playing;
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
        if self.state == AvFoundationPlaybackState::Playing {
            self.state = AvFoundationPlaybackState::Paused;
        }
    }

    /// Stop and release AVPlayer, its item/output, and the full-size texture. Next play
    /// begins at zero. Idempotent; volume, mute, and the local source are kept for replay.
    pub fn stop(&mut self) {
        self.wants_playing = false;
        self.release_session();
        if self.state != AvFoundationPlaybackState::Failed {
            self.state = AvFoundationPlaybackState::Stopped;
        }
    }

    /// Seek to seconds from the start, clamped to the duration. Returns false if the
    /// item is not ready or seconds is not finite. A newer seek supersedes an older one.
    pub fn seek(&mut self, seconds: f64) -> bool {
        if !seconds.is_finite()
            || matches!(
                self.state,
                AvFoundationPlaybackState::Stopped
                    | AvFoundationPlaybackState::Loading
                    | AvFoundationPlaybackState::Failed
            )
        {
            return false;
        }
        let Some(duration) = self.duration() else {
            return false;
        };
        let session = self.session.as_mut().unwrap();
        autoreleasepool(|_| session.seek(seconds.clamp(0.0, duration), seconds >= duration));
        self.state = AvFoundationPlaybackState::Seeking;
        self.awaiting_frame = Some(FrameWait::Required(Instant::now()));
        self.display.blank();
        true
    }

    /// Current playback state. See [`AvFoundationPlaybackState`].
    pub fn state(&self) -> AvFoundationPlaybackState {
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

    /// Intrinsic display dimensions in pixels, after orientation and aperture correction.
    pub fn dimensions(&self) -> Option<[u32; 2]> {
        self.display.dimensions()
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
    pub fn take_error(&mut self) -> Option<AvFoundationError> {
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

    fn fail(&mut self, err: AvFoundationError) {
        self.stop();
        #[cfg(feature = "from_bytes")]
        {
            self.temp_file = None;
        }
        self.state = AvFoundationPlaybackState::Failed;
        self.pending_error = Some(err);
    }
}

impl Drop for AvFoundationPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}
