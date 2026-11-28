//! Apple Silicon file-player experiment. All CV objects and egui texture registrations
//! stay on the eframe UI thread. wgpu completion callbacks carry only atomic flags.

use eframe::egui_wgpu::{wgpu, RenderState};
use egui_video::{NativeFrameImport, NativeFrameImporter, NativeFrameTexture};
use metal::foreign_types::ForeignTypeRef;
use objc2::rc::Retained;
use objc2_core_foundation::CFRetained;
use objc2_core_video::*;
use objc2_metal::{MTLPixelFormat, MTLTexture};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ptr::{self, NonNull},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

// Includes the displayed frame, retired frames, and a replacement being prepared.
pub(crate) const LEASE_LIMIT: usize = 4;
const LOST_RENDERER: &str = "wgpu Metal device lost; video playback cannot continue";

fn watch_device_loss(device: &wgpu::Device, ctx: egui::Context) -> Arc<AtomicBool> {
    let lost = Arc::new(AtomicBool::new(false));
    let signal = lost.clone();
    // file-player owns this device's loss callback; do not replace a host's callback.
    device.set_device_lost_callback(move |reason, message| {
        signal.store(true, Ordering::Release);
        eprintln!("native-video: Metal device lost ({reason:?}): {message}");
        ctx.request_repaint();
    });
    lost
}

#[derive(Clone)]
pub(crate) struct MetalVideo(Rc<State>);

struct State {
    render: RenderState,
    lost: Arc<AtomicBool>,
    device: metal::Device,
    cache: CFRetained<CVMetalTextureCache>,
    pending: RefCell<Vec<(egui::TextureId, Mapping)>>,
    retired: RefCell<Vec<Retired>>,
    live: Cell<usize>,
    high_water: Cell<usize>,
    reasons: RefCell<BTreeMap<&'static str, u64>>,
    described: Cell<bool>,
    #[cfg(feature = "screen-e2e")]
    withhold_completion: Cell<bool>,
}

// Renderer pressure is local to this frame. Mapping incompatibilities instead
// discard the experimental output, without trying to use its rejected picture.
#[derive(Debug)]
struct MappingError {
    reason: &'static str,
    code: Option<i32>,
    retry: bool,
}

impl MappingError {
    fn incompatible(reason: &'static str) -> Self {
        Self {
            reason,
            code: None,
            retry: true,
        }
    }

    fn use_cpu(reason: &'static str) -> Self {
        Self {
            reason,
            code: None,
            retry: false,
        }
    }
}

struct Mapping {
    _texture: wgpu::Texture,
    _cv_texture: CFRetained<CVMetalTexture>,
    _pixel: CFRetained<CVPixelBuffer>,
}

struct Retired {
    _mapping: Mapping,
    complete: Arc<AtomicBool>,
}

struct Picture {
    state: Rc<State>,
    id: egui::TextureId,
    mapping: Option<Mapping>,
}

impl NativeFrameTexture for Picture {
    fn id(&self) -> egui::TextureId {
        self.id
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // AppKit visibility notifications may call stop reentrantly. Do not take a
        // renderer lock or queue a fence in a notification: it can interrupt rendering.
        self.state
            .pending
            .borrow_mut()
            .push((self.id, self.mapping.take().unwrap()));
    }
}

impl State {
    fn poll(&self) -> bool {
        // Called only at App::update entry or after the last update/render at drop.
        // eframe encodes/submits synchronously between updates. Remove unique User IDs
        // before fencing prior submissions (including paused repaints), so even stale
        // shapes cannot refer to these textures in any subsequent submission.
        let mut pending = self.pending.borrow_mut();
        let mut retired = self.retired.borrow_mut();
        if !pending.is_empty() {
            let complete = Arc::new(AtomicBool::new(false));
            {
                let mut renderer = self.render.renderer.write();
                for (id, mapping) in pending.drain(..) {
                    renderer.free_texture(&id);
                    retired.push(Retired {
                        _mapping: mapping,
                        complete: complete.clone(),
                    });
                }
            }
            drop(pending);
            if !self.lost.load(Ordering::Acquire) {
                self.render.queue.on_submitted_work_done(move || {
                    complete.store(true, Ordering::Release);
                });
            }
        } else {
            drop(pending);
        }
        if retired.is_empty() {
            return false;
        }
        let _ = self.render.device.poll(wgpu::Maintain::Poll);
        #[cfg(feature = "screen-e2e")]
        if self.withhold_completion.get() {
            return true;
        }
        let before = retired.len();
        retired.retain(|frame| !frame.complete.load(Ordering::Acquire));
        self.live.set(self.live.get() - (before - retired.len()));
        if self.live.get() == 0 {
            self.cache.flush(0);
        }
        !retired.is_empty()
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // A one-time renderer shutdown drain, never on frame replacement, stop or seek.
        // Poll real fence progress: pinned core's blocking Maintain::Wait marks the
        // submission done even if HAL wait returns a timeout (Ok(false)).
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.poll() {
            if Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            // A failed fence/poll is not evidence that the GPU stopped reading. Leave
            // these bounded native retains alive rather than giving AVPlayer their storage.
            eprintln!(
                "native-video: Metal completion unconfirmed at shutdown; retaining {} mappings",
                self.retired.get_mut().len()
            );
            for frame in self.retired.get_mut().drain(..) {
                std::mem::forget(frame);
            }
            break;
        }
    }
}

impl MetalVideo {
    pub(crate) fn new(render: Option<&RenderState>, ctx: &egui::Context) -> Result<Self, String> {
        let render = render.ok_or("eframe renderer is not wgpu")?;
        // SAFETY: copy (+1 Objective-C retain) wgpu's actual MTLDevice while the HAL
        // borrow is valid; no raw destruction or wgpu API calls under as_hal's lock.
        let device = unsafe {
            render.device.as_hal::<wgpu::hal::api::Metal, _, _>(|hal| {
                hal.map(|hal| hal.raw_device().lock().to_owned())
            })
        }
        .ok_or("wgpu adapter is not Metal")?;
        let mut cache = ptr::null_mut();
        // SAFETY: device is the retained id<MTLDevice> obtained above. objc2 and
        // metal-rs use the same Objective-C ABI; this is a scoped borrow, not a transfer.
        let status = unsafe {
            CVMetalTextureCache::create(
                None,
                None,
                &*device.as_ptr().cast(),
                None,
                NonNull::from(&mut cache),
            )
        };
        // SAFETY: Core Video's Create rule transfers +1 when it writes a non-null output.
        let cache = NonNull::new(cache).map(|raw| unsafe { CFRetained::from_raw(raw) });
        let cache = cache
            .filter(|_| status == kCVReturnSuccess)
            .ok_or_else(|| format!("CVMetalTextureCacheCreate returned {status}"))?;
        eprintln!(
            "native-video: requested=metal adapter={:?}; IOSurface BGRA; lease_limit={LEASE_LIMIT}",
            render.adapter.get_info()
        );
        Ok(Self(Rc::new(State {
            render: render.clone(),
            lost: watch_device_loss(&render.device, ctx.clone()),
            device,
            cache,
            pending: RefCell::new(Vec::with_capacity(LEASE_LIMIT)),
            retired: RefCell::new(Vec::with_capacity(LEASE_LIMIT)),
            live: Cell::new(0),
            high_water: Cell::new(0),
            reasons: RefCell::new(BTreeMap::new()),
            described: Cell::new(false),
            #[cfg(feature = "screen-e2e")]
            withhold_completion: Cell::new(false),
        })))
    }

    pub(crate) fn poll(&self, ctx: &egui::Context) {
        if self.0.poll() {
            // Also drain after stop and during pause, when no new video frames arrive.
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    pub(crate) fn wake_for_retirement(&self, ctx: &egui::Context) {
        if !self.0.pending.borrow().is_empty() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    #[cfg(feature = "screen-e2e")]
    #[allow(dead_code)] // Only used by the separate E2E binary.
    pub(crate) fn has_live_frames(&self) -> bool {
        self.0.live.get() != 0
    }

    #[cfg(feature = "screen-e2e")]
    #[allow(dead_code)] // Used by the screen E2E executable only.
    pub(crate) fn lifecycle_counts(&self) -> (usize, usize, u64) {
        (
            self.0.live.get(),
            self.0.high_water.get(),
            self.0
                .reasons
                .borrow()
                .get("in-flight lease limit")
                .copied()
                .unwrap_or_default(),
        )
    }

    #[cfg(feature = "screen-e2e")]
    #[allow(dead_code)] // Used by the screen E2E executable only.
    pub(crate) fn withhold_completion(&self, value: bool) {
        self.0.withhold_completion.set(value);
    }

    pub(crate) fn print_diagnostics(&self) {
        eprintln!(
            "native-video: metal_live={} metal_high_water={} fallback_reasons={:?}",
            self.0.live.get(),
            self.0.high_water.get(),
            self.0.reasons.borrow()
        );
    }

    fn map(&self, pixel: &CVPixelBuffer, limit: usize) -> Result<Picture, MappingError> {
        let state = &self.0;
        let (width, height) = (CVPixelBufferGetWidth(pixel), CVPixelBufferGetHeight(pixel));
        let limit = limit.min(state.render.device.limits().max_texture_dimension_2d as usize);
        if width == 0 || height == 0 || width.max(height) > limit {
            return Err(MappingError::use_cpu("texture dimensions outside limits"));
        }
        let stride = CVPixelBufferGetBytesPerRow(pixel);
        if state.live.get() >= LEASE_LIMIT {
            return Err(MappingError::use_cpu("in-flight lease limit"));
        }
        let surface = CVPixelBufferGetIOSurface(Some(pixel))
            .ok_or_else(|| MappingError::incompatible("CVPixelBuffer has no IOSurface"))?;
        let mut cv_texture = ptr::null_mut();
        // SAFETY: AVPlayer's copy handed us an initialized image; dimensions and format
        // match its single plane. CVMetalTextureCache makes a live binding, not a copy.
        let status = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                &state.cache,
                pixel,
                None,
                MTLPixelFormat::BGRA8Unorm_sRGB,
                width,
                height,
                0,
                NonNull::from(&mut cv_texture),
            )
        };
        // SAFETY: Core Video transfers the Create result's +1 reference to us.
        let cv_texture = NonNull::new(cv_texture).map(|raw| unsafe { CFRetained::from_raw(raw) });
        let cv_texture = cv_texture
            .filter(|_| status == kCVReturnSuccess)
            .ok_or(MappingError {
                reason: "CVMetalTextureCacheCreateTextureFromImage",
                code: Some(status),
                retry: true,
            })?;
        let mut ll = [f32::NAN; 2];
        let mut lr = ll;
        let mut ur = ll;
        let mut ul = ll;
        // SAFETY: Core Video writes exactly two f32 coordinates to each array.
        unsafe {
            CVMetalTextureGetCleanTexCoords(
                &cv_texture,
                ll.as_mut_ptr(),
                lr.as_mut_ptr(),
                ur.as_mut_ptr(),
                ul.as_mut_ptr(),
            )
        };
        check_mapped_geometry(CVMetalTextureIsFlipped(&cv_texture), [ll, lr, ur, ul])?;
        let texture = CVMetalTextureGetTexture(&cv_texture)
            .ok_or_else(|| MappingError::incompatible("CVMetalTexture has no MTLTexture"))?;
        if !texture
            .iosurface()
            .is_some_and(|raw| Retained::as_ptr(&raw) == CFRetained::as_ptr(&surface).as_ptr())
            || texture.iosurfacePlane() != 0
        {
            return Err(MappingError::incompatible(
                "MTLTexture does not alias the source IOSurface plane",
            ));
        }
        // SAFETY: both wrappers describe the same Objective-C id<MTLTexture>; take a
        // second +1 for HAL. The CVMetalTexture and original CVPixelBuffer outlive use.
        let raw = unsafe {
            metal::TextureRef::from_ptr(Retained::as_ptr(&texture).cast_mut().cast()).to_owned()
        };
        if texture.isFramebufferOnly()
            || raw.device().as_ptr() != state.device.as_ptr()
            || raw.pixel_format() != metal::MTLPixelFormat::BGRA8Unorm_sRGB
            || raw.width() != width as u64
            || raw.height() != height as u64
            || raw.depth() != 1
            || raw.texture_type() != metal::MTLTextureType::D2
            || raw.array_length() != 1
            || raw.mipmap_level_count() != 1
            || raw.sample_count() != 1
            || !(raw.usage().is_empty() || raw.usage().contains(metal::MTLTextureUsage::ShaderRead))
        {
            return Err(MappingError::incompatible(
                "unexpected MTLTexture descriptor/device",
            ));
        }
        let format = wgpu::TextureFormat::Bgra8UnormSrgb;
        let size = wgpu::Extent3d {
            width: width as u32,
            height: height as u32,
            depth_or_array_layers: 1,
        };
        // SAFETY: exact matching Metal descriptor, initialized frame, same MTLDevice.
        // Usage is sampling only. Core 24.0.5 sets ClearMode::None and passes
        // init=false to Texture::new (no uninitialized layers, see audit docs).
        let texture = unsafe {
            let hal = wgpu::hal::metal::Device::texture_from_raw(
                raw,
                format,
                metal::MTLTextureType::D2,
                1,
                1,
                wgpu::hal::CopyExtent {
                    width: size.width,
                    height: size.height,
                    depth: 1,
                },
            );
            state
                .render
                .device
                .create_texture_from_hal::<wgpu::hal::api::Metal>(
                    hal,
                    &wgpu::TextureDescriptor {
                        label: Some("AVFoundation IOSurface BGRA"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                )
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let id = state.render.renderer.write().register_native_texture(
            &state.render.device,
            &view,
            wgpu::FilterMode::Linear,
        );
        if !state.described.replace(true) {
            eprintln!("native-video: imported IOSurface-backed BGRA8Unorm_sRGB {width}x{height} stride={stride}, exact wgpu MTLDevice");
        }
        let live = state.live.get() + 1;
        state.live.set(live);
        state.high_water.set(state.high_water.get().max(live));
        Ok(Picture {
            state: state.clone(),
            id,
            mapping: Some(Mapping {
                _texture: texture,
                _cv_texture: cv_texture,
                // SAFETY: AVPlayer's retained sample is live throughout this call.
                _pixel: unsafe { CFRetained::retain(NonNull::from(pixel)) },
            }),
        })
    }
}

// Missing from objc2-core-video 0.3.2. Signature from CoreVideo/CVMetalTexture.h.
extern "C" {
    fn CVMetalTextureGetCleanTexCoords(
        image: &CVMetalTexture,
        lower_left: *mut f32,
        lower_right: *mut f32,
        upper_right: *mut f32,
        upper_left: *mut f32,
    );
}

const FULL_TEXTURE_COORDS: [[f32; 2]; 4] = [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];

fn check_mapped_geometry(top_left: bool, clean_coords: [[f32; 2]; 4]) -> Result<(), MappingError> {
    // The SDK defines IsFlipped == true as a top-left origin, matching wgpu and
    // the CPU upload. Do not apply a second flip. Unknown mappings go to CPU.
    if !top_left {
        return Err(MappingError::incompatible(
            "CVMetalTexture origin is not top-left",
        ));
    }
    if clean_coords != FULL_TEXTURE_COORDS {
        return Err(MappingError::incompatible(
            "CVMetalTexture clean coordinates are not full-raster",
        ));
    }
    Ok(())
}

impl NativeFrameImporter for MetalVideo {
    fn renderer_error(&self) -> Option<&'static str> {
        self.0.lost.load(Ordering::Acquire).then_some(LOST_RENDERER)
    }

    fn import(&self, pixel: &CVPixelBuffer, texture_limit: usize) -> NativeFrameImport {
        if let Some(reason) = self.renderer_error() {
            return NativeFrameImport::RendererUnavailable(reason);
        }
        match self.map(pixel, texture_limit) {
            Ok(picture) => NativeFrameImport::Imported(Box::new(picture)),
            Err(MappingError {
                reason,
                code,
                retry,
            }) => {
                let mut reasons = self.0.reasons.borrow_mut();
                let count = reasons.entry(reason).or_default();
                if *count == 0 {
                    eprintln!("native-video: CPU fallback: {reason}; CVReturn={code:?}");
                }
                *count += 1;
                if retry {
                    NativeFrameImport::RetryCpuOutput(reason)
                } else {
                    NativeFrameImport::UseCpuFrame
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_device_destruction_reports_loss() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };

        fn resolve<T>(future: impl Future<Output = T>) -> T {
            let mut future = std::pin::pin!(future);
            let mut context = Context::from_waker(Waker::noop());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                    return value;
                }
                assert!(Instant::now() < deadline, "wgpu setup timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL,
            ..Default::default()
        });
        let adapter =
            resolve(instance.request_adapter(&Default::default())).expect("Metal adapter");
        let (device, _queue) = resolve(adapter.request_device(&Default::default(), None)).unwrap();
        let lost = watch_device_loss(&device, egui::Context::default());
        assert!(!lost.load(Ordering::Acquire));
        // Destroy only the dedicated test device, never a window renderer's device.
        device.destroy();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lost.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "device loss callback never arrived"
            );
            let _ = device.poll(wgpu::Maintain::Poll);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn metal_mapping_requires_top_left_and_full_normalized_coordinates() {
        assert!(check_mapped_geometry(true, FULL_TEXTURE_COORDS).is_ok());
        assert!(
            check_mapped_geometry(false, FULL_TEXTURE_COORDS)
                .unwrap_err()
                .retry
        );
        let mut cropped = FULL_TEXTURE_COORDS;
        cropped[0][0] = 0.25;
        assert!(check_mapped_geometry(true, cropped).unwrap_err().retry);
        cropped[0][0] = f32::NAN;
        assert!(check_mapped_geometry(true, cropped).unwrap_err().retry);
    }
}
