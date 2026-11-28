//! Real AVPlayer/Metal lease pressure and reload check, separate from pixel capture.
use crate::{
    native_metal::{MetalVideo, LEASE_LIMIT},
    visibility::WindowVisibility,
};
use eframe::egui;
use egui_video::{AvFoundationPlaybackState, AvFoundationPlayer};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Debug)]
enum Phase {
    Fill,
    Overflow,
    HoldCompletion(Instant),
    Drain,
    Reload,
    Restore,
    Replay,
    FinalDrain,
}

pub(crate) struct Lifecycle {
    metal: MetalVideo,
    path: PathBuf,
    players: Vec<AvFoundationPlayer>,
    observed: Rc<RefCell<Option<AvFoundationPlayer>>>,
    visibility: WindowVisibility,
    phase: Phase,
    deadline: Instant,
    passed: Rc<Cell<bool>>,
    finished: bool,
}

impl Lifecycle {
    pub(crate) fn new(
        cc: &eframe::CreationContext<'_>,
        path: PathBuf,
        passed: Rc<Cell<bool>>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let observed = Rc::new(RefCell::new(None));
        let visibility = WindowVisibility::new(cc, observed.clone())?;
        Ok(Self {
            metal: MetalVideo::new(cc.wgpu_render_state.as_ref(), &cc.egui_ctx)?,
            path,
            players: Vec::new(),
            observed,
            visibility,
            phase: Phase::Fill,
            deadline: Instant::now() + Duration::from_secs(20),
            passed,
            finished: false,
        })
    }

    fn add_player(&mut self) -> Result<(), String> {
        let mut player = AvFoundationPlayer::new(&self.path)
            .map_err(|e| e.to_string())?
            .with_frame_importer(Rc::new(self.metal.clone()));
        player.set_muted(true);
        player.play();
        self.players.push(player);
        Ok(())
    }

    fn step(&mut self) -> Result<bool, String> {
        let (live, high, pressure) = self.metal.lifecycle_counts();
        if Instant::now() >= self.deadline || high > LEASE_LIMIT {
            return Err(format!(
                "phase={:?} live={live} high={high} pressure={pressure}",
                self.phase
            ));
        }
        for player in &mut self.players {
            if player.state() == AvFoundationPlaybackState::Failed {
                return Err(format!(
                    "player failed during {:?}: {:?}",
                    self.phase,
                    player.take_error()
                ));
            }
        }
        match self.phase {
            Phase::Fill => {
                if let Some(player) = self.players.last_mut() {
                    if player.frame_stats().imported == 0 {
                        return Ok(false);
                    }
                    player.pause();
                }
                // Each paused picture holds one lease; let prior submissions retire
                // before opening the next player to make pressure deterministic.
                if live != self.players.len() {
                    return Ok(false);
                }
                if self.players.len() == LEASE_LIMIT {
                    self.phase = Phase::Overflow;
                }
                self.add_player()?;
            }
            Phase::Overflow => {
                let stats = self.players.last().unwrap().frame_stats();
                if stats.cpu != 0 {
                    if stats.imported != 0
                        || stats.output_retries != 0
                        || pressure == 0
                        || live != LEASE_LIMIT
                    {
                        return Err(format!("expected same-frame fallback from the lease cap: {stats:?}, live={live}, pressure={pressure}"));
                    }
                    self.metal.withhold_completion(true);
                    self.players.clear();
                    self.phase = Phase::HoldCompletion(Instant::now());
                    self.add_player()?;
                }
            }
            Phase::HoldCompletion(since) => {
                if live != LEASE_LIMIT {
                    return Err(format!("withheld completions released leases: live={live}"));
                }
                let stats = self.players[0].frame_stats();
                if stats.imported != 0 || stats.output_retries != 0 {
                    return Err(format!(
                        "expected CPU pictures without replacing output: {stats:?}"
                    ));
                }
                if since.elapsed() >= Duration::from_millis(500) && stats.cpu >= 2 && pressure > 1 {
                    self.players.clear();
                    self.metal.withhold_completion(false);
                    self.phase = Phase::Drain;
                }
            }
            Phase::Drain if live == 0 => {
                self.add_player()?;
                self.phase = Phase::Reload;
            }
            Phase::Reload if self.players[0].frame_stats().imported != 0 => {
                *self.observed.borrow_mut() = self.players.pop();
                let window = self.visibility.window();
                window.miniaturize(None);
                // SAFETY: both selectors are AppKit/Foundation methods on this main-thread
                // NSWindow. Use a run-loop callback so restore does not depend on egui drawing
                // while the window is minimized. deminiaturize: accepts a nil sender.
                unsafe {
                    let _: () = objc2::msg_send![window, performSelector: objc2::sel!(deminiaturize:), withObject: None::<&objc2::runtime::AnyObject>, afterDelay: 1.0_f64];
                }
                self.phase = Phase::Restore;
            }
            Phase::Restore
                if self.visibility.saw_minimize() && !self.visibility.window().isMiniaturized() =>
            {
                let stopped = self.observed.borrow().as_ref().unwrap().state()
                    == AvFoundationPlaybackState::Stopped;
                if !stopped {
                    return Err(
                        "AppKit visibility observer did not stop playback before restore".into(),
                    );
                }
                if live == 0 && self.visibility.can_paint() {
                    self.observed.borrow_mut().as_mut().unwrap().play();
                    self.phase = Phase::Replay;
                }
            }
            Phase::Replay => {
                let mut observed = self.observed.borrow_mut();
                let player = observed.as_mut().unwrap();
                if player.state() == AvFoundationPlaybackState::Failed {
                    return Err(format!(
                        "replay after restore failed: {:?}",
                        player.take_error()
                    ));
                }
                if player.frame_stats().imported != 0 {
                    *observed = None;
                    self.phase = Phase::FinalDrain;
                }
            }
            Phase::FinalDrain if live == 0 => {
                println!("PASS Metal lifecycle: {LEASE_LIMIT} paused players, one overflow fallback, withheld completions retained leases during CPU playback, clear drained, reload imported, minimize stopped, restore/replay imported, final_live=0, high_water={high}");
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        // An early window close must not leave fault injection active during teardown.
        self.metal.withhold_completion(false);
    }
}

impl eframe::App for Lifecycle {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if self.finished {
            return;
        }
        self.metal.poll(ctx);
        // Drop/replace players before generating shapes for this submission.
        match self.step() {
            Ok(false) => {}
            Ok(true) => {
                self.finished = true;
                self.passed.set(true);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            Err(reason) => {
                self.finished = true;
                self.metal.withhold_completion(false);
                eprintln!("Metal lifecycle failed: {reason}");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("Metal lifecycle test");
            let mut observed = self.observed.borrow_mut();
            let restored = matches!(self.phase, Phase::Replay);
            for player in self
                .players
                .iter_mut()
                .chain(observed.as_mut().filter(|_| restored))
            {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(218.0, 76.0), egui::Sense::hover());
                player.paint_at(ui, rect);
            }
        });
        ctx.request_repaint_after(Duration::from_millis(16));
    }
}
