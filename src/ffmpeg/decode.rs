//! FFmpeg packet handling, seeking, and frame processing.

use super::audio::packed;
use super::*;
use egui::{Color32, ColorImage};
use ffmpeg::format::Pixel;
use ffmpeg::frame::Audio;
use ffmpeg::rescale;
use ffmpeg::util::frame::video::Video;

pub(super) fn process_stream_state<S: Streamer + ?Sized, T>(
    stream: &mut S,
    duration_ms: i64,
    seek_preview: bool,
    pull: impl FnOnce(&mut S) -> Result<T>,
    apply: impl FnOnce(&mut S, T),
) -> Result<()> {
    match stream.player_state().get() {
        PlayerState::Playing => (),
        PlayerState::Seeking(seek_frac) => {
            let target_ms = (seek_frac as f64 * duration_ms as f64) as i64;
            let seeking_forward = target_ms > stream.elapsed_ms().get();
            let target_ts = millisec_to_timestamp(target_ms, rescale::TIME_BASE);
            stream.input_context().seek(target_ts, ..target_ts)?;
            // The demuxer seek does not flush already-buffered decoder output.
            stream.decoder().flush();
            if seek_frac >= 0.99 {
                stream.player_state().set(PlayerState::EndOfFile);
                return Ok(());
            }
            if seek_frac > 0.0 && !seeking_forward {
                while stream.elapsed_ms().get() > target_ms {
                    stream.drop_frames();
                    if stream.player_state().get() == PlayerState::EndOfFile {
                        return Ok(());
                    }
                }
            }
            while seek_frac > 0.0 && stream.elapsed_ms().get() < target_ms {
                stream.drop_frames();
                if stream.player_state().get() == PlayerState::EndOfFile {
                    return Ok(());
                }
            }
            if !seek_preview {
                return Ok(());
            }
        }
        _ => return Ok(()),
    }
    let frame = pull(stream)?;
    apply(stream, frame);
    Ok(())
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
        let _ = process_stream_state(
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

pub(super) fn display_size(width: u32, height: u32, aspect: Rational) -> (u32, u32) {
    if aspect.numerator() > 0 && aspect.denominator() > 0 {
        let scaled = height as u64 * aspect.denominator() as u64 / aspect.numerator() as u64;
        (width, scaled.clamp(1, i32::MAX as u64) as u32)
    } else {
        (width, height)
    }
}

pub(super) fn fit_texture_side((width, height): (u32, u32), limit: u32) -> (u32, u32) {
    let side = width.max(height);
    if side <= limit {
        (width, height)
    } else {
        let fit = |extent| ((extent as u64 * limit as u64) / side as u64).max(1) as u32;
        (fit(width), fit(height))
    }
}

pub(super) fn cpu_texture_extent(ctx: &egui::Context, size: (u32, u32)) -> Result<(u32, u32)> {
    // Before the first input pass, this is egui's conservative default. Once the backend
    // supplies the real limit, retain full-size RGB frames where supported.
    let limit = ctx.input(|i| i.max_texture_side).min(i32::MAX as usize) as u32;
    anyhow::ensure!(
        limit > 0 && size.0 > 0 && size.1 > 0,
        "invalid video texture dimensions or limit"
    );
    Ok(fit_texture_side(size, limit))
}

pub(super) fn convert_cpu(frame: &Video, (width, height): (u32, u32)) -> Result<ColorImage> {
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
    pub(super) fn next_decoded_frame(&mut self) -> Result<Video> {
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
    pub(super) fn media_timestamp(&mut self, frame: &Video) -> Option<i64> {
        let timestamp = frame.timestamp().or_else(|| frame.pts())?;
        let start = *self.first_timestamp.get_or_insert(timestamp);
        Some(timestamp_to_millisec(
            timestamp.saturating_sub(start),
            self.time_base,
        ))
    }

    pub(super) fn publish_cpu(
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
                self.playback_error.get_or_insert_with(|| error.to_string());
            }
            _ => (),
        }
    }

    #[cfg(feature = "glow-yuv")]
    pub(super) fn publish_glow(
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

    #[cfg(feature = "glow-yuv")]
    pub(super) fn apply_glow_failure(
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
