//! Private command driver. Only new commands wake egui; playback drives its own repaints.
use crate::e2e_backend::Player;
use eframe::egui;
use std::{
    fs,
    path::PathBuf,
    sync::{mpsc, Arc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub struct Driver {
    dir: PathBuf,
    player: Player,
    commands: mpsc::Receiver<(u32, String)>,
    watcher: Option<JoinHandle<()>>,
    stop: Arc<()>,
    seq: u32,
    status: String,
    outcome: &'static str,
    clip_offset: f32,
    motion: Option<(Instant, egui::Pos2, u32)>,
}

impl Driver {
    pub fn new(dir: PathBuf, player: Player, ctx: egui::Context) -> Self {
        let (tx, commands) = mpsc::channel();
        let stop = Arc::new(());
        let weak = Arc::downgrade(&stop);
        let command_path = dir.join("command");
        let watcher = thread::spawn(move || {
            let mut last = 0;
            while weak.upgrade().is_some() {
                if let Ok(text) = fs::read_to_string(&command_path) {
                    if let Some((seq, command)) = text.trim().split_once(' ') {
                        if let Ok(seq) = seq.parse::<u32>() {
                            if seq > last {
                                last = seq;
                                if tx.send((seq, command.to_owned())).is_err() {
                                    break;
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                }
                thread::park_timeout(Duration::from_millis(20));
            }
        });
        Self {
            dir,
            player,
            commands,
            watcher: Some(watcher),
            stop,
            seq: 0,
            status: String::new(),
            outcome: "ok",
            clip_offset: 0.0,
            motion: None,
        }
    }
}

impl eframe::App for Driver {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.player.begin_update(ctx);
        while let Ok((seq, command)) = self.commands.try_recv() {
            self.seq = seq;
            self.outcome = "ok";
            match command.as_str() {
                "play" => self.player.play(),
                "pause" => self.player.pause(),
                "seek" if self.player.seek(2.6) => (),
                #[cfg(all(
                    feature = "avfoundation",
                    feature = "wgpu",
                    target_os = "macos",
                    target_arch = "aarch64"
                ))]
                "retry" if self.player.force_output_retry() => (),
                "motion" => {
                    if let Some(origin) = ctx.input(|i| i.viewport().outer_rect.map(|r| r.min)) {
                        self.motion = Some((Instant::now(), origin, 0));
                    } else {
                        self.outcome = "rejected";
                    }
                }
                "partial" => self.clip_offset = 140.0,
                "offscreen" => self.clip_offset = 520.0,
                "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                _ => self.outcome = "rejected",
            }
        }
        if let Some((start, origin, next_slot)) = &mut self.motion {
            let elapsed = start.elapsed();
            let slot = (elapsed.as_millis() / 50) as u32;
            if slot >= *next_slot {
                *next_slot = slot + 1;
                let phase = 1.0 - ((slot % 80) as f32 / 40.0 - 1.0).abs();
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                    *origin + egui::vec2(120.0, 70.0) * phase,
                ));
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                    egui::vec2(640.0, 480.0) + egui::vec2(320.0, 240.0) * phase,
                ));
            }
            ctx.request_repaint_after(
                (Duration::from_millis(50) * *next_slot).saturating_sub(elapsed),
            );
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("Screen-capture playback fixture");
            // Only test commands can move the video. A wheel event delivered when
            // this window opens must not change the clip being measured.
            let viewport = ui.available_rect_before_wrap();
            let size = egui::vec2(
                viewport.width().max(1.0),
                (viewport.width() * 9.0 / 16.0).clamp(1.0, 500.0),
            );
            let rect =
                egui::Rect::from_min_size(viewport.min - egui::vec2(0.0, self.clip_offset), size);
            let mut video = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            video.set_clip_rect(ui.clip_rect().intersect(viewport));
            self.player.ui(&mut video, size);
        });
        let (state, position, picture) = self.player.status();
        let status = format!(
            "{} {} {state} {} {picture}\n",
            self.seq,
            self.outcome,
            position.is_some()
        );
        if self.status != status {
            let tmp = self.dir.join("status.tmp");
            if fs::write(&tmp, &status)
                .and_then(|()| fs::rename(tmp, self.dir.join("status")))
                .is_ok()
            {
                self.status = status;
            }
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.stop = Arc::new(());
        if let Some(watcher) = self.watcher.take() {
            watcher.thread().unpark();
            let _ = watcher.join();
        }
    }
}
