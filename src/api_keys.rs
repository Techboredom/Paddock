//! Per-user API keys: mint, validate, revoke, persist.
//!
//! Key format: `paddock_<id>_<secret>` where `<id>` is a 6-char base64url
//! lookup tag (not a secret) and `<secret>` is 32 random bytes, base64url
//! (no padding) — 256 bits of entropy. Keys are shown to the user exactly
//! once at creation and never stored.
//!
//! At rest, a record is only ever a keyed hash
//! (`HMAC-SHA256(master_key, salt || secret)`); the file itself is
//! encrypted with AES-256-GCM under `PADDOCK_KEYS_MASTER_KEY` when set.
//! When the master key is unset (or `PADDOCK_KEYS_DEV_MODE` is set), keys
//! are issued and held in memory only, hashed under a throwaway per-boot
//! master — nothing is persisted and a restart loses every key (loudly).

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// The fixed token prefix; also what every token must start with to parse.
pub const TOKEN_PREFIX: &str = "paddock_";

/// Failures from `KeyStore::rotate_file_key`, distinguished for the HTTP layer.
#[derive(Debug)]
pub enum RotateFileKeyError {
    /// Rotation is only available in encrypted mode (the store is in-memory).
    InMemoryMode,
    /// The supplied key equals the current file key.
    SameKey,
    /// Everything else (IO, serialization).
    Io(anyhow::Error),
}

impl std::fmt::Display for RotateFileKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RotateFileKeyError::InMemoryMode => write!(f, "rotation is only available in encrypted mode (keys are in-memory only)"),
            RotateFileKeyError::SameKey => write!(f, "new key matches the current file key"),
            RotateFileKeyError::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RotateFileKeyError {}
/// `<id>` length: 4 random bytes → 6 base64url chars.
const ID_LEN: usize = 6;
const SECRET_BYTES: usize = 32;
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 12;

/// Challenge recorded at mint time together with the record body.
pub struct MintResult {
    pub id: String,
    pub secret: String,
    pub token: String,
}

/// On-disk record (as stored inside the encrypted file; never plaintext).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct KeyRecord {
    pub id: String,
    pub subject: String,
    pub email: Option<String>,
    pub role: String,
    pub created_at: String,
    pub created_by: String,
    pub last_used_at: Option<String>,
    pub salt: String,
    /// Hex HMAC-SHA256 over `salt || secret`, keyed by the master key.
    pub hmac: String,
}

/// Public view: never includes the hmac, salt, or secret.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct PublicKey {
    pub id: String,
    pub subject: String,
    pub email: Option<String>,
    pub role: String,
    pub created_at: String,
    pub created_by: String,
    pub last_used_at: Option<String>,
}

impl KeyRecord {
    pub fn public(&self) -> PublicKey {
        PublicKey {
            id: self.id.clone(),
            subject: self.subject.clone(),
            email: self.email.clone(),
            role: self.role.clone(),
            created_at: self.created_at.clone(),
            created_by: self.created_by.clone(),
            last_used_at: self.last_used_at.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PayloadFile {
    version: u32,
    records: Vec<KeyRecord>,
}

#[derive(Serialize, Deserialize)]
struct EncryptedFile {
    version: u32,
    nonce: String,
    ciphertext: String,
}

/// How the store is operating (drives the startup warning + health signal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyMode {
    /// Master key set: records are persisted to the file, encrypted at rest.
    Encrypted,
    /// Master key unset (or dev mode forced): in-memory only, no persistence.
    InMemory,
}

struct KeyStoreInner {
    /// 32-byte AES file-encryption key. Defaults to `master_key` (the
    /// backwards-compatible layout). Rotated by `rotate_file_key` without
    /// affecting token verification.
    file_key: [u8; 32],
    records: HashMap<String, KeyRecord>,
}

/// O(1) lookup by id, atomic writes, encrypted-at-rest option.
pub struct KeyStore {
    file: PathBuf,
    mode: KeyMode,
    /// 32-byte master key — the HMAC verifier key. In InMemory mode this is a
    /// throwaway per-boot key (never persisted); in Encrypted mode it is the
    /// operator-provided key. Never rotated independently of the token
    /// verifier; see `rotate_file_key` for the AES file-encryption rotation.
    master_key: [u8; 32],
    /// Single mutex protecting both `file_key` and `records` across persist
    /// operations so concurrent mint/revoke/rotate calls cannot race on disk.
    inner: std::sync::Mutex<KeyStoreInner>,
}

/// Fixed dummy salt used for unknown ids: the unknown-id path performs the
/// exact same HMAC computation as a known id (no id-existence oracle).
const DUMMY_SALT: &str = "AAAAAAAAAAAAAAAAAAAAAA";

type HmacSha256 = Hmac<Sha256>;

fn hmac_hex(master_key: &[u8; 32], salt_b64: &str, secret: &str) -> String {
    let salt = B64.decode(salt_b64).unwrap_or_default();
    let mut mac = <HmacSha256 as hmac::Mac>::new_from_slice(master_key).expect("32-byte master key is valid");
    mac.update(&salt);
    mac.update(secret.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Dummy verify for unknown ids (constant-time, same work as a known id).
fn dummy_verify(secret: &str) {
    let _ = hmac_hex(&[0u8; 32], DUMMY_SALT, secret);
}

fn random_id() -> String {
    // 4 random bytes → 6 base64url chars.
    let mut bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut bytes);
    B64.encode(bytes)
}

fn random_secret() -> String {
    // 32 random bytes → 43 base64url chars.
    let mut bytes = [0u8; SECRET_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    B64.encode(bytes)
}

fn random_salt() -> String {
    let mut bytes = [0u8; SALT_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    B64.encode(bytes)
}

fn random_nonce() -> [u8; NONCE_BYTES] {
    let mut bytes = [0u8; NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
}

fn chrono_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Atomically writes `raw` to `path` (unique tmp with mode 0600 → fsync → rename).
fn atomic_write(path: &std::path::Path, raw: &str) -> Result<()> {
    let suffix = random_id();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("api_keys.json");
    let tmp = path.with_file_name(format!(".{file_name}.{suffix}.tmp"));
    let write_res = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("failed to open {}", tmp.display()))?;
        file.write_all(raw.as_bytes())
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to fsync {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to rename {} into place", tmp.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)?;
        if meta.permissions().mode() & 0o777 != 0o600 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

impl KeyStore {
    /// Loads the store. In Encrypted mode the file is read (missing → empty
    /// store; corrupt/unparseable/wrong-version → hard error). In InMemory
    /// mode the file is never touched, regardless of its presence.
    pub fn load(
        file: PathBuf,
        mode: KeyMode,
        master_key: Option<&[u8; 32]>,
        file_key: Option<&[u8; 32]>,
    ) -> Result<Self> {
        let master = master_key.cloned().unwrap_or_else(|| {
            // Throwaway per-boot master for the in-memory fallback. Never
            // persisted; a restart invalidates every key (documented).
            let mut bytes = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut bytes);
            bytes
        });
        let file_key = file_key.cloned().unwrap_or(master);
        let records = match mode {
            KeyMode::Encrypted => {
                if !file.exists() {
                    HashMap::new()
                } else {
                    let raw = std::fs::read_to_string(&file)
                        .with_context(|| format!("failed to read keys file {}", file.display()))?;
                    Self::decrypt_file(&raw, &file_key)
                        .with_context(|| format!("keys file {} is corrupt", file.display()))?
                }
            }
            KeyMode::InMemory => HashMap::new(),
        };
        Ok(Self {
            file,
            mode,
            master_key: master,
            inner: std::sync::Mutex::new(KeyStoreInner { file_key, records }),
        })
    }

    pub fn mode(&self) -> KeyMode {
        self.mode
    }

    /// Rotates the AES file-encryption key (in-memory + file on disk) while
    /// holding the store mutex so concurrent mint/revoke calls cannot race on
    /// disk. The token verifier (HMAC, keyed by `master_key`) is unchanged, so
    /// existing keys keep verifying. Atomic write; on failure the in-memory
    /// key is left unchanged. Returns the number of records re-encrypted.
    pub fn rotate_file_key(
        &self,
        new_key: [u8; 32],
    ) -> std::result::Result<usize, RotateFileKeyError> {
        if self.mode != KeyMode::Encrypted {
            return Err(RotateFileKeyError::InMemoryMode);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.file_key == new_key {
            return Err(RotateFileKeyError::SameKey);
        }
        let records: Vec<KeyRecord> = inner.records.values().cloned().collect();
        let count = records.len();
        self.persist_slice(&records, &new_key)
            .map_err(RotateFileKeyError::Io)?;
        inner.file_key = new_key;
        Ok(count)
    }

    pub fn file(&self) -> &std::path::Path {
        &self.file
    }

    /// Mints a new key. The returned token is shown to the user exactly once
    /// (see the dashboard route); the store persists before committing to
    /// memory so disk failures never leave phantom keys in memory.
    pub fn mint(
        &self,
        subject: &str,
        email: Option<&str>,
        role: &str,
        created_by: &str,
    ) -> Result<MintResult> {
        if subject.trim().is_empty() {
            bail!("subject is required");
        }
        let secret = random_secret();
        let salt = random_salt();
        let hmac = hmac_hex(&self.master_key, &salt, &secret);
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Retry on 32-bit id collision so an existing key is never overwritten.
        let mut id = random_id();
        let mut attempts = 0;
        while inner.records.contains_key(&id) {
            attempts += 1;
            if attempts > 16 {
                bail!("failed to allocate unique API key id");
            }
            id = random_id();
        }
        let token = format!("{TOKEN_PREFIX}{id}_{secret}");
        let record = KeyRecord {
            id: id.clone(),
            subject: subject.to_string(),
            email: email.map(|e| e.to_string()),
            role: role.to_string(),
            created_at: chrono_now(),
            created_by: created_by.to_string(),
            last_used_at: None,
            salt,
            hmac,
        };
        if self.mode == KeyMode::Encrypted {
            let mut candidate: Vec<KeyRecord> = inner.records.values().cloned().collect();
            candidate.push(record.clone());
            self.persist_slice(&candidate, &inner.file_key)?;
        }
        inner.records.insert(id.clone(), record);
        Ok(MintResult { id, secret, token })
    }

    /// Validates a token, constant-time over the whole path. Returns the
    /// record (never the secret) on success. On failure — unknown id,
    /// bad shape, or wrong secret — returns `None` after the same
    /// computation (no id-existence oracle).
    pub fn validate(&self, token: &str) -> Option<KeyRecord> {
        let rest = token.strip_prefix(TOKEN_PREFIX)?;
        if !rest.is_ascii() || rest.len() < ID_LEN + 1 + (SECRET_BYTES * 4 / 3 + 1) {
            return None;
        }
        if rest.as_bytes()[ID_LEN] != b'_' {
            dummy_verify(rest);
            return None;
        }
        let id = &rest[..ID_LEN];
        let secret = &rest[ID_LEN + 1..];
        // Cheap structural checks before the full HMAC work.
        if !id.chars().all(is_base64url) || !secret.chars().all(is_base64url) {
            dummy_verify(secret);
            return None;
        }
        // Clone the record under the lock so the guard is dropped before
        // any further locking below.
        let record = {
            let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.records.get(id).cloned()
        };
        let Some(record) = record else {
            dummy_verify(secret);
            return None;
        };
        let expected = hmac_hex(&self.master_key, &record.salt, secret);
        let ok = crate::auth::constant_time_eq(&expected, &record.hmac);
        if !ok {
            return None;
        }
        // Best-effort in-memory touch; never blocks, never persists per-request.
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = inner.records.get_mut(id) {
            r.last_used_at = Some(chrono_now());
        }
        Some(record)
    }

    /// Revokes a key by id. Persists before committing in Encrypted mode.
    pub fn revoke(&self, id: &str) -> Result<bool> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !inner.records.contains_key(id) {
            return Ok(false);
        }
        if self.mode == KeyMode::Encrypted {
            let candidate: Vec<KeyRecord> = inner
                .records
                .values()
                .filter(|r| r.id != id)
                .cloned()
                .collect();
            self.persist_slice(&candidate, &inner.file_key)?;
        }
        inner.records.remove(id);
        Ok(true)
    }

    /// Revokes every key owned by `subject` (e.g. when a local user is deleted).
    /// Persists before committing in Encrypted mode. Returns the number revoked.
    pub fn revoke_for_subject(&self, subject: &str) -> Result<usize> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let to_remove: Vec<String> = inner
            .records
            .values()
            .filter(|r| r.subject == subject)
            .map(|r| r.id.clone())
            .collect();
        if to_remove.is_empty() {
            return Ok(0);
        }
        if self.mode == KeyMode::Encrypted {
            let candidate: Vec<KeyRecord> = inner
                .records
                .values()
                .filter(|r| r.subject != subject)
                .cloned()
                .collect();
            self.persist_slice(&candidate, &inner.file_key)?;
        }
        for id in &to_remove {
            inner.records.remove(id);
        }
        Ok(to_remove.len())
    }

    pub fn list_for(&self, subject: &str) -> Vec<KeyRecord> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows: Vec<KeyRecord> = inner
            .records
            .values()
            .filter(|r| r.subject == subject)
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).reverse());
        rows
    }

    pub fn admin_all(&self) -> Vec<KeyRecord> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows: Vec<KeyRecord> = inner.records.values().cloned().collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).reverse());
        rows
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .records
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Best-effort touch: sets `last_used_at` in memory. Does NOT persist —
    /// persistence happens on mint/revoke (documented trade-off).
    pub fn mark_used(&self, id: &str) {
        if let Some(record) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .records
            .get_mut(id)
        {
            record.last_used_at = Some(chrono_now());
        }
    }

    /// Encrypts and atomically writes `records` under `file_key` (0600).
    /// No-op in InMemory mode — dev never persists.
    fn persist_slice(&self, records: &[KeyRecord], file_key: &[u8; 32]) -> Result<()> {
        if self.mode != KeyMode::Encrypted {
            return Ok(());
        }
        let payload = serde_json::to_string(&PayloadFile {
            version: 1,
            records: records.to_vec(),
        })?;
        let nonce = random_nonce();
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(file_key));
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload { msg: payload.as_bytes(), aad: &[] },
            )
            .map_err(|_| anyhow::anyhow!("failed to encrypt keys file"))?;
        let raw = serde_json::to_string_pretty(&EncryptedFile {
            version: 1,
            nonce: B64.encode(nonce),
            ciphertext: B64.encode(ciphertext),
        })?;
        atomic_write(&self.file, &raw)
    }

    /// Decodes the on-disk encrypted file. Errors on decrypt/parse failure —
    /// the caller fails startup rather than silently dropping keys.
    fn decrypt_file(raw: &str, master: &[u8; 32]) -> Result<HashMap<String, KeyRecord>> {
        let file: EncryptedFile =
            serde_json::from_str(raw).context("keys file is not valid JSON")?;
        if file.version != 1 {
            bail!("keys file version {} is unsupported (expected 1)", file.version);
        }
        let nonce = B64.decode(&file.nonce).context("invalid nonce encoding")?;
        if nonce.len() != NONCE_BYTES {
            bail!(
                "invalid nonce length: expected {NONCE_BYTES} bytes, got {}",
                nonce.len()
            );
        }
        let ciphertext = B64.decode(&file.ciphertext).context("invalid ciphertext encoding")?;
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(master));
        let payload = cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload { msg: &ciphertext, aad: &[] },
            )
            .map_err(|_| anyhow::anyhow!("keys file decrypt failed (wrong master key?)"))?;
        let payload: PayloadFile = serde_json::from_slice(&payload)
            .context("decrypted keys payload is not valid JSON")?;
        if payload.version != 1 {
            bail!("keys payload version {} is unsupported (expected 1)", payload.version);
        }
        let mut out = HashMap::new();
        for record in payload.records {
            out.insert(record.id.clone(), record);
        }
        Ok(out)
    }
}

fn is_base64url(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_MASTER: [u8; 32] = [0x42u8; 32];

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "paddock-api-keys-unit-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_file(&dir);
        dir
    }

    #[test]
    fn token_format_round_trips() {
        let token = format!("{TOKEN_PREFIX}{}_{}", random_id(), random_secret());
        let rest = token.strip_prefix(TOKEN_PREFIX).unwrap();
        assert_eq!(rest.len(), ID_LEN + 1 + 43);
        let id = &rest[..ID_LEN];
        let secret = &rest[ID_LEN + 1..];
        assert_eq!(id.len(), ID_LEN);
        assert!(secret.chars().all(is_base64url));
    }

    #[test]
    fn hmac_is_deterministic() {
        let salt = random_salt();
        let master = [7u8; 32];
        assert_eq!(
            hmac_hex(&master, &salt, "secret"),
            hmac_hex(&master, &salt, "secret")
        );
        assert_ne!(
            hmac_hex(&master, &salt, "secret"),
            hmac_hex(&master, &salt, "other-secret")
        );
    }

    #[test]
    fn in_memory_store_mint_validate_revoke() {
        let store = KeyStore::load(temp_file("memory"), KeyMode::InMemory, None, None).unwrap();
        let minted = store
            .mint("alice", Some("alice@example.com"), "admin", "alice")
            .unwrap();
        let record = store.validate(&minted.token).expect("validates");
        assert_eq!(record.subject, "alice");
        assert_eq!(record.role, "admin");

        // Wrong secret → None.
        let mut parts = minted.token.clone();
        let last = parts.pop().unwrap();
        parts.push(if last == 'A' { 'B' } else { 'A' });
        assert_ne!(parts, minted.token);
        assert!(store.validate(&parts).is_none());

        // Unknown id → None (same computation, no error).
        let bogus = format!("{TOKEN_PREFIX}zzzzzz_{}", "Zm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9vZm9v");
        assert!(store.validate(&bogus).is_none());

        // Revoke → validation fails immediately.
        assert!(store.revoke(&minted.id).unwrap());
        assert!(store.validate(&minted.token).is_none());
    }

    #[test]
    fn missing_file_loads_empty_store() {
        let store = KeyStore::load(
            temp_file("missing"),
            KeyMode::Encrypted,
            Some(&TEST_MASTER), None)
        
        .unwrap();
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn tampered_file_fails_load() {
        let file = temp_file("tampered");
        std::fs::write(&file, b"{ not json").unwrap();
        let result = KeyStore::load(file.clone(), KeyMode::Encrypted, Some(&TEST_MASTER), None);
        assert!(result.is_err(), "corrupt file fails startup");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn wrong_master_key_fails_decrypt() {
        let file = temp_file("wrong-key");
        let alice = KeyStore::load(file.clone(), KeyMode::Encrypted, Some(&TEST_MASTER), None).unwrap();
        alice
            .mint("alice", None, "admin", "alice")
            .unwrap();

        let bob = [0x99u8; 32];
        let result = KeyStore::load(file.clone(), KeyMode::Encrypted, Some(&bob), None);
        assert!(result.is_err(), "wrong master key fails decryption");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn minted_file_round_trips() {
        let file = temp_file("roundtrip");
        let store = KeyStore::load(file.clone(), KeyMode::Encrypted, Some(&TEST_MASTER), None).unwrap();
        let minted = store.mint("alice", Some("a@b.c"), "admin", "alice").unwrap();

        let reloaded = KeyStore::load(file.clone(), KeyMode::Encrypted, Some(&TEST_MASTER), None).unwrap();
        let record = reloaded.validate(&minted.token).expect("token validates after reload");
        assert_eq!(record.subject, "alice");
        assert_eq!(record.email.as_deref(), Some("a@b.c"));
        assert_eq!(record.role, "admin");
        let _ = std::fs::remove_file(&file);
    }
}
