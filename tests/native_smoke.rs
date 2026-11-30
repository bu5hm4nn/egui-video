//! Exercises real AVPlayer and Core Video on the macOS main thread, but no GPU or GUI.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod smoke {
    use egui::{pos2, vec2, Color32, Context, FullOutput, RawInput, Rect};
    use egui_video::{AvFoundationPlaybackState as State, AvFoundationPlayer};
    use objc2::rc::autoreleasepool;
    use objc2_foundation::{NSDate, NSRunLoop};
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    fn pass(ctx: &Context, player: &mut AvFoundationPlayer, visible: bool) -> FullOutput {
        ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let min = if visible {
                        pos2(0.0, 0.0)
                    } else {
                        pos2(900.0, 0.0)
                    };
                    player.paint_at(ui, Rect::from_min_size(min, vec2(400.0, 300.0)));
                });
            },
        )
    }

    fn controls_inside_video(clip: &Path) {
        let ctx = Context::default();
        let mut player = AvFoundationPlayer::new(clip).unwrap();
        let mut video = Rect::NOTHING;
        let output = ctx.run(RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                video = player.ui(ui, vec2(420.0, 240.0)).rect;
            });
        });
        let play = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "▶" => Some(text.pos),
                _ => None,
            })
            .expect("stopped player should show Play");
        assert!(
            video.contains(play),
            "Play must be on the video, got {play:?} outside {video:?}"
        );
        let pos = video.center();
        for pressed in [true, false] {
            let _ = ctx.run(
                RawInput {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui_video::VideoPlayer::ui(&mut player, ui, [420.0, 240.0]);
                    });
                },
            );
        }
        assert_eq!(
            player.state(),
            State::Loading,
            "clicking the picture should start playback"
        );
        println!("native overlay: play glyph inside the video and click-to-play: OK");
    }

    fn runloop_for(seconds: f64) {
        autoreleasepool(|_| {
            NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(seconds))
        });
    }

    fn runloop() {
        runloop_for(0.010);
    }

    fn until(ctx: &Context, player: &mut AvFoundationPlayer, state: State) -> FullOutput {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            runloop();
            let out = pass(ctx, player, true);
            if player.state() == state {
                return out;
            }
            assert_ne!(
                player.state(),
                State::Failed,
                "{state:?}: {:?}",
                player.take_error()
            );
            assert!(
                Instant::now() < deadline,
                "Expected {state:?}, got {:?} at {:?}",
                player.state(),
                player.position()
            );
        }
    }

    fn video_color(out: &FullOutput) -> (egui::TextureId, Color32) {
        let (id, delta) = out
            .textures_delta
            .set
            .iter()
            .find(|(_, d)| {
                matches!(&d.image, egui::ImageData::Color(_))
                    && d.image.width() > 1
                    && d.image.height() > 1
            })
            .expect("missing video texture upload");
        let egui::ImageData::Color(image) = &delta.image else {
            unreachable!()
        };
        (*id, image.pixels[image.pixels.len() / 2])
    }

    fn open_in_leading_gap(ctx: &Context, clip: &Path) -> AvFoundationPlayer {
        let mut player = AvFoundationPlayer::new(clip).unwrap();
        player.set_muted(true);
        player.play();
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            runloop();
            pass(ctx, &mut player, true);
            assert_eq!(player.state(), State::Loading, "{:?}", player.take_error());
            assert!(player.aspect_ratio().is_none(), "picture in leading gap");
            if let Some(position) = player.position().filter(|p| *p > 0.0) {
                assert!(position < 0.600, "missed the leading gap: {position}");
                return player;
            }
            assert!(Instant::now() < deadline, "clock did not start");
        }
    }

    fn delayed_sample(ctx: &Context, clip: &Path) {
        let mut player = open_in_leading_gap(ctx, clip);
        let eof = player.duration().unwrap();
        // Skip every paint in the 8.3 ms edit and through the silent audio tail.
        runloop_for(eof + 0.5);
        assert_eq!(player.position(), Some(eof));
        pass(ctx, &mut player, true);
        // EOF starts an in-range probe instead of accepting whatever the old video
        // output happens to return at the out-of-range EOF time.
        assert_eq!(player.state(), State::Loading, "{:?}", player.take_error());
        assert!(player.aspect_ratio().is_none());
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            runloop_for(0.100);
            let out = pass(ctx, &mut player, true);
            assert_eq!(
                player.position(),
                Some(eof),
                "probe changed public media time"
            );
            if player.state() == State::Ended {
                let (_, red) = video_color(&out);
                assert!(red.r() > 180 && red.b() < 50, "unexpected pixels: {red:?}");
                assert!(player.take_error().is_none());
                break;
            }
            assert_ne!(player.state(), State::Failed, "{:?}", player.take_error());
            assert!(Instant::now() < deadline, "delayed clip did not reach EOF");
        }
        println!("delayed one-sample MP4: in-range red texture recovered after skipping the entire video interval: OK");
    }

    fn long_leading_gap(ctx: &Context, clip: &Path) {
        let mut player = open_in_leading_gap(ctx, clip);
        let deadline = Instant::now() + Duration::from_secs(16);
        loop {
            runloop_for(0.020);
            let out = pass(ctx, &mut player, true);
            assert_ne!(player.state(), State::Failed, "{:?}", player.take_error());
            if player.aspect_ratio().is_some() {
                let (_, red) = video_color(&out);
                assert!(red.r() > 180 && red.b() < 50, "unexpected pixels: {red:?}");
                assert!(player.position().unwrap() >= 11.0);
                break;
            }
            assert!(Instant::now() < deadline, "no frame after long leading gap");
        }
        until(ctx, &mut player, State::Ended);
        assert!(player.take_error().is_none());
        println!("11 s leading gap: advancing clock kept playback alive until the first frame: OK");
    }

    fn pause_in_leading_gap(ctx: &Context, clip: &Path) {
        let mut player = open_in_leading_gap(ctx, clip);
        player.pause();
        // Let AVPlayer's clock settle after the rate change before sampling it.
        runloop_for(0.100);
        let position = player.position().unwrap();
        assert!(position < 0.600);
        // Exercise the real player alongside the simulated elapsed-time unit test.
        // Keep painting past the old 10 s wall-clock startup timeout.
        let until_pause = Instant::now() + Duration::from_millis(10_100);
        while Instant::now() < until_pause {
            runloop_for(0.100);
            pass(ctx, &mut player, true);
            assert_eq!(player.state(), State::Loading, "{:?}", player.take_error());
            assert!(player.aspect_ratio().is_none());
            assert_eq!(player.position(), Some(position));
        }
        player.play();
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            runloop();
            let out = pass(ctx, &mut player, true);
            assert_ne!(player.state(), State::Failed, "{:?}", player.take_error());
            if player.aspect_ratio().is_some() {
                let (_, red) = video_color(&out);
                assert!(red.r() > 180 && red.b() < 50, "unexpected pixels: {red:?}");
                assert!(player.position().unwrap() >= 0.600);
                break;
            }
            assert!(Instant::now() < deadline, "no picture after resume");
        }
        until(ctx, &mut player, State::Ended);
        assert!(player.take_error().is_none());
        println!("leading gap: paused beyond startup deadline, resumed with a red texture and clean EOF: OK");
    }

    // Only inspect a caller-provided, isolated TMPDIR, never the shared system temp root.
    fn private_file() -> Option<PathBuf> {
        let dir = PathBuf::from(env::var_os("EGUI_VIDEO_NATIVE_SMOKE_TMPDIR")?);
        assert_eq!(
            dir.canonicalize().unwrap(),
            env::temp_dir().canonicalize().unwrap()
        );
        let candidates: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("egui-video-")
            })
            .collect();
        assert_eq!(
            candidates.len(),
            1,
            "use a fresh isolated TMPDIR for the smoke test"
        );
        let path = candidates.into_iter().next().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        Some(path)
    }

    // Opt-in throughput check: measures distinct texture deliveries against media time,
    // not compositor presentation. The input is the local 60 fps stress clip.
    fn throughput(path: &Path) {
        let ctx = Context::default();
        let mut player = AvFoundationPlayer::new(path).unwrap();
        player.set_muted(true);
        player.play();
        until(&ctx, &mut player, State::Playing);
        let start = Instant::now();
        let position = player.position().unwrap();
        let mut updates = 0;
        let mut costs = Vec::new();
        while player.position().unwrap() - position < 3.0 {
            runloop_for(0.001);
            let before = Instant::now();
            let out = pass(&ctx, &mut player, true);
            if out
                .textures_delta
                .set
                .iter()
                .any(|(_, d)| d.image.width() > 128)
            {
                updates += 1;
                costs.push(before.elapsed());
            }
            assert_ne!(player.state(), State::Failed, "{:?}", player.take_error());
            assert!(start.elapsed() < Duration::from_secs(10));
        }
        costs.sort_unstable();
        let fps = updates as f64 / (player.position().unwrap() - position);
        eprintln!(
            "native texture delivery: {fps:.1} fps, median {:?}, p95 {:?}",
            costs.get(costs.len() / 2),
            costs.get(costs.len() * 95 / 100)
        );
        assert!(
            fps >= 55.0,
            "expected at least 55 texture deliveries/s, got {fps:.1}"
        );
    }

    fn experimental_startup_retry(clip: &Path) {
        use egui_video::{NativeFrameImport, NativeFrameImporter};
        struct SilentOutput;
        impl NativeFrameImporter for SilentOutput {
            fn import(&self, _: &objc2_core_video::CVPixelBuffer, _: usize) -> NativeFrameImport {
                panic!("the suppressed experimental output or the CPU-only successor was sent to the importer");
            }
            fn suppress_experimental_samples(&self) -> bool {
                true
            }
        }
        let ctx = Context::default();
        let mut player = AvFoundationPlayer::new(clip)
            .unwrap()
            .with_frame_importer(std::rc::Rc::new(SilentOutput));
        player.set_muted(true);
        player.set_volume(0.4);
        player.play();
        let deadline = Instant::now() + Duration::from_secs(12);
        let target = loop {
            runloop();
            let before = player.position();
            pass(&ctx, &mut player, true);
            assert_eq!(player.state(), State::Loading, "{:?}", player.take_error());
            if player.frame_stats().output_retries == 1 {
                // On the swap pass, position is the captured seek target, not any
                // transient jump from attaching the CPU output. Startup speed varies.
                let target = player.position().unwrap();
                assert!(
                    target > 0.0 && before.is_some_and(|time| target >= time - 0.020),
                    "clock moved backward at swap: {before:?} -> {target}"
                );
                break target;
            }
            assert!(
                Instant::now() < deadline,
                "experimental output did not retry"
            );
        };
        // Change intent while the restore is pending. The actual paused clock should
        // match the captured time once the successor delivers a picture.
        player.pause();
        let (_, red) = video_color(&until(&ctx, &mut player, State::Paused));
        assert!(red.r() > 180 && red.b() < 50);
        let actual = player.position().unwrap();
        assert!(
            (actual - target).abs() < 0.001,
            "restore: {target} -> {actual}"
        );
        let stats = player.frame_stats();
        assert_eq!(stats.output_retries, 1);
        assert_eq!(stats.imported, 0);
        assert!(stats.cpu > 0 && stats.fallback == stats.cpu);
        assert!(player.is_muted());
        assert_eq!(player.volume(), 0.4);
        assert!(player.seek(2.6));
        let (_, blue) = video_color(&until(&ctx, &mut player, State::Paused));
        assert!(blue.b() > 180 && blue.r() < 50);
        assert_eq!(player.frame_stats().output_retries, 1);
        println!(
            "experimental startup starvation: CPU-only retry, nonzero clock and paused seek: OK"
        );
    }

    fn strict_import_rejects_fallback(clip: &Path) {
        use egui_video::{NativeFrameImport, NativeFrameImporter};
        struct Reject(bool);
        impl NativeFrameImporter for Reject {
            fn import(&self, _: &objc2_core_video::CVPixelBuffer, _: usize) -> NativeFrameImport {
                NativeFrameImport::UseCpuFrame
            }
            fn suppress_experimental_samples(&self) -> bool {
                self.0
            }
        }
        for suppress in [false, true] {
            let ctx = Context::default();
            let mut player = AvFoundationPlayer::new(clip)
                .unwrap()
                .with_frame_importer(std::rc::Rc::new(Reject(suppress)))
                .require_frame_import();
            player.set_muted(true);
            player.play();
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                runloop();
                let out = pass(&ctx, &mut player, true);
                assert!(!out
                    .textures_delta
                    .set
                    .iter()
                    .any(|(_, d)| d.image.width() > 128
                        && matches!(d.image, egui::ImageData::Color(_))));
                if player.state() == State::Failed {
                    let error = player.take_error().unwrap().to_string();
                    assert!(error.contains("Metal-only playback rejected"), "{error}");
                    if suppress {
                        assert!(error.contains("no usable sample"), "{error}");
                    }
                    break;
                }
                assert!(Instant::now() < deadline, "strict import did not fail");
            }
        }
        println!("strict import rejection and starvation: no CPU picture: OK");
    }

    fn reported_renderer_loss_stops_paused_playback(clip: &Path) {
        use egui_video::{NativeFrameImport, NativeFrameImporter};
        use std::{cell::Cell, rc::Rc};
        struct Importer(Rc<Cell<bool>>);
        impl NativeFrameImporter for Importer {
            fn import(&self, _: &objc2_core_video::CVPixelBuffer, _: usize) -> NativeFrameImport {
                NativeFrameImport::UseCpuFrame
            }
            fn suppress_experimental_samples(&self) -> bool {
                true
            }
            fn renderer_error(&self) -> Option<&'static str> {
                self.0.get().then_some("injected renderer loss")
            }
        }
        let lost = Rc::new(Cell::new(false));
        let ctx = Context::default();
        let mut player = AvFoundationPlayer::new(clip)
            .unwrap()
            .with_frame_importer(Rc::new(Importer(lost.clone())));
        player.set_muted(true);
        player.play();
        until(&ctx, &mut player, State::Playing);
        player.pause();
        lost.set(true);
        pass(&ctx, &mut player, true);
        assert_eq!(player.state(), State::Failed);
        assert!(player.position().is_none() && player.aspect_ratio().is_none());
        assert_eq!(
            player.take_error().unwrap().to_string(),
            "injected renderer loss"
        );
        assert!(player.take_error().is_none());
        println!("renderer loss while paused: terminal error, session and picture released: OK");
    }

    fn http_playback(ctx: &Context, url: &str) {
        let mut player = AvFoundationPlayer::new_from_url(url).unwrap();
        assert_eq!(player.state(), State::Stopped);
        player.set_muted(true);
        player.play();
        video_color(&until(ctx, &mut player, State::Playing));
        println!("HTTP: first frame decoded");
        player.pause();
        let target = player.duration().unwrap() / 2.0;
        assert!(player.seek(target));
        video_color(&until(ctx, &mut player, State::Paused));
        assert!((player.position().unwrap() - target).abs() < 0.05);
        pass(ctx, &mut player, false);
        assert_eq!(player.state(), State::Stopped);
        assert!(player.position().is_none());
        println!("HTTP: seek and clipped stop: OK");
    }

    pub(super) fn run() {
        if let Some(path) = env::var_os("EGUI_VIDEO_NATIVE_THROUGHPUT_MP4") {
            throughput(Path::new(&path));
            return;
        }
        let ctx = Context::default();
        assert!(AvFoundationPlayer::new("https://example.invalid/clip.mp4").is_err());
        assert!(AvFoundationPlayer::new(".").is_err());
        for invalid in [
            "clip.mp4",
            "file:///tmp/clip.mp4",
            "ftp://example.invalid/clip.mp4",
            "https:///clip.mp4",
            "https://user:pass@example.invalid/clip.mp4",
        ] {
            assert!(
                AvFoundationPlayer::new_from_url(invalid).is_err(),
                "{invalid}"
            );
        }
        let unopened =
            AvFoundationPlayer::new_from_url("https://example.invalid/clip.mp4").unwrap();
        assert_eq!(unopened.state(), State::Stopped);

        if let Ok(url) = env::var("EGUI_VIDEO_NATIVE_SMOKE_HTTP_URL") {
            http_playback(&ctx, &url);
        }
        assert!(std::thread::spawn(|| AvFoundationPlayer::new(".").is_err())
            .join()
            .unwrap());
        let mut corrupt = AvFoundationPlayer::new_from_bytes(b"not an MP4").unwrap();
        let failed_file = private_file();
        corrupt.play();
        until(&ctx, &mut corrupt, State::Failed);
        assert!(corrupt.take_error().is_some());
        assert!(failed_file.is_none_or(|p| !p.exists()));
        corrupt.stop();
        corrupt.play();
        assert_eq!(corrupt.state(), State::Failed);
        assert!(corrupt.take_error().is_none());
        println!("local-only construction and terminal one-shot failure: OK");

        if let Some(clip) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_OVERLAY") {
            controls_inside_video(Path::new(&clip));
            return;
        }
        let Some(clip) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_MP4") else {
            println!("Set EGUI_VIDEO_NATIVE_SMOKE_MP4 to the two-color H.264/AAC fixture; skipping playback checks.");
            return;
        };
        if let Some(tagged) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_TAGGED_MP4") {
            let tagged = Path::new(&tagged);
            experimental_startup_retry(tagged);
            strict_import_rejects_fallback(tagged);
            reported_renderer_loss_stops_paused_playback(tagged);
        } else {
            println!("Set EGUI_VIDEO_NATIVE_SMOKE_TAGGED_MP4 to the BT.709 two-color fixture for import fault tests");
        }
        let mut player = AvFoundationPlayer::new_from_bytes(&fs::read(clip).unwrap()).unwrap();
        let media_file = private_file();
        player.set_volume(0.4);
        player.set_muted(true); // no audible output in automation
        player.play();
        let (initial_id, red) = video_color(&until(&ctx, &mut player, State::Playing));
        assert!(
            red.r() > 180 && red.b() < 50,
            "initial frame should be red: {red:?}"
        );
        player.pause();
        for _ in 0..12 {
            runloop();
            let out = pass(&ctx, &mut player, true);
            assert!(
                !out.textures_delta
                    .set
                    .iter()
                    .any(|(id, _)| *id == initial_id),
                "paused texture uploaded again"
            );
        }
        assert!(player.seek(0.25));
        assert!(player.seek(2.75));
        assert_eq!(player.state(), State::Seeking);
        let out = pass(&ctx, &mut player, true);
        assert!(out.textures_delta.free.contains(&initial_id));
        let out = if player.state() == State::Paused {
            out
        } else {
            assert!(
                out.textures_delta.set.is_empty(),
                "frame uploaded before latest seek completed"
            );
            until(&ctx, &mut player, State::Paused)
        };
        let (seek_id, blue) = video_color(&out);
        assert!(
            blue.b() > 180 && blue.r() < 50,
            "stale/unexpected seek frame: {blue:?}"
        );
        assert!((player.position().unwrap() - 2.75).abs() < 0.05);
        player.play();
        until(&ctx, &mut player, State::Ended);
        player.play();
        let (replay_id, red) = video_color(&until(&ctx, &mut player, State::Playing));
        assert_ne!(seek_id, replay_id);
        assert!(
            red.r() > 180 && red.b() < 50,
            "replay should start at red: {red:?}"
        );
        let out = pass(&ctx, &mut player, false);
        assert_eq!(player.state(), State::Stopped);
        assert!(player.position().is_none() && player.aspect_ratio().is_none());
        assert!(out.textures_delta.free.contains(&replay_id));
        assert_eq!(player.volume(), 0.4);
        assert!(player.is_muted());
        assert!(media_file.as_ref().is_none_or(|p| p.is_file()));
        player.play();
        let (drop_id, _) = video_color(&until(&ctx, &mut player, State::Playing));
        drop(player);
        assert!(media_file.is_none_or(|p| !p.exists()));
        assert!(ctx
            .run(RawInput::default(), |_| {})
            .textures_delta
            .free
            .contains(&drop_id));
        println!("H.264/AAC: real decoded pixels, paused dedup, superseded exact seek, end/replay, clipped stop, drop and private temp lifetime: OK");

        if let Some(short) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_SHORT") {
            let mut player = AvFoundationPlayer::new(short).unwrap();
            player.set_muted(true);
            player.play();
            // Deliberately slower than the entire clip, as can happen on a loaded UI.
            let deadline = Instant::now() + Duration::from_secs(12);
            let mut saw_picture = false;
            while player.state() != State::Ended {
                assert!(
                    Instant::now() < deadline,
                    "one-sample clip did not reach EOF"
                );
                autoreleasepool(|_| {
                    NSRunLoop::currentRunLoop()
                        .runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.100))
                });
                let out = pass(&ctx, &mut player, true);
                assert_ne!(player.state(), State::Failed, "{:?}", player.take_error());
                saw_picture |= out.textures_delta.set.iter().any(|(_, d)| {
                    matches!(&d.image, egui::ImageData::Color(_))
                        && d.image.width() > 1
                        && d.image.height() > 1
                });
            }
            assert!(player.duration().unwrap() < 0.100);
            assert!(saw_picture && player.aspect_ratio().is_some());
            assert!(player.take_error().is_none());
            let end = player.duration().unwrap();
            assert!(player.seek(0.0));
            let _ = video_color(&until(&ctx, &mut player, State::Paused));
            assert!(player.seek(end));
            until(&ctx, &mut player, State::Ended);
            assert_eq!(player.position(), Some(end));
            assert!(player.take_error().is_none());
            println!("one-sample MP4: texture at 100 ms polling, natural EOF and explicit seek-to-end: OK");
        }

        if let Some(delayed) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_DELAYED") {
            let path = Path::new(&delayed);
            delayed_sample(&ctx, path);
            pause_in_leading_gap(&ctx, path);
        }

        if let Some(long_gap) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_LONG_GAP") {
            long_leading_gap(&ctx, Path::new(&long_gap));
        }

        if let Some(unusable) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_UNUSABLE") {
            let mut player =
                AvFoundationPlayer::new_from_bytes(&fs::read(unusable).unwrap()).unwrap();
            let media_file = private_file();
            player.set_muted(true);
            player.play();
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                runloop_for(0.100);
                pass(&ctx, &mut player, true);
                assert!(
                    player.aspect_ratio().is_none(),
                    "bad sample produced a picture"
                );
                if player.state() == State::Failed {
                    break;
                }
                assert_eq!(player.state(), State::Loading, "bad sample succeeded");
                assert!(Instant::now() < deadline, "bad sample did not fail");
            }
            let error = player.take_error().expect("missing media error");
            assert!(player.take_error().is_none());
            assert!(media_file.is_none_or(|p| !p.exists()));
            println!("MP4 with one corrupt video sample: no picture, terminal one-shot error ({error}), private file removed: OK");
        }

        if let Some(audio_only) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_AUDIO_ONLY") {
            let mut player =
                AvFoundationPlayer::new_from_bytes(&fs::read(audio_only).unwrap()).unwrap();
            let media_file = private_file();
            player.set_muted(true);
            player.play();
            until(&ctx, &mut player, State::Failed);
            assert!(player
                .take_error()
                .unwrap()
                .to_string()
                .contains("no video track"));
            assert!(player.take_error().is_none());
            assert!(media_file.is_none_or(|p| !p.exists()));
            println!("audio-only MP4: one-shot no-video error and private file removed: OK");
        }

        if let Some(portrait) = env::var_os("EGUI_VIDEO_NATIVE_SMOKE_PORTRAIT") {
            let mut player = AvFoundationPlayer::new(Path::new(&portrait)).unwrap();
            player.set_muted(true);
            player.play();
            let _ = video_color(&until(&ctx, &mut player, State::Playing));
            let aspect = player.aspect_ratio().unwrap();
            assert!(
                (aspect - 9.0 / 16.0).abs() < 0.01,
                "bad portrait aspect: {aspect}"
            );
            player.stop();
            println!("portrait display aspect from MP4 track matrix: OK");
        }
    }
}

fn main() {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    smoke::run();
}
