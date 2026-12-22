// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Native OCR fallback for context capture.
//!
//! Accessibility remains the primary path. Callers must opt into this pixel
//! fallback explicitly and are responsible for screenshot permissions.
//!
//! Backends:
//! - macOS: Apple Vision (`VNRecognizeTextRequest`), behind the `ocr-vision`
//!   feature (off by default — the App Store build never links it).
//! - Windows: `Windows.Media.Ocr`.
//! - Anything else: no backend, [`ocr_image`] returns `Ok(None)`.

use std::borrow::Cow;

use image::RgbaImage;

/// Default longest edge (pixels) an image is downscaled to before recognition.
pub const DEFAULT_OCR_MAX_EDGE: u32 = 2560;

/// Recognition parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrOptions {
    /// BCP-47 tags in priority order (e.g. `"fr-FR"`). Empty = backend default.
    pub languages: Vec<String>,
    /// `true` = accurate (slower) recognition, `false` = fast.
    pub accurate: bool,
    /// Longest edge the image is downscaled to before recognition. `0` = never downscale.
    pub max_edge: u32,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            languages: Vec::new(),
            accurate: true,
            max_edge: DEFAULT_OCR_MAX_EDGE,
        }
    }
}

/// One recognized line.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    pub text: String,
    /// `[0, 1]`. Windows does not report confidence: always `1.0` there.
    pub confidence: f32,
    /// Normalized `[x, y, w, h]`, top-left origin, relative to the input image.
    pub bbox: [f32; 4],
}

/// Recognition output.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OcrResult {
    /// Lines joined with `\n`, in reading order.
    pub text: String,
    /// Lines in reading order.
    pub lines: Vec<OcrLine>,
    /// Mean of line confidences; `0.0` when no line was recognized.
    pub mean_confidence: f32,
}

impl OcrResult {
    fn from_lines(mut lines: Vec<OcrLine>) -> Self {
        lines.retain(|line| !line.text.trim().is_empty());
        order_lines(&mut lines);
        let text = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mean_confidence = if lines.is_empty() {
            0.0
        } else {
            lines.iter().map(|line| line.confidence).sum::<f32>() / lines.len() as f32
        };
        Self {
            text,
            lines,
            mean_confidence,
        }
    }
}

/// Whether this build has an OCR backend (i.e. [`ocr_image`] can return `Some`).
pub const fn ocr_backend_available() -> bool {
    cfg!(any(
        target_os = "windows",
        all(target_os = "macos", feature = "ocr-vision")
    ))
}

/// Recognize text in `image`. Blocking — call from a blocking-capable thread.
///
/// Returns `Ok(None)` when no OCR backend exists on this platform/build.
pub fn ocr_image(image: &RgbaImage, opts: &OcrOptions) -> anyhow::Result<Option<OcrResult>> {
    if !ocr_backend_available() {
        return Ok(None);
    }
    if image.width() == 0 || image.height() == 0 {
        return Ok(Some(OcrResult::default()));
    }
    let scaled = downscale(image, opts.max_edge);
    backend::recognize(&scaled, opts).map(|lines| Some(OcrResult::from_lines(lines)))
}

/// Extract text with the operating system OCR engine when one is available.
///
/// Legacy entry point: default options, `None` on no backend, error or empty text.
pub async fn extract_text_ocr(image: RgbaImage) -> Option<String> {
    if !ocr_backend_available() {
        return None;
    }
    let result = tokio::task::spawn_blocking(move || ocr_image(&image, &OcrOptions::default()))
        .await
        .ok()?
        .ok()??;
    (!result.text.trim().is_empty()).then_some(result.text)
}

/// Downscale so the longest edge is at most `max_edge` (aspect preserved).
fn downscale(image: &RgbaImage, max_edge: u32) -> Cow<'_, RgbaImage> {
    let (width, height) = image.dimensions();
    let longest = width.max(height);
    if max_edge == 0 || longest <= max_edge {
        return Cow::Borrowed(image);
    }
    let scale = max_edge as f64 / longest as f64;
    let new_width = ((width as f64 * scale).round() as u32).max(1);
    let new_height = ((height as f64 * scale).round() as u32).max(1);
    Cow::Owned(image::imageops::resize(
        image,
        new_width,
        new_height,
        image::imageops::FilterType::Triangle,
    ))
}

/// Sort lines top-to-bottom, left-to-right for lines sharing a visual row
/// (vertical centers closer than half the smaller line height).
fn order_lines(lines: &mut [OcrLine]) {
    lines.sort_by(|a, b| a.bbox[1].total_cmp(&b.bbox[1]));
    let mut start = 0;
    while start < lines.len() {
        let anchor = lines[start].bbox;
        let mut end = start + 1;
        while end < lines.len() {
            let other = lines[end].bbox;
            let tolerance = anchor[3].min(other[3]) / 2.0;
            let delta = (anchor[1] + anchor[3] / 2.0) - (other[1] + other[3] / 2.0);
            if delta.abs() > tolerance {
                break;
            }
            end += 1;
        }
        lines[start..end].sort_by(|a, b| a.bbox[0].total_cmp(&b.bbox[0]));
        start = end;
    }
}

#[cfg(not(any(
    target_os = "windows",
    all(target_os = "macos", feature = "ocr-vision")
)))]
mod backend {
    use super::{OcrLine, OcrOptions};

    pub(super) fn recognize(
        _image: &image::RgbaImage,
        _opts: &OcrOptions,
    ) -> anyhow::Result<Vec<OcrLine>> {
        anyhow::bail!("no OCR backend in this build")
    }
}

#[cfg(all(target_os = "macos", feature = "ocr-vision"))]
mod backend {
    //! Apple Vision. All Objective-C calls run inside an autorelease pool and
    //! behind `objc2::exception::catch`, so neither an Objective-C exception
    //! nor a Rust panic escapes this function.

    use std::panic::AssertUnwindSafe;

    use anyhow::{anyhow, Context};
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::AnyObject;
    use objc2::AllocAnyThread;
    use objc2_core_foundation::{CFData, CFRetained};
    use objc2_core_graphics::{
        CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
        CGImageAlphaInfo,
    };
    use objc2_foundation::{NSArray, NSDictionary, NSString};
    use objc2_vision::{
        VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
    };

    use super::{OcrLine, OcrOptions};

    pub(super) fn recognize(
        image: &image::RgbaImage,
        opts: &OcrOptions,
    ) -> anyhow::Result<Vec<OcrLine>> {
        let guarded = std::panic::catch_unwind(AssertUnwindSafe(|| {
            objc2::exception::catch(AssertUnwindSafe(|| {
                autoreleasepool(|_| recognize_in_pool(image, opts))
            }))
        }));
        match guarded {
            Ok(Ok(result)) => result,
            Ok(Err(exception)) => Err(anyhow!(
                "Vision OCR raised an Objective-C exception: {}",
                exception
                    .map(|e| format!("{e:?}"))
                    .unwrap_or_else(|| "<nil>".to_string())
            )),
            Err(_) => Err(anyhow!("Vision OCR panicked")),
        }
    }

    fn recognize_in_pool(
        image: &image::RgbaImage,
        opts: &OcrOptions,
    ) -> anyhow::Result<Vec<OcrLine>> {
        let cg_image = rgba_to_cgimage(image)?;

        let request = VNRecognizeTextRequest::new();
        request.setRecognitionLevel(if opts.accurate {
            VNRequestTextRecognitionLevel::Accurate
        } else {
            VNRequestTextRecognitionLevel::Fast
        });
        request.setUsesLanguageCorrection(true);
        if !opts.languages.is_empty() {
            let languages: Vec<Retained<NSString>> = opts
                .languages
                .iter()
                .map(|tag| NSString::from_str(tag))
                .collect();
            request.setRecognitionLanguages(&NSArray::from_retained_slice(&languages));
        }

        let options = NSDictionary::<NSString, AnyObject>::new();
        // SAFETY: `options` is an empty dictionary of the expected key type.
        let handler = unsafe {
            VNImageRequestHandler::initWithCGImage_options(
                VNImageRequestHandler::alloc(),
                &cg_image,
                &options,
            )
        };
        let as_request: &VNRequest = &request;
        handler
            .performRequests_error(&NSArray::from_slice(&[as_request]))
            .map_err(|error| anyhow!("Vision OCR failed: {}", error.localizedDescription()))?;

        let observations = request.results().map(|r| r.to_vec()).unwrap_or_default();
        let mut lines = Vec::with_capacity(observations.len());
        for observation in observations {
            let Some(top) = observation.topCandidates(1).firstObject() else {
                continue;
            };
            // SAFETY: plain property getter on a live observation.
            let rect = unsafe { observation.boundingBox() };
            let (x, y) = (rect.origin.x as f32, rect.origin.y as f32);
            let (w, h) = (rect.size.width as f32, rect.size.height as f32);
            // Vision: normalized, bottom-left origin → top-left origin.
            let x0 = x.clamp(0.0, 1.0);
            let y0 = (1.0 - (y + h)).clamp(0.0, 1.0);
            let x1 = (x + w).clamp(0.0, 1.0);
            let y1 = (1.0 - y).clamp(0.0, 1.0);
            lines.push(OcrLine {
                text: top.string().to_string(),
                confidence: top.confidence().clamp(0.0, 1.0),
                bbox: [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)],
            });
        }
        Ok(lines)
    }

    /// Straight-alpha RGBA8 → CGImage (the pixel bytes are copied into a CFData).
    fn rgba_to_cgimage(image: &image::RgbaImage) -> anyhow::Result<CFRetained<CGImage>> {
        let (width, height) = image.dimensions();
        let data = CFData::from_bytes(image.as_raw());
        let provider =
            CGDataProvider::with_cf_data(Some(&data)).context("CGDataProviderCreateWithCFData")?;
        let space = CGColorSpace::new_device_rgb().context("CGColorSpaceCreateDeviceRGB")?;
        // SAFETY: dimensions/stride describe exactly `image.as_raw()`; decode is null.
        unsafe {
            CGImage::new(
                width as usize,
                height as usize,
                8,
                32,
                width as usize * 4,
                Some(&space),
                CGBitmapInfo(CGImageAlphaInfo::Last.0),
                Some(&provider),
                std::ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
        .context("CGImageCreate")
    }
}

#[cfg(target_os = "windows")]
mod backend {
    use anyhow::{anyhow, Context};
    use windows::{
        core::{Interface, HSTRING},
        Globalization::Language,
        Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap},
        Media::Ocr::OcrEngine,
        Win32::System::WinRT::IMemoryBufferByteAccess,
    };

    use super::{OcrLine, OcrOptions};

    fn engine_for(opts: &OcrOptions) -> anyhow::Result<OcrEngine> {
        for tag in &opts.languages {
            let Ok(language) = Language::CreateLanguage(&HSTRING::from(tag.as_str())) else {
                continue;
            };
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&language) {
                return Ok(engine);
            }
        }
        OcrEngine::TryCreateFromUserProfileLanguages().context("no Windows OCR engine available")
    }

    /// `opts.accurate` has no Windows equivalent and is ignored.
    pub(super) fn recognize(
        image: &image::RgbaImage,
        opts: &OcrOptions,
    ) -> anyhow::Result<Vec<OcrLine>> {
        let engine = engine_for(opts)?;
        let (width, height) = image.dimensions();
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        for pixel in image.pixels() {
            bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }

        let bitmap = SoftwareBitmap::Create(BitmapPixelFormat::Bgra8, width as i32, height as i32)?;
        {
            let buffer = bitmap.LockBuffer(BitmapBufferAccessMode::Write)?;
            let reference = buffer.CreateReference()?;
            let byte_access: IMemoryBufferByteAccess = reference.cast()?;
            unsafe {
                let mut pointer = std::ptr::null_mut();
                let mut capacity = 0;
                byte_access.GetBuffer(&mut pointer, &mut capacity)?;
                if pointer.is_null() {
                    return Err(anyhow!("SoftwareBitmap buffer is null"));
                }
                let length = bgra.len().min(capacity as usize);
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), pointer, length);
            }
        }

        let result = engine.RecognizeAsync(&bitmap)?.join()?;
        let (fw, fh) = (width as f32, height as f32);
        let mut lines = Vec::new();
        let ocr_lines = result.Lines()?;
        for index in 0..ocr_lines.Size()? {
            let line = ocr_lines.GetAt(index)?;
            let text = line.Text()?.to_string_lossy();
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            let words = line.Words()?;
            for word_index in 0..words.Size()? {
                let rect = words.GetAt(word_index)?.BoundingRect()?;
                x0 = x0.min(rect.X);
                y0 = y0.min(rect.Y);
                x1 = x1.max(rect.X + rect.Width);
                y1 = y1.max(rect.Y + rect.Height);
            }
            let bbox = if x0 <= x1 && y0 <= y1 {
                let nx0 = (x0 / fw).clamp(0.0, 1.0);
                let ny0 = (y0 / fh).clamp(0.0, 1.0);
                let nx1 = (x1 / fw).clamp(0.0, 1.0);
                let ny1 = (y1 / fh).clamp(0.0, 1.0);
                [nx0, ny0, nx1 - nx0, ny1 - ny0]
            } else {
                [0.0; 4]
            };
            lines.push(OcrLine {
                text,
                confidence: 1.0,
                bbox,
            });
        }
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x: f32, y: f32) -> OcrLine {
        OcrLine {
            text: text.into(),
            confidence: 0.5,
            bbox: [x, y, 0.2, 0.05],
        }
    }

    #[test]
    fn orders_rows_top_down_then_left_right() {
        let result = OcrResult::from_lines(vec![
            line("bottom", 0.1, 0.8),
            line("right", 0.6, 0.11),
            line("left", 0.1, 0.1),
            line("   ", 0.1, 0.5),
        ]);
        assert_eq!(result.text, "left\nright\nbottom");
        assert_eq!(result.lines.len(), 3);
        assert!((result.mean_confidence - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn empty_result_has_zero_confidence() {
        let result = OcrResult::from_lines(Vec::new());
        assert_eq!(result.text, "");
        assert_eq!(result.mean_confidence, 0.0);
    }

    #[test]
    fn downscale_caps_longest_edge() {
        let image = RgbaImage::new(4000, 1000);
        let scaled = downscale(&image, 2000);
        assert_eq!(scaled.dimensions(), (2000, 500));
        assert!(matches!(downscale(&image, 0), Cow::Borrowed(_)));
        assert!(matches!(downscale(&image, 4000), Cow::Borrowed(_)));
    }
}
