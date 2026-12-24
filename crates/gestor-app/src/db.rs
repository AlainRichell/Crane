//! MySQL worker. Each open connection gets its own thread that owns the live
//! `Conn`; the UI sends commands over a channel and never blocks on the network.

use eframe::egui;
use gestor_core::{
    ConnectionConfig, DataSet, DataSetBuilder, DriverKind, QuerySpec, build_query,
};
use mysql::consts::ColumnType;
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder, Params, Value};
use std::fmt::Write as _;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct TableInfo {
    pub name: String,
    pub is_view: bool,
}

pub struct TableData {
    pub data: DataSet,
    pub elapsed_ms: u64,
}

pub enum Command {
    Connect {
        session: u64,
        config: ConnectionConfig,
        password: String,
    },
    LoadTables {
        session: u64,
        database: String,
    },
    LoadTable {
        session: u64,
        tab_id: u64,
        spec: QuerySpec,
    },
}

pub struct Event {
    pub conn_id: u64,
    pub session: u64,
    pub kind: EventKind,
}

pub enum EventKind {
    Connected { databases: Vec<String> },
    ConnectFailed { message: String, auth_failed: bool },
    Tables { database: String, tables: Vec<TableInfo> },
    TablesFailed { database: String, message: String },
    TableData { tab_id: u64, result: Result<TableData, String> },
}

/// The engine selector decides the driver; only MySQL/MariaDB is wired so far.
pub fn spawn(
    conn_id: u64,
    kind: DriverKind,
    events: Sender<Event>,
    ctx: egui::Context,
) -> Result<Sender<Command>, String> {
    if kind != DriverKind::MySql {
        return Err(format!(
            "El driver {} todavía no está implementado.",
            kind.name()
        ));
    }
    let (tx, rx) = channel::<Command>();
    thread::Builder::new()
        .name(format!("mysql-{conn_id}"))
        .spawn(move || worker(conn_id, rx, events, ctx))
        .map_err(|e| format!("No se pudo iniciar el hilo del driver: {e}"))?;
    Ok(tx)
}

fn worker(conn_id: u64, rx: Receiver<Command>, events: Sender<Event>, ctx: egui::Context) {
    let mut conn: Option<Conn> = None;
    while let Ok(cmd) = rx.recv() {
        let session = match &cmd {
            Command::Connect { session, .. }
            | Command::LoadTables { session, .. }
            | Command::LoadTable { session, .. } => *session,
        };
        let kind = match cmd {
            Command::Connect {
                config, password, ..
            } => match connect(&config, &password) {
                Ok((new_conn, databases)) => {
                    conn = Some(new_conn);
                    EventKind::Connected { databases }
                }
                Err((message, auth_failed)) => {
                    conn = None;
                    EventKind::ConnectFailed {
                        message,
                        auth_failed,
                    }
                }
            },
            Command::LoadTables { database, .. } => match conn.as_mut() {
                Some(c) => match list_tables(c, &database) {
                    Ok(tables) => EventKind::Tables { database, tables },
                    Err(message) => EventKind::TablesFailed { database, message },
                },
                None => EventKind::TablesFailed {
                    database,
                    message: "Sin conexión activa.".into(),
                },
            },
            Command::LoadTable { tab_id, spec, .. } => {
                let result = match conn.as_mut() {
                    Some(c) => load_table(c, &spec),
                    None => Err("Sin conexión activa.".into()),
                };
                EventKind::TableData { tab_id, result }
            }
        };
        let _ = events.send(Event {
            conn_id,
            session,
            kind,
        });
        ctx.request_repaint();
    }
}

fn connect(config: &ConnectionConfig, password: &str) -> Result<(Conn, Vec<String>), (String, bool)> {
    let opts = OptsBuilder::new()
        .ip_or_hostname(Some(config.host.trim()))
        .tcp_port(config.port)
        .user(Some(config.user.trim()))
        .pass(Some(password))
        .prefer_socket(false)
        .tcp_connect_timeout(Some(Duration::from_secs(8)));
    let mut conn = Conn::new(opts).map_err(connect_error)?;
    let databases: Vec<String> = conn.query("SHOW DATABASES").map_err(connect_error)?;
    Ok((conn, databases))
}

/// Maps a driver error to (message, auth_failed). MySQL 1045 is "access denied
/// for user": the saved password is wrong and must be forgotten; any other
/// failure (timeout, DNS, network) keeps it.
fn connect_error(error: mysql::Error) -> (String, bool) {
    let auth_failed = matches!(&error, mysql::Error::MySqlError(e) if e.code == 1045);
    (error.to_string(), auth_failed)
}

fn list_tables(conn: &mut Conn, database: &str) -> Result<Vec<TableInfo>, String> {
    let rows: Vec<(String, String)> = conn
        .exec(
            "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
            (database.to_owned(),),
        )
        .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(name, table_type)| TableInfo {
            name,
            is_view: table_type.eq_ignore_ascii_case("VIEW"),
        })
        .collect())
}

/// Streams the result straight into a columnar `DataSet`; values are copied
/// once and no per-cell `String` is kept.
fn load_table(conn: &mut Conn, spec: &QuerySpec) -> Result<TableData, String> {
    let started = Instant::now();
    let built = build_query(spec);
    let params = Params::Positional(built.params.iter().cloned().map(Value::from).collect());
    let mut result = conn
        .exec_iter(built.sql.as_str(), params)
        .map_err(|e| e.to_string())?;
    let metadata: Vec<(String, bool)> = {
        let cols = result.columns();
        cols.as_ref()
            .iter()
            .map(|col| {
                (
                    col.name_str().into_owned(),
                    is_numeric_type(col.column_type()),
                )
            })
            .collect()
    };
    let mut builder = DataSetBuilder::new(metadata);
    let mut buf = String::new();
    for row in result.by_ref() {
        let row = row.map_err(|e| e.to_string())?;
        for (column, value) in row.unwrap().iter().enumerate() {
            push_value(&mut builder, &mut buf, column, value);
        }
        builder.end_row();
    }
    Ok(TableData {
        data: builder.finish(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn push_value(builder: &mut DataSetBuilder, buf: &mut String, column: usize, value: &Value) {
    buf.clear();
    match value {
        Value::NULL => {
            builder.push_null(column);
            return;
        }
        Value::Bytes(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => builder.push_text(column, text),
            Err(_) => builder.push_text(column, &String::from_utf8_lossy(bytes)),
        },
        Value::Int(n) => {
            let _ = write!(buf, "{n}");
            builder.push_text(column, buf);
        }
        Value::UInt(n) => {
            let _ = write!(buf, "{n}");
            builder.push_text(column, buf);
        }
        Value::Float(f) => {
            let _ = write!(buf, "{f}");
            builder.push_text(column, buf);
        }
        Value::Double(f) => {
            let _ = write!(buf, "{f}");
            builder.push_text(column, buf);
        }
        Value::Date(y, m, d, h, mi, s, micro) => {
            if *h == 0 && *mi == 0 && *s == 0 && *micro == 0 {
                let _ = write!(buf, "{y:04}-{m:02}-{d:02}");
            } else if *micro == 0 {
                let _ = write!(buf, "{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}");
            } else {
                let _ = write!(buf, "{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}.{micro:06}");
            }
            builder.push_text(column, buf);
        }
        Value::Time(negative, days, h, mi, s, micro) => {
            let hours = days * 24 + u32::from(*h);
            let sign = if *negative { "-" } else { "" };
            if *micro == 0 {
                let _ = write!(buf, "{sign}{hours:02}:{mi:02}:{s:02}");
            } else {
                let _ = write!(buf, "{sign}{hours:02}:{mi:02}:{s:02}.{micro:06}");
            }
            builder.push_text(column, buf);
        }
    }
}

fn is_numeric_type(column_type: ColumnType) -> bool {
    matches!(
        column_type,
        ColumnType::MYSQL_TYPE_DECIMAL
            | ColumnType::MYSQL_TYPE_TINY
            | ColumnType::MYSQL_TYPE_SHORT
            | ColumnType::MYSQL_TYPE_LONG
            | ColumnType::MYSQL_TYPE_FLOAT
            | ColumnType::MYSQL_TYPE_DOUBLE
            | ColumnType::MYSQL_TYPE_LONGLONG
            | ColumnType::MYSQL_TYPE_INT24
            | ColumnType::MYSQL_TYPE_YEAR
            | ColumnType::MYSQL_TYPE_NEWDECIMAL
    )
}
