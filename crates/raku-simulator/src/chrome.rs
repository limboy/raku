//! Loads and lays out Apple's DeviceKit device chrome artwork from
//! `/Library/Developer/DeviceKit/Chrome/*.devicechrome`.
//!
//! All filesystem and PDF reads run off the UI thread and are cached per
//! chrome identifier. Rendering rasterizes the vector PDFs into CoreGraphics
//! images only when the device, bezel size, or display scale changes.

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{Bounds, Pixels, px};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use parking_lot::Mutex;
use raku_simulator_service::Orientation;
use serde::Deserialize;

use crate::host::Rect;

const DEVICEKIT_CHROME_DIR: &str = "/Library/Developer/DeviceKit/Chrome";
const CHROME_PREFIX: &str = "com.apple.dt.devicekit.chrome.";

/// CoreGraphics opaque types and C entry points.
pub type CGImageRef = *mut c_void;
type CGPDFDocumentRef = *mut c_void;
type CGPDFPageRef = *mut c_void;
type CGColorSpaceRef = *mut c_void;
type CGContextRef = *mut c_void;
type CFURLRef = *mut c_void;
type CFAllocatorRef = *const c_void;

const K_CGPDF_MEDIA_BOX: i32 = 0;
const K_CGIMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
const K_CGINTERPOLATION_HIGH: i32 = 3;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPDFDocumentCreateWithURL(url: CFURLRef) -> CGPDFDocumentRef;
    fn CGPDFDocumentRelease(document: CGPDFDocumentRef);
    fn CGPDFDocumentGetPage(document: CGPDFDocumentRef, page_number: usize) -> CGPDFPageRef;
    fn CGPDFPageGetBoxRect(page: CGPDFPageRef, box_type: i32) -> CGRect;
    fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
    fn CGColorSpaceRelease(space: CGColorSpaceRef);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CGColorSpaceRef,
        bitmap_info: u32,
    ) -> CGContextRef;
    fn CGBitmapContextCreateImage(context: CGContextRef) -> CGImageRef;
    fn CGContextRelease(context: CGContextRef);
    fn CGContextSaveGState(context: CGContextRef);
    fn CGContextRestoreGState(context: CGContextRef);
    fn CGContextClipToRect(context: CGContextRef, rect: CGRect);
    fn CGContextTranslateCTM(context: CGContextRef, tx: f64, ty: f64);
    fn CGContextScaleCTM(context: CGContextRef, sx: f64, sy: f64);
    fn CGContextSetInterpolationQuality(context: CGContextRef, quality: i32);
    fn CGContextSetRGBFillColor(context: CGContextRef, r: f64, g: f64, b: f64, a: f64);
    fn CGContextFillRect(context: CGContextRef, rect: CGRect);
    fn CGContextDrawPDFPage(context: CGContextRef, page: CGPDFPageRef);
    fn CGImageRelease(image: CGImageRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: CFAllocatorRef,
        buffer: *const u8,
        buf_len: isize,
        is_directory: bool,
    ) -> CFURLRef;
    fn CFRelease(cf: *const c_void);
}

/// Owned wrapper around a CoreGraphics `CGImageRef`.
pub struct OwnedCGImage(CGImageRef);
unsafe impl Send for OwnedCGImage {}
unsafe impl Sync for OwnedCGImage {}

impl OwnedCGImage {
    pub fn as_ptr(&self) -> CGImageRef {
        self.0
    }
}

impl Drop for OwnedCGImage {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGImageRelease(self.0) };
        }
    }
}

#[derive(Clone, Debug)]
pub struct PdfAsset {
    pub path: PathBuf,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeSizing {
    #[serde(default)]
    pub left_width: f64,
    #[serde(default)]
    pub right_width: f64,
    #[serde(default)]
    pub top_height: f64,
    #[serde(default)]
    pub bottom_height: f64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromePadding {
    #[serde(default)]
    pub top: f64,
    #[serde(default)]
    pub left: f64,
    #[serde(default)]
    pub bottom: f64,
    #[serde(default)]
    pub right: f64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub struct Offset2D {
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Leading,
    Center,
    Trailing,
}

#[derive(Clone, Debug)]
pub struct ChromeButton {
    pub name: String,
    pub title: String,
    pub usage_page: u32,
    pub usage: u32,
    pub image: PdfAsset,
    pub image_down: Option<PdfAsset>,
    pub on_top: bool,
    pub anchor: Anchor,
    pub align: Align,
    pub normal_offset: Offset2D,
    pub rollover_offset: Offset2D,
}

#[derive(Clone, Debug)]
pub struct DeviceChrome {
    pub identifier: String,
    pub top_left: PdfAsset,
    pub top: PdfAsset,
    pub top_right: PdfAsset,
    pub right: PdfAsset,
    pub bottom_right: PdfAsset,
    pub bottom: PdfAsset,
    pub bottom_left: PdfAsset,
    pub left: PdfAsset,
    pub sizing: ChromeSizing,
    pub device_padding: ChromePadding,
    pub buttons: Vec<ChromeButton>,
}

/// Logical-point geometry of a chrome frame around a portrait screen.
#[derive(Clone, Debug)]
pub struct ChromeGeometry {
    pub total_width: f64,
    pub total_height: f64,
    pub bezel_rect: Rect,
    pub screen_rect: Rect,
    pub button_rects_normal: Vec<Rect>,
    pub button_rects_rollover: Vec<Rect>,
}

impl DeviceChrome {
    /// Computes portrait-space layout in logical device points.
    pub fn geometry(&self, screen_pt_w: f64, screen_pt_h: f64) -> ChromeGeometry {
        let bezel_w = screen_pt_w + self.sizing.left_width + self.sizing.right_width;
        let bezel_h = screen_pt_h + self.sizing.top_height + self.sizing.bottom_height;
        let total_w = bezel_w + self.device_padding.left + self.device_padding.right;
        let total_h = bezel_h + self.device_padding.top + self.device_padding.bottom;
        let bezel_rect = Rect {
            x: self.device_padding.left,
            y: self.device_padding.top,
            width: bezel_w,
            height: bezel_h,
        };
        let screen_rect = Rect {
            x: self.device_padding.left + self.sizing.left_width,
            y: self.device_padding.top + self.sizing.top_height,
            width: screen_pt_w,
            height: screen_pt_h,
        };
        let mut button_rects_normal = Vec::with_capacity(self.buttons.len());
        let mut button_rects_rollover = Vec::with_capacity(self.buttons.len());
        for button in &self.buttons {
            button_rects_normal.push(button_rect(button, button.normal_offset, total_w, total_h));
            button_rects_rollover.push(button_rect(
                button,
                button.rollover_offset,
                total_w,
                total_h,
            ));
        }
        ChromeGeometry {
            total_width: total_w,
            total_height: total_h,
            bezel_rect,
            screen_rect,
            button_rects_normal,
            button_rects_rollover,
        }
    }
}

fn button_rect(button: &ChromeButton, offset: Offset2D, total_w: f64, total_h: f64) -> Rect {
    let w = button.image.width;
    let h = button.image.height;
    let (x, y) = match button.anchor {
        Anchor::Left => {
            let y = match button.align {
                Align::Leading => offset.y,
                Align::Center => (total_h - h) / 2.0 + offset.y,
                Align::Trailing => total_h - h + offset.y,
            };
            (offset.x, y)
        }
        Anchor::Right => {
            let y = match button.align {
                Align::Leading => offset.y,
                Align::Center => (total_h - h) / 2.0 + offset.y,
                Align::Trailing => total_h - h + offset.y,
            };
            (total_w - w + offset.x, y)
        }
        Anchor::Top => {
            let x = match button.align {
                Align::Leading => offset.x,
                Align::Center => (total_w - w) / 2.0 + offset.x,
                Align::Trailing => total_w - w + offset.x,
            };
            (x, offset.y)
        }
        Anchor::Bottom => {
            let x = match button.align {
                Align::Leading => offset.x,
                Align::Center => (total_w - w) / 2.0 + offset.x,
                Align::Trailing => total_w - w + offset.x,
            };
            (x, total_h + offset.y)
        }
    };
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// Transforms a top-down rectangle inside a portrait canvas `(pw, ph)` into
/// the upright (rotated) canvas for `orientation`.
pub fn rotate_rect(rect: Rect, portrait_w: f64, portrait_h: f64, orientation: Orientation) -> Rect {
    match orientation {
        Orientation::Portrait => rect,
        Orientation::UpsideDown => Rect {
            x: portrait_w - rect.x - rect.width,
            y: portrait_h - rect.y - rect.height,
            width: rect.width,
            height: rect.height,
        },
        Orientation::LandscapeLeft => Rect {
            x: portrait_h - rect.y - rect.height,
            y: rect.x,
            width: rect.height,
            height: rect.width,
        },
        Orientation::LandscapeRight => Rect {
            x: rect.y,
            y: portrait_w - rect.x - rect.width,
            width: rect.height,
            height: rect.width,
        },
    }
}

/// A hardware button positioned in window coordinates for hit-testing and
/// tooltips.
#[derive(Clone, Debug)]
pub struct PlacedButton {
    pub index: usize,
    pub name: String,
    pub title: String,
    pub usage_page: u32,
    pub usage: u32,
    /// Generous hit box in window coordinates.
    pub hit_bounds: Bounds<Pixels>,
}

/// Complete placement of the device (with or without bezel) inside the
/// simulator viewport.
#[derive(Clone, Debug)]
pub struct DevicePlacement {
    /// Total device bounds (including bezel and button margins) in window coords.
    pub outer_bounds: Bounds<Pixels>,
    /// Live inner screen bounds in window coords.
    pub screen_bounds: Bounds<Pixels>,
    /// Window points per portrait logical device point.
    pub scale: f64,
    /// Interactive hardware buttons on the bezel.
    pub buttons: Vec<PlacedButton>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZoomMode {
    Fit,
    /// Explicit scale multiplier relative to actual logical point size (1.0 = 100%).
    Scale(f64),
}

/// Computes exact placement for the screen, bezel, and interactive buttons.
pub fn layout_device(
    viewport: Bounds<Pixels>,
    padding: f32,
    screen_points: (f64, f64),
    orientation: Orientation,
    chrome: Option<&DeviceChrome>,
    zoom: ZoomMode,
    pan: (f64, f64),
) -> DevicePlacement {
    let (screen_pt_w, screen_pt_h) = (screen_points.0.max(1.0), screen_points.1.max(1.0));
    let geometry = chrome.map(|c| c.geometry(screen_pt_w, screen_pt_h));
    let (portrait_w, portrait_h) = match &geometry {
        Some(g) => (g.total_width, g.total_height),
        None => (screen_pt_w, screen_pt_h),
    };
    let (upright_w, upright_h) = if orientation.is_landscape() {
        (portrait_h, portrait_w)
    } else {
        (portrait_w, portrait_h)
    };
    let avail_w = (f64::from(viewport.size.width) - 2.0 * f64::from(padding)).max(0.0);
    let avail_h = (f64::from(viewport.size.height) - 2.0 * f64::from(padding)).max(0.0);
    let fit_scale = (avail_w / upright_w).min(avail_h / upright_h).max(0.0);
    let scale = match zoom {
        ZoomMode::Fit => fit_scale,
        ZoomMode::Scale(factor) => factor.clamp(0.25, 3.0),
    };
    let outer_w = (upright_w * scale).round();
    let outer_h = (upright_h * scale).round();
    let (pan_x, pan_y) = match zoom {
        ZoomMode::Fit => (0.0, 0.0),
        ZoomMode::Scale(_) => {
            let max_x = ((outer_w - avail_w) / 2.0).max(0.0);
            let max_y = ((outer_h - avail_h) / 2.0).max(0.0);
            (pan.0.clamp(-max_x, max_x), pan.1.clamp(-max_y, max_y))
        }
    };
    let outer_x =
        (f64::from(viewport.origin.x) + (f64::from(viewport.size.width) - outer_w) / 2.0 + pan_x)
            .round();
    let outer_y =
        (f64::from(viewport.origin.y) + (f64::from(viewport.size.height) - outer_h) / 2.0 + pan_y)
            .round();
    let outer_bounds = Bounds::new(
        gpui::point(px(outer_x as f32), px(outer_y as f32)),
        gpui::size(px(outer_w as f32), px(outer_h as f32)),
    );

    let Some(g) = geometry else {
        return DevicePlacement {
            outer_bounds,
            screen_bounds: outer_bounds,
            scale,
            buttons: Vec::new(),
        };
    };

    let rotated_screen = rotate_rect(g.screen_rect, portrait_w, portrait_h, orientation);
    let screen_bounds = Bounds::new(
        gpui::point(
            px((outer_x + rotated_screen.x * scale).round() as f32),
            px((outer_y + rotated_screen.y * scale).round() as f32),
        ),
        gpui::size(
            px((rotated_screen.width * scale).round() as f32),
            px((rotated_screen.height * scale).round() as f32),
        ),
    );

    let chrome = chrome.expect("geometry came from chrome");
    let mut buttons = Vec::with_capacity(chrome.buttons.len());
    for (index, button) in chrome.buttons.iter().enumerate() {
        let normal = rotate_rect(
            g.button_rects_normal[index],
            portrait_w,
            portrait_h,
            orientation,
        );
        let rollover = rotate_rect(
            g.button_rects_rollover[index],
            portrait_w,
            portrait_h,
            orientation,
        );
        // Union normal and rollover rects and ensure at least a comfortable
        // hit target so thin side buttons are easy to click.
        let min_x = normal.x.min(rollover.x) * scale;
        let min_y = normal.y.min(rollover.y) * scale;
        let max_x = (normal.x + normal.width).max(rollover.x + rollover.width) * scale;
        let max_y = (normal.y + normal.height).max(rollover.y + rollover.height) * scale;
        let mut bx = outer_x + min_x;
        let mut by = outer_y + min_y;
        let mut bw = (max_x - min_x).max(0.0);
        let mut bh = (max_y - min_y).max(0.0);
        if !button.on_top {
            let min_target = 14.0;
            if bw < min_target {
                let pad = (min_target - bw) / 2.0;
                bx -= pad;
                bw = min_target;
            }
            if bh < min_target {
                let pad = (min_target - bh) / 2.0;
                by -= pad;
                bh = min_target;
            }
        }
        buttons.push(PlacedButton {
            index,
            name: button.name.clone(),
            title: button.title.clone(),
            usage_page: button.usage_page,
            usage: button.usage,
            hit_bounds: Bounds::new(
                gpui::point(px(bx as f32), px(by as f32)),
                gpui::size(px(bw as f32), px(bh as f32)),
            ),
        });
    }

    DevicePlacement {
        outer_bounds,
        screen_bounds,
        scale,
        buttons,
    }
}

static CHROME_CACHE: Mutex<Option<HashMap<String, Option<Arc<DeviceChrome>>>>> = Mutex::new(None);

/// Loads and caches a DeviceKit chrome bundle by its `chromeIdentifier`.
/// Blocks on disk I/O the first time; call from a background executor.
pub fn load_chrome(identifier: &str) -> Option<Arc<DeviceChrome>> {
    {
        let cache = CHROME_CACHE.lock();
        if let Some(map) = cache.as_ref()
            && let Some(found) = map.get(identifier)
        {
            return found.clone();
        }
    }
    let loaded = load_chrome_uncached(identifier).map(Arc::new);
    let mut cache = CHROME_CACHE.lock();
    cache
        .get_or_insert_with(HashMap::new)
        .insert(identifier.to_owned(), loaded.clone());
    loaded
}

fn load_chrome_uncached(identifier: &str) -> Option<DeviceChrome> {
    let short = identifier
        .strip_prefix(CHROME_PREFIX)
        .unwrap_or(identifier);
    let resources = PathBuf::from(DEVICEKIT_CHROME_DIR)
        .join(format!("{short}.devicechrome"))
        .join("Contents/Resources");
    let json_path = resources.join("chrome.json");
    let bytes = std::fs::read(&json_path).ok()?;

    #[derive(Deserialize)]
    struct RawChrome {
        identifier: String,
        images: RawImages,
        #[serde(default)]
        inputs: Vec<RawInput>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawImages {
        top_left: String,
        top: String,
        top_right: String,
        right: String,
        bottom_right: String,
        bottom: String,
        bottom_left: String,
        left: String,
        #[serde(default)]
        sizing: ChromeSizing,
        #[serde(default)]
        device_padding: ChromePadding,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawInput {
        name: String,
        #[serde(default)]
        accessibility_title: Option<String>,
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        usage_page: u32,
        #[serde(default)]
        usage: u32,
        #[serde(default)]
        image: String,
        #[serde(default)]
        image_down: Option<String>,
        #[serde(default)]
        on_top: bool,
        #[serde(default)]
        anchor: String,
        #[serde(default)]
        align: String,
        #[serde(default)]
        offsets: RawOffsets,
    }
    #[derive(Default, Deserialize)]
    struct RawOffsets {
        #[serde(default)]
        normal: Offset2D,
        #[serde(default)]
        rollover: Offset2D,
    }

    let raw: RawChrome = serde_json::from_slice(&bytes).ok()?;
    let pdf = |name: &str| load_pdf_asset(&resources, name);
    let mut buttons = Vec::new();
    for input in raw.inputs {
        if input.kind != "button" || input.image.is_empty() {
            continue;
        }
        let Some(image) = pdf(&input.image) else {
            continue;
        };
        let image_down = input.image_down.as_deref().and_then(pdf);
        let anchor = match input.anchor.as_str() {
            "left" => Anchor::Left,
            "right" => Anchor::Right,
            "top" => Anchor::Top,
            "bottom" => Anchor::Bottom,
            _ => continue,
        };
        let align = match input.align.as_str() {
            "center" => Align::Center,
            "trailing" => Align::Trailing,
            _ => Align::Leading,
        };
        buttons.push(ChromeButton {
            title: input
                .accessibility_title
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| input.name.clone()),
            name: input.name,
            usage_page: input.usage_page,
            usage: input.usage,
            image,
            image_down,
            on_top: input.on_top,
            anchor,
            align,
            normal_offset: input.offsets.normal,
            rollover_offset: input.offsets.rollover,
        });
    }

    Some(DeviceChrome {
        identifier: raw.identifier,
        top_left: pdf(&raw.images.top_left)?,
        top: pdf(&raw.images.top)?,
        top_right: pdf(&raw.images.top_right)?,
        right: pdf(&raw.images.right)?,
        bottom_right: pdf(&raw.images.bottom_right)?,
        bottom: pdf(&raw.images.bottom)?,
        bottom_left: pdf(&raw.images.bottom_left)?,
        left: pdf(&raw.images.left)?,
        sizing: raw.images.sizing,
        device_padding: raw.images.device_padding,
        buttons,
    })
}

fn load_pdf_asset(resources: &Path, name: &str) -> Option<PdfAsset> {
    let path = resources.join(format!("{name}.pdf"));
    let doc = open_pdf(&path)?;
    let size = unsafe {
        let page = CGPDFDocumentGetPage(doc, 1);
        let size = if page.is_null() {
            None
        } else {
            let box_rect = CGPDFPageGetBoxRect(page, K_CGPDF_MEDIA_BOX);
            (box_rect.size.width > 0.0 && box_rect.size.height > 0.0)
                .then_some((box_rect.size.width, box_rect.size.height))
        };
        CGPDFDocumentRelease(doc);
        size
    }?;
    Some(PdfAsset {
        path,
        width: size.0,
        height: size.1,
    })
}

fn open_pdf(path: &Path) -> Option<CGPDFDocumentRef> {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = path.as_os_str().as_bytes();
    unsafe {
        let url = CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as isize,
            false,
        );
        if url.is_null() {
            return None;
        }
        let doc = CGPDFDocumentCreateWithURL(url);
        CFRelease(url.cast());
        if doc.is_null() { None } else { Some(doc) }
    }
}

fn draw_pdf_into(ctx: CGContextRef, asset: &PdfAsset, dest: CGRect) {
    let Some(doc) = open_pdf(&asset.path) else {
        return;
    };
    unsafe {
        let page = CGPDFDocumentGetPage(doc, 1);
        if !page.is_null() {
            let media = CGPDFPageGetBoxRect(page, K_CGPDF_MEDIA_BOX);
            if media.size.width > 0.0 && media.size.height > 0.0 {
                CGContextSaveGState(ctx);
                // Apple's 9-slice PDFs contain full-frame vector paths outside
                // their MediaBox; clip strictly to the slice's destination rect.
                CGContextClipToRect(ctx, dest);
                CGContextTranslateCTM(ctx, dest.origin.x, dest.origin.y);
                CGContextScaleCTM(
                    ctx,
                    dest.size.width / media.size.width,
                    dest.size.height / media.size.height,
                );
                CGContextTranslateCTM(ctx, -media.origin.x, -media.origin.y);
                CGContextDrawPDFPage(ctx, page);
                CGContextRestoreGState(ctx);
            }
        }
        CGPDFDocumentRelease(doc);
    }
}

/// Rasterizes the 9-slice bezel artwork into a single crisp `CGImage` sized
/// for `bezel_w x bezel_h` logical points at `pixel_scale`.
pub fn render_bezel_image(
    chrome: &DeviceChrome,
    bezel_w: f64,
    bezel_h: f64,
    pixel_scale: f64,
) -> Option<OwnedCGImage> {
    let scale = pixel_scale.clamp(0.5, 4.0);
    let px_w = (bezel_w * scale).ceil().max(1.0) as usize;
    let px_h = (bezel_h * scale).ceil().max(1.0) as usize;
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        if space.is_null() {
            return None;
        }
        let ctx = CGBitmapContextCreate(
            std::ptr::null_mut(),
            px_w,
            px_h,
            8,
            px_w * 4,
            space,
            K_CGIMAGE_ALPHA_PREMULTIPLIED_LAST,
        );
        CGColorSpaceRelease(space);
        if ctx.is_null() {
            return None;
        }
        CGContextSetInterpolationQuality(ctx, K_CGINTERPOLATION_HIGH);
        CGContextScaleCTM(ctx, px_w as f64 / bezel_w, px_h as f64 / bezel_h);

        let tl_w = chrome.top_left.width;
        let tl_h = chrome.top_left.height;
        let tr_w = chrome.top_right.width;
        let tr_h = chrome.top_right.height;
        let bl_w = chrome.bottom_left.width;
        let bl_h = chrome.bottom_left.height;
        let br_w = chrome.bottom_right.width;
        let br_h = chrome.bottom_right.height;

        // Fill only the center hole bounded by the 9-slice edges so the black
        // backing behind the screen/Dynamic Island never protrudes past the
        // rounded outer corners.
        let hole_left = chrome.left.width.min(tl_w).min(bl_w);
        let hole_right = bezel_w - chrome.right.width.min(tr_w).min(br_w);
        let hole_bottom = chrome.bottom.height.min(bl_h).min(br_h);
        let hole_top = bezel_h - chrome.top.height.min(tl_h).min(tr_h);
        if hole_right > hole_left && hole_top > hole_bottom {
            CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 1.0);
            CGContextFillRect(
                ctx,
                CGRect::new(
                    CGPoint::new(hole_left - 1.0, hole_bottom - 1.0),
                    CGSize::new(hole_right - hole_left + 2.0, hole_top - hole_bottom + 2.0),
                ),
            );
        }

        // Edges (drawn in CG y-up coordinates: y=0 is bottom, y=bezel_h is top).
        let top_span = (bezel_w - tl_w - tr_w).max(0.0);
        if top_span > 0.0 {
            draw_pdf_into(
                ctx,
                &chrome.top,
                CGRect::new(
                    CGPoint::new(tl_w, bezel_h - chrome.top.height),
                    CGSize::new(top_span, chrome.top.height),
                ),
            );
        }
        let bot_span = (bezel_w - bl_w - br_w).max(0.0);
        if bot_span > 0.0 {
            draw_pdf_into(
                ctx,
                &chrome.bottom,
                CGRect::new(
                    CGPoint::new(bl_w, 0.0),
                    CGSize::new(bot_span, chrome.bottom.height),
                ),
            );
        }
        let left_span = (bezel_h - tl_h - bl_h).max(0.0);
        if left_span > 0.0 {
            draw_pdf_into(
                ctx,
                &chrome.left,
                CGRect::new(
                    CGPoint::new(0.0, bl_h),
                    CGSize::new(chrome.left.width, left_span),
                ),
            );
        }
        let right_span = (bezel_h - tr_h - br_h).max(0.0);
        if right_span > 0.0 {
            draw_pdf_into(
                ctx,
                &chrome.right,
                CGRect::new(
                    CGPoint::new(bezel_w - chrome.right.width, br_h),
                    CGSize::new(chrome.right.width, right_span),
                ),
            );
        }

        // Corners.
        draw_pdf_into(
            ctx,
            &chrome.top_left,
            CGRect::new(CGPoint::new(0.0, bezel_h - tl_h), CGSize::new(tl_w, tl_h)),
        );
        draw_pdf_into(
            ctx,
            &chrome.top_right,
            CGRect::new(
                CGPoint::new(bezel_w - tr_w, bezel_h - tr_h),
                CGSize::new(tr_w, tr_h),
            ),
        );
        draw_pdf_into(
            ctx,
            &chrome.bottom_left,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(bl_w, bl_h)),
        );
        draw_pdf_into(
            ctx,
            &chrome.bottom_right,
            CGRect::new(CGPoint::new(bezel_w - br_w, 0.0), CGSize::new(br_w, br_h)),
        );

        let image = CGBitmapContextCreateImage(ctx);
        CGContextRelease(ctx);
        if image.is_null() {
            None
        } else {
            Some(OwnedCGImage(image))
        }
    }
}

/// Rasterizes a single button PDF at `pixel_scale`.
pub fn render_pdf_image(asset: &PdfAsset, pixel_scale: f64) -> Option<OwnedCGImage> {
    let scale = pixel_scale.clamp(0.5, 4.0);
    let px_w = (asset.width * scale).ceil().max(1.0) as usize;
    let px_h = (asset.height * scale).ceil().max(1.0) as usize;
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        if space.is_null() {
            return None;
        }
        let ctx = CGBitmapContextCreate(
            std::ptr::null_mut(),
            px_w,
            px_h,
            8,
            px_w * 4,
            space,
            K_CGIMAGE_ALPHA_PREMULTIPLIED_LAST,
        );
        CGColorSpaceRelease(space);
        if ctx.is_null() {
            return None;
        }
        CGContextSetInterpolationQuality(ctx, K_CGINTERPOLATION_HIGH);
        CGContextScaleCTM(ctx, px_w as f64 / asset.width, px_h as f64 / asset.height);
        draw_pdf_into(
            ctx,
            asset,
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(asset.width, asset.height),
            ),
        );
        let image = CGBitmapContextCreateImage(ctx);
        CGContextRelease(ctx);
        if image.is_null() {
            None
        } else {
            Some(OwnedCGImage(image))
        }
    }
}

/// Pre-rasterized CoreGraphics images for one device chrome at a given screen
/// size and Retina scale, built off the UI thread.
pub struct RasterizedChrome {
    pub chrome: Arc<DeviceChrome>,
    pub screen_points: (f64, f64),
    pub bezel: OwnedCGImage,
    pub buttons: Vec<(OwnedCGImage, Option<OwnedCGImage>)>,
}

/// Loads `identifier` and rasterizes the bezel and all button PDFs on the
/// caller's thread (meant for a background executor).
pub fn prepare_chrome(
    identifier: &str,
    screen_points: (f64, f64),
    backing_scale: f64,
) -> Option<Arc<RasterizedChrome>> {
    let chrome = load_chrome(identifier)?;
    let geometry = chrome.geometry(screen_points.0, screen_points.1);
    let bezel = render_bezel_image(
        &chrome,
        geometry.bezel_rect.width,
        geometry.bezel_rect.height,
        backing_scale,
    )?;
    let mut buttons = Vec::with_capacity(chrome.buttons.len());
    for button in &chrome.buttons {
        let normal = render_pdf_image(&button.image, backing_scale)?;
        let down = button
            .image_down
            .as_ref()
            .and_then(|asset| render_pdf_image(asset, backing_scale));
        buttons.push((normal, down));
    }
    Some(Arc::new(RasterizedChrome {
        chrome,
        screen_points,
        bezel,
        buttons,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_rect_agrees_with_orientation_to_framebuffer() {
        let (pw, ph) = (400.0, 800.0);
        let point = Rect {
            x: 80.0,
            y: 160.0,
            width: 0.0,
            height: 0.0,
        };
        for orientation in [
            Orientation::Portrait,
            Orientation::UpsideDown,
            Orientation::LandscapeLeft,
            Orientation::LandscapeRight,
        ] {
            let rotated = rotate_rect(point, pw, ph, orientation);
            let (uw, uh) = if orientation.is_landscape() {
                (ph, pw)
            } else {
                (pw, ph)
            };
            let (u, v) = (rotated.x / uw, rotated.y / uh);
            let (fb_x, fb_y) = orientation.to_framebuffer(u, v);
            assert!(
                (fb_x - point.x / pw).abs() < 1e-9 && (fb_y - point.y / ph).abs() < 1e-9,
                "{orientation:?} mismatch: got ({fb_x}, {fb_y}), expected ({}, {})",
                point.x / pw,
                point.y / ph
            );
        }
    }

    #[test]
    fn devicekit_chrome_loads_and_rasterizes_when_installed() {
        if !Path::new("/Library/Developer/DeviceKit/Chrome/phone11.devicechrome").exists() {
            return;
        }
        let raster = prepare_chrome("com.apple.dt.devicekit.chrome.phone11", (402.0, 874.0), 2.0)
            .expect("phone11 chrome should load and rasterize");
        assert!(!raster.bezel.as_ptr().is_null());
        assert_eq!(raster.chrome.buttons.len(), raster.buttons.len());
        assert!(raster.chrome.buttons.iter().any(|b| b.name == "power"));
        assert!(raster.chrome.buttons.iter().any(|b| b.name == "volume-up"));

        let viewport = Bounds::new(
            gpui::point(px(0.0), px(0.0)),
            gpui::size(px(480.0), px(900.0)),
        );
        let placed = layout_device(
            viewport,
            16.0,
            (402.0, 874.0),
            Orientation::Portrait,
            Some(&raster.chrome),
            ZoomMode::Fit,
            (0.0, 0.0),
        );
        // Inner screen sits strictly inside the outer bezel bounds.
        assert!(placed.screen_bounds.left() > placed.outer_bounds.left());
        assert!(placed.screen_bounds.right() < placed.outer_bounds.right());
        assert!(placed.screen_bounds.top() > placed.outer_bounds.top());
        assert!(placed.screen_bounds.bottom() < placed.outer_bounds.bottom());
        // Outer corners of the rasterized bezel must stay transparent (no
        // unclipped PDF paths or square backing leaking past the rounded bezel).
        let (img_w, img_h, rgba) = read_cgimage_rgba(raster.bezel.as_ptr());
        for (x, y) in [
            (0, 0),
            (5, 5),
            (img_w - 1, 0),
            (img_w - 6, 5),
            (0, img_h - 1),
            (5, img_h - 6),
            (img_w - 1, img_h - 1),
            (img_w - 6, img_h - 6),
        ] {
            let alpha = rgba[(y * img_w + x) * 4 + 3];
            assert_eq!(alpha, 0, "bezel corner ({x}, {y}) should be transparent");
        }
        let center_alpha = rgba[((img_h / 2) * img_w + (img_w / 2)) * 4 + 3];
        assert_eq!(center_alpha, 255, "bezel center should be opaque");
        assert_eq!(placed.buttons.len(), raster.chrome.buttons.len());
    }

    fn read_cgimage_rgba(image: CGImageRef) -> (usize, usize, Vec<u8>) {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGImageGetWidth(image: CGImageRef) -> usize;
            fn CGImageGetHeight(image: CGImageRef) -> usize;
            fn CGContextDrawImage(ctx: CGContextRef, rect: CGRect, image: CGImageRef);
        }
        unsafe {
            let w = CGImageGetWidth(image);
            let h = CGImageGetHeight(image);
            let mut buf = vec![0u8; w * h * 4];
            let space = CGColorSpaceCreateDeviceRGB();
            let ctx = CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                w,
                h,
                8,
                w * 4,
                space,
                K_CGIMAGE_ALPHA_PREMULTIPLIED_LAST,
            );
            CGColorSpaceRelease(space);
            CGContextDrawImage(
                ctx,
                CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)),
                image,
            );
            CGContextRelease(ctx);
            (w, h, buf)
        }
    }
}
