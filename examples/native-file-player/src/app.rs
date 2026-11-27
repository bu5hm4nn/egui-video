use eframe::egui;
use egui_video::{NativePlaybackState, NativePlayer};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

use super::visibility::WindowVisibility;

struct App {
    visibility: WindowVisibility,
    player: Rc<RefCell<NativePlayer>>,
    expanded: bool,
    failure: Option<String>,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut player = self.player.borrow_mut();
        if !self.visibility.can_paint(&mut player) {
            return;
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            if ui.checkbox(&mut self.expanded, "Show player").changed() && !self.expanded {
                player.stop();
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                if self.expanded {
                    let width = ui.available_width().max(1.0);
                    player.ui(ui, egui::vec2(width, (width * 9.0 / 16.0).min(500.0)));
                }
                if let Some(error) = player.take_error() {
                    self.failure = Some(error.to_string());
                }
                if let Some(error) = &self.failure {
                    ui.label(format!("Video unavailable: {error}"));
                }
                if player.state() == NativePlaybackState::Stopped && self.expanded {
                    ui.label("Press Play to start from the beginning.");
                }
                ui.label("Scroll past the player to stop playback and release the video texture.");
                ui.add_space(700.0);
            });
        });
        // Handle a visibility notification that was delivered re-entrantly during the pass.
        self.visibility.can_paint(&mut player);
    }
}

pub(super) fn run() -> eframe::Result {
    let Some(path) = std::env::args_os().nth(1).filter(|p| p != "--help") else {
        println!("Usage: native-file-player /path/to/local.mp4");
        return Ok(());
    };
    let renderer = if cfg!(feature = "wgpu") {
        "wgpu"
    } else {
        "Glow"
    };
    #[cfg(not(any(feature = "glow", feature = "wgpu")))]
    compile_error!("Enable `glow` or `wgpu` for native-file-player");
    let options = eframe::NativeOptions {
        renderer: {
            #[cfg(feature = "wgpu")]
            {
                eframe::Renderer::Wgpu
            }
            #[cfg(all(not(feature = "wgpu"), feature = "glow"))]
            {
                eframe::Renderer::Glow
            }
        },
        viewport: egui::ViewportBuilder::default().with_inner_size([820.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        &format!("AVFoundation MP4 ({renderer})"),
        options,
        Box::new(move |cc| {
            let player = Rc::new(RefCell::new(NativePlayer::new(PathBuf::from(path))?));
            let visibility = WindowVisibility::new(cc, Rc::clone(&player))?;
            Ok(Box::new(App {
                player,
                visibility,
                expanded: true,
                failure: None,
            }))
        }),
    )
}
