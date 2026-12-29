//! Core model for Gestor DB: engines (drivers), saved connections, columnar
//! result data, query builder and SQL helpers.
//!
//! This crate must not depend on any windowing, graphics or font crate: it is
//! the part that can be tested without opening a window and that survives a
//! UI toolkit swap.

pub mod connection;
pub mod driver;
pub mod query;
pub mod result;
pub mod sql;

pub use connection::ConnectionConfig;
pub use driver::DriverKind;
pub use query::{Filter, Join, Operator, QuerySpec, SortDir, build_query, split_values};
pub use result::{CellRef, ColumnData, DataSet, DataSetBuilder};
