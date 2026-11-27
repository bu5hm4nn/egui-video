//! Context-bound video rendering for the native egui Glow painter.

#[cfg(feature = "diagnostics")]
use std::time::{Duration, Instant};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use anyhow::{anyhow, bail, ensure, Result};
use egui_glow::{
    glow::{self, HasContext as _},
    CallbackFn,
};
use parking_lot::Mutex;

use crate::{video_frame::YuvFrame, FrameStamp, QueuedFrame};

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
            crate::playback_trace::PlaybackTrace::install_ui_probe(ctx);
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

struct PlaneTextures {
    names: [glow::Texture; 3],
    sizes: [[i32; 2]; 3],
}

impl PlaneTextures {
    unsafe fn new(gl: &glow::Context) -> Result<Self> {
        let mut names = [None; 3];
        for name in &mut names {
            match unsafe { gl.create_texture() } {
                Ok(texture) => *name = Some(texture),
                Err(error) => {
                    for texture in names.into_iter().flatten() {
                        unsafe { gl.delete_texture(texture) };
                    }
                    bail!("Creating a Glow video plane texture: {error}");
                }
            }
        }
        Ok(Self {
            names: names.map(Option::unwrap),
            sizes: [[0; 2]; 3],
        })
    }

    unsafe fn upload(&mut self, gl: &glow::Context, frame: &YuvFrame, limit: u32) -> Result<()> {
        let planes = [frame.plane(0), frame.plane(1), frame.plane(2)];
        let luma = &planes[0];
        let chroma_size = [
            luma.width / 2 + luma.width % 2,
            luma.height / 2 + luma.height % 2,
        ];
        for (i, plane) in planes.iter().enumerate() {
            ensure!(
                plane.width > 0 && plane.height > 0 && plane.stride >= plane.width,
                "Invalid dimensions or stride for YUV plane {i}"
            );
            ensure!(
                plane.width as u32 <= limit && plane.height as u32 <= limit,
                "YUV plane {i} exceeds GL_MAX_TEXTURE_SIZE ({limit})"
            );
            ensure!(
                i == 0 || [plane.width, plane.height] == chroma_size,
                "Unexpected YUV420 chroma extent for plane {i}"
            );
            let required = (plane.height as usize - 1)
                .checked_mul(plane.stride as usize)
                .and_then(|offset| offset.checked_add(plane.width as usize));
            ensure!(
                required.is_some_and(|size| size <= plane.bytes.len()),
                "Not enough backing bytes for YUV plane {i}"
            );
        }

        unsafe {
            let _unpack = Unpack::for_client_slices(gl);
            for (i, plane) in planes.iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.names[i]));
                if self.sizes[i] != [plane.width, plane.height] {
                    if self.sizes[i] == [0; 2] {
                        for (param, value) in [
                            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                        ] {
                            gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
                        }
                    }
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::R8 as i32,
                        plane.width,
                        plane.height,
                        0,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(None),
                    );
                    self.sizes[i] = [plane.width, plane.height];
                }
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, plane.stride);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    plane.width,
                    plane.height,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(plane.bytes)),
                );
            }
        }
        Ok(())
    }

    unsafe fn bind(&self, gl: &glow::Context) {
        for (i, &texture) in self.names.iter().enumerate() {
            unsafe {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            }
        }
    }

    unsafe fn delete(self, gl: &glow::Context) {
        for texture in self.names {
            unsafe { gl.delete_texture(texture) };
        }
    }
}

// Two-dimensional one-byte pixels do not use UNPACK_IMAGE_HEIGHT, SKIP_IMAGES,
// SWAP_BYTES or LSB_FIRST. Avoid changing those (or any pack state).
const UNPACK_PARAMS: [u32; 4] = [
    glow::UNPACK_ALIGNMENT,
    glow::UNPACK_ROW_LENGTH,
    glow::UNPACK_SKIP_PIXELS,
    glow::UNPACK_SKIP_ROWS,
];

struct Unpack<'a> {
    gl: &'a glow::Context,
    values: [i32; 4],
    buffer: Option<glow::Buffer>,
}

impl<'a> Unpack<'a> {
    unsafe fn for_client_slices(gl: &'a glow::Context) -> Self {
        unsafe {
            let state = Self {
                gl,
                values: UNPACK_PARAMS.map(|param| gl.get_parameter_i32(param)),
                buffer: gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING),
            };
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
            gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
            state
        }
    }
}

impl Drop for Unpack<'_> {
    fn drop(&mut self) {
        unsafe {
            for (param, value) in UNPACK_PARAMS.into_iter().zip(self.values) {
                self.gl.pixel_store_i32(param, value);
            }
            self.gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, self.buffer);
        }
    }
}

struct TextureBindings<'a> {
    gl: &'a glow::Context,
    active: u32,
    textures: [Option<glow::Texture>; 3],
    samplers: [Option<glow::Sampler>; 3],
}

impl<'a> TextureBindings<'a> {
    unsafe fn save(gl: &'a glow::Context, sampler_objects: bool) -> Self {
        unsafe {
            let mut state = Self {
                gl,
                active: gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32,
                textures: [None; 3],
                samplers: [None; 3],
            };
            for i in 0..3 {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                state.textures[i] = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
                if sampler_objects {
                    state.samplers[i] = gl.get_parameter_sampler(glow::SAMPLER_BINDING);
                    if state.samplers[i].is_some() {
                        gl.bind_sampler(i as u32, None);
                    }
                }
            }
            state
        }
    }
}

impl Drop for TextureBindings<'_> {
    fn drop(&mut self) {
        unsafe {
            for i in 0..3 {
                self.gl.active_texture(glow::TEXTURE0 + i as u32);
                self.gl.bind_texture(glow::TEXTURE_2D, self.textures[i]);
                if self.samplers[i].is_some() {
                    self.gl.bind_sampler(i as u32, self.samplers[i]);
                }
            }
            self.gl.active_texture(self.active);
        }
    }
}

struct DrawBindings<'a> {
    gl: &'a glow::Context,
    program: Option<glow::Program>,
    vao: Option<glow::VertexArray>,
}

impl<'a> DrawBindings<'a> {
    unsafe fn save(gl: &'a glow::Context) -> Self {
        unsafe {
            Self {
                gl,
                program: gl.get_parameter_program(glow::CURRENT_PROGRAM),
                vao: gl.get_parameter_vertex_array(glow::VERTEX_ARRAY_BINDING),
            }
        }
    }
}

impl Drop for DrawBindings<'_> {
    fn drop(&mut self) {
        unsafe {
            self.gl.use_program(self.program);
            self.gl.bind_vertex_array(self.vao);
        }
    }
}

struct Pipeline {
    program: glow::Program,
    vao: glow::VertexArray,
    uv: glow::UniformLocation,
    luma_size: glow::UniformLocation,
    chroma_size: glow::UniformLocation,
    chroma_offset: glow::UniformLocation,
    rgb: [glow::UniformLocation; 3],
}

impl Pipeline {
    unsafe fn new(gl: &glow::Context) -> Result<Self> {
        unsafe {
            let vs = compile_shader(gl, glow::VERTEX_SHADER, VERTEX_SHADER, "vertex")?;
            let fs = compile_shader(gl, glow::FRAGMENT_SHADER, FRAGMENT_SHADER, "fragment");
            let program = fs.and_then(|fs| {
                let result = link_program(gl, vs, fs);
                gl.delete_shader(fs);
                result
            });
            gl.delete_shader(vs);
            let program = program?;
            let result = Self::from_program(gl, program);
            if result.is_err() {
                gl.delete_program(program);
            }
            result
        }
    }

    unsafe fn from_program(gl: &glow::Context, program: glow::Program) -> Result<Self> {
        unsafe {
            let loc = |name| {
                gl.get_uniform_location(program, name)
                    .ok_or_else(|| anyhow!("Missing GLSL video uniform `{name}`"))
            };
            let uv = loc("uv_transform")?;
            let luma_size = loc("luma_size")?;
            let chroma_size = loc("chroma_size")?;
            let chroma_offset = loc("chroma_offset")?;
            let rgb = [loc("rgb_r")?, loc("rgb_g")?, loc("rgb_b")?];
            let samplers = [loc("plane_y")?, loc("plane_u")?, loc("plane_v")?];
            let previous = gl.get_parameter_program(glow::CURRENT_PROGRAM);
            gl.use_program(Some(program));
            for (i, loc) in samplers.iter().enumerate() {
                gl.uniform_1_i32(Some(loc), i as i32);
            }
            gl.use_program(previous);
            check_gl(gl, "setting up the GLSL video program")?;
            let vao = gl
                .create_vertex_array()
                .map_err(|error| anyhow!("Creating the video VAO: {error}"))?;
            if let Err(error) = check_gl(gl, "creating the video VAO") {
                gl.delete_vertex_array(vao);
                return Err(error);
            }
            Ok(Self {
                program,
                vao,
                uv,
                luma_size,
                chroma_size,
                chroma_offset,
                rgb,
            })
        }
    }

    unsafe fn prepare_draw(
        &self,
        gl: &glow::Context,
        uv: [f32; 4],
        frame: &UploadedFrame,
        textures: &PlaneTextures,
    ) {
        unsafe {
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.uniform_4_f32_slice(Some(&self.uv), &uv);
            let [width, height] = textures.sizes[0];
            gl.uniform_2_f32(Some(&self.luma_size), width as f32, height as f32);
            let [width, height] = textures.sizes[1];
            gl.uniform_2_f32(Some(&self.chroma_size), width as f32, height as f32);
            gl.uniform_2_f32_slice(Some(&self.chroma_offset), &frame.chroma_offset);
            for (loc, coefficients) in self.rgb.iter().zip(&frame.coefficients) {
                gl.uniform_4_f32_slice(Some(loc), coefficients);
            }
        }
    }

    unsafe fn delete(self, gl: &glow::Context) {
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_program(self.program);
        }
    }
}

unsafe fn compile_shader(
    gl: &glow::Context,
    kind: u32,
    source: &str,
    name: &str,
) -> Result<glow::Shader> {
    unsafe {
        let shader = gl
            .create_shader(kind)
            .map_err(|err| anyhow!("Creating the video {name} shader: {err}"))?;
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            bail!("GLSL 150 video {name} shader compilation failed: {log}");
        }
        Ok(shader)
    }
}

unsafe fn link_program(
    gl: &glow::Context,
    vs: glow::Shader,
    fs: glow::Shader,
) -> Result<glow::Program> {
    unsafe {
        let program = gl
            .create_program()
            .map_err(|err| anyhow!("Creating the video program: {err}"))?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.detach_shader(program, vs);
        gl.detach_shader(program, fs);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            bail!("GLSL 150 video program link failed: {log}");
        }
        Ok(program)
    }
}

unsafe fn check_gl(gl: &glow::Context, stage: &str) -> Result<()> {
    let error = unsafe { gl.get_error() };
    ensure!(
        error == glow::NO_ERROR,
        "OpenGL error 0x{error:04x} while {stage}"
    );
    Ok(())
}

const VERTEX_SHADER: &str = r#"#version 150
uniform vec4 uv_transform;
out vec2 uv;

void main() {
    // One oversized triangle, no vertex buffers. FFmpeg row zero is at the top.
    vec2 p = vec2(gl_VertexID == 1 ? 2.0 : 0.0, gl_VertexID == 2 ? 2.0 : 0.0);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
    uv = uv_transform.xy + vec2(p.x, 1.0 - p.y) * uv_transform.zw;
}
"#;

const FRAGMENT_SHADER: &str = r#"#version 150
uniform sampler2D plane_y;
uniform sampler2D plane_u;
uniform sampler2D plane_v;
uniform vec2 luma_size;
uniform vec2 chroma_size;
uniform vec2 chroma_offset;
uniform vec4 rgb_r;
uniform vec4 rgb_g;
uniform vec4 rgb_b;
in vec2 uv;
out vec4 color;

void main() {
    vec2 luma_center = uv * luma_size - vec2(0.5);
    vec2 chroma_uv = ((luma_center - chroma_offset) * 0.5 + vec2(0.5)) / chroma_size;
    vec4 yuv = vec4(texture(plane_y, uv).r, texture(plane_u, chroma_uv).r,
                    texture(plane_v, chroma_uv).r, 1.0);
    vec3 rgb = vec3(dot(rgb_r, yuv), dot(rgb_g, yuv), dot(rgb_b, yuv));
    color = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, Rect};

    fn info(viewport: Rect, clip_rect: Rect, pixels_per_point: f32) -> egui::PaintCallbackInfo {
        egui::PaintCallbackInfo {
            viewport,
            clip_rect,
            pixels_per_point,
            screen_size_px: [200, 160],
        }
    }

    #[test]
    fn viewport_clamping_crops_original_top_left_uvs_at_retina_scale() {
        let viewport = Rect::from_min_max(pos2(-25.0, -20.0), pos2(75.0, 60.0));
        let info = info(viewport, Rect::EVERYTHING, 2.0);
        let geom = video_geometry(&info).unwrap();
        assert_eq!(geom.size, [150, 120]);
        assert_eq!(info.viewport_in_pixels().from_bottom_px, 40);
        assert_eq!(geom.uv, [0.25, 0.25, 0.75, 0.75]);
    }

    #[test]
    fn right_and_bottom_clamping_reduce_scale_without_changing_origin() {
        let viewport = Rect::from_min_max(pos2(50.0, 40.0), pos2(150.0, 120.0));
        let geom = video_geometry(&info(viewport, Rect::EVERYTHING, 2.0)).unwrap();
        assert_eq!(geom.size, [100, 80]);
        assert_eq!(geom.uv, [0.0, 0.0, 0.5, 0.5]);
    }

    #[test]
    fn scissor_only_clipping_does_not_stretch_video() {
        let viewport = Rect::from_min_max(pos2(12.3, 3.1), pos2(60.3, 50.2));
        let clip = Rect::from_min_max(pos2(20.0, 20.0), pos2(60.0, 40.0));
        let geom = video_geometry(&info(viewport, clip, 1.5)).unwrap();
        assert_eq!(geom.size, [72, 70]);
        assert_eq!(geom.uv, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn empty_rounded_or_disjoint_rects_are_invisible() {
        let viewport = Rect::from_min_max(pos2(10.0, 10.0), pos2(20.0, 20.0));
        let tiny = Rect::from_min_max(pos2(10.0, 10.0), pos2(10.1, 10.1));
        let touching = Rect::from_min_max(pos2(20.0, 20.0), pos2(30.0, 30.0));
        let offscreen = Rect::from_min_max(pos2(-10.0, -10.0), pos2(0.0, 0.0));
        assert!(video_geometry(&info(viewport, tiny, 1.0)).is_none());
        assert!(video_geometry(&info(viewport, touching, 1.0)).is_none());
        assert!(video_geometry(&info(offscreen, Rect::EVERYTHING, 1.0)).is_none());
    }

    #[cfg(target_os = "macos")]
    mod native_gl {
        use super::*;
        use ffmpeg_next::{color, ffi, format::Pixel, frame::Video};
        use std::{
            ffi::{c_char, c_int, c_void, CStr, CString},
            ptr,
        };

        const FRAME_SIDE: i32 = 5;
        const TARGET_SIDE: i32 = FRAME_SIDE + 2;
        const UNPACK_STATE: [(u32, i32); 4] = [
            (glow::UNPACK_ALIGNMENT, 8),
            (glow::UNPACK_ROW_LENGTH, 13),
            (glow::UNPACK_SKIP_PIXELS, 2),
            (glow::UNPACK_SKIP_ROWS, 1),
        ];

        #[link(name = "OpenGL", kind = "framework")]
        unsafe extern "C" {
            fn CGLChoosePixelFormat(
                attrs: *const c_int,
                format: *mut *mut c_void,
                count: *mut c_int,
            ) -> c_int;
            fn CGLReleasePixelFormat(format: *mut c_void);
            fn CGLCreateContext(
                format: *mut c_void,
                shared: *mut c_void,
                context: *mut *mut c_void,
            ) -> c_int;
            fn CGLGetCurrentContext() -> *mut c_void;
            fn CGLSetCurrentContext(context: *mut c_void) -> c_int;
            fn CGLReleaseContext(context: *mut c_void);
            fn CGLErrorString(error: c_int) -> *const c_char;
        }

        struct CurrentContext {
            context: *mut c_void,
            previous: *mut c_void,
        }

        impl CurrentContext {
            fn new() -> Result<Self> {
                // kCGLPFAOpenGLProfile, kCGLOGLPVersion_3_2_Core, terminator.
                let attrs = [99, 0x3200, 0];
                let mut format = ptr::null_mut();
                let mut count = 0;
                let mut context = ptr::null_mut();
                unsafe {
                    cgl_ok(
                        CGLChoosePixelFormat(attrs.as_ptr(), &mut format, &mut count),
                        "CGLChoosePixelFormat",
                    )?;
                    ensure!(!format.is_null(), "CGL returned no core pixel format");
                    let status = CGLCreateContext(format, ptr::null_mut(), &mut context);
                    CGLReleasePixelFormat(format);
                    cgl_ok(status, "CGLCreateContext")?;
                    ensure!(!context.is_null(), "CGL returned no context");
                    let current = Self {
                        context,
                        previous: CGLGetCurrentContext(),
                    };
                    cgl_ok(CGLSetCurrentContext(context), "CGLSetCurrentContext")?;
                    Ok(current)
                }
            }
        }

        impl Drop for CurrentContext {
            fn drop(&mut self) {
                unsafe {
                    if CGLGetCurrentContext() == self.context
                        && CGLSetCurrentContext(self.previous) != 0
                    {
                        CGLSetCurrentContext(ptr::null_mut());
                    }
                    CGLReleaseContext(self.context);
                }
            }
        }

        fn cgl_ok(status: c_int, operation: &str) -> Result<()> {
            if status != 0 {
                let detail = unsafe { CStr::from_ptr(CGLErrorString(status)) }.to_string_lossy();
                bail!("{operation} returned {status}: {detail}");
            }
            Ok(())
        }

        struct Target<'a> {
            gl: &'a glow::Context,
            renderer: GlowVideoRenderer,
            fbo: Option<glow::Framebuffer>,
            color: Option<glow::Renderbuffer>,
            pbo: Option<glow::Buffer>,
        }

        impl<'a> Target<'a> {
            fn new(gl: &'a Arc<glow::Context>) -> Result<Self> {
                // No drawable/pbuffer is needed: all pixels live on this FBO.
                let mut target = Self {
                    gl,
                    renderer: unsafe { GlowVideoRenderer::new(gl)? },
                    fbo: None,
                    color: None,
                    pbo: None,
                };
                unsafe {
                    target.fbo = Some(gl.create_framebuffer().map_err(anyhow::Error::msg)?);
                    target.color = Some(gl.create_renderbuffer().map_err(anyhow::Error::msg)?);
                    gl.bind_framebuffer(glow::FRAMEBUFFER, target.fbo);
                    gl.bind_renderbuffer(glow::RENDERBUFFER, target.color);
                    gl.renderbuffer_storage(
                        glow::RENDERBUFFER,
                        glow::RGBA8,
                        TARGET_SIDE,
                        TARGET_SIDE,
                    );
                    gl.framebuffer_renderbuffer(
                        glow::FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT0,
                        glow::RENDERBUFFER,
                        target.color,
                    );
                    gl.draw_buffer(glow::COLOR_ATTACHMENT0);
                    gl.read_buffer(glow::COLOR_ATTACHMENT0);
                    let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
                    ensure!(
                        status == glow::FRAMEBUFFER_COMPLETE,
                        "CGL test FBO incomplete: 0x{status:04x}"
                    );

                    target.pbo = Some(gl.create_buffer().map_err(anyhow::Error::msg)?);
                    gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, target.pbo);
                    gl.buffer_data_size(glow::PIXEL_UNPACK_BUFFER, 512, glow::STATIC_DRAW);
                    for (param, value) in UNPACK_STATE {
                        gl.pixel_store_i32(param, value);
                    }
                    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
                    gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
                    gl.disable(glow::DITHER);
                    gl.disable(glow::FRAMEBUFFER_SRGB);
                    gl.clear_color(0.0, 0.0, 0.0, 0.0);
                    gl.viewport(1, 1, FRAME_SIDE, FRAME_SIDE);
                    gl.scissor(1, 1, FRAME_SIDE, FRAME_SIDE);
                    check_gl(gl, "setting up the CGL test target")?;
                }
                Ok(target)
            }
        }

        impl Drop for Target<'_> {
            fn drop(&mut self) {
                let gl = self.gl;
                unsafe {
                    self.renderer.shutdown(gl);
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    gl.bind_renderbuffer(glow::RENDERBUFFER, None);
                    gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
                    if let Some(fbo) = self.fbo {
                        gl.delete_framebuffer(fbo);
                    }
                    if let Some(color) = self.color {
                        gl.delete_renderbuffer(color);
                    }
                    if let Some(pbo) = self.pbo {
                        gl.delete_buffer(pbo);
                    }
                }
            }
        }

        fn padded_frame(matrix: color::Space, limit: u32) -> Result<YuvFrame> {
            let mut video = Video::empty();
            video.set_format(Pixel::YUV420P);
            video.set_width(FRAME_SIDE as u32);
            video.set_height(FRAME_SIDE as u32);
            video.set_color_range(color::Range::MPEG);
            video.set_color_space(matrix);
            // FFmpeg's aligned allocation backs each full strided data_mut view.
            let status = unsafe {
                let frame = video.as_mut_ptr();
                (*frame).chroma_location = ffi::AVChromaLocation::AVCHROMA_LOC_LEFT;
                ffi::av_frame_get_buffer(frame, 32)
            };
            ensure!(status >= 0, "av_frame_get_buffer returned {status}");
            let source: [&[u8]; 3] = [
                &[
                    90, 90, 90, 90, 90, 95, 95, 95, 95, 95, 115, 115, 115, 115, 115, 134, 134, 134,
                    134, 134, 150, 150, 150, 150, 150,
                ],
                &[96, 128, 145, 125, 136, 164, 125, 136, 164],
                &[176, 135, 115, 119, 130, 94, 119, 130, 94],
            ];
            for (plane, values) in source.into_iter().enumerate() {
                let width = video.plane_width(plane) as usize;
                let stride = video.stride(plane);
                assert!(stride > width);
                let bytes = video.data_mut(plane);
                bytes.fill(0xd3); // Not a valid substitute for any active patch.
                for (row, values) in bytes
                    .chunks_exact_mut(stride)
                    .zip(values.chunks_exact(width))
                {
                    row[..width].copy_from_slice(values);
                }
            }
            YuvFrame::new(video, limit)
                .map_err(|(_, reason)| anyhow!("synthetic YUV frame rejected: {reason}"))
        }

        #[test]
        #[ignore = "requires a native macOS GUI session with desktop OpenGL"]
        fn offscreen_cgl_yuv_readback() -> Result<()> {
            let _current = CurrentContext::new()?;
            let gl = Arc::new(unsafe {
                glow::Context::from_loader_function(|name| {
                    let name = CString::new(name).unwrap();
                    libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()).cast_const()
                })
            });
            let target = Target::new(&gl)?;
            let ctx = egui::Context::default();
            let other = egui::Context::default();
            assert!(GlowVideoRenderer::for_context(&ctx).is_none());
            let installed = unsafe { GlowVideoRenderer::install(&ctx, &gl)? };
            let reinstalled = unsafe { GlowVideoRenderer::install(&ctx, &gl)? };
            assert!(Arc::ptr_eq(&installed.0, &target.renderer.0));
            assert!(Arc::ptr_eq(&installed.0, &reinstalled.0));
            assert!(GlowVideoRenderer::for_context(&other).is_none());
            #[cfg(feature = "from_bytes")]
            {
                ffmpeg_next::init()?;
                let mut clip = b"YUV4MPEG2 W4 H4 F25:1 Ip A1:1 C420jpeg\nFRAME\n".to_vec();
                clip.extend([128; 24]);
                assert!(crate::Player::new_from_bytes(&ctx, &clip)?.uses_gpu());
                assert!(!crate::Player::new_from_bytes(&other, &clip)?.uses_gpu());
            }
            let slot = target.renderer.slot();
            // Limited-range reference RGBA8 values, ordered top-left, top-right,
            // bottom-left, bottom-right. The same YUV samples use both matrices.
            let references = [
                (
                    color::Space::SMPTE170M,
                    [
                        [163, 60, 22, 255],
                        [65, 90, 120, 255],
                        [142, 165, 150, 255],
                        [102, 170, 229, 255],
                    ],
                ),
                (
                    color::Space::BT709,
                    [
                        [172, 67, 19, 255],
                        [63, 89, 122, 255],
                        [140, 161, 150, 255],
                        [95, 166, 232, 255],
                    ],
                ),
            ];
            for (i, (matrix, expected)) in references.into_iter().enumerate() {
                let frame = QueuedFrame {
                    frame: padded_frame(matrix, target.renderer.max_texture_size())?,
                    stamp: FrameStamp {
                        epoch: 1,
                        sequence: i as u64 + 1,
                        #[cfg(feature = "diagnostics")]
                        media_ms: None,
                        #[cfg(feature = "diagnostics")]
                        published_at: Instant::now(),
                    },
                };
                unsafe {
                    gl.disable(glow::SCISSOR_TEST);
                    gl.clear(glow::COLOR_BUFFER_BIT);
                    gl.enable(glow::SCISSOR_TEST);
                    // Call the same slot path as the callback, with the viewport
                    // and scissor already set as they would be by egui Glow.
                    let painted = {
                        let renderer = &target.renderer.0;
                        let mut state = renderer.state.lock();
                        let State {
                            pipeline, slots, ..
                        } = &mut *state;
                        slots.get_mut(&slot.id).unwrap().paint(
                            &gl,
                            renderer,
                            pipeline.as_ref().unwrap(),
                            [0.0, 0.0, 1.0, 1.0],
                            Some(&frame),
                            &|epoch| epoch == 1,
                        )?
                    };
                    #[cfg(feature = "diagnostics")]
                    assert_eq!(painted.uploaded.unwrap().0.sequence, frame.stamp.sequence);
                    assert_eq!(painted.drawn.unwrap().sequence, frame.stamp.sequence);
                    for (param, value) in UNPACK_STATE {
                        assert_eq!(
                            gl.get_parameter_i32(param),
                            value,
                            "unpack parameter 0x{param:04x}"
                        );
                    }
                    assert_eq!(
                        gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING),
                        target.pbo
                    );

                    let mut rgba = [0u8; (TARGET_SIDE * TARGET_SIDE * 4) as usize];
                    gl.read_pixels(
                        0,
                        0,
                        TARGET_SIDE,
                        TARGET_SIDE,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut rgba)),
                    );
                    check_gl(&gl, "reading the CGL video FBO")?;
                    let pixel = |x, y| {
                        let offset = ((y * TARGET_SIDE + x) * 4) as usize;
                        <[u8; 4]>::try_from(&rgba[offset..offset + 4]).unwrap()
                    };
                    let corners = [
                        (1, FRAME_SIDE),
                        (FRAME_SIDE, FRAME_SIDE),
                        (1, 1),
                        (FRAME_SIDE, 1),
                    ];
                    for ((x, y), want) in corners.into_iter().zip(expected) {
                        let actual = pixel(x, y);
                        assert!(
                            actual
                                .into_iter()
                                .zip(want)
                                .all(|(a, b)| a.abs_diff(b) <= 2),
                            "{matrix:?} pixel ({x}, {y}): got {actual:?}, expected {want:?}"
                        );
                    }
                    assert_eq!(
                        pixel(0, 0),
                        [0; 4],
                        "draw must leave the clear border untouched"
                    );
                }
            }
            slot.release();
            let output = ctx.run(egui::RawInput::default(), |_| {});
            assert_eq!(
                output
                    .shapes
                    .iter()
                    .filter(|shape| matches!(shape.shape, egui::Shape::Callback(_)))
                    .count(),
                1,
                "end-of-pass cleanup is scheduled only once, even after reinstallation"
            );
            unsafe { installed.shutdown(&gl) };
            assert!(GlowVideoRenderer::for_context(&ctx).is_none());
            Ok(())
        }
    }
}
