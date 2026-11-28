use crate::ffmpeg::{controls, draw_video, effective_video_texture};
use eframe::egui;
use egui::{vec2, ScrollArea, Ui, Vec2};
use egui_video::{FfmpegPlayer, PlayerState};
use std::io;

const SLOTS: usize = 6;
const FIRST_ROW: usize = 2;

pub struct Feed {
    // Slot IDs stand in for Gossip's cache keys: scrolling/collapsing never recreates players.
    cards: Vec<Card>,
}

struct Card {
    player: FfmpegPlayer,
    collapsed: bool,
    autoplay: bool,
    offscreen_stops: u32,
}

impl Feed {
    pub fn new(mut load: impl FnMut(usize) -> io::Result<FfmpegPlayer>) -> io::Result<Self> {
        let mut cards = Vec::with_capacity(SLOTS);
        for slot in 0..SLOTS {
            let mut player = load(slot + 1)?;
            if slot != 0 {
                player.audio_volume.set(0.0);
            }
            cards.push(Card {
                player,
                collapsed: slot == FIRST_ROW,
                autoplay: slot < FIRST_ROW,
                offscreen_stops: 0,
            });
        }
        Ok(Self { cards })
    }

    pub fn show(&mut self, ui: &mut Ui, size: Option<Vec2>) {
        ui.label("Byte-fed cache · Scroll a playing video fully out of view to stop it. Expand the small poster to play it.");
        ui.label("Click a video to play/pause; drag the in-video seek bar to seek. Only clip #1 starts with sound.");
        let stops: u32 = self.cards.iter().map(|card| card.offscreen_stops).sum();
        ui.label(format!(
            "Cached players: {} · Offscreen stops: {stops}",
            self.cards.len()
        ));
        let box_size = size.unwrap_or(vec2(320.0, 360.0));
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let columns = if ui.available_width() >= 520.0 { 2 } else { 1 };
                for (row_index, row) in self.cards.chunks_mut(columns).enumerate() {
                    ui.columns(columns, |uis| {
                        for (col_index, (ui, card)) in uis.iter_mut().zip(row).enumerate() {
                            let slot = row_index * columns + col_index;
                            ui.push_id(slot, |ui| card.show(ui, slot, box_size));
                        }
                    });
                    ui.separator();
                }
            });
    }
}

impl Card {
    fn show(&mut self, ui: &mut Ui, slot: usize, box_size: Vec2) {
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Clip #{}", slot + 1));
            if ui
                .button(if self.collapsed { "Expand" } else { "Collapse" })
                .clicked()
            {
                self.collapsed = !self.collapsed;
                self.autoplay = false;
                if self.collapsed {
                    self.player.stop();
                }
            }
        });
        if !self.collapsed {
            controls(ui, &mut self.player);
        }
        ui.label(format!(
            "{} · {:?} · {}",
            effective_video_texture(&self.player),
            self.player.player_state.get(),
            self.player.duration_text()
        ));

        let box_size = if self.collapsed {
            vec2(140.0, 112.0)
        } else {
            box_size
        };
        let bounds = box_size * (ui.available_width().max(1.0) / box_size.x).min(1.0);
        // Cull fully hidden boxes before asking FfmpegPlayer::ui to process state/paint. Keep partial
        // boxes in the normal clipped paint path (do not shrink them to the visible intersection).
        let box_rect = egui::Rect::from_min_size(ui.next_widget_position(), bounds);
        let clip = ui.clip_rect();
        let box_visible = box_rect.intersect(clip).is_positive();
        if !box_visible {
            self.stop_offscreen(ui);
        }
        // Draw even offscreen after stopping so FfmpegPlayer::ui can process the stop. The inherited
        // scroll clip also ensures the renderer sees the same visibility as the other widgets.
        let response = draw_video(ui, &mut self.player, bounds, !self.collapsed && box_visible);
        if self.collapsed {
            // A collapsed player must stay stopped even if the overlay sees raw pointer input.
            if self.player.player_state.get() != PlayerState::Stopped {
                self.player.stop();
                ui.ctx().request_repaint();
            }
        } else if !response.rect.intersect(clip).is_positive() {
            // The aspect-fitted video can be invisible while part of its box remains visible.
            self.stop_offscreen(ui);
        } else if self.autoplay {
            self.autoplay = false;
            self.player.start();
        }
    }

    fn stop_offscreen(&mut self, ui: &Ui) {
        if self.player.player_state.get() != PlayerState::Stopped {
            self.player.stop();
            self.offscreen_stops += 1;
            ui.ctx().request_repaint();
        }
    }
}
