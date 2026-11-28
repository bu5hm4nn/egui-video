//! Drive the player and its egui texture from the visible UI pass.

#[cfg(feature = "native-frame-import")]
use super::session::CpuOutputRetry;
use super::{
    error, frame,
    session::{SeekStatus, Session, VideoOutput, VideoSample},
    NativePlaybackState, NativePlayer, NativeVideoError,
};
use egui::{Context, Mesh, Rect, TextureHandle, TextureOptions};
use objc2::rc::autoreleasepool;
use std::time::{Duration, Instant};

const FRAME_POLL: Duration = Duration::from_nanos(16_666_667);
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
// Pull at time zero before starting the clock so even a one-sample clip is displayable.
// Don't hold at zero indefinitely: video can legitimately start after audio.
const FIRST_FRAME_GRACE: Duration = Duration::from_millis(250);
#[cfg(feature = "native-frame-import")]
const EXPERIMENTAL_TIMEOUT: Duration = Duration::from_secs(1);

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
    #[cfg(feature = "native-frame-import")]
    imported: Option<Box<dyn super::NativeFrameTexture>>,
    #[cfg(feature = "native-frame-import")]
    pub(super) stats: super::NativeFrameStats,
    #[cfg(feature = "native-frame-import")]
    deferred_retry: Option<(String, Instant)>,
    #[cfg(feature = "native-frame-import")]
    first_cpu_after_retry: bool,
    // A blank only drops the picture; preserve layout and record that video was usable.
    geometry: Option<frame::Geometry>,
}

impl VideoDisplay {
    pub(super) fn blank(&mut self) {
        self.texture = None;
        #[cfg(feature = "native-frame-import")]
        {
            self.imported = None;
            self.deferred_retry = None;
        }
    }

    pub(super) fn aspect_ratio(&self) -> Option<f32> {
        self.geometry.as_ref().map(frame::Geometry::aspect)
    }

    pub(super) fn mesh(&self, rect: Rect) -> Option<Mesh> {
        let id = self.texture.as_ref().map(TextureHandle::id);
        #[cfg(feature = "native-frame-import")]
        let id = id.or_else(|| self.imported.as_ref().map(|texture| texture.id()));
        Some(self.geometry.as_ref()?.mesh(rect, id?))
    }

    fn apply(
        &mut self,
        ctx: &Context,
        output: VideoOutput<VideoSample>,
        #[cfg(feature = "native-frame-import")] fallback: bool,
    ) -> Result<bool, NativeVideoError> {
        match output {
            VideoOutput::Unchanged => Ok(false),
            VideoOutput::Blank => {
                self.blank();
                #[cfg(feature = "native-frame-import")]
                {
                    self.stats.blank += 1;
                }
                Ok(false)
            }
            VideoOutput::Frame((pixel, transform)) => {
                let limit = ctx.input(|i| i.max_texture_side);
                let (image, geometry) = frame::convert(&pixel, transform, limit)?;
                #[cfg(feature = "native-frame-import")]
                {
                    self.imported = None;
                    self.stats.cpu += 1;
                    self.stats.fallback += u64::from(fallback);
                }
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

    // True means a fresh picture was accepted, not just that a blank was processed.
    fn pull(
        &mut self,
        ctx: &Context,
        session: &mut Session,
        wait: &mut Option<FrameWait>,
        now: Instant,
        #[cfg(feature = "native-frame-import")] importer: Option<&dyn super::NativeFrameImporter>,
    ) -> Result<bool, NativeVideoError> {
        #[cfg(not(feature = "native-frame-import"))]
        let _ = (wait, now);
        #[cfg(feature = "native-frame-import")]
        let experimental = importer.filter(|_| session.experimental_output());
        #[cfg(feature = "native-frame-import")]
        if session.require_import && experimental.is_none() {
            return Err(error("Metal-only playback has no experimental output"));
        }
        #[cfg(feature = "native-frame-import")]
        let suppressed = experimental.is_some_and(|i| i.suppress_experimental_samples());
        #[cfg(not(feature = "native-frame-import"))]
        let suppressed = false;
        let output = if suppressed {
            VideoOutput::Unchanged
        } else {
            session.frame()
        };
        #[cfg(feature = "native-frame-import")]
        if let Some(importer) = experimental {
            use super::NativeFrameImport::*;
            let rejection = match &output {
                VideoOutput::Frame((pixel, transform)) => {
                    session.experimental_wait = None;
                    match session
                        .import_track
                        .and_then(|()| super::parity::pixel(pixel))
                    {
                        Err(reason) => Some(reason),
                        Ok(()) => match frame::geometry(pixel, *transform) {
                            Err(_) => Some("invalid display geometry"),
                            Ok(geometry) => {
                                match importer.import(pixel, ctx.input(|i| i.max_texture_side)) {
                                    Imported(texture) => {
                                        self.texture = None;
                                        self.imported = Some(texture);
                                        self.geometry = Some(geometry);
                                        self.stats.imported += 1;
                                        return Ok(true);
                                    }
                                    UseCpuFrame if session.require_import => {
                                        return Err(error(
                                            "Metal-only playback rejected same-frame CPU fallback",
                                        ));
                                    }
                                    UseCpuFrame => None,
                                    RetryCpuOutput(reason) => Some(reason),
                                    RendererUnavailable(reason) => return Err(error(reason)),
                                }
                            }
                        },
                    }
                }
                _ => {
                    // Don't mistake a known leading empty edit for a broken output.
                    // Once a picture is established, 'unchanged' is normal (VFR, gaps).
                    let leading_gap = session
                        .first_video_time()
                        .zip(session.position())
                        .is_some_and(|(start, position)| position < start);
                    if wait.is_some() && (!leading_gap || session.probing_end()) {
                        let since = *session.experimental_wait.get_or_insert(now);
                        (now.duration_since(since) >= EXPERIMENTAL_TIMEOUT)
                            .then_some("no usable sample from experimental output")
                    } else {
                        session.experimental_wait = None;
                        None
                    }
                }
            };
            if let Some(reason) = rejection {
                self.retry_cpu_output(session, wait, now, reason, true)?;
                return Ok(false);
            }
        }
        match self.apply(
            ctx,
            output,
            #[cfg(feature = "native-frame-import")]
            importer.is_some(),
        ) {
            #[cfg(feature = "native-frame-import")]
            Err(err) if experimental.is_some() => {
                self.retry_cpu_output(session, wait, now, &err.to_string(), true)?;
                Ok(false)
            }
            #[cfg(feature = "native-frame-import")]
            Ok(true) if self.stats.output_retries == 1 && self.first_cpu_after_retry => {
                self.first_cpu_after_retry = false;
                self.stats.first_retry_picture = session.picture_timing();
                Ok(true)
            }
            result => result,
        }
    }

    #[cfg(feature = "native-frame-import")]
    fn retry_cpu_output(
        &mut self,
        session: &mut Session,
        wait: &mut Option<FrameWait>,
        now: Instant,
        reason: &str,
        restore_position: bool,
    ) -> Result<(), NativeVideoError> {
        if session.require_import {
            return Err(error(format!(
                "Metal-only playback rejected CPU output retry: {reason}"
            )));
        }
        let CpuOutputRetry::Swapped { position } = session.retry_cpu_output(restore_position)
        else {
            // Keep the last good picture and retry even if no new sample arrives.
            self.deferred_retry = Some((reason.to_owned(), now));
            return Ok(());
        };
        // Dropping the picture enqueues the lease for fence-based retirement. Keep the
        // aspect and record of prior usable video, but never paint the rejected output.
        self.blank();
        self.stats.output_retries += 1;
        self.stats.retry_target = position;
        self.first_cpu_after_retry = true;
        eprintln!(
            "native-video: CPU-only output retry at {position:?} s (imports={}): {reason}",
            self.stats.imported
        );
        if matches!(wait, Some(FrameWait::Recovery(_))) {
            *wait = Some(FrameWait::Recovery(now));
        } else {
            *wait = Some(FrameWait::Required(now));
        }
        Ok(())
    }

    #[cfg(feature = "native-frame-import")]
    fn poll_deferred_retry(
        &mut self,
        session: &mut Session,
        wait: &mut Option<FrameWait>,
        now: Instant,
    ) -> Result<bool, NativeVideoError> {
        let Some((reason, since)) = self.deferred_retry.take() else {
            return Ok(false);
        };
        if now.duration_since(since) >= FRAME_TIMEOUT {
            return Err(error(format!(
                "Timed out waiting for AVPlayer clock before CPU output retry: {reason}"
            )));
        }
        self.retry_cpu_output(session, wait, now, &reason, true)?;
        if self.deferred_retry.is_some() {
            self.deferred_retry = Some((reason, since));
        }
        Ok(true)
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
        #[cfg(feature = "native-frame-import")]
        if self.display.deferred_retry.is_some()
            || self.session.as_ref().is_some_and(Session::restoring_output)
        {
            ctx.request_repaint_after(FRAME_POLL);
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
        #[cfg(feature = "native-frame-import")]
        if let Some(reason) = self
            .importer
            .as_deref()
            .and_then(|importer| importer.renderer_error())
        {
            return Err(error(reason));
        }
        session.check_error()?;
        if self.state == Ended {
            return Ok(());
        }
        let ready = session.ready()?;
        let now = Instant::now();
        #[cfg(feature = "native-frame-import")]
        let restoring_output = session.restoring_output();
        let seek = session.finish_seek(
            #[cfg(feature = "native-frame-import")]
            now,
        )?;
        #[cfg(feature = "native-frame-import")]
        if restoring_output {
            if seek == SeekStatus::Pending {
                // Don't pull, resume, or let a picture timeout decide this seek's outcome.
                return Ok(());
            }
            // Start the picture budget after the clock has been restored, not at the swap.
            match &mut self.awaiting_frame {
                Some(FrameWait::Required(since) | FrameWait::Recovery(since)) => *since = now,
                _ => {}
            }
        }
        #[cfg(feature = "native-frame-import")]
        let import = self.importer.as_deref();
        #[cfg(feature = "native-frame-import")]
        if seek != SeekStatus::Pending
            && self
                .display
                .poll_deferred_retry(session, &mut self.awaiting_frame, now)?
        {
            return Ok(());
        }

        if session.probing_end() {
            if ready && seek == SeekStatus::Ready {
                self.display.pull(
                    ctx,
                    session,
                    &mut self.awaiting_frame,
                    now,
                    #[cfg(feature = "native-frame-import")]
                    import,
                )?;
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
            #[cfg(feature = "native-frame-import")]
            if self.display.geometry.is_none() && ready && session.experimental_output() {
                self.display.retry_cpu_output(
                    session,
                    &mut self.awaiting_frame,
                    now,
                    "ended without a usable experimental sample",
                    false,
                )?;
            }
            if self.display.geometry.is_none() && ready && session.probe_end() {
                self.awaiting_frame = Some(FrameWait::Required(now));
                return Ok(());
            }
            return self.finish_end();
        }

        if ready
            && seek != SeekStatus::Pending
            && (self.state != Paused || self.awaiting_frame.is_some())
            && self.display.pull(
                ctx,
                session,
                &mut self.awaiting_frame,
                now,
                #[cfg(feature = "native-frame-import")]
                import,
            )?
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
        assert!(!display
            .apply(
                &ctx,
                VideoOutput::Unchanged,
                #[cfg(feature = "native-frame-import")]
                false,
            )
            .unwrap());
        assert!(display.texture.is_some());
        assert!(!ctx
            .run(RawInput::default(), |_| {})
            .textures_delta
            .free
            .contains(&id));
        assert!(!display
            .apply(
                &ctx,
                VideoOutput::Blank,
                #[cfg(feature = "native-frame-import")]
                false,
            )
            .unwrap());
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
