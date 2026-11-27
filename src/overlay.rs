//! Shared playback overlay, independent of decoding and texture presentation.
use egui::{vec2, Align2, Color32, CornerRadius, FontId, Rect, Response, Sense, Ui};

pub(crate) trait Controls {
    fn toggle_playback(&mut self);
    fn is_seeking(&mut self) -> bool;
    fn is_stopped(&mut self) -> bool;
    fn is_paused(&mut self) -> bool;
    fn progress(&mut self) -> f32;
    fn preview_seek(&mut self, fraction: f32);
    fn has_seek_preview(&self) -> bool;
    fn finish_seek(&mut self);
    fn duration_text(&mut self) -> String;
    fn has_audio(&self) -> bool;
    fn volume_fraction(&mut self) -> f32;
    fn set_volume_fraction(&mut self, fraction: f32);
    fn toggle_mute(&mut self);
}

pub(crate) fn render_ui(
    player: &mut impl Controls,
    ui: &mut Ui,
    playback_response: &Response,
) -> Option<Rect> {
    use egui::PointerButton::Primary;

    if !ui.is_rect_visible(playback_response.rect) {
        return None;
    }
    if playback_response.clicked() {
        player.toggle_playback();
    }
    let hovered = ui.rect_contains_pointer(playback_response.rect);
    let currently_seeking = player.is_seeking();
    let is_stopped = player.is_stopped();
    let is_paused = player.is_paused();
    let seekbar_anim_frac = ui.ctx().animate_bool_with_time(
        playback_response.id.with("seekbar_anim"),
        hovered || currently_seeking || is_paused || is_stopped,
        0.2,
    );

    let seekbar_width_offset = 20.;
    let fullseekbar_width = playback_response.rect.width() - seekbar_width_offset;
    if seekbar_anim_frac > 0. && fullseekbar_width > 0. {
        let seekbar_width = fullseekbar_width * player.progress().clamp(0.0, 1.0);
        let seekbar_offset = 20.;
        let seekbar_pos =
            playback_response.rect.left_bottom() + vec2(seekbar_width_offset / 2., -seekbar_offset);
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
                player.preview_seek(seek_frac);
                seekbar_rect.set_right(fullseekbar_rect.left() + seek_frac * fullseekbar_width);
            }
        }
        if !primary_down && (seek_released || player.has_seek_preview()) {
            player.finish_seek();
        }
        let text_color = Color32::WHITE.linear_multiply(seekbar_anim_frac);

        let pause_icon = if is_paused || is_stopped {
            "▶"
        } else if currently_seeking {
            "↔"
        } else {
            "⏸"
        };
        let audio_volume_frac = player.volume_fraction();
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
        let shadow_mesh = shadow.as_shape(shadow_rect, CornerRadius::ZERO);

        let fullseekbar_color = Color32::GRAY.linear_multiply(seekbar_anim_frac);
        let seekbar_color = Color32::WHITE.linear_multiply(seekbar_anim_frac);

        ui.painter().add(shadow_mesh);

        ui.painter().rect_filled(
            fullseekbar_rect,
            CornerRadius::ZERO,
            fullseekbar_color.linear_multiply(0.5),
        );
        ui.painter()
            .rect_filled(seekbar_rect, CornerRadius::ZERO, seekbar_color);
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
            player.toggle_playback();
        }

        ui.painter().text(
            duration_text_pos,
            Align2::LEFT_BOTTOM,
            player.duration_text(),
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

        if player.has_audio() {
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
                player.toggle_mute();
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
            let sound_slider_bg_color =
                Color32::from_black_alpha(sound_slider_opacity).linear_multiply(sound_anim_frac);
            let sound_bar_color =
                Color32::from_white_alpha(sound_slider_opacity).linear_multiply(sound_anim_frac);
            let mut sound_bar_rect = sound_slider_rect;
            sound_bar_rect.set_top(
                sound_bar_rect.bottom() - (player.volume_fraction()) * sound_bar_rect.height(),
            );

            ui.painter().rect_filled(
                sound_slider_rect,
                CornerRadius::same(5),
                sound_slider_bg_color,
            );

            ui.painter()
                .rect_filled(sound_bar_rect, CornerRadius::same(5), sound_bar_color);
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
                        player.set_volume_fraction(sound_frac);
                    }
                }
            }
        }

        Some(seekbar_interact_rect)
    } else {
        None
    }
}
