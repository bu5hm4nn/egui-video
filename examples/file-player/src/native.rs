use crate::file_toolbar::{self, Action};
use eframe::egui;
use egui_video::NativePlayer;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
};

use super::visibility::WindowVisibility;

struct App {
    visibility: WindowVisibility,
    player: Rc<RefCell<Option<NativePlayer>>>,
    media_path: String,
    pending_start: bool,
    load_error: Option<String>,
}

impl App {
    fn load(&mut self, path: &Path, autoplay: bool) {
        self.pending_start = false;
        *self.player.borrow_mut() = None;
        self.load_error = match NativePlayer::new(path) {
            Ok(player) => {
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
        if !self.visibility.can_paint() {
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
                    // Leave room below the picture for the native transport and seek controls.
                    let size =
                        (ui.available_size() - egui::vec2(0.0, 70.0)).max(egui::Vec2::splat(1.0));
                    player.ui(ui, size);
                    if let Some(error) = player.take_error() {
                        self.load_error = Some(error.to_string());
                        ctx.request_repaint();
                    }
                }
            });
        // A notification may have arrived reentrantly during the pass.
        self.visibility.can_paint();
    }
}

pub(super) fn run() -> eframe::Result {
    let mut args = std::env::args_os().skip(1);
    let path = args.next();
    if path
        .as_deref()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        println!("Usage: file-player [PATH] (AVFoundation build)");
        return Ok(());
    }
    if args.next().is_some() {
        return Err(eframe::Error::AppCreation(
            "Usage: file-player [PATH]".into(),
        ));
    }
    let renderer = crate::renderer::selected();
    eframe::run_native(
        "file-player",
        eframe::NativeOptions {
            renderer,
            viewport: egui::ViewportBuilder::default().with_inner_size([960.0, 720.0]),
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
            };
            if let Some(path) = path {
                let path = PathBuf::from(path);
                app.media_path = path.to_string_lossy().into_owned();
                app.load(&path, true);
            }
            Ok(Box::new(app))
        }),
    )
}
