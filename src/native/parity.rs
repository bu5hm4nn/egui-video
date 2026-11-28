//! Conservative allowlist for byte parity with the existing CPU renderer, not color management.

use objc2_av_foundation::AVAssetTrack;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{kCGColorSpaceITUR_709, CGColorSpace};
use objc2_core_media::*;
use objc2_core_video::*;
use std::ptr;

type Check = Result<(), &'static str>;

fn dictionary_value(dict: &CFDictionary, key: &CFString) -> Option<CFRetained<CFType>> {
    // SAFETY: Core Media/Video created these dictionaries with CF object keys and values.
    unsafe { dict.cast_unchecked::<CFString, CFType>() }.get(key)
}

fn bt709(get: impl Fn(&CFString) -> Option<CFRetained<CFType>>) -> Check {
    // SAFETY: these are immutable, documented Core Video constants.
    unsafe {
        for (key, expected) in [
            (
                kCVImageBufferColorPrimariesKey,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            ),
            (
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_ITU_R_709_2,
            ),
            (
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            ),
        ] {
            if get(key)
                .as_deref()
                .and_then(CFType::downcast_ref::<CFString>)
                != Some(expected)
            {
                return Err("requires explicit BT.709 primaries, transfer and matrix");
            }
        }
        if [
            kCVImageBufferICCProfileKey,
            kCVImageBufferGammaLevelKey,
            kCVImageBufferMasteringDisplayColorVolumeKey,
            kCVImageBufferContentLightLevelInfoKey,
        ]
        .into_iter()
        .any(|key| get(key).is_some())
            || [
                "LogTransferFunction",
                "AlternativeTransferCharacteristics",
                "ColorInfoGuessedBy",
            ]
            .into_iter()
            .any(|key| get(&CFString::from_str(key)).is_some())
        {
            return Err("conflicting, HDR or guessed color metadata");
        }
    }
    Ok(())
}

pub(super) fn track(
    track: &AVAssetTrack,
    transform: super::frame::Transform,
    translation: [f64; 2],
) -> Check {
    if !right_angles(transform.0) || !translation.into_iter().all(f64::is_finite) {
        return Err("requires a right-angle rotation or reflection");
    }
    // SAFETY: formatDescriptions has been loaded; AVAssetTrack documents a CF format
    // description in every array slot. Check the type before borrowing the CF object.
    unsafe {
        let formats = track.formatDescriptions();
        if formats.count() != 1 {
            return Err("requires one video format description");
        }
        let obj = formats.objectAtIndex(0);
        let cf = &*((&*obj as *const objc2::runtime::AnyObject).cast::<CFType>());
        let format = cf
            .downcast_ref::<CMFormatDescription>()
            .ok_or("unknown video format description")?;
        if format.media_type() != kCMMediaType_Video
            || ![u32::from_be_bytes(*b"avc1"), u32::from_be_bytes(*b"hvc1")]
                .contains(&format.media_sub_type())
        {
            return Err("requires AVC avc1 or HEVC hvc1 video");
        }
        let dimensions = CMVideoFormatDescriptionGetDimensions(format);
        let dict = format.extensions().ok_or("missing track format metadata")?;
        let get = |key: &CFString| dictionary_value(&dict, key);
        bt709(get)?;
        full_aperture(
            get,
            [f64::from(dimensions.width), f64::from(dimensions.height)],
        )?;
        if get(kCMFormatDescriptionExtension_ContainsAlphaChannel)
            .is_some_and(|v| !is_bool(&v, false))
            || get(kCVImageBufferAlphaChannelModeKey).is_some()
        {
            return Err("track signals alpha");
        }
        // Core Media defines absent FullRangeVideo as false for compressed YCbCr.
        if get(kCMFormatDescriptionExtension_FullRangeVideo).is_some_and(|v| !is_bool(&v, false)) {
            return Err("requires video-range compressed source");
        }
    }
    full_range_bgra()
}

fn right_angles([a, b, c, d]: [f64; 4]) -> bool {
    let unit = |v: f64| v.abs() == 1.0;
    (unit(a) && unit(d) && b == 0.0 && c == 0.0) || (unit(b) && unit(c) && a == 0.0 && d == 0.0)
}

fn full_range_bgra() -> Check {
    let description =
        CVPixelFormatDescriptionCreateWithPixelFormatType(None, kCVPixelFormatType_32BGRA)
            .ok_or("missing Core Video BGRA format description")?;
    // SAFETY: constant Core Video keys/values.
    unsafe {
        if dictionary_value(&description, kCVPixelFormatComponentRange)
            .as_deref()
            .and_then(CFType::downcast_ref::<CFString>)
            != Some(kCVPixelFormatComponentRange_FullRange)
            || !dictionary_value(&description, kCVPixelFormatContainsRGB)
                .is_some_and(|v| is_bool(&v, true))
        {
            return Err("Core Video BGRA format is not full-range RGB");
        }
    }
    Ok(())
}

fn is_bool(value: &CFType, expected: bool) -> bool {
    value
        .downcast_ref::<CFBoolean>()
        .is_some_and(|v| v.value() == expected)
}

fn full_aperture(get: impl Fn(&CFString) -> Option<CFRetained<CFType>>, size: [f64; 2]) -> Check {
    // SAFETY: constant Core Video and Core Media keys.
    unsafe {
        if let Some(value) = get(kCVImageBufferPixelAspectRatioKey) {
            let dict = value
                .downcast_ref::<CFDictionary>()
                .ok_or("malformed pixel aspect ratio")?;
            let spacing = |key| {
                dictionary_value(dict, key)
                    .as_deref()
                    .and_then(CFType::downcast_ref::<CFNumber>)
                    .and_then(CFNumber::as_f64)
            };
            let x = spacing(kCVImageBufferPixelAspectRatioHorizontalSpacingKey);
            if !x.is_some_and(|x| x.is_finite() && x > 0.0)
                || x != spacing(kCVImageBufferPixelAspectRatioVerticalSpacingKey)
            {
                return Err("requires square pixels");
            }
        }
        for aperture in [
            kCVImageBufferCleanApertureKey,
            kCVImageBufferPreferredCleanApertureKey,
        ] {
            if let Some(value) = get(aperture) {
                let dict = value
                    .downcast_ref::<CFDictionary>()
                    .ok_or("malformed clean aperture")?;
                for (key, expected) in [
                    (kCVImageBufferCleanApertureWidthKey, size[0]),
                    (kCVImageBufferCleanApertureHeightKey, size[1]),
                    (kCVImageBufferCleanApertureHorizontalOffsetKey, 0.0),
                    (kCVImageBufferCleanApertureVerticalOffsetKey, 0.0),
                ] {
                    if dictionary_value(dict, key)
                        .as_deref()
                        .and_then(CFType::downcast_ref::<CFNumber>)
                        .and_then(CFNumber::as_f64)
                        != Some(expected)
                    {
                        return Err("malformed or non-full clean aperture attachment");
                    }
                }
                if [
                    kCMFormatDescriptionKey_CleanApertureWidthRational,
                    kCMFormatDescriptionKey_CleanApertureHeightRational,
                    kCMFormatDescriptionKey_CleanApertureHorizontalOffsetRational,
                    kCMFormatDescriptionKey_CleanApertureVerticalOffsetRational,
                ]
                .into_iter()
                .any(|key| dictionary_value(dict, key).is_some())
                {
                    return Err("rational clean aperture not classified");
                }
            }
        }
    }
    Ok(())
}

fn full_rect(rect: [f64; 4], display: [f64; 2], size: [f64; 2]) -> bool {
    size[0] > 0.0 && size[1] > 0.0 && rect == [0.0, 0.0, size[0], size[1]] && display == size
}

pub(super) fn pixel(pixel: &CVPixelBuffer) -> Check {
    super::frame::bgra_layout(pixel).map_err(|_| "invalid or non-BGRA video buffer")?;
    if !CVImageBufferIsFlipped(pixel) {
        return Err("CVImageBuffer origin is not top-left");
    }
    let size = [
        CVPixelBufferGetWidth(pixel) as f64,
        CVPixelBufferGetHeight(pixel) as f64,
    ];
    // SAFETY: retaining lookup; a null attachment-mode out pointer is allowed. Check
    // the types of all attachment values before using them.
    unsafe {
        let get = |key: &CFString| pixel.attachment(key, ptr::null_mut());
        if !get(kCVImageBufferAlphaChannelIsOpaque).is_some_and(|v| is_bool(&v, true))
            || get(kCVImageBufferAlphaChannelModeKey).is_some()
        {
            return Err("missing or conflicting opaque-alpha hint");
        }
        bt709(get)?;
        if let Some(value) = get(kCVImageBufferCGColorSpaceKey) {
            let name = value
                .downcast_ref::<CGColorSpace>()
                .and_then(|space| CGColorSpace::name(Some(space)));
            if !name.is_some_and(|name| {
                *name == *kCGColorSpaceITUR_709
                    || *name == *CFString::from_str("kCGColorSpaceCoreMedia709")
            }) {
                return Err("unclassified CGColorSpace attachment");
            }
        }
        // BGRA is RGB; a compressed-source range marker is not a delivered RGB range.
        if get(kCMFormatDescriptionExtension_FullRangeVideo).is_some_and(|v| !is_bool(&v, true))
            || get(kCVPixelFormatComponentRange).is_some_and(|v| {
                v.downcast_ref::<CFString>() != Some(kCVPixelFormatComponentRange_FullRange)
            })
        {
            return Err("conflicting delivered RGB range metadata");
        }
        full_aperture(get, size)?;
        if let Some(value) = get(kCVImageBufferDisplayDimensionsKey) {
            let dict = value
                .downcast_ref::<CFDictionary>()
                .ok_or("malformed display dimensions")?;
            for (key, expected) in [
                (kCVImageBufferDisplayWidthKey, size[0]),
                (kCVImageBufferDisplayHeightKey, size[1]),
            ] {
                if dictionary_value(dict, key)
                    .as_deref()
                    .and_then(CFType::downcast_ref::<CFNumber>)
                    .and_then(CFNumber::as_f64)
                    != Some(expected)
                {
                    return Err("malformed or non-full display dimensions attachment");
                }
            }
        }
    }
    let rect = CVImageBufferGetCleanRect(pixel);
    let display = CVImageBufferGetDisplaySize(pixel);
    if !full_rect(
        [
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        ],
        [display.width, display.height],
        size,
    ) {
        return Err("requires full-raster aperture and display size");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::NonNull;

    fn buffer(format: u32) -> CFRetained<CVPixelBuffer> {
        let mut buffer = ptr::null_mut();
        // SAFETY: output points to a valid pointer slot. A successful Create transfers +1.
        unsafe {
            assert_eq!(
                CVPixelBufferCreate(None, 16, 16, format, None, NonNull::from(&mut buffer)),
                kCVReturnSuccess
            );
            CFRetained::from_raw(NonNull::new(buffer).unwrap())
        }
    }

    #[test]
    fn decoded_bgra_requires_positive_opacity_and_consistent_color() {
        assert!(full_range_bgra().is_ok());
        assert!(pixel(&buffer(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)).is_err());
        let buffer = buffer(kCVPixelFormatType_32BGRA);
        // SAFETY: all values are retained by the test or immutable constants; Core Video
        // retains each value on attachment. The nonpropagating mode must be checked too.
        unsafe {
            let set = |key: &CFString, value: &CFType| {
                buffer.set_attachment(key, value, CVAttachmentMode::ShouldNotPropagate)
            };
            assert!(pixel(&buffer).is_err());
            set(
                kCVImageBufferAlphaChannelIsOpaque,
                CFBoolean::new(true).as_ref(),
            );
            assert!(pixel(&buffer).is_err()); // missing color
            set(
                kCVImageBufferColorPrimariesKey,
                kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref(),
            );
            set(
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_ITU_R_709_2.as_ref(),
            );
            set(
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref(),
            );
            assert_eq!(pixel(&buffer), Ok(()));
            set(
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ.as_ref(),
            );
            assert!(pixel(&buffer).is_err());
            set(
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_ITU_R_709_2.as_ref(),
            );
            set(
                kCMFormatDescriptionExtension_FullRangeVideo,
                CFBoolean::new(false).as_ref(),
            );
            assert_eq!(
                pixel(&buffer),
                Err("conflicting delivered RGB range metadata")
            );
            set(
                kCMFormatDescriptionExtension_FullRangeVideo,
                CFBoolean::new(true).as_ref(),
            );
            assert_eq!(pixel(&buffer), Ok(()));
            set(
                kCVImageBufferCleanApertureKey,
                CFBoolean::new(true).as_ref(),
            );
            assert!(pixel(&buffer).is_err());
            buffer.remove_attachment(kCVImageBufferCleanApertureKey);
            set(
                kCVImageBufferAlphaChannelIsOpaque,
                CFBoolean::new(false).as_ref(),
            );
            assert_eq!(
                pixel(&buffer),
                Err("missing or conflicting opaque-alpha hint")
            );
        }
    }

    #[test]
    fn unsupported_geometry_is_not_silently_replaced_with_full_uvs() {
        assert!(right_angles([0.0, 1.0, -1.0, 0.0]));
        assert!(right_angles([-1.0, 0.0, 0.0, 1.0]));
        assert!(!right_angles([1.0, 0.0, 0.25, 1.0]));
        let size = [640.0, 360.0];
        assert!(full_rect([0.0, 0.0, 640.0, 360.0], size, size));
        assert!(!full_rect([1.0, 0.0, 639.0, 360.0], size, size));
        assert!(!full_rect([0.0, 0.0, 640.0, 360.0], [720.0, 360.0], size));
        assert!(!full_rect([f64::NAN, 0.0, 640.0, 360.0], size, size));
    }
}
