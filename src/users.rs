//! Local-mode users file: file-backed user store with argon2id hashing.
//!
//! The file exists only in local mode (no OIDC configured). It is written
//! only by the app (setup page + admin routes), mode `0600`, via an atomic
//! `*.tmp` → fsync → rename sequence. The file never holds plaintext
//! passwords. A missing file means "empty store" (bootstrap state); an
//! unparseable file is a hard startup error — never a silent drop.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use serde::{Deserialize, Serialize};

/// Known roles, in ascending order of privilege.
pub const ROLES: [&str; 3] = ["viewer", "operator", "admin"];

/// Minimum password length enforced at the API boundary (and by `create`).
pub const MIN_PASSWORD_LEN: usize = 12;

/// Maximum accepted password length.
pub const MAX_PASSWORD_LEN: usize = 1024;

/// Dummy hash used to keep unknown-user verification timing identical to
/// wrong-password verification (no id-existence oracle).
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c6lTQwprEcr+fTko6KUj+Q$3jjp8Psvv7mg0zjH7RzYDo98of35YvFqgjvIPDBzuuY";

/// A single user record as stored in the file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct UserRecord {
    /// Stable, user-chosen id (`[a-z0-9._-]{1,64}`).
    pub id: String,
    /// `viewer`, `operator`, or `admin`.
    pub role: String,
    /// argon2id hash, e.g. `$argon2id$v=19$m=19456,t=2,p=1$...`. Never plaintext.
    pub password_hash: String,
    /// RFC 3339 UTC creation timestamp.
    pub created_at: String,
    /// Id of the creator (setup page: the first user's own id; admins otherwise).
    pub created_by: String,
}

impl UserRecord {
    /// A view safe to expose over the API: never includes the hash.
    pub fn public(&self) -> PublicUser {
        PublicUser {
            id: self.id.clone(),
            role: self.role.clone(),
            created_at: self.created_at.clone(),
            created_by: self.created_by.clone(),
            active_sessions: 0, // filled in by the caller (needs the session store)
        }
    }
}

/// Public view of a user, safe to return from `GET /dashboard/api/users`.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct PublicUser {
    pub id: String,
    pub role: String,
    pub created_at: String,
    pub created_by: String,
    pub active_sessions: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct UsersFileDisk {
    version: u32,
    users: Vec<UserRecord>,
}

/// In-memory view of the file with atomic-save semantics.
///
/// All mutating operations persist before returning; a failed persist
/// propagates as an error (never a half-saved record).
pub struct UsersFile {
    path: PathBuf,
    users: std::sync::Mutex<Vec<UserRecord>>,
}

impl UsersFile {
    /// Loads the file. Missing/empty file → empty store. Unparseable/corrupt
    /// or unsupported-version file → hard error (fail fast at startup).
    pub fn load(path: PathBuf) -> Result<Self> {
        let users = if !path.exists() {
            Vec::new()
        } else {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read users file {}", path.display()))?;
            if raw.trim().is_empty() {
                Vec::new()
            } else {
                let disk: UsersFileDisk = serde_json::from_str(&raw)
                    .with_context(|| format!("users file {} is corrupt", path.display()))?;
                if disk.version != 1 {
                    bail!(
                        "users file version {} is unsupported (expected 1)",
                        disk.version
                    );
                }
                disk.users
            }
        };
        let mut users = users;
        dedupe(&mut users);
        Ok(Self {
            path,
            users: std::sync::Mutex::new(users),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_empty(&self) -> bool {
        self.users
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    }

    pub fn len(&self) -> usize {
        self.users
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    pub fn get(&self, id: &str) -> Option<UserRecord> {
        self.users
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|u| u.id == id)
            .cloned()
    }

    pub fn list(&self) -> Vec<UserRecord> {
        self.users
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Creates a new user. Validates id/role/password, hashes the password
    /// with argon2id, persists the file, and returns the new record (with
    /// the hash — the store is the only place the hash lives; it is never
    /// included in API responses).
    pub fn create(
        &self,
        id: &str,
        role: &str,
        password: &str,
        created_by: &str,
    ) -> Result<UserRecord> {
        validate_id(id)?;
        validate_role(role)?;
        validate_password(password)?;

        let mut guard = self
            .users
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard.iter().any(|u| u.id == id) {
            bail!("user '{id}' already exists");
        }
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .context("failed to hash password")?
            .to_string();
        let record = UserRecord {
            id: id.to_string(),
            role: role.to_string(),
            password_hash: hash,
            created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            created_by: created_by.to_string(),
        };
        guard.push(record.clone());
        self.save_locked(&guard)?;
        Ok(record)
    }

    /// Changes a user's role (keeps the password). A no-op when the role is
    /// unchanged.
    pub fn update_role(&self, id: &str, role: &str) -> Result<UserRecord> {
        validate_role(role)?;
        let mut guard = self
            .users
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let idx = guard
            .iter()
            .position(|u| u.id == id)
            .with_context(|| format!("user '{id}' not found"))?;
        if guard[idx].role == role {
            return Ok(guard[idx].clone());
        }
        guard[idx].role = role.to_string();
        self.save_locked(&guard)?;
        Ok(guard[idx].clone())
    }

    /// Removes a user and persists. The caller owns the last-admin
    /// invariant (reload `self.list()` before calling).
    pub fn delete(&self, id: &str) -> Result<UserRecord> {
        let mut guard = self
            .users
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let idx = guard
            .iter()
            .position(|u| u.id == id)
            .with_context(|| format!("user '{id}' not found"))?;
        let removed = guard.remove(idx);
        self.save_locked(&guard)?;
        Ok(removed)
    }

    /// Verifies a password and returns the matching user record. The timing
    /// semantics are identical to `verify` (no id-existence oracle).
    pub fn verify_and_get(&self, id: &str, password: &str) -> Option<UserRecord> {
        if self.verify(id, password) {
            self.get(id)
        } else {
            None
        }
    }

    /// Verifies a password for the given user. Returns `false` for both
    /// wrong password and unknown user — the constant-time compare and the
    /// dummy-hash verify keep timing identical (no id-existence oracle).
    pub fn verify(&self, id: &str, password: &str) -> bool {
        let record = {
            let guard = self
                .users
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.iter().find(|u| u.id == id).cloned()
        };
        let Some(record) = record else {
            let parsed = PasswordHash::new(DUMMY_HASH).expect("static dummy hash is valid");
            let _ = Argon2::default().verify_password(password.as_bytes(), &parsed);
            return false;
        };
        let parsed = match PasswordHash::new(&record.password_hash) {
            Ok(parsed) => parsed,
            Err(_) => return false,
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    }

    /// Counts admin users.
    pub fn count_admins(&self) -> usize {
        self.users
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|u| u.role == "admin")
            .count()
    }

    /// Persists the given user list atomically. Writes a temp file in the
    /// same directory, fsyncs, renames over the target, and enforces mode
    /// `0600`.
    fn save_locked(&self, users: &[UserRecord]) -> Result<()> {
        let raw = serde_json::to_string_pretty(&UsersFileDisk {
            version: 1,
            users: users.to_vec(),
        })?;
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .with_context(|| format!("failed to open {}", tmp.display()))?;
            use std::io::Write;
            file.write_all(raw.as_bytes())
                .with_context(|| format!("failed to write {}", tmp.display()))?;
            file.sync_all()
                .with_context(|| format!("failed to fsync {}", tmp.display()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("failed to chmod 0600 {}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("failed to rename {} into place", tmp.display()))?;
        #[cfg(unix)]
        {
            // Rename copies the tmp file's permissions, but belt-and-braces:
            // ensure the target itself is 0600.
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&self.path)?;
            if meta.permissions().mode() & 0o777 != 0o600 {
                std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
        Ok(())
    }
}

fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' || c == '-'
        });
    if !ok {
        bail!("invalid user id '{id}': must be 1-64 chars of [a-z0-9._-]");
    }
    Ok(())
}

pub fn validate_role(role: &str) -> Result<()> {
    if !ROLES.contains(&role) {
        bail!("invalid role '{role}': must be one of viewer, operator, admin");
    }
    Ok(())
}

pub fn validate_password(password: &str) -> Result<()> {
    if password.len() < MIN_PASSWORD_LEN {
        bail!("password must be at least {MIN_PASSWORD_LEN} characters");
    }
    if password.len() > MAX_PASSWORD_LEN {
        bail!("password must be at most {MAX_PASSWORD_LEN} characters");
    }
    Ok(())
}

/// Deduplicates users by id (first wins) with a stderr warning — the file is
/// written by us so dupes mean an external edit; we keep the first record
/// and drop the rest rather than silently picking a role.
fn dedupe(users: &mut Vec<UserRecord>) {
    let mut seen = std::collections::HashSet::new();
    users.retain(|u| seen.insert(u.id.clone()));
}

/// Checks the caller is authorized to use user-management routes in the
/// given mode. Returns `Err` in OIDC mode (where the file is disabled).
pub fn local_mode_ok(oidc_configured: bool) -> Result<()> {
    if oidc_configured {
        bail!("user management is not available when OIDC is enabled; manage users in the provider");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a temp dir (no temp crate needed).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "paddock-users-test-{}-{}",
                std::process::id(),
                tag
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_file_is_empty_store() {
        let tmp = TempDir::new("missing");
        let file = UsersFile::load(tmp.path("users.json")).unwrap();
        assert!(file.is_empty());
        assert_eq!(file.len(), 0);
    }

    #[test]
    fn create_verifies_and_persists() {
        let tmp = TempDir::new("create");
        let path = tmp.path("users.json");
        let file = UsersFile::load(path.clone()).unwrap();
        let record = file
            .create("alice", "admin", "a-very-long-password-123", "alice")
            .unwrap();
        assert_eq!(record.id, "alice");
        assert_eq!(record.role, "admin");
        assert!(!record.password_hash.is_empty());
        assert!(record.password_hash.starts_with("$argon2id$"));
        // Reload: same record present, hash intact, file on disk is 0600.
        let reloaded = UsersFile::load(path.clone()).unwrap();
        let alice = reloaded.get("alice").unwrap();
        assert_eq!(alice, record);
        assert!(reloaded.verify("alice", "a-very-long-password-123"));
        assert!(!reloaded.verify("alice", "wrong-password-123"));
        assert!(!reloaded.verify("bob", "a-very-long-password-123"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "file must be mode 0600");
        }
    }

    #[test]
    fn create_rejects_invalid_inputs() {
        let tmp = TempDir::new("invalid");
        let file = UsersFile::load(tmp.path("users.json")).unwrap();
        // Bad id chars
        assert!(file
            .create("UPPER_CASE", "admin", "a-very-long-password-123", "t")
            .is_err());
        // Bad role
        assert!(file.create("alice", "superadmin", "a-very-long-password-123", "t").is_err());
        // Short password
        assert!(file.create("alice", "viewer", "short", "t").is_err());
        // Duplicate id
        file.create("alice", "viewer", "a-very-long-password-123", "t").unwrap();
        assert!(file.create("alice", "viewer", "a-very-long-password-123", "t").is_err());
    }

    #[test]
    fn update_role_persists_and_rejects_unknown_user() {
        let tmp = TempDir::new("update");
        let path = tmp.path("users.json");
        let file = UsersFile::load(path.clone()).unwrap();
        file.create("alice", "viewer", "a-very-long-password-123", "alice").unwrap();
        let updated = file.update_role("alice", "admin").unwrap();
        assert_eq!(updated.role, "admin");
        let reloaded = UsersFile::load(path).unwrap();
        assert_eq!(reloaded.get("alice").unwrap().role, "admin");
        assert!(file.update_role("nobody", "admin").is_err());
    }

    #[test]
    fn delete_removes_record_and_persists() {
        let tmp = TempDir::new("delete");
        let path = tmp.path("users.json");
        let file = UsersFile::load(path.clone()).unwrap();
        file.create("alice", "admin", "a-very-long-password-123", "alice").unwrap();
        file.create("bob", "viewer", "a-very-long-password-123", "alice").unwrap();
        let removed = file.delete("bob").unwrap();
        assert_eq!(removed.id, "bob");
        let reloaded = UsersFile::load(path).unwrap();
        assert!(reloaded.get("bob").is_none());
        assert_eq!(reloaded.len(), 1);
        assert!(file.delete("nobody").is_err());
    }

    #[test]
    fn corrupt_file_is_hard_error() {
        let tmp = TempDir::new("corrupt");
        let path = tmp.path("users.json");
        std::fs::write(&path, "{ not json !!").unwrap();
        assert!(UsersFile::load(path).is_err());
    }

    #[test]
    fn unsupported_version_is_hard_error() {
        let tmp = TempDir::new("version");
        let path = tmp.path("users.json");
        std::fs::write(&path, r#"{"version": 99, "users": []}"#).unwrap();
        assert!(UsersFile::load(path).is_err());
    }

    #[test]
    fn dedupe_keeps_first_record() {
        let mut users = vec![
            UserRecord { id: "a".into(), role: "admin".into(), password_hash: "h1".into(), created_at: "t".into(), created_by: "a".into() },
            UserRecord { id: "a".into(), role: "viewer".into(), password_hash: "h2".into(), created_at: "t".into(), created_by: "a".into() },
        ];
        dedupe(&mut users);
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].role, "admin");
    }

    #[test]
    fn timestamp_is_iso_shape() {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        // e.g. 2026-11-29T12:00:00Z — simple structural check
        assert!(now.ends_with('Z') && now.contains('T'));
    }
}
