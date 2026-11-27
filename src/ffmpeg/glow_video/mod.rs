//! Context-bound video rendering for the native egui Glow painter.

#[cfg(feature = "diagnostics")]
use std::time::{Duration, Instant};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use anyhow::{anyhow, ensure, Result};
use egui_glow::{
    glow::{self, HasContext as _},
    CallbackFn,
};
use parking_lot::Mutex;

#[cfg(all(test, target_os = "macos"))]
use crate::ffmpeg::video_frame::YuvFrame;
use crate::ffmpeg::{FrameStamp, QueuedFrame};

mod pipeline;
use pipeline::{check_gl, DrawBindings, Pipeline, PlaneTextures, TextureBindings};

/// A native desktop OpenGL video renderer shared by players on one Glow context.
///
/// Install it once per egui context with [`Self::install`] to use the ordinary
/// player constructors. Use [`Self::new`] for per-player opt-in instead. Call
/// [`Self::shutdown`] before destroying the GL context.
#[derive(Clone)]
pub struct GlowVideoRenderer(Arc<Renderer>);

struct Renderer {
    gl: Weak<glow::Context>,
    max_texture_size: u32,
    max_viewport: [i32; 2],
    sampler_objects: bool,
    state: Mutex<State>,
}

// Hold the resources until explicit shutdown, even if all current players/handles
// are gone. Weak context keys neither keep contexts alive nor allow address reuse.
static RENDERERS: Mutex<Vec<Arc<Renderer>>> = Mutex::new(Vec::new());

struct State {
    pipeline: Option<Pipeline>,
    next_slot: u64,
    slots: HashMap<u64, SlotState>,
    retired: Vec<PlaneTextures>,
}

pub(crate) struct GlowVideoSlot {
    renderer: GlowVideoRenderer,
    id: u64,
}

pub(crate) enum GlowVideoEvent {
    #[cfg(feature = "diagnostics")]
    Uploaded {
        stamp: FrameStamp,
        elapsed: Duration,
        allocated: bool,
    },
    Drawn {
        stamp: FrameStamp,
    },
    Failed {
        frame: Option<QueuedFrame>,
        reason: String,
    },
}

impl GlowVideoRenderer {
    /// Registers GPU video for new players created with `ctx` and schedules
    /// texture cleanup automatically at the end of each egui pass. On error,
    /// callers can continue to use CPU video without registering a renderer.
    ///
    /// Keep this handle for [`Self::shutdown`] while the matching GL context
    /// is still current (for example, in eframe's Glow `on_exit` hook).
    ///
    /// # Safety
    /// `gl` must be the actual OpenGL context current on this thread and must
    /// use the same `Arc` as the Glow painter that renders `ctx`.
    pub unsafe fn install(ctx: &egui::Context, gl: &Arc<glow::Context>) -> Result<Self> {
        let renderer = unsafe { Self::new(gl)? };
        let add_cleanup = ctx.data_mut(|data| {
            let id = Self::registration_id();
            let first = data.get_temp::<Weak<Renderer>>(id).is_none();
            data.insert_temp(id, Arc::downgrade(&renderer.0));
            first
        });
        if add_cleanup {
            #[cfg(feature = "diagnostics")]
            crate::ffmpeg::playback_trace::PlaybackTrace::install_ui_probe(ctx);
            ctx.on_end_pass(
                "egui-video Glow cleanup",
                Arc::new(|ctx| {
                    if let Some(renderer) = Self::for_context(ctx) {
                        renderer.collect_garbage(&ctx.layer_painter(egui::LayerId::background()));
                    }
                }),
            );
        }
        Ok(renderer)
    }

    fn registration_id() -> egui::Id {
        egui::Id::new("egui-video::GlowVideoRenderer")
    }

    pub(crate) fn for_context(ctx: &egui::Context) -> Option<Self> {
        let renderer = ctx.data(|data| data.get_temp::<Weak<Renderer>>(Self::registration_id()))?;
        let renderer = renderer.upgrade()?;
        let active = renderer.gl.strong_count() > 0 && renderer.state.lock().pipeline.is_some();
        active.then_some(Self(renderer))
    }

    /// Initializes (or reuses) the video pipeline without changing the default for any player. An error means callers should
    /// use CPU rendering instead. Only desktop OpenGL 3.2+ is supported.
    ///
    /// # Safety
    /// `gl` must refer to the actual OpenGL context current on this thread. Use
    /// the same `Arc` as the Glow painter and a new `Arc` if the context is recreated.
    pub unsafe fn new(gl: &Arc<glow::Context>) -> Result<Self> {
        let key = Arc::downgrade(gl);
        let mut renderers = RENDERERS.lock();
        renderers.retain(|renderer| renderer.gl.strong_count() != 0);
        if let Some(renderer) = renderers.iter().find(|renderer| renderer.gl.ptr_eq(&key)) {
            return Ok(Self(renderer.clone()));
        }

        let version = gl.version();
        let desktop_version = (version.major, version.minor);
        ensure!(
            !version.is_embedded && desktop_version >= (3, 2),
            "Glow video requires desktop OpenGL 3.2 or newer (found {version:?}, ES: {})",
            version.is_embedded
        );
        let sampler_objects = desktop_version >= (3, 3)
            || gl.supported_extensions().contains("GL_ARB_sampler_objects");

        // The #version 150 shader compilation below is the GLSL capability check.
        let (max_texture_size, max_viewport, pipeline) = unsafe {
            let max_texture_size = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE);
            let fragment_units = gl.get_parameter_i32(glow::MAX_TEXTURE_IMAGE_UNITS);
            let mut max_viewport = [0; 2];
            gl.get_parameter_i32_slice(glow::MAX_VIEWPORT_DIMS, &mut max_viewport);
            check_gl(gl, "querying video capabilities")?;
            ensure!(
                fragment_units >= 3,
                "Glow video requires three fragment texture units (found {fragment_units})"
            );
            ensure!(
                max_texture_size > 0,
                "Invalid GL_MAX_TEXTURE_SIZE: {max_texture_size}"
            );
            ensure!(
                max_viewport[0] > 0 && max_viewport[1] > 0,
                "Invalid GL_MAX_VIEWPORT_DIMS: {max_viewport:?}"
            );
            (max_texture_size as u32, max_viewport, Pipeline::new(gl)?)
        };

        let renderer = Arc::new(Renderer {
            gl: key,
            max_texture_size,
            max_viewport,
            sampler_objects,
            state: Mutex::new(State {
                pipeline: Some(pipeline),
                next_slot: 0,
                slots: HashMap::new(),
                retired: Vec::new(),
            }),
        });
        renderers.push(renderer.clone());
        Ok(Self(renderer))
    }

    /// Deletes all video GL objects for this renderer, invalidating all clones.
    /// A different context is ignored; repeated calls are harmless.
    ///
    /// # Safety
    /// `gl` must represent the OpenGL context current on this thread.
    pub unsafe fn shutdown(&self, gl: &glow::Context) {
        if !self.0.matches(gl) {
            return;
        }
        let mut renderers = RENDERERS.lock();
        let mut state = self.0.state.lock();
        unsafe {
            for slot in state.slots.values_mut() {
                if let Some(textures) = slot.clear() {
                    textures.delete(gl);
                }
            }
            state.delete_retired(gl);
            if let Some(pipeline) = state.pipeline.take() {
                pipeline.delete(gl);
            }
        }
        renderers.retain(|renderer| !Arc::ptr_eq(renderer, &self.0));
    }

    /// Queues a non-drawing paint callback to free released textures. When using
    /// [`Self::new`] directly, call this from the UI even after removing the last
    /// player. [`Self::install`] calls it automatically.
    pub fn collect_garbage(&self, painter: &egui::Painter) {
        if self.0.state.lock().retired.is_empty() {
            return;
        }
        let renderer = self.clone();
        // Don't inherit the clip of the cleared or offscreen video widget.
        let ctx = painter.ctx();
        let screen = ctx.screen_rect();
        let painter = egui::Painter::new(ctx.clone(), painter.layer_id(), screen);
        painter.add(egui::PaintCallback {
            rect: screen,
            callback: Arc::new(CallbackFn::new(move |_info, painter| {
                let gl = painter.gl().as_ref();
                if renderer.0.matches(gl) {
                    // Glow invokes the callback with its context current.
                    unsafe { renderer.0.state.lock().delete_retired(gl) };
                }
            })),
        });
    }

    pub(crate) fn max_texture_size(&self) -> u32 {
        self.0.max_texture_size
    }

    pub(crate) fn slot(&self) -> GlowVideoSlot {
        let mut state = self.0.state.lock();
        let id = state.next_slot;
        state.next_slot = id.checked_add(1).expect("Glow video slot ID exhausted");
        state.slots.insert(id, SlotState::default());
        GlowVideoSlot {
            renderer: self.clone(),
            id,
        }
    }
}

impl Renderer {
    fn matches(&self, gl: &glow::Context) -> bool {
        // The Weak holds the allocation, so a new context cannot take this address.
        std::ptr::eq(self.gl.as_ptr(), gl)
    }
}

impl State {
    unsafe fn delete_retired(&mut self, gl: &glow::Context) {
        for textures in self.retired.drain(..) {
            unsafe { textures.delete(gl) };
        }
    }
}

impl GlowVideoSlot {
    /// Retires the current textures without giving up the slot. Previously built
    /// callbacks may not repopulate it, but new callbacks can upload again.
    pub(crate) fn release(&self) {
        let mut state = self.renderer.0.state.lock();
        let textures = state.slots.get_mut(&self.id).and_then(|slot| {
            slot.generation = slot.generation.wrapping_add(1);
            slot.clear()
        });
        state.retired.extend(textures);
    }

    pub(crate) fn paint_callback(
        &self,
        rect: egui::Rect,
        take: impl Fn() -> Option<QueuedFrame> + Send + Sync + 'static,
        valid_epoch: impl Fn(u64) -> bool + Send + Sync + 'static,
        feedback: impl Fn(GlowVideoEvent) + Send + Sync + 'static,
    ) -> egui::PaintCallback {
        let renderer = self.renderer.0.clone();
        let id = self.id;
        let generation = renderer.state.lock().slots[&id].generation;
        egui::PaintCallback {
            rect,
            callback: Arc::new(CallbackFn::new(move |info, painter| {
                let gl = painter.gl().as_ref();
                let matching_context = renderer.matches(gl);
                let geometry = video_geometry(&info);
                {
                    let mut state = renderer.state.lock();
                    if matching_context {
                        unsafe { state.delete_retired(gl) };
                    }
                    if geometry.is_none()
                        || !state
                            .slots
                            .get(&id)
                            .is_some_and(|slot| slot.generation == generation)
                    {
                        return;
                    }
                }
                let geometry = geometry.expect("visibility was checked before taking a frame");

                // Mailbox operations and reporting must not hold the renderer lock.
                let queued = take();
                let result = {
                    let mut state = renderer.state.lock();
                    let State {
                        pipeline,
                        slots,
                        retired,
                        ..
                    } = &mut *state;
                    let Some(slot) = slots
                        .get_mut(&id)
                        .filter(|slot| slot.generation == generation)
                    else {
                        return;
                    };
                    let result = if !matching_context {
                        Err(anyhow!(
                            "Glow video renderer does not belong to this paint context"
                        ))
                    } else if let Some(pipeline) = pipeline {
                        if geometry.size[0] > renderer.max_viewport[0]
                            || geometry.size[1] > renderer.max_viewport[1]
                        {
                            Err(anyhow!("Glow video viewport exceeds GL_MAX_VIEWPORT_DIMS"))
                        } else {
                            // The painter has made the matching context current and set viewport/scissor.
                            unsafe {
                                slot.paint(
                                    gl,
                                    &renderer,
                                    pipeline,
                                    geometry.uv,
                                    queued.as_ref(),
                                    &valid_epoch,
                                )
                            }
                        }
                    } else {
                        Err(anyhow!("Glow video renderer has been shut down"))
                    };
                    if result.is_err() {
                        retired.extend(slot.clear());
                    }
                    result
                };

                match result {
                    Ok(painted) => {
                        #[cfg(feature = "diagnostics")]
                        if let Some((stamp, elapsed, allocated)) = painted.uploaded {
                            feedback(GlowVideoEvent::Uploaded {
                                stamp,
                                elapsed,
                                allocated,
                            });
                        }
                        if let Some(stamp) = painted.drawn {
                            feedback(GlowVideoEvent::Drawn { stamp });
                        }
                    }
                    Err(error) => feedback(GlowVideoEvent::Failed {
                        frame: queued.filter(|frame| valid_epoch(frame.stamp.epoch)),
                        reason: error.to_string(),
                    }),
                }
            })),
        }
    }
}

impl Drop for GlowVideoSlot {
    fn drop(&mut self) {
        let mut state = self.renderer.0.state.lock();
        let textures = state.slots.remove(&self.id).and_then(|slot| slot.textures);
        state.retired.extend(textures);
    }
}

#[derive(Default)]
struct SlotState {
    generation: u64,
    textures: Option<PlaneTextures>,
    uploaded: Option<UploadedFrame>,
}

struct UploadedFrame {
    stamp: FrameStamp,
    coefficients: [[f32; 4]; 3],
    chroma_offset: [f32; 2],
}

#[derive(Default)]
struct Painted {
    #[cfg(feature = "diagnostics")]
    uploaded: Option<(FrameStamp, Duration, bool)>,
    drawn: Option<FrameStamp>,
}

impl SlotState {
    fn clear(&mut self) -> Option<PlaneTextures> {
        self.uploaded = None;
        self.textures.take()
    }

    unsafe fn paint(
        &mut self,
        gl: &glow::Context,
        renderer: &Renderer,
        pipeline: &Pipeline,
        uv: [f32; 4],
        queued: Option<&QueuedFrame>,
        valid_epoch: &impl Fn(u64) -> bool,
    ) -> Result<Painted> {
        let next = queued.filter(|next| {
            valid_epoch(next.stamp.epoch)
                && !self.uploaded.as_ref().is_some_and(|current| {
                    current.stamp.epoch == next.stamp.epoch
                        && current.stamp.sequence == next.stamp.sequence
                })
        });
        let mut painted = Painted::default();
        if next.is_none()
            && !self
                .uploaded
                .as_ref()
                .is_some_and(|frame| valid_epoch(frame.stamp.epoch))
        {
            return Ok(painted);
        }

        unsafe {
            check_gl(gl, "entering the Glow video callback")?;
            #[cfg(feature = "diagnostics")]
            let upload_started = next.map(|_| Instant::now());
            {
                let _bindings = TextureBindings::save(gl, renderer.sampler_objects);
                if let Some(next) = next {
                    if self.textures.is_none() {
                        self.textures = Some(PlaneTextures::new(gl)?);
                    }
                    let textures = self.textures.as_mut().unwrap();
                    #[cfg(feature = "diagnostics")]
                    let allocated = {
                        let luma = next.frame.plane(0);
                        textures.sizes[0] != [luma.width, luma.height]
                    };
                    textures.upload(gl, &next.frame, renderer.max_texture_size)?;
                    // All three uploads must have succeeded before this stamp is drawable.
                    check_gl(gl, "uploading YUV planes")?;
                    self.uploaded = Some(UploadedFrame {
                        stamp: next.stamp,
                        coefficients: next.frame.coefficients(),
                        chroma_offset: next.frame.chroma_offset(),
                    });
                    #[cfg(feature = "diagnostics")]
                    if let Some(started) = upload_started {
                        painted.uploaded = Some((next.stamp, started.elapsed(), allocated));
                    }
                }

                if let (Some(frame), Some(textures)) = (&self.uploaded, &self.textures) {
                    // Seek/stop can invalidate a stamp during upload or between repaints.
                    if valid_epoch(frame.stamp.epoch) {
                        let _bindings = DrawBindings::save(gl);
                        textures.bind(gl);
                        pipeline.prepare_draw(gl, uv, frame, textures);
                        if valid_epoch(frame.stamp.epoch) {
                            gl.draw_arrays(glow::TRIANGLES, 0, 3);
                            painted.drawn = Some(frame.stamp);
                        }
                    }
                }
            }
            check_gl(gl, "drawing Glow video or restoring GL state")?;
        }
        Ok(painted)
    }
}

struct VideoGeometry {
    uv: [f32; 4], // top-left offset, then scale, relative to the original viewport
    size: [i32; 2],
}

fn video_geometry(info: &egui::PaintCallbackInfo) -> Option<VideoGeometry> {
    let viewport = info.viewport_in_pixels();
    let clip = info.clip_rect_in_pixels();
    if viewport.width_px == 0
        || viewport.height_px == 0
        || clip.width_px == 0
        || clip.height_px == 0
        || viewport.left_px >= clip.left_px + clip.width_px
        || clip.left_px >= viewport.left_px + viewport.width_px
        || viewport.top_px >= clip.top_px + clip.height_px
        || clip.top_px >= viewport.top_px + viewport.height_px
    {
        return None;
    }

    // Match pinned egui's rounding, but keep the original edges before screen
    // clamping. Scissor-only clipping does not change the viewport transform.
    let edge = |coord: f32| f64::from((coord * info.pixels_per_point).round() as i32);
    let left = edge(info.viewport.min.x);
    let top = edge(info.viewport.min.y);
    let width = edge(info.viewport.max.x) - left;
    let height = edge(info.viewport.max.y) - top;
    Some(VideoGeometry {
        uv: [
            ((f64::from(viewport.left_px) - left) / width) as f32,
            ((f64::from(viewport.top_px) - top) / height) as f32,
            (f64::from(viewport.width_px) / width) as f32,
            (f64::from(viewport.height_px) / height) as f32,
        ],
        size: [viewport.width_px, viewport.height_px],
    })
}

#[cfg(test)]
mod tests;
