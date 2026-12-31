//! The tray icon and the small dark panel it opens: the mounted disks, how full
//! they are, and buttons to open or eject each one.
//!
//! Drawn with GDI+ (antialiased shapes, ClearType text) into an off-screen bitmap,
//! and only when something changes, so it costs nothing while closed. The tray
//! icon is drawn the same way and doubles as a gauge of how full the disk is.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Once;

use crate::eject::{self, Event};

#[derive(Clone, PartialEq)]
pub struct DiskInfo {
    pub disk: u32,
    pub label: String,
    /// Such as `E:\`.
    pub root: String,
    pub total: u64,
    pub free: u64,
}

impl DiskInfo {
    fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }

    fn fraction_used(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        (self.used() as f64 / self.total as f64) as f32
    }

    fn letter(&self) -> &str {
        self.root.trim_end_matches('\\')
    }
}

type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type Gp = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectF {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

#[repr(C)]
struct PaintStruct {
    hdc: Hdc,
    erase: i32,
    paint: Rect,
    restore: i32,
    inc_update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: *mut c_void,
    icon: *mut c_void,
    cursor: *mut c_void,
    background: *mut c_void,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct NotifyIconData {
    size: u32,
    hwnd: Hwnd,
    id: u32,
    flags: u32,
    callback_message: u32,
    icon: *mut c_void,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: [u8; 16],
    balloon_icon: *mut c_void,
}

#[repr(C)]
struct TrackMouseEventData {
    size: u32,
    flags: u32,
    hwnd: Hwnd,
    hover_time: u32,
}

#[repr(C)]
struct GdiplusStartupInput {
    version: u32,
    debug_callback: *const c_void,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: *mut c_void,
        instance: *mut c_void,
        param: *mut c_void,
    ) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn BeginPaint(hwnd: Hwnd, paint: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, paint: *const PaintStruct) -> i32;
    fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn SystemParametersInfoW(action: u32, param: u32, out: *mut c_void, win_ini: u32) -> i32;
    fn LoadCursorW(instance: *mut c_void, name: *const u16) -> *mut c_void;
    fn SetCursor(cursor: *mut c_void) -> *mut c_void;
    fn TrackMouseEvent(data: *mut TrackMouseEventData) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn GetDpiForSystem() -> u32;
    fn SetProcessDpiAwarenessContext(context: isize) -> i32;
    fn DestroyIcon(icon: *mut c_void) -> i32;
    fn PostQuitMessage(code: i32);
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *const NotifyIconData) -> i32;
    fn ShellExecuteW(
        hwnd: Hwnd,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
    ) -> *mut c_void;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(hwnd: Hwnd, attribute: u32, value: *const c_void, size: u32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegGetValueW(
        key: isize,
        sub_key: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "gdiplus")]
extern "system" {
    fn GdiplusStartup(token: *mut usize, input: *const GdiplusStartupInput, output: *mut c_void) -> i32;
    fn GdipCreateFromHDC(hdc: Hdc, graphics: *mut Gp) -> i32;
    fn GdipCreateBitmapFromScan0(w: i32, h: i32, stride: i32, format: i32, scan0: *const u8, bitmap: *mut Gp) -> i32;
    fn GdipGetImageGraphicsContext(image: Gp, graphics: *mut Gp) -> i32;
    fn GdipDeleteGraphics(graphics: Gp) -> i32;
    fn GdipDisposeImage(image: Gp) -> i32;
    fn GdipSetSmoothingMode(graphics: Gp, mode: i32) -> i32;
    fn GdipSetTextRenderingHint(graphics: Gp, hint: i32) -> i32;
    fn GdipSetPixelOffsetMode(graphics: Gp, mode: i32) -> i32;
    fn GdipGraphicsClear(graphics: Gp, color: u32) -> i32;
    fn GdipCreateSolidFill(color: u32, brush: *mut Gp) -> i32;
    fn GdipDeleteBrush(brush: Gp) -> i32;
    fn GdipCreatePen1(color: u32, width: f32, unit: i32, pen: *mut Gp) -> i32;
    fn GdipDeletePen(pen: Gp) -> i32;
    fn GdipSetPenLineCap197819(pen: Gp, start: i32, end: i32, dash: i32) -> i32;
    fn GdipSetPenLineJoin(pen: Gp, join: i32) -> i32;
    fn GdipCreatePath(fill_mode: i32, path: *mut Gp) -> i32;
    fn GdipDeletePath(path: Gp) -> i32;
    fn GdipAddPathArc(path: Gp, x: f32, y: f32, w: f32, h: f32, start: f32, sweep: f32) -> i32;
    fn GdipAddPathLine(path: Gp, x1: f32, y1: f32, x2: f32, y2: f32) -> i32;
    fn GdipStartPathFigure(path: Gp) -> i32;
    fn GdipClosePathFigure(path: Gp) -> i32;
    fn GdipFillPath(graphics: Gp, brush: Gp, path: Gp) -> i32;
    fn GdipDrawPath(graphics: Gp, pen: Gp, path: Gp) -> i32;
    fn GdipFillEllipse(graphics: Gp, brush: Gp, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipFillRectangle(graphics: Gp, brush: Gp, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipCreateFontFamilyFromName(name: *const u16, collection: Gp, family: *mut Gp) -> i32;
    fn GdipDeleteFontFamily(family: Gp) -> i32;
    fn GdipCreateFont(family: Gp, size: f32, style: i32, unit: i32, font: *mut Gp) -> i32;
    fn GdipDeleteFont(font: Gp) -> i32;
    fn GdipStringFormatGetGenericTypographic(format: *mut Gp) -> i32;
    fn GdipCloneStringFormat(format: Gp, clone: *mut Gp) -> i32;
    fn GdipDeleteStringFormat(format: Gp) -> i32;
    fn GdipSetStringFormatAlign(format: Gp, align: i32) -> i32;
    fn GdipSetStringFormatLineAlign(format: Gp, align: i32) -> i32;
    fn GdipSetStringFormatFlags(format: Gp, flags: i32) -> i32;
    fn GdipSetStringFormatTrimming(format: Gp, trimming: i32) -> i32;
    fn GdipDrawString(graphics: Gp, text: *const u16, len: i32, font: Gp, layout: *const RectF, format: Gp, brush: Gp) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn GdipMeasureString(
        graphics: Gp,
        text: *const u16,
        len: i32,
        font: Gp,
        layout: *const RectF,
        format: Gp,
        bounds: *mut RectF,
        codepoints: *mut i32,
        lines: *mut i32,
    ) -> i32;
    fn GdipDrawImageRectI(graphics: Gp, image: Gp, x: i32, y: i32, w: i32, h: i32) -> i32;
    fn GdipCreateHICONFromBitmap(bitmap: Gp, icon: *mut *mut c_void) -> i32;
    fn GdipSaveImageToFile(image: Gp, name: *const u16, encoder: *const [u8; 16], params: *const c_void) -> i32;
}

/// Message the tray icon sends to the event-loop window.
pub const WM_TRAY: u32 = 0x8000 + 1;
const WM_PAINT: u32 = 0x000F;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_ACTIVATE: u32 = 0x0006;
const WM_SETCURSOR: u32 = 0x0020;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MOUSELEAVE: u32 = 0x02A3;

const PIXEL_FORMAT_PARGB: i32 = 0x000E_200B;
const PIXEL_FORMAT_ARGB: i32 = 0x0026_200A;

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    0xFF00_0000 | r << 16 | g << 8 | b
}

const BACKGROUND: u32 = rgb(0x0F, 0x10, 0x12);
const CARD: u32 = rgb(0x17, 0x18, 0x1C);
const TILE: u32 = rgb(0x22, 0x24, 0x2A);
const BORDER: u32 = rgb(0x28, 0x2A, 0x31);
const BORDER_STRONG: u32 = rgb(0x3A, 0x3D, 0x46);
const TRACK: u32 = rgb(0x2A, 0x2C, 0x33);
const FREE_DOT: u32 = rgb(0x4B, 0x4E, 0x59);
const ACCENT: u32 = rgb(0x8B, 0x7C, 0xF6);
const WARN: u32 = rgb(0xF5, 0xB5, 0x44);
const TEXT: u32 = rgb(0xF4, 0xF4, 0xF5);
const MUTED: u32 = rgb(0x8B, 0x8F, 0x98);
const INK: u32 = rgb(0x11, 0x12, 0x14);
const LIGHT_HOVER: u32 = rgb(0xFF, 0xFF, 0xFF);
const HOVER: u32 = rgb(0x1F, 0x21, 0x26);

const PANEL_WIDTH: f32 = 360.0;
const HEADER: f32 = 56.0;
const CARD_HEIGHT: f32 = 222.0;
const EMPTY_HEIGHT: f32 = 168.0;
const GAP: f32 = 10.0;
const FOOTER: f32 = 44.0;

#[derive(Clone, Copy)]
enum Action {
    Open(usize),
    Eject(u32),
    Quit,
}

#[derive(Clone, Copy)]
enum Glyph {
    Drive,
    /// The drive without its two lights.
    DriveOutline,
    Open,
    Eject,
}

struct State {
    owner: Hwnd,
    panel: Hwnd,
    scale: f32,
    disks: Vec<DiskInfo>,
    /// Clickable areas of the last paint, in pixels.
    targets: Vec<(RectF, Action)>,
    hover: Option<usize>,
    tracking_mouse: bool,
    tray_icon: *mut c_void,
    /// When the panel last closed itself for losing focus.
    hidden_at: Option<std::time::Instant>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn start_gdiplus() {
    static START: Once = Once::new();
    START.call_once(|| {
        let input = GdiplusStartupInput {
            version: 1,
            debug_callback: null(),
            suppress_background_thread: 0,
            suppress_external_codecs: 0,
        };
        let mut token = 0usize;
        // SAFETY: `input` is a valid GdiplusStartupInput; GDI+ stays loaded for
        // the life of the process.
        unsafe { GdiplusStartup(&mut token, &input, null_mut()) };
    });
}

fn human(bytes: u64) -> String {
    let b = bytes as f64;
    let text = if b >= 1e12 {
        format!("{:.2} TB", b / 1e12)
    } else if b >= 1e11 {
        format!("{:.0} GB", b / 1e9)
    } else if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else {
        format!("{:.0} MB", b / 1e6)
    };
    text.replace('.', ",")
}

/// A GDI+ drawing surface addressed in logical units (pixels at 100 % scaling).
struct Canvas {
    g: Gp,
    scale: f32,
}

impl Canvas {
    /// A canvas over `bitmap`. `clear_type` needs an opaque background.
    fn on(bitmap: Gp, scale: f32, clear_type: bool) -> Canvas {
        let mut g = null_mut();
        // SAFETY: `bitmap` is a live GDI+ bitmap; the modes are plain enums:
        // antialiased shapes, half-pixel offset, ClearType or greyscale text.
        unsafe {
            GdipGetImageGraphicsContext(bitmap, &mut g);
            GdipSetSmoothingMode(g, 4);
            GdipSetPixelOffsetMode(g, 4);
            GdipSetTextRenderingHint(g, if clear_type { 5 } else { 4 });
        }
        Canvas { g, scale }
    }

    fn rounded(&self, x: f32, y: f32, w: f32, h: f32, radius: f32) -> Gp {
        let s = self.scale;
        let (x, y, w, h) = (x * s, y * s, w * s, h * s);
        let d = (radius * s * 2.0).min(w).min(h).max(0.1);
        let mut path = null_mut();
        // SAFETY: the path is created here and deleted by the caller.
        unsafe {
            GdipCreatePath(0, &mut path);
            GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
            GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
            GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
            GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(path);
        }
        path
    }

    fn fill(&self, x: f32, y: f32, w: f32, h: f32, radius: f32, color: u32) {
        let path = self.rounded(x, y, w, h, radius);
        let mut brush = null_mut();
        // SAFETY: brush and path are created, used and deleted here.
        unsafe {
            GdipCreateSolidFill(color, &mut brush);
            GdipFillPath(self.g, brush, path);
            GdipDeleteBrush(brush);
            GdipDeletePath(path);
        }
    }

    /// A one-pixel outline just inside the given box.
    fn outline(&self, x: f32, y: f32, w: f32, h: f32, radius: f32, color: u32) {
        let inset = 0.5 / self.scale;
        let path = self.rounded(x + inset, y + inset, w - 2.0 * inset, h - 2.0 * inset, radius);
        let mut pen = null_mut();
        // SAFETY: pen and path are created, used and deleted here. Unit 2 is pixels.
        unsafe {
            GdipCreatePen1(color, 1.0, 2, &mut pen);
            GdipDrawPath(self.g, pen, path);
            GdipDeletePen(pen);
            GdipDeletePath(path);
        }
    }

    fn rect(&self, x: f32, y: f32, w: f32, h: f32, color: u32) {
        let s = self.scale;
        let mut brush = null_mut();
        // SAFETY: the brush is created, used and deleted here.
        unsafe {
            GdipCreateSolidFill(color, &mut brush);
            GdipFillRectangle(self.g, brush, x * s, y * s, w * s, h * s);
            GdipDeleteBrush(brush);
        }
    }

    fn dot(&self, x: f32, y: f32, diameter: f32, color: u32) {
        let s = self.scale;
        let mut brush = null_mut();
        // SAFETY: the brush is created, used and deleted here.
        unsafe {
            GdipCreateSolidFill(color, &mut brush);
            GdipFillEllipse(self.g, brush, x * s, y * s, diameter * s, diameter * s);
            GdipDeleteBrush(brush);
        }
    }

    /// Runs `draw` with a font of `size` and a single-line string format.
    fn with_font<T>(&self, size: f32, semibold: bool, draw: impl FnOnce(Gp, Gp) -> T) -> T {
        // Windows 11's own typeface, in its optical size for the text size; the
        // classic Segoe UI where that is missing.
        let names: [&str; 2] = match (semibold, size >= 20.0) {
            (true, true) => ["Segoe UI Variable Display Semib", "Segoe UI Semibold"],
            (true, false) => ["Segoe UI Variable Text Semibold", "Segoe UI Semibold"],
            (false, true) => ["Segoe UI Variable Display", "Segoe UI"],
            (false, false) => ["Segoe UI Variable Text", "Segoe UI"],
        };
        let (mut family, mut font, mut generic, mut format) = (null_mut(), null_mut(), null_mut(), null_mut());
        // SAFETY: every object is created here and deleted below; the names are
        // NUL-terminated. Unit 2 is pixels.
        unsafe {
            for name in names {
                if GdipCreateFontFamilyFromName(wide(name).as_ptr(), null_mut(), &mut family) == 0 {
                    break;
                }
                family = null_mut();
            }
            GdipCreateFont(family, size * self.scale, 0, 2, &mut font);
            GdipStringFormatGetGenericTypographic(&mut generic);
            GdipCloneStringFormat(generic, &mut format);
            // No wrapping, no clipping; an ellipsis when the text does not fit.
            GdipSetStringFormatFlags(format, 0x1000 | 0x4000 | 0x4);
            GdipSetStringFormatTrimming(format, 3);
            GdipSetStringFormatLineAlign(format, 1);
            let result = draw(font, format);
            GdipDeleteStringFormat(format);
            GdipDeleteFont(font);
            GdipDeleteFontFamily(family);
            result
        }
    }

    /// `align`: 0 left, 1 centre, 2 right. One line, vertically centred in the box.
    #[allow(clippy::too_many_arguments)]
    fn text(&self, text: &str, x: f32, y: f32, w: f32, h: f32, size: f32, semibold: bool, color: u32, align: i32) {
        let s = self.scale;
        let units: Vec<u16> = text.encode_utf16().collect();
        let layout = RectF { x: x * s, y: y * s, w: w * s, h: h * s };
        self.with_font(size, semibold, |font, format| {
            let mut brush = null_mut();
            // SAFETY: font and format are live for this call; the brush is
            // created and deleted here; the text buffer outlives the call.
            unsafe {
                GdipSetStringFormatAlign(format, align);
                GdipCreateSolidFill(color, &mut brush);
                GdipDrawString(self.g, units.as_ptr(), units.len() as i32, font, &layout, format, brush);
                GdipDeleteBrush(brush);
            }
        });
    }

    /// Width of `text`, in logical units.
    fn measure(&self, text: &str, size: f32, semibold: bool) -> f32 {
        let units: Vec<u16> = text.encode_utf16().collect();
        let layout = RectF { x: 0.0, y: 0.0, w: 10_000.0, h: 1_000.0 };
        let mut bounds = RectF::default();
        self.with_font(size, semibold, |font, format| {
            // SAFETY: font and format are live; the out-pointers are valid.
            unsafe {
                GdipMeasureString(self.g, units.as_ptr(), units.len() as i32, font, &layout, format, &mut bounds, null_mut(), null_mut());
            }
        });
        bounds.w / self.scale
    }

    /// A line icon on a 24-unit grid with a 2-unit round stroke, drawn `size` wide.
    fn glyph(&self, glyph: Glyph, x: f32, y: f32, size: f32, color: u32) {
        // Each figure is a polyline; `true` closes it.
        const BODY: &[(f32, f32)] = &[(2.0, 12.0), (2.0, 18.4), (3.6, 20.0), (20.4, 20.0), (22.0, 18.4), (22.0, 12.0), (18.6, 5.1), (16.8, 4.0), (7.2, 4.0), (5.4, 5.1)];
        let figures: &[(&[(f32, f32)], bool)] = match glyph {
            Glyph::DriveOutline => &[(BODY, true), (&[(2.0, 12.0), (22.0, 12.0)], false)],
            Glyph::Drive => &[
                (
                    &[
                        (2.0, 12.0),
                        (2.0, 18.4),
                        (3.6, 20.0),
                        (20.4, 20.0),
                        (22.0, 18.4),
                        (22.0, 12.0),
                        (18.6, 5.1),
                        (16.8, 4.0),
                        (7.2, 4.0),
                        (5.4, 5.1),
                    ],
                    true,
                ),
                (&[(2.0, 12.0), (22.0, 12.0)], false),
                (&[(6.0, 16.0), (6.01, 16.0)], false),
                (&[(10.0, 16.0), (10.01, 16.0)], false),
            ],
            Glyph::Open => &[(&[(7.0, 7.0), (17.0, 7.0), (17.0, 17.0)], false), (&[(7.0, 17.0), (17.0, 7.0)], false)],
            Glyph::Eject => &[
                (&[(12.0, 5.0), (5.0, 14.0), (19.0, 14.0)], true),
                (&[(5.0, 19.0), (19.0, 19.0)], false),
            ],
        };
        let unit = size / 24.0 * self.scale;
        let (ox, oy) = (x * self.scale, y * self.scale);
        let (mut path, mut pen) = (null_mut(), null_mut());
        // SAFETY: path and pen are created, used and deleted here. Line cap and
        // join 2 are "round"; unit 2 is pixels.
        unsafe {
            GdipCreatePath(0, &mut path);
            for (points, closed) in figures {
                GdipStartPathFigure(path);
                for pair in points.windows(2) {
                    GdipAddPathLine(path, ox + pair[0].0 * unit, oy + pair[0].1 * unit, ox + pair[1].0 * unit, oy + pair[1].1 * unit);
                }
                if *closed {
                    GdipClosePathFigure(path);
                }
            }
            GdipCreatePen1(color, (2.0 * unit).max(1.2), 2, &mut pen);
            GdipSetPenLineCap197819(pen, 2, 2, 2);
            GdipSetPenLineJoin(pen, 2);
            GdipDrawPath(self.g, pen, path);
            GdipDeletePen(pen);
            GdipDeletePath(path);
        }
    }

    /// A button with an icon and a label, centred together.
    fn button(&self, r: RectF, label: &str, glyph: Glyph, fill: Option<u32>, edge: Option<u32>, ink: u32) {
        if let Some(fill) = fill {
            self.fill(r.x, r.y, r.w, r.h, 9.0, fill);
        }
        if let Some(edge) = edge {
            self.outline(r.x, r.y, r.w, r.h, 9.0, edge);
        }
        let label_width = self.measure(label, 13.0, true);
        let start = r.x + (r.w - (15.0 + 7.0 + label_width)) / 2.0;
        self.glyph(glyph, start, r.y + (r.h - 15.0) / 2.0, 15.0, ink);
        self.text(label, start + 22.0, r.y, label_width + 8.0, r.h - 1.0, 13.0, true, ink, 0);
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: created in `Canvas::on`, deleted exactly once.
        unsafe { GdipDeleteGraphics(self.g) };
    }
}

fn panel_height(disks: usize) -> f32 {
    let cards = if disks == 0 { EMPTY_HEIGHT } else { disks as f32 * CARD_HEIGHT + (disks - 1) as f32 * GAP };
    HEADER + cards + FOOTER
}

/// Draws the whole panel into a new bitmap, which the caller disposes of.
/// Returns it with the clickable areas, in pixels.
fn render(disks: &[DiskInfo], hover: Option<usize>, scale: f32) -> (Gp, Vec<(RectF, Action)>) {
    start_gdiplus();
    let width = (PANEL_WIDTH * scale).round() as i32;
    let height = (panel_height(disks.len()) * scale).round() as i32;
    let mut bitmap = null_mut();
    // SAFETY: a new bitmap that owns its pixels.
    unsafe { GdipCreateBitmapFromScan0(width, height, 0, PIXEL_FORMAT_PARGB, null(), &mut bitmap) };
    let c = Canvas::on(bitmap, scale, true);
    // SAFETY: `c.g` is a live graphics object.
    unsafe { GdipGraphicsClear(c.g, BACKGROUND) };

    let mut targets: Vec<(RectF, Action)> = Vec::new();
    let pixels = |r: RectF| RectF { x: r.x * scale, y: r.y * scale, w: r.w * scale, h: r.h * scale };

    c.text("Arca", 20.0, 16.0, 120.0, 24.0, 16.0, true, TEXT, 0);
    let status = match disks.len() {
        0 => "Sin discos".to_string(),
        1 => "1 disco conectado".to_string(),
        n => format!("{n} discos conectados"),
    };
    c.text(&status, 140.0, 17.0, 200.0, 24.0, 12.0, false, MUTED, 2);

    let (left, card_width) = (12.0, PANEL_WIDTH - 24.0);
    let (x, inner) = (left + 18.0, card_width - 36.0);
    let mut y = HEADER;

    if disks.is_empty() {
        c.fill(left, y, card_width, EMPTY_HEIGHT, 14.0, CARD);
        c.outline(left, y, card_width, EMPTY_HEIGHT, 14.0, BORDER);
        c.fill(PANEL_WIDTH / 2.0 - 22.0, y + 30.0, 44.0, 44.0, 12.0, TILE);
        c.glyph(Glyph::Drive, PANEL_WIDTH / 2.0 - 11.0, y + 41.0, 22.0, MUTED);
        c.text("Ningún disco conectado", left, y + 88.0, card_width, 22.0, 14.0, true, TEXT, 1);
        c.text("Conecta un disco de Mac y aparecerá aquí", left, y + 112.0, card_width, 18.0, 12.0, false, MUTED, 1);
        y += EMPTY_HEIGHT;
    }

    for (index, disk) in disks.iter().enumerate() {
        if index > 0 {
            y += GAP;
        }
        c.fill(left, y, card_width, CARD_HEIGHT, 14.0, CARD);
        c.outline(left, y, card_width, CARD_HEIGHT, 14.0, BORDER);

        // Name, kind and drive letter.
        c.fill(x, y + 18.0, 36.0, 36.0, 10.0, TILE);
        c.glyph(Glyph::Drive, x + 8.0, y + 26.0, 20.0, TEXT);
        c.text(&disk.label, x + 48.0, y + 17.0, inner - 48.0 - 46.0, 20.0, 15.0, true, TEXT, 0);
        c.text("APFS · Solo lectura", x + 48.0, y + 37.0, inner - 48.0 - 46.0, 17.0, 12.0, false, MUTED, 0);
        c.fill(x + inner - 36.0, y + 25.0, 36.0, 22.0, 11.0, TRACK);
        c.text(disk.letter(), x + inner - 36.0, y + 25.0, 36.0, 21.0, 12.0, true, TEXT, 1);

        // Free space, large.
        let free = human(disk.free);
        c.text(&free, x, y + 68.0, inner, 38.0, 30.0, true, TEXT, 0);
        let free_width = c.measure(&free, 30.0, true);
        let of_total = format!("libres de {}", human(disk.total));
        c.text(&of_total, x + free_width + 9.0, y + 80.0, inner - free_width - 9.0, 20.0, 13.0, false, MUTED, 0);

        // Usage bar and legend.
        let fraction = disk.fraction_used().clamp(0.0, 1.0);
        let color = if fraction > 0.9 { WARN } else { ACCENT };
        c.fill(x, y + 116.0, inner, 8.0, 4.0, TRACK);
        c.fill(x, y + 116.0, (inner * fraction).max(8.0), 8.0, 4.0, color);
        let used = format!("Usado  {}  ·  {:.0} %", human(disk.used()), fraction * 100.0);
        c.dot(x, y + 138.5, 8.0, color);
        c.text(&used, x + 15.0, y + 133.0, 170.0, 18.0, 12.0, false, MUTED, 0);
        let free_label = format!("Libre  {free}");
        let free_label_width = c.measure(&free_label, 12.0, false);
        c.dot(x + inner - free_label_width - 15.0, y + 138.5, 8.0, FREE_DOT);
        c.text(&free_label, x + inner - free_label_width - 2.0, y + 133.0, free_label_width + 4.0, 18.0, 12.0, false, MUTED, 0);

        c.rect(x, y + 162.0, inner, 1.0 / scale, BORDER);

        // Buttons.
        let half = (inner - 8.0) / 2.0;
        let open = RectF { x, y: y + 172.0, w: half, h: 34.0 };
        let eject = RectF { x: x + half + 8.0, y: y + 172.0, w: half, h: 34.0 };
        let open_hot = hover == Some(targets.len());
        c.button(open, "Abrir", Glyph::Open, Some(if open_hot { LIGHT_HOVER } else { TEXT }), None, INK);
        targets.push((pixels(open), Action::Open(index)));
        let eject_hot = hover == Some(targets.len());
        c.button(eject, "Expulsar", Glyph::Eject, eject_hot.then_some(HOVER), Some(if eject_hot { BORDER_STRONG } else { BORDER }), TEXT);
        targets.push((pixels(eject), Action::Eject(disk.disk)));
        y += CARD_HEIGHT;
    }

    c.text("Tus archivos no se modifican", 20.0, y + 10.0, 200.0, 24.0, 11.5, false, MUTED, 0);
    let quit_width = c.measure("Cerrar Arca", 12.0, false);
    let quit = RectF { x: PANEL_WIDTH - 20.0 - quit_width - 16.0, y: y + 9.0, w: quit_width + 20.0, h: 26.0 };
    let quit_hot = hover == Some(targets.len());
    if quit_hot {
        c.fill(quit.x, quit.y, quit.w, quit.h, 8.0, HOVER);
    }
    c.text("Cerrar Arca", quit.x, quit.y, quit.w, quit.h - 1.0, 12.0, false, if quit_hot { TEXT } else { MUTED }, 1);
    targets.push((pixels(quit), Action::Quit));

    (bitmap, targets)
}

/// The tray icon: the outline of an external drive, the same shape as in the
/// panel, with a small bar inside showing the share of the disk in use.
/// Returns a GDI+ bitmap the caller disposes of.
fn icon_bitmap(size: i32, fraction: Option<f32>, dark_ink: bool) -> Gp {
    start_gdiplus();
    let mut bitmap = null_mut();
    // SAFETY: a new bitmap that owns its pixels.
    unsafe { GdipCreateBitmapFromScan0(size, size, 0, PIXEL_FORMAT_ARGB, null(), &mut bitmap) };
    // One logical unit is one sixteenth of the icon.
    let c = Canvas::on(bitmap, size as f32 / 16.0, false);
    let ink: u32 = if dark_ink { 0x1A1A1A } else { 0xFFFFFF };
    let solid = 0xFF00_0000 | ink;
    let faint = 0x5900_0000 | ink;
    // SAFETY: `c.g` is a live graphics object.
    unsafe { GdipGraphicsClear(c.g, 0) };
    c.glyph(Glyph::DriveOutline, 0.0, 0.0, 16.0, if fraction.is_some() { solid } else { faint });
    if let Some(fraction) = fraction {
        // The bar sits in the lower half of the drive, where its lights would be.
        c.fill(3.5, 9.8, 9.0, 1.9, 0.95, faint);
        c.fill(3.5, 9.8, (9.0 * fraction.clamp(0.0, 1.0)).max(1.9), 1.9, 0.95, solid);
    }
    bitmap
}

/// Whether the taskbar is light, which calls for a dark icon.
fn taskbar_is_light() -> bool {
    let (mut value, mut size) = (0u32, 4u32);
    // SAFETY: the strings are NUL-terminated; `value` is a 4-byte buffer for the
    // DWORD asked for. 0x80000001 is HKEY_CURRENT_USER, 0x10 RRF_RT_REG_DWORD.
    let status = unsafe {
        RegGetValueW(
            0x8000_0001u32 as i32 as isize,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
            wide("SystemUsesLightTheme").as_ptr(),
            0x10,
            null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        )
    };
    status == 0 && value == 1
}

/// Adds (0), updates (1) or removes (2) the tray icon.
fn tray_icon(message: u32) {
    let Some((owner, disks, old_icon)) = STATE.with(|s| {
        let s = s.borrow();
        let state = s.as_ref()?;
        Some((state.owner, state.disks.clone(), state.tray_icon))
    }) else {
        return;
    };
    let tip = match disks.as_slice() {
        [] => "Arca · sin discos".to_string(),
        [d] => format!("{} ({}) · {} libres", d.label, d.letter(), human(d.free)),
        many => format!("Arca · {} discos", many.len()),
    };
    let mut data = NotifyIconData {
        size: std::mem::size_of::<NotifyIconData>() as u32,
        hwnd: owner,
        id: 1,
        // message | icon | tip
        flags: 0x1 | 0x2 | 0x4,
        callback_message: WM_TRAY,
        icon: null_mut(),
        tip: [0; 128],
        state: 0,
        state_mask: 0,
        info: [0; 256],
        version: 0,
        info_title: [0; 64],
        info_flags: 0,
        guid: [0; 16],
        balloon_icon: null_mut(),
    };
    for (slot, unit) in data.tip.iter_mut().take(127).zip(tip.encode_utf16()) {
        *slot = unit;
    }
    // SAFETY: `data` is a correctly sized NOTIFYICONDATAW. The icon made here
    // replaces the previous one, which is destroyed once the shell has the new one.
    unsafe {
        if message != 2 {
            // SM_CXSMICON
            let size = GetSystemMetrics(49).max(16);
            let bitmap = icon_bitmap(size, disks.first().map(DiskInfo::fraction_used), taskbar_is_light());
            GdipCreateHICONFromBitmap(bitmap, &mut data.icon);
            GdipDisposeImage(bitmap);
        }
        Shell_NotifyIconW(message, &data);
        if !old_icon.is_null() {
            DestroyIcon(old_icon);
        }
    }
    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            state.tray_icon = data.icon;
        }
    });
}

/// Creates the tray icon and the (hidden) panel. `owner` is the event-loop window.
pub fn init(owner: Hwnd) {
    start_gdiplus();
    let class_name = wide("ArcaPanel");
    // SAFETY: plain Win32 window creation; every pointer outlives its call.
    let (panel, scale) = unsafe {
        let instance = GetModuleHandleW(null());
        let class = WndClassW {
            style: 0,
            wnd_proc: Some(panel_proc),
            cls_extra: 0,
            wnd_extra: 0,
            instance,
            icon: null_mut(),
            // IDC_ARROW
            cursor: LoadCursorW(null_mut(), 32512 as *const u16),
            background: null_mut(),
            menu_name: null(),
            class_name: class_name.as_ptr(),
        };
        RegisterClassW(&class);
        // WS_EX_TOOLWINDOW | WS_EX_TOPMOST, WS_POPUP
        let panel = CreateWindowExW(0x80 | 0x8, class_name.as_ptr(), class_name.as_ptr(), 0x8000_0000, 0, 0, 10, 10, null_mut(), null_mut(), instance, null_mut());
        // Windows 11: rounded corners (attribute 33) and a border in our own
        // colour (34, as 0x00BBGGRR). Harmless where unsupported.
        let round: u32 = 2;
        DwmSetWindowAttribute(panel, 33, (&round as *const u32).cast(), 4);
        let border: u32 = 0x0031_2A28;
        DwmSetWindowAttribute(panel, 34, (&border as *const u32).cast(), 4);
        (panel, GetDpiForSystem() as f32 / 96.0)
    };
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            owner,
            panel,
            scale,
            disks: Vec::new(),
            targets: Vec::new(),
            hover: None,
            tracking_mouse: false,
            tray_icon: null_mut(),
            hidden_at: None,
        })
    });
    tray_icon(0);
}

/// Must run before any window exists, so that text is drawn sharp.
pub fn enable_sharp_text() {
    // SAFETY: no preconditions. -4 is per-monitor DPI awareness, version 2.
    unsafe { SetProcessDpiAwarenessContext(-4) };
}

pub fn shutdown() {
    tray_icon(2);
}

/// Tells the panel which disks are mounted.
pub fn set_disks(disks: Vec<DiskInfo>) {
    let panel = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let state = s.as_mut()?;
        if state.disks == disks {
            return None;
        }
        state.disks = disks;
        state.hover = None;
        Some(state.panel)
    });
    let Some(panel) = panel else { return };
    tray_icon(1);
    // SAFETY: `panel` is our own window.
    if unsafe { IsWindowVisible(panel) } != 0 {
        place_and_show(false);
    }
}

/// Puts the panel in the corner by the tray, sized for its contents.
fn place_and_show(activate: bool) {
    let Some((panel, width, height, margin)) = STATE.with(|s| {
        let s = s.borrow();
        let state = s.as_ref()?;
        let px = |v: f32| (v * state.scale).round() as i32;
        Some((state.panel, px(PANEL_WIDTH), px(panel_height(state.disks.len())), px(12.0)))
    }) else {
        return;
    };
    let mut work = Rect::default();
    // SAFETY: SPI_GETWORKAREA (0x30) fills a RECT; `panel` is our own window.
    unsafe {
        SystemParametersInfoW(0x30, 0, (&mut work as *mut Rect).cast(), 0);
        let (x, y) = (work.right - width - margin, work.bottom - height - margin);
        // HWND_TOPMOST, SWP_SHOWWINDOW (plus SWP_NOACTIVATE when only refreshing)
        let flags = 0x40 | if activate { 0 } else { 0x10 };
        SetWindowPos(panel, -1isize as Hwnd, x, y, width, height, flags);
        InvalidateRect(panel, null(), 0);
        if activate {
            SetForegroundWindow(panel);
        }
    }
}

/// Called by the event loop for tray-icon messages.
pub fn on_tray(lparam: isize) {
    if lparam as u32 != WM_LBUTTONUP && lparam as u32 != WM_RBUTTONUP {
        return;
    }
    let Some((panel, hidden_at)) = STATE.with(|s| s.borrow().as_ref().map(|s| (s.panel, s.hidden_at))) else { return };
    // A click on the icon while the panel is open first takes the focus away,
    // which closes it; that same click must not open it again.
    if hidden_at.is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(300)) {
        return;
    }
    // SAFETY: `panel` is our own window. 0 is SW_HIDE.
    unsafe {
        if IsWindowVisible(panel) != 0 {
            ShowWindow(panel, 0);
        } else {
            place_and_show(true);
        }
    }
}

/// Saves pictures of the panel and of the tray icon, to judge the design
/// without opening anything: `panel.png`, `dos.png`, `vacio.png` and
/// `icono.png` in `dir`.
pub fn preview(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // The PNG encoder that ships with GDI+.
    let png: [u8; 16] = [0x06, 0xF4, 0x7C, 0x55, 0x04, 0x1A, 0xD3, 0x11, 0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E];
    let save = |bitmap: Gp, name: &str| {
        let path = wide(&dir.join(name).to_string_lossy());
        // SAFETY: `bitmap` is live and disposed of here; the path is NUL-terminated.
        unsafe {
            GdipSaveImageToFile(bitmap, path.as_ptr(), &png, null());
            GdipDisposeImage(bitmap);
        }
    };
    let sample = |disk, label: &str, root: &str, total, free| DiskInfo { disk, label: label.into(), root: root.into(), total, free };
    let one = [sample(2, "2TB Externo", "E:\\", 2_000_155_619_328, 1_745_352_380_416)];
    save(render(&one, Some(1), 2.0).0, "panel.png");
    let two = [one[0].clone(), sample(3, "4TB Trabajo", "F:\\", 4_000_000_000_000, 280_000_000_000)];
    save(render(&two, None, 2.0).0, "dos.png");
    save(render(&[], None, 2.0).0, "vacio.png");

    // The icon at several sizes and fill levels, on a taskbar-like strip.
    let mut strip = null_mut();
    // SAFETY: a new bitmap; the icons drawn onto it are disposed of right away.
    unsafe {
        GdipCreateBitmapFromScan0(520, 96, 0, PIXEL_FORMAT_PARGB, null(), &mut strip);
        let c = Canvas::on(strip, 1.0, true);
        GdipGraphicsClear(c.g, rgb(0x1C, 0x1C, 0x1C));
        let mut x = 16;
        for (size, fraction) in [(16, Some(0.13)), (16, Some(0.6)), (16, None), (24, Some(0.13)), (24, Some(0.93)), (32, Some(0.13)), (64, Some(0.13)), (64, Some(0.6)), (64, None)] {
            let icon = icon_bitmap(size, fraction, false);
            GdipDrawImageRectI(c.g, icon, x, (96 - size) / 2, size, size);
            GdipDisposeImage(icon);
            x += size + 24;
        }
    }
    save(strip, "icono.png");
    Ok(())
}

fn hit(x: f32, y: f32) -> Option<usize> {
    STATE.with(|s| s.borrow().as_ref()?.targets.iter().position(|(r, _)| r.contains(x, y)))
}

unsafe extern "system" fn panel_proc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    let point = || ((lparam & 0xFFFF) as i16 as f32, ((lparam >> 16) & 0xFFFF) as i16 as f32);
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            // SAFETY: standard paint bracket on our own window; the bitmap and
            // the graphics object are released here.
            unsafe {
                let mut ps = std::mem::zeroed::<PaintStruct>();
                let hdc = BeginPaint(hwnd, &mut ps);
                let view = STATE.with(|s| s.borrow().as_ref().map(|s| (s.disks.clone(), s.hover, s.scale)));
                if let Some((disks, hover, scale)) = view {
                    let (bitmap, targets) = render(&disks, hover, scale);
                    let mut g = null_mut();
                    GdipCreateFromHDC(hdc, &mut g);
                    let width = (PANEL_WIDTH * scale).round() as i32;
                    let height = (panel_height(disks.len()) * scale).round() as i32;
                    GdipDrawImageRectI(g, bitmap, 0, 0, width, height);
                    GdipDeleteGraphics(g);
                    GdipDisposeImage(bitmap);
                    STATE.with(|s| {
                        if let Some(state) = s.borrow_mut().as_mut() {
                            state.targets = targets;
                        }
                    });
                }
                EndPaint(hwnd, &ps);
            }
            0
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let (x, y) = point();
            let over = if msg == WM_MOUSEMOVE { hit(x, y) } else { None };
            let (changed, track) = STATE.with(|s| {
                let mut s = s.borrow_mut();
                let Some(state) = s.as_mut() else { return (false, false) };
                let changed = state.hover != over;
                state.hover = over;
                let track = msg == WM_MOUSEMOVE && !state.tracking_mouse;
                state.tracking_mouse = msg == WM_MOUSEMOVE;
                (changed, track)
            });
            // SAFETY: our own window; the struct is correctly sized. 2 is TME_LEAVE.
            unsafe {
                if track {
                    let mut data = TrackMouseEventData { size: std::mem::size_of::<TrackMouseEventData>() as u32, flags: 2, hwnd, hover_time: 0 };
                    TrackMouseEvent(&mut data);
                }
                if changed {
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        // A hand over anything clickable. 1 in the low word means the client area.
        WM_SETCURSOR if lparam & 0xFFFF == 1 => {
            let hot = STATE.with(|s| s.borrow().as_ref().is_some_and(|s| s.hover.is_some()));
            // SAFETY: stock cursors: IDC_HAND 32649, IDC_ARROW 32512.
            unsafe { SetCursor(LoadCursorW(null_mut(), (if hot { 32649usize } else { 32512usize }) as *const u16)) };
            1
        }
        // Clicking anywhere else closes the panel, like other tray flyouts.
        WM_ACTIVATE if wparam & 0xFFFF == 0 => {
            STATE.with(|s| {
                if let Some(state) = s.borrow_mut().as_mut() {
                    state.hidden_at = Some(std::time::Instant::now());
                }
            });
            // SAFETY: our own window. 0 is SW_HIDE.
            unsafe { ShowWindow(hwnd, 0) };
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = point();
            let action = STATE.with(|s| {
                let s = s.borrow();
                let state = s.as_ref()?;
                let (_, action) = state.targets.iter().find(|(r, _)| r.contains(x, y))?;
                Some((*action, state.disks.clone()))
            });
            let quit = match action {
                Some((Action::Open(index), disks)) => {
                    if let Some(disk) = disks.get(index) {
                        // SAFETY: NUL-terminated strings that outlive the call. 1
                        // is SW_SHOWNORMAL, 0 SW_HIDE.
                        unsafe {
                            ShellExecuteW(null_mut(), wide("open").as_ptr(), wide(&disk.root).as_ptr(), null(), null(), 1);
                            ShowWindow(hwnd, 0);
                        }
                    }
                    false
                }
                Some((Action::Eject(disk), _)) => eject::emit(Event::Eject(disk)),
                Some((Action::Quit, _)) => eject::emit(Event::Quit),
                None => false,
            };
            if quit {
                // SAFETY: no preconditions.
                unsafe { PostQuitMessage(0) };
            }
            0
        }
        // SAFETY: forwarding the arguments Windows gave us.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
