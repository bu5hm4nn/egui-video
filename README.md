# egui-video, a video playing library for [`egui`](https://github.com/emilk/egui)
[![license](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/n00kii/egui-video/blob/main/README.md)

Plays local videos in egui, with two explicit, default-off backends:

- `avfoundation`: AVFoundation on Apple Silicon macOS, using CPU textures or Metal import with wgpu. See the [native player example and host handoff](docs/native-macos.md).
- `ffmpeg-linked`: the existing FFmpeg/SDL2 player, described below. Enable `from_bytes` with either backend if the source is downloaded bytes rather than a local path.

This project was forked from https://github.com/n00kii/egui-video which appeared abandoned.

For the FFmpeg backend, video decoding runs on the CPU. Its default renderer converts decoded frames into `egui::ColorImage`. The optional `glow-yuv` feature uploads YUV planes directly and converts them in a shader on an existing egui Glow context.

## Shared playback interface

`FfmpegPlayer` and `AvFoundationPlayer` use the same egui overlay: click-to-play, play/pause, timeline, and audio controls. After backend-specific construction, hosts can use `egui_video::VideoPlayer` (including `&mut dyn VideoPlayer`) for the same `ui`, play, pause, stop, position, and seek calls. Existing backend-specific APIs remain available.

## Cargo features

| Feature | Purpose |
|---|---|
| `auto` | [Backend-neutral eframe integration](docs/embedded-video.md) with target-specific playback |
| `avfoundation` | System playback on Apple Silicon macOS |
| `ffmpeg-linked` | Build-time-linked FFmpeg playback |
| `glow-yuv` | FFmpeg YUV upload and conversion on Glow |
| `metal-import` (`file-player`) | AVFoundation + wgpu with IOSurface import available |

The library has no default features. The FFmpeg feature aliases `video-ffmpeg`, `gpu-glow`, and `file-player/ffmpeg` still work, as does the Rust name `Player`. Runtime FFmpeg discovery is not implemented.

## FFmpeg usage (`ffmpeg-linked`)
```rust
/* called once (top level initialization) */

{ // if using audio...
    let audio_sys = sdl2::init()?.audio()?;
    let audio_device = egui_video::init_audio_device(&audio_sys)?;

    // don't let audio_device drop out of memory! (or else you lose audio)

    add_audio_device_to_state_somewhere(audio_device);
}
```
```rust
/* called once (creating a player) */

let mut player = egui_video::FfmpegPlayer::new(ctx, my_media_path)?;

{ // if using audio...
    player = player.with_audio(&mut my_state.audio_device)
}
```
```rust
/* called every frame (showing the player) */
player.ui(ui, [player.width as f32, player.height as f32]);
```
## Experimental GPU video on Glow

Enable `egui-video/glow-yuv` to opt in; add `from_bytes` for videos loaded from bytes. The fast path requires native desktop OpenGL 3.2+ / GLSL 1.50, three texture units, and sufficient texture dimensions. It supports progressive 8-bit software YUV420P, BT.601 or BT.709, limited or full range, and left or center chroma siting. Untagged frames default to limited BT.601 with left siting. Unsupported formats or contexts use CPU video; an oversized CPU texture is scaled to fit the host limit. GLES, the web, HDR, hardware decoding, and wgpu video are not part of this prototype. macOS has native Glow test coverage; Windows and Linux are unverified.

For Gossip or another eframe host, keep the app's existing renderer selection. When `CreationContext::gl` is present, call `unsafe { GlowVideoRenderer::install(&cc.egui_ctx, gl) }` during app creation, with that Glow context current. This opts new players on that egui context into GPU video and schedules retired-texture cleanup automatically. Keep calling `Player::new` or `Player::new_from_bytes`, `with_audio`, and `player.ui` as usual. Without a successful install, those constructors still use CPU video. Keep the returned handle and call `unsafe { renderer.shutdown(gl) }` in eframe's Glow `on_exit` hook while the matching context is current.

For explicit per-player opt-in instead, use `GlowVideoRenderer::new` with `Player::new_glow` or `Player::new_from_bytes_glow`. With that setup, call `renderer.collect_garbage(ui.painter())` from your UI and `renderer.shutdown(gl)` before destroying the context.

`Player::texture_handle` holds the CPU image, or a small CPU poster while GPU video is enabled. Stopped GPU players show the poster and release their full-size planes on the next cleanup callback; paused players retain their last drawn frame. When Play starts a Glow player, it keeps the poster visible while it decodes and draws the first frame. Audio decoding and further video decoding start after that draw; no additional full-size frame queue is kept for stopped previews. A feed should stop players when collapsed or fully offscreen.

### Example and benchmark

`file-player` defaults to `auto,glow`; the Apple Silicon release bundle uses `auto,wgpu`. Explicit FFmpeg builds retain the FFmpeg CLI and benchmarks. Use `--no-default-features` to select only the backend and renderer you want. For example, on Apple Silicon macOS:

```sh
cargo run -p file-player --no-default-features --features avfoundation,glow -- /path/to/video.mp4
cargo run -p file-player --no-default-features --features metal-import -- /path/to/video.mp4
```

`ffmpeg-linked,wgpu` uses FFmpeg with ordinary egui textures. `--video-texture` selects how the picture reaches egui, not the renderer. The FFmpeg player's `--video-texture glow-yuv` and `--bench` require Glow. The example's explicit `ffmpeg-linked` feature overrides `auto`; if both example renderer features are enabled, the example selects Glow. AVFoundation on wgpu tries Metal import and falls back to AVFoundation CPU textures; use `--video-texture=cpu` to force that path. The FFmpeg CLI still accepts `--renderer cpu|gpu`. Use `--no-default-features` to exclude FFmpeg and SDL2 from an AVFoundation build. The separate [screen-capture test player](tests/video03/README.md) uses the same build features.

```sh
cargo build --release -p file-player --no-default-features --features ffmpeg-linked,glow
cargo build --release -p file-player --features glow-yuv,feed-fixture
./target/release/file-player --help
./target/release/file-player --video-texture glow-yuv /path/to/video.mp4
./target/release/file-player --video-texture glow-yuv --feed-fixture /path/to/short-video.mp4
```

Use a short clip for the six-player byte-fed fixture. Enable the default-off `diagnostics` feature for `--bench`. Compare CPU and GPU modes **in the same Glow build** after warmup, with the same audio, clip, and display settings:

```sh
cargo build --release -p file-player --features glow-yuv,diagnostics
clip='/Users/Nethanja/Downloads/bbb_sunflower_2160p_60fps_stereo_abl.mp4'
for size in 320x360 704x792; do
  ./target/release/file-player --video-texture cpu --video-size "$size" --bench "$clip"
  ./target/release/file-player --video-texture glow-yuv --video-size "$size" --bench "$clip"
done
```

Run from a native GUI session and alternate CPU/GPU order in later repetitions. `file-player` autoplays after the first window render so the initial window setup is not part of playback. Keep the video widget fully visible. `--bench` measures decoded media time `[5 s, 25 s)` and prints effective mode, display geometry, process CPU, per-stage timings, and available delivery counts. GL upload-call CPU timing is not GPU execution time, and software draw/overwrite counts do not identify compositor drops. Use `--bench-window START:END` for an explicitly shorter media window. See the [Glow benchmark notes](GLOW_VIDEO_BENCHMARK.md) for measured results and validation limits.

### Diagnose startup stutter

With the FFmpeg backend enabled, add `egui-video/diagnostics` and set `EGUI_VIDEO_DEBUG=1` when launching your host to emit diagnostics to stderr (for example, run `EGUI_VIDEO_DEBUG=1 cargo run --profile devel -p gossip --features video-ffmpeg,egui-video/diagnostics` from the Gossip checkout). The library’s `diagnostics` feature does not select a playback backend. The environment variable has no effect without both FFmpeg and diagnostics. Each player gets a numeric ID; diagnostics do not print media URLs or paths. Startup lines separate opening/probing, first-frame decode, poster preparation, the byte-to-tempfile copy, and audio setup. Playback lines show time to the first published frame, and in Glow mode the first draw, whether the upload allocated textures, and the CPU time spent in the GL upload calls.

While a Glow video is playing and visible, the widget requests a viewport repaint at the nominal frame interval as well as on new frame publication. This helps when worker-thread repaint requests are coalesced, but cannot bypass the host's frame limit or make a busy UI thread draw.

During playback, `stutter:` summaries are capped at one per second per player. `mailbox_replaced` counts decoded Glow frames replaced before upload; `worker_over_budget` and `upload_over_budget` compare CPU work to the nominal frame period. The gap counters flag gaps more than twice that period (at least 35 ms) between worker publications or distinct Glow draws. These signals can show where video delivery stalled, but do not measure GPU execution, audio underruns, or frames missed by the compositor.

With `GlowVideoRenderer::install`, the same summaries also include `ui[...]`. `egui_pass` measures work inside an egui pass (including host UI work); `between_egui_passes` covers the time from the prior pass's end to the current pass's start (including rendering, swap, and event-loop wait); `pass_end_to_glow` measures how long the callback waited after egui finished building its UI. `widget_passes_skipped` counts intervening egui passes in that viewport that did not queue this player (for example, because the feed skipped or clipped it). These are per-window maxima, not necessarily from the same frame; `timed_passes=0` means no matched pass timings were available.

### current caveats
 - need to compile in `release` or `opt-level=3` otherwise limited playback performance
 - ~~bad (playback, seeking) performance with large resolution streams~~
 - ~~seeking can be slow (is there better way of dropping packets?)~~
 - ~~depending on the specific stream, seeking can fail and mess up playback/seekbar (something to do with dts?)~~
 - ~~no audio playback~~
