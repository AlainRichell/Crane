#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod brand;
mod db;
mod perf;
mod runtime;
mod soft;
mod secrets;
mod store;
mod theme;
mod ui;

use eframe::egui;

fn main() {
    perf::reset_diag();
    std::panic::set_hook(Box::new(|info| {
        perf::diag(&format!("PANIC {info}"));
    }));
    let ctx = egui::Context::default();
    theme::install(&ctx);
    if let Err(err) = runtime::run(
        ctx,
        Box::new(|ctx, perf| app::App::new(ctx, perf)),
    ) {
        perf::diag(&format!("runtime error: {err}"));
        std::process::exit(1);
    }
}
