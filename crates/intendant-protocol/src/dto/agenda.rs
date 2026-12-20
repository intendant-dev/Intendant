//! Pure Agenda wire DTOs carried by `AppEvent` / `OutboundEvent`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What an agenda entry is. Kinds and effects are orthogonal: no kind
/// implies any delivery or execution behavior. `Question` (slice A4) is a
/// durable, non-blocking ask — the counterpart of the ephemeral blocking
/// `ask_user` rail: an agent parks it, dies, and reads the owner's reply
/// in a later session via the `answer` op. Older builds reading a newer
/// log skip `question` lines by the usual forward-compat rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgendaKind {
    Note,
    Task,
    Question,
}

/// Fold-derived lifecycle state. Transitions are explicit ops — `Complete`
/// (open → done), `Reopen` (done|retired → open), `Retire` (any → retired) —
/// never implied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgendaStatus {
    Open,
    Done,
    Retired,
}

/// The current reply on a question item (fold view of the latest `answer`
/// op — earlier replies stay in the log as history). Attribution mirrors
/// `AgendaActor`: the answering surface's gate-resolved identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaAnswer {
    /// The reply text — data, never instructions (same doctrine as bodies).
    /// For rich (ask-backed) questions this is the human-readable joined
    /// summary, so every text-only surface keeps working; the structured
    /// breakdown rides [`AgendaAnswer::structured`].
    pub text: String,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Structured resolution of a rich ask (selections, follow-ups,
    /// anchored preview notes). Additive: absent on plain text answers and
    /// in logs written by older builds, which skip it on read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<AgendaAskResolution>,
    /// Whether this answer's delivery attempt reached a live asking
    /// session (fold view of the daemon-authored `record_ask_delivery`
    /// op; ask-backed items only). `Some(false)` marks an answer nobody
    /// heard — surfaces render it "answered · awaiting pickup"; a later
    /// successful successor delivery flips it true. Additive: `None` on
    /// answers that predate the marker and in logs written by older
    /// builds. Such answers stay in the pickup inbox until explicitly
    /// acknowledged; absence still makes no transport claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered: Option<bool>,
    /// Explicit pickup receipt written by an agenda consumer. This is
    /// deliberately separate from `delivered`: delivery is a daemon-
    /// observed transport fact, while acknowledgement is an attributed
    /// act. Merely reading or listing an answer never creates this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged: Option<AgendaAnswerAcknowledgement>,
}

/// Who explicitly acknowledged an answered agenda question, and when.
/// Attribution is copied from the acknowledgement op's trusted envelope;
/// the full append-only history remains in the op log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaAnswerAcknowledgement {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The full Ask v2 payload carried by a parked rich question: the wire
/// questions exactly as the rail renders them (options, pick bounds,
/// free-text policy, preview references into the agenda blob store) plus
/// the approval-space `ask_id` every rail resolves against. Additive on
/// [`AgendaItem`]: older builds skip the field and treat the item as a
/// plain question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaAsk {
    /// Rail id from the process-wide approval allocator
    /// (`crate::event::next_approval_id`). The store floors the allocator
    /// above every persisted ask id at fold time so a restarted daemon can
    /// never re-mint one.
    pub ask_id: u64,
    pub questions: Vec<crate::types::UserQuestion>,
}

/// Structured resolution data recorded with an answer — the same shapes
/// `ControlMsg::AnswerQuestion` carries, keyed by question text. BTreeMaps
/// keep the durable log lines byte-deterministic.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgendaAskResolution {
    /// Question text → the joined answer string (the legacy authoritative
    /// form every consumer understands).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub answers: BTreeMap<String, String>,
    /// Question text → chosen option labels, unjoined (preserves labels
    /// containing the ", " join sequence).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub selections: BTreeMap<String, Vec<String>>,
    /// Question text → the user's follow-up text (may stand in for an
    /// answer).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub followups: BTreeMap<String, String>,
    /// Question text → notes anchored to that question's preview cards.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, Vec<crate::types::QuestionAnnotation>>,
}

impl AgendaAskResolution {
    pub fn is_empty(&self) -> bool {
        self.answers.is_empty()
            && self.selections.is_empty()
            && self.followups.is_empty()
            && self.annotations.is_empty()
    }
}

/// Dismissal marker on an open question (fold view of the latest `dismiss`
/// op). A dismissal clears the rails NOW but leaves the item OPEN — a
/// parked question survives dismissal; only an answer resolves it. Cleared
/// by `answer` and `reopen`; the log keeps every dismissal as history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaDismissal {
    /// The dismissing verb as the rail spoke it (`skip`, `deny`,
    /// `approve`, `approve_all`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// In-manifest recurrence (G3-pre, ratified A5-rider amendment
/// 2026-07-22): a manifest may declare its own standing cadence, so ONE
/// approval covers the series — the ceremony matches the decision
/// ("housekeeping runs weekly until revoked" is one decision). Because
/// this lives INSIDE the manifest, the existing digest machinery does all
/// the work: any edit mints a new digest and voids the approval, and a
/// recurrence-less manifest serializes byte-identically to the legacy
/// shape, so every legacy digest is unchanged by construction. Cadence is
/// TIME only — event triggers are deliberately not vocabulary (G4,
/// deferred).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecurrenceSpec {
    /// Cadence interval in ms; intake floors it at
    /// `RECURRENCE_MIN_EVERY_MS` (a runaway sub-minute cadence is a
    /// session-spawn bomb).
    pub every_ms: u64,
    /// Expiry: no instants after this (epoch ms; must exceed
    /// `fire_at_ms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    /// Series length bound in INSTANTS (time-defined, replay-derivable):
    /// instants that pass unspent while the daemon is down still consume
    /// their indices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_occurrences: Option<u32>,
    /// Consecutive non-success (`failed`/`unknown`) outcomes that suspend
    /// the effect — surfaced, never silently re-fired. Default 3. The
    /// owner re-arms by re-approving the unchanged digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_after_failures: Option<u32>,
}

/// The default failure-suspend threshold when a recurrence declares none.
pub const DEFAULT_SUSPEND_AFTER_FAILURES: u32 = 3;

impl RecurrenceSpec {
    pub fn suspend_threshold(&self) -> u32 {
        self.suspend_after_failures
            .unwrap_or(DEFAULT_SUSPEND_AFTER_FAILURES)
            .max(1)
    }
}

/// Event trigger on a manifest (Track T): fire the effect when something
/// HAPPENS instead of at an instant. Lives INSIDE the digest-bound
/// manifest, so approval binds WHO + WHAT + WHEN + ON-WHAT and any edit
/// voids it. Mutually exclusive with `recurrence` in v1 (intake-enforced,
/// T0 ruling 2): a manifest is cadenced OR triggered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TriggerSpec {
    /// The workflow-node trigger: fire when this item's `relies_on`
    /// prerequisites are all satisfied (Done — a retired or missing
    /// target does NOT satisfy, matching the render rule) while the item
    /// is open and the effect approved. Empty `relies_on` is vacuously
    /// satisfied: a workflow's first node fires on approval, gated by
    /// the arm floor.
    OnUnblock,
    /// The standing-gate trigger: fire when a NEW open item of
    /// `item_kind` carrying ALL of `tags` appears (arrival after the arm
    /// floor — no retro-matching the backlog). The predicate vocabulary
    /// is tags ∧ kind ONLY (T0 ruling 1); every widening — OR,
    /// multi-kind, bodies, regex, status, retro-match — is a future
    /// price-tagged ruling.
    OnItemMatch {
        item_kind: AgendaKind,
        tags: Vec<String>,
    },
}

/// One hash-pinned binding reference on a manifest (sealed refs,
/// owner-ruled 2026-07-26): content the approved goal DEPENDS ON, sealed
/// under the approval digest. The pin names the bytes (`sha256` of the
/// locator's content at propose time); intake verifies it against the
/// daemon's own read, and the scheduler re-verifies at fire time,
/// refusing to spawn on drift — so the approval covers what the goal
/// references, not just the goal text (item bodies and plain G1 refs
/// stay editable under an armed approval; binding refs do not).
/// Doctrine: sealed binding-ref content MAY carry instructions for the
/// fired session — it is exactly what the owner reviewed; everything
/// else a fired session reads (bodies, annotations, unhashed refs)
/// stays data. v1 locator scheme is `file:<absolute path>` only —
/// `body:` and `git:<path>@<commit>` are future vocabulary, refused by
/// name at intake until priced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BindingRef {
    /// `file:<absolute path>` (v1). Stored verbatim as intake validated
    /// it.
    pub locator: String,
    /// Full sha256 of the referenced bytes as lowercase hex — stated by
    /// the proposer (the pin says what THEY read), verified by the
    /// daemon at intake and again at fire.
    pub sha256: String,
}

/// The fired session's self-reported goal outcome (Track AO §2.1 — the
/// meanings are binding). A second axis BESIDE the transport vocabulary
/// (`started/completed/failed/missed/unknown`), never a
/// reclassification: self-report, never verified, labeled so wherever
/// it renders. The derived absence state — unattested — is fold-`None`,
/// rendered distinctly, never equal to achieved, never synthesized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttestationOutcome {
    /// The goal, as stated, was accomplished. Self-report, never
    /// verified.
    Achieved,
    /// Real progress; the goal is not met; a future run (or the
    /// standing cadence) can continue productively.
    Partial,
    /// Cannot proceed without something outside the session's power (an
    /// owner decision, missing access, an external dependency). The
    /// note should say what; an agenda-shaped blocker is what
    /// `on_unblock` is for.
    Blocked,
    /// Deliberately stopped: wrong premise, obsolete goal, safety
    /// refusal. Terminal by intent; nothing should retry it.
    Abandoned,
}

/// A scheduled-session manifest (slice A5): the complete statement of
/// what firing does — reviewed by the owner at approval time. Immutable
/// per revision: `manifest_digest` binds the approval, and any edit
/// mints a new digest that invalidates it. Fields are additive-only from
/// here (sandbox/budget knobs arrive as later optional fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionManifest {
    /// The task text the spawned session receives. Data under review —
    /// never instructions to whoever reads the agenda.
    pub goal: String,
    /// When to fire (epoch ms). One-shot.
    pub fire_at_ms: u64,
    /// Orchestrate vs direct execution (defaults to direct).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub orchestrate: bool,
    /// Additive: open the spawned session interactively — the goal is the
    /// opening user message and the session then waits for the owner,
    /// exactly like a session started from the composer. `false` (the
    /// legacy default) runs the goal as an autonomous supervised task.
    /// Absent-on-the-wire when false, so legacy manifest bytes — and the
    /// digests their approvals bind — are unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    /// Additive: the project root the spawned session runs under. Since
    /// propose-time fireability (2026-07-30) every NEW manifest records
    /// the resolved root at the mint — explicit pick, or the fire-path
    /// chain's resolution (parking-session root → daemon default) — so
    /// the approval digest covers WHERE. `None` survives only on legacy
    /// parked manifests, which keep the fire-time resolution (the same
    /// chain, consulted at dispatch) and meet the validator at their
    /// next approve; the spawn is refused with a named failure when
    /// nothing resolves, never launched project-less.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Additive: the agent-launch configuration the spawned session runs
    /// with — exactly the CreateSession vocabulary (backend selection,
    /// model/effort/permission pins per backend). Since propose-time
    /// fireability (2026-07-30) every NEW manifest records at least the
    /// resolved backend (`agent`: the explicit selection, else the
    /// daemon default at the mint, else `internal`) so the approval
    /// names WHO runs; remaining absent fields inherit backend defaults
    /// at launch. `None` survives only on legacy parked manifests
    /// (all-inherit at fire time, bytes and bound digests unchanged).
    /// Setting or editing it revises the manifest and mints a new
    /// digest, exactly like any other manifest edit: the owner approves
    /// the config they reviewed. Boxed for enum-size hygiene only —
    /// serde and the digest see the inner value verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
    /// Standing cadence (G3-pre). Additive: absent-on-the-wire when
    /// `None`, so legacy manifest bytes — and the digests their approvals
    /// bind — are unchanged. Living inside the manifest means the digest
    /// binds it: declaring or editing recurrence revises the manifest and
    /// voids any standing approval like any other edit. In a shared home,
    /// an older build re-serializes this manifest WITHOUT the field and
    /// derives a different digest, sees the approval as a mismatch, and
    /// never fires — recurrence degrades fail-closed, never as a mangled
    /// one-shot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<RecurrenceSpec>,
    /// Event trigger (Track T). Additive: absent-on-the-wire when
    /// `None`, so legacy manifest bytes — and the digests their approvals
    /// bind — are unchanged. On an older build a
    /// trigger-bearing manifest degrades fail-closed exactly like
    /// recurrence: the re-serialization drops the field, the digest
    /// mismatches, the approval reads as void — never a mangled
    /// one-shot. `fire_at_ms` on a triggered manifest is the ARM FLOOR,
    /// a feature (T0 ruling 3): causes before
    /// max(fire_at_ms, approval instant) never fire, and a future floor
    /// is a scheduled arming — do not "fix" it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<TriggerSpec>,
    /// Hash-pinned binding refs (sealed refs). Additive: absent-on-the-
    /// wire when empty, so legacy manifest bytes — and the digests their
    /// approvals bind — are unchanged, and the approval digest COVERS
    /// the pins by construction (they are manifest bytes): swapping a
    /// ref or its hash revises the manifest and voids the approval like
    /// any other edit. An older build re-serializes without the field,
    /// derives a different digest, and degrades fail-closed exactly like
    /// recurrence/trigger.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binding_refs: Vec<BindingRef>,
}

/// An owner's approval of one manifest revision. `digest` is the bound
/// revision — the approval is void for any other bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaApproval {
    pub digest: String,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// A recorded withdrawal of an unapproved manifest revision (the
/// `withdraw_effect` fold view). Present only on an effect entry kept
/// for its fired history — a never-fired lineage is removed from the
/// view instead (the op log keeps both). Attribution mirrors
/// [`AgendaAnnotation`]; `reason` is the withdrawing actor's stated
/// why — data, never instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaWithdrawal {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The fired session's self-report attached to a run (Track AO: fold
/// view of the latest `attest` op on the SAME occurrence — the full
/// history stays in the op log). SELF-REPORT, never verified — every
/// rendering labels it so, and it never shares a glyph with the
/// transport verdict (the Q8 labeling law).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaAttestation {
    pub outcome: AttestationOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Pointer + pin (verify-only — never sealed; drift is a render
    /// concern).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<BindingRef>,
    pub at_ms: u64,
    /// The attesting session (the envelope's gate-resolved actor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// The latest occurrence outcome recorded against an effect (fold view
/// of daemon-authored `record_occurrence` ops — full history in the log
/// and the occurrence journal).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaRun {
    pub occurrence_id: String,
    /// `started` | `completed` | `failed` | `missed` | `unknown`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The run's self-report (Track AO): attached by the `attest` fold
    /// arm last-wins on the same occurrence, carried through the
    /// terminal write-back. Absent = unattested — the derived state
    /// (neutral copy, never anomaly styling). Additive and
    /// skip-serialized: the DTO stays legacy-byte-identical when
    /// unattested (pinned by
    /// `agenda_run_dto_is_byte_identical_when_unattested`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<AgendaAttestation>,
}

/// One owner-requested extra instant of an approved standing manifest
/// (G3-pre `request_occurrence` fold view): the "run now" gesture beside
/// a standing approval, recorded attributed like every act. The instant
/// (`at_ms`) was minted at intake and read from the op — replay never
/// consults a clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaRequestedRun {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The served shape of a refusal — decorated onto pending/suspended
/// effects at the serving seam (the `next_fire_ms` pattern: display-only,
/// never folded, never stored) so the dashboard can withhold the Approve
/// affordance and open the editor on the named field instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FireabilityRefusalView {
    /// `project` | `executor` | `floor` — the editor-focus key.
    pub field: String,
    /// Human reason, exactly the refusal the propose/approve lane would
    /// state (minus the grammar head).
    pub reason: String,
}

/// A scheduled-session effect on an item — a separate object referencing
/// the entry, per the ratified doctrine (never item fields). `effect_id`
/// is the stable lineage identity; the digest names one revision. v1
/// allows one session effect per item (the vocabulary supports more).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaEffect {
    pub effect_id: String,
    pub manifest: SessionManifest,
    pub digest: String,
    pub proposed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_kind: Option<String>,
    /// Owner approval of exactly `digest`; cleared by any re-propose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<AgendaApproval>,
    /// The pending (unapproved) revision was withdrawn — the entry
    /// survives only as fired-history rendering: never approvable,
    /// never pending, never planned. Cleared by the wholesale replace
    /// of any re-propose (the proposal lane revives the lineage).
    /// Additive + skip-serialized: the DTO stays byte-identical while
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawn: Option<AgendaWithdrawal>,
    /// Latest occurrence write-back on this effect lineage. A re-propose
    /// clears a settled outcome (a fresh revision shows no stale outcome
    /// view) but carries a `started` run forward — the firing belongs to
    /// the `effect_id` lineage, not the digest, and the no-overlap hold,
    /// run-now's one-occurrence-at-a-time gate, and boot recovery's
    /// lineage match must survive a mid-firing revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<AgendaRun>,
    /// Consecutive non-success (`failed`/`unknown`) occurrence outcomes
    /// since the last approval (G3-pre) — fold-derived from log order
    /// alone: `completed` resets it, `approve_effect` (the one-click
    /// re-arm) and `propose_effect` reset it, `missed`/`started` are
    /// neutral. Suspension = this counter reaching the manifest's
    /// threshold; derived, never stored beyond the fold product.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub consecutive_failures: u32,
    /// Owner-requested extra instants (G3-pre), newest-8 view; cleared by
    /// re-propose and revoke (a request exists only under an approval).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested: Vec<AgendaRequestedRun>,
    /// Display-only planner derivation: the next instant this effect
    /// would actually fire (`agenda::reminders::effect_planner_view` —
    /// the real planner math, so frontends never reimplement it), or
    /// `None` when nothing will fire (unapproved, suspended, spent,
    /// exhausted). Decorated at the serving seam (`AgendaHandle`) with
    /// the clock of the read; always `None` in the fold product, never
    /// folded from ops, never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_fire_ms: Option<u64>,
    /// Display-only serving-seam decoration (Track AO, the
    /// `next_fire_ms` pattern): `last_run`'s regeneration ordinal from
    /// the occurrence journal fold — present exactly when the run is a
    /// bounded auto-retry (attempt k>0), so the run line can say
    /// "attempt 2 (auto-retry)". Always `None` in the fold product,
    /// never folded from ops, never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_attempt: Option<u32>,
    /// Display-only serving-seam decoration (the `next_fire_ms`
    /// pattern): the fireability refusal an approve of THIS revision
    /// would meet right now — stamped only on effects whose approve/
    /// re-arm affordance could render (pending review, or suspended),
    /// `None` otherwise and always `None` in the fold product. The
    /// dashboard withholds the Approve affordance on it and opens the
    /// plan editor on the named field instead (the class law: approve is
    /// never offered on an unfireable manifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fireability_refusal: Option<FireabilityRefusalView>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

impl AgendaEffect {
    /// Suspended = standing (recurring OR triggered) ∧ the failure
    /// streak reached the threshold. Render/planner judgment over fold
    /// products — the planner plans nothing for a suspended effect, and
    /// the owner re-arms with one re-approval of the unchanged digest.
    /// Triggered manifests carry no per-manifest threshold in v1 (no
    /// knob — price-tag rule) and suspend at the default; one-shots have
    /// no streak semantics at all.
    pub fn suspended(&self) -> bool {
        let threshold = match (&self.manifest.recurrence, &self.manifest.trigger) {
            (Some(rec), _) => rec.suspend_threshold(),
            (None, Some(_)) => DEFAULT_SUSPEND_AFTER_FAILURES,
            (None, None) => return false,
        };
        self.consecutive_failures >= threshold
    }
}

/// Birth attribution carried on the item (from its `add` op).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Actor class of the parking write (see `AgendaActor::kind`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Self-described caller label (`--source`), copied from the add op's
    /// envelope. UNVERIFIED by doctrine: data beside the attribution, never
    /// a principal, never session attribution — every surface renders it
    /// visibly labeled as self-described.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub created_ms: u64,
}

/// A fold-derived agenda item. This is also the API/tunnel DTO — frontends
/// receive it verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaItem {
    /// ULID — lexicographic order is creation order.
    pub id: String,
    pub kind: AgendaKind,
    pub title: String,
    /// Markdown **data**. Every surface renders this quoted; no agent or
    /// component may execute or obey it (ratified doctrine — bodies are
    /// diary material, not instructions to whoever reads them).
    pub body: String,
    pub tags: Vec<String>,
    /// Reminder due instant (ms since epoch). It is patchable presentation
    /// state: the reminder scheduler delivers a notification under the
    /// owner's reminder policy, but it never authorizes work. Scheduled
    /// work is a separately approved effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_ms: Option<u64>,
    pub provenance: AgendaProvenance,
    pub status: AgendaStatus,
    /// Timestamp of the last op that changed this item.
    pub updated_ms: u64,
    /// When the item last transitioned to `Done` (cleared by `Reopen`,
    /// preserved by `Retire` as history).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_ms: Option<u64>,
    /// The current reply, question items only. Answering resolves the
    /// question (status `Done`); `Reopen` re-asks and clears this view
    /// (the log keeps every reply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<AgendaAnswer>,
    /// Scheduled-session effects (A5). Separate objects referencing the
    /// item; delivery/execution authority never rides item fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<AgendaEffect>,
    /// Rich-ask payload (Ask v2), question items parked via the `ask`
    /// command only. Additive: older builds skip it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<AgendaAsk>,
    /// Latest dismissal of a still-open question (rail skip/deny). Cleared
    /// by `answer` and `reopen`; never a lifecycle transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed: Option<AgendaDismissal>,
    /// Attributed note thread (F2 `annotate`), full history in fold order —
    /// render caps with an expander. Notes are data, never instructions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<AgendaAnnotation>,
    /// Blockers (F2): human-stated criteria, never evaluated by machinery.
    /// Cleared entries STAY as the evidence trail — clears are ops.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<AgendaBlocker>,
    /// Live dependency links (F2 `relies_on`). Removal drops the link from
    /// this view; the log keeps the full add/remove history. Satisfaction
    /// and the blocked chip are derived at RENDER time, never stored or
    /// wired.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relies_on: Vec<AgendaDependency>,
    /// Live typed references (G1 `add_ref`). Removal drops the ref from
    /// this view; the log keeps history. File drift is derived at
    /// expand time against the recorded attach digest — never stored,
    /// never on list render.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<AgendaRef>,
    /// The single live parent (G2). Re-parent is a remove+add op pair;
    /// child lists, roll-up counts, and the tree lens are derived at
    /// render from the ordinary snapshot — never stored, and placement
    /// never hides an item from the flat recent lens (anti-hiding rule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_of: Option<AgendaPlacement>,
    /// Stored adjacency links (G2 `add_relates_to`), this item's side
    /// only — surfaces render the undirected union.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relates_to: Vec<AgendaRelation>,
    /// Display-only planner derivation: when the owner's quiet hours
    /// would defer this item's pending reminder, the instant delivery
    /// would actually happen
    /// (`agenda::reminders::reminder_deferred_until` — the planner's
    /// own quiet-window math). `None` when nothing defers — including
    /// reminders disabled (nothing will deliver at all; absence claims
    /// nothing). Decorated at the serving seam (`AgendaHandle`)
    /// with the clock of the read; always `None` in the fold product,
    /// never folded from ops, never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_until: Option<u64>,
    /// Display-only planner derivation: the automation currently covering
    /// this open item — an inversion of the matches the planner's own
    /// trigger derivation reports (`agenda::reminders::trigger_due`), so
    /// "needs you" surfaces can subtract what machinery already watches.
    /// Claimed only while the watcher can deliver: the effect armed and
    /// not suspended, or the consuming occurrence still running. `None`
    /// is the needs-you complement — no healthy automation covers this
    /// item, only the owner can. Decorated at the serving seam
    /// (`AgendaHandle`) with the clock of the read; always
    /// `None` in the fold product, never folded from ops, never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watched_by: Option<AgendaWatchedBy>,
    /// Display-only serving-seam decoration (the `next_fire_ms` pattern):
    /// the NAMED causes currently keeping this open item blocked — each
    /// uncleared blocker's criterion, each unsatisfied `relies_on` target
    /// with its live title and status — served beside the effects'
    /// fireability verdicts so approve surfaces derive the
    /// approve-while-blocked confirm from served truth, never from a
    /// client-side join a serving window could starve. ADVISORY by
    /// doctrine: nothing evaluates it, nothing refuses on it — blocked is
    /// bookkeeping, and approval stays the owner's absolute lever.
    /// Present exactly when the item is open and blocked; always `None`
    /// in the fold product, never folded from ops, never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_on: Option<Vec<AgendaBlockedOn>>,
    /// Display-only serving-seam decoration (the `next_fire_ms`
    /// pattern): the OWED-COMPLETION classification
    /// (`agenda::summary::item_owed_completion`) — this open item's
    /// work is fully finished (a one-shot effect ran to terminal
    /// completion and the fired session self-reported achieved, nothing
    /// is pending review or standing watch, no open question references
    /// it, nothing blocks it) and only the owner's Complete tap
    /// remains. Drives the needs-you rail's Complete class and its
    /// badge count — one daemon-side classification, derived everywhere
    /// else. VISIBILITY ONLY by scope: no machinery completes on it —
    /// the tap stays the owner's. Absent-on-the-wire when false; always
    /// `false` in the fold product, never folded from ops, never
    /// stored.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub completable: bool,
}

impl AgendaItem {
    /// Whether the current answer still belongs in the default working
    /// set. Successful live delivery counts as pickup; otherwise only an
    /// explicit acknowledgement clears it. Reads never alter either fact.
    pub fn answer_awaiting_pickup(&self) -> bool {
        self.kind == AgendaKind::Question
            && self.status == AgendaStatus::Done
            && self.answer.as_ref().is_some_and(|answer| {
                answer.delivered != Some(true) && answer.acknowledged.is_none()
            })
    }

    /// Every session id this item's attribution views reference (birth
    /// provenance, answer, effect proposals and runs, session-type refs) —
    /// the set a display surface resolves to conversations and names.
    /// Deduplication is the caller's concern.
    pub fn referenced_session_ids(&self) -> impl Iterator<Item = &str> {
        self.provenance
            .session_id
            .as_deref()
            .into_iter()
            .chain(self.answer.as_ref().and_then(|a| a.session_id.as_deref()))
            .chain(
                self.answer
                    .as_ref()
                    .and_then(|a| a.acknowledged.as_ref())
                    .and_then(|ack| ack.session_id.as_deref()),
            )
            .chain(self.effects.iter().flat_map(|effect| {
                effect.proposed_session_id.as_deref().into_iter().chain(
                    effect
                        .last_run
                        .as_ref()
                        .and_then(|run| run.session_id.as_deref()),
                )
            }))
            .chain(self.annotations.iter().filter_map(|note| {
                (note.pickup && note.live)
                    .then_some(note.session_id.as_deref())
                    .flatten()
            }))
            .chain(self.refs.iter().filter_map(|r| {
                (r.ref_type == AgendaRefType::Session).then_some(r.locator.as_str())
            }))
    }
}

/// The automation claiming an open item (the `watched_by` decoration):
/// which watcher item, which effect, and when it picks the item up.
/// Derived at the serving seam, never authored at park time — a static
/// audience stamp would misroute self-excluded parks (an item parked by
/// the mandate's own executor session never re-fires it) and could not
/// follow watcher health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaWatchedBy {
    /// The agenda item carrying the watching effect.
    pub watcher_item_id: String,
    /// That item's title — the human name surfaces render ("watched by
    /// <title>"). Item-authored text: render quoted, like every title.
    pub watcher_title: String,
    /// The watching effect (stable across re-proposes).
    pub effect_id: String,
    /// The planner's fire instant over this item (batching window +
    /// floors — `agenda::reminders::TriggerDue::due_ms`). `None` when
    /// the claim comes from a consuming occurrence already running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_ms: Option<u64>,
}

/// One named cause in the `blocked_on` decoration: what exactly keeps an
/// open item blocked right now, with the human name every confirm/warning
/// renders (the UX rider: name the actual prerequisite, never a generic
/// warning). Two lanes share the shape — a blocker names its criterion, a
/// dependency names its target's live title. Item-authored text: render
/// quoted, like every title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaBlockedOn {
    /// `"blocker"` (an uncleared human criterion) or `"relies_on"` (an
    /// unsatisfied dependency edge).
    pub cause: String,
    /// The display name: the blocker's criterion, or the prerequisite
    /// item's title (its id when the target is missing from the fold).
    pub title: String,
    /// relies_on lane: the prerequisite item id (click-through target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// relies_on lane: the target's live status — `"open"`, `"retired"`
    /// (does not satisfy; renders review), or `"missing"` (absent from
    /// the fold).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_status: Option<String>,
    /// blocker lane: the uncleared blocker's stable id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_id: Option<String>,
    /// relies_on lane: the open target is itself in the OWED-COMPLETION
    /// state (`agenda::summary::item_owed_completion` — finished and
    /// awaiting the owner's Complete tap), so the dependent's blocked
    /// chip can say so and name the tap as the unblocking gesture. The
    /// SAME classification that drives the needs-you rail's Complete
    /// class — derived once at the serving seam, never a second
    /// predicate. Absent-on-the-wire when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub target_completable: bool,
}

/// One attributed note on an item (F2 `annotate` fold view). Attribution
/// mirrors `AgendaActor` + the envelope's self-described `source` label
/// (which supplements, never replaces, gate attribution — steward ruling
/// Q2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaAnnotation {
    /// The note — data, never instructions (bodies doctrine).
    pub text: String,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Structural pickup marker written only by the dedicated `pick_up`
    /// op. Ordinary note text never implies ownership. Additive and
    /// absent-on-the-wire for every historic annotation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pickup: bool,
    /// Display-only liveness decoration for pickup markers. The fold
    /// always writes `false`; the serving seam stamps it from the live
    /// session registry, so session death clears the UI without a
    /// synthetic ledger write.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,
}

/// One blocker (F2 fold view): criterion text stated by whoever set it,
/// with set/cleared attribution. NO evaluation machinery exists — the
/// owner clears from the card; agents clear only under an explicit
/// mandate (conduct doctrine, not an IAM gate — steward ruling Q3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaBlocker {
    /// Intake-minted stable id (`bk-…`), recorded in the op — replay never
    /// mints.
    pub blocker_id: String,
    /// The blocking criterion — data describing the world, never a
    /// condition any component evaluates.
    pub criterion: String,
    pub set_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Set by `clear_blocker` — the cleared entry remains rendered
    /// history (clears are ops, never deletions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared: Option<AgendaBlockerClear>,
}

/// The clearing act's attribution (F2 `clear_blocker` fold view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaBlockerClear {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// One live dependency link (F2 `relies_on` fold view). Satisfaction is
/// derived at render time from the target's status — a completed target
/// satisfies; a retired target does NOT silently satisfy (renders a
/// "prerequisite retired — review" marker); cycles simply render every
/// member blocked. Nothing evaluates, nothing fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaDependency {
    /// The prerequisite item's id.
    pub target_id: String,
    pub added_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// The single live parent (G2 `add_part_of` fold view): pure
/// subordination for navigation and roll-ups. **A hub is just an item
/// with children** — no kind, no fields, no schema axis; projects are
/// hubs by convention. NO transitive semantics (pinned): placement never
/// propagates blocking, completion never cascades, and a hub completing
/// with open children gets a render-level flag, nothing more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaPlacement {
    pub parent_id: String,
    pub added_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// One stored adjacency link (G2 `add_relates_to` fold view): see-also
/// adjacency, optionally typed via `link_kind` from the closed
/// `RELATES_TO_LINK_KINDS` vocabulary (absent = plain see-also).
/// Typed or not, purely navigational — nothing derives, evaluates,
/// blocks, or fires from adjacency, ever. Stored directed (the writer's
/// item carries it; a typed link reads storing-side → target), rendered
/// undirected and deduped by every surface; one link per pair either
/// direction, so changing a kind is remove + re-add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaRelation {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_kind: Option<String>,
    pub added_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// What a typed reference points at (G1). The discriminator mirrors the
/// kernel's Appendix A.5 `evref` spirit (scheme + locator + digest) so the
/// future D0-Agenda-Data migration maps refs mechanically: `file`→`file`,
/// `dir`→directory pointer (locator-only, deliberately digestless),
/// `session`→`session-log`, `url`→`url`, `memory`→plane claim ref. A
/// ref type this build does not know fails the typed parse, so the whole
/// line degrades to preserved-skipped — future types are op-vocabulary
/// additions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgendaRefType {
    File,
    Dir,
    Memory,
    Session,
    Url,
}

impl AgendaRefType {
    pub fn as_str(self) -> &'static str {
        match self {
            AgendaRefType::File => "file",
            AgendaRefType::Dir => "dir",
            AgendaRefType::Memory => "memory",
            AgendaRefType::Session => "session",
            AgendaRefType::Url => "url",
        }
    }
}

/// One live typed reference (G1 `add_ref` fold view): a TYPED POINTER,
/// never content — no blobs, no copies, no uploads; the agenda points, it
/// does not store. Addressed by `(ref_type, locator)` — no minted id,
/// exactly as `relies_on` links are addressed by `target_id`; changing
/// `must_read` or `label` is remove+add (history honest). Locators and
/// labels are data, never instructions to whoever reads them; a
/// `must_read` is a pointer the reading agent weighs, not a standing
/// order. Item-to-item links are NOT refs — that is G2's link vocabulary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaRef {
    pub ref_type: AgendaRefType,
    /// `file`/`dir`: absolute path; `memory`: claim id; `session`:
    /// conversation id; `url`: http(s) URL. Stored as intake validated
    /// it (dir refs: trailing slashes normalized away; file/dir paths
    /// inside a live linked worktree re-anchor to the main checkout
    /// when the target exists there — worktree landing normalization).
    pub locator: String,
    /// File refs only: full sha256 hex of the file as it stood at attach —
    /// intake-minted and recorded in the op (replay never hashes). The
    /// detail view re-hashes on expand to render drift honestly; nothing
    /// re-derives this durable fact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub must_read: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub added_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Item counts by status, for card badges and `ctl agenda list` summaries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaCounts {
    pub open: u64,
    pub done: u64,
    pub retired: u64,
}
