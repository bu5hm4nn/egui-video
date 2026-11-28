//! Real-window file-player benchmark. Counts update decisions, not display presents.
use eframe::egui_wgpu::RenderState;
use egui::{pos2, Context, Pos2, Vec2, ViewportCommand};
use egui_video::{AvFoundationPlaybackState, AvFoundationPlayer, NativeFrameStats};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

const START: f64 = 3.0;
const END: f64 = 11.0;
// Allow a delayed UI observation at each boundary, but reject partial intervals.
const BOUNDARY_SLACK: f64 = 0.5;
const MOTION_PERIOD: Duration = Duration::from_millis(50);

#[derive(Default)]
struct MotionSchedule {
    next_slot: u32,
}

impl MotionSchedule {
    // Anchor the command phase and wakeups to wall time, not the preceding paint.
    // If the event loop stalls, send only the latest command instead of a burst.
    fn advance(&mut self, elapsed: Duration) -> (Option<f32>, Duration) {
        let slot = (elapsed.as_millis() / MOTION_PERIOD.as_millis()) as u32;
        let phase = if slot >= self.next_slot {
            self.next_slot = slot + 1;
            let step = (slot % 80) as f32 / 40.0;
            Some(1.0 - (step - 1.0).abs())
        } else {
            None
        };
        (
            phase,
            (MOTION_PERIOD * self.next_slot).saturating_sub(elapsed),
        )
    }
}

fn validate_measurement(
    requested: &str,
    actual: &str,
    fallbacks: u64,
    media: [f64; 2],
    wall_seconds: f64,
    cpu_percent: f64,
    gaps: &[f64],
) -> Result<(), &'static str> {
    if !media[0].is_finite()
        || !media[1].is_finite()
        || !(START..=START + BOUNDARY_SLACK).contains(&media[0])
        || !(END..=END + BOUNDARY_SLACK).contains(&media[1])
    {
        return Err("media interval boundaries were not observed");
    }
    if actual != requested || fallbacks != 0 {
        return Err("requested texture path was not used throughout the measurement");
    }
    if !wall_seconds.is_finite()
        || wall_seconds <= 0.0
        || !cpu_percent.is_finite()
        || cpu_percent < 0.0
        || gaps.is_empty()
        || gaps.iter().any(|gap| !gap.is_finite() || *gap <= 0.0)
    {
        return Err("missing or invalid timing measurements");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Motion {
    Static,
    MoveResize,
}

struct Sample {
    now: Instant,
    state: AvFoundationPlaybackState,
    media: Option<f64>,
    frames: NativeFrameStats,
}

pub(crate) struct Benchmark {
    motion: Motion,
    created: Instant,
    boundary: Option<(Instant, f64, Option<f64>)>,
    last: NativeFrameStats,
    counts: NativeFrameStats,
    updates: Vec<Instant>,
    ui_passes: u64,
    origin: Option<Pos2>,
    motion_schedule: MotionSchedule,
    motions: u64,
    min_size: Vec2,
    max_size: Vec2,
    min_pos: Pos2,
    max_pos: Pos2,
    outcome: Rc<Cell<bool>>,
    finished: bool,
    hidden_passes: u64,
    last_playback: Option<(AvFoundationPlaybackState, Option<f64>)>,
}

impl Benchmark {
    pub(crate) fn new(
        motion: Motion,
        outcome: Rc<Cell<bool>>,
        render: Option<&RenderState>,
    ) -> Self {
        println!("native-bench: case={motion:?} media=[{START},{END}) s vsync=on audio=unmuted volume=1 adapter={:?}", render.map(|r| r.adapter.get_info()));
        Self {
            motion,
            created: Instant::now(),
            boundary: None,
            last: NativeFrameStats::default(),
            counts: NativeFrameStats::default(),
            updates: Vec::new(),
            ui_passes: 0,
            origin: None,
            motion_schedule: MotionSchedule::default(),
            motions: 0,
            min_size: Vec2::INFINITY,
            max_size: Vec2::ZERO,
            min_pos: pos2(f32::INFINITY, f32::INFINITY),
            max_pos: pos2(f32::NEG_INFINITY, f32::NEG_INFINITY),
            outcome,
            finished: false,
            hidden_passes: 0,
            last_playback: None,
        }
    }

    pub(crate) fn tick(&mut self, ctx: &Context, visible: bool) {
        if self.finished {
            return;
        }
        self.hidden_passes += u64::from(!visible);
        if self.created.elapsed() >= Duration::from_secs(30) {
            self.fail(ctx, &format!(
                "wall timeout: window_visible={visible} hidden_passes={} last_playback={:?} interval_started={}",
                self.hidden_passes, self.last_playback, self.boundary.is_some(),
            ));
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn fail(&mut self, ctx: &Context, reason: &str) {
        eprintln!("native-bench: aborted: {reason}");
        self.finish(ctx);
    }

    fn finish(&mut self, ctx: &Context) {
        self.finished = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    pub(crate) fn sample(
        &mut self,
        ctx: &Context,
        player: &AvFoundationPlayer,
        metal: bool,
        importer: bool,
    ) -> bool {
        self.sample_at(
            ctx,
            Sample {
                now: Instant::now(),
                state: player.state(),
                media: player.position(),
                frames: player.frame_stats(),
            },
            metal,
            importer,
            process_cpu_seconds,
        )
    }

    fn sample_at(
        &mut self,
        ctx: &Context,
        sample: Sample,
        metal: bool,
        importer: bool,
        read_cpu_seconds: impl Fn() -> Option<f64>,
    ) -> bool {
        if self.finished {
            return false;
        }
        let Sample {
            now,
            state,
            media,
            frames: current,
        } = sample;
        self.last_playback = Some((state, media));
        // Check session totals during warmup and on the end pass without counting
        // those samples in the measurement. Strict playback should prevent these.
        if metal
            && (!importer
                || current.output_retries != 0
                || current.fallback != 0
                || current.cpu != 0)
        {
            self.fail(
                ctx,
                &format!(
                    "requested=metal rejected CPU fallback or missing importer: importer={importer} output_retries={} media={media:?} state={state:?} interval_started={} session_cpu={} session_imported={} session_frame_fallback={}",
                    current.output_retries, self.boundary.is_some(), current.cpu, current.imported, current.fallback,
                ),
            );
            return true;
        }
        let previous = std::mem::replace(&mut self.last, current);
        match state {
            AvFoundationPlaybackState::Stopped if self.boundary.is_none() => return false,
            AvFoundationPlaybackState::Loading | AvFoundationPlaybackState::Playing => (),
            _ => {
                self.fail(ctx, &format!("unexpected playback state {state:?}"));
                return true;
            }
        }
        let Some(media) = media else {
            return false;
        };
        if !media.is_finite() {
            self.fail(ctx, "non-finite media position");
            return true;
        }
        if media < START {
            return false;
        }
        let (wall_start, media_start, cpu_start) = *self.boundary.get_or_insert_with(|| {
            println!(
                "native-bench: start media={media:.6} native_pixels_per_pt={:?} pixels_per_pt={}",
                ctx.input(|i| i.viewport().native_pixels_per_point),
                ctx.pixels_per_point()
            );
            (now, media, read_cpu_seconds())
        });
        let wall_elapsed = now.duration_since(wall_start);
        let elapsed = wall_elapsed.as_secs_f64();
        if media >= END {
            let cpu_percent = cpu_start
                .zip(read_cpu_seconds())
                .map_or(f64::NAN, |(start, end)| 100.0 * (end - start) / elapsed);
            let speed = (media - media_start) / elapsed;
            let mut gaps: Vec<_> = self
                .updates
                .windows(2)
                .map(|pair| pair[1].duration_since(pair[0]).as_secs_f64() * 1000.0)
                .collect();
            gaps.sort_by(f64::total_cmp);
            let percentile = |q: f64| {
                gaps.get(((gaps.len() as f64 * q).ceil() as usize).saturating_sub(1))
                    .copied()
                    .unwrap_or(f64::NAN)
            };
            let over_33 = gaps.iter().filter(|v| **v > 33.3334).count();
            let count = self.counts.cpu + self.counts.imported;
            let path = match (self.counts.cpu, self.counts.imported) {
                (0, 0) => "none",
                (0, _) => "metal",
                (_, 0) => "cpu",
                _ => "mixed",
            };
            let requested = if metal { "metal" } else { "cpu" };
            println!("native-bench: requested={requested} actual={path} updates={count} cpu={} imported={} frame_fallback={} output_retries={} no_importer={} blanks={} ui_passes={} media_end={media:.6} wall_s={elapsed:.6} media_per_wall={speed:.6} interval_process_cpu_pct={cpu_percent:.2} updates_per_wall={:.3} gap_ms_p50={:.3} gap_ms_p95={:.3} gap_ms_max={:.3} gap_over_33ms={over_33}",
                self.counts.cpu, self.counts.imported, self.counts.fallback, current.output_retries,
                if metal && !importer { self.counts.cpu } else { 0 }, self.counts.blank, self.ui_passes,
                count as f64 / elapsed, percentile(0.50), percentile(0.95), percentile(1.0));
            println!(
                "native-bench: motion_commands={} motion_slots={} client_pt={:?}..{:?} outer_origin_pt={:?}..{:?}",
                self.motions, self.motion_schedule.next_slot, self.min_size, self.max_size, self.min_pos, self.max_pos
            );
            let motion_failed = matches!(self.motion, Motion::MoveResize)
                && !(self.max_size.x - self.min_size.x >= 300.0
                    && self.max_pos.x - self.min_pos.x >= 40.0);
            if let Err(reason) = validate_measurement(
                requested,
                path,
                self.counts.fallback,
                [media_start, media],
                elapsed,
                cpu_percent,
                &gaps,
            ) {
                self.fail(ctx, reason);
            } else if motion_failed {
                self.fail(ctx, "insufficient observed window motion");
            } else {
                self.outcome.set(true);
                self.finish(ctx);
            }
            return true;
        }
        self.ui_passes += 1;
        let delta = |a: u64, b: u64| a.saturating_sub(b);
        let cpu = delta(current.cpu, previous.cpu);
        let imported = delta(current.imported, previous.imported);
        self.counts.cpu += cpu;
        self.counts.imported += imported;
        self.counts.fallback += delta(current.fallback, previous.fallback);
        self.counts.blank += delta(current.blank, previous.blank);
        if cpu + imported > 0 {
            self.updates.push(now);
        }
        let (inner, outer) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
        if let Some(rect) = inner {
            self.min_size = self.min_size.min(rect.size());
            self.max_size = self.max_size.max(rect.size());
        }
        if let Some(rect) = outer {
            self.min_pos = self.min_pos.min(rect.min);
            self.max_pos = self.max_pos.max(rect.min);
            if matches!(self.motion, Motion::MoveResize) {
                let (phase, until_next) = self.motion_schedule.advance(wall_elapsed);
                ctx.request_repaint_after(until_next);
                let Some(size_phase) = phase else {
                    return false;
                };
                let origin = *self.origin.get_or_insert(rect.min);
                let position = origin + egui::vec2(size_phase * 120.0, size_phase * 70.0);
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(position));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(
                    640.0 + size_phase * 320.0,
                    480.0 + size_phase * 240.0,
                )));
                self.motions += 1;
            }
        }
        false
    }
}

fn process_cpu_seconds() -> Option<f64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes the supplied output on success. RUSAGE_SELF
    // counts all threads of this player, not WindowServer or AV service processes.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let seconds = |tv: libc::timeval| tv.tv_sec as f64 + f64::from(tv.tv_usec) / 1_000_000.0;
    Some(seconds(usage.ru_utime) + seconds(usage.ru_stime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_schedule_uses_wall_time_and_skips_overdue_slots() {
        let mut schedule = MotionSchedule::default();
        let mut advance = |ms| schedule.advance(Duration::from_millis(ms));
        assert_eq!(advance(0), (Some(0.0), Duration::from_millis(50)));
        assert_eq!(advance(25), (None, Duration::from_millis(25)));
        let (phase, delay) = advance(210);
        assert!((phase.unwrap() - 0.1).abs() < 1e-6);
        assert_eq!(delay, Duration::from_millis(40));
        assert_eq!(advance(211), (None, Duration::from_millis(39)));
        assert_eq!(advance(2000), (Some(1.0), Duration::from_millis(50)));
    }

    #[test]
    fn benchmark_rejects_either_fallback_on_terminal_pass() {
        for (output_retries, fallback) in [(0, 0), (1, 0), (0, 1)] {
            let ctx = Context::default();
            let outcome = Rc::new(Cell::new(false));
            let mut bench = Benchmark::new(Motion::Static, Rc::clone(&outcome), None);
            let start = bench.created;
            let mut sample = |seconds, media, imported, output_retries, fallback, cpu_seconds| {
                bench.sample_at(
                    &ctx,
                    Sample {
                        now: start + Duration::from_secs(seconds),
                        state: AvFoundationPlaybackState::Playing,
                        media: Some(media),
                        frames: NativeFrameStats {
                            imported,
                            output_retries,
                            cpu: fallback,
                            fallback,
                            ..Default::default()
                        },
                    },
                    true,
                    true,
                    || Some(cpu_seconds),
                )
            };
            assert!(!sample(0, START, 1, 0, 0, 1.0));
            assert!(!sample(1, START + 1.0, 2, 0, 0, 1.2));
            // An output retry without a CPU frame and same-frame fallback both fail.
            assert!(sample(8, END, 2, output_retries, fallback, 2.0));
            assert!(bench.finished);
            assert_eq!(outcome.get(), output_retries == 0 && fallback == 0);
        }
    }

    #[test]
    fn benchmark_rejects_retry_before_measurement_including_missing_position() {
        for media in [None, Some(START - 0.5), Some(START)] {
            let ctx = Context::default();
            let outcome = Rc::new(Cell::new(false));
            let mut bench = Benchmark::new(Motion::Static, Rc::clone(&outcome), None);
            assert!(bench.sample_at(
                &ctx,
                Sample {
                    now: bench.created,
                    state: AvFoundationPlaybackState::Loading,
                    media,
                    frames: NativeFrameStats {
                        output_retries: 1,
                        ..Default::default()
                    },
                },
                true,
                true,
                || panic!("retried session must not start measuring"),
            ));
            assert!(bench.finished);
            assert!(bench.boundary.is_none());
            assert!(!outcome.get());
        }
    }

    #[test]
    fn benchmark_rejects_wrong_or_mixed_path() {
        let check = |actual, fallbacks| {
            validate_measurement("metal", actual, fallbacks, [3.0, 11.0], 8.0, 15.0, &[16.7])
        };
        assert!(check("metal", 0).is_ok());
        assert!(check("cpu", 0).is_err());
        assert!(check("mixed", 1).is_err());
        assert!(check("metal", 1).is_err());
    }

    #[test]
    fn benchmark_rejects_partial_intervals_and_invalid_metrics() {
        let check = |media, wall, cpu, gaps: &[f64]| {
            validate_measurement("cpu", "cpu", 0, media, wall, cpu, gaps)
        };
        assert!(check([3.02, 11.02], 8.0, 60.0, &[16.7]).is_ok());
        assert!(check([10.0, 11.0], 1.0, 60.0, &[16.7]).is_err());
        assert!(check([3.0, 12.0], 9.0, 60.0, &[16.7]).is_err());
        assert!(check([3.0, 11.0], 0.0, 60.0, &[16.7]).is_err());
        assert!(check([3.0, 11.0], 8.0, f64::NAN, &[16.7]).is_err());
        assert!(check([3.0, 11.0], 8.0, 60.0, &[]).is_err());
    }
}
