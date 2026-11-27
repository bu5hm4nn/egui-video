#![warn(missing_docs)]
//! egui-video
//! video playback library for [`egui`]
//!
extern crate ffmpeg_next as ffmpeg;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use egui::{
    vec2, Align2, Color32, ColorImage, FontId, Image, Rect, Response, Rounding, Sense,
    TextureHandle, TextureOptions, Ui,
};
use ffmpeg::ffi::AV_TIME_BASE;
use ffmpeg::format::context::input::Input;
use ffmpeg::format::{input, Pixel};
use ffmpeg::frame::Audio;
use ffmpeg::media::Type;
use ffmpeg::util::frame::video::Video;
use ffmpeg::{rescale, Rational, Rescale};
use ffmpeg::{software, ChannelLayout};
use parking_lot::Mutex;
use ringbuf::SharedRb;
use sdl2::audio::{self, AudioCallback, AudioFormat, AudioSpecDesired};
use std::sync::{Arc, Weak};
#[cfg(feature = "diagnostics")]
use std::time::Instant;
use std::time::UNIX_EPOCH;
use timer::{Guard, Timer};

#[cfg(feature = "from_bytes")]
use std::io::Write;
#[cfg(feature = "from_bytes")]
use tempfile::NamedTempFile;

#[cfg(feature = "gpu-glow")]
mod glow_video;
#[cfg(feature = "diagnostics")]
mod playback_trace;
#[cfg(feature = "gpu-glow")]
mod video_frame;
#[cfg(feature = "diagnostics")]
mod video_metrics;
#[cfg(feature = "diagnostics")]
use playback_trace::{ms, PlaybackTrace};
#[cfg(feature = "gpu-glow")]
mod video_presentation;

#[cfg(feature = "gpu-glow")]
pub use glow_video::GlowVideoRenderer;
#[cfg(feature = "diagnostics")]
use video_metrics::Benchmark;
#[cfg(feature = "diagnostics")]
pub use video_metrics::VideoBenchmark;
#[cfg(feature = "gpu-glow")]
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

/// The playback device. Needs to be initialized (and kept alive!) for use by a [`Player`].
pub type AudioDevice = audio::AudioDevice<AudioDeviceCallback>;

type AudioSampleProducer =
    ringbuf::Producer<f32, Arc<ringbuf::SharedRb<f32, Vec<std::mem::MaybeUninit<f32>>>>>;
type AudioSampleConsumer =
    ringbuf::Consumer<f32, Arc<ringbuf::SharedRb<f32, Vec<std::mem::MaybeUninit<f32>>>>>;

/// The [`Player`] processes and controls streams of video/audio. This is what you use to show a video file.
/// Initialize once, and use the [`Player::ui`] or [`Player::ui_at()`] functions to show the playback.
pub struct Player {
    // Signal in-flight workers before removing their mixer stream or dropping the timers.
    _stop_on_drop: StopOnDrop,
    audio_registration: Option<AudioRegistration>,
    /// The video streamer of the player.
    pub video_streamer: Arc<Mutex<VideoStreamer>>,
    /// The audio streamer of the player. Won't exist unless [`Player::with_audio`] is called and there exists
    /// a valid audio stream in the file.
    pub audio_streamer: Option<Arc<Mutex<AudioStreamer>>>,
    /// The state of the player.
    pub player_state: Cache<PlayerState>,
    /// The framerate of the video stream.
    pub framerate: f64,
    texture_options: TextureOptions,
    /// The CPU video texture (a small poster when GPU video is active).
    pub texture_handle: TextureHandle,
    #[cfg(feature = "gpu-glow")]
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
/// The possible states of a [`Player`].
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

impl Player {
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
            #[cfg(feature = "gpu-glow")]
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
                #[cfg(feature = "gpu-glow")]
                if let Some(glow) = &self.glow {
                    glow.handoff.lock().invalidate();
                }
                self.player_state.set(new_state);
            }
            #[cfg(feature = "gpu-glow")]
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
        #[cfg(feature = "gpu-glow")]
        let handoff = self.glow.as_ref().map(|glow| glow.handoff.clone());
        let frame_timer_guard = self.frame_timer.schedule_repeating(wait_duration, move || {
            let mut decoder = stream_decoder.lock();
            #[cfg(feature = "gpu-glow")]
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
            process_stream_state(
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
                    #[cfg(feature = "gpu-glow")]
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
                    #[cfg(not(feature = "gpu-glow"))]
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
            if let Some((target, resume)) = decoder.seek_resume.take() {
                if decoder.player_state.get_updated() == PlayerState::Seeking(target) {
                    #[cfg(feature = "diagnostics")]
                    if trace.enabled() && resume == PlayerState::Playing {
                        #[cfg(feature = "gpu-glow")]
                        let gpu = handoff
                            .as_ref()
                            .is_some_and(|handoff| handoff.lock().enabled());
                        #[cfg(not(feature = "gpu-glow"))]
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
        #[cfg(feature = "gpu-glow")]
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
        #[cfg(feature = "gpu-glow")]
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
                #[cfg(feature = "gpu-glow")]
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
        #[cfg(feature = "gpu-glow")]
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
        #[cfg(feature = "gpu-glow")]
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

    fn video_image(&self, size: egui::Vec2) -> Image<'static> {
        let source = egui::load::SizedTexture::new(
            self.texture_handle.id(),
            vec2(self.width as f32, self.height as f32),
        );
        #[cfg(feature = "gpu-glow")]
        let tint = if let Some(glow) = &self.glow {
            // Keep the poster for the first paint and for stopped/evicted entries, without
            // filling the video rect twice per frame during steady-state GPU playback.
            let tint = if glow.has_image() && self.player_state.cached_value != PlayerState::Stopped
            {
                Color32::TRANSPARENT
            } else {
                Color32::WHITE
            };
            tint
        } else {
            Color32::WHITE
        };
        let image = Image::from_texture(source)
            .max_size(size)
            .maintain_aspect_ratio(true)
            .sense(Sense::click());
        #[cfg(feature = "gpu-glow")]
        let image = image.tint(tint);
        image
    }

    fn draw_video(&self, ui: &Ui, response: &Response) {
        #[cfg(feature = "gpu-glow")]
        if let Some(glow) = &self.glow {
            let state = self.player_state.cached_value;
            if self.uses_gpu() && state != PlayerState::Stopped && ui.is_rect_visible(response.rect)
            {
                if state == PlayerState::Playing {
                    // Keep the owning viewport ticking even when a worker wakeup is
                    // coalesced. The worker still requests an immediate repaint on publish.
                    ui.ctx()
                        .request_repaint_after(nominal_frame_period(self.framerate));
                }
                glow.paint(
                    ui.painter(),
                    response.rect,
                    #[cfg(feature = "diagnostics")]
                    &self.benchmark,
                    #[cfg(feature = "diagnostics")]
                    &self.trace,
                );
            }
        }
        #[cfg(not(feature = "gpu-glow"))]
        let _ = (ui, response);
    }

    /// Draw the player's ui.
    pub fn ui(&mut self, ui: &mut Ui, size: [f32; 2]) -> egui::Response {
        self.process_state();
        let response = ui.add(self.video_image(size.into()));
        self.draw_video(ui, &response);
        self.render_ui(ui, &response);
        response
    }

    /// Draw the player's ui with a specific rect.
    pub fn ui_at(&mut self, ui: &mut Ui, rect: Rect) -> egui::Response {
        self.process_state();
        let response = ui.put(rect, self.video_image(rect.size()));
        self.draw_video(ui, &response);
        self.render_ui(ui, &response);
        response
    }

    fn toggle_playback(&mut self) {
        match self.player_state.get() {
            PlayerState::Stopped | PlayerState::EndOfFile => self.start(),
            PlayerState::Paused => self.unpause(),
            PlayerState::Playing => self.pause(),
            PlayerState::Seeking(_) => (),
        }
    }

    fn render_ui(&mut self, ui: &mut Ui, playback_response: &Response) -> Option<Rect> {
        use egui::PointerButton::Primary;

        if playback_response.clicked() {
            self.toggle_playback();
        }
        let hovered = ui.rect_contains_pointer(playback_response.rect);
        let currently_seeking = matches!(self.player_state.get(), PlayerState::Seeking(_));
        let is_stopped = matches!(self.player_state.get(), PlayerState::Stopped);
        let is_paused = matches!(self.player_state.get(), PlayerState::Paused);
        let seekbar_anim_frac = ui.ctx().animate_bool_with_time(
            playback_response.id.with("seekbar_anim"),
            hovered || currently_seeking || is_paused || is_stopped,
            0.2,
        );

        let seekbar_width_offset = 20.;
        let fullseekbar_width = playback_response.rect.width() - seekbar_width_offset;
        if seekbar_anim_frac > 0. && fullseekbar_width > 0. {
            let seekbar_width = if let PlayerState::Seeking(h) = self.player_state.get() {
                fullseekbar_width * h
            } else {
                fullseekbar_width * self.duration_frac()
            };
            let seekbar_offset = 20.;
            let seekbar_pos = playback_response.rect.left_bottom()
                + vec2(seekbar_width_offset / 2., -seekbar_offset);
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
                    if is_stopped {
                        self.start();
                    }
                    if !currently_seeking {
                        self.preseek_player_state = Some(self.player_state.get_updated());
                    }
                    self.set_state(PlayerState::Seeking(seek_frac));
                    self.last_seek_ms = Some((seek_frac as f64 * self.duration_ms as f64) as i64);
                    seekbar_rect.set_right(fullseekbar_rect.left() + seek_frac * fullseekbar_width);
                }
            }
            if !primary_down
                && (seek_released || currently_seeking && self.preseek_player_state.is_some())
            {
                self.finish_seek();
            }
            let text_color = Color32::WHITE.linear_multiply(seekbar_anim_frac);

            let pause_icon = if is_paused || is_stopped {
                "▶"
            } else if currently_seeking {
                "↔"
            } else {
                "⏸"
            };
            let audio_volume_frac = self.audio_volume.get() / self.max_audio_volume;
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
            let shadow_mesh = shadow.as_shape(shadow_rect, Rounding::ZERO);

            let fullseekbar_color = Color32::GRAY.linear_multiply(seekbar_anim_frac);
            let seekbar_color = Color32::WHITE.linear_multiply(seekbar_anim_frac);

            ui.painter().add(shadow_mesh);

            ui.painter().rect_filled(
                fullseekbar_rect,
                Rounding::ZERO,
                fullseekbar_color.linear_multiply(0.5),
            );
            ui.painter()
                .rect_filled(seekbar_rect, Rounding::ZERO, seekbar_color);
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
                self.toggle_playback();
            }

            ui.painter().text(
                duration_text_pos,
                Align2::LEFT_BOTTOM,
                self.duration_text(),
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

            if self.audio_streamer.is_some() {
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
                    if self.audio_volume.get() != 0. {
                        self.audio_volume.set(0.)
                    } else {
                        self.audio_volume.set(self.max_audio_volume / 2.)
                    }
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
                let sound_slider_bg_color = Color32::from_black_alpha(sound_slider_opacity)
                    .linear_multiply(sound_anim_frac);
                let sound_bar_color = Color32::from_white_alpha(sound_slider_opacity)
                    .linear_multiply(sound_anim_frac);
                let mut sound_bar_rect = sound_slider_rect;
                sound_bar_rect.set_top(
                    sound_bar_rect.bottom()
                        - (self.audio_volume.get() / self.max_audio_volume)
                            * sound_bar_rect.height(),
                );

                ui.painter().rect_filled(
                    sound_slider_rect,
                    Rounding::same(5),
                    sound_slider_bg_color,
                );

                ui.painter()
                    .rect_filled(sound_bar_rect, Rounding::same(5), sound_bar_color);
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
                            self.audio_volume.set(sound_frac * self.max_audio_volume);
                        }
                    }
                }
            }

            Some(seekbar_interact_rect)
        } else {
            None
        }
    }

    #[cfg(feature = "from_bytes")]
    /// Create a new [`Player`] from input bytes, using the same renderer selection as [`Self::new`].
    pub fn new_from_bytes(ctx: &egui::Context, input_bytes: &[u8]) -> Result<Self> {
        Self::from_bytes_with(input_bytes, |path| Self::new(ctx, path))
    }

    #[cfg(all(feature = "from_bytes", feature = "gpu-glow"))]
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

    /// Initializes the audio stream (if there is one), required for making a [`Player`] output audio.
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

    /// Create a new [`Player`]. Uses CPU video unless a Glow renderer has been
    /// installed on this egui context via `GlowVideoRenderer::install`.
    pub fn new(ctx: &egui::Context, input_path: &String) -> Result<Self> {
        #[cfg(feature = "gpu-glow")]
        let renderer = GlowVideoRenderer::for_context(ctx);
        Self::open(
            ctx,
            input_path,
            #[cfg(feature = "gpu-glow")]
            renderer.as_ref(),
        )
    }

    #[cfg(feature = "gpu-glow")]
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
        #[cfg(feature = "gpu-glow")] renderer: Option<&GlowVideoRenderer>,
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
            #[cfg(feature = "gpu-glow")]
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
        #[cfg(feature = "gpu-glow")]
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

fn process_stream_state<S: Streamer + ?Sized, T>(
    stream: &mut S,
    duration_ms: i64,
    seek_preview: bool,
    pull: impl FnOnce(&mut S) -> Result<T>,
    apply: impl FnOnce(&mut S, T),
) {
    match stream.player_state().get() {
        PlayerState::Playing => (),
        PlayerState::Seeking(seek_frac) => {
            let target_ms = (seek_frac as f64 * duration_ms as f64) as i64;
            let seeking_forward = target_ms > stream.elapsed_ms().get();
            let target_ts = millisec_to_timestamp(target_ms, rescale::TIME_BASE);
            if let Err(error) = stream.input_context().seek(target_ts, ..target_ts) {
                dbg!(error);
                return;
            }
            // The demuxer seek does not flush already-buffered decoder output.
            stream.decoder().flush();
            if seek_frac >= 0.99 {
                stream.player_state().set(PlayerState::EndOfFile);
                return;
            }
            if seek_frac > 0.0 && !seeking_forward {
                while stream.elapsed_ms().get() > target_ms {
                    stream.drop_frames();
                    if stream.player_state().get() == PlayerState::EndOfFile {
                        return;
                    }
                }
            }
            while seek_frac > 0.0 && stream.elapsed_ms().get() < target_ms {
                stream.drop_frames();
                if stream.player_state().get() == PlayerState::EndOfFile {
                    return;
                }
            }
            if !seek_preview {
                return;
            }
        }
        _ => return,
    }
    if let Ok(frame) = pull(stream) {
        apply(stream, frame);
    }
}

/// Streams data.
pub trait Streamer {
    /// The associated type of frame used for the stream.
    type Frame;
    /// The associated type after the frame is processed.
    type ProcessedFrame;
    /// Process the streamer's state.
    fn process_state(
        &mut self,
        duration_ms: i64,
        seek_preview: bool,
        apply_processed_frame: impl FnOnce(Self::ProcessedFrame),
    ) {
        process_stream_state(
            self,
            duration_ms,
            seek_preview,
            Self::recieve_next_packet_until_frame,
            |_, frame| apply_processed_frame(frame),
        );
    }

    /// The stream index.
    fn stream_index(&self) -> usize;
    /// The elapsed time, in milliseconds.
    fn elapsed_ms(&mut self) -> &mut Cache<i64>;
    /// The streamer's decoder.
    fn decoder(&mut self) -> &mut ffmpeg::decoder::Opened;
    /// The streamer's input context.
    fn input_context(&mut self) -> &mut ffmpeg::format::context::Input;
    /// The streamer's state.
    fn player_state(&mut self) -> &mut Cache<PlayerState>;

    /// Output a frame from the decoder.
    fn decode_frame(&mut self) -> Result<Self::Frame>;
    /// Ignore the remainder of this packet.
    fn drop_frames(&mut self) {
        if self.decode_frame().is_err() {
            let _ = self.recieve_next_packet();
        } else {
            self.drop_frames();
        }
    }
    /// Recieve the next packet of the stream.
    fn recieve_next_packet(&mut self) -> Result<()> {
        if let Some((stream, packet)) = self.input_context().packets().next() {
            let time_base = stream.time_base();
            if stream.index() == self.stream_index() {
                self.decoder().send_packet(&packet)?;
                if let Some(dts) = packet.dts() {
                    self.elapsed_ms().set(timestamp_to_millisec(dts, time_base));
                }
            }
        } else {
            self.decoder().send_eof()?;
            self.player_state().set(PlayerState::EndOfFile);
        }
        Ok(())
    }
    /// Reset the stream to its initial state.
    fn reset(&mut self, start_playing: bool) {
        let beginning: i64 = 0;
        let beginning_seek = beginning.rescale((1, 1), rescale::TIME_BASE);
        let _ = self.input_context().seek(beginning_seek, ..beginning_seek);
        self.decoder().flush();

        if start_playing {
            self.player_state().set(PlayerState::Playing);
        }
    }
    /// Keep recieving packets until a frame can be decoded.
    fn recieve_next_packet_until_frame(&mut self) -> Result<Self::ProcessedFrame> {
        match self.recieve_next_frame() {
            Ok(frame_result) => Ok(frame_result),
            Err(e) => {
                if matches!(e.downcast_ref::<ffmpeg::Error>(), Some(ffmpeg::Error::Eof)) {
                    Err(e)
                } else {
                    self.recieve_next_packet()?;
                    self.recieve_next_packet_until_frame()
                }
            }
        }
    }
    /// Process a decoded frame.
    fn process_frame(&mut self, frame: Self::Frame) -> Result<Self::ProcessedFrame>;
    /// Decode and process a frame.
    fn recieve_next_frame(&mut self) -> Result<Self::ProcessedFrame> {
        match self.decode_frame() {
            Ok(decoded_frame) => self.process_frame(decoded_frame),
            Err(e) => {
                return Err(e.into());
            }
        }
    }
}

fn display_size(width: u32, height: u32, aspect: Rational) -> (u32, u32) {
    if aspect.numerator() > 0 && aspect.denominator() > 0 {
        let scaled = height as u64 * aspect.denominator() as u64 / aspect.numerator() as u64;
        (width, scaled.clamp(1, i32::MAX as u64) as u32)
    } else {
        (width, height)
    }
}

fn fit_texture_side((width, height): (u32, u32), limit: u32) -> (u32, u32) {
    let side = width.max(height);
    if side <= limit {
        (width, height)
    } else {
        let fit = |extent| ((extent as u64 * limit as u64) / side as u64).max(1) as u32;
        (fit(width), fit(height))
    }
}

fn cpu_texture_extent(ctx: &egui::Context, size: (u32, u32)) -> Result<(u32, u32)> {
    // Before the first input pass, this is egui's conservative default. Once the backend
    // supplies the real limit, retain full-size RGB frames where supported.
    let limit = ctx.input(|i| i.max_texture_side).min(i32::MAX as usize) as u32;
    anyhow::ensure!(
        limit > 0 && size.0 > 0 && size.1 > 0,
        "invalid video texture dimensions or limit"
    );
    Ok(fit_texture_side(size, limit))
}

fn convert_cpu(frame: &Video, (width, height): (u32, u32)) -> Result<ColorImage> {
    let mut rgb_frame = Video::empty();
    // FFmpeg 9 scaling contexts cannot cross threads.
    software::scaling::Context::get(
        frame.format(),
        frame.width(),
        frame.height(),
        Pixel::RGB24,
        width,
        height,
        software::scaling::flag::Flags::BILINEAR,
    )?
    .run(frame, &mut rgb_frame)?;
    Ok(video_frame_to_image(rgb_frame))
}

impl VideoStreamer {
    fn next_decoded_frame(&mut self) -> Result<Video> {
        loop {
            match self.decode_frame() {
                Err(e)
                    if e.downcast_ref::<ffmpeg::Error>()
                        == Some(&ffmpeg::Error::Other {
                            errno: ffmpeg::error::EAGAIN,
                        }) =>
                {
                    self.recieve_next_packet()?
                }
                result => return result,
            }
        }
    }

    #[cfg(feature = "diagnostics")]
    fn media_timestamp(&mut self, frame: &Video) -> Option<i64> {
        let timestamp = frame.timestamp().or_else(|| frame.pts())?;
        let start = *self.first_timestamp.get_or_insert(timestamp);
        Some(timestamp_to_millisec(
            timestamp.saturating_sub(start),
            self.time_base,
        ))
    }

    fn publish_cpu(
        &mut self,
        frame: Video,
        texture: &mut TextureHandle,
        options: TextureOptions,
        ctx: &egui::Context,
    ) {
        let result =
            cpu_texture_extent(ctx, self.output_size).and_then(|size| convert_cpu(&frame, size));
        match result {
            Ok(image) => texture.set(image, options),
            Err(error) if !self.reported_output_error => {
                eprintln!("CPU video frame could not be displayed: {error:#}");
                self.reported_output_error = true;
            }
            _ => (),
        }
    }

    #[cfg(feature = "gpu-glow")]
    fn publish_glow(
        &mut self,
        handoff: &Mutex<Handoff>,
        frame: Video,
        #[cfg(feature = "diagnostics")] media_ms: Option<i64>,
        #[cfg(feature = "diagnostics")] bench: &BenchState,
        #[cfg(feature = "diagnostics")] trace: &PlaybackTrace,
    ) -> Option<Video> {
        let max_texture_size = {
            let handoff = handoff.lock();
            if !handoff.enabled() {
                return Some(frame);
            }
            handoff.max_texture_size
        };
        let mut aspect = frame.aspect_ratio();
        if aspect.numerator() <= 0 || aspect.denominator() <= 0 {
            aspect = self.video_decoder.aspect_ratio();
        }
        let extent = display_size(frame.width(), frame.height(), aspect);
        match video_frame::YuvFrame::new(frame, max_texture_size) {
            Ok(frame) => {
                let _previous = {
                    let mut handoff = handoff.lock();
                    if !handoff.enabled() {
                        return Some(frame.into_video());
                    }
                    handoff.publish(
                        frame,
                        #[cfg(feature = "diagnostics")]
                        media_ms,
                        extent,
                    )
                };
                #[cfg(feature = "diagnostics")]
                if let Some(previous) = _previous {
                    if let Some(bench) = bench.lock().as_mut() {
                        bench.overwritten(previous);
                    }
                    trace.replaced(previous);
                }
                None
            }
            Err((frame, reason)) => {
                handoff.lock().disable(&reason);
                Some(frame)
            }
        }
    }

    #[cfg(feature = "gpu-glow")]
    fn apply_glow_failure(
        &mut self,
        handoff: &Mutex<Handoff>,
        texture: &mut TextureHandle,
        options: TextureOptions,
        ctx: &egui::Context,
    ) {
        let failed = handoff.lock().take_failed();
        if let Some(frame) = failed {
            self.publish_cpu(frame, texture, options, ctx);
        }
    }
}

impl Streamer for VideoStreamer {
    type Frame = Video;
    type ProcessedFrame = ColorImage;
    fn stream_index(&self) -> usize {
        self.video_stream_index
    }
    fn decoder(&mut self) -> &mut ffmpeg::decoder::Opened {
        &mut self.video_decoder.0
    }
    fn input_context(&mut self) -> &mut ffmpeg::format::context::Input {
        &mut self.input_context
    }
    fn elapsed_ms(&mut self) -> &mut Cache<i64> {
        &mut self.video_elapsed_ms
    }
    fn player_state(&mut self) -> &mut Cache<PlayerState> {
        &mut self.player_state
    }
    fn decode_frame(&mut self) -> Result<Self::Frame> {
        let mut decoded_frame = Video::empty();
        self.video_decoder.receive_frame(&mut decoded_frame)?;
        Ok(decoded_frame)
    }
    fn process_frame(&mut self, frame: Self::Frame) -> Result<Self::ProcessedFrame> {
        convert_cpu(&frame, self.output_size)
    }
}

impl Streamer for AudioStreamer {
    type Frame = Audio;
    type ProcessedFrame = ();
    fn stream_index(&self) -> usize {
        self.audio_stream_index
    }
    fn decoder(&mut self) -> &mut ffmpeg::decoder::Opened {
        &mut self.audio_decoder.0
    }
    fn input_context(&mut self) -> &mut ffmpeg::format::context::Input {
        &mut self.input_context
    }
    fn elapsed_ms(&mut self) -> &mut Cache<i64> {
        &mut self.audio_elapsed_ms
    }
    fn player_state(&mut self) -> &mut Cache<PlayerState> {
        &mut self.player_state
    }
    fn decode_frame(&mut self) -> Result<Self::Frame> {
        let mut decoded_frame = Audio::empty();
        self.audio_decoder.receive_frame(&mut decoded_frame)?;
        Ok(decoded_frame)
    }
    fn process_frame(&mut self, frame: Self::Frame) -> Result<Self::ProcessedFrame> {
        let mut resampled_frame = ffmpeg::frame::Audio::empty();
        self.resampler.run(&frame, &mut resampled_frame)?;
        let audio_samples = if resampled_frame.is_packed() {
            packed(&resampled_frame)
        } else {
            resampled_frame.plane(0)
        };
        while self.audio_sample_producer.free_len() < audio_samples.len() {
            if !matches!(
                self.player_state.get_true(),
                PlayerState::Playing | PlayerState::Seeking(_)
            ) {
                return Ok(());
            }
        }
        self.audio_sample_producer.push_slice(audio_samples);
        Ok(())
    }
}

type FfmpegAudioFormat = ffmpeg::format::Sample;
type FfmpegAudioFormatType = ffmpeg::format::sample::Type;
trait AsFfmpegSample {
    fn to_sample(&self) -> ffmpeg::format::Sample;
}

impl AsFfmpegSample for AudioFormat {
    fn to_sample(&self) -> FfmpegAudioFormat {
        match self {
            AudioFormat::U8 => FfmpegAudioFormat::U8(FfmpegAudioFormatType::Packed),
            AudioFormat::S8 => panic!("unsupported audio format"),
            AudioFormat::U16LSB => panic!("unsupported audio format"),
            AudioFormat::U16MSB => panic!("unsupported audio format"),
            AudioFormat::S16LSB => FfmpegAudioFormat::I16(FfmpegAudioFormatType::Packed),
            AudioFormat::S16MSB => FfmpegAudioFormat::I16(FfmpegAudioFormatType::Packed),
            AudioFormat::S32LSB => FfmpegAudioFormat::I32(FfmpegAudioFormatType::Packed),
            AudioFormat::S32MSB => FfmpegAudioFormat::I32(FfmpegAudioFormatType::Packed),
            AudioFormat::F32LSB => FfmpegAudioFormat::F32(FfmpegAudioFormatType::Packed),
            AudioFormat::F32MSB => FfmpegAudioFormat::F32(FfmpegAudioFormatType::Packed),
        }
    }
}

/// Create a new [`AudioDeviceCallback`]. Required for using audio.
pub fn init_audio_device(audio_sys: &sdl2::AudioSubsystem) -> Result<AudioDevice, String> {
    AudioDeviceCallback::init(audio_sys)
}

/// Pipes audio samples to SDL2.
pub struct AudioDeviceCallback {
    mixer: Arc<Mutex<AudioMixer>>,
}

#[derive(Default)]
struct AudioMixer {
    streams: Vec<AudioSampleStream>,
    next_id: u64,
}

struct AudioSampleStream {
    id: u64,
    sample_consumer: AudioSampleConsumer,
    audio_volume: Cache<f32>,
}

struct AudioRegistration {
    mixer: Weak<Mutex<AudioMixer>>,
    id: u64,
}

impl Drop for AudioRegistration {
    fn drop(&mut self) {
        let Some(mixer) = self.mixer.upgrade() else {
            return;
        };
        let removed = {
            let mut mixer = mixer.lock();
            mixer
                .streams
                .iter()
                .position(|stream| stream.id == self.id)
                .map(|index| mixer.streams.remove(index))
        };
        // Release the consumer outside the lock so freeing its buffer cannot delay mixing.
        drop(removed);
    }
}

impl AudioCallback for AudioDeviceCallback {
    type Channel = f32;
    fn callback(&mut self, output: &mut [Self::Channel]) {
        let mut mixer = self.mixer.lock();
        for x in output.iter_mut() {
            *x = mixer
                .streams
                .iter_mut()
                .map(|s| s.sample_consumer.pop().unwrap_or(0.) * s.audio_volume.get())
                .sum()
        }
    }
}

impl AudioDeviceCallback {
    fn register(
        &self,
        sample_consumer: AudioSampleConsumer,
        audio_volume: Cache<f32>,
    ) -> AudioRegistration {
        let mut mixer = self.mixer.lock();
        let id = mixer.next_id;
        mixer.next_id = id.checked_add(1).expect("audio mixer stream IDs exhausted");
        mixer.streams.push(AudioSampleStream {
            id,
            sample_consumer,
            audio_volume,
        });
        AudioRegistration {
            mixer: Arc::downgrade(&self.mixer),
            id,
        }
    }

    fn init(audio_sys: &sdl2::AudioSubsystem) -> Result<AudioDevice, String> {
        let audio_spec = AudioSpecDesired {
            freq: Some(44_100),
            channels: Some(2),
            samples: None,
        };
        let device = audio_sys.open_playback(None, &audio_spec, |_spec| AudioDeviceCallback {
            mixer: Arc::new(Mutex::new(AudioMixer::default())),
        })?;
        Ok(device)
    }
}

#[inline]
// Thanks https://github.com/zmwangx/rust-ffmpeg/issues/72 <3
// Interpret the audio frame's data as packed (alternating channels, 12121212, as opposed to planar 11112222)
fn packed<T: ffmpeg::frame::audio::Sample>(frame: &ffmpeg::frame::Audio) -> &[T] {
    if !frame.is_packed() {
        panic!("data is not packed");
    }

    if !<T as ffmpeg::frame::audio::Sample>::is_valid(frame.format(), frame.channels()) {
        panic!("unsupported type");
    }

    unsafe {
        std::slice::from_raw_parts(
            (*frame.as_ptr()).data[0] as *const T,
            frame.samples() * frame.channels() as usize,
        )
    }
}

fn video_frame_to_image(frame: Video) -> ColorImage {
    let size = [frame.width() as usize, frame.height() as usize];
    let data = frame.data(0);
    let stride = frame.stride(0);
    let pixel_size_bytes = 3;
    let byte_width: usize = pixel_size_bytes * frame.width() as usize;
    let height: usize = frame.height() as usize;
    let mut pixels = vec![];
    for line in 0..height {
        let begin = line * stride;
        let end = begin + byte_width;
        let data_line = &data[begin..end];
        pixels.extend(
            data_line
                .chunks_exact(pixel_size_bytes)
                .map(|p| Color32::from_rgb(p[0], p[1], p[2])),
        )
    }
    ColorImage { size, pixels }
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

#[cfg(test)]
#[test]
fn dropping_players_removes_only_their_mixer_streams() {
    // The dummy driver keeps the shared mixer running without requiring audio hardware.
    assert!(sdl2::hint::set_with_priority(
        "SDL_AUDIODRIVER",
        "dummy",
        &sdl2::hint::Hint::Override
    ));
    let sdl = sdl2::init().unwrap();
    let audio = sdl.audio().unwrap();
    assert_eq!(audio.current_audio_driver(), "dummy");
    let mut device = init_audio_device(&audio).unwrap();
    ffmpeg::init().unwrap();
    let ctx = egui::Context::default();
    // Synthetic black frames and stereo silence; no external media or ffmpeg CLI needed at test time.
    let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/silent-av.mkv").to_owned();
    let create_player = |device: &mut AudioDevice| {
        Player::new(&ctx, &clip)
            .unwrap()
            .with_audio(device)
            .unwrap()
    };
    let mut survivor = create_player(&mut device);
    survivor.audio_volume.set(1.0);
    let baseline = device.lock().mixer.lock().streams.len();
    assert_eq!(baseline, 1);

    for _ in 0..8 {
        let mut evicted = create_player(&mut device);
        assert_eq!(device.lock().mixer.lock().streams.len(), baseline + 1);
        evicted.start();
        evicted.stop();
        assert_eq!(device.lock().mixer.lock().streams.len(), baseline + 1);
        evicted.start();
        assert_eq!(device.lock().mixer.lock().streams.len(), baseline + 1);
        drop(evicted);
        assert_eq!(device.status(), sdl2::audio::AudioStatus::Playing);

        // Exclude the real SDL callback while injecting and mixing predictable samples.
        let mut callback = device.lock();
        assert_eq!(callback.mixer.lock().streams.len(), baseline);
        let samples = [0.25, -0.25, 0.5, -0.5];
        let mut output = [0.0; 4];
        let mut streamer = survivor.audio_streamer.as_ref().unwrap().lock();
        assert_eq!(
            streamer.audio_sample_producer.push_slice(&samples),
            samples.len()
        );
        callback.callback(&mut output);
        assert_eq!(output, samples);
    }

    drop(survivor);
    assert_eq!(device.status(), sdl2::audio::AudioStatus::Playing);
    assert!(device.lock().mixer.lock().streams.is_empty());
}

#[cfg(all(test, feature = "from_bytes"))]
mod control_tests {
    use super::*;
    use egui::{pos2, Event, Modifiers, PointerButton, Pos2, RawInput};

    fn player(ctx: &egui::Context) -> Player {
        ffmpeg::init().unwrap();
        let mut clip = b"YUV4MPEG2 W160 H120 F1:1 Ip A1:1 C420jpeg\n".to_vec();
        for _ in 0..4 {
            clip.extend(b"FRAME\n");
            clip.resize(clip.len() + 160 * 120 * 3 / 2, 128);
        }
        let mut player = Player::new_from_bytes(ctx, &clip).unwrap();
        // The test drives UI events, not decode timing. Keep the first worker tick
        // well outside the input sequence so seek requests can be inspected directly.
        player.framerate = 0.1;
        player
    }

    fn frame(ctx: &egui::Context, player: &mut Player, time: f64, events: Vec<Event>) -> Rect {
        let mut video = Rect::NOTHING;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320.0, 240.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                video = player.ui(ui, [160.0, 120.0]).rect;
            });
        });
        video
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    fn click(ctx: &egui::Context, player: &mut Player, pos: Pos2, time: f64) {
        frame(ctx, player, time, vec![Event::PointerMoved(pos)]);
        frame(ctx, player, time + 0.01, vec![button(pos, true)]);
        frame(ctx, player, time + 0.02, vec![button(pos, false)]);
    }

    #[test]
    fn picture_click_toggles_playback_even_with_timeline_visible() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        let center = frame(&ctx, &mut player, 0.0, vec![]).center();

        click(&ctx, &mut player, center, 0.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Playing);
        click(&ctx, &mut player, center, 0.75);
        assert_eq!(player.player_state.get_updated(), PlayerState::Paused);
        click(&ctx, &mut player, center, 1.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Playing);
    }

    #[test]
    fn play_pause_icon_uses_its_own_hit_target() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        let video = frame(&ctx, &mut player, 0.0, vec![]);
        let icon = pos2(video.left() + 17.0, video.bottom() - 35.0);

        click(&ctx, &mut player, icon, 0.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Playing);
        click(&ctx, &mut player, icon, 0.75);
        assert_eq!(player.player_state.get_updated(), PlayerState::Paused);
    }

    #[test]
    fn dragging_the_picture_over_the_timeline_does_not_seek() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        let video = frame(&ctx, &mut player, 0.0, vec![]);
        let center = video.center();
        let timeline = pos2(center.x, video.bottom() - 19.0);

        frame(&ctx, &mut player, 0.25, vec![Event::PointerMoved(center)]);
        frame(&ctx, &mut player, 0.26, vec![button(center, true)]);
        frame(&ctx, &mut player, 0.27, vec![Event::PointerMoved(timeline)]);
        frame(&ctx, &mut player, 0.28, vec![button(timeline, false)]);
        assert_eq!(player.player_state.get_updated(), PlayerState::Stopped);
    }

    #[test]
    fn timeline_click_queues_seek_without_toggling_paused_playback() {
        let ctx = egui::Context::default();
        let mut player = player(&ctx);
        player.pause();
        let video = frame(&ctx, &mut player, 0.0, vec![]);
        let timeline = pos2(video.center().x, video.bottom() - 19.0);

        click(&ctx, &mut player, timeline, 0.25);
        assert_eq!(player.player_state.get_updated(), PlayerState::Seeking(0.5));
        assert_eq!(
            player.video_streamer.lock().seek_resume,
            Some((0.5, PlayerState::Paused))
        );
    }
}

// pub fn init() {
//     ffmpeg::init().unwrap();
// }
