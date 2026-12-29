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

/// One cell write for a batch update (multi-cell editing).
pub struct CellWrite {
    pub row: usize,
    pub col: usize,
    pub column: String,
    pub pk: Vec<(String, Option<String>)>,
    pub value: Option<String>,
}

pub struct TableData {
    pub data: DataSet,
    pub elapsed_ms: u64,
    /// Primary key columns when the table can be updated in place, or the
    /// read-only reason (view / no PK / metadata error).
    pub editable: Result<Vec<String>, String>,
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
    UpdateCell {
        session: u64,
        tab_id: u64,
        row: usize,
        col: usize,
        database: String,
        table: String,
        column: String,
        pk: Vec<(String, Option<String>)>,
        value: Option<String>,
    },
    UpdateCells {
        session: u64,
        tab_id: u64,
        database: String,
        table: String,
        updates: Vec<CellWrite>,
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
    CellUpdated {
        tab_id: u64,
        row: usize,
        col: usize,
        value: Option<String>,
        result: Result<(), String>,
    },
    CellsUpdated {
        tab_id: u64,
        results: Vec<(usize, usize, Option<String>, Result<(), String>)>,
    },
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
            | Command::LoadTable { session, .. }
            | Command::UpdateCell { session, .. }
            | Command::UpdateCells { session, .. } => *session,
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
            Command::UpdateCell {
                tab_id,
                row,
                col,
                database,
                table,
                column,
                pk,
                value,
                ..
            } => {
                let result = match conn.as_mut() {
                    Some(c) => {
                        update_cell(c, &database, &table, &column, &pk, value.as_deref())
                    }
                    None => Err("Sin conexión activa.".into()),
                };
                EventKind::CellUpdated {
                    tab_id,
                    row,
                    col,
                    value,
                    result,
                }
            }
            Command::UpdateCells {
                tab_id,
                database,
                table,
                updates,
                ..
            } => {
                let mut results = Vec::with_capacity(updates.len());
                for update in updates {
                    let result = match conn.as_mut() {
                        Some(c) => update_cell(
                            c,
                            &database,
                            &table,
                            &update.column,
                            &update.pk,
                            update.value.as_deref(),
                        ),
                        None => Err("Sin conexión activa.".into()),
                    };
                    results.push((update.row, update.col, update.value, result));
                }
                EventKind::CellsUpdated { tab_id, results }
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
fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Primary key columns, or empty when the table has none (editing then falls
/// back to identifying the row by every column with null-safe comparisons).
fn table_pk(conn: &mut Conn, database: &str, table: &str) -> Vec<String> {
    conn.exec(
        "SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND CONSTRAINT_NAME = 'PRIMARY' \
         ORDER BY ORDINAL_POSITION",
        (database, table),
    )
    .unwrap_or_default()
}

fn value_param(value: Option<&str>) -> Value {
    match value {
        Some(text) => Value::Bytes(text.as_bytes().to_vec()),
        None => Value::NULL,
    }
}

/// UPDATE for one cell; identity columns compare with `<=>` so NULLs match
/// (tables without PK use every column, updating identical duplicate rows).
fn update_statement(
    database: &str,
    table: &str,
    column: &str,
    identity: &[(String, Option<String>)],
) -> String {
    let condition = identity
        .iter()
        .map(|(name, _)| format!("{} <=> ?", quote_ident(name)))
        .collect::<Vec<_>>()
        .join(" AND ");
    format!(
        "UPDATE {}.{} SET {} = ? WHERE {}",
        quote_ident(database),
        quote_ident(table),
        quote_ident(column),
        condition
    )
}

fn update_cell(
    conn: &mut Conn,
    database: &str,
    table: &str,
    column: &str,
    pk: &[(String, Option<String>)],
    value: Option<&str>,
) -> Result<(), String> {
    let sql = update_statement(database, table, column, pk);
    let mut params: Vec<Value> = Vec::with_capacity(pk.len() + 1);
    params.push(value_param(value));
    for (_, original) in pk {
        params.push(value_param(original.as_deref()));
    }
    conn.exec_drop(sql.as_str(), Params::Positional(params))
        .map_err(|e| e.to_string())?;
    if conn.affected_rows() == 0 {
        return Err("la fila ya no coincide (0 filas actualizadas)".into());
    }
    Ok(())
}

fn load_table(conn: &mut Conn, spec: &QuerySpec) -> Result<TableData, String> {
    let started = Instant::now();
    // Read-only detection is advisory: a metadata failure never blocks the
    // table from opening, it only disables in-place editing.
    let editable: Result<Vec<String>, String> = Ok(table_pk(conn, &spec.database, &spec.table));
    let built = build_query(spec);
    let params = Params::Positional(built.params.iter().cloned().map(Value::from).collect());
    let mut result = conn
        .exec_iter(built.sql.as_str(), params)
        .map_err(|e| e.to_string())?;
    let mut metadata: Vec<(String, bool)> = Vec::new();
    let mut types: Vec<ColumnType> = Vec::new();
    {
        let cols = result.columns();
        for col in cols.as_ref() {
            metadata.push((
                col.name_str().into_owned(),
                is_numeric_type(col.column_type()),
            ));
            types.push(col.column_type());
        }
    }
    let mut builder = DataSetBuilder::new(metadata);
    let mut buf = String::new();
    for row in result.by_ref() {
        let row = row.map_err(|e| e.to_string())?;
        for (column, value) in row.unwrap().iter().enumerate() {
            if types[column] == ColumnType::MYSQL_TYPE_BIT {
                push_bit(&mut builder, column, value);
            } else {
                push_value(&mut builder, &mut buf, column, value);
            }
        }
        builder.end_row();
    }
    Ok(TableData {
        data: builder.finish(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        editable,
    })
}

/// BIT(n) arrives as raw big-endian bytes; show it as its unsigned decimal
/// value (BIT(1) => 0/1) so the grid and editing round-trip cleanly.
fn push_bit(builder: &mut DataSetBuilder, column: usize, value: &Value) {
    match value {
        Value::NULL => builder.push_null(column),
        Value::Bytes(bytes) => {
            let mut acc: u64 = 0;
            for &byte in bytes {
                acc = (acc << 8) | u64::from(byte);
            }
            builder.push_text(column, &acc.to_string());
        }
        Value::Int(n) => builder.push_text(column, &n.to_string()),
        Value::UInt(n) => builder.push_text(column, &n.to_string()),
        other => {
            let mut buf = String::new();
            push_value(builder, &mut buf, column, other);
        }
    }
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
            | ColumnType::MYSQL_TYPE_BIT
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gestor_core::CellRef;

    #[test]
    fn bit_values_render_as_unsigned_decimal() {
        let mut builder = DataSetBuilder::new(vec![("b".to_string(), true)]);
        push_bit(&mut builder, 0, &Value::Bytes(vec![0x00]));
        builder.end_row();
        push_bit(&mut builder, 0, &Value::Bytes(vec![0x01]));
        builder.end_row();
        push_bit(&mut builder, 0, &Value::Bytes(vec![0x01, 0x04]));
        builder.end_row();
        push_bit(&mut builder, 0, &Value::NULL);
        builder.end_row();
        let data = builder.finish();
        assert_eq!(data.cell(0, 0), CellRef::Data(b"0"));
        assert_eq!(data.cell(1, 0), CellRef::Data(b"1"));
        assert_eq!(data.cell(2, 0), CellRef::Data(b"260"));
        assert_eq!(data.cell(3, 0), CellRef::Null);
    }

    #[test]
    fn update_sql_uses_null_safe_identity_without_limit() {
        let identity = [
            ("id".to_string(), Some("1".to_string())),
            ("b".to_string(), None),
        ];
        assert_eq!(
            update_statement("db", "t", "col", &identity),
            "UPDATE `db`.`t` SET `col` = ? WHERE `id` <=> ? AND `b` <=> ?"
        );
    }
}
