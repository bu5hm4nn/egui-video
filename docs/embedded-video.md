# Embedding video in eframe

Enable `egui-video` through a single application feature. For local integration against this checkout (adjust the relative path if needed):

```toml
[features]
egui-video = ["dep:egui-video"]

[dependencies]
egui-video = { path = "../egui-video", optional = true, default-features = false, features = ["auto"] }
```

Keep the host's existing eframe dependency on the same source and revision as `egui-video` (`mikedilger/egui`, `20d9aaf91f3f792c53ce252fd8bc8cc4bdc51f78`). The host must enable its usual renderer and platform features. On Apple Silicon, the integration also compiles eframe's wgpu support so it can inspect the existing renderer. This pinned eframe defaults to wgpu when both renderers are compiled. If your app intends to use Glow, set `NativeOptions.renderer` explicitly rather than relying on the default. `VideoContext` itself never changes the renderer or installs a device-loss callback.

```rust
use eframe::egui;
use egui_video::{EmbeddedPlayer, VideoContext, VideoError, VideoPlayer};

struct App {
    // Drop players before the context at shutdown.
    player: Option<EmbeddedPlayer>,
    video: VideoContext,
    error: Option<String>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Result<Self, VideoError> {
        Ok(Self { player: None, video: VideoContext::new(cc)?, error: None })
    }

    // Call on the UI thread after downloading bytes. Loading does not autoplay.
    fn accept_video(&mut self, bytes: &[u8]) -> Result<(), VideoError> {
        self.player = Some(self.video.from_bytes(bytes)?);
        Ok(())
    }

    fn left_feed(&mut self) {
        if let Some(player) = &mut self.player {
            player.stop();
        }
        // Drop it instead if you no longer want to cache the media.
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.video.begin_frame();
        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(player) = &mut self.player {
                let [w, h] = player.dimensions().unwrap_or([16, 9]);
                let width = ui.available_width().max(1.0);
                player.ui(ui, [width, width * h as f32 / w as f32]);
                if let Some(error) = player.take_error() {
                    self.error = Some(error.to_string());
                }
            }
            if let Some(error) = &self.error {
                ui.label(error);
            }
        });
    }
}
```

Create one `VideoContext` per eframe app/renderer in the app creator (`Box::new(|cc| Ok(Box::new(App::new(cc)?)))`) and reuse it for all feed players. `begin_frame` must run at the start of the next update, not at the end of the current update: eframe hasn't submitted the current shapes at that point. Call it even when the feed is hidden or there are no players. Stop an invisible player, and drop it to delete its private media copy. No separate shutdown hook is needed; drop the players before the context. The host remains responsible for handling loss of its renderer.

### Streaming a remote MP4

On Apple Silicon macOS, `video.supports_http_streaming()` is true and
`video.from_url("https://example.org/clip.mp4")` prepares a player without contacting
the server. The Play button (or `player.play()`) starts the request. AVPlayer reads
and buffers the media directly; the library doesn't create a downloaded file. For
reliable progressive playback and seeking, serve a fast-start MP4 (`moov` before
`mdat`) from an origin that supports HTTP byte ranges. Live streams aren't covered.

The host still owns consent and network policy. In Gossip, keep the media visibility
and privacy checks, don't stream when offline or when Fetch Media is disabled, and
stop active URL players when either setting changes. Keep the download-and-verify
path for videos with a declared hash and for backends without URL playback. A stream
error is reported through `take_error()`; the host can show the original link.

To exercise first-frame decode, seeking, and clipped stop with a range-capable test
origin on this Mac:

```sh
EGUI_VIDEO_NATIVE_SMOKE_HTTP_URL=http://127.0.0.1:8080/clip.mp4 \
  cargo test -p egui-video --features auto --test native_smoke
```

### Backend selection

`auto` selects AVFoundation with the existing wgpu/Metal renderer on Apple Silicon macOS. Glow, unsupported frame mappings, and unavailable native import use AVFoundation with CPU textures. AVFoundation reports dimensions after the first accepted picture; the overlay can start playback before then. On Intel macOS, Linux, and Windows, `auto` selects build-time-linked FFmpeg and shared SDL2 audio. The app does not need Cargo dependencies on either, but these targets still need the native FFmpeg build prerequisites. Other targets are not automatically supported. Explicit `avfoundation` and `ffmpeg-linked` features remain available for backend-specific callers.
