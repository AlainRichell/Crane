//! Saved connections on disk: `%APPDATA%\GestorDB\connections.json`.

use gestor_core::ConnectionConfig;
use std::path::PathBuf;

fn store_file() -> Option<PathBuf> {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(
            PathBuf::from(appdata)
                .join("GestorDB")
                .join("connections.json"),
        );
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".config/gestor-db/connections.json"))
}

/// Returns the saved list plus an optional warning for the status bar. A missing
/// file is the normal first run, not an error. Entries saved before ids existed
/// get one now, in file order.
pub fn load() -> (Vec<ConnectionConfig>, Option<String>) {
    let Some(path) = store_file() else {
        return (
            Vec::new(),
            Some("No se encontró la carpeta de configuración.".into()),
        );
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (Vec::new(), None);
    };
    let mut list = match serde_json::from_str::<Vec<ConnectionConfig>>(&text) {
        Ok(list) => list,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("No se pudo leer {}: {e}", path.display())),
            );
        }
    };
    let mut next_id = list.iter().map(|c| c.id).max().unwrap_or(0) + 1;
    let mut changed = false;
    for config in &mut list {
        if config.id == 0 {
            config.id = next_id;
            next_id += 1;
            changed = true;
        }
    }
    if changed && save(&list).is_err() {
        return (list, Some("No se pudo guardar la migración de conexiones.".into()));
    }
    (list, None)
}

pub fn save(connections: &[ConnectionConfig]) -> Result<(), String> {
    let path = store_file().ok_or("No se encontró la carpeta de configuración.")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("No se pudo crear {}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(connections).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("No se pudo escribir {}: {e}", path.display()))
}
