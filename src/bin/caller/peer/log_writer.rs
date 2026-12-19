//! Durable JSONL log writer for federated peer events.
//!
//! Each [`TaggedPeerEvent`] received on the channel is serialized
//! as one JSON line and appended to a file in the session log
//! directory. The receiver side of `PeerRegistry::new(log_sink)`
//! — every peer actor fans events into this writer before the
//! broadcast channel, so lagging UI consumers can't cause event
//! loss (the log is the authoritative record; the broadcast is
//! best-effort).
//!
//! ## Flush discipline
//!
//! `BufWriter::flush()` is called after every event so that
//! tailing the log (`tail -f ~/.intendant/logs/peers.jsonl`) shows
//! events as they happen, and so that a daemon crash loses at
//! most the in-memory mpsc buffer rather than whatever was
//! sitting in a filesystem write buffer. Federation traffic
//! volume is modest compared to, say, model-response deltas — a
//! few hundred events per minute at the high end — so the per-
//! event flush is fine. If this ever becomes a bottleneck, the
//! right fix is a periodic flush task rather than batching,
//! since batch boundaries would make "exactly which events were
//! durable at time T" fuzzy.
//!
//! ## Error handling
//!
//! File open failure and write errors are silently logged via
//! `eprintln!` to stderr and the task exits. Matches
//! the `session_log` module's posture: a logging failure must not cascade
//! into the rest of the daemon, and there's no good recovery
//! beyond surfacing the error so an operator can fix the disk.
//! The drop of `rx` unblocks any peer actor waiting on a
//! saturated `log_sink.send().await`, at which point those
//! actors observe `NotConnected`-style backpressure and continue
//! running (they don't hard-depend on the log for correctness).
//!
//! ## Stall forensics
//!
//! Each channel item carries its enqueue instant ([`EnqueuedPeerEvent`]);
//! the writer measures enqueue→consume and consume→durable per event and
//! emits one rate-limited `[peer-log-writer] SLOW …` stderr line when
//! either stage exceeds the shared writer-lane threshold
//! ([`crate::event::warn_writer_lane_slow`]). Silent on the happy path.

use crate::peer::event::TaggedPeerEvent;
use std::path::PathBuf;
use std::time::Instant;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// A [`TaggedPeerEvent`] paired with the instant it was handed to the
/// writer channel. Only the inner event is serialized to the log; the
/// instant exists so the writer can attribute a stall to the lane
/// (enqueue→consume) vs the write path (consume→durable).
#[derive(Debug)]
pub struct EnqueuedPeerEvent {
    pub event: TaggedPeerEvent,
    pub enqueued_at: Instant,
}

impl From<TaggedPeerEvent> for EnqueuedPeerEvent {
    /// Stamp the enqueue instant at conversion — producers convert at the
    /// `send` call site, so a bounded-channel backpressure wait counts
    /// toward enqueue→consume (to the producer, that wait IS enqueue
    /// latency).
    fn from(event: TaggedPeerEvent) -> Self {
        Self {
            event,
            enqueued_at: Instant::now(),
        }
    }
}

/// Bounded capacity for the writer's input channel. Same sizing
/// philosophy as `peer::handle::EVENTS_CAPACITY`: generous enough
/// to absorb streaming bursts, bounded so a stuck writer applies
/// backpressure to producers instead of growing memory without
/// limit.
pub const LOG_CHANNEL_CAPACITY: usize = 2048;

/// Rotate the log once it grows past this size; the previous file is
/// kept as `<name>.1` (one generation), so the durable record is
/// bounded at roughly twice this figure instead of growing for the
/// daemon's lifetime. A long-lived daemon federated with busy peers
/// otherwise accretes an unbounded `peers.jsonl` (this box has had a
/// disk-pressure incident).
pub const LOG_ROTATE_BYTES: u64 = 64 * 1024 * 1024;

/// Spawn the peer log writer task and return the input channel
/// plus a join handle.
///
/// The caller typically:
/// 1. Calls `spawn_peer_log_writer(log_path)` during daemon
///    startup
/// 2. Threads the returned `Sender` into `PeerRegistry::new(...)`
/// 3. Holds the returned `JoinHandle` alongside other background
///    task handles for clean shutdown
///
/// Dropping the `Sender` (and all its clones held inside peer
/// actors) causes the writer task to drain the channel and exit.
pub fn spawn_peer_log_writer(
    log_path: PathBuf,
) -> (mpsc::Sender<EnqueuedPeerEvent>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<EnqueuedPeerEvent>(LOG_CHANNEL_CAPACITY);
    let handle = tokio::spawn(run_writer(log_path, rx, LOG_ROTATE_BYTES));
    (tx, handle)
}

/// Open the log for append and report its current size (the rotation
/// accumulator's starting point across daemon restarts).
async fn open_log(log_path: &PathBuf) -> Option<(BufWriter<tokio::fs::File>, u64)> {
    let file = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .await
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!(
                "peer log writer: failed to open {}: {e}",
                log_path.display()
            );
            return None;
        }
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    Some((BufWriter::new(file), len))
}

async fn run_writer(
    log_path: PathBuf,
    mut rx: mpsc::Receiver<EnqueuedPeerEvent>,
    rotate_bytes: u64,
) {
    // Ensure the parent directory exists before the append open.
    // Failing to create it is the same failure class as failing to
    // open the file, so we report and exit.
    if let Some(parent) = log_path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            eprintln!(
                "peer log writer: failed to create log dir {}: {e}",
                parent.display()
            );
            return;
        }
    }

    let Some((mut writer, mut written)) = open_log(&log_path).await else {
        return;
    };
    let mut last_slow_warn: Option<Instant> = None;

    while let Some(EnqueuedPeerEvent { event, enqueued_at }) = rx.recv().await {
        let consumed_at = Instant::now();
        let line = match serde_json::to_string(&event) {
            Ok(s) => s,
            Err(e) => {
                // Unserializable event — shouldn't happen, but if
                // it does, drop the event and keep running rather
                // than tearing down the writer.
                eprintln!(
                    "peer log writer: failed to serialize event from {}: {e}",
                    event.peer
                );
                continue;
            }
        };
        if writer.write_all(line.as_bytes()).await.is_err() {
            eprintln!("peer log writer: write failed, shutting down");
            return;
        }
        if writer.write_all(b"\n").await.is_err() {
            eprintln!("peer log writer: newline write failed, shutting down");
            return;
        }
        if writer.flush().await.is_err() {
            eprintln!("peer log writer: flush failed, shutting down");
            return;
        }
        // Writer-lane latency forensics: measured right after the flush so
        // consume→durable covers exactly the append+flush path; rotation
        // cost below lands in the NEXT item's enqueue→consume, where it
        // belongs. Stderr only on pathology, rate-limited.
        crate::event::warn_writer_lane_slow(
            "peer-log-writer",
            || crate::event::debug_variant_name(&event.payload),
            consumed_at.saturating_duration_since(enqueued_at),
            consumed_at.elapsed(),
            &mut last_slow_warn,
        );
        written = written.saturating_add(line.len() as u64 + 1);

        // Size-based rotation: shift the full file to `<name>.1`
        // (replacing the previous generation) and start fresh. On any
        // rotation error, keep appending to the current file — losing
        // rotation is recoverable, losing events is not.
        if written >= rotate_bytes {
            drop(writer);
            let rotated = rotated_path(&log_path);
            // Windows rename refuses to replace an existing file;
            // removing first keeps the behavior uniform.
            let _ = tokio::fs::remove_file(&rotated).await;
            if let Err(e) = tokio::fs::rename(&log_path, &rotated).await {
                eprintln!(
                    "peer log writer: rotate {} -> {} failed: {e}",
                    log_path.display(),
                    rotated.display()
                );
            }
            match open_log(&log_path).await {
                Some((reopened, len)) => {
                    writer = reopened;
                    written = len;
                }
                None => return,
            }
        }
    }

    // Channel closed: all peer actors + the registry have dropped
    // their senders. Final flush on shutdown.
    let _ = writer.flush().await;
}

/// `peers.jsonl` -> `peers.jsonl.1`.
fn rotated_path(log_path: &std::path::Path) -> PathBuf {
    let mut name = log_path.file_name().unwrap_or_default().to_os_string();
    name.push(".1");
    log_path.with_file_name(name)
}
