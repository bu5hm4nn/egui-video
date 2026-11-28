//! Opt-in playback diagnostics, separate from the benchmark counters.
use parking_lot::Mutex;
use std::{
    fmt,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

const REPORT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct PlaybackTrace(Option<Arc<Trace>>);

struct Trace {
    id: u64,
    run: Mutex<Option<Run>>,
}

#[cfg_attr(not(feature = "glow-yuv"), allow(dead_code))]
struct Run {
    started: Instant,
    period: Duration,
    next_report: Instant,
    previous_output: Option<Instant>,
    first_upload: bool,
    last_draw: Option<(u64, Instant)>,
    #[cfg(feature = "glow-yuv")]
    last_widget: Option<(egui::ViewportId, u64)>,
    summary: Summary,
}

#[derive(Default)]
struct Summary {
    replaced: u64,
    slow_worker: u64,
    worker_gaps: u64,
    slow_upload: u64,
    draw_gaps: u64,
    max_decode: Duration,
    max_publish_work: Duration,
    max_worker_gap: Duration,
    max_upload: Duration,
    max_mailbox: Duration,
    max_draw_gap: Duration,
    #[cfg(feature = "glow-yuv")]
    ui: ui_cadence::Summary,
}

impl PlaybackTrace {
    pub(crate) fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self(Self::requested().then(|| {
            Arc::new(Trace {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                run: Mutex::new(None),
            })
        }))
    }

    fn requested() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED
            .get_or_init(|| std::env::var_os("EGUI_VIDEO_DEBUG").is_some_and(|value| value == "1"))
    }

    pub(crate) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn log(&self, args: fmt::Arguments<'_>) {
        if let Some(trace) = &self.0 {
            eprintln!("[egui-video #{}] {args}", trace.id);
        }
    }

    pub(crate) fn begin(
        &self,
        reason: &str,
        started: Instant,
        ready: Instant,
        fps: f64,
        gpu: bool,
    ) {
        if let Some(trace) = &self.0 {
            let period = Duration::try_from_secs_f64(1.0 / fps)
                .ok()
                .filter(|d| !d.is_zero())
                .unwrap_or(Duration::from_millis(33));
            *trace.run.lock() = Some(Run::new(started, ready, period));
            let mode = if gpu { "glow-gpu" } else { "cpu" };
            self.log(format_args!("{reason}: mode={mode} nominal_fps={fps:.2} setup_cpu_wall_ms={:.2} frame_budget_ms={:.2}", ms(ready - started), ms(period)));
        }
    }

    pub(crate) fn suspend(&self) {
        if let Some(trace) = &self.0 {
            *trace.run.lock() = None;
        }
    }

    pub(crate) fn worker(
        &self,
        now: Instant,
        media_ms: Option<i64>,
        decode: Duration,
        output: Duration,
    ) {
        self.observe(now, |run| {
            if decode + output > run.period {
                run.summary.slow_worker += 1;
            }
            run.summary.max_decode = run.summary.max_decode.max(decode);
            run.summary.max_publish_work = run.summary.max_publish_work.max(output);
            if let Some(previous) = run.previous_output.replace(now) {
                let gap = now.saturating_duration_since(previous);
                if gap > run.gap_threshold() {
                    run.summary.worker_gaps += 1;
                    run.summary.max_worker_gap = run.summary.max_worker_gap.max(gap);
                }
                None
            } else {
                Some(format!("first frame published: after_ms={:.2} media_ms={media_ms:?} decode_demux_ms={:.2} prepare_publish_ms={:.2}", ms(now - run.started), ms(decode), ms(output)))
            }
        });
    }

    #[cfg(feature = "glow-yuv")]
    pub(crate) fn replaced(&self, stamp: crate::ffmpeg::FrameStamp) {
        if self.enabled() {
            self.observe(Instant::now(), |run| {
                if stamp.published_at >= run.started {
                    run.summary.replaced += 1;
                }
                None
            });
        }
    }

    #[cfg(feature = "glow-yuv")]
    pub(crate) fn uploaded(
        &self,
        stamp: crate::ffmpeg::FrameStamp,
        cpu_time: Duration,
        allocated: bool,
    ) {
        if !self.enabled() {
            return;
        }
        let now = Instant::now();
        self.observe(now, |run| {
            if stamp.published_at < run.started { return None; }
            let mailbox = now.saturating_duration_since(stamp.published_at).saturating_sub(cpu_time);
            if cpu_time > run.period { run.summary.slow_upload += 1; }
            run.summary.max_upload = run.summary.max_upload.max(cpu_time);
            run.summary.max_mailbox = run.summary.max_mailbox.max(mailbox);
            (!std::mem::replace(&mut run.first_upload, true) || allocated).then(|| format!(
                "Glow upload: after_ms={:.2} media_ms={:?} allocated_planes={allocated} mailbox_wait_ms={:.2} upload_cpu_ms={:.2}",
                ms(now - run.started), stamp.media_ms, ms(mailbox), ms(cpu_time)
            ))
        });
    }

    #[cfg(feature = "glow-yuv")]
    pub(crate) fn drawn(&self, stamp: crate::ffmpeg::FrameStamp) {
        if !self.enabled() {
            return;
        }
        let now = Instant::now();
        self.observe(now, |run| {
            if stamp.published_at < run.started || run.last_draw.is_some_and(|(sequence, _)| sequence == stamp.sequence) { return None; }
            if let Some((_, previous)) = run.last_draw.replace((stamp.sequence, now)) {
                let gap = now.saturating_duration_since(previous);
                if gap > run.gap_threshold() {
                    run.summary.draw_gaps += 1;
                    run.summary.max_draw_gap = run.summary.max_draw_gap.max(gap);
                }
                None
            } else {
                Some(format!("first Glow frame drawn: after_ms={:.2} media_ms={:?} (not compositor presentation)", ms(now - run.started), stamp.media_ms))
            }
        });
    }

    #[cfg(feature = "glow-yuv")]
    pub(crate) fn install_ui_probe(ctx: &egui::Context) {
        if Self::requested() {
            ui_cadence::install(ctx);
        }
    }

    #[cfg(feature = "glow-yuv")]
    pub(crate) fn queued_for_glow(&self, ctx: &egui::Context) -> Option<ui_cadence::Queued> {
        if !self.enabled() {
            return None;
        }
        let queued = ui_cadence::Queued::new(ctx);
        self.observe(queued.at, |run| {
            let stamp = (queued.viewport, queued.pass);
            if run.last_widget != Some(stamp) {
                if let Some((viewport, previous_pass)) = run.last_widget.replace(stamp) {
                    if viewport == queued.viewport {
                        run.summary.ui.widget_passes_skipped +=
                            queued.pass.saturating_sub(previous_pass).saturating_sub(1);
                    }
                }
            }
            run.summary.ui.queued += 1;
            None
        });
        Some(queued)
    }

    #[cfg(feature = "glow-yuv")]
    pub(crate) fn enter_glow(&self, queued: &ui_cadence::Queued) {
        let now = Instant::now();
        let pass = queued.timing();
        self.observe(now, |run| {
            if queued.at >= run.started {
                run.summary.ui.record(queued.at, now, run.started, pass);
            }
            None
        });
    }

    fn observe(&self, now: Instant, sample: impl FnOnce(&mut Run) -> Option<String>) {
        let Some(trace) = &self.0 else { return };
        let (message, summary) = {
            let mut state = trace.run.lock();
            let Some(run) = state.as_mut().filter(|run| now >= run.started) else {
                return;
            };
            let message = sample(run);
            let summary = run.report(now);
            (message, summary)
        };
        if let Some(message) = message {
            self.log(format_args!("{message}"));
        }
        if let Some(summary) = summary {
            self.log(format_args!("{summary}"));
        }
    }
}

impl Run {
    fn new(started: Instant, ready: Instant, period: Duration) -> Self {
        Self {
            started,
            period,
            next_report: ready,
            previous_output: None,
            first_upload: false,
            last_draw: None,
            #[cfg(feature = "glow-yuv")]
            last_widget: None,
            summary: Summary::default(),
        }
    }

    fn gap_threshold(&self) -> Duration {
        self.period.saturating_mul(2).max(Duration::from_millis(35))
    }

    fn report(&mut self, now: Instant) -> Option<Summary> {
        if now < self.next_report || !self.summary.has_stall() {
            return None;
        }
        self.next_report = now + REPORT_INTERVAL;
        Some(std::mem::take(&mut self.summary))
    }
}

impl Summary {
    fn has_stall(&self) -> bool {
        self.replaced > 0
            || self.slow_worker > 0
            || self.worker_gaps > 0
            || self.slow_upload > 0
            || self.draw_gaps > 0
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stutter: mailbox_replaced={} worker_over_budget={} worker_gaps={} upload_over_budget={} draw_gaps={} max_ms[decode_demux={:.2} prepare_publish={:.2} worker_gap={:.2} gl_upload_cpu={:.2} mailbox_wait={:.2} draw_gap={:.2}]",
            self.replaced, self.slow_worker, self.worker_gaps, self.slow_upload, self.draw_gaps,
            ms(self.max_decode), ms(self.max_publish_work), ms(self.max_worker_gap), ms(self.max_upload), ms(self.max_mailbox), ms(self.max_draw_gap))?;
        #[cfg(feature = "glow-yuv")]
        if self.ui.queued != 0 || self.ui.callbacks != 0 {
            write!(f, " {}", self.ui)?;
        }
        Ok(())
    }
}

pub(crate) fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(feature = "glow-yuv")]
pub(crate) mod ui_cadence {
    use super::*;
    use std::collections::HashMap;

    #[derive(Clone, Copy)]
    struct Pass {
        number: u64,
        started: Instant,
        ended: Option<Instant>,
        previous_end: Option<Instant>,
    }

    #[derive(Clone, Default)]
    struct Probe(Arc<Mutex<HashMap<egui::ViewportId, Pass>>>);

    pub(super) fn install(ctx: &egui::Context) {
        let probe = Probe::default();
        ctx.data_mut(|data| data.insert_temp(probe_id(), probe.clone()));
        let begin = probe.clone();
        ctx.on_begin_pass(
            "egui-video timing",
            Arc::new(move |ctx| {
                let viewport = ctx.viewport_id();
                let number = ctx.cumulative_pass_nr();
                let now = Instant::now();
                let mut passes = begin.0.lock();
                let previous_end = passes.get(&viewport).and_then(|pass| pass.ended);
                passes.insert(
                    viewport,
                    Pass {
                        number,
                        started: now,
                        ended: None,
                        previous_end,
                    },
                );
            }),
        );
        ctx.on_end_pass(
            "egui-video timing",
            Arc::new(move |ctx| {
                let viewport = ctx.viewport_id();
                let number = ctx.cumulative_pass_nr();
                let now = Instant::now();
                if let Some(pass) = probe
                    .0
                    .lock()
                    .get_mut(&viewport)
                    .filter(|pass| pass.number == number)
                {
                    pass.ended = Some(now);
                }
            }),
        );
    }

    fn probe_id() -> egui::Id {
        egui::Id::new("egui-video UI timing")
    }

    pub(crate) struct Queued {
        pub(super) at: Instant,
        pub(super) viewport: egui::ViewportId,
        pub(super) pass: u64,
        probe: Option<Probe>,
    }

    impl Queued {
        pub(super) fn new(ctx: &egui::Context) -> Self {
            Self {
                at: Instant::now(),
                viewport: ctx.viewport_id(),
                pass: ctx.cumulative_pass_nr(),
                probe: ctx.data(|data| data.get_temp::<Probe>(probe_id())),
            }
        }

        pub(super) fn timing(&self) -> Option<Timing> {
            let passes = self.probe.as_ref()?.0.lock();
            let pass = passes
                .get(&self.viewport)
                .filter(|pass| pass.number == self.pass)?;
            Some(Timing {
                start: pass.started,
                end: pass.ended?,
                previous_end: pass.previous_end,
            })
        }
    }

    pub(super) struct Timing {
        start: Instant,
        end: Instant,
        previous_end: Option<Instant>,
    }

    #[derive(Default)]
    pub(super) struct Summary {
        pub(super) queued: u64,
        pub(super) widget_passes_skipped: u64,
        pub(super) callbacks: u64,
        timed_passes: u64,
        max_between_passes: Duration,
        max_ui_pass: Duration,
        max_after_pass: Duration,
        max_queue_to_glow: Duration,
    }

    impl Summary {
        pub(super) fn record(
            &mut self,
            queued: Instant,
            now: Instant,
            started: Instant,
            timing: Option<Timing>,
        ) {
            self.callbacks += 1;
            self.max_queue_to_glow = self
                .max_queue_to_glow
                .max(now.saturating_duration_since(queued));
            if let Some(timing) = timing {
                self.timed_passes += 1;
                self.max_ui_pass = self
                    .max_ui_pass
                    .max(timing.end.saturating_duration_since(timing.start));
                self.max_after_pass = self
                    .max_after_pass
                    .max(now.saturating_duration_since(timing.end));
                // Do not count a gap that began while the player was stopped.
                if let Some(end) = timing.previous_end.filter(|end| *end >= started) {
                    self.max_between_passes = self
                        .max_between_passes
                        .max(timing.start.saturating_duration_since(end));
                }
            }
        }
    }

    impl fmt::Display for Summary {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "ui[queued={} glow_callbacks={} timed_passes={} widget_passes_skipped={} max_ms[between_egui_passes={:.2} egui_pass={:.2} pass_end_to_glow={:.2} queue_to_glow={:.2}]]",
                self.queued, self.callbacks, self.timed_passes, self.widget_passes_skipped,
                ms(self.max_between_passes), ms(self.max_ui_pass), ms(self.max_after_pass), ms(self.max_queue_to_glow))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn separates_ui_work_from_spacing_and_post_ui_delay() {
            let now = Instant::now();
            let at = |ms| now + Duration::from_millis(ms);
            let mut summary = Summary::default();
            summary.record(
                at(110),
                at(155),
                now,
                Some(Timing {
                    start: at(100),
                    end: at(130),
                    previous_end: Some(at(20)),
                }),
            );
            assert_eq!(summary.callbacks, 1);
            assert_eq!(summary.timed_passes, 1);
            assert_eq!(ms(summary.max_between_passes), 80.);
            assert_eq!(ms(summary.max_ui_pass), 30.);
            assert_eq!(ms(summary.max_after_pass), 25.);
            assert_eq!(ms(summary.max_queue_to_glow), 45.);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stutter_reports_accumulate_and_are_rate_limited() {
        let now = Instant::now();
        let mut run = Run::new(now, now, Duration::from_millis(16));
        assert!(run.report(now).is_none());
        run.summary.slow_worker = 1;
        assert_eq!(run.report(now).unwrap().slow_worker, 1);
        run.summary.replaced = 2;
        assert!(run.report(now + Duration::from_millis(999)).is_none());
        assert_eq!(run.report(now + REPORT_INTERVAL).unwrap().replaced, 2);
        assert!(run.report(now + REPORT_INTERVAL * 2).is_none());
        assert_eq!(run.gap_threshold(), Duration::from_millis(35));
    }
}
