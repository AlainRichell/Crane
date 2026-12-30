//! Window shell: winit window + egui + CPU rasterizer into a GDI DIB.
//!
//! Measured on the target machine: DWM composites every window pixel on the
//! CPU, so swapping a 1920x1057 window costs 7-10 ms per frame whatever the API
//! (WGL, ANGLE/DXGI, borderless fullscreen), and reading pixels back from the
//! GPU costs another 3-5 ms fixed per frame (glReadPixels sync). The CPU
//! rasterizer in `soft.rs` draws the tessellated meshes straight into a DIB in
//! ~1-2 ms per full frame, and only the changed rectangle is repainted and
//! BitBlt'ed onto the window on partial frames (hover, selection), so DWM sees
//! tiny GDI updates just like DBeaver.

use crate::app::App;
use crate::brand;
use crate::perf::{self, PerfLog};
use crate::soft::SoftRenderer;
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, RGBQUAD, SRCCOPY,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, IsZoomed,
    SetWindowLongPtrW, SetWindowPos, GWLP_WNDPROC, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
    HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, NCCALCSIZE_PARAMS,
    SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYSIZEFRAME, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WM_NCCALCSIZE, WM_NCHITTEST,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowAttributes, WindowId};

/// Event loop wake-up posted by egui's repaint callback (worker threads call
/// `ctx.request_repaint()` when data arrives).
struct RepaintWake(Duration);

pub fn run(
    egui_ctx: egui::Context,
    make_app: Box<dyn FnOnce(egui::Context, PerfLog) -> App>,
) -> Result<(), String> {
    let event_loop = EventLoop::<RepaintWake>::with_user_event()
        .build()
        .map_err(|e| format!("event loop: {e}"))?;
    let proxy = event_loop.create_proxy();
    egui_ctx.set_request_repaint_callback(move |info| {
        let _ = proxy.send_event(RepaintWake(info.delay));
    });
    let mut shell = Shell {
        egui_ctx,
        make_app: Some(make_app),
        active: None,
        repaint_at: None,
        exit_requested: false,
    };
    event_loop
        .run_app(&mut shell)
        .map_err(|e| format!("event loop: {e}"))
}

struct Shell {
    egui_ctx: egui::Context,
    make_app: Option<Box<dyn FnOnce(egui::Context, PerfLog) -> App>>,
    active: Option<Active>,
    repaint_at: Option<Instant>,
    exit_requested: bool,
}

/// Original winit window proc, chained to from `window_proc`.
static OLD_WNDPROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Frameless title bar while keeping the native Win11 frame (shadow, rounded
/// corners, snap): the client area swallows the caption via WM_NCCALCSIZE and
/// hit-testing hands back resize edges instead of native chrome.
unsafe extern "system" fn window_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wp: usize,
    lp: isize,
) -> isize {
    unsafe {
    match msg {
        WM_NCCALCSIZE if wp != 0 => {
            if IsZoomed(hwnd) != 0 {
                // Maximized: client = monitor work area, or the resize-border
                // overhang would push content behind the screen edge.
                let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi: MONITORINFO = std::mem::zeroed();
                mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(mon, &mut mi) != 0 {
                    let params = lp as *mut NCCALCSIZE_PARAMS;
                    (*params).rgrc[0] = mi.rcWork;
                }
            }
            0
        }
        WM_NCHITTEST => {
            if IsZoomed(hwnd) != 0 {
                return HTCLIENT as isize;
            }
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut r = windows_sys::Win32::Foundation::RECT::default();
            if GetWindowRect(hwnd, &mut r) == 0 {
                return HTCLIENT as isize;
            }
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            // Caption buttons block (3 x 44 pt, 30 pt tall): keep it client so
            // its hit area never turns into a resize edge.
            let bw = 132 * dpi / 96;
            let bh = 30 * dpi / 96;
            if x >= r.right - bw && y < r.top + bh && x < r.right - 3 && y > r.top + 3 {
                return HTCLIENT as isize;
            }
            let bx = (GetSystemMetrics(SM_CXSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER)).max(6);
            let by = (GetSystemMetrics(SM_CYSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER)).max(6);
            let (left, right) = (x < r.left + bx, x >= r.right - bx);
            let (top, bottom) = (y < r.top + by, y >= r.bottom - by);
            let hit = match (left, right, top, bottom) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, _, _, _) => HTLEFT,
                (_, true, _, _) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (_, _, _, true) => HTBOTTOM,
                _ => HTCLIENT,
            };
            hit as isize
        }
        _ => {
            let old = OLD_WNDPROC.load(std::sync::atomic::Ordering::Relaxed);
            if old == 0 {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            let f: unsafe extern "system" fn(
                windows_sys::Win32::Foundation::HWND,
                u32,
                usize,
                isize,
            ) -> isize = std::mem::transmute(old);
            CallWindowProcW(Some(f), hwnd, msg, wp, lp)
        }
    }
    }
}

/// Window GDI surface: a memory DC with a top-down 32bpp DIB that the CPU
/// rasterizer fills and that is BitBlt'ed (fully or per damage rect) onto the
/// window.
struct GdiSurface {
    hwnd: isize,
    mem_dc: isize,
    dib: isize,
    bits: *mut u8,
    size: [u32; 2],
}

fn create_dib(
    screen_dc: *mut std::ffi::c_void,
    size: [u32; 2],
) -> Result<(*mut std::ffi::c_void, *mut u8), String> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size[0] as i32,
            biHeight: -(size[1] as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let dib =
        unsafe { CreateDIBSection(screen_dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0) };
    if dib.is_null() || bits.is_null() {
        return Err("CreateDIBSection failed".into());
    }
    Ok((dib, bits as *mut u8))
}

impl GdiSurface {
    fn new(hwnd: isize, size: [u32; 2]) -> Result<Self, String> {
        let screen_dc = unsafe { GetDC(hwnd as *mut _) };
        if screen_dc.is_null() {
            return Err("GetDC failed".into());
        }
        let mem_dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        let (dib, bits) = create_dib(screen_dc, size)?;
        unsafe {
            SelectObject(mem_dc, dib as *mut _);
            ReleaseDC(hwnd as *mut _, screen_dc);
        }
        Ok(Self {
            hwnd,
            mem_dc: mem_dc as isize,
            dib: dib as isize,
            bits,
            size,
        })
    }

    fn resize(&mut self, size: [u32; 2]) -> Result<(), String> {
        if self.size == size {
            return Ok(());
        }
        let screen_dc = unsafe { GetDC(self.hwnd as *mut _) };
        let (dib, bits) = create_dib(screen_dc, size)?;
        unsafe {
            SelectObject(self.mem_dc as *mut _, dib as *mut _);
            DeleteObject(self.dib as *mut _);
            ReleaseDC(self.hwnd as *mut _, screen_dc);
        }
        self.dib = dib as isize;
        self.bits = bits;
        self.size = size;
        Ok(())
    }

    fn blit(&self, rect: [i32; 4]) {
        let [x, y, w, h] = rect;
        if w <= 0 || h <= 0 {
            return;
        }
        unsafe {
            let hdc = GetDC(self.hwnd as *mut _);
            BitBlt(hdc, x, y, w, h, self.mem_dc as *mut _, x, y, SRCCOPY);
            ReleaseDC(self.hwnd as *mut _, hdc);
        }
    }
}

impl Drop for GdiSurface {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.dib as *mut _);
            DeleteDC(self.mem_dc as *mut _);
        }
    }
}

struct Active {
    window: Window,
    gdi: GdiSurface,
    renderer: SoftRenderer,
    egui_winit: egui_winit::State,
    app: App,
    /// Render time (UI + tessellation, before the present) of the previous
    /// frame, the same figure eframe exposes as `cpu_usage`.
    last_cpu_ms: Option<f32>,
    painted: bool,
    /// Per-primitive signatures of the last presented frame; frames identical
    /// to it skip raster+blit, frames that differ only in a small area repaint
    /// and blit just that rectangle.
    last_sigs: Vec<PrimSig>,
    last_screen_px: [u32; 2],
    full_presents: u64,
    partial_presents: u64,
    skipped_frames: u64,
    /// Next present must cover the whole window (resize, un-occlusion, ...).
    force_full: bool,
    stats_start: Instant,
    stat_full_n: u32,
    stat_full_ms: f64,
    stat_part_n: u32,
    stat_part_ms: f64,
    stat_part_area: f64,
    raster_threads: usize,
    close_requested: bool,
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn fnv(mut hash: u64, value: u64) -> u64 {
    hash ^= value;
    hash.wrapping_mul(FNV_PRIME)
}

/// Per-primitive fingerprint and screen-space bounds (points): enough to tell
/// which part of the window changed between two frames.
#[derive(Clone, Copy, PartialEq)]
struct PrimSig {
    hash: u64,
    rect: [f32; 4],
}

fn prim_sig(prim: &egui::ClippedPrimitive) -> PrimSig {
    let mut hash = FNV_OFFSET;
    let clip = prim.clip_rect;
    let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
    let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    match &prim.primitive {
        egui::epaint::Primitive::Mesh(mesh) => {
            hash = fnv(
                hash,
                match mesh.texture_id {
                    egui::TextureId::Managed(id) => id,
                    egui::TextureId::User(id) => id | (1 << 63),
                },
            );
            hash = fnv(hash, mesh.vertices.len() as u64);
            for v in &mesh.vertices {
                hash = fnv(
                    hash,
                    u64::from(v.pos.x.to_bits()) << 32 | u64::from(v.pos.y.to_bits()),
                );
                hash = fnv(
                    hash,
                    u64::from(v.uv.x.to_bits()) << 32 | u64::from(v.uv.y.to_bits()),
                );
                hash = fnv(hash, u64::from(u32::from_le_bytes(v.color.to_array())));
                min_x = min_x.min(v.pos.x);
                max_x = max_x.max(v.pos.x);
                min_y = min_y.min(v.pos.y);
                max_y = max_y.max(v.pos.y);
            }
            for i in &mesh.indices {
                hash = fnv(hash, u64::from(*i));
            }
        }
        egui::epaint::Primitive::Callback(cb) => {
            hash = fnv(hash, 2);
            hash = fnv(
                hash,
                u64::from(cb.rect.min.x.to_bits()) << 32 | u64::from(cb.rect.min.y.to_bits()),
            );
            min_x = cb.rect.min.x;
            min_y = cb.rect.min.y;
            max_x = cb.rect.max.x;
            max_y = cb.rect.max.y;
        }
    }
    hash = fnv(
        hash,
        u64::from(clip.min.x.to_bits()) << 32 | u64::from(clip.min.y.to_bits()),
    );
    hash = fnv(
        hash,
        u64::from(clip.max.x.to_bits()) << 32 | u64::from(clip.max.y.to_bits()),
    );
    let rect = [
        min_x.max(clip.min.x),
        min_y.max(clip.min.y),
        max_x.min(clip.max.x),
        max_y.max(clip.max.y),
    ];
    let rect = if rect[0] < rect[2] && rect[1] < rect[3] {
        rect
    } else {
        [0.0; 4]
    };
    PrimSig { hash, rect }
}

impl Shell {
    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<Active, String> {
        let attrs: WindowAttributes = Window::default_attributes()
            .with_title(brand::NAME)
            .with_window_icon(brand::window_icon())
            .with_inner_size(LogicalSize::new(1180.0, 740.0))
            .with_min_inner_size(LogicalSize::new(960.0, 600.0));
        let window = event_loop
            .create_window(attrs)
            .map_err(|e| format!("window: {e}"))?;
        let raw_handle = window
            .window_handle()
            .map_err(|e| format!("window handle: {e}"))?
            .as_raw();
        let hwnd = match raw_handle {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            _ => return Err("not a Win32 window".into()),
        };
        unsafe {
            let old = GetWindowLongPtrW(hwnd as *mut _, GWLP_WNDPROC);
            OLD_WNDPROC.store(old, std::sync::atomic::Ordering::Relaxed);
            SetWindowLongPtrW(hwnd as *mut _, GWLP_WNDPROC, window_proc as usize as isize);
            // Win11 rounded corners (ignored on older Windows).
            let pref: i32 = 2;
            DwmSetWindowAttribute(hwnd as *mut _, 33, &pref as *const i32 as *const _, 4);
            // Recompute the frame so the client area covers the whole window.
            SetWindowPos(
                hwnd as *mut _,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        let inner = window.inner_size();
        let screen_px = [inner.width.max(1), inner.height.max(1)];
        let gdi = GdiSurface::new(hwnd, screen_px)?;
        perf::diag("gdi surface ok");
        let renderer = SoftRenderer::new(gdi.bits, screen_px[0] as i32, screen_px[1] as i32);

        let egui_winit = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(8192),
        );

        perf::install_profiling();
        let header = format!(
            "{} {} | cpu rasterizer + GDI dirty-rect present",
            brand::NAME,
            env!("CARGO_PKG_VERSION")
        );
        let perf = PerfLog::start(&header);
        let app = (self.make_app.take().expect("app factory already used"))(
            self.egui_ctx.clone(),
            perf,
        );
        perf::diag("app created");

        window.request_redraw();
        Ok(Active {
            window,
            gdi,
            renderer,
            egui_winit,
            app,
            last_cpu_ms: None,
            painted: false,
            last_sigs: Vec::new(),
            last_screen_px: [0, 0],
            full_presents: 0,
            partial_presents: 0,
            skipped_frames: 0,
            force_full: true,
            stats_start: Instant::now(),
            stat_full_n: 0,
            stat_full_ms: 0.0,
            stat_part_n: 0,
            stat_part_ms: 0.0,
            stat_part_area: 0.0,
            raster_threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(2, 8),
            close_requested: false,
        })
    }
}

impl Active {
    fn sync_target(&mut self, screen_px: [u32; 2]) -> bool {
        if self.gdi.size == screen_px {
            return true;
        }
        match self.gdi.resize(screen_px) {
            Ok(()) => {
                self.renderer
                    .set_target(self.gdi.bits, screen_px[0] as i32, screen_px[1] as i32);
                self.force_full = true;
                true
            }
            Err(err) => {
                perf::diag(&format!("DIB resize failed: {err}"));
                false
            }
        }
    }

    fn paint(&mut self, repaint_at: &mut Option<Instant>) {
        let frame_started = Instant::now();
        let mut raw_input = self.egui_winit.take_egui_input(&self.window);
        self.app.preprocess_input(&mut raw_input);
        let ctx = self.app.ctx.clone();
        let last_cpu_ms = self.last_cpu_ms;
        self.app.window_maximized = self.window.is_maximized();
        let full_output = ctx.run_ui(raw_input, |ui| {
            self.app.ui(ui, last_cpu_ms);
        });
        if std::mem::take(&mut self.app.want_drag_window) {
            let _ = self.window.drag_window();
        }
        if std::mem::take(&mut self.app.want_minimize) {
            self.window.set_minimized(true);
        }
        if std::mem::take(&mut self.app.want_maximize_toggle) {
            let max = self.window.is_maximized();
            self.window.set_maximized(!max);
        }
        if std::mem::take(&mut self.app.want_close) {
            self.close_requested = true;
        }
        if std::mem::take(&mut self.app.want_fullscreen_toggle) {
            if self.window.fullscreen().is_some() {
                self.window.set_fullscreen(None);
            } else {
                self.window
                    .set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
            }
        }
        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = full_output;

        self.egui_winit
            .handle_platform_output(&self.window, platform_output);

        let size = self.window.inner_size();
        let screen_px = [size.width.max(1), size.height.max(1)];
        self.sync_target(screen_px);
        let primitives = ctx.tessellate(shapes, pixels_per_point);
        let sigs: Vec<PrimSig> = primitives.iter().map(prim_sig).collect();
        let textures_dirty = !textures_delta.set.is_empty() || !textures_delta.free.is_empty();

        // Classify the frame: identical (skip everything), small change (repaint
        // only the changed rectangle), or full present.
        let mut skip_present = false;
        let mut damage: Option<[i32; 4]> = None; // [x, y, w, h] physical px
        if !textures_dirty
            && !self.force_full
            && self.last_screen_px == screen_px
            && self.last_sigs.len() == sigs.len()
        {
            let mut changed: Option<(usize, usize)> = None;
            for (i, (new, old)) in sigs.iter().zip(&self.last_sigs).enumerate() {
                if new != old {
                    changed = Some(match changed {
                        None => (i, i),
                        Some((first, _)) => (first, i),
                    });
                }
            }
            match changed {
                None => skip_present = true,
                Some((first, last)) => {
                    let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
                    let (mut y0, mut y1) = (f32::INFINITY, f32::NEG_INFINITY);
                    for i in first..=last {
                        for r in [sigs[i].rect, self.last_sigs[i].rect] {
                            if r[0] < r[2] && r[1] < r[3] {
                                x0 = x0.min(r[0]);
                                y0 = y0.min(r[1]);
                                x1 = x1.max(r[2]);
                                y1 = y1.max(r[3]);
                            }
                        }
                    }
                    if x0 < x1 && y0 < y1 {
                        let x = ((x0 * pixels_per_point).floor() as i32 - 2).max(0);
                        let y = ((y0 * pixels_per_point).floor() as i32 - 2).max(0);
                        let right =
                            ((x1 * pixels_per_point).ceil() as i32 + 2).min(screen_px[0] as i32);
                        let bottom =
                            ((y1 * pixels_per_point).ceil() as i32 + 2).min(screen_px[1] as i32);
                        let w = right - x;
                        let h = bottom - y;
                        // Any damage gets the partial path: band raster and the
                        // blit are both proportional to the rect, so a big
                        // damage (grid scroll) still beats repainting the window.
                        if w > 0 && h > 0 {
                            damage = Some([x, y, w, h]);
                        }
                    }
                }
            }
        }

        self.last_cpu_ms = Some(frame_started.elapsed().as_secs_f32() * 1000.0);
        self.last_screen_px = screen_px;
        if !skip_present {
            self.force_full = false;
            let full = [0, 0, screen_px[0] as i32, screen_px[1] as i32];
            let rect = damage.unwrap_or(full);
            let started = Instant::now();
            self.renderer.apply_textures(&textures_delta);
            {
                profiling::scope!("raster");
                let clear = self.app.clear_color();
                let clear8 = [
                    (clear[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (clear[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (clear[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                ];
                self.renderer.render(
                    &primitives,
                    pixels_per_point,
                    clear8,
                    damage,
                    self.raster_threads,
                );
            }
            {
                profiling::scope!("bitblt");
                self.gdi.blit(rect);
            }
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            match damage {
                Some([_, _, w, h]) => {
                    self.partial_presents += 1;
                    self.stat_part_n += 1;
                    self.stat_part_ms += ms;
                    self.stat_part_area += f64::from(w) * f64::from(h);
                }
                None => {
                    self.full_presents += 1;
                    self.stat_full_n += 1;
                    self.stat_full_ms += ms;
                }
            }
            if !self.painted {
                self.painted = true;
                perf::diag(&format!(
                    "first frame presented, cpu {:.2} ms",
                    self.last_cpu_ms.unwrap_or(0.0)
                ));
            }
        } else {
            self.skipped_frames += 1;
        }
        self.last_sigs = sigs;

        if self.stats_start.elapsed() >= Duration::from_secs(1) {
            let part_avg_area = if self.stat_part_n > 0 {
                self.stat_part_area / f64::from(self.stat_part_n)
            } else {
                0.0
            };
            perf::set_extra(format!(
                "presents: full={}/{:.1}ms partial={}/{:.1}ms partial_area_avg={:.0}px",
                self.stat_full_n,
                self.stat_full_ms,
                self.stat_part_n,
                self.stat_part_ms,
                part_avg_area
            ));
            self.stats_start = Instant::now();
            self.stat_full_n = 0;
            self.stat_full_ms = 0.0;
            self.stat_part_n = 0;
            self.stat_part_ms = 0.0;
            self.stat_part_area = 0.0;
        }

        let mut delay = viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|output| output.repaint_delay)
            .unwrap_or(Duration::MAX);
        // An unchanged frame must not spin the loop at 100% CPU: if egui wants
        // another immediate pass after we skipped the present, retry shortly.
        if skip_present && delay < Duration::from_millis(8) {
            delay = Duration::from_millis(8);
        }
        *repaint_at = if delay.is_zero() {
            self.window.request_redraw();
            None
        } else if delay < Duration::from_secs(3600) {
            Some(Instant::now() + delay)
        } else {
            None
        };
    }
}

impl ApplicationHandler<RepaintWake> for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.active.is_some() {
            return;
        }
        match self.init(event_loop) {
            Ok(active) => self.active = Some(active),
            Err(err) => {
                perf::diag(&format!("init failed: {err}"));
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        match &event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
                return;
            }
            WindowEvent::RedrawRequested => {
                active.paint(&mut self.repaint_at);
                return;
            }
            WindowEvent::Resized(_) | WindowEvent::Occluded(false) => {
                active.force_full = true;
            }
            _ => {}
        }
        let response = active.egui_winit.on_window_event(&active.window, &event);
        if response.repaint {
            active.window.request_redraw();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: RepaintWake) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if event.0.is_zero() {
            self.repaint_at = None;
            active.window.request_redraw();
        } else if event.0 < Duration::from_secs(3600) {
            let at = Instant::now() + event.0;
            self.repaint_at = Some(match self.repaint_at {
                Some(prev) => prev.min(at),
                None => at,
            });
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.close_requested)
            || self.exit_requested
        {
            event_loop.exit();
            return;
        }
        let Some(active) = self.active.as_mut() else {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        };
        let size = active.window.inner_size();
        active.sync_target([size.width.max(1), size.height.max(1)]);
        match self.repaint_at {
            Some(at) if Instant::now() >= at => {
                self.repaint_at = None;
                active.window.request_redraw();
            }
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(active) = self.active.take() {
            perf::diag(&format!(
                "presents: full={} partial={} skipped_frames={}",
                active.full_presents, active.partial_presents, active.skipped_frames
            ));
        }
    }
}
