use super::{error, frame::Transform, NativeVideoError};
use block2::RcBlock;
use objc2::{
    msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ProtocolObject},
    AnyThread, MainThreadMarker, Message,
};
use objc2_av_foundation::*;
use objc2_core_media::{kCMTimeInvalid, kCMTimeZero, CMTime, CMTimeRange};
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA, CVPixelBuffer,
};
use objc2_foundation::{
    ns_string, NSArray, NSDictionary, NSError, NSNotification, NSNotificationCenter, NSNumber,
    NSObjectProtocol, NSString, NSURL,
};
use std::{
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::{self, NonNull},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
};

const WAITING: u8 = 0;
const FINISHED: u8 = 1;
const INTERRUPTED: u8 = 2;

enum Metadata {
    Tracks(Arc<AtomicBool>),
    VideoProperties(Retained<AVAssetTrack>, Arc<AtomicBool>),
    Ready(Transform, Option<CMTimeRange>),
}

#[derive(Default)]
struct EndSignal(Arc<AtomicBool>);

impl EndSignal {
    fn callback(&self) -> RcBlock<dyn Fn(NonNull<NSNotification>)> {
        let pending = Arc::clone(&self.0);
        RcBlock::new(move |_: NonNull<NSNotification>| pending.store(true, Ordering::Release))
    }

    fn clear(&self) {
        self.0.store(false, Ordering::Release);
    }

    fn take_at_end(&self, clock: impl FnOnce() -> (CMTime, CMTime)) -> bool {
        if !self.0.swap(false, Ordering::AcqRel) {
            return false;
        }
        // Read the actual clock *after* taking the notification, so a natural end that
        // races the poll is not compared to a clock reading from before it happened.
        // A notification delivered after a seek can still be from the old timeline.
        // Require the exact endpoint; a 100 ms tolerance can cover an entire clip.
        let (position, duration) = clock();
        at_end(position, duration)
    }
}

fn at_end(position: CMTime, duration: CMTime) -> bool {
    // SAFETY: these Core Media operations handle plain CMTime values, including invalid ones.
    unsafe {
        position.seconds().is_finite()
            && duration.seconds() > 0.0
            && duration.seconds().is_finite()
            && position.compare(duration) >= 0
    }
}

struct EndProbe {
    range: CMTimeRange,
    end_position: f64,
}

struct Seek {
    complete: Arc<AtomicU8>,
    seconds: f64,
    to_end: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SeekStatus {
    Pending,
    Ready,
    AtEnd,
    Interrupted,
}

impl Seek {
    fn new(seconds: f64, to_end: bool) -> (Self, RcBlock<dyn Fn(Bool)>) {
        let complete = Arc::new(AtomicU8::new(WAITING));
        let callback = RcBlock::new({
            let complete = Arc::clone(&complete);
            move |finished: Bool| {
                complete.store(
                    if finished.as_bool() {
                        FINISHED
                    } else {
                        INTERRUPTED
                    },
                    Ordering::Release,
                )
            }
        });
        (
            Self {
                complete,
                seconds,
                to_end,
            },
            callback,
        )
    }

    fn status(&self) -> SeekStatus {
        match self.complete.load(Ordering::Acquire) {
            WAITING => SeekStatus::Pending,
            FINISHED if self.to_end => SeekStatus::AtEnd,
            FINISHED => SeekStatus::Ready,
            _ => SeekStatus::Interrupted,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum VideoOutput<T> {
    Unchanged,
    Blank,
    Frame(T),
}

pub(super) type VideoSample = (Retained<CVPixelBuffer>, Transform);

// Only classify a copy made after `hasNewPixelBufferForItemTime` returned true.
fn copied_frame<T>(
    buffer: Option<T>,
    pts: CMTime,
    last_pts: &mut Option<CMTime>,
) -> VideoOutput<T> {
    let Some(buffer) = buffer else {
        // AVPlayerItemOutput.h: NULL from copy communicates nothing should be displayed.
        *last_pts = None;
        return VideoOutput::Blank;
    };
    // SAFETY: both times are plain CMTime values; Core Media handles invalid times.
    if unsafe { pts.seconds() }.is_finite() {
        if last_pts.is_some_and(|last| unsafe { last.compare(pts) } == 0) {
            return VideoOutput::Unchanged;
        }
        *last_pts = Some(pts);
    }
    VideoOutput::Frame(buffer)
}

pub(super) struct Session {
    asset: Retained<AVURLAsset>,
    item: Retained<AVPlayerItem>,
    player: Retained<AVPlayer>,
    output: Option<Retained<AVPlayerItemVideoOutput>>,
    observers: [Retained<ProtocolObject<dyn NSObjectProtocol>>; 2],
    ended: EndSignal,
    end_probe: Option<EndProbe>,
    failure: Arc<Mutex<Option<String>>>,
    metadata: Metadata,
    has_audio: bool,
    last_pts: Option<CMTime>,
    seek: Option<Seek>,
    playing: bool,
}

impl Session {
    pub(super) fn new(
        path: &Path,
        mtm: MainThreadMarker,
        volume: f32,
        muted: bool,
    ) -> Result<Self, NativeVideoError> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| error("Invalid local video path"))?;
        // SAFETY: file URL consumes a NUL-terminated filesystem representation, never a URL string.
        // Options contain Apple's documented numeric restrictions; this accepts no external references.
        unsafe {
            let url = NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
                NonNull::new(path.as_ptr().cast_mut()).unwrap(),
                false,
                None,
            );
            let options = NSDictionary::from_retained_objects::<NSString>(
                &[AVURLAssetReferenceRestrictionsKey],
                &[
                    NSNumber::numberWithUnsignedInteger(AVAssetReferenceRestrictions::ForbidAll.0)
                        .into_super()
                        .into_super()
                        .into_super(),
                ],
            );
            let asset = AVURLAsset::initWithURL_options(AVURLAsset::alloc(), &url, Some(&options));
            let metadata = Metadata::Tracks(load_keys(&*asset, &[ns_string!("tracks")]));
            let item = AVPlayerItem::initWithAsset(mtm.alloc(), &asset);
            let player = AVPlayer::initWithPlayerItem(mtm.alloc(), Some(&item));
            player.setActionAtItemEnd(AVPlayerActionAtItemEnd::Pause);
            player.setVolume(volume);
            player.setMuted(muted);

            let ended = EndSignal::default();
            let failure = Arc::new(Mutex::new(None));
            let end_callback = ended.callback();
            let failure_callback = RcBlock::new({
                let failure = Arc::clone(&failure);
                move |note: NonNull<NSNotification>| {
                    let description = note
                        .as_ref()
                        .userInfo()
                        .and_then(|info| {
                            info.objectForKey(AVPlayerItemFailedToPlayToEndTimeErrorKey)
                        })
                        .and_then(|obj| obj.downcast::<NSError>().ok())
                        .map(|err| err.localizedDescription().to_string())
                        .unwrap_or_else(|| "AVPlayer could not play the item to the end".into());
                    *failure.lock().unwrap() = Some(description);
                }
            });
            // Callbacks capture only thread-safe Rust data and borrow the notification only in the call.
            let center = NSNotificationCenter::defaultCenter();
            let observers = [
                center.addObserverForName_object_queue_usingBlock(
                    Some(AVPlayerItemDidPlayToEndTimeNotification),
                    Some(&item),
                    None,
                    &end_callback,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(AVPlayerItemFailedToPlayToEndTimeNotification),
                    Some(&item),
                    None,
                    &failure_callback,
                ),
            ];

            let mut session = Self {
                asset,
                item,
                player,
                output: None,
                observers,
                ended,
                end_probe: None,
                failure,
                metadata,
                has_audio: false,
                last_pts: None,
                seek: None,
                playing: false,
            };
            session.attach_output();
            Ok(session)
        }
    }

    fn attach_output(&mut self) {
        debug_assert!(self.output.is_none());
        // SAFETY: the dictionary contains a documented Core Video format value. This output
        // is retained by this session and used exclusively on the UI thread.
        unsafe {
            let options = NSDictionary::from_retained_objects::<NSString>(
                &[kCVPixelBufferPixelFormatTypeKey.as_ref()],
                &[NSNumber::numberWithUnsignedInt(kCVPixelFormatType_32BGRA)
                    .into_super()
                    .into_super()
                    .into_super()],
            );
            let output = AVPlayerItemVideoOutput::initWithPixelBufferAttributes(
                AVPlayerItemVideoOutput::alloc(),
                Some(&options),
            );
            output.setSuppressesPlayerRendering(true);
            self.item.addOutput(&output);
            self.output = Some(output);
        }
    }

    fn detach_output(&mut self) {
        if let Some(output) = self.output.take() {
            // SAFETY: this output was attached to this item and is removed only once.
            unsafe { self.item.removeOutput(&output) };
        }
    }

    pub(super) fn check_error(&self) -> Result<(), NativeVideoError> {
        if let Some(message) = self.failure.lock().unwrap().take() {
            return Err(error(message));
        }
        // SAFETY: AVPlayer and associated item are retained and accessed on the UI thread.
        unsafe {
            if self.item.status() == AVPlayerItemStatus::Failed
                || self.player.status() == AVPlayerStatus::Failed
            {
                let message = self
                    .item
                    .error()
                    .or_else(|| self.player.error())
                    .map(|e| e.localizedDescription().to_string())
                    .unwrap_or_else(|| "AVFoundation could not play the local video".into());
                return Err(error(message));
            }
        }
        Ok(())
    }

    #[allow(deprecated)] // Keys are checked as loaded before the synchronous getters.
    pub(super) fn ready(&mut self) -> Result<bool, NativeVideoError> {
        // SAFETY: accessors read previously loaded properties on the UI thread.
        unsafe {
            match &self.metadata {
                Metadata::Tracks(loaded) if loaded.load(Ordering::Acquire) => {
                    check_key(&self.asset, ns_string!("tracks"))?;
                    self.has_audio = AVMediaTypeAudio
                        .is_some_and(|kind| self.asset.tracksWithMediaType(kind).count() != 0);
                    let track =
                        self.asset
                            .tracksWithMediaType(AVMediaTypeVideo.ok_or_else(|| {
                                error("AVFoundation video track type unavailable")
                            })?)
                            .firstObject()
                            .ok_or_else(|| error("Local media contains no video track"))?;
                    let loaded = load_keys(
                        &*track,
                        &[ns_string!("preferredTransform"), ns_string!("segments")],
                    );
                    self.metadata = Metadata::VideoProperties(track, loaded);
                }
                Metadata::VideoProperties(track, loaded) if loaded.load(Ordering::Acquire) => {
                    check_key(track, ns_string!("preferredTransform"))?;
                    let t = track.preferredTransform();
                    // The track range can include empty edits, including a leading gap.
                    // Remember an actual media interval rather than probing at time zero.
                    let range = check_key(track, ns_string!("segments"))
                        .ok()
                        .and_then(|()| {
                            let segments = track.segments();
                            (0..segments.count()).find_map(|index| {
                                let segment = segments.objectAtIndex(index);
                                (!segment.isEmpty()).then(|| segment.timeMapping().target)
                            })
                        });
                    self.metadata = Metadata::Ready(Transform([t.a, t.b, t.c, t.d]), range);
                }
                _ => {}
            }
            Ok(matches!(self.metadata, Metadata::Ready(..))
                && self.item.status() == AVPlayerItemStatus::ReadyToPlay)
        }
    }

    pub(super) fn has_audio(&self) -> bool {
        self.has_audio
    }

    pub(super) fn wants_playing(&mut self, playing: bool) {
        if self.playing != playing {
            self.playing = playing;
            // SAFETY: main-thread-only AVPlayer access.
            unsafe {
                if playing {
                    self.player.play()
                } else {
                    self.player.pause()
                }
            }
        }
    }

    pub(super) fn duration(&self) -> Option<f64> {
        let seconds = unsafe { self.item.duration().seconds() };
        (seconds.is_finite() && seconds > 0.0).then_some(seconds)
    }

    pub(super) fn first_video_time(&self) -> Option<f64> {
        let Metadata::Ready(_, Some(range)) = &self.metadata else {
            return None;
        };
        // SAFETY: The time is a value copied from AVFoundation's track mapping.
        let seconds = unsafe { range.start.seconds() };
        (seconds.is_finite() && seconds > 0.0).then_some(seconds)
    }

    pub(super) fn position(&self) -> Option<f64> {
        if let Some(probe) = &self.end_probe {
            return Some(probe.end_position);
        }
        if let Some(seek) = &self.seek {
            return Some(seek.seconds);
        }
        let seconds = unsafe { self.player.currentTime().seconds() };
        (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
    }

    pub(super) fn set_volume(&self, volume: f32) {
        unsafe { self.player.setVolume(volume) };
    }

    pub(super) fn set_muted(&self, muted: bool) {
        unsafe { self.player.setMuted(muted) };
    }

    pub(super) fn end_reached(&self) -> bool {
        // SAFETY: main-thread-only access to the actual media clock, not a requested seek time.
        self.ended
            .take_at_end(|| unsafe { (self.player.currentTime(), self.item.duration()) })
    }

    pub(super) fn at_end(&self) -> bool {
        unsafe { at_end(self.player.currentTime(), self.item.duration()) }
    }

    pub(super) fn seek(&mut self, seconds: f64, to_end: bool) {
        self.end_probe = None;
        let time = unsafe {
            if to_end {
                self.item.duration()
            } else {
                CMTime::with_seconds(seconds, 60_000)
            }
        };
        self.seek_to(time, seconds, to_end);
    }

    fn seek_to(&mut self, time: CMTime, seconds: f64, to_end: bool) {
        self.wants_playing(false);
        self.detach_output();
        self.last_pts = None;
        self.ended.clear();
        let (seek, callback) = Seek::new(seconds, to_end);
        self.seek = Some(seek);
        // SAFETY: each callback owns a separate sendable completion flag. No reads of the
        // output are allowed during the seek. Superseded callbacks cannot unblock the latest seek.
        unsafe {
            self.item.cancelPendingSeeks();
            self.player
                .seekToTime_toleranceBefore_toleranceAfter_completionHandler(
                    time,
                    kCMTimeZero,
                    kCMTimeZero,
                    &callback,
                );
        }
    }

    pub(super) fn probing_end(&self) -> bool {
        self.end_probe.is_some()
    }

    pub(super) fn probe_end(&mut self) -> bool {
        let (Metadata::Ready(_, Some(range)), Some(end_position)) =
            (&self.metadata, self.duration())
        else {
            return false;
        };
        // SAFETY: CMTime arithmetic on the intersection of the media edit and the item.
        let (range, time, seconds) = unsafe {
            let range = range.intersection(CMTimeRange::new(kCMTimeZero, self.item.duration()));
            // Prefer the middle of the edit, but use its included start if rounding
            // leaves no representable interior timestamp.
            let middle = range.start.add(range.duration.multiply_by_ratio(1, 2));
            let time = if range.contains_time(middle) {
                middle
            } else {
                range.start
            };
            let seconds = time.seconds();
            if !seconds.is_finite() || !range.contains_time(time) {
                return false;
            }
            (range, time, seconds)
        };
        self.end_probe = Some(EndProbe {
            range,
            end_position,
        });
        self.seek_to(time, seconds, false);
        true
    }

    pub(super) fn finish_seek(&mut self) -> SeekStatus {
        let Some(seek) = &self.seek else {
            return SeekStatus::Ready;
        };
        let status = seek.status();
        if status != SeekStatus::Pending {
            self.seek = None; // queries now use the actual AVPlayer time, not the requested time
            self.ended.clear();
            if status != SeekStatus::AtEnd {
                // Never reuse the pre-seek output. On interruption, start fresh at whatever
                // item time AVPlayer actually reached; `finished == false` is not a player error.
                self.attach_output();
            }
        }
        status
    }

    pub(super) fn frame(&mut self) -> VideoOutput<VideoSample> {
        let (Metadata::Ready(transform, _), Some(output)) = (&self.metadata, &self.output) else {
            return VideoOutput::Unchanged;
        };
        // SAFETY: local AVPlayer's item time is the playback clock (including while paused).
        // The retained image remains valid after this call; only the UI thread pulls frames.
        unsafe {
            let time = self.player.currentTime();
            if !time.seconds().is_finite()
                || self
                    .end_probe
                    .as_ref()
                    .is_some_and(|probe| !probe.range.contains_time(time))
                || !output.hasNewPixelBufferForItemTime(time)
            {
                return VideoOutput::Unchanged;
            }
            let mut pts = kCMTimeInvalid;
            let sample = output
                .copyPixelBufferForItemTime_itemTimeForDisplay(time, &mut pts)
                .map(|pixel| (pixel, *transform));
            if self
                .end_probe
                .as_ref()
                .is_some_and(|probe| !probe.range.contains_time(pts))
            {
                return VideoOutput::Unchanged;
            }
            copied_frame(sample, pts, &mut self.last_pts)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: UI-thread teardown. Outstanding callbacks own only independent Rust flags.
        unsafe {
            self.player.pause();
            self.item.cancelPendingSeeks();
            self.detach_output();
            let center = NSNotificationCenter::defaultCenter();
            for token in &self.observers {
                center.removeObserver((**token).as_ref());
            }
            self.player.replaceCurrentItemWithPlayerItem(None);
            self.asset.cancelLoading();
        }
    }
}

fn load_keys(
    object: &(impl AVAsynchronousKeyValueLoading + Message),
    keys: &[&NSString],
) -> Arc<AtomicBool> {
    let loaded = Arc::new(AtomicBool::new(false));
    let callback = RcBlock::new({
        let loaded = Arc::clone(&loaded);
        move || loaded.store(true, Ordering::Release)
    });
    // SAFETY: sendable callback owns an independent flag.
    unsafe {
        object.loadValuesAsynchronouslyForKeys_completionHandler(
            &NSArray::from_slice(keys),
            Some(&callback),
        )
    };
    loaded
}

fn check_key(object: &AnyObject, key: &NSString) -> Result<(), NativeVideoError> {
    // This protocol selector is not exposed by objc2-av-foundation. The SDK signature is
    // `AVKeyValueStatus statusOfValueForKey:(NSString *)key error:(NSError **)outError`.
    // SAFETY: callers pass an AVAsset or AVAssetTrack, and null is a valid error out pointer.
    let status: AVKeyValueStatus = unsafe {
        msg_send![object, statusOfValueForKey: key, error: ptr::null_mut::<*mut NSError>()]
    };
    if status != AVKeyValueStatus::Loaded {
        return Err(error(format!(
            "AVFoundation could not load video metadata ({key})"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_null_is_blank_and_the_same_pts_can_be_shown_again() {
        let pts = unsafe { CMTime::with_seconds(1.0, 30) };
        let mut last = None;
        assert_eq!(copied_frame(Some(1), pts, &mut last), VideoOutput::Frame(1));
        assert_eq!(
            copied_frame(Some(2), pts, &mut last),
            VideoOutput::Unchanged
        );
        assert_eq!(copied_frame::<u8>(None, pts, &mut last), VideoOutput::Blank);
        assert_eq!(copied_frame(Some(3), pts, &mut last), VideoOutput::Frame(3));
    }

    #[test]
    fn late_eof_after_completed_seek_does_not_end_a_short_new_timeline() {
        let signal = EndSignal::default();
        let eof = signal.callback();
        // The registered callback never reads the payload.
        let note = NonNull::dangling();
        let (zero, near_end, duration) =
            unsafe { (kCMTimeZero, CMTime::new(499, 60_000), CMTime::new(1, 120)) };
        let (seek, seek_callback) = Seek::new(0.0, false);
        signal.clear(); // request seek
        seek_callback.call((Bool::YES,));
        assert_eq!(seek.status(), SeekStatus::Ready);
        signal.clear(); // UI consumed seek completion
        eof.call((note,)); // old timeline's notification arrives *after* both clears
        assert!(!signal.take_at_end(|| (zero, duration)));
        assert!(!signal.take_at_end(|| (duration, duration))); // stale hint was consumed

        eof.call((note,));
        assert!(!signal.take_at_end(|| (near_end, duration))); // even one tick early
        eof.call((note,));
        assert!(signal.take_at_end(|| (unsafe { CMTime::new(500, 60_000) }, duration)));
    }

    #[test]
    fn cancellation_of_latest_seek_is_not_a_completed_seek_to_end() {
        let (_older, previous_callback) = Seek::new(1.0, false);
        let (latest, callback) = Seek::new(4.0, true);
        previous_callback.call((Bool::NO,));
        assert_eq!(latest.status(), SeekStatus::Pending);
        callback.call((Bool::NO,));
        assert_eq!(latest.status(), SeekStatus::Interrupted);
        let (completed, callback) = Seek::new(4.0, true);
        callback.call((Bool::YES,));
        assert_eq!(completed.status(), SeekStatus::AtEnd);
    }
}
