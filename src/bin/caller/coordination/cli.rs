//! Keyless message-lane CLI (Track C, C3): the `intendant coordination`
//! verb executors over the C1 stores — direct filesystem access, no
//! daemon reach, no IAM surface (the ruled §3.6 posture `dir` founded;
//! these verbs are the message lane's floor for every session,
//! supervised or not).
//!
//! Division of labor: argv grammar lives in `paths.rs`
//! (`parse_cli` — pure, usage on noise, exit 2 at the edge); the
//! executors here are pure functions over a resolved space dir and an
//! already-resolved writer identity, so the acceptance tests inject
//! tempdir spaces and explicit identities; [`run`] is the one process
//! edge that reads env, cwd, and stdin, prints, and picks exit codes.
//!
//! Output contract (scripts-stable): one record per line on stdout, in
//! the fixed `id= from= to= kind= age_s= ttl_s= expired=` key=value
//! grammar (every value is a machine token — ids, counts, booleans;
//! `to=*` marks a broadcast, and `*` is outside the writer grammar so
//! the token is unambiguous). **Listings are summaries, never bodies**
//! (§2.2's summary-not-content rule, pinned by test): a message body
//! reaches stdout only through the explicit `read` verb — the
//! documented lazy read, whose output is the summary line and then the
//! body verbatim, quoted data for the caller to weigh. Scan rejections
//! surface on stderr in the §2.2 `invalid:` wording — loud, never
//! silent, never fatal to the listing (rule-5 liveness posture).

use std::path::{Path, PathBuf};

use super::messages::{MessageInput, MessageMeta, MessageSpace};
use super::{paths, CoordinationError};

/// One listing record (the fixed field order the module doc pins).
pub(crate) fn format_meta_line(meta: &MessageMeta, now_ms: u64) -> String {
    format!(
        "id={} from={} to={} kind={} age_s={} ttl_s={} expired={}",
        meta.id,
        meta.writer,
        meta.to.as_deref().unwrap_or("*"),
        meta.kind,
        now_ms.saturating_sub(meta.created_ms) / 1000,
        meta.ttl_s,
        meta.expired,
    )
}

/// The `messages` verb: every message's metadata across all writers,
/// sorted (writer, id) for stable scripting — summaries only.
pub(crate) struct MessagesListing {
    /// One record per line (empty when the space holds no messages).
    pub stdout: String,
    /// Entries the scan rejected by name (rule 5) — the edge reports
    /// the count on stderr and still exits 0.
    pub invalid: usize,
}

pub(crate) fn list_messages(
    space_dir: &Path,
    space: &str,
    now_ms: u64,
) -> Result<MessagesListing, CoordinationError> {
    let scan = MessageSpace::open_existing(space_dir, space).scan_meta(now_ms)?;
    let mut metas = scan.entries;
    metas.sort_by(|a, b| (&a.writer, &a.id).cmp(&(&b.writer, &b.id)));
    let mut stdout = String::new();
    for meta in &metas {
        stdout.push_str(&format_meta_line(meta, now_ms));
        stdout.push('\n');
    }
    Ok(MessagesListing {
        stdout,
        invalid: scan.rejected.len(),
    })
}

/// The `read` verb: the explicit §2.2 lazy read — summary line first,
/// then the body verbatim. `None` = no such message (absent, expired
/// and GC'd, or a writer/id outside the grammar — indistinguishable by
/// design; nothing here guesses).
pub(crate) fn read_message(
    space_dir: &Path,
    space: &str,
    writer: &str,
    id: &str,
    now_ms: u64,
) -> Result<Option<String>, CoordinationError> {
    let store = MessageSpace::open_existing(space_dir, space);
    let Some(message) = store.read(writer, id, now_ms)? else {
        return Ok(None);
    };
    Ok(Some(format!(
        "{}\n{}\n",
        format_meta_line(&message.meta, now_ms),
        message.body
    )))
}

/// The `send` verb: one bounded message from an already-resolved
/// writer identity. The store owns every refusal (grammar, the
/// reserved `daemon` writer, caps, doc bound, empty body) — the CLI
/// surfaces them verbatim.
pub(crate) fn send_message(
    space_dir: &Path,
    space: &str,
    writer: &str,
    to: Option<&str>,
    ttl_s: Option<u32>,
    body: &str,
) -> Result<MessageMeta, CoordinationError> {
    let store = MessageSpace::open(space_dir, space)?;
    store.write(writer, &MessageInput { to, ttl_s, body })
}

/// The `delete` verb: a writer removes its own message. `false` = no
/// such message; the reserved daemon writer is refused by the store.
pub(crate) fn delete_message(
    space_dir: &Path,
    space: &str,
    writer: &str,
    id: &str,
) -> Result<bool, CoordinationError> {
    MessageSpace::open_existing(space_dir, space).delete_own(writer, id)
}

/// Resolve the space for one invocation: the explicit `--root` (or the
/// cwd) through the one shared resolution rule — the
/// `INTENDANT_COORDINATION_DIR` override wins, exactly as it does for
/// every supervised consumer.
fn resolve_space(explicit_root: Option<&Path>) -> Result<(PathBuf, String), String> {
    let root = match explicit_root {
        Some(root) => root.to_path_buf(),
        None => std::env::current_dir()
            .map_err(|e| format!("cannot resolve the current directory: {e}"))?,
    };
    Ok(paths::resolve_space_dir(
        paths::env_override().as_deref(),
        &crate::platform::intendant_home(),
        &root,
    ))
}

/// The process edge for `intendant coordination …` (argv after the
/// `coordination` word): parses, reads env/cwd/stdin exactly here,
/// prints, and returns the exit code — 0 on success, 1 on store/IO
/// refusals, 2 on usage (including an unresolvable writer identity).
pub(crate) fn run(argv: &[String]) -> i32 {
    let cmd = match paths::parse_cli(argv) {
        Ok(cmd) => cmd,
        Err(usage) => {
            eprintln!("{usage}");
            return 2;
        }
    };
    let root = match &cmd {
        paths::CoordinationCli::Dir { root }
        | paths::CoordinationCli::Messages { root }
        | paths::CoordinationCli::Read { root, .. }
        | paths::CoordinationCli::Send { root, .. }
        | paths::CoordinationCli::Delete { root, .. } => root.clone(),
    };
    let (space_dir, space) = match resolve_space(root.as_deref()) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let now_ms = super::now_ms();
    match cmd {
        paths::CoordinationCli::Dir { .. } => {
            println!("{}", space_dir.display());
            0
        }
        paths::CoordinationCli::Messages { .. } => {
            match list_messages(&space_dir, &space, now_ms) {
                Ok(listing) => {
                    print!("{}", listing.stdout);
                    if listing.invalid > 0 {
                        eprintln!("invalid: {} entries ignored", listing.invalid);
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        paths::CoordinationCli::Read { writer, id, .. } => {
            match read_message(&space_dir, &space, &writer, &id, now_ms) {
                Ok(Some(text)) => {
                    print!("{text}");
                    0
                }
                Ok(None) => {
                    eprintln!("error: no message {id} from {writer} in this space");
                    1
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        paths::CoordinationCli::Send {
            to,
            ttl_s,
            as_writer,
            body,
            ..
        } => {
            let session_id = std::env::var("INTENDANT_SESSION_ID").ok();
            let Some(writer) =
                paths::resolve_writer_identity(as_writer.as_deref(), session_id.as_deref())
            else {
                eprintln!("{}", paths::WRITER_IDENTITY_USAGE);
                return 2;
            };
            let body = match body {
                Some(body) => body,
                None => {
                    // Bounded stdin slurp: one byte over the §9 doc cap
                    // is enough for the store to refuse with its named
                    // oversize error.
                    use std::io::Read;
                    let mut buf = String::new();
                    let cap = (super::MAX_DOC_BYTES + 1) as u64;
                    if let Err(e) = std::io::stdin().lock().take(cap).read_to_string(&mut buf) {
                        eprintln!("error: reading the message body from stdin: {e}");
                        return 1;
                    }
                    buf
                }
            };
            match send_message(&space_dir, &space, &writer, to.as_deref(), ttl_s, &body) {
                Ok(meta) => {
                    println!("{}", meta.id);
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        paths::CoordinationCli::Delete { id, as_writer, .. } => {
            let session_id = std::env::var("INTENDANT_SESSION_ID").ok();
            let Some(writer) =
                paths::resolve_writer_identity(as_writer.as_deref(), session_id.as_deref())
            else {
                eprintln!("{}", paths::WRITER_IDENTITY_USAGE);
                return 2;
            };
            match delete_message(&space_dir, &space, &writer, &id) {
                Ok(true) => 0,
                Ok(false) => {
                    eprintln!("error: no message {id} for writer {writer} in this space");
                    1
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
    }
}
