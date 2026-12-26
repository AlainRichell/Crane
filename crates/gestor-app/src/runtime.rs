//! Minimal window + GL shell built on winit/glutin/egui_glow instead of eframe's
//! runner.
//!
//! Present path: on this machine DWM composites every window pixel on the CPU
//! (~4-5 ns per window pixel), so swapping a full window costs 7-10 ms at
//! 1920x1057 no matter the API (WGL, ANGLE/DXGI and borderless fullscreen all
//! measured the same). GDI apps like DBeaver feel instant because they only
//! invalidate dirty rectangles. So the fast path renders with ANGLE (EGL over
//! Direct3D 11) into an offscreen framebuffer, reads back only the changed
//! rectangle and BitBlts it onto the window with GDI. If the EGL pbuffer/FBO
//! path cannot be created, the shell falls back to a classic WGL window surface
//! with `swap_buffers`.

use crate::app::App;
use crate::perf::{self, PerfLog};
use eframe::egui;
use eframe::egui_glow;
use eframe::glow;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext};
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::{
    PbufferSurface, Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface,
};
use glutin_winit::{ApiPreference, DisplayBuilder};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowAttributes, WindowId};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, RGBQUAD, SRCCOPY,
};

pub fn run(
    egui_ctx: egui::Context,
    make_app: Box<dyn FnOnce(egui::Context, PerfLog) -> App>,
) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("event loop: {e}"))?;
    let mut shell = Shell {
        egui_ctx,
        make_app: Some(make_app),
        active: None,
        repaint_at: None,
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
}

enum Presenter {
    /// ANGLE offscreen FBO + GDI BitBlt of the changed rectangle. The EGL
    /// context and pbuffer it was created on must stay alive as long as the
    /// painter uses the context.
    Gdi {
        gdi: GdiPresenter,
        _context: PossiblyCurrentContext,
        _pbuffer: Surface<PbufferSurface>,
    },
    /// Classic window surface with `swap_buffers` (WGL fallback).
    Swap {
        surface: Surface<WindowSurface>,
        context: PossiblyCurrentContext,
    },
}

struct GdiPresenter {
    fbo: glow::Framebuffer,
    color: glow::Texture,
    fb_size: [u32; 2],
    hwnd: isize,
    mem_dc: isize,
    dib: isize,
    bits: *mut u8,
    scratch: Vec<u8>,
}

struct Active {
    window: Window,
    presenter: Presenter,
    painter: egui_glow::Painter,
    egui_winit: egui_winit::State,
    app: App,
    /// Render time (UI + tessellation + GL submit, before the present wait) of
    /// the previous frame, the same figure eframe exposes as `cpu_usage`.
    last_cpu_ms: Option<f32>,
    painted: bool,
    /// Per-primitive signatures of the last presented frame; frames identical
    /// to it skip clear/paint/present, frames that differ only in a small area
    /// present just that rectangle.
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
        max_y.min(clip.max.y),
    ];
    let rect = if rect[0] < rect[2] && rect[1] < rect[3] {
        rect
    } else {
        [0.0; 4]
    };
    PrimSig { hash, rect }
}

fn gl_info(gl: &glow::Context) -> String {
    use glow::HasContext as _;
    unsafe {
        format!(
            "GL vendor={:?} renderer={:?} version={:?}",
            gl.get_parameter_string(glow::VENDOR),
            gl.get_parameter_string(glow::RENDERER),
            gl.get_parameter_string(glow::VERSION)
        )
    }
}

impl GdiPresenter {
    fn new(gl: &glow::Context, hwnd: isize, size: [u32; 2]) -> Result<Self, String> {
        let (fbo, color) = create_fbo(gl, size)?;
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
            fbo,
            color,
            fb_size: size,
            hwnd,
            mem_dc: mem_dc as isize,
            dib: dib as isize,
            bits,
            scratch: Vec::new(),
        })
    }

    fn resize(&mut self, gl: &glow::Context, size: [u32; 2]) {
        if self.fb_size == size {
            return;
        }
        if let Ok((fbo, color)) = create_fbo(gl, size) {
            unsafe {
                use glow::HasContext as _;
                gl.delete_framebuffer(self.fbo);
                gl.delete_texture(self.color);
            }
            self.fbo = fbo;
            self.color = color;
            self.fb_size = size;
        }
        let screen_dc = unsafe { GetDC(self.hwnd as *mut _) };
        if let Ok((dib, bits)) = create_dib(screen_dc, size) {
            unsafe {
                SelectObject(self.mem_dc as *mut _, dib as *mut _);
                DeleteObject(self.dib as *mut _);
                ReleaseDC(self.hwnd as *mut _, screen_dc);
            }
            self.dib = dib as isize;
            self.bits = bits;
        }
    }

    /// Read the rectangle back from the FBO into `scratch` (RGBA, bottom-up).
    fn read_back(&mut self, gl: &glow::Context, rect: [i32; 4]) {
        let [x, y, w, h] = rect;
        if w <= 0 || h <= 0 {
            return;
        }
        let fb_h = self.fb_size[1] as i32;
        let y_gl = fb_h - (y + h);
        let len = (w as usize) * (h as usize) * 4;
        self.scratch.resize(len, 0);
        unsafe {
            use glow::HasContext as _;
            gl.read_pixels(
                x,
                y_gl,
                w,
                h,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut self.scratch)),
            );
        }
    }

    /// Copy the read-back rect into the DIB: rows flipped to top-down, RGBA to
    /// BGRA.
    fn copy_to_dib(&mut self, rect: [i32; 4]) {
        let [x, y, w, h] = rect;
        if w <= 0 || h <= 0 {
            return;
        }
        let dib_w = self.fb_size[0] as usize;
        let row_bytes = w as usize * 4;
        for row in 0..h as usize {
            let src = &self.scratch[row * row_bytes..(row + 1) * row_bytes];
            let dst_row = y as usize + (h as usize - 1 - row);
            let dst_off = (dst_row * dib_w + x as usize) * 4;
            unsafe {
                let dst = std::slice::from_raw_parts_mut(self.bits.add(dst_off), row_bytes);
                for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        }
    }

    fn blit_to_window(&self, rect: [i32; 4]) {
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

impl Drop for GdiPresenter {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.dib as *mut _);
            DeleteDC(self.mem_dc as *mut _);
        }
    }
}

fn create_fbo(
    gl: &glow::Context,
    size: [u32; 2],
) -> Result<(glow::Framebuffer, glow::Texture), String> {
    use glow::HasContext as _;
    unsafe {
        let color = gl.create_texture().map_err(|e| format!("FBO texture: {e}"))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(color));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            size[0] as i32,
            size[1] as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::NEAREST as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::NEAREST as i32);
        gl.bind_texture(glow::TEXTURE_2D, None);
        let fbo = gl.create_framebuffer().map_err(|e| format!("FBO: {e}"))?;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(color),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if status != glow::FRAMEBUFFER_COMPLETE {
            return Err(format!("FBO incomplete: {status:#x}"));
        }
        Ok((fbo, color))
    }
}

fn create_dib(screen_dc: *mut std::ffi::c_void, size: [u32; 2]) -> Result<(*mut std::ffi::c_void, *mut u8), String> {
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
    let dib = unsafe {
        CreateDIBSection(
            screen_dc,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    if dib.is_null() || bits.is_null() {
        return Err("CreateDIBSection failed".into());
    }
    Ok((dib, bits as *mut u8))
}

impl Shell {
    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<Active, String> {
        match self.init_gdi(event_loop) {
            Ok(active) => Ok(active),
            Err(err) => {
                perf::diag(&format!("ANGLE/GDI path failed: {err}"));
                let result = self.init_swap(event_loop);
                if let Err(err) = &result {
                    perf::diag(&format!("WGL fallback also failed: {err}"));
                }
                result
            }
        }
    }

    /// Create window + ANGLE EGL context on a pbuffer, offscreen FBO and GDI
    /// blitter.
    fn init_gdi(&mut self, event_loop: &ActiveEventLoop) -> Result<Active, String> {
        let attrs: WindowAttributes = Window::default_attributes()
            .with_title("Gestor DB")
            .with_inner_size(LogicalSize::new(1180.0, 740.0))
            .with_min_inner_size(LogicalSize::new(960.0, 600.0));

        let template = ConfigTemplateBuilder::new().with_transparency(false);
        let (window, gl_config) = DisplayBuilder::new()
            .with_preference(ApiPreference::PreferEgl)
            .with_window_attributes(Some(attrs))
            .build(event_loop, template, |mut configs| {
                configs
                    .next()
                    .expect("failed to find a matching GL configuration")
            })
            .map_err(|e| format!("glutin display: {e}"))?;
        let window = window.ok_or_else(|| "window creation failed".to_owned())?;
        perf::diag("display ok (PreferEgl)");
        let raw_handle = window
            .window_handle()
            .map_err(|e| format!("window handle: {e}"))?
            .as_raw();

        let gl_display = gl_config.display();
        let context_attrs = [
            ContextAttributesBuilder::new().build(Some(raw_handle)),
            ContextAttributesBuilder::new()
                .with_context_api(ContextApi::Gles(None))
                .build(Some(raw_handle)),
        ];
        let mut created = unsafe { gl_display.create_context(&gl_config, &context_attrs[0]) };
        if created.is_err() {
            created = unsafe { gl_display.create_context(&gl_config, &context_attrs[1]) };
        }
        let not_current = created.map_err(|e| format!("GL context: {e}"))?;
        perf::diag("context ok");

        let size = window.inner_size();
        let pw = NonZeroU32::new(size.width.max(1)).unwrap();
        let ph = NonZeroU32::new(size.height.max(1)).unwrap();
        let pbuffer_attrs = SurfaceAttributesBuilder::<PbufferSurface>::new().build(pw, ph);
        let pbuffer = unsafe { gl_display.create_pbuffer_surface(&gl_config, &pbuffer_attrs) }
            .map_err(|e| format!("pbuffer: {e}"))?;
        let gl_context = not_current
            .make_current(&pbuffer)
            .map_err(|e| format!("make_current: {e}"))?;
        perf::diag("pbuffer ok");

        let gl = Arc::new(unsafe {
            glow::Context::from_loader_function_cstr(|name| gl_display.get_proc_address(name))
        });
        let painter = egui_glow::Painter::new(gl.clone(), "", None, false)
            .map_err(|e| format!("egui_glow painter: {e}"))?;
        perf::diag(&format!("painter ok | {}", gl_info(&gl)));

        let hwnd = match raw_handle {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            _ => return Err("not a Win32 window".into()),
        };
        let screen_px = [size.width.max(1), size.height.max(1)];
        let gdi = GdiPresenter::new(&gl, hwnd, screen_px)?;
        perf::diag("gdi presenter ok");

        self.finish(
            window,
            Presenter::Gdi {
                gdi,
                _context: gl_context,
                _pbuffer: pbuffer,
            },
            painter,
            gl,
            "GDI (ANGLE offscreen)",
        )
    }

    /// Fallback: WGL window surface + swap_buffers (the old behaviour).
    fn init_swap(&mut self, event_loop: &ActiveEventLoop) -> Result<Active, String> {
        let attrs: WindowAttributes = Window::default_attributes()
            .with_title("Gestor DB")
            .with_inner_size(LogicalSize::new(1180.0, 740.0))
            .with_min_inner_size(LogicalSize::new(960.0, 600.0));

        let template = ConfigTemplateBuilder::new().with_transparency(false);
        let (window, gl_config) = DisplayBuilder::new()
            .with_preference(ApiPreference::FallbackEgl)
            .with_window_attributes(Some(attrs))
            .build(event_loop, template, |mut configs| {
                configs
                    .next()
                    .expect("failed to find a matching GL configuration")
            })
            .map_err(|e| format!("glutin display: {e}"))?;
        let window = window.ok_or_else(|| "window creation failed".to_owned())?;
        let raw_handle = window
            .window_handle()
            .map_err(|e| format!("window handle: {e}"))?
            .as_raw();

        let gl_display = gl_config.display();
        let context_attrs = [
            ContextAttributesBuilder::new().build(Some(raw_handle)),
            ContextAttributesBuilder::new()
                .with_context_api(ContextApi::Gles(None))
                .build(Some(raw_handle)),
        ];
        let mut created = unsafe { gl_display.create_context(&gl_config, &context_attrs[0]) };
        if created.is_err() {
            created = unsafe { gl_display.create_context(&gl_config, &context_attrs[1]) };
        }
        let not_current = created.map_err(|e| format!("GL context: {e}"))?;

        let size = window.inner_size();
        let surface_attrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_handle,
            NonZeroU32::new(size.width.max(1)).unwrap(),
            NonZeroU32::new(size.height.max(1)).unwrap(),
        );
        let surface = unsafe { gl_display.create_window_surface(&gl_config, &surface_attrs) }
            .map_err(|e| format!("GL surface: {e}"))?;
        let context = not_current
            .make_current(&surface)
            .map_err(|e| format!("make_current: {e}"))?;
        let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);

        let gl = Arc::new(unsafe {
            glow::Context::from_loader_function_cstr(|name| gl_display.get_proc_address(name))
        });
        let painter = egui_glow::Painter::new(gl.clone(), "", None, false)
            .map_err(|e| format!("egui_glow painter: {e}"))?;

        self.finish(
            window,
            Presenter::Swap { surface, context },
            painter,
            gl,
            "WGL swap",
        )
    }

    fn finish(
        &mut self,
        window: Window,
        presenter: Presenter,
        painter: egui_glow::Painter,
        gl: Arc<glow::Context>,
        path: &str,
    ) -> Result<Active, String> {
        let egui_winit = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(painter.max_texture_side().max(2048)),
        );

        perf::install_profiling();
        let header = format!(
            "Gestor DB {} | {} | vsync=false | gl-path={}",
            env!("CARGO_PKG_VERSION"),
            gl_info(&gl),
            path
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
            presenter,
            painter,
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
        })
    }
}

impl Active {
    fn paint(&mut self, repaint_at: &mut Option<Instant>) {
        let frame_started = Instant::now();
        let raw_input = self.egui_winit.take_egui_input(&self.window);
        let ctx = self.app.ctx.clone();
        let last_cpu_ms = self.last_cpu_ms;
        let full_output = ctx.run_ui(raw_input, |ui| {
            self.app.ui(ui, last_cpu_ms);
        });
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
            mut textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = full_output;

        self.egui_winit
            .handle_platform_output(&self.window, platform_output);

        let size = self.window.inner_size();
        let screen_px = [size.width.max(1), size.height.max(1)];
        let primitives = ctx.tessellate(shapes, pixels_per_point);

        let gl_ctx = self.painter.gl().clone();
        // The offscreen target must match the window before anything is drawn
        // into it (a resize can land right before this frame).
        if let Presenter::Gdi { gdi, .. } = &mut self.presenter {
            if gdi.fb_size != screen_px {
                gdi.resize(&gl_ctx, screen_px);
                self.force_full = true;
            }
        }
        let sigs: Vec<PrimSig> = primitives.iter().map(prim_sig).collect();
        let textures_dirty = !textures_delta.set.is_empty() || !textures_delta.free.is_empty();

        // Classify the frame: identical (skip all GL work), small change (present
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
                        let area = f64::from(w.max(0)) * f64::from(h.max(0));
                        let window_area = f64::from(screen_px[0]) * f64::from(screen_px[1]);
                        if w > 0 && h > 0 && area < 0.6 * window_area {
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
            // Let the driver know we are about to present (no-op on Windows).
            self.window.pre_present_notify();
            if let Presenter::Gdi { gdi, .. } = &self.presenter {
                unsafe {
                    use glow::HasContext as _;
                    gl_ctx.bind_framebuffer(glow::FRAMEBUFFER, Some(gdi.fbo));
                }
            }
            self.painter.clear(screen_px, self.app.clear_color());
            self.painter.paint_and_update_textures(
                screen_px,
                pixels_per_point,
                &primitives,
                &mut textures_delta,
            );
            profiling::scope!("present");
            let full = [0, 0, screen_px[0] as i32, screen_px[1] as i32];
            match &mut self.presenter {
                Presenter::Gdi { gdi, .. } => {
                    let rect = damage.unwrap_or(full);
                    let started = Instant::now();
                    {
                        profiling::scope!("readback");
                        gdi.read_back(&gl_ctx, rect);
                    }
                    {
                        profiling::scope!("dib_copy");
                        gdi.copy_to_dib(rect);
                    }
                    {
                        profiling::scope!("bitblt");
                        gdi.blit_to_window(rect);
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
                }
                Presenter::Swap { surface, context } => {
                    unsafe {
                        use glow::HasContext as _;
                        gl_ctx.bind_framebuffer(glow::FRAMEBUFFER, None);
                    }
                    self.full_presents += 1;
                    if let Err(err) = surface.swap_buffers(context) {
                        perf::diag(&format!("swap_buffers failed: {err}"));
                    }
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
                self.stat_full_n, self.stat_full_ms, self.stat_part_n, self.stat_part_ms,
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

impl ApplicationHandler for Shell {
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
            WindowEvent::Resized(size) => {
                let w = NonZeroU32::new(size.width.max(1)).unwrap();
                let h = NonZeroU32::new(size.height.max(1)).unwrap();
                if let Presenter::Swap { surface, context } = &active.presenter {
                    surface.resize(context, w, h);
                }
                active.force_full = true;
            }
            WindowEvent::Occluded(false) => {
                active.force_full = true;
            }
            _ => {}
        }
        let response = active.egui_winit.on_window_event(&active.window, &event);
        if response.repaint {
            active.window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(active) = self.active.as_mut() else {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        };
        // Keep the offscreen target in sync with the window size while resizing.
        let gl_ctx = active.painter.gl().clone();
        if let Presenter::Gdi { gdi, .. } = &mut active.presenter {
            let size = active.window.inner_size();
            let target = [size.width.max(1), size.height.max(1)];
            if gdi.fb_size != target {
                gdi.resize(&gl_ctx, target);
                active.last_screen_px = target;
                active.force_full = true;
            }
        }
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
        if let Some(mut active) = self.active.take() {
            perf::diag(&format!(
                "presents: full={} partial={} skipped_frames={}",
                active.full_presents, active.partial_presents, active.skipped_frames
            ));
            active.painter.destroy();
        }
    }
}
