//! Service-facing types for the P1 Memory service.

/// Hex of a 32-byte identifier (claim ids are op hashes).
pub(crate) fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Arguments for a `propose` (claim authoring). The service maps
/// `kind`/`sensitivity` onto the kernel's closed vocabularies and
/// rejects unknown words — never a silently coerced value. One
/// documented SERVICE default (stated in every schema and help text,
/// and echoed back on the view): a surface that omits `sensitivity`
/// proposes at `private`. The kernel itself never defaults.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct ProposeArgs {
    pub kind: String,
    pub statement: String,
    /// Writer's sensitivity claim (a claim, never export authority).
    #[serde(default = "default_sensitivity")]
    pub sensitivity: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
}

fn default_sensitivity() -> String {
    "private".into()
}

/// Judgment `reason` intake cap (ruling R3, 2026-07-20 — the F2
/// annotation-cap idiom): the kernel's `? reason: text` is unbounded;
/// this DTO-edge bound rejects loudly, never truncates.
pub(crate) const MAX_REASON_CHARS: usize = 2000;

/// The verdict vocabulary this build MINTS — the v1 subset of the
/// kernel's closed §11.1 set (retract stays author/agent-lane
/// machinery surfaced read-only; raise_class/declassify are
/// fail-closed classification arms; pins are fail-closed at the
/// stamped kernel). Single source: the service's judge match, its
/// rejection text, and the Explorer's curation buttons (parity test)
/// all derive from this list.
pub(crate) const MINTED_VERDICTS: &[&str] = &["accept", "dispute", "retire", "supersede"];

/// Arguments for a judgment (`judge` — the owner curation lane).
/// `verdict` is the v1-minted subset of the kernel's closed §11.1
/// vocabulary: `accept`, `dispute`, `retire`, `supersede` (retract is
/// author/agent-lane machinery surfaced read-only in v1;
/// `raise_class`/`declassify` are fail-closed classification arms;
/// pins are fail-closed at the stamped kernel boundary). Unknown or
/// unminted words reject with the allowed set — never coerced.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct JudgeArgs {
    /// One of: accept, dispute, retire, supersede.
    pub verdict: String,
    /// Target claim id prefix (≥ 8 hex chars of the claim op hash).
    pub id: String,
    /// Optional rationale, recorded verbatim in the sealed op
    /// (≤ 2000 chars). Rendered as quoted data, never instructions.
    #[serde(default)]
    pub reason: Option<String>,
    /// `supersede` only: the replacement claim's id prefix. The fold
    /// holds supersession only while the replacement's derived status
    /// is `accepted` (§11.2 rule 2) — accept it first.
    #[serde(default)]
    pub replacement: Option<String>,
}

/// Bounded search arguments (§6.5: bounded retrieval, candidates
/// excluded by default and results always status-labeled).
#[derive(Debug, Clone)]
pub(crate) struct SearchArgs {
    pub query: String,
    pub limit: usize,
    pub include_candidates: bool,
}

impl Default for SearchArgs {
    fn default() -> Self {
        SearchArgs {
            query: String::new(),
            limit: 10,
            include_candidates: false,
        }
    }
}

pub use intendant_protocol::dto::{ClaimProvenance, ClaimView, JudgmentView};

/// Service errors.
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum MemoryError {
    #[error("unknown {what}: {got:?} (expected one of {allowed})")]
    Vocabulary {
        what: &'static str,
        got: String,
        allowed: String,
    },
    /// The resolved actor class may not perform this write verb. Ring-2
    /// writers (supervised agent sessions, peers, daemon tasks, and
    /// unattributed callers) are propose-only; judgment verbs need an
    /// owner surface.
    #[error("rejected: actor-not-permitted ({actor} may not {verb}; owner surface required)")]
    NotPermitted {
        verb: &'static str,
        actor: &'static str,
    },
    #[error("no claim matches id prefix {0:?}")]
    NotFound(String),
    #[error("ambiguous id prefix {0:?} (matches {1} claims)")]
    Ambiguous(String, usize),
    #[error("{0}")]
    InvalidArg(String),
    /// The durable memory store is not open on THIS daemon right now
    /// — being acquired (`plane-pending`), owned by the lease holder
    /// (`plane-follows-holder`), or handed to a successor
    /// (`plane-handed-over`).
    #[error("unavailable: {outcome} — {detail}")]
    PlaneUnavailable {
        outcome: &'static str,
        detail: String,
    },
}
