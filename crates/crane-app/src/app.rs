//! Main window: connection tree, editor tabs + virtualized grid,
//! bottom query builder strip and status bar.

use crate::brand;
use crate::db;
use crate::perf::PerfLog;
use crate::secrets;
use crate::store;
use crate::theme::{self, bold_font, font, mono, palette};
use crate::ui::connect_dialog::{ConnectAction, ConnectDialog};
use crate::ui::connection_dialog::{ConnectionDialog, DialogAction};
use eframe::egui::text::LayoutJob;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Galley, Layout, Painter, Pos2, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use crane_core::{
    CellRef, ColumnData, ConnectionConfig, DataSet, DriverKind, Filter, Join, Operator, QuerySpec,
    SortDir, build_query, split_values,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

const GRID_ROW_H: f32 = 24.0;
const GRID_HEADER_H: f32 = 27.0;
const GRID_ROWNUM_W: f32 = 46.0;
const PREVIEW_LIMIT: u32 = 200;
/// Load the next page when fewer than this many rows remain below the view.
const PREFETCH_ROWS: usize = 30;
/// Drag-selection auto-scroll speeds (points/second), accelerated by the
/// distance the pointer is outside the grid (capped).
const DRAG_SCROLL_MIN: f32 = 240.0;
const DRAG_SCROLL_GAIN: f32 = 18.0;
const DRAG_SCROLL_MAX: f32 = 3000.0;
const CELL_CACHE_CAP: usize = 8192;
const WIDTH_SAMPLE_ROWS: usize = 200;
const MIN_COL_WIDTH: f32 = 36.0;
const MAX_COL_WIDTH: f32 = 800.0;
/// Points scrolled per mouse-wheel notch (3 rows, like native grids).
const WHEEL_SCROLL_STEP: f32 = 3.0 * GRID_ROW_H;

enum SidebarAction {
    New,
    Select(u64),
    Edit(u64),
    Delete(u64),
    ToggleConn(u64),
    Connect(u64),
    Disconnect(u64),
    ToggleDb(u64, String),
    OpenTable(u64, String, String),
}

/// One visible interactive row of the connections tree (keyboard selection).
#[derive(Clone, PartialEq, Eq, Debug)]
enum TreeRow {
    Conn(u64),
    Db(u64, String),
    Table(u64, String, String),
}

#[derive(Clone)]
enum ConnState {
    Idle,
    Connecting,
    Connected,
    Failed(String),
}

struct ConnTree {
    databases: Vec<String>,
    expanded_dbs: HashSet<String>,
    /// Absent while loading; `Err` keeps the listing error visible under the db.
    tables: HashMap<String, Result<Vec<db::TableInfo>, String>>,
}

enum TabState {
    Loading,
    Ready,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Selection {
    Cells {
        anchor_row: usize,
        anchor_col: usize,
        focus_row: usize,
        focus_col: usize,
    },
    Rows {
        anchor: usize,
        focus: usize,
    },
}

impl Selection {
    /// (first_row, last_row, first_col, last_col), inclusive, for cell ranges.
    fn cell_range(self) -> Option<(usize, usize, usize, usize)> {
        match self {
            Selection::Cells {
                anchor_row,
                anchor_col,
                focus_row,
                focus_col,
            } => Some((
                anchor_row.min(focus_row),
                anchor_row.max(focus_row),
                anchor_col.min(focus_col),
                anchor_col.max(focus_col),
            )),
            Selection::Rows { .. } => None,
        }
    }

    fn row_range(self) -> (usize, usize) {
        match self {
            Selection::Cells {
                anchor_row,
                focus_row,
                ..
            } => (anchor_row.min(focus_row), anchor_row.max(focus_row)),
            Selection::Rows { anchor, focus } => (anchor.min(focus), anchor.max(focus)),
        }
    }
}

#[derive(Clone)]
struct FilterDraft {
    column: Option<String>,
    operator: Operator,
    value: String,
    join: Join,
    enabled: bool,
    /// True once the operator was explicitly chosen (menu/Enter); drives the
    /// keyboard cursor position when the builder regains focus.
    operator_confirmed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BuilderStep {
    Column,
    Operator,
    Value,
}

#[derive(Clone)]
struct BuilderPopup {
    row: usize,
    step: BuilderStep,
    search: String,
    highlight: usize,
    /// Keyboard moved the highlight: scroll it into view once.
    scroll_to: bool,
}

/// Keyboard state of the query builder (active tab): cursor over
/// (filter row, step), open type-to-search dropdown and its geometry.
struct BuilderUi {
    focus: bool,
    cursor: (usize, BuilderStep),
    popup: Option<BuilderPopup>,
    apply: bool,
    bar_rect: Rect,
    popup_rect: Rect,
}

impl BuilderUi {
    fn new() -> Self {
        Self {
            focus: false,
            cursor: (0, BuilderStep::Column),
            popup: None,
            apply: false,
            bar_rect: Rect::NOTHING,
            popup_rect: Rect::NOTHING,
        }
    }
}

struct BuilderState {
    filters: Vec<FilterDraft>,
    order_column: Option<String>,
    order_dir: SortDir,
    limit: String,
    show_sql: bool,
    error: Option<String>,
}

impl BuilderState {
    fn new() -> Self {
        Self {
            filters: vec![FilterDraft {
                column: None,
                operator: Operator::Eq,
                value: String::new(),
                join: Join::And,
                enabled: true,
                operator_confirmed: false,
            }],
            order_column: None,
            order_dir: SortDir::Asc,
            limit: PREVIEW_LIMIT.to_string(),
            show_sql: false,
            error: None,
        }
    }

    /// Where the keyboard cursor lands when focusing the builder: the next
    /// step after the last completed one on the last enabled filter.
    fn initial_step(&self) -> (usize, BuilderStep) {
        let n = self.filters.len();
        if n == 0 {
            return (0, BuilderStep::Column);
        }
        let mut i = n - 1;
        while i > 0 && !self.filters[i].enabled {
            i -= 1;
        }
        let d = &self.filters[i];
        if d.column.is_none() || !d.enabled {
            (i, BuilderStep::Column)
        } else if !d.operator_confirmed {
            (i, BuilderStep::Operator)
        } else if d.operator.needs_value() {
            (i, BuilderStep::Value)
        } else {
            (i, BuilderStep::Operator)
        }
    }

    fn to_spec(&self, database: &str, table: &str, columns: &[String]) -> Result<QuerySpec, String> {
        let mut filters = Vec::new();
        for (index, draft) in self.filters.iter().enumerate() {
            if !draft.enabled {
                continue;
            }
            if draft.column.is_none() {
                // An untouched blank row means "no filter".
                if draft.value.trim().is_empty() && draft.operator == Operator::Eq {
                    continue;
                }
                return Err(format!("Filtro {}: elige una columna.", index + 1));
            }
            let column = draft.column.clone().unwrap_or_default();
            if !columns.iter().any(|name| name == &column) {
                return Err(format!(
                    "Filtro {}: la columna «{column}» no existe en el resultado.",
                    index + 1
                ));
            }
            if draft.operator.needs_value() && draft.value.trim().is_empty() {
                return Err(format!(
                    "Filtro {}: escribe un valor o usa «es nulo».",
                    index + 1
                ));
            }
            match draft.operator {
                Operator::In | Operator::NotIn => {
                    if split_values(&draft.value).is_empty() {
                        return Err(format!(
                            "Filtro {}: escribe al menos un valor separado por comas.",
                            index + 1
                        ));
                    }
                }
                Operator::Between | Operator::NotBetween => {
                    if split_values(&draft.value).len() != 2 {
                        return Err(format!(
                            "Filtro {}: escribe dos valores separados por coma (mínimo y máximo).",
                            index + 1
                        ));
                    }
                }
                _ => {}
            }
            filters.push(Filter {
                column,
                operator: draft.operator,
                value: draft.value.clone(),
                join: if filters.is_empty() {
                    Join::And
                } else {
                    draft.join
                },
            });
        }
        let order_by = match &self.order_column {
            Some(column) if columns.iter().any(|name| name == column) => {
                Some((column.clone(), self.order_dir))
            }
            Some(column) => {
                return Err(format!(
                    "Orden: la columna «{column}» no existe en el resultado."
                ));
            }
            None => None,
        };
        let limit: u32 = self
            .limit
            .trim()
            .parse()
            .map_err(|_| "El límite debe ser un número entero (1 o más).".to_string())?;
        if limit == 0 {
            return Err("El límite debe ser mayor que 0.".into());
        }
        Ok(QuerySpec {
            database: database.to_string(),
            table: table.to_string(),
            filters,
            order_by,
            limit,
            offset: 0,
        })
    }
}

/// Cached grid layout: column widths/offsets, header galleys and a bounded
/// cache of laid-out cell text (visible cells never re-shape while scrolling).
struct GridCache {
    /// Widths and header galleys are indexed by data column index.
    widths: Vec<f32>,
    header_galleys: Vec<Arc<Galley>>,
    /// Cumulative visual column offsets (len = columns + 1); pinned columns
    /// come first, then the scrollable ones.
    col_offsets: Vec<f32>,
    char_w: f32,
    cells: HashMap<(u32, u32), Arc<Galley>>,
    order: VecDeque<(u32, u32)>,
    /// Column widths chosen by the user (by column name); survive re-queries.
    custom: HashMap<String, f32>,
    /// Active header-edge resize: (data column, press x, starting width).
    resize: Option<(usize, f32, f32)>,
    /// Visual order by column name: pinned columns first, then unpinned.
    visual_names: Vec<String>,
    /// Visual position to data column index and its inverse.
    vis_order: Vec<usize>,
    col_pos: Vec<usize>,
    pinned: HashSet<String>,
    pinned_count: usize,
    /// Active Ctrl+drag column reorder: source visual column and drop slot
    /// within its own group (pinned stays within pinned, unpinned within
    /// unpinned).
    reorder: Option<(usize, usize)>,
    /// Pointer press started on the header (selecting/sorting/resizing); the
    /// body drag handler ignores it so a header click keeps its selection.
    header_press: bool,
    /// Body drag selection is active (auto-scroll while outside the grid).
    dragging_select: bool,
    /// Fractional vertical auto-scroll carried between frames (scrolling is
    /// rounded to whole rows each frame).
    drag_scroll_y: f32,
}

impl GridCache {
    fn new() -> Self {
        Self {
            widths: Vec::new(),
            header_galleys: Vec::new(),
            col_offsets: Vec::new(),
            char_w: 7.0,
            cells: HashMap::new(),
            order: VecDeque::new(),
            custom: HashMap::new(),
            resize: None,
            visual_names: Vec::new(),
            vis_order: Vec::new(),
            col_pos: Vec::new(),
            pinned: HashSet::new(),
            pinned_count: 0,
            reorder: None,
            header_press: false,
            dragging_select: false,
            drag_scroll_y: 0.0,
        }
    }

    fn reset(&mut self) {
        self.widths.clear();
        self.col_offsets.clear();
        self.header_galleys.clear();
        self.cells.clear();
        self.order.clear();
        self.resize = None;
        self.reorder = None;
        self.header_press = false;
        self.dragging_select = false;
        self.drag_scroll_y = 0.0;
    }
}

struct TableTab {
    id: u64,
    conn_id: u64,
    database: String,
    table: String,
    state: TabState,
    pending: bool,
    data: Option<DataSet>,
    grid: GridCache,
    selection: Option<Selection>,
    /// Grid scroll offset in points; drives `ScrollArea::scroll_offset` so wheel
    /// notches apply in the same frame instead of egui's smoothed glide.
    scroll: Vec2,
    builder: BuilderState,
    /// True after a click inside the grid: Enter edits here, the tree does not
    /// steal the key.
    grid_focus: bool,
    edit: Option<CellEdit>,
    /// Multi-cell editing (one independent editor per selected cell).
    multi_edit: Option<MultiEdit>,
    /// PK columns when the table can be edited in place, or the read-only
    /// reason.
    editable: Result<Vec<String>, String>,
    pending_update: bool,
    /// Applied query (filters, order and page size) used for next pages.
    query: QuerySpec,
    /// The server may have more rows beyond the loaded ones.
    has_more: bool,
    /// A next-page request is in flight.
    loading_more: bool,
}

/// In-place cell editor bound to one grid cell.
struct CellEdit {
    row: usize,
    col: usize,
    buffer: String,
    was_null: bool,
    original: String,
    /// Select the whole content on the first focused frame.
    select_all: bool,
}

/// One editor of a multi-cell edit: its own text and caret/selection.
struct CellEditState {
    row: usize,
    col: usize,
    buffer: Vec<char>,
    original: String,
    was_null: bool,
    anchor: usize,
    cursor: usize,
}

/// Multiple simultaneous cell editors (VS Code style multi-cursor: keys apply
/// to every editor, each with its own content and caret).
struct MultiEdit {
    editors: Vec<CellEditState>,
    /// Shared blink clock for every cursor (reset by any edit key).
    last_activity: f64,
}

/// One cell change produced by the editor, dispatched by `tab_body`.
struct CellUpdate {
    row: usize,
    col: usize,
    column: String,
    pk: Vec<(String, Option<String>)>,
    value: Option<String>,
}

/// What a grid pass asks the app to do after painting.
#[derive(Default)]
struct GridOutcome {
    message: Option<String>,
    apply_query: bool,
    cell_update: Option<CellUpdate>,
    batch_update: Option<Vec<CellUpdate>>,
    load_more: bool,
}

pub struct App {
    pub ctx: egui::Context,
    /// Set when F11 is pressed; the runtime shell applies it to the window.
    pub want_fullscreen_toggle: bool,
    /// Window-bar requests consumed by the runtime shell each frame.
    pub want_drag_window: bool,
    pub want_minimize: bool,
    pub want_maximize_toggle: bool,
    pub want_close: bool,
    /// Mirrored from the window so the title bar draws restore vs maximize.
    pub window_maximized: bool,
    connections: Vec<ConnectionConfig>,
    selected: Option<u64>,
    dialog: Option<ConnectionDialog>,
    connect_dialog: Option<ConnectDialog>,
    status: String,

    event_tx: Sender<db::Event>,
    event_rx: Receiver<db::Event>,
    workers: HashMap<u64, Sender<db::Command>>,
    sessions: HashMap<u64, u64>,
    passwords: HashMap<u64, String>,
    conn_state: HashMap<u64, ConnState>,
    expanded_conns: HashSet<u64>,
    trees: HashMap<u64, ConnTree>,

    tabs: Vec<TableTab>,
    active_tab: Option<u64>,
    next_tab_id: u64,
    conn_icons: ConnIcons,
    brand_icon: egui::TextureHandle,
    /// Table-name filter typed in the sidebar's bottom input.
    table_filter: String,
    /// Databases whose table listing the filter already requested (keeps it
    /// from re-sending LoadTables every frame while the listing is in flight).
    filter_requested: HashSet<(u64, String)>,
    /// Keyboard selection inside the filtered tree: (normalized filter text,
    /// conn id, database, table). Stale snapshots simply stop matching.
    /// Query-builder keyboard focus / dropdown state.
    qb: BuilderUi,
    /// Tab (false) / Shift+Tab (true) decoded before egui sees the event.
    qb_tab: Option<bool>,
    /// Keyboard-selected row in the connections tree.
    tree_sel: Option<TreeRow>,
    tree_sel_changed: bool,
    /// Visible tree rows collected during the last sidebar render.
    tree_rows: Vec<TreeRow>,
    /// Manual collapse state while a table filter is active (auto-expanded
    /// otherwise); reset whenever the filter text changes.
    filter_collapse_for: String,
    filter_collapsed_conns: HashSet<u64>,
    filter_collapsed_dbs: HashSet<(u64, String)>,
    perf: PerfLog,
}

impl App {
    pub fn new(ctx: egui::Context, perf: PerfLog) -> Self {
        let (event_tx, event_rx) = channel();
        let (connections, warning) = store::load();
        let mut passwords = secrets::load();
        passwords.retain(|id, _| connections.iter().any(|c| c.id == *id));
        let conn_icons = ConnIcons::load(&ctx);
        let brand_icon = brand::texture(&ctx);
        Self {
            ctx,
            want_fullscreen_toggle: false,
            want_drag_window: false,
            want_minimize: false,
            want_maximize_toggle: false,
            want_close: false,
            window_maximized: false,
            connections,
            selected: None,
            dialog: None,
            connect_dialog: None,
            status: warning.unwrap_or_else(|| "Listo".to_string()),
            event_tx,
            event_rx,
            workers: HashMap::new(),
            sessions: HashMap::new(),
            passwords,
            conn_state: HashMap::new(),
            expanded_conns: HashSet::new(),
            trees: HashMap::new(),
            tabs: Vec::new(),
            active_tab: None,
            next_tab_id: 1,
            conn_icons,
            brand_icon,
            table_filter: String::new(),
            filter_requested: HashSet::new(),
            qb: BuilderUi::new(),
            qb_tab: None,
            tree_sel: None,
            tree_sel_changed: false,
            tree_rows: Vec::new(),
            filter_collapse_for: String::new(),
            filter_collapsed_conns: HashSet::new(),
            filter_collapsed_dbs: HashSet::new(),
            perf,
        }
    }

    fn open_new_dialog(&mut self) {
        let next_id = self.connections.iter().map(|c| c.id).max().unwrap_or(0) + 1;
        self.dialog = Some(ConnectionDialog::new(next_id));
    }

    fn connection_name(&self, id: u64) -> String {
        self.connections
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.clone())
            .unwrap_or_default()
    }

    // ----- events from driver threads -------------------------------------

    fn poll_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            // Events from a worker we already dropped are stale.
            if self.sessions.get(&event.conn_id) != Some(&event.session) {
                continue;
            }
            self.handle_event(event);
        }
    }

    fn handle_event(&mut self, event: db::Event) {
        let id = event.conn_id;
        match event.kind {
            db::EventKind::Connected { databases } => {
                let name = self.connection_name(id);
                let count = databases.len();
                self.filter_requested.retain(|(c, _)| *c != id);
                self.conn_state.insert(id, ConnState::Connected);
                self.expanded_conns.insert(id);
                self.trees.insert(
                    id,
                    ConnTree {
                        databases,
                        expanded_dbs: HashSet::new(),
                        tables: HashMap::new(),
                    },
                );
                self.status = match secrets::store(&self.passwords) {
                    Ok(()) => format!("Conectado a «{name}» · {count} bases de datos"),
                    Err(e) => {
                        format!("Conectado a «{name}» · no se pudo guardar la contraseña: {e}")
                    }
                };
            }
            db::EventKind::ConnectFailed {
                message,
                auth_failed,
            } => {
                // Wrong user/password: forget it (memory + disk) so the next
                // attempt asks again. Timeouts and other errors keep it.
                if auth_failed {
                    self.passwords.remove(&id);
                    let _ = secrets::store(&self.passwords);
                }
                self.conn_state.insert(id, ConnState::Failed(message.clone()));
                self.expanded_conns.insert(id);
                self.status = format!("No se pudo conectar: {message}");
            }
            db::EventKind::Tables { database, tables } => {
                let count = tables.len();
                if let Some(tree) = self.trees.get_mut(&id) {
                    tree.tables.insert(database.clone(), Ok(tables));
                }
                self.status = format!("«{database}» · {count} tablas");
            }
            db::EventKind::TablesFailed { database, message } => {
                if let Some(tree) = self.trees.get_mut(&id) {
                    tree.tables
                        .insert(database.clone(), Err(message.clone()));
                }
                self.status = format!("No se pudieron listar las tablas de «{database}»: {message}");
            }
            db::EventKind::TableData {
                tab_id,
                append,
                result,
            } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    if append {
                        if !tab.loading_more {
                            // Stale page answered after a new query was applied.
                        } else {
                        tab.loading_more = false;
                        match result {
                            Ok(table) => {
                                let appended = tab
                                    .data
                                    .as_mut()
                                    .is_some_and(|data| data.append(table.data));
                                if appended {
                                    tab.has_more = table.has_more;
                                    let rows = tab.data.as_ref().map(|d| d.row_count()).unwrap_or(0);
                                    self.status = loaded_status(&tab.table, rows, tab.has_more);
                                } else {
                                    tab.has_more = false;
                                    self.status = "No se pudieron anexar las filas cargadas.".into();
                                }
                            }
                            Err(message) => {
                                tab.has_more = false;
                                self.status =
                                    format!("No se pudieron cargar más filas: {message}");
                            }
                        }
                        }
                    } else {
                        tab.pending = false;
                        tab.loading_more = false;
                        match result {
                            Ok(table) => {
                                let rows = table.data.row_count();
                                tab.data = Some(table.data);
                                tab.editable = table.editable;
                                tab.has_more = table.has_more;
                                tab.grid.reset();
                                tab.selection = None;
                                tab.scroll = Vec2::ZERO;
                                tab.edit = None;
                                tab.multi_edit = None;
                                tab.pending_update = false;
                                tab.grid_focus = false;
                                tab.state = TabState::Ready;
                                self.status = loaded_status(&tab.table, rows, tab.has_more);
                            }
                            Err(message) => {
                                if tab.data.is_some() {
                                    tab.builder.error = Some(message.clone());
                                    self.status = format!("Error en la consulta: {message}");
                                } else {
                                    self.status = format!("Error al abrir «{}»: {message}", tab.table);
                                    tab.state = TabState::Error(message);
                                }
                            }
                        }
                    }
                }
            }
            db::EventKind::CellsUpdated { tab_id, results } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.pending_update = false;
                    let mut ok = 0usize;
                    let mut failed: Vec<String> = Vec::new();
                    for (row, col, value, result) in results {
                        match result {
                            Ok(()) => {
                                if let Some(data) = tab.data.as_mut() {
                                    data.set_cell(row, col, value.as_deref());
                                }
                                tab.grid.cells.remove(&(row as u32, col as u32));
                                ok += 1;
                            }
                            Err(message) => {
                                let name = tab
                                    .data
                                    .as_ref()
                                    .and_then(|d| d.columns().get(col))
                                    .map(|c| c.name().to_string())
                                    .unwrap_or_default();
                                failed.push(format!("fila {} · «{name}»: {message}", row + 1));
                            }
                        }
                    }
                    self.status = if failed.is_empty() {
                        format!("{ok} celdas actualizadas.")
                    } else {
                        let shown = failed.iter().take(3).cloned().collect::<Vec<_>>().join("; ");
                        let extra = if failed.len() > 3 { "…" } else { "" };
                        format!(
                            "{ok} celdas actualizadas · {} fallidas: {shown}{extra}",
                            failed.len()
                        )
                    };
                }
            }
            db::EventKind::CellUpdated {
                tab_id,
                row,
                col,
                value,
                result,
            } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.pending_update = false;
                    match result {
                        Ok(()) => {
                            if let Some(data) = tab.data.as_mut() {
                                data.set_cell(row, col, value.as_deref());
                            }
                            tab.grid.cells.remove(&(row as u32, col as u32));
                            self.status = "Celda actualizada.".to_string();
                        }
                        Err(message) => {
                            self.status = format!("No se pudo actualizar la celda: {message}");
                        }
                    }
                }
            }
        }
    }

    // ----- connection lifecycle -------------------------------------------

    fn request_connect(&mut self, id: u64) {
        let Some(config) = self.connections.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        if config.kind != DriverKind::MySql {
            self.status = format!(
                "El driver {} todavía no está implementado.",
                config.kind.name()
            );
            return;
        }
        if matches!(
            self.conn_state.get(&id),
            Some(ConnState::Connecting) | Some(ConnState::Connected)
        ) {
            return;
        }
        if !self.workers.contains_key(&id) {
            match db::spawn(id, config.kind, self.event_tx.clone(), self.ctx.clone()) {
                Ok(tx) => {
                    self.workers.insert(id, tx);
                }
                Err(message) => {
                    self.status = message;
                    return;
                }
            }
        }
        match self.passwords.get(&id).cloned() {
            Some(password) => self.start_connect(&config, password),
            None => self.connect_dialog = Some(ConnectDialog::new(&config, None)),
        }
    }

    fn start_connect(&mut self, config: &ConnectionConfig, password: String) {
        let id = config.id;
        let session = {
            let entry = self.sessions.entry(id).or_insert(0);
            *entry += 1;
            *entry
        };
        self.passwords.insert(id, password.clone());
        self.conn_state.insert(id, ConnState::Connecting);
        self.status = format!("Conectando a «{}»…", config.name);
        if let Some(tx) = self.workers.get(&id) {
            let _ = tx.send(db::Command::Connect {
                session,
                config: config.clone(),
                password,
            });
        }
    }

    fn disconnect(&mut self, id: u64) {
        let name = self.connection_name(id);
        self.workers.remove(&id);
        self.sessions.remove(&id);
        self.conn_state.remove(&id);
        self.trees.remove(&id);
        self.expanded_conns.remove(&id);
        self.filter_requested.retain(|(c, _)| *c != id);
        let closed_active = self
            .active_tab
            .map(|tab_id| {
                self.tabs
                    .iter()
                    .any(|t| t.id == tab_id && t.conn_id == id)
            })
            .unwrap_or(false);
        self.tabs.retain(|t| t.conn_id != id);
        if closed_active {
            self.active_tab = self.tabs.last().map(|t| t.id);
        }
        if !name.is_empty() {
            self.status = format!("Desconectado de «{name}».");
        }
    }

    fn delete_connection(&mut self, id: u64) {
        let Some(position) = self.connections.iter().position(|c| c.id == id) else {
            return;
        };
        let backup = self.connections.clone();
        self.disconnect(id);
        let removed = self.connections.remove(position);
        if self.selected == Some(id) {
            self.selected = None;
        }
        match store::save(&self.connections) {
            Ok(()) => {
                self.passwords.remove(&id);
                let _ = secrets::store(&self.passwords);
                self.status = format!("Conexión «{}» eliminada.", removed.name);
            }
            Err(e) => {
                self.connections = backup;
                self.status = format!("No se pudo guardar: {e}");
            }
        }
    }

    // ----- tree expansion / table opening ---------------------------------

    fn toggle_db(&mut self, id: u64, database: String) {
        let Some(tree) = self.trees.get_mut(&id) else {
            return;
        };
        let opening = if tree.expanded_dbs.contains(&database) {
            tree.expanded_dbs.remove(&database);
            false
        } else {
            tree.expanded_dbs.insert(database.clone());
            true
        };
        if opening && !tree.tables.contains_key(&database) {
            let session = self.sessions.get(&id).copied().unwrap_or(0);
            if let Some(tx) = self.workers.get(&id) {
                let _ = tx.send(db::Command::LoadTables {
                    session,
                    database,
                });
            }
        }
    }

    fn open_table(&mut self, conn_id: u64, database: String, table: String) {
        if let Some(pos) = self
            .tabs
            .iter()
            .position(|t| t.conn_id == conn_id && t.database == database && t.table == table)
        {
            let id = self.tabs[pos].id;
            self.active_tab = Some(id);
            self.focus_builder(pos);
            return;
        }
        if !self.workers.contains_key(&conn_id) {
            self.status = "La conexión no está activa.".into();
            return;
        }
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let spec = QuerySpec {
            database: database.clone(),
            table: table.clone(),
            filters: Vec::new(),
            order_by: None,
            limit: PREVIEW_LIMIT,
            offset: 0,
        };
        self.tabs.push(TableTab {
            id: tab_id,
            conn_id,
            database,
            table: table.clone(),
            state: TabState::Loading,
            pending: true,
            data: None,
            grid: GridCache::new(),
            selection: None,
            scroll: Vec2::ZERO,
            grid_focus: false,
            edit: None,
            multi_edit: None,
            editable: Err("Cargando…".into()),
            pending_update: false,
            query: spec.clone(),
            has_more: false,
            loading_more: false,
            builder: BuilderState::new(),
        });
        self.active_tab = Some(tab_id);
        self.status = format!("Cargando «{table}»…");
        let session = self.sessions.get(&conn_id).copied().unwrap_or(0);
        if let Some(tx) = self.workers.get(&conn_id) {
            let _ = tx.send(db::Command::LoadTable {
                session,
                tab_id,
                spec,
                append: false,
            });
        }
        if let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) {
            self.focus_builder(pos);
        }
    }

    /// Give the query builder keyboard focus with the cursor on the next
    /// step after the last completed field of the last filter.
    fn focus_builder(&mut self, tab_pos: usize) {
        self.qb.cursor = self.tabs[tab_pos].builder.initial_step();
        self.qb.focus = true;
        qb_open_cursor_popup(&self.tabs[tab_pos], &mut self.qb);
        let ctx = self.ctx.clone();
        ctx.memory_mut(|m| {
            if let Some(f) = m.focused() {
                m.surrender_focus(f);
            }
        });
    }

    fn apply_query(&mut self, tab_id: u64) {
        let Some(position) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let (conn_id, spec_result) = {
            let tab = &self.tabs[position];
            let columns: Vec<String> = tab
                .data
                .as_ref()
                .map(|data| data.columns().iter().map(|c| c.name().to_string()).collect())
                .unwrap_or_default();
            (
                tab.conn_id,
                tab.builder.to_spec(&tab.database, &tab.table, &columns),
            )
        };
        match spec_result {
            Ok(spec) => {
                let session = self.sessions.get(&conn_id).copied().unwrap_or(0);
                let Some(tx) = self.workers.get(&conn_id) else {
                    self.status = "La conexión no está activa.".into();
                    return;
                };
                let tab = &mut self.tabs[position];
                tab.builder.error = None;
                tab.pending = true;
                tab.has_more = false;
                tab.loading_more = false;
                tab.query = spec.clone();
                self.status = format!("Ejecutando consulta sobre «{}»…", tab.table);
                let _ = tx.send(db::Command::LoadTable {
                    session,
                    tab_id,
                    spec,
                    append: false,
                });
            }
            Err(message) => {
                self.tabs[position].builder.error = Some(message);
            }
        }
    }

    fn close_tab(&mut self, tab_id: u64) {
        let Some(position) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        self.tabs.remove(position);
        if self.active_tab == Some(tab_id) {
            self.active_tab = self
                .tabs
                .get(position)
                .or_else(|| self.tabs.last())
                .map(|t| t.id);
        }
    }

    // ----- panels ----------------------------------------------------------

    /// Custom 30 px title bar (VS Code style): brand, drag zone and the
    /// minimize / maximize / close buttons, since the native caption is
    /// hidden by the runtime's window proc.
    fn title_bar(&mut self, ui: &mut Ui) {
        let p = palette();
        egui::Panel::top("titlebar")
            .resizable(false)
            .exact_size(30.0)
            .frame(egui::Frame::NONE.fill(p.chrome))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                ui.horizontal(|ui| {
                    let btns_w = 44.0 * 3.0;
                    let left_w = (ui.available_width() - btns_w).max(0.0);
                    let (bar, resp) =
                        ui.allocate_exact_size(Vec2::new(left_w, 30.0), Sense::click_and_drag());
                    let painter = ui.painter();
                    let mark = Rect::from_min_size(
                        Pos2::new(bar.left() + 8.0, bar.center().y - 9.0),
                        Vec2::splat(18.0),
                    );
                    painter.image(
                        self.brand_icon.id(),
                        mark,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    painter.text(
                        Pos2::new(mark.right() + 7.0, bar.center().y),
                        Align2::LEFT_CENTER,
                        brand::NAME,
                        bold_font(11.5),
                        p.text,
                    );
                    if resp.drag_started() {
                        self.want_drag_window = true;
                    }
                    if resp.double_clicked() {
                        self.want_maximize_toggle = true;
                    }
                    let restore = self.window_maximized;
                    if win_btn(ui, WinBtn::Minimize) {
                        self.want_minimize = true;
                    }
                    if win_btn(ui, WinBtn::Maximize { restore }) {
                        self.want_maximize_toggle = true;
                    }
                    if win_btn(ui, WinBtn::Close) {
                        self.want_close = true;
                    }
                });
            });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let p = palette();
        egui::Panel::bottom("status")
            .resizable(false)
            .exact_size(24.0)
            .frame(
                egui::Frame::NONE
                    .fill(p.chrome)
                    .inner_margin(egui::Margin::symmetric(10, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(RichText::new(&self.status).size(11.0).color(p.muted));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(concat!("Crane ", env!("CARGO_PKG_VERSION")))
                                .size(11.0)
                                .color(p.muted),
                        );
                        ui.label(
                            RichText::new(format!("{:.1} ms", self.perf.last_cpu_ms()))
                                .size(11.0)
                                .color(p.muted),
                        );
                    });
                });
            });
    }

    /// Arrow-key selection over the visible connections tree (connections,
    /// databases, tables): Up/Down move with highlight + scroll, Enter acts
    /// like clicking the row (toggle connection/db, open table).
    fn capture_tree_keys(&mut self, ui: &mut Ui) {
        if self.dialog.is_some() || self.connect_dialog.is_some() || self.qb.focus {
            return;
        }
        if self.cell_editing() {
            return;
        }
        if self.grid_focused() {
            return;
        }
        self.sync_filter_collapse();
        let ctx = ui.ctx().clone();
        if ctx.egui_wants_keyboard_input() || ctx.memory(|m| m.focused()) == Some(conn_filter_id()) {
            return;
        }
        let down = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
        let up = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
        if down || up {
            let rows = self.tree_rows.clone();
            if rows.is_empty() {
                self.tree_sel = None;
                return;
            }
            let cur = self
                .tree_sel
                .as_ref()
                .and_then(|s| rows.iter().position(|r| r == s));
            let idx = match cur {
                Some(i) => {
                    if down {
                        (i + 1).min(rows.len() - 1)
                    } else {
                        i.saturating_sub(1)
                    }
                }
                None => {
                    if down {
                        0
                    } else {
                        rows.len() - 1
                    }
                }
            };
            let row = rows[idx].clone();
            if self.tree_sel.as_ref() != Some(&row) {
                self.tree_sel = Some(row);
                self.tree_sel_changed = true;
            }
            return;
        }
        if self.tree_sel.is_some()
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
        {
            match self.tree_sel.clone().unwrap() {
                TreeRow::Conn(id) => {
                    if matches!(self.conn_state.get(&id), Some(ConnState::Connected)) {
                        self.toggle_conn_expanded(id);
                    } else {
                        self.request_connect(id);
                    }
                }
                TreeRow::Db(id, database) => self.toggle_db_expanded(id, database),
                TreeRow::Table(id, database, table) => self.open_table(id, database, table),
            }
            return;
        }
        let left = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft));
        let right = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight));
        if (left || right)
            && let Some(sel) = self.tree_sel.clone()
        {
            let needle = self.table_filter.trim().to_lowercase();
            let filtering = !needle.is_empty();
            if left {
                match sel {
                    TreeRow::Table(id, database, _) => {
                        self.tree_sel = Some(TreeRow::Db(id, database));
                        self.tree_sel_changed = true;
                    }
                    TreeRow::Db(id, database) => {
                        let expanded = if filtering {
                            !self
                                .filter_collapsed_dbs
                                .contains(&(id, database.clone()))
                        } else {
                            self.trees
                                .get(&id)
                                .is_some_and(|t| t.expanded_dbs.contains(&database))
                        };
                        if expanded {
                            if filtering {
                                if self.filter_db_has_matches(id, &database, &needle) {
                                    self.filter_collapsed_dbs.insert((id, database));
                                }
                            } else if let Some(tree) = self.trees.get_mut(&id) {
                                tree.expanded_dbs.remove(&database);
                            }
                        } else {
                            self.tree_sel = Some(TreeRow::Conn(id));
                            self.tree_sel_changed = true;
                        }
                    }
                    TreeRow::Conn(id) => {
                        if filtering
                            && matches!(self.conn_state.get(&id), Some(ConnState::Connected))
                        {
                            let collapsed = self.filter_collapsed_conns.contains(&id);
                            if !collapsed && self.filter_conn_has_matches(id, &needle) {
                                self.filter_collapsed_conns.insert(id);
                            }
                        } else {
                            self.expanded_conns.remove(&id);
                        }
                    }
                }
            } else {
                match sel {
                    TreeRow::Conn(id) => {
                        if matches!(self.conn_state.get(&id), Some(ConnState::Connected)) {
                            if filtering {
                                if self.filter_conn_has_matches(id, &needle) {
                                    self.filter_collapsed_conns.remove(&id);
                                }
                            } else {
                                let has_children = self
                                    .trees
                                    .get(&id)
                                    .is_some_and(|t| !t.databases.is_empty());
                                if has_children && !self.expanded_conns.contains(&id) {
                                    self.expanded_conns.insert(id);
                                }
                            }
                        } else if !matches!(
                            self.conn_state.get(&id),
                            Some(ConnState::Connecting)
                        ) {
                            // Right also connects an idle/failed connection.
                            self.request_connect(id);
                        }
                    }
                    TreeRow::Db(id, database) => {
                        if filtering {
                            if self.filter_db_has_matches(id, &database, &needle) {
                                self.filter_collapsed_dbs.remove(&(id, database));
                            }
                        } else {
                            // Right opens the database (and requests its tables).
                            let expanded = self
                                .trees
                                .get(&id)
                                .is_some_and(|t| t.expanded_dbs.contains(&database));
                            if !expanded {
                                self.toggle_db(id, database);
                            }
                        }
                    }
                    TreeRow::Table(..) => {}
                }
            }
        }
    }

    /// Strip Tab / Shift+Tab from the raw input before egui runs: while the
    /// builder owns the keyboard they mean step navigation, and egui's focus
    /// system reads raw events before our UI could consume them.
    pub fn preprocess_input(&mut self, raw: &mut egui::RawInput) {
        if !self.qb.focus {
            return;
        }
        raw.events.retain(|e| {
            if let egui::Event::Key {
                key: egui::Key::Tab,
                pressed: true,
                modifiers,
                ..
            } = e
            {
                if !modifiers.ctrl && !modifiers.alt && !modifiers.command {
                    self.qb_tab = Some(modifiers.shift);
                    return false;
                }
            }
            true
        });
    }

    /// Keyboard driver for the query builder: type-to-search dropdowns on
    /// Column/Operator (Up/Down move the highlight, Enter picks and advances),
    /// free text on Value (Enter adds a new filter row when non-empty) and
    /// Ctrl+Enter to run the query. Esc closes the dropdown, then unfocuses.
    fn capture_builder_keys(&mut self, ui: &mut Ui) {
        if self.dialog.is_some() || self.connect_dialog.is_some() || self.cell_editing() {
            return;
        }
        let ctx = ui.ctx().clone();
        // Click outside the builder bar (or its open dropdown) releases focus.
        if self.qb.focus {
            let pressed = ui.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten());
            if let Some(pos) = pressed {
                let in_popup = self.qb.popup.is_some() && self.qb.popup_rect.contains(pos);
                if !self.qb.bar_rect.contains(pos) && !in_popup {
                    self.qb.focus = false;
                    self.qb.popup = None;
                }
            }
        }
        if !self.qb.focus {
            return;
        }
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if self.qb.popup.is_some() {
                self.qb.popup = None;
            } else {
                self.qb.focus = false;
            }
            return;
        }
        let Some(pos) = self
            .active_tab
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
        else {
            self.qb.focus = false;
            return;
        };
        let ready = matches!(self.tabs[pos].state, TabState::Ready)
            && self.tabs[pos].data.is_some()
            && !self.tabs[pos].pending;
        if !ready {
            return;
        }
        if ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)
        }) {
            self.qb.apply = true;
            return;
        }
        let len = self.tabs[pos].builder.filters.len();
        if len == 0 {
            return;
        }
        let (mut row, mut step) = self.qb.cursor;
        if row >= len {
            row = len - 1;
            step = BuilderStep::Column;
            self.qb.cursor = (row, step);
        }
        // Another text input (limit, sidebar filter...) owns the keyboard.
        if ctx.egui_wants_keyboard_input() {
            let value_focused = step == BuilderStep::Value
                && ctx.memory(|m| m.focused()) == Some(qb_value_id(row));
            if !value_focused {
                return;
            }
        }
        if self.qb.popup.as_ref().is_some_and(|p| p.row != row || p.step != step) {
            self.qb.popup = None;
        }
        // Suprimir deletes the filter row under the cursor (same as its ×
        // button) on any step while another row exists; Value text editing
        // uses Backspace.
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Delete)) {
            if self.tabs[pos].builder.filters.len() > 1 {
                self.tabs[pos].builder.filters.remove(row);
                let b = &self.tabs[pos].builder;
                let mut cur = (row, step);
                if cur.0 >= b.filters.len() {
                    cur = b.initial_step();
                }
                if cur.1 == BuilderStep::Value {
                    if let Some(d) = b.filters.get(cur.0) {
                        if !d.enabled || !d.operator.needs_value() {
                            cur.1 = BuilderStep::Operator;
                        }
                    }
                }
                self.qb.cursor = cur;
                self.qb.popup = None;
                qb_open_cursor_popup(&self.tabs[pos], &mut self.qb);
            }
            return;
        }
        // Tab / Shift+Tab: step navigation only, never adds filters. Tab with
        // a menu open first commits the highlighted option (like Enter).
        let tab = self.qb_tab.take().or_else(|| {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)) {
                Some(false)
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)) {
                Some(true)
            } else {
                None
            }
        });
        if let Some(shift) = tab {
            if !shift {
                if step != BuilderStep::Value {
                    if let Some(popup) = self.qb.popup.clone() {
                        let columns: Vec<String> = self.tabs[pos]
                            .data
                            .as_ref()
                            .map(|d| {
                                d.columns().iter().map(|c| c.name().to_string()).collect()
                            })
                            .unwrap_or_default();
                        let all = qb_choices(step, &columns);
                        let vis = qb_visible_choices(&all, &popup.search);
                        if let Some((_, choice)) = vis
                            .get(popup.highlight.min(vis.len().saturating_sub(1)))
                            .map(|c| (*c).clone())
                        {
                            qb_apply_choice_in_place(
                                &mut self.tabs[pos].builder,
                                row,
                                step,
                                choice,
                            );
                        }
                    }
                }
                let next = qb_move_step(&self.tabs[pos].builder, (row, step), true);
                self.qb.cursor = next;
                qb_open_cursor_popup(&self.tabs[pos], &mut self.qb);
            } else {
                let prev = qb_move_step(&self.tabs[pos].builder, (row, step), false);
                self.qb.cursor = prev;
                qb_open_cursor_popup(&self.tabs[pos], &mut self.qb);
            }
            return;
        }
        match step {
            BuilderStep::Column | BuilderStep::Operator => {
                if ui.input(|i| i.modifiers.ctrl || i.modifiers.command || i.modifiers.alt) {
                    return;
                }
                let columns: Vec<String> = self.tabs[pos]
                    .data
                    .as_ref()
                    .map(|d| d.columns().iter().map(|c| c.name().to_string()).collect())
                    .unwrap_or_default();
                let all = qb_choices(step, &columns);
                let mut typed = String::new();
                ui.input_mut(|i| {
                    i.events.retain(|e| {
                        if let egui::Event::Text(t) = e {
                            if !t.chars().any(|c| c.is_control()) {
                                typed.push_str(t);
                                return false;
                            }
                        }
                        true
                    });
                });
                let backspace =
                    ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Backspace));
                let down =
                    ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
                let up = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
                let enter =
                    ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                if !typed.is_empty() || backspace {
                    if self.qb.popup.is_none() {
                        qb_open_popup(&self.tabs[pos].builder, &mut self.qb, row, step, &columns);
                    }
                    if let Some(popup) = self.qb.popup.as_mut() {
                        if backspace {
                            popup.search.pop();
                        }
                        if !typed.is_empty() {
                            popup.search.push_str(&typed);
                        }
                        let vis = qb_visible_choices(&all, &popup.search).len();
                        popup.highlight = if vis == 0 {
                            0
                        } else {
                            popup.highlight.min(vis - 1)
                        };
                        // New search text always highlights the closest option.
                        if !typed.is_empty() {
                            popup.highlight = 0;
                        }
                        popup.scroll_to = true;
                    }
                    return;
                }
                if down || up {
                    if self.qb.popup.is_none() {
                        qb_open_popup(&self.tabs[pos].builder, &mut self.qb, row, step, &columns);
                    }
                    if let Some(popup) = self.qb.popup.as_mut() {
                        let vis = qb_visible_choices(&all, &popup.search).len();
                        if vis > 0 {
                            if down {
                                popup.highlight = (popup.highlight + 1).min(vis - 1);
                            } else {
                                popup.highlight = popup.highlight.saturating_sub(1);
                            }
                            popup.scroll_to = true;
                        }
                    }
                    return;
                }
                if enter {
                    if let Some(popup) = self.qb.popup.clone() {
                        let vis = qb_visible_choices(&all, &popup.search);
                        if let Some((_, choice)) = vis
                            .get(popup.highlight.min(vis.len().saturating_sub(1)))
                            .map(|c| (*c).clone())
                        {
                            qb_apply_choice(&mut self.tabs[pos], &mut self.qb, row, step, choice);
                        }
                    } else if step == BuilderStep::Column
                        && self.tabs[pos].builder.filters[row].column.is_none()
                    {
                        qb_open_popup(&self.tabs[pos].builder, &mut self.qb, row, step, &columns);
                    } else {
                        let cur =
                            draft_field_label(&self.tabs[pos].builder.filters[row], step);
                        let choice = all
                            .into_iter()
                            .find(|(l, _)| *l == cur)
                            .map(|(_, c)| c);
                        if let Some(c) = choice {
                            qb_apply_choice(&mut self.tabs[pos], &mut self.qb, row, step, c);
                        }
                    }
                }
            }
            BuilderStep::Value => {
                let enter =
                    ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                if enter {
                    let ok = self.tabs[pos].builder.filters.get(row).is_some_and(|d| {
                        d.enabled
                            && d.column.is_some()
                            && !d.value.trim().is_empty()
                    });
                    if ok {
                        qb_add_filter(&mut self.tabs[pos].builder, &mut self.qb);
                        qb_open_cursor_popup(&self.tabs[pos], &mut self.qb);
                    }
                }
            }
        }
    }

    /// Drop manual collapses from a previous filter text (new search
    /// auto-expands matching parents again).
    fn sync_filter_collapse(&mut self) {
        let needle = self.table_filter.trim().to_lowercase();
        if self.filter_collapse_for != needle {
            self.filter_collapse_for = needle;
            self.filter_collapsed_conns.clear();
            self.filter_collapsed_dbs.clear();
        }
    }

    fn filter_conn_has_matches(&self, conn_id: u64, needle: &str) -> bool {
        self.filtered_tables(needle)
            .iter()
            .any(|(c, _, _)| *c == conn_id)
    }

    fn filter_db_has_matches(&self, conn_id: u64, database: &str, needle: &str) -> bool {
        self.filtered_tables(needle)
            .iter()
            .any(|(c, d, _)| *c == conn_id && d == database)
    }

    /// Enter/click toggle on a connection row: honors the filtered view.
    fn toggle_conn_expanded(&mut self, id: u64) {
        let needle = self.table_filter.trim().to_lowercase();
        let connected = matches!(self.conn_state.get(&id), Some(ConnState::Connected));
        if !needle.is_empty() && connected {
            if !self.filter_conn_has_matches(id, &needle) {
                return;
            }
            if !self.filter_collapsed_conns.remove(&id) {
                self.filter_collapsed_conns.insert(id);
            }
        } else if !self.expanded_conns.remove(&id) {
            self.expanded_conns.insert(id);
        }
    }

    /// Enter/click toggle on a database row: honors the filtered view.
    fn toggle_db_expanded(&mut self, id: u64, database: String) {
        let needle = self.table_filter.trim().to_lowercase();
        if !needle.is_empty() {
            if !self.filter_db_has_matches(id, &database, &needle) {
                return;
            }
            let key = (id, database);
            if !self.filter_collapsed_dbs.remove(&key) {
                self.filter_collapsed_dbs.insert(key);
            }
        } else {
            self.toggle_db(id, database);
        }
    }

    fn cell_editing(&self) -> bool {
        self.active_tab
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.edit.is_some() || t.multi_edit.is_some())
    }

    fn grid_focused(&self) -> bool {
        self.active_tab
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.grid_focus)
    }

    fn clear_grid_focus(&mut self) {
        if let Some(active) = self.active_tab
            && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == active)
        {
            tab.grid_focus = false;
        }
    }

    /// Selected tree table when it belongs to the current filter's results.
    fn filter_selected_table(&self, needle: &str) -> Option<(u64, String, String)> {
        let TreeRow::Table(c, d, n) = self.tree_sel.as_ref()? else {
            return None;
        };
        self.filtered_tables(needle)
            .into_iter()
            .find(|x| x.0 == *c && x.1 == *d && x.2 == *n)
    }

    /// Type-to-filter: while no text input is focused (and no dialog is open),
    /// printable keystrokes go straight into the sidebar filter input.
    fn capture_type_to_filter(&mut self, ui: &mut Ui) {
        if self.dialog.is_some() || self.connect_dialog.is_some() || self.qb.focus {
            return;
        }
        if self.cell_editing() {
            return;
        }
        let fid = conn_filter_id();
        let ctx = ui.ctx().clone();
        if ctx.memory(|m| m.focused()) == Some(fid) {
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.table_filter.clear();
                self.filter_requested.clear();
                ctx.memory_mut(|m| m.surrender_focus(fid));
                return;
            }
            let typed = self.table_filter.trim().to_string();
            let needle = typed.to_lowercase();
            // Once arrows picked a table, the input is out of "typing" mode:
            // Enter opens that table instead of completing the text.
            let sel = if needle.is_empty() {
                None
            } else {
                self.filter_selected_table(&needle)
            };
            let suggestion = if sel.is_some() {
                None
            } else {
                self.filter_suggestion(&typed)
            };
            let needs = suggestion.as_ref().is_some_and(|full| {
                !typed.is_empty() && full.to_lowercase() != typed.to_lowercase()
            });
            // Tab never leaves the filter input: it completes when there is
            // something to complete and is swallowed otherwise (so focus can
            // never land on the clear button and get wiped by Enter).
            let tab = ui.input_mut(|i| {
                let plain = i.consume_key(egui::Modifiers::NONE, egui::Key::Tab);
                let back = i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab);
                plain || back
            });
            let enter = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            if enter && !tab {
                if let Some((c, d, n)) = sel {
                    self.open_table(c, d, n);
                } else {
                    // Enter ends the search: select the exact / nearest table,
                    // same first pick the arrows make.
                    let list = self.filtered_tables(&needle);
                    if !list.is_empty() {
                        let idx = match list
                            .iter()
                            .position(|(_, _, n)| n.to_lowercase() == needle)
                        {
                            Some(i) => i,
                            None => match self.filter_suggestion(&needle) {
                                Some(best) => list
                                    .iter()
                                    .position(|(_, _, n)| *n == best)
                                    .unwrap_or(0),
                                None => 0,
                            },
                        };
                        let (cid, db, name) = &list[idx];
                        self.tree_sel =
                            Some(TreeRow::Table(*cid, db.clone(), name.clone()));
                        self.tree_sel_changed = true;
                    }
                }
                ctx.memory_mut(|m| m.surrender_focus(fid));
            } else if needs && tab {
                let full = suggestion.unwrap();
                let n = full.chars().count();
                self.table_filter = full;
                if let Some(mut st) = egui::text_edit::TextEditState::load(&ctx, fid) {
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
                        egui::text::CCursor::new(n),
                    )));
                    st.store(&ctx, fid);
                }
            }
            // Up/Down walk the filtered tables; Left/Right stay in the text.
            let down = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
            let up = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
            if down || up {
                let needle = self.table_filter.trim().to_lowercase();
                let list = self.filtered_tables(&needle);
                if !list.is_empty() {
                    let cur = self.filter_selected_table(&needle).and_then(|(c, d, n)| {
                        list.iter()
                            .position(|x| x.0 == c && x.1 == d && x.2 == n)
                    });
                    let idx = match cur {
                        Some(i) => {
                            if down {
                                (i + 1).min(list.len() - 1)
                            } else {
                                i.saturating_sub(1)
                            }
                        }
                        None => match list
                            .iter()
                            .position(|(_, _, n)| n.to_lowercase() == needle)
                        {
                            Some(i) => i,
                            None => match self.filter_suggestion(&needle) {
                                Some(best) => list
                                    .iter()
                                    .position(|(_, _, n)| *n == best)
                                    .unwrap_or(0),
                                None => {
                                    if down {
                                        0
                                    } else {
                                        list.len() - 1
                                    }
                                }
                            },
                        },
                    };
                    let (cid, db, name) = &list[idx];
                    self.tree_sel = Some(TreeRow::Table(*cid, db.clone(), name.clone()));
                    self.tree_sel_changed = true;
                }
                // Arrows hand keyboard focus to the selected tree item.
                ctx.memory_mut(|m| m.surrender_focus(fid));
            }
            return;
        }
        if !self.table_filter.is_empty()
            && !ctx.egui_wants_keyboard_input()
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.table_filter.clear();
            self.filter_requested.clear();
            return;
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if ui.input(|i| i.modifiers.ctrl || i.modifiers.alt || i.modifiers.command) {
            return;
        }
        let mut typed = String::new();
        ui.input_mut(|i| {
            i.events.retain(|e| {
                if let egui::Event::Text(t) = e {
                    if !t.chars().any(|c| c.is_control()) {
                        typed.push_str(t);
                        return false;
                    }
                }
                true
            });
        });
        if !typed.is_empty() {
            self.table_filter.push_str(&typed);
            self.tree_sel = None;
            self.clear_grid_focus();
            ctx.memory_mut(|m| m.request_focus(fid));
            // Focus gained by typing starts with the caret at the end; without
            // this the TextEdit state's default cursor sits at 0 and the next
            // characters get inserted before the first one.
            let mut st =
                egui::text_edit::TextEditState::load(&ctx, fid).unwrap_or_default();
            let n = self.table_filter.chars().count();
            st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(n),
            )));
            st.store(&ctx, fid);
        }
    }

    /// Tables shown by the sidebar for a non-empty normalized filter, in the
    /// same order the tree paints them (navigation order for Up/Down).
    fn filtered_tables(&self, needle: &str) -> Vec<(u64, String, String)> {
        let mut out = Vec::new();
        if needle.is_empty() {
            return out;
        }
        for conn in &self.connections {
            if !matches!(self.conn_state.get(&conn.id), Some(ConnState::Connected)) {
                continue;
            }
            let Some(tree) = self.trees.get(&conn.id) else {
                continue;
            };
            for db in &tree.databases {
                let Some(Ok(tables)) = tree.tables.get(db) else {
                    continue;
                };
                for info in tables {
                    if info.name.to_lowercase().contains(needle) {
                        out.push((conn.id, db.clone(), info.name.clone()));
                    }
                }
            }
        }
        out
    }

    /// Nearest table name for inline autocomplete: prefix matches first,
    /// otherwise substring matches; shortest then alphabetical for stability.
    fn filter_suggestion(&self, filter: &str) -> Option<String> {
        let needle = filter.trim().to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let mut prefix: Option<&str> = None;
        let mut any: Option<&str> = None;
        let better = |cand: &str, cur: Option<&str>| match cur {
            None => true,
            Some(b) => (cand.len(), cand) < (b.len(), b),
        };
        for conn in &self.connections {
            if !matches!(self.conn_state.get(&conn.id), Some(ConnState::Connected)) {
                continue;
            }
            let Some(tree) = self.trees.get(&conn.id) else {
                continue;
            };
            for res in tree.tables.values() {
                let Ok(tables) = res else { continue };
                for info in tables {
                    let name: &str = &info.name;
                    let lower = name.to_lowercase();
                    if lower.starts_with(&needle) {
                        if lower.len() > needle.len() && better(name, prefix) {
                            prefix = Some(name);
                        }
                    } else if lower.contains(&needle) && better(name, any) {
                        any = Some(name);
                    }
                }
            }
        }
        prefix.or(any).map(str::to_string)
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        self.sync_filter_collapse();
        let p = palette();
        let mut action: Option<SidebarAction> = None;
        let mut tree_rows: Vec<TreeRow> = Vec::new();
        let mut clicked_row: Option<TreeRow> = None;

        egui::Panel::left("connections")
            .resizable(true)
            .default_size(264.0)
            .min_size(210.0)
            .max_size(380.0)
            .frame(egui::Frame::NONE.fill(p.panel))
            .show(ui, |ui| {
                egui::Panel::bottom("conn_filter")
                    .resizable(false)
                    .exact_size(34.0)
                    .frame(
                        egui::Frame::NONE
                            .fill(p.panel)
                            .inner_margin(egui::Margin::symmetric(8, 6)),
                    )
                    .show(ui, |ui| {
                        let fid = conn_filter_id();
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.horizontal_centered(|ui| {
                            let field_w = (ui.available_width() - 20.0).max(40.0);
                            let edit = egui::TextEdit::singleline(&mut self.table_filter)
                                .id(fid)
                                .hint_text("Filtrar tablas…")
                                .desired_width(field_w)
                                .min_size(Vec2::new(field_w, 22.0))
                                .font(font(12.0))
                                // Keep Tab from moving focus out of the filter
                                // (we handle it as autocomplete in capture_type_to_filter).
                                .event_filter(egui::EventFilter {
                                    tab: true,
                                    horizontal_arrows: true,
                                    vertical_arrows: true,
                                    escape: false,
                                });
                            let out = edit.show(ui);
                            let typed_now = self.table_filter.trim().to_string();
                            if out.response.has_focus() {
                            if let Some(full) = self.filter_suggestion(&typed_now) {
                                let lower_typed = typed_now.to_lowercase();
                                if !lower_typed.is_empty()
                                    && full.to_lowercase().starts_with(&lower_typed)
                                    && full.chars().count() > typed_now.chars().count()
                                {
                                    let suffix: String = full
                                        .chars()
                                        .skip(typed_now.chars().count())
                                        .collect();
                                    // text_clip_rect only covers the typed text;
                                    // clip to the whole field so the ghost shows.
                                    let painter =
                                        ui.painter().with_clip_rect(out.response.rect);
                                    painter.text(
                                        Pos2::new(
                                            out.galley_pos.x + out.galley.size().x,
                                            out.galley_pos.y,
                                        ),
                                        Align2::LEFT_TOP,
                                        suffix,
                                        font(12.0),
                                        p.muted,
                                    );
                                }
                            }
                            }
                            let sense = if self.table_filter.is_empty() {
                                Sense::hover()
                            } else {
                                Sense::click()
                            };
                            let (r, resp) = ui.allocate_exact_size(Vec2::splat(16.0), sense);
                            if !self.table_filter.is_empty() {
                                let hovered = resp.hovered();
                                if hovered {
                                    ui.painter().rect_filled(
                                        r,
                                        CornerRadius::same(2),
                                        p.hover,
                                    );
                                }
                                let c = r.center();
                                let d = 3.5;
                                let col = if hovered { p.text } else { p.muted };
                                let stroke = Stroke::new(1.3, col);
                                ui.painter().line_segment(
                                    [c + Vec2::new(-d, -d), c + Vec2::new(d, d)],
                                    stroke,
                                );
                                ui.painter().line_segment(
                                    [c + Vec2::new(d, -d), c + Vec2::new(-d, d)],
                                    stroke,
                                );
                                if resp.on_hover_text("Limpiar filtro (Esc)").clicked() {
                                    self.table_filter.clear();
                                    self.filter_requested.clear();
                                    ui.ctx().memory_mut(|m| m.surrender_focus(fid));
                                }
                            }
                        });
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("CONEXIONES")
                            .font(bold_font(10.5))
                            .color(p.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(8.0);
                        let add = ui.add(
                            egui::Button::new(RichText::new("+").font(bold_font(12.0)))
                                .min_size(Vec2::splat(20.0)),
                        );
                        if add.on_hover_text("Nueva conexión").clicked() {
                            action = Some(SidebarAction::New);
                        }
                    });
                });
                ui.add_space(6.0);
                let (rule, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter()
                    .rect_filled(rule, CornerRadius::ZERO, p.border);

                let filter = self.table_filter.trim().to_lowercase();
                if filter.is_empty() {
                    self.filter_requested.clear();
                } else {
                    // While filtering, every database of every connected
                    // connection must be listed so its tables can match.
                    let mut to_load: Vec<(u64, u64, String)> = Vec::new();
                    for conn in &self.connections {
                        if !matches!(self.conn_state.get(&conn.id), Some(ConnState::Connected)) {
                            continue;
                        }
                        let Some(tree) = self.trees.get(&conn.id) else {
                            continue;
                        };
                        let session = self.sessions.get(&conn.id).copied().unwrap_or(0);
                        for db in &tree.databases {
                            if !tree.tables.contains_key(db)
                                && !self.filter_requested.contains(&(conn.id, db.clone()))
                            {
                                to_load.push((conn.id, session, db.clone()));
                            }
                        }
                    }
                    for (id, session, database) in to_load {
                        self.filter_requested.insert((id, database.clone()));
                        if let Some(tx) = self.workers.get(&id) {
                            let _ = tx.send(db::Command::LoadTables { session, database });
                        }
                    }
                }

                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.connections.is_empty() {
                            ui.add_space(30.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("Sin conexiones")
                                        .font(bold_font(12.0))
                                        .color(p.text),
                                );
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new("Usa «Nueva conexión…»\npara agregar una.")
                                        .size(11.0)
                                        .color(p.muted),
                                );
                            });
                            return;
                        }
                        let filtering = !filter.is_empty();
                        let mut any_match = false;
                        for conn in &self.connections {
                            let id = conn.id;
                            let state = self
                                .conn_state
                                .get(&id)
                                .cloned()
                                .unwrap_or(ConnState::Idle);
                            let connected = matches!(state, ConnState::Connected);
                            let expanded = if filtering && connected {
                                !self.filter_collapsed_conns.contains(&id)
                            } else {
                                self.expanded_conns.contains(&id)
                            };
                            let tree_row = TreeRow::Conn(id);
                            let kb = self.tree_sel.as_ref() == Some(&tree_row);
                            let (resp, rect) = conn_row(
                                ui,
                                conn,
                                expanded,
                                &state,
                                &self.conn_icons,
                                kb,
                            );
                            tree_rows.push(tree_row.clone());
                            if kb && self.tree_sel_changed {
                                resp.scroll_to_me(Some(Align::Center));
                            }
                            if resp.clicked() {
                                clicked_row = Some(tree_row);
                            }
                            let on_chevron = resp
                                .interact_pointer_pos()
                                .map(|pos| pos.x <= rect.min.x + 20.0)
                                .unwrap_or(false);
                            if resp.clicked() {
                                if on_chevron {
                                    action = Some(SidebarAction::ToggleConn(id));
                                } else {
                                    action = Some(SidebarAction::Select(id));
                                }
                            }
                            if resp.double_clicked() {
                                action = Some(if matches!(state, ConnState::Connected) {
                                    SidebarAction::ToggleConn(id)
                                } else {
                                    SidebarAction::Connect(id)
                                });
                            }
                            resp.context_menu(|ui| {
                                match &state {
                                    ConnState::Connected | ConnState::Connecting => {
                                        if ui.button("Desconectar").clicked() {
                                            action = Some(SidebarAction::Disconnect(id));
                                            ui.close();
                                        }
                                    }
                                    ConnState::Idle | ConnState::Failed(_) => {
                                        if ui.button("Conectar").clicked() {
                                            action = Some(SidebarAction::Connect(id));
                                            ui.close();
                                        }
                                    }
                                }
                                ui.separator();
                                if ui.button("Editar…").clicked() {
                                    action = Some(SidebarAction::Edit(id));
                                    ui.close();
                                }
                                if ui.button("Eliminar").clicked() {
                                    action = Some(SidebarAction::Delete(id));
                                    ui.close();
                                }
                            });

                            if !expanded {
                                continue;
                            }
                            match &state {
                                ConnState::Idle => {
                                    note_row(ui, 48.0, "Doble clic para conectar.", p.muted);
                                }
                                ConnState::Connecting => {
                                    note_row(ui, 48.0, "Conectando…", p.muted);
                                }
                                ConnState::Failed(message) => {
                                    note_row(ui, 48.0, message, p.error).on_hover_text(message);
                                }
                                ConnState::Connected => {
                                    let Some(tree) = self.trees.get(&id) else {
                                        continue;
                                    };
                                    let mut conn_has_match = false;
                                    for db_name in &tree.databases {
                                        if filtering {
                                            let has = matches!(
                                                tree.tables.get(db_name),
                                                Some(Ok(ts))
                                                    if ts.iter().any(|i| i
                                                        .name
                                                        .to_lowercase()
                                                        .contains(&filter))
                                            );
                                            if !has {
                                                continue;
                                            }
                                            conn_has_match = true;
                                        }
                                        let db_open = if filtering {
                                            !self
                                                .filter_collapsed_dbs
                                                .contains(&(id, db_name.clone()))
                                        } else {
                                            tree.expanded_dbs.contains(db_name)
                                        };
                                        let tree_row = TreeRow::Db(id, db_name.clone());
                                        let kb = self.tree_sel.as_ref() == Some(&tree_row);
                                        let (db_resp, _) = db_row(ui, db_name, db_open, kb);
                                        tree_rows.push(tree_row.clone());
                                        if kb && self.tree_sel_changed {
                                            db_resp.scroll_to_me(Some(Align::Center));
                                        }
                                        if db_resp.clicked() {
                                            clicked_row = Some(tree_row);
                                        }
                                        if db_resp.clicked() {
                                            action = Some(SidebarAction::ToggleDb(
                                                id,
                                                db_name.clone(),
                                            ));
                                        }
                                        if !db_open {
                                            continue;
                                        }
                                        match tree.tables.get(db_name) {
                                            None => {
                                                note_row(ui, 40.0, "Cargando…", p.muted);
                                            }
                                            Some(Err(message)) => {
                                                note_row(ui, 40.0, message, p.error)
                                                    .on_hover_text(message);
                                            }
                                            Some(Ok(tables)) => {
                                                if tables.is_empty() {
                                                    note_row(ui, 56.0, "Sin tablas", p.muted);
                                                }
                                                for info in tables {
                                                    if filtering
                                                        && !info
                                                            .name
                                                            .to_lowercase()
                                                            .contains(&filter)
                                                    {
                                                        continue;
                                                    }
                                                    let active = self
                                                        .active_tab
                                                        .and_then(|tab_id| {
                                                            self.tabs
                                                                .iter()
                                                                .find(|t| t.id == tab_id)
                                                        })
                                                        .map(|t| {
                                                            t.conn_id == id
                                                                && t.database == *db_name
                                                                && t.table == info.name
                                                        })
                                                        .unwrap_or(false);
                                                    let tree_row = TreeRow::Table(
                                                        id,
                                                        db_name.clone(),
                                                        info.name.clone(),
                                                    );
                                                    let kb =
                                                        self.tree_sel.as_ref() == Some(&tree_row);
                                                    let (table_resp, _) =
                                                        table_row(ui, info, active, kb);
                                                    tree_rows.push(tree_row.clone());
                                                    if kb && self.tree_sel_changed {
                                                        table_resp.scroll_to_me(Some(Align::Center));
                                                    }
                                                    if table_resp.clicked() {
                                                        clicked_row = Some(tree_row);
                                                    }
                                                    if table_resp.double_clicked() {
                                                        action = Some(SidebarAction::OpenTable(
                                                            id,
                                                            db_name.clone(),
                                                            info.name.clone(),
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if conn_has_match {
                                        any_match = true;
                                    }
                                }
                            }
                        }
                        if filtering && !any_match {
                            note_row(ui, 12.0, "Sin coincidencias", p.muted);
                        }
                    });
            });
        self.tree_rows = tree_rows;
        self.tree_sel_changed = false;
        if let Some(row) = clicked_row {
            self.tree_sel = Some(row);
            self.clear_grid_focus();
        }

        match action {
            None => {}
            Some(SidebarAction::New) => self.open_new_dialog(),
            Some(SidebarAction::Select(id)) => self.selected = Some(id),
            Some(SidebarAction::Edit(id)) => {
                if let Some(config) = self.connections.iter().find(|c| c.id == id) {
                    let has_saved = self.passwords.contains_key(&id);
                    self.dialog = Some(ConnectionDialog::edit(config, has_saved));
                }
            }
            Some(SidebarAction::Delete(id)) => self.delete_connection(id),
            Some(SidebarAction::ToggleConn(id)) => self.toggle_conn_expanded(id),
            Some(SidebarAction::Connect(id)) => self.request_connect(id),
            Some(SidebarAction::Disconnect(id)) => self.disconnect(id),
            Some(SidebarAction::ToggleDb(id, database)) => self.toggle_db_expanded(id, database),
            Some(SidebarAction::OpenTable(id, database, table)) => {
                self.open_table(id, database, table)
            }
        }
    }

    fn editor(&mut self, ui: &mut Ui) {
        // No frame fill: the white work surface comes from the GL clear
        // (`App::clear_color`), saving a full-window blended quad every frame.
        egui::CentralPanel::no_frame().show(ui, |ui| {
                self.builder_bar(ui);
                if self.tabs.is_empty() {
                    self.empty_workspace(ui);
                } else {
                    ui.scope(|ui| {
                        // The default 4 px item spacing left a white strip of panel
                        // background between the tab strip and the grid header.
                        ui.spacing_mut().item_spacing.y = 0.0;
                        self.tab_strip(ui);
                        self.tab_body(ui);
                    });
                }
        });
    }

    fn builder_bar(&mut self, ui: &mut Ui) {
        let p = palette();
        let active_pos = self
            .active_tab
            .and_then(|id| self.tabs.iter().position(|t| t.id == id));
        let mut apply_tab: Option<u64> = None;
        let panel = egui::Panel::bottom("query-builder")
            .resizable(false)
            .frame(
                egui::Frame::NONE
                    .fill(p.chrome)
                    .inner_margin(egui::Margin::symmetric(10, 7)),
            )
            .show(ui, |ui| {
                let ready = active_pos.is_some_and(|pos| {
                    matches!(self.tabs[pos].state, TabState::Ready)
                        && self.tabs[pos].data.is_some()
                });
                if ready {
                    let pos = active_pos.unwrap();
                    let tab = &mut self.tabs[pos];
                    if builder_controls(ui, tab, &mut self.qb) {
                        apply_tab = Some(tab.id);
                    }
                } else {
                    builder_disabled_preview(ui);
                }
            });
        self.qb.bar_rect = panel.response.rect;
        if let Some(tab_id) = apply_tab {
            self.apply_query(tab_id);
        }
    }

    fn empty_workspace(&mut self, ui: &mut Ui) {
        let p = palette();
        let area = ui.available_rect_before_wrap();
        let center = area.center();
        let stroke = Stroke::new(1.5, p.border_strong);

        let painter = ui.painter();
        let glyph = Rect::from_center_size(
            Pos2::new(center.x, center.y - 45.0),
            Vec2::new(48.0, 36.0),
        );
        painter.rect_filled(glyph, CornerRadius::same(2), p.panel);
        painter.rect_stroke(glyph, CornerRadius::same(2), stroke, StrokeKind::Inside);
        let hdr_y = glyph.min.y + 12.0;
        painter.hline(glyph.min.x..=glyph.max.x, hdr_y, stroke);
        painter.vline(glyph.min.x + 18.0, hdr_y..=glyph.max.y, stroke);
        painter.vline(glyph.min.x + 32.0, hdr_y..=glyph.max.y, stroke);
        painter.text(
            Pos2::new(center.x, center.y - 2.0),
            Align2::CENTER_CENTER,
            "Sin tabla abierta",
            bold_font(13.0),
            p.text,
        );
        painter.text(
            Pos2::new(center.x, center.y + 18.0),
            Align2::CENTER_CENTER,
            "Conecta un servidor y abre una tabla desde el árbol para ver sus datos aquí.",
            font(11.5),
            p.muted,
        );

        let btn_rect = Rect::from_center_size(
            Pos2::new(center.x, center.y + 50.0),
            Vec2::new(136.0, 26.0),
        );
        let button = egui::Button::new(
            RichText::new("Nueva conexión…")
                .font(font(12.0))
                .color(Color32::WHITE),
        )
        .fill(p.accent)
        .stroke(Stroke::new(1.0, p.accent));
        if ui.put(btn_rect, button).clicked() {
            self.open_new_dialog();
        }
    }

    fn tab_strip(&mut self, ui: &mut Ui) {
        let p = palette();
        let full_w = ui.available_width();
        let (bar, _) = ui.allocate_exact_size(Vec2::new(full_w, 28.0), Sense::hover());
        {
            let painter = ui.painter();
            painter.rect_filled(bar, CornerRadius::ZERO, p.panel);
            painter.hline(
                bar.min.x..=bar.max.x,
                bar.max.y - 0.5,
                Stroke::new(1.0, p.border),
            );
        }

        let mut clicked: Option<u64> = None;
        let mut closed: Option<u64> = None;
        let mut x = bar.min.x;
        for tab in &self.tabs {
            let text_w = text_width(ui, &tab.table, font(12.0));
            let w = (text_w + 44.0).clamp(104.0, 250.0);
            let tab_rect = Rect::from_min_size(Pos2::new(x, bar.min.y), Vec2::new(w, 28.0));
            let active = self.active_tab == Some(tab.id);
            let resp = ui.interact(tab_rect, ui.scope_id().with(("tab", tab.id)), Sense::click());
            {
                let painter = ui.painter();
                let bg = if !active && resp.hovered() {
                    p.hover
                } else {
                    p.panel
                };
                painter.rect_filled(tab_rect, CornerRadius::ZERO, bg);
                if !active {
                    // The tab fill covered the strip's bottom rule; restore it so only
                    // the active tab merges with the grid header band below.
                    painter.hline(
                        tab_rect.min.x..=tab_rect.max.x,
                        tab_rect.max.y - 0.5,
                        Stroke::new(1.0, p.border),
                    );
                }
                if active {
                    painter.rect_filled(
                        Rect::from_min_size(tab_rect.min, Vec2::new(tab_rect.width(), 2.0)),
                        CornerRadius::ZERO,
                        p.accent,
                    );
                }
                painter.vline(
                    tab_rect.min.x + 0.5,
                    tab_rect.min.y..=tab_rect.max.y,
                    Stroke::new(1.0, p.border),
                );
                painter.vline(
                    tab_rect.max.x - 0.5,
                    tab_rect.min.y..=tab_rect.max.y,
                    Stroke::new(1.0, p.border),
                );
            }
            let mut job = LayoutJob::simple_singleline(
                tab.table.clone(),
                font(12.0),
                if active { p.text } else { p.muted },
            );
            job.wrap.max_width = (w - 36.0).max(20.0);
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
            job.wrap.overflow_character = Some('…');
            let label = ui.painter().layout_job(job);
            ui.painter().galley(
                Pos2::new(
                    tab_rect.min.x + 10.0,
                    tab_rect.center().y - label.size().y * 0.5,
                ),
                label,
                p.text,
            );

            let close_rect = Rect::from_center_size(
                Pos2::new(tab_rect.max.x - 16.0, tab_rect.center().y),
                Vec2::splat(16.0),
            );
            let close =
                ui.interact(close_rect, ui.scope_id().with(("tab-close", tab.id)), Sense::click());
            {
                let painter = ui.painter();
                let color = if close.hovered() { p.text } else { p.muted };
                if close.hovered() {
                    painter.rect_filled(close_rect, CornerRadius::same(2), p.border);
                }
                let center = close_rect.center();
                let s = 3.0;
                painter.line_segment(
                    [center + Vec2::new(-s, -s), center + Vec2::new(s, s)],
                    Stroke::new(1.3, color),
                );
                painter.line_segment(
                    [center + Vec2::new(-s, s), center + Vec2::new(s, -s)],
                    Stroke::new(1.3, color),
                );
            }

            if close.clicked() || resp.middle_clicked() || close.middle_clicked() {
                closed = Some(tab.id);
            } else if resp.clicked() {
                clicked = Some(tab.id);
            }
            x += w;
            if x > bar.max.x {
                break;
            }
        }

        if let Some(tab_id) = closed {
            self.close_tab(tab_id);
        } else if let Some(tab_id) = clicked {
            self.active_tab = Some(tab_id);
        }
    }

    fn tab_body(&mut self, ui: &mut Ui) {
        let Some(active) = self.active_tab else {
            return;
        };
        let Some(position) = self.tabs.iter().position(|t| t.id == active) else {
            return;
        };
        let tab = &mut self.tabs[position];
        match &tab.state {
            TabState::Loading => {
                let title = format!("Cargando «{}»…", tab.table);
                centered_message(ui, &title, None);
            }
            TabState::Error(message) => {
                let detail = message.clone();
                centered_message(ui, "No se pudo abrir la tabla", Some(&detail));
            }
            TabState::Ready => {
                let outcome = paint_grid(ui, tab);
                let tab_id = tab.id;
                let conn_id = tab.conn_id;
                if let Some(status) = outcome.message {
                    self.status = status;
                }
                if let Some(update) = outcome.cell_update {
                    let session = self.sessions.get(&conn_id).copied().unwrap_or(0);
                    if let Some(tx) = self.workers.get(&conn_id) {
                        let _ = tx.send(db::Command::UpdateCell {
                            session,
                            tab_id,
                            row: update.row,
                            col: update.col,
                            database: tab.database.clone(),
                            table: tab.table.clone(),
                            column: update.column,
                            pk: update.pk,
                            value: update.value,
                        });
                    } else {
                        tab.pending_update = false;
                        self.status = "La conexión no está activa.".into();
                    }
                }
                if let Some(batch) = outcome.batch_update {
                    let session = self.sessions.get(&conn_id).copied().unwrap_or(0);
                    if let Some(tx) = self.workers.get(&conn_id) {
                        let updates = batch
                            .into_iter()
                            .map(|update| db::CellWrite {
                                row: update.row,
                                col: update.col,
                                column: update.column,
                                pk: update.pk,
                                value: update.value,
                            })
                            .collect();
                        let _ = tx.send(db::Command::UpdateCells {
                            session,
                            tab_id,
                            database: tab.database.clone(),
                            table: tab.table.clone(),
                            updates,
                        });
                    } else {
                        tab.pending_update = false;
                        self.status = "La conexión no está activa.".into();
                    }
                }
                if outcome.load_more
                    && !outcome.apply_query
                    && tab.has_more
                    && !tab.loading_more
                    && !tab.pending
                    && tab.data.is_some()
                {
                    let loaded = tab.data.as_ref().map(|d| d.row_count()).unwrap_or(0);
                    if loaded <= u32::MAX as usize {
                        let mut spec = tab.query.clone();
                        spec.offset = loaded as u32;
                        let session = self.sessions.get(&conn_id).copied().unwrap_or(0);
                        if let Some(tx) = self.workers.get(&conn_id) {
                            tab.loading_more = true;
                            self.status = format!("Cargando más filas de «{}»…", tab.table);
                            let _ = tx.send(db::Command::LoadTable {
                                session,
                                tab_id,
                                spec,
                                append: true,
                            });
                        } else {
                            tab.has_more = false;
                            self.status = "La conexión no está activa.".into();
                        }
                    } else {
                        tab.has_more = false;
                    }
                }
                if tab.pending {
                    let p = palette();
                    let area = ui.max_rect();
                    ui.painter().text(
                        Pos2::new(area.max.x - 12.0, area.min.y + 14.0),
                        Align2::RIGHT_CENTER,
                        "Ejecutando consulta…",
                        font(11.0),
                        p.muted,
                    );
                }
                if outcome.apply_query {
                    self.apply_query(tab_id);
                }
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some(mut dialog) = self.dialog.take() {
            match dialog.show(ctx) {
                DialogAction::StayOpen => self.dialog = Some(dialog),
                DialogAction::Cancel => {}
                DialogAction::Submit(config, editing, password) => {
                    let mut next = self.connections.clone();
                    let existing =
                        editing.and_then(|id| next.iter().position(|c| c.id == id));
                    let updated = existing.is_some();
                    match existing {
                        Some(position) => next[position] = config.clone(),
                        None => next.push(config.clone()),
                    }
                    match store::save(&next) {
                        Ok(()) => {
                            if let Some(id) = editing {
                                self.disconnect(id);
                            }
                            if let Some(password) = password {
                                self.passwords.insert(config.id, password);
                            }
                            self.connections = next;
                            self.selected = Some(config.id);
                            self.status = if updated {
                                format!("Conexión «{}» actualizada.", config.name)
                            } else {
                                format!("Conexión «{}» guardada.", config.name)
                            };
                        }
                        Err(e) => {
                            self.status = format!("No se pudo guardar: {e}");
                            self.dialog = Some(
                                dialog.with_error(format!("No se pudo guardar la conexión: {e}")),
                            );
                        }
                    }
                }
            }
        }

        if let Some(mut prompt) = self.connect_dialog.take() {
            match prompt.show(ctx) {
                ConnectAction::StayOpen => self.connect_dialog = Some(prompt),
                ConnectAction::Cancel => {}
                ConnectAction::Submit(password) => {
                    if let Some(config) = self
                        .connections
                        .iter()
                        .find(|c| c.id == prompt.conn_id)
                        .cloned()
                    {
                        self.start_connect(&config, password);
                    }
                }
            }
        }
    }
}

impl App {
    /// Pure white (p.surface) so the central panel needs no fill quad.
    pub fn clear_color(&self) -> [f32; 4] {
        [1.0, 1.0, 1.0, 1.0]
    }

    pub fn ui(&mut self, ui: &mut Ui, cpu_ms: Option<f32>) {
        let started = std::time::Instant::now();
        if ui.input(|i| i.key_pressed(egui::Key::F11)) {
            self.want_fullscreen_toggle = !self.want_fullscreen_toggle;
        }
        let events = ui.input(|i| i.events.len());
        self.poll_events();
        self.capture_builder_keys(ui);
        self.capture_tree_keys(ui);
        self.capture_type_to_filter(ui);
        self.title_bar(ui);
        self.status_bar(ui);
        self.sidebar(ui);
        self.editor(ui);
        self.dialogs(ui.ctx());
        let ui_ms = started.elapsed().as_secs_f32() * 1000.0;
        let screen = ui.max_rect();
        self.perf.frame_time(
            ui_ms,
            cpu_ms,
            events,
            screen.width(),
            screen.height(),
            ui.ctx().pixels_per_point(),
        );
    }
}

#[derive(Clone, Copy)]
enum WinBtn {
    Minimize,
    Maximize { restore: bool },
    Close,
}

/// Caption button for the custom title bar: 44x30 hit area, hover plate and
/// a 1 px glyph drawn with the painter.
fn win_btn(ui: &mut Ui, kind: WinBtn) -> bool {
    let p = palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(44.0, 30.0), Sense::click());
    let close = matches!(kind, WinBtn::Close);
    if resp.hovered() {
        let bg = if close {
            Color32::from_rgb(232, 17, 35)
        } else {
            p.hover
        };
        ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    }
    let col = if close && resp.hovered() {
        Color32::WHITE
    } else {
        p.text
    };
    let stroke = Stroke::new(1.1, col);
    let painter = ui.painter();
    let c = rect.center();
    match kind {
        WinBtn::Minimize => {
            painter.line_segment([Pos2::new(c.x - 5.0, c.y), Pos2::new(c.x + 5.0, c.y)], stroke);
        }
        WinBtn::Maximize { restore: false } => {
            painter.rect_stroke(
                Rect::from_center_size(c, Vec2::new(9.0, 9.0)),
                CornerRadius::same(1),
                stroke,
                StrokeKind::Inside,
            );
        }
        WinBtn::Maximize { restore: true } => {
            painter.rect_stroke(
                Rect::from_min_size(Pos2::new(c.x - 4.5, c.y - 4.5), Vec2::splat(7.0)),
                CornerRadius::same(1),
                stroke,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_size(Pos2::new(c.x - 1.5, c.y - 1.5), Vec2::splat(7.0)),
                CornerRadius::same(1),
                stroke,
                StrokeKind::Inside,
            );
        }
        WinBtn::Close => {
            let d = 4.6;
            painter.line_segment(
                [Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x + d, c.y - d), Pos2::new(c.x - d, c.y + d)],
                stroke,
            );
        }
    }
    resp.clicked()
}

// ----- sidebar rows --------------------------------------------------------

fn conn_filter_id() -> egui::Id {
    egui::Id::unique("conn_filter_input")
}

fn conn_row(
    ui: &mut Ui,
    conn: &ConnectionConfig,
    expanded: bool,
    state: &ConnState,
    icons: &ConnIcons,
    kb: bool,
) -> (egui::Response, Rect) {
    let p = palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::click());
    let painter = ui.painter();
    if kb {
        painter.rect_filled(rect, CornerRadius::ZERO, p.selected);
        painter.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
            CornerRadius::ZERO,
            p.accent,
        );
    } else if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::ZERO, p.hover);
    }
    paint_chevron(
        painter,
        Pos2::new(rect.min.x + 11.0, rect.min.y + 22.0),
        expanded,
        p.muted,
    );
    let icon = Rect::from_min_size(
        Pos2::new((rect.min.x + 22.0).round(), (rect.min.y + 6.0).round()),
        Vec2::splat(18.0),
    );
    paint_connection_icon(painter, icon, icons.get(conn.kind));
    let tx = rect.min.x + 48.0;
    painter.text(
        Pos2::new(tx, rect.min.y + 15.0),
        Align2::LEFT_CENTER,
        &conn.name,
        font(12.5),
        p.text,
    );
    let subtitle = match state {
        ConnState::Connecting => "Conectando…".to_string(),
        _ => conn.summary(),
    };
    let subtitle_color = if matches!(state, ConnState::Failed(_)) {
        p.error
    } else {
        p.muted
    };
    painter.text(
        Pos2::new(tx, rect.min.y + 31.0),
        Align2::LEFT_CENTER,
        subtitle,
        font(11.0),
        subtitle_color,
    );
    let dot = match state {
        ConnState::Connected => Some(Color32::from_rgb(0x2E, 0x8B, 0x57)),
        ConnState::Failed(_) => Some(p.error),
        ConnState::Connecting => Some(Color32::from_rgb(0xC0, 0x8A, 0x2E)),
        ConnState::Idle => None,
    };
    if let Some(color) = dot {
        painter.circle_filled(Pos2::new(rect.max.x - 14.0, rect.min.y + 22.0), 3.5, color);
    }
    painter.hline(
        rect.min.x..=rect.max.x,
        rect.max.y - 0.5,
        Stroke::new(1.0, p.border),
    );
    (resp, rect)
}

fn db_row(ui: &mut Ui, name: &str, expanded: bool, kb: bool) -> (egui::Response, Rect) {
    let p = palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::click());
    let painter = ui.painter();
    if kb {
        painter.rect_filled(rect, CornerRadius::ZERO, p.selected);
        painter.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
            CornerRadius::ZERO,
            p.accent,
        );
    } else if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::ZERO, p.hover);
    }
    paint_chevron(
        painter,
        Pos2::new(rect.min.x + 28.0, rect.center().y),
        expanded,
        p.muted,
    );
    let icon = Rect::from_min_size(
        Pos2::new(rect.min.x + 40.0, rect.center().y - 6.5),
        Vec2::new(11.0, 13.0),
    );
    paint_database_icon(painter, icon, p.muted);
    painter.text(
        Pos2::new(rect.min.x + 56.0, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        font(12.0),
        p.text,
    );
    (resp, rect)
}

fn table_row(
    ui: &mut Ui,
    info: &db::TableInfo,
    active: bool,
    selected: bool,
) -> (egui::Response, Rect) {
    let p = palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::ZERO, p.selected);
        painter.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
            CornerRadius::ZERO,
            p.accent,
        );
    } else if active {
        painter.rect_filled(rect, CornerRadius::ZERO, p.selected);
    } else if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::ZERO, p.hover);
    }
    let icon = Rect::from_min_size(
        Pos2::new(rect.min.x + 40.0, rect.center().y - 5.0),
        Vec2::splat(10.0),
    );
    paint_table_icon(
        painter,
        icon,
        if info.is_view { p.muted } else { p.border_strong },
    );
    painter.text(
        Pos2::new(rect.min.x + 56.0, rect.center().y),
        Align2::LEFT_CENTER,
        &info.name,
        font(12.0),
        if info.is_view { p.muted } else { p.text },
    );
    (resp, rect)
}

fn note_row(ui: &mut Ui, indent_x: f32, text: &str, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
    ui.painter().text(
        Pos2::new(rect.min.x + indent_x, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        font(11.0),
        color,
    );
    resp
}

fn paint_chevron(painter: &Painter, center: Pos2, open: bool, color: Color32) {
    let points = if open {
        vec![
            center + Vec2::new(-3.5, -1.8),
            center + Vec2::new(0.0, 2.2),
            center + Vec2::new(3.5, -1.8),
        ]
    } else {
        vec![
            center + Vec2::new(-1.8, -3.5),
            center + Vec2::new(2.2, 0.0),
            center + Vec2::new(-1.8, 3.5),
        ]
    };
    painter.line(points, Stroke::new(1.4, color));
}

fn paint_table_icon(painter: &Painter, rect: Rect, color: Color32) {
    let stroke = Stroke::new(1.0, color);
    painter.rect_stroke(rect, CornerRadius::same(1), stroke, StrokeKind::Inside);
    let hy = rect.min.y + 3.5;
    painter.hline(rect.min.x..=rect.max.x, hy, stroke);
    painter.vline(rect.min.x + 3.5, hy..=rect.max.y, stroke);
}

/// Official engine logos (18x18 straight-alpha bitmaps under `conn_icons/`),
/// registered once per context as egui textures and drawn at row size.
const ICON_MYSQL: &[u8] = include_bytes!("conn_icons/mysql.rgba");
const ICON_POSTGRESQL: &[u8] = include_bytes!("conn_icons/postgresql.rgba");
const ICON_SQLITE: &[u8] = include_bytes!("conn_icons/sqlite.rgba");
const ICON_SQLSERVER: &[u8] = include_bytes!("conn_icons/sqlserver.rgba");

struct ConnIcons {
    mysql: egui::TextureHandle,
    postgresql: egui::TextureHandle,
    sqlite: egui::TextureHandle,
    sqlserver: egui::TextureHandle,
}

impl ConnIcons {
    fn load(ctx: &egui::Context) -> Self {
        Self {
            mysql: load_conn_icon(ctx, "conn_icon_mysql", ICON_MYSQL),
            postgresql: load_conn_icon(ctx, "conn_icon_postgresql", ICON_POSTGRESQL),
            sqlite: load_conn_icon(ctx, "conn_icon_sqlite", ICON_SQLITE),
            sqlserver: load_conn_icon(ctx, "conn_icon_sqlserver", ICON_SQLSERVER),
        }
    }

    fn get(&self, kind: DriverKind) -> &egui::TextureHandle {
        match kind {
            DriverKind::MySql => &self.mysql,
            DriverKind::PostgreSql => &self.postgresql,
            DriverKind::Sqlite => &self.sqlite,
            DriverKind::SqlServer => &self.sqlserver,
        }
    }
}

fn load_conn_icon(ctx: &egui::Context, name: &str, bytes: &[u8]) -> egui::TextureHandle {
    let pixels: Vec<Color32> = bytes
        .chunks_exact(4)
        .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
        .collect();
    let image = egui::ColorImage {
        size: [18, 18],
        source_size: egui::vec2(18.0, 18.0),
        pixels,
    };
    ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
}

fn paint_connection_icon(painter: &Painter, rect: Rect, tex: &egui::TextureHandle) {
    painter.image(
        tex.id(),
        rect,
        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    );
}

/// Database cylinder with stacked disk rings (same stroke style as the table icon).
fn paint_database_icon(painter: &Painter, rect: Rect, color: Color32) {
    use std::f32::consts::{PI, TAU};
    let stroke = Stroke::new(1.3, color);
    let cx = rect.center().x;
    let rx = rect.width() * 0.5;
    let ry = 2.1;
    let top = rect.min.y + ry;
    let bot = rect.max.y - ry;
    let arc = |cy: f32, a0: f32, a1: f32, n: usize| -> Vec<Pos2> {
        (0..=n)
            .map(|i| {
                let a = a0 + (a1 - a0) * i as f32 / n as f32;
                Pos2::new(cx + rx * a.cos(), cy + ry * a.sin())
            })
            .collect()
    };
    let mut top_pts = arc(top, 0.0, TAU, 24);
    top_pts.push(top_pts[0]);
    painter.line(top_pts, stroke);
    painter.vline(cx - rx, top..=bot, stroke);
    painter.vline(cx + rx, top..=bot, stroke);
    painter.line(arc(bot, 0.0, PI, 14), stroke);
    painter.line(arc(top + (bot - top) * 0.5, 0.0, PI, 14), stroke);
}

// ----- query builder strip --------------------------------------------------

/// Draws the builder bound to the active tab. Returns true when `Aplicar` was
/// clicked (the caller runs the query).
#[derive(Clone, PartialEq)]
enum QbChoice {
    NoColumn,
    Column(String),
    Op(Operator),
}

fn qb_value_id(row: usize) -> egui::Id {
    egui::Id::unique(("qb_value", row))
}

fn qb_choices(step: BuilderStep, columns: &[String]) -> Vec<(String, QbChoice)> {
    match step {
        BuilderStep::Column => {
            let mut out = vec![("—".to_string(), QbChoice::NoColumn)];
            for c in columns {
                out.push((c.clone(), QbChoice::Column(c.clone())));
            }
            out
        }
        BuilderStep::Operator => Operator::ALL
            .iter()
            .map(|op| (op.name().to_string(), QbChoice::Op(*op)))
            .collect(),
        BuilderStep::Value => Vec::new(),
    }
}

/// Options matching `search`, closest first: prefix matches ahead of
/// substrings, then shortest, then alphabetical.
fn qb_visible_choices<'a>(
    all: &'a [(String, QbChoice)],
    search: &str,
) -> Vec<&'a (String, QbChoice)> {
    let s = search.trim().to_lowercase();
    if s.is_empty() {
        return all.iter().collect();
    }
    let mut hits: Vec<&(String, QbChoice)> = all
        .iter()
        .filter(|(l, _)| l.to_lowercase().contains(&s))
        .collect();
    hits.sort_by(|a, b| {
        let ap = a.0.to_lowercase().starts_with(&s);
        let bp = b.0.to_lowercase().starts_with(&s);
        bp.cmp(&ap)
            .then_with(|| a.0.chars().count().cmp(&b.0.chars().count()))
            .then_with(|| a.0.cmp(&b.0))
    });
    hits
}

fn draft_field_label(draft: &FilterDraft, step: BuilderStep) -> String {
    match step {
        BuilderStep::Column => draft.column.clone().unwrap_or_else(|| "—".into()),
        BuilderStep::Operator => draft.operator.name().to_string(),
        BuilderStep::Value => draft.value.clone(),
    }
}

fn qb_open_popup(
    builder: &BuilderState,
    qb: &mut BuilderUi,
    row: usize,
    step: BuilderStep,
    columns: &[String],
) {
    let all = qb_choices(step, columns);
    let cur = builder
        .filters
        .get(row)
        .map(|d| draft_field_label(d, step))
        .unwrap_or_default();
    let highlight = all.iter().position(|(l, _)| *l == cur).unwrap_or(0);
    qb.cursor = (row, step);
    qb.popup = Some(BuilderPopup {
        row,
        step,
        search: String::new(),
        highlight,
        scroll_to: true,
    });
}

/// Elements visited by Tab/Shift+Tab, in forward order: Column, Operator and
/// (only when the operator takes one) Value, per enabled filter row.
fn qb_steps(builder: &BuilderState) -> Vec<(usize, BuilderStep)> {
    let mut out = Vec::new();
    for (i, d) in builder.filters.iter().enumerate() {
        if !d.enabled {
            continue;
        }
        out.push((i, BuilderStep::Column));
        out.push((i, BuilderStep::Operator));
        if d.operator.needs_value() {
            out.push((i, BuilderStep::Value));
        }
    }
    out
}

fn qb_move_step(
    builder: &BuilderState,
    cur: (usize, BuilderStep),
    forward: bool,
) -> (usize, BuilderStep) {
    let steps = qb_steps(builder);
    match steps.iter().position(|s| *s == cur) {
        Some(i) if forward => steps.get(i + 1).copied().unwrap_or(cur),
        Some(i) if i > 0 => steps[i - 1],
        _ => cur,
    }
}

/// Apply a dropdown choice to the draft without moving the cursor or adding
/// rows (Tab confirms the highlighted option, then navigates on its own).
fn qb_apply_choice_in_place(
    builder: &mut BuilderState,
    row: usize,
    step: BuilderStep,
    choice: QbChoice,
) {
    if let Some(d) = builder.filters.get_mut(row) {
        match (step, choice) {
            (BuilderStep::Column, QbChoice::NoColumn) => {
                d.column = None;
                d.operator_confirmed = false;
            }
            (BuilderStep::Column, QbChoice::Column(c)) => {
                if d.column.as_deref() != Some(c.as_str()) {
                    d.operator_confirmed = false;
                }
                d.column = Some(c);
            }
            (BuilderStep::Operator, QbChoice::Op(op)) => {
                d.operator = op;
                d.operator_confirmed = true;
            }
            _ => {}
        }
    }
}

/// Open the dropdown for the cursor's current Column/Operator step (menus
/// appear as soon as a selector gets keyboard focus).
fn qb_open_cursor_popup(tab: &TableTab, qb: &mut BuilderUi) {
    let (row, step) = qb.cursor;
    if step == BuilderStep::Value || row >= tab.builder.filters.len() {
        qb.popup = None;
        return;
    }
    let columns: Vec<String> = tab
        .data
        .as_ref()
        .map(|d| d.columns().iter().map(|c| c.name().to_string()).collect())
        .unwrap_or_default();
    qb_open_popup(&tab.builder, qb, row, step, &columns);
}

fn qb_add_filter(builder: &mut BuilderState, qb: &mut BuilderUi) {
    builder.filters.push(FilterDraft {
        column: None,
        operator: Operator::Eq,
        value: String::new(),
        join: Join::And,
        enabled: true,
        operator_confirmed: false,
    });
    qb.cursor = (builder.filters.len() - 1, BuilderStep::Column);
    qb.popup = None;
}

fn qb_apply_choice(
    tab: &mut TableTab,
    qb: &mut BuilderUi,
    row: usize,
    step: BuilderStep,
    choice: QbChoice,
) {
    qb.popup = None;
    let mut add_row = false;
    if let Some(d) = tab.builder.filters.get_mut(row) {
        match (step, choice) {
            (BuilderStep::Column, QbChoice::NoColumn) => {
                d.column = None;
                d.operator_confirmed = false;
                qb.cursor = (row, BuilderStep::Column);
            }
            (BuilderStep::Column, QbChoice::Column(c)) => {
                if d.column.as_deref() != Some(c.as_str()) {
                    d.operator_confirmed = false;
                }
                d.column = Some(c);
                qb.cursor = (row, BuilderStep::Operator);
            }
            (BuilderStep::Operator, QbChoice::Op(op)) => {
                d.operator = op;
                d.operator_confirmed = true;
                if op.needs_value() {
                    qb.cursor = (row, BuilderStep::Value);
                } else {
                    add_row = true;
                }
            }
            _ => {}
        }
    }
    if add_row {
        qb_add_filter(&mut tab.builder, qb);
    }
    qb_open_cursor_popup(tab, qb);
}

fn qb_field(
    ui: &mut Ui,
    p: &theme::Palette,
    width: f32,
    label: &str,
    placeholder: bool,
    focused: bool,
    enabled: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
    let bg = if enabled { p.surface } else { p.chrome };
    ui.painter().rect_filled(rect, CornerRadius::same(3), bg);
    let border = if focused { p.accent } else { p.border };
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(if focused { 1.5 } else { 1.0 }, border),
        StrokeKind::Inside,
    );
    let col = if !enabled || placeholder { p.muted } else { p.text };
    ui.painter()
        .with_clip_rect(rect.shrink2(Vec2::new(4.0, 0.0)))
        .text(
            Pos2::new(rect.left() + 6.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font(12.0),
            col,
        );
    paint_chevron(
        ui.painter(),
        Pos2::new(rect.right() - 10.0, rect.center().y),
        true,
        p.muted,
    );
    resp
}

fn qb_render_popup(
    ui: &mut Ui,
    p: &theme::Palette,
    tab: &mut TableTab,
    qb: &mut BuilderUi,
    columns: &[String],
    col_rects: &[Rect],
    op_rects: &[Rect],
) {
    let Some(popup) = qb.popup.clone() else {
        return;
    };
    if popup.row >= tab.builder.filters.len() {
        qb.popup = None;
        return;
    }
    let all = qb_choices(popup.step, columns);
    let anchor = match popup.step {
        BuilderStep::Column => col_rects.get(popup.row).copied().unwrap_or(Rect::NOTHING),
        BuilderStep::Operator => op_rects.get(popup.row).copied().unwrap_or(Rect::NOTHING),
        BuilderStep::Value => Rect::NOTHING,
    };
    if anchor == Rect::NOTHING {
        return;
    }
    let visible = qb_visible_choices(&all, &popup.search);
    let mut hovered: Option<usize> = None;
    let mut chosen: Option<QbChoice> = None;
    let width = anchor.width().max(160.0);
    let area = egui::Area::new(egui::Id::unique("qb_popup"))
        .order(egui::Order::Foreground)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(Pos2::new(anchor.left(), anchor.top() - 2.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::NONE
                .fill(p.window)
                .stroke(Stroke::new(1.0, p.border_strong))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(4)
                .show(ui, |ui| {
                    ui.set_width(width - 8.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    // Lists with 4+ options keep a 5-row viewport (stable height
                    // while typing); longer lists cap at ~9 rows and scroll.
                    let min_rows_h = if all.len() >= 4 { 5.0 * 21.0 } else { 0.0 };
                    egui::ScrollArea::vertical()
                        .max_height(190.0)
                        .show(ui, |ui| {
                            ui.set_min_height(min_rows_h);
                            if visible.is_empty() {
                                ui.label(
                                    RichText::new("Sin coincidencias").size(11.0).color(p.muted),
                                );
                            }
                            for (i, (label, choice)) in visible.iter().enumerate() {
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), 20.0),
                                    Sense::click(),
                                );
                                if i == popup.highlight {
                                    ui.painter().rect_filled(
                                        rect,
                                        CornerRadius::same(2),
                                        p.selected,
                                    );
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        CornerRadius::same(2),
                                        p.hover,
                                    );
                                }
                                ui.painter().text(
                                    Pos2::new(rect.left() + 6.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    label.as_str(),
                                    font(12.0),
                                    p.text,
                                );
                                if resp.hovered() {
                                    hovered = Some(i);
                                }
                                if i == popup.highlight && popup.scroll_to {
                                    resp.scroll_to_me(Some(Align::Center));
                                }
                                if resp.clicked() {
                                    chosen = Some((*choice).clone());
                                }
                            }
                        });
                });
        });
    qb.popup_rect = area.response.rect;
    if popup.scroll_to {
        if let Some(pop) = qb.popup.as_mut() {
            pop.scroll_to = false;
        }
    }
    if let Some(h) = hovered {
        if let Some(pop) = qb.popup.as_mut() {
            pop.highlight = h;
        }
    }
    if let Some(choice) = chosen {
        qb_apply_choice(tab, qb, popup.row, popup.step, choice);
    }
}

fn builder_controls(ui: &mut Ui, tab: &mut TableTab, qb: &mut BuilderUi) -> bool {
    let p = palette();
    let columns: Vec<String> = tab
        .data
        .as_ref()
        .map(|data| data.columns().iter().map(|c| c.name().to_string()).collect())
        .unwrap_or_default();
    let pending = tab.pending;
    let mut apply = std::mem::take(&mut qb.apply);
    let filter_count = tab.builder.filters.len();
    if qb.cursor.0 >= filter_count {
        qb.cursor = tab.builder.initial_step();
        qb.popup = None;
    }
    let mut col_rects: Vec<Rect> = vec![Rect::NOTHING; filter_count];
    let mut op_rects: Vec<Rect> = vec![Rect::NOTHING; filter_count];

    ui.add_enabled_ui(!pending, |ui| {
        ui.horizontal(|ui| {
            let head = ui.add(
                egui::Label::new(
                    RichText::new("CONSTRUCTOR DE CONSULTA")
                        .font(bold_font(10.0))
                        .color(p.muted),
                )
                .sense(Sense::click()),
            );
            if head.clicked() {
                qb.focus = true;
                qb.cursor = tab.builder.initial_step();
                qb_open_cursor_popup(tab, qb);
            }
        });

        let mut remove_index: Option<usize> = None;
        let spacing_x = ui.spacing().item_spacing.x;
        let button_w = |label: &str| text_width(ui, label, font(12.5)) + 24.0;
        let limit_label_w = text_width(ui, "Límite", font(11.0));
        let botonera_w = limit_label_w
            + 72.0
            + button_w("Ver SQL")
            + button_w("Limpiar")
            + button_w("Aplicar")
            + 4.0 * spacing_x
            + 6.0;
        let add_w = button_w("+ Filtro");
        let filters_w =
            (ui.available_width() - add_w - botonera_w - 2.0 * spacing_x).max(260.0);
        ui.horizontal(|ui| {
            let filters_resp = ui.vertical(|ui| {
                ui.set_width(filters_w);
        for index in 0..filter_count {
            let mut open_popup_for: Option<BuilderStep> = None;
            let mut click_value = false;
            ui.horizontal(|ui| {
                let draft = &mut tab.builder.filters[index];
                let row_enabled = draft.enabled;
                // Toggle checkbox: disable/enable this filter without deleting.
                let (cbox, cresp) = ui.allocate_exact_size(Vec2::new(16.0, 22.0), Sense::click());
                let bx = Rect::from_center_size(cbox.center(), Vec2::splat(13.0));
                ui.painter().rect_filled(
                    bx,
                    CornerRadius::same(2),
                    if row_enabled { p.surface } else { p.chrome },
                );
                ui.painter().rect_stroke(
                    bx,
                    CornerRadius::same(2),
                    Stroke::new(
                        1.0,
                        if cresp.hovered() {
                            p.muted
                        } else {
                            p.border_strong
                        },
                    ),
                    StrokeKind::Inside,
                );
                if row_enabled {
                    let c = bx.center();
                    ui.painter().line_segment(
                        [Pos2::new(c.x - 3.2, c.y + 0.2), Pos2::new(c.x - 0.8, c.y + 2.8)],
                        Stroke::new(1.5, p.accent),
                    );
                    ui.painter().line_segment(
                        [Pos2::new(c.x - 0.8, c.y + 2.8), Pos2::new(c.x + 3.6, c.y - 2.6)],
                        Stroke::new(1.5, p.accent),
                    );
                }
                let cresp = cresp.on_hover_text(if row_enabled {
                    "Desactivar filtro (no se aplica)"
                } else {
                    "Activar filtro"
                });
                if cresp.clicked() {
                    draft.enabled = !row_enabled;
                }

                let focused_col = qb.focus && qb.cursor == (index, BuilderStep::Column);
                let col_search = qb
                    .popup
                    .as_ref()
                    .filter(|p| p.row == index && p.step == BuilderStep::Column)
                    .map(|p| p.search.clone())
                    .unwrap_or_default();
                let (col_label, col_placeholder) = if col_search.is_empty() {
                    (
                        draft.column.clone().unwrap_or_else(|| "Columna".into()),
                        draft.column.is_none(),
                    )
                } else {
                    (col_search, false)
                };
                let col_resp = qb_field(
                    ui,
                    &p,
                    150.0,
                    &col_label,
                    col_placeholder,
                    focused_col,
                    row_enabled,
                );
                col_rects[index] = col_resp.rect;
                if col_resp.clicked() {
                    open_popup_for = Some(BuilderStep::Column);
                }

                let focused_op = qb.focus && qb.cursor == (index, BuilderStep::Operator);
                let op_search = qb
                    .popup
                    .as_ref()
                    .filter(|p| p.row == index && p.step == BuilderStep::Operator)
                    .map(|p| p.search.clone())
                    .unwrap_or_default();
                let op_label = if op_search.is_empty() {
                    draft.operator.name().to_string()
                } else {
                    op_search
                };
                let op_resp = qb_field(
                    ui,
                    &p,
                    150.0,
                    &op_label,
                    false,
                    focused_op,
                    row_enabled,
                );
                op_rects[index] = op_resp.rect;
                if op_resp.clicked() {
                    open_popup_for = Some(BuilderStep::Operator);
                }

                let val_id = qb_value_id(index);
                let val_enabled = row_enabled && draft.operator.needs_value();
                let val_hint = match draft.operator {
                    Operator::In | Operator::NotIn => "a, b, c",
                    Operator::Between | Operator::NotBetween => "mín, máx",
                    _ => "Valor",
                };
                let spacing_x = ui.spacing().item_spacing.x;
                let reserve = 52.0 + 30.0 + 2.0 * spacing_x;
                let value_w = (ui.available_width() - reserve).max(40.0);
                let val_resp = ui.add_enabled(
                    val_enabled,
                    egui::TextEdit::singleline(&mut draft.value)
                        .id(val_id)
                        .desired_width(value_w)
                        .hint_text(val_hint)
                        .font(font(12.0)),
                );
                if val_resp.clicked() {
                    click_value = true;
                }
                if qb.focus && qb.cursor == (index, BuilderStep::Value) && val_enabled {
                    if ui.ctx().memory(|m| m.focused()) != Some(val_id) {
                        val_resp.request_focus();
                    }
                } else if ui.ctx().memory(|m| m.focused()) == Some(val_id) {
                    ui.ctx().memory_mut(|m| m.surrender_focus(val_id));
                }

                ui.add_enabled_ui(index > 0 && row_enabled, |ui| {
                    egui::ComboBox::from_id_salt(("qb_join", index))
                        .selected_text(draft.join.name())
                        .width(52.0)
                        .show_ui(ui, |ui| {
                            for join in Join::ALL {
                                ui.selectable_value(&mut draft.join, join, join.name());
                            }
                        });
                });
                let can_remove = filter_count > 1;
                if ui
                    .add_enabled(
                        can_remove,
                        egui::Button::new("×").min_size(Vec2::splat(22.0)),
                    )
                    .clicked()
                {
                    remove_index = Some(index);
                }
            });
            if let Some(step) = open_popup_for {
                qb.focus = true;
                qb_open_popup(&tab.builder, qb, index, step, &columns);
            }
            if click_value {
                qb.focus = true;
                qb.cursor = (index, BuilderStep::Value);
                qb.popup = None;
            }
        }
        if let Some(index) = remove_index {
            tab.builder.filters.remove(index);
            if qb.cursor.0 == index {
                qb.cursor = tab.builder.initial_step();
            } else if qb.cursor.0 > index {
                qb.cursor.0 -= 1;
            }
            qb.popup = None;
        }
            });
            let band_h = filters_resp.response.rect.height().max(24.0);
            ui.allocate_ui_with_layout(
                Vec2::new(add_w, band_h),
                Layout::bottom_up(Align::Center),
                |ui| {
                    if ui.add(egui::Button::new("+ Filtro")).clicked() {
                        qb.focus = true;
                        qb_add_filter(&mut tab.builder, qb);
                        qb_open_cursor_popup(tab, qb);
                    }
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(botonera_w, band_h),
                Layout::bottom_up(Align::Min),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Límite").size(11.0).color(p.muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut tab.builder.limit).desired_width(72.0),
                        );
                        let sql_label = if tab.builder.show_sql {
                            "Ocultar SQL"
                        } else {
                            "Ver SQL"
                        };
                        if ui.add(egui::Button::new(sql_label)).clicked() {
                            tab.builder.show_sql = !tab.builder.show_sql;
                        }
                        if ui.add(egui::Button::new("Limpiar")).clicked() {
                            tab.builder = BuilderState::new();
                            if qb.focus {
                                qb.cursor = (0, BuilderStep::Column);
                                qb_open_cursor_popup(tab, qb);
                            }
                        }
                        let apply_btn = ui.add(
                            egui::Button::new(
                                RichText::new("Aplicar")
                                    .font(font(12.5))
                                    .color(Color32::WHITE),
                            )
                            .fill(p.accent)
                            .stroke(Stroke::new(1.0, p.accent)),
                        );
                        if apply_btn.clicked() {
                            apply = true;
                        }
                    });
                },
            );
        });

        if tab.builder.show_sql {
            ui.add_space(2.0);
            let preview = tab
                .builder
                .to_spec(&tab.database, &tab.table, &columns)
                .map(|spec| build_query(&spec).display);
            match preview {
                Ok(sql) => {
                    ui.add(
                        egui::Label::new(RichText::new(sql).font(mono(11.5)).color(p.text))
                            .selectable(true)
                            .wrap(),
                    );
                }
                Err(message) => {
                    ui.label(
                        RichText::new(format!("SQL: {message}"))
                            .size(11.0)
                            .color(p.error),
                    );
                }
            }
        }
        if let Some(error) = &tab.builder.error {
            ui.label(RichText::new(error).size(11.0).color(p.error));
        }
    });

    if !pending {
        qb_render_popup(ui, &p, tab, qb, &columns, &col_rects, &op_rects);
    }
    apply
}

/// Same strip, disabled, while no table is open.
fn builder_disabled_preview(ui: &mut Ui) {
    let p = palette();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("CONSTRUCTOR DE CONSULTA")
                .font(bold_font(10.0))
                .color(p.muted),
        );
    });
    ui.add_space(2.0);
    ui.add_enabled_ui(false, |ui| {
        ui.horizontal(|ui| {
            let mut column = String::new();
            let mut operator = "=".to_owned();
            let mut value = String::new();
            let mut join = "Y".to_owned();
            let mut limit = "200".to_owned();
            egui::ComboBox::from_id_salt("qb_column")
                .selected_text("Columna")
                .width(150.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut column, "—".to_owned(), "—");
                });
            egui::ComboBox::from_id_salt("qb_operator")
                .selected_text("=")
                .width(118.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut operator, "=".to_owned(), "=");
                });
            ui.add(
                egui::TextEdit::singleline(&mut value)
                    .desired_width(170.0)
                    .hint_text("Valor"),
            );
            egui::ComboBox::from_id_salt("qb_join")
                .selected_text("Y")
                .width(52.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut join, "Y".to_owned(), "Y");
                });
            ui.add(egui::Button::new("×").min_size(Vec2::splat(22.0)));
            ui.add_space(8.0);
            ui.label(RichText::new("Límite").size(11.0).color(p.muted));
            ui.add(egui::TextEdit::singleline(&mut limit).desired_width(72.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    egui::Button::new(
                        RichText::new("Aplicar")
                            .font(font(12.5))
                            .color(Color32::WHITE),
                    )
                    .fill(p.accent)
                    .stroke(Stroke::new(1.0, p.accent)),
                );
                ui.add(egui::Button::new("Ver SQL"));
            });
        });
    });
}

// ----- grid ----------------------------------------------------------------

fn format_count(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    out
}

fn text_width(ui: &Ui, text: &str, font_id: eframe::egui::FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font_id, Color32::BLACK)
        .size()
        .x
}

fn mono_char_width(ui: &Ui) -> f32 {
    ui.painter()
        .layout_no_wrap("0000000000".to_owned(), mono(12.0), Color32::BLACK)
        .size()
        .x
        / 10.0
}

fn cell_char_len(cell: CellRef<'_>, cap: usize) -> usize {
    match cell {
        CellRef::Null => 4,
        CellRef::Data(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => text.chars().take(cap).count(),
            Err(_) => String::from_utf8_lossy(bytes).chars().take(cap).count(),
        },
    }
}

fn centered_message(ui: &mut Ui, title: &str, detail: Option<&str>) {
    let p = palette();
    let area = ui.available_rect_before_wrap();
    let center = area.center();
    let painter = ui.painter();
    painter.text(
        Pos2::new(center.x, center.y - 8.0),
        Align2::CENTER_CENTER,
        title,
        bold_font(12.5),
        p.text,
    );
    if let Some(detail) = detail {
        painter.text(
            Pos2::new(center.x, center.y + 12.0),
            Align2::CENTER_CENTER,
            detail,
            font(11.5),
            p.error,
        );
    }
}

/// Row range that intersects the viewport (`viewport` is in content coordinates).
fn visible_rows(viewport: Rect, body_top: f32, row_count: usize) -> (usize, usize) {
    if row_count == 0 || viewport.max.y <= body_top {
        return (0, 0);
    }
    let first = ((viewport.min.y.max(body_top) - body_top) / GRID_ROW_H).floor() as usize;
    let last = (((viewport.max.y - body_top) / GRID_ROW_H).ceil() as usize + 1).min(row_count);
    let first = first.min(row_count);
    (first, last.max(first))
}

/// Column range that intersects the viewport. Column offsets are monotonic, so
/// both ends are a binary search: wide tables never touch off-screen columns.
#[cfg(test)]
fn visible_columns(col_offsets: &[f32], viewport: Rect) -> (usize, usize) {
    if col_offsets.len() < 2 {
        return (0, 0);
    }
    let column_count = col_offsets.len() - 1;
    let x_min = (viewport.min.x - GRID_ROWNUM_W).max(0.0);
    let x_max = (viewport.max.x - GRID_ROWNUM_W).max(0.0);
    let first = col_offsets
        .partition_point(|&offset| offset <= x_min)
        .saturating_sub(1);
    let last = col_offsets
        .partition_point(|&offset| offset < x_max)
        .min(column_count);
    (first.min(last), last)
}

/// Column under `x` (content coordinates relative to the first data column).
fn col_index_at(col_offsets: &[f32], x: f32) -> Option<usize> {
    let count = col_offsets.len().checked_sub(1)?;
    if count == 0 || x < 0.0 || x >= col_offsets[count] {
        return None;
    }
    let index = col_offsets
        .partition_point(|&offset| offset <= x)
        .saturating_sub(1);
    (index < count).then_some(index)
}

/// Normalizes the visual order against the current data columns: drops names
/// that disappeared, appends new ones, keeps pinned columns as a prefix and
/// rebuilds the visual mapping and cumulative offsets.
fn normalize_visual(grid: &mut GridCache, data: &DataSet) {
    let columns = data.columns();
    let has = |name: &str| columns.iter().any(|c| c.name() == name);
    grid.pinned.retain(|name| has(name));
    let mut names: Vec<String> = grid
        .visual_names
        .iter()
        .filter(|name| has(name))
        .cloned()
        .collect();
    for column in columns {
        if !names.iter().any(|name| name == column.name()) {
            names.push(column.name().to_string());
        }
    }
    let (pinned, unpinned): (Vec<String>, Vec<String>) = names
        .into_iter()
        .partition(|name| grid.pinned.contains(name));
    grid.visual_names = pinned.into_iter().chain(unpinned).collect();
    rebuild_visual(grid, data);
}

fn rebuild_visual(grid: &mut GridCache, data: &DataSet) {
    let columns = data.columns();
    let mut vis_order: Vec<usize> = grid
        .visual_names
        .iter()
        .filter_map(|name| columns.iter().position(|c| c.name() == name))
        .collect();
    if vis_order.len() != columns.len() {
        grid.visual_names = columns.iter().map(|c| c.name().to_string()).collect();
        vis_order = (0..columns.len()).collect();
    }
    grid.col_pos = vec![0; columns.len()];
    for (v, &c) in vis_order.iter().enumerate() {
        grid.col_pos[c] = v;
    }
    grid.vis_order = vis_order;
    grid.pinned_count = grid
        .visual_names
        .iter()
        .take_while(|name| grid.pinned.contains(*name))
        .count();
    let mut offsets = Vec::with_capacity(columns.len() + 1);
    offsets.push(0.0);
    let mut x = 0.0;
    for &c in &grid.vis_order {
        x += grid.widths.get(c).copied().unwrap_or(0.0);
        offsets.push(x);
    }
    grid.col_offsets = offsets;
}

fn grid_pin_column(grid: &mut GridCache, data: &DataSet, name: &str) {
    if grid.pinned.contains(name) {
        return;
    }
    grid.pinned.insert(name.to_string());
    grid.visual_names.retain(|n| n != name);
    grid.visual_names.push(name.to_string());
    normalize_visual(grid, data);
}

fn grid_unpin_column(grid: &mut GridCache, data: &DataSet, name: &str) {
    if !grid.pinned.remove(name) {
        return;
    }
    grid.visual_names.retain(|n| n != name);
    let pinned_n = grid
        .visual_names
        .iter()
        .filter(|n| grid.pinned.contains(*n))
        .count();
    let pos = pinned_n.min(grid.visual_names.len());
    grid.visual_names.insert(pos, name.to_string());
    normalize_visual(grid, data);
}

/// Moves one column within its own group (pinned or unpinned). Crossing the
/// pinned boundary is not allowed. Returns true when the order changed.
fn grid_move_column(grid: &mut GridCache, data: &DataSet, name: &str, target_slot: usize) -> bool {
    let is_pinned = grid.pinned.contains(name);
    let group_start = if is_pinned { 0 } else { grid.pinned_count };
    let group_end = if is_pinned {
        grid.pinned_count
    } else {
        grid.visual_names.len()
    };
    let Some(pos) = grid.visual_names.iter().position(|n| n == name) else {
        return false;
    };
    if pos < group_start || pos >= group_end {
        return false;
    }
    let mut group: Vec<String> = grid.visual_names[group_start..group_end].to_vec();
    let from = pos - group_start;
    let before = group.clone();
    group.remove(from);
    let slot = target_slot.min(group.len());
    group.insert(slot, name.to_string());
    if group == before {
        return false;
    }
    for (dst, src) in grid.visual_names[group_start..group_end]
        .iter_mut()
        .zip(group)
    {
        *dst = src;
    }
    rebuild_visual(grid, data);
    true
}

fn prepare_grid_layout(ui: &Ui, data: &DataSet, cache: &mut GridCache) {
    let header_font = bold_font(11.5);
    let char_w = mono_char_width(ui);
    let sample_rows = data.row_count().min(WIDTH_SAMPLE_ROWS);
    let mut widths = Vec::with_capacity(data.columns().len());
    let mut header_galleys = Vec::with_capacity(data.columns().len());
    for column in data.columns().iter() {
        // Sizing samples a bounded number of rows: a million-row table must
        // not pay an O(rows) pass just to open.
        let mut max_chars = 0usize;
        for row in 0..sample_rows {
            max_chars = max_chars.max(cell_char_len(column.cell(row), 48));
            if max_chars >= 48 {
                break;
            }
        }
        let header_w = text_width(ui, column.name(), header_font.clone());
        let auto = (header_w.max(max_chars as f32 * char_w) + 18.0).clamp(84.0, 360.0);
        let width = cache.custom.get(column.name()).copied().unwrap_or(auto);
        widths.push(width);
        header_galleys.push(layout_header_galley(ui.painter(), column.name(), width));
    }
    cache.widths = widths;
    cache.header_galleys = header_galleys;
    cache.char_w = char_w;
    cache.cells.clear();
    cache.order.clear();
    normalize_visual(cache, data);
}

/// Header galley clipped to the column width (used on layout and resize).
fn layout_header_galley(painter: &Painter, name: &str, width: f32) -> Arc<Galley> {
    let p = palette();
    let mut job = LayoutJob::simple_singleline(name.to_owned(), bold_font(11.5), p.text);
    job.wrap.max_width = (width - 12.0).max(8.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    painter.layout_job(job)
}

/// Fits `text` into `max_chars`, ending with `…` when it was cut. Only the
/// first `max_chars + 1` characters are touched, so huge cells stay cheap.
fn fit_text(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().take(max_chars + 1).count() > max_chars {
        out.pop();
        out.push('…');
    }
    out
}

/// Laid-out galley for one cell, cached by (row, col) in a bounded map. Text is
/// pre-truncated to what fits the column, so shaping never handles huge cells.
fn cell_galley(
    painter: &Painter,
    cells: &mut HashMap<(u32, u32), Arc<Galley>>,
    order: &mut VecDeque<(u32, u32)>,
    char_w: f32,
    data: &DataSet,
    row: usize,
    col: usize,
    width: f32,
) -> Arc<Galley> {
    let key = (row as u32, col as u32);
    if let Some(cached) = cells.get(&key) {
        return cached.clone();
    }
    let p = palette();
    let column = &data.columns()[col];
    let (text, color, italic) = match column.cell(row) {
        CellRef::Null => ("NULL".to_owned(), p.muted, true),
        CellRef::Data(bytes) => {
            let raw = String::from_utf8_lossy(bytes);
            let max_chars = (((width - 12.0) / char_w).floor() as usize).max(1);
            let text = fit_text(&raw, max_chars);
            (text, p.text, false)
        }
    };
    let mut job = LayoutJob::simple_singleline(text, mono(12.0), color);
    job.wrap.max_width = (width - 12.0).max(8.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    if italic
        && let Some(section) = job.sections.first_mut()
    {
        section.format.italics = true;
    }
    let galley = painter.layout_job(job);
    cells.insert(key, galley.clone());
    order.push_back(key);
    while cells.len() > CELL_CACHE_CAP {
        let Some(oldest) = order.pop_front() else {
            break;
        };
        cells.remove(&oldest);
    }
    galley
}

/// Header triangle click: sort by that column ascending, or flip the
/// direction when it is already the sorted column.
/// Header triangle click: the default is ascending, so the first click
/// inverts it to descending; further clicks flip the direction.
fn apply_header_sort(builder: &mut BuilderState, column: &str) {
    if builder.order_column.as_deref() == Some(column) {
        builder.order_dir = match builder.order_dir {
            SortDir::Asc => SortDir::Desc,
            SortDir::Desc => SortDir::Asc,
        };
    } else {
        builder.order_column = Some(column.to_string());
        builder.order_dir = SortDir::Desc;
    }
}

/// Starts in-place editing of a cell, or reports why it is read-only.
fn begin_cell_edit(
    data: &DataSet,
    row: usize,
    col: usize,
    editable: &Result<Vec<String>, String>,
    pending_update: bool,
    edit: &mut Option<CellEdit>,
    outcome: &mut GridOutcome,
) {
    if pending_update {
        return;
    }
    if let Err(reason) = editable {
        outcome.message = Some(format!("Edición deshabilitada: {reason}"));
        return;
    }
    if row >= data.row_count() || col >= data.columns().len() {
        return;
    }
    let (original, was_null) = match data.cell(row, col) {
        CellRef::Null => (String::new(), true),
        CellRef::Data(bytes) => (String::from_utf8_lossy(bytes).into_owned(), false),
    };
    *edit = Some(CellEdit {
        row,
        col,
        buffer: original.clone(),
        was_null,
        original,
        select_all: true,
    });
}

/// Columns that identify a row in the UPDATE. The worker supplies the primary
/// key, a NOT NULL unique index, or the comparable columns; an empty list is
/// only a defensive fallback to every column.
fn row_identity_columns(data: &DataSet, pk_cols: &[String]) -> Vec<String> {
    if pk_cols.is_empty() {
        data.columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect()
    } else {
        pk_cols.to_vec()
    }
}

/// Turns the editor contents into an UPDATE request, validating the value.
fn commit_cell_edit(
    current: &CellEdit,
    data: &DataSet,
    editable: &Result<Vec<String>, String>,
    edit_id: egui::Id,
    ui: &Ui,
) -> Result<Option<CellUpdate>, String> {
    let column = data
        .columns()
        .get(current.col)
        .ok_or_else(|| "Columna inválida.".to_string())?;
    if (current.was_null && current.buffer.is_empty())
        || (!current.was_null && current.buffer == current.original)
    {
        ui.memory_mut(|m| m.surrender_focus(edit_id));
        return Ok(None);
    }
    if column.is_numeric()
        && !current.buffer.is_empty()
        && current.buffer.trim().parse::<f64>().is_err()
    {
        return Err(format!(
            "Valor numérico no válido para «{}».",
            column.name()
        ));
    }
    let pk_cols = editable
        .as_ref()
        .map_err(|reason| format!("Edición deshabilitada: {reason}"))?;
    let identity = row_identity_columns(data, pk_cols);
    let mut pk = Vec::with_capacity(identity.len());
    for name in identity {
        let pk_col = data
            .columns()
            .iter()
            .position(|c| c.name() == &name)
            .ok_or_else(|| format!("No se encontró la columna «{name}» en el resultado."))?;
        let value = match data.cell(current.row, pk_col) {
            CellRef::Null => None,
            CellRef::Data(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        };
        pk.push((name, value));
    }
    ui.memory_mut(|m| m.surrender_focus(edit_id));
    let null = current.was_null && current.buffer.is_empty();
    let value = if null {
        None
    } else {
        Some(current.buffer.clone())
    };
    Ok(Some(CellUpdate {
        row: current.row,
        col: current.col,
        column: column.name().to_string(),
        pk,
        value,
    }))
}

/// Status text for the loaded rows: "N filas cargadas" while more pages
/// exist, "N filas (fin)" once the last page was reached.
fn loaded_status(table: &str, rows: usize, has_more: bool) -> String {
    let suffix = if has_more { "cargadas" } else { "(fin)" };
    format!("«{table}» · {} filas {suffix}", format_count(rows))
}

/// Scroll delta for a drag-selection pointer outside the visible grid body.
/// `top` is the first body row (below the header); outside distance accelerates
/// both axes independently.
fn drag_auto_scroll_delta(
    pointer: Pos2,
    top: f32,
    bottom: f32,
    left: f32,
    right: f32,
    dt: f32,
) -> Vec2 {
    let speed = |outside: f32| (DRAG_SCROLL_MIN + outside * DRAG_SCROLL_GAIN).min(DRAG_SCROLL_MAX);
    let mut delta = Vec2::ZERO;
    if pointer.y < top {
        delta.y = -speed(top - pointer.y) * dt;
    } else if pointer.y > bottom {
        delta.y = speed(pointer.y - bottom) * dt;
    }
    if pointer.x < left {
        delta.x = -speed(left - pointer.x) * dt;
    } else if pointer.x > right {
        delta.x = speed(pointer.x - right) * dt;
    }
    delta
}

/// Whether the viewport is close enough to the loaded rows' end to fetch the
/// next page.
fn is_near_end(scroll_y: f32, view_h: f32, row_count: usize, prefetch: usize) -> bool {
    if row_count == 0 {
        return false;
    }
    let view_h = view_h.max(GRID_ROW_H);
    let last_visible = (((scroll_y + view_h) / GRID_ROW_H).floor() as usize).min(row_count - 1);
    row_count - (last_visible + 1) <= prefetch
}

fn selected_cell_coords(
    data: &DataSet,
    grid: &GridCache,
    selection: Option<Selection>,
) -> Vec<(usize, usize)> {
    let row_count = data.row_count();
    let n_cols = grid.vis_order.len();
    if row_count == 0 || n_cols == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    match selection {
        Some(Selection::Cells {
            anchor_row,
            anchor_col,
            focus_row,
            focus_col,
        }) => {
            let r0 = anchor_row.min(focus_row).min(row_count - 1);
            let r1 = anchor_row.max(focus_row).min(row_count - 1);
            let c0 = anchor_col.min(focus_col).min(n_cols - 1);
            let c1 = anchor_col.max(focus_col).min(n_cols - 1);
            for r in r0..=r1 {
                for v in c0..=c1 {
                    if let Some(&data_col) = grid.vis_order.get(v) {
                        out.push((r, data_col));
                    }
                }
            }
        }
        Some(Selection::Rows { anchor, focus }) => {
            let r0 = anchor.min(focus).min(row_count - 1);
            let r1 = anchor.max(focus).min(row_count - 1);
            for r in r0..=r1 {
                for &data_col in &grid.vis_order {
                    out.push((r, data_col));
                }
            }
        }
        None => {}
    }
    out
}


/// Clipboard text for the selected cells: rows separated by newlines, cells
/// by tabs, NULLs as empty fields.
fn selected_cells_tsv(
    data: &DataSet,
    grid: &GridCache,
    selection: Option<Selection>,
) -> Option<String> {
    let coords = selected_cell_coords(data, grid, selection);
    if coords.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut last_row: Option<usize> = None;
    for (row, col) in coords {
        match last_row {
            Some(prev) if prev != row => out.push('\n'),
            Some(_) => out.push('\t'),
            None => {}
        }
        if let CellRef::Data(bytes) = data.cell(row, col) {
            out.push_str(&String::from_utf8_lossy(bytes));
        }
        last_row = Some(row);
    }
    Some(out)
}

/// Scrolls just enough to keep a cell visible after keyboard navigation.
fn scroll_cell_into_view(
    scroll: &mut Vec2,
    grid: &GridCache,
    grid_rect: Rect,
    row: usize,
    visual_col: Option<usize>,
    max_offset: Vec2,
    ppp: f32,
) {
    let row_h = GRID_ROW_H;
    let visible_rows = (((grid_rect.height() - GRID_HEADER_H) / row_h).floor() as usize).max(1);
    let first_row = (scroll.y / row_h).round().max(0.0) as usize;
    if row < first_row {
        scroll.y = row as f32 * row_h;
    } else if row >= first_row + visible_rows {
        scroll.y = (row + 1 - visible_rows) as f32 * row_h;
    }
    scroll.y = ((scroll.y / row_h).round() * row_h).clamp(0.0, max_offset.y);
    let Some(v) = visual_col else {
        return;
    };
    let pinned_count = grid.pinned_count.min(grid.vis_order.len());
    if v < pinned_count {
        return;
    }
    let (_, gutter_right) = pinned_gutter_edges(grid_rect.left(), ppp);
    let pinned_w = grid.col_offsets.get(pinned_count).copied().unwrap_or(0.0);
    let pane_left = gutter_right + pinned_w;
    let pane_width = (grid_rect.right() - pane_left).max(1.0);
    let inner_offset = grid.col_offsets.get(v).copied().unwrap_or(0.0) - pinned_w;
    let w = grid_col_width(grid, v);
    if inner_offset < scroll.x {
        scroll.x = inner_offset;
    } else if inner_offset + w - scroll.x > pane_width {
        scroll.x = if w >= pane_width {
            inner_offset
        } else {
            inner_offset + w - pane_width
        };
    }
    scroll.x = scroll.x.clamp(0.0, max_offset.x);
}

/// Starts multi-cell editing for a multi-cell selection; false when the
/// selection has zero or one cell (single-cell editing handles that).
fn try_begin_multi_edit(
    data: &DataSet,
    grid: &GridCache,
    selection: Option<Selection>,
    editable: &Result<Vec<String>, String>,
    pending_update: bool,
    edit: &mut Option<CellEdit>,
    multi: &mut Option<MultiEdit>,
    outcome: &mut GridOutcome,
    now: f64,
) -> bool {
    if pending_update {
        return true;
    }
    let coords = selected_cell_coords(data, grid, selection);
    if coords.len() <= 1 {
        return false;
    }
    if let Err(reason) = editable {
        outcome.message = Some(format!("Edición deshabilitada: {reason}"));
        return true;
    }
    let mut editors = Vec::with_capacity(coords.len());
    for (row, col) in coords {
        let (original, was_null) = match data.cell(row, col) {
            CellRef::Null => (String::new(), true),
            CellRef::Data(bytes) => (String::from_utf8_lossy(bytes).into_owned(), false),
        };
        let buffer: Vec<char> = original.chars().collect();
        let len = buffer.len();
        editors.push(CellEditState {
            row,
            col,
            buffer,
            original,
            was_null,
            anchor: 0,
            cursor: len,
        });
    }
    *edit = None;
    *multi = Some(MultiEdit {
        editors,
        last_activity: now,
    });
    true
}

fn multi_delete_selection(ed: &mut CellEditState) -> bool {
    let (a, b) = if ed.anchor <= ed.cursor {
        (ed.anchor, ed.cursor)
    } else {
        (ed.cursor, ed.anchor)
    };
    if a != b {
        ed.buffer.drain(a..b);
        ed.anchor = a;
        ed.cursor = a;
        true
    } else {
        false
    }
}

fn multi_insert(ed: &mut CellEditState, text: &str) {
    multi_delete_selection(ed);
    let mut at = ed.cursor.min(ed.buffer.len());
    for ch in text.chars() {
        ed.buffer.insert(at, ch);
        at += 1;
    }
    ed.cursor = at;
    ed.anchor = at;
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn word_left(buffer: &[char], from: usize) -> usize {
    let mut i = from.min(buffer.len());
    while i > 0 && !is_word_char(buffer[i - 1]) {
        i -= 1;
    }
    while i > 0 && is_word_char(buffer[i - 1]) {
        i -= 1;
    }
    i
}

fn word_right(buffer: &[char], from: usize) -> usize {
    let n = buffer.len();
    let mut i = from.min(n);
    while i < n && !is_word_char(buffer[i]) {
        i += 1;
    }
    while i < n && is_word_char(buffer[i]) {
        i += 1;
    }
    i
}

/// Consumes one arrow press: (direction -1/+1, extend = Shift, word = Ctrl).
fn take_arrow(ui: &Ui) -> Option<(i8, bool, bool)> {
    let ctrl_shift = egui::Modifiers::CTRL.plus(egui::Modifiers::SHIFT);
    let ctrl = egui::Modifiers::CTRL;
    let shift = egui::Modifiers::SHIFT;
    let none = egui::Modifiers::NONE;
    for (mods, extend, word) in [
        (ctrl_shift, true, true),
        (ctrl, false, true),
        (shift, true, false),
        (none, false, false),
    ] {
        for (key, dir) in [
            (egui::Key::ArrowLeft, -1i8),
            (egui::Key::ArrowRight, 1i8),
        ] {
            if ui.input_mut(|i| i.consume_key(mods, key)) {
                return Some((dir, extend, word));
            }
        }
    }
    None
}

/// Consumes one Home/End press: (direction -1/+1, extend = Shift).
fn take_edge(ui: &Ui) -> Option<(i8, bool)> {
    let ctrl_shift = egui::Modifiers::CTRL.plus(egui::Modifiers::SHIFT);
    let ctrl = egui::Modifiers::CTRL;
    let shift = egui::Modifiers::SHIFT;
    let none = egui::Modifiers::NONE;
    for (mods, extend) in [
        (ctrl_shift, true),
        (ctrl, false),
        (shift, true),
        (none, false),
    ] {
        for (key, dir) in [(egui::Key::Home, -1i8), (egui::Key::End, 1i8)] {
            if ui.input_mut(|i| i.consume_key(mods, key)) {
                return Some((dir, extend));
            }
        }
    }
    None
}

/// Keyboard driver for multi-cell editing: typing, Backspace/Delete, arrows,
/// Home/End, Ctrl+A and modifier variants apply to every editor at once;
/// Enter commits all, Esc cancels all, Up/Down do not change cells.
fn handle_multi_edit_keys(
    ui: &Ui,
    data: &DataSet,
    editable: &Result<Vec<String>, String>,
    multi: &mut Option<MultiEdit>,
    pending_update: &mut bool,
    outcome: &mut GridOutcome,
) {
    if multi.is_none() {
        return;
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        *multi = None;
        return;
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
        let mut errors: Vec<String> = Vec::new();
        let mut updates: Vec<(bool, CellUpdate)> = Vec::new();
        let pk_cols = editable.as_ref().cloned().unwrap_or_default();
        let identity_cols = row_identity_columns(data, &pk_cols);
        {
            let state = multi.as_ref().unwrap();
            for ed in &state.editors {
                let null = ed.was_null && ed.buffer.is_empty();
                let text: String = ed.buffer.iter().collect();
                let unchanged = (ed.was_null && ed.buffer.is_empty())
                    || (!ed.was_null && text == ed.original);
                if unchanged {
                    continue;
                }
                let Some(column) = data.columns().get(ed.col) else {
                    continue;
                };
                if column.is_numeric()
                    && !ed.buffer.is_empty()
                    && text.trim().parse::<f64>().is_err()
                {
                    errors.push(format!("fila {} · «{}»", ed.row + 1, column.name()));
                    continue;
                }
                let mut pk = Vec::with_capacity(identity_cols.len());
                let mut pk_ok = true;
                for name in &identity_cols {
                    let Some(pk_col) = data.columns().iter().position(|c| c.name() == name) else {
                        errors.push(format!("no se encontró la columna «{name}»"));
                        pk_ok = false;
                        break;
                    };
                    let value = match data.cell(ed.row, pk_col) {
                        CellRef::Null => None,
                        CellRef::Data(bytes) => {
                            Some(String::from_utf8_lossy(bytes).into_owned())
                        }
                    };
                    pk.push((name.clone(), value));
                }
                if !pk_ok {
                    continue;
                }
                let value = if null { None } else { Some(text) };
                let is_pk_col = pk_cols.iter().any(|n| n == column.name());
                updates.push((
                    is_pk_col,
                    CellUpdate {
                        row: ed.row,
                        col: ed.col,
                        column: column.name().to_string(),
                        pk,
                        value,
                    },
                ));
            }
        }
        if !errors.is_empty() {
            let shown = errors.iter().take(3).cloned().collect::<Vec<_>>().join("; ");
            outcome.message = Some(format!("Valores no válidos: {shown}"));
            return;
        }
        *multi = None;
        if updates.is_empty() {
            return;
        }
        // Non-PK columns first so changing a PK in the same row doesn't break
        // the WHERE clause of the other writes.
        updates.sort_by_key(|(is_pk, _)| *is_pk);
        *pending_update = true;
        outcome.batch_update = Some(updates.into_iter().map(|(_, u)| u).collect());
        return;
    }
    let state = multi.as_mut().unwrap();
    let mut typed = String::new();
    ui.input_mut(|i| {
        i.events.retain(|e| {
            if let egui::Event::Text(t) = e {
                if !t.chars().any(|c| c.is_control()) {
                    typed.push_str(t);
                    return false;
                }
            }
            true
        });
    });
    if !typed.is_empty() {
        state.last_activity = ui.input(|i| i.time);
        for ed in &mut state.editors {
            multi_insert(ed, &typed);
        }
        return;
    }
    let backspace = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Backspace));
    let delete = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Delete));
    if backspace || delete {
        state.last_activity = ui.input(|i| i.time);
        for ed in &mut state.editors {
            if multi_delete_selection(ed) {
                continue;
            }
            if backspace {
                if ed.cursor > 0 {
                    ed.cursor -= 1;
                    ed.buffer.remove(ed.cursor);
                    ed.anchor = ed.cursor;
                }
            } else if ed.cursor < ed.buffer.len() {
                ed.buffer.remove(ed.cursor);
                ed.anchor = ed.cursor;
            }
        }
        return;
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::A)) {
        state.last_activity = ui.input(|i| i.time);
        for ed in &mut state.editors {
            ed.anchor = 0;
            ed.cursor = ed.buffer.len();
        }
        return;
    }
    if let Some((dir, extend)) = take_edge(ui) {
        state.last_activity = ui.input(|i| i.time);
        for ed in &mut state.editors {
            let edge = if dir < 0 { 0 } else { ed.buffer.len() };
            ed.cursor = edge;
            if !extend {
                ed.anchor = edge;
            }
        }
        return;
    }
    if let Some((dir, extend, word)) = take_arrow(ui) {
        state.last_activity = ui.input(|i| i.time);
        let left = dir < 0;
        for ed in &mut state.editors {
            if extend {
                ed.cursor = if word {
                    if left {
                        word_left(&ed.buffer, ed.cursor)
                    } else {
                        word_right(&ed.buffer, ed.cursor)
                    }
                } else if left {
                    ed.cursor.saturating_sub(1)
                } else {
                    (ed.cursor + 1).min(ed.buffer.len())
                };
            } else if ed.anchor != ed.cursor {
                let (a, b) = if ed.anchor <= ed.cursor {
                    (ed.anchor, ed.cursor)
                } else {
                    (ed.cursor, ed.anchor)
                };
                ed.cursor = if left { a } else { b };
                ed.anchor = ed.cursor;
            } else if word {
                ed.cursor = if left {
                    word_left(&ed.buffer, ed.cursor)
                } else {
                    word_right(&ed.buffer, ed.cursor)
                };
                ed.anchor = ed.cursor;
            } else if left {
                ed.cursor = ed.cursor.saturating_sub(1);
                ed.anchor = ed.cursor;
            } else {
                ed.cursor = (ed.cursor + 1).min(ed.buffer.len());
                ed.anchor = ed.cursor;
            }
        }
        return;
    }
    // Up/Down are swallowed while multi editing (cells do not change).
    let up = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
    let down = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
    let _ = (up, down);
}

/// Paints the grid for the active tab and reports messages/actions for it.
fn grid_col_width(grid: &GridCache, v: usize) -> f32 {
    grid.vis_order
        .get(v)
        .and_then(|&c| grid.widths.get(c))
        .copied()
        .unwrap_or(0.0)
}

fn grid_col_x(grid: &GridCache, v: usize, origin: Pos2, pinned_right: f32) -> f32 {
    if v < grid.pinned_count {
        pinned_right + grid.col_offsets.get(v).copied().unwrap_or(0.0)
    } else {
        origin.x + GRID_ROWNUM_W + grid.col_offsets.get(v).copied().unwrap_or(0.0)
    }
}

/// Visual column under screen x, honoring the frozen pane split.
fn grid_col_at(
    grid: &GridCache,
    pos: Pos2,
    origin: Pos2,
    pinned_right: f32,
    clip: Rect,
) -> Option<usize> {
    let n = grid.vis_order.len();
    let pinned_w = grid
        .col_offsets
        .get(grid.pinned_count)
        .copied()
        .unwrap_or(0.0);
    let pane_left = pinned_right + pinned_w;
    if pos.x < pinned_right || pos.x > clip.right() {
        return None;
    }
    if pos.x < pane_left {
        col_index_at(&grid.col_offsets, pos.x - pinned_right)
            .filter(|v| *v < grid.pinned_count)
    } else {
        let v = col_index_at(&grid.col_offsets, pos.x - origin.x - GRID_ROWNUM_W)?;
        (v >= grid.pinned_count && v < n).then_some(v)
    }
}

/// Insertion slot (within its own group) for a dragged header at `pos`.
fn reorder_slot(grid: &GridCache, src: usize, pos: Pos2, origin: Pos2, pinned_right: f32) -> usize {
    let is_pinned = src < grid.pinned_count;
    let gs = if is_pinned { 0 } else { grid.pinned_count };
    let ge = if is_pinned {
        grid.pinned_count
    } else {
        grid.vis_order.len()
    };
    let mut slot = 0;
    for v in gs..ge {
        if v == src {
            continue;
        }
        let cx = grid_col_x(grid, v, origin, pinned_right) + grid_col_width(grid, v) * 0.5;
        if cx < pos.x {
            slot += 1;
        }
    }
    slot
}

#[derive(Clone, Copy)]
enum HeaderMenu {
    Pin,
    Unpin,
    SortAsc,
    SortDesc,
}

fn paint_grid(ui: &mut Ui, tab: &mut TableTab) -> GridOutcome {
    let TableTab {
        id,
        data,
        grid,
        selection,
        scroll,
        builder,
        grid_focus,
        edit,
        multi_edit,
        editable,
        pending_update,
        pending,
        has_more,
        loading_more,
        ..
    } = tab;
    let id = *id;
    let mut outcome = GridOutcome::default();
    let Some(data) = data.as_ref() else {
        return outcome;
    };
    if grid.widths.len() != data.columns().len() {
        prepare_grid_layout(ui, data, grid);
    } else if grid.vis_order.len() != data.columns().len() {
        normalize_visual(grid, data);
    }
    let sort = builder
        .order_column
        .as_ref()
        .and_then(|name| data.columns().iter().position(|c| c.name() == name))
        .map(|col| (col, builder.order_dir));
    let edit_id = egui::Id::unique(("grid-edit", id));
    if edit.is_none() && ui.ctx().memory(|m| m.focused()) == Some(edit_id) {
        ui.ctx().memory_mut(|m| m.surrender_focus(edit_id));
    }
    // Editing keys handled before the widgets: Esc cancels, Enter commits.
    if edit.is_some() {
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            *edit = None;
            ui.memory_mut(|m| m.surrender_focus(edit_id));
        } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
            if let Some(current) = edit.take() {
                match commit_cell_edit(&current, data, editable, edit_id, ui) {
                    Ok(None) => {}
                    Ok(Some(update)) => {
                        *pending_update = true;
                        outcome.cell_update = Some(update);
                    }
                    Err(message) => {
                        *edit = Some(current);
                        outcome.message = Some(message);
                    }
                }
            }
        }
    } else if multi_edit.is_none()
        && *grid_focus
        && !*pending
        && !*pending_update
        && !ui.ctx().egui_wants_keyboard_input()
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
    {
        if let Some(sel) = *selection {
            if !try_begin_multi_edit(
                data,
                grid,
                Some(sel),
                editable,
                *pending_update,
                edit,
                multi_edit,
                &mut outcome,
                ui.input(|i| i.time),
            ) {
                if let Some((row, data_col)) =
                    selected_cell_coords(data, grid, Some(sel)).first().copied()
                {
                    begin_cell_edit(
                        data,
                        row,
                        data_col,
                        editable,
                        *pending_update,
                        edit,
                        &mut outcome,
                    );
                }
            }
        }
    }
    if multi_edit.is_some() {
        if let Some(focused) = ui.ctx().memory(|m| m.focused()) {
            ui.ctx().memory_mut(|m| m.surrender_focus(focused));
        }
        handle_multi_edit_keys(ui, data, editable, multi_edit, pending_update, &mut outcome);
    }
    let copy_shortcut = edit.is_none()
        && multi_edit.is_none()
        && *grid_focus
        && !ui.ctx().egui_wants_keyboard_input()
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::CTRL, egui::Key::C)
                || i.consume_key(egui::Modifiers::COMMAND, egui::Key::C)
        });
    if copy_shortcut && let Some(text) = selected_cells_tsv(data, grid, *selection) {
        ui.ctx().copy_text(text);
    }

    let row_count = data.row_count();
    let table_w = GRID_ROWNUM_W + grid.col_offsets.last().copied().unwrap_or(0.0);
    let total_w = table_w.max(ui.available_width());
    let grid_rect = ui.available_rect_before_wrap();
    // Pad the content bottom so the maximum scroll offset is a whole number of
    // rows: vertical scrolling moves by whole rows only and never leaves a row
    // half-clipped under the header.
    let rows_view_h = (grid_rect.height() - GRID_HEADER_H).max(0.0);
    let row_pad = if rows_view_h > 0.0 {
        rows_view_h % GRID_ROW_H
    } else {
        0.0
    };
    // shortcut: egui scroll offset is f32; ~1M rows (24M px) still scrolls row-accurately, switch to an own virtual scrollbar beyond that
    let total_h = (GRID_HEADER_H + row_count as f32 * GRID_ROW_H + row_pad).max(grid_rect.height());
    let interact_id = ui.scope_id().with(("grid-interact", id));
    let mut selection_changed = false;

    // Wheel scrolling is applied here instead of by ScrollArea.
    let content_size = Vec2::new(total_w, total_h.max(GRID_HEADER_H + 24.0));
    let max_offset = Vec2::new(
        (content_size.x - grid_rect.width()).max(0.0),
        (content_size.y - grid_rect.height()).max(0.0),
    );
    let pointer_primary_down = ui.input(|i| i.pointer.primary_down());
    if !pointer_primary_down {
        grid.dragging_select = false;
        grid.drag_scroll_y = 0.0;
    }
    let scroll_before_drag = *scroll;
    let mut auto_scrolling = false;
    if grid.dragging_select && pointer_primary_down {
        if let Some(pos) = ui.input(|i| i.pointer.latest_pos()) {
            let dt = ui.input(|i| i.stable_dt).clamp(0.001, 0.05);
            let delta = drag_auto_scroll_delta(
                pos,
                grid_rect.top() + GRID_HEADER_H,
                grid_rect.bottom(),
                grid_rect.left(),
                grid_rect.right(),
                dt,
            );
            if delta != Vec2::ZERO {
                auto_scrolling = true;
                scroll.x += delta.x;
                grid.drag_scroll_y += delta.y;
                let rows = (grid.drag_scroll_y / GRID_ROW_H).trunc() * GRID_ROW_H;
                if rows != 0.0 {
                    scroll.y += rows;
                    grid.drag_scroll_y -= rows;
                }
            }
        }
    }
    if ui.rect_contains_pointer(grid_rect) {
        let wheel = grid_wheel_delta(ui, grid_rect.height());
        if wheel != Vec2::ZERO {
            let next = *scroll - wheel;
            *scroll = Vec2::new(
                next.x.clamp(0.0, max_offset.x),
                next.y.clamp(0.0, max_offset.y),
            );
        }
        ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
    }
    scroll.x = scroll.x.clamp(0.0, max_offset.x);
    scroll.y = ((scroll.y / GRID_ROW_H).round() * GRID_ROW_H).clamp(0.0, max_offset.y);
    if auto_scrolling && *scroll != scroll_before_drag {
        ui.ctx().request_repaint();
    }

    let arrow = if edit.is_none()
        && multi_edit.is_none()
        && *grid_focus
        && selection.is_some()
        && !ui.ctx().egui_wants_keyboard_input()
    {
        let shifted = if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowLeft)) {
            Some((0isize, -1isize))
        } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowRight)) {
            Some((0isize, 1isize))
        } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowUp)) {
            Some((-1isize, 0isize))
        } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowDown)) {
            Some((1isize, 0isize))
        } else {
            None
        };
        let plain = if shifted.is_none() {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)) {
                Some((0isize, -1isize))
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)) {
                Some((0isize, 1isize))
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                Some((-1isize, 0isize))
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) {
                Some((1isize, 0isize))
            } else {
                None
            }
        } else {
            None
        };
        shifted
            .map(|(dr, dc)| (dr, dc, true))
            .or_else(|| plain.map(|(dr, dc)| (dr, dc, false)))
    } else {
        None
    };
    if let Some((dr, dc, extend)) = arrow
        && row_count > 0
        && !grid.vis_order.is_empty()
    {
        let ppp = ui.pixels_per_point();
        match *selection {
            Some(Selection::Cells {
                anchor_row,
                anchor_col,
                focus_row,
                focus_col,
            }) => {
                let nr = (focus_row as isize + dr)
                    .clamp(0, (row_count - 1) as isize) as usize;
                let nc = (focus_col as isize + dc)
                    .clamp(0, (grid.vis_order.len() - 1) as isize) as usize;
                *selection = Some(Selection::Cells {
                    anchor_row: if extend { anchor_row } else { nr },
                    anchor_col: if extend { anchor_col } else { nc },
                    focus_row: nr,
                    focus_col: nc,
                });
                selection_changed = true;
                scroll_cell_into_view(
                    scroll,
                    grid,
                    grid_rect,
                    nr,
                    Some(nc),
                    max_offset,
                    ppp,
                );
            }
            Some(Selection::Rows { anchor, focus }) if dr != 0 => {
                let nr = (focus as isize + dr)
                    .clamp(0, (row_count - 1) as isize) as usize;
                *selection = Some(Selection::Rows {
                    anchor: if extend { anchor } else { nr },
                    focus: nr,
                });
                selection_changed = true;
                scroll_cell_into_view(scroll, grid, grid_rect, nr, None, max_offset, ppp);
            }
            _ => {}
        }
    }

    if *has_more
        && !*loading_more
        && !*pending
        && !*pending_update
        && !outcome.apply_query
        && row_count > 0
        && (max_offset.y <= 0.0
            || is_near_end(scroll.y, rows_view_h, row_count, PREFETCH_ROWS))
    {
        outcome.load_more = true;
    }

    let out = ScrollArea::both()
        .auto_shrink([false, false])
        .scroll_source(egui::scroll_area::ScrollSource {
            mouse_wheel: false,
            ..Default::default()
        })
        .scroll_offset(*scroll)
        .id_salt(("grid", id))
        .show_viewport(ui, |ui, viewport| {
            let (_, content) =
                ui.allocate_space(Vec2::new(total_w, total_h.max(GRID_HEADER_H + 24.0)));
            let origin = content.min;
            let clip = ui.clip_rect();
            let ppp = ui.pixels_per_point();
            let header_strip = Rect::from_min_max(
                Pos2::new(clip.left(), clip.top()),
                Pos2::new(clip.right(), clip.top() + GRID_HEADER_H),
            );
            let pointer = ui.input(|i| i.pointer.latest_pos());
            let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
            let primary_down = ui.input(|i| i.pointer.primary_down());
            let ctrl_held = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
            let pinned_right_h = pinned_gutter_edges(clip.left(), ppp).1;
            let n_cols = data.columns().len();
            let pinned_count = grid.pinned_count.min(n_cols);
            let pinned_w = grid
                .col_offsets
                .get(pinned_count)
                .copied()
                .unwrap_or(0.0);
            let pane_left = pinned_right_h + pinned_w;
            if !primary_down {
                grid.header_press = false;
            }

            // Active resize drag.
            if let Some((data_col, start_x, start_w)) = grid.resize {
                if primary_down {
                    if let Some(pos) = pointer {
                        let new_w =
                            (start_w + (pos.x - start_x)).clamp(MIN_COL_WIDTH, MAX_COL_WIDTH);
                        if data_col < grid.widths.len()
                            && (new_w - grid.widths[data_col]).abs() > 0.01
                        {
                            grid.widths[data_col] = new_w;
                            rebuild_visual(grid, data);
                            if let Some(name) =
                                data.columns().get(data_col).map(|c| c.name().to_string())
                            {
                                grid.custom.insert(name, new_w);
                            }
                            if let Some(galley) = grid.header_galleys.get_mut(data_col) {
                                *galley = layout_header_galley(
                                    ui.painter(),
                                    data.columns()[data_col].name(),
                                    new_w,
                                );
                            }
                            grid.cells.clear();
                            grid.order.clear();
                        }
                        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    }
                } else {
                    grid.resize = None;
                }
            }
            // Active Ctrl+drag reorder: track pointer into a slot inside the
            // source's own group; on release apply the move.
            if let Some((src, _)) = grid.reorder {
                if primary_down {
                    if let Some(pos) = pointer {
                        let slot = reorder_slot(grid, src, pos, origin, pinned_right_h);
                        grid.reorder = Some((src, slot));
                    }
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                } else if let Some((src, slot)) = grid.reorder.take() {
                    if let Some(&data_col) = grid.vis_order.get(src) {
                        if let Some(name) =
                            data.columns().get(data_col).map(|c| c.name().to_string())
                        {
                            if grid_move_column(grid, data, &name, slot) {
                                *selection = None;
                                *edit = None;
                                ui.memory_mut(|m| m.surrender_focus(edit_id));
                            }
                        }
                    }
                }
            }
            // Header hover / primary press: resize grip, sort badge, Ctrl+drag.
            if grid.resize.is_none() && grid.reorder.is_none() {
                if let Some(pos) = pointer {
                    if header_strip.contains(pos) && pos.x >= pinned_right_h {
                        if let Some(v) = grid_col_at(grid, pos, origin, pinned_right_h, clip) {
                            let x = grid_col_x(grid, v, origin, pinned_right_h);
                            let right = x + grid_col_width(grid, v);
                            let data_col = grid.vis_order[v];
                            let on_grip = (pos.x - right).abs() <= 3.5;
                            let on_sort = pos.x >= right - 21.0 && pos.x <= right - 5.0;
                            if primary_pressed {
                                grid.header_press = true;
                            }
                            if on_grip {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                                if primary_pressed && data_col < grid.widths.len() {
                                    grid.resize = Some((data_col, pos.x, grid.widths[data_col]));
                                }
                            } else if on_sort {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                if primary_pressed && !*pending && !*pending_update {
                                    if let Some(name) =
                                        data.columns().get(data_col).map(|c| c.name().to_string())
                                    {
                                        apply_header_sort(builder, &name);
                                        if edit.is_some() {
                                            *edit = None;
                                            ui.memory_mut(|m| m.surrender_focus(edit_id));
                                        }
                                        outcome.apply_query = true;
                                    }
                                }
                            } else if primary_pressed
                                && ctrl_held
                                && !*pending
                                && !*pending_update
                            {
                                let slot = reorder_slot(grid, v, pos, origin, pinned_right_h);
                                grid.reorder = Some((v, slot));
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                            } else if primary_pressed && !ctrl_held {
                                // Plain click on the header selects the whole column.
                                if row_count > 0 {
                                    let last = row_count - 1;
                                    *selection = Some(Selection::Cells {
                                        anchor_row: 0,
                                        anchor_col: v,
                                        focus_row: last,
                                        focus_col: v,
                                    });
                                    selection_changed = true;
                                    *grid_focus = true;
                                }
                                if edit.is_some() {
                                    *edit = None;
                                    ui.memory_mut(|m| m.surrender_focus(edit_id));
                                }
                                *multi_edit = None;
                            }
                        }
                    }
                }
            }
            // Clicking outside the cell editor cancels the edit.
            if edit.is_some() && primary_pressed {
                if let Some(pos) = pointer {
                    let inside = edit.as_ref().is_some_and(|current| {
                        if current.col >= grid.widths.len() {
                            return false;
                        }
                        let v = grid.col_pos.get(current.col).copied().unwrap_or(0);
                        let x = grid_col_x(grid, v, origin, pinned_right_h);
                        let y = origin.y + GRID_HEADER_H + current.row as f32 * GRID_ROW_H;
                        Rect::from_min_size(
                            Pos2::new(x, y),
                            Vec2::new(grid.widths[current.col], GRID_ROW_H),
                        )
                        .contains(pos)
                    });
                    if !inside {
                        *edit = None;
                        ui.memory_mut(|m| m.surrender_focus(edit_id));
                    }
                }
            }
            if multi_edit.is_some() && primary_pressed {
                if let Some(pos) = pointer {
                    let clicked_cell = if pos.y >= origin.y + GRID_HEADER_H && pos.x >= pinned_right_h {
                        let row = ((pos.y - origin.y - GRID_HEADER_H) / GRID_ROW_H).floor() as usize;
                        grid_col_at(grid, pos, origin, pinned_right_h, clip)
                            .map(|v| (row, grid.vis_order[v]))
                    } else {
                        None
                    };
                    let inside = clicked_cell.is_some_and(|(row, col)| {
                        multi_edit.as_ref().is_some_and(|m| {
                            m.editors.iter().any(|e| e.row == row && e.col == col)
                        })
                    });
                    if !inside {
                        *multi_edit = None;
                    }
                }
            }

            if row_count > 0 {
                let body_rect = Rect::from_min_max(
                    Pos2::new(clip.left(), clip.top() + GRID_HEADER_H),
                    clip.max,
                );
                let response = ui.interact(body_rect, interact_id, Sense::click_and_drag());
                let (pinned_x, pinned_right) =
                    pinned_gutter_edges(clip.left(), ui.pixels_per_point());
                let hit = |grid: &GridCache, pos: Pos2| -> Option<Selection> {
                    let body_top = origin.y + GRID_HEADER_H;
                    if pos.y < body_top || pos.x < pinned_x {
                        return None;
                    }
                    let row = ((pos.y - body_top) / GRID_ROW_H).floor() as usize;
                    if row >= row_count {
                        return None;
                    }
                    if pos.x < pinned_right {
                        return Some(Selection::Rows {
                            anchor: row,
                            focus: row,
                        });
                    }
                    let col = grid_col_at(grid, pos, origin, pinned_right_h, clip)?;
                    Some(Selection::Cells {
                        anchor_row: row,
                        anchor_col: col,
                        focus_row: row,
                        focus_col: col,
                    })
                };

                let (primary_down, primary_pressed) = ui.input(|i| {
                    (i.pointer.primary_down(), i.pointer.primary_pressed())
                });
                let in_header = ui
                    .input(|i| i.pointer.latest_pos())
                    .is_some_and(|p| p.y < clip.top() + GRID_HEADER_H);
                if response.is_pointer_button_down_on() && primary_down {
                    if primary_pressed {
                        if !in_header {
                            grid.dragging_select = true;
                            grid.drag_scroll_y = 0.0;
                            if let Some(pos) = response.interact_pointer_pos() {
                                let shift = ui.input(|i| i.modifiers.shift);
                                *selection = clicked_selection(*selection, shift, hit(grid, pos));
                                selection_changed = true;
                                *grid_focus = true;
                            }
                        }
                    } else if !grid.header_press
                        && let (Some(pos), Some(current)) =
                            (ui.input(|i| i.pointer.latest_pos()), *selection)
                    {
                        let body_top = origin.y + GRID_HEADER_H;
                        let row = (((pos.y - body_top) / GRID_ROW_H).floor())
                            .clamp(0.0, (row_count - 1) as f32)
                            as usize;
                        let updated = match current {
                            Selection::Rows { anchor, .. } => Selection::Rows { anchor, focus: row },
                            Selection::Cells { anchor_row, anchor_col, .. } => {
                                let col = if n_cols == 0 {
                                    0
                                } else if pos.x < pane_left && pinned_count > 0 {
                                    let local = (pos.x - pinned_right).max(0.0);
                                    col_index_at(&grid.col_offsets, local)
                                        .unwrap_or(pinned_count - 1)
                                        .min(pinned_count - 1)
                                } else {
                                    let local_x = pos.x - origin.x - GRID_ROWNUM_W;
                                    let raw = grid
                                        .col_offsets
                                        .partition_point(|&offset| offset <= local_x)
                                        .saturating_sub(1);
                                    raw.max(pinned_count).min(n_cols - 1)
                                };
                                Selection::Cells {
                                    anchor_row,
                                    anchor_col,
                                    focus_row: row,
                                    focus_col: col,
                                }
                            }
                        };
                        if updated != current {
                            *selection = Some(updated);
                            selection_changed = true;
                        }
                    }
                } else if response.clicked() && !in_header {
                    if let Some(pos) = response.interact_pointer_pos() {
                        let shift = ui.input(|i| i.modifiers.shift);
                        *selection = clicked_selection(*selection, shift, hit(grid, pos));
                        selection_changed = true;
                        *grid_focus = true;
                    }
                }
                if response.double_clicked() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        if let Some(Selection::Cells {
                            focus_row,
                            focus_col,
                            ..
                        }) = hit(grid, pos)
                        {
                            *grid_focus = true;
                            if !*pending
                                && let Some(&data_col) = grid.vis_order.get(focus_col)
                            {
                                begin_cell_edit(
                                    data,
                                    focus_row,
                                    data_col,
                                    editable,
                                    *pending_update,
                                    edit,
                                    &mut outcome,
                                );
                            }
                        }
                    }
                }
                if response.secondary_clicked() {
                    *grid_focus = true;
                }
                if edit.is_none() && multi_edit.is_none() {
                    let cell_text = selected_cells_tsv(data, grid, *selection);
                    response.context_menu(|ui| {
                        if ui
                            .add_enabled(cell_text.is_some(), egui::Button::new("Copiar"))
                            .clicked()
                        {
                            if let Some(text) = cell_text.clone() {
                                ui.ctx().copy_text(text);
                            }
                            ui.close();
                        }
                    });
                }
            }

            // Visible visual columns for header context menus.
            let mut visible_v: Vec<usize> = (0..pinned_count).collect();
            if pinned_count < n_cols {
                let x_min = (pane_left - origin.x - GRID_ROWNUM_W).max(0.0);
                let x_max = (clip.right() - origin.x - GRID_ROWNUM_W).max(0.0);
                let first = grid
                    .col_offsets
                    .partition_point(|&o| o <= x_min)
                    .saturating_sub(1)
                    .max(pinned_count);
                let last = grid
                    .col_offsets
                    .partition_point(|&o| o < x_max)
                    .clamp(pinned_count, n_cols);
                visible_v.extend(first.min(last)..last);
            }
            // Header context menu (registered after the body so it wins the
            // secondary click): Fijar/Desfijar + sort actions.
            if grid.reorder.is_none() {
                let mut menu_action: Option<(HeaderMenu, usize)> = None;
                for &v in &visible_v {
                    let data_col = grid.vis_order[v];
                    let x = grid_col_x(grid, v, origin, pinned_right_h);
                    let w = grid_col_width(grid, v);
                    let rect = Rect::from_min_max(
                        Pos2::new(x, clip.top()),
                        Pos2::new(x + w, clip.top() + GRID_HEADER_H),
                    );
                    let rect = rect.intersect(clip_pane(
                        if v < pinned_count {
                            pinned_right_h
                        } else {
                            pane_left
                        },
                        if v < pinned_count {
                            pane_left
                        } else {
                            clip.right()
                        },
                        clip,
                    ));
                    if rect.width() < 2.0 || rect.height() < 2.0 {
                        continue;
                    }
                    let is_pinned = grid.pinned.contains(data.columns()[data_col].name());
                    let resp = ui.interact(
                        rect,
                        egui::Id::unique(("grid-hdr-menu", id, data_col)),
                        Sense::click(),
                    );
                    resp.context_menu(|ui| {
                        let label = if is_pinned {
                            "Desfijar columna"
                        } else {
                            "Fijar columna"
                        };
                        if ui.button(label).clicked() {
                            menu_action = Some((
                                if is_pinned {
                                    HeaderMenu::Unpin
                                } else {
                                    HeaderMenu::Pin
                                },
                                data_col,
                            ));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Ordenar ascendente").clicked() {
                            menu_action = Some((HeaderMenu::SortAsc, data_col));
                            ui.close();
                        }
                        if ui.button("Ordenar descendente").clicked() {
                            menu_action = Some((HeaderMenu::SortDesc, data_col));
                            ui.close();
                        }
                    });
                }
                if let Some((action, data_col)) = menu_action {
                    if let Some(name) = data.columns().get(data_col).map(|c| c.name().to_string())
                    {
                        match action {
                            HeaderMenu::Pin => {
                                grid_pin_column(grid, data, &name);
                                *selection = None;
                                *edit = None;
                                ui.memory_mut(|m| m.surrender_focus(edit_id));
                            }
                            HeaderMenu::Unpin => {
                                grid_unpin_column(grid, data, &name);
                                *selection = None;
                                *edit = None;
                                ui.memory_mut(|m| m.surrender_focus(edit_id));
                            }
                            HeaderMenu::SortAsc => {
                                if !*pending && !*pending_update {
                                    builder.order_column = Some(name);
                                    builder.order_dir = SortDir::Asc;
                                    outcome.apply_query = true;
                                }
                            }
                            HeaderMenu::SortDesc => {
                                if !*pending && !*pending_update {
                                    builder.order_column = Some(name);
                                    builder.order_dir = SortDir::Desc;
                                    outcome.apply_query = true;
                                }
                            }
                        }
                    }
                }
            }

            // Drop indicator geometry handed to the painter.
            let reorder_view = grid.reorder.map(|(src, slot)| {
                let is_pinned = src < grid.pinned_count;
                let gs = if is_pinned { 0 } else { grid.pinned_count };
                let ge = if is_pinned {
                    grid.pinned_count
                } else {
                    grid.vis_order.len()
                };
                let others: Vec<usize> = (gs..ge).filter(|v| *v != src).collect();
                let line_x = match others.get(slot) {
                    Some(&v) => Some(grid_col_x(grid, v, origin, pinned_right_h)),
                    None => others.last().map(|&v| {
                        grid_col_x(grid, v, origin, pinned_right_h) + grid_col_width(grid, v)
                    }),
                };
                (src, line_x)
            });
            paint_grid_content(
                ui,
                origin,
                viewport,
                data,
                grid,
                *selection,
                table_w,
                total_w,
                sort,
                reorder_view,
            );
            if let Some(current) = edit.as_mut() {
                if current.col < grid.widths.len() && current.row < data.row_count() {
                    let vpos = grid.col_pos.get(current.col).copied().unwrap_or(0);
                    let x = grid_col_x(grid, vpos, origin, pinned_right_h);
                    let y = origin.y + GRID_HEADER_H + current.row as f32 * GRID_ROW_H;
                    let rect = Rect::from_min_size(
                        Pos2::new(x, y),
                        Vec2::new(grid.widths[current.col].max(48.0), GRID_ROW_H),
                    );
                    let in_pane = if vpos < pinned_count {
                        rect.min.x >= pinned_right_h && rect.max.x <= pane_left + 0.5
                    } else {
                        rect.min.x >= pane_left - 0.5 && rect.min.x < clip.right()
                    };
                    if rect.intersects(clip)
                        && y >= clip.top() + GRID_HEADER_H
                        && in_pane
                    {
                        let focused = ui.ctx().memory(|m| m.focused()) == Some(edit_id);
                        if current.select_all {
                            let mut st =
                                egui::text_edit::TextEditState::load(ui.ctx(), edit_id)
                                    .unwrap_or_default();
                            st.cursor.set_char_range(Some(
                                egui::text::CCursorRange::select_all_str(&current.buffer),
                            ));
                            st.store(ui.ctx(), edit_id);
                            if focused {
                                current.select_all = false;
                            }
                        }
                        let resp = ui.put(
                            rect,
                            egui::TextEdit::singleline(&mut current.buffer)
                                .id(edit_id)
                                .font(mono(12.0))
                                .align(egui::Align2::LEFT_CENTER)
                                .frame(
                                    egui::Frame::NONE
                                        .fill(Color32::WHITE)
                                        .stroke(Stroke::new(1.5, palette().accent))
                                        .inner_margin(egui::Margin::symmetric(4, 2)),
                                ),
                        );
                        if !focused {
                            resp.request_focus();
                        }
                    }
                }
            }
            if let Some(state) = multi_edit.as_ref() {
                let p = palette();
                let painter_all = ui.painter();
                let cursor_style = ui.visuals().text_cursor.clone();
                let total = (cursor_style.on_duration + cursor_style.off_duration).max(0.001);
                let elapsed = (ui.input(|i| i.time) - state.last_activity).max(0.0) as f32;
                let phase = elapsed % total;
                let cursor_on = !cursor_style.blink || phase < cursor_style.on_duration;
                let window_focused = ui.input(|i| i.focused);
                if cursor_style.blink && window_focused {
                    ui.request_repaint_after_secs(if cursor_on {
                        cursor_style.on_duration - phase
                    } else {
                        total - phase
                    });
                }
                for ed in &state.editors {
                    if ed.row >= data.row_count() || ed.col >= grid.widths.len() {
                        continue;
                    }
                    let vpos = grid.col_pos.get(ed.col).copied().unwrap_or(0);
                    let x = grid_col_x(grid, vpos, origin, pinned_right_h);
                    let y = origin.y + GRID_HEADER_H + ed.row as f32 * GRID_ROW_H;
                    let w = grid.widths[ed.col];
                    let rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, GRID_ROW_H));
                    if !rect.intersects(clip) || y < clip.top() + GRID_HEADER_H {
                        continue;
                    }
                    let pane = if vpos < pinned_count {
                        Rect::from_min_max(
                            Pos2::new(pinned_right_h, clip.top()),
                            Pos2::new(pane_left, clip.bottom()),
                        )
                    } else {
                        Rect::from_min_max(
                            Pos2::new(pane_left, clip.top()),
                            Pos2::new(clip.right(), clip.bottom()),
                        )
                    };
                    let cell_clip = rect.intersect(pane).intersect(clip);
                    if cell_clip.width() <= 1.0 || cell_clip.height() <= 1.0 {
                        continue;
                    }
                    let cp = painter_all.with_clip_rect(cell_clip);
                    cp.rect_filled(rect, CornerRadius::ZERO, Color32::WHITE);
                    let text: String = ed.buffer.iter().collect();
                    let galley = painter_all.layout_no_wrap(text, mono(12.0), p.text);
                    let tx = rect.left() + 6.0;
                    let ty = rect.top() + (GRID_ROW_H - galley.size().y) * 0.5;
                    if ed.anchor != ed.cursor {
                        let (a, b) = if ed.anchor < ed.cursor {
                            (ed.anchor, ed.cursor)
                        } else {
                            (ed.cursor, ed.anchor)
                        };
                        let x0 = if a == 0 {
                            0.0
                        } else {
                            galley.pos_from_cursor(egui::text::CCursor::new(a)).min.x
                        };
                        let x1 = if b >= ed.buffer.len() {
                            galley.size().x
                        } else {
                            galley.pos_from_cursor(egui::text::CCursor::new(b)).min.x
                        };
                        cp.rect_filled(
                            Rect::from_min_max(
                                Pos2::new(tx + x0, ty),
                                Pos2::new(tx + x1, ty + galley.size().y),
                            ),
                            CornerRadius::ZERO,
                            p.selected,
                        );
                    }
                    cp.galley(Pos2::new(tx, ty), galley.clone(), p.text);
                    let cx = tx + if ed.cursor == 0 {
                        0.0
                    } else if ed.cursor >= ed.buffer.len() {
                        galley.size().x
                    } else {
                        galley.pos_from_cursor(egui::text::CCursor::new(ed.cursor)).min.x
                    };
                    if cursor_on && window_focused {
                        cp.vline(cx, ty..=(ty + galley.size().y), Stroke::new(1.5, p.text));
                    }
                    cp.rect_stroke(
                        rect,
                        CornerRadius::ZERO,
                        Stroke::new(1.5, p.accent),
                        StrokeKind::Inside,
                    );
                }
            }
        });
    *scroll = out.state.clamped_offset();

    if selection_changed && outcome.message.is_none() {
        outcome.message = selection_message(*selection, data.columns(), &grid.vis_order);
    }
    outcome
}


/// Mouse-wheel delta in content space (positive = content moves down/right), read
/// straight from this frame's raw events: line notches jump `WHEEL_SCROLL_STEP`
/// points, trackpad point deltas pass through, page deltas jump one viewport.
fn grid_wheel_delta(ui: &Ui, viewport_height: f32) -> Vec2 {
    ui.input(|i| {
        let mut delta = Vec2::ZERO;
        for event in &i.raw.events {
            let egui::Event::MouseWheel {
                unit,
                delta: d,
                modifiers,
                ..
            } = event
            else {
                continue;
            };
            let mut step = match unit {
                egui::MouseWheelUnit::Line => *d * WHEEL_SCROLL_STEP,
                egui::MouseWheelUnit::Point => *d,
                egui::MouseWheelUnit::Page => *d * viewport_height,
            };
            let horizontal = modifiers.shift && !modifiers.alt;
            let vertical = modifiers.alt && !modifiers.shift;
            if horizontal {
                step = Vec2::new(step.x + step.y, 0.0);
            } else if vertical {
                step = Vec2::new(0.0, step.x + step.y);
            }
            delta += step;
        }
        delta
    })
}

/// Next selection after a click at `clicked`, honouring shift-extend.
fn clicked_selection(
    current: Option<Selection>,
    shift: bool,
    clicked: Option<Selection>,
) -> Option<Selection> {
    match (clicked, shift, current) {
        (
            Some(Selection::Cells {
                focus_row,
                focus_col,
                ..
            }),
            true,
            Some(Selection::Cells {
                anchor_row,
                anchor_col,
                ..
            }),
        ) => Some(Selection::Cells {
            anchor_row,
            anchor_col,
            focus_row,
            focus_col,
        }),
        (Some(Selection::Rows { focus, .. }), true, Some(Selection::Rows { anchor, .. })) => {
            Some(Selection::Rows { anchor, focus })
        }
        (clicked, _, _) => clicked,
    }
}

fn selection_message(
    selection: Option<Selection>,
    columns: &[ColumnData],
    vis_order: &[usize],
) -> Option<String> {
    match selection {
        Some(Selection::Cells {
            focus_row,
            focus_col,
            ..
        }) => {
            let name = vis_order
                .get(focus_col)
                .and_then(|&data_col| columns.get(data_col))
                .map(|c| c.name())
                .unwrap_or("");
            Some(format!("Fila {} · columna «{name}»", focus_row + 1))
        }
        Some(Selection::Rows { focus: row, .. }) => Some(format!("Fila {}", row + 1)),
        None => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn snap_to_pixels(value: f32, pixels_per_point: f32) -> f32 {
    (value * pixels_per_point).round() / pixels_per_point
}

/// Screen-space left/right edges of the pinned row-number gutter. Anchored to the
/// viewport's left edge (not the scroll-shifted content origin) and snapped to the
/// physical pixel grid so it stays still while scrolling.
fn pinned_gutter_edges(viewport_left: f32, pixels_per_point: f32) -> (f32, f32) {
    let left = snap_to_pixels(viewport_left, pixels_per_point);
    let right = snap_to_pixels(viewport_left + GRID_ROWNUM_W, pixels_per_point);
    (left, right)
}

fn clip_pane(x0: f32, x1: f32, clip: Rect) -> Rect {
    let a = x0.max(clip.left());
    let b = x1.min(clip.right());
    if b <= a {
        Rect::NOTHING
    } else {
        Rect::from_min_max(Pos2::new(a, clip.top()), Pos2::new(b, clip.bottom()))
    }
}

fn paint_grid_content(
    ui: &Ui,
    origin: Pos2,
    viewport: Rect,
    data: &DataSet,
    grid: &mut GridCache,
    selection: Option<Selection>,
    table_w: f32,
    _total_w: f32,
    sort: Option<(usize, SortDir)>,
    reorder: Option<(usize, Option<f32>)>,
) {
    let p = palette();
    let GridCache {
        widths,
        col_offsets,
        header_galleys,
        char_w,
        cells,
        order,
        vis_order,
        pinned_count,
        ..
    } = grid;
    let widths: &[f32] = widths.as_slice();
    let col_offsets: &[f32] = col_offsets.as_slice();
    let header_galleys: &[Arc<Galley>] = header_galleys.as_slice();
    let vis_order: &[usize] = vis_order.as_slice();
    let pinned_count = *pinned_count;
    let char_w = *char_w;
    let columns = data.columns();
    let row_count = data.row_count();
    let n_cols = columns.len();
    let painter = ui.painter();
    let clip = ui.clip_rect();
    let ppp = painter.pixels_per_point();
    let (pinned_x, pinned_right) = pinned_gutter_edges(clip.left(), ppp);
    let gutter_left = pinned_x.min(clip.left());
    let pinned_w = col_offsets.get(pinned_count).copied().unwrap_or(0.0);
    let pane_left = pinned_right + pinned_w;
    let header_y = snap_to_pixels(clip.top(), ppp);
    let body_top = GRID_HEADER_H;
    let body_screen_top = origin.y + body_top;
    let body_h = row_count as f32 * GRID_ROW_H;
    let body_line_top = body_screen_top.max(clip.top());
    let body_line_bottom = clip.bottom();
    let width_v = |v: usize| widths[vis_order[v]];
    let x_v = |v: usize| -> f32 {
        if v < pinned_count {
            pinned_right + col_offsets[v]
        } else {
            origin.x + GRID_ROWNUM_W + col_offsets[v]
        }
    };
    let scroll_clip = clip_pane(pane_left, clip.right(), clip);
    let pinned_clip = clip_pane(pinned_right, pane_left, clip);
    let scroll_painter = painter.with_clip_rect(scroll_clip);
    let pinned_painter = painter.with_clip_rect(pinned_clip);

    let (first_row, last_row) = visible_rows(viewport, body_top, row_count);
    // Visible visual positions: all pinned columns plus the unpinned ones
    // intersecting the scrollable pane.
    let mut visible_v: Vec<usize> = (0..pinned_count).collect();
    if pinned_count < n_cols {
        let x_min = (pane_left - origin.x - GRID_ROWNUM_W).max(0.0);
        let x_max = (clip.right() - origin.x - GRID_ROWNUM_W).max(0.0);
        let first = col_offsets
            .partition_point(|&o| o <= x_min)
            .saturating_sub(1)
            .max(pinned_count);
        let last = col_offsets
            .partition_point(|&o| o < x_max)
            .clamp(pinned_count, n_cols);
        let first = first.min(last);
        visible_v.extend(first..last);
    }

    let sel_rows = selection.map(|s| s.row_range());
    let sel_cells = selection.and_then(|s| s.cell_range());
    let whole_rows = matches!(selection, Some(Selection::Rows { .. }));

    for row_ix in first_row..last_row {
        let y = body_screen_top + row_ix as f32 * GRID_ROW_H;
        let row_touched = sel_rows
            .map(|(first, last)| row_ix >= first && row_ix <= last)
            .unwrap_or(false);
        if whole_rows && row_touched {
            scroll_painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(scroll_clip.left(), y),
                    Vec2::new(scroll_clip.width(), GRID_ROW_H),
                ),
                CornerRadius::ZERO,
                p.selected,
            );
            if pinned_count > 0 {
                pinned_painter.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(pinned_right, y),
                        Vec2::new(pinned_w, GRID_ROW_H),
                    ),
                    CornerRadius::ZERO,
                    p.selected,
                );
            }
        } else if let Some((r0, r1, c0, c1)) = sel_cells {
            if row_ix >= r0 && row_ix <= r1 {
                // Selection columns are visual positions; clip each segment
                // to its pane.
                if c0 < pinned_count {
                    let v1 = c1.min(pinned_count - 1);
                    let x0 = pinned_right + col_offsets[c0];
                    let x1 = pinned_right + col_offsets[v1 + 1];
                    pinned_painter.rect_filled(
                        Rect::from_min_size(Pos2::new(x0, y), Vec2::new(x1 - x0, GRID_ROW_H)),
                        CornerRadius::ZERO,
                        p.selected,
                    );
                }
                if c1 >= pinned_count {
                    let v0 = c0.max(pinned_count);
                    let x0 = origin.x + GRID_ROWNUM_W + col_offsets[v0];
                    let x1 = origin.x + GRID_ROWNUM_W + col_offsets[c1 + 1];
                    scroll_painter.rect_filled(
                        Rect::from_min_size(Pos2::new(x0, y), Vec2::new(x1 - x0, GRID_ROW_H)),
                        CornerRadius::ZERO,
                        p.selected,
                    );
                }
            }
        }

        for &v in &visible_v {
            let col = vis_order[v];
            let column = &columns[col];
            let x = x_v(v);
            let width = width_v(v);
            if width <= 0.0 {
                continue;
            }
            let galley = cell_galley(painter, cells, order, char_w, data, row_ix, col, width);
            let size = galley.size();
            let tx = if column.is_numeric() {
                x + width - 6.0 - size.x
            } else {
                x + 6.0
            };
            let target = if v < pinned_count {
                &pinned_painter
            } else {
                &scroll_painter
            };
            target.galley(
                Pos2::new(tx, y + GRID_ROW_H * 0.5 - size.y * 0.5),
                galley,
                p.text,
            );
        }

        scroll_painter.hline(
            scroll_clip.left()..=scroll_clip.right(),
            y + GRID_ROW_H - 0.5,
            Stroke::new(1.0, p.border),
        );
        if pinned_count > 0 {
            pinned_painter.hline(
                pinned_right..=pane_left,
                y + GRID_ROW_H - 0.5,
                Stroke::new(1.0, p.border),
            );
        }
    }

    // Column separators span the visible body even below the last real row.
    if body_line_bottom > body_line_top {
        for &v in &visible_v {
            let x = x_v(v) + width_v(v);
            let target = if v < pinned_count {
                &pinned_painter
            } else {
                &scroll_painter
            };
            target.vline(
                x - 0.5,
                body_line_top..=body_line_bottom,
                Stroke::new(1.0, p.border),
            );
        }
        if pinned_count > 0 && pinned_w > 0.0 {
            painter.vline(
                pane_left - 0.5,
                body_line_top..=body_line_bottom,
                Stroke::new(1.0, p.border_strong),
            );
        }
    }

    // Cell under the pointer gets the accent outline (hover preview).
    if row_count > 0 && ui.rect_contains_pointer(clip) {
        if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
            if pos.y >= body_screen_top
                && pos.y < body_screen_top + body_h
                && pos.x >= pinned_right
            {
                let hover_v = if pos.x < pane_left {
                    col_index_at(col_offsets, pos.x - pinned_right)
                        .filter(|v| *v < pinned_count)
                } else {
                    col_index_at(col_offsets, pos.x - origin.x - GRID_ROWNUM_W)
                        .filter(|v| *v >= pinned_count)
                };
                if let Some(v) = hover_v {
                    let row = ((pos.y - body_screen_top) / GRID_ROW_H).floor() as usize;
                    if row < row_count {
                        let rect = Rect::from_min_size(
                            Pos2::new(x_v(v), body_screen_top + row as f32 * GRID_ROW_H),
                            Vec2::new(width_v(v), GRID_ROW_H),
                        );
                        let target = if v < pinned_count {
                            &pinned_painter
                        } else {
                            &scroll_painter
                        };
                        target.rect_stroke(
                            rect,
                            CornerRadius::ZERO,
                            Stroke::new(1.5, p.accent),
                            StrokeKind::Inside,
                        );
                    }
                }
            }
        }
    }

    // Active cell border on top of everything.
    if let Some(Selection::Cells {
        focus_row,
        focus_col,
        ..
    }) = selection
    {
        if focus_row >= first_row
            && focus_row < last_row
            && focus_col < n_cols
            && visible_v.contains(&focus_col)
        {
            let y = body_screen_top + focus_row as f32 * GRID_ROW_H;
            let rect = Rect::from_min_size(
                Pos2::new(x_v(focus_col), y),
                Vec2::new(width_v(focus_col), GRID_ROW_H),
            );
            let target = if focus_col < pinned_count {
                &pinned_painter
            } else {
                &scroll_painter
            };
            target.rect_stroke(
                rect,
                CornerRadius::ZERO,
                Stroke::new(1.5, p.accent),
                StrokeKind::Inside,
            );
        }
    }

    // Row-number gutter, pinned to the left edge of the viewport.
    painter.rect_filled(
        Rect::from_min_max(
            Pos2::new(gutter_left, clip.top()),
            Pos2::new(pinned_right, clip.bottom()),
        ),
        CornerRadius::ZERO,
        p.panel,
    );
    for row_ix in first_row..last_row {
        let y = body_screen_top + row_ix as f32 * GRID_ROW_H;
        let row_touched = sel_rows
            .map(|(first, last)| row_ix >= first && row_ix <= last)
            .unwrap_or(false);
        if row_touched {
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(gutter_left, y),
                    Pos2::new(pinned_right, y + GRID_ROW_H),
                ),
                CornerRadius::ZERO,
                p.selected,
            );
        }
        let number = painter.layout_no_wrap((row_ix + 1).to_string(), mono(11.0), p.muted);
        painter.galley(
            Pos2::new(
                pinned_right - 8.0 - number.size().x,
                y + GRID_ROW_H * 0.5 - number.size().y * 0.5,
            ),
            number,
            p.muted,
        );
        painter.hline(
            gutter_left..=pinned_right,
            y + GRID_ROW_H - 0.5,
            Stroke::new(1.0, p.border),
        );
    }
    // Empty filler rows below the real data: horizontal divisions only, no
    // row numbers and no interaction.
    let mut empty_y = body_screen_top + row_count as f32 * GRID_ROW_H;
    while empty_y < clip.bottom() {
        let line_y = empty_y + GRID_ROW_H - 0.5;
        let stroke = Stroke::new(1.0, p.border);
        scroll_painter.hline(scroll_clip.left()..=scroll_clip.right(), line_y, stroke);
        if pinned_count > 0 {
            pinned_painter.hline(pinned_right..=pane_left, line_y, stroke);
        }
        painter.hline(gutter_left..=pinned_right, line_y, stroke);
        empty_y += GRID_ROW_H;
    }
    painter.vline(
        pinned_right - 0.5,
        body_line_top..=body_line_bottom,
        Stroke::new(1.0, p.border_strong),
    );

    // Sticky header painted last so rows scroll underneath it.
    let header_top = header_y.min(clip.top());
    let header_bottom = header_y + GRID_HEADER_H;
    let header = painter.with_clip_rect(clip);
    header.rect_filled(
        Rect::from_min_max(
            Pos2::new(clip.left(), header_top),
            Pos2::new(clip.right(), header_bottom),
        ),
        CornerRadius::ZERO,
        p.panel,
    );
    let header_scroll = painter.with_clip_rect(clip_pane(pane_left, clip.right(), clip));
    let header_pinned = painter.with_clip_rect(clip_pane(pinned_right, pane_left, clip));
    let header_hover_v = ui
        .input(|i| i.pointer.hover_pos())
        .filter(|pos| {
            pos.y >= header_top
                && pos.y <= header_bottom
                && pos.x >= pinned_right
                && pos.x <= clip.right()
        })
        .and_then(|pos| {
            if pos.x < pane_left {
                col_index_at(col_offsets, pos.x - pinned_right)
                    .filter(|v| *v < pinned_count)
            } else {
                col_index_at(col_offsets, pos.x - origin.x - GRID_ROWNUM_W)
                    .filter(|v| *v >= pinned_count)
            }
        });
    let dragged_src = reorder.map(|(src, _)| src);
    for &v in &visible_v {
        let col = vis_order[v];
        let x = x_v(v);
        let width = width_v(v);
        let target = if v < pinned_count {
            &header_pinned
        } else {
            &header_scroll
        };
        if let Some(galley) = header_galleys.get(col) {
            let ty = header_y + GRID_HEADER_H * 0.5 - galley.size().y * 0.5;
            let color = if dragged_src == Some(v) {
                p.muted
            } else {
                p.text
            };
            target.galley(Pos2::new(x + 6.0, ty), galley.clone(), color);
        }
        target.vline(
            x + width - 0.5,
            header_top..=header_bottom,
            Stroke::new(1.0, p.border),
        );
        // Sort indicator badge at the right edge (masks text underneath).
        let sorted = sort.filter(|(c, _)| *c == col);
        if sorted.is_some() || header_hover_v == Some(v) {
            let dir = sorted.map(|(_, d)| d).unwrap_or(SortDir::Asc);
            let hovered = header_hover_v == Some(v);
            let cx = x + width - 13.0;
            let cy = header_y + GRID_HEADER_H * 0.5;
            let badge = Rect::from_center_size(Pos2::new(cx, cy), Vec2::new(16.0, 16.0));
            target.rect_filled(
                badge,
                CornerRadius::same(3),
                if hovered { p.hover } else { p.panel },
            );
            let points = if dir == SortDir::Asc {
                vec![
                    Pos2::new(cx, cy - 2.3),
                    Pos2::new(cx - 3.9, cy + 2.1),
                    Pos2::new(cx + 3.9, cy + 2.1),
                ]
            } else {
                vec![
                    Pos2::new(cx, cy + 2.3),
                    Pos2::new(cx - 3.9, cy - 2.1),
                    Pos2::new(cx + 3.9, cy - 2.1),
                ]
            };
            target.add(egui::Shape::convex_polygon(
                points,
                p.text,
                Stroke::NONE,
            ));
        }
    }
    // Reorder drop indicator: vertical accent line between columns.
    if let Some((_, Some(line_x))) = reorder {
        let target = if line_x < pane_left {
            &header_pinned
        } else {
            &header_scroll
        };
        target.vline(
            line_x,
            header_top..=header_bottom,
            Stroke::new(2.0, p.accent),
        );
    }
    if pinned_count > 0 && pinned_w > 0.0 {
        header.vline(
            pane_left - 0.5,
            header_top..=header_bottom,
            Stroke::new(1.0, p.border_strong),
        );
    }
    header.hline(
        (pinned_right - 1.0)..=(origin.x + table_w).max(clip.right()),
        header_bottom - 0.5,
        Stroke::new(1.0, p.border_strong),
    );
}

#[cfg(test)]
mod grid_range_tests {
    use super::*;

    #[test]
    fn visible_rows_only_covers_the_viewport() {
        let top = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        assert_eq!(visible_rows(top, GRID_HEADER_H, 200), (0, 25));
        let scrolled = Rect::from_min_size(Pos2::new(0.0, 1000.0), Vec2::new(800.0, 600.0));
        assert_eq!(visible_rows(scrolled, GRID_HEADER_H, 200), (40, 67));
        assert_eq!(visible_rows(scrolled, GRID_HEADER_H, 50), (40, 50));
        let tiny = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 10.0));
        assert_eq!(visible_rows(tiny, GRID_HEADER_H, 200), (0, 0));
        assert_eq!(visible_rows(top, GRID_HEADER_H, 0), (0, 0));
    }

    #[test]
    fn visible_columns_binary_searches_offsets() {
        let offsets = [0.0, 100.0, 200.0, 300.0];
        let no_scroll = Rect::from_min_size(Pos2::ZERO, Vec2::new(GRID_ROWNUM_W + 250.0, 600.0));
        assert_eq!(visible_columns(&offsets, no_scroll), (0, 3));
        let scrolled = Rect::from_min_size(
            Pos2::new(GRID_ROWNUM_W + 100.0, 0.0),
            Vec2::new(200.0, 600.0),
        );
        assert_eq!(visible_columns(&offsets, scrolled), (1, 3));
        assert_eq!(visible_columns(&[0.0], no_scroll), (0, 0));
    }

    #[test]
    fn col_index_maps_x_to_column() {
        let offsets = [0.0, 100.0, 200.0, 300.0];
        assert_eq!(col_index_at(&offsets, 0.0), Some(0));
        assert_eq!(col_index_at(&offsets, 99.9), Some(0));
        assert_eq!(col_index_at(&offsets, 100.0), Some(1));
        assert_eq!(col_index_at(&offsets, 299.9), Some(2));
        assert_eq!(col_index_at(&offsets, 300.0), None);
        assert_eq!(col_index_at(&offsets, -1.0), None);
        assert_eq!(col_index_at(&[0.0], 0.0), None);
    }

    #[test]
    fn counts_get_thousands_dots() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(200), "200");
        assert_eq!(format_count(1000), "1.000");
        assert_eq!(format_count(1_000_000), "1.000.000");
    }
}

#[cfg(test)]
mod million_row_bench {
    use super::*;
    use crane_core::DataSetBuilder;
    use std::time::Instant;

    /// Run with: cargo test -p crane-app million_row_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn million_rows_scroll_frame_time() {
        const ROWS: usize = 1_000_000;
        const COLS: usize = 12;

        let build_started = Instant::now();
        let mut builder = DataSetBuilder::new((0..COLS).map(|col| {
            (
                format!("columna_{col}"),
                col % 3 == 0,
            )
        }));
        let mut buf = String::new();
        for row in 0..ROWS {
            for col in 0..COLS {
                match (row + col) % 7 {
                    0 => builder.push_null(col),
                    1 | 2 => {
                        buf.clear();
                        let _ = std::fmt::Write::write_fmt(
                            &mut buf,
                            format_args!("{}", row * 1_000 + col),
                        );
                        builder.push_text(col, &buf);
                    }
                    3 | 4 => builder.push_text(col, "valor de prueba con texto"),
                    _ => builder.push_text(col, "otro texto distinto"),
                }
            }
            builder.end_row();
        }
        let data = builder.finish();
        println!(
            "built {ROWS}x{COLS} dataset in {:.2}s",
            build_started.elapsed().as_secs_f64()
        );

        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut grid = GridCache::new();
        let screen = Vec2::new(1180.0, 740.0);
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, screen)),
            ..Default::default()
        };

        // First frame includes the one-time layout preparation.
        let prepare_started = Instant::now();
        let mut out = ctx.run_ui(input(), |ui| {
            egui::CentralPanel::no_frame().show(ui, |ui| {
                prepare_grid_layout(ui, &data, &mut grid);
            });
        });
        out.textures_delta.clear();
        let _ = ctx.tessellate(out.shapes, out.pixels_per_point);
        println!(
            "prepare layout in {:.2} ms",
            prepare_started.elapsed().as_secs_f64() * 1000.0
        );

        let table_w = GRID_ROWNUM_W + grid.col_offsets.last().copied().unwrap_or(0.0);
        let total_w = table_w.max(screen.x);
        let selection = Some(Selection::Cells {
            anchor_row: 500_000,
            anchor_col: 1,
            focus_row: 500_003,
            focus_col: 3,
        });

        for start_row in [0usize, 250_000, 750_000, 999_990] {
            let scroll_y = start_row as f32 * GRID_ROW_H;
            let mut times = Vec::new();
            for frame in 0..12 {
                let t0 = Instant::now();
                let mut out = ctx.run_ui(input(), |ui| {
                    egui::CentralPanel::no_frame().show(ui, |ui| {
                        let rect = ui.available_rect_before_wrap();
                        let origin = rect.min - Vec2::new(0.0, scroll_y);
                        let viewport =
                            Rect::from_min_size(Pos2::new(0.0, scroll_y), rect.size());
                        paint_grid_content(
                            ui,
                            origin,
                            viewport,
                            &data,
                            &mut grid,
                            selection,
                            table_w,
                            total_w,
                            None,
                        None,
                        );
                    });
                });
                out.textures_delta.clear();
                let _ = ctx.tessellate(out.shapes, out.pixels_per_point);
                if frame >= 2 {
                    times.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
            }
            let avg = times.iter().sum::<f64>() / times.len() as f64;
            let max = times.iter().cloned().fold(0.0, f64::max);
            println!("row {start_row:>7}: avg {avg:.2} ms/frame, max {max:.2} ms");
        }
    }
}

#[cfg(test)]
mod pinned_gutter_tests {
    use super::*;
    use crane_core::DataSetBuilder;

    fn sample_tab(rows: usize) -> TableTab {
        let cols = 12usize;
        let mut builder = DataSetBuilder::new((0..cols).map(|c| (format!("col{c}"), false)));
        for row in 0..rows {
            for col in 0..cols {
                builder.push_text(col, &format!("v{row}-{col}"));
            }
            builder.end_row();
        }
        TableTab {
            id: 1,
            conn_id: 1,
            database: "db".into(),
            table: "t".into(),
            state: TabState::Ready,
            pending: false,
            data: Some(builder.finish()),
            grid: GridCache::new(),
            selection: None,
            scroll: Vec2::ZERO,
            grid_focus: false,
            edit: None,
            multi_edit: None,
            editable: Err("Cargando…".into()),
            pending_update: false,
            query: QuerySpec {
                database: "db".into(),
                table: "t".into(),
                filters: Vec::new(),
                order_by: None,
                limit: PREVIEW_LIMIT,
                offset: 0,
            },
            has_more: false,
            loading_more: false,
            builder: BuilderState::new(),
        }
    }

    fn text_positions(out: &egui::FullOutput, wanted: &[&str]) -> Vec<(String, f32, f32)> {
        let mut found = Vec::new();
        for clipped in &out.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let s = text.galley.text().to_string();
                if wanted.contains(&s.as_str()) {
                    found.push((s, text.pos.x, text.pos.y));
                }
            }
        }
        found
    }

    fn wheel(delta: Vec2, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers,
        }
    }

    fn run_frame(
        ctx: &egui::Context,
        tab: &mut TableTab,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::no_frame().show(ui, |ui| {
                let _ = paint_grid(ui, tab);
            });
        });
        out.textures_delta.clear();
        out
    }

    #[test]
    fn row_number_gutter_stays_pinned_while_scrolling_horizontally() {
        for ppp in [1.0f32, 1.25, 1.5] {
            let ctx = egui::Context::default();
            theme::install(&ctx);
            ctx.set_pixels_per_point(ppp);
            let mut tab = sample_tab(5);
            let pointer = Pos2::new(300.0, 220.0);
            let mut gutter_x: Vec<f32> = Vec::new();
            let mut header_x: Vec<f32> = Vec::new();
            for frame in 0..20 {
                let mut events = vec![egui::Event::PointerMoved(pointer)];
                if (2..10).contains(&frame) {
                    events.push(wheel(Vec2::new(-120.0, 0.0), egui::Modifiers::SHIFT));
                }
                let out = run_frame(&ctx, &mut tab, events);
                let texts = text_positions(&out, &["1", "col2"]);
                if let Some((_, x, _)) = texts.iter().find(|(s, _, _)| s == "1") {
                    gutter_x.push(*x);
                }
                if let Some((_, x, _)) = texts.iter().find(|(s, _, _)| s == "col2") {
                    header_x.push(*x);
                }
            }
            assert!(header_x.len() >= 2, "ppp {ppp}: header col2 should be painted");
            assert!(
                *header_x.last().unwrap() < header_x[1] - 50.0,
                "ppp {ppp}: horizontal scroll did not move the columns: {header_x:?}"
            );
            assert!(gutter_x.len() >= 5, "ppp {ppp}: row-number gutter vanished: {gutter_x:?}");
            let base = gutter_x[0];
            assert!(
                gutter_x.iter().all(|x| (x - base).abs() < 0.01),
                "ppp {ppp}: row-number gutter jittered horizontally: {gutter_x:?}"
            );
        }
    }

    #[test]
    fn header_click_selects_whole_column_and_ignores_hold_drag() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(6);
        let out = run_frame(&ctx, &mut tab, vec![]);
        let header = text_positions(&out, &["col0"]);
        assert!(!header.is_empty(), "header col0 should be painted");
        let pos = Pos2::new(header[0].1 + 4.0, header[0].2 + 5.0);
        let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pos)]);
        let press = |pressed: bool| {
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        let _ = run_frame(&ctx, &mut tab, press(true));
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 0,
                anchor_col: 0,
                focus_row: 5,
                focus_col: 0,
            }),
            "plain header press selects the whole column"
        );
        // Holding the button on the header must not shrink the selection to row 0.
        let _ = run_frame(&ctx, &mut tab, vec![]);
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 0,
                anchor_col: 0,
                focus_row: 5,
                focus_col: 0,
            }),
            "selection survives the frames while the header is held down"
        );
        let _ = run_frame(&ctx, &mut tab, press(false));
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 0,
                anchor_col: 0,
                focus_row: 5,
                focus_col: 0,
            }),
            "release keeps the whole-column selection"
        );
    }

    #[test]
    fn ctrl_c_copies_selected_cells_as_tsv() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(4);
        tab.grid_focus = true;
        tab.selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 1,
            focus_col: 1,
        });
        let _ = run_frame(&ctx, &mut tab, vec![]);
        let out = run_frame(
            &ctx,
            &mut tab,
            vec![egui::Event::Key {
                key: egui::Key::C,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::CTRL,
            }],
        );
        assert!(
            out.platform_output.commands.iter().any(|cmd| matches!(
                cmd,
                egui::OutputCommand::CopyText(text)
                    if text == "v0-0\tv0-1\nv1-0\tv1-1"
            )),
            "Ctrl+C must copy selected cells as tab/newline separated text"
        );
    }

    #[test]
    fn arrow_keys_move_cell_selection_and_scroll_it_into_view() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(40);
        tab.grid_focus = true;
        tab.selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 0,
            focus_col: 0,
        });
        let arrow = |key: egui::Key| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        let _ = run_frame(&ctx, &mut tab, arrow(egui::Key::ArrowRight));
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 0,
                anchor_col: 1,
                focus_row: 0,
                focus_col: 1,
            })
        );
        // A multi-cell selection collapses to the moved focus cell.
        tab.selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 2,
            focus_col: 1,
        });
        let _ = run_frame(&ctx, &mut tab, arrow(egui::Key::ArrowDown));
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 3,
                anchor_col: 1,
                focus_row: 3,
                focus_col: 1,
            })
        );
        // Walking past the viewport scrolls the grid to keep the cell visible.
        tab.selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 0,
            focus_col: 0,
        });
        for _ in 0..30 {
            let _ = run_frame(&ctx, &mut tab, arrow(egui::Key::ArrowDown));
        }
        assert!(matches!(
            tab.selection,
            Some(Selection::Cells {
                focus_row: 30,
                focus_col: 0,
                ..
            })
        ));
        assert!(tab.scroll.y > 0.0, "vertical scroll should follow selection");
        for _ in 0..11 {
            let _ = run_frame(&ctx, &mut tab, arrow(egui::Key::ArrowRight));
        }
        assert!(matches!(
            tab.selection,
            Some(Selection::Cells {
                focus_row: 30,
                focus_col: 11,
                ..
            })
        ));
        assert!(tab.scroll.x > 0.0, "horizontal scroll should follow selection");
        // Movement clamps at the table edges (39 rows, 12 columns).
        for _ in 0..20 {
            let _ = run_frame(&ctx, &mut tab, arrow(egui::Key::ArrowRight));
            let _ = run_frame(&ctx, &mut tab, arrow(egui::Key::ArrowDown));
        }
        assert!(matches!(
            tab.selection,
            Some(Selection::Cells {
                focus_row: 39,
                focus_col: 11,
                ..
            })
        ));
    }

    #[test]
    fn shift_arrows_extend_selection_from_existing_anchor_and_scroll() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(60);
        tab.grid_focus = true;
        tab.selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 0,
            focus_col: 0,
        });
        let key = |k: egui::Key, m: egui::Modifiers| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: m,
            }]
        };
        let shift = egui::Modifiers::SHIFT;
        let none = egui::Modifiers::NONE;
        let _ = run_frame(&ctx, &mut tab, key(egui::Key::ArrowRight, shift));
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 0,
                anchor_col: 0,
                focus_row: 0,
                focus_col: 1,
            })
        );
        let _ = run_frame(&ctx, &mut tab, key(egui::Key::ArrowDown, shift));
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 0,
                anchor_col: 0,
                focus_row: 1,
                focus_col: 1,
            })
        );
        // An existing multi-cell selection keeps its original anchor.
        tab.selection = Some(Selection::Cells {
            anchor_row: 2,
            anchor_col: 2,
            focus_row: 2,
            focus_col: 2,
        });
        for _ in 0..25 {
            let _ = run_frame(&ctx, &mut tab, key(egui::Key::ArrowDown, shift));
        }
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 2,
                anchor_col: 2,
                focus_row: 27,
                focus_col: 2,
            })
        );
        assert!(tab.scroll.y > 0.0, "shift navigation scrolls the viewport");
        // Plain arrow moves and collapses the selection.
        let _ = run_frame(&ctx, &mut tab, key(egui::Key::ArrowRight, none));
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 27,
                anchor_col: 3,
                focus_row: 27,
                focus_col: 3,
            })
        );
    }

    #[test]
    fn drag_auto_scroll_delta_accelerates_outside_edges() {
        let dt = 0.05;
        let near = drag_auto_scroll_delta(Pos2::new(300.0, 410.0), 27.0, 400.0, 0.0, 600.0, dt);
        let far = drag_auto_scroll_delta(Pos2::new(300.0, 480.0), 27.0, 400.0, 0.0, 600.0, dt);
        assert!(near.y > 0.0);
        assert!(far.y > near.y, "farther outside scrolls faster");
        let up = drag_auto_scroll_delta(Pos2::new(300.0, 5.0), 27.0, 400.0, 0.0, 600.0, dt);
        assert!(up.y < 0.0);
        let left = drag_auto_scroll_delta(Pos2::new(-30.0, 200.0), 27.0, 400.0, 0.0, 600.0, dt);
        assert!(left.x < 0.0);
        let right = drag_auto_scroll_delta(Pos2::new(650.0, 200.0), 27.0, 400.0, 0.0, 600.0, dt);
        assert!(right.x > 0.0);
        let inside = drag_auto_scroll_delta(Pos2::new(300.0, 200.0), 27.0, 400.0, 0.0, 600.0, dt);
        assert_eq!(inside, Vec2::ZERO);
    }

    #[test]
    fn drag_selection_outside_bottom_autoscrolls_and_extends() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(80);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0));
        let run = |tab: &mut TableTab, time: f64, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    let _ = paint_grid(ui, tab);
                });
            });
            out.textures_delta.clear();
        };
        let press = Pos2::new(100.0, 300.0);
        run(&mut tab, 1.0, vec![egui::Event::PointerMoved(press)]);
        run(
            &mut tab,
            1.01,
            vec![
                egui::Event::PointerMoved(press),
                egui::Event::PointerButton {
                    pos: press,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let row_at_press = match tab.selection {
            Some(Selection::Cells { focus_row, .. }) => focus_row,
            other => panic!("expected cell selection, got {other:?}"),
        };
        let outside = Pos2::new(100.0, 440.0);
        for i in 1..=24 {
            run(
                &mut tab,
                1.01 + i as f64 * 0.016,
                vec![egui::Event::PointerMoved(outside)],
            );
        }
        assert!(tab.scroll.y > 0.0, "dragging below the grid scrolls down");
        let focus_row = match tab.selection {
            Some(Selection::Cells { focus_row, .. }) => focus_row,
            other => panic!("expected cell selection, got {other:?}"),
        };
        assert!(
            focus_row > row_at_press,
            "selection should extend while auto-scrolling ({row_at_press} -> {focus_row})"
        );
    }

    fn horizontal_border_lines(out: &egui::FullOutput) -> usize {
        out.shapes
            .iter()
            .filter(|cs| {
                matches!(
                    &cs.shape,
                    egui::Shape::LineSegment { points, .. }
                        if (points[0].y - points[1].y).abs() < 0.01
                            && (points[1].x - points[0].x).abs() > 20.0
                )
            })
            .count()
    }

    #[test]
    fn selection_fill_does_not_hide_vertical_grid_lines() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let p = palette();
        let mut tab = sample_tab(3);
        tab.selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 1,
            focus_col: 1,
        });
        let out = run_frame(&ctx, &mut tab, vec![]);
        let fill_pos = out
            .shapes
            .iter()
            .position(|cs| matches!(&cs.shape, egui::Shape::Rect(r) if r.fill == p.selected))
            .expect("selection rect is painted");
        let vertical_after = out.shapes[fill_pos + 1..].iter().any(|cs| {
            matches!(
                &cs.shape,
                egui::Shape::LineSegment { points, .. }
                    if (points[0].x - points[1].x).abs() < 0.01
                        && (points[1].y - points[0].y).abs() > 20.0
            )
        });
        assert!(
            vertical_after,
            "vertical column lines must be painted above the selection fill"
        );
    }

    #[test]
    fn empty_table_paints_grid_instead_of_sin_filas_note() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(0);
        let out = run_frame(&ctx, &mut tab, vec![]);
        let texts = text_positions(&out, &["Sin filas", "col0", "col1"]);
        assert!(
            !texts.iter().any(|(s, _, _)| s == "Sin filas"),
            "empty grid must not paint the Sin filas note"
        );
        assert!(
            texts.iter().any(|(s, _, _)| s == "col0"),
            "column headers must still be painted"
        );
        assert!(
            horizontal_border_lines(&out) >= 5,
            "empty grid should still paint filler row divisions"
        );
    }

    #[test]
    fn few_rows_keep_filler_row_lines_without_numbers_below() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(3);
        let out = run_frame(&ctx, &mut tab, vec![]);
        let texts = text_positions(&out, &["1", "2", "3", "4"]);
        assert!(texts.iter().any(|(s, _, _)| s == "3"));
        assert!(
            !texts.iter().any(|(s, _, _)| s == "4"),
            "row numbers stop at the last real row"
        );
        assert!(
            horizontal_border_lines(&out) >= 8,
            "filler row divisions continue below the last real row"
        );
    }

    #[test]
    fn hover_outlines_cell_without_selecting_or_filling() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let p = palette();
        let mut tab = sample_tab(20);
        let pointer = Pos2::new(300.0, 220.0);
        let out = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
        assert!(tab.selection.is_none(), "hover must not select");
        let rects: Vec<&egui::epaint::RectShape> = out
            .shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                egui::Shape::Rect(r) => Some(r),
                _ => None,
            })
            .collect();
        assert!(
            rects.iter().any(|r| {
                r.fill == Color32::TRANSPARENT
                    && r.stroke.color == p.accent
                    && (r.stroke.width - 1.5).abs() < 0.01
                    && (r.rect.height() - GRID_ROW_H).abs() < 0.01
            }),
            "hover outline (accent stroke, no fill) should be painted"
        );
        assert!(
            !rects.iter().any(|r| r.fill == p.selected),
            "hover must not paint the blue selection fill"
        );
        // Pressing turns the hovered cell into the real selection: blue fill appears.
        let out = run_frame(
            &ctx,
            &mut tab,
            vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(matches!(tab.selection, Some(Selection::Cells { .. })));
        assert!(
            out.shapes.iter().any(|cs| matches!(&cs.shape, egui::Shape::Rect(r) if r.fill == p.selected)),
            "pressing should paint the blue selection fill"
        );
    }

    #[test]
    fn header_and_gutter_stay_fixed_during_vertical_scroll() {
        for ppp in [1.0f32, 1.25] {
            let ctx = egui::Context::default();
            theme::install(&ctx);
            ctx.set_pixels_per_point(ppp);
            let mut tab = sample_tab(80);
            let pointer = Pos2::new(300.0, 220.0);
            let mut header_y: Vec<f32> = Vec::new();
            let mut header_x: Vec<f32> = Vec::new();
            for frame in 0..20 {
                let mut events = vec![egui::Event::PointerMoved(pointer)];
                if (2..10).contains(&frame) {
                    events.push(wheel(Vec2::new(0.0, -37.0), egui::Modifiers::NONE));
                }
                let out = run_frame(&ctx, &mut tab, events);
                let texts = text_positions(&out, &["col0"]);
                if let Some((_, x, y)) = texts.iter().find(|(s, _, _)| s == "col0") {
                    header_x.push(*x);
                    header_y.push(*y);
                }
            }
            assert!(header_y.len() >= 5, "ppp {ppp}: header disappeared: {header_y:?}");
            let base_x = header_x[0];
            let base_y = header_y[0];
            assert!(
                header_x.iter().all(|x| (x - base_x).abs() < 0.01),
                "ppp {ppp}: header x moved: {header_x:?}"
            );
            assert!(
                header_y.iter().all(|y| (y - base_y).abs() < 0.01),
                "ppp {ppp}: header jittered vertically: {header_y:?}"
            );
        }
    }

    #[test]
    fn no_scroll_fade_overlays_the_pinned_gutter() {
        for ppp in [1.0f32, 1.25] {
            let ctx = egui::Context::default();
            theme::install(&ctx);
            ctx.set_pixels_per_point(ppp);
            let mut tab = sample_tab(80);
            let pointer = Pos2::new(300.0, 220.0);
            let mut checked = 0;
            for frame in 0..24 {
                let mut events = vec![egui::Event::PointerMoved(pointer)];
                if (2..7).contains(&frame) {
                    events.push(wheel(Vec2::new(-120.0, 0.0), egui::Modifiers::SHIFT));
                }
                if (10..16).contains(&frame) {
                    events.push(wheel(Vec2::new(0.0, -37.0), egui::Modifiers::NONE));
                }
                let out = run_frame(&ctx, &mut tab, events);
                if frame >= 4 {
                    let probe = Rect::from_min_max(Pos2::new(2.0, 40.0), Pos2::new(38.0, 330.0));
                    for cs in &out.shapes {
                        if let egui::Shape::Mesh(mesh) = &cs.shape {
                            let alpha = mesh
                                .vertices
                                .iter()
                                .map(|v| v.color.a())
                                .max()
                                .unwrap_or(0);
                            if alpha > 0 && cs.shape.visual_bounding_rect().intersects(probe) {
                                panic!(
                                    "ppp {ppp} frame {frame}: translucent mesh over the pinned gutter: {:?}",
                                    cs.shape.visual_bounding_rect()
                                );
                            }
                        }
                    }
                    checked += 1;
                }
            }
            assert!(checked >= 10);
        }
    }

    #[test]
    fn wheel_scroll_stops_hard_at_the_edges_without_bounce() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(80);
        let pointer = Pos2::new(300.0, 220.0);
        let line_wheel = |delta: Vec2| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
        // Content is 27 + 80 * 24 pt plus bottom padding that keeps the maximum
        // scroll offset a whole multiple of the row height.
        let row_pad = (400.0 - GRID_HEADER_H) % GRID_ROW_H;
        let max_y = GRID_HEADER_H + 80.0 * GRID_ROW_H + row_pad - 400.0;
        assert_eq!(max_y % GRID_ROW_H, 0.0);
        // Scrolling up at the top stays at 0, now and on the following frames.
        let _ = run_frame(
            &ctx,
            &mut tab,
            vec![
                egui::Event::PointerMoved(pointer),
                line_wheel(Vec2::new(0.0, 5.0)),
            ],
        );
        assert_eq!(tab.scroll.y, 0.0, "top edge overscrolled: {}", tab.scroll.y);
        for _ in 0..8 {
            let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
            assert_eq!(tab.scroll.y, 0.0, "bounced at top edge: {}", tab.scroll.y);
        }
        // Scrolling far past the bottom clamps exactly to max_y and stays there.
        let _ = run_frame(
            &ctx,
            &mut tab,
            vec![
                egui::Event::PointerMoved(pointer),
                line_wheel(Vec2::new(0.0, -40.0)),
            ],
        );
        assert!(
            (tab.scroll.y - max_y).abs() < 0.01,
            "bottom edge should clamp to {max_y}, got {}",
            tab.scroll.y
        );
        for _ in 0..8 {
            let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
            assert!(
                (tab.scroll.y - max_y).abs() < 0.01,
                "bounced back from bottom edge: {}",
                tab.scroll.y
            );
        }
    }

    #[test]
    fn drag_extends_selection_before_egui_drag_threshold() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(20);
        let pointer = Pos2::new(300.0, 220.0);
        let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
        let col0_right = GRID_ROWNUM_W + tab.grid.widths[0];
        let press_pos = Pos2::new(col0_right - 2.0, 60.0);
        let _ = run_frame(
            &ctx,
            &mut tab,
            vec![
                egui::Event::PointerMoved(press_pos),
                egui::Event::PointerButton {
                    pos: press_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        match tab.selection {
            Some(Selection::Cells {
                anchor_col,
                focus_col,
                ..
            }) => assert_eq!((anchor_col, focus_col), (0, 0)),
            other => panic!("press should select a cell, got {other:?}"),
        }
        // 4 pt move across the column boundary, below egui's 6 pt click/drag threshold.
        let move_pos = Pos2::new(col0_right + 2.0, 60.0);
        let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(move_pos)]);
        match tab.selection {
            Some(Selection::Cells {
                anchor_col,
                focus_col,
                ..
            }) => {
                assert_eq!(anchor_col, 0);
                assert_eq!(focus_col, 1, "range should extend without drag threshold");
            }
            other => panic!("held drag should extend the selection, got {other:?}"),
        }
    }

    #[test]
    fn press_selects_a_cell_before_the_button_is_released() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(20);
        let pointer = Pos2::new(300.0, 220.0);
        let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
        let _ = run_frame(
            &ctx,
            &mut tab,
            vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(
            matches!(tab.selection, Some(Selection::Cells { .. })),
            "press should select a cell immediately, got {:?}",
            tab.selection
        );
    }

    #[test]
    fn wheel_notch_scrolls_in_the_same_frame_without_residual_glide() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut tab = sample_tab(80);
        let pointer = Pos2::new(300.0, 220.0);
        let line_wheel = |delta: Vec2, modifiers: egui::Modifiers| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers,
        };
        let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
        let _ = run_frame(
            &ctx,
            &mut tab,
            vec![
                egui::Event::PointerMoved(pointer),
                line_wheel(Vec2::new(0.0, -1.0), egui::Modifiers::NONE),
            ],
        );
        let after_one = tab.scroll.y;
        assert!(
            (after_one - WHEEL_SCROLL_STEP).abs() < 0.01,
            "one wheel notch should jump {WHEEL_SCROLL_STEP} pt in the same frame, moved {after_one}"
        );
        for _ in 0..6 {
            let _ = run_frame(&ctx, &mut tab, vec![egui::Event::PointerMoved(pointer)]);
            assert!(
                (tab.scroll.y - after_one).abs() < 0.01,
                "wheel scroll kept gliding after the notch: {}",
                tab.scroll.y
            );
        }
        let _ = run_frame(
            &ctx,
            &mut tab,
            vec![
                egui::Event::PointerMoved(pointer),
                line_wheel(Vec2::new(0.0, -1.0), egui::Modifiers::SHIFT),
            ],
        );
        assert!(
            (tab.scroll.x - WHEEL_SCROLL_STEP).abs() < 0.01,
            "shift+wheel should jump {WHEEL_SCROLL_STEP} pt horizontally, moved {}",
            tab.scroll.x
        );
        assert!(
            (tab.scroll.y - after_one).abs() < 0.01,
            "shift+wheel must not scroll vertically"
        );
    }

}

#[cfg(test)]
mod tab_strip_gap_test {
    use super::*;
    use crane_core::DataSetBuilder;

    #[test]
    fn grid_header_starts_right_below_the_tab_strip() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut builder = DataSetBuilder::new([("Archivo".to_string(), true)]);
        builder.push_text(0, "1");
        builder.end_row();
        let mut tab = TableTab {
            id: 1,
            conn_id: 1,
            database: "db".into(),
            table: "ARCHIVO".into(),
            state: TabState::Ready,
            pending: false,
            data: Some(builder.finish()),
            grid: GridCache::new(),
            selection: None,
            scroll: Vec2::ZERO,
            grid_focus: false,
            edit: None,
            multi_edit: None,
            editable: Err("Cargando…".into()),
            pending_update: false,
            query: QuerySpec {
                database: "db".into(),
                table: "t".into(),
                filters: Vec::new(),
                order_by: None,
                limit: PREVIEW_LIMIT,
                offset: 0,
            },
            has_more: false,
            loading_more: false,
            builder: BuilderState::new(),
        };
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let p = palette();
            egui::CentralPanel::no_frame()
                .frame(egui::Frame::NONE.fill(p.surface))
                .show(ui, |ui| {
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let (bar, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 28.0),
                            Sense::hover(),
                        );
                        ui.painter().rect_filled(bar, CornerRadius::ZERO, p.panel);
                        let _ = paint_grid(ui, &mut tab);
                    });
                });
        });
        out.textures_delta.clear();
        let p = palette();
        let header = out
            .shapes
            .iter()
            .find_map(|cs| match &cs.shape {
                egui::Shape::Rect(r)
                    if r.fill == p.panel
                        && r.rect.width() >= 599.0
                        && (r.rect.height() - GRID_HEADER_H).abs() < 0.01 =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
            .expect("header band rect should be painted");
        assert!(
            (header.min.y - 28.0).abs() < 0.01,
            "header band starts at {} instead of 28 (tab strip bottom)",
            header.min.y
        );
    }
}


#[cfg(test)]
mod full_frame_bench {
    use super::*;
    use crane_core::DataSetBuilder;
    use std::time::Instant;

    fn make_app(ctx: egui::Context, tab: TableTab) -> App {
        let (event_tx, event_rx) = channel();
        let conn_icons = ConnIcons::load(&ctx);
        let brand_icon = brand::texture(&ctx);
        App {
            ctx,
            want_fullscreen_toggle: false,
            want_drag_window: false,
            want_minimize: false,
            want_maximize_toggle: false,
            want_close: false,
            window_maximized: false,
            connections: Vec::new(),
            selected: None,
            dialog: None,
            connect_dialog: None,
            status: "Listo".into(),
            event_tx,
            event_rx,
            workers: HashMap::new(),
            sessions: HashMap::new(),
            passwords: HashMap::new(),
            conn_state: HashMap::new(),
            expanded_conns: HashSet::new(),
            trees: HashMap::new(),
            tabs: vec![tab],
            active_tab: Some(1),
            next_tab_id: 2,
            conn_icons,
            brand_icon,
            table_filter: String::new(),
            filter_requested: HashSet::new(),
            qb: BuilderUi::new(),
            qb_tab: None,
            tree_sel: None,
            tree_sel_changed: false,
            tree_rows: Vec::new(),
            filter_collapse_for: String::new(),
            filter_collapsed_conns: HashSet::new(),
            filter_collapsed_dbs: HashSet::new(),
            perf: PerfLog::disabled(),
        }
    }

    fn make_tab(rows: usize, cols: usize) -> TableTab {
        let mut builder = DataSetBuilder::new(
            (0..cols).map(|c| (format!("columna_{c}"), c % 3 == 0)),
        );
        for row in 0..rows {
            for col in 0..cols {
                builder.push_text(col, &format!("valor {row}-{col} con texto"));
            }
            builder.end_row();
        }
        TableTab {
            id: 1,
            conn_id: 1,
            database: "db".into(),
            table: "t".into(),
            state: TabState::Ready,
            pending: false,
            data: Some(builder.finish()),
            grid: GridCache::new(),
            selection: None,
            scroll: Vec2::ZERO,
            grid_focus: false,
            edit: None,
            multi_edit: None,
            editable: Err("Cargando…".into()),
            pending_update: false,
            query: QuerySpec {
                database: "db".into(),
                table: "t".into(),
                filters: Vec::new(),
                order_by: None,
                limit: PREVIEW_LIMIT,
                offset: 0,
            },
            has_more: false,
            loading_more: false,
            builder: BuilderState::new(),
        }
    }

    fn selected_table(app: &App) -> Option<&str> {
        match app.tree_sel.as_ref() {
            Some(TreeRow::Table(_, _, name)) => Some(name.as_str()),
            _ => None,
        }
    }

    fn make_app_with_tree(ctx: egui::Context, table_count: usize) -> App {
        let mut app = make_app(ctx, make_tab(200, 8));
        app.connections.push(ConnectionConfig {
            id: 1,
            name: "Local".into(),
            kind: DriverKind::MySql,
            host: "127.0.0.1".into(),
            port: 3306,
            user: "root".into(),
            database: String::new(),
            file_path: String::new(),
        });
        app.conn_state.insert(1, ConnState::Connected);
        app.expanded_conns.insert(1);
        let mut tree = ConnTree {
            databases: vec!["bd_prueba".into()],
            expanded_dbs: HashSet::new(),
            tables: HashMap::new(),
        };
        tree.expanded_dbs.insert("bd_prueba".into());
        tree.tables.insert(
            "bd_prueba".into(),
            Ok((0..table_count)
                .map(|i| db::TableInfo {
                    name: format!("tabla_{i}"),
                    is_view: i % 7 == 0,
                })
                .collect()),
        );
        app.trees.insert(1, tree);
        app
    }

    #[test]
    fn builder_layout_uses_bottom_anchored_controls_without_order_selectors() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 8));
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1600.0, 900.0));
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui, None),
        );
        let out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui, None),
        );
        let wanted = [
            "CONSTRUCTOR DE CONSULTA",
            "Orden",
            "Límite",
            "Ver SQL",
            "Limpiar",
            "Aplicar",
            "+ Filtro",
        ];
        let mut pos: Vec<(String, f32, f32)> = Vec::new();
        for clipped in &out.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let s = text.galley.text().to_string();
                if wanted.contains(&s.as_str()) {
                    pos.push((s, text.pos.x, text.pos.y));
                }
            }
        }
        let at = |name: &str| -> (f32, f32) {
            pos.iter()
                .find(|(s, _, _)| s == name)
                .map(|(_, x, y)| (*x, *y))
                .unwrap_or_else(|| panic!("missing {name}: {pos:?}"))
        };
        assert!(!pos.iter().any(|(s, _, _)| s == "Orden"));
        let (lim_x, lim_y) = at("Límite");
        let (sql_x, sql_y) = at("Ver SQL");
        let (clean_x, clean_y) = at("Limpiar");
        let (apply_x, apply_y) = at("Aplicar");
        let (add_x, add_y) = at("+ Filtro");
        assert!(lim_x < sql_x && sql_x < clean_x && clean_x < apply_x);
        assert!(add_x < lim_x, "+ Filtro sits in the filter container left column");
        for y in [sql_y, clean_y, apply_y, add_y] {
            assert!(
                (y - lim_y).abs() < 3.0,
                "bottom controls should share the last filter row ({lim_y} vs {y})"
            );
        }
        let (_, head_y) = at("CONSTRUCTOR DE CONSULTA");
        assert!(lim_y > head_y + 12.0, "buttons moved below the header");
    }

    #[test]
    fn tree_arrows_select_rows_and_enter_acts_on_them() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        let (tx, _rx) = channel();
        app.workers.insert(1, tx);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui, None),
            );
        };
        let key = |k: egui::Key| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        run(&ctx, &mut app, vec![]);
        assert_eq!(
            app.tree_rows,
            vec![
                TreeRow::Conn(1),
                TreeRow::Db(1, "bd_prueba".into()),
                TreeRow::Table(1, "bd_prueba".into(), "tabla_0".into()),
                TreeRow::Table(1, "bd_prueba".into(), "tabla_1".into()),
                TreeRow::Table(1, "bd_prueba".into(), "tabla_2".into()),
            ]
        );
        // Down from nothing selects the first row, then walks the tree.
        run(&ctx, &mut app, vec![key(egui::Key::ArrowDown)]);
        assert_eq!(app.tree_sel, Some(TreeRow::Conn(1)));
        for _ in 0..3 {
            run(&ctx, &mut app, vec![key(egui::Key::ArrowDown)]);
        }
        assert_eq!(
            app.tree_sel,
            Some(TreeRow::Table(1, "bd_prueba".into(), "tabla_1".into()))
        );
        run(&ctx, &mut app, vec![key(egui::Key::ArrowDown)]);
        run(&ctx, &mut app, vec![key(egui::Key::ArrowDown)]);
        assert_eq!(
            app.tree_sel,
            Some(TreeRow::Table(1, "bd_prueba".into(), "tabla_2".into())),
            "clamps at the last row"
        );
        run(&ctx, &mut app, vec![key(egui::Key::ArrowUp)]);
        assert_eq!(
            app.tree_sel,
            Some(TreeRow::Table(1, "bd_prueba".into(), "tabla_1".into()))
        );
        // Enter on a table opens it in a tab.
        run(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tabs[1].table, "tabla_1");
        // Back in the tree (builder unfocused), Enter on a connection toggles.
        app.qb.focus = false;
        app.tree_sel = Some(TreeRow::Conn(1));
        run(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        assert!(!app.expanded_conns.contains(&1));
        run(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        assert!(app.expanded_conns.contains(&1));
    }

    #[test]
    fn tree_left_right_selects_parent_collapses_and_expands() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, k: Option<egui::Key>| {
            let events = k
                .map(|k| {
                    vec![egui::Event::Key {
                        key: k,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }]
                })
                .unwrap_or_default();
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui, None),
            );
        };
        use egui::Key::*;
        run(&ctx, &mut app, None);
        app.tree_sel = Some(TreeRow::Table(1, "bd_prueba".into(), "tabla_1".into()));
        run(&ctx, &mut app, Some(ArrowLeft));
        assert_eq!(app.tree_sel, Some(TreeRow::Db(1, "bd_prueba".into())));
        // Expanded db: second Left collapses it.
        assert!(app.trees[&1].expanded_dbs.contains("bd_prueba"));
        run(&ctx, &mut app, Some(ArrowLeft));
        assert!(!app.trees[&1].expanded_dbs.contains("bd_prueba"));
        assert_eq!(app.tree_sel, Some(TreeRow::Db(1, "bd_prueba".into())));
        // Collapsed db: Left selects its parent connection.
        run(&ctx, &mut app, Some(ArrowLeft));
        assert_eq!(app.tree_sel, Some(TreeRow::Conn(1)));
        // Expanded connection: Left collapses it; Right expands again.
        run(&ctx, &mut app, Some(ArrowLeft));
        assert!(!app.expanded_conns.contains(&1));
        run(&ctx, &mut app, Some(ArrowRight));
        assert!(app.expanded_conns.contains(&1));
        // Right on a collapsed db expands it when it has tables.
        app.tree_sel = Some(TreeRow::Db(1, "bd_prueba".into()));
        run(&ctx, &mut app, Some(ArrowRight));
        assert!(app.trees[&1].expanded_dbs.contains("bd_prueba"));
        // Typing while the tree owns the keyboard re-enters the filter input.
        let mut app2 = make_app_with_tree(ctx.clone(), 3);
        run(&ctx, &mut app2, None);
        app2.table_filter = "tabla_1".into();
        let fid = conn_filter_id();
        ctx.memory_mut(|m| m.request_focus(fid));
        run(&ctx, &mut app2, None);
        run(&ctx, &mut app2, Some(Enter));
        assert_eq!(selected_table(&app2), Some("tabla_1"));
        assert_ne!(ctx.memory(|m| m.focused()), Some(fid));
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Text("2".into())],
                ..Default::default()
            },
            |ui| app2.ui(ui, None),
        );
        assert_eq!(app2.table_filter, "tabla_12");
        assert_eq!(ctx.memory(|m| m.focused()), Some(fid));
    }

    #[test]
    fn column_pin_unpin_and_reorder_helpers_keep_groups_separate() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 4));
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App| {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.ui(ui, None),
            );
        };
        run(&ctx, &mut app);
        let names = |tab: &TableTab| -> Vec<String> {
            tab.grid
                .vis_order
                .iter()
                .map(|&c| tab.data.as_ref().unwrap().columns()[c].name().to_string())
                .collect()
        };
        let total = app.tabs[0].grid.col_offsets.last().copied().unwrap();
        {
            let tab = &mut app.tabs[0];
            let data = tab.data.as_ref().unwrap();
            grid_pin_column(&mut tab.grid, data, "columna_2");
            assert_eq!(tab.grid.pinned_count, 1);
            assert_eq!(names(tab)[0], "columna_2");
            assert_eq!(tab.grid.col_pos[2], 0);
            assert_eq!(
                tab.grid.col_offsets[1],
                tab.grid.widths[2],
                "pinned pane width equals the pinned column width"
            );
            assert_eq!(tab.grid.col_offsets.last().copied().unwrap(), total);
            grid_pin_column(&mut tab.grid, data, "columna_0");
            assert_eq!(tab.grid.pinned_count, 2);
            assert_eq!(
                &names(tab)[..2],
                &["columna_2".to_string(), "columna_0".to_string()]
            );
            // Reorder within the pinned group only.
            assert!(grid_move_column(&mut tab.grid, data, "columna_2", 1));
            assert_eq!(
                &names(tab)[..2],
                &["columna_0".to_string(), "columna_2".to_string()]
            );
            // Moving a pinned column "past" the group cannot cross into unpinned.
            assert!(!grid_move_column(&mut tab.grid, data, "columna_2", 5));
            assert_eq!(
                &names(tab)[..2],
                &["columna_0".to_string(), "columna_2".to_string()]
            );
            // Unpin drops it at the start of the unpinned group.
            grid_unpin_column(&mut tab.grid, data, "columna_2");
            assert_eq!(tab.grid.pinned_count, 1);
            assert_eq!(
                names(tab),
                vec![
                    "columna_0".to_string(),
                    "columna_2".to_string(),
                    "columna_1".to_string(),
                    "columna_3".to_string()
                ]
            );
            // Unpinned reorder stays after the pinned prefix.
            assert!(grid_move_column(&mut tab.grid, data, "columna_3", 1));
            assert_eq!(
                names(tab),
                vec![
                    "columna_0".to_string(),
                    "columna_2".to_string(),
                    "columna_3".to_string(),
                    "columna_1".to_string()
                ]
            );
        }
        // Visual order and pinned set survive a layout reset (re-query).
        app.tabs[0].grid.reset();
        run(&ctx, &mut app);
        assert_eq!(
            names(&app.tabs[0]),
            vec![
                "columna_0".to_string(),
                "columna_2".to_string(),
                "columna_3".to_string(),
                "columna_1".to_string()
            ]
        );
        assert_eq!(app.tabs[0].grid.pinned_count, 1);
    }

    #[test]
    fn pinned_column_is_painted_in_the_frozen_pane_left_of_the_rest() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 4));
        app.tabs[0].grid.pinned.insert("columna_1".into());
        app.tabs[0].grid.visual_names = vec![
            "columna_0".into(),
            "columna_1".into(),
            "columna_2".into(),
            "columna_3".into(),
        ];
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui, None),
        );
        assert_eq!(app.tabs[0].grid.pinned_count, 1);
        let mut found: Vec<(String, f32)> = Vec::new();
        for clipped in &out.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                let s = t.galley.text().to_string();
                if s == "columna_0" || s == "columna_1" || s == "columna_2" {
                    found.push((s, t.pos.x));
                }
            }
        }
        let x = |name: &str| {
            found
                .iter()
                .find(|(s, _)| s == name)
                .map(|(_, x)| *x)
                .unwrap_or_else(|| panic!("{name} header not painted: {found:?}"))
        };
        assert!(
            x("columna_1") < x("columna_0") && x("columna_0") < x("columna_2"),
            "pinned column must come first: {found:?}"
        );
    }

    #[test]
    fn editing_selection_visual_column_maps_to_the_reordered_data_column() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 3));
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        run(&ctx, &mut app, vec![]);
        {
            let tab = &mut app.tabs[0];
            let data = tab.data.as_ref().unwrap();
            // Visual order: col2, col0, col1 (all unpinned).
            grid_move_column(&mut tab.grid, data, "columna_2", 0);
            assert_eq!(tab.grid.vis_order[0], 2);
            tab.editable = Ok(vec!["columna_0".into()]);
            tab.grid_focus = true;
            tab.selection = Some(Selection::Cells {
                anchor_row: 0,
                anchor_col: 0,
                focus_row: 0,
                focus_col: 0,
            });
        }
        let (tx, rx) = channel();
        app.workers.insert(1, tx);
        let enter = || {
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, enter());
        let edit = app.tabs[0].edit.as_ref().expect("editing starts");
        assert_eq!(edit.col, 2, "visual position 0 is data column 2");
        assert_eq!(edit.buffer, "valor 0-2 con texto");
        app.tabs[0].edit.as_mut().unwrap().buffer = "cambiado".into();
        run(&ctx, &mut app, enter());
        match rx.try_recv() {
            Ok(db::Command::UpdateCell {
                col, column, value, ..
            }) => {
                assert_eq!(col, 2);
                assert_eq!(column, "columna_2");
                assert_eq!(value.as_deref(), Some("cambiado"));
            }
            _ => panic!("expected UpdateCell for the visual column's data column"),
        }
    }

    #[test]
    fn single_cell_edit_starts_with_all_text_selected_and_caret_at_end() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 3));
        app.tabs[0].editable = Ok(vec!["columna_0".into()]);
        app.tabs[0].grid_focus = true;
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 1,
            focus_row: 0,
            focus_col: 1,
        });
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let key = |k: egui::Key| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, key(egui::Key::Enter));
        assert!(app.tabs[0].edit.is_some());
        // Let the editor gain focus (select-all applied on the focused frame).
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, vec![egui::Event::Text("Z".into())]);
        let edit = app.tabs[0].edit.as_ref().unwrap();
        assert_eq!(edit.buffer, "Z", "typing replaces the whole selected value");
        assert!(!edit.select_all);
    }

    #[test]
    fn multi_cell_edit_is_independent_per_cell_and_commits_batch() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 3));
        app.tabs[0].editable = Ok(vec!["columna_0".into()]);
        app.tabs[0].grid_focus = true;
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 1,
            focus_row: 1,
            focus_col: 2,
        });
        let (tx, rx) = channel();
        app.workers.insert(1, tx);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let key = |k: egui::Key| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, key(egui::Key::Enter));
        let state = app.tabs[0].multi_edit.as_ref().expect("multi edit starts");
        assert_eq!(state.editors.len(), 4);
        for ed in &state.editors {
            let original: String = ed.buffer.iter().collect();
            assert_eq!(original, ed.original);
            assert_eq!((ed.anchor, ed.cursor), (0, ed.original.chars().count()));
        }
        // ArrowLeft collapses each selection to the start.
        run(&ctx, &mut app, key(egui::Key::ArrowLeft));
        for ed in &app.tabs[0].multi_edit.as_ref().unwrap().editors {
            assert_eq!((ed.anchor, ed.cursor), (0, 0));
        }
        // Typing inserts at each cell's own caret, preserving its own text.
        run(&ctx, &mut app, vec![egui::Event::Text("-Z".into())]);
        {
            let state = app.tabs[0].multi_edit.as_ref().unwrap();
            for ed in &state.editors {
                let expected = format!("-Z{}", ed.original);
                let got: String = ed.buffer.iter().collect();
                assert_eq!(got, expected, "each cell keeps its own content");
                assert_eq!(ed.cursor, 2);
            }
        }
        // Backspace deletes in every editor.
        run(&ctx, &mut app, key(egui::Key::Backspace));
        for ed in &app.tabs[0].multi_edit.as_ref().unwrap().editors {
            let got: String = ed.buffer.iter().collect();
            assert_eq!(got, format!("-{}", ed.original));
        }
        // Enter commits: one batch command with one write per changed cell.
        run(&ctx, &mut app, key(egui::Key::Enter));
        assert!(app.tabs[0].multi_edit.is_none());
        assert!(app.tabs[0].pending_update);
        match rx.try_recv() {
            Ok(db::Command::UpdateCells { updates, .. }) => {
                assert_eq!(updates.len(), 4);
                assert!(updates.iter().all(|u| u.column.starts_with("columna_")));
                assert!(updates
                    .iter()
                    .all(|u| u.value.as_deref().is_some_and(|v| v.starts_with('-'))));
            }
            _ => panic!("expected UpdateCells command"),
        }
        // Results: 3 ok, 1 failure -> partial status and local patch.
        app.handle_event(db::Event {
            conn_id: 1,
            session: 0,
            kind: db::EventKind::CellsUpdated {
                tab_id: 1,
                results: vec![
                    (0, 1, Some("-valor 0-1 con texto".into()), Ok(())),
                    (0, 2, Some("x".into()), Err("fila ya no coincide".into())),
                    (1, 1, Some("y".into()), Ok(())),
                    (1, 2, Some("z".into()), Ok(())),
                ],
            },
        });
        assert!(!app.tabs[0].pending_update);
        assert!(app.status.contains("3 celdas actualizadas"));
        assert!(app.status.contains("1 fallidas"));
        assert_eq!(
            app.tabs[0].data.as_ref().unwrap().cell(0, 1),
            CellRef::Data(b"-valor 0-1 con texto")
        );
        // Esc cancels without sending anything.
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 1,
            focus_row: 0,
            focus_col: 2,
        });
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, key(egui::Key::Enter));
        assert!(app.tabs[0].multi_edit.is_some());
        run(&ctx, &mut app, vec![egui::Event::Text("q".into())]);
        run(&ctx, &mut app, key(egui::Key::Escape));
        assert!(app.tabs[0].multi_edit.is_none());
        assert!(rx.try_recv().is_err());
        // Numeric validation blocks the commit and keeps editing.
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 0,
            focus_col: 1,
        });
        run(&ctx, &mut app, key(egui::Key::Enter));
        assert!(app.tabs[0].multi_edit.is_some());
        run(&ctx, &mut app, vec![egui::Event::Text("no-num".into())]);
        run(&ctx, &mut app, key(egui::Key::Enter));
        assert!(app.tabs[0].multi_edit.is_some());
        assert!(app.status.is_empty() || !app.status.contains("actualizadas"));
        assert!(rx.try_recv().is_err());
        run(&ctx, &mut app, key(egui::Key::Escape));
    }

    #[test]
    fn multi_edit_text_shortcuts_apply_to_every_cell() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 3));
        app.tabs[0].editable = Ok(vec!["columna_0".into()]);
        app.tabs[0].grid_focus = true;
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 1,
            focus_row: 0,
            focus_col: 2,
        });
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let key = |k: egui::Key, m: egui::Modifiers| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: m,
            }]
        };
        let ctrl = egui::Modifiers::CTRL;
        let shift = egui::Modifiers::SHIFT;
        let ctrl_shift = ctrl.plus(shift);
        let none = egui::Modifiers::NONE;
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, key(egui::Key::Enter, none));
        {
            let state = app.tabs[0].multi_edit.as_mut().expect("multi edit starts");
            assert_eq!(state.editors.len(), 2);
            for (i, ed) in state.editors.iter_mut().enumerate() {
                let text = if i == 0 {
                    "uno dos tres"
                } else {
                    "alfa_beta gamma"
                };
                ed.buffer = text.chars().collect();
                ed.anchor = ed.buffer.len();
                ed.cursor = ed.buffer.len();
            }
        }
        let snap = |app: &App| -> Vec<(usize, usize)> {
            app.tabs[0]
                .multi_edit
                .as_ref()
                .unwrap()
                .editors
                .iter()
                .map(|e| (e.anchor, e.cursor))
                .collect()
        };
        // Ctrl+Shift+Left selects the previous word in each editor.
        run(&ctx, &mut app, key(egui::Key::ArrowLeft, ctrl_shift));
        assert_eq!(snap(&app), vec![(12, 8), (15, 10)]);
        // Shift+Left extends one character, keeping each anchor.
        run(&ctx, &mut app, key(egui::Key::ArrowLeft, shift));
        assert_eq!(snap(&app), vec![(12, 7), (15, 9)]);
        // Plain Right collapses the selection to its right edge.
        run(&ctx, &mut app, key(egui::Key::ArrowRight, none));
        assert_eq!(snap(&app), vec![(12, 12), (15, 15)]);
        // Home / End move to each editor's own start / end.
        run(&ctx, &mut app, key(egui::Key::Home, none));
        assert_eq!(snap(&app), vec![(0, 0), (0, 0)]);
        // Ctrl+Right moves word by word.
        run(&ctx, &mut app, key(egui::Key::ArrowRight, ctrl));
        assert_eq!(snap(&app), vec![(3, 3), (9, 9)]);
        run(&ctx, &mut app, key(egui::Key::ArrowRight, ctrl));
        assert_eq!(snap(&app), vec![(7, 7), (15, 15)]);
        // Ctrl+Shift+Left selects words from the caret.
        run(&ctx, &mut app, key(egui::Key::ArrowLeft, ctrl_shift));
        assert_eq!(snap(&app), vec![(7, 4), (15, 10)]);
        run(&ctx, &mut app, key(egui::Key::End, none));
        assert_eq!(snap(&app), vec![(12, 12), (15, 15)]);
        // Shift+Home selects from the caret to the start.
        run(&ctx, &mut app, key(egui::Key::Home, shift));
        assert_eq!(snap(&app), vec![(12, 0), (15, 0)]);
        // Ctrl+A selects every editor's whole text (lengths differ).
        run(&ctx, &mut app, key(egui::Key::ArrowRight, none));
        run(&ctx, &mut app, key(egui::Key::A, ctrl));
        assert_eq!(snap(&app), vec![(0, 12), (0, 15)]);
        // Ctrl+Home / Ctrl+Shift+End behave like Home/End on single-line cells.
        run(&ctx, &mut app, key(egui::Key::Home, ctrl));
        assert_eq!(snap(&app), vec![(0, 0), (0, 0)]);
        run(&ctx, &mut app, key(egui::Key::End, ctrl_shift));
        assert_eq!(snap(&app), vec![(0, 12), (0, 15)]);
        run(&ctx, &mut app, key(egui::Key::ArrowLeft, none));
        assert_eq!(snap(&app), vec![(0, 0), (0, 0)]);
    }

    #[test]
    fn table_filter_does_not_auto_expand_or_block_disconnected_connections() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 2);
        app.connections.push(ConnectionConfig {
            id: 2,
            name: "Offline".into(),
            kind: DriverKind::MySql,
            host: "127.0.0.1".into(),
            port: 3306,
            user: "root".into(),
            database: String::new(),
            file_path: String::new(),
        });
        app.conn_state.insert(2, ConnState::Idle);
        app.table_filter = "tabla_".into();
        app.sync_filter_collapse();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| app.ui(ui, None));
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            !texts.iter().any(|t| t.contains("Doble clic para conectar")),
            "idle connection must stay collapsed under a table filter"
        );
        assert!(!app.expanded_conns.contains(&2));
        // Mouse/Enter toggle still works and stays independent of filter state.
        app.toggle_conn_expanded(2);
        assert!(app.expanded_conns.contains(&2));
        assert!(!app.filter_collapsed_conns.contains(&2));
        app.toggle_conn_expanded(2);
        assert!(!app.expanded_conns.contains(&2));
    }

    #[test]
    fn middle_click_on_tab_closes_it() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(2, 2));
        let mut second = make_tab(2, 2);
        second.id = 2;
        second.table = "tabla_2".into();
        app.tabs.push(second);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| {
                egui::CentralPanel::no_frame().show(ui, |ui| app.tab_strip(ui));
            });
        };
        let pos = Pos2::new(30.0, 14.0);
        run(&ctx, &mut app, vec![egui::Event::PointerMoved(pos)]);
        run(
            &ctx,
            &mut app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Middle,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.tabs.len(), 2);
        run(
            &ctx,
            &mut app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Middle,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.tabs.len(), 1, "middle click closes the tab under the pointer");
        assert_eq!(app.tabs[0].id, 2);
    }
    #[test]
    fn scrolling_near_end_requests_next_page_and_appends_rows() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(200, 4));
        {
            let tab = &mut app.tabs[0];
            tab.has_more = true;
            tab.pending = false;
            tab.scroll.y = 200.0 * GRID_ROW_H;
            tab.selection = Some(Selection::Cells {
                anchor_row: 1,
                anchor_col: 1,
                focus_row: 1,
                focus_col: 1,
            });
        }
        let (tx, rx) = channel();
        app.workers.insert(1, tx);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        run(&ctx, &mut app);
        match rx.try_recv() {
            Ok(db::Command::LoadTable {
                spec,
                append,
                tab_id,
                ..
            }) => {
                assert!(append, "next page is an append request");
                assert_eq!(tab_id, 1);
                assert_eq!(spec.offset, 200);
                assert_eq!(spec.limit, PREVIEW_LIMIT);
                assert_eq!(spec.database, "db");
            }
            _ => panic!("expected LoadTable append command"),
        }
        assert!(app.tabs[0].loading_more);
        let mut page = DataSetBuilder::new(
            (0..4).map(|c| (format!("columna_{c}"), c % 3 == 0)),
        );
        for row in 0..50 {
            for col in 0..4 {
                page.push_text(col, &format!("pagina {row}-{col}"));
            }
            page.end_row();
        }
        app.handle_event(db::Event {
            conn_id: 1,
            session: 0,
            kind: db::EventKind::TableData {
                tab_id: 1,
                append: true,
                result: Ok(db::TableData {
                    data: page.finish(),
                    elapsed_ms: 3,
                    editable: Ok(vec![]),
                    has_more: false,
                }),
            },
        });
        let tab = &app.tabs[0];
        assert_eq!(tab.data.as_ref().unwrap().row_count(), 250);
        assert!(!tab.has_more);
        assert!(!tab.loading_more);
        assert_eq!(
            tab.data.as_ref().unwrap().cell(249, 0),
            CellRef::Data(b"pagina 49-0")
        );
        assert_eq!(
            tab.selection,
            Some(Selection::Cells {
                anchor_row: 1,
                anchor_col: 1,
                focus_row: 1,
                focus_col: 1,
            }),
            "appending keeps the selection"
        );
        assert!(app.status.contains("250 filas (fin)"), "{}", app.status);
    }

    #[test]
    fn wheel_scroll_reaching_bottom_triggers_append_request() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(200, 4));
        app.tabs[0].has_more = true;
        app.tabs[0].pending = false;
        let (tx, rx) = channel();
        app.workers.insert(1, tx);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let pointer = Pos2::new(700.0, 400.0);
        run(&ctx, &mut app, vec![egui::Event::PointerMoved(pointer)]);
        run(
            &ctx,
            &mut app,
            vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: Vec2::new(0.0, -100.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(app.tabs[0].scroll.y > 0.0);
        match rx.try_recv() {
            Ok(db::Command::LoadTable { spec, append, .. }) => {
                assert!(append);
                assert_eq!(spec.offset, 200);
            }
            other => panic!("expected LoadTable append, got {:?}", other.is_ok()),
        }
    }

    #[test]
    fn near_end_threshold_detects_bottom_rows() {
        assert!(!is_near_end(0.0, 300.0, 200, 10));
        assert!(!is_near_end(0.0, 300.0, 40, 10));
        assert!(is_near_end(0.0, 300.0, 22, 10)); // 9 rows below the view
        assert!(is_near_end(200.0 * GRID_ROW_H, 300.0, 200, 10));
        assert!(!is_near_end(0.0, 300.0, 0, 10));
    }

    #[test]
    fn no_pk_table_commits_using_every_column_as_identity() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(3, 3));
        app.tabs[0].editable = Ok(vec![]);
        app.tabs[0].grid_focus = true;
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 1,
            anchor_col: 1,
            focus_row: 1,
            focus_col: 1,
        });
        let (tx, rx) = channel();
        app.workers.insert(1, tx);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let key = |k: egui::Key| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, key(egui::Key::Enter));
        assert!(app.tabs[0].edit.is_some(), "no-PK table is editable");
        app.tabs[0].edit.as_mut().unwrap().buffer = "nuevo".into();
        run(&ctx, &mut app, key(egui::Key::Enter));
        match rx.try_recv() {
            Ok(db::Command::UpdateCell {
                column, pk, value, ..
            }) => {
                assert_eq!(column, "columna_1");
                assert_eq!(value.as_deref(), Some("nuevo"));
                assert_eq!(
                    pk,
                    vec![
                        (
                            "columna_0".to_string(),
                            Some("valor 1-0 con texto".to_string())
                        ),
                        (
                            "columna_1".to_string(),
                            Some("valor 1-1 con texto".to_string())
                        ),
                        (
                            "columna_2".to_string(),
                            Some("valor 1-2 con texto".to_string())
                        ),
                    ],
                    "all columns identify the row when there is no PK"
                );
            }
            _ => panic!("expected UpdateCell command"),
        }
    }

    #[test]
    fn right_arrow_connects_idle_connection_and_loads_db_tables() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        let (tx, rx) = channel();
        app.workers.insert(1, tx);
        app.passwords.insert(1, "secret".into());
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, k: Option<egui::Key>| {
            let events = k
                .map(|k| {
                    vec![egui::Event::Key {
                        key: k,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }]
                })
                .unwrap_or_default();
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui, None),
            );
        };
        // Collapsed database with unknown tables: Right opens it and asks
        // the worker for its table list.
        app.trees.get_mut(&1).unwrap().expanded_dbs.clear();
        app.trees.get_mut(&1).unwrap().tables.clear();
        app.tree_sel = Some(TreeRow::Db(1, "bd_prueba".into()));
        run(&ctx, &mut app, None);
        run(&ctx, &mut app, Some(egui::Key::ArrowRight));
        assert!(app.trees[&1].expanded_dbs.contains("bd_prueba"));
        match rx.try_recv() {
            Ok(db::Command::LoadTables { database, .. }) => {
                assert_eq!(database, "bd_prueba")
            }
            _ => panic!("expected LoadTables command"),
        }
        // Idle connection: Right starts connecting (same as Enter).
        app.conn_state.remove(&1);
        app.tree_sel = Some(TreeRow::Conn(1));
        run(&ctx, &mut app, None);
        run(&ctx, &mut app, Some(egui::Key::ArrowRight));
        assert!(matches!(
            app.conn_state.get(&1),
            Some(ConnState::Connecting)
        ));
        assert!(matches!(rx.try_recv(), Ok(db::Command::Connect { .. })));
    }

    #[test]
    fn tree_collapse_expand_works_while_filtering() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, k: Option<egui::Key>| {
            let events = k
                .map(|k| {
                    vec![egui::Event::Key {
                        key: k,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }]
                })
                .unwrap_or_default();
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui, None),
            );
        };
        use egui::Key::*;
        app.table_filter = "tabla_".into();
        run(&ctx, &mut app, None);
        assert!(app.tree_rows.contains(&TreeRow::Table(1, "bd_prueba".into(), "tabla_1".into())));
        app.tree_sel = Some(TreeRow::Table(1, "bd_prueba".into(), "tabla_1".into()));
        run(&ctx, &mut app, Some(ArrowLeft));
        assert_eq!(app.tree_sel, Some(TreeRow::Db(1, "bd_prueba".into())));
        // Second Left collapses the db inside the filtered view only.
        run(&ctx, &mut app, Some(ArrowLeft));
        assert!(app.filter_collapsed_dbs.contains(&(1, "bd_prueba".into())));
        assert!(app.trees[&1].expanded_dbs.contains("bd_prueba"));
        run(&ctx, &mut app, None);
        assert_eq!(
            app.tree_rows,
            vec![TreeRow::Conn(1), TreeRow::Db(1, "bd_prueba".into())]
        );
        // Collapsed db: Left selects the parent connection; Left again
        // collapses the connection's filtered matches.
        run(&ctx, &mut app, Some(ArrowLeft));
        assert_eq!(app.tree_sel, Some(TreeRow::Conn(1)));
        run(&ctx, &mut app, Some(ArrowLeft));
        assert!(app.filter_collapsed_conns.contains(&1));
        run(&ctx, &mut app, None);
        assert_eq!(app.tree_rows, vec![TreeRow::Conn(1)]);
        // Right expands back: connection, then database.
        run(&ctx, &mut app, Some(ArrowRight));
        assert!(!app.filter_collapsed_conns.contains(&1));
        app.tree_sel = Some(TreeRow::Db(1, "bd_prueba".into()));
        run(&ctx, &mut app, Some(ArrowRight));
        assert!(!app.filter_collapsed_dbs.contains(&(1, "bd_prueba".into())));
        run(&ctx, &mut app, None);
        assert!(app.tree_rows.contains(&TreeRow::Table(1, "bd_prueba".into(), "tabla_0".into())));
        // Enter toggles the filtered collapse too.
        app.tree_sel = Some(TreeRow::Db(1, "bd_prueba".into()));
        run(&ctx, &mut app, Some(Enter));
        assert!(app.filter_collapsed_dbs.contains(&(1, "bd_prueba".into())));
        // Changing the filter text forgets manual collapses.
        app.table_filter = "tabla_2".into();
        run(&ctx, &mut app, None);
        assert!(app.filter_collapsed_dbs.is_empty());
        assert!(app.filter_collapsed_conns.is_empty());
        assert!(app.tree_rows.contains(&TreeRow::Table(1, "bd_prueba".into(), "tabla_2".into())));
    }

    #[test]
    fn header_sort_triangle_cycles_asc_desc_and_switches_column() {
        let mut builder = BuilderState::new();
        apply_header_sort(&mut builder, "columna_1");
        assert_eq!(builder.order_column.as_deref(), Some("columna_1"));
        assert_eq!(builder.order_dir, SortDir::Desc, "first click inverts the default ASC");
        apply_header_sort(&mut builder, "columna_1");
        assert_eq!(builder.order_dir, SortDir::Asc);
        apply_header_sort(&mut builder, "columna_1");
        assert_eq!(builder.order_dir, SortDir::Desc);
        apply_header_sort(&mut builder, "columna_2");
        assert_eq!(builder.order_column.as_deref(), Some("columna_2"));
        assert_eq!(builder.order_dir, SortDir::Desc);
    }

    #[test]
    fn custom_column_width_is_kept_across_layout_and_requery() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 3));
        app.tabs[0].grid.custom.insert("columna_1".into(), 210.0);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui, None),
        );
        assert_eq!(app.tabs[0].grid.widths[1], 210.0);
        assert_eq!(
            app.tabs[0].grid.col_offsets[2] - app.tabs[0].grid.col_offsets[1],
            210.0
        );
        // A re-query resets the layout but keeps the user's width.
        app.tabs[0].grid.reset();
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui, None),
        );
        assert_eq!(app.tabs[0].grid.widths[1], 210.0);
    }

    #[test]
    fn cell_edit_enter_commits_with_pk_update_escape_cancels() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 3));
        app.tabs[0].editable = Ok(vec!["columna_0".into()]);
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 1,
            focus_row: 0,
            focus_col: 1,
        });
        app.tabs[0].grid_focus = true;
        let (tx, rx) = channel();
        app.workers.insert(1, tx);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let enter = || {
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, enter());
        let edit = app.tabs[0].edit.as_ref().expect("Enter starts editing");
        assert_eq!(edit.row, 0);
        assert_eq!(edit.col, 1);
        assert_eq!(edit.buffer, "valor 0-1 con texto");
        // Invalid numeric value keeps the editor open with a message.
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 0,
            anchor_col: 0,
            focus_row: 0,
            focus_col: 0,
        });
        app.tabs[0].edit = None;
        run(&ctx, &mut app, enter());
        app.tabs[0].edit.as_mut().unwrap().buffer = "no-numero".into();
        run(&ctx, &mut app, enter());
        assert!(app.tabs[0].edit.is_some());
        assert!(app.status.contains("Valor numérico no válido"));
        assert!(rx.try_recv().is_err());
        // Valid edit: Enter commits and dispatches the UPDATE command.
        app.tabs[0].edit = None;
        run(&ctx, &mut app, enter());
        app.tabs[0].edit.as_mut().unwrap().buffer = "42".into();
        run(&ctx, &mut app, enter());
        assert!(app.tabs[0].edit.is_none());
        assert!(app.tabs[0].pending_update);
        match rx.try_recv() {
            Ok(db::Command::UpdateCell {
                row,
                col,
                column,
                pk,
                value,
                database,
                table,
                ..
            }) => {
                assert_eq!((row, col), (0, 0));
                assert_eq!(column, "columna_0");
                assert_eq!(value.as_deref(), Some("42"));
                assert_eq!(
                    pk,
                    vec![("columna_0".to_string(), Some("valor 0-0 con texto".to_string()))]
                );
                assert_eq!((database.as_str(), table.as_str()), ("db", "t"));
            }
            _ => panic!("expected UpdateCell command"),
        }
        // Success event patches the local cell and clears pending_update.
        app.handle_event(db::Event {
            conn_id: 1,
            session: 0,
            kind: db::EventKind::CellUpdated {
                tab_id: 1,
                row: 0,
                col: 0,
                value: Some("42".into()),
                result: Ok(()),
            },
        });
        assert!(!app.tabs[0].pending_update);
        assert_eq!(
            app.tabs[0].data.as_ref().unwrap().cell(0, 0),
            CellRef::Data(b"42")
        );
        // Escape cancels without sending anything.
        app.tabs[0].selection = Some(Selection::Cells {
            anchor_row: 1,
            anchor_col: 2,
            focus_row: 1,
            focus_col: 2,
        });
        run(&ctx, &mut app, enter());
        assert!(app.tabs[0].edit.is_some());
        app.tabs[0].edit.as_mut().unwrap().buffer = "x".into();
        run(
            &ctx,
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(app.tabs[0].edit.is_none());
        assert!(rx.try_recv().is_err());
        // Read-only table: Enter explains why it cannot edit.
        app.tabs[0].editable = Err("es una vista: solo lectura".into());
        run(&ctx, &mut app, enter());
        assert!(app.tabs[0].edit.is_none());
        assert!(app.status.contains("Edición deshabilitada"));
    }

    #[test]
    fn filter_and_tree_share_one_selection() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui, None),
            );
        };
        let arrow = |k: egui::Key| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        // Filter search picks tabla_1 (Enter), then blur the input and keep
        // navigating the tree: the same selection moves, no second one appears.
        app.table_filter = "tabla_1".into();
        run(&ctx, &mut app, vec![]);
        let fid = conn_filter_id();
        ctx.memory_mut(|m| m.request_focus(fid));
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, arrow(egui::Key::Enter));
        assert_eq!(selected_table(&app), Some("tabla_1"));
        ctx.memory_mut(|m| m.surrender_focus(fid));
        app.table_filter.clear();
        run(&ctx, &mut app, vec![]);
        // tree_rows: Conn, Db, tabla_0, tabla_1, tabla_2; Down moves on.
        run(&ctx, &mut app, arrow(egui::Key::ArrowDown));
        assert_eq!(selected_table(&app), Some("tabla_2"));
        run(&ctx, &mut app, arrow(egui::Key::ArrowUp));
        run(&ctx, &mut app, arrow(egui::Key::ArrowUp));
        assert_eq!(selected_table(&app), Some("tabla_0"));
    }

    #[test]
    fn type_to_filter_captures_text_when_nothing_has_focus() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(20, 4));
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Text("ta".into())],
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        // The captured text leaves the caret at the end, so the next keystroke
        // typed into the now-focused input appends instead of prepending.
        let fid = conn_filter_id();
        let st = egui::text_edit::TextEditState::load(&ctx, fid).unwrap();
        assert_eq!(
            st.cursor.char_range().map(|r| r.primary),
            Some(egui::text::CCursor::new(2)),
            "caret must sit after the typed text"
        );
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Text("b".into())],
                ..Default::default()
            },
            |ui| app.ui(ui, None),
        );
        assert_eq!(app.table_filter, "tab", "next keystroke appends to the filter");
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(conn_filter_id()),
            "filter input takes keyboard focus"
        );
    }

    #[test]
    fn ghost_completion_is_painted_and_not_clipped_away() {
        fn walk(sh: &egui::Shape, needle: &str, out: &mut Vec<(String, Pos2)>) {
            match sh {
                egui::Shape::Text(t) => {
                    let s = t.galley.text().to_string();
                    if s == needle {
                        out.push((s, t.pos));
                    }
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, needle, out);
                    }
                }
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        app.conn_state.insert(1, ConnState::Connected);
        app.trees.insert(
            1,
            ConnTree {
                databases: vec!["bd".into()],
                expanded_dbs: HashSet::new(),
                tables: HashMap::from([(
                    "bd".to_string(),
                    Ok(vec![db::TableInfo { name: "ventas_2024".into(), is_view: false }]),
                )]),
            },
        );
        app.table_filter = "ven".into();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0))),
            ..Default::default()
        };
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let mut run = |events: Vec<egui::Event>| -> egui::FullOutput {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui, None),
            )
        };
        // Unfocused input: no ghost suffix.
        let out = run(vec![]);
        let mut hits = Vec::new();
        for cs in &out.shapes {
            walk(&cs.shape, "tas_2024", &mut hits);
        }
        assert!(hits.is_empty(), "unfocused input shows no ghost: {hits:?}");
        // Focused: ghost is painted once and not clipped away.
        let fid = conn_filter_id();
        ctx.memory_mut(|m| m.request_focus(fid));
        let out = run(vec![]);
        let mut hits = Vec::new();
        for cs in &out.shapes {
            walk(&cs.shape, "tas_2024", &mut hits);
            if let egui::Shape::Text(t) = &cs.shape {
                if t.galley.text() == "tas_2024" {
                    assert!(
                        cs.clip_rect.max.x > t.pos.x + 1.0 && cs.clip_rect.max.y > t.pos.y,
                        "ghost clip {:?} hides text at {:?}",
                        cs.clip_rect,
                        t.pos
                    );
                }
            }
        }
        assert_eq!(hits.len(), 1, "ghost suffix must be painted once: {hits:?}");
    }

    #[test]
    fn tab_in_the_filter_completes_and_never_leaves_the_input() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        app.conn_state.insert(1, ConnState::Connected);
        app.trees.insert(
            1,
            ConnTree {
                databases: vec!["bd".into()],
                expanded_dbs: HashSet::new(),
                tables: HashMap::from([(
                    "bd".to_string(),
                    Ok(vec![db::TableInfo { name: "ventas_2024".into(), is_view: false }]),
                )]),
            },
        );
        app.table_filter = "ven".into();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let key = |k: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        run(&ctx, &mut app, vec![]);
        let fid = conn_filter_id();
        ctx.memory_mut(|m| m.request_focus(fid));
        // One settled frame lets the TextEdit install its focus lock filter.
        run(&ctx, &mut app, vec![]);
        assert_eq!(ctx.memory(|m| m.focused()), Some(fid));
        run(&ctx, &mut app, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
        assert_eq!(app.table_filter, "ventas_2024", "Tab completes the suggestion");
        assert_eq!(ctx.memory(|m| m.focused()), Some(fid), "focus stays in the filter");
        // With nothing left to complete, Tab is swallowed and Enter does not
        // reach the clear button (filter must survive).
        run(&ctx, &mut app, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
        assert_eq!(ctx.memory(|m| m.focused()), Some(fid), "Tab never leaves the input");
        run(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(app.table_filter, "ventas_2024", "Enter must not clear the filter");
        assert_ne!(
            ctx.memory(|m| m.focused()),
            Some(fid),
            "Enter leaves the filter input"
        );
    }

    #[test]
    fn enter_opens_the_selected_table_instead_of_completing() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        app.conn_state.insert(1, ConnState::Connected);
        let (tx, _rx) = channel();
        app.workers.insert(1, tx);
        app.trees.insert(
            1,
            ConnTree {
                databases: vec!["bd".into()],
                expanded_dbs: HashSet::new(),
                tables: HashMap::from([(
                    "bd".to_string(),
                    Ok(vec![
                        db::TableInfo { name: "ventas_2024".into(), is_view: false },
                        db::TableInfo { name: "ventas_2023".into(), is_view: false },
                    ]),
                )]),
            },
        );
        app.table_filter = "ven".into();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let key = |k: egui::Key| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, vec![]);
        let fid = conn_filter_id();
        ctx.memory_mut(|m| m.request_focus(fid));
        run(&ctx, &mut app, vec![]);
        // No selection yet: Enter ends the search and selects the nearest
        // table (it does NOT autocomplete the text nor open anything).
        run(&ctx, &mut app, key(egui::Key::Enter));
        assert_eq!(app.table_filter, "ven", "Enter must not rewrite the filter");
        assert_eq!(selected_table(&app), Some("ventas_2023"));
        assert_ne!(
            ctx.memory(|m| m.focused()),
            Some(conn_filter_id()),
            "Enter hands focus to the tree selection"
        );
        assert!(app.tabs.iter().all(|t| t.table != "ventas_2023"));
        // Second Enter opens the selected table.
        run(&ctx, &mut app, key(egui::Key::Enter));
        let opened = app.tabs.iter().find(|t| t.table == "ventas_2023");
        assert!(opened.is_some(), "selected table opens in a tab");
        assert_eq!(app.active_tab, opened.map(|t| t.id));
    }

    #[test]
    fn arrows_navigate_filtered_tables_from_exact_or_nearest() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx.clone(), 3);
        app.conn_state.insert(1, ConnState::Connected);
        app.trees.insert(
            1,
            ConnTree {
                databases: vec!["bd".into()],
                expanded_dbs: HashSet::new(),
                tables: HashMap::from([(
                    "bd".to_string(),
                    Ok(vec![
                        db::TableInfo { name: "clientes".into(), is_view: false },
                        db::TableInfo { name: "ventas_2024".into(), is_view: false },
                        db::TableInfo { name: "ventas_2023".into(), is_view: false },
                        db::TableInfo { name: "ventas_historicas".into(), is_view: false },
                    ]),
                )]),
            },
        );
        app.table_filter = "ven".into();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let arrow = |k: egui::Key| {
            vec![egui::Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, vec![]);
        let fid = conn_filter_id();
        ctx.memory_mut(|m| m.request_focus(fid));
        run(&ctx, &mut app, vec![]);
        // First press: no exact match for "ven" -> nearest prefix match.
        run(&ctx, &mut app, arrow(egui::Key::ArrowDown));
        assert_eq!(
            app.tree_sel,
            Some(TreeRow::Table(1, "bd".into(), "ventas_2023".into()))
        );
        // Next/previous in tree order.
        run(&ctx, &mut app, arrow(egui::Key::ArrowDown));
        assert_eq!(selected_table(&app), Some("ventas_historicas"));
        run(&ctx, &mut app, arrow(egui::Key::ArrowUp));
        assert_eq!(selected_table(&app), Some("ventas_2023"));
        // Exact name match wins as the first pick; Left/Right don't touch it.
        // Arrows surrender the input focus, so re-focus before searching again.
        app.table_filter = "VENTAS_2024".into();
        ctx.memory_mut(|m| m.request_focus(fid));
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, arrow(egui::Key::ArrowDown));
        assert_eq!(selected_table(&app), Some("ventas_2024"));
        run(&ctx, &mut app, arrow(egui::Key::ArrowRight));
        assert_eq!(selected_table(&app), Some("ventas_2024"));
        assert_ne!(ctx.memory(|m| m.focused()), Some(fid), "focus left the filter");
    }

    #[test]
    fn builder_keyboard_flow_and_disabled_filter_semantics() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(20, 4));
        let (tx, _rx) = channel();
        app.workers.insert(1, tx);
        app.focus_builder(0);
        assert_eq!(app.qb.cursor, (0, BuilderStep::Column));
        assert!(
            app.qb
                .popup
                .as_ref()
                .is_some_and(|p| p.row == 0 && p.step == BuilderStep::Column),
            "focusing a selector opens its menu right away"
        );
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let text = |t: &str| vec![egui::Event::Text(t.into())];
        let key = |k: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        run(&ctx, &mut app, vec![]);
        // Type-to-search column: dropdown opens filtered, closest highlighted.
        run(&ctx, &mut app, text("colu"));
        let pop = app.qb.popup.clone().expect("column popup opens on typing");
        assert_eq!(pop.search, "colu");
        assert_eq!(pop.highlight, 0);
        // Down + Enter picks the second match and advances to Operator.
        run(&ctx, &mut app, vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)]);
        run(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(
            app.tabs[0].builder.filters[0].column.as_deref(),
            Some("columna_1")
        );
        assert_eq!(app.qb.cursor, (0, BuilderStep::Operator));
        assert!(
            app.qb
                .popup
                .as_ref()
                .is_some_and(|p| p.row == 0 && p.step == BuilderStep::Operator),
            "advancing to Operator opens its menu right away"
        );
        // Garbage search never commits an invalid operator: Enter keeps the
        // popup open and the stored operator unchanged.
        run(&ctx, &mut app, text("zzz"));
        run(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(app.tabs[0].builder.filters[0].operator, Operator::Eq);
        assert!(app.qb.popup.is_some());
        for _ in 0..3 {
            run(&ctx, &mut app, vec![key(egui::Key::Backspace, egui::Modifiers::NONE)]);
        }
        assert_eq!(app.qb.popup.as_ref().map(|p| p.search.as_str()), Some(""));
        // Operator search + Enter advances to Value.
        run(&ctx, &mut app, text("cont"));
        run(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        let f0 = &app.tabs[0].builder.filters[0];
        assert_eq!(f0.operator, Operator::Contains);
        assert!(f0.operator_confirmed);
        assert_eq!(app.qb.cursor, (0, BuilderStep::Value));
        // Value: typing goes to the text field; Enter adds a new filter row.
        run(&ctx, &mut app, text("abc"));
        assert_eq!(app.tabs[0].builder.filters[0].value, "abc");
        run(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(app.tabs[0].builder.filters.len(), 2);
        assert_eq!(app.qb.cursor, (1, BuilderStep::Column));
        assert_eq!(app.tabs[0].builder.filters[1].join, Join::And);
        // Empty value: Enter must not add a row.
        app.qb.cursor = (1, BuilderStep::Value);
        app.tabs[0].builder.filters[1].column = Some("columna_0".into());
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(app.tabs[0].builder.filters.len(), 2);
        // Cursor rule on refocus: last filter with column but operator not
        // confirmed lands on Operator; trailing disabled rows are skipped.
        app.tabs[0].builder.filters[1].operator_confirmed = false;
        assert_eq!(app.tabs[0].builder.initial_step(), (1, BuilderStep::Operator));
        app.tabs[0].builder.filters[1].enabled = false;
        assert_eq!(app.tabs[0].builder.initial_step(), (0, BuilderStep::Value));
        // Disabled filters stay out of SQL and validation.
        let cols = vec!["columna_0".to_string(), "columna_1".to_string()];
        assert!(app.tabs[0].builder.to_spec("db", "t", &cols).is_ok());
        let spec = app.tabs[0].builder.to_spec("db", "t", &cols).unwrap();
        assert_eq!(spec.filters.len(), 1);
        assert_eq!(spec.filters[0].column, "columna_1");
        // Ctrl+Enter runs the query from any step.
        run(
            &ctx,
            &mut app,
            vec![key(egui::Key::Enter, egui::Modifiers::CTRL)],
        );
        assert!(app.tabs[0].pending, "Ctrl+Enter applies the query");
        assert!(app.qb.focus, "builder keeps keyboard focus after applying");
    }

    #[test]
    fn delete_key_removes_the_filter_under_the_cursor() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(5, 3));
        app.tabs[0].builder.filters = vec![
            FilterDraft {
                column: Some("columna_0".into()),
                operator: Operator::Eq,
                value: "a".into(),
                join: Join::And,
                enabled: true,
                operator_confirmed: true,
            },
            FilterDraft {
                column: Some("columna_1".into()),
                operator: Operator::Eq,
                value: String::new(),
                join: Join::And,
                enabled: true,
                operator_confirmed: false,
            },
        ];
        app.qb.focus = true;
        app.qb.cursor = (1, BuilderStep::Column);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let del = || {
            vec![egui::Event::Key {
                key: egui::Key::Delete,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, del());
        assert_eq!(app.tabs[0].builder.filters.len(), 1);
        assert_eq!(app.tabs[0].builder.filters[0].column.as_deref(), Some("columna_0"));
        assert_eq!(app.qb.cursor, (0, BuilderStep::Value));
        // Last remaining filter is kept (× is disabled too).
        run(&ctx, &mut app, del());
        assert_eq!(app.tabs[0].builder.filters.len(), 1);
        assert_eq!(app.qb.cursor, (0, BuilderStep::Value));
        // Delete also removes the row when the cursor sits on the Value step.
        app.tabs[0].builder.filters = vec![
            FilterDraft {
                column: Some("columna_0".into()),
                operator: Operator::Eq,
                value: "a".into(),
                join: Join::And,
                enabled: true,
                operator_confirmed: true,
            },
            FilterDraft {
                column: Some("columna_1".into()),
                operator: Operator::Eq,
                value: "b".into(),
                join: Join::And,
                enabled: true,
                operator_confirmed: true,
            },
        ];
        app.qb.cursor = (0, BuilderStep::Value);
        run(&ctx, &mut app, vec![]);
        run(&ctx, &mut app, del());
        assert_eq!(app.tabs[0].builder.filters.len(), 1);
        assert_eq!(app.tabs[0].builder.filters[0].column.as_deref(), Some("columna_1"));
        assert_eq!(app.qb.cursor, (0, BuilderStep::Value));
    }

    #[test]
    fn builder_validates_in_and_between_values() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx, make_tab(5, 3));
        let cols = vec!["columna_0".to_string(), "columna_1".to_string()];
        let set = |app: &mut App, op: Operator, value: &str| {
            app.tabs[0].builder.filters = vec![FilterDraft {
                column: Some("columna_0".into()),
                operator: op,
                value: value.into(),
                join: Join::And,
                enabled: true,
                operator_confirmed: true,
            }];
        };
        set(&mut app, Operator::In, "a, b");
        let spec = app.tabs[0].builder.to_spec("db", "t", &cols).unwrap();
        assert_eq!(spec.filters[0].operator, Operator::In);
        set(&mut app, Operator::In, " , ,");
        assert!(app.tabs[0].builder.to_spec("db", "t", &cols).is_err());
        set(&mut app, Operator::Between, "10, 20");
        assert!(app.tabs[0].builder.to_spec("db", "t", &cols).is_ok());
        set(&mut app, Operator::Between, "10");
        assert!(app.tabs[0].builder.to_spec("db", "t", &cols).is_err());
        set(&mut app, Operator::Between, "10, 20, 30");
        assert!(app.tabs[0].builder.to_spec("db", "t", &cols).is_err());
    }

    #[test]
    fn builder_tab_navigation_moves_only_and_commits_highlighted() {
        let ctx = egui::Context::default();
        let mut app = make_app(ctx.clone(), make_tab(20, 4));
        app.tabs[0].builder.filters = vec![
            FilterDraft {
                column: Some("columna_0".into()),
                operator: Operator::Eq,
                value: "a".into(),
                join: Join::And,
                enabled: true,
                operator_confirmed: true,
            },
            FilterDraft {
                column: Some("columna_1".into()),
                operator: Operator::Eq,
                value: String::new(),
                join: Join::And,
                enabled: false,
                operator_confirmed: true,
            },
            FilterDraft {
                column: Some("columna_2".into()),
                operator: Operator::IsNull,
                value: String::new(),
                join: Join::Or,
                enabled: true,
                operator_confirmed: true,
            },
        ];
        app.qb.focus = true;
        app.qb.cursor = (0, BuilderStep::Value);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let run = |ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            app.preprocess_input(&mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, None));
        };
        let tab = |shift: bool| {
            vec![egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: if shift {
                    egui::Modifiers::SHIFT
                } else {
                    egui::Modifiers::NONE
                },
            }]
        };
        run(&ctx, &mut app, vec![]);
        // Tab from Value of row 0 jumps to Column of the next ENABLED row (2),
        // skipping the disabled row 1, and opens its menu.
        run(&ctx, &mut app, tab(false));
        assert_eq!(app.qb.cursor, (2, BuilderStep::Column));
        assert!(app
            .qb
            .popup
            .as_ref()
            .is_some_and(|p| p.row == 2 && p.step == BuilderStep::Column));
        // Tab on Column commits the highlighted option and moves to Operator.
        run(&ctx, &mut app, tab(false));
        assert_eq!(app.qb.cursor, (2, BuilderStep::Operator));
        assert_eq!(app.tabs[0].builder.filters[2].column.as_deref(), Some("columna_2"));
        assert!(app
            .qb
            .popup
            .as_ref()
            .is_some_and(|p| p.row == 2 && p.step == BuilderStep::Operator));
        // Tab on Operator with a no-value operator commits it and, having no
        // next filter, stays put WITHOUT adding a row.
        run(&ctx, &mut app, tab(false));
        assert_eq!(app.tabs[0].builder.filters[2].operator, Operator::IsNull);
        assert_eq!(app.qb.cursor, (2, BuilderStep::Operator));
        assert_eq!(app.tabs[0].builder.filters.len(), 3, "Tab never adds filters");
        // Shift+Tab walks back in exact reverse order, skipping disabled rows.
        run(&ctx, &mut app, tab(true));
        assert_eq!(app.qb.cursor, (2, BuilderStep::Column));
        run(&ctx, &mut app, tab(true));
        assert_eq!(app.qb.cursor, (0, BuilderStep::Value));
        assert!(app.qb.popup.is_none(), "Value has no menu");
        run(&ctx, &mut app, tab(true));
        assert_eq!(app.qb.cursor, (0, BuilderStep::Operator));
        // Tab on the last Value of the last row stays there (no new filter).
        app.tabs[0].builder.filters = vec![FilterDraft {
            column: Some("columna_0".into()),
            operator: Operator::Eq,
            value: "x".into(),
            join: Join::And,
            enabled: true,
            operator_confirmed: true,
        }];
        app.qb.cursor = (0, BuilderStep::Value);
        app.qb.popup = None;
        run(&ctx, &mut app, tab(false));
        assert_eq!(app.qb.cursor, (0, BuilderStep::Value));
        assert_eq!(app.tabs[0].builder.filters.len(), 1);
    }

    #[test]
    fn filter_suggestion_prefers_prefix_matches_over_substrings() {
        let ctx = egui::Context::default();
        let mut app = make_app_with_tree(ctx, 3);
        app.conn_state.insert(1, ConnState::Connected);
        app.trees.insert(
            1,
            ConnTree {
                databases: vec!["bd".into()],
                expanded_dbs: HashSet::new(),
                tables: HashMap::from([(
                    "bd".to_string(),
                    Ok(vec![
                        db::TableInfo { name: "clientes".into(), is_view: false },
                        db::TableInfo { name: "ventas_2024".into(), is_view: false },
                        db::TableInfo { name: "ventas_2023".into(), is_view: false },
                        db::TableInfo { name: "ventas_historicas".into(), is_view: false },
                    ]),
                )]),
            },
        );
        assert_eq!(app.filter_suggestion("ven").as_deref(), Some("ventas_2023"));
        assert_eq!(app.filter_suggestion("cli").as_deref(), Some("clientes"));
        assert_eq!(app.filter_suggestion("2024").as_deref(), Some("ventas_2024"));
        assert_eq!(app.filter_suggestion("zzz"), None);
        assert_eq!(app.filter_suggestion(""), None);
    }

    #[test]
    #[ignore]
    fn sidebar_tree_frame_bench() {
        for table_count in [0usize, 100, 500] {
            let ctx = egui::Context::default();
            theme::install(&ctx);
            let mut app = make_app_with_tree(ctx.clone(), table_count);
            let screen = Vec2::new(1180.0, 740.0);
            let mut times = Vec::new();
            for frame in 0..24 {
                let mut events: Vec<egui::Event> = Vec::new();
                if frame >= 2 {
                    events.push(egui::Event::PointerMoved(Pos2::new(420.0, 260.0)));
                }
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, screen)),
                    events,
                    ..Default::default()
                };
                let t0 = Instant::now();
                let mut out = ctx.run_ui(input, |ui| {
                    app.status_bar(ui);
                    app.sidebar(ui);
                    app.editor(ui);
                });
                out.textures_delta.clear();
                let _ = ctx.tessellate(out.shapes, out.pixels_per_point);
                if frame >= 4 {
                    times.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
            }
            let avg = times.iter().sum::<f64>() / times.len() as f64;
            let max = times.iter().cloned().fold(0.0, f64::max);
            println!("sidebar tables={table_count}: avg {avg:.2} ms max {max:.2} ms");
        }
    }

    #[test]
    #[ignore]
    fn soft_real_bench() {
        use crate::soft::SoftRenderer;
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut app = make_app(ctx.clone(), make_tab(200, 8));
        let (w, h) = (1920usize, 1057usize);
        let screen = Vec2::new(w as f32, h as f32);
        let mut buf = vec![0u8; w * h * 4];
        let mut r = SoftRenderer::new(buf.as_mut_ptr(), w as i32, h as i32);
        for frame in 0..6 {
            let mut events: Vec<egui::Event> = Vec::new();
            if frame >= 2 {
                events.push(egui::Event::PointerMoved(Pos2::new(420.0, 260.0)));
            }
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, screen)),
                events,
                ..Default::default()
            };
            let out = ctx.run_ui(input, |ui| {
                app.status_bar(ui);
                app.sidebar(ui);
                app.editor(ui);
            });
            r.apply_textures(&out.textures_delta);
            let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
            if frame == 5 {
                let mut meshes = 0usize;
                let mut rect_q = 0usize;
                let mut gen_q = 0usize;
                let mut tris = 0usize;
                let mut rect_area = 0.0f64;
                let mut gen_area = 0.0f64;
                let mut rect_px_area = 0.0f64;
                for p in &prims {
                    if let egui::epaint::Primitive::Mesh(m) = &p.primitive {
                        meshes += 1;
                        let v = &m.vertices;
                        let idx = &m.indices;
                        let mut i = 0usize;
                        while i + 6 <= idx.len() {
                            let (a, b, c) = (idx[i] as usize, idx[i + 1] as usize, idx[i + 2] as usize);
                            if idx[i + 3] as usize == c && idx[i + 4] as usize == b {
                                let d = idx[i + 5] as usize;
                                let (p0, p1) = (&v[a], &v[b]);
                                let (p2, p3) = (&v[c], &v[d]);
                                if p0.pos.x == p2.pos.x
                                    && p1.pos.x == p3.pos.x
                                    && p0.pos.y == p1.pos.y
                                    && p2.pos.y == p3.pos.y
                                    && p1.pos.x > p0.pos.x
                                    && p2.pos.y > p0.pos.y
                                {
                                    rect_q += 1;
                                    let area = f64::from((p1.pos.x - p0.pos.x) * (p2.pos.y - p0.pos.y));
                                    rect_area += area;
                                    rect_px_area += area.max(0.0);
                                } else {
                                    gen_q += 1;
                                    gen_area += f64::from((p1.pos.x - p0.pos.x) * (p2.pos.y - p0.pos.y)).abs();
                                }
                                i += 6;
                            } else {
                                tris += 1;
                                i += 3;
                            }
                        }
                        while i + 3 <= idx.len() {
                            tris += 1;
                            i += 3;
                        }
                    }
                }
                println!(
                    "prims={} meshes={} rect_quads={} (area {:.0} px) gen_quads={} (area {:.0}) tris={}",
                    prims.len(), meshes, rect_q, rect_area, gen_q, gen_area, tris
                );
                let mut detail: Vec<(usize, usize, f32, [f32; 4])> = Vec::new();
                for p in &prims {
                    if let egui::epaint::Primitive::Mesh(m) = &p.primitive {
                        let mut tr = 0usize;
                        let mut qd = 0usize;
                        let idx = &m.indices;
                        let mut i = 0;
                        while i + 6 <= idx.len() {
                            let (b, c) = (idx[i + 1] as usize, idx[i + 2] as usize);
                            if idx[i + 3] as usize == c && idx[i + 4] as usize == b {
                                qd += 1;
                                i += 6;
                            } else {
                                tr += 1;
                                i += 3;
                            }
                        }
                        tr += (idx.len() - i) / 3;
                        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                        for v in &m.vertices {
                            x0 = x0.min(v.pos.x); y0 = y0.min(v.pos.y);
                            x1 = x1.max(v.pos.x); y1 = y1.max(v.pos.y);
                        }
                        detail.push((tr, qd, m.vertices.len() as f32, [x0, y0, x1, y1]));
                    }
                }
                detail.sort_by(|a, b| b.0.cmp(&a.0));
                for d in detail.iter().take(10) {
                    println!(
                        "  prim tris={} quads={} verts={} bbox=({:.0},{:.0})-({:.0},{:.0})",
                        d.0, d.1, d.2, d.3[0], d.3[1], d.3[2], d.3[3]
                    );
                }
                for pr in &prims {
                    let trig = if let egui::epaint::Primitive::Mesh(m) = &pr.primitive {
                        let mut tr = 0;
                        let mut qd = 0;
                        let idx = &m.indices;
                        let mut i = 0;
                        while i + 6 <= idx.len() {
                            let (bb, cc) = (idx[i + 1] as usize, idx[i + 2] as usize);
                            if idx[i + 3] as usize == cc && idx[i + 4] as usize == bb {
                                qd += 1;
                                i += 6;
                            } else {
                                tr += 1;
                                i += 3;
                            }
                        }
                        tr += (idx.len() - i) / 3;
                        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                        for v in &m.vertices {
                            x0 = x0.min(v.pos.x); y0 = y0.min(v.pos.y);
                            x1 = x1.max(v.pos.x); y1 = y1.max(v.pos.y);
                        }
                        (tr, qd, [x0, y0, x1, y1])
                    } else {
                        (0, 0, [0.0; 4])
                    };
                    let t = Instant::now();
                    for _ in 0..3 {
                        r.render(&[pr.clone()], out.pixels_per_point, [255, 255, 255], None, 1);
                    }
                    let ms = t.elapsed().as_secs_f64() * 1000.0 / 3.0;
                    println!(
                        "  prim cost={ms:.2}ms tris={} quads={} bbox=({:.0},{:.0})-({:.0},{:.0})",
                        trig.0, trig.1, trig.2[0], trig.2[1], trig.2[2], trig.2[3]
                    );
                }
            }
            let t = Instant::now();
            r.render(&prims, out.pixels_per_point, [255, 255, 255], None, 8);
            println!("frame {frame}: raster full {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
            if frame == 5 {
                for th in [1usize, 2, 4, 8] {
                    let t = Instant::now();
                    for _ in 0..5 {
                        r.render(&prims, out.pixels_per_point, [255, 255, 255], None, th);
                    }
                    println!("  threads={th}: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / 5.0);
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn full_ui_frame_bench() {
        for (screen_w, screen_h) in [(1180.0f32, 740.0f32), (1920.0, 999.0)] {
        for (rows, cols) in [(200usize, 8usize), (200, 40), (50_000, 8)] {
            let ctx = egui::Context::default();
            theme::install(&ctx);
            let mut app = make_app(ctx.clone(), make_tab(rows, cols));
            let screen = Vec2::new(screen_w, screen_h);
            let mut idle = Vec::new();
            let mut scroll = Vec::new();
            let mut click = Vec::new();
            for frame in 0..70 {
                let mut events: Vec<egui::Event> = Vec::new();
                if frame >= 2 {
                    events.push(egui::Event::PointerMoved(Pos2::new(420.0, 260.0)));
                }
                if frame == 10 || frame == 30 {
                    events.push(egui::Event::PointerButton {
                        pos: Pos2::new(420.0, 260.0),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                if frame == 11 || frame == 31 {
                    events.push(egui::Event::PointerButton {
                        pos: Pos2::new(420.0, 260.0),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                if (40..52).contains(&frame) {
                    events.push(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: Vec2::new(0.0, -1.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, screen)),
                    events,
                    ..Default::default()
                };
                let t0 = Instant::now();
                let mut out = ctx.run_ui(input, |ui| {
                    app.status_bar(ui);
                    app.sidebar(ui);
                    app.editor(ui);
                });
                out.textures_delta.clear();
                let mut tex_px = 0usize;
                let mut tex_count = 0usize;
                for (_, deltas) in &out.textures_delta.set {
                    for d in deltas {
                        tex_count += 1;
                        tex_px += d.image.width() * d.image.height();
                    }
                }
                if frame == 60 {
                    println!("frame60: prims={} texture_count={tex_count} px={tex_px}", ctx.tessellate(out.shapes.clone(), out.pixels_per_point).len());
                }
                let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let verts: usize = prims
                    .iter()
                    .map(|p| match &p.primitive {
                        egui::epaint::Primitive::Mesh(m) => m.vertices.len(),
                        _ => 0,
                    })
                    .sum();
                if frame == 60 {
                    println!(
                        "rows={rows} cols={cols}: verts/frame={} selection={:?} scroll_y={:.1}",
                        verts, app.tabs[0].selection, app.tabs[0].scroll.y
                    );
                }
                if (40..52).contains(&frame) {
                    scroll.push(ms);
                } else if frame == 10 || frame == 11 || frame == 30 || frame == 31 {
                    click.push(ms);
                } else if frame >= 3 {
                    idle.push(ms);
                }
            }
            let avg = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
            let max = |v: &[f64]| v.iter().cloned().fold(0.0, f64::max);
            println!(
                "screen={screen_w:.0}x{screen_h:.0} rows={rows} cols={cols}: idle avg {:.2} max {:.2} | click avg {:.2} max {:.2} | wheel avg {:.2} max {:.2} ms",
                avg(&idle), max(&idle), avg(&click), max(&click), avg(&scroll), max(&scroll)
            );
            // how much the wheel moved the scroll offset over the 12 wheel frames
        }
        }
    }
}
