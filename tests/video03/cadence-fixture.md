# VIDEO-04 synthetic cadence fixture

From the `egui-video` root, with Python 3 and FFmpeg/ffprobe with `libx264` on `PATH` (no Python packages needed):

```sh
python3 tests/video03/cadence-fixture.py generate                # 3840×2160
python3 tests/video03/cadence-fixture.py validate                 # recheck the existing file
python3 tests/video03/cadence-fixture.py generate --size 1080p    # optional 1920×1080
python3 tests/video03/cadence-fixture.py validate --size 1080p
```

Output: `target/video04/cadence-fixture/cadence-2160p60.mp4` and `cadence-1080p60.mp4` in the same Git-ignored directory. Generation validates before publishing and refuses to overwrite. The pixels and timing are deterministic; encoded bytes may vary across encoder builds. Tested with the installed Python 3.12.14 and FFmpeg/ffprobe 9.0.1 (Homebrew `ffmpeg` 9.0.1_1).

Both clips are silent single-track `avc1` MP4s, 840 frames / 14 seconds, exactly 60/1 fps. They use 8-bit H.264 4:2:0 with GOP 1 and no B-frames, square pixels, full raster, and limited-range SDR BT.709. Validation checks the MP4 sample entry (`colr/nclx` 1/1/1 with full-range flag clear), track geometry, SPS tags in demuxed raw H.264, and every decoded frame's metadata (`key_frame=1`, `pict_type=I`, PTS `i*1000` and duration 1000 ticks at a 1/60000 time base). It reads every decoded ordinal both at native size (Y plane) and after FFmpeg area downscaling to 320×180 and conversion to full-range BGRA (green channel). At both resolutions the IDs must be exactly `0…839` in order and all anchors and parity must pass. No window or capture is needed for this check.

## Marker contract for a Swift decoder

Normalize against the **displayed video rectangle**, not the window, title bar, or letterbox. Top-left is `(0,0)` and Y grows down. The layout is defined on a 320×180 design grid; all coordinates below are pixel-edge coordinates in that grid. For row `r = 0…2`, column `c = 0…7`, the normalized cell center is:

```text
u = (76 + 24*c) / 320
v = (48 + 22*r) / 180
```

Each cell spans 18/320 of the video width and 16/180 of its height, centered on `(u,v)`. Dark is `0`, light is `1`:

| Row | Cells, left to right |
| --- | --- |
| 0 | `1 1 0 1 0 0 1 0` (fixed orientation anchors) |
| 1 | `b0 b1 b2 b3 b4 b5 b6 b7` (LSB first) |
| 2 | `b8 b9 p 0 0 1 0 1` (`p` is XOR of `b0…b9`, making even parity; the suffix is fixed) |

Source Y code values are 32 / 224 for dark / light, with a Y=96 background and Cb=Cr=128. For a full-range 8-bit BGRA capture, read **green**. Use the median of five samples (center and offsets `±3/320` horizontally and `±3/180` vertically, one axis at a time). For each point, take `floor(rect.minX + u*rect.width)`, `floor(rect.minY + v*rect.height)` in capture pixels, using the offset coordinates where applicable and honoring row stride. Treat `≤64` as dark and `≥192` as light; reject the gap rather than guessing a bit. The validator uses the same cutoffs for the native Y pass. Reject bad fixed anchors (including a flipped layout), parity failure, samples outside the visible capture, and ordinals above 839. The decimal seven-segment number below the grid is a human aid, not part of the machine code.

Compare successive decoded ordinals within one uninterrupted playback segment. A repeat is the same source frame observed again; a forward jump means intervening IDs weren't observed, not necessarily that the player or compositor dropped them. ScreenCaptureKit sampling can itself miss frames. The Swift cadence probe locates the displayed gray video raster and decodes these IDs from live ScreenCaptureKit frames. The standalone FFmpeg validation still tests only the encoded fixture, not the capture or import path. This unusual all-intra clip is a cadence oracle, **not** a representative Big Buck Bunny throughput workload.
