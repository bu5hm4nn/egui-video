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
    use crate::ffmpeg_next::{color, ffi, format::Pixel, frame::Video};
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
            anyhow::bail!("{operation} returned {status}: {detail}");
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
                gl.renderbuffer_storage(glow::RENDERBUFFER, glow::RGBA8, TARGET_SIDE, TARGET_SIDE);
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
            crate::ffmpeg_next::init()?;
            let mut clip = b"YUV4MPEG2 W4 H4 F25:1 Ip A1:1 C420jpeg\nFRAME\n".to_vec();
            clip.extend([128; 24]);
            assert!(crate::FfmpegPlayer::new_from_bytes(&ctx, &clip)?.uses_gpu());
            assert!(!crate::FfmpegPlayer::new_from_bytes(&other, &clip)?.uses_gpu());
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
