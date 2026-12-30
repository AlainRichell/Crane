use crate::driver::DriverKind;
use serde::{Deserialize, Serialize};

/// A saved connection. The password is never stored here: it is asked for when
/// connecting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    /// Stable id assigned when the connection is created; UI state is keyed by it.
    #[serde(default)]
    pub id: u64,
    pub name: String,
    pub kind: DriverKind,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub file_path: String,
}

impl ConnectionConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("El nombre es obligatorio.".into());
        }
        if self.kind.uses_server() {
            if self.host.trim().is_empty() {
                return Err("El servidor es obligatorio.".into());
            }
            if self.port == 0 {
                return Err("El puerto debe estar entre 1 y 65535.".into());
            }
        } else if self.file_path.trim().is_empty() {
            return Err("El archivo de la base es obligatorio.".into());
        }
        Ok(())
    }

    /// One-line subtitle for the connection list: `host:port · user` for server
    /// engines, the file path for file engines.
    pub fn summary(&self) -> String {
        if self.kind.uses_server() {
            let mut s = format!("{}:{}", self.host.trim(), self.port);
            if !self.user.trim().is_empty() {
                s.push_str(" · ");
                s.push_str(self.user.trim());
            }
            s
        } else {
            self.file_path.trim().to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> ConnectionConfig {
        ConnectionConfig {
            id: 1,
            name: "Local".into(),
            kind: DriverKind::MySql,
            host: "127.0.0.1".into(),
            port: 3306,
            user: "root".into(),
            database: "app".into(),
            file_path: String::new(),
        }
    }

    #[test]
    fn server_engine_requires_host_and_port() {
        assert!(server().validate().is_ok());
        let mut no_host = server();
        no_host.host = "  ".into();
        assert!(no_host.validate().is_err());
        let mut no_port = server();
        no_port.port = 0;
        assert!(no_port.validate().is_err());
    }

    #[test]
    fn file_engine_requires_file_path_and_ignores_server_fields() {
        let mut sqlite = ConnectionConfig {
            id: 2,
            name: "Pruebas".into(),
            kind: DriverKind::Sqlite,
            host: String::new(),
            port: 0,
            user: String::new(),
            database: String::new(),
            file_path: r"C:\datos\pruebas.db".into(),
        };
        assert!(sqlite.validate().is_ok());
        sqlite.file_path = " ".into();
        assert!(sqlite.validate().is_err());
    }

    #[test]
    fn name_is_always_required() {
        let mut c = server();
        c.name = String::new();
        assert!(c.validate().is_err());
    }

    #[test]
    fn summary_shows_host_port_and_user_or_path() {
        assert_eq!(server().summary(), "127.0.0.1:3306 · root");
        let sqlite = ConnectionConfig {
            id: 2,
            name: "Pruebas".into(),
            kind: DriverKind::Sqlite,
            host: String::new(),
            port: 0,
            user: String::new(),
            database: String::new(),
            file_path: r"C:\datos\pruebas.db".into(),
        };
        assert_eq!(sqlite.summary(), r"C:\datos\pruebas.db");
    }

    #[test]
    fn config_roundtrips_through_json_with_readable_engine_names() {
        let c = server();
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains("\"mysql\""), "{json}");
        let back: ConnectionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
    }
}
