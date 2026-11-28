use eframe::egui;
use std::path::PathBuf;

type Error = Box<dyn std::error::Error + Send + Sync>;

#[cfg(all(feature = "native-macos", feature = "wgpu"))]
#[derive(Clone, Copy, PartialEq)]
enum MetalCase {
    Import,
    FrameFallback,
    StartupRetry,
    Transition,
    MetadataRetry,
}

#[cfg(all(feature = "native-macos", feature = "wgpu"))]
struct Inject {
    metal: crate::native_metal::MetalVideo,
    case: MetalCase,
    switch: std::rc::Rc<std::cell::Cell<bool>>,
}

#[cfg(all(feature = "native-macos", feature = "wgpu"))]
impl egui_video::NativeFrameImporter for Inject {
    fn import(
        &self,
        pixel: &objc2_core_video::CVPixelBuffer,
        limit: usize,
    ) -> egui_video::NativeFrameImport {
        if self.switch.get() {
            return egui_video::NativeFrameImport::RetryCpuOutput(
                "e2e injected incompatible mapping after actual import",
            );
        }
        self.metal.import(
            pixel,
            if self.case == MetalCase::FrameFallback {
                1
            } else {
                limit
            },
        )
    }

    fn renderer_error(&self) -> Option<&'static str> {
        self.metal.renderer_error()
    }

    fn suppress_experimental_samples(&self) -> bool {
        self.case == MetalCase::StartupRetry
    }
}

#[cfg(feature = "native-macos")]
pub struct Player {
    native: egui_video::NativePlayer,
    #[cfg(all(feature = "native-macos", feature = "wgpu"))]
    metal: Option<crate::native_metal::MetalVideo>,
    #[cfg(all(feature = "native-macos", feature = "wgpu"))]
    case: Option<MetalCase>,
    #[cfg(all(feature = "native-macos", feature = "wgpu"))]
    switch: std::rc::Rc<std::cell::Cell<bool>>,
    #[cfg(all(feature = "native-macos", feature = "wgpu"))]
    switching_from: Option<f64>,
}

#[cfg(feature = "native-macos")]
impl Player {
    pub fn new(_cc: &eframe::CreationContext<'_>, path: PathBuf) -> Result<Self, Error> {
        let mut native = egui_video::NativePlayer::new(path)?;
        native.set_muted(true);
        #[cfg(all(feature = "native-macos", feature = "wgpu"))]
        let switch = std::rc::Rc::new(std::cell::Cell::new(false));
        #[cfg(all(feature = "native-macos", feature = "wgpu"))]
        let case = match std::env::var("EGUI_VIDEO_SCREEN_E2E_METAL").ok().as_deref() {
            Some("import") => Some(MetalCase::Import),
            Some("fallback") => Some(MetalCase::FrameFallback),
            Some("startup") => Some(MetalCase::StartupRetry),
            Some("transition") => Some(MetalCase::Transition),
            Some("metadata") => Some(MetalCase::MetadataRetry),
            None => None,
            Some(mode) => return Err(format!("unknown Metal test case: {mode}").into()),
        };
        #[cfg(all(feature = "native-macos", feature = "wgpu"))]
        let (native, metal) = if let Some(case) = case {
            let metal = crate::native_metal::MetalVideo::new(
                _cc.wgpu_render_state.as_ref(),
                &_cc.egui_ctx,
            )?;
            let native = native.with_frame_importer(std::rc::Rc::new(Inject {
                metal: metal.clone(),
                case,
                switch: switch.clone(),
            }));
            (native, Some(metal))
        } else {
            (native, None)
        };
        Ok(Self {
            native,
            #[cfg(all(feature = "native-macos", feature = "wgpu"))]
            metal,
            #[cfg(all(feature = "native-macos", feature = "wgpu"))]
            case,
            #[cfg(all(feature = "native-macos", feature = "wgpu"))]
            switch,
            #[cfg(all(feature = "native-macos", feature = "wgpu"))]
            switching_from: None,
        })
    }

    pub fn begin_update(&self, _ctx: &egui::Context) {
        #[cfg(all(feature = "native-macos", feature = "wgpu"))]
        if let Some(metal) = &self.metal {
            metal.poll(_ctx);
        }
    }

    pub fn play(&mut self) {
        self.native.play();
    }
    pub fn pause(&mut self) {
        self.native.pause();
    }
    pub fn seek(&mut self, seconds: f64) -> bool {
        self.native.seek(seconds)
    }
    pub fn ui(&mut self, ui: &mut egui::Ui, size: egui::Vec2) {
        // Keep image-oracle captures free of controls; the UI overlay is tested separately.
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        self.native.paint_at(ui, rect);
        #[cfg(all(feature = "native-macos", feature = "wgpu"))]
        if let Some(metal) = &self.metal {
            metal.wake_for_retirement(ui.ctx());
        }
    }
    #[cfg(all(feature = "native-macos", feature = "wgpu"))]
    pub fn force_output_retry(&mut self) -> bool {
        let stats = self.native.frame_stats();
        if self.case != Some(MetalCase::Transition)
            || self.switch.get()
            || stats.imported == 0
            || stats.cpu != 0
            || stats.output_retries != 0
            || self.native.state() != egui_video::NativePlaybackState::Playing
        {
            return false;
        }
        let Some(position) = self.native.position().filter(|position| *position >= 1.0) else {
            return false;
        };
        self.switching_from = Some(position);
        self.switch.set(true);
        true
    }

    pub fn status(&mut self) -> (String, Option<f64>, bool) {
        #[cfg(all(feature = "native-macos", feature = "wgpu"))]
        if let (Some(metal), Some(case)) = (&self.metal, self.case) {
            let stats = self.native.frame_stats();
            let picture = self.native.aspect_ratio().is_some();
            if let Some(before) = self.switching_from {
                let state = self.native.state();
                let clock_ok = self
                    .native
                    .position()
                    .is_some_and(|after| (before..before + 2.0).contains(&after));
                if !clock_ok
                    || state != egui_video::NativePlaybackState::Playing
                    || !self.native.is_muted()
                {
                    eprintln!("native-video e2e clock/state: before={before:?} after={:?} state={state:?} counters={stats:?}", self.native.position());
                    return ("Failed".into(), None, false);
                }
                if stats.cpu == 0 || metal.has_live_frames() {
                    return ("Switching".into(), self.native.position(), false);
                }
                // Check the first accepted CPU texture, not a later capture or the
                // requested position reported while the restore seek is pending.
                let first_picture_ok = stats
                    .retry_target
                    .zip(stats.first_retry_picture)
                    .is_some_and(|(target, (pts, actual))| {
                        (before..before + 0.5).contains(&target)
                            && ((target - 0.070)..=(target + 0.35)).contains(&pts)
                            && ((target - 0.010)..=(target + 0.35)).contains(&actual)
                    });
                if stats.imported == 0 || stats.output_retries != 1 || !first_picture_ok {
                    eprintln!("native-video e2e first CPU picture mismatch: before={before}, counters={stats:?}");
                    return ("Failed".into(), None, false);
                }
                eprintln!(
                    "native-video e2e first CPU picture: target={:?} (PTS, actual clock)={:?}",
                    stats.retry_target, stats.first_retry_picture
                );
                self.switching_from = None;
            }
            let wrong = match case {
                MetalCase::Import | MetalCase::Transition if !self.switch.get() => {
                    stats.imported == 0
                        || stats.cpu != 0
                        || stats.fallback != 0
                        || stats.output_retries != 0
                }
                MetalCase::FrameFallback => {
                    stats.imported != 0
                        || stats.cpu == 0
                        || stats.cpu != stats.fallback
                        || stats.output_retries != 0
                }
                MetalCase::StartupRetry | MetalCase::MetadataRetry => {
                    stats.imported != 0
                        || stats.cpu == 0
                        || stats.cpu != stats.fallback
                        || stats.output_retries != 1
                }
                MetalCase::Transition => {
                    stats.imported == 0
                        || stats.cpu == 0
                        || stats.cpu != stats.fallback
                        || stats.output_retries != 1
                }
                MetalCase::Import => true,
            };
            if picture && wrong {
                eprintln!("native-video e2e unexpected counters: {stats:?}");
                metal.print_diagnostics();
                return ("Failed".into(), None, false);
            }
            if self.native.state() == egui_video::NativePlaybackState::Stopped
                && metal.has_live_frames()
            {
                // The clipped stop retires in the following update. Wait for its
                // nonblocking completion before acknowledging Stopped to the oracle.
                return ("Draining".into(), None, false);
            }
        }
        (
            format!("{:?}", self.native.state()),
            self.native.position(),
            self.native.aspect_ratio().is_some(),
        )
    }
}

#[cfg(all(not(feature = "native-macos"), feature = "ffmpeg"))]
pub struct Player(egui_video::Player);

#[cfg(all(not(feature = "native-macos"), feature = "ffmpeg"))]
impl Player {
    pub fn new(cc: &eframe::CreationContext<'_>, path: PathBuf) -> Result<Self, Error> {
        ffmpeg_next::init()?;
        let path = path
            .into_os_string()
            .into_string()
            .map_err(|_| "FFmpeg requires a UTF-8 path")?;
        // Screen capture only: deliberately do not open an SDL audio device.
        Ok(Self(egui_video::Player::new(&cc.egui_ctx, &path)?))
    }

    pub fn begin_update(&self, _: &egui::Context) {}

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
