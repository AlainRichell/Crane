//! Minimal window + GL shell built on winit/glutin/egui_glow instead of eframe's
//! runner, so the EGL path (ANGLE over Direct3D 11 on Windows) can be preferred
//! over WGL. WGL presents a window through a full-window GDI copy that costs
//! ~5.5 ns per pixel on the test machine (11-15 ms per frame at 1920x1057);
//! ANGLE presents through a DXGI swap chain on the GPU. If the ANGLE DLLs are
//! missing, glutin falls back to WGL automatically.

use crate::app::App;
use crate::perf::{self, PerfLog};
use eframe::egui;
use eframe::egui_glow;
use eframe::glow;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext};
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::{Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use glutin_winit::{ApiPreference, DisplayBuilder};
use raw_window_handle::HasWindowHandle;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowAttributes, WindowId};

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

struct Active {
    window: Window,
    gl_surface: Surface<WindowSurface>,
    gl_context: PossiblyCurrentContext,
    painter: egui_glow::Painter,
    egui_winit: egui_winit::State,
    app: App,
    /// Render time (UI + tessellation + GL submit, before the swap wait) of the
    /// previous frame, the same figure eframe exposes as `cpu_usage`.
    last_cpu_ms: Option<f32>,
    painted: bool,
    /// Fingerprint of the last frame actually submitted to the GPU. Mouse moves
    /// that do not change the picture skip clear/paint/swap: presenting a
    /// window costs ~5.5 ns per window pixel in DWM on this machine, so an
    /// identical frame is pure latency.
    last_presented: Option<u64>,
}

fn frame_fingerprint(
    primitives: &[egui::ClippedPrimitive],
    screen_px: [u32; 2],
    pixels_per_point: f32,
    textures_delta: &egui::TexturesDelta,
) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut mix = |v: u64| {
        hash ^= v;
        hash = hash.wrapping_mul(0x100000001b3);
    };
    mix(u64::from(screen_px[0]) << 32 | u64::from(screen_px[1]));
    mix(u64::from(pixels_per_point.to_bits()));
    mix(textures_delta.set.len() as u64);
    mix(textures_delta.free.len() as u64);
    mix(primitives.len() as u64);
    for prim in primitives {
        match &prim.primitive {
            egui::epaint::Primitive::Mesh(mesh) => {
                mix(1);
                mix(match mesh.texture_id {
                    egui::TextureId::Managed(id) => id,
                    egui::TextureId::User(id) => id | (1 << 63),
                });
                mix(mesh.vertices.len() as u64);
                mix(mesh.indices.len() as u64);
                for v in &mesh.vertices {
                    mix(u64::from(v.pos.x.to_bits()) << 32 | u64::from(v.pos.y.to_bits()));
                    mix(u64::from(v.uv.x.to_bits()) << 32 | u64::from(v.uv.y.to_bits()));
                    mix(u64::from(u32::from_le_bytes(v.color.to_array())));
                }
                for i in &mesh.indices {
                    mix(u64::from(*i));
                }
            }
            egui::epaint::Primitive::Callback(cb) => {
                mix(2);
                mix(cb.rect.min.x.to_bits() as u64);
                mix(cb.rect.min.y.to_bits() as u64);
            }
        }
        mix(prim.clip_rect.min.x.to_bits() as u64);
        mix(prim.clip_rect.min.y.to_bits() as u64);
        mix(prim.clip_rect.max.x.to_bits() as u64);
        mix(prim.clip_rect.max.y.to_bits() as u64);
    }
    hash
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

impl Shell {
    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<Active, String> {
        match self.init_with(event_loop, ApiPreference::PreferEgl) {
            Ok(active) => Ok(active),
            Err(err) => {
                perf::diag(&format!("EGL (ANGLE) path failed: {err}"));
                let result = self.init_with(event_loop, ApiPreference::FallbackEgl);
                if let Err(err) = &result {
                    perf::diag(&format!("WGL fallback also failed: {err}"));
                }
                result
            }
        }
    }

    fn init_with(
        &mut self,
        event_loop: &ActiveEventLoop,
        preference: ApiPreference,
    ) -> Result<Active, String> {
        let attrs: WindowAttributes = Window::default_attributes()
            .with_title("Gestor DB")
            .with_inner_size(LogicalSize::new(1180.0, 740.0))
            .with_min_inner_size(LogicalSize::new(960.0, 600.0));

        let template = ConfigTemplateBuilder::new().with_transparency(false);
        let (window, gl_config) = DisplayBuilder::new()
            // EGL (ANGLE/D3D11) first, WGL as fallback when ANGLE is unavailable.
            .with_preference(preference)
            .with_window_attributes(Some(attrs))
            .build(
                event_loop,
                template,
                |mut configs| {
                    configs
                        .next()
                        .expect("failed to find a matching GL configuration")
                },
            )
            .map_err(|e| format!("glutin display: {e}"))?;
        perf::diag(&format!("display ok ({preference:?})"));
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
        perf::diag("context ok");

        let size = window.inner_size();
        let surface_attrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_handle,
            NonZeroU32::new(size.width.max(1)).unwrap(),
            NonZeroU32::new(size.height.max(1)).unwrap(),
        );
        let gl_surface = unsafe { gl_display.create_window_surface(&gl_config, &surface_attrs) }
            .map_err(|e| format!("GL surface: {e}"))?;
        let gl_context = not_current
            .make_current(&gl_surface)
            .map_err(|e| format!("make_current: {e}"))?;
        let _ = gl_surface.set_swap_interval(&gl_context, SwapInterval::DontWait);
        perf::diag("surface ok");

        let gl = Arc::new(unsafe {
            glow::Context::from_loader_function_cstr(|name| gl_display.get_proc_address(name))
        });
        let painter = egui_glow::Painter::new(gl.clone(), "", None, false)
            .map_err(|e| format!("egui_glow painter: {e}"))?;
        perf::diag(&format!("painter ok | {}", gl_info(&gl)));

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
            "Gestor DB {} | {} | vsync=false | gl-path={:?}",
            env!("CARGO_PKG_VERSION"),
            gl_info(&gl),
            preference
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
            gl_surface,
            gl_context,
            painter,
            egui_winit,
            app,
            last_cpu_ms: None,
            painted: false,
            last_presented: None,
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

        let fingerprint = frame_fingerprint(
            &primitives,
            screen_px,
            pixels_per_point,
            &textures_delta,
        );
        self.last_cpu_ms = Some(frame_started.elapsed().as_secs_f32() * 1000.0);
        let mut presented = false;
        if self.last_presented != Some(fingerprint) {
            presented = true;
            self.last_presented = Some(fingerprint);
            // Let the driver know we are about to present (no-op on Windows).
            self.window.pre_present_notify();
            self.painter.clear(screen_px, self.app.clear_color());
            self.painter.paint_and_update_textures(
                screen_px,
                pixels_per_point,
                &primitives,
                &mut textures_delta,
            );
            profiling::scope!("swap_buffers");
            if let Err(err) = self.gl_surface.swap_buffers(&self.gl_context) {
                perf::diag(&format!("swap_buffers failed: {err}"));
            }
            if !self.painted {
                self.painted = true;
                perf::diag(&format!(
                    "first frame swapped, cpu {:.2} ms",
                    self.last_cpu_ms.unwrap_or(0.0)
                ));
            }
        }

        let mut delay = viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|output| output.repaint_delay)
            .unwrap_or(Duration::MAX);
        // An unchanged frame must not spin the loop at 100% CPU: if egui wants
        // another immediate pass after we skipped the swap, retry shortly.
        if !presented && delay < Duration::from_millis(8) {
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
                eprintln!("Gestor DB: no se pudo iniciar la ventana: {err}");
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
                if let (Some(w), Some(h)) = (
                    NonZeroU32::new(size.width.max(1)),
                    NonZeroU32::new(size.height.max(1)),
                ) {
                    active.gl_surface.resize(&active.gl_context, w, h);
                }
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
            active.painter.destroy();
        }
    }
}
