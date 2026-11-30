//! Fast pictures of Chrome's window for the live take-over.
//!
//! On macOS 14 and later Billable asks ScreenCaptureKit for just Chrome's
//! window (never the desktop or another app, even one on top of it), scaled
//! down on the GPU, and makes the JPEG itself: a few tens of milliseconds a
//! picture, against most of a second for `screencapture` and `sips`. Older
//! Macs keep the slower way.

use crate::computer::Region;

/// Pixels in a row of 4-byte pixels → JPEG. `order` says which byte is red,
/// green and blue.
pub fn encode(
    width: u32,
    height: u32,
    stride: usize,
    bytes: &[u8],
    order: [usize; 3],
    quality: u8,
) -> Result<Vec<u8>, String> {
    let (w, h) = (width as usize, height as usize);
    if w == 0
        || h == 0
        || stride < w * 4
        || bytes.len() < stride * (h - 1) + w * 4
        || w > u16::MAX as usize
        || h > u16::MAX as usize
    {
        return Err("The picture was empty.".into());
    }
    let mut rgb = Vec::with_capacity(w * h * 3);
    for row in 0..h {
        let line = &bytes[row * stride..row * stride + w * 4];
        for px in line.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[px[order[0]], px[order[1]], px[order[2]]]);
        }
    }
    let mut out = Vec::with_capacity(w * h / 4);
    jpeg_encoder::Encoder::new(&mut out, quality.clamp(20, 95))
        .encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// The size to ask for: `r` in pixels (`scale` per point), at most `long_side` on its long side.
pub fn fit(r: Region, scale: f64, long_side: u32) -> (u32, u32) {
    let (w, h) = (r.w * scale, r.h * scale);
    let k = (long_side as f64 / w.max(h)).min(1.0);
    (
        ((w * k).round() as u32).max(1),
        ((h * k).round() as u32).max(1),
    )
}

#[cfg(target_os = "macos")]
pub use mac::capture;

#[cfg(not(target_os = "macos"))]
pub fn capture(_: Region, _: u32, _: u8) -> Option<Result<Vec<u8>, String>> {
    None
}

#[cfg(target_os = "macos")]
mod mac {
    use std::{
        cell::RefCell,
        sync::mpsc,
        time::{Duration, Instant},
    };

    use block2::RcBlock;
    use objc2::{rc::Retained, runtime::AnyClass, AllocAnyThread};
    use objc2_core_graphics::{CGDataProvider, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo};
    use objc2_foundation::NSError;
    use objc2_screen_capture_kit::{
        SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
    };

    use super::{encode, fit};
    use crate::computer::Region;

    thread_local! {
        /// Chrome's window as ScreenCaptureKit knows it, looked up again every couple of seconds.
        static FILTER: RefCell<Option<(Retained<SCContentFilter>, Region, Instant)>> = const { RefCell::new(None) };
    }

    fn available() -> bool {
        AnyClass::get(c"SCScreenshotManager").is_some()
            && AnyClass::get(c"SCShareableContent").is_some()
    }

    /// The window ScreenCaptureKit has for Chrome at `r`.
    fn chrome_window(r: Region) -> Option<Retained<SCWindow>> {
        let (tx, rx) = mpsc::channel::<Option<Retained<SCShareableContent>>>();
        let done = RcBlock::new(
            move |content: *mut SCShareableContent, _err: *mut NSError| {
                // SAFETY: a valid object for the length of the call; retained to keep it.
                let content = unsafe { Retained::retain(content) };
                let _ = tx.send(content);
            },
        );
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true, true, &done)
        };
        let content = rx.recv_timeout(Duration::from_secs(2)).ok()??;
        let windows = unsafe { content.windows() };
        let mut best: Option<(f64, Retained<SCWindow>)> = None;
        for w in windows.iter() {
            let chrome = unsafe { w.owningApplication() }.is_some_and(|a| {
                let id = unsafe { a.bundleIdentifier() }.to_string();
                id == "com.google.Chrome"
                    || id.starts_with("com.google.Chrome.")
                    || id == "org.chromium.Chromium"
            });
            if !chrome || unsafe { w.windowLayer() } != 0 || !unsafe { w.isOnScreen() } {
                continue;
            }
            let f = unsafe { w.frame() };
            let off = (f.origin.x - r.x).abs()
                + (f.origin.y - r.y).abs()
                + (f.size.width - r.w).abs()
                + (f.size.height - r.h).abs();
            if best.as_ref().is_none_or(|(o, _)| off < *o) {
                best = Some((off, w.clone()));
            }
        }
        // Only the window we were asked for (a few points either way).
        best.filter(|(off, _)| *off < 8.0).map(|(_, w)| w)
    }

    fn filter_for(r: Region) -> Option<Retained<SCContentFilter>> {
        FILTER.with(|f| {
            let mut f = f.borrow_mut();
            if let Some((filter, at, when)) = f.as_ref() {
                if *at == r && when.elapsed() < Duration::from_secs(2) {
                    return Some(filter.clone());
                }
            }
            let window = chrome_window(r)?;
            let filter = unsafe {
                SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
            };
            *f = Some((filter.clone(), r, Instant::now()));
            Some(filter)
        })
    }

    /// A JPEG of Chrome's window at `r`, or None when this Mac can't do it
    /// the fast way (macOS 13 or older, or the window wasn't found).
    pub fn capture(r: Region, long_side: u32, quality: u8) -> Option<Result<Vec<u8>, String>> {
        if !available() || r.w < 100.0 || r.h < 100.0 {
            return None;
        }
        let filter = filter_for(r)?;
        let scale = crate::computer::backing_scale();
        let (w, h) = fit(r, scale, long_side);
        let config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            config.setWidth(w as usize);
            config.setHeight(h as usize);
            config.setShowsCursor(false);
            config.setIgnoreShadowsSingleWindow(true);
        }
        let (tx, rx) = mpsc::channel::<Result<Vec<u8>, String>>();
        let done = RcBlock::new(move |image: *mut CGImage, _err: *mut NSError| {
            // SAFETY: valid for the length of the call (or null).
            let image = unsafe { image.as_ref() };
            let _ = tx.send(match image {
                Some(img) => to_jpeg(img, quality),
                None => Err("macOS didn't take the picture.".into()),
            });
        });
        unsafe {
            SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                &filter,
                &config,
                Some(&done),
            )
        };
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(jpeg)) => Some(Ok(jpeg)),
            // The window changed under us: look it up again next time, the slow way now.
            _ => {
                FILTER.with(|f| *f.borrow_mut() = None);
                None
            }
        }
    }

    fn to_jpeg(img: &CGImage, quality: u8) -> Result<Vec<u8>, String> {
        let (w, h) = (CGImage::width(Some(img)), CGImage::height(Some(img)));
        if CGImage::bits_per_pixel(Some(img)) != 32 {
            return Err("The picture's format isn't one Billable reads.".into());
        }
        let stride = CGImage::bytes_per_row(Some(img));
        let data = CGImage::data_provider(Some(img))
            .and_then(|p| CGDataProvider::data(Some(&p)))
            .ok_or("The picture was empty.")?;
        let bytes = data.to_vec();
        let alpha = CGImage::alpha_info(Some(img));
        let first = alpha == CGImageAlphaInfo::PremultipliedFirst
            || alpha == CGImageAlphaInfo::First
            || alpha == CGImageAlphaInfo::NoneSkipFirst;
        let little = CGImage::byte_order_info(Some(img)) == CGImageByteOrderInfo::Order32Little;
        // Where red, green and blue sit in each 4 bytes.
        let order = match (little, first) {
            (true, true) => [2, 1, 0],   // BGRA
            (true, false) => [3, 2, 1],  // ABGR
            (false, true) => [1, 2, 3],  // ARGB
            (false, false) => [0, 1, 2], // RGBA
        };
        encode(w as u32, h as u32, stride, &bytes, order, quality)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_a_jpeg_from_bgra_rows_with_padding() {
        let (w, h, stride) = (40u32, 30u32, 40 * 4 + 16);
        let mut bytes = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = &mut bytes[y * stride + x * 4..y * stride + x * 4 + 4];
                p.copy_from_slice(&[200, 50, 10, 255]); // blue-ish in BGRA
            }
        }
        let jpeg = encode(w, h, stride, &bytes, [2, 1, 0], 70).unwrap();
        assert_eq!(crate::computer::jpeg_size(&jpeg), Some((40, 30)));
        assert!(encode(0, 0, 0, &[], [0, 1, 2], 70).is_err());
        assert!(encode(40, 30, 40 * 4, &bytes[..100], [0, 1, 2], 70).is_err());
    }

    #[test]
    fn fits_the_long_side() {
        let r = Region {
            x: 0.0,
            y: 0.0,
            w: 520.0,
            h: 695.0,
        };
        assert_eq!(fit(r, 2.0, 1400), (1040, 1390));
        assert_eq!(fit(r, 1.0, 1400), (520, 695));
        let wide = Region {
            x: 0.0,
            y: 0.0,
            w: 1000.0,
            h: 800.0,
        };
        assert_eq!(fit(wide, 2.0, 1400), (1400, 1120));
    }
}
