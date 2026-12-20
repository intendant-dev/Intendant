//! Agenda vocabulary: item/op types, the wire command shape, and the fold
//! that derives item state from the op log. Pure data — no I/O here.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Caps enforced at command intake ([`validate`] helpers) — the log itself
/// is trusted (only the validated single-writer path appends).
pub(crate) const MAX_TITLE_CHARS: usize = 500;
pub(crate) const MAX_BODY_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TAGS: usize = 32;
pub(crate) const MAX_TAG_CHARS: usize = 100;
pub(crate) const MAX_SOURCE_CHARS: usize = 100;
/// F2 caps (steward-ruled 2026-07-20): annotations got an explicit intake
/// cap — the one otherwise-unbounded DTO surface (weekly housekeeping ≈
/// 52/item/year; 500 is a pathology rail, not a budget).
pub(crate) const MAX_ANNOTATIONS_PER_ITEM: usize = 500;
pub(crate) const MAX_UNCLEARED_BLOCKERS_PER_ITEM: usize = 32;
pub(crate) const MAX_RELIES_ON_PER_ITEM: usize = 32;
pub(crate) const MAX_CRITERION_CHARS: usize = 1000;
/// G2 caps (steward-ruled 2026-07-22). Adjacency follows the links idiom;
/// the children cap is a pathology rail like annotations (project hubs
/// legitimately accrue hundreds of children — 32 would strangle the
/// primary intended use), and the depth cap keeps the tree a working
/// surface, not an ontology.
pub(crate) const MAX_RELATES_TO_PER_ITEM: usize = 32;
/// The closed `relates_to` link vocabulary (G2 typed adjacency, v1).
/// Absent = plain "see-also". A typed link reads storing-side → target
/// ("A supersedes B" lives on A targeting B). Intake refuses kinds
/// outside this set by name; the fold stores what the log says, so a
/// newer vocabulary never bricks an older reader. Typed or not,
/// adjacency stays non-causal — nothing derives, evaluates, blocks, or
/// fires from it.
pub(crate) const RELATES_TO_LINK_KINDS: [&str; 4] =
    ["duplicates", "supersedes", "follow_up_of", "evidences"];
pub(crate) const MAX_PART_OF_DEPTH: usize = 16;
pub(crate) const MAX_CHILDREN_PER_HUB: usize = 500;
/// G1 caps (steward-ruled 2026-07-22). Refs follow the blockers/links
/// idiom; locator bounds are per-type (paths, opaque ids, urls).
pub(crate) const MAX_REFS_PER_ITEM: usize = 32;
pub(crate) const MAX_REF_LABEL_CHARS: usize = 100;
pub(crate) const MAX_REF_FILE_LOCATOR_CHARS: usize = 1000;
pub(crate) const MAX_REF_ID_LOCATOR_CHARS: usize = 200;
pub(crate) const MAX_REF_URL_LOCATOR_CHARS: usize = 2000;
/// Largest file the intake digest (and the expand-time drift rehash)
/// will hash. Refs point at working artifacts, not archives.
pub(crate) const MAX_REF_FILE_HASH_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) use intendant_protocol::dto::DEFAULT_SUSPEND_AFTER_FAILURES;
pub use intendant_protocol::dto::{
    AgendaAnnotation, AgendaAnswer, AgendaAnswerAcknowledgement, AgendaApproval, AgendaAsk,
    AgendaAskResolution, AgendaAttestation, AgendaBlockedOn, AgendaBlocker, AgendaBlockerClear,
    AgendaCounts, AgendaDependency, AgendaDismissal, AgendaEffect, AgendaItem, AgendaKind,
    AgendaPlacement, AgendaProvenance, AgendaRef, AgendaRefType, AgendaRelation,
    AgendaRequestedRun, AgendaRun, AgendaStatus, AgendaWatchedBy, AgendaWithdrawal,
    AttestationOutcome, BindingRef, RecurrenceSpec, SessionManifest, TriggerSpec,
};

/// Who performed an op, as the daemon's gates attributed it. This is the
/// agenda's **own versioned copy** of the resolved actor — mapped from
/// `access::actor::ActorBinding` at the write path (never serde of the raw
/// seam type into the durable log; contract in `access/actor.rs`). All
/// fields optional by design — attribution must never block parking an
/// item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaActor {
    /// The IAM principal exactly as the gate named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) principal: Option<String>,
    /// The supervised session the write acted as — gate-bound by token
    /// possession, never echoed from request fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<String>,
    /// Actor class (`agent_session`, `dashboard`, `local_process`, `peer`)
    /// so the diary can say "by you" vs "by a session" without parsing
    /// principal ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
}

impl AgendaActor {
    fn is_empty(&self) -> bool {
        self.principal.is_none() && self.session_id.is_none() && self.kind.is_none()
    }

    /// Map the shared seam type into the agenda's own record shape.
    /// `None` for an explicitly unattributed caller with nothing to record.
    pub(crate) fn from_binding(binding: &crate::access::actor::ActorBinding) -> Option<Self> {
        let kind = (binding.kind != crate::access::actor::ActorKind::Unattributed)
            .then(|| binding.kind.as_str().to_string());
        let actor = Self {
            principal: binding.principal_id.clone(),
            session_id: binding.session_id.clone(),
            kind,
        };
        (!actor.is_empty()).then_some(actor)
    }

    /// The daemon-internal writer attribution (Track PR ruling 1 +
    /// adopt-rider): the daemon itself, on schedule — scanner parks,
    /// scheduler write-backs, the ask resolver's lane. Identity fields
    /// stay empty by construction (no IAM principal, no session); which
    /// daemon lane wrote rides the envelope `source`, beside — never
    /// inside — this attribution. Pre-rider ops with an absent actor
    /// stay as legacy history.
    pub(crate) fn daemon() -> Self {
        Self::from_binding(&crate::access::actor::ActorBinding::daemon())
            .expect("the daemon binding always carries its kind")
    }
}

/// Cadence floor (15 minutes), enforced at intake only.
pub(crate) const RECURRENCE_MIN_EVERY_MS: u64 = 15 * 60 * 1000;

/// Trigger match-predicate tag cap (Track T, T0 ruling 1 — the price-tag
/// rule: richer predicates are future rulings, not knobs).
pub(crate) const TRIGGER_MATCH_TAGS_MAX: usize = 8;
/// Batching window for `on_item_match` (T0 ruling 5, fixed in v1): a
/// match becomes due this long after the LATEST unconsumed arrival, so a
/// burst coalesces into ONE occurrence carrying the whole batch.
pub(crate) const TRIGGER_BATCH_WINDOW_MS: u64 = 60 * 1000;
/// Per-effect refire floor for BOTH trigger kinds (T0 ruling 4): a
/// trigger occurrence is never due before the effect's last terminal
/// outcome + this floor. Reuses the shipped cadence floor — one rate
/// vocabulary, no new knob. First fires have no prior terminal, so a
/// workflow chain still advances within one evaluator tick.
pub(crate) const TRIGGER_COOLDOWN_MS: u64 = RECURRENCE_MIN_EVERY_MS;
/// The self-described `source` label on the daemon's dispatch-time
/// consumed-annotations (beside — never inside — the daemon actor
/// attribution, the scanner's exact shape).
pub(crate) const TRIGGER_CONSUMED_SOURCE: &str = "trigger-evaluator";
/// Machine-readable consumed-annotation text prefix. The planner derives
/// match consumption from annotations bearing this prefix ONLY when they
/// also carry daemon-kind attribution — text alone gates nothing
/// (unverified-label doctrine).
pub(crate) const TRIGGER_CONSUMED_PREFIX: &str = "trigger-consumed ";

/// Binding-ref count rail per manifest (a pathology bound, not a
/// budget — a manifest sealing more artifacts than this is a design
/// smell, split the work).
pub(crate) const MAX_BINDING_REFS_PER_MANIFEST: usize = 16;
/// The `file:` locator scheme prefix (v1's only binding-ref scheme).
pub(crate) const BINDING_REF_FILE_SCHEME: &str = "file:";

/// Attestation-ref count rail per attest op (Track AO, Q2/Q3 ruling:
/// refs ≤ 8 in `BindingRef`'s v1 grammar, hash-verified at intake,
/// VERIFY-ONLY — pointer + pin, never sealed; OPEN-3).
pub(crate) const MAX_ATTESTATION_REFS: usize = 8;
/// Attestation note bound (Track AO, Q2 ruling: short prose, ≤ 4 KiB —
/// the handoff itself belongs in a durable file behind a ref).
pub(crate) const MAX_ATTESTATION_NOTE_BYTES: usize = 4096;

/// How many requested-run entries the fold keeps in view (the log keeps
/// all; the journal is the execution truth either way).
pub(crate) const MAX_REQUESTED_RUNS_VIEW: usize = 8;

/// The digest an approval binds: effect identity + the manifest's
/// canonical JSON (serde struct order is declaration order, stable).
pub(crate) fn manifest_digest(
    item_id: &str,
    effect_id: &str,
    manifest: &SessionManifest,
) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"agenda-effect\0");
    hasher.update(item_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(effect_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(
        serde_json::to_string(manifest)
            .unwrap_or_default()
            .as_bytes(),
    );
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// One ref as the `add` command's attach-time sugar carries it (G1: refs
/// ride the parking gesture). Validated exactly like `AddRef`; the daemon
/// appends the `add` op and then one `add_ref` per spec under the same
/// lock, all-or-nothing (any invalid spec refuses the whole park).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgendaRefSpec {
    pub ref_type: AgendaRefType,
    pub locator: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub must_read: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Field-level patch of presentation state (umbrella RFC §7.2: `Patch`
/// carries non-effectful presentation metadata only). Wire semantics follow
/// JSON merge-patch for `due_ms`: absent = keep, `null` = clear.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgendaPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tags: Option<Vec<String>>,
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<u64>")]
    pub(crate) due_ms: Option<Option<u64>>,
}

impl AgendaPatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.title.is_none() && self.body.is_none() && self.tags.is_none() && self.due_ms.is_none()
    }
}

/// `Option<Option<T>>` as JSON merge-patch: field absent → outer `None`
/// (keep), field `null` → `Some(None)` (clear), value → `Some(Some(v))`.
/// Shared by [`AgendaPatch::due_ms`] and the reminder-policy patch.
pub(crate) mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(crate) fn serialize<T: Serialize, S: Serializer>(
        v: &Option<Option<T>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        // Outer `None` is skipped via `skip_serializing_if`; only the inner
        // option reaches the wire.
        match v {
            Some(inner) => inner.serialize(s),
            None => s.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<T>>, D::Error> {
        Ok(Some(Option::<T>::deserialize(d)?))
    }
}

/// A frontend intent, before the daemon has validated it or minted an id.
/// This is the wire shape ctl and the dashboard send; the daemon turns an
/// accepted command into an [`AgendaOp`] (the durable shape). Kept separate
/// on purpose: commands carry no ids the client could forge (`add` mints
/// server-side), and the durable log never depends on wire evolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgendaCommand {
    /// Park a new note or task on the agenda.
    Add {
        kind: AgendaKind,
        title: String,
        /// Markdown body — data, never instructions to whoever reads it.
        #[serde(default)]
        body: String,
        #[serde(default)]
        tags: Vec<String>,
        /// Reminder due instant (ms since epoch). It may deliver a
        /// policy-controlled notification but never authorizes work.
        #[serde(default)]
        due_ms: Option<u64>,
        /// Self-described caller label for unsupervised writers
        /// (`--source`). Explicitly UNVERIFIED: stored beside the
        /// gate-resolved actor, never as attribution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        /// Refs attached at park time (G1 sugar): validated like `AddRef`,
        /// appended as `add_ref` ops after the `add` under one lock,
        /// all-or-nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refs: Vec<AgendaRefSpec>,
    },
    Patch {
        id: String,
        patch: AgendaPatch,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    Complete {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    Reopen {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    Retire {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Reply to an open question (question items only). Resolves it.
    /// `structured` (optional, additive) carries the rich-ask breakdown —
    /// selections, follow-ups, anchored preview notes — recorded alongside
    /// the joined `text` summary.
    Answer {
        id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        structured: Option<AgendaAskResolution>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Record that a consumer picked up the current answer. This is an
    /// explicit write: list/show reads never acknowledge on their own.
    AcknowledgeAnswer {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Park a rich multi-question ask (the Ask v2 payload — same
    /// vocabulary as `ask_user`'s `questions` form: options, pick bounds,
    /// free-text policy, inline preview sources) as a durable agenda
    /// question item. Returns immediately: nothing blocks on the answer.
    /// The daemon validates, commits preview blobs into the agenda blob
    /// store, and mints both the item id and the rail `ask_id` — commands
    /// carry no client-minted ids. `body`/`tags`/`due_ms`/`source`
    /// (additive, decision-card UX) are the `Add` park fields, validated
    /// identically and folded through the same `add` op — so a
    /// gate-tagged owner decision can carry structured options instead
    /// of prose, with no second bookkeeping. Older daemons reject the
    /// unknown fields at strict intake rather than silently dropping a
    /// tag (the `BindingRef` fail-closed precedent).
    Ask {
        questions: Vec<crate::mcp::AskUserQuestionParams>,
        /// Markdown body — data, never instructions to whoever reads it.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        body: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        /// Refs riding the park (the `Add` G1 sugar, identically
        /// validated and appended as `add_ref` ops after the `add`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refs: Vec<AgendaRefSpec>,
    },
    /// Propose (or revise) the item's scheduled-session manifest. Open to
    /// every agenda writer — proposing carries no authority: nothing fires
    /// without an owner-surface approval of the exact digest. `recurrence`
    /// (G3-pre) declares a standing cadence INSIDE the digest-bound body;
    /// an older daemon rejects the unknown field at strict intake rather
    /// than silently parking a one-shot. `agent_config` (Track AU) pins
    /// the executor the same way — the CreateSession launch vocabulary,
    /// recorded on the digest-bound manifest so the owner approves WHO
    /// runs the goal (backend/model/effort), validated at intake against
    /// the launch path's own rules, and absent-normalized so a config-less
    /// propose stays byte-identical to the legacy shape. `trigger`
    /// (Track T) declares event-fired semantics the same way — inside
    /// the digest-bound body, mutually exclusive with `recurrence` in v1
    /// (named refusal at intake), rejected as an unknown field by older
    /// daemons rather than silently parked as a one-shot.
    ProposeEffect {
        id: String,
        goal: String,
        fire_at_ms: u64,
        #[serde(default)]
        orchestrate: bool,
        /// Session shape (the approval-time editor's toggle): `true`
        /// opens the fired session interactively — the goal becomes the
        /// opening user message and the session waits for the owner —
        /// while absent/`false` keeps the legacy autonomous goal run, so
        /// a shape-less propose stays byte-identical on the wire and an
        /// older daemon refuses the new field by name at strict intake
        /// (the recurrence/trigger precedent) instead of silently
        /// parking the wrong shape.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interactive: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recurrence: Option<RecurrenceSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<TriggerSpec>,
        /// The project root the fired session runs under, recorded on
        /// the digest-bound manifest so the approval covers WHERE.
        /// Validated at intake (absolute, existing directory — the same
        /// contradiction the launch path would refuse at fire time,
        /// named now). Absent = resolve NOW through the fire path's own
        /// chain (the parking session's recorded root, else the daemon
        /// default) and record the resolution; a daemon that resolves
        /// nothing refuses the propose by name — the fireability mint
        /// law, closing the approvable-but-unfireable class the
        /// picker-stamped projectless park exposed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        /// Hash-pinned binding refs (sealed refs): `{locator, sha256}`
        /// pairs the PROPOSER hashed. Intake verifies each pin against
        /// the daemon's own read of the locator and refuses a mismatch
        /// by name — what gets sealed is what both sides read. Older
        /// daemons reject the unknown field at strict intake rather
        /// than silently parking an unsealed manifest.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        binding_refs: Vec<BindingRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Stamp an automation definition (Track AW): the daemon resolves the
    /// named `automations/<name>/SKILL.md` (or an explicit `file:` path),
    /// reads it ONCE, validates it as a definition, seals those bytes,
    /// PARKS the instance graph — an action's single task, or a
    /// workflow's hub note + placed node tasks + `relies_on` edges — and
    /// PROPOSES one manifest per node: goal = the machinery-minted
    /// execution preamble, the definition pinned as a binding ref on
    /// every node (all N share one `{locator, sha256}`; the snapshot
    /// store dedups by construction). Approves NOTHING — per-effect
    /// approvals stay the owner's ordinary act, batched by the approval
    /// sheet's single pinned emitter for workflows. Overrides here are
    /// prefills into the same manifest intake every hand-proposed
    /// manifest passes, never around it.
    Stamp {
        /// Catalog name (personal shadows house) or
        /// `file:<absolute path>/SKILL.md`.
        definition: String,
        /// Instance project pin, overriding any definition prefill.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        /// First fire / arm floor (defaults to the stamp instant).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fire_at_ms: Option<u64>,
        /// Action-only cadence overrides of the definition's prefill —
        /// refused by name on workflow definitions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        every_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suspend_after: Option<u32>,
        /// Action-only executor override (replaces the node's prefills
        /// wholesale when non-empty).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
        /// Stamp-time owner notes, recorded at park on the annotation
        /// surface the fired mandates read (the hub for a workflow, the
        /// action's single item otherwise) with the stamp's gate-resolved
        /// attribution — the lane an owner-parameter annotation (e.g. the
        /// narrative-backfill `NS CAP: $<amount>` spend cap) rides so the
        /// approve-click and the parameter land together.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        annotations: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Owner "run the standing manifest now" (G3-pre): one extra
    /// occurrence of the item's ALREADY-APPROVED recurring manifest at
    /// this instant — within the reviewed decision, so no new approval
    /// ceremony. **Owner-surface only**, like the approval whose authority
    /// it exercises. Recurring effects only (a one-shot's "run again" is
    /// `start_now`'s revise flow); refused while suspended, while a run is
    /// in flight, or while an earlier request still pends.
    RequestOccurrence { id: String },
    /// Append an attributed, timestamped note to any item, any status —
    /// the thread under it (A4's answer op generalized). Notes are data,
    /// never instructions; history is the full log, render caps with an
    /// expander.
    Annotate {
        id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Record that this supervised agent session picked up an open item.
    /// The tenant edge requires an attributed `agent_session`; the fold
    /// stores a structural annotation so surfaces never infer pickup from
    /// prose. Liveness is joined at serving time.
    PickUp {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// The fired session's self-report on its occurrence (Track AO): a
    /// second axis beside the transport verdict, accepted only from a
    /// session in the occurrence's started lineage (Rider A —
    /// superseded originals and admitted successors both attest;
    /// last-wins within the lineage). Non-session actors are refused by
    /// name: an owner statement about a run is a verification lane, not
    /// self-report. Refs are pointer + pin in `BindingRef`'s v1
    /// grammar, hash-verified at intake against the daemon's own read
    /// and never sealed (OPEN-3: verify-only). Accepted while the
    /// occurrence is `started` and after a terminal alike (late attests
    /// are display-only downstream).
    Attest {
        id: String,
        /// The occurrence being attested — the fired task's rider names
        /// it, so self-reference resolves mechanically.
        occurrence: String,
        outcome: AttestationOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refs: Vec<BindingRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// State a blocking criterion on an open item. Plain text about the
    /// world — NO watcher, poller, or condition language ever evaluates
    /// it. The daemon mints the blocker id at intake.
    SetBlocker {
        id: String,
        criterion: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Clear one blocker — an op, never a deletion: the entry stays as
    /// history with the clearing actor. Plain `agenda.write` (the owner
    /// decision governs agent CONDUCT via mandate text, not capability).
    ClearBlocker {
        id: String,
        blocker_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Add a dependency link: this item relies on `target_id`.
    /// Satisfaction is derived at render time from the target's status —
    /// nothing evaluates, nothing fires.
    AddReliesOn {
        id: String,
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Remove a live dependency link (an op; the log keeps history).
    RemoveReliesOn {
        id: String,
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Place an item under a parent (G2 subordination). Intake rejects a
    /// second live parent — re-parent with [`AgendaCommand::Place`] or an
    /// explicit remove+add pair.
    AddPartOf {
        id: String,
        parent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Remove the live placement (an op; the log keeps history).
    RemovePartOf {
        id: String,
        parent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Re-parent in one gesture (steward override, 2026-07-22): validate
    /// the NEW placement first, then emit the primitive
    /// `remove_part_of` + `add_part_of` pair under one lock — a refused
    /// target never destroys the current placement (the two-call
    /// footgun). The op vocabulary is unchanged: the log carries the two
    /// primitive lines.
    Place {
        id: String,
        under: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Add an adjacency link (stored on this item), optionally typed via
    /// `link_kind` from the closed [`RELATES_TO_LINK_KINDS`] vocabulary
    /// (unknown kinds refuse at intake, named). Purely navigational
    /// either way; a typed link reads `id` → `target_id`.
    AddRelatesTo {
        id: String,
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Remove an adjacency link. The daemon resolves which side stores
    /// it — callers name the pair in either order.
    RemoveRelatesTo {
        id: String,
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Attach a typed reference (G1): a pointer, never content. For file
    /// refs the daemon digests the file at intake and records the digest
    /// in the op — the command carries none.
    AddRef {
        id: String,
        ref_type: AgendaRefType,
        locator: String,
        #[serde(default)]
        must_read: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Remove a live ref by its full address (an op; the log keeps
    /// history).
    RemoveRef {
        id: String,
        ref_type: AgendaRefType,
        locator: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Approve the current manifest revision by its digest. **An
    /// owner-surface act** — the tenant edge refuses agent-session, peer,
    /// and unattributed actors with a named denial.
    ApproveEffect { id: String, digest: String },
    /// Withdraw the approval (owner-surface, like granting it).
    RevokeEffect { id: String },
    /// Take back the item's PENDING (unapproved) manifest proposal — the
    /// decline gesture the approval rail needs to tell "approve me" from
    /// "this proposal is dead". Propose-class like [`Self::ProposeEffect`]
    /// (any actor who may propose may already replace the pending bytes
    /// wholesale, so replace-with-nothing grants strictly less); an
    /// APPROVED manifest refuses with a pointer at the owner's revoke.
    /// Fired history on the effect lineage is untouched. `reason` renders
    /// in the item thread as attributed data.
    WithdrawEffect {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Owner "start session now" (F3): mint a manifest from the item —
    /// goal is the item's title + body quoted as data with its id — and
    /// approve it in the same atomic act, firing through the ordinary
    /// scheduled lane (occurrence journal + StartTask), never a bypass.
    /// **Owner-surface only**, like the approval it embeds: the gesture IS
    /// the owner act, and the appended approve op binds the digest of
    /// exactly the manifest minted under the same lock. Revises the item's
    /// single session effect if one exists (stable lineage, fresh digest,
    /// prior approval void — the standing re-propose semantics).
    ///
    /// The optional fields are the confirm sheet's reviewed parameters
    /// (additive — a bare `{op, id}` keeps working):
    /// - `goal`: replaces the default item-statement text. The daemon
    ///   still appends the mode coda (interactive framing, or the
    ///   goal-run follow-through/write-back instructions).
    /// - `project_root`: explicit project directory for the spawned
    ///   session. Absent: the parking session's recorded project root,
    ///   else the daemon default — refused with a named error when
    ///   neither exists (never a project-less spawn).
    /// - `interactive`: absent defaults to **true** (owner-ratified): the
    ///   session opens with the goal as its first user message and waits
    ///   for the owner. `false` is the autonomous goal run.
    /// - `agent_config`: the confirm sheet's reviewed launch pins (the
    ///   CreateSession vocabulary — backend/model/effort). Recorded on the
    ///   minted manifest and applied by the spawn's resolution chain
    ///   (explicit pin → daemon default → backend default); absent fields
    ///   inherit the daemon defaults honestly.
    StartNow {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interactive: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
    },
}

impl AgendaCommand {
    /// Detach the self-described `--source` label for envelope recording.
    /// The owner-surface verbs (approve/revoke) carry none by design.
    /// Questions-only ask park — the rail waiter's and `ctl ask --park`'s
    /// historic shape: no body/tags/due/source (those are the decision-card
    /// park fields the CLI/op lanes fill explicitly).
    /// Test convenience: every production park now states its due
    /// explicitly through [`Self::ask_with_due`].
    #[cfg(test)]
    pub(crate) fn ask(questions: Vec<crate::mcp::AskUserQuestionParams>) -> Self {
        Self::ask_with_due(questions, None)
    }

    /// A park carrying the decision contract's expiry: `due_ms` lands as
    /// the item's due date (the existing typed field), so the decision
    /// window renders as the ordinary due chip and rides reminder policy.
    pub(crate) fn ask_with_due(
        questions: Vec<crate::mcp::AskUserQuestionParams>,
        due_ms: Option<u64>,
    ) -> Self {
        AgendaCommand::Ask {
            questions,
            body: String::new(),
            tags: Vec::new(),
            due_ms,
            source: None,
            refs: Vec::new(),
        }
    }

    pub(crate) fn take_source(&mut self) -> Option<String> {
        match self {
            AgendaCommand::Add { source, .. }
            | AgendaCommand::Patch { source, .. }
            | AgendaCommand::Complete { source, .. }
            | AgendaCommand::Reopen { source, .. }
            | AgendaCommand::Retire { source, .. }
            | AgendaCommand::Answer { source, .. }
            | AgendaCommand::AcknowledgeAnswer { source, .. }
            | AgendaCommand::ProposeEffect { source, .. }
            | AgendaCommand::Annotate { source, .. }
            | AgendaCommand::PickUp { source, .. }
            | AgendaCommand::Attest { source, .. }
            | AgendaCommand::SetBlocker { source, .. }
            | AgendaCommand::ClearBlocker { source, .. }
            | AgendaCommand::AddReliesOn { source, .. }
            | AgendaCommand::RemoveReliesOn { source, .. }
            | AgendaCommand::AddPartOf { source, .. }
            | AgendaCommand::RemovePartOf { source, .. }
            | AgendaCommand::Place { source, .. }
            | AgendaCommand::AddRelatesTo { source, .. }
            | AgendaCommand::RemoveRelatesTo { source, .. }
            | AgendaCommand::AddRef { source, .. }
            | AgendaCommand::RemoveRef { source, .. }
            | AgendaCommand::Stamp { source, .. }
            | AgendaCommand::WithdrawEffect { source, .. }
            | AgendaCommand::Ask { source, .. } => source.take(),
            AgendaCommand::ApproveEffect { .. }
            | AgendaCommand::RevokeEffect { .. }
            | AgendaCommand::RequestOccurrence { .. }
            | AgendaCommand::StartNow { .. } => None,
        }
    }
}

/// A durable op — the payload of one log line. Compatible with the
/// umbrella RFC §7.2 vocabulary (`Answer` rides the `question` kind per
/// §7.1; `propose_effect`/`approve_effect`/`revoke_effect` are the lean
/// projections of `ProposeEffect`/`ApproveEffectRevision`/
/// `RevokeEffectApproval`, and `record_occurrence` of
/// `RecordOccurrenceStarted`/`RecordOccurrenceResult`). `record_occurrence`
/// deliberately has **no command twin**: only the daemon's scheduler
/// authors it, so no external surface can forge run results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum AgendaOp {
    Add {
        id: String,
        kind: AgendaKind,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        body: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_ms: Option<u64>,
        /// Rich-ask payload for `ask`-parked questions (additive: older
        /// builds skip the field and fold a plain question item).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ask: Option<AgendaAsk>,
    },
    Patch {
        id: String,
        patch: AgendaPatch,
    },
    Complete {
        id: String,
    },
    Reopen {
        id: String,
    },
    Retire {
        id: String,
    },
    Answer {
        id: String,
        text: String,
        /// Structured rich-ask resolution (additive; older builds skip it
        /// and fold the text alone).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        structured: Option<AgendaAskResolution>,
    },
    /// Attributed, explicit pickup receipt for the current answer. Older
    /// builds skip the whole line and therefore keep the answer visible
    /// for pickup, which is the safe forward-compatible behavior.
    AcknowledgeAnswer {
        id: String,
    },
    /// Dismissal marker on an open question (rail skip/deny): recorded as
    /// history, the item stays open. Older builds skip the whole line
    /// (unknown op vocabulary) — consistent, since dismissal changes no
    /// lifecycle state.
    Dismiss {
        id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        action: String,
    },
    /// Attributed note (F2). Attribution + `source` ride the envelope.
    Annotate {
        id: String,
        text: String,
    },
    /// Structural live-session pickup. Attribution rides the envelope;
    /// older builds preserve-skip the unknown op and therefore show no
    /// potentially stale ownership claim.
    PickUp {
        id: String,
    },
    /// Blocker set (F2): `blocker_id` was minted at intake and is recorded
    /// here — replay never mints.
    SetBlocker {
        id: String,
        blocker_id: String,
        criterion: String,
    },
    /// Blocker cleared (F2): an op, never a deletion.
    ClearBlocker {
        id: String,
        blocker_id: String,
    },
    /// Dependency link added (F2).
    AddReliesOn {
        id: String,
        target_id: String,
    },
    /// Dependency link removed (F2): drops the view link; history stays.
    RemoveReliesOn {
        id: String,
        target_id: String,
    },
    /// Placement set (G2). The fold enforces single-live-parent by
    /// warn-ignoring a second add; cycle/depth/children strictness lives
    /// at intake, and a cycle in a foreign log is a render concern.
    AddPartOf {
        id: String,
        parent_id: String,
    },
    /// Placement removed (G2): clears the view; history stays.
    RemovePartOf {
        id: String,
        parent_id: String,
    },
    /// Adjacency link added (G2), stored on `id`'s side. `link_kind`
    /// (additive) was vocabulary-checked at intake; the fold stores
    /// what the log says.
    AddRelatesTo {
        id: String,
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_kind: Option<String>,
    },
    /// Adjacency link removed (G2).
    RemoveRelatesTo {
        id: String,
        target_id: String,
    },
    /// Typed reference attached (G1). `digest` (file refs) was minted at
    /// intake and is recorded here — replay never hashes (§7 purity).
    AddRef {
        id: String,
        ref_type: AgendaRefType,
        locator: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        must_read: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Typed reference removed (G1): drops the view ref; history stays.
    RemoveRef {
        id: String,
        ref_type: AgendaRefType,
        locator: String,
    },
    ProposeEffect {
        id: String,
        effect_id: String,
        manifest: SessionManifest,
    },
    ApproveEffect {
        id: String,
        effect_id: String,
        digest: String,
    },
    RevokeEffect {
        id: String,
        effect_id: String,
    },
    /// The pending (unapproved) revision taken back by an attributed
    /// actor (propose-class — see the command docs). The fold clears the
    /// approve solicitation and records the act in the item thread; the
    /// log keeps the withdrawn proposal's history like `RemoveRef`.
    /// Older builds skip the whole line (unknown variant, the
    /// `KNOWN_OPS` posture): the proposal stays visible there — honest
    /// staleness, never a mangled state.
    WithdrawEffect {
        id: String,
        effect_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Owner-requested extra instant of an approved standing manifest
    /// (G3-pre). `digest` names the approved revision the request
    /// exercises; `at_ms` is the instant, minted at intake and read here
    /// on replay (never the clock). A request folded against a since-
    /// revised effect (digest mismatch) is warn-skipped — it pointed at
    /// bytes that no longer stand.
    RequestOccurrence {
        id: String,
        effect_id: String,
        digest: String,
        at_ms: u64,
    },
    /// Daemon-authored occurrence outcome (scheduler only — see the enum
    /// docs). Writes the run result back onto the item's effect.
    RecordOccurrence {
        id: String,
        effect_id: String,
        occurrence_id: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// The fired session's self-report (Track AO §2.3): an act by an
    /// attributed principal, so it is an op — attribution rides the
    /// envelope like every act, and the op log is the attestation
    /// history. Older builds skip exactly this line (unknown variant —
    /// whole-line, the `KNOWN_OPS` posture) while keeping full
    /// transport fidelity; old daemons refuse the wire command
    /// fail-closed (`deny_unknown_fields`). Intake verified:
    /// occurrence-belongs-to-item, actor in the occurrence's started
    /// lineage, closed outcome set, bounded note, refs hash-verified
    /// (verify-only — never sealed).
    Attest {
        id: String,
        effect_id: String,
        occurrence_id: String,
        outcome: AttestationOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refs: Vec<BindingRef>,
    },
    /// Daemon-authored ask-delivery write-back (the session supervisor's
    /// delivery arm only — no command twin, like `record_occurrence`):
    /// whether the recorded answer reached a live asking session (or its
    /// resume-lineage successor). `session_id` is the receiving session
    /// when delivered — history for the log; the fold keeps only the
    /// boolean on [`AgendaAnswer::delivered`]. Older builds skip the whole
    /// line by the usual forward-compat rule.
    RecordAskDelivery {
        id: String,
        delivered: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
}

impl AgendaOp {
    /// The id of the item this op addresses.
    pub(crate) fn item_id(&self) -> &str {
        match self {
            AgendaOp::Add { id, .. }
            | AgendaOp::Patch { id, .. }
            | AgendaOp::Complete { id }
            | AgendaOp::Reopen { id }
            | AgendaOp::Retire { id }
            | AgendaOp::Answer { id, .. }
            | AgendaOp::AcknowledgeAnswer { id }
            | AgendaOp::Dismiss { id, .. }
            | AgendaOp::Annotate { id, .. }
            | AgendaOp::PickUp { id }
            | AgendaOp::SetBlocker { id, .. }
            | AgendaOp::ClearBlocker { id, .. }
            | AgendaOp::AddReliesOn { id, .. }
            | AgendaOp::RemoveReliesOn { id, .. }
            | AgendaOp::AddPartOf { id, .. }
            | AgendaOp::RemovePartOf { id, .. }
            | AgendaOp::AddRelatesTo { id, .. }
            | AgendaOp::RemoveRelatesTo { id, .. }
            | AgendaOp::AddRef { id, .. }
            | AgendaOp::RemoveRef { id, .. }
            | AgendaOp::ProposeEffect { id, .. }
            | AgendaOp::ApproveEffect { id, .. }
            | AgendaOp::RevokeEffect { id, .. }
            | AgendaOp::WithdrawEffect { id, .. }
            | AgendaOp::RequestOccurrence { id, .. }
            | AgendaOp::RecordOccurrence { id, .. }
            | AgendaOp::Attest { id, .. }
            | AgendaOp::RecordAskDelivery { id, .. } => id,
        }
    }
}

/// One log line: a versioned envelope around a durable op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AgendaOpRecord {
    /// Line-format version; bump only on a breaking encoding change.
    pub(crate) v: u32,
    pub(crate) at_ms: u64,
    #[serde(default, skip_serializing_if = "actor_is_empty")]
    pub(crate) actor: Option<AgendaActor>,
    /// Self-described caller label (`--source`), recorded verbatim beside —
    /// never inside — the gate-resolved actor. UNVERIFIED by doctrine; the
    /// owner-surface verbs (approve/revoke) accept none. Older builds
    /// tolerate the field (serde ignores unknown envelope fields).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
    pub(crate) op: AgendaOp,
}

fn actor_is_empty(actor: &Option<AgendaActor>) -> bool {
    actor.as_ref().is_none_or(AgendaActor::is_empty)
}

pub(crate) const AGENDA_LOG_VERSION: u32 = 1;

/// Fold one record into derived state. Tolerant by design: the fold only
/// ever *warns* (returned as `Some(reason)`) and keeps going — the log is
/// append-only history, and a line the current build cannot apply (crash
/// artifact, hand edit, op from a newer build) must never brick the ledger.
/// Strictness lives at command intake, before anything is appended.
pub(crate) fn apply_op(
    items: &mut BTreeMap<String, AgendaItem>,
    rec: &AgendaOpRecord,
) -> Option<String> {
    let at_ms = rec.at_ms;
    match &rec.op {
        AgendaOp::Add {
            id,
            kind,
            title,
            body,
            tags,
            due_ms,
            ask,
        } => {
            if items.contains_key(id) {
                return Some(format!("duplicate add for {id} ignored"));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            items.insert(
                id.clone(),
                AgendaItem {
                    id: id.clone(),
                    kind: *kind,
                    title: title.clone(),
                    body: body.clone(),
                    tags: tags.clone(),
                    due_ms: *due_ms,
                    provenance: AgendaProvenance {
                        principal: actor.principal,
                        session_id: actor.session_id,
                        kind: actor.kind,
                        source: rec.source.clone(),
                        created_ms: at_ms,
                    },
                    status: AgendaStatus::Open,
                    updated_ms: at_ms,
                    completed_ms: None,
                    answer: None,
                    effects: Vec::new(),
                    ask: ask.clone(),
                    dismissed: None,
                    annotations: Vec::new(),
                    blockers: Vec::new(),
                    relies_on: Vec::new(),
                    refs: Vec::new(),
                    part_of: None,
                    relates_to: Vec::new(),
                    deferred_until: None,
                    watched_by: None,
                    blocked_on: None,
                    completable: false,
                },
            );
            None
        }
        AgendaOp::Annotate { id, text } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("annotate for unknown {id} ignored"));
            };
            let actor = rec.actor.clone().unwrap_or_default();
            item.annotations.push(AgendaAnnotation {
                text: text.clone(),
                at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
                source: rec.source.clone(),
                pickup: false,
                live: false,
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::PickUp { id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("pick_up for unknown {id} ignored"));
            };
            if item.status != AgendaStatus::Open {
                return Some(format!("pick_up on non-open {id} ignored"));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            let Some(session_id) = actor.session_id.clone() else {
                return Some(format!("pick_up without a session on {id} ignored"));
            };
            // One folded marker per session. Re-pickup refreshes its
            // timestamp without growing the view; the op log retains the
            // complete history.
            item.annotations.retain(|note| {
                !(note.pickup && note.session_id.as_deref() == Some(session_id.as_str()))
            });
            item.annotations.push(AgendaAnnotation {
                text: "picked up live by this session".to_string(),
                at_ms,
                principal: actor.principal,
                session_id: Some(session_id),
                kind: actor.kind,
                source: rec.source.clone(),
                pickup: true,
                live: false,
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::SetBlocker {
            id,
            blocker_id,
            criterion,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("set_blocker for unknown {id} ignored"));
            };
            if item.blockers.iter().any(|b| b.blocker_id == *blocker_id) {
                return Some(format!("duplicate blocker {blocker_id} on {id} ignored"));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            item.blockers.push(AgendaBlocker {
                blocker_id: blocker_id.clone(),
                criterion: criterion.clone(),
                set_ms: at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
                source: rec.source.clone(),
                cleared: None,
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::ClearBlocker { id, blocker_id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("clear_blocker for unknown {id} ignored"));
            };
            let Some(blocker) = item
                .blockers
                .iter_mut()
                .find(|b| b.blocker_id == *blocker_id)
            else {
                return Some(format!(
                    "clear_blocker for unknown {blocker_id} on {id} ignored"
                ));
            };
            if blocker.cleared.is_some() {
                return Some(format!("blocker {blocker_id} on {id} already cleared"));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            blocker.cleared = Some(AgendaBlockerClear {
                at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
                source: rec.source.clone(),
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::AddReliesOn { id, target_id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("add_relies_on for unknown {id} ignored"));
            };
            if target_id == id {
                return Some(format!("self-link on {id} ignored"));
            }
            if item.relies_on.iter().any(|e| e.target_id == *target_id) {
                return Some(format!("duplicate link {id}→{target_id} ignored"));
            }
            // A target missing from this fold (partial/foreign replay) is
            // tolerated — the render marks the link "prerequisite missing".
            let actor = rec.actor.clone().unwrap_or_default();
            item.relies_on.push(AgendaDependency {
                target_id: target_id.clone(),
                added_ms: at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
                source: rec.source.clone(),
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RemoveReliesOn { id, target_id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("remove_relies_on for unknown {id} ignored"));
            };
            let before = item.relies_on.len();
            item.relies_on.retain(|e| e.target_id != *target_id);
            if item.relies_on.len() == before {
                return Some(format!(
                    "remove_relies_on for absent link {id}→{target_id} ignored"
                ));
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::AddPartOf { id, parent_id } => {
            if parent_id == id {
                return Some(format!("self-placement on {id} ignored"));
            }
            let Some(item) = items.get_mut(id) else {
                return Some(format!("add_part_of for unknown {id} ignored"));
            };
            if let Some(placement) = &item.part_of {
                return Some(format!(
                    "add_part_of on {id} already placed under {} ignored",
                    placement.parent_id
                ));
            }
            // A parent missing from this fold (partial/foreign replay) is
            // tolerated — the render marks the placement "parent missing".
            let actor = rec.actor.clone().unwrap_or_default();
            item.part_of = Some(AgendaPlacement {
                parent_id: parent_id.clone(),
                added_ms: at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
                source: rec.source.clone(),
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RemovePartOf { id, parent_id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("remove_part_of for unknown {id} ignored"));
            };
            match &item.part_of {
                Some(placement) if placement.parent_id == *parent_id => {
                    item.part_of = None;
                    item.updated_ms = at_ms;
                    None
                }
                _ => Some(format!(
                    "remove_part_of for absent placement {id}→{parent_id} ignored"
                )),
            }
        }
        AgendaOp::AddRelatesTo {
            id,
            target_id,
            link_kind,
        } => {
            if target_id == id {
                return Some(format!("self-relation on {id} ignored"));
            }
            let Some(item) = items.get_mut(id) else {
                return Some(format!("add_relates_to for unknown {id} ignored"));
            };
            if item.relates_to.iter().any(|e| e.target_id == *target_id) {
                return Some(format!("duplicate relation {id}↔{target_id} ignored"));
            }
            // Either-direction dedup is intake's job; the fold stores what
            // the log says (renders dedup the undirected union).
            let actor = rec.actor.clone().unwrap_or_default();
            item.relates_to.push(AgendaRelation {
                target_id: target_id.clone(),
                link_kind: link_kind.clone(),
                added_ms: at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
                source: rec.source.clone(),
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RemoveRelatesTo { id, target_id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("remove_relates_to for unknown {id} ignored"));
            };
            let before = item.relates_to.len();
            item.relates_to.retain(|e| e.target_id != *target_id);
            if item.relates_to.len() == before {
                return Some(format!(
                    "remove_relates_to for absent relation {id}↔{target_id} ignored"
                ));
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::AddRef {
            id,
            ref_type,
            locator,
            digest,
            must_read,
            label,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("add_ref for unknown {id} ignored"));
            };
            if item
                .refs
                .iter()
                .any(|r| r.ref_type == *ref_type && r.locator == *locator)
            {
                return Some(format!(
                    "duplicate {} ref on {id} ignored",
                    ref_type.as_str()
                ));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            item.refs.push(AgendaRef {
                ref_type: *ref_type,
                locator: locator.clone(),
                digest: digest.clone(),
                must_read: *must_read,
                label: label.clone(),
                added_ms: at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
                source: rec.source.clone(),
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RemoveRef {
            id,
            ref_type,
            locator,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("remove_ref for unknown {id} ignored"));
            };
            let before = item.refs.len();
            item.refs
                .retain(|r| !(r.ref_type == *ref_type && r.locator == *locator));
            if item.refs.len() == before {
                return Some(format!(
                    "remove_ref for absent {} ref on {id} ignored",
                    ref_type.as_str()
                ));
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::Patch { id, patch } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("patch for unknown {id} ignored"));
            };
            if let Some(title) = &patch.title {
                item.title = title.clone();
            }
            if let Some(body) = &patch.body {
                item.body = body.clone();
            }
            if let Some(tags) = &patch.tags {
                item.tags = tags.clone();
            }
            if let Some(due) = patch.due_ms {
                item.due_ms = due;
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::Complete { id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("complete for unknown {id} ignored"));
            };
            match item.status {
                AgendaStatus::Open => {
                    // Completion makes an unapproved proposal inert. Fold
                    // that consequence into the completion itself: the
                    // item thread names what happened, a never-fired
                    // proposal leaves the live view, and fired lineage is
                    // retained with a withdrawal marker. The complete op
                    // is the durable history event; no second write can be
                    // torn away from it.
                    if let Some(pos) = item
                        .effects
                        .iter()
                        .position(|effect| effect.approval.is_none() && effect.withdrawn.is_none())
                    {
                        let actor = rec.actor.clone().unwrap_or_default();
                        let reason = "item completed before the proposal was approved";
                        item.annotations.push(AgendaAnnotation {
                            text: format!(
                                "scheduled-session proposal mooted by completion — {reason}"
                            ),
                            at_ms,
                            principal: actor.principal.clone(),
                            session_id: actor.session_id.clone(),
                            kind: actor.kind.clone(),
                            source: rec.source.clone(),
                            pickup: false,
                            live: false,
                        });
                        if item.effects[pos].last_run.is_none() {
                            item.effects.remove(pos);
                        } else {
                            item.effects[pos].withdrawn = Some(AgendaWithdrawal {
                                at_ms,
                                principal: actor.principal,
                                session_id: actor.session_id,
                                kind: actor.kind,
                                reason: Some(reason.to_string()),
                            });
                            item.effects[pos].requested.clear();
                        }
                    }
                    item.status = AgendaStatus::Done;
                    item.completed_ms = Some(at_ms);
                    item.updated_ms = at_ms;
                    None
                }
                AgendaStatus::Done => None,
                AgendaStatus::Retired => Some(format!("complete on retired {id} ignored")),
            }
        }
        AgendaOp::Reopen { id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("reopen for unknown {id} ignored"));
            };
            match item.status {
                AgendaStatus::Done | AgendaStatus::Retired => {
                    item.status = AgendaStatus::Open;
                    item.completed_ms = None;
                    // Re-asking a question awaits a fresh reply; earlier
                    // replies (and dismissals) remain in the log as history.
                    item.answer = None;
                    item.dismissed = None;
                    item.updated_ms = at_ms;
                    None
                }
                AgendaStatus::Open => None,
            }
        }
        AgendaOp::Retire { id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("retire for unknown {id} ignored"));
            };
            match item.status {
                AgendaStatus::Retired => None,
                // `completed_ms` survives retirement: it is history, and
                // history is the diary's raw material.
                AgendaStatus::Open | AgendaStatus::Done => {
                    item.status = AgendaStatus::Retired;
                    item.updated_ms = at_ms;
                    None
                }
            }
        }
        AgendaOp::ProposeEffect {
            id,
            effect_id,
            manifest,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("propose_effect for unknown {id} ignored"));
            };
            let actor = rec.actor.clone().unwrap_or_default();
            let mut effect = AgendaEffect {
                effect_id: effect_id.clone(),
                digest: manifest_digest(id, effect_id, manifest),
                manifest: manifest.clone(),
                proposed_ms: at_ms,
                proposed_principal: actor.principal,
                proposed_session_id: actor.session_id,
                proposed_kind: actor.kind,
                // A new revision voids any standing approval — the owner
                // approved different bytes. The failure streak and any
                // pending requests belonged to those bytes too: reset.
                // A withdrawn husk revives the same way: the fresh
                // proposal IS the lineage's new pending revision.
                approval: None,
                withdrawn: None,
                last_run: None,
                consecutive_failures: 0,
                requested: Vec::new(),
                next_fire_ms: None,
                last_run_attempt: None,
                fireability_refusal: None,
            };
            match item.effects.iter_mut().find(|e| e.effect_id == *effect_id) {
                Some(existing) => {
                    // A run still in flight belongs to the effect_id
                    // lineage, not the digest: the write-back and boot
                    // recovery match outcomes by `last_run`, and the
                    // planner's no-overlap hold and run-now's
                    // one-occurrence-at-a-time gate read it — a swap
                    // mid-firing must not blind them. A SETTLED outcome
                    // still clears: a fresh revision shows no stale
                    // outcome view.
                    effect.last_run = existing
                        .last_run
                        .take()
                        .filter(|run| run.state == "started");
                    *existing = effect;
                }
                None => item.effects.push(effect),
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::ApproveEffect {
            id,
            effect_id,
            digest,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("approve_effect for unknown {id} ignored"));
            };
            let Some(effect) = item.effects.iter_mut().find(|e| e.effect_id == *effect_id) else {
                return Some(format!("approve_effect for unknown effect on {id} ignored"));
            };
            if effect.digest != *digest {
                return Some(format!(
                    "approve_effect digest mismatch on {id} ignored (manifest superseded)"
                ));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            effect.approval = Some(AgendaApproval {
                digest: digest.clone(),
                at_ms,
                principal: actor.principal,
                kind: actor.kind,
            });
            // The approve op is the streak reset (G3-pre): re-approving an
            // unchanged digest is the one-click re-arm of a suspended
            // standing effect — no new vocabulary.
            effect.consecutive_failures = 0;
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RevokeEffect { id, effect_id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("revoke_effect for unknown {id} ignored"));
            };
            let Some(effect) = item.effects.iter_mut().find(|e| e.effect_id == *effect_id) else {
                return Some(format!("revoke_effect for unknown effect on {id} ignored"));
            };
            effect.approval = None;
            // A request exists only under an approval.
            effect.requested.clear();
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::WithdrawEffect {
            id,
            effect_id,
            reason,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("withdraw_effect for unknown {id} ignored"));
            };
            let Some(pos) = item.effects.iter().position(|e| e.effect_id == *effect_id) else {
                return Some(format!(
                    "withdraw_effect for unknown effect on {id} ignored"
                ));
            };
            // Intake refuses this; a foreign log's line must not eat an
            // approval the owner granted (withdraw is the unapproved
            // side only — revoke owns the approved side).
            if item.effects[pos].approval.is_some() {
                return Some(format!(
                    "withdraw_effect on approved effect on {id} ignored"
                ));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            // The act lands in the item thread as attributed data —
            // whichever arm below applies, the reason must not vanish
            // from the item view.
            item.annotations.push(AgendaAnnotation {
                text: match reason.as_deref() {
                    Some(reason) => {
                        format!("withdrew the scheduled-session proposal — {reason}")
                    }
                    None => "withdrew the scheduled-session proposal".to_string(),
                },
                at_ms,
                principal: actor.principal.clone(),
                session_id: actor.session_id.clone(),
                kind: actor.kind.clone(),
                source: rec.source.clone(),
                pickup: false,
                live: false,
            });
            // Fired history is sacred: a lineage that ever ran keeps its
            // entry — manifest, last_run, attestation, streak — as
            // history rendering, marked withdrawn (never approvable,
            // never pending, never planned). A never-fired lineage
            // leaves the view entirely; the op log keeps the proposal's
            // history like `RemoveRef`.
            if item.effects[pos].last_run.is_none() {
                item.effects.remove(pos);
            } else {
                let effect = &mut item.effects[pos];
                effect.withdrawn = Some(AgendaWithdrawal {
                    at_ms,
                    principal: actor.principal,
                    session_id: actor.session_id,
                    kind: actor.kind,
                    reason: reason.clone(),
                });
                // A request exists only under an approval (and the
                // withdrawn revision solicits nothing).
                effect.requested.clear();
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RequestOccurrence {
            id,
            effect_id,
            digest,
            at_ms: instant,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("request_occurrence for unknown {id} ignored"));
            };
            let Some(effect) = item.effects.iter_mut().find(|e| e.effect_id == *effect_id) else {
                return Some(format!(
                    "request_occurrence for unknown effect on {id} ignored"
                ));
            };
            if effect.digest != *digest {
                return Some(format!(
                    "request_occurrence digest mismatch on {id} ignored (manifest revised)"
                ));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            effect.requested.push(AgendaRequestedRun {
                at_ms: *instant,
                principal: actor.principal,
                kind: actor.kind,
            });
            if effect.requested.len() > MAX_REQUESTED_RUNS_VIEW {
                let drop = effect.requested.len() - MAX_REQUESTED_RUNS_VIEW;
                effect.requested.drain(..drop);
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RecordOccurrence {
            id,
            effect_id,
            occurrence_id,
            state,
            session_id,
            note,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("record_occurrence for unknown {id} ignored"));
            };
            let Some(effect) = item.effects.iter_mut().find(|e| e.effect_id == *effect_id) else {
                return Some(format!(
                    "record_occurrence for unknown effect on {id} ignored"
                ));
            };
            // The attest-then-terminal ordering survives the write-back
            // (Track AO §2.3): the terminal op replaces `last_run`
            // wholesale but CARRIES the attestation forward when it
            // names the occurrence the attest attached to.
            let attestation = effect
                .last_run
                .as_ref()
                .filter(|run| run.occurrence_id == *occurrence_id)
                .and_then(|run| run.attestation.clone());
            let carried = attestation.as_ref().map(|attestation| attestation.outcome);
            effect.last_run = Some(AgendaRun {
                occurrence_id: occurrence_id.clone(),
                state: state.clone(),
                session_id: session_id.clone(),
                at_ms,
                note: note.clone(),
                attestation,
            });
            // The failure streak (G3-pre + the AO Q4 ruled table), from
            // log order alone: attempted non-success counts, success
            // resets — unless the run's own report says otherwise.
            // Attested blocked/abandoned on a transport-`completed` run
            // count +1 (the silent-defeat fix); `partial` is neutral —
            // it neither feeds suspension nor erases a surrounding
            // failure streak; achieved and UNATTESTED reset exactly as
            // today (self-report earns no MORE trust than transport
            // success, and flipping unattested would mass-suspend
            // standing automations that predate the verb — Q4c).
            // `missed` (daemon downtime, not the mandate's fault) and
            // `started` stay neutral. The weight reads the attestation
            // carried at THIS fold step, so a late attest never
            // retro-adjusts a computed streak.
            match state.as_str() {
                "failed" | "unknown" => {
                    effect.consecutive_failures = effect.consecutive_failures.saturating_add(1);
                }
                "completed" => match carried {
                    Some(AttestationOutcome::Blocked) | Some(AttestationOutcome::Abandoned) => {
                        effect.consecutive_failures = effect.consecutive_failures.saturating_add(1);
                    }
                    Some(AttestationOutcome::Partial) => {}
                    Some(AttestationOutcome::Achieved) | None => {
                        effect.consecutive_failures = 0;
                    }
                },
                _ => {}
            }
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::Attest {
            id,
            effect_id,
            occurrence_id,
            outcome,
            note,
            refs,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("attest for unknown {id} ignored"));
            };
            let Some(effect) = item.effects.iter_mut().find(|e| e.effect_id == *effect_id) else {
                return Some(format!("attest for unknown effect on {id} ignored"));
            };
            // Attach last-wins on the SAME occurrence (§2.3): the card
            // shows the run's own report. An attest folding after a
            // NEWER occurrence replaced `last_run` attaches to no card
            // — first-class in the op history, invisible here (the
            // ruled v1 limit). A LATE attest (after the terminal op)
            // attaches for DISPLAY and never touches the streak: the
            // weights were computed at the terminal fold, from log
            // order alone (determinism — late attests never
            // retro-adjust).
            let Some(run) = effect
                .last_run
                .as_mut()
                .filter(|run| run.occurrence_id == *occurrence_id)
            else {
                return Some(format!(
                    "attest for occurrence {occurrence_id} on {id} attaches to no current \
                     run (superseded) — kept as op history"
                ));
            };
            let actor = rec.actor.clone().unwrap_or_default();
            run.attestation = Some(AgendaAttestation {
                outcome: *outcome,
                note: note.clone(),
                refs: refs.clone(),
                at_ms,
                session_id: actor.session_id,
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::Answer {
            id,
            text,
            structured,
        } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("answer for unknown {id} ignored"));
            };
            if item.kind != AgendaKind::Question {
                return Some(format!("answer on non-question {id} ignored"));
            }
            match item.status {
                AgendaStatus::Open => {
                    let actor = rec.actor.clone().unwrap_or_default();
                    item.answer = Some(AgendaAnswer {
                        text: text.clone(),
                        at_ms,
                        principal: actor.principal,
                        session_id: actor.session_id,
                        kind: actor.kind,
                        structured: structured.clone(),
                        // Delivery is a later fact: the supervisor's
                        // delivery arm records it as its own op.
                        delivered: None,
                        // Pickup is also a later, explicit act. Reads do
                        // not mutate this receipt.
                        acknowledged: None,
                    });
                    // A reply resolves the question (an earlier dismissal
                    // is history the answer supersedes).
                    item.dismissed = None;
                    item.status = AgendaStatus::Done;
                    item.completed_ms = Some(at_ms);
                    item.updated_ms = at_ms;
                    None
                }
                AgendaStatus::Done | AgendaStatus::Retired => {
                    Some(format!("answer on resolved {id} ignored"))
                }
            }
        }
        AgendaOp::AcknowledgeAnswer { id } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("acknowledge_answer for unknown {id} ignored"));
            };
            if item.kind != AgendaKind::Question || item.status != AgendaStatus::Done {
                return Some(format!(
                    "acknowledge_answer on unanswered question {id} ignored"
                ));
            }
            let Some(answer) = item.answer.as_mut() else {
                return Some(format!(
                    "acknowledge_answer on {id} without a current answer ignored"
                ));
            };
            if answer.delivered == Some(true) || answer.acknowledged.is_some() {
                return Some(format!(
                    "acknowledge_answer on already picked-up {id} ignored"
                ));
            }
            let actor = rec.actor.clone().unwrap_or_default();
            answer.acknowledged = Some(AgendaAnswerAcknowledgement {
                at_ms,
                principal: actor.principal,
                session_id: actor.session_id,
                kind: actor.kind,
            });
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::RecordAskDelivery { id, delivered, .. } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("record_ask_delivery for unknown {id} ignored"));
            };
            // The marker annotates the CURRENT answer. Reopen cleared the
            // answer view (the log keeps both as history), so a marker
            // arriving after a reopen has nothing to annotate.
            let Some(answer) = item.answer.as_mut() else {
                return Some(format!(
                    "record_ask_delivery on {id} without a current answer ignored"
                ));
            };
            answer.delivered = Some(*delivered);
            item.updated_ms = at_ms;
            None
        }
        AgendaOp::Dismiss { id, action } => {
            let Some(item) = items.get_mut(id) else {
                return Some(format!("dismiss for unknown {id} ignored"));
            };
            if item.kind != AgendaKind::Question {
                return Some(format!("dismiss on non-question {id} ignored"));
            }
            match item.status {
                AgendaStatus::Open => {
                    let actor = rec.actor.clone().unwrap_or_default();
                    item.dismissed = Some(AgendaDismissal {
                        action: action.clone(),
                        at_ms,
                        principal: actor.principal,
                        session_id: actor.session_id,
                        kind: actor.kind,
                    });
                    // Deliberately NOT a lifecycle transition: a parked
                    // question survives dismissal — that's the point.
                    item.updated_ms = at_ms;
                    None
                }
                AgendaStatus::Done | AgendaStatus::Retired => {
                    Some(format!("dismiss on resolved {id} ignored"))
                }
            }
        }
    }
}

/// Render-time judgment of one dependency link: `(satisfied, review)`.
/// A completed target satisfies; a retired target does NOT silently
/// satisfy (review `"target_retired"`); a target absent from the fold —
/// foreign/partial replay — is review `"target_missing"`. Direct status
/// lookup only: cycles need no machinery (every member of a cycle has a
/// non-Done target and simply derives blocked), nothing walks, nothing
/// evaluates, nothing fires.
///
/// This is presentation, deliberately never STORED (the fold product
/// stays pure — the D0-Agenda-Data migration replays the log verbatim).
/// On the wire it now travels only as the serving-seam `blocked_on`
/// decoration ([`AgendaItem::blocked_on`], stamped like `next_fire_ms`,
/// derived in [`super::summary::blocked_on`]); this typed twin exists to
/// PIN the semantics in unit tests (the retire-review and cycle rules).
#[cfg(test)]
pub(crate) fn dependency_state(
    items: &BTreeMap<String, AgendaItem>,
    link: &AgendaDependency,
) -> (bool, Option<&'static str>) {
    match items.get(&link.target_id) {
        None => (false, Some("target_missing")),
        Some(target) => match target.status {
            AgendaStatus::Done => (true, None),
            AgendaStatus::Retired => (false, Some("target_retired")),
            AgendaStatus::Open => (false, None),
        },
    }
}

/// Render-time blocked judgment: an open item with any uncleared blocker
/// or any unsatisfied live dependency. Never stored, never on the wire,
/// never notifies — A3's time lane remains the only thing that fires.
#[cfg(test)]
pub(crate) fn is_blocked(items: &BTreeMap<String, AgendaItem>, item: &AgendaItem) -> bool {
    item.status == AgendaStatus::Open
        && (item.blockers.iter().any(|b| b.cleared.is_none())
            || item
                .relies_on
                .iter()
                .any(|link| !dependency_state(items, link).0))
}

pub(crate) fn counts(items: &BTreeMap<String, AgendaItem>) -> AgendaCounts {
    let mut c = AgendaCounts::default();
    for item in items.values() {
        match item.status {
            AgendaStatus::Open => c.open += 1,
            AgendaStatus::Done => c.done += 1,
            AgendaStatus::Retired => c.retired += 1,
        }
    }
    c
}

/// The manifest vocabulary as [`SessionManifest`]'s OWN schema declares
/// it — the single source both edit-lane mirrors are pinned to (the
/// propose command here in `types`, the dashboard edit form's field
/// markers in `web_gateway::static_assets`). Derive, don't mirror: a
/// new manifest field fails both parity pins until each mirror
/// acknowledges it by name.
#[cfg(test)]
pub(crate) fn session_manifest_schema_fields() -> std::collections::BTreeSet<String> {
    let schema = serde_json::to_value(schemars::schema_for!(SessionManifest))
        .expect("manifest schema serializes");
    schema["properties"]
        .as_object()
        .expect("manifest schema declares properties")
        .keys()
        .cloned()
        .collect()
}
