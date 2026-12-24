//! Password prompt shown when a connection has no password cached for this
//! session. Passwords stay in memory only.

use crate::theme::{bold_font, font, palette};
use eframe::egui::{self, Align, Align2, Color32, Layout, RichText, Stroke, TextEdit, Vec2};
use gestor_core::ConnectionConfig;

pub enum ConnectAction {
    StayOpen,
    Cancel,
    Submit(String),
}

pub struct ConnectDialog {
    pub conn_id: u64,
    pub name: String,
    pub target: String,
    pub password: String,
}

impl ConnectDialog {
    pub fn new(config: &ConnectionConfig, cached: Option<&str>) -> Self {
        Self {
            conn_id: config.id,
            name: config.name.clone(),
            target: format!("{} · {}:{}", config.kind.name(), config.host, config.port),
            password: cached.unwrap_or("").to_string(),
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> ConnectAction {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            return ConnectAction::Cancel;
        }
        let p = palette();
        let mut action = ConnectAction::StayOpen;

        egui::Window::new("Conectar")
            .id(egui::Id::unique("connect-dialog"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(340.0);
                ui.add_space(2.0);
                ui.label(RichText::new(&self.name).font(bold_font(13.0)).color(p.text));
                ui.label(RichText::new(&self.target).size(11.0).color(p.muted));
                ui.add_space(8.0);
                ui.label(RichText::new("Contraseña").font(font(12.0)).color(p.muted));
                let field = ui.add(
                    TextEdit::singleline(&mut self.password)
                        .password(true)
                        .desired_width(f32::INFINITY),
                );
                if !field.has_focus() && ctx.memory(|m| m.focused().is_none()) {
                    field.request_focus();
                }
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.add_space(10.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let go = ui.add(
                        egui::Button::new(
                            RichText::new("Conectar").font(font(12.5)).color(Color32::WHITE),
                        )
                        .fill(p.accent)
                        .stroke(Stroke::new(1.0, p.accent)),
                    );
                    let cancel = ui.add(egui::Button::new("Cancelar"));
                    if go.clicked() || enter {
                        action = ConnectAction::Submit(self.password.clone());
                    }
                    if cancel.clicked() {
                        action = ConnectAction::Cancel;
                    }
                });
            });

        action
    }
}
