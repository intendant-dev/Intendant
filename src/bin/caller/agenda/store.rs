//! The agenda op-log store: an append-only JSONL file plus the folded
//! in-memory state. The daemon's control plane owns exactly one
//! [`AgendaStore`] and is its single writer; everything here takes explicit
//! paths (tests thread tempdirs — never the live state root).

use super::types::{
    apply_op, counts, AgendaActor, AgendaCommand, AgendaCounts, AgendaItem, AgendaOp,
    AgendaOpRecord, AgendaPatch, AgendaRefType, AgendaStatus, BindingRef, AGENDA_LOG_VERSION,
    BINDING_REF_FILE_SCHEME, MAX_ANNOTATIONS_PER_ITEM, MAX_ATTESTATION_NOTE_BYTES,
    MAX_ATTESTATION_REFS, MAX_BINDING_REFS_PER_MANIFEST, MAX_BODY_BYTES, MAX_CHILDREN_PER_HUB,
    MAX_CRITERION_CHARS, MAX_PART_OF_DEPTH, MAX_REFS_PER_ITEM, MAX_REF_FILE_HASH_BYTES,
    MAX_REF_FILE_LOCATOR_CHARS, MAX_REF_ID_LOCATOR_CHARS, MAX_REF_LABEL_CHARS,
    MAX_REF_URL_LOCATOR_CHARS, MAX_RELATES_TO_PER_ITEM, MAX_RELIES_ON_PER_ITEM, MAX_SOURCE_CHARS,
    MAX_TAGS, MAX_TAG_CHARS, MAX_TITLE_CHARS, MAX_UNCLEARED_BLOCKERS_PER_ITEM,
    RELATES_TO_LINK_KINDS, TRIGGER_MATCH_TAGS_MAX,
};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Command intake errors. The gateway maps `NotFound` to 404, the two
/// rejection variants to 400, authorization variants to 403; `Io` is a
/// daemon-side 500.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgendaError {
    #[error("agenda item not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Transition(String),
    /// The rider's named denial: manifest approval/revocation is an
    /// owner-surface act (mirrors Memory P1.2's `authorize_write`).
    #[error(
        "{verb} is an owner-surface act: {actor} actors may propose scheduled sessions \
         but never approve them — ask the owner to review on the dashboard"
    )]
    NotPermitted { verb: &'static str, actor: String },
    /// Structural pickup is meaningful only when the gate can attribute
    /// it to a supervised agent session whose liveness can be joined.
    #[error(
        "{verb} requires an attributed live agent session; {actor} actors cannot claim live pickup"
    )]
    SessionRequired { verb: &'static str, actor: String },
    #[error("agenda log I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// The op names this build folds. Lines whose `op.type` is not listed are
/// preserved on disk but skipped at load (forward compatibility: a newer
/// build's vocabulary — effects, journal curation — must not brick an older
/// daemon's ledger).
const KNOWN_OPS: [&str; 28] = [
    "add",
    "patch",
    "complete",
    "reopen",
    "retire",
    "answer",
    "acknowledge_answer",
    "dismiss",
    "annotate",
    "pick_up",
    "set_blocker",
    "clear_blocker",
    "add_relies_on",
    "remove_relies_on",
    "add_ref",
    "remove_ref",
    "add_part_of",
    "remove_part_of",
    "add_relates_to",
    "remove_relates_to",
    "propose_effect",
    "approve_effect",
    "revoke_effect",
    "withdraw_effect",
    "request_occurrence",
    "record_occurrence",
    "record_ask_delivery",
    "attest",
];

const LOG_FILE: &str = "agenda.jsonl";

/// Default page size for [`AgendaStore::read_ops`] when the caller names
/// none; the clamp ceiling is [`AGENDA_OPS_MAX_LIMIT`].
pub(crate) const AGENDA_OPS_DEFAULT_LIMIT: usize = 500;
/// Hard page-size ceiling for [`AgendaStore::read_ops`].
pub(crate) const AGENDA_OPS_MAX_LIMIT: usize = 2000;

/// One page of the raw op log, as `GET /api/agenda/ops` serves it.
/// Serializes to exactly the response body:
/// `{"ops":[…],"next_since":…,"log_len":…,"filtered":…}`.
#[derive(Debug, serde::Serialize)]
pub(crate) struct AgendaOpsPage {
    /// Served entries, in log order. Each is
    /// `{"seq":N,"known":bool,"op":<the line's JSON, verbatim>}`, or
    /// `{"seq":N,"known":false,"unparseable":true,"raw":"<line>"}` for a
    /// line that is not JSON at all.
    pub(crate) ops: Vec<serde_json::Value>,
    /// Resume cursor: the first seq this scan did not consume — last
    /// returned seq + 1 when the page filled, otherwise `log_len`.
    pub(crate) next_since: u64,
    /// Total lines in the log right now. A value below a client's cursor
    /// means the append-only contract was broken externally (the same
    /// shrink [`AgendaStore::refresh_if_stale`] refolds through).
    pub(crate) log_len: u64,
    /// True when an `item` filter was applied to this page.
    pub(crate) filtered: bool,
}

/// Start-now's default goal statement: the item quoted as data with its id
/// so the spawned session's own (attributed) `ctl` can act on it. The
/// confirm sheet's editable text replaces exactly this part; the mode coda
/// below is appended either way.
pub(crate) fn start_now_goal_statement(item: &AgendaItem) -> String {
    let mut statement = format!("Agenda follow-through for item {}: {}", item.id, item.title);
    if !item.body.trim().is_empty() {
        statement.push_str("\n\nItem body (quoted):\n");
        statement.push_str(&item.body);
    }
    statement
}

/// Goal-run coda: the autonomous follow-through + write-back protocol.
pub(crate) const START_NOW_GOAL_RUN_CODA: &str =
    "\n\nWork the item, then state the outcome plainly — it is written back to \
     the agenda item, and `intendant ctl agenda` from this session records \
     attributed progress (annotate/complete) on it.";

/// Interactive coda: the session opens like a composer session — take
/// stock, then the owner directs the work.
pub(crate) const START_NOW_INTERACTIVE_CODA: &str =
    "\n\nThe owner opened this session interactively from the agenda: take stock \
     of the item, then follow their direction — they are in the loop, so ask \
     rather than assume.";

pub(crate) struct AgendaStore {
    /// The agenda dir this store lives in (op log, blob store).
    dir: PathBuf,
    log_path: PathBuf,
    log: std::fs::File,
    items: BTreeMap<String, AgendaItem>,
    /// The largest item id this store has ever seen — folded from disk or
    /// minted here. Fresh mints are floored against it (same-millisecond
    /// mints increment it), so id order equals creation order across
    /// restarts and refolds, not just within one process's generator.
    /// (A fresh `ulid::Generator` per open is only monotonic within
    /// itself — CI's warm Linux runner reopened the store fast enough to
    /// mint a smaller id in the same millisecond.)
    last_id: Option<ulid::Ulid>,
    /// Records folded from disk plus records appended this process.
    ops: u64,
    /// Load-time lines preserved but not folded (torn tail, unknown op
    /// vocabulary, newer line version). Surfaced so frontends can show that
    /// history holds more than this build renders.
    skipped_lines: u64,
    /// Log bytes reflected in `items` (including any terminator this
    /// process wrote). Concurrent daemons on one home share the log file —
    /// a length mismatch on disk means another instance appended, and
    /// [`Self::refresh_if_stale`] refolds. Appends are `O_APPEND`, so
    /// interleaved single-line writes stay whole.
    folded_len: u64,
    /// Log line slots reflected in `items` — the fold's position in the
    /// exact 0-based seq space [`Self::read_ops`] serves (`log_len`
    /// there). Also the seq the next append will occupy. Serving reads
    /// carry it so clients can hold a resumable cursor (Track AS).
    log_lines: u64,
    /// Per item, the seq of the last op that folded into it. Derived,
    /// never serialized into the DTO; the delta-pull lane (`since_seq`)
    /// and the per-op broadcast seq read it.
    item_seqs: BTreeMap<String, u64>,
    /// The boot-fold gauge, recorded once by [`Self::open`] (Q9).
    boot_fold: AgendaFoldVital,
    /// Item ids changed by FOREIGN appends absorbed during stale
    /// refreshes, awaiting the serving seam's damped broadcast
    /// ([`Self::drain_foreign_changes`], Track AS S8/Q6). Deduped;
    /// bounded by the item count.
    foreign_changes: Vec<String>,
    /// Daemon spawn facts the fireability legs of the ProposeEffect /
    /// ApproveEffect intake resolve against (the ONE validator lives in
    /// `command_to_op`, so the stamp lane inherits it per node). The
    /// handle's `with_spawn_context` pushes the wiring-edge context down;
    /// [`AgendaStore::open`] defaults to the hermetic nothing-resolves
    /// shape (home = the agenda dir, no default project, no default
    /// agent) so tests never touch the real home.
    spawn_ctx: super::spawn_project::SessionSpawnContext,
}

/// Facts of one scheduled-session occurrence outcome, written back by the
/// scheduler. Bundled because they always travel together through the
/// handle into the store's daemon-only `record_occurrence`.
pub(crate) struct OccurrenceWriteBack<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) effect_id: &'a str,
    pub(crate) occurrence_id: &'a str,
    /// `started` | `completed` | `failed` | `missed` | `unknown`.
    pub(crate) state: &'a str,
    pub(crate) session_id: Option<String>,
    pub(crate) note: Option<String>,
}

/// Everything one pass over the log derives. `lines` counts every line
/// slot (empty and unparseable included) — the same 0-based seq space
/// [`AgendaStore::read_ops`] serves, so `lines` is also the next seq an
/// append will occupy. `item_seqs` records, per item, the seq of the
/// last op that folded into it (ops the tolerant fold rejected advance
/// no item's seq — they changed nothing).
struct FoldOutcome {
    items: BTreeMap<String, AgendaItem>,
    ops: u64,
    skipped_lines: u64,
    lines: u64,
    item_seqs: BTreeMap<String, u64>,
}

/// Fold raw log bytes into derived state.
fn fold_bytes(bytes: &[u8]) -> FoldOutcome {
    let text = String::from_utf8_lossy(bytes);
    let mut items = BTreeMap::new();
    let mut ops = 0u64;
    let mut skipped_lines = 0u64;
    let mut lines = 0u64;
    let mut item_seqs = BTreeMap::new();
    for line in text.lines() {
        let seq = lines;
        lines += 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match parse_record(line) {
            Ok(record) => {
                match apply_op(&mut items, &record) {
                    Some(reason) => eprintln!("[agenda] fold: {reason}"),
                    None => {
                        item_seqs.insert(record.op.item_id().to_string(), seq);
                    }
                }
                ops += 1;
            }
            Err(reason) => {
                skipped_lines += 1;
                eprintln!("[agenda] skipping log line ({reason}): {line}");
            }
        }
    }
    FoldOutcome {
        items,
        ops,
        skipped_lines,
        lines,
        item_seqs,
    }
}

/// The boot-fold gauge (design gate Q9): how long the startup fold took
/// and how big the log it folded was. One observation, recorded at
/// [`AgendaStore::open`] and logged once — the trend line that decides
/// when a fold-snapshot sidecar (S9, unscheduled) becomes worth building.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AgendaFoldVital {
    pub(crate) fold_micros: u64,
    pub(crate) log_bytes: u64,
    pub(crate) log_lines: u64,
    pub(crate) ops: u64,
}

impl AgendaStore {
    /// Open (creating if absent) the agenda under `dir`, replaying the op
    /// log into derived state. A file that does not end in a newline (torn
    /// final line from a crash mid-append) is terminated so subsequent
    /// appends start on a fresh line; the torn line itself is preserved and
    /// skipped. Ops are never destroyed or rewritten here.
    pub(crate) fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let log_path = dir.join(LOG_FILE);
        let bytes = match std::fs::read(&log_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        let fold_started = std::time::Instant::now();
        let fold = fold_bytes(&bytes);
        let boot_fold = AgendaFoldVital {
            fold_micros: fold_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            log_bytes: bytes.len() as u64,
            log_lines: fold.lines,
            ops: fold.ops,
        };
        let mut folded_len = bytes.len() as u64;

        let mut log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log_path)?;
        if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
            log.write_all(b"\n")?;
            folded_len += 1;
        }
        let last_id = max_item_id(&fold.items);
        let store = Self {
            dir: dir.to_path_buf(),
            log_path,
            log,
            items: fold.items,
            last_id,
            ops: fold.ops,
            skipped_lines: fold.skipped_lines,
            folded_len,
            log_lines: fold.lines,
            item_seqs: fold.item_seqs,
            boot_fold,
            foreign_changes: Vec::new(),
            spawn_ctx: super::spawn_project::SessionSpawnContext {
                home: dir.to_path_buf(),
                default_project_root: None,
                default_agent: None,
            },
        };
        store.sync_ask_state();
        Ok(store)
    }

    /// Install the daemon's real spawn context for the fireability legs
    /// of the propose/approve intake (pushed down by the handle's
    /// `with_spawn_context`; tests inject tempdir-scoped contexts).
    pub(crate) fn set_spawn_context(&mut self, ctx: super::spawn_project::SessionSpawnContext) {
        self.spawn_ctx = ctx;
    }

    /// The reminder policy's staleness bound, read live from this
    /// agenda's own policy file — the SAME bound the planner classifies
    /// missed sessions with, so the floor leg of fireability and the
    /// fire path can never disagree. A propose/approve is a rare verb;
    /// the read is one small JSON file (absent = defaults).
    fn staleness_ms(&self) -> u64 {
        super::reminders::ReminderPolicyStore::open(&self.dir)
            .policy()
            .staleness_ms()
    }

    /// Post-fold bookkeeping for persisted rich asks: floor the process
    /// approval-id allocator above every ask id ever folded (a restarted
    /// daemon's counter must never re-mint a persisted rail id), and
    /// reconcile the open-ask registry the supervisor consults.
    fn sync_ask_state(&self) {
        let max_ask_id = self
            .items
            .values()
            .filter_map(|item| item.ask.as_ref().map(|ask| ask.ask_id))
            .max();
        if let Some(max_ask_id) = max_ask_id {
            crate::event::ensure_approval_id_floor(max_ask_id);
        }
        super::ask::sync_open_asks(self.items.values());
    }

    /// Refold when the on-disk log has bytes this store has not seen.
    /// Multiple daemons on one home (the normal topology on a dev box)
    /// share `~/.intendant/agenda`; this keeps their views convergent
    /// without any cross-process coordination beyond `O_APPEND`. Call
    /// before reads and writes — a stat per call, and on growth an
    /// INCREMENTAL fold of only the appended suffix (Track AS S8: the
    /// log is append-only and `apply_op` is incremental by
    /// construction, so convergence is O(delta), not O(file)). A file
    /// SHORTER than folded means the append-only contract was broken
    /// externally — that forces the full refold, the honest recovery.
    ///
    /// Foreign-changed item ids accumulate in
    /// [`Self::drain_foreign_changes`]'s buffer so the serving seam can
    /// broadcast one damped `agenda_changed` batch per refresh (ruling
    /// Q6 — closing the multi-daemon quiet-refold hole at the source).
    pub(crate) fn refresh_if_stale(&mut self) -> std::io::Result<()> {
        let disk_len = match std::fs::metadata(&self.log_path) {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => return Err(err),
        };
        if disk_len == self.folded_len {
            return Ok(());
        }
        if disk_len > self.folded_len {
            // Growth: fold the appended suffix only.
            use std::io::{Read as _, Seek as _};
            let mut file = std::fs::File::open(&self.log_path)?;
            file.seek(std::io::SeekFrom::Start(self.folded_len))?;
            let mut suffix = Vec::with_capacity((disk_len - self.folded_len) as usize);
            file.read_to_end(&mut suffix)?;
            let text = String::from_utf8_lossy(&suffix);
            for line in text.lines() {
                let seq = self.log_lines;
                self.log_lines += 1;
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match parse_record(line) {
                    Ok(record) => {
                        match apply_op(&mut self.items, &record) {
                            Some(reason) => eprintln!("[agenda] fold: {reason}"),
                            None => {
                                let id = record.op.item_id().to_string();
                                self.item_seqs.insert(id.clone(), seq);
                                if !self.foreign_changes.contains(&id) {
                                    self.foreign_changes.push(id);
                                }
                            }
                        }
                        self.ops += 1;
                    }
                    Err(reason) => {
                        self.skipped_lines += 1;
                        eprintln!("[agenda] skipping log line ({reason}): {line}");
                    }
                }
            }
            self.folded_len += suffix.len() as u64;
            self.last_id = self.last_id.max(max_item_id(&self.items));
            // Another instance's torn tail: terminate it (as `open`
            // does) so our next append starts on a fresh line.
            if !suffix.is_empty() && suffix.last() != Some(&b'\n') {
                self.log.write_all(b"\n")?;
                self.folded_len += 1;
            }
            self.sync_ask_state();
            return Ok(());
        }
        // Shrink: the append-only contract was broken externally —
        // refold everything from what's there (tamper recovery). Items
        // whose fold product changed are queued for the damped
        // broadcast; items that vanished cannot be broadcast (there is
        // no item to carry) — the `since_seq` resync lane covers them.
        let bytes = std::fs::read(&self.log_path)?;
        let fold = fold_bytes(&bytes);
        for (id, item) in &fold.items {
            if self.items.get(id) != Some(item) && !self.foreign_changes.contains(id) {
                self.foreign_changes.push(id.clone());
            }
        }
        self.items = fold.items;
        self.ops = fold.ops;
        self.skipped_lines = fold.skipped_lines;
        self.folded_len = bytes.len() as u64;
        self.log_lines = fold.lines;
        self.item_seqs = fold.item_seqs;
        // Never lower the mint floor: our own last mint is on disk, so the
        // folded max normally covers it, but a shrunk/tampered file must
        // not let a future mint sort below an id we already handed out.
        self.last_id = self.last_id.max(max_item_id(&self.items));
        if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
            self.log.write_all(b"\n")?;
            self.folded_len += 1;
        }
        // Another instance may have parked or resolved asks.
        self.sync_ask_state();
        Ok(())
    }

    /// Drain the foreign-changed item ids the last stale refreshes
    /// accumulated (Track AS S8/Q6): the serving seam broadcasts them
    /// as one coalesced batch — every emitted item carrying the same
    /// post-refold seq — then the buffer is empty until another foreign
    /// append lands.
    pub(crate) fn drain_foreign_changes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.foreign_changes)
    }

    /// Validate a frontend intent against current state, append the durable
    /// op, fold it, and return the item as it now stands. This is the only
    /// external write path — strictness lives here, not in the tolerant
    /// fold. (`record_occurrence` is the one daemon-internal sibling.)
    pub(crate) fn apply_command(
        &mut self,
        mut cmd: AgendaCommand,
        actor: Option<AgendaActor>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        // Validate against the freshest state another instance may have left.
        self.refresh_if_stale()?;
        // Resolve unique id prefixes to exact ids BEFORE anything is
        // appended: the durable op must carry the exact id (folds replay
        // exact lookups), and surfaces without ctl's client-side
        // pre-resolution (the MCP facade) send prefixes the read path
        // already serves.
        self.resolve_command_ids(&mut cmd)?;
        let source = validate_source(cmd.take_source())?;
        // Rich-ask park: blob commits interleave with the id mint and need
        // rollback on any later failure, so it has its own arm.
        if let AgendaCommand::Ask {
            questions,
            body,
            tags,
            due_ms,
            source: _,
            refs,
        } = cmd
        {
            return self.apply_ask(questions, body, tags, due_ms, refs, actor, source, now_ms);
        }
        // Park (G1: optionally with attached refs): one `add` plus one
        // `add_ref` per spec appended under this same lock — its own arm
        // because one command can map to several ops, all-or-nothing.
        if let AgendaCommand::Add {
            kind,
            title,
            body,
            tags,
            due_ms,
            source: _,
            refs,
        } = cmd
        {
            return self.apply_add(kind, title, body, tags, due_ms, refs, actor, source, now_ms);
        }
        // Re-parent gesture (G2, steward override): the NEW placement is
        // validated in full BEFORE the current one is touched, then the
        // primitive remove+add pair appends under this same lock — a
        // refused target never destroys a live placement.
        if let AgendaCommand::Place {
            id,
            under,
            source: _,
        } = cmd
        {
            return self.apply_place(&id, &under, actor, source, now_ms);
        }
        // Owner "run the standing manifest now" (G3-pre): resolves the
        // item's single effect and validates against the approved digest.
        if let AgendaCommand::RequestOccurrence { id } = cmd {
            let (effect_id, digest) = {
                let item = self.require(&id)?;
                let Some(effect) = item.effects.first() else {
                    return Err(AgendaError::NotFound(format!(
                        "{id} has no scheduled session"
                    )));
                };
                (effect.effect_id.clone(), effect.digest.clone())
            };
            return self.request_occurrence_of(&id, &effect_id, &digest, actor, now_ms);
        }
        // Owner start-now (F3): two ops appended under this same lock —
        // its own arm because one command maps to a propose+approve pair.
        if let AgendaCommand::StartNow {
            id,
            goal,
            project_root,
            interactive,
            agent_config,
        } = cmd
        {
            // The raw Option travels: the standing route (G3-pre) must
            // distinguish "absent" from an explicit mode override before
            // the owner-ratified interactive default applies to the mint.
            return self.start_now(
                &id,
                goal.as_deref(),
                project_root,
                interactive,
                agent_config,
                actor,
                now_ms,
            );
        }
        // Stamp (Track AW): one command, one whole instance graph —
        // its own arm because it maps to many ordinary ops and returns
        // a graph-shaped outcome (the single-item return here is the
        // primary item; `apply_stamp_command` is the graph entry).
        if let AgendaCommand::Stamp { .. } = cmd {
            let stamp = StampFields::from_command(cmd)?;
            return self
                .apply_stamp(stamp, actor, source, now_ms)
                .map(|outcome| outcome.primary().clone());
        }
        let deletes_blobs = matches!(&cmd, AgendaCommand::Retire { .. });
        let op = self.command_to_op(cmd, now_ms)?;
        let item = self.append_op(op, actor, source, now_ms)?;
        // Retention is tied to the item lifecycle: preview blobs die with
        // RETIREMENT — not completion, because answered questions remain
        // visible in the archive with their previews.
        if deletes_blobs && item.ask.is_some() {
            if let Err(err) = super::blobs::delete_item_blobs(&self.dir, &item.id) {
                eprintln!("[agenda] deleting blobs of retired {}: {err}", item.id);
            }
        }
        Ok(item)
    }

    /// The owner "start session now" gesture (F3): mint a manifest from
    /// the item — goal = title + body quoted as data, with the item id so
    /// the spawned session's own (attributed) `ctl` can act on it — and
    /// append the propose + approve ops atomically under the caller's
    /// lock, the approve binding the digest of exactly the manifest minted
    /// here. `fire_at_ms = now` makes the ordinary scheduler pass (nudged
    /// right after this apply) journal the occurrence and dispatch through
    /// the standard StartTask lane — start-now IS scheduled firing with a
    /// zero-length wait, never a bypass. Revising semantics are the
    /// standing ones: an existing effect keeps its lineage, gets a fresh
    /// digest, and any prior approval is void.
    ///
    /// `goal_override` is the confirm sheet's reviewed/edited statement —
    /// it replaces the default item statement; the mode coda is appended
    /// either way so the sheet's fixed caption stays the single honest
    /// summary of what runs beyond the editable text. `project_root` is
    /// recorded verbatim on the manifest (the handle resolves and
    /// validates it before the store runs; `None` from a direct caller
    /// falls back to fire-time resolution in the scheduler).
    /// `agent_config` is the sheet's reviewed launch pins, recorded on the
    /// manifest verbatim (an all-inherit block normalizes to the legacy
    /// absent shape so the manifest bytes — and digest — stay identical to
    /// a config-less gesture); the launch path normalizes and
    /// backend-gates the values at spawn.
    ///
    /// The caller (`AgendaHandle::apply`) has already enforced the
    /// owner-surface gate — this command embeds an approval.
    #[allow(clippy::too_many_arguments)] // the confirm sheet's reviewed parameters travel together
    fn start_now(
        &mut self,
        id: &str,
        goal_override: Option<&str>,
        project_root: Option<String>,
        interactive: Option<bool>,
        agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
        actor: Option<AgendaActor>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        let item = self.require(id)?;
        if item.status != AgendaStatus::Open {
            return Err(AgendaError::Transition(format!(
                "{id} is not open — reopen it before starting work on it"
            )));
        }
        // Standing manifests (G3-pre): the button beside an APPROVED
        // recurring manifest fires one extra occurrence of the approved
        // digest instead of revising it — start_now's mint+approve would
        // void the very standing approval it decorates. Overrides mean
        // the owner wants DIFFERENT bytes: that is an explicit revision,
        // named here so the sheet's edit path stays honest (`schedule`
        // revises; approval voids as always).
        if let Some(effect) = item
            .effects
            .first()
            .filter(|e| e.manifest.recurrence.is_some() && e.approval.is_some())
        {
            let overridden = goal_override.is_some()
                || agent_config.as_ref().is_some_and(|c| !c.is_empty())
                || interactive.is_some_and(|mode| mode != effect.manifest.interactive);
            if overridden {
                return Err(AgendaError::Transition(format!(
                    "{id} runs a standing approved manifest — Run now fires it exactly \
                     as approved; to change what runs, revise via schedule (which voids \
                     the standing approval for re-review)"
                )));
            }
            let effect_id = effect.effect_id.clone();
            let digest = effect.digest.clone();
            return self.request_occurrence_of(id, &effect_id, &digest, actor, now_ms);
        }
        // Launch pins validate at intake exactly like the scheduled lane
        // (same authority, same wording) — the sheet's user sees the named
        // rejection instead of a spawned-and-instantly-dead session.
        let agent_config = agent_config.filter(|config| !config.is_empty());
        if let Some(config) = agent_config.as_deref() {
            crate::session_supervisor::validate_launch_config(config)
                .map_err(AgendaError::Invalid)?;
            if let Some(warning) =
                crate::session_supervisor::unrecognized_claude_model_warning(config)
            {
                eprintln!("[agenda] start-now advisory: {warning}");
            }
        }
        // Absent defaults to interactive (owner-ratified): the session
        // opens with the item and waits for the owner.
        let interactive = interactive.unwrap_or(true);
        let mut goal = match goal_override.map(str::trim).filter(|goal| !goal.is_empty()) {
            Some(edited) => {
                if edited.len() > MAX_BODY_BYTES {
                    return Err(AgendaError::Invalid(format!(
                        "goal exceeds {MAX_BODY_BYTES} bytes"
                    )));
                }
                edited.to_string()
            }
            None => start_now_goal_statement(item),
        };
        goal.push_str(if interactive {
            START_NOW_INTERACTIVE_CODA
        } else {
            START_NOW_GOAL_RUN_CODA
        });
        // The item body is already capped, but the wrapper text must never
        // push the goal past the manifest bound the scheduled lane
        // enforces at propose time.
        if goal.len() > MAX_BODY_BYTES {
            let mut cut = MAX_BODY_BYTES;
            while !goal.is_char_boundary(cut) {
                cut -= 1;
            }
            goal.truncate(cut);
        }
        let effect_id = item
            .effects
            .first()
            .map(|effect| effect.effect_id.clone())
            .unwrap_or_else(|| {
                format!("ef-{}", &super::reminders::occurrence_id(id, now_ms)[..12])
            });
        let manifest = super::types::SessionManifest {
            goal,
            fire_at_ms: now_ms,
            orchestrate: false,
            interactive,
            project_root,
            agent_config,
            recurrence: None,
            // start_now is the one-shot revise-and-run lane — a trigger
            // never rides it (standing triggered manifests run-now via
            // request_occurrence instead). Its minted manifest seals
            // nothing: the gesture runs the ITEM, and a re-mint over a
            // ref-bearing proposal is an owner-attributed revision that
            // voids that approval like any other.
            trigger: None,
            binding_refs: Vec::new(),
        };
        let digest = super::types::manifest_digest(id, &effect_id, &manifest);
        self.append_op(
            AgendaOp::ProposeEffect {
                id: id.to_string(),
                effect_id: effect_id.clone(),
                manifest,
            },
            actor.clone(),
            None,
            now_ms,
        )?;
        self.append_op(
            AgendaOp::ApproveEffect {
                id: id.to_string(),
                effect_id,
                digest,
            },
            actor,
            None,
            now_ms,
        )
    }

    /// One extra occurrence of an approved standing manifest (G3-pre):
    /// validate the request against the approved digest and the run
    /// state, then append the attributed `request_occurrence` op with the
    /// instant minted HERE (replay reads it from the line). Shared by the
    /// `request_occurrence` command and start_now's standing routing —
    /// the owner-surface gate ran at the handle either way.
    fn request_occurrence_of(
        &mut self,
        id: &str,
        effect_id: &str,
        digest: &str,
        actor: Option<AgendaActor>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        let item = self.require(id)?;
        let Some(effect) = item.effects.iter().find(|e| e.effect_id == effect_id) else {
            return Err(AgendaError::NotFound(format!(
                "{id} has no scheduled session"
            )));
        };
        // Standing = recurring OR triggered (Track T): both are
        // owner-approved standing decisions a run-now composes with; a
        // one-shot's "run again" stays the start_now revise flow.
        if effect.manifest.recurrence.is_none() && effect.manifest.trigger.is_none() {
            return Err(AgendaError::Transition(format!(
                "{id}'s manifest is one-shot — run it again via start (which re-reviews \
                 and re-approves)"
            )));
        }
        let Some(approval) = &effect.approval else {
            return Err(AgendaError::Transition(format!(
                "{id}'s standing manifest is not approved — nothing may fire"
            )));
        };
        if approval.digest != digest || effect.digest != digest {
            return Err(AgendaError::Invalid(format!(
                "digest mismatch: the manifest was revised since it was reviewed \
                 (current digest {})",
                effect.digest
            )));
        }
        if effect.suspended() {
            return Err(AgendaError::Transition(format!(
                "{id}'s standing session is suspended after {} consecutive failures — \
                 re-approve the manifest to re-arm it, or revoke it",
                effect.consecutive_failures
            )));
        }
        if effect
            .last_run
            .as_ref()
            .is_some_and(|run| run.state == "started")
        {
            return Err(AgendaError::Transition(format!(
                "a run of {id}'s manifest is in flight — one occurrence at a time"
            )));
        }
        // At most one pending request: pending = no occurrence write-back
        // has landed since the newest request (both facts fold from the
        // log, so the judgment is replay-pure).
        if let Some(newest) = effect.requested.last() {
            let settled = effect
                .last_run
                .as_ref()
                .is_some_and(|run| run.at_ms >= newest.at_ms);
            if !settled {
                return Err(AgendaError::Transition(format!(
                    "{id} already has a requested run pending — it fires on the next \
                     scheduler pass"
                )));
            }
        }
        self.append_op(
            AgendaOp::RequestOccurrence {
                id: id.to_string(),
                effect_id: effect_id.to_string(),
                digest: digest.to_string(),
                at_ms: now_ms,
            },
            actor,
            None,
            now_ms,
        )
    }

    /// Would placing `id` under `parent_id` keep the tree lawful? Checks
    /// self-placement, the ancestry cycle (walking the parent's live
    /// ancestor chain — bounded, so a foreign-log cycle terminates as a
    /// depth rejection), the depth cap counting the moving subtree's own
    /// height, and the parent's live-children rail. Pure read over the
    /// current fold; every rejection is named.
    fn validate_placement(&self, id: &str, parent_id: &str) -> Result<(), AgendaError> {
        if parent_id == id {
            return Err(AgendaError::Invalid(
                "an item cannot be placed under itself".into(),
            ));
        }
        // Ancestor walk from the proposed parent: finding `id` means the
        // placement would close a cycle; running past the bound means the
        // tree would exceed the depth rail either way.
        let mut ancestors = 1usize; // the parent itself
        let mut cursor = parent_id;
        while let Some(placement) = self.items.get(cursor).and_then(|p| p.part_of.as_ref()) {
            if placement.parent_id == id {
                return Err(AgendaError::Invalid(format!(
                    "placement cycle via {cursor} — {id} is already an ancestor of {parent_id}"
                )));
            }
            ancestors += 1;
            if ancestors > MAX_PART_OF_DEPTH {
                return Err(AgendaError::Invalid(format!(
                    "placement exceeds the depth rail ({MAX_PART_OF_DEPTH})"
                )));
            }
            cursor = &placement.parent_id;
        }
        // Depth after placement = the parent's chain + this item + its own
        // subtree height (children move with their parent).
        if ancestors + 1 + self.subtree_height(id) > MAX_PART_OF_DEPTH {
            return Err(AgendaError::Invalid(format!(
                "placement exceeds the depth rail ({MAX_PART_OF_DEPTH})"
            )));
        }
        let children = self
            .items
            .values()
            .filter(|item| {
                item.part_of
                    .as_ref()
                    .is_some_and(|p| p.parent_id == parent_id)
            })
            .count();
        if children >= MAX_CHILDREN_PER_HUB {
            return Err(AgendaError::Invalid(format!(
                "{parent_id} already has {MAX_CHILDREN_PER_HUB} children — a hub \
                 this size is a filing pathology, not an agenda"
            )));
        }
        Ok(())
    }

    /// Height of `id`'s placed subtree (0 = no children), bounded by the
    /// item count. Intake-only arithmetic over the fold.
    fn subtree_height(&self, id: &str) -> usize {
        let mut frontier: Vec<&str> = vec![id];
        let mut height = 0usize;
        while height <= MAX_PART_OF_DEPTH {
            let next: Vec<&str> = self
                .items
                .values()
                .filter(|item| {
                    item.part_of
                        .as_ref()
                        .is_some_and(|p| frontier.iter().any(|f| *f == p.parent_id))
                })
                .map(|item| item.id.as_str())
                .collect();
            if next.is_empty() {
                return height;
            }
            height += 1;
            frontier = next;
        }
        height
    }

    /// The re-parent gesture (G2): validate the new placement first, then
    /// append `remove_part_of` (when placed) + `add_part_of` under the
    /// caller's lock. Op vocabulary unchanged — the log carries the two
    /// primitive lines.
    fn apply_place(
        &mut self,
        id: &str,
        under: &str,
        actor: Option<AgendaActor>,
        source: Option<String>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        let under = under.trim().to_string();
        self.require(id)?;
        self.require(&under)?;
        let current = self
            .require(id)?
            .part_of
            .as_ref()
            .map(|p| p.parent_id.clone());
        if current.as_deref() == Some(under.as_str()) {
            return Err(AgendaError::Transition(format!(
                "{id} is already placed under {under}"
            )));
        }
        self.validate_placement(id, &under)?;
        if let Some(current) = current {
            self.append_op(
                AgendaOp::RemovePartOf {
                    id: id.to_string(),
                    parent_id: current,
                },
                actor.clone(),
                source.clone(),
                now_ms,
            )?;
        }
        self.append_op(
            AgendaOp::AddPartOf {
                id: id.to_string(),
                parent_id: under,
            },
            actor,
            source,
            now_ms,
        )
    }

    /// Park one item, optionally with attached refs (G1's parking-gesture
    /// sugar). Every ref spec is validated — file digests included —
    /// BEFORE anything is appended, so a refused ref refuses the whole
    /// park and strands nothing. The `add` op and one `add_ref` per spec
    /// then append under the caller's lock with identical attribution.
    #[allow(clippy::too_many_arguments)] // the park's reviewed fields travel together
    fn apply_add(
        &mut self,
        kind: super::types::AgendaKind,
        title: String,
        body: String,
        tags: Vec<String>,
        due_ms: Option<u64>,
        refs: Vec<super::types::AgendaRefSpec>,
        actor: Option<AgendaActor>,
        source: Option<String>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        let title = validate_title(&title)?;
        let body = validate_body(body)?;
        let tags = validate_tags(tags)?;
        let validated = validate_park_refs(refs)?;
        let id = self.mint_id()?;
        let mut item = self.append_op(
            AgendaOp::Add {
                id: id.clone(),
                kind,
                title,
                body,
                tags,
                due_ms,
                ask: None,
            },
            actor.clone(),
            source.clone(),
            now_ms,
        )?;
        for vref in validated {
            item = self.append_op(
                AgendaOp::AddRef {
                    id: id.clone(),
                    ref_type: vref.ref_type,
                    locator: vref.locator,
                    digest: vref.digest,
                    must_read: vref.must_read,
                    label: vref.label,
                },
                actor.clone(),
                source.clone(),
                now_ms,
            )?;
        }
        Ok(item)
    }

    /// The graph-shaped stamp entry (Track AW): apply one `stamp`
    /// command and return the whole stamped instance — hub, nodes,
    /// digests, and the sealed pin — for the approval sheet. Runs the
    /// same prologue as [`Self::apply_command`], whose own `Stamp` arm
    /// shares [`Self::apply_stamp`] and returns just the primary item.
    pub(crate) fn apply_stamp_command(
        &mut self,
        mut cmd: AgendaCommand,
        actor: Option<AgendaActor>,
        now_ms: u64,
    ) -> Result<AgendaStampOutcome, AgendaError> {
        self.refresh_if_stale()?;
        let source = validate_source(cmd.take_source())?;
        let stamp = StampFields::from_command(cmd)?;
        self.apply_stamp(stamp, actor, source, now_ms)
    }

    /// Stamp = sealing (Track AW §2.3): read the definition ONCE,
    /// validate it, seal the validated bytes, park the instance graph,
    /// and propose one manifest per node through the ordinary command
    /// intake — every floor, exclusivity, executor, project, and
    /// binding-ref rule runs exactly where it always runs. Approves
    /// NOTHING. Mid-stamp failure leaves the parked prefix visible
    /// (append-only history; nothing rolls back silently — today's
    /// client-side semantics, kept).
    fn apply_stamp(
        &mut self,
        stamp: StampFields,
        actor: Option<AgendaActor>,
        source: Option<String>,
        now_ms: u64,
    ) -> Result<AgendaStampOutcome, AgendaError> {
        // The agenda dir lives at `<state root>/agenda` (mod.rs), so the
        // library roots hang off its parent.
        let state_root =
            self.dir.parent().map(Path::to_path_buf).ok_or_else(|| {
                AgendaError::Invalid("agenda dir has no parent state root".into())
            })?;
        let (path, provenance) =
            super::definitions::resolve_definition(&state_root, &stamp.definition)
                .map_err(AgendaError::Invalid)?;
        // ONE read: the bytes validated here are the bytes hashed and
        // sealed. Each node's propose below re-verifies this pin against
        // the daemon's own fresh read (the standing intake property), so
        // a file mutated mid-stamp is a named refusal — never a seal of
        // bytes nobody validated.
        let content = std::fs::read_to_string(&path).map_err(|err| {
            AgendaError::Invalid(format!("cannot read definition {}: {err}", path.display()))
        })?;
        let dir_name = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let def = super::definitions::parse_definition(&content, &dir_name)
            .map_err(|err| AgendaError::Invalid(format!("definition {dir_name}: {err}")))?;
        for advisory in &def.advisories {
            eprintln!("[agenda] stamp advisory ({}): {advisory}", def.name);
        }
        let sha256 = super::sealed_blobs::digest_bytes(content.as_bytes());
        super::sealed_blobs::seal_content(&self.dir, &sha256, content.as_bytes()).map_err(
            |err| {
                AgendaError::Io(std::io::Error::new(
                    err.kind(),
                    format!("sealing definition {}: {err}", path.display()),
                ))
            },
        )?;
        let locator = format!(
            "{}{}",
            super::types::BINDING_REF_FILE_SCHEME,
            path.display()
        );

        // Override knobs are arity-gated: a workflow's per-node executors
        // and structural on_unblock cadence live in the definition.
        if def.is_workflow()
            && (stamp.every_ms.is_some()
                || stamp.suspend_after.is_some()
                || stamp.agent_config.as_ref().is_some_and(|c| !c.is_empty()))
        {
            return Err(AgendaError::Invalid(
                "workflow stamps take no cadence or executor overrides — per-node \
                 executors and edges are declared in the definition (v1)"
                    .into(),
            ));
        }
        if !def.is_workflow()
            && def.nodes[0].trigger.is_some()
            && (stamp.every_ms.is_some() || stamp.suspend_after.is_some())
        {
            return Err(AgendaError::Invalid(
                "this action is event-triggered — cadence overrides do not apply \
                 (a manifest is cadenced OR triggered)"
                    .into(),
            ));
        }
        // Stamp-time notes validate BEFORE anything parks: these are the
        // annotate intake's own bounds, run early so a bad note is a
        // whole-stamp refusal instead of a parked prefix.
        if stamp.annotations.len() > MAX_ANNOTATIONS_PER_ITEM {
            return Err(AgendaError::Invalid(format!(
                "more than {MAX_ANNOTATIONS_PER_ITEM} stamp notes"
            )));
        }
        for note in &stamp.annotations {
            let note = note.trim();
            if note.is_empty() {
                return Err(AgendaError::Invalid("stamp note must not be empty".into()));
            }
            if note.len() > MAX_BODY_BYTES {
                return Err(AgendaError::Invalid(format!(
                    "stamp note exceeds {MAX_BODY_BYTES} bytes"
                )));
            }
        }
        // Declared-parameter enforcement (skills/plugins S2, refinement
        // R1): a required parameter is satisfied only by an arriving
        // stamp-time line that exactly matches its template with
        // `<value>` replaced by a NON-EMPTY segment — the raw template
        // with the literal placeholder satisfies nothing. Lines matching
        // no declared template pass through as ordinary notes, never
        // refused (v0's generic note lane survives byte-unchanged).
        // Parameters are action-only, so the nodes' declarations are the
        // definition's; the client-side sheet check is convenience — this
        // refusal is the wall.
        for param in def.nodes.iter().flat_map(|n| n.parameters.iter()) {
            if !param.required
                || stamp
                    .annotations
                    .iter()
                    .any(|note| param.matches(note.trim()))
            {
                continue;
            }
            return Err(AgendaError::Invalid(format!(
                "definition {}: required parameter `{}` ({:?}) is missing — fill the \
                 {:?} field on the Automate sheet, or stamp from a shell: intendant \
                 ctl agenda stamp {} --note '{}' with your value in place of <value>. \
                 The stamp records that exact line, attributed to you, in the stamped \
                 item's THREAD section — the surface this definition's mandate reads",
                def.name, param.name, param.label, param.label, stamp.definition, param.line
            )));
        }
        let fire_at_ms = stamp.fire_at_ms.unwrap_or(now_ms);

        // Park the instance graph (today's stamp topologies, verbatim):
        // hub iff workflow; node bodies carry the display copy of their
        // section (ruled Q6 — the sealed file stays the binding text).
        let hub = if def.is_workflow() {
            Some(self.apply_add(
                super::types::AgendaKind::Note,
                def.title.clone(),
                def.orientation.clone(),
                Vec::new(),
                None,
                Vec::new(),
                actor.clone(),
                source.clone(),
                now_ms,
            )?)
        } else {
            None
        };
        let mut parked: Vec<(String, String, String)> = Vec::new(); // (node id, title, item id)
        for node in &def.nodes {
            let title = if def.is_workflow() {
                node.title.clone()
            } else {
                def.title.clone()
            };
            let item = self.apply_add(
                super::types::AgendaKind::Task,
                title.clone(),
                node.goal.clone(),
                Vec::new(),
                None,
                Vec::new(),
                actor.clone(),
                source.clone(),
                now_ms,
            )?;
            if let Some(hub) = &hub {
                self.apply_place(&item.id, &hub.id, actor.clone(), source.clone(), now_ms)?;
            }
            parked.push((node.id.clone(), title, item.id));
        }
        // Stamp-time owner notes land on the annotation surface the fired
        // mandates read: the hub for a workflow (its nodes are directed
        // to read the hub's annotations — the narrative-pyramid context
        // pickup), the action's single item otherwise ("this item" in an
        // action's own laws, e.g. the narrative-backfill NS CAP spend
        // cap). Ordinary annotate ops through the ordinary intake, so
        // the stamp's gate-resolved attribution rides each note — an
        // owner-submitted sheet lands owner-attributed annotations,
        // exactly what an owner-parameter law requires.
        let note_target = hub
            .as_ref()
            .map(|h| h.id.clone())
            .unwrap_or_else(|| parked[0].2.clone());
        for note in &stamp.annotations {
            let op = self.command_to_op(
                AgendaCommand::Annotate {
                    id: note_target.clone(),
                    text: note.clone(),
                    source: None,
                },
                now_ms,
            )?;
            self.append_op(op, actor.clone(), source.clone(), now_ms)?;
        }
        let item_of = |parked: &[(String, String, String)], node_id: &str| -> String {
            parked
                .iter()
                .find(|(id, ..)| id == node_id)
                .map(|(_, _, item_id)| item_id.clone())
                .expect("every node was parked")
        };
        for node in &def.nodes {
            for dep in &node.relies_on {
                let op = self.command_to_op(
                    AgendaCommand::AddReliesOn {
                        id: item_of(&parked, &node.id),
                        target_id: item_of(&parked, dep),
                        source: None,
                    },
                    now_ms,
                )?;
                self.append_op(op, actor.clone(), source.clone(), now_ms)?;
            }
        }

        // Propose per node through the ordinary intake — the same
        // authority every hand-proposed manifest passes (ruling R4).
        let mut nodes: Vec<StampedNode> = Vec::new();
        for node in &def.nodes {
            let (recurrence, trigger) = if def.is_workflow() {
                (None, Some(super::types::TriggerSpec::OnUnblock))
            } else if let Some(t) = &node.trigger {
                (
                    None,
                    Some(super::types::TriggerSpec::OnItemMatch {
                        item_kind: t.item_kind,
                        tags: t.tags.clone(),
                    }),
                )
            } else if node.cadence.is_some() || stamp.every_ms.is_some() {
                let prefill = node.cadence.as_ref();
                let every_ms = stamp
                    .every_ms
                    .or(prefill.map(|c| c.every_ms))
                    .expect("cadence present on this branch");
                (
                    Some(super::types::RecurrenceSpec {
                        every_ms,
                        until_ms: None,
                        max_occurrences: None,
                        suspend_after_failures: stamp
                            .suspend_after
                            .or(prefill.and_then(|c| c.suspend_after)),
                    }),
                    None,
                )
            } else {
                (None, None) // one-shot
            };
            let agent_config = if def.is_workflow() {
                node.launch_config().map(Box::new)
            } else {
                stamp
                    .agent_config
                    .clone()
                    .filter(|c| !c.is_empty())
                    .or_else(|| node.launch_config().map(Box::new))
            };
            let item_id = item_of(&parked, &node.id);
            let op = self.command_to_op(
                AgendaCommand::ProposeEffect {
                    id: item_id,
                    goal: super::definitions::node_preamble(&def.name, &node.id),
                    fire_at_ms,
                    orchestrate: false,
                    interactive: None,
                    recurrence,
                    agent_config,
                    trigger,
                    project_root: stamp
                        .project_root
                        .clone()
                        .or_else(|| node.project_root.clone()),
                    binding_refs: vec![super::types::BindingRef {
                        locator: locator.clone(),
                        sha256: sha256.clone(),
                    }],
                    source: None,
                },
                now_ms,
            )?;
            let item = self.append_op(op, actor.clone(), source.clone(), now_ms)?;
            let digest = item
                .effects
                .first()
                .map(|effect| effect.digest.clone())
                .unwrap_or_default();
            let (node_id, title, _) = parked
                .iter()
                .find(|(id, ..)| id == &node.id)
                .cloned()
                .expect("every node was parked");
            nodes.push(StampedNode {
                node_id,
                title,
                digest,
                item,
            });
        }
        // The hub's final fold state (children/placement accrued above).
        let hub = hub.and_then(|h| self.item(&h.id));
        Ok(AgendaStampOutcome {
            definition: def.name.clone(),
            title: def.title.clone(),
            provenance: provenance.as_str(),
            locator,
            sha256,
            hub,
            nodes,
        })
    }

    /// Park one validated rich ask: build the questions through the same
    /// validator the blocking `ask_user` uses, mint the item id, commit
    /// preview blobs into the agenda blob store (rolling back every blob
    /// of this park on any failure — mirrors `ask_user_inner`'s
    /// cross-question rollback), mint the rail `ask_id`, and append the
    /// `add`.
    #[allow(clippy::too_many_arguments)]
    fn apply_ask(
        &mut self,
        questions: Vec<crate::mcp::AskUserQuestionParams>,
        body: String,
        tags: Vec<String>,
        due_ms: Option<u64>,
        refs: Vec<super::types::AgendaRefSpec>,
        actor: Option<AgendaActor>,
        source: Option<String>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        if questions.is_empty() {
            return Err(AgendaError::Invalid(
                "ask requires at least one question".into(),
            ));
        }
        // The Add park fields, validated identically — refused up front,
        // before any blob commit exists to roll back.
        let body = validate_body(body)?;
        let tags = validate_tags(tags)?;
        let validated_refs = validate_park_refs(refs)?;
        // The exact ask_user validation (counts, pick bounds, preview
        // decode, the shared ≤8 MB preview budget) — derive, don't mirror.
        let params = crate::mcp::AskUserParams {
            question: String::new(),
            header: None,
            options: Vec::new(),
            previews: Vec::new(),
            multi_select: None,
            pick_min: None,
            pick_max: None,
            free_text: None,
            // Call-level decision-contract fields never reach this arm:
            // consequence rides per question, and expiry landed as the
            // command's typed `due_ms` before the park was applied.
            consequence: None,
            questions,
            wait_seconds: None,
            park: false,
            session_id: None,
            expiry: None,
        };
        let (built, _wait) =
            crate::mcp::build_ask_user_questions(&params).map_err(AgendaError::Invalid)?;

        let item_id = self.mint_id()?;
        // Title = the first question, clipped to the title cap (questions
        // may legally exceed it; the full text lives on the ask payload).
        let title: String = built
            .first()
            .map(|(q, _)| q.question.chars().take(MAX_TITLE_CHARS).collect())
            .unwrap_or_default();
        let title = validate_title(&title)?;

        // Commit preview blobs; on any failure delete everything this park
        // committed so a refused ask strands nothing.
        let mut questions: Vec<crate::types::UserQuestion> = Vec::with_capacity(built.len());
        let mut commit_error: Option<String> = None;
        'questions: for (mut question, previews) in built {
            let mut committed: Vec<crate::types::QuestionPreview> = Vec::new();
            for preview in previews {
                let source = match preview.source {
                    crate::mcp::DecodedPreviewSource::Text(content) => {
                        Ok(crate::types::QuestionPreviewSource::Text { content })
                    }
                    crate::mcp::DecodedPreviewSource::Html(html) => super::blobs::commit_blob(
                        &self.dir,
                        &item_id,
                        &preview.label,
                        "html",
                        "text/html",
                        html.as_bytes(),
                    )
                    .map(|descriptor| crate::types::QuestionPreviewSource::Html {
                        url: super::blobs::agenda_blob_raw_url(&item_id, &descriptor.id),
                        upload_id: descriptor.id,
                    }),
                    crate::mcp::DecodedPreviewSource::Image { mime, bytes } => {
                        super::blobs::commit_blob(
                            &self.dir,
                            &item_id,
                            &preview.label,
                            crate::mcp::note_image_extension(mime),
                            mime,
                            &bytes,
                        )
                        .map(|descriptor| {
                            crate::types::QuestionPreviewSource::Image {
                                url: super::blobs::agenda_blob_raw_url(&item_id, &descriptor.id),
                                upload_id: descriptor.id,
                                mime: mime.to_string(),
                            }
                        })
                    }
                };
                match source {
                    Ok(source) => committed.push(crate::types::QuestionPreview {
                        label: preview.label,
                        source,
                    }),
                    Err(message) => {
                        commit_error = Some(message);
                        break 'questions;
                    }
                }
            }
            question.previews = committed;
            questions.push(question);
        }
        if let Some(message) = commit_error {
            if let Err(err) = super::blobs::delete_item_blobs(&self.dir, &item_id) {
                eprintln!("[agenda] rollback of {item_id} blobs: {err}");
            }
            return Err(AgendaError::Invalid(message));
        }

        let ask_id = crate::event::next_approval_id();
        let op = AgendaOp::Add {
            id: item_id.clone(),
            kind: super::types::AgendaKind::Question,
            title,
            body,
            tags,
            due_ms,
            ask: Some(super::types::AgendaAsk { ask_id, questions }),
        };
        let mut item = match self.append_op(op, actor.clone(), source.clone(), now_ms) {
            Ok(item) => item,
            Err(err) => {
                // The append never made it to disk: the blobs are orphans.
                if let Err(cleanup) = super::blobs::delete_item_blobs(&self.dir, &item_id) {
                    eprintln!("[agenda] rollback of {item_id} blobs: {cleanup}");
                }
                return Err(err);
            }
        };
        // Ref sugar, appended after the add under this same lock —
        // exactly `apply_add`'s shape (specs were validated up front).
        for vref in validated_refs {
            item = self.append_op(
                AgendaOp::AddRef {
                    id: item_id.clone(),
                    ref_type: vref.ref_type,
                    locator: vref.locator,
                    digest: vref.digest,
                    must_read: vref.must_read,
                    label: vref.label,
                },
                actor.clone(),
                source.clone(),
                now_ms,
            )?;
        }
        Ok(item)
    }

    /// Daemon-internal dismissal of an open rich question (rail
    /// skip/deny/approve — the resolver's lane; no command twin, mirroring
    /// `record_occurrence`). Records the marker; the item stays OPEN.
    pub(crate) fn dismiss_question(
        &mut self,
        item_id: &str,
        action: &str,
        actor: Option<AgendaActor>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        self.refresh_if_stale()?;
        let item = self.require(item_id)?;
        if item.kind != super::types::AgendaKind::Question {
            return Err(AgendaError::Invalid(format!("{item_id} is not a question")));
        }
        if item.status != AgendaStatus::Open {
            return Err(AgendaError::Transition(format!("{item_id} is not open")));
        }
        let op = AgendaOp::Dismiss {
            id: item_id.to_string(),
            action: action.to_string(),
        };
        self.append_op(op, actor, None, now_ms)
    }

    /// The item with `item_id`, whatever its status (freshened first).
    pub(crate) fn item(&mut self, item_id: &str) -> Option<AgendaItem> {
        if let Err(err) = self.refresh_if_stale() {
            eprintln!("[agenda] refresh before item lookup failed: {err}");
        }
        self.items.get(item_id).cloned()
    }

    /// Whether any effect's latest occurrence run was fired as one of
    /// `session_ids` AND carries an attestation (Track AO self-report).
    /// The external wrapper's seat-conclude check reads this: an attested
    /// occurrence is the "this seat honestly finished" half of the
    /// terminal-goodbye shape. Freshened first — the attest may have been
    /// applied through a co-homed daemon (the drain/holder split), so the
    /// in-memory fold alone could be stale.
    pub(crate) fn session_occurrence_attested(&mut self, session_ids: &[&str]) -> bool {
        if let Err(err) = self.refresh_if_stale() {
            eprintln!("[agenda] refresh before attestation lookup failed: {err}");
        }
        self.items.values().any(|item| {
            item.effects.iter().any(|effect| {
                effect.last_run.as_ref().is_some_and(|run| {
                    run.attestation.is_some()
                        && run
                            .session_id
                            .as_deref()
                            .is_some_and(|sid| session_ids.contains(&sid))
                })
            })
        })
    }

    /// The item currently holding `ask_id` as an OPEN rich ask, if any.
    pub(crate) fn open_ask(&mut self, ask_id: u64) -> Option<AgendaItem> {
        if let Err(err) = self.refresh_if_stale() {
            eprintln!("[agenda] refresh before ask lookup failed: {err}");
        }
        self.items
            .values()
            .find(|item| {
                item.status == AgendaStatus::Open
                    && item.ask.as_ref().is_some_and(|ask| ask.ask_id == ask_id)
            })
            .cloned()
    }

    fn append_op(
        &mut self,
        op: AgendaOp,
        actor: Option<AgendaActor>,
        source: Option<String>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        let item_id = op.item_id().to_string();
        let record = AgendaOpRecord {
            v: AGENDA_LOG_VERSION,
            at_ms: now_ms,
            actor,
            source,
            op,
        };
        let mut line = serde_json::to_string(&record)
            .map_err(|err| AgendaError::Invalid(format!("encoding op: {err}")))?;
        line.push('\n');
        // One write_all per record: a crash tears at most the final line,
        // which `open` terminates and skips. Durability is append + flush
        // by ratified scope (no fsync in v1 — the delivery-critical
        // occurrence journal adds it where it matters).
        self.log.write_all(line.as_bytes())?;
        self.log.flush()?;
        self.folded_len += line.len() as u64;
        // This record occupies the next line slot in the seq space
        // `read_ops` serves (a serialized record is exactly one line —
        // JSON escapes embedded newlines).
        let seq = self.log_lines;
        self.log_lines += 1;
        self.item_seqs.insert(item_id.clone(), seq);
        if let Some(reason) = apply_op(&mut self.items, &record) {
            // Unreachable by construction: the op was validated against
            // the exact state the fold sees.
            eprintln!("[agenda] fold rejected a validated op: {reason}");
        }
        self.ops += 1;
        self.sync_ask_state();
        self.items
            .get(&item_id)
            .cloned()
            .ok_or_else(|| AgendaError::Invalid("internal: item missing after fold".into()))
    }

    fn command_to_op(&mut self, cmd: AgendaCommand, now_ms: u64) -> Result<AgendaOp, AgendaError> {
        // `source` is detached (and validated) in `apply_command` before the
        // translation — the remaining fields are the op's.
        match cmd {
            // Handled by `apply_command`'s dedicated arms (add: park +
            // trailing ref ops; ask: blob commits + rollback; start_now: an
            // atomic two-op append); reaching here is a daemon bug, not a
            // caller error.
            AgendaCommand::Add { .. } => Err(AgendaError::Invalid(
                "internal: add must route through apply_command".into(),
            )),
            AgendaCommand::Ask { .. } => Err(AgendaError::Invalid(
                "internal: ask must route through apply_command".into(),
            )),
            AgendaCommand::StartNow { .. } => Err(AgendaError::Invalid(
                "internal: start_now must route through apply_command".into(),
            )),
            AgendaCommand::Patch {
                id,
                patch,
                source: _,
            } => {
                self.require(&id)?;
                if patch.is_empty() {
                    return Err(AgendaError::Invalid("patch changes nothing".into()));
                }
                let AgendaPatch {
                    title,
                    body,
                    tags,
                    due_ms,
                } = patch;
                let patch = AgendaPatch {
                    title: title.as_deref().map(validate_title).transpose()?,
                    body: body.map(validate_body).transpose()?,
                    tags: tags.map(validate_tags).transpose()?,
                    due_ms,
                };
                Ok(AgendaOp::Patch { id, patch })
            }
            AgendaCommand::Complete { id, source: _ } => match self.require(&id)?.status {
                AgendaStatus::Open => Ok(AgendaOp::Complete { id }),
                AgendaStatus::Done => Err(AgendaError::Transition(format!("{id} is already done"))),
                AgendaStatus::Retired => Err(AgendaError::Transition(format!(
                    "{id} is retired — reopen it first"
                ))),
            },
            AgendaCommand::Reopen { id, source: _ } => match self.require(&id)?.status {
                AgendaStatus::Done | AgendaStatus::Retired => Ok(AgendaOp::Reopen { id }),
                AgendaStatus::Open => Err(AgendaError::Transition(format!("{id} is already open"))),
            },
            AgendaCommand::Retire { id, source: _ } => match self.require(&id)?.status {
                AgendaStatus::Retired => {
                    Err(AgendaError::Transition(format!("{id} is already retired")))
                }
                AgendaStatus::Open | AgendaStatus::Done => Ok(AgendaOp::Retire { id }),
            },
            AgendaCommand::Answer {
                id,
                text,
                structured,
                source: _,
            } => {
                let item = self.require(&id)?;
                if item.kind != super::types::AgendaKind::Question {
                    return Err(AgendaError::Invalid(format!(
                        "{id} is not a question — only questions accept answers"
                    )));
                }
                match item.status {
                    AgendaStatus::Open => Ok(AgendaOp::Answer {
                        id,
                        text: validate_answer(&text)?,
                        structured: structured.filter(|s| !s.is_empty()),
                    }),
                    AgendaStatus::Done => Err(AgendaError::Transition(format!(
                        "{id} is already answered — reopen it to re-ask"
                    ))),
                    AgendaStatus::Retired => Err(AgendaError::Transition(format!(
                        "{id} is retired — reopen it first"
                    ))),
                }
            }
            AgendaCommand::AcknowledgeAnswer { id, source: _ } => {
                let item = self.require(&id)?;
                if item.kind != super::types::AgendaKind::Question {
                    return Err(AgendaError::Invalid(format!(
                        "{id} is not a question — only question answers can be acknowledged"
                    )));
                }
                if item.status != AgendaStatus::Done {
                    return Err(AgendaError::Transition(match item.status {
                        AgendaStatus::Open => format!("{id} has not been answered yet"),
                        AgendaStatus::Retired => format!("{id} is retired — reopen it first"),
                        AgendaStatus::Done => unreachable!(),
                    }));
                }
                let Some(answer) = item.answer.as_ref() else {
                    return Err(AgendaError::Transition(format!(
                        "{id} was completed without an answer to acknowledge"
                    )));
                };
                if !item.answer_awaiting_pickup() {
                    return Err(AgendaError::Transition(if answer.delivered == Some(true) {
                        format!("{id}'s answer was already delivered")
                    } else {
                        format!("{id}'s answer is already acknowledged")
                    }));
                }
                Ok(AgendaOp::AcknowledgeAnswer { id })
            }
            AgendaCommand::ProposeEffect {
                id,
                goal,
                fire_at_ms,
                orchestrate,
                interactive,
                recurrence,
                agent_config,
                trigger,
                project_root,
                binding_refs,
                source: _,
            } => {
                let item = self.require(&id)?;
                if item.status != AgendaStatus::Open {
                    return Err(AgendaError::Transition(format!(
                        "{id} is not open — reopen it before scheduling work on it"
                    )));
                }
                let agent_config = agent_config.filter(|config| !config.is_empty());
                if let Some(rec) = &recurrence {
                    if rec.every_ms < super::types::RECURRENCE_MIN_EVERY_MS {
                        return Err(AgendaError::Invalid(format!(
                            "recurrence cadence floors at {} minutes",
                            super::types::RECURRENCE_MIN_EVERY_MS / 60_000
                        )));
                    }
                    if rec.until_ms.is_some_and(|until| until <= fire_at_ms) {
                        return Err(AgendaError::Invalid(
                            "recurrence until_ms must be after fire_at_ms".into(),
                        ));
                    }
                    if rec.max_occurrences.is_some_and(|max| max == 0) {
                        return Err(AgendaError::Invalid(
                            "recurrence max_occurrences must be at least 1".into(),
                        ));
                    }
                    if rec.suspend_after_failures.is_some_and(|n| n == 0) {
                        return Err(AgendaError::Invalid(
                            "recurrence suspend_after_failures must be at least 1".into(),
                        ));
                    }
                }
                if let Some(trig) = &trigger {
                    // T0 ruling 2: a manifest is cadenced OR triggered in
                    // v1 — composition returns only when a real consumer
                    // asks for it.
                    if recurrence.is_some() {
                        return Err(AgendaError::Invalid(
                            "manifest-cadence-and-trigger-exclusive: a manifest declares \
                             recurrence OR a trigger, not both (v1)"
                                .into(),
                        ));
                    }
                    validate_trigger(trig)?;
                }
                // Fireability (card 01KYSZAGQVHAAYS7BK9H3QFM3C): an
                // approvable manifest IS a fireable manifest — the ONE
                // validator resolves the project through the fire path's
                // own chain (explicit pin → the parking session's root →
                // the daemon default, refused named when nothing
                // resolves), resolves the executor (explicit selection →
                // the daemon default → internal) and validates the
                // config AS RESOLVED, and applies the planner's own
                // missed rule to the floor. The resolutions are RECORDED
                // below: the digest the owner approves names WHERE and
                // WHO, never empty-means-whatever-fires. (This
                // deliberately ends the byte-identical-to-legacy shape
                // for pin-less proposes — a fresh propose mints a fresh
                // digest anyway; parked legacy manifests refold
                // untouched and keep their bound digests.)
                let explicit_project = project_root
                    .as_deref()
                    .map(str::trim)
                    .filter(|root| !root.is_empty());
                let resolved = super::fireability::validate(
                    super::fireability::FireabilityCandidate {
                        fire_at_ms,
                        recurrence: recurrence.as_ref(),
                        trigger: trigger.as_ref(),
                        project_root: explicit_project,
                        agent_config: agent_config.as_deref(),
                    },
                    item.provenance.session_id.as_deref(),
                    &self.spawn_ctx,
                    self.staleness_ms(),
                    now_ms,
                )
                .map_err(|refusal| AgendaError::Invalid(refusal.message()))?;
                // The chain's resolution, named in the daemon log: a
                // fallback-resolved recording is a real decision the
                // owner reviews on the manifest, and this line says
                // where it came from.
                match resolved.project_source {
                    super::spawn_project::SpawnProjectSource::Explicit => {}
                    super::spawn_project::SpawnProjectSource::Provenance => eprintln!(
                        "[agenda] propose: recorded the parking session's project root {}",
                        resolved.project_root.display()
                    ),
                    super::spawn_project::SpawnProjectSource::DaemonDefault => eprintln!(
                        "[agenda] propose: recorded the daemon default project root {}",
                        resolved.project_root.display()
                    ),
                }
                let project_root = Some(resolved.project_root.to_string_lossy().into_owned());
                let agent_config = {
                    let mut config = agent_config.unwrap_or_default();
                    if config
                        .agent
                        .as_deref()
                        .map(str::trim)
                        .filter(|agent| !agent.is_empty())
                        .is_none()
                    {
                        config.agent = Some(resolved.agent.clone());
                    }
                    if let Some(warning) =
                        crate::session_supervisor::unrecognized_claude_model_warning(&config)
                    {
                        eprintln!("[agenda] propose advisory: {warning}");
                    }
                    Some(config)
                };
                let goal = {
                    let goal = goal.trim();
                    if goal.is_empty() {
                        return Err(AgendaError::Invalid("goal must not be empty".into()));
                    }
                    if goal.len() > MAX_BODY_BYTES {
                        return Err(AgendaError::Invalid(format!(
                            "goal exceeds {MAX_BODY_BYTES} bytes"
                        )));
                    }
                    goal.to_string()
                };
                // Binding refs (sealed refs) verify NOW, not just at fire
                // time: the proposer stated a hash, and a pin the daemon's
                // own read already contradicts would only park a manifest
                // whose every firing refuses — the project_root precedent
                // (name the deterministic fire-time refusal at review
                // time). The verified bytes are SEALED into the snapshot
                // store in the same act: preservation starts at propose,
                // so the revision the owner reviews is the revision every
                // fire serves, whatever happens to the live file later.
                // A re-propose carrying a pin UNCHANGED from the current
                // manifest verifies against the sealed snapshot instead of
                // the live file: the content is already preserved, and a
                // live file that drifted since sealing must not block an
                // edit that never touched the ref (editing sealed content
                // stays the re-seal ceremony — restate a new pin).
                let carried: &[BindingRef] = item
                    .effects
                    .first()
                    .map(|effect| effect.manifest.binding_refs.as_slice())
                    .unwrap_or(&[]);
                let binding_refs = validate_binding_refs(binding_refs, carried, &self.dir)?;
                // v1: one session effect per item — a re-propose revises it
                // (stable effect_id lineage, fresh digest, approval void).
                let effect_id = item
                    .effects
                    .first()
                    .map(|effect| effect.effect_id.clone())
                    .unwrap_or_else(|| {
                        format!(
                            "ef-{}",
                            &super::reminders::occurrence_id(&id, fire_at_ms)[..12]
                        )
                    });
                Ok(AgendaOp::ProposeEffect {
                    id,
                    effect_id,
                    manifest: super::types::SessionManifest {
                        goal,
                        fire_at_ms,
                        orchestrate,
                        // Shape rides the command (the approval-time
                        // editor's toggle); absent keeps the legacy
                        // autonomous goal run. Project and executor are
                        // the RESOLVED values recorded above — the
                        // digest the owner approves names where and who;
                        // remaining absent executor pins (model, effort)
                        // inherit backend defaults at launch.
                        interactive: interactive.unwrap_or(false),
                        project_root,
                        agent_config,
                        recurrence,
                        trigger,
                        binding_refs,
                    },
                })
            }
            AgendaCommand::RequestOccurrence { id } => {
                // Validation and the op append live in the dedicated arm
                // (`request_occurrence_of`) so start_now's standing route
                // shares it; reaching here is a daemon bug.
                Err(AgendaError::Invalid(format!(
                    "internal: request_occurrence for {id} must route through apply_command"
                )))
            }
            AgendaCommand::Stamp { definition, .. } => {
                // One command, many ops: the dedicated arm
                // (`apply_stamp`) owns it; reaching here is a daemon bug.
                Err(AgendaError::Invalid(format!(
                    "internal: stamp of {definition} must route through apply_command"
                )))
            }
            AgendaCommand::Annotate {
                id,
                text,
                source: _,
            } => {
                let item = self.require(&id)?;
                let text = text.trim();
                if text.is_empty() {
                    return Err(AgendaError::Invalid("annotation must not be empty".into()));
                }
                if text.len() > MAX_BODY_BYTES {
                    return Err(AgendaError::Invalid(format!(
                        "annotation exceeds {MAX_BODY_BYTES} bytes"
                    )));
                }
                // The steward-ruled pathology rail — not a budget (weekly
                // housekeeping ≈ 52/item/year).
                if item.annotations.len() >= MAX_ANNOTATIONS_PER_ITEM {
                    return Err(AgendaError::Invalid(format!(
                        "item has {MAX_ANNOTATIONS_PER_ITEM} annotations — retire it or start \
                         a successor item"
                    )));
                }
                Ok(AgendaOp::Annotate {
                    id,
                    text: text.to_string(),
                })
            }
            AgendaCommand::PickUp { id, source: _ } => {
                let item = self.require(&id)?;
                if item.status != AgendaStatus::Open {
                    return Err(AgendaError::Transition(format!(
                        "{id} is not open — only open work can be picked up"
                    )));
                }
                if item.annotations.len() >= MAX_ANNOTATIONS_PER_ITEM {
                    return Err(AgendaError::Invalid(format!(
                        "item has {MAX_ANNOTATIONS_PER_ITEM} annotations — retire it or start \
                         a successor item"
                    )));
                }
                Ok(AgendaOp::PickUp { id })
            }
            AgendaCommand::Attest {
                id,
                occurrence,
                outcome,
                note,
                refs,
                source: _,
            } => {
                // The journal-side checks (occurrence-belongs-to-item,
                // actor in the started lineage) ran at the tenant edge
                // (`AgendaHandle::verify_attest_binding`) — the handle
                // holds the journal; this store validates the rest.
                let item = self.require(&id)?;
                // v1: one session effect per item names the effect.
                let Some(effect) = item.effects.first() else {
                    return Err(AgendaError::Invalid(format!(
                        "attest: {id} has no scheduled-session effect — only fired \
                         occurrences can be attested"
                    )));
                };
                let effect_id = effect.effect_id.clone();
                let note = match note {
                    Some(note) => {
                        let trimmed = note.trim();
                        if trimmed.len() > MAX_ATTESTATION_NOTE_BYTES {
                            return Err(AgendaError::Invalid(format!(
                                "attest note exceeds {MAX_ATTESTATION_NOTE_BYTES} bytes — \
                                 write the handoff into a durable file and ref it"
                            )));
                        }
                        (!trimmed.is_empty()).then(|| trimmed.to_string())
                    }
                    None => None,
                };
                let refs = validate_attestation_refs(refs)?;
                Ok(AgendaOp::Attest {
                    id,
                    effect_id,
                    occurrence_id: occurrence,
                    outcome,
                    note,
                    refs,
                })
            }
            AgendaCommand::SetBlocker {
                id,
                criterion,
                source: _,
            } => {
                let item = self.require(&id)?;
                if item.status != AgendaStatus::Open {
                    return Err(AgendaError::Transition(format!(
                        "{id} is not open — blockers describe open work"
                    )));
                }
                let criterion = criterion.trim();
                if criterion.is_empty() {
                    return Err(AgendaError::Invalid("criterion must not be empty".into()));
                }
                if criterion.chars().count() > MAX_CRITERION_CHARS {
                    return Err(AgendaError::Invalid(format!(
                        "criterion exceeds {MAX_CRITERION_CHARS} characters"
                    )));
                }
                let uncleared = item.blockers.iter().filter(|b| b.cleared.is_none());
                if uncleared.clone().any(|b| b.criterion == criterion) {
                    return Err(AgendaError::Transition(format!(
                        "{id} is already blocked on exactly this criterion"
                    )));
                }
                if uncleared.count() >= MAX_UNCLEARED_BLOCKERS_PER_ITEM {
                    return Err(AgendaError::Invalid(format!(
                        "more than {MAX_UNCLEARED_BLOCKERS_PER_ITEM} uncleared blockers"
                    )));
                }
                // Intake-minted, recorded in the op — replay never mints
                // (§7 purity). The at_ms preimage makes same-criterion
                // re-blocks (after a clear) distinct; a same-millisecond
                // duplicate is refused above as an identical criterion.
                let blocker_id = mint_blocker_id(&id, criterion, now_ms);
                if item.blockers.iter().any(|b| b.blocker_id == blocker_id) {
                    return Err(AgendaError::Invalid(
                        "blocker id collision — retry the command".into(),
                    ));
                }
                Ok(AgendaOp::SetBlocker {
                    id,
                    blocker_id,
                    criterion: criterion.to_string(),
                })
            }
            AgendaCommand::ClearBlocker {
                id,
                blocker_id,
                source: _,
            } => {
                let item = self.require(&id)?;
                // Any item status: clearing history on a done item is a
                // legitimate bookkeeping act.
                let needle = blocker_id.trim();
                let mut matches = item
                    .blockers
                    .iter()
                    .filter(|b| b.cleared.is_none() && b.blocker_id.starts_with(needle));
                let Some(blocker) = matches.next() else {
                    return Err(AgendaError::NotFound(format!(
                        "no uncleared blocker matching {needle:?} on {id}"
                    )));
                };
                if matches.next().is_some() {
                    return Err(AgendaError::Invalid(format!(
                        "blocker prefix {needle:?} is ambiguous on {id}"
                    )));
                }
                Ok(AgendaOp::ClearBlocker {
                    id: id.clone(),
                    blocker_id: blocker.blocker_id.clone(),
                })
            }
            AgendaCommand::AddReliesOn {
                id,
                target_id,
                source: _,
            } => {
                let item = self.require(&id)?;
                if item.status != AgendaStatus::Open {
                    return Err(AgendaError::Transition(format!(
                        "{id} is not open — dependencies describe open work"
                    )));
                }
                let target_id = target_id.trim().to_string();
                if target_id == id {
                    return Err(AgendaError::Invalid("an item cannot rely on itself".into()));
                }
                // The target must exist NOW (intake strictness); the fold
                // stays tolerant of dangling links in foreign logs.
                self.require(&target_id)?;
                if item.relies_on.iter().any(|e| e.target_id == target_id) {
                    return Err(AgendaError::Transition(format!(
                        "{id} already relies on {target_id}"
                    )));
                }
                if item.relies_on.len() >= MAX_RELIES_ON_PER_ITEM {
                    return Err(AgendaError::Invalid(format!(
                        "more than {MAX_RELIES_ON_PER_ITEM} dependencies"
                    )));
                }
                Ok(AgendaOp::AddReliesOn { id, target_id })
            }
            AgendaCommand::RemoveReliesOn {
                id,
                target_id,
                source: _,
            } => {
                let item = self.require(&id)?;
                let target_id = target_id.trim().to_string();
                if !item.relies_on.iter().any(|e| e.target_id == target_id) {
                    return Err(AgendaError::NotFound(format!(
                        "{id} has no live dependency on {target_id}"
                    )));
                }
                Ok(AgendaOp::RemoveReliesOn { id, target_id })
            }
            // Placement/adjacency intake (G2): any item status — organizing
            // done/retired history is bookkeeping (the clear_blocker
            // precedent, ruled call 4). `Place` never reaches here (its
            // apply_command arm owns the remove+add pair).
            AgendaCommand::Place { .. } => Err(AgendaError::Invalid(
                "internal: place must route through apply_command".into(),
            )),
            AgendaCommand::AddPartOf {
                id,
                parent_id,
                source: _,
            } => {
                let parent_id = parent_id.trim().to_string();
                let item = self.require(&id)?;
                if let Some(placement) = &item.part_of {
                    return Err(AgendaError::Transition(format!(
                        "{id} is already placed under {} — re-parent with place, or \
                         remove that placement first",
                        placement.parent_id
                    )));
                }
                self.require(&parent_id)?;
                self.validate_placement(&id, &parent_id)?;
                Ok(AgendaOp::AddPartOf { id, parent_id })
            }
            AgendaCommand::RemovePartOf {
                id,
                parent_id,
                source: _,
            } => {
                let parent_id = parent_id.trim().to_string();
                let item = self.require(&id)?;
                match &item.part_of {
                    // An empty parent removes the CURRENT placement (the
                    // ClearBlocker sole-resolve idiom, for surfaces that
                    // can't read the ledger first); the durable op still
                    // carries the exact parent id.
                    Some(placement) if parent_id.is_empty() || placement.parent_id == parent_id => {
                        Ok(AgendaOp::RemovePartOf {
                            id,
                            parent_id: placement.parent_id.clone(),
                        })
                    }
                    Some(placement) => Err(AgendaError::NotFound(format!(
                        "{id} is placed under {}, not {parent_id}",
                        placement.parent_id
                    ))),
                    None => Err(AgendaError::NotFound(format!("{id} is not placed"))),
                }
            }
            AgendaCommand::AddRelatesTo {
                id,
                target_id,
                link_kind,
                source: _,
            } => {
                let target_id = target_id.trim().to_string();
                // The vocabulary gate lives at intake so the durable log
                // only ever carries ruled kinds; the fold stays tolerant
                // of whatever a foreign log says.
                let link_kind = link_kind
                    .map(|kind| kind.trim().to_string())
                    .filter(|kind| !kind.is_empty());
                if let Some(kind) = &link_kind {
                    if !RELATES_TO_LINK_KINDS.contains(&kind.as_str()) {
                        return Err(AgendaError::Invalid(format!(
                            "unknown link kind {kind:?}; the vocabulary is {}",
                            RELATES_TO_LINK_KINDS.join(", ")
                        )));
                    }
                }
                let item = self.require(&id)?;
                if target_id == id {
                    return Err(AgendaError::Invalid(
                        "an item cannot relate to itself".into(),
                    ));
                }
                let target = self.require(&target_id)?;
                // Undirected dedup at intake: either stored direction is
                // the same adjacency.
                if item.relates_to.iter().any(|e| e.target_id == target_id)
                    || target.relates_to.iter().any(|e| e.target_id == id)
                {
                    return Err(AgendaError::Transition(format!(
                        "{id} and {target_id} are already related"
                    )));
                }
                if item.relates_to.len() >= MAX_RELATES_TO_PER_ITEM {
                    return Err(AgendaError::Invalid(format!(
                        "more than {MAX_RELATES_TO_PER_ITEM} relations"
                    )));
                }
                Ok(AgendaOp::AddRelatesTo {
                    id,
                    target_id,
                    link_kind,
                })
            }
            AgendaCommand::RemoveRelatesTo {
                id,
                target_id,
                source: _,
            } => {
                let target_id = target_id.trim().to_string();
                let item = self.require(&id)?;
                // Resolve which side stores the link — callers name the
                // pair in either order; the op names the storing item.
                // The reverse probe reads the item map without requiring
                // it: a dangling target (partial/foreign logs) answers
                // "not related", never a spurious not-found.
                if item.relates_to.iter().any(|e| e.target_id == target_id) {
                    Ok(AgendaOp::RemoveRelatesTo { id, target_id })
                } else if self
                    .items
                    .get(&target_id)
                    .is_some_and(|t| t.relates_to.iter().any(|e| e.target_id == id))
                {
                    Ok(AgendaOp::RemoveRelatesTo {
                        id: target_id,
                        target_id: id,
                    })
                } else {
                    Err(AgendaError::NotFound(format!(
                        "{id} and {target_id} are not related"
                    )))
                }
            }
            AgendaCommand::AddRef {
                id,
                ref_type,
                locator,
                must_read,
                label,
                source: _,
            } => {
                // Any item status: attaching context to done/retired
                // history is legitimate bookkeeping (ruled, G1 call 4).
                let item = self.require(&id)?;
                let vref = validate_ref(ref_type, &locator, must_read, label)?;
                if item
                    .refs
                    .iter()
                    .any(|r| r.ref_type == vref.ref_type && r.locator == vref.locator)
                {
                    return Err(AgendaError::Transition(format!(
                        "{id} already carries this {} ref",
                        vref.ref_type.as_str()
                    )));
                }
                if item.refs.len() >= MAX_REFS_PER_ITEM {
                    return Err(AgendaError::Invalid(format!(
                        "more than {MAX_REFS_PER_ITEM} refs"
                    )));
                }
                Ok(AgendaOp::AddRef {
                    id,
                    ref_type: vref.ref_type,
                    locator: vref.locator,
                    digest: vref.digest,
                    must_read: vref.must_read,
                    label: vref.label,
                })
            }
            AgendaCommand::RemoveRef {
                id,
                ref_type,
                locator,
                source: _,
            } => {
                let item = self.require(&id)?;
                let locator = locator.trim().to_string();
                if !item
                    .refs
                    .iter()
                    .any(|r| r.ref_type == ref_type && r.locator == locator)
                {
                    return Err(AgendaError::NotFound(format!(
                        "no live {} ref matching {locator:?} on {id}",
                        ref_type.as_str()
                    )));
                }
                Ok(AgendaOp::RemoveRef {
                    id,
                    ref_type,
                    locator,
                })
            }
            AgendaCommand::ApproveEffect { id, digest } => {
                let item = self.require(&id)?;
                if item.status != AgendaStatus::Open {
                    return Err(AgendaError::Transition(format!("{id} is not open")));
                }
                let Some(effect) = item.effects.first() else {
                    return Err(AgendaError::NotFound(format!(
                        "{id} has no proposed scheduled session"
                    )));
                };
                // A withdrawn husk is fired-history rendering, not a
                // solicitation: approving it would resurrect bytes nobody
                // proposes. The lane back is an ordinary re-propose.
                if effect.withdrawn.is_some() {
                    return Err(AgendaError::Transition(format!(
                        "{id}'s proposal was withdrawn — propose a fresh manifest to \
                         schedule work on it"
                    )));
                }
                // Plain double-approve stays refused; the ONE exception is
                // the suspended standing effect (G3-pre), where re-approving
                // the unchanged digest is the ratified one-click re-arm
                // (the approve op resets the failure streak in the fold).
                if effect.approval.is_some() && !effect.suspended() {
                    return Err(AgendaError::Transition(format!(
                        "{id}'s scheduled session is already approved — revoke first to re-review"
                    )));
                }
                // The rider's binding rule: approval names exact bytes. A
                // stale digest means the manifest changed since review.
                if effect.digest != digest.trim() {
                    return Err(AgendaError::Invalid(format!(
                        "digest mismatch: the manifest was revised since it was reviewed \
                         (current digest {})",
                        effect.digest
                    )));
                }
                // Approve is the ARM gate: the same fireability check the
                // propose lane runs, against the daemon's state NOW —
                // approval can never arm a plan the fire path already
                // refuses (the class law: approve is never offered on an
                // unfireable manifest). This is also where a LEGACY
                // pin-less manifest meets the validator: its project
                // resolves through the unchanged fallback chain when the
                // daemon can, and refuses named (the edit prompt) when it
                // cannot. Check-only — an approval binds bytes and never
                // rewrites them, so nothing is recorded here.
                super::fireability::validate(
                    super::fireability::FireabilityCandidate::of_manifest(&effect.manifest),
                    item.provenance.session_id.as_deref(),
                    &self.spawn_ctx,
                    self.staleness_ms(),
                    now_ms,
                )
                .map_err(|refusal| AgendaError::Invalid(refusal.message()))?;
                Ok(AgendaOp::ApproveEffect {
                    id,
                    effect_id: effect.effect_id.clone(),
                    digest: effect.digest.clone(),
                })
            }
            AgendaCommand::RevokeEffect { id } => {
                let item = self.require(&id)?;
                let Some(effect) = item.effects.first() else {
                    return Err(AgendaError::NotFound(format!(
                        "{id} has no scheduled session"
                    )));
                };
                if effect.approval.is_none() {
                    return Err(AgendaError::Transition(format!(
                        "{id}'s scheduled session is not approved"
                    )));
                }
                Ok(AgendaOp::RevokeEffect {
                    id,
                    effect_id: effect.effect_id.clone(),
                })
            }
            AgendaCommand::WithdrawEffect { id, reason, .. } => {
                // No status gate on purpose: the live specimens are
                // COMPLETED items carrying inert unapproved revisions —
                // withdraw must reach them (revoke has no status gate
                // either). The actor gate is propose-class: not listed
                // in the handle's owner-surface set, mirroring
                // ProposeEffect exactly.
                let item = self.require(&id)?;
                let Some(effect) = item.effects.first() else {
                    return Err(AgendaError::NotFound(format!(
                        "{id} has no proposed scheduled session"
                    )));
                };
                if effect.approval.is_some() {
                    return Err(AgendaError::Transition(format!(
                        "{id}'s scheduled session is approved — withdrawing an approval \
                         is the owner's act: `intendant ctl agenda revoke-schedule {id}` \
                         or Revoke on the dashboard card"
                    )));
                }
                if effect.withdrawn.is_some() {
                    return Err(AgendaError::Transition(format!(
                        "{id}'s proposal is already withdrawn — propose a fresh manifest \
                         to schedule work on it"
                    )));
                }
                let reason = match reason.as_deref().map(str::trim) {
                    None | Some("") => None,
                    Some(reason) if reason.len() > MAX_BODY_BYTES => {
                        return Err(AgendaError::Invalid(format!(
                            "reason exceeds {MAX_BODY_BYTES} bytes"
                        )));
                    }
                    Some(reason) => Some(reason.to_string()),
                };
                Ok(AgendaOp::WithdrawEffect {
                    id,
                    effect_id: effect.effect_id.clone(),
                    reason,
                })
            }
        }
    }

    /// Daemon-internal occurrence write-back (scheduler only — no command
    /// twin exists, so no external surface reaches this). Attributed to
    /// the `daemon` actor kind (Track PR adopt-rider; older absent-actor
    /// lines stay as legacy history).
    pub(crate) fn record_occurrence(
        &mut self,
        write: OccurrenceWriteBack<'_>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        self.refresh_if_stale()?;
        self.require(write.item_id)?;
        let op = AgendaOp::RecordOccurrence {
            id: write.item_id.to_string(),
            effect_id: write.effect_id.to_string(),
            occurrence_id: write.occurrence_id.to_string(),
            state: write.state.to_string(),
            session_id: write.session_id,
            note: write.note.map(|n| n.chars().take(500).collect()),
        };
        self.append_op(op, Some(AgendaActor::daemon()), None, now_ms)
    }

    /// Daemon-internal ask-delivery write-back (the session supervisor's
    /// delivery arm only — no command twin, mirroring `record_occurrence`,
    /// so no external surface can forge delivery facts). Requires a
    /// current answer to annotate; the fold keeps the boolean on
    /// `answer.delivered` and the log keeps the receiving session as
    /// history.
    pub(crate) fn record_ask_delivery(
        &mut self,
        item_id: &str,
        delivered: bool,
        session_id: Option<String>,
        now_ms: u64,
    ) -> Result<AgendaItem, AgendaError> {
        self.refresh_if_stale()?;
        if self.require(item_id)?.answer.is_none() {
            return Err(AgendaError::Invalid(format!(
                "{item_id} has no current answer to mark"
            )));
        }
        let op = AgendaOp::RecordAskDelivery {
            id: item_id.to_string(),
            delivered,
            session_id,
        };
        self.append_op(op, Some(AgendaActor::daemon()), None, now_ms)
    }

    fn require(&self, id: &str) -> Result<&AgendaItem, AgendaError> {
        self.items
            .get(id)
            .ok_or_else(|| AgendaError::NotFound(id.to_string()))
    }

    /// Resolve a full id or unique prefix to the exact item id, for the
    /// WRITE intake: exact ids always win, a unique prefix resolves, an
    /// ambiguous one refuses by name, and the empty string resolves
    /// nothing. Mirrors the read path (`AgendaHandle::resolve_prefix`)
    /// and the ClearBlocker precedent — and like ClearBlocker, callers
    /// rewrite the COMMAND with the result before an op is appended, so
    /// the durable op (and every fold that replays it) carries the
    /// exact id.
    fn resolve_write_id(&self, needle: &str) -> Result<String, AgendaError> {
        if self.items.contains_key(needle) {
            return Ok(needle.to_string());
        }
        if needle.is_empty() {
            return Err(AgendaError::NotFound(needle.to_string()));
        }
        let mut matches = self.items.keys().filter(|key| key.starts_with(needle));
        match (matches.next(), matches.next()) {
            (Some(only), None) => Ok(only.clone()),
            (Some(_), Some(_)) => Err(AgendaError::Invalid(format!(
                "id prefix {needle:?} is ambiguous — use more characters"
            ))),
            _ => Err(AgendaError::NotFound(needle.to_string())),
        }
    }

    /// Resolve a REMOVAL command's target: the fold tolerates dangling
    /// targets (partial or foreign logs), and a dangling edge must stay
    /// removable, so the item map cannot be the sole refusal authority
    /// — but a prefix must still be unique across the stored edges AND
    /// the live ledger together, or a globally ambiguous spelling would
    /// silently pick the edge. An exact id (stored edge or live item)
    /// stays; a globally unique prefix expands; an ambiguous one
    /// refuses; no match stays verbatim so the validation arm answers
    /// in its own words.
    fn resolve_removal_target<'a>(
        &self,
        needle: &mut String,
        stored: impl Iterator<Item = &'a str>,
    ) -> Result<(), AgendaError> {
        let stored: Vec<&str> = stored.collect();
        // Exact ids always win, stored edge or live item alike — the
        // caller named the thing precisely.
        if stored.contains(&needle.as_str()) || self.items.contains_key(needle.as_str()) {
            return Ok(());
        }
        if !needle.is_empty() {
            // A prefix resolves against the stored edges AND the live
            // ledger together: a prefix matching one dangling edge but
            // also prefixing an unrelated live item is globally
            // ambiguous and refuses (round 40) — an edge-local
            // expansion would silently pick the edge.
            let mut matches: std::collections::BTreeSet<&str> = stored
                .iter()
                .copied()
                .filter(|target| target.starts_with(needle.as_str()))
                .collect();
            matches.extend(
                self.items
                    .keys()
                    .filter(|key| key.starts_with(needle.as_str()))
                    .map(String::as_str),
            );
            match matches.len() {
                0 => {}
                1 => {
                    *needle = matches.into_iter().next().expect("one match").to_string();
                }
                _ => {
                    return Err(AgendaError::Invalid(format!(
                        "target prefix {needle:?} is ambiguous — use more characters"
                    )))
                }
            }
        }
        Ok(())
    }

    /// Rewrite every item-id field of an incoming command to its exact
    /// resolved id (see [`Self::resolve_write_id`]). Exhaustive over the
    /// command set so a new op must decide its id fields here explicitly.
    /// `pub(crate)`: the handle calls it at the tenant edge too, for the
    /// verbs it pre-validates before this store's own intake (attest's
    /// journal binding, the start-now item lookup) — exact ids are
    /// fixpoints, so the double resolution is idempotent.
    pub(crate) fn resolve_command_ids(&self, cmd: &mut AgendaCommand) -> Result<(), AgendaError> {
        let resolve = |store: &Self, id: &mut String| -> Result<(), AgendaError> {
            *id = store.resolve_write_id(id)?;
            Ok(())
        };
        match cmd {
            AgendaCommand::Add { .. } | AgendaCommand::Ask { .. } | AgendaCommand::Stamp { .. } => {
            }
            AgendaCommand::Patch { id, .. }
            | AgendaCommand::Complete { id, .. }
            | AgendaCommand::Reopen { id, .. }
            | AgendaCommand::Retire { id, .. }
            | AgendaCommand::Answer { id, .. }
            | AgendaCommand::AcknowledgeAnswer { id, .. }
            | AgendaCommand::ProposeEffect { id, .. }
            | AgendaCommand::RequestOccurrence { id }
            | AgendaCommand::Annotate { id, .. }
            | AgendaCommand::PickUp { id, .. }
            | AgendaCommand::Attest { id, .. }
            | AgendaCommand::SetBlocker { id, .. }
            | AgendaCommand::ClearBlocker { id, .. }
            | AgendaCommand::ApproveEffect { id, .. }
            | AgendaCommand::RevokeEffect { id }
            | AgendaCommand::WithdrawEffect { id, .. }
            | AgendaCommand::StartNow { id, .. } => resolve(self, id)?,
            AgendaCommand::AddReliesOn { id, target_id, .. }
            | AgendaCommand::AddRelatesTo { id, target_id, .. } => {
                resolve(self, id)?;
                resolve(self, target_id)?;
            }
            AgendaCommand::RemoveReliesOn { id, target_id, .. } => {
                resolve(self, id)?;
                let stored = self.require(id)?;
                self.resolve_removal_target(
                    target_id,
                    stored.relies_on.iter().map(|e| e.target_id.as_str()),
                )?;
            }
            AgendaCommand::RemoveRelatesTo { id, target_id, .. } => {
                resolve(self, id)?;
                let stored = self.require(id)?;
                self.resolve_removal_target(
                    target_id,
                    stored.relates_to.iter().map(|e| e.target_id.as_str()),
                )?;
            }
            AgendaCommand::AddPartOf { id, parent_id, .. } => {
                resolve(self, id)?;
                resolve(self, parent_id)?;
            }
            AgendaCommand::RemovePartOf { id, parent_id, .. } => {
                resolve(self, id)?;
                // Empty parent = remove the current placement (resolved
                // in the validation arm) — not a prefix to expand.
                if !parent_id.is_empty() {
                    let stored = self.require(id)?;
                    self.resolve_removal_target(
                        parent_id,
                        stored.part_of.iter().map(|p| p.parent_id.as_str()),
                    )?;
                }
            }
            AgendaCommand::Place { id, under, .. } => {
                resolve(self, id)?;
                resolve(self, under)?;
            }
            AgendaCommand::AddRef { id, .. } | AgendaCommand::RemoveRef { id, .. } => {
                resolve(self, id)?;
            }
        }
        Ok(())
    }

    /// Mint the next item id: a fresh ULID, floored against the largest id
    /// ever seen so mint order equals id order even when the clock has not
    /// advanced past the previous mint (same-millisecond restarts, refolds
    /// of another instance's appends).
    fn mint_id(&mut self) -> Result<String, AgendaError> {
        let candidate = ulid::Ulid::new();
        let minted = match self.last_id {
            Some(prev) if candidate <= prev => prev
                .increment()
                .ok_or_else(|| AgendaError::Invalid("id space exhausted; retry".into()))?,
            _ => candidate,
        };
        self.last_id = Some(minted);
        Ok(minted.to_string())
    }

    #[cfg(test)]
    pub(crate) fn get(&self, id: &str) -> Option<&AgendaItem> {
        self.items.get(id)
    }

    /// All items, oldest first (ULID order). Retired items included —
    /// frontends filter; history stays reachable.
    pub(crate) fn snapshot(&self) -> Vec<AgendaItem> {
        self.items.values().cloned().collect()
    }

    pub(crate) fn counts(&self) -> AgendaCounts {
        counts(&self.items)
    }

    /// The fold's position in the op-log seq space — the same value
    /// [`Self::read_ops`] reports as `log_len` (0-based line slots, so
    /// this is also the seq the next append will occupy). Serving reads
    /// carry it; a client that has consumed every op below it is current.
    pub(crate) fn seq(&self) -> u64 {
        self.log_lines
    }

    /// The seq of the last op that folded into `id`, if any op has.
    pub(crate) fn item_seq(&self, id: &str) -> Option<u64> {
        self.item_seqs.get(id).copied()
    }

    /// The boot-fold gauge recorded at [`Self::open`] (design gate Q9).
    pub(crate) fn boot_fold_vital(&self) -> AgendaFoldVital {
        self.boot_fold
    }

    /// One page of the raw op log (read-only; `GET /api/agenda/ops`).
    ///
    /// `since` is a 0-based line cursor into `agenda.jsonl`. The log is
    /// append-only — the daemon never truncates or rewrites it — so a
    /// line index is a stable sequence number: line N today is line N
    /// forever, and a cursor survives restarts and refolds. (External
    /// tampering that shrinks the file surfaces as `log_len` dropping
    /// below the cursor.)
    ///
    /// The fold's forward-compatibility rule extends to reads: a line
    /// whose op vocabulary this build does not fold (`op.type` outside
    /// [`KNOWN_OPS`], a newer line version) is still served VERBATIM,
    /// marked `known:false` — an older server never HIDES history it
    /// cannot parse, just as an older binary never destroys history it
    /// cannot read. A line that is not JSON at all (crash-torn tail,
    /// hand edit) is served as
    /// `{"seq":N,"known":false,"unparseable":true,"raw":"<line>"}`.
    ///
    /// `item` filters to lines whose `op.id` equals it; lines carrying
    /// no `op.id` (unparseable lines, foreign envelopes) are excluded
    /// under the filter — they reference no item. `limit` is clamped to
    /// [1, [`AGENDA_OPS_MAX_LIMIT`]]. Whitespace-only lines keep their
    /// seq slot but are never served (fold parity: they are padding,
    /// not history).
    ///
    /// Torn reads: the caller ([`super::AgendaHandle`]) holds the same
    /// store lock every append completes under (`write_all` + flush
    /// before release), so an in-process line can never be observed
    /// half-written; cross-process appends are whole-line `O_APPEND`
    /// writes — exactly the exposure [`Self::refresh_if_stale`]'s own
    /// read path already carries.
    pub(crate) fn read_ops(
        &mut self,
        since: u64,
        item: Option<&str>,
        limit: usize,
    ) -> std::io::Result<AgendaOpsPage> {
        // Converge with disk first (terminates a foreign torn tail and
        // refreshes the fold), like every other read through the handle.
        self.refresh_if_stale()?;
        let limit = limit.clamp(1, AGENDA_OPS_MAX_LIMIT);
        let bytes = match std::fs::read(&self.log_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut ops: Vec<serde_json::Value> = Vec::new();
        let mut log_len = 0u64;
        // The first seq the scan did not consume; log_len unless the
        // page filled mid-log.
        let mut next_since: Option<u64> = None;
        for (index, raw_line) in text.lines().enumerate() {
            let seq = index as u64;
            log_len = seq + 1;
            if next_since.is_some() || seq < since {
                continue;
            }
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let entry = match serde_json::from_str::<serde_json::Value>(line) {
                Ok(value) => {
                    if let Some(want) = item {
                        let referenced = value
                            .get("op")
                            .and_then(|op| op.get("id"))
                            .and_then(serde_json::Value::as_str);
                        if referenced != Some(want) {
                            continue;
                        }
                    }
                    let known = value
                        .get("op")
                        .and_then(|op| op.get("type"))
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|tag| KNOWN_OPS.contains(&tag));
                    serde_json::json!({ "seq": seq, "known": known, "op": value })
                }
                Err(_) => {
                    if item.is_some() {
                        continue; // no op.id — excluded under the filter
                    }
                    serde_json::json!({
                        "seq": seq,
                        "known": false,
                        "unparseable": true,
                        "raw": line,
                    })
                }
            };
            ops.push(entry);
            if ops.len() >= limit {
                next_since = Some(seq + 1);
            }
        }
        Ok(AgendaOpsPage {
            ops,
            next_since: next_since.unwrap_or(log_len),
            log_len,
            filtered: item.is_some(),
        })
    }

    #[cfg(test)]
    pub(crate) fn ops(&self) -> u64 {
        self.ops
    }

    pub(crate) fn skipped_lines(&self) -> u64 {
        self.skipped_lines
    }

    #[cfg(test)]
    pub(crate) fn log_path(&self) -> &Path {
        &self.log_path
    }

    #[cfg(test)]
    pub(crate) fn force_last_id_for_tests(&mut self, id: &str) {
        self.last_id = ulid::Ulid::from_string(id).ok();
    }
}

/// The largest item id in the fold, as the mint floor. BTreeMap keys are
/// canonical ULID strings, whose lexicographic max is the numeric max.
fn max_item_id(items: &BTreeMap<String, AgendaItem>) -> Option<ulid::Ulid> {
    items
        .last_key_value()
        .and_then(|(id, _)| ulid::Ulid::from_string(id).ok())
}

/// Two-phase line parse: shape-check the envelope before the typed parse so
/// forward-compatible skips (newer version, unknown op vocabulary) are
/// distinguished from corruption.
fn parse_record(line: &str) -> Result<AgendaOpRecord, String> {
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|err| format!("not JSON: {err}"))?;
    let version = value.get("v").and_then(serde_json::Value::as_u64);
    match version {
        Some(v) if v > u64::from(AGENDA_LOG_VERSION) => {
            return Err(format!("line version {v} is newer than this build"));
        }
        Some(_) => {}
        None => return Err("missing version".into()),
    }
    let op_type = value
        .get("op")
        .and_then(|op| op.get("type"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing op.type".to_string())?
        .to_string();
    if !KNOWN_OPS.contains(&op_type.as_str()) {
        return Err(format!("unknown op type {op_type:?}"));
    }
    serde_json::from_value(value).map_err(|err| format!("malformed {op_type} op: {err}"))
}

/// The ruled blocker-id shape (F2 vocabulary):
/// `"bk-" + first 12 hex of sha256("agenda-blocker\0" item "\0" criterion
/// "\0" at_ms)`. Minted once at intake and recorded in the op — replay
/// never mints (§7 purity, same discipline as `effect_id`).
fn mint_blocker_id(item_id: &str, criterion: &str, at_ms: u64) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"agenda-blocker\0");
    hasher.update(item_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(criterion.as_bytes());
    hasher.update(b"\0");
    hasher.update(at_ms.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(15);
    hex.push_str("bk-");
    for byte in digest.iter().take(6) {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The self-described `--source` label: trimmed, bounded, present-or-absent
/// — an empty label is a caller mistake, not "no label".
fn validate_source(source: Option<String>) -> Result<Option<String>, AgendaError> {
    let Some(source) = source else {
        return Ok(None);
    };
    let source = source.trim();
    if source.is_empty() {
        return Err(AgendaError::Invalid(
            "source label must not be empty — omit it instead".into(),
        ));
    }
    if source.chars().count() > MAX_SOURCE_CHARS {
        return Err(AgendaError::Invalid(format!(
            "source label exceeds {MAX_SOURCE_CHARS} characters"
        )));
    }
    Ok(Some(source.to_string()))
}

/// Trigger intake validation (Track T, T0 ruling 1): the match predicate
/// is tags ∧ kind ONLY, with 1..=[`TRIGGER_MATCH_TAGS_MAX`] non-empty
/// tags — a tag-less trigger would match every new item of its kind
/// (kind-only matching is a future price-tagged ruling, not a default).
fn validate_trigger(trigger: &super::types::TriggerSpec) -> Result<(), AgendaError> {
    match trigger {
        super::types::TriggerSpec::OnUnblock => Ok(()),
        super::types::TriggerSpec::OnItemMatch { tags, .. } => {
            if tags.is_empty() {
                return Err(AgendaError::Invalid(
                    "on_item_match requires at least one tag (kind-only matching is a \
                     future ruling)"
                        .into(),
                ));
            }
            if tags.len() > TRIGGER_MATCH_TAGS_MAX {
                return Err(AgendaError::Invalid(format!(
                    "on_item_match accepts at most {TRIGGER_MATCH_TAGS_MAX} tags"
                )));
            }
            for tag in tags {
                if tag.trim().is_empty() {
                    return Err(AgendaError::Invalid(
                        "on_item_match tags must not be empty".into(),
                    ));
                }
                if tag.chars().count() > MAX_TAG_CHARS {
                    return Err(AgendaError::Invalid(format!(
                        "on_item_match tag exceeds {MAX_TAG_CHARS} characters"
                    )));
                }
            }
            Ok(())
        }
    }
}

/// The `stamp` command's fields, destructured once for the two entry
/// points (`apply_command`'s arm and `apply_stamp_command`).
struct StampFields {
    definition: String,
    project_root: Option<String>,
    fire_at_ms: Option<u64>,
    every_ms: Option<u64>,
    suspend_after: Option<u32>,
    agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
    annotations: Vec<String>,
}

impl StampFields {
    fn from_command(cmd: AgendaCommand) -> Result<Self, AgendaError> {
        let AgendaCommand::Stamp {
            definition,
            project_root,
            fire_at_ms,
            every_ms,
            suspend_after,
            agent_config,
            annotations,
            source: _,
        } = cmd
        else {
            return Err(AgendaError::Invalid(
                "internal: stamp entry requires a stamp command".into(),
            ));
        };
        Ok(Self {
            definition,
            project_root,
            fire_at_ms,
            every_ms,
            suspend_after,
            agent_config,
            annotations,
        })
    }
}

/// One stamped node: its parked item (post-propose fold state, carrying
/// the effect) plus the digest the approval sheet binds. Serialized by
/// the `api_agenda_stamp` wire response.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct StampedNode {
    pub(crate) node_id: String,
    pub(crate) title: String,
    pub(crate) digest: String,
    pub(crate) item: AgendaItem,
}

/// A whole stamped instance — what the stamp lane returns to the
/// approval sheet: ordinary items and effects only (no workflow-level
/// object exists; this is a response shape, not state). Serialized by
/// the `api_agenda_stamp` wire response.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct AgendaStampOutcome {
    pub(crate) definition: String,
    pub(crate) title: String,
    pub(crate) provenance: &'static str,
    pub(crate) locator: String,
    pub(crate) sha256: String,
    pub(crate) hub: Option<AgendaItem>,
    pub(crate) nodes: Vec<StampedNode>,
}

impl AgendaStampOutcome {
    /// The single-item face of the graph: the hub for workflows, the
    /// action's one item otherwise (`apply_command`'s return shape).
    pub(crate) fn primary(&self) -> &AgendaItem {
        self.hub.as_ref().unwrap_or_else(|| &self.nodes[0].item)
    }
}

/// One ref spec after intake validation: locator normalized, file digest
/// minted (recorded in the op — replay never hashes).
struct ValidatedRef {
    ref_type: AgendaRefType,
    locator: String,
    digest: Option<String>,
    must_read: bool,
    label: Option<String>,
}

/// Validate a park's whole ref-sugar batch (`add`/`ask`): count cap,
/// per-spec [`validate_ref`], and the in-park duplicate check — the
/// all-or-nothing front half both parking commands share.
fn validate_park_refs(
    refs: Vec<super::types::AgendaRefSpec>,
) -> Result<Vec<ValidatedRef>, AgendaError> {
    if refs.len() > MAX_REFS_PER_ITEM {
        return Err(AgendaError::Invalid(format!(
            "more than {MAX_REFS_PER_ITEM} refs"
        )));
    }
    let mut validated: Vec<ValidatedRef> = Vec::with_capacity(refs.len());
    for spec in refs {
        let vref = validate_ref(spec.ref_type, &spec.locator, spec.must_read, spec.label)?;
        if validated
            .iter()
            .any(|v| v.ref_type == vref.ref_type && v.locator == vref.locator)
        {
            return Err(AgendaError::Invalid(format!(
                "duplicate {} ref {:?} in one park",
                vref.ref_type.as_str(),
                vref.locator
            )));
        }
        validated.push(vref);
    }
    Ok(validated)
}

/// Re-anchor a path inside a LIVE linked git worktree to the main
/// checkout (worktree landing normalization). Linked worktrees carry a
/// `.git` FILE whose `gitdir:` line names `<main>/.git/worktrees/<name>`
/// — a pure filesystem parse, no git invocation. Returns the same
/// relative path re-rooted at the main checkout; `None` when the path
/// is not inside a linked worktree or the marker does not parse
/// (callers keep the verbatim path). Existence at the landing is the
/// caller's policy.
fn worktree_landed_path(path: &Path) -> Option<PathBuf> {
    let mut probe = Some(path);
    let wt_root = loop {
        let dir = probe?;
        if dir.join(".git").is_file() {
            break dir;
        }
        probe = dir.parent();
    };
    let marker = std::fs::read_to_string(wt_root.join(".git")).ok()?;
    let gitdir = marker.lines().next()?.strip_prefix("gitdir:")?.trim();
    let gitdir = if Path::new(gitdir).is_absolute() {
        PathBuf::from(gitdir)
    } else {
        wt_root.join(gitdir)
    };
    // <main>/.git/worktrees/<name> → <main>; any other shape is not a
    // normal checkout's linked worktree — keep verbatim.
    let worktrees = gitdir.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None;
    }
    let dot_git = worktrees.parent()?;
    if dot_git.file_name()? != ".git" {
        return None;
    }
    let main_root = dot_git.parent()?;
    let rel = path.strip_prefix(wt_root).ok()?;
    if rel.as_os_str().is_empty() {
        Some(main_root.to_path_buf())
    } else {
        Some(main_root.join(rel))
    }
}

/// Validate one typed-ref spec (G1). Per-type locator rules with named
/// rejections; file refs must exist, be regular files within the digest
/// bound, and are hashed HERE — attach-time truth, recorded in the op.
/// Dir refs must exist and stay digestless pointers. File/dir paths
/// inside a live linked worktree re-anchor to the main checkout when
/// the target already exists there ([`worktree_landed_path`]):
/// worktree paths die at merge cleanup, and the durable identity of
/// touched territory is where it landed — work not yet landed keeps
/// its verbatim path and decays honestly.
fn validate_ref(
    ref_type: AgendaRefType,
    locator: &str,
    must_read: bool,
    label: Option<String>,
) -> Result<ValidatedRef, AgendaError> {
    let locator = locator.trim();
    if locator.is_empty() {
        return Err(AgendaError::Invalid("ref locator must not be empty".into()));
    }
    // Dir refs: trailing slashes are display sugar — store the one
    // slashless spelling so `(type, locator)` addressing cannot mint two
    // addresses for one directory.
    let mut locator: String = if ref_type == AgendaRefType::Dir {
        let trimmed = locator.trim_end_matches('/');
        if trimmed.is_empty() { "/" } else { trimmed }.to_string()
    } else {
        locator.to_string()
    };
    let label = match label {
        None => None,
        Some(label) => {
            let label = label.trim();
            if label.is_empty() {
                return Err(AgendaError::Invalid(
                    "ref label must not be empty — omit it instead".into(),
                ));
            }
            if label.chars().count() > MAX_REF_LABEL_CHARS {
                return Err(AgendaError::Invalid(format!(
                    "ref label exceeds {MAX_REF_LABEL_CHARS} characters"
                )));
            }
            Some(label.to_string())
        }
    };
    let digest = match ref_type {
        AgendaRefType::File => {
            if locator.chars().count() > MAX_REF_FILE_LOCATOR_CHARS {
                return Err(AgendaError::Invalid(format!(
                    "file ref path exceeds {MAX_REF_FILE_LOCATOR_CHARS} characters"
                )));
            }
            let path = Path::new(&locator);
            if !path.is_absolute() {
                return Err(AgendaError::Invalid(
                    "file ref path must be absolute".into(),
                ));
            }
            // Worktree landing normalization: the digest below then
            // records the LANDED file's bytes — the ref points there.
            let landed = worktree_landed_path(path).filter(|p| p.is_file());
            if let Some(landed) = landed {
                locator = landed.to_string_lossy().into_owned();
            }
            let path = Path::new(&locator);
            let meta = std::fs::metadata(path).map_err(|err| {
                AgendaError::Invalid(format!(
                    "cannot attach a file ref: {locator} is not readable ({err})"
                ))
            })?;
            if !meta.is_file() {
                return Err(AgendaError::Invalid(format!(
                    "cannot attach a file ref: {locator} is not a regular file"
                )));
            }
            if meta.len() > MAX_REF_FILE_HASH_BYTES {
                return Err(AgendaError::Invalid(format!(
                    "cannot attach a file ref: {locator} exceeds \
                     {MAX_REF_FILE_HASH_BYTES} bytes — refs point at working \
                     artifacts, not archives"
                )));
            }
            Some(digest_file(path).map_err(|err| {
                AgendaError::Invalid(format!("cannot digest file ref {locator}: {err}"))
            })?)
        }
        AgendaRefType::Dir => {
            if locator.chars().count() > MAX_REF_FILE_LOCATOR_CHARS {
                return Err(AgendaError::Invalid(format!(
                    "dir ref path exceeds {MAX_REF_FILE_LOCATOR_CHARS} characters"
                )));
            }
            let path = Path::new(&locator);
            if !path.is_absolute() {
                return Err(AgendaError::Invalid("dir ref path must be absolute".into()));
            }
            // Worktree landing normalization (digestless twin of the
            // file arm's).
            let landed = worktree_landed_path(path).filter(|p| p.is_dir());
            if let Some(landed) = landed {
                locator = landed.to_string_lossy().into_owned();
            }
            let path = Path::new(&locator);
            let meta = std::fs::metadata(path).map_err(|err| {
                AgendaError::Invalid(format!(
                    "cannot attach a dir ref: {locator} is not readable ({err})"
                ))
            })?;
            if !meta.is_dir() {
                return Err(AgendaError::Invalid(format!(
                    "cannot attach a dir ref: {locator} is not a directory \
                     (attach a file ref instead)"
                )));
            }
            // Deliberately digestless: a directory has no attach-time
            // byte identity without a priced tree-hash scheme (future
            // vocabulary); presence is its only honest drift signal.
            None
        }
        AgendaRefType::Memory | AgendaRefType::Session => {
            if locator.chars().count() > MAX_REF_ID_LOCATOR_CHARS {
                return Err(AgendaError::Invalid(format!(
                    "{} ref locator exceeds {MAX_REF_ID_LOCATOR_CHARS} characters",
                    ref_type.as_str()
                )));
            }
            None
        }
        AgendaRefType::Url => {
            if locator.chars().count() > MAX_REF_URL_LOCATOR_CHARS {
                return Err(AgendaError::Invalid(format!(
                    "url ref exceeds {MAX_REF_URL_LOCATOR_CHARS} characters"
                )));
            }
            if !locator.starts_with("http://") && !locator.starts_with("https://") {
                return Err(AgendaError::Invalid(
                    "url ref must start with http:// or https://".into(),
                ));
            }
            None
        }
    };
    Ok(ValidatedRef {
        ref_type,
        locator,
        digest,
        must_read,
        label,
    })
}

/// Expand-time drift judgment of one file ref against its recorded attach
/// digest (G1): `missing` (unreadable or not a regular file), `changed`,
/// or `unchanged`. A file grown past the digest bound is `changed` by size
/// alone — attach only ever recorded digests of files within the bound.
/// Presentation only: never stored, never a DTO field; callers invoke it
/// on detail expand, never on list render.
pub(crate) fn file_ref_drift(locator: &str, attach_digest: &str) -> &'static str {
    path_ref_drift(Path::new(locator), attach_digest)
}

/// Track AO attestation-ref drift: the same expand-time honesty check
/// as [`file_ref_drift`], for `BindingRef`-grammar locators
/// (`file:<absolute path>`). Verify-only — the pin is re-hashed on
/// demand; nothing is sealed and nothing is stored (Q3/OPEN-3).
pub(crate) fn attestation_ref_drift(locator: &str, attest_sha256: &str) -> &'static str {
    match binding_ref_path(locator) {
        Ok(path) => path_ref_drift(path, attest_sha256),
        Err(_) => "missing",
    }
}

fn path_ref_drift(path: &Path, attach_digest: &str) -> &'static str {
    let Ok(meta) = std::fs::metadata(path) else {
        return "missing";
    };
    if !meta.is_file() {
        return "missing";
    }
    if meta.len() > MAX_REF_FILE_HASH_BYTES {
        return "changed";
    }
    match digest_file(path) {
        Ok(digest) if digest == attach_digest => "unchanged",
        Ok(_) => "changed",
        Err(_) => "missing",
    }
}

/// One manifest binding ref's live state against its sealed pin
/// (Track AW §2.4): [`file_ref_drift`]'s expand-time judgment extended
/// with the live hash and mtime the Review-&-adopt gesture needs to
/// restate a fresh pin. Presentation only, exactly like the G1 twin —
/// never stored, computed on detail expand, and nothing served here is
/// authority: the propose intake re-verifies every restated pin against
/// the daemon's own read.
pub(crate) struct BindingRefLiveState {
    pub(crate) status: &'static str,
    pub(crate) live_sha256: Option<String>,
    pub(crate) live_mtime_ms: Option<u64>,
}

pub(crate) fn binding_ref_drift(locator: &str, pin: &str) -> BindingRefLiveState {
    let missing = || BindingRefLiveState {
        status: "missing",
        live_sha256: None,
        live_mtime_ms: None,
    };
    let Ok(path) = binding_ref_path(locator) else {
        return missing();
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return missing();
    };
    if !meta.is_file() {
        return missing();
    }
    let live_mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    if meta.len() > MAX_REF_FILE_HASH_BYTES {
        // Grown past the hash bound: pins only ever seal files within it,
        // so the live file is `changed` by size alone — and unpinnable.
        return BindingRefLiveState {
            status: "changed",
            live_sha256: None,
            live_mtime_ms,
        };
    }
    match digest_file(path) {
        Ok(live) => BindingRefLiveState {
            status: if live == pin { "unchanged" } else { "changed" },
            live_sha256: Some(live),
            live_mtime_ms,
        },
        Err(_) => missing(),
    }
}

/// Full sha256 of a file's bytes as lowercase hex, streamed in bounded
/// chunks. Shared by attach-time intake and the expand-time drift check.
pub(crate) fn digest_file(path: &Path) -> std::io::Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest.iter() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Parse a binding-ref locator (sealed refs). v1 grammar: `file:` + an
/// absolute path, bounded like G1 file refs. Every other scheme is
/// future vocabulary — refused by name so a `body:`/`git:` propose fails
/// loudly today instead of sealing garbage.
pub(crate) fn binding_ref_path(locator: &str) -> Result<&Path, String> {
    let Some(raw) = locator.strip_prefix(BINDING_REF_FILE_SCHEME) else {
        return Err(format!(
            "binding ref locator {locator:?} must use the \
             {BINDING_REF_FILE_SCHEME}<absolute path> scheme — v1 seals files only \
             (body:/git: forms are future vocabulary)"
        ));
    };
    if locator.chars().count() > MAX_REF_FILE_LOCATOR_CHARS {
        return Err(format!(
            "binding ref path exceeds {MAX_REF_FILE_LOCATOR_CHARS} characters"
        ));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(format!(
            "binding ref {locator:?} must carry an absolute path"
        ));
    }
    Ok(path)
}

/// Intake validation of proposed binding refs (sealed refs): locator
/// grammar, pin shape, and the caller-stated sha256 verified against the
/// daemon's OWN read of the live bytes — a pin this read already
/// contradicts would only park a manifest whose every firing refuses,
/// so the contradiction is named at review time (the project_root
/// precedent). The verified bytes are sealed into the snapshot store in
/// the same act (single read: the bytes hashed ARE the bytes preserved —
/// no re-read window). Pins normalize to lowercase hex; the returned
/// refs are what the digest-bound manifest records.
///
/// `carried` is the current manifest's refs when this propose revises an
/// existing effect: a `{locator, sha256}` pair restated verbatim from it
/// verifies against the sealed snapshot instead of the live file, so an
/// edit that never touched the ref is not refused for live drift the
/// sealed store already absorbs. Changing a pin — new locator or new
/// hash — always takes the live-verify + seal path (re-sealing content
/// stays the explicit ceremony).
fn validate_binding_refs(
    refs: Vec<BindingRef>,
    carried: &[BindingRef],
    agenda_dir: &Path,
) -> Result<Vec<BindingRef>, AgendaError> {
    if refs.len() > MAX_BINDING_REFS_PER_MANIFEST {
        return Err(AgendaError::Invalid(format!(
            "a manifest seals at most {MAX_BINDING_REFS_PER_MANIFEST} binding refs"
        )));
    }
    let mut validated: Vec<BindingRef> = Vec::with_capacity(refs.len());
    for BindingRef { locator, sha256 } in refs {
        if validated.iter().any(|seen| seen.locator == locator) {
            return Err(AgendaError::Invalid(format!(
                "binding ref {locator} is listed twice"
            )));
        }
        // A pin carried verbatim from the current manifest (same
        // locator, same hash — a re-propose that never touched the ref)
        // verifies against the SEALED snapshot, not the live file: the
        // approved bytes are already preserved, and live drift since
        // sealing is a rider note at fire time, never a reason to
        // refuse an edit of the fields around the ref. The snapshot
        // check heals a missing blob from a still-matching live file
        // and refuses corrupt/unreconstructable ones by name.
        let sha_norm = sha256.to_ascii_lowercase();
        if carried
            .iter()
            .any(|prior| prior.locator == locator && prior.sha256 == sha_norm)
        {
            let binding_ref = BindingRef {
                locator,
                sha256: sha_norm,
            };
            super::sealed_blobs::verify_sealed_binding_ref(agenda_dir, &binding_ref)
                .map_err(AgendaError::Invalid)?;
            validated.push(binding_ref);
            continue;
        }
        let (binding_ref, bytes) = verify_stated_ref(locator, sha256, "binding ref")?;
        // Seal failure refuses the propose: a manifest whose snapshot
        // never existed would refuse every firing — fail closed at the
        // ceremony, not at 3am.
        super::sealed_blobs::seal_content(agenda_dir, &binding_ref.sha256, &bytes).map_err(
            |err| {
                AgendaError::Io(std::io::Error::new(
                    err.kind(),
                    format!("sealing binding ref {}: {err}", binding_ref.locator),
                ))
            },
        )?;
        validated.push(binding_ref);
    }
    Ok(validated)
}

/// One caller-stated `{locator, sha256}` pin verified against the
/// daemon's OWN read: v1 grammar (`file:` + 64-hex, normalized
/// lowercase), a regular file under the hash rail, live bytes hashing
/// exactly to the stated pin. Returns the normalized ref WITH the bytes
/// this read hashed — the propose lane seals exactly those bytes
/// (single read: the bytes hashed ARE the bytes preserved, no re-read
/// window); verify-only lanes (attest — Track AO OPEN-3) drop them.
/// `what` names the lane in refusals ("binding ref" / "attestation
/// ref"), which R5 requires named, never silent.
fn verify_stated_ref(
    locator: String,
    sha256: String,
    what: &str,
) -> Result<(BindingRef, Vec<u8>), AgendaError> {
    let path = binding_ref_path(&locator).map_err(AgendaError::Invalid)?;
    let sha256 = sha256.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AgendaError::Invalid(format!(
            "{what} {locator}: sha256 must be 64 hex characters"
        )));
    }
    let meta = std::fs::metadata(path)
        .map_err(|err| AgendaError::Invalid(format!("{what} {locator} is not readable ({err})")))?;
    if !meta.is_file() {
        return Err(AgendaError::Invalid(format!(
            "{what} {locator} is not a regular file"
        )));
    }
    if meta.len() > MAX_REF_FILE_HASH_BYTES {
        return Err(AgendaError::Invalid(format!(
            "{what} {locator} exceeds {MAX_REF_FILE_HASH_BYTES} bytes — \
             refs point at working artifacts, not archives"
        )));
    }
    let bytes = std::fs::read(path)
        .map_err(|err| AgendaError::Invalid(format!("cannot read {what} {locator}: {err}")))?;
    let live = super::sealed_blobs::digest_bytes(&bytes);
    if live != sha256 {
        return Err(AgendaError::Invalid(format!(
            "{what} {locator}: the stated pin {sha256} does not match the \
             live content ({live}) — re-read the file and restate the pin"
        )));
    }
    Ok((BindingRef { locator, sha256 }, bytes))
}

/// Attestation refs (Track AO, Q2 check 3 + OPEN-3): the ≤
/// [`MAX_ATTESTATION_REFS`] rail, `BindingRef`'s v1 grammar, and the
/// stated pin verified against the daemon's own read — an attestation
/// citing bytes that do not hash as claimed is refused as malformed.
/// VERIFY-ONLY: pointer + pin, nothing sealed — the sealed store stays
/// the ceremony for owner-approved binding content, and render-time
/// drift chips tell the truth later.
fn validate_attestation_refs(refs: Vec<BindingRef>) -> Result<Vec<BindingRef>, AgendaError> {
    if refs.len() > MAX_ATTESTATION_REFS {
        return Err(AgendaError::Invalid(format!(
            "an attest carries at most {MAX_ATTESTATION_REFS} refs — write the handoff \
             into one durable file and ref that"
        )));
    }
    let mut validated: Vec<BindingRef> = Vec::with_capacity(refs.len());
    for BindingRef { locator, sha256 } in refs {
        if validated.iter().any(|seen| seen.locator == locator) {
            return Err(AgendaError::Invalid(format!(
                "attestation ref {locator} is listed twice"
            )));
        }
        let (verified, _bytes) = verify_stated_ref(locator, sha256, "attestation ref")?;
        validated.push(verified);
    }
    Ok(validated)
}

fn validate_title(title: &str) -> Result<String, AgendaError> {
    let title = title.trim();
    if title.is_empty() {
        return Err(AgendaError::Invalid("title must not be empty".into()));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(AgendaError::Invalid(format!(
            "title exceeds {MAX_TITLE_CHARS} characters"
        )));
    }
    Ok(title.to_string())
}

fn validate_body(body: String) -> Result<String, AgendaError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(AgendaError::Invalid(format!(
            "body exceeds {MAX_BODY_BYTES} bytes"
        )));
    }
    Ok(body)
}

fn validate_answer(text: &str) -> Result<String, AgendaError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(AgendaError::Invalid("answer must not be empty".into()));
    }
    if text.len() > MAX_BODY_BYTES {
        return Err(AgendaError::Invalid(format!(
            "answer exceeds {MAX_BODY_BYTES} bytes"
        )));
    }
    Ok(text.to_string())
}

/// Trim, drop duplicates (first occurrence wins), reject empties and
/// oversizes. Case is preserved — tags are the owner's vocabulary.
fn validate_tags(tags: Vec<String>) -> Result<Vec<String>, AgendaError> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() {
            return Err(AgendaError::Invalid("tags must not be empty".into()));
        }
        if tag.chars().count() > MAX_TAG_CHARS {
            return Err(AgendaError::Invalid(format!(
                "tag exceeds {MAX_TAG_CHARS} characters"
            )));
        }
        if !out.iter().any(|existing| existing == tag) {
            out.push(tag.to_string());
        }
    }
    if out.len() > MAX_TAGS {
        return Err(AgendaError::Invalid(format!("more than {MAX_TAGS} tags")));
    }
    Ok(out)
}
