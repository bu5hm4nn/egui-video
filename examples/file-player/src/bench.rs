use crate::{
    cli::VideoTexture,
    ffmpeg::{draw_video, effective_video_texture},
};
use eframe::{
    egui,
    glow::{self, HasContext as _},
};
use egui::{Context, Rect, Ui, Vec2, ViewportCommand};
use egui_video::{FfmpegPlayer, PlayerState};
use std::{
    cell::Cell,
    ffi::CStr,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

const WALL_LIMIT: Duration = Duration::from_secs(90);
const EOF_GRACE: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
pub const DEFAULT_SIZE: Vec2 = egui::vec2(320.0, 360.0);

pub type Outcome = Rc<Cell<Option<Result<(), String>>>>;

pub struct Benchmark {
    started: Instant,
    window: Range<i64>,
    eof: Option<Instant>,
    last_geometry: Option<Geometry>,
    last_video_texture: Option<&'static str>,
    outcome: Outcome,
    finished: bool,
}

#[derive(PartialEq)]
struct Geometry {
    widget: Vec2,
    visible: [i32; 2],
    client: [i32; 2],
    scale: f32,
    native_scale: Option<f32>,
}

fn pixel_span(rect: Rect, scale: f32) -> [i32; 2] {
    if !rect.is_positive() {
        return [0, 0];
    }
    // Round edges, not dimensions, since the video may start between physical pixels.
    let edge = |point: f32| (point * scale).round() as i32;
    [
        edge(rect.max.x) - edge(rect.min.x),
        edge(rect.max.y) - edge(rect.min.y),
    ]
}

pub fn print_context(gl: &glow::Context, requested: VideoTexture, window: &Range<i64>) {
    // SAFETY: Called only during eframe app creation with this Glow context current.
    let (vendor, renderer, version, glsl, ffmpeg) = unsafe {
        (
            gl.get_parameter_string(glow::VENDOR),
            gl.get_parameter_string(glow::RENDERER),
            gl.get_parameter_string(glow::VERSION),
            gl.get_parameter_string(glow::SHADING_LANGUAGE_VERSION),
            CStr::from_ptr(ffmpeg_next::ffi::av_version_info()).to_string_lossy(),
        )
    };
    println!(
        "Benchmark: media [{}, {}) ms; eframe Glow; requested={}; vsync=on; OS={}/{}; FFmpeg={ffmpeg}",
        window.start, window.end, requested.name(), std::env::consts::OS, std::env::consts::ARCH,
    );
    println!("GL vendor={vendor}; renderer={renderer}; GL={version}; GLSL={glsl}");
}

impl Benchmark {
    pub fn new(player: &mut FfmpegPlayer, outcome: Outcome, window: Range<i64>) -> Self {
        println!(
            "Video: {}x{} display aspect extent; {:.3} fps; audio={}",
            player.width,
            player.height,
            player.framerate,
            player.audio_streamer.is_some(),
        );
        player.looping = false;
        // Constructors already primed the first frame. The benchmark starts from clip start.
        player.enable_benchmark(window.clone());
        player.start();
        Self {
            started: Instant::now(),
            window,
            eof: None,
            last_geometry: None,
            last_video_texture: None,
            outcome,
            finished: false,
        }
    }

    pub fn show(&mut self, ui: &mut Ui, player: &mut FfmpegPlayer, requested_size: Vec2) {
        if self.finished {
            return;
        }
        let ctx = ui.ctx().clone();
        let state_before_draw = player.player_state.get();
        // Keep normal paint styling so egui doesn't dim only the CPU texture.
        let rect = draw_video(ui, player, requested_size, true).rect;
        let screen = ctx.screen_rect();
        let scale = ctx.pixels_per_point();
        let geometry = Geometry {
            widget: rect.size(),
            visible: pixel_span(rect.intersect(ui.clip_rect()).intersect(screen), scale),
            client: pixel_span(screen, scale),
            scale,
            native_scale: ctx.input(|i| i.viewport().native_pixels_per_point),
        };
        if self.last_geometry.as_ref() != Some(&geometry) {
            println!(
                "Geometry: requested box={}x{} pt; widget={:.1}x{:.1} pt; visible={}x{} px; client={}x{} px; pixels/pt={scale}; native scale={:?}",
                requested_size.x, requested_size.y, geometry.widget.x, geometry.widget.y,
                geometry.visible[0], geometry.visible[1], geometry.client[0], geometry.client[1], geometry.native_scale,
            );
            self.last_geometry = Some(geometry);
        }
        let effective = effective_video_texture(player);
        if self.last_video_texture != Some(effective) {
            println!("Benchmark effective video mode: {effective}");
            self.last_video_texture = Some(effective);
        }
        if let Some(report) = player.take_benchmark() {
            println!("Benchmark result (effective={effective}):\n{report}");
            self.finish(&ctx, Ok(()));
            return;
        }

        let state = player.player_state.get();
        if matches!(state, PlayerState::Seeking(_) | PlayerState::Paused) {
            self.finish(&ctx, Err("Benchmark interrupted by playback controls; keep the pointer outside the video".into()));
            return;
        }
        // FfmpegPlayer::ui can consume EndOfFile and expose Stopped instead. Allow the last
        // paint/worker update to publish a report before reporting a short clip.
        if [state_before_draw, state]
            .iter()
            .any(|s| matches!(s, PlayerState::EndOfFile | PlayerState::Stopped))
        {
            if self.eof.get_or_insert_with(Instant::now).elapsed() >= EOF_GRACE {
                self.finish(&ctx, Err(format!("Playback reached EOF or stopped before a report for media [{}, {}) ms was available", self.window.start, self.window.end)));
                return;
            }
        }
        if self.started.elapsed() >= WALL_LIMIT {
            self.finish(
                &ctx,
                Err(format!(
                    "No benchmark report for media [{}, {}) ms within {} wall-clock seconds",
                    self.window.start,
                    self.window.end,
                    WALL_LIMIT.as_secs()
                )),
            );
            return;
        }
        // Poll even if decoding has stopped requesting repaints.
        ctx.request_repaint_after(POLL_INTERVAL);
    }

    fn finish(&mut self, ctx: &Context, result: Result<(), String>) {
        self.finished = true;
        self.outcome.set(Some(result));
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
}
