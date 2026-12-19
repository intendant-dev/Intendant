//! Liveness GC (Track C, C1): the daemon's periodic sweep over
//! coordination spaces.
//!
//! Scope is exactly the ruled §9 rule-8 amendment: TIME-based removal
//! exists ONLY for the liveness kinds — declarations a day past their
//! last heartbeat, messages past their TTL, and orphaned atomic-write
//! temp files. Workflow checkpoints keep their acknowledgement-driven
//! lifecycle: this sweep never opens, ages, or deletes a checkpoint
//! document, by construction (only dot-prefixed temp orphans are
//! eligible inside `checkpoints/`). Malformed liveness entries are
//! KEPT and reported — GC deletes only what it can positively
//! attribute to an expired lifetime, never what it cannot parse.
use std::path::Path;

use super::{declarations, messages, scan, MAX_SCAN_ENTRIES};

/// Atomic-write temp files older than this are orphans (a crashed
/// writer never renamed them).
pub(crate) const TMP_ORPHAN_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Default, serde::Serialize)]
pub(crate) struct GcReport {
    pub spaces: usize,
    pub declarations_removed: usize,
    pub messages_removed: usize,
    pub tmp_removed: usize,
    /// `space/kind/name` entries GC refused to touch — surfaced, kept.
    pub malformed_kept: Vec<String>,
    pub errors: Vec<String>,
}

impl GcReport {
    pub(crate) fn removed_anything(&self) -> bool {
        self.declarations_removed + self.messages_removed + self.tmp_removed > 0
    }
}

/// Sweep every space under a coordination root. Per-space trouble is
/// recorded and the sweep continues; a missing root is a no-op.
pub(crate) fn sweep_all(coordination_root: &Path, now_ms: u64) -> GcReport {
    let mut report = GcReport::default();
    let entries = match std::fs::read_dir(coordination_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return report,
        Err(e) => {
            report
                .errors
                .push(format!("{}: {e}", coordination_root.display()));
            return report;
        }
    };
    // The coordination root is a fleet of independently bounded spaces,
    // not one protocol directory. Stream every child so an old fleet with
    // more than MAX_SCAN_ENTRIES projects cannot permanently strand the
    // tail beyond the per-kind defensive scan bound.
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let is_dir = std::fs::symlink_metadata(entry.path())
            .map(|m| m.is_dir())
            .unwrap_or(false);
        if !is_dir {
            continue;
        }
        report.spaces += 1;
        sweep_space(&entry.path(), &name, now_ms, &mut report);
    }
    report
}

/// Sweep one space dir (shared with the resolved-single-space path).
pub(crate) fn sweep_space(space_dir: &Path, space: &str, now_ms: u64, report: &mut GcReport) {
    // Declarations: a day past the last heartbeat.
    let sessions_dir = space_dir.join("sessions");
    match declarations::scan_dir(&sessions_dir, now_ms) {
        Ok(scan) => {
            for d in scan.entries {
                if now_ms.saturating_sub(d.effective_mtime_ms) > declarations::DECLARATION_GC_MS {
                    remove_counted(
                        &sessions_dir.join(format!("{}.md", d.id)),
                        &mut report.declarations_removed,
                        &mut report.errors,
                    );
                }
            }
            for r in scan.rejected {
                report
                    .malformed_kept
                    .push(format!("{space}/sessions/{} ({})", r.name, r.reason));
            }
        }
        Err(e) => report.errors.push(format!("{space}/sessions: {e}")),
    }

    // Messages: past their TTL; empty writer dirs pruned after.
    let messages_dir = space_dir.join("messages");
    match messages::scan_meta_dir(&messages_dir, now_ms) {
        Ok(scan) => {
            for m in scan.entries {
                if m.expired {
                    remove_counted(
                        &messages_dir.join(&m.writer).join(format!("{}.md", m.id)),
                        &mut report.messages_removed,
                        &mut report.errors,
                    );
                }
            }
            for r in scan.rejected {
                report
                    .malformed_kept
                    .push(format!("{space}/messages/{} ({})", r.name, r.reason));
            }
        }
        Err(e) => report.errors.push(format!("{space}/messages: {e}")),
    }

    // Orphaned atomic-write temps — the ONLY thing GC may touch inside
    // checkpoints/ (checkpoint documents stay ack-driven, §9 rule 8).
    // Writer dirs sweep temps first, then prune if emptied
    // (best-effort; a concurrent writer just wins).
    if let Ok((writers, _)) = messages::writer_dirs(&messages_dir) {
        for w in writers {
            sweep_tmp_orphans(&w.path, now_ms, report);
            let _ = std::fs::remove_dir(&w.path);
        }
    }
    for dir in [sessions_dir, space_dir.join("checkpoints")] {
        sweep_tmp_orphans(&dir, now_ms, report);
    }
}

fn sweep_tmp_orphans(dir: &Path, now_ms: u64, report: &mut GcReport) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return, // absent kind dir — nothing to sweep
    };
    for entry in entries.take(MAX_SCAN_ENTRIES) {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if now_ms.saturating_sub(scan::effective_mtime_ms(&meta, now_ms)) > TMP_ORPHAN_MS {
            remove_counted(&entry.path(), &mut report.tmp_removed, &mut report.errors);
        }
    }
}

fn remove_counted(path: &Path, counter: &mut usize, errors: &mut Vec<String>) {
    match std::fs::remove_file(path) {
        Ok(()) => *counter += 1,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => errors.push(format!("{}: {e}", path.display())),
    }
}

/// Daemon-startup sweep (the `global_store::prune_at_daemon_startup`
/// pattern): resolve the real state root at the edge, sweep every
/// space, log one line when anything happened.
pub(crate) fn sweep_at_daemon_startup() {
    let root = super::paths::coordination_root(&crate::platform::intendant_home());
    let report = sweep_all(&root, super::now_ms());
    if report.removed_anything() || !report.errors.is_empty() || !report.malformed_kept.is_empty() {
        eprintln!(
            "[coordination] gc: {} declarations, {} messages, {} temp orphans removed across {} spaces{}{}",
            report.declarations_removed,
            report.messages_removed,
            report.tmp_removed,
            report.spaces,
            if report.malformed_kept.is_empty() {
                String::new()
            } else {
                format!("; kept malformed: {}", report.malformed_kept.join(", "))
            },
            if report.errors.is_empty() {
                String::new()
            } else {
                format!("; errors: {}", report.errors.join("; "))
            },
        );
    }
}
