#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod db;
mod perf;
mod secrets;
mod store;
mod theme;
mod ui;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 740.0])
            .with_min_inner_size([960.0, 600.0])
            .with_title("Gestor DB"),
        // Present every frame immediately instead of waiting for the next vblank;
        // vsync added visible latency to clicks and selection on the old GPU.
        glow_options: eframe::egui_glow::GlowConfiguration {
            vsync: false,
            ..Default::default()
        },
        ..Default::default()
    };
    eframe::run_native(
        "Gestor DB",
        options,
        Box::new(|cc| {
            theme::install(&cc.egui_ctx);
            let gl_info = match &cc.gl {
                Some(gl) => {
                    use eframe::glow::HasContext as _;
                    unsafe {
                        format!(
                            "GL vendor={:?} renderer={:?} version={:?}",
                            gl.get_parameter_string(eframe::glow::VENDOR),
                            gl.get_parameter_string(eframe::glow::RENDERER),
                            gl.get_parameter_string(eframe::glow::VERSION)
                        )
                    }
                }
                None => "GL: none".to_owned(),
            };
            let header = format!(
                "Gestor DB {} | {gl_info} | vsync=false",
                env!("CARGO_PKG_VERSION")
            );
            perf::install_profiling();
            let perf = perf::PerfLog::start(&header);
            Ok(Box::new(app::App::new(cc.egui_ctx.clone(), perf)) as Box<dyn eframe::App>)
        }),
    )
}
