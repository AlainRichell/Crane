#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod db;
mod perf;
mod runtime;
mod secrets;
mod store;
mod theme;
mod ui;

use eframe::egui;

fn main() {
    let ctx = egui::Context::default();
    theme::install(&ctx);
    if let Err(err) = runtime::run(
        ctx,
        Box::new(|ctx, perf| app::App::new(ctx, perf)),
    ) {
        eprintln!("Gestor DB: {err}");
        std::process::exit(1);
    }
}
