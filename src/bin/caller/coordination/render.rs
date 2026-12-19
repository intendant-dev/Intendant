//! Coordination-block renderer (Track C, C2; ruled §2.2–§2.5, §2.7).
//!
//! A pure function turns one space's radar snapshot into the ONE
//! bounded `[System] coordination v1` block a session may receive per
//! turn. Everything here is binding, ruled behavior:
//!
//! - **§2.2 schema, exactly**: line-oriented, one record per line —
//!   header, `sessions:` presence, `! overlap` ALERT lines,
//!   `messages:` existence-only (writer + ids, NEVER text),
//!   `invalid:`, `[truncated]`. Free text cannot appear.
//! - **§2.3 string safety**: every token passes its per-type validator
//!   (path grammar with the ≤120-char DISPLAY bound, middle-ellipsized
//!   — the parse grammar's 512 stays in `scan.rs`, C1 erratum 4;
//!   sanitize_key-idempotent ids shown as 8-char prefixes; closed
//!   backend enum; decimal counts). Failures COUNT into `invalid:` and
//!   never render. The `messages:` writer and ids render whole — §2.2
//!   makes them the retrieval coordinates for
//!   `$INTENDANT_COORDINATION_DIR/messages/<writer>/<id>.md`, so a
//!   truncated prefix would break the documented lazy read.
//! - **§2.4 caps**: rendered block ≤ 1536 bytes HARD (the loop
//!   truncates nothing downstream — the renderer is the only wall,
//!   R1); ≤ 3 session entries listed (counts stay exact); ≤ 8 overlap
//!   lines, ALERT lines kept first under byte pressure; ≤ 4 message
//!   lines; `[truncated]` marks every drop.
//! - **§2.5 dedup**: the caller keeps (hash, injected-at) per session;
//!   an identical render inside the 30-minute floor returns `None`; a
//!   NEW alert changes the hash and bypasses naturally.
//! - **§2.7 presence**: `None` unless at least one non-header line
//!   exists; the own session is excluded from its own radar lines (a
//!   session is not in conflict with itself — messages TO it still
//!   show).
//!
//! Zero-LLM and deterministic: identical inputs render byte-identical
//! blocks; every collection consumed is pre-sorted by the radar.
//!
//! The second product here is the **external ALERT steer line** (§2.8):
//! [`render_alert_steers`] renders one schema-rendered single line per
//! distinct overlap set per session pair (or per open PR) for the
//! supervised-external delivery lane. Ambient content — presence,
//! messages, invalid counts — has no path into that lane by
//! construction: the function consumes the snapshot's overlap
//! collections only (R8: ambient is never pushed at externals).

use std::collections::BTreeMap;

use super::radar::SpaceRadarSnapshot;
use super::scan;

/// §2.4 (R1): the rendered block's HARD byte cap.
pub(crate) const RENDERED_BLOCK_MAX_BYTES: usize = 1536;
/// §2.4: session entries listed on the presence line (counts exact).
pub(crate) const MAX_SESSIONS_LISTED: usize = 3;
/// §2.4: overlap lines rendered, ALERT first.
pub(crate) const MAX_OVERLAP_LINES: usize = 8;
/// §2.4: message lines rendered (one per writer).
pub(crate) const MAX_MESSAGE_LINES: usize = 4;
/// Ids listed per message line (the §2.2 example's shape; the line's
/// count stays exact).
pub(crate) const MAX_MESSAGE_IDS_LISTED: usize = 2;
/// §2.5: a never-changing block re-injects at most once per floor.
pub(crate) const REINJECT_FLOOR_MS: u64 = 30 * 60 * 1000;
/// §2.3: the path DISPLAY bound (middle-ellipsized; erratum 4).
pub(crate) const PATH_DISPLAY_MAX_CHARS: usize = 120;

/// One rendered block: the exact bytes to inject, the dedup hash the
/// caller stores, and whether any ALERT line rendered (the external
/// lane is ALERT-only, §2.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedBlock {
    pub text: String,
    pub hash: u64,
    pub has_alert: bool,
}

/// Render one session's coordination block from its space snapshot.
///
/// `own_writer_id` is the session's bus writer id
/// (`lifecycle::writer_id_for_session`); `last_hash`/`last_injected_ms`
/// are the caller's per-session dedup state from the previous `Some`
/// (pass `None`/`0` when nothing was ever injected). Returns `None`
/// when there is nothing to say (§2.7), or when the identical block
/// was already injected inside the §2.5 floor.
pub(crate) fn render_block(
    snapshot: &SpaceRadarSnapshot,
    own_writer_id: &str,
    last_hash: Option<u64>,
    last_injected_ms: u64,
    now_ms: u64,
) -> Option<RenderedBlock> {
    let candidates = build_candidates(snapshot, own_writer_id)?;
    let (text, has_alert) = assemble(&candidates)?;
    debug_assert!(text.len() <= RENDERED_BLOCK_MAX_BYTES);
    let hash = super::fnv1a_64(text.as_bytes());
    if last_hash == Some(hash) && now_ms.saturating_sub(last_injected_ms) < REINJECT_FLOOR_MS {
        return None; // §2.5: identical render, floor not yet reached
    }
    Some(RenderedBlock {
        text,
        hash,
        has_alert,
    })
}

/// Space-key labels as rendered in the header: the derived-key /
/// override-label grammar (`paths::resolve_space_dir`'s rule).
fn valid_space_key_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// §2.3 id/writer validator: sanitize_key-idempotent, ≤ 64.
fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && super::sanitize_key(s) == s
}

/// §2.3 message-id validator. The ruled grammar says `[a-z0-9]{10,32}`
/// for ULIDs; C1 landed message ids as `m-<ulid>` (and radar notes are
/// `rn-<hash>`), so the rendered token is the retrievable filename
/// stem under the same §1.3 grammar, length-bounded 10..=32 — lex
/// posterior, reported as an erratum candidate.
fn valid_message_id(s: &str) -> bool {
    (10..=32).contains(&s.len()) && super::sanitize_key(s) == s
}

/// The `<id8>` display prefix (§2.3). Ids are grammar-checked ASCII,
/// so byte slicing is char-safe.
fn id8(s: &str) -> &str {
    &s[..s.len().min(8)]
}

/// §2.3 path display: grammar-valid, ≤ 120 chars middle-ellipsized.
fn display_path(p: &str) -> Option<String> {
    if !scan::valid_rel_path(p) {
        return None;
    }
    if p.len() <= PATH_DISPLAY_MAX_CHARS {
        return Some(p.to_string());
    }
    // Grammar paths are pure ASCII: byte offsets are char boundaries.
    let head = &p[..60];
    let tail = &p[p.len() - 59..];
    Some(format!("{head}…{tail}"))
}

/// The candidate lines for one session's block, per-kind caps applied,
/// every token validated. `None` only when the space key itself is
/// outside its grammar (nothing safe to say at all).
struct Candidates {
    header: String,
    sessions: Option<String>,
    overlaps: Vec<String>,
    messages: Vec<String>,
    invalid_line: Option<String>,
    /// Lines dropped by the per-kind count caps (before byte pressure).
    cap_dropped: bool,
}

fn build_candidates(snapshot: &SpaceRadarSnapshot, own_writer_id: &str) -> Option<Candidates> {
    if !valid_space_key_label(&snapshot.space_key) {
        return None;
    }
    let header = format!("[System] coordination v1 space={}", snapshot.space_key);
    let mut invalid: u64 = snapshot.invalid;

    // Presence: everyone but the own session (§2.7 — a space holding
    // only you says nothing). Actives list before stales; counts are
    // exact, the listing caps at MAX_SESSIONS_LISTED.
    let mut active: u64 = 0;
    let mut stale: u64 = 0;
    let mut listed: Vec<String> = Vec::new();
    for list_stale in [false, true] {
        for s in &snapshot.sessions {
            if s.stale != list_stale || s.writer_id == own_writer_id {
                continue;
            }
            if !valid_id(&s.writer_id) {
                invalid += 1;
                continue;
            }
            let backend = match s.backend.as_deref() {
                // A declaration without a backend field is an
                // unsupervised-grade writer: the closed enum's floor.
                None => "guest",
                Some(b) if scan::valid_backend(b) => b,
                Some(_) => {
                    invalid += 1;
                    continue;
                }
            };
            if s.stale {
                stale += 1;
            } else {
                active += 1;
            }
            if listed.len() < MAX_SESSIONS_LISTED {
                listed.push(format!("{}({backend})", id8(&s.writer_id)));
            }
        }
    }
    let sessions = (active + stale > 0).then(|| {
        format!(
            "sessions: {active} active, {stale} stale — {}",
            listed.join(", ")
        )
    });

    // Overlap ALERT lines involving this session (§2.7 own-exclusion:
    // the own id never renders; the counterparty does).
    let mut overlaps: Vec<String> = Vec::new();
    for o in &snapshot.pair_overlaps {
        let other = if o.a == own_writer_id {
            &o.b
        } else if o.b == own_writer_id {
            &o.a
        } else {
            continue; // someone else's collision — not this block's line
        };
        if !valid_id(other) {
            invalid += 1;
            continue;
        }
        let Some(path) = display_path(&o.path) else {
            invalid += 1;
            continue;
        };
        let sources = match (o.declared, o.git) {
            (true, true) => "declared+git",
            (true, false) => "declared",
            (false, true) => "git",
            (false, false) => {
                invalid += 1;
                continue;
            }
        };
        overlaps.push(format!(
            "! overlap {path} — with {} ({sources})",
            id8(other)
        ));
    }
    for o in &snapshot.pr_overlaps {
        if o.writer != own_writer_id {
            continue;
        }
        let Some(path) = display_path(&o.path) else {
            invalid += 1;
            continue;
        };
        overlaps.push(format!("! overlap {path} — pr#{}", o.pr));
    }
    let overlap_cap_dropped = overlaps.len() > MAX_OVERLAP_LINES;
    overlaps.truncate(MAX_OVERLAP_LINES);

    // Messages addressed to this session (or space-wide), grouped per
    // writer — existence and provenance only, never text (§2.2/§9).
    let mut per_writer: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for m in &snapshot.messages {
        if m.writer == own_writer_id {
            continue; // own outbox is not news
        }
        match m.to.as_deref() {
            None => {}
            Some(to) if to == own_writer_id => {}
            Some(_) => continue, // someone else's mail
        }
        if !valid_id(&m.writer) || !valid_message_id(&m.id) {
            invalid += 1;
            continue;
        }
        per_writer.entry(m.writer.as_str()).or_default().push(&m.id);
    }
    let mut messages: Vec<String> = Vec::new();
    let mut message_cap_dropped = false;
    for (writer, ids) in &per_writer {
        if messages.len() >= MAX_MESSAGE_LINES {
            message_cap_dropped = true;
            break;
        }
        let shown = ids
            .iter()
            .take(MAX_MESSAGE_IDS_LISTED)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        messages.push(format!(
            "messages: {} unread — from {writer}: {shown}",
            ids.len()
        ));
    }

    let invalid_line = (invalid > 0).then(|| format!("invalid: {invalid} entries ignored"));
    Some(Candidates {
        header,
        sessions,
        overlaps,
        messages,
        invalid_line,
        cap_dropped: overlap_cap_dropped || message_cap_dropped,
    })
}

/// Assemble the candidates into the final block under the §2.4 hard
/// byte cap. Under byte pressure the keep-priority is ALERT overlap
/// lines first, then presence, then messages, then the invalid count —
/// output stays in schema order regardless. `None` when no non-header
/// line exists (§2.7).
fn assemble(c: &Candidates) -> Option<(String, bool)> {
    let non_header = usize::from(c.sessions.is_some())
        + c.overlaps.len()
        + c.messages.len()
        + usize::from(c.invalid_line.is_some());
    if non_header == 0 {
        return None;
    }

    // The straightforward assembly first: everything the count caps
    // admitted, plus the marker when those caps dropped lines.
    let mut full = c.header.clone();
    if let Some(s) = &c.sessions {
        full.push('\n');
        full.push_str(s);
    }
    for line in &c.overlaps {
        full.push('\n');
        full.push_str(line);
    }
    for line in &c.messages {
        full.push('\n');
        full.push_str(line);
    }
    if let Some(line) = &c.invalid_line {
        full.push('\n');
        full.push_str(line);
    }
    if c.cap_dropped {
        full.push_str("\n[truncated]");
    }
    if full.len() <= RENDERED_BLOCK_MAX_BYTES {
        return Some((full, !c.overlaps.is_empty()));
    }

    // Over budget: reserve the marker, then admit lines by priority.
    const MARKER: &str = "\n[truncated]";
    let mut budget = RENDERED_BLOCK_MAX_BYTES.saturating_sub(c.header.len() + MARKER.len());
    let admit = |line: &str, budget: &mut usize| -> bool {
        let cost = 1 + line.len();
        if cost <= *budget {
            *budget -= cost;
            true
        } else {
            false
        }
    };
    let mut take_overlaps = 0usize;
    for line in &c.overlaps {
        if admit(line, &mut budget) {
            take_overlaps += 1;
        } else {
            break;
        }
    }
    let take_sessions = c.sessions.as_deref().is_some_and(|s| admit(s, &mut budget));
    let mut take_messages = 0usize;
    for line in &c.messages {
        if admit(line, &mut budget) {
            take_messages += 1;
        } else {
            break;
        }
    }
    let take_invalid = c
        .invalid_line
        .as_deref()
        .is_some_and(|s| admit(s, &mut budget));
    if take_overlaps == 0 && !take_sessions && take_messages == 0 && !take_invalid {
        return None; // nothing fit — unreachable with bounded lines, but never emit a bare header
    }

    let mut text = c.header.clone();
    if take_sessions {
        text.push('\n');
        text.push_str(c.sessions.as_deref().unwrap_or_default());
    }
    for line in &c.overlaps[..take_overlaps] {
        text.push('\n');
        text.push_str(line);
    }
    for line in &c.messages[..take_messages] {
        text.push('\n');
        text.push_str(line);
    }
    if take_invalid {
        text.push('\n');
        text.push_str(c.invalid_line.as_deref().unwrap_or_default());
    }
    text.push_str(MARKER);
    Some((text, take_overlaps > 0))
}

/// §2.8: byte bound for one external ALERT steer line (self-enforced —
/// nothing downstream truncates steer text either).
pub(crate) const STEER_LINE_MAX_BYTES: usize = 512;
/// Overlap paths listed on one steer line; the remainder renders as the
/// fixed `(+<n> more)` template token.
pub(crate) const STEER_MAX_PATHS_LISTED: usize = 4;

/// One external ALERT steer (§2.8): a schema-rendered single line for
/// one distinct overlap set, plus the set's canonical hash — the
/// identity the daemon-side [`super::radar::ExternalSteerLedger`] keys
/// its one-steer-per-set dedup on. The hash covers the counterparty and
/// the sorted path set, deliberately NOT the evidence sources, so a
/// declared→declared+git shift alone does not remint a steer (the
/// radar-note lane's canon, `messages::write_radar_note`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlertSteer {
    pub text: String,
    pub set_hash: u64,
}

/// Render the §2.8 external ALERT steer lines for one session: one per
/// counterparty session pair (paths grouped into the pair's set) and
/// one per open PR. Every token passes its §2.3 validator; invalid
/// tokens are skipped (a set with no valid path renders nothing — the
/// external lane has no `invalid:` channel, and the native block
/// already surfaces the counts). Empty when the session has no ALERT
/// overlaps — ambient snapshot content cannot reach this lane because
/// nothing here reads it.
pub(crate) fn render_alert_steers(
    snapshot: &SpaceRadarSnapshot,
    own_writer_id: &str,
) -> Vec<AlertSteer> {
    if !valid_space_key_label(&snapshot.space_key) {
        return Vec::new(); // nothing safe to say at all (§2.3)
    }
    let mut steers = Vec::new();

    // Pair sets: group this session's pair overlaps per counterparty.
    #[derive(Default)]
    struct PairSet<'a> {
        paths: std::collections::BTreeSet<&'a str>,
        declared: bool,
        git: bool,
    }
    let mut pairs: BTreeMap<&str, PairSet<'_>> = BTreeMap::new();
    for o in &snapshot.pair_overlaps {
        let other = if o.a == own_writer_id {
            &o.b
        } else if o.b == own_writer_id {
            &o.a
        } else {
            continue; // someone else's collision (§2.7 own-scope)
        };
        if !valid_id(other) || !scan::valid_rel_path(&o.path) {
            continue;
        }
        let entry = pairs.entry(other.as_str()).or_default();
        entry.paths.insert(o.path.as_str());
        entry.declared |= o.declared;
        entry.git |= o.git;
    }
    for (other, set) in &pairs {
        let sources = match (set.declared, set.git) {
            (true, true) => "declared+git",
            (true, false) => "declared",
            (false, true) => "git",
            (false, false) => continue, // sourceless set: nothing to claim
        };
        let tail = format!(" — with {} ({sources})", id8(other));
        if let Some(text) = assemble_steer_line(&snapshot.space_key, &set.paths, &tail) {
            steers.push(AlertSteer {
                text,
                set_hash: steer_set_hash(&format!("pair:{other}"), &set.paths),
            });
        }
    }

    // PR sets: group this session's PR overlaps per PR number.
    let mut prs: BTreeMap<u32, std::collections::BTreeSet<&str>> = BTreeMap::new();
    for o in &snapshot.pr_overlaps {
        if o.writer != own_writer_id || !scan::valid_rel_path(&o.path) {
            continue;
        }
        prs.entry(o.pr).or_default().insert(o.path.as_str());
    }
    for (pr, paths) in &prs {
        let tail = format!(" — pr#{pr}");
        if let Some(text) = assemble_steer_line(&snapshot.space_key, paths, &tail) {
            steers.push(AlertSteer {
                text,
                set_hash: steer_set_hash(&format!("pr:{pr}"), paths),
            });
        }
    }
    steers
}

/// Canonical overlap-set identity for the ledger: counterparty (or PR)
/// plus the sorted path set; sources excluded (see [`AlertSteer`]).
fn steer_set_hash(counterparty: &str, paths: &std::collections::BTreeSet<&str>) -> u64 {
    let canonical = format!(
        "steer:{counterparty};paths={}",
        paths.iter().copied().collect::<Vec<_>>().join(",")
    );
    super::fnv1a_64(canonical.as_bytes())
}

/// Assemble one steer line under [`STEER_LINE_MAX_BYTES`]: the §2.2
/// header vocabulary + the ALERT marker + up to
/// [`STEER_MAX_PATHS_LISTED`] display-bounded paths + the fixed
/// `(+<n> more)` count for the rest + the pair/PR tail. Paths drop from
/// the back (into the count) under byte pressure; `None` only when no
/// path in the set survives its validator.
fn assemble_steer_line(
    space_key: &str,
    paths: &std::collections::BTreeSet<&str>,
    tail: &str,
) -> Option<String> {
    let displayed: Vec<String> = paths.iter().filter_map(|p| display_path(p)).collect();
    if displayed.is_empty() {
        return None;
    }
    let total = displayed.len();
    let mut listed = displayed.len().min(STEER_MAX_PATHS_LISTED);
    loop {
        let mut line = format!(
            "[System] coordination v1 space={space_key} ! overlap {}",
            displayed[..listed].join(", ")
        );
        if total > listed {
            line.push_str(&format!(" (+{} more)", total - listed));
        }
        line.push_str(tail);
        if line.len() <= STEER_LINE_MAX_BYTES {
            debug_assert!(!line.contains('\n'), "steer lines are single-line");
            return Some(line);
        }
        if listed == 1 {
            // A single display-bounded path always fits: header ≤ ~130
            // bytes, path ≤ 120 chars, tail ≤ ~40. Defensive fallback
            // rather than an unreachable!: drop the line, never emit an
            // over-bound steer.
            return None;
        }
        listed -= 1;
    }
}
