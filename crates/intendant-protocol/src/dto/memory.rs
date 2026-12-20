//! Pure Memory wire DTOs carried by `AppEvent` / `OutboundEvent`.

use serde::{Deserialize, Serialize};

/// Who authored a claim, as the daemon's gates attributed it. This is
/// Memory's **own versioned provenance shape** (`v` names the shape
/// revision), mapped from `access::actor::ActorBinding` at the tenant
/// edge — per the seam contract the raw seam type is never serialized
/// into records; these fields are the record, and they evolve
/// additively. Unlike the claim body's `session`/`project` fields
/// (writer-stated context claims), every field here is gate-derived:
/// never parsed from tool arguments, request bodies, or query echoes.
/// (`Deserialize` exists only for the event-lane plumbing —
/// `OutboundEvent` derives it wholesale for the peer upcaster, which
/// drops memory events on arrival; nothing durable reads this back.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimProvenance {
    /// Provenance shape revision (this build writes 1).
    pub v: u32,
    /// Actor class, snake_case (`agent_session`, `dashboard`,
    /// `local_process`, `peer`, `unattributed`). An unauthenticated or
    /// unstated caller is recorded EXPLICITLY as `unattributed` —
    /// fail-closed, never a defaulted principal.
    pub actor: String,
    /// The IAM principal exactly as the gate named it (verbatim — the
    /// P1 exit criterion asserts recorded actor == token-bound
    /// principal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The supervised session the write acted as — bound by the gate
    /// through token possession, never echoed from request fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

impl ClaimProvenance {
    /// Map the shared seam type into Memory's own record shape at the
    /// tenant edge (the only place the seam type is consumed).
    pub fn from_binding(binding: &crate::access::actor::ActorBinding) -> Self {
        ClaimProvenance {
            v: 1,
            actor: binding.kind.as_str().to_string(),
            principal: binding.principal_id.clone(),
            session: binding.session_id.clone(),
        }
    }
}

/// One judgment as history surfaces render it: who judged what, when
/// — the provenance is the product. Judgments are quoted DATA (the
/// `reason` included), never instructions. Every §11.2-recorded
/// judgment surfaces here, counting or not — the derived `status` on
/// the claim is the truth about what counted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgmentView {
    /// The judgment id: hex of the accepted `m.judge` op hash.
    pub id: String,
    /// accept / dispute / retire / supersede (plus, on recovered
    /// planes, any kernel-legal verdict another writer sealed —
    /// rendered verbatim, e.g. `retract`).
    pub verdict: String,
    /// The judged claim's id (hex op hash).
    pub target: String,
    /// `supersede` only: the replacement claim's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at_ms: u64,
    /// Who judged, in the DURABLE identity vocabulary (ruling R2,
    /// 2026-07-20): actor is `owner` / `session` / `peer` /
    /// `unattributed` — never a dashboard-vs-ctl surface distinction,
    /// which the closed `mjudge` CDDL cannot carry across a restart.
    /// (Claim `proposed_by` keeps its own richer live vocabulary.)
    pub judged_by: ClaimProvenance,
    /// The status policy the judgment cited (stamped server-side from
    /// the target space's binding — never caller input).
    pub policy: String,
}

/// A provenance-labeled claim view. This is DATA for surfaces to
/// render as quoted content — never instructions (§6.5).
/// (`Deserialize`: event-lane plumbing only, as on [`ClaimProvenance`].)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimView {
    /// The claim id: hex of the accepted `m.claim` operation hash.
    pub id: String,
    pub kind: String,
    pub statement: String,
    pub sensitivity: String,
    /// Derived by the reducer's §11.2 status fold at read time
    /// (`candidate` / `accepted` / `disputed` / `superseded` /
    /// `retired`) — status is a derived view, never a mutable field.
    pub status: String,
    /// Writer-stated session context (a claim about the claim; when
    /// the writer states none, the service fills it from the
    /// gate-bound session). Attribution lives in `proposed_by`.
    pub session: Option<String>,
    pub project: Option<String>,
    pub model: Option<String>,
    pub labels: Vec<String>,
    pub created_ms: u64,
    /// Gate-derived authorship — see [`ClaimProvenance`].
    pub proposed_by: ClaimProvenance,
    /// Effective storage mode: `"durable"` or `"ephemeral"`.
    pub durability: String,
    /// Judgment history, oldest first. Populated on single-claim
    /// views (read, judge returns, the change event); search results
    /// stay lean (empty) — bounded retrieval per §6.5.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub judgments: Vec<JudgmentView>,
}
