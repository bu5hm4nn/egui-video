//! Drive the player and its egui texture from the visible UI pass.

use super::{
    error, frame,
    session::{SeekStatus, VideoOutput, VideoSample},
    NativePlaybackState, NativePlayer, NativeVideoError,
};
use egui::{Context, Painter, Rect, TextureHandle, TextureOptions};
use objc2::rc::autoreleasepool;
use std::time::{Duration, Instant};

const FRAME_POLL: Duration = Duration::from_nanos(16_666_667);
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
// Pull at time zero before starting the clock so even a one-sample clip is displayable.
// Don't hold at zero indefinitely: video can legitimately start after audio.
const FIRST_FRAME_GRACE: Duration = Duration::from_millis(250);

pub(super) enum FrameWait {
    Startup {
        deadline: Instant,
        paused_at: Option<Instant>,
        gap_progress: f64,
    },
    Required(Instant),
    Recovery(Instant),
}

impl FrameWait {
    pub(super) fn startup(now: Instant) -> Self {
        Self::Startup {
            deadline: now + FRAME_TIMEOUT,
            paused_at: None,
            gap_progress: 0.0,
        }
    }

    fn observe_leading_gap(&mut self, now: Instant, position: f64, first_video_time: f64) {
        if let Self::Startup {
            deadline,
            paused_at: None,
            gap_progress,
        } = self
        {
            // Refresh only while the media clock advances through a known empty edit.
            // A stalled clock, missing metadata, or missing pixels within the video
            // interval must still time out.
            if position > *gap_progress && position < first_video_time {
                *gap_progress = position;
                *deadline = now + FRAME_TIMEOUT;
            }
        }
    }

    pub(super) fn set_playing(&mut self, playing: bool, now: Instant) {
        if let Self::Startup {
            deadline,
            paused_at,
            ..
        } = self
        {
            if playing {
                if let Some(since) = paused_at.take() {
                    *deadline += now.duration_since(since);
                }
            } else {
                paused_at.get_or_insert(now);
            }
        }
    }

    fn still_waiting(&self, now: Instant) -> Result<bool, NativeVideoError> {
        match self {
            Self::Startup {
                paused_at: Some(_), ..
            } => Ok(true),
            Self::Startup { deadline, .. } if now < *deadline => Ok(true),
            Self::Required(since) if now.duration_since(*since) < FRAME_TIMEOUT => Ok(true),
            Self::Recovery(since) => Ok(now.duration_since(*since) < FRAME_TIMEOUT),
            _ => Err(error(
                "Timed out waiting for a video frame from AVFoundation",
            )),
        }
    }
}

#[derive(Default)]
pub(super) struct VideoDisplay {
    texture: Option<TextureHandle>,
    // A blank only drops the picture; preserve layout and record that video was usable.
    geometry: Option<frame::Geometry>,
}

impl VideoDisplay {
    pub(super) fn blank(&mut self) {
        self.texture = None;
    }

    pub(super) fn aspect_ratio(&self) -> Option<f32> {
        self.geometry.as_ref().map(frame::Geometry::aspect)
    }

    pub(super) fn paint(&self, painter: &Painter, rect: Rect) {
        if let (Some(texture), Some(geometry)) = (&self.texture, &self.geometry) {
            painter.add(geometry.mesh(rect, texture.id()));
        }
    }

    fn apply(
        &mut self,
        ctx: &Context,
        output: VideoOutput<VideoSample>,
    ) -> Result<bool, NativeVideoError> {
        match output {
            VideoOutput::Unchanged => Ok(false),
            VideoOutput::Blank => {
                self.blank();
                Ok(true)
            }
            VideoOutput::Frame((pixel, transform)) => {
                let limit = ctx.input(|i| i.max_texture_side);
                let (image, geometry) = frame::convert(&pixel, transform, limit)?;
                if let Some(texture) = &mut self.texture {
                    texture.set(image, TextureOptions::LINEAR);
                } else {
                    self.texture =
                        Some(ctx.load_texture("native video", image, TextureOptions::LINEAR));
                }
                self.geometry = Some(geometry);
                Ok(true)
            }
        }
    }

    fn ensure_usable_video(&self) -> Result<(), NativeVideoError> {
        self.geometry.as_ref().map(|_| ()).ok_or_else(|| {
            error("Local media ended before AVFoundation delivered a usable video frame")
        })
    }
}

impl NativePlayer {
    pub(super) fn update(&mut self, ctx: &Context) {
        if let Err(err) = autoreleasepool(|_| self.update_session(ctx)) {
            self.fail(err);
        }
        if self.awaiting_frame.is_some() || self.state == NativePlaybackState::Playing {
            ctx.request_repaint_after(FRAME_POLL);
        }
    }

    fn update_session(&mut self, ctx: &Context) -> Result<(), NativeVideoError> {
        use NativePlaybackState::*;
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        session.check_error()?;
        if self.state == Ended {
            return Ok(());
        }
        let ready = session.ready()?;
        let seek = session.finish_seek();
        let now = Instant::now();

        if session.probing_end() {
            if ready && seek == SeekStatus::Ready {
                self.display.apply(ctx, session.frame())?;
            }
            if self.display.geometry.is_some() {
                return self.finish_end();
            }
            if seek == SeekStatus::Interrupted
                || self
                    .awaiting_frame
                    .as_ref()
                    .is_some_and(|wait| wait.still_waiting(now).is_err())
            {
                return self.display.ensure_usable_video();
            }
            return Ok(());
        }

        let interrupted = seek == SeekStatus::Interrupted;
        if interrupted {
            // Keep the session and the local source. Pull only from the fresh output at
            // AVPlayer's actual time, even if paused. A missing recovery picture is not fatal.
            self.state = if self.wants_playing { Playing } else { Paused };
            self.awaiting_frame = Some(FrameWait::Recovery(now));
        }
        let ended = seek == SeekStatus::AtEnd
            || (seek != SeekStatus::Pending && session.end_reached())
            || (interrupted && session.at_end());
        if ended {
            // An EOF-time pull is outside the video edits and may miss a very short
            // sample between paints. If we never had a usable picture, seek the paused
            // player to a media edit with a fresh output before concluding it has none.
            if self.display.geometry.is_none() && ready && session.probe_end() {
                self.awaiting_frame = Some(FrameWait::Required(now));
                return Ok(());
            }
            return self.finish_end();
        }

        if ready
            && seek != SeekStatus::Pending
            && (self.state != Paused || self.awaiting_frame.is_some())
            && self.display.apply(ctx, session.frame())?
            && self.display.geometry.is_some()
        {
            self.awaiting_frame = None;
            self.state = if self.wants_playing { Playing } else { Paused };
        }
        if let Some(wait) = &mut self.awaiting_frame {
            if ready && self.wants_playing && seek != SeekStatus::Pending {
                if let (Some(position), Some(first_video_time)) =
                    (session.position(), session.first_video_time())
                {
                    wait.observe_leading_gap(now, position, first_video_time);
                }
            }
            if !wait.still_waiting(now)? {
                self.awaiting_frame = None;
            }
        }
        if ready && seek != SeekStatus::Pending {
            let hold_at_start = self.state == Loading
                && now.duration_since(*self.first_poll.get_or_insert(now)) < FIRST_FRAME_GRACE;
            session.wants_playing(self.wants_playing && !hold_at_start);
        }
        Ok(())
    }

    fn finish_end(&mut self) -> Result<(), NativeVideoError> {
        self.display.ensure_usable_video()?;
        self.state = NativePlaybackState::Ended;
        self.wants_playing = false;
        self.awaiting_frame = None;
        self.session.as_mut().unwrap().wants_playing(false);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, ColorImage, RawInput};

    #[test]
    fn unchanged_retains_texture_but_explicit_blank_frees_it() {
        let ctx = Context::default();
        let texture = ctx.load_texture(
            "video",
            ColorImage::new([2, 2], Color32::RED),
            TextureOptions::LINEAR,
        );
        let id = texture.id();
        let mut display = VideoDisplay {
            texture: Some(texture),
            ..Default::default()
        };
        assert!(!display.apply(&ctx, VideoOutput::Unchanged).unwrap());
        assert!(display.texture.is_some());
        assert!(!ctx
            .run(RawInput::default(), |_| {})
            .textures_delta
            .free
            .contains(&id));
        assert!(display.apply(&ctx, VideoOutput::Blank).unwrap());
        assert!(display.texture.is_none());
        assert!(ctx
            .run(RawInput::default(), |_| {})
            .textures_delta
            .free
            .contains(&id));
    }

    #[test]
    fn recovery_without_a_frame_does_not_report_a_terminal_error() {
        let start = Instant::now();
        let deadline = start + FRAME_TIMEOUT;
        assert!(!FrameWait::Recovery(start).still_waiting(deadline).unwrap());
        assert!(FrameWait::Required(start).still_waiting(deadline).is_err());
    }

    #[test]
    fn paused_startup_keeps_its_remaining_budget_after_the_old_deadline() {
        let start = Instant::now();
        let mut wait = FrameWait::startup(start);
        let paused = start + FRAME_TIMEOUT - Duration::from_secs(1);
        wait.set_playing(false, paused);
        wait.set_playing(false, paused + Duration::from_secs(1));
        let resumed = start + FRAME_TIMEOUT * 2;
        assert!(wait.still_waiting(resumed).unwrap());
        wait.set_playing(true, resumed);
        assert!(wait
            .still_waiting(resumed + Duration::from_millis(999))
            .unwrap());
        assert!(wait
            .still_waiting(resumed + Duration::from_secs(1))
            .is_err());
    }

    #[test]
    fn only_progress_before_the_first_video_edit_refreshes_startup() {
        let start = Instant::now();
        let mut wait = FrameWait::startup(start);
        let advancing = start + Duration::from_secs(9);
        wait.observe_leading_gap(advancing, 8.0, 11.0);
        assert!(wait.still_waiting(start + FRAME_TIMEOUT).unwrap());

        let almost_expired = advancing + FRAME_TIMEOUT - Duration::from_millis(1);
        wait.observe_leading_gap(almost_expired, 8.0, 11.0); // stalled
        wait.observe_leading_gap(almost_expired, 11.0, 11.0); // inside the video edit
        assert!(wait.still_waiting(advancing + FRAME_TIMEOUT).is_err());
    }

    #[test]
    fn eof_without_a_usable_frame_is_an_error() {
        let message = VideoDisplay::default()
            .ensure_usable_video()
            .unwrap_err()
            .to_string();
        assert!(message.contains("ended before AVFoundation delivered a usable video frame"));
    }
}
