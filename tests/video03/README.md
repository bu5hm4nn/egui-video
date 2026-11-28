# VIDEO-03: macOS window-capture E2E

From the `egui-video` repository root:

```sh
./tests/video03/run.sh              # AVFoundation, both renderers
./tests/video03/run.sh --ffmpeg     # FFmpeg, both renderers
./tests/video03/run.sh --all        # all four baseline backend/renderer builds
./tests/video03/run.sh --metal      # opt-in native wgpu CPU/import/forced-fallback
./tests/video03/run.sh --preflight  # check current access without capturing
./tests/video03/run.sh --self-test  # headless pixel-oracle and encoded-fixture checks
```

Requires native Apple Silicon **macOS 14.2+** (the suite uses ScreenCaptureKit's
single-window screenshot API and child-window exclusion), Xcode's `xcrun swiftc`
with Swift 5.9+ and a macOS 14.2+ SDK, and the arm64 Rust toolchain with the
workspace's Cargo dependencies already cached (the suite builds offline). This
is the harness's API floor, not a claim of validation on 14.2. The AVFoundation run needs no FFmpeg; `--ffmpeg` and `--all` need the FFmpeg backend's build dependencies. No Accessibility permission or `cargo test` integration is needed.

Run from an unlocked, logged-in **console GUI** session with existing **Screen
Recording** permission for the invoking process. Do not obscure, move, or
interact with the test window during the run. Without a suitable GUI session or
consent, the script reports **NOT RUN** and exits **77** (not a pass). It checks
with `CGPreflightScreenCaptureAccess` before listing/capturing windows and does
not request consent or change any settings. Exit **0** for a full run means
all selected scenarios passed (four per backend).

## What is exercised

The harness builds the separate `file-player-e2e` binary from the `file-player`
package with `--no-default-features`, selecting `avfoundation` or `ffmpeg-linked` and
`glow` or `wgpu` at build time, plus the private `screen-e2e` feature. The helper
controls the real player widget inside a fixed clipping region. Only the test
commands can move the video; pointer, keyboard and scroll-wheel input are not tested. The FFmpeg capture path uses CPU
conversion and does not open an audio device.

AVFoundation generates silent local SDR H.264 MP4s with asymmetric color
quadrants and a center marker that changes from magenta to cyan at 3 s. Both
use the same landscape raster. Portrait uses a clockwise track transform for
AVFoundation and a pre-rotated raster for FFmpeg (which does not apply the
transform). On each renderer, captured window pixels must show:

- 16:9 landscape and 9:16 portrait within 4%, with the expected four colors in
  the expected order (clockwise portrait, not just a tall rectangle).
- Magenta then cyan without a seek, cyan after pause, then magenta after a
  backwards seek while paused. Repeated captures over at least 1.4 s must
  retain magenta, although the seek lands less than 0.4 s before the color change.
- After a scripted 140-point shift, the video is still visible, translated and
  cropped at the top rather than rescaled or spilled above the clipping region.
  Retained samples must agree with the corresponding unshifted samples.

After resuming playback, a scripted move fully outside the clipping region must produce `Stopped`.
The native variant must also release its media position and display aspect. This is an
independent playback signal, not an inference from missing pixels; it does not
measure GPU texture frees. Real minimize/restore, audible audio/A/V sync, and
paused upload deduplication are not asserted by this suite. Use the manual
checks in [native macOS playback](../../docs/native-macos.md) for audible sync and
minimize/restore.

`--metal` uses one native wgpu E2E executable for baseline CPU, actual Metal,
forced dimension rejection (same-frame CPU conversion), suppressed experimental
startup pulls (CPU-only output replacement), and injected incompatibility after
capturing an actual imported picture (midstream output replacement). The driver
checks path counters and a single output retry, and waits for Metal leases to
retire on transition and clipped stop. The midstream case checks that the clock
continues from nonzero media time with play/mute state intact. The generated
clips also compare a grid of paused-seek RGB samples against CPU (maximum delta
8/255 per sampled channel). See the [import audit](../../docs/native-metal-experiment.md).

## Optional real-media fixtures

```sh
./tests/video03/download-media.sh                 # all four originals, about 1.5 GB
./tests/video03/download-media.sh 1080p60 sync    # or choose a subset
VIDEO03_REAL_MEDIA=1 ./tests/video03/run.sh --all
```

The downloader needs `curl`, `unzip`, and `ffprobe`. It stages the [Blender Big Buck Bunny 2D originals](https://download.blender.org/demo/movies/BBB/) (1080p30, 1080p60, and UHD60) and [PhotoJoseph’s 59.94 fps sync clip](https://photojoseph.com/SyncTest-5994-HD) in Git-ignored `tests/video03/media/`. It does not transcode. The sync clip is HEVC in MOV, not the H.264 MP4 baseline. Keep the media local rather than redistributing it with the repo.

With `VIDEO03_REAL_MEDIA=1`, the runner adds a visual smoke check for each staged file on the selected backends and renderers. It checks that captured pixels change during playback, **not** sustained frame rate, dropped frames, or audible A/V sync. For `--metal`, the local untagged BBB originals must use CPU-only replacement, and the explicitly BT.709 HEVC sync clip uses a nonblank paused-seek CPU/Metal RGB comparison instead of the motion assertion. The default suite still uses only generated fixtures and never downloads media.

## Capture and cleanup

Window metadata is used to identify the spawned PID, a unique per-launch title,
and its window ID. Only that single window is captured (no desktop, cursor,
child windows or audio); the match is rechecked before each screenshot. Capture
and playback polling have deadlines. Captures stay in memory even on failure;
failures print text diagnostics, not images, and there are no uploads. A
mode-0700 temporary directory holds the synthetic fixtures, helper/player
copies, and driver messages. It is removed on normal completion, errors or a
handled interruption. Shutdown targets only the exact player process this run
spawned. Cargo build outputs remain under the workspace's `target/`.

## Validation to date

On Apple Silicon macOS, `run.sh --all` passed all eight live window-capture
scenarios: AVFoundation and FFmpeg × Glow and wgpu × landscape and portrait.
The run used Zed's existing Screen Recording permission. It verifies visible
playback, not audible A/V sync or real minimize/restore.
