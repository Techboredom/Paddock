//! Append-only structured audit log (JSON lines) for operator-visible events.
//!
//! The audit file is opt-in via `PADDOCK_AUDIT_FILE`; stdout logging stays
//! primary and unchanged. Bounded: before appending, if the file exceeds
//! `max_bytes` it is rotated to `<file>.1` (one backup, overwriting any
//! previous backup) and starts fresh. Mode 0600. Never panics; write
//! failures are logged to stdout and the request flow is unaffected.
//!
//! Each line: `{"ts": iso8601, "kind": "...", "fields": {k: v}}`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024;

pub struct Audit {
    path: PathBuf,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl Audit {
    pub fn new(path: PathBuf, max_bytes: u64) -> Self {
        Self {
            path,
            max_bytes,
            lock: Mutex::new(()),
        }
    }

    /// Append one event. Failures are logged to stdout (never panics).
    pub fn log(&self, kind: &str, fields: &[(&str, &str)]) {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut fields_map = serde_json::Map::new();
        for (k, v) in fields {
            fields_map.insert(k.to_string(), serde_json::Value::String(v.to_string()));
        }
        let line = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "kind": kind,
            "fields": fields_map,
        });
        if let Err(e) = self.append_line(&line) {
            tracing::warn!(error = %e, "audit log write failed");
        }
    }

    /// Path of the active audit file (for tests and docs).
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn append_line(&self, line: &serde_json::Value) -> std::io::Result<()> {
        self.rotate_if_needed()?;
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = file.metadata() {
                if meta.permissions().mode() & 0o777 != 0o600 {
                    let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
                }
            }
        }
        writeln!(file, "{}", serde_json::to_string(line)?)?;
        file.flush()?;
        Ok(())
    }

    /// Rotate when the file exceeds the cap: move the current file to
    /// `<file>.1` (overwriting any older backup) and start fresh.
    fn rotate_if_needed(&self) -> std::io::Result<()> {
        let Ok(meta) = fs::metadata(&self.path) else {
            return Ok(()); // nothing to rotate
        };
        if meta.len() <= self.max_bytes {
            return Ok(());
        }
        let backup = format!("{}.1", self.path.display());
        fs::rename(&self.path, &backup)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&backup, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "paddock-audit-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn appends_json_lines_and_creates_file_with_0600() {
        let path = tmp_file("append");
        let audit = Audit::new(path.clone(), DEFAULT_MAX_BYTES);
        audit.log("test_event", &[("actor", "alice"), ("target", "bob")]);
        audit.log("test_event_2", &[("actor", "alice")]);

        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["kind"], "test_event");
        assert_eq!(first["fields"]["actor"], "alice");
        assert_eq!(first["fields"]["target"], "bob");
        assert!(first["ts"].as_str().map(|s| !s.is_empty()).unwrap_or(false));

        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["kind"], "test_event_2");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "audit file is 0600");
        }
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rotates_when_over_cap() {
        let path = tmp_file("rotate");
        let audit = Audit::new(path.clone(), 128); // very small cap
        for i in 0..20 {
            audit.log("big_event", &[("n", &i.to_string())]);
        }
        let content = fs::read_to_string(&path).unwrap();
        assert!(
            fs::metadata(&path).unwrap().len() <= 256,
            "file stays bounded right after rotation; size={}",
            fs::metadata(&path).unwrap().len()
        );
        let backup = format!("{}.1", path.display());
        assert!(fs::metadata(&backup).is_ok(), "backup exists");
        // The last event is in either the active or the backup file.
        let active_has = content.contains("big_event");
        assert!(active_has, "active file contains events");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
