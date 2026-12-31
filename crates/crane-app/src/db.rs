//! MySQL worker. Each open connection gets its own thread that owns the live
//! `Conn`; the UI sends commands over a channel and never blocks on the network.

use eframe::egui;
use crane_core::{
    ConnectionConfig, DataSet, DataSetBuilder, DriverKind, QuerySpec, build_query,
};
use mysql::consts::{CapabilityFlags, ColumnType};
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder, Params, Value};
use std::collections::HashMap;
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
    /// Columns that identify a row for in-place updates (primary key, else a
    /// NOT NULL unique index, else the comparable columns) or the reason
    /// editing is unavailable.
    pub editable: Result<Vec<String>, String>,
    pub has_more: bool,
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
        /// True when appending the next page to the already loaded rows.
        append: bool,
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
    TableData {
        tab_id: u64,
        append: bool,
        result: Result<TableData, String>,
    },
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
            Command::LoadTable {
                tab_id,
                spec,
                append,
                ..
            } => {
                let result = match conn.as_mut() {
                    Some(c) => load_table(c, &spec),
                    None => Err("Sin conexión activa.".into()),
                };
                EventKind::TableData {
                    tab_id,
                    append,
                    result,
                }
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
                let mut applied_by_row: HashMap<usize, Vec<(String, Option<String>)>> =
                    HashMap::new();
                for update in updates {
                    let mut identity = update.pk;
                    if let Some(changes) = applied_by_row.get(&update.row) {
                        apply_prior_changes(&mut identity, changes);
                    }
                    let result = match conn.as_mut() {
                        Some(c) => update_cell(
                            c,
                            &database,
                            &table,
                            &update.column,
                            &identity,
                            update.value.as_deref(),
                        ),
                        None => Err("Sin conexión activa.".into()),
                    };
                    if result.is_ok() {
                        applied_by_row
                            .entry(update.row)
                            .or_default()
                            .push((update.column.clone(), update.value.clone()));
                    }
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
        .additional_capabilities(CapabilityFlags::CLIENT_FOUND_ROWS)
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

/// Primary key columns, or empty when the table has none.
fn table_pk(conn: &mut Conn, database: &str, table: &str) -> Vec<String> {
    conn.exec(
        "SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND CONSTRAINT_NAME = 'PRIMARY' \
         ORDER BY ORDINAL_POSITION",
        (database, table),
    )
    .unwrap_or_default()
}

/// Unique indexes usable as row identity: all columns NOT NULL, no prefix
/// parts and no functional parts. Nullable unique keys are rejected because
/// MySQL allows many NULLs in them (same rule as HeidiSQL's GetKeyColumns).
fn unique_key_candidates(conn: &mut Conn, database: &str, table: &str) -> Vec<Vec<String>> {
    let rows: Vec<(String, String, String, u64)> = conn
        .exec(
            "SELECT s.INDEX_NAME, COALESCE(s.COLUMN_NAME, ''), COALESCE(c.IS_NULLABLE, 'YES'), \
             COALESCE(s.SUB_PART, 0) \
             FROM information_schema.STATISTICS s \
             LEFT JOIN information_schema.COLUMNS c \
               ON c.TABLE_SCHEMA = s.TABLE_SCHEMA AND c.TABLE_NAME = s.TABLE_NAME \
               AND c.COLUMN_NAME = s.COLUMN_NAME \
             WHERE s.TABLE_SCHEMA = ? AND s.TABLE_NAME = ? AND s.NON_UNIQUE = 0 \
               AND s.INDEX_NAME <> 'PRIMARY' \
             ORDER BY s.INDEX_NAME, s.SEQ_IN_INDEX",
            (database, table),
        )
        .unwrap_or_default();
    let mut candidates: Vec<Vec<String>> = Vec::new();
    let mut current = String::new();
    let mut cols: Vec<String> = Vec::new();
    let mut ok = true;
    for (index_name, column_name, is_nullable, sub_part) in rows {
        if index_name != current {
            flush_unique_candidate(&mut candidates, &current, &mut cols, &mut ok);
            current = index_name;
        }
        if column_name.is_empty() || is_nullable.eq_ignore_ascii_case("YES") || sub_part != 0 {
            ok = false;
        }
        cols.push(column_name);
    }
    flush_unique_candidate(&mut candidates, &current, &mut cols, &mut ok);
    candidates
}

fn flush_unique_candidate(
    candidates: &mut Vec<Vec<String>>,
    index_name: &str,
    cols: &mut Vec<String>,
    ok: &mut bool,
) {
    if !index_name.is_empty() && *ok && !cols.is_empty() {
        candidates.push(std::mem::take(cols));
    } else {
        cols.clear();
    }
    *ok = true;
}

/// Whether a column's grid text can be compared back to the stored value
/// safely. Float/double are approximate; binary strings/BLOBs are not valid
/// UTF-8 text; JSON and GEOMETRY lose their exact representation.
fn is_safe_identity_column(column_type: ColumnType, character_set: u16) -> bool {
    if matches!(
        column_type,
        ColumnType::MYSQL_TYPE_FLOAT
            | ColumnType::MYSQL_TYPE_DOUBLE
            | ColumnType::MYSQL_TYPE_JSON
            | ColumnType::MYSQL_TYPE_GEOMETRY
            | ColumnType::MYSQL_TYPE_VECTOR
    ) {
        return false;
    }
    let string_or_blob = matches!(
        column_type,
        ColumnType::MYSQL_TYPE_STRING
            | ColumnType::MYSQL_TYPE_VAR_STRING
            | ColumnType::MYSQL_TYPE_VARCHAR
            | ColumnType::MYSQL_TYPE_BLOB
            | ColumnType::MYSQL_TYPE_TINY_BLOB
            | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
            | ColumnType::MYSQL_TYPE_LONG_BLOB
    );
    !(string_or_blob && character_set == 63)
}

/// Row identity: primary key, else the first usable unique index, else every
/// column that compares safely. If no column qualifies the table stays
/// read-only instead of risking an UPDATE with no usable WHERE.
fn choose_identity(
    primary: &[String],
    unique_keys: &[Vec<String>],
    columns: &[(String, bool)],
) -> Result<Vec<String>, String> {
    let usable = |key: &[String]| {
        !key.is_empty()
            && key.iter().all(|name| {
                columns
                    .iter()
                    .find(|(col, _)| col == name)
                    .is_some_and(|(_, safe)| *safe)
            })
    };
    if usable(primary) {
        return Ok(primary.to_vec());
    }
    for key in unique_keys {
        if usable(key) {
            return Ok(key.clone());
        }
    }
    let safe: Vec<String> = columns
        .iter()
        .filter(|(_, safe)| *safe)
        .map(|(name, _)| name.clone())
        .collect();
    if !safe.is_empty() {
        return Ok(safe);
    }
    Err("la tabla no tiene PK ni clave única y todas sus columnas son binarias, float o JSON: no se puede identificar la fila".into())
}

fn value_param(value: Option<&str>) -> Value {
    match value {
        Some(text) => Value::Bytes(text.as_bytes().to_vec()),
        None => Value::NULL,
    }
}

/// Later writes to the same row in a batch must use the values left by
/// earlier successful writes; otherwise all-columns identities would send a
/// stale WHERE and match zero rows.
fn apply_prior_changes(
    identity: &mut [(String, Option<String>)],
    changes: &[(String, Option<String>)],
) {
    for (column, value) in changes {
        for (name, current) in identity.iter_mut() {
            if name == column {
                *current = value.clone();
            }
        }
    }
}

/// UPDATE for one cell; every identity column compares with `<=>` so NULLs
/// match; update_cell enforces that exactly one row matched (transaction).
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
    conn.exec_drop("START TRANSACTION", ())
        .map_err(|e| e.to_string())?;
    if let Err(e) = conn.exec_drop(sql.as_str(), Params::Positional(params)) {
        let _ = conn.exec_drop("ROLLBACK", ());
        return Err(e.to_string());
    }
    // CLIENT_FOUND_ROWS makes affected_rows() report matched rows rather than
    // only changed ones, so any ambiguity (more than one row matching the
    // identity) is caught and rolled back instead of silently mass-updating.
    let matched = conn.affected_rows();
    if matched != 1 {
        let _ = conn.exec_drop("ROLLBACK", ());
        return Err(if matched == 0 {
            "la fila ya no coincide con los valores originales (0 filas); recarga la tabla"
                .to_string()
        } else {
            format!(
                "la identidad de la fila coincide con {matched} filas; no se actualizó nada (define una PK o clave única)"
            )
        });
    }
    conn.exec_drop("COMMIT", ()).map_err(|e| e.to_string())?;
    Ok(())
}

fn load_table(conn: &mut Conn, spec: &QuerySpec) -> Result<TableData, String> {
    let started = Instant::now();
    let primary = table_pk(conn, &spec.database, &spec.table);
    let unique_keys = unique_key_candidates(conn, &spec.database, &spec.table);
    // Ask for one extra row to know whether another page exists without COUNT.
    let page_size = spec.limit.max(1) as usize;
    let mut probe = spec.clone();
    probe.limit = spec.limit.max(1).saturating_add(1);
    let built = build_query(&probe);
    let params = Params::Positional(built.params.iter().cloned().map(Value::from).collect());
    let mut result = conn
        .exec_iter(built.sql.as_str(), params)
        .map_err(|e| e.to_string())?;
    let mut metadata: Vec<(String, bool)> = Vec::new();
    let mut types: Vec<ColumnType> = Vec::new();
    let mut identity_columns: Vec<(String, bool)> = Vec::new();
    {
        let cols = result.columns();
        for col in cols.as_ref() {
            let name = col.name_str().into_owned();
            metadata.push((name.clone(), is_numeric_type(col.column_type())));
            identity_columns.push((
                name,
                is_safe_identity_column(col.column_type(), col.character_set()),
            ));
            types.push(col.column_type());
        }
    }
    let editable = choose_identity(&primary, &unique_keys, &identity_columns);
    let mut builder = DataSetBuilder::new(metadata);
    let mut buf = String::new();
    let mut rows_read = 0usize;
    let mut has_more = false;
    for row in result.by_ref() {
        if rows_read >= page_size {
            has_more = true;
            break;
        }
        let row = row.map_err(|e| e.to_string())?;
        for (column, value) in row.unwrap().iter().enumerate() {
            if types[column] == ColumnType::MYSQL_TYPE_BIT {
                push_bit(&mut builder, column, value);
            } else {
                push_value(&mut builder, &mut buf, column, value);
            }
        }
        builder.end_row();
        rows_read += 1;
    }
    Ok(TableData {
        data: builder.finish(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        editable,
        has_more,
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
    use crane_core::CellRef;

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
    fn identity_prefers_pk_then_non_null_unique_then_safe_columns() {
        let cols = vec![
            ("id".to_string(), true),
            ("code".to_string(), true),
            ("amount".to_string(), false),
            ("payload".to_string(), false),
            ("name".to_string(), true),
        ];
        assert_eq!(
            choose_identity(&["id".to_string()], &[vec!["code".to_string()]], &cols).unwrap(),
            vec!["id".to_string()]
        );
        assert_eq!(
            choose_identity(&[], &[vec!["code".to_string()]], &cols).unwrap(),
            vec!["code".to_string()]
        );
        assert_eq!(
            choose_identity(&[], &[], &cols).unwrap(),
            vec!["id".to_string(), "code".to_string(), "name".to_string()]
        );
    }

    #[test]
    fn identity_skips_unsafe_keys_and_refuses_when_nothing_is_safe() {
        let cols = vec![("bin".to_string(), false), ("f".to_string(), false)];
        assert!(choose_identity(&["bin".to_string()], &[vec!["f".to_string()]], &cols).is_err());
        let cols = vec![("bin".to_string(), false), ("code".to_string(), true)];
        assert_eq!(
            choose_identity(&["bin".to_string()], &[], &cols).unwrap(),
            vec!["code".to_string()]
        );
    }

    #[test]
    fn identity_safety_by_type_and_binary_charset() {
        assert!(is_safe_identity_column(ColumnType::MYSQL_TYPE_LONGLONG, 63));
        assert!(is_safe_identity_column(ColumnType::MYSQL_TYPE_VARCHAR, 45));
        assert!(is_safe_identity_column(ColumnType::MYSQL_TYPE_BLOB, 45));
        assert!(!is_safe_identity_column(ColumnType::MYSQL_TYPE_VARCHAR, 63));
        assert!(!is_safe_identity_column(ColumnType::MYSQL_TYPE_BLOB, 63));
        assert!(!is_safe_identity_column(ColumnType::MYSQL_TYPE_FLOAT, 63));
        assert!(!is_safe_identity_column(ColumnType::MYSQL_TYPE_JSON, 63));
    }

    #[test]
    fn prior_changes_rewrite_identity_for_same_row_updates() {
        let mut identity = vec![
            ("id".to_string(), Some("1".to_string())),
            ("name".to_string(), Some("old".to_string())),
        ];
        apply_prior_changes(
            &mut identity,
            &[
                ("name".to_string(), Some("new".to_string())),
                ("other".to_string(), None),
            ],
        );
        assert_eq!(identity[0].1.as_deref(), Some("1"));
        assert_eq!(identity[1].1.as_deref(), Some("new"));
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
