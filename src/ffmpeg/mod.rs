use crate::ffmpeg_next as ffmpeg;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use egui::{ColorImage, TextureHandle, TextureOptions};
use ffmpeg::ffi::AV_TIME_BASE;
use ffmpeg::format::context::input::Input;
use ffmpeg::format::input;
use ffmpeg::media::Type;
use ffmpeg::{software, ChannelLayout};
use ffmpeg::{Rational, Rescale};
use parking_lot::Mutex;
use ringbuf::SharedRb;
use std::sync::Arc;
#[cfg(feature = "diagnostics")]
use std::time::Instant;
use std::time::UNIX_EPOCH;
use timer::{Guard, Timer};

#[cfg(feature = "from_bytes")]
use std::io::Write;
#[cfg(feature = "from_bytes")]
use tempfile::NamedTempFile;

mod audio;
mod controls;
mod decode;

pub use audio::{init_audio_device, AudioDevice, AudioDeviceCallback};
use audio::{AsFfmpegSample, AudioRegistration};
#[cfg(feature = "glow-yuv")]
use decode::fit_texture_side;
pub use decode::Streamer;
use decode::{convert_cpu, cpu_texture_extent, display_size, process_stream_state};

#[cfg(feature = "glow-yuv")]
mod glow_video;
#[cfg(feature = "diagnostics")]
mod playback_trace;
#[cfg(feature = "glow-yuv")]
mod video_frame;
#[cfg(feature = "diagnostics")]
mod video_metrics;
#[cfg(feature = "diagnostics")]
use playback_trace::{ms, PlaybackTrace};
#[cfg(feature = "glow-yuv")]
mod video_presentation;

#[cfg(feature = "glow-yuv")]
pub use glow_video::GlowVideoRenderer;
#[cfg(feature = "diagnostics")]
use video_metrics::Benchmark;
#[cfg(feature = "diagnostics")]
pub use video_metrics::VideoBenchmark;
#[cfg(feature = "glow-yuv")]
use video_presentation::{FrameStamp, GlowPresentation, Handoff, QueuedFrame};

#[cfg(feature = "diagnostics")]
type BenchState = Arc<Mutex<Option<Benchmark>>>;

fn format_duration(dur: Duration) -> String {
    let dt = match DateTime::<Utc>::from(UNIX_EPOCH).checked_add_signed(dur) {
        Some(dt) => dt,
        None => return "!!:!!:!!".to_string(),
    };
    if dt.format("%H").to_string().parse::<i64>().unwrap() > 0 {
        dt.format("%H:%M:%S").to_string()
    } else {
        dt.format("%M:%S").to_string()
    }
}

type AudioSampleProducer =
    ringbuf::Producer<f32, Arc<ringbuf::SharedRb<f32, Vec<std::mem::MaybeUninit<f32>>>>>;
/// The [`FfmpegPlayer`] processes and controls streams of video/audio. This is what you use to show a video file.
/// Initialize once, and use the [`FfmpegPlayer::ui`] or [`FfmpegPlayer::ui_at()`] functions to show the playback.
pub struct FfmpegPlayer {
    // Signal in-flight workers before removing their mixer stream or dropping the timers.
    _stop_on_drop: StopOnDrop,
    audio_registration: Option<AudioRegistration>,
    /// The video streamer of the player.
    pub video_streamer: Arc<Mutex<VideoStreamer>>,
    /// The audio streamer of the player. Won't exist unless [`FfmpegPlayer::with_audio`] is called and there exists
    /// a valid audio stream in the file.
    pub audio_streamer: Option<Arc<Mutex<AudioStreamer>>>,
    /// The state of the player.
    pub player_state: Cache<PlayerState>,
    /// The framerate of the video stream.
    pub framerate: f64,
    texture_options: TextureOptions,
    /// The CPU video texture (a small poster when GPU video is active).
    pub texture_handle: TextureHandle,
    #[cfg(feature = "glow-yuv")]
    glow: Option<GlowPresentation>,
    #[cfg(feature = "diagnostics")]
    benchmark: BenchState,
    #[cfg(feature = "diagnostics")]
    trace: PlaybackTrace,
    /// The height of the video stream.
    pub height: u32,
    /// The width of the video stream.
    pub width: u32,
    frame_timer: Timer,
    audio_timer: Timer,
    audio_thread: Option<Guard>,
    frame_thread: Option<Guard>,
    ctx_ref: egui::Context,
    /// Should the stream loop if it finishes?
    pub looping: bool,
    /// The volume of the audio stream.
    pub audio_volume: Cache<f32>,
    /// The maximum volume of the audio stream.
    pub max_audio_volume: f32,
    duration_ms: i64,
    last_seek_ms: Option<i64>,
    preseek_player_state: Option<PlayerState>,
    #[cfg(feature = "from_bytes")]
    temp_file: Option<NamedTempFile>,
    video_elapsed_ms: Cache<i64>,
    audio_elapsed_ms: Cache<i64>,
    input_path: String,
}

#[derive(PartialEq, Clone, Copy, Debug)]
/// The possible states of a [`FfmpegPlayer`].
pub enum PlayerState {
    /// No playback.
    Stopped,
    /// Streams have reached the end of the file.
    EndOfFile,
    /// User is seeking. Value is from `0` to `1` indicationg target location in the stream.
    Seeking(f32),
    /// Playback is paused.
    Paused,
    /// Playback is ongoing.
    Playing,
}

/// Streams video.
pub struct VideoStreamer {
    video_decoder: ffmpeg::decoder::Video,
    video_stream_index: usize,
    player_state: Cache<PlayerState>,
    input_context: Input,
    video_elapsed_ms: Cache<i64>,
    _audio_elapsed_ms: Cache<i64>,
    output_size: (u32, u32),
    #[cfg(feature = "diagnostics")]
    time_base: Rational,
    #[cfg(feature = "diagnostics")]
    first_timestamp: Option<i64>,
    seek_resume: Option<(f32, PlayerState)>,
    reported_output_error: bool,
    playback_error: Option<String>,
}

/// Streams audio.
pub struct AudioStreamer {
    _video_elapsed_ms: Cache<i64>,
    audio_elapsed_ms: Cache<i64>,
    audio_stream_index: usize,
    audio_decoder: ffmpeg::decoder::Audio,
    resampler: software::resampling::Context,
    audio_sample_producer: AudioSampleProducer,
    input_context: Input,
    player_state: Cache<PlayerState>,
}

#[derive(Clone)]
/// Just `Arc<Mutex<T>>` with a local cache.
pub struct Cache<T: Copy> {
    cached_value: T,
    override_value: Option<T>,
    raw_value: Arc<Mutex<T>>,
}

impl<T: Copy> Cache<T> {
    /// Set the value. Blocks the thread until it can aquire the mutex.
    pub fn set(&mut self, value: T) {
        self.cached_value = value;
        *self.raw_value.lock() = value
    }
    /// Get the value.
    /// Priority: Override value -> Try update attempt -> Cached value
    pub fn get(&mut self) -> T {
        self.override_value.unwrap_or(self.get_true())
    }
    /// Get the "true" value, ignoring override.
    /// Priority: Try update attempt -> Cached value
    pub fn get_true(&mut self) -> T {
        self.try_update_cache().unwrap_or(self.cached_value)
    }
    /// Updates the cache. Blocks the thread until it can aquire the mutex.
    pub fn update_cache(&mut self) {
        self.cached_value = *self.raw_value.lock();
    }
    /// Get the updated value. Blocks the thread until it can aquire the mutex.
    pub fn get_updated(&mut self) -> T {
        self.update_cache();
        self.cached_value
    }
    /// Attempt to update the cache by trying to lock the mutex. Returns the updated value as an [`Option`] if it succeeeds.
    pub fn try_update_cache(&mut self) -> Option<T> {
        if let Some(new_value) = self.raw_value.try_lock() {
            self.cached_value = *new_value;
            Some(self.cached_value)
        } else {
            None
        }
    }
    /// Make a new cache.
    pub fn new(value: T) -> Self {
        Self {
            override_value: None,
            cached_value: value,
            raw_value: Arc::new(Mutex::new(value)),
        }
    }
}

fn nominal_frame_period(framerate: f64) -> std::time::Duration {
    std::time::Duration::try_from_secs_f64(1.0 / framerate)
        .ok()
        .filter(|period| !period.is_zero())
        .unwrap_or(std::time::Duration::from_millis(33))
}

const AV_TIME_BASE_RATIONAL: Rational = Rational(1, AV_TIME_BASE);
const MILLISEC_TIME_BASE: Rational = Rational(1, 1000);

fn timestamp_to_millisec(timestamp: i64, time_base: Rational) -> i64 {
    timestamp.rescale(time_base, MILLISEC_TIME_BASE)
}

fn millisec_to_timestamp(millisec: i64, time_base: Rational) -> i64 {
    millisec.rescale(MILLISEC_TIME_BASE, time_base)
}

impl FfmpegPlayer {
    /// A formatted string for displaying the duration of the video stream.
    pub fn duration_text(&mut self) -> String {
        format!(
            "{} / {}",
            format_duration(Duration::milliseconds(self.video_elapsed_ms.get())),
            format_duration(Duration::milliseconds(self.duration_ms))
        )
    }
    fn reset_for_playback(&mut self, _wait_for_glow: bool) {
        {
            let mut stream = self.video_streamer.lock();
            stream.seek_resume = None;
            #[cfg(feature = "glow-yuv")]
            if let Some(glow) = &self.glow {
                let mut handoff = glow.handoff.lock();
                handoff.invalidate();
                if _wait_for_glow {
                    handoff.arm_startup();
                }
            }
            stream.reset(true);
        }
        if let Some(audio_decoder) = self.audio_streamer.as_mut() {
            audio_decoder.lock().reset(true);
        }
    }
    fn set_state(&mut self, new_state: PlayerState) {
        #[cfg(feature = "diagnostics")]
        if new_state != PlayerState::Playing {
            self.trace.suspend();
        }
        if matches!(new_state, PlayerState::Stopped | PlayerState::Seeking(_))
            && new_state != self.player_state.get_updated()
        {
            {
                let mut stream = self.video_streamer.lock();
                stream.seek_resume = None;
                #[cfg(feature = "glow-yuv")]
                if let Some(glow) = &self.glow {
                    glow.handoff.lock().invalidate();
                }
                self.player_state.set(new_state);
            }
            #[cfg(feature = "glow-yuv")]
            if let (PlayerState::Stopped, Some(glow)) = (new_state, &self.glow) {
                glow.slot.release();
            }
        } else {
            self.player_state.set(new_state);
        }
    }

    fn finish_seek(&mut self) {
        let resume = self
            .preseek_player_state
            .take()
            .unwrap_or(PlayerState::Playing);
        let mut stream = self.video_streamer.lock();
        if let PlayerState::Seeking(target) = self.player_state.get_updated() {
            // Keep the final target active until the video timer has handled it, even if the
            // pointer was released before the next tick.
            stream.seek_resume = Some((target, resume));
        }
    }
    /// The elapsed video position in seconds.
    pub fn position(&mut self) -> f64 {
        self.video_elapsed_ms.get_true() as f64 / 1000.0
    }

    /// Seek an active player to a position in seconds, preserving play or pause.
    pub fn seek(&mut self, seconds: f64) -> bool {
        let resume = self.player_state.get_updated();
        if !seconds.is_finite()
            || self.duration_ms <= 0
            || !matches!(resume, PlayerState::Playing | PlayerState::Paused)
        {
            return false;
        }
        let target_ms = (seconds * 1000.0).clamp(0.0, self.duration_ms as f64);
        self.preseek_player_state = Some(resume);
        self.set_state(PlayerState::Seeking(
            (target_ms / self.duration_ms as f64) as f32,
        ));
        self.last_seek_ms = Some(target_ms as i64);
        self.finish_seek();
        true
    }

    /// Pause the stream.
    pub fn pause(&mut self) {
        self.set_state(PlayerState::Paused)
    }
    /// Unpause the stream.
    pub fn unpause(&mut self) {
        #[cfg(feature = "diagnostics")]
        if self.trace.enabled() && self.player_state.get_updated() == PlayerState::Paused {
            let now = Instant::now();
            self.trace
                .begin("resume", now, now, self.framerate, self.uses_gpu());
        }
        self.set_state(PlayerState::Playing);
    }
    /// Stop the stream.
    pub fn stop(&mut self) {
        self.set_state(PlayerState::Stopped);
        self.frame_thread = None;
        self.audio_thread = None;
    }
    fn duration_frac(&mut self) -> f32 {
        self.video_elapsed_ms.get() as f32 / self.duration_ms as f32
    }
    fn spawn_timers(&mut self) {
        let mut texture_handle = self.texture_handle.clone();
        let texture_options = self.texture_options.clone();
        let ctx = self.ctx_ref.clone();
        let stream_decoder = Arc::clone(&self.video_streamer);
        // Whole-millisecond ticks make 24 fps play at 24.39 fps, and 60 at 62.5.
        let wait_duration = Duration::from_std(nominal_frame_period(self.framerate))
            .unwrap_or_else(|_| Duration::milliseconds(33));
        let duration_ms = self.duration_ms;
        #[cfg(feature = "diagnostics")]
        let benchmark = self.benchmark.clone();
        #[cfg(feature = "diagnostics")]
        let trace = self.trace.clone();
        #[cfg(feature = "diagnostics")]
        let fps = self.framerate;
        #[cfg(feature = "glow-yuv")]
        let handoff = self.glow.as_ref().map(|glow| glow.handoff.clone());
        let frame_timer_guard = self.frame_timer.schedule_repeating(wait_duration, move || {
            let mut decoder = stream_decoder.lock();
            #[cfg(feature = "glow-yuv")]
            if let Some(handoff) = &handoff {
                decoder.apply_glow_failure(handoff, &mut texture_handle, texture_options, &ctx);
                if handoff.lock().blocks_decode() {
                    return;
                }
            }
            #[cfg(feature = "diagnostics")]
            let started = Instant::now();
            #[cfg(feature = "diagnostics")]
            let mut observation = None;
            #[cfg(feature = "diagnostics")]
            let trace_playing =
                trace.enabled() && decoder.player_state.get_true() == PlayerState::Playing;
            let result = process_stream_state(
                &mut *decoder,
                duration_ms,
                true,
                VideoStreamer::next_decoded_frame,
                |decoder, frame| {
                    #[cfg(feature = "diagnostics")]
                    let decoded_at = Instant::now();
                    #[cfg(feature = "diagnostics")]
                    let media_ms = decoder.media_timestamp(&frame);
                    #[cfg(feature = "diagnostics")]
                    if let Some(bench) = benchmark.lock().as_mut() {
                        bench.observe_timestamp(media_ms);
                    }
                    #[cfg(feature = "glow-yuv")]
                    let result = if let Some(handoff) = &handoff {
                        decoder.publish_glow(
                            handoff,
                            frame,
                            #[cfg(feature = "diagnostics")]
                            media_ms,
                            #[cfg(feature = "diagnostics")]
                            &benchmark,
                            #[cfg(feature = "diagnostics")]
                            &trace,
                        )
                    } else {
                        Some(frame)
                    };
                    #[cfg(not(feature = "glow-yuv"))]
                    let result = Some(frame);
                    if let Some(frame) = result {
                        decoder.publish_cpu(frame, &mut texture_handle, texture_options, &ctx);
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        let published_at = Instant::now();
                        let output = published_at - decoded_at;
                        if let Some(bench) = benchmark.lock().as_mut() {
                            bench.worker(media_ms, decoded_at - started, output);
                        }
                        if trace_playing {
                            observation =
                                Some((published_at, media_ms, decoded_at - started, output));
                        }
                    }
                },
            );
            if let Err(error) = result {
                if error.downcast_ref::<ffmpeg::Error>() != Some(&ffmpeg::Error::Eof) {
                    decoder
                        .playback_error
                        .get_or_insert_with(|| error.to_string());
                }
            }
            if let Some((target, resume)) = decoder.seek_resume.take() {
                if decoder.player_state.get_updated() == PlayerState::Seeking(target) {
                    #[cfg(feature = "diagnostics")]
                    if trace.enabled() && resume == PlayerState::Playing {
                        #[cfg(feature = "glow-yuv")]
                        let gpu = handoff
                            .as_ref()
                            .is_some_and(|handoff| handoff.lock().enabled());
                        #[cfg(not(feature = "glow-yuv"))]
                        let gpu = false;
                        let now = Instant::now();
                        trace.begin("after seek", now, now, fps, gpu);
                    }
                    decoder.player_state.set(resume);
                }
            }
            drop(decoder);
            #[cfg(feature = "diagnostics")]
            if let Some((now, media_ms, decode, output)) = observation {
                trace.worker(now, media_ms, decode, output);
            }
            ctx.request_repaint();
        });
        self.frame_thread = Some(frame_timer_guard);
        self.start_audio_if_ready();
    }

    /// Take a reported FFmpeg video decode, seek, or texture upload error.
    pub fn take_error(&mut self) -> Option<String> {
        self.video_streamer.lock().playback_error.take()
    }

    fn start_audio_if_ready(&mut self) {
        if self.frame_thread.is_none()
            || self.audio_thread.is_some()
            || !matches!(
                self.player_state.get_updated(),
                PlayerState::Playing | PlayerState::Seeking(_)
            )
        {
            return;
        }
        #[cfg(feature = "glow-yuv")]
        if let Some(glow) = &self.glow {
            if !glow.handoff.lock().audio_ready() {
                return;
            }
        }
        if let Some(audio_decoder) = self.audio_streamer.as_ref() {
            let duration_ms = self.duration_ms;
            let audio_decoder = Arc::clone(&audio_decoder);
            let audio_timer_guard =
                self.audio_timer
                    .schedule_repeating(Duration::zero(), move || {
                        audio_decoder
                            .lock()
                            .process_state(duration_ms, false, |_| {});
                    });
            self.audio_thread = Some(audio_timer_guard);
        }
        #[cfg(feature = "glow-yuv")]
        if let Some(glow) = &self.glow {
            // Give audio and continued video decoding the same startup boundary.
            // Also release the gate for video-only clips.
            glow.handoff.lock().release_startup();
        }
    }
    /// Start the stream.
    pub fn start(&mut self) {
        #[cfg(feature = "diagnostics")]
        let started = Instant::now();
        #[cfg(feature = "diagnostics")]
        self.trace.suspend();
        self.frame_thread = None;
        self.audio_thread = None;
        self.reset_for_playback(true);
        #[cfg(feature = "diagnostics")]
        if self.trace.enabled() {
            self.trace.begin(
                "start",
                started,
                Instant::now(),
                self.framerate,
                self.uses_gpu(),
            );
        }
        self.spawn_timers();
    }

    fn process_state(&mut self) {
        let mut reset_stream = false;
        let video_elapsed_ms = self.video_elapsed_ms.get();
        if self.last_seek_ms.is_some() {
            let last_seek_ms = *self.last_seek_ms.as_ref().unwrap();
            if self.video_elapsed_ms.get_true() > last_seek_ms || video_elapsed_ms == 0 {
                self.video_elapsed_ms.override_value = None;
                self.last_seek_ms = None;
            } else {
                self.video_elapsed_ms.override_value = Some(last_seek_ms);
            }
        } else {
            self.video_elapsed_ms.override_value = None;
        }

        match self.player_state.get_updated() {
            PlayerState::EndOfFile => {
                #[cfg(feature = "glow-yuv")]
                if self
                    .glow
                    .as_ref()
                    .is_some_and(|glow| glow.handoff.lock().waiting_for_first_draw())
                {
                    // Some decoders emit the first frame only while draining at EOF.
                    // Do not discard it by stopping or looping before it can be drawn.
                    return;
                }
                if self.looping {
                    reset_stream = true;
                } else {
                    self.stop();
                }
            }
            PlayerState::Stopped => {
                self.frame_thread = None;
                self.audio_thread = None;
            }
            _ => (),
        }

        if reset_stream {
            self.reset_for_playback(false);
        }
        #[cfg(feature = "glow-yuv")]
        if let Some(glow) = &self.glow {
            let (enabled, extent) = {
                let state = glow.handoff.lock();
                (state.enabled(), state.display_size())
            };
            if let Some((width, height)) = extent {
                self.width = width;
                self.height = height;
            }
            if !enabled {
                // A paint failure can happen while stopped or paused, with no subsequent decode.
                self.video_streamer.lock().apply_glow_failure(
                    &glow.handoff,
                    &mut self.texture_handle,
                    self.texture_options,
                    &self.ctx_ref,
                );
                self.glow = None;
            }
        }
        self.start_audio_if_ready();
    }

    /// Whether the player is using the Glow YUV path rather than CPU video.
    pub fn uses_gpu(&self) -> bool {
        #[cfg(feature = "glow-yuv")]
        if let Some(glow) = &self.glow {
            return glow.handoff.lock().enabled();
        }
        false
    }

    #[cfg(feature = "diagnostics")]
    /// Begin collecting benchmark samples for a range of presentation timestamps in milliseconds.
    /// Call after construction and before playback. The range is relative to the video stream start.
    pub fn enable_benchmark(&mut self, window: std::ops::Range<i64>) {
        *self.benchmark.lock() = Some(Benchmark::new(window));
    }

    #[cfg(feature = "diagnostics")]
    /// Take the benchmark report once playback reaches the end of the measurement window.
    pub fn take_benchmark(&mut self) -> Option<VideoBenchmark> {
        let finished = {
            let mut benchmark = self.benchmark.lock();
            if !benchmark.as_ref().is_some_and(Benchmark::finished) {
                return None;
            }
            benchmark.take()?
        };
        finished.report()
    }

    #[cfg(feature = "from_bytes")]
    /// Create a new [`FfmpegPlayer`] from input bytes, using the same renderer selection as [`Self::new`].
    pub fn new_from_bytes(ctx: &egui::Context, input_bytes: &[u8]) -> Result<Self> {
        Self::from_bytes_with(input_bytes, |path| Self::new(ctx, path))
    }

    #[cfg(all(feature = "from_bytes", feature = "glow-yuv"))]
    /// Create a byte-fed player using the host's Glow renderer; keep the backing file for audio.
    pub fn new_from_bytes_glow(
        ctx: &egui::Context,
        input_bytes: &[u8],
        renderer: &GlowVideoRenderer,
    ) -> Result<Self> {
        Self::from_bytes_with(input_bytes, |path| Self::new_glow(ctx, path, renderer))
    }

    #[cfg(feature = "from_bytes")]
    fn from_bytes_with(
        input_bytes: &[u8],
        open: impl FnOnce(&String) -> Result<Self>,
    ) -> Result<Self> {
        #[cfg(feature = "diagnostics")]
        let started = Instant::now();
        let mut file = tempfile::Builder::new().tempfile()?;
        file.write_all(input_bytes)?;
        #[cfg(feature = "diagnostics")]
        let copied = started.elapsed();
        let path = file.path().to_string_lossy().into_owned();
        let mut player = open(&path)?;
        player.temp_file = Some(file);
        #[cfg(feature = "diagnostics")]
        player.trace.log(format_args!(
            "byte input tempfile: bytes={} wall_ms={:.2}",
            input_bytes.len(),
            ms(copied)
        ));
        Ok(player)
    }

    /// Initializes the audio stream (if there is one), required for making a [`FfmpegPlayer`] output audio.
    pub fn with_audio(mut self, audio_device: &mut AudioDevice) -> Result<Self> {
        #[cfg(feature = "diagnostics")]
        let started = Instant::now();
        let audio_input_context = input(&self.input_path)?;
        let audio_stream = audio_input_context.streams().best(Type::Audio);

        let audio_streamer = if let Some(audio_stream) = audio_stream.as_ref() {
            let audio_stream_index = audio_stream.index();
            let audio_context =
                ffmpeg::codec::context::Context::from_parameters(audio_stream.parameters())?;
            let audio_decoder = audio_context.decoder().audio()?;
            let audio_sample_buffer =
                SharedRb::<f32, Vec<_>>::new(audio_device.spec().size as usize);
            let (audio_sample_producer, audio_sample_consumer) = audio_sample_buffer.split();
            let audio_resampler = ffmpeg::software::resampling::context::Context::get(
                audio_decoder.format(),
                audio_decoder.channel_layout(),
                audio_decoder.rate(),
                audio_device.spec().format.to_sample(),
                ChannelLayout::STEREO,
                audio_device.spec().freq as u32,
            )?;

            let registration = audio_device
                .lock()
                .register(audio_sample_consumer, self.audio_volume.clone());
            self.audio_registration = Some(registration);

            audio_device.resume();
            Some(AudioStreamer {
                player_state: self.player_state.clone(),
                _video_elapsed_ms: self.video_elapsed_ms.clone(),
                audio_elapsed_ms: self.audio_elapsed_ms.clone(),
                audio_sample_producer,
                input_context: audio_input_context,
                audio_decoder,
                audio_stream_index,
                resampler: audio_resampler,
            })
        } else {
            self.audio_registration = None;
            None
        };
        self.audio_streamer = audio_streamer.map(|s| Arc::new(Mutex::new(s)));
        #[cfg(feature = "diagnostics")]
        self.trace.log(format_args!(
            "audio setup: has_audio={} wall_ms={:.2}",
            self.audio_streamer.is_some(),
            ms(started.elapsed())
        ));
        Ok(self)
    }

    /// Create a new [`FfmpegPlayer`]. Uses CPU video unless a Glow renderer has been
    /// installed on this egui context via `GlowVideoRenderer::install`.
    pub fn new(ctx: &egui::Context, input_path: &String) -> Result<Self> {
        #[cfg(feature = "glow-yuv")]
        let renderer = GlowVideoRenderer::for_context(ctx);
        Self::open(
            ctx,
            input_path,
            #[cfg(feature = "glow-yuv")]
            renderer.as_ref(),
        )
    }

    #[cfg(feature = "glow-yuv")]
    /// Create a player with opt-in GPU video on the host's current Glow backend.
    pub fn new_glow(
        ctx: &egui::Context,
        input_path: &String,
        renderer: &GlowVideoRenderer,
    ) -> Result<Self> {
        Self::open(ctx, input_path, Some(renderer))
    }

    fn open(
        ctx: &egui::Context,
        input_path: &String,
        #[cfg(feature = "glow-yuv")] renderer: Option<&GlowVideoRenderer>,
    ) -> Result<Self> {
        #[cfg(feature = "diagnostics")]
        let started = Instant::now();
        #[cfg(feature = "diagnostics")]
        let trace = PlaybackTrace::new();
        let input_context = input(input_path)?;
        let video_stream = input_context
            .streams()
            .best(Type::Video)
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let video_stream_index = video_stream.index();
        #[cfg(feature = "diagnostics")]
        let time_base = video_stream.time_base();
        #[cfg(feature = "diagnostics")]
        let first_timestamp =
            Some(video_stream.start_time()).filter(|ts| *ts != ffmpeg::ffi::AV_NOPTS_VALUE);
        let max_audio_volume = 1.;

        let audio_volume = Cache::new(max_audio_volume / 2.);

        let video_elapsed_ms = Cache::new(0);
        let audio_elapsed_ms = Cache::new(0);
        let player_state = Cache::new(PlayerState::Stopped);

        let video_context =
            ffmpeg::codec::context::Context::from_parameters(video_stream.parameters())?;
        let video_decoder = video_context.decoder().video()?;
        #[cfg(feature = "diagnostics")]
        let opened = started.elapsed();
        let framerate = (video_stream.avg_frame_rate().numerator() as f64)
            / video_stream.avg_frame_rate().denominator() as f64;

        let (width, height) = display_size(
            video_decoder.width(),
            video_decoder.height(),
            video_decoder.aspect_ratio(),
        );

        let duration_ms = timestamp_to_millisec(input_context.duration(), AV_TIME_BASE_RATIONAL); // in sec
        let stream_decoder = VideoStreamer {
            video_decoder,
            video_stream_index,
            _audio_elapsed_ms: audio_elapsed_ms.clone(),
            video_elapsed_ms: video_elapsed_ms.clone(),
            input_context,
            player_state: player_state.clone(),
            output_size: (width, height),
            #[cfg(feature = "diagnostics")]
            time_base,
            #[cfg(feature = "diagnostics")]
            first_timestamp,
            seek_resume: None,
            reported_output_error: false,
            playback_error: None,
        };
        let texture_options = TextureOptions::LINEAR;
        let texture_handle = ctx.load_texture("vidstream", ColorImage::example(), texture_options);
        let mut streamer = Self {
            _stop_on_drop: StopOnDrop(player_state.clone()),
            audio_registration: None,
            input_path: input_path.clone(),
            audio_streamer: None,
            video_streamer: Arc::new(Mutex::new(stream_decoder)),
            texture_options,
            framerate,
            frame_timer: Timer::new(),
            audio_timer: Timer::new(),
            preseek_player_state: None,
            frame_thread: None,
            audio_thread: None,
            texture_handle,
            #[cfg(feature = "glow-yuv")]
            glow: renderer.map(GlowPresentation::new),
            #[cfg(feature = "diagnostics")]
            benchmark: Arc::new(Mutex::new(None)),
            #[cfg(feature = "diagnostics")]
            trace,
            player_state,
            video_elapsed_ms,
            audio_elapsed_ms,
            width,
            last_seek_ms: None,
            duration_ms,
            audio_volume,
            max_audio_volume,
            looping: true,
            height,
            ctx_ref: ctx.clone(),
            #[cfg(feature = "from_bytes")]
            temp_file: None,
        };

        streamer.prime()?;
        #[cfg(feature = "diagnostics")]
        if streamer.trace.enabled() {
            let mode = if streamer.uses_gpu() {
                "glow-gpu"
            } else {
                "cpu"
            };
            streamer.trace.log(format_args!("loaded: mode={mode} display={width}x{height} nominal_fps={framerate:.2} open_probe_decoder_ms={:.2} load_wall_ms={:.2}", ms(opened), ms(started.elapsed())));
        }
        Ok(streamer)
    }

    fn prime(&mut self) -> Result<()> {
        let mut decoder = self.video_streamer.lock();
        #[cfg(feature = "diagnostics")]
        let started = Instant::now();
        let frame = decoder.next_decoded_frame()?;
        #[cfg(feature = "diagnostics")]
        let decoded_at = Instant::now();
        #[cfg(feature = "diagnostics")]
        let _ = decoder.media_timestamp(&frame);
        let output_size = cpu_texture_extent(&self.ctx_ref, decoder.output_size)?;
        #[cfg(feature = "glow-yuv")]
        let (frame, output_size) = if let Some(glow) = &self.glow {
            let mut state = glow.handoff.lock();
            match video_frame::YuvFrame::new(frame, state.max_texture_size) {
                Ok(valid) => {
                    // Stopped/cache entries need only a poster, not three full-size textures.
                    (valid.into_video(), fit_texture_side(output_size, 360))
                }
                Err((frame, reason)) => {
                    state.disable(&reason);
                    (frame, fit_texture_side(output_size, state.max_texture_size))
                }
            }
        } else {
            (frame, output_size)
        };
        let image = convert_cpu(&frame, output_size)?;
        self.texture_handle.set(image, self.texture_options);
        #[cfg(feature = "diagnostics")]
        self.trace.log(format_args!(
            "poster primed: first_decode_ms={:.2} poster_prepare_ms={:.2}",
            ms(decoded_at - started),
            ms(decoded_at.elapsed())
        ));
        Ok(())
    }
}

struct StopOnDrop(Cache<PlayerState>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.set(PlayerState::Stopped);
    }
}

#[cfg(test)]
#[test]
fn nominal_frame_period_preserves_fractional_milliseconds() {
    for fps in [24.0, 60.0] {
        let second = nominal_frame_period(fps) * fps as u32;
        assert!((second.as_secs_f64() - 1.0).abs() < 0.000_001);
    }
    assert_eq!(
        nominal_frame_period(0.0),
        std::time::Duration::from_millis(33)
    );
}
