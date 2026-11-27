//! Private command driver. Only new commands wake egui; playback drives its own repaints.
use crate::e2e_backend::Player;
use eframe::egui;
use std::{
    fs,
    path::PathBuf,
    sync::{mpsc, Arc},
    thread::{self, JoinHandle},
    time::Duration,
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
    scroll: Option<f32>,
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
            scroll: None,
        }
    }
}

impl eframe::App for Driver {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        while let Ok((seq, command)) = self.commands.try_recv() {
            self.seq = seq;
            self.outcome = "ok";
            match command.as_str() {
                "play" => self.player.play(),
                "pause" => self.player.pause(),
                "seek" if self.player.seek(2.6) => (),
                "partial" => self.scroll = Some(140.0),
                "offscreen" => self.scroll = Some(520.0),
                "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                _ => self.outcome = "rejected",
            }
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("Screen-capture playback fixture");
            let mut scroll = egui::ScrollArea::vertical();
            if let Some(offset) = self.scroll.take() {
                scroll = scroll.vertical_scroll_offset(offset);
            }
            scroll.show(ui, |ui| {
                let width = ui.available_width().max(1.0);
                self.player
                    .ui(ui, egui::vec2(width, (width * 9.0 / 16.0).min(500.0)));
                ui.add_space(700.0);
            });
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
