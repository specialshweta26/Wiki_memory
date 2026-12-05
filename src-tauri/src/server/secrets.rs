//! Secrets typed in the app (connector passwords, tokens), encrypted at rest
//! with AES-256-GCM.
//!
//! The key is `LLM_WIKI_SECRET_KEY` (64 hex characters or base64 of 32 bytes)
//! or, when unset, a key file created once in the data folder
//! (`secret.key`, readable only by the server's user). Losing the key makes
//! saved secrets unreadable: people re-enter them; nothing else breaks.
//! Several instances sharing a database must share the key.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;

static KEY: OnceLock<Result<[u8; 32], String>> = OnceLock::new();

fn parse_key(text: &str) -> Option<[u8; 32]> {
    let text = text.trim();
    let bytes = if text.len() == 64 && text.chars().all(|c| c.is_ascii_hexdigit()) {
        (0..32).map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()).collect::<Option<Vec<u8>>>()?
    } else {
        base64::engine::general_purpose::STANDARD.decode(text).ok()?
    };
    bytes.try_into().ok()
}

fn load_key(data_dir: &Path) -> Result<[u8; 32], String> {
    if let Ok(raw) = std::env::var("LLM_WIKI_SECRET_KEY") {
        if !raw.trim().is_empty() {
            return parse_key(&raw).ok_or_else(|| "LLM_WIKI_SECRET_KEY must be 32 bytes as 64 hex characters or base64".to_string());
        }
    }
    let path = data_dir.join("secret.key");
    if let Ok(text) = std::fs::read_to_string(&path) {
        return parse_key(&text).ok_or_else(|| format!("{} is not a valid key", path.display()));
    }
    let key = Aes256Gcm::generate_key(OsRng);
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::create_dir_all(data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
    write_private(&path, &hex).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    eprintln!("[server] created {} for secrets typed in the app; back it up with the database", path.display());
    Ok(key.into())
}

#[cfg(unix)]
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(text.as_bytes())
}

#[cfg(not(unix))]
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)
}

/// Load (or create) the key; call once at start-up.
pub fn init(data_dir: &Path) {
    let _ = KEY.get_or_init(|| load_key(data_dir));
}

fn key() -> Result<&'static [u8; 32], String> {
    match KEY.get() {
        Some(Ok(key)) => Ok(key),
        Some(Err(e)) => Err(e.clone()),
        None => Err("secrets are not available (the server did not load its key)".into()),
    }
}

/// Encrypt a name → value map: 12-byte nonce followed by the ciphertext.
pub fn seal(values: &BTreeMap<String, String>) -> Result<Vec<u8>, String> {
    seal_with(key()?, values)
}

/// Decrypt what [`seal`] produced.
pub fn open(sealed: &[u8]) -> Result<BTreeMap<String, String>, String> {
    open_with(key()?, sealed)
}

fn seal_with(key: &[u8; 32], values: &BTreeMap<String, String>) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let plain = serde_json::to_vec(values).map_err(|e| e.to_string())?;
    let mut out = nonce.to_vec();
    out.extend(cipher.encrypt(&nonce, plain.as_ref()).map_err(|_| "encryption failed".to_string())?);
    Ok(out)
}

fn open_with(key: &[u8; 32], sealed: &[u8]) -> Result<BTreeMap<String, String>, String> {
    if sealed.len() < 13 {
        return Err("saved secrets are damaged".into());
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let (nonce, body) = sealed.split_at(12);
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), body)
        .map_err(|_| "saved secrets cannot be read with this server's key (LLM_WIKI_SECRET_KEY or secret.key changed); enter them again".to_string())?;
    serde_json::from_slice(&plain).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_round_trips_and_rejects_another_key() {
        let key = [7u8; 32];
        let mut values = BTreeMap::new();
        values.insert("password".to_string(), "s3cret".to_string());
        let sealed = seal_with(&key, &values).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("s3cret"));
        assert_eq!(open_with(&key, &sealed).unwrap(), values);
        assert!(open_with(&[8u8; 32], &sealed).unwrap_err().contains("enter them again"));
        assert_ne!(seal_with(&key, &values).unwrap(), sealed, "a fresh nonce each time");
    }

    #[test]
    fn keys_parse_from_hex_or_base64() {
        let hex = "00".repeat(32);
        assert_eq!(parse_key(&hex), Some([0u8; 32]));
        let b64 = base64::engine::general_purpose::STANDARD.encode([1u8; 32]);
        assert_eq!(parse_key(&b64), Some([1u8; 32]));
        assert_eq!(parse_key("short"), None);
    }
}
