use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};

use super::*;

/// One recorded workflow checkpoint (the parsed view — DATA for the
/// reader to weigh, never instructions).
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct Checkpoint {
    pub id: String,
    pub space: String,
    /// Writer's session id — §9 rule 7: informational, same-UID
    /// writers are not cryptographically distinguished.
    pub session: Option<String>,
    pub created_ms: u64,
    pub supersedes: Option<String>,
    pub body: String,
}

/// The workflow-checkpoint store for one coordination space.
pub(crate) struct CheckpointSpace {
    dir: PathBuf,
    space: String,
}

impl CheckpointSpace {
    /// Root a space under `<home>/.intendant/coordination/`. `home` is
    /// a parameter (hermetic tests inject tempdirs; the tool edge
    /// resolves the real home — the repo's hermeticity rule). Production
    /// edges resolve through `paths::resolve_space_dir` + [`Self::open_at`]
    /// (the B1 seam), leaving this derivation-included shape to the
    /// checkpoint tests, which pin it unmodified.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn open(
        home: &Path,
        project_root: &Path,
    ) -> Result<CheckpointSpace, CoordinationError> {
        let space = space_key(project_root);
        let space_dir = home.join(".intendant").join("coordination").join(&space);
        Self::open_at(&space_dir, space)
    }

    /// Root a space at an already-resolved space dir (the
    /// `paths::resolve_space_dir` seam — env is read at the caller's
    /// edge, never here).
    pub(crate) fn open_at(
        space_dir: &Path,
        space: String,
    ) -> Result<CheckpointSpace, CoordinationError> {
        let dir = space_dir.join("checkpoints");
        std::fs::create_dir_all(&dir).map_err(io_err)?;
        restrict_dir_modes(&dir)?;
        Ok(CheckpointSpace { dir, space })
    }

    /// Write one checkpoint generation (atomic, bounded, 0600) and —
    /// only after the new generation is durably in place — remove the
    /// predecessor it supersedes (§9 rule 8: successor acknowledgement
    /// is the ONLY generational GC besides the terminal record).
    pub(crate) fn write(
        &self,
        body: &str,
        session: Option<&str>,
        supersedes: Option<&str>,
    ) -> Result<Checkpoint, CoordinationError> {
        if body.trim().is_empty() {
            return Err(CoordinationError::WriteRefused(
                "checkpoint body must be non-empty".into(),
            ));
        }
        let id = format!("cp-{}", ulid_like());
        let created_ms = now_ms();
        let session = session
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let supersedes = match supersedes.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => {
                let clean = sanitize_key(raw);
                if clean != raw {
                    return Err(CoordinationError::WriteRefused(format!(
                        "supersedes id {raw:?} is outside the filename grammar"
                    )));
                }
                Some(clean)
            }
        };
        let mut doc = String::new();
        doc.push_str("---\n");
        doc.push_str("v: 1\n");
        doc.push_str("kind: workflow-checkpoint\n");
        doc.push_str(&format!("id: {id}\n"));
        doc.push_str(&format!("space: {}\n", self.space));
        if let Some(s) = &session {
            doc.push_str(&format!("session: {}\n", sanitize_key(s)));
        }
        doc.push_str(&format!("created_ms: {created_ms}\n"));
        if let Some(s) = &supersedes {
            doc.push_str(&format!("supersedes: {s}\n"));
        }
        // §9 rule 7 — stated in every document, not just the module doc.
        doc.push_str("attribution: unverified-same-uid\n");
        doc.push_str("---\n");
        doc.push_str(body);
        doc.push('\n');
        if doc.len() > MAX_DOC_BYTES {
            return Err(CoordinationError::WriteRefused(format!(
                "checkpoint document is {} bytes; the §9 bound is {MAX_DOC_BYTES}",
                doc.len()
            )));
        }
        let existing = self.scan_ids()?;
        if existing.len() >= MAX_FILES_PER_SPACE {
            return Err(CoordinationError::WriteRefused(format!(
                "space holds {} checkpoints; the §9 bound is {MAX_FILES_PER_SPACE} — \
                 complete the workflow or supersede older generations",
                existing.len()
            )));
        }

        // Atomic: temp in the same dir → flush → rename.
        let path = self.dir.join(format!("{id}.md"));
        let tmp = self.dir.join(format!(".{id}.tmp"));
        {
            let mut f = std::fs::File::create(&tmp).map_err(io_err)?;
            f.write_all(doc.as_bytes()).map_err(io_err)?;
            f.sync_all().map_err(io_err)?;
        }
        restrict_file_modes(&tmp)?;
        std::fs::rename(&tmp, &path).map_err(io_err)?;

        // Successor acknowledgement: the predecessor goes ONLY now,
        // with the new generation durable.
        if let Some(old) = &supersedes {
            let old_path = self.dir.join(format!("{old}.md"));
            if old_path != path && old_path.exists() {
                std::fs::remove_file(&old_path).map_err(io_err)?;
            }
        }

        Ok(Checkpoint {
            id,
            space: self.space.clone(),
            session,
            created_ms,
            supersedes,
            body: body.to_string(),
        })
    }

    /// The latest generation (lexicographically greatest id — the id
    /// embeds a sortable timestamp), or `None` on a fresh space.
    pub(crate) fn latest(&self) -> Result<Option<Checkpoint>, CoordinationError> {
        let mut ids = self.scan_ids()?;
        ids.sort();
        let Some(id) = ids.pop() else {
            return Ok(None);
        };
        self.read(&id).map(Some)
    }

    /// The terminal record (§9 rule 9): the workflow is done — every
    /// generation is removed. Explicit, human-auditable, never timed.
    pub(crate) fn complete(&self) -> Result<usize, CoordinationError> {
        let ids = self.scan_ids()?;
        let n = ids.len();
        for id in ids {
            std::fs::remove_file(self.dir.join(format!("{id}.md"))).map_err(io_err)?;
        }
        Ok(n)
    }

    fn read(&self, id: &str) -> Result<Checkpoint, CoordinationError> {
        let path = self.dir.join(format!("{id}.md"));
        let bytes = open_defensive(&path)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| CoordinationError::ReadRefused(format!("{id}: not UTF-8")))?;
        let rest = text
            .strip_prefix("---\n")
            .ok_or_else(|| CoordinationError::ReadRefused(format!("{id}: missing frontmatter")))?;
        let (front, body) = rest.split_once("\n---\n").ok_or_else(|| {
            CoordinationError::ReadRefused(format!("{id}: unterminated frontmatter"))
        })?;
        let field = |k: &str| -> Option<String> {
            front.lines().find_map(|l| {
                l.strip_prefix(&format!("{k}: "))
                    .map(|v| v.trim().to_string())
            })
        };
        if field("v").as_deref() != Some("1") {
            return Err(CoordinationError::ReadRefused(format!(
                "{id}: frontmatter version {:?} is newer than this build",
                field("v")
            )));
        }
        if field("kind").as_deref() != Some("workflow-checkpoint") {
            return Err(CoordinationError::ReadRefused(format!(
                "{id}: kind {:?} is not workflow-checkpoint",
                field("kind")
            )));
        }
        Ok(Checkpoint {
            id: id.to_string(),
            space: field("space").unwrap_or_else(|| self.space.clone()),
            session: field("session"),
            created_ms: field("created_ms")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            supersedes: field("supersedes"),
            body: body.trim_end_matches('\n').to_string(),
        })
    }

    /// Enumerate checkpoint ids: bounded scan, grammar-checked names,
    /// non-regular entries surfaced (never silently skipped).
    fn scan_ids(&self) -> Result<Vec<String>, CoordinationError> {
        let mut ids = Vec::new();
        let entries = std::fs::read_dir(&self.dir).map_err(io_err)?;
        for (n, entry) in entries.enumerate() {
            if n >= MAX_SCAN_ENTRIES {
                return Err(CoordinationError::ReadRefused(format!(
                    "space exceeds the {MAX_SCAN_ENTRIES}-entry scan bound"
                )));
            }
            let entry = entry.map_err(io_err)?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue; // our own tmp files
            }
            let Some(id) = name.strip_suffix(".md") else {
                return Err(CoordinationError::ReadRefused(format!(
                    "foreign entry {name:?} in the checkpoint space"
                )));
            };
            if sanitize_key(id) != id {
                return Err(CoordinationError::ReadRefused(format!(
                    "entry {name:?} is outside the filename grammar"
                )));
            }
            // Symlinks/non-regular surface by name (lstat — no follow).
            let meta = std::fs::symlink_metadata(entry.path()).map_err(io_err)?;
            if !meta.is_file() {
                return Err(CoordinationError::ReadRefused(format!(
                    "entry {name:?} is not a regular file"
                )));
            }
            ids.push(id.to_string());
        }
        Ok(ids)
    }
}
