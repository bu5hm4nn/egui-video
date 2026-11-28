//! AVPlayer adapter for the shared playback overlay.
use super::{AvFoundationPlaybackState as State, AvFoundationPlayer};
use crate::overlay::Controls;

impl AvFoundationPlayer {
    pub(super) fn apply_queued_overlay_seek(&mut self) {
        if !matches!(self.state, State::Loading | State::Stopped | State::Failed) {
            if let Some(fraction) = self.queued_overlay_seek.take() {
                if let Some(duration) = self.duration() {
                    self.seek(fraction * duration);
                }
            }
        }
    }
}

impl Controls for AvFoundationPlayer {
    fn toggle_playback(&mut self) {
        if self.wants_playing {
            self.pause();
        } else {
            self.play();
        }
    }
    fn is_seeking(&mut self) -> bool {
        self.scrub.is_some() || self.queued_overlay_seek.is_some() || self.state == State::Seeking
    }
    fn is_stopped(&mut self) -> bool {
        matches!(self.state, State::Stopped | State::Ended | State::Failed)
    }
    fn is_paused(&mut self) -> bool {
        !self.wants_playing && !matches!(self.state, State::Ended | State::Failed)
    }
    fn progress(&mut self) -> f32 {
        self.scrub.or(self.queued_overlay_seek).unwrap_or_else(|| {
            self.position()
                .zip(self.duration())
                .map_or(0.0, |(pos, duration)| pos / duration)
        }) as f32
    }
    fn preview_seek(&mut self, fraction: f32) {
        if self.state != State::Failed {
            self.scrub = Some(f64::from(fraction));
        }
    }
    fn has_seek_preview(&self) -> bool {
        self.scrub.is_some()
    }
    fn finish_seek(&mut self) {
        let Some(fraction) = self.scrub.take() else {
            return;
        };
        if matches!(self.state, State::Stopped | State::Ended) {
            self.play();
        }
        if let Some(duration) = self.duration() {
            if self.seek(fraction * duration) {
                return;
            }
        }
        if self.state == State::Loading {
            self.queued_overlay_seek = Some(fraction);
        }
    }
    fn duration_text(&mut self) -> String {
        let time = |seconds: f64| {
            let seconds = seconds.max(0.0) as u64;
            if seconds >= 3600 {
                format!(
                    "{:02}:{:02}:{:02}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60
                )
            } else {
                format!("{:02}:{:02}", seconds / 60, seconds % 60)
            }
        };
        let duration = self.duration().unwrap_or_default();
        let position = self.scrub.or(self.queued_overlay_seek).map_or_else(
            || self.position().unwrap_or_default(),
            |fraction| fraction * duration,
        );
        format!("{}/{}", time(position), time(duration))
    }
    fn has_audio(&self) -> bool {
        self.session
            .as_ref()
            .is_none_or(|session| session.has_audio())
    }
    fn volume_fraction(&mut self) -> f32 {
        if self.is_muted() {
            0.0
        } else {
            self.volume()
        }
    }
    fn set_volume_fraction(&mut self, fraction: f32) {
        self.set_muted(false);
        self.set_volume(fraction);
    }
    fn toggle_mute(&mut self) {
        if self.volume() == 0.0 {
            self.set_volume(0.5);
            self.set_muted(false);
        } else {
            self.set_muted(!self.is_muted());
        }
    }
}
