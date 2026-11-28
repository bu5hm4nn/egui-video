use crate::ffmpeg::{
    glow_video::{GlowVideoEvent, GlowVideoSlot},
    video_frame::YuvFrame,
};
#[cfg(feature = "diagnostics")]
use crate::ffmpeg::{playback_trace::PlaybackTrace, BenchState};
use crate::ffmpeg_next::frame::Video;
use egui::{Painter, Rect};
use parking_lot::Mutex;
use std::sync::Arc;
#[cfg(feature = "diagnostics")]
use std::time::Instant;

#[derive(Clone, Copy)]
pub(crate) struct FrameStamp {
    pub(crate) epoch: u64,
    pub(crate) sequence: u64,
    #[cfg(feature = "diagnostics")]
    pub(crate) media_ms: Option<i64>,
    #[cfg(feature = "diagnostics")]
    pub(crate) published_at: Instant,
}

pub(crate) struct QueuedFrame {
    pub(crate) frame: YuvFrame,
    pub(crate) stamp: FrameStamp,
}

pub(crate) struct GlowPresentation {
    pub(crate) slot: GlowVideoSlot,
    pub(crate) handoff: Arc<Mutex<Handoff>>,
}

#[derive(PartialEq, Eq)]
enum Startup {
    Open,
    NeedFrame,
    AwaitingDraw,
    Drawn,
}

pub(crate) struct Handoff {
    pub(crate) max_texture_size: u32,
    pending: Option<QueuedFrame>,
    failed_frame: Option<Video>,
    disabled: bool,
    epoch: u64,
    next_sequence: u64,
    drawn: bool,
    startup: Startup,
    display_size: Option<(u32, u32)>,
}

impl Handoff {
    pub(crate) fn enabled(&self) -> bool {
        !self.disabled
    }

    pub(crate) fn invalidate(&mut self) {
        self.pending = None;
        self.failed_frame = None;
        self.epoch = self.epoch.wrapping_add(1);
        self.drawn = false;
        self.startup = Startup::Open;
    }

    pub(crate) fn arm_startup(&mut self) {
        if self.enabled() {
            self.startup = Startup::NeedFrame;
        }
    }

    pub(crate) fn waiting_for_first_draw(&self) -> bool {
        self.startup == Startup::AwaitingDraw
    }

    pub(crate) fn blocks_decode(&self) -> bool {
        matches!(self.startup, Startup::AwaitingDraw | Startup::Drawn)
    }

    pub(crate) fn audio_ready(&self) -> bool {
        matches!(self.startup, Startup::Open | Startup::Drawn)
    }

    pub(crate) fn release_startup(&mut self) {
        if self.startup == Startup::Drawn {
            self.startup = Startup::Open;
        }
    }

    // Marks only a draw from this playback epoch; a delayed callback cannot
    // release a gate rearmed by a new Play/seek/stop sequence.
    fn acknowledge_draw(&mut self, stamp: FrameStamp) -> bool {
        if !self.enabled() || self.epoch != stamp.epoch {
            return false;
        }
        self.drawn = true;
        if self.waiting_for_first_draw() {
            self.startup = Startup::Drawn;
            return true;
        }
        false
    }

    pub(crate) fn disable(&mut self, reason: &str) {
        if !self.disabled {
            eprintln!("Glow video unavailable; using the CPU renderer: {reason}");
            self.invalidate();
            self.disabled = true;
        }
    }

    pub(crate) fn take_failed(&mut self) -> Option<Video> {
        self.failed_frame.take()
    }

    pub(crate) fn display_size(&self) -> Option<(u32, u32)> {
        self.display_size
    }

    pub(crate) fn publish(
        &mut self,
        frame: YuvFrame,
        #[cfg(feature = "diagnostics")] media_ms: Option<i64>,
        display_size: (u32, u32),
    ) -> Option<FrameStamp> {
        debug_assert!(!self.blocks_decode());
        if self.startup == Startup::NeedFrame {
            self.startup = Startup::AwaitingDraw;
        }
        let stamp = FrameStamp {
            epoch: self.epoch,
            sequence: self.next_sequence,
            #[cfg(feature = "diagnostics")]
            media_ms,
            #[cfg(feature = "diagnostics")]
            published_at: Instant::now(),
        };
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.display_size = Some(display_size);
        self.pending
            .replace(QueuedFrame { frame, stamp })
            .map(|old| old.stamp)
    }
}

impl GlowPresentation {
    pub(crate) fn new(renderer: &crate::ffmpeg::GlowVideoRenderer) -> Self {
        Self {
            slot: renderer.slot(),
            handoff: Arc::new(Mutex::new(Handoff {
                max_texture_size: renderer.max_texture_size(),
                pending: None,
                failed_frame: None,
                disabled: false,
                epoch: 0,
                next_sequence: 0,
                drawn: false,
                startup: Startup::Open,
                display_size: None,
            })),
        }
    }

    pub(crate) fn has_image(&self) -> bool {
        self.handoff.lock().drawn
    }

    pub(crate) fn paint(
        &self,
        painter: &Painter,
        rect: Rect,
        #[cfg(feature = "diagnostics")] bench: &BenchState,
        #[cfg(feature = "diagnostics")] trace: &PlaybackTrace,
    ) {
        let reader = Arc::clone(&self.handoff);
        let validator = Arc::clone(&self.handoff);
        let events = Arc::clone(&self.handoff);
        #[cfg(feature = "diagnostics")]
        let bench = Arc::clone(bench);
        #[cfg(feature = "diagnostics")]
        let trace = trace.clone();
        #[cfg(feature = "diagnostics")]
        let callback_trace = trace.clone();
        let ctx = painter.ctx().clone();
        #[cfg(feature = "diagnostics")]
        let queued = trace.queued_for_glow(&ctx);
        painter.add(self.slot.paint_callback(
            rect,
            move || {
                #[cfg(feature = "diagnostics")]
                if let Some(queued) = &queued {
                    callback_trace.enter_glow(queued);
                }
                reader.lock().pending.take()
            },
            move |epoch| {
                let state = validator.lock();
                state.enabled() && state.epoch == epoch
            },
            move |event| match event {
                #[cfg(feature = "diagnostics")]
                GlowVideoEvent::Uploaded {
                    stamp,
                    elapsed,
                    allocated,
                } => {
                    trace.uploaded(stamp, elapsed, allocated);
                    if let Some(bench) = bench.lock().as_mut() {
                        bench.uploaded(stamp, elapsed);
                    }
                }
                GlowVideoEvent::Drawn { stamp } => {
                    if events.lock().acknowledge_draw(stamp) {
                        // The UI starts the audio timer before releasing further video decode.
                        ctx.request_repaint();
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        trace.drawn(stamp);
                        if let Some(bench) = bench.lock().as_mut() {
                            bench.drawn(stamp);
                        }
                    }
                }
                GlowVideoEvent::Failed { frame, reason } => {
                    let mut state = events.lock();
                    if !state.enabled() {
                        return;
                    }
                    let fallback = frame
                        .or_else(|| state.pending.take())
                        .map(|f| f.frame.into_video());
                    state.disable(&reason);
                    state.failed_frame = fallback;
                    drop(state);
                    ctx.request_repaint();
                }
            },
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffmpeg_next::format::Pixel;

    fn frame() -> YuvFrame {
        let mut frame = Video::new(Pixel::YUV420P, 8, 8);
        for plane in 0..3 {
            frame.data_mut(plane).fill(128);
        }
        YuvFrame::new(frame, 128)
            .map_err(|(_, reason)| reason)
            .unwrap()
    }

    fn handoff() -> Handoff {
        Handoff {
            max_texture_size: 128,
            pending: None,
            failed_frame: None,
            disabled: false,
            epoch: 0,
            next_sequence: 0,
            drawn: false,
            startup: Startup::Open,
            display_size: None,
        }
    }

    fn publish(state: &mut Handoff) -> Option<FrameStamp> {
        state.publish(
            frame(),
            #[cfg(feature = "diagnostics")]
            None,
            (8, 8),
        )
    }

    #[test]
    fn latest_frame_replaces_previous_and_reset_discards_it() {
        let mut state = handoff();
        assert!(publish(&mut state).is_none());
        assert_eq!(publish(&mut state).unwrap().sequence, 0);
        assert_eq!(state.pending.as_ref().unwrap().stamp.sequence, 1);
        state.invalidate();
        assert!(state.pending.is_none());
        assert!(publish(&mut state).is_none());
        let stamp = state.pending.unwrap().stamp;
        assert_eq!((stamp.epoch, stamp.sequence), (1, 2));
    }

    #[test]
    fn startup_holds_audio_and_video_until_first_draw_then_resumes_latest_frame() {
        let mut state = handoff();
        state.arm_startup();
        assert!(!state.blocks_decode());
        assert!(!state.audio_ready());
        assert!(publish(&mut state).is_none());
        let first = state.pending.take().unwrap();
        assert!(state.blocks_decode());
        assert!(!state.audio_ready());

        assert!(state.acknowledge_draw(first.stamp));
        assert!(!state.acknowledge_draw(first.stamp)); // repaint, not another transition
        assert!(state.audio_ready());
        assert!(state.blocks_decode());
        state.release_startup();
        assert!(!state.blocks_decode());
        assert!(publish(&mut state).is_none());
        assert_eq!(publish(&mut state).unwrap().sequence, 1);
    }

    #[test]
    fn stale_draw_cannot_release_restarted_playback_and_fallback_clears_gate() {
        let mut state = handoff();
        state.arm_startup();
        publish(&mut state);
        let old = state.pending.take().unwrap().stamp;
        state.invalidate();
        state.arm_startup();
        publish(&mut state);
        assert!(!state.acknowledge_draw(old));
        assert!(!state.audio_ready());
        assert!(state.blocks_decode());

        state.disable("test fallback");
        assert!(state.audio_ready());
        assert!(!state.blocks_decode());
        assert!(state.pending.is_none());
        state.arm_startup();
        assert!(state.audio_ready());
    }
}
