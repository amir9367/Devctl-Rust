//! `devctl secret` — per-project encrypted .env vault.
//!
//! The vault is a single file per project at `~/.devctl/vault/<project>.enc`.
//! Key derivation: argon2id(master_password, salt) → 32-byte key; the JSON blob
//! is sealed with XSalsa20-Poly1305 (the same primitive as NaCl's SecretBox).
//!
//! On-disk layout (clean reimplementation — not byte-compatible with the Python
//! PyNaCl version): `salt(16) || nonce(24) || ciphertext`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{compiler_fence, Ordering};

use anyhow::{anyhow, Result};
use crypto_secretbox::{
    aead::{Aead, KeyInit},
    Key, Nonce, XSalsa20Poly1305,
};

use crate::storage;
use crate::ui;
use crate::util;

pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 24;

type Vault = BTreeMap<String, String>;

fn zeroize_slice(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned mutable reference to a `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

struct SecretBytes(Vec<u8>);

impl SecretBytes {
    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_slice(&mut self.0);
    }
}

struct DerivedKey {
    salt: [u8; SALT_LEN],
    key: [u8; 32],
}

impl Drop for DerivedKey {
    fn drop(&mut self) {
        zeroize_slice(&mut self.key);
    }
}

fn resolve_project_name(explicit: Option<String>) -> Result<String> {
    let name = explicit.unwrap_or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default()
    });
    util::validate_name(&name, "project")?;
    Ok(name)
}

fn vault_path(project: &str) -> Result<PathBuf> {
    storage::ensure_dirs()?;
    Ok(storage::vault_dir().join(format!("{project}.enc")))
}

/// Read the master password from the environment or prompt for it.
fn password() -> Result<SecretBytes> {
    if let Ok(env) = std::env::var("DEVCTL_MASTER_PASSWORD") {
        if !env.is_empty() {
            return Ok(SecretBytes(env.into_bytes()));
        }
    }
    let pw = rpassword::prompt_password("Master password: ")?;
    Ok(SecretBytes(pw.into_bytes()))
}

fn derive_key(password: &[u8], salt: &[u8; SALT_LEN]) -> Result<DerivedKey> {
    let mut key = [0u8; 32];
    argon2::Argon2::default()
        .hash_password_into(password, salt, &mut key)
        .map_err(|e| anyhow!("key derivation failed: {e}"))?;
    Ok(DerivedKey { salt: *salt, key })
}

/// Decrypt the vault and return the derived key so mutating commands (`set`,
/// `rm`) can re-encrypt without running Argon2id a second time.
fn load(project: &str, password: &[u8]) -> Result<(Vault, Option<DerivedKey>)> {
    let path = vault_path(project)?;
    if !path.exists() {
        return Ok((Vault::new(), None));
    }
    let blob = std::fs::read(&path)?;
    if blob.len() < SALT_LEN + NONCE_LEN {
        return Err(anyhow!("vault file is corrupt"));
    }
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&blob[..SALT_LEN]);
    let nonce = &blob[SALT_LEN..SALT_LEN + NONCE_LEN];
    let ciphertext = &blob[SALT_LEN + NONCE_LEN..];

    let derived = derive_key(password, &salt)?;
    let cipher = XSalsa20Poly1305::new(Key::from_slice(&derived.key));
    let mut plaintext = cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| anyhow!("Failed to decrypt — wrong password?"))?;
    let vault = serde_json::from_slice(&plaintext);
    zeroize_slice(&mut plaintext);
    Ok((vault?, Some(derived)))
}

fn save(
    project: &str,
    password: &[u8],
    data: &Vault,
    existing_key: Option<&DerivedKey>,
) -> Result<()> {
    let path = vault_path(project)?;
    // Reuse the already-derived key when updating an existing vault (saves a
    // full Argon2id pass), or derive a fresh salted key for a brand-new vault.
    let fresh_key = match existing_key {
        Some(_) => None,
        None => {
            let mut salt = [0u8; SALT_LEN];
            getrandom::getrandom(&mut salt).map_err(|e| anyhow!("randomness failed: {e}"))?;
            Some(derive_key(password, &salt)?)
        }
    };
    let dk = existing_key.or(fresh_key.as_ref()).unwrap();

    let mut nonce = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce).map_err(|e| anyhow!("randomness failed: {e}"))?;

    let cipher = XSalsa20Poly1305::new(Key::from_slice(&dk.key));
    let mut plaintext = serde_json::to_vec(data)?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext.as_ref())
        .map_err(|e| anyhow!("encryption failed: {e}"))?;
    zeroize_slice(&mut plaintext);

    let mut out = Vec::with_capacity(SALT_LEN + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&dk.salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    util::atomic_write_private(&path, &out)?;
    Ok(())
}

/// Load, or print the (styled) error and signal exit-1 to the caller.
fn load_or_report(project: &str, password: &[u8]) -> Result<Option<(Vault, Option<DerivedKey>)>> {
    match load(project, password) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            println!("{}", ui::red(&e.to_string()));
            Ok(None)
        }
    }
}

pub fn set(key: String, value: String, project: Option<String>) -> Result<i32> {
    if key.trim().is_empty() {
        println!("{}", ui::red("Secret key cannot be empty."));
        return Ok(1);
    }
    let proj = match resolve_project_name(project) {
        Ok(p) => p,
        Err(e) => {
            println!("{}", ui::red(&e.to_string()));
            return Ok(1);
        }
    };
    let pw = password()?;
    let Some((mut data, derived)) = load_or_report(&proj, pw.as_slice())? else {
        return Ok(1);
    };
    data.insert(key.clone(), value);
    save(&proj, pw.as_slice(), &data, derived.as_ref())?;
    println!(
        "{} Saved {} in vault '{}'",
        ui::green("✓"),
        ui::bold(&key),
        proj
    );
    Ok(0)
}

pub fn get(key: String, project: Option<String>) -> Result<i32> {
    let proj = match resolve_project_name(project) {
        Ok(p) => p,
        Err(e) => {
            println!("{}", ui::red(&e.to_string()));
            return Ok(1);
        }
    };
    let pw = password()?;
    let Some((data, _)) = load_or_report(&proj, pw.as_slice())? else {
        return Ok(1);
    };
    match data.get(&key) {
        Some(v) => {
            // Bare stdout — scripting-friendly.
            println!("{v}");
            Ok(0)
        }
        None => {
            println!(
                "{}",
                ui::red(&format!("No such key '{key}' in vault '{proj}'."))
            );
            Ok(1)
        }
    }
}

pub fn list(project: Option<String>) -> Result<i32> {
    use comfy_table::{presets::UTF8_FULL, Cell, Table};

    let proj = match resolve_project_name(project) {
        Ok(p) => p,
        Err(e) => {
            println!("{}", ui::red(&e.to_string()));
            return Ok(1);
        }
    };
    let pw = password()?;
    let Some((data, _)) = load_or_report(&proj, pw.as_slice())? else {
        return Ok(1);
    };
    if data.is_empty() {
        println!("{}", ui::dim(&format!("Vault '{proj}' is empty.")));
        return Ok(0);
    }
    let mut table = Table::new();
    table.load_preset(UTF8_FULL);
    table.set_header(vec!["Key", "Value"]);
    for (k, v) in &data {
        let masked = "•".repeat(v.chars().count().min(12));
        table.add_row(vec![Cell::new(k), Cell::new(masked)]);
    }
    println!("Vault: {proj}");
    println!("{table}");
    Ok(0)
}

pub fn rm(key: String, project: Option<String>) -> Result<i32> {
    let proj = match resolve_project_name(project) {
        Ok(p) => p,
        Err(e) => {
            println!("{}", ui::red(&e.to_string()));
            return Ok(1);
        }
    };
    let pw = password()?;
    let Some((mut data, derived)) = load_or_report(&proj, pw.as_slice())? else {
        return Ok(1);
    };
    if data.remove(&key).is_none() {
        println!("{}", ui::yellow(&format!("No such key '{key}'.")));
        return Ok(0);
    }
    save(&proj, pw.as_slice(), &data, derived.as_ref())?;
    println!("{} Removed {}", ui::green("✓"), ui::bold(&key));
    Ok(0)
}
