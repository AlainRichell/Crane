//! Saved connection passwords. Each password is encrypted with Windows DPAPI
//! (bound to the current Windows user, never stored in plain text) and kept as
//! a hex blob in `%APPDATA%\GestorDB\secrets.json`, keyed by connection id.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

fn secrets_file() -> Option<PathBuf> {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(appdata).join("GestorDB").join("secrets.json"));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/gestor-db/secrets.json"))
}

/// Passwords that can be decrypted for this Windows user. Entries that fail to
/// decrypt (another user, corrupted file) are skipped instead of failing load.
pub fn load() -> HashMap<u64, String> {
    let mut out = HashMap::new();
    let Some(path) = secrets_file() else {
        return out;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return out;
    };
    let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&text) else {
        return out;
    };
    for (id_text, hex) in map {
        let Ok(id) = id_text.parse::<u64>() else {
            continue;
        };
        let Some(blob) = from_hex(&hex) else {
            continue;
        };
        if let Ok(plain) = dpapi_unprotect(&blob)
            && let Ok(password) = String::from_utf8(plain)
        {
            out.insert(id, password);
        }
    }
    out
}

pub fn store(passwords: &HashMap<u64, String>) -> Result<(), String> {
    let path = secrets_file().ok_or("No se encontró la carpeta de configuración.")?;
    let mut map = BTreeMap::new();
    for (id, password) in passwords {
        let blob = dpapi_protect(password.as_bytes())?;
        map.insert(id.to_string(), to_hex(&blob));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("No se pudo crear {}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("No se pudo escribir {}: {e}", path.display()))
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: plain.len() as u32,
            pbData: plain.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err(format!(
                "Windows no pudo cifrar la contraseña ({}).",
                std::io::Error::last_os_error()
            ));
        }
        let blob = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as _);
        Ok(blob)
    }
}

#[cfg(windows)]
fn dpapi_unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: blob.len() as u32,
            pbData: blob.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err(format!(
                "Windows no pudo descifrar la contraseña ({}).",
                std::io::Error::last_os_error()
            ));
        }
        let plain = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as _);
        Ok(plain)
    }
}

#[cfg(not(windows))]
fn dpapi_protect(_plain: &[u8]) -> Result<Vec<u8>, String> {
    Err("Guardar contraseñas solo está implementado en Windows.".into())
}

#[cfg(not(windows))]
fn dpapi_unprotect(_blob: &[u8]) -> Result<Vec<u8>, String> {
    Err("Guardar contraseñas solo está implementado en Windows.".into())
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push(((high << 4) | low) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrips() {
        let data = [0u8, 1, 15, 16, 127, 128, 254, 255];
        let hex = to_hex(&data);
        assert_eq!(hex, "00010f107f80feff");
        assert_eq!(from_hex(&hex).as_deref(), Some(&data[..]));
        assert!(from_hex("abc").is_none());
        assert!(from_hex("zz").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrips_a_password() {
        let blob = dpapi_protect(b"secreto-123").unwrap();
        assert_ne!(blob, b"secreto-123");
        let plain = dpapi_unprotect(&blob).unwrap();
        assert_eq!(plain, b"secreto-123");
    }
}
