//! Owned decoder output and validated upload parameters for the SDR YUV path.

use crate::ffmpeg_next::{ffi, frame::Video};
use std::slice;

pub(crate) struct YuvFrame {
    video: Video,
    planes: [PlaneLayout; 3],
    color: Color,
}

pub(crate) struct Plane<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) stride: i32,
}

#[derive(Clone, Copy)]
struct PlaneLayout {
    width: i32,
    height: i32,
    stride: i32,
    len: usize,
}

struct Color {
    coefficients: [[f32; 4]; 3],
    chroma_offset: [f32; 2],
}

impl YuvFrame {
    /// Takes output from the software decoder. Its refcounted storage (including
    /// inter-row padding) must be initialized, as with FFmpeg's default software
    /// decoder allocator. This is not an adapter for uninitialized `Video::new`
    /// allocations. On rejection the original frame is available for CPU fallback.
    pub(crate) fn new(video: Video, max_texture_size: u32) -> Result<Self, (Video, String)> {
        match inspect(&video, max_texture_size) {
            Ok((planes, color)) => Ok(Self {
                video,
                planes,
                color,
            }),
            Err(reason) => Err((video, reason)),
        }
    }

    pub(crate) fn into_video(self) -> Video {
        self.video
    }

    /// Borrows Y, U or V (indices 0–2), including the gaps between rows but not
    /// the padding after the last row.
    pub(crate) fn plane(&self, index: usize) -> Plane<'_> {
        let PlaneLayout {
            width,
            height,
            stride,
            len,
        } = self.planes[index];
        // SAFETY: inspect validated this span inside one refcounted buffer. The
        // decoder initializes the storage and honors FFmpeg's buffer writability
        // rules. The owning Video is retained and cannot be mutated while borrowed.
        let bytes = unsafe { slice::from_raw_parts((*self.video.as_ptr()).data[index], len) };
        Plane {
            bytes,
            width,
            height,
            stride,
        }
    }

    /// Dot each row with [Y/255, U/255, V/255, 1] for gamma-coded RGB before clamping.
    pub(crate) fn coefficients(&self) -> [[f32; 4]; 3] {
        self.color.coefficients
    }

    /// Location of the first chroma sample relative to the first luma texel center.
    pub(crate) fn chroma_offset(&self) -> [f32; 2] {
        self.color.chroma_offset
    }
}

fn inspect(video: &Video, max_texture_size: u32) -> Result<([PlaneLayout; 3], Color), String> {
    let frame = unsafe { video.as_ptr() };
    if frame.is_null() {
        return Err("missing FFmpeg frame".into());
    }

    // SAFETY: Video keeps the non-null AVFrame alive. Read the format as an
    // integer (Video::format transmutes it to a Rust enum) and keep the strides
    // signed (Video::stride converts them to usize).
    unsafe {
        let format = (*frame).format;
        if format != ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as i32
            || !(*frame).hw_frames_ctx.is_null()
        {
            return Err(format!("expected software YUV420P (pixel format {format})"));
        }
        if video.is_interlaced() {
            return Err("interlaced video is not supported".into());
        }
        if [
            (*frame).crop_left,
            (*frame).crop_right,
            (*frame).crop_top,
            (*frame).crop_bottom,
        ] != [0; 4]
        {
            return Err("frame has unapplied crop metadata".into());
        }

        let (width, height) = ((*frame).width, (*frame).height);
        if width <= 0 || height <= 0 {
            return Err(format!("invalid frame dimensions {width}x{height}"));
        }
        if width as u32 > max_texture_size || height as u32 > max_texture_size {
            return Err(format!(
                "frame dimensions {width}x{height} exceed texture limit {max_texture_size}"
            ));
        }
        // Ceil-half without overflowing even at i32::MAX. The two chroma
        // planes are no larger than luma, so the texture limit covers all three.
        let (cw, ch) = (width / 2 + width % 2, height / 2 + height % 2);
        let plane = |index: usize, w, h| {
            let stride = (*frame).linesize[index];
            let data = (*frame).data[index];
            if stride < w {
                return Err(format!(
                    "invalid stride {stride} for plane {index} (width {w})"
                ));
            }
            if data.is_null() {
                return Err(format!("missing data for plane {index}"));
            }
            let len = ((h - 1) as usize)
                .checked_mul(stride as usize)
                .and_then(|rows| rows.checked_add(w as usize))
                .filter(|&len| len <= isize::MAX as usize)
                .ok_or_else(|| format!("byte span overflow for plane {index}"))?;

            // All video buffer references live in AVFrame.buf, not extended_buf.
            // Check against the actual data[] pointer: it may be shifted into a
            // buffer (e.g. by applied cropping), and planes can share a buffer.
            let backed = (*frame)
                .buf
                .into_iter()
                .take_while(|buf| !buf.is_null())
                .any(|buf| {
                    let base = (*buf).data;
                    !base.is_null()
                        && data.addr().checked_add(len).is_some()
                        && data
                            .addr()
                            .checked_sub(base.addr())
                            .and_then(|offset| (*buf).size.checked_sub(offset))
                            .is_some_and(|remaining| len <= remaining)
                });
            if !backed {
                return Err(format!("plane {index} byte span is outside frame buffers"));
            }
            Ok(PlaneLayout {
                width: w,
                height: h,
                stride,
                len,
            })
        };
        let planes = [
            plane(0, width, height)?,
            plane(1, cw, ch)?,
            plane(2, cw, ch)?,
        ];

        // These C enums may carry unknown numeric tags. Read their underlying
        // 32-bit representations without creating an invalid Rust enum value.
        let color = color_parameters(
            (&raw const (*frame).color_range).cast::<u32>().read(),
            (&raw const (*frame).colorspace).cast::<u32>().read(),
            (&raw const (*frame).color_trc).cast::<u32>().read(),
            (&raw const (*frame).chroma_location).cast::<u32>().read(),
        )?;
        Ok((planes, color))
    }
}

fn color_parameters(range: u32, matrix: u32, transfer: u32, siting: u32) -> Result<Color, String> {
    use ffi::{
        AVChromaLocation::*, AVColorRange::*, AVColorSpace::*, AVColorTransferCharacteristic::*,
    };

    let (y_min, y_span, c_span) = match range {
        r if r == AVCOL_RANGE_JPEG as u32 => (0., 255., 255.),
        r if r == AVCOL_RANGE_MPEG as u32 || r == AVCOL_RANGE_UNSPECIFIED as u32 => {
            (16., 219., 224.)
        }
        _ => return Err(format!("unsupported color range {range}")),
    };
    let (kr, kb) = match matrix {
        m if m == AVCOL_SPC_BT709 as u32 => (0.2126, 0.0722),
        m if [
            AVCOL_SPC_UNSPECIFIED,
            AVCOL_SPC_BT470BG,
            AVCOL_SPC_SMPTE170M,
        ]
        .iter()
        .any(|&tag| m == tag as u32) =>
        {
            (0.299, 0.114)
        }
        _ => return Err(format!("unsupported color matrix {matrix}")),
    };
    // This path displays gamma-coded SDR, not linear or HDR content.
    if ![
        AVCOL_TRC_UNSPECIFIED,
        AVCOL_TRC_BT709,
        AVCOL_TRC_SMPTE170M,
        AVCOL_TRC_GAMMA22,
        AVCOL_TRC_GAMMA28,
        AVCOL_TRC_IEC61966_2_1,
    ]
    .iter()
    .any(|&tag| transfer == tag as u32)
    {
        return Err(format!("unsupported transfer characteristic {transfer}"));
    }
    let chroma_offset = match siting {
        s if s == AVCHROMA_LOC_CENTER as u32 => [0.5, 0.5],
        s if s == AVCHROMA_LOC_LEFT as u32 || s == AVCHROMA_LOC_UNSPECIFIED as u32 => [0., 0.5],
        _ => return Err(format!("unsupported chroma siting {siting}")),
    };

    let kg = 1. - kr - kb;
    let row = |u: f32, v: f32| {
        [
            255. / y_span,
            u * (255. / c_span),
            v * (255. / c_span),
            -y_min / y_span - (u + v) * (128. / c_span),
        ]
    };
    let coefficients = [
        row(0., 2. * (1. - kr)),
        row(-2. * kb * (1. - kb) / kg, -2. * kr * (1. - kr) / kg),
        row(2. * (1. - kb), 0.),
    ];
    Ok(Color {
        coefficients,
        chroma_offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffmpeg_next::{color, format::Pixel};

    fn odd_frame() -> Video {
        let mut video = Video::empty();
        video.set_format(Pixel::YUV420P);
        video.set_width(5);
        video.set_height(3);
        // Three shifted planes, sharing a zero-initialized buffer. The last row
        // of V ends exactly at the allocation boundary, without padding.
        unsafe {
            let frame = video.as_mut_ptr();
            let buf = ffi::av_buffer_allocz(45);
            assert!(!buf.is_null());
            (*frame).buf[0] = buf;
            for (index, (offset, stride, len)) in
                [(2, 8, 21), (26, 5, 8), (38, 4, 7)].into_iter().enumerate()
            {
                let data = (*buf).data.add(offset);
                (*frame).data[index] = data;
                (*frame).linesize[index] = stride;
                data.write(1 + index as u8);
                data.add(len - 1).write(11 + index as u8);
            }
        }
        video
    }

    fn accepted(video: Video, max: u32) -> YuvFrame {
        YuvFrame::new(video, max).unwrap_or_else(|(_, reason)| panic!("{reason}"))
    }

    fn rejected(video: Video, max: u32, expected: &str) {
        let original = unsafe { video.as_ptr() };
        let (video, reason) = YuvFrame::new(video, max).err().expect("expected fallback");
        assert!(reason.contains(expected), "{reason}");
        assert_eq!(unsafe { video.as_ptr() }, original);
    }

    #[test]
    fn padded_odd_planes_borrow_only_the_active_span() {
        let video = odd_frame();
        let original = unsafe { video.as_ptr() };
        let yuv = accepted(video, 5);
        for (index, expected) in [(5, 3, 8, 21), (3, 2, 5, 8), (3, 2, 4, 7)]
            .into_iter()
            .enumerate()
        {
            let p = yuv.plane(index);
            assert_eq!((p.width, p.height, p.stride, p.bytes.len()), expected);
            assert_eq!(p.bytes.as_ptr(), unsafe { (*original).data[index] });
            assert_eq!(p.bytes[0], 1 + index as u8);
            assert_eq!(p.bytes[p.bytes.len() - 1], 11 + index as u8);
        }
        assert_eq!(unsafe { yuv.into_video().as_ptr() }, original);
        fn assert_send<T: Send>() {}
        assert_send::<YuvFrame>();
    }

    #[test]
    fn rejects_invalid_dimensions_and_layouts() {
        rejected(odd_frame(), 4, "texture limit");
        let mut video = odd_frame();
        video.set_width(0);
        rejected(video, 8, "dimensions");
        let mut video = odd_frame();
        unsafe { (*video.as_mut_ptr()).height = -1 };
        rejected(video, u32::MAX, "dimensions");

        for stride in [-8, 0, 2] {
            let mut video = odd_frame();
            unsafe { (*video.as_mut_ptr()).linesize[1] = stride };
            rejected(video, 8, "stride");
        }
        let mut video = odd_frame();
        unsafe { (*video.as_mut_ptr()).data[1] = std::ptr::null_mut() };
        rejected(video, 8, "missing data");

        let mut video = odd_frame();
        unsafe {
            let frame = video.as_mut_ptr();
            (*frame).data[2] = (*frame).data[2].add(1);
        }
        rejected(video, 8, "outside frame buffers");
    }

    #[test]
    fn rejects_unsupported_format_and_metadata() {
        let mut video = odd_frame();
        video.set_format(Pixel::NV12);
        rejected(video, 8, "YUV420P");
        let mut video = odd_frame();
        unsafe { (*video.as_mut_ptr()).flags |= ffi::AV_FRAME_FLAG_INTERLACED };
        rejected(video, 8, "interlaced");
        let mut video = odd_frame();
        video.set_color_space(color::Space::BT2020NCL);
        rejected(video, 8, "matrix");
        for transfer in [
            color::TransferCharacteristic::SMPTE2084,
            color::TransferCharacteristic::ARIB_STD_B67,
        ] {
            let mut video = odd_frame();
            video.set_color_transfer_characteristic(transfer);
            rejected(video, 8, "transfer");
        }
        let mut video = odd_frame();
        unsafe { (*video.as_mut_ptr()).chroma_location = ffi::AVChromaLocation::AVCHROMA_LOC_TOP };
        rejected(video, 8, "siting");
        let mut video = odd_frame();
        unsafe { (*video.as_mut_ptr()).color_range = ffi::AVColorRange::AVCOL_RANGE_NB };
        rejected(video, 8, "range");
    }

    fn assert_rgb(frame: &YuvFrame, code: [u8; 3], expected: [f32; 3]) {
        let [y, u, v] = code.map(|c| f32::from(c) / 255.);
        for ([a, b, c, bias], expected) in frame.coefficients().into_iter().zip(expected) {
            let actual = a * y + b * u + c * v + bias;
            assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
        }
    }

    #[test]
    fn default_and_explicit_bt601_limited_colors() {
        for matrix in [
            color::Space::Unspecified,
            color::Space::BT470BG,
            color::Space::SMPTE170M,
        ] {
            let mut video = odd_frame();
            video.set_color_space(matrix);
            if matrix != color::Space::Unspecified {
                video.set_color_range(color::Range::MPEG);
                unsafe {
                    (*video.as_mut_ptr()).chroma_location = ffi::AVChromaLocation::AVCHROMA_LOC_LEFT
                };
            }
            let frame = accepted(video, 8);
            assert_eq!(frame.chroma_offset(), [0., 0.5]);
            assert_rgb(&frame, [16, 128, 128], [0.; 3]);
            assert_rgb(&frame, [126, 128, 128], [110. / 219.; 3]);
            assert_rgb(&frame, [235, 128, 128], [1.; 3]);
            assert_rgb(&frame, [100, 90, 180], [0.7090259, 0.27616027, 0.0829545]);
        }
    }

    #[test]
    fn bt709_limited_and_full_colors_with_center_siting() {
        let mut video = odd_frame();
        video.set_color_space(color::Space::BT709);
        video.set_color_transfer_characteristic(color::TransferCharacteristic::BT709);
        unsafe {
            (*video.as_mut_ptr()).chroma_location = ffi::AVChromaLocation::AVCHROMA_LOC_CENTER
        };
        let frame = accepted(video, 8);
        assert_eq!(frame.chroma_offset(), [0.5, 0.5]);
        assert_rgb(&frame, [100, 90, 180], [0.7491402, 0.30666816, 0.06877236]);

        let mut video = frame.into_video();
        video.set_color_range(color::Range::JPEG);
        let frame = accepted(video, 8);
        assert_rgb(&frame, [0, 128, 128], [0.; 3]);
        assert_rgb(&frame, [255, 128, 128], [1.; 3]);
        assert_rgb(&frame, [100, 90, 180], [0.71329254, 0.32461122, 0.11563608]);
    }
}
