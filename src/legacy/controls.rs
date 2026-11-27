//! Legacy player controls and egui painting.

#[cfg(feature = "gpu-glow")]
use super::nominal_frame_period;
use super::{Player, PlayerState};
use egui::{vec2, Align2, Color32, FontId, Image, Rect, Response, Rounding, Sense, Ui};

impl Player {
    fn video_image(&self, size: egui::Vec2) -> Image<'static> {
        let source = egui::load::SizedTexture::new(
            self.texture_handle.id(),
            vec2(self.width as f32, self.height as f32),
        );
        #[cfg(feature = "gpu-glow")]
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
        #[cfg(feature = "gpu-glow")]
        let image = image.tint(tint);
        image
    }

    fn draw_video(&self, ui: &Ui, response: &Response) {
        #[cfg(feature = "gpu-glow")]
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
        #[cfg(not(feature = "gpu-glow"))]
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

    fn render_ui(&mut self, ui: &mut Ui, playback_response: &Response) -> Option<Rect> {
        use egui::PointerButton::Primary;

        if playback_response.clicked() {
            self.toggle_playback();
        }
        let hovered = ui.rect_contains_pointer(playback_response.rect);
        let currently_seeking = matches!(self.player_state.get(), PlayerState::Seeking(_));
        let is_stopped = matches!(self.player_state.get(), PlayerState::Stopped);
        let is_paused = matches!(self.player_state.get(), PlayerState::Paused);
        let seekbar_anim_frac = ui.ctx().animate_bool_with_time(
            playback_response.id.with("seekbar_anim"),
            hovered || currently_seeking || is_paused || is_stopped,
            0.2,
        );

        let seekbar_width_offset = 20.;
        let fullseekbar_width = playback_response.rect.width() - seekbar_width_offset;
        if seekbar_anim_frac > 0. && fullseekbar_width > 0. {
            let seekbar_width = if let PlayerState::Seeking(h) = self.player_state.get() {
                fullseekbar_width * h
            } else {
                fullseekbar_width * self.duration_frac()
            };
            let seekbar_offset = 20.;
            let seekbar_pos = playback_response.rect.left_bottom()
                + vec2(seekbar_width_offset / 2., -seekbar_offset);
            let seekbar_height = 3.;
            let mut fullseekbar_rect =
                Rect::from_min_size(seekbar_pos, vec2(fullseekbar_width, seekbar_height));

            let mut seekbar_rect =
                Rect::from_min_size(seekbar_pos, vec2(seekbar_width, seekbar_height));
            let seekbar_interact_rect = fullseekbar_rect
                .expand(10.)
                .intersect(playback_response.rect);
            let seekbar_response = ui.interact(
                seekbar_interact_rect,
                playback_response.id.with("seekbar"),
                Sense::click_and_drag(),
            );
            let seekbar_hover_anim_frac = ui.ctx().animate_bool_with_time(
                playback_response.id.with("seekbar_hover_anim"),
                seekbar_response.hovered() || currently_seeking,
                0.2,
            );

            if seekbar_hover_anim_frac > 0. {
                let new_top = fullseekbar_rect.top() - (3. * seekbar_hover_anim_frac);
                fullseekbar_rect.set_top(new_top);
                seekbar_rect.set_top(new_top);
            }

            let primary_down = ui.input(|i| i.pointer.primary_down());
            let seek_released =
                seekbar_response.clicked_by(Primary) || seekbar_response.drag_stopped_by(Primary);
            let seek_held = primary_down && seekbar_response.is_pointer_button_down_on();
            if seek_held || seek_released {
                if let Some(pos) = seekbar_response.interact_pointer_pos() {
                    let seek_frac =
                        ((pos.x - fullseekbar_rect.left()) / fullseekbar_width).clamp(0., 1.);
                    if is_stopped {
                        self.start();
                    }
                    if !currently_seeking {
                        self.preseek_player_state = Some(self.player_state.get_updated());
                    }
                    self.set_state(PlayerState::Seeking(seek_frac));
                    self.last_seek_ms = Some((seek_frac as f64 * self.duration_ms as f64) as i64);
                    seekbar_rect.set_right(fullseekbar_rect.left() + seek_frac * fullseekbar_width);
                }
            }
            if !primary_down
                && (seek_released || currently_seeking && self.preseek_player_state.is_some())
            {
                self.finish_seek();
            }
            let text_color = Color32::WHITE.linear_multiply(seekbar_anim_frac);

            let pause_icon = if is_paused || is_stopped {
                "▶"
            } else if currently_seeking {
                "↔"
            } else {
                "⏸"
            };
            let audio_volume_frac = self.audio_volume.get() / self.max_audio_volume;
            let sound_icon = if audio_volume_frac > 0.7 {
                "🔊"
            } else if audio_volume_frac > 0.4 {
                "🔉"
            } else if audio_volume_frac > 0. {
                "🔈"
            } else {
                "🔇"
            };
            let mut icon_font_id = FontId::default();
            icon_font_id.size = 16.;

            let text_y_offset = -7.;
            let sound_icon_offset = vec2(-5., text_y_offset);
            let sound_icon_pos = fullseekbar_rect.right_top() + sound_icon_offset;

            let pause_icon_offset = vec2(3., text_y_offset);
            let pause_icon_pos = fullseekbar_rect.left_top() + pause_icon_offset;

            let duration_text_offset = vec2(25., text_y_offset);
            let duration_text_pos = fullseekbar_rect.left_top() + duration_text_offset;
            let mut duration_text_font_id = FontId::default();
            duration_text_font_id.size = 14.;

            let mut shadow = ui.style().visuals.popup_shadow;
            shadow.color = shadow.color.linear_multiply(seekbar_anim_frac);

            let mut shadow_rect = playback_response.rect;
            shadow_rect.set_top(shadow_rect.bottom() - seekbar_offset - 10.);
            let shadow_mesh = shadow.as_shape(shadow_rect, Rounding::ZERO);

            let fullseekbar_color = Color32::GRAY.linear_multiply(seekbar_anim_frac);
            let seekbar_color = Color32::WHITE.linear_multiply(seekbar_anim_frac);

            ui.painter().add(shadow_mesh);

            ui.painter().rect_filled(
                fullseekbar_rect,
                Rounding::ZERO,
                fullseekbar_color.linear_multiply(0.5),
            );
            ui.painter()
                .rect_filled(seekbar_rect, Rounding::ZERO, seekbar_color);
            let pause_rect = ui.painter().text(
                pause_icon_pos,
                Align2::LEFT_BOTTOM,
                pause_icon,
                icon_font_id.clone(),
                text_color,
            );
            if !currently_seeking
                && ui
                    .interact(
                        pause_rect.expand(2.).intersect(playback_response.rect),
                        playback_response.id.with("play_pause"),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
            {
                self.toggle_playback();
            }

            ui.painter().text(
                duration_text_pos,
                Align2::LEFT_BOTTOM,
                self.duration_text(),
                duration_text_font_id,
                text_color,
            );

            if seekbar_hover_anim_frac > 0. {
                ui.painter().circle_filled(
                    seekbar_rect.right_center(),
                    7. * seekbar_hover_anim_frac,
                    seekbar_color,
                );
            }

            if self.audio_streamer.is_some() {
                let sound_icon_rect = ui.painter().text(
                    sound_icon_pos,
                    Align2::RIGHT_BOTTOM,
                    sound_icon,
                    icon_font_id.clone(),
                    text_color,
                );

                if ui
                    .interact(
                        sound_icon_rect,
                        playback_response.id.with("sound_icon_sense"),
                        Sense::click(),
                    )
                    .clicked()
                {
                    if self.audio_volume.get() != 0. {
                        self.audio_volume.set(0.)
                    } else {
                        self.audio_volume.set(self.max_audio_volume / 2.)
                    }
                }

                let sound_slider_outer_height = 75.;
                let sound_slider_margin = 5.;
                let sound_slider_opacity = 100;
                let mut sound_slider_rect = sound_icon_rect;
                sound_slider_rect.set_bottom(sound_icon_rect.top() - sound_slider_margin);
                sound_slider_rect.set_top(sound_slider_rect.top() - sound_slider_outer_height);

                let sound_slider_interact_rect = sound_slider_rect.expand(sound_slider_margin);
                let sound_hovered = ui.rect_contains_pointer(sound_icon_rect);
                let sound_slider_hovered = ui.rect_contains_pointer(sound_slider_interact_rect);
                let sound_anim_id = playback_response.id.with("sound_anim");
                let sound_slider_id = playback_response.id.with("sound_slider_sense");
                let mut sound_anim_frac: f32 = ui
                    .ctx()
                    .memory_mut(|m| *m.data.get_temp_mut_or_default(sound_anim_id));
                sound_anim_frac = ui.ctx().animate_bool_with_time(
                    sound_anim_id,
                    sound_hovered
                        || (sound_slider_hovered && sound_anim_frac > 0.)
                        || ui.ctx().is_being_dragged(sound_slider_id),
                    0.2,
                );
                ui.ctx()
                    .memory_mut(|m| m.data.insert_temp(sound_anim_id, sound_anim_frac));
                let sound_slider_bg_color = Color32::from_black_alpha(sound_slider_opacity)
                    .linear_multiply(sound_anim_frac);
                let sound_bar_color = Color32::from_white_alpha(sound_slider_opacity)
                    .linear_multiply(sound_anim_frac);
                let mut sound_bar_rect = sound_slider_rect;
                sound_bar_rect.set_top(
                    sound_bar_rect.bottom()
                        - (self.audio_volume.get() / self.max_audio_volume)
                            * sound_bar_rect.height(),
                );

                ui.painter().rect_filled(
                    sound_slider_rect,
                    Rounding::same(5),
                    sound_slider_bg_color,
                );

                ui.painter()
                    .rect_filled(sound_bar_rect, Rounding::same(5), sound_bar_color);
                if sound_anim_frac > 0. {
                    let slider = ui.interact(
                        sound_slider_rect.intersect(playback_response.rect),
                        sound_slider_id,
                        Sense::click_and_drag(),
                    );
                    if slider.clicked_by(Primary) || slider.dragged_by(Primary) {
                        if let Some(pos) = slider.interact_pointer_pos() {
                            let sound_frac = 1.
                                - ((pos.y - sound_slider_rect.top()) / sound_slider_rect.height())
                                    .clamp(0., 1.);
                            self.audio_volume.set(sound_frac * self.max_audio_volume);
                        }
                    }
                }
            }

            Some(seekbar_interact_rect)
        } else {
            None
        }
    }
}

#[cfg(all(test, feature = "from_bytes"))]
mod control_tests {
    use super::*;
    use crate::legacy::ffmpeg;
    use egui::{pos2, Event, Modifiers, PointerButton, Pos2, RawInput};

    fn player(ctx: &egui::Context) -> Player {
        ffmpeg::init().unwrap();
        let mut clip = b"YUV4MPEG2 W160 H120 F1:1 Ip A1:1 C420jpeg\n".to_vec();
        for _ in 0..4 {
            clip.extend(b"FRAME\n");
            clip.resize(clip.len() + 160 * 120 * 3 / 2, 128);
        }
        let mut player = Player::new_from_bytes(ctx, &clip).unwrap();
        // The test drives UI events, not decode timing. Keep the first worker tick
        // well outside the input sequence so seek requests can be inspected directly.
        player.framerate = 0.1;
        player
    }

    fn frame(ctx: &egui::Context, player: &mut Player, time: f64, events: Vec<Event>) -> Rect {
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

    fn click(ctx: &egui::Context, player: &mut Player, pos: Pos2, time: f64) {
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
