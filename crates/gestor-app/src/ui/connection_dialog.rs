//! New/edit connection dialog. The engine selector decides which driver the
//! connection will use and which fields apply; fields that do not apply stay
//! visible but disabled.

use crate::theme::{font, palette};
use eframe::egui::{self, Align, Align2, Color32, CornerRadius, Layout, RichText, Stroke, TextEdit, Ui, Vec2};
use gestor_core::{ConnectionConfig, DriverKind};

const LABEL_W: f32 = 118.0;
const ROW_W: f32 = 430.0;

pub enum DialogAction {
    StayOpen,
    Cancel,
    /// `(config, editing id, typed password)`: the password is optional and is
    /// only remembered after a successful connection.
    Submit(ConnectionConfig, Option<u64>, Option<String>),
}

pub struct ConnectionDialog {
    conn_id: u64,
    editing: Option<u64>,
    has_saved_password: bool,
    draft: Draft,
    error: Option<String>,
}

struct Draft {
    name: String,
    kind: DriverKind,
    host: String,
    port: String,
    user: String,
    password: String,
    database: String,
    file_path: String,
}

impl ConnectionDialog {
    pub fn new(conn_id: u64) -> Self {
        let kind = DriverKind::MySql;
        Self {
            conn_id,
            editing: None,
            has_saved_password: false,
            draft: Draft {
                name: String::new(),
                kind,
                host: "localhost".into(),
                port: kind
                    .default_port()
                    .map(|p| p.to_string())
                    .unwrap_or_default(),
                user: String::new(),
                password: String::new(),
                database: String::new(),
                file_path: String::new(),
            },
            error: None,
        }
    }

    pub fn edit(config: &ConnectionConfig, has_saved_password: bool) -> Self {
        Self {
            conn_id: config.id,
            editing: Some(config.id),
            has_saved_password,
            draft: Draft {
                name: config.name.clone(),
                kind: config.kind,
                host: config.host.clone(),
                port: if config.kind.uses_server() {
                    config.port.to_string()
                } else {
                    String::new()
                },
                user: config.user.clone(),
                password: String::new(),
                database: config.database.clone(),
                file_path: config.file_path.clone(),
            },
            error: None,
        }
    }

    pub fn with_error(mut self, message: String) -> Self {
        self.error = Some(message);
        self
    }

    /// `self.error` is cleared when the user retries a submit, so the message
    /// always describes the last attempt.
    pub fn show(&mut self, ctx: &egui::Context) -> DialogAction {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            return DialogAction::Cancel;
        }

        let p = palette();
        let mut action = DialogAction::StayOpen;
        let title = if self.editing.is_some() {
            "Editar conexión"
        } else {
            "Nueva conexión"
        };

        egui::Window::new(title)
            .id(egui::Id::unique("connection-dialog"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(ROW_W);
                ui.add_space(2.0);

                form_row(ui, "Nombre", |ui| {
                    let w = ui.available_width();
                    ui.add(
                        TextEdit::singleline(&mut self.draft.name)
                            .desired_width(w)
                            .hint_text("Mi servidor"),
                    );
                });

                form_row(ui, "Tipo de conexión", |ui| {
                    let prev = self.draft.kind;
                    egui::ComboBox::from_id_salt("conn_kind")
                        .selected_text(prev.name())
                        .width(206.0)
                        .show_ui(ui, |ui| {
                            for kind in DriverKind::ALL {
                                ui.selectable_value(&mut self.draft.kind, kind, kind.name());
                            }
                        });

                    // Switching engine resets an untouched port to the new default.
                    if self.draft.kind != prev {
                        let old_default = prev.default_port().map(|n| n.to_string());
                        let untouched = self.draft.port.trim().is_empty()
                            || Some(self.draft.port.trim().to_string()) == old_default;
                        if untouched {
                            self.draft.port = self
                                .draft
                                .kind
                                .default_port()
                                .map(|n| n.to_string())
                                .unwrap_or_default();
                        }
                    }
                });

                let kind = self.draft.kind;
                ui.horizontal(|ui| {
                    ui.add_space(LABEL_W + 6.0);
                    let hint = if kind.uses_server() {
                        format!(
                            "{} — conexión TCP al servidor en el puerto indicado.",
                            kind.name()
                        )
                    } else {
                        "SQLite — archivo local, sin servidor ni credenciales.".to_string()
                    };
                    ui.label(RichText::new(hint).size(10.5).color(p.muted));
                });
                ui.add_space(2.0);

                ui.add_enabled_ui(kind.uses_server(), |ui| {
                    form_row(ui, "Servidor", |ui| {
                        let port_w = 64.0;
                        let host_w = (ui.available_width() - port_w - 54.0).max(120.0);
                        ui.add(
                            TextEdit::singleline(&mut self.draft.host)
                                .desired_width(host_w)
                                .hint_text("localhost"),
                        );
                        ui.label(RichText::new("Puerto").size(11.0).color(p.muted));
                        ui.add(
                            TextEdit::singleline(&mut self.draft.port).desired_width(port_w),
                        );
                    });
                    form_row(ui, "Usuario", |ui| {
                        let w = ui.available_width();
                        ui.add(TextEdit::singleline(&mut self.draft.user).desired_width(w));
                    });
                    form_row(ui, "Contraseña", |ui| {
                        let w = ui.available_width();
                        let hint = if self.has_saved_password {
                            "Guardada (déjala vacía para conservarla)"
                        } else {
                            ""
                        };
                        ui.add(
                            TextEdit::singleline(&mut self.draft.password)
                                .password(true)
                                .desired_width(w)
                                .hint_text(hint),
                        );
                    });
                    form_row(ui, "Base de datos", |ui| {
                        let w = ui.available_width();
                        ui.add(
                            TextEdit::singleline(&mut self.draft.database)
                                .desired_width(w)
                                .hint_text("Opcional"),
                        );
                    });
                });

                ui.add_enabled_ui(!kind.uses_server(), |ui| {
                    form_row(ui, "Archivo", |ui| {
                        let w = ui.available_width();
                        ui.add(
                            TextEdit::singleline(&mut self.draft.file_path)
                                .desired_width(w)
                                .hint_text(r"C:\ruta\base.db"),
                        );
                    });
                });

                if let Some(err) = &self.error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(err).size(11.5).color(p.error));
                }

                ui.add_space(8.0);
                let (rule, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rule, CornerRadius::ZERO, p.border);
                ui.add_space(6.0);

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let save = ui.add(
                        egui::Button::new(RichText::new("Guardar").font(font(12.5)).color(Color32::WHITE))
                            .fill(p.accent)
                            .stroke(Stroke::new(1.0, p.accent)),
                    );
                    let cancel = ui.add(egui::Button::new(RichText::new("Cancelar").font(font(12.5))));
                    if save.clicked() {
                        match self.build_config() {
                            Ok(config) => {
                                let typed = if self.draft.password.is_empty() {
                                    None
                                } else {
                                    Some(self.draft.password.clone())
                                };
                                action = DialogAction::Submit(config, self.editing, typed);
                            }
                            Err(message) => self.error = Some(message),
                        }
                    }
                    if cancel.clicked() {
                        action = DialogAction::Cancel;
                    }
                });
            });

        action
    }

    fn build_config(&self) -> Result<ConnectionConfig, String> {
        let d = &self.draft;
        let (host, port, user, database, file_path) = if d.kind.uses_server() {
            let port: u16 = if d.port.trim().is_empty() {
                d.kind.default_port().unwrap_or(0)
            } else {
                d.port
                    .trim()
                    .parse()
                    .map_err(|_| "El puerto debe ser un número entre 1 y 65535.".to_string())?
            };
            (
                d.host.trim().to_string(),
                port,
                d.user.trim().to_string(),
                d.database.trim().to_string(),
                String::new(),
            )
        } else {
            (
                String::new(),
                0,
                String::new(),
                String::new(),
                d.file_path.trim().to_string(),
            )
        };

        let config = ConnectionConfig {
            id: self.conn_id,
            name: d.name.trim().to_string(),
            kind: d.kind,
            host,
            port,
            user,
            database,
            file_path,
        };
        config.validate()?;
        Ok(config)
    }
}

fn form_row(ui: &mut Ui, label: &str, add_field: impl FnOnce(&mut Ui)) {
    let p = palette();
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(LABEL_W, 22.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.label(RichText::new(label).font(font(12.0)).color(p.muted));
            },
        );
        add_field(ui);
    });
}
