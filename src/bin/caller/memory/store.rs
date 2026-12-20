//! Durable append-only JSONL store for the Memory service.
//!
//! On-disk layout under `<state_root>/memory-plane/`:
//! - `plane.lock`      — exclusive advisory flock; second opener gets
//!   `StoreError::LockDenied` (used by the handover role watch).
//! - `plane.meta.json` — `{ "v": 1, "plane_id": "<64-hex>" }` (0600).
//! - `claims.jsonl`    — append-only newline-delimited JSON of
//!   [`JournalEntry`] records (0600), flushed via `sync_all` on every
//!   append. A torn trailing fragment without `\n` is truncated cleanly
//!   on reopen; any corrupt complete line returns `StoreError::LogCorrupt`.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write as IoWrite};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::types::{hex32, ClaimProvenance};

/// Store-level errors.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StoreError {
    /// Another live daemon handle holds `plane.lock`.
    #[error("rejected: lock-denied (another process holds this memory store)")]
    LockDenied,
    /// Corruption evidence in `{file}` — store is not opened read-write.
    #[error("rejected: log-corrupt ({file}: {why})")]
    LogCorrupt { file: &'static str, why: String },
    /// Write/flush or filesystem error.
    #[error("rejected: storage-io ({0})")]
    StorageIo(String),
}

fn default_policy() -> String {
    "workflow-v1".into()
}

/// One append-only record in `claims.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum JournalEntry {
    Claim {
        id: String,
        kind: String,
        statement: String,
        sensitivity: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        labels: Vec<String>,
        created_ms: u64,
        proposed_by: ClaimProvenance,
    },
    Judgment {
        id: String,
        verdict: String,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replacement: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        at_ms: u64,
        judged_by: ClaimProvenance,
        #[serde(default = "default_policy")]
        policy: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct PlaneMetaV1 {
    v: u32,
    plane_id: String,
}

pub(crate) fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub(crate) fn rand32() -> [u8; 32] {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    b
}

#[cfg(unix)]
fn restrict_mode(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| StoreError::StorageIo(format!("chmod 0600 {}: {e}", path.display())))
}

#[cfg(not(unix))]
fn restrict_mode(_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn durable_write(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let tmp = path.with_extension("tmp");
    let io = |e: std::io::Error| StoreError::StorageIo(e.to_string());
    let mut f = File::create(&tmp).map_err(io)?;
    f.write_all(bytes).map_err(io)?;
    f.sync_all().map_err(io)?;
    std::fs::rename(&tmp, path).map_err(io)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent).map_err(io)?;
    }
    restrict_mode(path)?;
    Ok(())
}

/// Durable append-only JSONL store guarded by an exclusive `plane.lock`.
pub(crate) struct DurableStore {
    _dir: PathBuf,
    _lock: File,
    log: File,
    frozen: bool,
}

impl DurableStore {
    fn lock_store(dir: &Path) -> Result<File, StoreError> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("plane.lock"))
            .map_err(|e| StoreError::StorageIo(e.to_string()))?;
        match lock.try_lock() {
            Ok(()) => Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => Err(StoreError::LockDenied),
            Err(std::fs::TryLockError::Error(e)) => Err(StoreError::StorageIo(e.to_string())),
        }
    }

    /// Open an existing durable memory store or initialize a new one at `dir`.
    pub(crate) fn open_or_create(
        dir: &Path,
    ) -> Result<(DurableStore, [u8; 32], Vec<JournalEntry>), StoreError> {
        std::fs::create_dir_all(dir).map_err(|e| StoreError::StorageIo(e.to_string()))?;
        let lock = Self::lock_store(dir)?;

        let meta_path = dir.join("plane.meta.json");
        let plane_id = if meta_path.exists() {
            let raw = std::fs::read(&meta_path)
                .map_err(|e| StoreError::StorageIo(format!("plane.meta.json: {e}")))?;
            let meta: PlaneMetaV1 =
                serde_json::from_slice(&raw).map_err(|e| StoreError::LogCorrupt {
                    file: "plane.meta.json",
                    why: e.to_string(),
                })?;
            unhex32(&meta.plane_id).ok_or_else(|| StoreError::LogCorrupt {
                file: "plane.meta.json",
                why: "invalid plane_id hex".into(),
            })?
        } else {
            let id = rand32();
            let meta = PlaneMetaV1 {
                v: 1,
                plane_id: hex32(&id),
            };
            let bytes = serde_json::to_vec_pretty(&meta)
                .map_err(|e| StoreError::StorageIo(e.to_string()))?;
            durable_write(&meta_path, &bytes)?;
            id
        };

        let log_path = dir.join("claims.jsonl");
        let entries = if log_path.exists() {
            Self::recover_log(&log_path)?
        } else {
            durable_write(&log_path, b"")?;
            Vec::new()
        };

        let log = OpenOptions::new()
            .append(true)
            .open(&log_path)
            .map_err(|e| StoreError::StorageIo(e.to_string()))?;

        Ok((
            DurableStore {
                _dir: dir.to_path_buf(),
                _lock: lock,
                log,
                frozen: false,
            },
            plane_id,
            entries,
        ))
    }

    fn recover_log(path: &Path) -> Result<Vec<JournalEntry>, StoreError> {
        let mut raw = Vec::new();
        File::open(path)
            .and_then(|mut f| f.read_to_end(&mut raw))
            .map_err(|e| StoreError::StorageIo(format!("claims.jsonl: {e}")))?;

        let mut entries = Vec::new();
        let mut pos = 0usize;
        let mut durable_end = 0usize;
        let mut line_no = 0usize;

        while pos < raw.len() {
            line_no += 1;
            let nl = raw[pos..].iter().position(|&b| b == b'\n');
            let Some(rel_end) = nl else {
                // Unterminated trailing fragment — torn append before newline.
                // Truncate back to `durable_end` below.
                break;
            };
            let line_bytes = &raw[pos..pos + rel_end];
            let next_pos = pos + rel_end + 1;
            let trimmed = std::str::from_utf8(line_bytes)
                .map_err(|e| StoreError::LogCorrupt {
                    file: "claims.jsonl",
                    why: format!("line {line_no}: invalid utf-8: {e}"),
                })?
                .trim();
            if !trimmed.is_empty() {
                let entry: JournalEntry =
                    serde_json::from_str(trimmed).map_err(|e| StoreError::LogCorrupt {
                        file: "claims.jsonl",
                        why: format!("line {line_no}: {e}"),
                    })?;
                entries.push(entry);
            }
            pos = next_pos;
            durable_end = next_pos;
        }

        if durable_end < raw.len() {
            let f = OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(|e| StoreError::StorageIo(e.to_string()))?;
            f.set_len(durable_end as u64)
                .map_err(|e| StoreError::StorageIo(e.to_string()))?;
            f.sync_all()
                .map_err(|e| StoreError::StorageIo(e.to_string()))?;
        }

        Ok(entries)
    }

    /// Append one entry and fsync before returning Ok.
    pub(crate) fn append(&mut self, entry: &JournalEntry) -> Result<(), StoreError> {
        if self.frozen {
            return Err(StoreError::StorageIo(
                "writer frozen by an earlier flush failure".into(),
            ));
        }
        let mut line =
            serde_json::to_vec(entry).map_err(|e| StoreError::StorageIo(e.to_string()))?;
        line.push(b'\n');
        let outcome = self.log.write_all(&line).and_then(|()| self.log.sync_all());
        if let Err(e) = outcome {
            self.frozen = true;
            return Err(StoreError::StorageIo(e.to_string()));
        }
        Ok(())
    }
}
