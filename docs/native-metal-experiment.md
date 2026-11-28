# Apple Silicon file-player: AVFoundation BGRA → Metal → wgpu

On `aarch64-apple-darwin`, `file-player` with `avfoundation,wgpu` tries Metal import by default when wgpu is selected. `--video-texture=metal-import` explicitly selects it. `metal-import` is shorthand for those features. Normal playback retains automatic CPU fallback, and `--video-texture=cpu` forces CPU textures. Glow still uses CPU textures for native video; other operating systems and Intel Macs do not enable this importer. This integration is for `file-player` only: `egui-video` hosts still own renderer integration via the unstable frame import hook included in `avfoundation`. Without an installed importer, playback uses CPU textures. The egui pin and the example's default FFmpeg + Glow build are unchanged.

```sh
cargo build --release -p file-player --bin file-player --no-default-features \
  --features metal-import --target aarch64-apple-darwin
B=target/aarch64-apple-darwin/release/file-player
M=tests/video03/media/photojoseph-sync-5994-hd.mov
"$B" --video-texture=metal-import "$M" # explicitly selects Metal import
"$B" --video-texture=cpu "$M"    # ordinary native texture and AVFoundation BGRA output
```

What is avoided: the **application's** CPU BGRA→RGBA pixel traversal, egui `ColorImage`, and wgpu upload for a successfully imported frame. The Metal texture aliases the CVPixelBuffer's IOSurface; import does not copy pixels, lock its base address, or read back. AVFoundation is **still asked for BGRA** and can convert/copy upstream. This is neither NV12 import nor evidence of decoder-to-display zero-copy, hardware decode, lower GPU busy time, or lower system-wide memory use.

## Compatibility and safety audit

- **Pinned ecosystem:** egui/eframe `20d9aaf91f3f792c53ce252fd8bc8cc4bdc51f78`, `wgpu` 24.0.5, `wgpu-core` 24.0.5, `wgpu-hal` 24.0.4. Use eframe's `egui_wgpu::wgpu` re-export, not a separate wgpu version. The official [crates.io sparse index](https://index.crates.io/) was checked: stable `wgpu` 30.0.2 and `metal` 0.33.0 were available, but HAL 24.0.4 takes **`metal::Texture` from 0.31.0**, not from a different crate version or from objc2-metal. The target-only optional dependency is therefore fixed at `metal = "=0.31.0"`. The current stable `objc2-core-video`, `objc2-core-foundation`, `objc2-io-surface` and `objc2-metal` 0.3.2 APIs provide the Core Video cache and typed MTL inspection (the IOSurface Core Foundation feature is explicitly enabled to provide `Type` for the generated Core Video getter). `libc` 0.2.191 is the existing workspace resolution, used here only for benchmark process CPU.
- **Same device and initialized:** `wgpu::Device::as_hal` borrows the exact Metal device, retains it, and exits the HAL read lock before any wgpu calls. `CVMetalTextureCacheCreateTextureFromImage` uses that device. The code checks pointer identity of `MTLTexture.device` and of its plane-0 IOSurface against the source. `wgpu` `api/device.rs::create_texture_from_hal` requires the same device, a matching descriptor, and initialized contents. A retained AVPlayer output frame is the producer-initialized image. In pinned `wgpu-core` `device/resource.rs::create_texture_from_hal`, `TextureClearMode::None` and `Texture::new(..., false)` initialize the tracker with zero uninitialized layers (`resource.rs`); the `UNINITIALIZED` tracker state is a **usage** transition, not a request to clear data. In pinned Metal HAL `device.rs`, `texture_from_raw` transfers an owned Metal reference and the default full-range view of the same format retains the raw texture. No writable wgpu usage is exposed.
- **Exact Metal allowlist:** one video track, one `avc1` or `hvc1` format description, no alpha/HDR track characteristic or alpha format mode, and explicit BT.709 primaries, transfer and matrix both in the format description and on the decoded frame. Compressed YCbCr must be video range (`FullRangeVideo = false` or Core Media’s absent/default false); Core Video must describe `32BGRA` as full-range RGB, and conflicting decoded range tags are rejected. The delivered buffer must be nonplanar, have a valid byte extent and a positive Core Video opaque-alpha hint, and not have an alpha mode attachment. ICC, custom gamma, guessed color, HDR/log overrides and unclassified `CGColorSpace` attachments are not imported (allowed names: ITU-R BT.709 or the observed `kCGColorSpaceCoreMedia709`). The CPU path forces alpha opaque; the Metal path trusts the producer’s opaque declaration, not a pixel scan. This is byte parity with the existing CPU interpretation: both display decoded RGB bytes through sRGB textures. It is **not** a BT.709-to-sRGB color-management pipeline or HDR/alpha support. Hardware dimensions, exact device and IOSurface plane, format, depth, mips/layers/samples and texture usage are still checked. Stride need not be tight.
- **Geometry:** only square pixels and full raster (no crop, offsets, rational clean apertures or display-size override). Present clean/preferred aperture dictionaries must describe the full raster; the delivered clean rect and display size must independently match. Only exact right-angle rotations/reflections and finite track translation are classified. Both `CVImageBufferIsFlipped` and `CVMetalTextureIsFlipped` must be **true**: Apple defines that as upper-left origin, not an instruction to flip again. Core Video’s normalized Metal clean corners must independently be `[0,1], [1,1], [1,0], [0,0]` in LL/LR/UR/UL order. No corrective guess is made for a crop or unexpected origin. The existing CPU geometry/conversion behavior has not been redefined by the Metal allowlist.
- **Producer lifetime and bounded retirement:** a displayed lease owns the *original* CVPixelBuffer, its CVMetalTexture (Apple's documented no-recycle token in `CVMetalTextureCache.h`), and the wgpu texture. The picture's destructor only enqueues it on the main thread, including from reentrant AppKit visibility notifications. At the next app update (or after rendering at exit), remove the unique egui User ID, then register `Queue::on_submitted_work_done` against **prior** submissions. In this pinned, single-window eframe integration `App::update` is followed synchronously on the UI thread by `paint_and_update_textures`/`Queue::submit`; a removed ID cannot be sampled in a later draw. Queue completion includes any previous paused repaints. Callbacks carry only an atomic flag; Core Video objects stay on the main thread. `Maintain::Poll` checks real Metal fence progress without waiting; `wgpu-core`'s pinned `Maintain::Wait` maintenance path discards HAL's `Ok(false)` timeout indicator and is deliberately not used by this importer. Recheck this contract before changing/adding render threads, queues, or pin versions. Four leases total (current, incoming, pending and retired); if full, use the CPU path for that frame, not an unbounded queue. This caps **our** retains, not Core Video/AVFoundation's internal pools.
- **Controls and fallback:** pause keeps the current picture; seek clears it and pulls from a fresh output. A dimension limit or four-lease saturation can decline a **usable BGRA** frame and use the existing CPU conversion of that frame, without an output swap. An incompatible experimental frame, failed same-frame conversion, or one second of eligible polling without a usable sample while starting or waiting after seek triggers **one** CPU-only output replacement per session (also tried before the existing short-clip EOF probe if needed). Known leading empty edits do not consume that one-second budget. Once a usable picture is established, ordinary `unchanged` polls alone are not treated as failures: a sparse stream or an empty edit can be valid. A session with a failed AVPlayer/item, or a renderer/device failure, is not recoverable by changing pixel buffer attributes.
- **Output replacement and clock:** the old picture is blanked before any new draw; imported pictures take the same fence-based retirement path. The CPU output uses the ordinary BGRA-only attributes, clears timestamp deduplication, and stays CPU-only through later seeks. Live testing found that AVFoundation can rewind or jump even with add-before-remove, so the same AVPlayer is paused while replacing the output, then seeks exactly to its saved item time before the successor is polled. This does not recreate the audio player/item, change its selection/mute/volume or change public play/pause intent; a newer user seek supersedes the restore. If the actual clock is temporarily invalid, the player remembers the rejection and polls again without waiting for a new frame. It keeps the previous picture until the swap starts; seeking or stopping cancels the pending retry. Waiting for a valid clock and waiting for the restore callback each have a separate ten-second deadline. The CPU picture budget starts after restoration (interrupted-seek picture recovery remains nonterminal); failed restoration is terminal, not another retry. A brief audio/visual interruption is possible; seamless audio is **not** verified. Each replacement logs position, prior import count and reason. CPU pictures delivered from the replacement are counted as fallbacks, not a pure path for A/B.

## Reproduce

Use a visible, unlocked Apple Silicon desktop. Keep the pointer outside the controls, do not interact with the test windows, and do not run compilation or other GUI tests concurrently with measurements. The benchmark needs no screen-capture permission. Use a compatible file long enough to span the full measurement; the local sync clip is a parity fixture, not a verified performance input. Audio is unmuted at volume 1 for both modes (default AVPlayer audio selection). Existing capture permission may be used separately for the pixel tests below; no prompting or capture of other windows.

```sh
ffprobe -v error -show_entries stream=codec_name,codec_type,width,height,r_frame_rate \
  -of compact "$M"
D=$(mktemp -d)
shasum -a 256 "$B" > "$D/binary.sha256"
for case in static motion; do
  for rep in 1 2; do
    for path in cpu metal-import; do
      sleep 1
      /usr/bin/time -l "$B" --avfoundation-bench="$case" --video-texture="$path" "$M" \
        > "$D/$case-$rep-$path.log" 2>&1 || echo "failed: $case-$rep-$path ($?)"
    done
  done
done
awk '/actual=|start media=|motion_commands=|metal_high_water=| real |maximum resident set size/' "$D"/*.log
```

Both cases start at a 640×480 pt client area. Motion drives actual window position and client resize together: wall-time triangle wave (4 s period), at most one pair of viewport commands per 50 ms, target 640×480 ↔ 960×720 pt, and up to +120/+70 pt offset. This is repeatable programmatic move/resize, not a human drag; the previous indicative run's input timing was unavailable for exact replication. Actual observed bounds and update-dependent command count are logged. CPU and Metal receive the same workload protocol on the same executable. Old indicative numbers are not used as controls.

A benchmark explicitly requesting Metal disables both same-frame CPU conversion and CPU-only output replacement, including during warm-up and the final UI pass. Missing importer setup or a fallback decision fails the run. Normal playback retains both fallback paths.

The player starts at zero for warm-up. The benchmark counts successful CPU texture decisions and imported texture registrations in UI passes with post-update media time in [3, 11) s; blank and UI-pass counts are separate. Start/end wall boundaries are the first UI observations crossing each media threshold, not frame timestamps. Gaps are between successive video decisions, nearest-rank percentiles, not vsync gaps. Process CPU is delta `getrusage(RUSAGE_SELF)` user+system time divided by interval wall time, one full core = 100%. `/usr/bin/time -l` peak RSS is **whole-process** lifetime high-water (bytes; MiB below); it does not attribute/pool IOSurfaces or count WindowServer/other AV processes. None of the texture counters are GPU scheduling, compositor present/displayed frames or decoder drops. No readback or capture occurs during benchmark runs.

## VIDEO-04 slice evidence

- On the local M1 Max, macOS 26.7.1, SDK 27.2, `CGPreflight` passed without prompting. During development the window-only run passed all ten generated cases (landscape and portrait × CPU, actual Metal, same-frame dimension fallback, silent experimental startup, injected incompatibility after capturing an actual import). Both transitions resumed on CPU and drained old Metal leases, then passed phase advance, pause, paused seek, partial clipping and fully clipped stop. The same run passed changing-pixel checks on the three local BBB files on ordinary CPU and on the metadata-triggered CPU replacement path. The motion-based real-media oracle did not detect enough change in the sync clip even on CPU; the runner now compares captured interior RGB values at the same paused seek on that clip, and also directly compares generated-fixture CPU and Metal/fallback samples. This **extended** live run could not be started after the console locked (preflight exit 77; no capture or prompt). The explicit BT.709 HEVC clip was inspected via AVFoundation + Core Video/Metal without capture, but its final live CPU/Metal comparison remains outstanding.
- Headless coverage includes decoded attachment type/value checks (opacity, required BT.709, PQ, RGB range, aperture, non-BGRA), rotated/reflected and invalid geometry, and Metal flip/clean-coordinate rejection. The import smoke test suppresses experimental pulls, then confirms CPU-only H.264/AAC output, nonzero time, unchanged mute/volume, and a paused seek without a second renegotiation. The graphical injections model failures; they are not reproduction of a firmware/decoder outage or capture of audio. See `target/video04/` for local logs.
- Final offline checks: `egui-video` tests with and without the then-separate frame import gate (12 and 10 units, respectively, plus smoke), using the [AVFoundation playback fixtures](native-macos.md); `file-player` bin tests with `metal-import,screen-e2e` (mapping and existing benchmark tests); `window_visibility` with `metal-import` (AppKit notification, not real minimize); checks for `avfoundation,glow`, `avfoundation,wgpu`, `metal-import,screen-e2e`; arm64 release E2E build; Swift `run.sh --self-test`; rust-analyzer LSP with Metal/screen-E2E/byte loading (23/23 files, flycheck complete, no diagnostics of warning or higher); `git diff --check` and shell syntax. Cargo still reports existing transitive `block` future incompatibility.
- These checks are historical. See the sections below for the later live parity, lifecycle, device-loss injection and benchmark evidence. The older untagged BBB results do not validate the current allowlist.

## Current allowlist: live parity and tagged benchmarks

`VIDEO03_REAL_MEDIA=1 ./tests/video03/run.sh --metal` passed after the E2E window's scroll box was replaced with a scripted clipping region. All ten generated playback cases passed. At paused seek, 240 sampled RGB channels per comparison matched exactly across the generated cases and in the real tagged PhotoJoseph HEVC CPU/Metal comparison. The three untagged BBB originals played through the CPU paths as expected. For both injected midstream transitions, the first accepted CPU picture had PTS 1.3333 s, within 13 ms of the saved target; the sampled actual AVPlayer clock matched that target. This checks the first accepted texture, not its exact compositor presentation or audible continuity. Logs: `target/video04/fixed-clip.log`.

The current importer checks typed aperture and display-dimension attachments before calling Core Video's geometry getters. An override is accepted only if both dimensions match the full raster.

For the benchmark, create a local 18-second copy of each BBB 2D 60 fps original with explicit BT.709 metadata in both the H.264 stream and MP4 container. No video or audio re-encoding is done; both paths use the same tagged derivative, and only the first audio track is included:

```sh
mkdir -p target/video04/tagged
for res in 1080p 2160p; do
  ffmpeg -nostdin -v error -i "tests/video03/media/bbb_sunflower_${res}_60fps_normal.mp4" \
    -t 18 -map 0:v:0 -map '0:a:0?' -c copy \
    -bsf:v 'h264_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1:video_full_range_flag=0' \
    -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv \
    -movflags +write_colr "target/video04/tagged/${res}60-bt709.mp4"
done
```

Use the benchmark recipe above, reversing path order for the second repetition. On the same M1 Max, with strict Metal selection, successful results were:

| Clip and window | CPU / Metal updates/s | CPU / Metal player CPU | CPU / Metal peak RSS (MiB) |
|---|---|---|---|
| 1080p60 still | 58.4–59.1 / 57.8–58.6 | 34.5–35.0% / 16.4–17.0% | 316–317 / 119 |
| 1080p60 moving | 58.0–58.3 / 55.8–58.1 | 41.9–42.0% / 27.0–27.2% | 317–318 / 120 |
| UHD60 still | 59.2 / 58.7–58.8 | 101.6–102.1% / 17.2–17.7% | 880–881 / 121 |
| UHD60 moving (one pair) | 58.9 / 56.9 | 108.4% / 27.7% | 910 / 122 |

14 of the 16 scheduled runs passed. The second UHD60 motion Metal run timed out before reaching the measurement interval; the next preflight found the console locked, and its CPU counterpart was not attempted. Logs and binary hash are under `target/video04/tagged/`. Successful strict Metal runs did not fall back. These results show lower measured player CPU and RSS, **not** improved frame delivery or presentation cadence. The existing motion driver is still constrained by UI passes. Audio, resource stress, and platform rollout remain open.

### Wall-clock motion schedule

The current harness requests a repaint at each 50 ms wall-clock slot after the measurement boundary. It sends only the latest due command if the event loop falls behind; `motion_commands` and `motion_slots` expose the difference. The OS still applies window changes on the UI thread. Timeout reports now distinguish window visibility, the last sampled playback state/position, and whether the interval began.

One UHD60 Metal run issued all 160 commands and delivered 43.2 updates/s at 28.1% player CPU with no fallback. Two CPU attempts timed out before measurement; another completed all 160 commands at 48.8 updates/s and 110.1% player CPU. The successful runs had different window origins and were not a matched pair; do not use them to rank cadence. Repeat on the same display before signoff. Logs: `target/video04/tagged/2160p-motion-wall-slots-*.log`.

### Shared-importer lifecycle check

```sh
cargo build --offline --release -p file-player --no-default-features \
  --features metal-import,screen-e2e --bin file-player-e2e
./target/release/file-player-e2e target/video04/tagged/1080p60-bt709.mp4 --metal-lifecycle
```

This opens a muted test window without screen capture. On the M1 Max, four paused players filled the shared importer’s four-lease cap. A fifth produced a CPU picture without replacing its AVPlayer output. Clearing the players drained the tracked leases to zero through normal GPU completion. A fresh player imported successfully, then the test minimized the real AppKit window and restored it via a native run-loop callback. The test observed the minimize notification and found the player stopped before running the visibility guard on restore. It waited for zero tracked leases, explicitly replayed, confirmed a new import, and drained to zero again on clear. The lifecycle test also withholds retirement completion for at least 500 ms after clearing players with four live leases. A new player must deliver CPU pictures without replacing its output or freeing any of those leases. Re-enabling completion must drain the leases before the reload test proceeds. This injects delayed completion observation, not an actual stalled GPU or lost device. The check reports lease counts, not overall decoder-pool memory, and does not verify audible silence. Withheld-completion log: `target/video04/metal-lifecycle-withheld.log`. Log: `target/video04/metal-lifecycle-restore.log`.

### Reported device loss

The experimental file-player importer observes its own wgpu device's loss callback, requests a UI pass, and refuses further imports after loss is reported. Native playback treats that as a terminal error, including while paused; CPU textures cannot recover a lost renderer. Retirement does not register new fences on a device known lost, and unconfirmed mappings are retained at shutdown rather than returned to AVFoundation. This does not recreate the device or recover the eframe window.

The isolated Metal device test received the real wgpu `Destroyed` callback after explicitly destroying its test-owned device. Separately, the muted AVPlayer smoke test injected a renderer error during pause and verified one-shot failure and session/picture teardown. Neither test forces unexpected device loss in a live eframe window or proves presentation recovery.

### Matched-display UHD60 rerun

Benchmark windows now start at desktop point (64, 64) instead of following the active display. The M1 Max rerun used the same binary and BT.709 UHD60 file, two trials per path and case, alternating path order. All successful trials reported 2× scaling; all motion trials that passed issued 160/160 commands over identical bounds. One CPU motion attempt stopped after measurement began and was retried successfully. Logs and binary SHA-256: `target/video04/tagged/same-display/`.

| Window | CPU / Metal updates/s | CPU / Metal player CPU | CPU / Metal peak RSS (MiB) |
|---|---|---|---|
| Still | 58.1–58.6 / 56.5–58.6 | 99.0–100.1% / 15.6–16.5% | 880–905 / 120–121 |
| Moving | 53.6–55.8 / 40.1–54.6 | 101.9–103.0% / 27.1–31.8% | 881–907 / 122–123 |

All passing runs kept real-time media speed; strict Metal never fell back. The resource savings repeated, but Metal was no faster at delivering textures, and motion cadence was worse in one Metal trial despite matching window commands. This is not compositor cadence or audible A/V signoff.

### Window-capture cadence probe

The opt-in Swift helper accepts `--cadence WORK_DIR FILE_PLAYER_E2E TAGGED_CLIP`. Build the helper from `tests/video03/*.swift` and use the `metal-import,screen-e2e` binary from the lifecycle check. It captures only the identified test window, at a requested maximum of 60 samples/s, without audio or persisted images. It reports complete samples, decoded frame ordinals, repeats, and gaps in the observed ordinals. Use the [tagged all-intra fixture](../tests/video03/cadence-fixture.md), not ordinary footage.

The first UHD60 still-window run recorded all four eight-second samples (`target/video04/cadence.iUU0V3/uhd60.log`): CPU delivered 48.0 and 52.9 capture samples/s; Metal delivered 50.4 and 53.8. The clip opening includes nearly static periods, so the 18–20 detected changes/s are not playback FPS. Capture sampling can itself miss frames; neither metric establishes compositor drop counts or a Metal cadence advantage. That historical run used a generic pixel-change heuristic, which has since been replaced.

With the UHD60 ordinal fixture, all four live still-window trials passed with zero unreadable samples and no backward IDs. CPU observed 39.3 and 44.5 unique IDs/s; Metal observed 38.7 and 43.1, with actual IOSurface imports. The source ordinal advanced at real time in all four trials. Missed IDs cannot be attributed to the player rather than capture sampling. This does not show a Metal cadence advantage or establish actual display FPS. Logs: `target/video04/markers.S8RweQ/uhd60.log`.

### Default-path and motion-capture checks

An earlier default-on trial of the regular `file-player` native wgpu release build imported the tagged 1080p60 clip without a texture override (420 imports and zero fallbacks in the measured interval). The explicit CPU override passed on retry (449 CPU updates and zero imports); its first attempt timed out after the window became hidden. Ordinary, non-benchmark playback of untagged BBB logged the expected CPU-only output retry and stayed running; the earlier pixel suite separately verified CPU pictures for that clip. Logs: `target/video04/default-smoke/`.

The Swift helper's `--cadence-motion WORK_DIR FILE_PLAYER_E2E TAGGED_CLIP` mode scripts a move/resize cycle during the numbered-clip capture. All four muted UHD60 trials completed at real-time media speed. CPU observed 37.5 and 47.7 unique IDs/s; Metal observed 38.3 and 43.9. Capture gaps at p95 were 36.1–46.9 ms on CPU and 41.0–48.7 ms on Metal. These samples overlap and do not show a consistent cadence advantage; capture sampling cannot establish display drops. Log: `target/video04/motion-markers.xctuTm/uhd60.log`.

Manual listening check after checkpoint `0a4dd8c`: the user confirmed good A/V sync through both the MacBook speakers and Bluetooth audio. No offset was measured. Sync specifically after pause/resume and seek, and silence after stop or minimize, were not explicitly confirmed. No audio was captured in the cadence trials.

## Historical validation and measurements (before the VIDEO-04 allowlist)


Apple M1 Max, arm64 macOS 26.7.1 (25G241), SDK 27.2, unmodified local 3840×2160 H.264 60 fps Big Buck Bunny. Eight successful runs in `CPU, Metal, CPU, Metal` order per case; actual path matched the request in every run. Both modes used the same binary (SHA-256 `0fa9aef76d4e75ae8a0237f0fd95dffd80a3d3c665d00881519446d61f329012`), 2× display scaling, native wgpu Metal, vsync on. Static client was 640×480 pt; motion remained >=640×480 pt and reached 959×719, 959×720, 959×719, and 960×720 pt respectively. Motion moved up to 119–120 pt horizontally and 70 pt vertically. Startup delays varied and are excluded from the media interval.

| Case / rep | Path | CPU updates / imports | UI passes | Media start → end (s) | Wall s / media:wall | Updates/s | Gap p50 / p95 / max (ms) | Gaps >33.33 ms | Interval CPU | Peak RSS MiB (bytes) | Move/size pairs |
|---|---|---:|---:|---|---|---:|---|---:|---:|---|---:|
| static 1 | cpu | 323 / 0 | 328 | 3.016164 → 11.027336 | 8.011174 / 1.000000 | 40.319 | 20.557 / 48.141 / 54.593 | 73 | 69.28% | 888.1 (931233792) | 0 |
| static 1 | metal | 0 / 414 | 430 | 3.012456 → 11.000828 | 7.988373 / 1.000000 | 51.825 | 18.349 / 30.864 / 47.559 | 13 | 11.78% | 128.3 (134512640) | 0 |
| static 2 | cpu | 404 / 0 | 412 | 3.011429 → 11.016600 | 8.005179 / 0.999999 | 50.467 | 19.222 / 29.843 / 38.586 | 9 | 80.63% | 887.0 (930103296) | 0 |
| static 2 | metal | 0 / 406 | 431 | 3.009864 → 11.006573 | 7.996708 / 1.000000 | 50.771 | 18.791 / 31.352 / 42.961 | 12 | 11.79% | 128.6 (134856704) | 0 |
| motion 1 | cpu | 375 / 0 | 390 | 3.008552 → 11.016331 | 8.007777 / 1.000000 | 46.829 | 20.425 / 31.899 / 51.548 | 11 | 84.15% | 889.6 (932855808) | 133 |
| motion 1 | metal | 0 / 399 | 410 | 3.001201 → 11.010942 | 8.009741 / 1.000000 | 49.814 | 19.535 / 30.885 / 40.342 | 15 | 20.15% | 130.1 (136429568) | 137 |
| motion 2 | cpu | 349 / 0 | 358 | 3.021554 → 11.015806 | 7.994251 / 1.000000 | 43.656 | 21.070 / 41.991 / 58.806 | 43 | 74.71% | 887.5 (930578432) | 130 |
| motion 2 | metal | 0 / 391 | 409 | 3.016559 → 11.008886 | 7.992327 / 1.000000 | 48.922 | 19.703 / 30.851 / 52.778 | 13 | 21.34% | 129.3 (135610368) | 133 |

All runs: 0 explicit blanks, 0 frame fallback, 0 no-importer fallback. On all four Metal runs, diagnostics logged exact-device IOSurface-backed `BGRA8Unorm_sRGB` at 3840×2160 (stride 15,360), high-water 3/4 application leases, `fallback_reasons={}`, and no unconfirmed exit-drain warning. `metal_live=3` was sampled at report time **before** stop/retirement, not after shutdown. Original logs are in ignored `target/native-metal-evidence/final/` on this checkout.

The measured benefit was lower *player process* CPU and RSS. Motion runs also had more updates with import; the two static repetitions differ markedly on CPU, and the second static rep is near parity on update rate (with a slightly worse Metal p95). Do not infer a compositor FPS or latency improvement, 60 fps sustain, system-wide CPU or memory savings, or a decoder bottleneck from these runs.

### Checks and remaining gaps

- `./tests/video03/run.sh --preflight` passed using existing Zed permission, with no capture at preflight. `./tests/video03/run.sh --metal` passed all six live window-only cases: CPU, actual Metal and forced dimension rejection/CPU fallback × landscape and portrait. The oracle checked channels/orientation/aspect, phase advance, paused hold, backward paused seek, partial clipping and clipped stop. The driver checked actual import/fallback counts for presented pictures and waited for zero explicit live leases at clipped stop. Only the unique test PID/title/window was captured.
- `cargo test --offline -p egui-video --no-default-features --features avfoundation,from_bytes` passed (10 unit tests and the real H.264/AAC `native_smoke` with two-color and portrait inputs; fixture commands in the [AVFoundation playback guide](native-macos.md)). `bash -n tests/video03/run.sh` and `git diff --check` passed.
- `cargo test --offline -p file-player --no-default-features --features metal-import --test window_visibility` passed (AppKit notification; not a real Metal minimize/restore). `cargo check --offline -p file-player --no-default-features --features avfoundation,glow` and `avfoundation,wgpu` passed. The experiment's arm64 Cargo graph contains the audited single wgpu/Metal stack and no FFmpeg or SDL2. An Intel cross-check with `RUSTC="$(rustup which --toolchain stable rustc)" rustup run stable cargo check --offline -p file-player --no-default-features --features metal-import --target x86_64-apple-darwin` passed with unused-helper warnings; the experiment is compiled out there (not Intel playback).
- rust-analyzer 1.99.1 via LSP with `file-player/metal-import`, `file-player/screen-e2e`, and `egui-video/from_bytes`, defaults disabled: 22/22 files published, quiescent, all-target flycheck completed, no errors or warnings reported for those files. Cargo reports a pre-existing future-incompatibility warning for the transitive `block` 0.1.6 dependency.
- The original benchmark did not exercise older macOS/GPU combinations, unusual alpha/HDR/video tracks, or audio quality. Later lifecycle tests (above) cover real minimize/restore and saturation, but actual GPU stalls and unexpected loss in a live window remain unverified. Padded CPU stride has a unit test, but external padded-surface import is not separately verified. Renderer API changes require re-auditing both init and retirement.
