//! Message kind (Track C, C1): the `messages/<writer>/` async mail
//! lane. A writer leaves bounded, TTL'd notes for the space (or a
//! named recipient); readers poll. Delivery is best-effort liveness
//! data — never an instruction channel: bodies are DATA the reader
//! weighs, and expiry is advisory until GC removes the file. The
//! `daemon` writer name is reserved for the daemon's own lanes
//! (C2 radar notes); plain writers are refused it here — on write AND
//! on delete (GC's direct sweep is the daemon lane's only cleanup).
//! Consumers: GC (scan), the C2 radar (budgeted scan + radar notes),
//! and the C3 keyless CLI (`cli.rs` — write/read/delete).

use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};

use super::scan::{
    self, DefensiveRead, LivenessScan, ReadBudget, ScanReject, REJECT_FOREIGN_ENTRY,
    REJECT_READ_BUDGET,
};
use super::{io_err, restrict_dir_modes, sanitize_key, CoordinationError};

pub(crate) const KIND_MESSAGE: &str = "message";
pub(crate) const KIND_RADAR_NOTE: &str = "radar-note";
/// Both kinds a `messages/` scan accepts.
const MESSAGE_KINDS: &[&str] = &[KIND_MESSAGE, KIND_RADAR_NOTE];
/// Live-message cap per writer dir (write-side rule 6).
pub(crate) const MAX_MESSAGES_PER_WRITER: usize = 64;
/// Writer-dir cap per space — more is corruption-grade.
pub(crate) const MAX_WRITER_DIRS: usize = 128;
pub(crate) const MESSAGE_TTL_DEFAULT_S: u32 = 86_400;
pub(crate) const MESSAGE_TTL_MIN_S: u32 = 60;
pub(crate) const MESSAGE_TTL_MAX_S: u32 = 604_800;
/// Reserved for the daemon's C2 lanes.
pub(crate) const RESERVED_DAEMON_WRITER: &str = "daemon";
/// Radar-note spam guard (the §2.8 cooldown precedent applied to the
/// bus lane): at most one radar note lands on a recipient per window,
/// on top of the per-overlap-set dedup by note id.
pub(crate) const RADAR_NOTE_COOLDOWN_MS: u64 = 10 * 60 * 1000;
/// Overlap paths listed in one radar-note body; the remainder is
/// counted in the note's fixed template line (bounds are write-side
/// too — rule 6 — and the §1.5 dirty-cap spirit applies here).
pub(crate) const RADAR_NOTE_MAX_PATHS: usize = 64;

/// Frontmatter-only view (listing/radar); `body` costs a `read`.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct MessageMeta {
    pub id: String,
    pub writer: String,
    pub kind: String,
    pub to: Option<String>,
    pub created_ms: u64,
    pub ttl_s: u32,
    pub expired: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct Message {
    #[serde(flatten)]
    pub meta: MessageMeta,
    pub body: String,
}

pub(crate) struct MessageInput<'a> {
    pub to: Option<&'a str>,
    pub ttl_s: Option<u32>,
    pub body: &'a str,
}

/// Input for [`MessageSpace::write_radar_note`] — every field is a
/// machine value the writer re-validates (§2.3): grammar ids, the
/// closed source flags, a u32 PR number, repo-relative paths.
pub(crate) struct RadarNoteInput<'a> {
    /// The flagged party this note is addressed to (`to:`).
    pub to: &'a str,
    /// All flagged parties (`parties:`), recipient included.
    pub parties: &'a [&'a str],
    /// Overlap evidence: declared working sets / observed git status.
    pub declared: bool,
    pub git: bool,
    /// Open-PR overlap, when the counterpart is a PR's file set.
    pub pr: Option<u32>,
    /// The overlapping repo-relative paths (full parse grammar, not
    /// the renderer's display bound — the note body is exact).
    pub paths: &'a [String],
    pub ttl_s: Option<u32>,
}

/// The `messages/` store for one coordination space (resolved dir in,
/// like `DeclarationSpace`).
pub(crate) struct MessageSpace {
    dir: PathBuf,
    space: String,
}

impl MessageSpace {
    pub(crate) fn open(space_dir: &Path, space: &str) -> Result<Self, CoordinationError> {
        let dir = space_dir.join("messages");
        std::fs::create_dir_all(&dir).map_err(io_err)?;
        restrict_dir_modes(&dir)?;
        Ok(MessageSpace {
            dir,
            space: space.to_string(),
        })
    }

    /// Read/delete-side handle: no directory creation. The keyless CLI
    /// list/read/delete verbs must not mkdir a space they merely
    /// inspect — every read path below already treats a missing
    /// directory as an empty space (scan) or an absent message
    /// (read/delete).
    pub(crate) fn open_existing(space_dir: &Path, space: &str) -> Self {
        MessageSpace {
            dir: space_dir.join("messages"),
            space: space.to_string(),
        }
    }

    /// Leave one message (atomic, bounded, 0600). TTL hints clamp
    /// silently into `[MIN, MAX]`; caps refuse loudly.
    pub(crate) fn write(
        &self,
        writer: &str,
        input: &MessageInput<'_>,
    ) -> Result<MessageMeta, CoordinationError> {
        if writer.is_empty() || sanitize_key(writer) != writer {
            return Err(CoordinationError::WriteRefused(format!(
                "writer {writer:?} is outside the filename grammar"
            )));
        }
        if writer == RESERVED_DAEMON_WRITER {
            return Err(CoordinationError::WriteRefused(format!(
                "writer {RESERVED_DAEMON_WRITER:?} is reserved for the daemon's lanes"
            )));
        }
        let to = match input.to.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) if sanitize_key(raw) == raw => Some(raw.to_string()),
            Some(raw) => {
                return Err(CoordinationError::WriteRefused(format!(
                    "recipient {raw:?} is outside the filename grammar"
                )))
            }
        };
        if input.body.trim().is_empty() {
            return Err(CoordinationError::WriteRefused(
                "message body must be non-empty".into(),
            ));
        }
        let ttl_s = input
            .ttl_s
            .unwrap_or(MESSAGE_TTL_DEFAULT_S)
            .clamp(MESSAGE_TTL_MIN_S, MESSAGE_TTL_MAX_S);

        let writer_dir = self.dir.join(writer);
        if !writer_dir.is_dir() {
            let (dirs, _) = writer_dirs(&self.dir)?;
            if dirs.len() >= MAX_WRITER_DIRS {
                return Err(CoordinationError::WriteRefused(format!(
                    "space holds {} writer dirs; the bound is {MAX_WRITER_DIRS}",
                    dirs.len()
                )));
            }
        }
        std::fs::create_dir_all(&writer_dir).map_err(io_err)?;
        restrict_dir_modes(&writer_dir)?;
        let (live, _) = scan::scan_liveness_dir(&writer_dir)?;
        if live.len() >= MAX_MESSAGES_PER_WRITER {
            return Err(CoordinationError::WriteRefused(format!(
                "writer {writer:?} holds {} messages; the bound is {MAX_MESSAGES_PER_WRITER} — \
                 delete or let expiry GC catch up",
                live.len()
            )));
        }

        let id = format!("m-{}", super::ulid_like());
        let created_ms = super::now_ms();
        let mut doc = String::new();
        doc.push_str("---\n");
        doc.push_str("v: 1\n");
        doc.push_str(&format!("kind: {KIND_MESSAGE}\n"));
        doc.push_str(&format!("id: {id}\n"));
        doc.push_str(&format!("space: {}\n", self.space));
        doc.push_str(&format!("from: {writer}\n"));
        if let Some(to) = &to {
            doc.push_str(&format!("to: {to}\n"));
        }
        doc.push_str(&format!("created_ms: {created_ms}\n"));
        doc.push_str(&format!("ttl_s: {ttl_s}\n"));
        doc.push_str("attribution: unverified-same-uid\n");
        doc.push_str("---\n");
        doc.push_str(input.body.trim());
        doc.push('\n');
        if doc.len() > super::MAX_DOC_BYTES {
            return Err(CoordinationError::WriteRefused(format!(
                "message document is {} bytes; the §9 bound is {}",
                doc.len(),
                super::MAX_DOC_BYTES
            )));
        }

        let path = writer_dir.join(format!("{id}.md"));
        let tmp = writer_dir.join(format!(".{id}.tmp"));
        {
            let mut f = std::fs::File::create(&tmp).map_err(io_err)?;
            f.write_all(doc.as_bytes()).map_err(io_err)?;
            f.sync_all().map_err(io_err)?;
        }
        super::restrict_file_modes(&tmp)?;
        std::fs::rename(&tmp, &path).map_err(io_err)?;

        Ok(MessageMeta {
            id,
            writer: writer.to_string(),
            kind: KIND_MESSAGE.to_string(),
            to,
            created_ms,
            ttl_s,
            expired: false,
        })
    }

    /// The daemon's privileged radar-note lane (§2.8, R9): writes
    /// `kind: radar-note` under the reserved `daemon` writer dir to the
    /// flagged party. The public [`Self::write`] keeps refusing the
    /// `daemon` writer — this entry point is the only path in, and its
    /// body is schema-rendered from validated tokens only (§2.3
    /// grammars; no free text): an `## overlap` section of
    /// grammar-valid repo-relative paths plus a fixed template
    /// paragraph whose only variable tokens are validated ids, the
    /// closed `sources` enum, and decimal counts.
    ///
    /// Spam discipline, both layers tested:
    /// - one live note per distinct overlap set per flagged pair — the
    ///   note id is `rn-<hash>` over (recipient, parties, pr, full
    ///   path set), so an existing file (even expired, until GC) means
    ///   this exact situation was already delivered → `Ok(None)`;
    /// - at most one note per recipient per
    ///   [`RADAR_NOTE_COOLDOWN_MS`] regardless of set — a churning
    ///   working set must not mint a note stream → `Ok(None)`.
    ///
    /// TTL takes the normal clamp (default when `None`); the per-writer
    /// live cap applies to the daemon dir like any other writer.
    pub(crate) fn write_radar_note(
        &self,
        input: &RadarNoteInput<'_>,
    ) -> Result<Option<MessageMeta>, CoordinationError> {
        let to = input.to;
        if to.is_empty() || sanitize_key(to) != to {
            return Err(CoordinationError::WriteRefused(format!(
                "radar-note recipient {to:?} is outside the filename grammar"
            )));
        }
        if input.parties.is_empty() || input.parties.len() > 8 {
            return Err(CoordinationError::WriteRefused(format!(
                "radar-note parties count {} is outside 1..=8",
                input.parties.len()
            )));
        }
        for p in input.parties {
            if p.is_empty() || sanitize_key(p) != *p {
                return Err(CoordinationError::WriteRefused(format!(
                    "radar-note party {p:?} is outside the filename grammar"
                )));
            }
        }
        if !input.parties.contains(&to) {
            return Err(CoordinationError::WriteRefused(
                "radar-note recipient must be one of its parties".into(),
            ));
        }
        if !input.declared && !input.git && input.pr.is_none() {
            return Err(CoordinationError::WriteRefused(
                "radar-note needs at least one source (declared/git/pr)".into(),
            ));
        }
        if input.paths.is_empty() {
            return Err(CoordinationError::WriteRefused(
                "radar-note needs at least one overlapping path".into(),
            ));
        }
        for p in input.paths {
            if !scan::valid_rel_path(p) {
                return Err(CoordinationError::WriteRefused(format!(
                    "radar-note path {p:?} is outside the repo-relative grammar"
                )));
            }
        }
        let ttl_s = input
            .ttl_s
            .unwrap_or(MESSAGE_TTL_DEFAULT_S)
            .clamp(MESSAGE_TTL_MIN_S, MESSAGE_TTL_MAX_S);

        // Canonical identity of this overlap situation → the note id.
        // Sorted, deduplicated paths make the hash order-independent;
        // sources are deliberately excluded so an evidence shift alone
        // (declared → declared+git) does not mint a new note.
        let mut paths: Vec<&str> = input.paths.iter().map(String::as_str).collect();
        paths.sort_unstable();
        paths.dedup();
        let mut parties: Vec<&str> = input.parties.to_vec();
        parties.sort_unstable();
        let canonical = format!(
            "to={to};parties={};pr={};paths={}",
            parties.join(","),
            input.pr.map(|n| n.to_string()).unwrap_or_default(),
            paths.join(",")
        );
        let id = format!("rn-{:016x}", super::fnv1a_64(canonical.as_bytes()));

        let writer_dir = self.dir.join(RESERVED_DAEMON_WRITER);
        if writer_dir.join(format!("{id}.md")).exists() {
            return Ok(None); // this exact overlap set was already delivered
        }
        let now_ms = super::now_ms();
        if !writer_dir.is_dir() {
            let (dirs, _) = writer_dirs(&self.dir)?;
            if dirs.len() >= MAX_WRITER_DIRS {
                return Err(CoordinationError::CapacityReached(format!(
                    "space holds {} writer dirs; the bound is {MAX_WRITER_DIRS}",
                    dirs.len()
                )));
            }
        }
        std::fs::create_dir_all(&writer_dir).map_err(io_err)?;
        restrict_dir_modes(&writer_dir)?;
        let (live, _) = scan::scan_liveness_dir(&writer_dir)?;
        if live.len() >= MAX_MESSAGES_PER_WRITER {
            return Err(CoordinationError::CapacityReached(format!(
                "writer {RESERVED_DAEMON_WRITER:?} holds {} messages; the bound is \
                 {MAX_MESSAGES_PER_WRITER} — expiry GC must catch up first",
                live.len()
            )));
        }
        // Recipient cooldown over the daemon dir's live notes.
        for entry in &live {
            let meta = match scan::open_liveness(&entry.path)? {
                DefensiveRead::Ok(bytes) => scan::parse_doc(bytes, &entry.stem, MESSAGE_KINDS)
                    .ok()
                    .and_then(|doc| {
                        meta_from_doc(&doc, &entry.stem, RESERVED_DAEMON_WRITER, now_ms)
                    }),
                _ => None,
            };
            let Some(meta) = meta else { continue };
            if meta.kind == KIND_RADAR_NOTE
                && !meta.expired
                && meta.to.as_deref() == Some(to)
                && now_ms.saturating_sub(meta.created_ms) < RADAR_NOTE_COOLDOWN_MS
            {
                return Ok(None); // recipient was noted moments ago — don't spam
            }
        }

        let mut sources: Vec<&str> = Vec::new();
        if input.declared {
            sources.push("declared");
        }
        if input.git {
            sources.push("git");
        }
        if input.pr.is_some() {
            sources.push("pr");
        }
        let sources = sources.join(",");

        let mut doc = String::new();
        doc.push_str("---\n");
        doc.push_str("v: 1\n");
        doc.push_str(&format!("kind: {KIND_RADAR_NOTE}\n"));
        doc.push_str(&format!("id: {id}\n"));
        doc.push_str(&format!("space: {}\n", self.space));
        doc.push_str(&format!("from: {RESERVED_DAEMON_WRITER}\n"));
        doc.push_str(&format!("to: {to}\n"));
        doc.push_str(&format!("parties: {}\n", parties.join(",")));
        doc.push_str(&format!("sources: {sources}\n"));
        if let Some(pr) = input.pr {
            doc.push_str(&format!("pr: {pr}\n"));
        }
        doc.push_str(&format!("created_ms: {now_ms}\n"));
        doc.push_str(&format!("ttl_s: {ttl_s}\n"));
        doc.push_str("attribution: unverified-same-uid\n");
        doc.push_str("---\n");
        doc.push_str("## overlap\n");
        let listed = paths.len().min(RADAR_NOTE_MAX_PATHS);
        for p in &paths[..listed] {
            doc.push_str(p);
            doc.push('\n');
        }
        doc.push('\n');
        let mut who = parties.join(" and ");
        if let Some(pr) = input.pr {
            who.push_str(&format!(" and open pr#{pr}"));
        }
        doc.push_str(&format!(
            "Working-set overlap between {who} (sources: {sources}). \
             Coordinate in this space before touching the paths above."
        ));
        if paths.len() > listed {
            doc.push_str(&format!(
                " {} further paths were not listed.",
                paths.len() - listed
            ));
        }
        doc.push('\n');
        if doc.len() > super::MAX_DOC_BYTES {
            return Err(CoordinationError::WriteRefused(format!(
                "radar-note document is {} bytes; the §9 bound is {}",
                doc.len(),
                super::MAX_DOC_BYTES
            )));
        }

        let path = writer_dir.join(format!("{id}.md"));
        let tmp = writer_dir.join(format!(".{id}.tmp"));
        {
            let mut f = std::fs::File::create(&tmp).map_err(io_err)?;
            f.write_all(doc.as_bytes()).map_err(io_err)?;
            f.sync_all().map_err(io_err)?;
        }
        super::restrict_file_modes(&tmp)?;
        std::fs::rename(&tmp, &path).map_err(io_err)?;

        Ok(Some(MessageMeta {
            id,
            writer: RESERVED_DAEMON_WRITER.to_string(),
            kind: KIND_RADAR_NOTE.to_string(),
            to: Some(to.to_string()),
            created_ms: now_ms,
            ttl_s,
            expired: false,
        }))
    }

    /// Every message's frontmatter across all writers, rule-5 liveness
    /// posture. Expired entries are returned flagged — GC removes,
    /// radar decides.
    pub(crate) fn scan_meta(
        &self,
        now_ms: u64,
    ) -> Result<LivenessScan<MessageMeta>, CoordinationError> {
        scan_meta_dir(&self.dir, now_ms)
    }

    /// Full read of one message.
    pub(crate) fn read(
        &self,
        writer: &str,
        id: &str,
        now_ms: u64,
    ) -> Result<Option<Message>, CoordinationError> {
        if sanitize_key(writer) != writer || sanitize_key(id) != id {
            return Ok(None);
        }
        let path = self.dir.join(writer).join(format!("{id}.md"));
        let bytes = match scan::open_liveness(&path)? {
            DefensiveRead::Ok(bytes) => bytes,
            DefensiveRead::Vanished | DefensiveRead::Reject(_) => return Ok(None),
        };
        let Ok(doc) = scan::parse_doc(bytes, id, MESSAGE_KINDS) else {
            return Ok(None);
        };
        let Some(meta) = meta_from_doc(&doc, id, writer, now_ms) else {
            return Ok(None);
        };
        Ok(Some(Message {
            meta,
            body: doc.body.clone(),
        }))
    }

    /// A writer deletes its own message (read receipts / retraction).
    /// The reserved daemon writer is refused like at [`Self::write`]:
    /// plain writers never delete under the daemon's lane, and the
    /// daemon's own cleanup is GC's direct sweep — no caller deletes as
    /// `daemon` through this path.
    pub(crate) fn delete_own(&self, writer: &str, id: &str) -> Result<bool, CoordinationError> {
        if sanitize_key(writer) != writer || sanitize_key(id) != id {
            return Err(CoordinationError::WriteRefused(
                "writer/id outside the filename grammar".into(),
            ));
        }
        if writer == RESERVED_DAEMON_WRITER {
            return Err(CoordinationError::WriteRefused(format!(
                "writer {RESERVED_DAEMON_WRITER:?} is reserved for the daemon's lanes"
            )));
        }
        match std::fs::remove_file(self.dir.join(writer).join(format!("{id}.md"))) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_err(e)),
        }
    }
}

/// One accepted writer dir (the `ScanEntry` convention).
pub(crate) struct WriterDir {
    pub name: String,
    pub path: PathBuf,
}

/// Writer-dir enumeration: grammar-valid dirs accepted, dot entries
/// skipped, everything else a named rejection; the dir bound is hard.
pub(crate) fn writer_dirs(
    dir: &Path,
) -> Result<(Vec<WriterDir>, Vec<ScanReject>), CoordinationError> {
    let mut dirs = Vec::new();
    let mut rejected = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((dirs, rejected)),
        Err(e) => return Err(io_err(e)),
    };
    for (n, entry) in entries.enumerate() {
        if n >= MAX_WRITER_DIRS * 2 {
            return Err(CoordinationError::ReadRefused(format!(
                "{}: exceeds the writer-dir scan bound",
                dir.display()
            )));
        }
        let entry = entry.map_err(io_err)?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let meta = match std::fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_err(e)),
        };
        if !meta.is_dir() || sanitize_key(&name) != name || !scan::owned_by_current_user(&meta) {
            rejected.push(ScanReject {
                name,
                reason: REJECT_FOREIGN_ENTRY,
            });
            continue;
        }
        dirs.push(WriterDir {
            name,
            path: entry.path(),
        });
    }
    dirs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((dirs, rejected))
}

/// Directory-level meta scan, shared with GC (no dir creation).
pub(crate) fn scan_meta_dir(
    dir: &Path,
    now_ms: u64,
) -> Result<LivenessScan<MessageMeta>, CoordinationError> {
    scan_meta_dir_budgeted(dir, now_ms, &mut ReadBudget::unbounded())
}

/// [`scan_meta_dir`] under a §1.6 whole-space read budget (the radar's
/// entry — one budget spans the declarations and messages of a pass):
/// budget-refused entries surface as `read-budget` rejections, unread.
pub(crate) fn scan_meta_dir_budgeted(
    dir: &Path,
    now_ms: u64,
    budget: &mut ReadBudget,
) -> Result<LivenessScan<MessageMeta>, CoordinationError> {
    let (dirs, mut rejected) = writer_dirs(dir)?;
    let mut entries = Vec::new();
    for WriterDir {
        name: writer,
        path: writer_path,
    } in dirs
    {
        let (found, sub_rejects) = scan::scan_liveness_dir(&writer_path)?;
        rejected.extend(sub_rejects.into_iter().map(|mut r| {
            r.name = format!("{writer}/{}", r.name);
            r
        }));
        for entry in found {
            let name = format!("{writer}/{}.md", entry.stem);
            if !budget.admit(entry.meta.len()) {
                rejected.push(ScanReject {
                    name,
                    reason: REJECT_READ_BUDGET,
                });
                continue;
            }
            let bytes = match scan::open_liveness(&entry.path)? {
                DefensiveRead::Ok(bytes) => bytes,
                DefensiveRead::Vanished => continue,
                DefensiveRead::Reject(reason) => {
                    rejected.push(ScanReject { name, reason });
                    continue;
                }
            };
            match scan::parse_doc(bytes, &entry.stem, MESSAGE_KINDS) {
                Ok(doc) => match meta_from_doc(&doc, &entry.stem, &writer, now_ms) {
                    Some(meta) => entries.push(meta),
                    None => rejected.push(ScanReject {
                        name,
                        reason: scan::REJECT_GRAMMAR,
                    }),
                },
                Err(reason) => rejected.push(ScanReject { name, reason }),
            }
        }
    }
    Ok(LivenessScan { entries, rejected })
}

fn meta_from_doc(doc: &scan::RawDoc, id: &str, writer: &str, now_ms: u64) -> Option<MessageMeta> {
    let created_ms = doc.field("created_ms")?.parse::<u64>().ok()?.min(now_ms);
    let ttl_s = doc
        .field("ttl_s")?
        .parse::<u32>()
        .ok()?
        .clamp(MESSAGE_TTL_MIN_S, MESSAGE_TTL_MAX_S);
    // `from` must agree with the writer dir — a note filed under
    // another writer's dir claims an attribution it doesn't have.
    if doc.field("from") != Some(writer) {
        return None;
    }
    let to = doc.field("to").map(str::to_string);
    if let Some(t) = &to {
        if sanitize_key(t) != *t {
            return None;
        }
    }
    Some(MessageMeta {
        id: id.to_string(),
        writer: writer.to_string(),
        kind: doc.field("kind").unwrap_or(KIND_MESSAGE).to_string(),
        to,
        created_ms,
        ttl_s,
        expired: now_ms.saturating_sub(created_ms) > u64::from(ttl_s) * 1000,
    })
}
