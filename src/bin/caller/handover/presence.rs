//! Per-boot daemon presence (Track HS, intake §3.2): each gateway-shaped
//! boot registers itself under `<state root>/daemons/` as
//!
//! - `<boot_id>.lock` — an **empty** file whose advisory exclusive lock
//!   the daemon holds for its process lifetime. Liveness of any boot_id
//!   is "can I take its lock?" — the same clock-free primitive as the
//!   scheduler lease. Graceful drop explicitly unlocks; after abrupt exit,
//!   inherited descriptors may conservatively keep the probe live until
//!   they close. No heartbeats, no staleness heuristics.
//! - `<boot_id>.json` — an atomically rewritten description
//!   (pid/port/version/state), observability only. Boot-recovery scoping
//!   (HS2) keys on the *lock*, never the JSON.
//!
//! Registration order is load-bearing: the lock is acquired **before**
//! the JSON is written, so a probe that finds `<boot_id>.json` and a
//! takeable `<boot_id>.lock` has proof of death, not a boot-in-progress.
//! GC (at registration) additionally spares unpaired lock files unless
//! they are old — a just-created lock whose JSON hasn't landed yet is
//! never swept by a concurrently booting daemon.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::lease::BuildVersion;

/// Subdirectory of the state root holding per-boot presence files.
pub(crate) const DAEMONS_DIR: &str = "daemons";

/// Spare an unpaired `.lock` (no `.json` beside it) younger than this
/// during GC: it is a registration in progress, not a corpse. Generous —
/// the create→lock→write window is microseconds.
const UNPAIRED_LOCK_GRACE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// One session still holding a drain open — the wait set the drain
/// banner names. `limit_park` mirrors the session's durable marker
/// (`SessionMeta::limit_park`): a parked-until-T holdout is decisive
/// information (an in-memory park can hold the drain for hours), so the
/// reset instant rides to every surface that renders the drain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DrainHoldout {
    pub(crate) session_id: String,
    /// Backend short-str (`claude-code`, `codex`, `intendant`, …) —
    /// display currency.
    pub(crate) source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// The supervisor's normalized phase (`running`, `idle`,
    /// `waiting_rate_limit`, …). Readers must tolerate future phases.
    pub(crate) phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) limit_park: Option<crate::session_log::SessionLimitParkMeta>,
    /// The session's durable background-task-park marker, when set: a
    /// live one names the tasks an idle holdout is honestly waiting on;
    /// a died one never appears here (died-park idle sessions are
    /// releasable and leave the wait set). Additive: rows written before
    /// 2026-08 lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bg_park: Option<crate::session_log::SessionBgParkMeta>,
}

/// Presence-record cap on mirrored holdout rows: the record is a small
/// display file read by every co-homed boot's status pass, and
/// `session_count` carries the full truth — truncated renders say "and
/// N more" from the difference. Successors widen past the cap through
/// the sibling doorway ([`super::sibling_wait_set`]); the record itself
/// crosses the handover wire and never grows.
pub(crate) const PRESENCE_HOLDOUT_ROWS_CAP: usize = 16;

/// The ONE holdout ordering rule, shared by every producer of a holdout
/// row list (the supervisor's wait-set report, the sibling-doorway
/// widening): parked rows first with the earliest reset leading — capped
/// renders keep the decisive parked-until facts — then id order for
/// stable rendering.
pub(crate) fn sort_drain_holdout_rows(rows: &mut [DrainHoldout]) {
    let park_key = |row: &DrainHoldout| match &row.limit_park {
        Some(park) => (0u8, park.resets_at_epoch.unwrap_or(u64::MAX)),
        None => (1u8, 0),
    };
    rows.sort_by(|a, b| {
        park_key(a)
            .cmp(&park_key(b))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
}

/// `<boot_id>.json` — one daemon boot's self-description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PresenceRecord {
    pub(crate) v: u32,
    pub(crate) boot_id: String,
    pub(crate) pid: u32,
    pub(crate) port: u16,
    pub(crate) version: BuildVersion,
    /// `"running"` / `"draining"` / `"exited"`. Readers must tolerate
    /// future states.
    pub(crate) state: String,
    /// Supervised-session count while draining ("draining · N sessions");
    /// absent = not reported, never "zero".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_count: Option<u64>,
    /// While draining: the sessions still holding the drain open, capped
    /// at [`PRESENCE_HOLDOUT_ROWS_CAP`] rows (`session_count` stays the
    /// full count) — the successor-side banner's only channel to NAME
    /// the wait set. Absent = not reported. Additive: records written
    /// before 2026-08 lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) holdouts: Option<Vec<DrainHoldout>>,
    /// PTYs are separate resources, never supervised-session recovery rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal_count: Option<u64>,
    /// Hash of this boot's high-entropy admission token. The relay checks
    /// it before forwarding to a recorded port, preventing port-reuse drift.
    /// This is not a credential and cannot be presented for admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal_token_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal_holdouts: Option<Vec<crate::terminal::TerminalHoldout>>,
    /// The REGISTRATION instant — the era watershed
    /// (`grid_envelope::resolve_current_boot` reads it as boot-start to
    /// split current-boot sessions from outage residue, the #638 class).
    /// Lifecycle rewrites (drain states, session counts) must NEVER
    /// advance it — a drainer whose watershed kept moving to "now" would
    /// relabel its own live sessions `preboot` (the HS3 ruling's F1
    /// amendment). Freshness, if ever wanted, is a NEW field.
    pub(crate) updated_ms: u64,
}

/// A live registration: dropping releases the boot lock (the JSON stays
/// for the next GC sweep to reap, or for HS3's graceful-exit rewrite).
pub(crate) struct DaemonPresence {
    dir: PathBuf,
    record: PresenceRecord,
    /// Held for the process lifetime — the liveness substrate.
    _lock: std::fs::File,
}

// Release at the owner lifetime boundary, not the last duplicate close.
impl Drop for DaemonPresence {
    fn drop(&mut self) {
        // A fork child must not unlock its parent. PID is minted here,
        // not loaded from disk.
        if self.record.pid != std::process::id() {
            return;
        }
        if let Err(error) = self._lock.unlock() {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "[handover] presence unlock failed: {error}"
            );
        }
        // File close is the fallback; logging must not panic in Drop.
    }
}

impl DaemonPresence {
    /// Sweep provably dead boots, then register this one. Never panics;
    /// I/O errors surface to the caller, which degrades to running
    /// without presence (and says so).
    pub(crate) fn register(
        state_root: &Path,
        boot_id: &str,
        port: u16,
    ) -> std::io::Result<DaemonPresence> {
        let dir = state_root.join(DAEMONS_DIR);
        std::fs::create_dir_all(&dir)?;
        sweep_dead_boots(&dir);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(format!("{boot_id}.lock")))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                // Boot ids are fresh ULIDs; a held lock under our id means
                // id reuse, which is a bug worth refusing loudly.
                return Err(std::io::Error::other(format!(
                    "presence lock for boot {boot_id} is already held"
                )));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        let record = PresenceRecord {
            v: 1,
            boot_id: boot_id.to_string(),
            pid: std::process::id(),
            port,
            version: BuildVersion::current(),
            state: "running".to_string(),
            session_count: None,
            holdouts: None,
            terminal_count: None,
            terminal_token_sha256: Some(
                ring::digest::digest(
                    &ring::digest::SHA256,
                    crate::loopback_token::loopback_admission_token().as_bytes(),
                )
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            ),
            terminal_holdouts: None,
            updated_ms: super::now_ms(),
        };
        let presence = DaemonPresence {
            dir,
            record,
            _lock: lock,
        };
        presence.write_record()?;
        Ok(presence)
    }

    /// This boot's own record.
    #[cfg(test)]
    pub(crate) fn record(&self) -> &PresenceRecord {
        &self.record
    }

    /// Rewrite this boot's record with a new lifecycle state
    /// (`draining`/`exited`). Failure is display debt, never fatal — the
    /// per-boot lock stays the liveness truth. `updated_ms` is the era
    /// watershed and deliberately NOT advanced (see the field doc; the
    /// HS3 ruling's F1 amendment).
    pub(crate) fn update_state(&mut self, state: &str) -> std::io::Result<()> {
        if self.record.state == state {
            return Ok(());
        }
        self.record.state = state.to_string();
        self.write_record()
    }

    /// Rewrite this boot's record with the drain wait set: the live
    /// supervised-session count (the drain views' "draining · N
    /// sessions" source) plus the holdout rows themselves, capped at
    /// [`PRESENCE_HOLDOUT_ROWS_CAP`]. Write-on-change only — the drain
    /// exit check runs per supervisor event, and an unchanged set must
    /// not churn the file. Never advances the era watershed (F1).
    pub(crate) fn update_drain_wait_set(
        &mut self,
        count: u64,
        holdouts: &[DrainHoldout],
    ) -> std::io::Result<()> {
        let capped = &holdouts[..holdouts.len().min(PRESENCE_HOLDOUT_ROWS_CAP)];
        if self.record.session_count == Some(count)
            && self.record.holdouts.as_deref() == Some(capped)
        {
            return Ok(());
        }
        self.record.session_count = Some(count);
        self.record.holdouts = Some(capped.to_vec());
        self.write_record()
    }

    pub(crate) fn update_terminal_wait_set(
        &mut self,
        rows: &[crate::terminal::TerminalHoldout],
    ) -> std::io::Result<()> {
        let count = rows.len() as u64;
        let capped = &rows[..rows.len().min(PRESENCE_HOLDOUT_ROWS_CAP)];
        if self.record.terminal_count == Some(count)
            && self.record.terminal_holdouts.as_deref() == Some(capped)
        {
            return Ok(());
        }
        self.record.terminal_count = Some(count);
        self.record.terminal_holdouts = Some(capped.to_vec());
        self.write_record()
    }

    fn write_record(&self) -> std::io::Result<()> {
        let body = serde_json::to_vec_pretty(&self.record)
            .map_err(|err| std::io::Error::other(format!("encode presence: {err}")))?;
        super::write_atomic(
            &self.dir.join(format!("{}.json", self.record.boot_id)),
            &body,
        )
    }
}

/// Is the daemon that minted `boot_id` still alive? True on `WouldBlock`
/// (its process holds the lock), false when the lock is takeable or the
/// lock file is gone (the process died or never registered). Probe
/// errors report **live** — the fail-safe direction for every consumer
/// (recovery must not clobber, GC must not sweep, on uncertainty).
pub(crate) fn boot_id_is_live(state_root: &Path, boot_id: &str) -> bool {
    let path = state_root.join(DAEMONS_DIR).join(format!("{boot_id}.lock"));
    probe_lock_is_held(&path).unwrap_or(true)
}

/// `Ok(true)` = held (live), `Ok(false)` = takeable or absent (dead),
/// `Err` = cannot tell.
fn probe_lock_is_held(path: &Path) -> std::io::Result<bool> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    match file.try_lock() {
        Ok(()) => {
            // Release promptly rather than waiting for close (Windows may
            // release handle-held locks asynchronously on close).
            let _ = file.unlock();
            Ok(false)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

/// Reap presence pairs whose boot is provably dead (takeable lock), plus
/// orphan JSONs with no lock file at all. NotFound-tolerant like the
/// coordination-bus GC — concurrent sweeps at two daemons' boots are
/// safe. Unpaired lock files get [`UNPAIRED_LOCK_GRACE`] before they are
/// treated as debris.
fn sweep_dead_boots(dir: &Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("lock") => {
                let json = path.with_extension("json");
                if !json.exists() {
                    // Registration in progress, or debris: age decides.
                    let old = entry
                        .metadata()
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age > UNPAIRED_LOCK_GRACE);
                    if !old {
                        continue;
                    }
                }
                if matches!(probe_lock_is_held(&path), Ok(false)) {
                    let _ = std::fs::remove_file(&json);
                    let _ = std::fs::remove_file(&path);
                }
            }
            Some("json") if !path.with_extension("lock").exists() => {
                let _ = std::fs::remove_file(&path);
            }
            _ => {}
        }
    }
}

/// Every readable presence record, for status surfaces (the successor
/// chip and the drain views read these in HS3/HS5). Unreadable files are
/// skipped — display currency, never authority.
pub(crate) fn read_presence_records(state_root: &Path) -> Vec<PresenceRecord> {
    let dir = state_root.join(DAEMONS_DIR);
    let mut records = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return records;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if let Ok(record) = serde_json::from_slice::<PresenceRecord>(&bytes) {
            records.push(record);
        }
    }
    records.sort_by(|a, b| a.boot_id.cmp(&b.boot_id));
    records
}
