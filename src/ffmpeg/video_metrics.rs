use std::{
    fmt,
    ops::Range,
    time::{Duration, Instant},
};

// A misconfigured or very high-rate clip must not grow the sample buffers indefinitely.
const MAX_SAMPLES: usize = 16_384;
const FRAME_BUDGET_60HZ: Duration = Duration::from_nanos(16_666_667);

#[derive(Default)]
struct Samples(Vec<Duration>);

impl Samples {
    fn push(&mut self, value: Duration) {
        if self.0.len() < MAX_SAMPLES {
            self.0.push(value);
        }
    }

    fn summarize(mut self) -> Option<(Duration, Duration, usize)> {
        self.0.sort_unstable();
        let n = self.0.len();
        (n > 0).then(|| {
            let k = (95 * n).div_ceil(100) - 1;
            let median = if n % 2 == 0 {
                (self.0[n / 2 - 1] + self.0[n / 2]) / 2
            } else {
                self.0[n / 2]
            };
            (median, self.0[k], n)
        })
    }
}

pub(crate) struct Benchmark {
    window: Range<i64>,
    begin: Option<(Instant, Option<Duration>)>,
    end: Option<(Instant, Option<Duration>)>,
    decoded: u64,
    overruns: u64,
    decode: Samples,
    output: Samples,
    worker: Samples,
    #[cfg(feature = "gpu-glow")]
    delivery: Delivery,
}

#[cfg(feature = "gpu-glow")]
#[derive(Default)]
struct Delivery {
    overwritten: u64,
    drawn: u64,
    last_drawn: Option<u64>,
    upload: Samples,
    mailbox_age: Samples,
}

/// Results from a completed playback timing window. These measure CPU work and software delivery,
/// not scan-out or GPU execution.
pub struct VideoBenchmark {
    window: Range<i64>,
    elapsed: Duration,
    cpu: Option<Duration>,
    decoded: u64,
    overruns: u64,
    stages: Vec<(&'static str, Option<(Duration, Duration, usize)>)>,
    gpu_delivery: Option<(u64, u64)>,
}

impl Benchmark {
    pub(crate) fn new(window: Range<i64>) -> Self {
        Self {
            window,
            begin: None,
            end: None,
            decoded: 0,
            overruns: 0,
            decode: Samples::default(),
            output: Samples::default(),
            worker: Samples::default(),
            #[cfg(feature = "gpu-glow")]
            delivery: Delivery::default(),
        }
    }

    pub(crate) fn observe_timestamp(&mut self, timestamp: Option<i64>) {
        let Some(ms) = timestamp else { return };
        if self.begin.is_none() && self.window.contains(&ms) {
            self.begin = Some((Instant::now(), process_cpu_time()));
        } else if self.begin.is_some() && self.end.is_none() && ms >= self.window.end {
            self.end = Some((Instant::now(), process_cpu_time()));
        }
    }

    fn includes(&self, timestamp: Option<i64>) -> bool {
        timestamp.is_some_and(|ms| self.window.contains(&ms))
    }

    pub(crate) fn worker(&mut self, timestamp: Option<i64>, decode: Duration, output: Duration) {
        if self.includes(timestamp) && self.end.is_none() {
            self.decoded += 1;
            self.overruns += u64::from(decode + output > FRAME_BUDGET_60HZ);
            self.decode.push(decode);
            self.output.push(output);
            self.worker.push(decode + output);
        }
    }

    #[cfg(feature = "gpu-glow")]
    pub(crate) fn overwritten(&mut self, stamp: crate::ffmpeg::FrameStamp) {
        if self.includes(stamp.media_ms) {
            self.delivery.overwritten += 1;
        }
    }

    #[cfg(feature = "gpu-glow")]
    pub(crate) fn uploaded(&mut self, stamp: crate::ffmpeg::FrameStamp, elapsed: Duration) {
        if self.includes(stamp.media_ms) {
            self.delivery.upload.push(elapsed);
            self.delivery
                .mailbox_age
                .push(stamp.published_at.elapsed().saturating_sub(elapsed));
        }
    }

    #[cfg(feature = "gpu-glow")]
    pub(crate) fn drawn(&mut self, stamp: crate::ffmpeg::FrameStamp) {
        if self.includes(stamp.media_ms) && self.delivery.last_drawn != Some(stamp.sequence) {
            self.delivery.drawn += 1;
            self.delivery.last_drawn = Some(stamp.sequence);
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.end.is_some()
    }

    pub(crate) fn report(self) -> Option<VideoBenchmark> {
        let (begin, cpu_begin) = self.begin?;
        let (end, cpu_end) = self.end?;
        let stages = vec![
            ("decode/demux", self.decode.summarize()),
            (
                "post-decode (CPU conversion + texture enqueue, or YUV validation + mailbox)",
                self.output.summarize(),
            ),
            ("worker through publication", self.worker.summarize()),
        ];
        #[cfg(feature = "gpu-glow")]
        let stages = stages
            .into_iter()
            .chain([
                (
                    "GL CPU upload-call time (not GPU execution)",
                    self.delivery.upload.summarize(),
                ),
                (
                    "mailbox age at upload",
                    self.delivery.mailbox_age.summarize(),
                ),
            ])
            .collect();
        Some(VideoBenchmark {
            window: self.window,
            elapsed: end.duration_since(begin),
            cpu: cpu_end
                .zip(cpu_begin)
                .and_then(|(end, begin)| end.checked_sub(begin)),
            decoded: self.decoded,
            overruns: self.overruns,
            stages,
            #[cfg(feature = "gpu-glow")]
            gpu_delivery: (self.delivery.drawn > 0 || self.delivery.overwritten > 0)
                .then_some((self.delivery.overwritten, self.delivery.drawn)),
            #[cfg(not(feature = "gpu-glow"))]
            gpu_delivery: None,
        })
    }
}

impl fmt::Display for VideoBenchmark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "media [{}, {}) ms; {:.3} s wall; {} decoded; {} worker intervals over 16.67 ms (60 fps budget)", self.window.start, self.window.end, self.elapsed.as_secs_f64(), self.decoded, self.overruns)?;
        match (self.cpu, self.elapsed.as_secs_f64()) {
            (Some(cpu), wall) if wall > 0.0 => writeln!(
                f,
                "process CPU: {:.1}% (100% = one core)",
                100.0 * cpu.as_secs_f64() / wall
            )?,
            _ => writeln!(f, "process CPU: unavailable")?,
        }
        for (name, sample) in &self.stages {
            if let Some((median, p95, n)) = sample {
                writeln!(
                    f,
                    "{name}: median {:.3} ms; p95 {:.3} ms; n={n}",
                    median.as_secs_f64() * 1000.0,
                    p95.as_secs_f64() * 1000.0
                )?;
            }
        }
        if let Some((overwritten, drawn)) = self.gpu_delivery {
            writeln!(
                f,
                "YUV mailbox superseded: {overwritten}; distinct YUV frames drawn: {drawn}"
            )?;
        }
        write!(
            f,
            "late/dropped presentations: unavailable (not inferred from draws or worker overruns)"
        )
    }
}

#[cfg(unix)]
fn process_cpu_time() -> Option<Duration> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes one rusage to this pointer on success.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let convert = |time: libc::timeval| {
        Duration::from_secs(time.tv_sec as u64) + Duration::from_micros(time.tv_usec as u64)
    };
    Some(convert(usage.ru_utime) + convert(usage.ru_stime))
}

#[cfg(not(unix))]
fn process_cpu_time() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_counts_inside_window_and_finishes_at_end() {
        let mut bench = Benchmark::new(5000..25000);
        for ms in [4999, 5000, 9000, 24999, 25000] {
            bench.observe_timestamp(Some(ms));
            bench.worker(Some(ms), Duration::from_millis(4), Duration::from_millis(3));
        }
        assert!(bench.finished());
        let report = bench.report().unwrap();
        assert_eq!(report.decoded, 3);
        assert_eq!(
            report.stages[2].1,
            Some((Duration::from_millis(7), Duration::from_millis(7), 3))
        );
    }
}
