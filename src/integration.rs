//! Resources shared by players in one eframe app.

use crate::VideoPlayer;
use std::path::Path;

/// Setup or playback error from the selected backend.
#[derive(Debug)]
pub struct VideoError(String);

impl VideoError {
    fn from_display(error: impl std::fmt::Display) -> Self {
        Self(error.to_string())
    }
}

impl std::fmt::Display for VideoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for VideoError {}

/// Shared video resources for one eframe app. Construct and use on the UI thread.
pub struct VideoContext {
    ctx: egui::Context,
    backend: Backend,
}

#[allow(dead_code)] // Not every target has every backend (or even one).
enum Backend {
    #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
    AvFoundation,
    #[cfg(all(feature = "metal-import", target_os = "macos", target_arch = "aarch64"))]
    Metal(crate::metal_import::MetalVideo),
    // Shared by the context and its players so audio outlives registrations.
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
    Ffmpeg(std::rc::Rc<std::cell::RefCell<crate::AudioDevice>>),
    Unavailable,
}

impl VideoContext {
    /// Use the best available video backend with the renderer eframe already created.
    /// Missing/incompatible native texture import is not a setup error.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Result<Self, VideoError> {
        Self::select(cc, true)
    }

    /// Explicit AVFoundation CPU texture override for file-player and comparisons.
    #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
    #[doc(hidden)]
    pub fn cpu_textures(cc: &eframe::CreationContext<'_>) -> Result<Self, VideoError> {
        Self::select(cc, false)
    }

    #[allow(unused_variables)] // The renderer is only used by the Metal integration.
    fn select(cc: &eframe::CreationContext<'_>, allow_import: bool) -> Result<Self, VideoError> {
        let backend = Self::backend(cc, allow_import)?;
        Ok(Self {
            ctx: cc.egui_ctx.clone(),
            backend,
        })
    }

    fn backend(
        _cc: &eframe::CreationContext<'_>,
        _allow_import: bool,
    ) -> Result<Backend, VideoError> {
        #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
        {
            #[cfg(feature = "metal-import")]
            if _allow_import && _cc.wgpu_render_state.is_some() {
                match crate::metal_import::MetalVideo::new(
                    _cc.wgpu_render_state.as_ref(),
                    &_cc.egui_ctx,
                ) {
                    Ok(metal) => return Ok(Backend::Metal(metal)),
                    Err(error) => eprintln!("native-video: CPU fallback for session: {error}"),
                }
            }
            Ok(Backend::AvFoundation)
        }
        #[cfg(all(
            not(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64")),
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
            )
        ))]
        {
            crate::ffmpeg_next::init().map_err(VideoError::from_display)?;
            let audio = crate::sdl2::init()
                .and_then(|sdl| sdl.audio())
                .map_err(VideoError::from_display)?;
            let device = crate::init_audio_device(&audio).map_err(VideoError::from_display)?;
            Ok(Backend::Ffmpeg(std::rc::Rc::new(std::cell::RefCell::new(
                device,
            ))))
        }
        #[cfg(not(any(
            all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"),
            feature = "ffmpeg-linked",
            all(
                feature = "auto",
                any(
                    target_os = "linux",
                    target_os = "windows",
                    all(target_os = "macos", target_arch = "x86_64")
                )
            )
        )))]
        Err(VideoError(
            "no video backend enabled for this target".into(),
        ))
    }

    /// Open a private, library-owned copy of downloaded media bytes. Does not autoplay.
    pub fn from_bytes(&self, bytes: &[u8]) -> Result<EmbeddedPlayer, VideoError> {
        self.open(Source::Bytes(bytes))
    }

    /// Open a local media file. Does not autoplay.
    pub fn from_path(&self, path: impl AsRef<Path>) -> Result<EmbeddedPlayer, VideoError> {
        self.open(Source::Path(path.as_ref()))
    }

    /// Whether this context's backend can open HTTP(S) URLs directly.
    pub fn supports_http_streaming(&self) -> bool {
        match &self.backend {
            #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
            Backend::AvFoundation => true,
            #[cfg(all(feature = "metal-import", target_os = "macos", target_arch = "aarch64"))]
            Backend::Metal(_) => true,
            _ => false,
        }
    }

    /// Prepare playback of an HTTP(S) media URL without downloading it first.
    /// Currently supported by the Apple Silicon AVFoundation backend. No request is
    /// made until playback starts. The host is responsible for network/privacy policy
    /// and must use a different path if it requires whole-file hash verification.
    pub fn from_url(&self, url: &str) -> Result<EmbeddedPlayer, VideoError> {
        self.open(Source::Url(url))
    }

    /// Call once at the **start** of each `eframe::App::update`, even with no live
    /// players. This retires textures from previous submissions and requests
    /// further repaints while there is pending GPU work. A no-op for CPU playback.
    pub fn begin_frame(&self) {
        #[cfg(all(feature = "metal-import", target_os = "macos", target_arch = "aarch64"))]
        if let Backend::Metal(metal) = &self.backend {
            metal.poll(&self.ctx);
        }
    }

    #[cfg(all(feature = "metal-import", target_os = "macos", target_arch = "aarch64"))]
    #[doc(hidden)]
    pub fn metal_importer(&self) -> Option<&crate::metal_import::MetalVideo> {
        match &self.backend {
            Backend::Metal(metal) => Some(metal),
            _ => None,
        }
    }

    #[allow(unused_variables)]
    fn open(&self, source: Source<'_>) -> Result<EmbeddedPlayer, VideoError> {
        let _ = &self.ctx;
        match &self.backend {
            #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
            Backend::AvFoundation => self.open_apple(source, None, false),
            #[cfg(all(feature = "metal-import", target_os = "macos", target_arch = "aarch64"))]
            Backend::Metal(metal) => {
                self.open_apple(source, Some(std::rc::Rc::new(metal.clone())), false)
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
            Backend::Ffmpeg(audio) => {
                let player = match source {
                    Source::Path(path) => crate::FfmpegPlayer::new(
                        &self.ctx,
                        &path
                            .to_str()
                            .ok_or_else(|| VideoError("FFmpeg requires a UTF-8 path".into()))?
                            .to_owned(),
                    ),
                    Source::Bytes(bytes) => crate::FfmpegPlayer::new_from_bytes(&self.ctx, bytes),
                    Source::Url(_) => {
                        return Err(VideoError(
                            "HTTP streaming is unavailable on this backend".into(),
                        ));
                    }
                }
                .and_then(|player| player.with_audio(&mut audio.borrow_mut()))
                .map_err(VideoError::from_display)?;
                Ok(EmbeddedPlayer(Box::new(FfmpegPlayer {
                    player,
                    _audio: audio.clone(),
                })))
            }
            Backend::Unavailable => Err(VideoError(
                "no video backend enabled for this target".into(),
            )),
        }
    }

    #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
    fn open_apple(
        &self,
        source: Source<'_>,
        importer: Option<std::rc::Rc<dyn crate::NativeFrameImporter>>,
        strict: bool,
    ) -> Result<EmbeddedPlayer, VideoError> {
        let player = match source {
            Source::Path(path) => crate::AvFoundationPlayer::new(path),
            Source::Bytes(bytes) => crate::AvFoundationPlayer::new_from_bytes(bytes),
            Source::Url(url) => crate::AvFoundationPlayer::new_from_url(url),
        }
        .map_err(VideoError::from_display)?;
        let player = match importer {
            Some(importer) => player.with_frame_importer(importer),
            None => player,
        };
        let player = if strict {
            player.require_frame_import()
        } else {
            player
        };
        Ok(EmbeddedPlayer(Box::new(player)))
    }

    /// Benchmark-only: require native import when opening this file.
    #[cfg(all(feature = "metal-import", target_os = "macos", target_arch = "aarch64"))]
    #[doc(hidden)]
    pub fn from_path_with_required_import(
        &self,
        path: &Path,
    ) -> Result<EmbeddedPlayer, VideoError> {
        let metal = self
            .metal_importer()
            .ok_or_else(|| VideoError("Metal benchmark requires an importer".into()))?;
        self.open_apple(
            Source::Path(path),
            Some(std::rc::Rc::new(metal.clone())),
            true,
        )
    }
}

#[allow(dead_code)]
enum Source<'a> {
    Path(&'a Path),
    Bytes(&'a [u8]),
    Url(&'a str),
}

/// One embedded video. Stop it when it leaves the feed; drop it to release its media.
pub struct EmbeddedPlayer(Box<dyn EmbeddedBackend>);

impl EmbeddedPlayer {
    /// Intrinsic display dimensions in pixels, if a picture or metadata is available.
    /// AVFoundation reports these once a picture has been accepted during playback.
    pub fn dimensions(&self) -> Option<[u32; 2]> {
        self.0.dimensions()
    }

    /// Take the most recent playback error, if any. Opening errors are returned by the constructor.
    pub fn take_error(&mut self) -> Option<VideoError> {
        self.0.take_error()
    }

    #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
    #[doc(hidden)]
    pub fn avfoundation(&self) -> Option<&crate::AvFoundationPlayer> {
        self.0.avfoundation()
    }
}

impl VideoPlayer for EmbeddedPlayer {
    fn ui(&mut self, ui: &mut egui::Ui, size: [f32; 2]) -> egui::Response {
        self.0.video().ui(ui, size)
    }
    fn play(&mut self) {
        self.0.video().play();
    }
    fn pause(&mut self) {
        self.0.video().pause();
    }
    fn stop(&mut self) {
        self.0.video().stop();
    }
    fn position(&mut self) -> Option<f64> {
        self.0.video().position()
    }
    fn seek(&mut self, seconds: f64) -> bool {
        self.0.video().seek(seconds)
    }
}

trait EmbeddedBackend {
    fn video(&mut self) -> &mut dyn VideoPlayer;
    fn dimensions(&self) -> Option<[u32; 2]>;
    fn take_error(&mut self) -> Option<VideoError>;
    #[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
    fn avfoundation(&self) -> Option<&crate::AvFoundationPlayer> {
        None
    }
}

#[cfg(all(feature = "avfoundation", target_os = "macos", target_arch = "aarch64"))]
impl EmbeddedBackend for crate::AvFoundationPlayer {
    fn video(&mut self) -> &mut dyn VideoPlayer {
        self
    }
    fn dimensions(&self) -> Option<[u32; 2]> {
        Self::dimensions(self)
    }
    fn take_error(&mut self) -> Option<VideoError> {
        Self::take_error(self).map(VideoError::from_display)
    }
    fn avfoundation(&self) -> Option<&Self> {
        Some(self)
    }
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
struct FfmpegPlayer {
    player: crate::FfmpegPlayer,
    _audio: std::rc::Rc<std::cell::RefCell<crate::AudioDevice>>,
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
impl EmbeddedBackend for FfmpegPlayer {
    fn video(&mut self) -> &mut dyn VideoPlayer {
        &mut self.player
    }
    fn dimensions(&self) -> Option<[u32; 2]> {
        Some([self.player.width, self.player.height])
    }
    fn take_error(&mut self) -> Option<VideoError> {
        self.player.take_error().map(VideoError::from_display)
    }
}
