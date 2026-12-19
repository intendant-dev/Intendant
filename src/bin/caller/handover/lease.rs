//! The active-scheduler lease (Track HS, intake §3.1): ONE co-homed daemon
//! holds `<state root>/scheduler-lease/holder.lock` at a time, and that
//! holder is the daemon that runs standing automations (the scheduler
//! firing pass, reminder delivery, the PR scanner — gated in HS2).
//!
//! Two files, two jobs, deliberately separate:
//!
//! - `holder.lock` — an **empty** advisory-exclusive-locked file, held for
//!   the holder's process lifetime. The flock IS the authority: crash
//!   release follows OS descriptor lifetime, including inherited copies.
//!   Graceful drop explicitly unlocks; abrupt exit can remain held until
//!   an inherited descriptor closes. No heartbeat or clock grants authority. Same primitive the codebase already trusts in
//!   `memory/store.rs` (`plane.lock`) and `file_watcher.rs` (`store.lock`).
//!   It stays empty because Windows' LockFileEx blocks *reads* of a locked
//!   file — data never rides the locked file itself.
//! - `lease.json` — an atomically replaced sidecar describing the holder:
//!   **observability only, never authority**. Dashboards, `ctl status`,
//!   and a would-be successor read it; only a flock holder writes it
//!   (writes are serialized by the flock itself).
//!
//! Generation is a monotonic audit counter: acquisition writes
//! `max(previous sidecar generation, journal generation floor) + 1`. The
//! journal floor (Q1 ruling hardening) means a deleted or corrupt sidecar
//! cannot regress the counter below what journal rows already record.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Subdirectory of the state root holding the lease files.
pub(crate) const LEASE_DIR: &str = "scheduler-lease";
const HOLDER_LOCK_FILE: &str = "holder.lock";
const LEASE_SIDECAR_FILE: &str = "lease.json";

/// Build provenance of a lease/presence writer, embedded in the sidecars
/// so "which binary is holding/draining" is answerable from disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BuildVersion {
    pub(crate) pkg: String,
    pub(crate) git_sha: String,
    pub(crate) built_at: String,
}

impl BuildVersion {
    /// The running binary's own provenance (compile-time stamps).
    pub(crate) fn current() -> Self {
        BuildVersion {
            pkg: crate::build_info::pkg_version().to_string(),
            git_sha: crate::build_info::git_sha().to_string(),
            built_at: crate::build_info::build_timestamp().to_string(),
        }
    }
}

/// `lease.json` — the holder's self-description. Additive evolution only;
/// every reader treats a missing/corrupt sidecar as "no observability
/// data", never as authority about the flock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LeaseSidecar {
    pub(crate) v: u32,
    /// Monotonic acquisition counter (see the module docs for the floor
    /// rule). Survives crashes because the file does.
    pub(crate) generation: u64,
    pub(crate) boot_id: String,
    pub(crate) pid: u32,
    /// The holder's web-gateway port — how a secondary/successor names
    /// the holder to the owner ("held by :8765").
    pub(crate) port: u16,
    pub(crate) version: BuildVersion,
    /// `"active"` | `"draining"` (drain lands in HS3; readers must
    /// tolerate future states).
    pub(crate) state: String,
    pub(crate) acquired_at_ms: u64,
}

/// The held lease: dropping releases the flock (process exit included).
pub(crate) struct SchedulerLease {
    /// Held for the holder's lifetime — the authority.
    _lock: File,
    sidecar: LeaseSidecar,
}

/// Outcome of a boot-time (or poll) acquisition attempt.
pub(crate) enum LeaseAttempt {
    /// We hold the flock; the sidecar was rewritten to name us.
    Held(SchedulerLease),
    /// Another live process holds the flock. The sidecar, if readable,
    /// says who.
    HeldElsewhere(Option<LeaseSidecar>),
}

// Release at the owner lifetime boundary, not the last duplicate close.
impl Drop for SchedulerLease {
    fn drop(&mut self) {
        // A fork child must not unlock its parent. PID is minted here,
        // not loaded from disk.
        if self.sidecar.pid != std::process::id() {
            return;
        }
        if let Err(error) = self._lock.unlock() {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "[handover] lease unlock failed: {error}");
        }
        // File close is the fallback; logging must not panic in Drop.
    }
}

impl SchedulerLease {
    /// Try to acquire the lease under `state_root`. Never blocks; never
    /// panics. `journal_generation_floor` is the max generation already
    /// stamped on occurrence-journal rows (0 when none) — the Q1 reseed
    /// floor.
    ///
    /// Errors are real I/O or lock-infrastructure failures (an unwritable
    /// state root, a filesystem without lock support) — the caller
    /// degrades to running without the lease and says so; `WouldBlock` is
    /// not an error, it is [`LeaseAttempt::HeldElsewhere`].
    pub(crate) fn try_acquire(
        state_root: &Path,
        boot_id: &str,
        port: u16,
        journal_generation_floor: u64,
    ) -> std::io::Result<LeaseAttempt> {
        let dir = state_root.join(LEASE_DIR);
        std::fs::create_dir_all(&dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(HOLDER_LOCK_FILE))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Ok(LeaseAttempt::HeldElsewhere(read_lease_sidecar(state_root)));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        let previous = read_lease_sidecar(state_root)
            .map(|sidecar| sidecar.generation)
            .unwrap_or(0);
        let sidecar = LeaseSidecar {
            v: 1,
            generation: previous.max(journal_generation_floor) + 1,
            boot_id: boot_id.to_string(),
            pid: std::process::id(),
            port,
            version: BuildVersion::current(),
            state: "active".to_string(),
            acquired_at_ms: super::now_ms(),
        };
        // Guard the lock before the fallible sidecar write.
        let lease = SchedulerLease {
            _lock: lock,
            sidecar,
        };
        write_lease_sidecar(&dir, &lease.sidecar)?;
        Ok(LeaseAttempt::Held(lease))
    }

    pub(crate) fn generation(&self) -> u64 {
        self.sidecar.generation
    }

    pub(crate) fn sidecar(&self) -> &LeaseSidecar {
        &self.sidecar
    }

    /// Rewrite the sidecar as `draining` (§3.2 step 2) — the holder still
    /// holds the flock, which keeps serializing sidecar writes; the flock
    /// release itself is the caller's next step. Failure is non-fatal at
    /// the call site: the sidecar is observability, and the release
    /// proceeds regardless (a stale `active` label is display debt, not
    /// authority).
    pub(crate) fn mark_draining(&mut self, state_root: &Path) -> std::io::Result<()> {
        self.sidecar.state = "draining".to_string();
        write_lease_sidecar(&state_root.join(LEASE_DIR), &self.sidecar)
    }
}

fn sidecar_path(state_root: &Path) -> PathBuf {
    state_root.join(LEASE_DIR).join(LEASE_SIDECAR_FILE)
}

/// Read `lease.json` tolerantly: absent or unparseable yields `None`
/// (observability data, never authority — a corrupt sidecar must not
/// wedge acquisition; the generation floor covers the counter).
pub(crate) fn read_lease_sidecar(state_root: &Path) -> Option<LeaseSidecar> {
    let bytes = std::fs::read(sidecar_path(state_root)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_lease_sidecar(dir: &Path, sidecar: &LeaseSidecar) -> std::io::Result<()> {
    let body = serde_json::to_vec_pretty(sidecar)
        .map_err(|err| std::io::Error::other(format!("encode lease sidecar: {err}")))?;
    super::write_atomic(&dir.join(LEASE_SIDECAR_FILE), &body)
}
