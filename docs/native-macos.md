# VIDEO-03: Apple Silicon macOS playback

`egui-video` uses AVPlayer for audio, volume, seeking and media time. The UI pulls BGRA from `AVPlayerItemVideoOutput` at the current AVPlayer item time and updates one ordinary egui texture. Glow and wgpu need no custom pipeline, renderer installation, or audio setup. BGRA conversion honors row stride, uses Core Video's display size and clean aperture, and applies the video track's preferred transform in the draw mesh. Oversize frames are downsampled to the host's texture-side limit. This is a CPU copy/upload path, not zero-copy GPU import. The target is self-contained SDR MP4 with H.264/AAC; HDR, live streaming, protected media, multiple selected video tracks, and guaranteed hardware decoding are out of scope.

## Host handoff

- **Features:** Defaults are empty. Enable `egui-video/avfoundation` for the native path; add `egui-video/from_bytes` only if you need the byte constructor. The opt-in FFmpeg backend is `egui-video/ffmpeg-linked`, with root exports including `FfmpegPlayer`, `PlayerState`, and audio helpers. `glow-yuv` implies `ffmpeg-linked`; do not enable it in the native release. Library `diagnostics` does not select a backend. Cargo features are additive across dependencies. Native playback never retries through FFmpeg, SDL2, or a remote URL.
- **Gate:** Use `#[cfg(all(feature = "<host-native-feature>", target_os = "macos", target_arch = "aarch64"))]` around native types and call sites; the library exports them only under the equivalent cfg. `egui_video::AVFOUNDATION_AVAILABLE` is an always-present compile-time `bool`, useful when advertising backend availability, not GUI/audio release signoff. Intel is intentionally excluded, including the x86_64 slice of a universal build. Enabling `avfoundation` on a different target does not compile Apple bindings or automatically enable FFmpeg.
- **Media:** Construct `AvFoundationPlayer::new(local_path)` only after the host has made the existing download/cache/volatile/visibility decision. The host must retain the local file for the player lifetime. Use `AvFoundationPlayer::new_from_bytes(&downloaded_bytes)` only if there is no suitable host-owned file; this synchronously copies the bytes into a private temporary `.mp4`, retained across stop/replay and removed on terminal failure or drop. For progressive HTTP(S) playback, use `AvFoundationPlayer::new_from_url` instead; see [Embedding video in eframe](embedded-video.md#streaming-a-remote-mp4). The backend forbids AVURLAsset references to data outside the container. The temp file is not a cache entry and cannot honor volatile eviction unless the host drops the player when evicting it.
- **UI lifecycle:** Construct, control, draw, and drop on the macOS main thread. Use one egui context per player. Construction does not start playback; `play()` opens the player on demand, and the visible widget drives loading/frame delivery and repaint scheduling. Apply host controls before painting; if calling them outside the egui pass, have the host request a repaint. Use `ui(&mut Ui, Vec2) -> Response` for built-in controls or `paint_at(&Ui, Rect)` for a clipped, aspect-fit image with host controls. Both stop when the video rect is fully clipped. **When the host skips the call** (collapsed, virtualized, filtered, hidden tab, minimized window, or otherwise no longer visible), call `stop()` or drop explicitly. Stop pauses AVPlayer and detaches the item/output, cancels seeks/loading, and releases the texture through the next egui texture delta; it retains the local source, volume and mute. Drop the player on replacement or when clearing the media entry. A visible pause is deliberately different: it keeps the last picture and doesn't upload again while paused.
- **Errors/fallback:** Handle `Result<AvFoundationPlayer, AvFoundationError>` at construction. After painting, use `take_error() -> Option<AvFoundationError>` for a terminal AVFoundation error (once per instance). Keep the error/fallback state in the host; `Failed` cannot be retried on the same instance. Continue to offer the existing user-openable link. The library does not open links, log failures, or perform another download.

Public control/query methods: `play()`, `pause()`, `stop()`, `seek(seconds: f64) -> bool` (false if not ready or input is non-finite), `state() -> AvFoundationPlaybackState` (`Stopped`, `Loading`, `Playing`, `Paused`, `Seeking`, `Ended`, `Failed`), `position() -> Option<f64>`, `duration() -> Option<f64>`, `aspect_ratio() -> Option<f32>`, `volume() -> f32`, `set_volume(f32)`, `is_muted() -> bool`, and `set_muted(bool)`. Timeline units are seconds; volume is 0–1 and independent of mute. `play()` after end or stop starts from zero. Seek blanks the old image, detaches the old output, and reads a fresh output only after the latest AVPlayer seek completes. If AVFoundation interrupts that seek without failing the item, playback recovers at the actual AVPlayer time. No new output retains the current picture; explicit blank output clears it. Pausing before the first picture suspends the startup deadline. If playback reaches the end without ever presenting a frame, the backend makes one bounded attempt to pull from a nonempty video edit without changing the reported end position. If no usable picture is decoded, the player reports a terminal error. `AvFoundationError` implements `Display` and `Error`.

## Example and manual checks

Run in a native GUI session. Start without a path to use **Browse…**, **Load**, and **Clear** in the window. **Load** leaves playback stopped until you click **Play**; an optional positional path autoplays once the window is visible. Paths may contain spaces. The example stops on native AppKit visibility notifications even if a hidden or minimized window is not redrawn. Use the separate E2E player for scroll clipping checks.

```sh
cargo run --release -p file-player --no-default-features --features avfoundation,glow -- /absolute/path/to/local.mp4
cargo run --release -p file-player --no-default-features --features avfoundation,wgpu -- /absolute/path/to/local.mp4
```

For **each renderer**, check a representative 1080p H.264/AAC MP4 with audible audio, a portrait MP4 with rotation metadata, and corrupt/unsupported media. Verify picture orientation/aspect, partial scroll clipping, play/pause/resume, paused and playing seek, end/replay, mute/volume, and audible sync. Confirm collapse, fully scroll offscreen, minimize or close stops audio. In the host feed, repeat with several players and verify skipped/offscreen ones have no active decoding, uploads, or full-size textures; confirm fallback, cache/volatile teardown, and actual release bundle contents. Do not commit fixture media.

For the on-demand, window-only renderer pixel suite, see [VIDEO-03 capture E2E](../tests/video03/README.md).

On Apple Silicon macOS, `file-player` with `avfoundation,wgpu` tries IOSurface Metal import by default. `--video-texture=cpu` forces AVFoundation CPU textures, which also remain the automatic fallback. See [IOSurface Metal import](native-metal-experiment.md) for scope and benchmark results.

## Validation record

Test machine: `aarch64-apple-darwin`, macOS 26.7.1 (25G241), SDK 27.2. egui/eframe/egui_glow stay on `20d9aaf91f3f792c53ce252fd8bc8cc4bdc51f78`. Live stable records from the [official crates.io sparse index](https://index.crates.io/) were checked before adding dependencies. Native library resolves `objc2` **0.6.5**, `block2` **0.6.2**, `objc2-av-foundation`, `objc2-core-media`, `objc2-core-video`, and `objc2-foundation` **0.3.2** each (transitive `objc2-core-foundation` and `objc2-core-graphics` also **0.3.2**), and byte loading uses `tempfile` **3.27.0**. FFmpeg backend dependency requirements are unchanged except for the shared `tempfile` version floor.

The following generates small, disposable test files. FFmpeg is **only a fixture-generation tool here**, not part of the native player graph:

```sh
D=$(mktemp -d)
mkdir "$D/media-tmp"
ffmpeg -v error -f lavfi -i 'color=red:size=320x180:rate=30:d=2' \
  -f lavfi -i 'color=blue:size=320x180:rate=30:d=2' \
  -f lavfi -i 'sine=frequency=440:duration=4' \
  -filter_complex '[0:v][1:v]concat=n=2:v=1:a=0[v]' -map '[v]' -map 2:a \
  -c:v libx264 -pix_fmt yuv420p -c:a aac -movflags +faststart "$D/colors.mp4"
ffmpeg -v error -display_rotation 90 -i "$D/colors.mp4" -c copy "$D/portrait.mp4"
TMPDIR="$D/media-tmp" EGUI_VIDEO_NATIVE_SMOKE_TMPDIR="$D/media-tmp" \
  EGUI_VIDEO_NATIVE_SMOKE_MP4="$D/colors.mp4" EGUI_VIDEO_NATIVE_SMOKE_PORTRAIT="$D/portrait.mp4" \
  cargo test -p egui-video --features avfoundation,from_bytes
ffmpeg -v error -i "$D/colors.mp4" -vf scale=1920:1080 -c:v libx264 -preset fast \
  -pix_fmt yuv420p -c:a copy -movflags +faststart "$D/colors-1080p.mp4"
TMPDIR="$D/media-tmp" EGUI_VIDEO_NATIVE_SMOKE_TMPDIR="$D/media-tmp" \
  EGUI_VIDEO_NATIVE_SMOKE_MP4="$D/colors-1080p.mp4" EGUI_VIDEO_NATIVE_SMOKE_PORTRAIT="$D/portrait.mp4" \
  cargo test -p egui-video --release --features avfoundation,from_bytes --test native_smoke
cargo test -p egui-video --features ffmpeg-linked,from_bytes,glow-yuv,diagnostics --lib
cargo build -p file-player --release --no-default-features --features ffmpeg-linked,glow
```

- Native tests passed: two geometry/BGRA unit tests and a main-thread smoke test with real AVPlayer/Core Video decode, headless egui texture deltas, paused deduplication, a superseded exact seek (verified by distinct decoded colors), end/replay, clipped stop/drop, portrait display aspect, one-shot malformed-media error, and private file permissions/retention/removal. The smoke test passed in debug with the 320×180 fixture and in release with the synthetic 1920×1080 fixture. It runs muted and does not create a GPU renderer or a window.
- FFmpeg tests: 21 passed, 1 ignored; the FFmpeg example release build passed with FFmpeg/SDL2 explicitly present in its graph (`ffmpeg-sys-next` 9.1.1, `sdl2-sys` 0.39.0 in this resolution).
- `cargo check -p egui-video --no-default-features --features avfoundation --target <target>` and the corresponding `cargo tree` passed for `x86_64-apple-darwin` and `wasm32-unknown-unknown` with those targets installed (Rust 1.99.1). Neither target pulled the AVFoundation backend or FFmpeg backend dependencies; this is only a compile/feature gate check, not Intel playback.
- Both native renderer example release builds and `--help` passed. Graph, link map, dynamic links and symbols were checked on each arm64 executable. Both link system AVFoundation, CoreMedia, and CoreVideo; neither showed FFmpeg/libav/libswscale/libswresample/SDL2. The `avfoundation,from_bytes` library graph was also clean. Example builds are bare executables, not the host app bundle.

Reproduce the arm64 dependency/binary checks (a link map checks linker inputs, not just dynamic links):

```sh
D=$(mktemp -d)
for renderer in glow wgpu; do
  cargo tree -p file-player --no-default-features --features "avfoundation,$renderer" \
    --target aarch64-apple-darwin -e normal,build > "$D/$renderer.tree"
  cargo rustc -p file-player --bin file-player --release --no-default-features --features "avfoundation,$renderer" \
    -- -C "link-arg=-Wl,-map,$D/$renderer.linkmap"
  cp target/release/file-player "$D/file-player-$renderer"
  otool -L "$D/file-player-$renderer" > "$D/$renderer.otool"
  nm "$D/file-player-$renderer" > "$D/$renderer.nm"
  rg -i 'ffmpeg|libav(codec|device|filter|format|util)|libsw(scale|resample)|sdl2|_avcodec_|_avformat_|_SDL_Init' \
    "$D/$renderer.tree" "$D/$renderer.linkmap" "$D/$renderer.otool" "$D/$renderer.nm" # expect no hits
done
cargo tree -p egui-video --no-default-features --features avfoundation,from_bytes \
  --target aarch64-apple-darwin -e normal,build
cargo tree -p file-player --target aarch64-apple-darwin -e normal,build
```

### Review regression checks

With `D` and the two-color and portrait fixtures from above:

```sh
ffmpeg -v error -f lavfi -i 'color=red:size=320x180:rate=120' \
  -frames:v 1 -c:v libx264 -pix_fmt yuv420p "$D/short.mp4"
ffmpeg -v error -itsoffset 0.600 -i "$D/short.mp4" \
  -f lavfi -i 'anullsrc=r=48000:cl=mono:d=2.0' -map 0:v -map 1:a \
  -c:v copy -c:a aac -use_editlist 1 -movie_timescale 1000 "$D/delayed-base.mp4"
python3 tests/fixtures/append_empty_video_edit.py "$D/delayed-base.mp4" "$D/delayed.mp4"
ffmpeg -v error -itsoffset 11 -i "$D/short.mp4" \
  -f lavfi -i 'anullsrc=r=48000:cl=mono:d=13' -map 0:v -map 1:a \
  -c:v copy -c:a aac -use_editlist 1 -movie_timescale 1000 "$D/long-gap.mp4"
ffmpeg -v error -i "$D/delayed-base.mp4" -map 0 -c copy -bsf:v 'noise=amount=1' "$D/unusable.mp4"
ffmpeg -v error -i "$D/colors.mp4" -map 0:a -c copy "$D/audio-only.mp4"
TMPDIR="$D/media-tmp" EGUI_VIDEO_NATIVE_SMOKE_TMPDIR="$D/media-tmp" \
  EGUI_VIDEO_NATIVE_SMOKE_MP4="$D/colors.mp4" EGUI_VIDEO_NATIVE_SMOKE_PORTRAIT="$D/portrait.mp4" \
  EGUI_VIDEO_NATIVE_SMOKE_SHORT="$D/short.mp4" EGUI_VIDEO_NATIVE_SMOKE_AUDIO_ONLY="$D/audio-only.mp4" \
  EGUI_VIDEO_NATIVE_SMOKE_DELAYED="$D/delayed.mp4" EGUI_VIDEO_NATIVE_SMOKE_UNUSABLE="$D/unusable.mp4" \
  EGUI_VIDEO_NATIVE_SMOKE_LONG_GAP="$D/long-gap.mp4" \
  cargo test -p egui-video --no-default-features --features avfoundation,from_bytes
for renderer in glow wgpu; do
  EGUI_VIDEO_NATIVE_SMOKE_MP4="$D/colors.mp4" \
    cargo test -p file-player --no-default-features --features "avfoundation,$renderer" --test window_visibility
done
```

The muted smoke checks include an 8.3 ms, one-sample H.264 clip delivering a texture with 100 ms UI polling and reaching both natural EOF and an explicit seek-to-end. The delayed fixture presents its only sample at 600 ms, with empty video edits on both sides. It reproduces the former no-frame failure when egui skips the entire video interval. The regression checks that the next paint at EOF starts an in-range probe, then verifies the decoded red pixels and unchanged end position. A separate pass pauses in the leading gap for >10 s, resumes, and reaches EOF. A corrupt one-sample video and an audio-only MP4 both fail once without creating a picture and remove their byte tempfiles. Unit tests additionally simulate time across the paused startup deadline and invoke a stale EOF callback after seek completion on an 8.3 ms timeline; they also cover EOF with no usable output, explicit blank vs. unchanged output and texture release, and interrupted-seek recovery. Real superseded seeks are also exercised by the two-color smoke; a latest-seek cancellation is injected at the callback in the unit tests, not forced end to end in AVPlayer. The window test posts an AppKit minimize notification for an unordered window and verifies stop without an egui pass, a repaint request, and the early visibility guard. It does not exercise a real desktop minimize/restore.

The 11 s leading-gap fixture exceeds the 10 s startup budget. It must decode the red frame and reach clean EOF. A unit test verifies that only an advancing clock before the first video edit extends the startup deadline; a stalled clock or missing pixels within the video edit still times out.

### High-resolution throughput probe

For the local 3840×4320 stacked Big Buck Bunny H.264 clip at 60 fps, run the opt-in release check:

```sh
EGUI_VIDEO_NATIVE_THROUGHPUT_MP4=/path/to/bbb_sunflower_2160p_60fps_stereo_abl.mp4 \
  cargo test --release -p egui-video --features avfoundation,from_bytes --test native_smoke -- --nocapture
```

This counts texture updates over three seconds of media time before GPU upload; it is not a compositor drop counter. It targets a 60 fps input and fails below 55 texture updates/s. On the tested Apple Silicon Mac the original delivered 11.7 updates/s on two runs; a 960×1080 H.264 60 fps transcode of the opening delivered 59.9 updates/s. A standalone AVPlayer output probe also delivered far fewer than 60 frames/s from the original with native pixel buffers or a smaller BGRA output, without egui. This locates a bottleneck upstream of Glow and wgpu, but does not establish whether AVPlayer's decode path or its playback/output scheduling is the cause. The stacked clip is a stress case, not a supported 60 fps performance claim.

**Not signed off:** Actual Glow/wgpu GUI presentation (including desktop minimize/restore and portrait rotation direction), audible audio/A/V sync, multi-video feed behavior, older macOS releases, Intel playback, and the real Gossip feature graph, binary/link map, `.app` contents, run commands and release signoff. Use the exact Gossip release package and feature set rather than a workspace-wide graph; inspect all bundle executables/frameworks/dylibs as well as the top-level app. The example's results do not certify that app or bundle.
