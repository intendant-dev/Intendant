//! Thin flock(2) wrappers. The crate's `unsafe` lives here, in
//! `permits::current_username`, and in `main.rs`'s signal
//! forwarding/re-raise — minimal, `// SAFETY:`-commented islands (repo
//! convention).
//!
//! flock, not fcntl locks, on purpose: flock locks belong to the open
//! file description and evaporate when the holder dies — the entire
//! crash-release story. The permit-holding fd is never passed to a
//! child: it keeps std's O_CLOEXEC, and the governor holds it as the
//! spawned chain's PARENT (an inherited fd in a long-lived child — the
//! sccache server the client daemonizes on demand — kept permits locked
//! for hours in production, 2026-07-12). Mode is irrelevant to flock, so
//! read-only opens of the root-owned 0644 permit files lock fine for
//! every account.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;

fn flock_op(file: &File, op: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: `file` owns an fd that stays open for the duration of the
        // call; flock(2) takes only that fd plus an operation flag and
        // touches no caller memory.
        let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINTR) {
            return Err(err);
        }
    }
}

/// LOCK_EX|LOCK_NB: true iff the exclusive lock was taken.
pub(crate) fn try_lock_exclusive(file: &File) -> bool {
    flock_op(file, libc::LOCK_EX | libc::LOCK_NB).is_ok()
}

/// Blocking LOCK_SH, used only to register demand. Bounded in practice: the
/// only LOCK_EX takers on demand files are gate probes, which release
/// immediately (permits — where a holder keeps LOCK_EX for a whole compile
/// — are never locked blocking; the poll loop owns that waiting).
pub(crate) fn lock_shared_blocking(file: &File) -> bool {
    flock_op(file, libc::LOCK_SH).is_ok()
}

pub(crate) fn unlock(file: &File) {
    let _ = flock_op(file, libc::LOCK_UN);
}
