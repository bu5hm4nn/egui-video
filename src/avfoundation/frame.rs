use super::{error, AvFoundationError};
use egui::{epaint::Vertex, pos2, vec2, Color32, ColorImage, Mesh, Pos2, Rect, TextureId, Vec2};
use objc2_core_video::*;

/// Core Graphics' linear track matrix, in the movie's top-left coordinate space.
#[derive(Clone, Copy)]
pub(super) struct Transform(pub [f64; 4]);

pub(super) struct Geometry {
    size: Vec2,
    corners: [Pos2; 4],
    uv: [Pos2; 4],
}

impl Geometry {
    fn new(transform: Transform, width: f64, height: f64, uv: Rect) -> Option<Self> {
        let [a, b, c, d] = transform.0;
        // Track translation cancels when we fit the transformed bounds into the widget.
        let raw = [
            [0.0, 0.0],
            [a * width, b * width],
            [c * height, d * height],
            [a * width + c * height, b * width + d * height],
        ];
        if !raw.iter().flatten().all(|v| (*v as f32).is_finite()) || a * d == b * c {
            return None;
        }
        let corners = raw.map(|[x, y]| pos2(x as f32, y as f32));
        let bounds = Rect::from_points(&corners);
        let size = bounds.size();
        if !size.is_finite() || size.min_elem() <= 0.0 {
            return None;
        }
        Some(Self {
            size,
            corners: corners.map(|point| {
                pos2(
                    (point.x - bounds.min.x) / size.x,
                    (point.y - bounds.min.y) / size.y,
                )
            }),
            uv: [
                uv.left_top(),
                uv.right_top(),
                uv.left_bottom(),
                uv.right_bottom(),
            ],
        })
    }

    pub(super) fn aspect(&self) -> f32 {
        self.size.x / self.size.y
    }

    pub(super) fn dimensions(&self) -> [u32; 2] {
        [
            self.size.x.round().max(1.0) as u32,
            self.size.y.round().max(1.0) as u32,
        ]
    }

    pub(super) fn mesh(&self, rect: Rect, texture: TextureId) -> Mesh {
        let scale = (rect.width() / self.size.x).min(rect.height() / self.size.y);
        let fit = Rect::from_center_size(rect.center(), self.size * scale);
        let mut mesh = Mesh::with_texture(texture);
        mesh.vertices = self
            .corners
            .iter()
            .zip(self.uv)
            .map(|(position, uv)| Vertex {
                pos: fit.min + vec2(position.x * fit.width(), position.y * fit.height()),
                uv,
                color: Color32::WHITE,
            })
            .collect();
        // egui meshes are rendered with no backface culling (including mirrored tracks).
        mesh.indices = vec![0, 1, 2, 2, 1, 3];
        mesh
    }
}

struct LockedBuffer<'a>(&'a CVPixelBuffer);

impl Drop for LockedBuffer<'_> {
    fn drop(&mut self) {
        // SAFETY: only constructed after a matching successful read-only lock.
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly) };
    }
}

pub(super) fn bgra_layout(
    pixel: &CVPixelBuffer,
) -> Result<(usize, usize, usize), AvFoundationError> {
    if CVPixelBufferGetPixelFormatType(pixel) != kCVPixelFormatType_32BGRA
        || CVPixelBufferIsPlanar(pixel)
    {
        return Err(error("AVFoundation returned a non-BGRA video frame"));
    }
    let width = CVPixelBufferGetWidth(pixel);
    let height = CVPixelBufferGetHeight(pixel);
    let stride = CVPixelBufferGetBytesPerRow(pixel);
    if byte_extent(width, height, stride).is_none_or(|len| len > CVPixelBufferGetDataSize(pixel)) {
        return Err(error("Invalid BGRA dimensions or row stride"));
    }
    Ok((width, height, stride))
}

pub(super) fn convert(
    pixel: &CVPixelBuffer,
    transform: Transform,
    max_side: usize,
) -> Result<(ColorImage, Geometry), AvFoundationError> {
    let (width, height, stride) = bgra_layout(pixel)?;
    let geometry = geometry(pixel, transform)?;

    // SAFETY: the retained, non-planar Core Video output is read only while locked.
    if unsafe { CVPixelBufferLockBaseAddress(pixel, CVPixelBufferLockFlags::ReadOnly) }
        != kCVReturnSuccess
    {
        return Err(error("Could not lock AVFoundation video frame"));
    }
    let _lock = LockedBuffer(pixel);
    let base = CVPixelBufferGetBaseAddress(pixel).cast::<u8>();
    if base.is_null() {
        return Err(error("Missing BGRA frame data"));
    }
    let image = bgra_image(width, height, max_side, |y| {
        // SAFETY: extent is checked against the reported allocation and isize::MAX;
        // slices cover only initialized pixel bytes, excluding any stride padding.
        unsafe { std::slice::from_raw_parts(base.add(y * stride), width * 4) }
    });
    Ok((image, geometry))
}

pub(super) fn geometry(
    pixel: &CVPixelBuffer,
    transform: Transform,
) -> Result<Geometry, AvFoundationError> {
    let width = CVPixelBufferGetWidth(pixel);
    let height = CVPixelBufferGetHeight(pixel);
    let display = CVImageBufferGetDisplaySize(pixel);
    let aperture = CVImageBufferGetCleanRect(pixel);
    let right = aperture.origin.x + aperture.size.width;
    let top = aperture.origin.y + aperture.size.height;
    // Core Video's aperture origin is bottom-left; the texture's UV origin is top-left.
    let uv = if aperture.origin.x >= 0.0
        && aperture.origin.y >= 0.0
        && aperture.size.width > 0.0
        && aperture.size.height > 0.0
        && right <= width as f64
        && top <= height as f64
    {
        Rect::from_min_max(
            pos2(
                (aperture.origin.x / width as f64) as f32,
                (1.0 - top / height as f64) as f32,
            ),
            pos2(
                (right / width as f64) as f32,
                (1.0 - aperture.origin.y / height as f64) as f32,
            ),
        )
    } else {
        Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0))
    };
    let (w, h) = if display.width > 0.0 && display.height > 0.0 {
        (display.width, display.height)
    } else {
        (width as f64, height as f64)
    };
    Geometry::new(transform, w, h, uv).ok_or_else(|| error("Invalid video track transform"))
}

fn byte_extent(width: usize, height: usize, stride: usize) -> Option<usize> {
    let row = width.checked_mul(4)?;
    if row == 0 || stride < row {
        return None;
    }
    let len = height
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row)?;
    (len <= isize::MAX as usize).then_some(len)
}

fn bgra_image<'a>(
    width: usize,
    height: usize,
    max_side: usize,
    row: impl Fn(usize) -> &'a [u8],
) -> ColorImage {
    let max_side = max_side.max(1);
    let scale = (max_side as f64 / width.max(height) as f64).min(1.0);
    let w = ((width as f64 * scale).round() as usize).max(1);
    let h = ((height as f64 * scale).round() as usize).max(1);
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        let row = row(y * height / h);
        if w == width {
            pixels.extend(
                row.chunks_exact(4)
                    .map(|c| Color32::from_rgb(c[2], c[1], c[0])),
            );
        } else {
            for x in 0..w {
                let i = (x * width / w) * 4;
                pixels.push(Color32::from_rgb(row[i + 2], row[i + 1], row[i]));
            }
        }
    }
    ColorImage {
        size: [w, h],
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_bgra_rows_and_texture_limit() {
        let bytes = [
            1, 2, 3, 0, 4, 5, 6, 0, 0xff, 0xff, 0xff, 0xff, 7, 8, 9, 0, 10, 11, 12, 0,
        ];
        assert_eq!(byte_extent(2, 2, 12), Some(bytes.len()));
        assert_eq!(byte_extent(2, 2, 7), None);
        assert_eq!(byte_extent(1, 0, 4), None);
        assert_eq!(byte_extent(usize::MAX, 2, 4), None);
        let row = |y| &bytes[y * 12..y * 12 + 8];
        let image = bgra_image(2, 2, 16, row);
        assert_eq!(image.size, [2, 2]);
        assert_eq!(
            image.pixels,
            [
                Color32::from_rgb(3, 2, 1),
                Color32::from_rgb(6, 5, 4),
                Color32::from_rgb(9, 8, 7),
                Color32::from_rgb(12, 11, 10)
            ]
        );
        assert_eq!(bgra_image(2, 2, 1, row).size, [1, 1]);
    }

    #[test]
    fn portrait_and_mirror_geometry_fit_without_stretching() {
        let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(100.0, 100.0));
        let portrait = Geometry::new(Transform([0.0, 1.0, -1.0, 0.0]), 160.0, 90.0, uv).unwrap();
        assert_eq!(portrait.aspect(), 90.0 / 160.0);
        let mesh = portrait.mesh(rect, TextureId::Managed(1));
        assert_eq!(mesh.vertices[0].pos, pos2(78.125, 0.0));
        assert_eq!(mesh.vertices[1].pos, pos2(78.125, 100.0));
        let mirror = Geometry::new(Transform([-1.0, 0.0, 0.0, 1.0]), 160.0, 90.0, uv).unwrap();
        assert_eq!(
            mirror.mesh(rect, TextureId::Managed(1)).vertices[0].pos,
            pos2(100.0, 21.875)
        );
    }
}
