use crate::file_toolbar::{self, Action};
use eframe::egui;
use egui_video::AvFoundationPlayer;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
};

use super::visibility::WindowVisibility;
#[cfg(feature = "wgpu")]
use super::{
    native_bench::{Benchmark, Motion},
    native_metal::MetalVideo,
};

struct App {
    visibility: WindowVisibility,
    player: Rc<RefCell<Option<AvFoundationPlayer>>>,
    media_path: String,
    pending_start: bool,
    load_error: Option<String>,
    #[cfg(feature = "wgpu")]
    experiment: Experiment,
}

#[cfg(feature = "wgpu")]
struct Experiment {
    metal: Option<MetalVideo>,
    requested_metal: bool,
    benchmark: Option<Benchmark>,
}

impl App {
    fn load(&mut self, path: &Path, autoplay: bool) {
        self.pending_start = false;
        *self.player.borrow_mut() = None;
        self.load_error = match AvFoundationPlayer::new(path) {
            Ok(player) => {
                #[cfg(feature = "wgpu")]
                let player = if let Some(metal) = &self.experiment.metal {
                    let player = player.with_frame_importer(Rc::new(metal.clone()));
                    if self.experiment.benchmark.is_some() {
                        player.require_frame_import()
                    } else {
                        player
                    }
                } else {
                    player
                };
                *self.player.borrow_mut() = Some(player);
                self.pending_start = autoplay;
                None
            }
            Err(error) => Some(format!("Failed to load {}: {error}", path.display())),
        };
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let can_clear = self.player.borrow().is_some() || self.load_error.is_some();
        match file_toolbar::show(ui, &mut self.media_path, can_clear) {
            Action::Load => {
                let path = PathBuf::from(self.media_path.trim().trim_matches('"'));
                self.load(&path, false);
            }
            Action::Clear => {
                self.pending_start = false;
                *self.player.borrow_mut() = None;
                self.load_error = None;
            }
            Action::None => {}
        }
        if let Some(error) = &self.load_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let visible = self.visibility.can_paint();
        #[cfg(feature = "wgpu")]
        {
            if let Some(metal) = &self.experiment.metal {
                metal.poll(ctx);
            }
            if let Some(bench) = &mut self.experiment.benchmark {
                bench.tick(ctx, visible);
            }
        }
        if !visible {
            // Autoplay waits until eframe has shown the window.
            if self.pending_start {
                ctx.request_repaint();
            }
            return;
        }
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                if let Some(player) = self.player.borrow_mut().as_mut() {
                    if self.pending_start {
                        if frame.info().cpu_usage.is_some() {
                            self.pending_start = false;
                            player.play();
                        } else {
                            ctx.request_repaint();
                        }
                    }
                    let size = ui.available_size().max(egui::Vec2::splat(1.0));
                    player.ui(ui, size);
                    #[cfg(feature = "wgpu")]
                    if let Some(bench) = &mut self.experiment.benchmark {
                        if bench.sample(
                            ctx,
                            player,
                            self.experiment.requested_metal,
                            self.experiment.metal.is_some(),
                        ) {
                            if let Some(metal) = &self.experiment.metal {
                                metal.print_diagnostics();
                            }
                            player.stop();
                        }
                    }
                    if let Some(error) = player.take_error() {
                        #[cfg(feature = "wgpu")]
                        if self.experiment.benchmark.is_some() {
                            eprintln!("native-bench: playback failed: {error}");
                        }
                        self.load_error = Some(error.to_string());
                        ctx.request_repaint();
                    }
                }
            });
        // A notification may have arrived reentrantly during the pass.
        self.visibility.can_paint();
        #[cfg(feature = "wgpu")]
        if let Some(metal) = &self.experiment.metal {
            metal.wake_for_retirement(ctx);
        }
    }
}

pub(super) fn run() -> eframe::Result {
    let args = std::env::args_os().skip(1);
    let mut path = None;
    #[cfg(feature = "wgpu")]
    let (mut texture_override, mut motion) = (None, None);
    let mut positional_only = false;
    for arg in args {
        if !positional_only {
            match arg.to_str() {
                Some("--") => {
                    positional_only = true;
                    continue;
                }
                Some("--help" | "-h") => {
                    println!("Usage: file-player [PATH] (AVFoundation build)");
                    #[cfg(feature = "wgpu")]
                    println!("   --video-texture=cpu|metal-import    select texture path (default Metal import on wgpu, CPU on Glow)\n   --avfoundation-bench=static|motion   measure media [3, 11) s; requires PATH");
                    return Ok(());
                }
                #[cfg(feature = "wgpu")]
                Some("--video-texture=metal-import") => {
                    texture_override = Some(true);
                    continue;
                }
                #[cfg(feature = "wgpu")]
                Some("--video-texture=cpu") => {
                    texture_override = Some(false);
                    continue;
                }
                #[cfg(feature = "wgpu")]
                Some("--avfoundation-bench=static") => {
                    motion = Some(Motion::Static);
                    continue;
                }
                #[cfg(feature = "wgpu")]
                Some("--avfoundation-bench=motion") => {
                    motion = Some(Motion::MoveResize);
                    continue;
                }
                Some(flag) if flag.starts_with('-') => {
                    return Err(eframe::Error::AppCreation(
                        "Invalid option; see --help".into(),
                    ));
                }
                _ => {}
            }
        }
        if path.replace(arg).is_some() {
            return Err(eframe::Error::AppCreation(
                "Usage: file-player [PATH]; see --help".into(),
            ));
        }
    }
    let renderer = crate::renderer::selected();
    let size = [960.0, 720.0];
    #[cfg(feature = "wgpu")]
    let (renderer, size) = if motion.is_some() || texture_override == Some(true) {
        if motion.is_some() && path.is_none() {
            return Err(eframe::Error::AppCreation(
                "--avfoundation-bench requires a local path".into(),
            ));
        }
        (
            eframe::Renderer::Wgpu,
            if motion.is_some() {
                [640.0, 480.0]
            } else {
                size
            },
        )
    } else {
        (renderer, size)
    };
    #[cfg(feature = "wgpu")]
    let requested_metal = texture_override.unwrap_or(matches!(renderer, eframe::Renderer::Wgpu));
    #[cfg(feature = "wgpu")]
    let outcome = Rc::new(std::cell::Cell::new(false));
    #[cfg(feature = "wgpu")]
    let run_outcome = outcome.clone();
    let viewport = egui::ViewportBuilder::default().with_inner_size(size);
    #[cfg(feature = "wgpu")]
    let viewport = if motion.is_some() {
        // Avoid macOS window placement following the active display between A/B runs.
        viewport.with_position([64.0, 64.0])
    } else {
        viewport
    };
    let result = eframe::run_native(
        "file-player",
        eframe::NativeOptions {
            renderer,
            viewport,
            ..Default::default()
        },
        Box::new(move |cc| {
            let player = Rc::new(RefCell::new(None));
            let visibility = WindowVisibility::new(cc, Rc::clone(&player))?;
            let mut app = App {
                player,
                visibility,
                media_path: String::new(),
                pending_start: false,
                load_error: None,
                #[cfg(feature = "wgpu")]
                experiment: Experiment {
                    metal: if requested_metal {
                        match MetalVideo::new(cc.wgpu_render_state.as_ref(), &cc.egui_ctx) {
                            Ok(metal) => Some(metal),
                            Err(error) if motion.is_some() => {
                                return Err(format!(
                                    "Metal benchmark requires an importer: {error}"
                                )
                                .into());
                            }
                            Err(error) => {
                                eprintln!("native-video: CPU fallback for session: {error}");
                                None
                            }
                        }
                    } else {
                        None
                    },
                    requested_metal,
                    benchmark: motion.map(|kind| {
                        Benchmark::new(kind, run_outcome, cc.wgpu_render_state.as_ref())
                    }),
                },
            };
            if let Some(path) = path {
                let path = PathBuf::from(path);
                app.media_path = path.to_string_lossy().into_owned();
                app.load(&path, true);
                #[cfg(feature = "wgpu")]
                if motion.is_some() {
                    if let Some(error) = app.load_error.take() {
                        return Err(error.into());
                    }
                }
            }
            Ok(Box::new(app))
        }),
    );
    #[cfg(feature = "wgpu")]
    if result.is_ok() && motion.is_some() && !outcome.get() {
        return Err(eframe::Error::AppCreation(
            "Native benchmark did not complete; see diagnostics".into(),
        ));
    }
    result
}
