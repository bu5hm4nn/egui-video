//! Run on a visible Apple Silicon desktop with EGUI_VIDEO_EMBEDDED_FIXTURE set.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use eframe::egui;
    use egui_video::{EmbeddedPlayer, VideoContext, VideoPlayer};
    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    };

    let Some(path) = std::env::var_os("EGUI_VIDEO_EMBEDDED_FIXTURE") else {
        println!(
            "Skipping embedded playback: set EGUI_VIDEO_EMBEDDED_FIXTURE to a tagged H.264 fixture"
        );
        return Ok(());
    };
    let bytes = std::fs::read(path)?;
    let cpu = std::env::var_os("EGUI_VIDEO_EMBEDDED_CPU").is_some();
    let passed = Rc::new(Cell::new(false));
    let result = passed.clone();
    struct App {
        players: Vec<EmbeddedPlayer>,
        video: VideoContext,
        start: Instant,
        passed: Rc<Cell<bool>>,
        cpu: bool,
    }
    impl eframe::App for App {
        fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
            self.video.begin_frame();
            assert!(
                self.start.elapsed() < Duration::from_secs(12),
                "embedded playback timed out"
            );
            if self.players.is_empty() {
                if self
                    .video
                    .metal_importer()
                    .is_none_or(|m| !m.has_live_frames())
                {
                    self.passed.set(true);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                return;
            }
            egui::CentralPanel::default().show(ctx, |ui| {
                for player in &mut self.players {
                    player.ui(ui, [220.0, 120.0]);
                    assert!(player.take_error().is_none());
                }
            });
            if self.players.iter_mut().all(|p| {
                p.dimensions().is_some_and(|[w, h]| w > h && h > 0)
                    && p.position().is_some_and(|s| s > 0.1)
            }) {
                for player in &mut self.players {
                    let stats = player.avfoundation().unwrap().frame_stats();
                    if self.cpu {
                        assert!(stats.cpu > 0 && stats.imported == 0);
                    } else {
                        assert!(stats.imported > 0);
                    }
                    player.stop();
                    assert!(player.position().is_none());
                }
                self.players.clear();
            }
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }
    let renderer = if cpu {
        #[cfg(feature = "glow")]
        {
            eframe::Renderer::Glow
        }
        #[cfg(not(feature = "glow"))]
        {
            return Err("enable the example's glow feature for the CPU test".into());
        }
    } else {
        eframe::Renderer::Wgpu
    };
    eframe::run_native(
        "Embedded video regression",
        eframe::NativeOptions {
            renderer,
            viewport: egui::ViewportBuilder::default().with_inner_size([320.0, 360.0]),
            ..Default::default()
        },
        Box::new(move |cc| {
            let video = VideoContext::new(cc)?;
            assert_eq!(video.metal_importer().is_none(), cpu);
            let mut players = Vec::new();
            for _ in 0..2 {
                let mut player = video.from_bytes(&bytes)?;
                assert!(player.dimensions().is_none());
                player.play();
                players.push(player);
            }
            Ok(Box::new(App {
                players,
                video,
                start: Instant::now(),
                passed: result,
                cpu,
            }))
        }),
    )?;
    assert!(passed.get());
    println!(
        "Embedded bytes/dimensions/stop/release: {} OK",
        if cpu { "Glow CPU" } else { "wgpu Metal" }
    );
    Ok(())
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {}
