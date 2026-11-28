//! FFmpeg player controls and egui painting.

#[cfg(feature = "glow-yuv")]
use super::nominal_frame_period;
use super::{FfmpegPlayer, PlayerState};
#[cfg(feature = "glow-yuv")]
use egui::Color32;
use egui::{vec2, Image, Rect, Response, Sense, Ui};

impl FfmpegPlayer {
    fn video_image(&self, size: egui::Vec2) -> Image<'static> {
        let source = egui::load::SizedTexture::new(
            self.texture_handle.id(),
            vec2(self.width as f32, self.height as f32),
        );
        #[cfg(feature = "glow-yuv")]
        let tint = if let Some(glow) = &self.glow {
            // Keep the poster for the first paint and for stopped/evicted entries, without
            // filling the video rect twice per frame during steady-state GPU playback.
            let tint = if glow.has_image() && self.player_state.cached_value != PlayerState::Stopped
            {
                Color32::TRANSPARENT
            } else {
                Color32::WHITE
            };
            tint
        } else {
            Color32::WHITE
        };
        let image = Image::from_texture(source)
            .max_size(size)
            .maintain_aspect_ratio(true)
            .sense(Sense::click());
        #[cfg(feature = "glow-yuv")]
        let image = image.tint(tint);
        image
    }

    fn draw_video(&self, ui: &Ui, response: &Response) {
        #[cfg(feature = "glow-yuv")]
        if let Some(glow) = &self.glow {
            let state = self.player_state.cached_value;
            if self.uses_gpu() && state != PlayerState::Stopped && ui.is_rect_visible(response.rect)
            {
                if state == PlayerState::Playing {
                    // Keep the owning viewport ticking even when a worker wakeup is
                    // coalesced. The worker still requests an immediate repaint on publish.
                    ui.ctx()
                        .request_repaint_after(nominal_frame_period(self.framerate));
                }
                glow.paint(
                    ui.painter(),
                    response.rect,
                    #[cfg(feature = "diagnostics")]
                    &self.benchmark,
                    #[cfg(feature = "diagnostics")]
                    &self.trace,
                );
            }
        }
        #[cfg(not(feature = "glow-yuv"))]
        let _ = (ui, response);
    }

    /// Draw the player's ui.
    pub fn ui(&mut self, ui: &mut Ui, size: [f32; 2]) -> egui::Response {
        self.process_state();
        let response = ui.add(self.video_image(size.into()));
        self.draw_video(ui, &response);
        self.render_ui(ui, &response);
        response
    }

    /// Draw the player's ui with a specific rect.
    pub fn ui_at(&mut self, ui: &mut Ui, rect: Rect) -> egui::Response {
        self.process_state();
        let response = ui.put(rect, self.video_image(rect.size()));
        self.draw_video(ui, &response);
        self.render_ui(ui, &response);
        response
    }

    fn toggle_playback(&mut self) {
        match self.player_state.get() {
            PlayerState::Stopped | PlayerState::EndOfFile => self.start(),
            PlayerState::Paused => self.unpause(),
            PlayerState::Playing => self.pause(),
            PlayerState::Seeking(_) => (),
        }
    }

    fn render_ui(&mut self, ui: &mut Ui, response: &Response) -> Option<Rect> {
        crate::overlay::render_ui(self, ui, response)
    }
}

impl crate::overlay::Controls for FfmpegPlayer {
    fn toggle_playback(&mut self) {
        FfmpegPlayer::toggle_playback(self);
    }
    fn is_seeking(&mut self) -> bool {
        matches!(self.player_state.get(), PlayerState::Seeking(_))
    }
    fn is_stopped(&mut self) -> bool {
        self.player_state.get() == PlayerState::Stopped
    }
    fn is_paused(&mut self) -> bool {
        self.player_state.get() == PlayerState::Paused
    }
    fn progress(&mut self) -> f32 {
        match self.player_state.get() {
            PlayerState::Seeking(fraction) => fraction,
            _ => self.duration_frac(),
        }
    }
    fn preview_seek(&mut self, fraction: f32) {
        if self.player_state.get() == PlayerState::Stopped {
            self.start();
        }
        if !matches!(self.player_state.get(), PlayerState::Seeking(_)) {
            self.preseek_player_state = Some(self.player_state.get_updated());
        }
        self.set_state(PlayerState::Seeking(fraction));
        self.last_seek_ms = Some((fraction as f64 * self.duration_ms as f64) as i64);
    }
    fn has_seek_preview(&self) -> bool {
        self.preseek_player_state.is_some()
    }
    fn finish_seek(&mut self) {
        FfmpegPlayer::finish_seek(self);
    }
    fn duration_text(&mut self) -> String {
        FfmpegPlayer::duration_text(self)
    }
    fn has_audio(&self) -> bool {
        self.audio_streamer.is_some()
    }
    fn volume_fraction(&mut self) -> f32 {
        self.audio_volume.get() / self.max_audio_volume
    }
    fn set_volume_fraction(&mut self, fraction: f32) {
        self.audio_volume.set(fraction * self.max_audio_volume);
    }
    fn toggle_mute(&mut self) {
        let fraction = if self.audio_volume.get() == 0.0 {
            0.5
        } else {
            0.0
        };
        self.audio_volume.set(fraction * self.max_audio_volume);
    }
}

#[cfg(all(test, feature = "from_bytes"))]
mod control_tests {
    use super::*;
    use crate::ffmpeg_next as ffmpeg;
    use egui::{pos2, Event, Modifiers, PointerButton, Pos2, RawInput};

    fn player(ctx: &egui::Context) -> FfmpegPlayer {
        ffmpeg::init().unwrap();
        let mut clip = b"YUV4MPEG2 W160 H120 F1:1 Ip A1:1 C420jpeg\n".to_vec();
        for _ in 0..4 {
            clip.extend(b"FRAME\n");
            clip.resize(clip.len() + 160 * 120 * 3 / 2, 128);
        }
        let mut player = FfmpegPlayer::new_from_bytes(ctx, &clip).unwrap();
        // The test drives UI events, not decode timing. Keep the first worker tick
        // well outside the input sequence so seek requests can be inspected directly.
        player.framerate = 0.1;
        player
    }

    fn frame(
        ctx: &egui::Context,
        player: &mut FfmpegPlayer,
        time: f64,
        events: Vec<Event>,
    ) -> Rect {
        let mut video = Rect::NOTHING;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320.0, 240.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                video = player.ui(ui, [160.0, 120.0]).rect;
            });
        });
        video
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    fn click(ctx: &egui::Context, player: &mut FfmpegPlayer, pos: Pos2, time: f64) {
        frame(ctx, player, time, vec![Event::PointerMoved(pos)]);
        frame(ctx, player, time + 0.01, vec![button(pos, true)]);
        frame(ctx, player, time + 0.02, vec![button(pos, false)]);
    }

    #[test]
    fn picture_click_toggles_playback_even_with_timeline_visible() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        let center = frame(&ctx, &mut player, 0.0, vec![]).center();

        click(&ctx, &mut player, center, 0.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Playing);
        click(&ctx, &mut player, center, 0.75);
        assert_eq!(player.player_state.get_updated(), PlayerState::Paused);
        click(&ctx, &mut player, center, 1.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Playing);
    }

    #[test]
    fn play_pause_icon_uses_its_own_hit_target() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        let video = frame(&ctx, &mut player, 0.0, vec![]);
        let icon = pos2(video.left() + 17.0, video.bottom() - 35.0);

        click(&ctx, &mut player, icon, 0.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Playing);
        click(&ctx, &mut player, icon, 0.75);
        assert_eq!(player.player_state.get_updated(), PlayerState::Paused);
    }

    #[test]
    fn dragging_the_picture_over_the_timeline_does_not_seek() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        let video = frame(&ctx, &mut player, 0.0, vec![]);
        let center = video.center();
        let timeline = pos2(center.x, video.bottom() - 19.0);

        frame(&ctx, &mut player, 0.25, vec![Event::PointerMoved(center)]);
        frame(&ctx, &mut player, 0.26, vec![button(center, true)]);
        frame(&ctx, &mut player, 0.27, vec![Event::PointerMoved(timeline)]);
        frame(&ctx, &mut player, 0.28, vec![button(timeline, false)]);
        assert_eq!(player.player_state.get_updated(), PlayerState::Stopped);
    }

    #[test]
    fn timeline_click_queues_seek_without_toggling_paused_playback() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        player.pause();
        let video = frame(&ctx, &mut player, 0.0, vec![]);
        let timeline = pos2(video.center().x, video.bottom() - 19.0);

        click(&ctx, &mut player, timeline, 0.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Seeking(0.5));
        assert_eq!(
            player.video_streamer.lock().seek_resume,
            Some((0.5, PlayerState::Paused))
        );
    }
}

// pub fn init() {
//     ffmpeg::init().unwrap();
// }
