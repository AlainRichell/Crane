//! Engine metadata. A connection's engine decides which driver connects to it
//! and which fields its form exposes.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DriverKind {
    #[serde(rename = "mysql")]
    MySql,
    #[serde(rename = "postgresql")]
    PostgreSql,
    #[serde(rename = "sqlite")]
    Sqlite,
    #[serde(rename = "sqlserver")]
    SqlServer,
}

impl DriverKind {
    pub const ALL: [DriverKind; 4] = [
        Self::MySql,
        Self::PostgreSql,
        Self::Sqlite,
        Self::SqlServer,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::MySql => "MySQL / MariaDB",
            Self::PostgreSql => "PostgreSQL",
            Self::Sqlite => "SQLite",
            Self::SqlServer => "SQL Server",
        }
    }

    /// Default TCP port, or `None` for engines that open a local file.
    pub fn default_port(self) -> Option<u16> {
        match self {
            Self::MySql => Some(3306),
            Self::PostgreSql => Some(5432),
            Self::Sqlite => None,
            Self::SqlServer => Some(1433),
        }
    }

    /// Server engines use host, port, user and password; file engines use a path.
    pub fn uses_server(self) -> bool {
        self.default_port().is_some()
    }
}
