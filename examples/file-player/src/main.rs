#[cfg(feature = "diagnostics")]
mod bench;
mod cli;
#[cfg(feature = "feed-fixture")]
mod feed;

use cli::{Command, Mode, Options};
use eframe::{egui, glow, NativeOptions};
use egui::{
    vec2, Align, CentralPanel, Context, Layout, Response, Sense, TopBottomPanel, Ui, UiBuilder,
    Vec2,
};
use egui_video::{AudioDevice, Player, PlayerState};
use std::io;
#[cfg(feature = "diagnostics")]
use std::{cell::Cell, rc::Rc};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = match cli::parse(std::env::args_os().skip(1)) {
        Ok(Command::Help) => {
            println!("{}", cli::HELP);
            return Ok(());
        }
        Ok(Command::Run(options)) => options,
        Err(error) => return Err(format!("{error}\n\n{}", cli::HELP).into()),
    };
    options.check_features()?;
    let mode = options.mode;
    let fixed_size = options.video_size.map(|[w, h]| vec2(w as f32, h as f32));
    let (title, window_size) = match mode {
        #[cfg(feature = "diagnostics")]
        Mode::Bench => {
            let path = options
                .path
                .as_ref()
                .expect("CLI requires a benchmark path");
            if !std::fs::metadata(path)
                .map_err(|e| io::Error::other(format!("{path}: {e}")))?
                .is_file()
            {
                return Err("--bench requires a local video file".into());
            }
            (
                "file-player benchmark",
                fixed_size.unwrap_or(bench::DEFAULT_SIZE),
            )
        }
        #[cfg(not(feature = "diagnostics"))]
        Mode::Bench => unreachable!("benchmark feature checked by the CLI"),
        Mode::Feed => ("file-player feed fixture", vec2(768.0, 640.0)),
        Mode::Player => (
            "file-player",
            fixed_size.map_or(vec2(960.0, 720.0), |size| size + vec2(16.0, 120.0)),
        ),
    };

    ffmpeg_next::init()?;
    #[cfg(feature = "diagnostics")]
    let outcome = Rc::new(Cell::new(None));
    #[cfg(feature = "diagnostics")]
    let app_outcome = outcome.clone();
    eframe::run_native(
        title,
        NativeOptions {
            renderer: eframe::Renderer::Glow,
            vsync: true,
            viewport: egui::ViewportBuilder::default()
                .with_inner_size(window_size)
                .with_resizable(mode != Mode::Bench),
            ..Default::default()
        },
        Box::new(move |cc| {
            Ok(Box::new(App::new(
                cc,
                options,
                fixed_size,
                #[cfg(feature = "diagnostics")]
                app_outcome,
            )?))
        }),
    )?;
    #[cfg(feature = "diagnostics")]
    if mode == Mode::Bench {
        outcome
            .take()
            .ok_or("Benchmark window closed before a report was available")??;
    }
    Ok(())
}

struct App {
    mode: Mode,
    fixed_size: Option<Vec2>,
    media_path: String,
    session: Option<Session>,
    audio: sdl2::AudioSubsystem,
    #[cfg(feature = "gpu-glow")]
    video_renderer: Option<egui_video::GlowVideoRenderer>,
    #[cfg(feature = "diagnostics")]
    bench: Option<bench::Benchmark>,
    pending_start: Option<PendingStart>,
    load_error: Option<String>,
}

enum PendingStart {
    Autoplay,
    #[cfg(feature = "diagnostics")]
    Benchmark {
        outcome: bench::Outcome,
        window: std::ops::Range<i64>,
    },
}

struct Session {
    media: Media,
    // Drop the players before the mixer. Reopening on Load also removes old mixer streams.
    _audio_device: AudioDevice,
}

enum Media {
    Clip(Box<Player>),
    #[cfg(feature = "feed-fixture")]
    Feed(feed::Feed),
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        options: Options,
        fixed_size: Option<Vec2>,
        #[cfg(feature = "diagnostics")] outcome: bench::Outcome,
    ) -> io::Result<Self> {
        let gl = cc
            .gl
            .as_ref()
            .ok_or_else(|| io::Error::other("eframe did not supply a Glow context"))?;
        let audio = sdl2::init()
            .and_then(|sdl| sdl.audio())
            .map_err(io::Error::other)?;
        #[cfg(feature = "diagnostics")]
        let bench_window = options.bench_window.unwrap_or(5_000..25_000);
        #[cfg(feature = "diagnostics")]
        if options.mode == Mode::Bench {
            bench::print_context(gl, options.renderer, &bench_window);
        }
        #[cfg(feature = "gpu-glow")]
        let video_renderer = if options.renderer == cli::Renderer::Gpu {
            // SAFETY: eframe invokes the app creator with its Glow context current.
            match unsafe { egui_video::GlowVideoRenderer::install(&cc.egui_ctx, gl) } {
                Ok(renderer) => Some(renderer),
                Err(error) => {
                    eprintln!("GPU video unavailable: {error:#}; using CPU video on Glow");
                    None
                }
            }
        } else {
            None
        };

        let mut app = Self {
            mode: options.mode,
            fixed_size,
            media_path: options.path.clone().unwrap_or_default(),
            session: None,
            audio,
            #[cfg(feature = "gpu-glow")]
            video_renderer,
            #[cfg(feature = "diagnostics")]
            bench: None,
            pending_start: None,
            load_error: None,
        };
        if let Some(path) = options.path {
            if let Err(error) = app.load(&cc.egui_ctx, &path) {
                // eframe will not call App::on_exit if the app creator fails.
                app.close(Some(gl));
                return Err(error);
            }
            app.pending_start = match app.mode {
                #[cfg(feature = "diagnostics")]
                Mode::Bench => Some(PendingStart::Benchmark {
                    outcome,
                    window: bench_window,
                }),
                #[cfg(not(feature = "diagnostics"))]
                Mode::Bench => unreachable!("benchmark feature checked by the CLI"),
                Mode::Player => Some(PendingStart::Autoplay),
                Mode::Feed => None,
            };
        }
        Ok(app)
    }

    fn load(&mut self, ctx: &Context, path: &String) -> io::Result<()> {
        self.pending_start = None;
        self.session = None;
        let mut audio = egui_video::init_audio_device(&self.audio)
            .map_err(|e| io::Error::other(format!("Unable to open SDL audio device: {e}")))?;
        let load_error = |e| io::Error::other(format!("Failed to load {path}: {e}"));
        let media = match self.mode {
            Mode::Player | Mode::Bench => {
                let player = Player::new(ctx, path)
                    .and_then(|player| player.with_audio(&mut audio))
                    .map_err(load_error)?;
                Media::Clip(Box::new(player))
            }
            Mode::Feed => {
                #[cfg(feature = "feed-fixture")]
                {
                    let bytes = std::fs::read(path)
                        .map_err(|e| io::Error::other(format!("Failed to read {path}: {e}")))?;
                    Media::Feed(feed::Feed::new(|slot| {
                        Player::new_from_bytes(ctx, &bytes)
                            .and_then(|player| player.with_audio(&mut audio))
                            .map_err(|e| {
                                io::Error::other(format!(
                                    "Failed to load {path} from bytes (feed slot {slot}): {e}"
                                ))
                            })
                    })?)
                }
                #[cfg(not(feature = "feed-fixture"))]
                return Err(io::Error::other("Feed fixture support is not compiled in"));
            }
        };
        self.session = Some(Session {
            media,
            _audio_device: audio,
        });
        Ok(())
    }

    fn close(&mut self, _gl: Option<&glow::Context>) {
        self.session = None;
        #[cfg(feature = "gpu-glow")]
        if let (Some(renderer), Some(gl)) = (self.video_renderer.take(), _gl) {
            // SAFETY: eframe has made this same context current for on_exit (or app creation failed).
            unsafe { renderer.shutdown(gl) };
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let mut load = false;
        ui.horizontal(|ui| {
            if ui.button("Browse…").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Videos", &["mp4", "mkv", "gif", "webm", "mov"])
                    .pick_file()
                {
                    self.media_path = path.to_string_lossy().into_owned();
                }
            }
            load = ui
                .add_enabled(
                    !self.media_path.trim().is_empty(),
                    egui::Button::new("Load"),
                )
                .clicked();
            if ui
                .add_enabled(
                    self.session.is_some() || self.load_error.is_some(),
                    egui::Button::new("Clear"),
                )
                .clicked()
            {
                self.pending_start = None;
                self.session = None;
                self.load_error = None;
            }
        });
        let path_edit = ui.add(
            egui::TextEdit::singleline(&mut self.media_path)
                .hint_text("Video path")
                .desired_width(ui.available_width()),
        );
        if load || (path_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
            let path = self.media_path.trim().trim_matches('"').to_owned();
            self.load_error = self.load(ui.ctx(), &path).err().map(|e| e.to_string());
        }
        if let Some(error) = &self.load_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(Session {
            media: Media::Clip(player),
            ..
        }) = self.session.as_mut()
        {
            controls(ui, player);
            let renderer = effective_renderer(player);
            ui.label(format!(
                "{} · {}×{} · {:.2} fps · {} on Glow",
                player.duration_text(),
                player.width,
                player.height,
                player.framerate,
                renderer
            ));
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        if self.pending_start.is_some() {
            // eframe shows the window after its first render. Starting earlier pulls
            // the platform's initial window/display setup into the playback timeline.
            if frame.info().cpu_usage.is_some() {
                if let (
                    Some(start),
                    Some(Session {
                        media: Media::Clip(player),
                        ..
                    }),
                ) = (self.pending_start.take(), self.session.as_mut())
                {
                    match start {
                        PendingStart::Autoplay => player.start(),
                        #[cfg(feature = "diagnostics")]
                        PendingStart::Benchmark { outcome, window } => {
                            self.bench = Some(bench::Benchmark::new(player, outcome, window));
                        }
                    }
                }
            } else {
                ctx.request_repaint();
            }
        }
        if self.mode != Mode::Bench {
            TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ui));
        }
        let mut panel = CentralPanel::default();
        if self.mode != Mode::Feed {
            panel = panel.frame(egui::Frame::NONE);
        }
        panel.show(ctx, |ui| {
            if let Some(session) = &mut self.session {
                match &mut session.media {
                    Media::Clip(player) => {
                        #[cfg(feature = "diagnostics")]
                        if let Some(bench) = &mut self.bench {
                            bench.show(ui, player, self.fixed_size.unwrap_or(bench::DEFAULT_SIZE));
                            return;
                        }
                        let size = self
                            .fixed_size
                            .unwrap_or_else(|| ui.available_size())
                            .max(Vec2::splat(1.0));
                        draw_video(ui, player, size, true);
                    }
                    #[cfg(feature = "feed-fixture")]
                    Media::Feed(feed) => feed.show(ui, self.fixed_size),
                }
            }
        });
    }

    fn on_exit(&mut self, gl: Option<&glow::Context>) {
        self.close(gl);
    }
}

fn effective_renderer(player: &Player) -> &'static str {
    if player.uses_gpu() {
        "gpu"
    } else {
        "cpu"
    }
}

fn draw_video(ui: &mut Ui, player: &mut Player, bounds: Vec2, interactive: bool) -> Response {
    // Lay out an explicit box while letting Player::ui preserve the clip's aspect ratio.
    let (rect, _) = ui.allocate_exact_size(bounds, Sense::hover());
    let clip = ui.clip_rect().intersect(rect);
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Center)),
    );
    child.set_clip_rect(clip);
    if !interactive {
        child.disable();
    }
    player.ui(&mut child, [bounds.x, bounds.y])
}

fn controls(ui: &mut Ui, player: &mut Player) {
    ui.horizontal_wrapped(|ui| {
        let state = player.player_state.get();
        let running = matches!(
            state,
            PlayerState::Playing | PlayerState::Paused | PlayerState::Seeking(_)
        );
        if ui
            .button(if running { "Restart" } else { "Play" })
            .clicked()
        {
            player.start();
        }
        if ui
            .add_enabled(
                matches!(state, PlayerState::Playing | PlayerState::Paused),
                egui::Button::new(if state == PlayerState::Paused {
                    "Resume"
                } else {
                    "Pause"
                }),
            )
            .clicked()
        {
            if state == PlayerState::Paused {
                player.unpause();
            } else {
                player.pause();
            }
        }
        if ui.add_enabled(running, egui::Button::new("Stop")).clicked() {
            player.stop();
        }
        ui.checkbox(&mut player.looping, "Loop");
        if player.audio_streamer.is_some() {
            let mut volume = player.audio_volume.get();
            if ui
                .add(egui::Slider::new(&mut volume, 0.0..=player.max_audio_volume).text("Volume"))
                .changed()
            {
                player.audio_volume.set(volume);
            }
        }
    });
}
