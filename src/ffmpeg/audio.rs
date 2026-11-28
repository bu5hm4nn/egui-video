//! SDL2 device and mixer used only by the FFmpeg backend.

use super::{ffmpeg, Cache};
use crate::sdl2::{
    self,
    audio::{self, AudioCallback, AudioFormat, AudioSpecDesired},
};
use parking_lot::Mutex;
use std::sync::{Arc, Weak};

/// The playback device. Needs to be initialized (and kept alive!) for use by a [`FfmpegPlayer`].
pub type AudioDevice = audio::AudioDevice<AudioDeviceCallback>;

type AudioSampleConsumer =
    ringbuf::Consumer<f32, Arc<ringbuf::SharedRb<f32, Vec<std::mem::MaybeUninit<f32>>>>>;

type FfmpegAudioFormat = ffmpeg::format::Sample;
type FfmpegAudioFormatType = ffmpeg::format::sample::Type;
pub(super) trait AsFfmpegSample {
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

pub(super) struct AudioRegistration {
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
    pub(super) fn register(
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
pub(super) fn packed<T: ffmpeg::frame::audio::Sample>(frame: &ffmpeg::frame::Audio) -> &[T] {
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

#[cfg(test)]
use super::FfmpegPlayer;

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
        FfmpegPlayer::new(&ctx, &clip)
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
