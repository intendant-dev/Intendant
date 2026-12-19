//! The Memory service: propose / search / read over a local plane,
//! with reducer-derived status and effective durability on every
//! view.

use std::collections::BTreeMap;

#[cfg(test)]
use owner_plane_core::cbor;
use owner_plane_core::shapes::envelope::ActorKind;
use owner_plane_core::shapes::memory::{BasicVerdict, Mclaim, Mjudge};
use owner_plane_core::shapes::{Class, Kind, ToValue, Verb};

use crate::access::actor::{ActorBinding, ActorKind as GateActorKind};

use super::plane::EphemeralPlane;
use super::types::{
    hex32, ClaimProvenance, ClaimView, JudgeArgs, JudgmentView, MemoryError, ProposeArgs,
    SearchArgs, MAX_REASON_CHARS, MINTED_VERDICTS,
};

/// Search results are hard-capped regardless of the caller's ask
/// (§6.5: bounded retrieval — no whole-store reads through this API).
const SEARCH_LIMIT_CEILING: usize = 50;

/// What the service records about a claim it minted: the plaintext it
/// authored (the mint side holds the plaintext; ops carry it in the
/// signed body) keyed by the accepted op hash. Status is NEVER stored
/// here — it is derived from the fold at read time.
struct ClaimRecord {
    kind: Kind,
    statement: String,
    sensitivity: Class,
    session: Option<String>,
    project: Option<String>,
    model: Option<String>,
    labels: Vec<String>,
    created_ms: u64,
    proposed_by: ClaimProvenance,
}

fn parse_vocab<T: Copy>(
    what: &'static str,
    got: &str,
    all: &'static [T],
    as_str: fn(T) -> &'static str,
) -> Result<T, MemoryError> {
    all.iter()
        .copied()
        .find(|v| as_str(*v) == got)
        .ok_or_else(|| MemoryError::Vocabulary {
            what,
            got: got.to_string(),
            allowed: all
                .iter()
                .map(|v| as_str(*v))
                .collect::<Vec<_>>()
                .join(", "),
        })
}

/// Does `p` — validated lowercase hex — prefix-match `key`'s 64-char
/// lowercase hex form? Compared nibble-wise, so the hex string is
/// never materialized per candidate.
fn hex_prefix_matches(key: &[u8; 32], p: &str) -> bool {
    if p.len() > 64 {
        return false;
    }
    p.bytes().enumerate().all(|(i, c)| {
        let nibble = if i % 2 == 0 {
            key[i / 2] >> 4
        } else {
            key[i / 2] & 0x0f
        };
        c == b"0123456789abcdef"[nibble as usize]
    })
}

/// What the service records about a judgment it minted or recovered,
/// keyed alongside claims by the accepted op hash. Whether a judgment
/// COUNTS is never stored — the claim's derived status is the fold's
/// answer; the record exists so history renders every §11.2-recorded
/// judgment ("recorded and surfaced", counting or not).
struct JudgmentRecord {
    id: [u8; 32],
    verdict: String,
    target: [u8; 32],
    replacement: Option<[u8; 32]>,
    reason: Option<String>,
    at_ms: u64,
    judged_by: ClaimProvenance,
    policy: String,
}

pub(crate) struct MemoryService {
    plane: EphemeralPlane,
    claims: BTreeMap<[u8; 32], ClaimRecord>,
    /// Judgment history in append order (the plane's item order —
    /// rebuilt in the same order on reopen, so live and recovered
    /// views agree; ruling R2).
    judgments: Vec<JudgmentRecord>,
    /// P1.8: the durable custody store, when this daemon runs the
    /// durable plane (macOS — multi-platform custody stays full Gate
    /// B, so other OSes run ephemeral and say so). `None` = ephemeral.
    store: Option<super::store::DurableStore>,
}

impl MemoryService {
    /// Bootstrap an in-memory plane and an empty claim registry.
    pub(crate) fn new() -> Result<MemoryService, MemoryError> {
        Ok(MemoryService {
            plane: EphemeralPlane::bootstrap()?,
            claims: BTreeMap::new(),
            judgments: Vec::new(),
            store: None,
        })
    }

    /// P1.8: open (or create) the DURABLE plane at `dir`. Reopen
    /// recovers the op set through the stamped walker + fold and
    /// rebuilds the claim registry from the recovered op bodies.
    pub(crate) fn new_durable(
        dir: &std::path::Path,
    ) -> Result<MemoryService, super::store::StoreError> {
        use super::store::{DurableStore, RecoveredStore};
        if dir.join("custody.v1.json").exists() {
            let RecoveredStore {
                store,
                resume,
                items,
            } = DurableStore::open(dir)?;
            let plane = EphemeralPlane::resume(&resume, items)?;
            let claims = Self::rebuild_claims(&plane)?;
            let judgments = Self::rebuild_judgments(&plane);
            Ok(MemoryService {
                plane,
                claims,
                judgments,
                store: Some(store),
            })
        } else {
            let (plane, custody) = EphemeralPlane::bootstrap_with_custody()?;
            let store = DurableStore::create_from_ceremony(dir, &plane, custody)?;
            Ok(MemoryService {
                plane,
                claims: BTreeMap::new(),
                judgments: Vec::new(),
                store: Some(store),
            })
        }
    }

    /// The honest per-mode durability label every view carries.
    pub(crate) fn durability_label(&self) -> &'static str {
        if self.store.is_some() {
            "durable"
        } else {
            "ephemeral"
        }
    }

    /// Rebuild the claim registry from recovered ops: decode each held
    /// `m.claim` body (reducer-side Node walk — write-with-core /
    /// read-with-reducer, the differential spirit) and re-derive
    /// provenance from the op envelope. Envelope truth is what
    /// survives a restart: agent-session/peer actors keep their
    /// gate-named principals verbatim; `human`/`daemon` actors carry
    /// the O8 device identity, so they surface as `dashboard` /
    /// `unattributed` WITHOUT a principal (documented collapse — the
    /// live-path exit criterion is unaffected).
    fn rebuild_claims(
        plane: &EphemeralPlane,
    ) -> Result<BTreeMap<[u8; 32], ClaimRecord>, MemoryError> {
        use owner_plane_reducer::envelope::parse_op;
        let mut claims = BTreeMap::new();
        for raw in plane.held_items().values() {
            let Ok(op) = parse_op(raw) else { continue };
            if op.header.operation_type != Mclaim::OP_TYPE {
                continue;
            }
            let body = op.body.clone();
            let text = |k: &str| body.get(k).and_then(|v| v.as_text().map(|t| t.to_string()));
            let prov_node = body.get("provenance");
            let prov_text = |k: &str| {
                prov_node
                    .as_ref()
                    .and_then(|p| p.get(k))
                    .and_then(|v| v.as_text().map(|t| t.to_string()))
            };
            let kind_str = text("kind").unwrap_or_default();
            let sens_str = text("sensitivity").unwrap_or_default();
            let kind = parse_vocab("kind", &kind_str, Kind::ALL, Kind::as_str)?;
            let sensitivity = parse_vocab("sensitivity", &sens_str, Class::ALL, Class::as_str)?;
            let labels = body
                .get("labels")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|n| n.as_text().map(|t| t.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let proposed_by = match op.header.actor_kind {
                // The envelope carries the PRINCIPAL verbatim; the
                // gate-bound session is not re-attestable across a
                // restart (the body's `session` is the writer's context
                // claim, not attribution), so recovered provenance
                // collapses `session` to None — documented, and the
                // live-path exit criterion is unaffected.
                "agent-session" => ClaimProvenance {
                    v: 1,
                    actor: "agent_session".into(),
                    principal: Some(op.header.actor_id.to_string()),
                    session: None,
                },
                "peer" => ClaimProvenance {
                    v: 1,
                    actor: "peer".into(),
                    principal: Some(op.header.actor_id.to_string()),
                    session: None,
                },
                "human" => ClaimProvenance {
                    v: 1,
                    actor: "dashboard".into(),
                    principal: None,
                    session: None,
                },
                _ => ClaimProvenance {
                    v: 1,
                    actor: "unattributed".into(),
                    principal: None,
                    session: None,
                },
            };
            claims.insert(
                op.op_hash(),
                ClaimRecord {
                    kind,
                    statement: text("statement").unwrap_or_default(),
                    sensitivity,
                    session: prov_text("session"),
                    project: prov_text("project"),
                    model: prov_text("model"),
                    labels,
                    created_ms: op.header.created_ms,
                    proposed_by,
                },
            );
        }
        Ok(claims)
    }

    /// Rebuild the judgment history from recovered ops, in the log's
    /// append order. Provenance is envelope truth in the DURABLE
    /// identity vocabulary (ruling R2): `human` → `owner` (the O4
    /// shape the judgment seal mints — a dashboard-vs-ctl surface
    /// distinction cannot survive restart, so the live path records
    /// the same collapse), attested/`agent-session` → `session`,
    /// `peer` → `peer`, anything else (a bare non-human writer, whose
    /// judgments are D-201-inert but §11.2 "recorded and surfaced")
    /// → `unattributed`.
    fn rebuild_judgments(plane: &EphemeralPlane) -> Vec<JudgmentRecord> {
        use owner_plane_reducer::envelope::parse_op;
        let mut judgments = Vec::new();
        for raw in plane.held_items().values() {
            let Ok(op) = parse_op(raw) else { continue };
            if op.header.operation_type != Mjudge::OP_TYPE {
                continue;
            }
            let body = op.body.clone();
            let text = |k: &str| body.get(k).and_then(|v| v.as_text().map(|t| t.to_string()));
            let bytes32 = |k: &str| body.get(k).and_then(|v| v.bytes_n::<32>());
            let Some(target) = bytes32("target") else {
                continue;
            };
            let judged_by = match op.header.actor_kind {
                "human" => ClaimProvenance {
                    v: 1,
                    actor: "owner".into(),
                    principal: None,
                    session: None,
                },
                "agent-session" => ClaimProvenance {
                    v: 1,
                    actor: "session".into(),
                    principal: Some(op.header.actor_id.to_string()),
                    session: None,
                },
                "peer" => ClaimProvenance {
                    v: 1,
                    actor: "peer".into(),
                    principal: Some(op.header.actor_id.to_string()),
                    session: None,
                },
                _ => ClaimProvenance {
                    v: 1,
                    actor: "unattributed".into(),
                    principal: None,
                    session: None,
                },
            };
            judgments.push(JudgmentRecord {
                id: op.op_hash(),
                verdict: text("verdict").unwrap_or_default(),
                target,
                replacement: bytes32("replacement"),
                reason: text("reason"),
                at_ms: op.header.created_ms,
                judged_by,
                policy: body
                    .get("policy")
                    .and_then(|p| p.get("id"))
                    .and_then(|v| v.as_text().map(|t| t.to_string()))
                    .unwrap_or_default(),
            });
        }
        judgments
    }

    /// The plane id (hex) — logged at wiring so an operator can tell
    /// one plane incarnation from the next (especially in ephemeral
    /// mode, where a restart mints a new plane).
    pub(crate) fn plane_id_hex(&self) -> String {
        hex32(&self.plane.plane_id)
    }

    /// The tenant-edge write authorization (seam ruling Q4: rings are
    /// an authorization decision made HERE, from the gate-resolved
    /// actor kind on top of the pre-dispatch IAM gate — never a field
    /// of the seam type). Owner surfaces — the dashboard and the
    /// owner's own local processes — may reach every write verb the
    /// service exposes; supervised agent sessions, federated peers,
    /// daemon-internal tasks (`ActorKind::Daemon`, Track PR ruling:
    /// never owner-surface at any tenant edge), and unattributed
    /// callers are ring-2 writers: they AUTHOR candidates (`propose`)
    /// and nothing else. Judgment, pin, and curation verbs stay
    /// owner-side, and the denial is a named outcome (§C.2
    /// discipline), never a silent downgrade.
    fn authorize_write(actor: &ActorBinding, verb: Verb) -> Result<(), MemoryError> {
        let owner_surface = matches!(
            actor.kind,
            GateActorKind::Dashboard | GateActorKind::LocalProcess
        );
        // The agent lane (enrolled R1 agent clients) is deliberately
        // not admitted at the memory edge in its first cut — not even
        // propose. Which memory verbs a foreign agent principal may
        // exercise is an owner ruling that has not been made; the peer
        // propose admission was its own ruling and the classes are
        // distinct by construction. Refused by name so the choice is
        // visible, not a fall-through.
        if matches!(actor.kind, GateActorKind::Agent) {
            return Err(MemoryError::NotPermitted {
                verb: verb.as_str(),
                actor: actor.kind.as_str(),
            });
        }
        if owner_surface || verb == Verb::Propose {
            return Ok(());
        }
        Err(MemoryError::NotPermitted {
            verb: verb.as_str(),
            actor: actor.kind.as_str(),
        })
    }

    /// Map the gate-resolved actor onto the kernel envelope's closed
    /// actor vocabulary. O8 constrains `human`/`daemon`/`browser`/
    /// `service` actor ids to the writer device id (`tenant_op` fills
    /// it for `None`); `agent-session`/`peer` ids are free-form and
    /// carry the gate-named IAM principal verbatim. Ops seal
    /// UNATTESTED in this build: an unattested non-human actor has no
    /// §11.4 class, so ring-2 judgments would be fold-inert even if
    /// one got past [`Self::authorize_write`] — attestation (the
    /// session path to status influence) is a deliberate later
    /// decision that lands with the judgment surfaces it affects.
    fn envelope_actor(actor: &ActorBinding) -> (ActorKind, Option<String>) {
        match actor.kind {
            // The human at an authenticated dashboard surface.
            GateActorKind::Dashboard => (ActorKind::Human, None),
            // The owner's box-local software, internal dispatch that
            // states no actor, and the daemon's own scheduled tasks:
            // the daemon device itself. (An unattested daemon actor has
            // no §11.4 class — D-201 keeps any such judgment fold-inert,
            // the kernel's own backstop.)
            GateActorKind::LocalProcess | GateActorKind::Unattributed | GateActorKind::Daemon => {
                (ActorKind::Daemon, None)
            }
            GateActorKind::AgentSession => (
                ActorKind::AgentSession,
                actor.principal_id.clone().or_else(|| {
                    // Principal-less bindings cannot arise from the
                    // gates (`from_principal` always names one); keep
                    // the session identity rather than fabricating.
                    actor.session_id.clone()
                }),
            ),
            GateActorKind::Peer => (ActorKind::Peer, actor.principal_id.clone()),
            // Unreachable while `authorize_write` refuses the agent
            // lane by name above. Kept total instead of panicking: the
            // kernel vocabulary has no agent class yet, so a future
            // admission ruling maps here deliberately — until then the
            // free-form id still carries the full agent principal, so
            // even a bug that reached this arm stays id-honest.
            GateActorKind::Agent => (ActorKind::Peer, actor.principal_id.clone()),
        }
    }

    /// The single choke point every write verb seals through:
    /// authorize at the tenant edge, map the actor onto the envelope,
    /// then mint + admit. Future write surfaces (judgments, pins,
    /// curation) MUST route through here — never `plane.tenant_op`
    /// directly — so the ring rules cannot be bypassed.
    fn seal_write(
        &mut self,
        actor: &ActorBinding,
        verb: Verb,
        op_type: &str,
        body: owner_plane_core::cbor::Value,
    ) -> Result<[u8; 32], MemoryError> {
        Self::authorize_write(actor, verb)?;
        let (actor_kind, actor_id) = Self::envelope_actor(actor);
        self.plane.tenant_op(actor_kind, actor_id, op_type, body)
    }

    /// The judgment-class choke (ruling R1, 2026-07-20) — the ONLY
    /// path that seals an `m.judge` op, and the ONLY place the HUMAN
    /// envelope actor is minted. Structure IS the enforcement
    /// (condition 1): the ring check runs first, so a ring-2 caller
    /// takes the named `actor-not-permitted` denial and can never
    /// reach the human seal below (condition 2's test pins it); the
    /// verb is fixed at `judge.full` here, never caller input. An
    /// owner-surface invocation — dashboard or the owner's local
    /// shell — IS the owner-at-the-box posture D-47 names, so the op
    /// carries O4 human evidence: `kind: "human"`, id = the writer
    /// device (O8, filled by `tenant_op`), `attested_by` ABSENT.
    /// Authoring ops keep [`Self::envelope_actor`]'s mapping — the
    /// narrowness is the point (judgments express authority the edge
    /// verified; proposals carry diary provenance and need none).
    /// Even bypassed, the kernel's D-201 keeps a bare-daemon
    /// judgment fold-inert — belt and suspenders.
    fn seal_judgment(
        &mut self,
        actor: &ActorBinding,
        body: &Mjudge,
    ) -> Result<[u8; 32], MemoryError> {
        Self::authorize_write(actor, Verb::JudgeFull)?;
        self.plane
            .tenant_op(ActorKind::Human, None, Mjudge::OP_TYPE, body.to_value())
    }

    /// P1.8 durability lockstep (§6.2 L1) shared by every sealing
    /// path: the write ACKs only after its sealed item is flushed; on
    /// a store failure the in-memory admission is RETRACTED (nothing
    /// unpersisted is ever exposed) and the named outcome surfaces.
    fn persist_admitted(&mut self, op_hash: &[u8; 32]) -> Result<(), MemoryError> {
        if let Some(store) = &mut self.store {
            let op_bytes = self
                .plane
                .held_items()
                .values()
                .last()
                .expect("the op just admitted is held")
                .clone();
            if let Err(e) = store.append_sealed_op(&op_bytes) {
                self.plane.retract_unpersisted(op_hash)?;
                return Err(MemoryError::InvalidArg(e.to_string()));
            }
        }
        Ok(())
    }

    /// Author a claim (`propose` — the candidate lane; `assert` is a
    /// separate verb this build does not expose). The claim enters as
    /// a `candidate` and only judgments move its derived status.
    /// `actor` is the gate-resolved binding the dispatch edge carried
    /// in — attribution never comes from `args`.
    pub(crate) fn propose(
        &mut self,
        args: ProposeArgs,
        actor: &ActorBinding,
    ) -> Result<ClaimView, MemoryError> {
        if args.statement.trim().is_empty() {
            return Err(MemoryError::InvalidArg(
                "statement must be non-empty".into(),
            ));
        }
        let kind = parse_vocab("kind", &args.kind, Kind::ALL, Kind::as_str)?;
        let sensitivity = parse_vocab("sensitivity", &args.sensitivity, Class::ALL, Class::as_str)?;
        let created_ms = now_ms();
        // Session CONTEXT is the writer's statement; when unstated it
        // defaults from the gate-bound session (never from dispatch
        // parameters or query echoes — those may carry unbound ids).
        let session = args.session.clone().or_else(|| actor.session_id.clone());
        let proposed_by = ClaimProvenance::from_binding(actor);
        let body = Mclaim {
            kind,
            statement: args.statement.clone(),
            sensitivity,
            observed_at_ms: Some(created_ms),
            valid_from_ms: None,
            valid_until_ms: None,
            expires_at_ms: None,
            session: session.clone(),
            project: args.project.clone(),
            model: args.model.clone(),
            evidence: vec![],
            supersedes: None,
            labels: if args.labels.is_empty() {
                None
            } else {
                Some(args.labels.clone())
            },
        };
        let op_hash = self.seal_write(actor, Verb::Propose, Mclaim::OP_TYPE, body.to_value())?;
        self.persist_admitted(&op_hash)?;
        self.claims.insert(
            op_hash,
            ClaimRecord {
                kind,
                statement: args.statement,
                sensitivity,
                session,
                project: args.project,
                model: args.model,
                labels: args.labels,
                created_ms,
                proposed_by,
            },
        );
        Ok(self.view(&op_hash, &self.claims[&op_hash]))
    }

    /// Bounded lexical search. Candidates are excluded unless opted
    /// into, and every result carries its derived status (§6.5).
    pub(crate) fn search(&self, args: &SearchArgs) -> Vec<ClaimView> {
        let limit = args.limit.clamp(1, SEARCH_LIMIT_CEILING);
        let needle = args.query.to_lowercase();
        let mut out = Vec::new();
        for (op_hash, rec) in &self.claims {
            if !needle.is_empty() {
                let hay = format!(
                    "{} {} {}",
                    rec.statement.to_lowercase(),
                    rec.labels.join(" ").to_lowercase(),
                    rec.kind.as_str()
                );
                if !hay.contains(&needle) {
                    continue;
                }
            }
            // Derive the status BEFORE building the view: excluded
            // candidates never pay for the view's clones.
            let status = self.claim_status_of(op_hash);
            if status == "candidate" && !args.include_candidates {
                continue;
            }
            out.push(self.view_with_status(op_hash, rec, status));
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// Read one claim by id prefix (≥ 8 hex chars of the op hash).
    pub(crate) fn read(&self, id_prefix: &str) -> Result<ClaimView, MemoryError> {
        let op_hash = self.resolve(id_prefix)?;
        Ok(self.view(&op_hash, &self.claims[&op_hash]))
    }

    /// Resolve a claim id prefix (≥ 8 hex chars) to its op hash —
    /// shared by read and every judgment target/replacement lookup.
    fn resolve(&self, id_prefix: &str) -> Result<[u8; 32], MemoryError> {
        let p = id_prefix.to_lowercase();
        if p.len() < 8 || !p.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(MemoryError::InvalidArg(
                "id prefix must be at least 8 hex characters".into(),
            ));
        }
        let matches: Vec<&[u8; 32]> = self
            .claims
            .keys()
            .filter(|hash| hex_prefix_matches(hash, &p))
            .collect();
        match matches.len() {
            0 => Err(MemoryError::NotFound(id_prefix.into())),
            1 => Ok(*matches[0]),
            n => Err(MemoryError::Ambiguous(id_prefix.into(), n)),
        }
    }

    /// Judge a claim (owner curation): seal one attributed `m.judge`
    /// op through the R1 choke and return the target's refreshed view
    /// — derived status visibly moved iff the fold counted it. The
    /// polref is stamped from the target space's binding, never
    /// caller input (§11.3; a mismatch would pend `policy-missing`).
    pub(crate) fn judge(
        &mut self,
        args: JudgeArgs,
        actor: &ActorBinding,
    ) -> Result<ClaimView, MemoryError> {
        if let Some(reason) = &args.reason {
            let n = reason.chars().count();
            if n > MAX_REASON_CHARS {
                return Err(MemoryError::InvalidArg(format!(
                    "reason is {n} chars (cap {MAX_REASON_CHARS}) — shorten it; \
                     the full rationale can live in a claim or evidence"
                )));
            }
        }
        let target = self.resolve(&args.id)?;
        let policy = self.plane.home_status_policy();
        let policy_id = policy.id.clone();
        let body = match args.verdict.as_str() {
            v @ ("accept" | "dispute" | "retire") => {
                if args.replacement.is_some() {
                    return Err(MemoryError::InvalidArg(format!(
                        "replacement only applies to supersede (verdict: {v})"
                    )));
                }
                let verdict = match v {
                    "accept" => BasicVerdict::Accept,
                    "dispute" => BasicVerdict::Dispute,
                    _ => BasicVerdict::Retire,
                };
                Mjudge::Basic {
                    verdict,
                    target,
                    policy,
                    reason: args.reason.clone(),
                    evidence: None,
                }
            }
            "supersede" => {
                let Some(replacement_prefix) = args.replacement.as_deref() else {
                    return Err(MemoryError::InvalidArg(
                        "supersede requires replacement (the superseding claim's id)".into(),
                    ));
                };
                let replacement = self.resolve(replacement_prefix)?;
                if replacement == target {
                    return Err(MemoryError::InvalidArg(
                        "a claim cannot supersede itself".into(),
                    ));
                }
                Mjudge::Supersede {
                    target,
                    replacement,
                    policy,
                    reason: args.reason.clone(),
                }
            }
            // The kernel vocabulary this build deliberately does not
            // mint: retract (author/agent-lane machinery, surfaced
            // read-only in v1), raise_class / declassify (fail-closed
            // classification arms, §C.2). Named rejection, never a
            // coerced or silently dropped verdict.
            other => {
                return Err(MemoryError::Vocabulary {
                    what: "verdict",
                    got: other.to_string(),
                    allowed: MINTED_VERDICTS.join(", "),
                })
            }
        };
        let op_hash = self.seal_judgment(actor, &body)?;
        self.persist_admitted(&op_hash)?;
        self.judgments.push(JudgmentRecord {
            id: op_hash,
            verdict: args.verdict.clone(),
            target,
            replacement: match &body {
                Mjudge::Supersede { replacement, .. } => Some(*replacement),
                _ => None,
            },
            reason: args.reason,
            // The sealed op's own HLC millisecond — exactly what a
            // restart recovers from the header (ruling R2: live and
            // rebuilt views agree).
            at_ms: self.plane.last_hlc_ms(),
            // The durable identity the envelope carries: the owner
            // (R2 — rebuild maps `human` → `owner` identically).
            judged_by: ClaimProvenance {
                v: 1,
                actor: "owner".into(),
                principal: None,
                session: None,
            },
            policy: policy_id,
        });
        Ok(self.view(&target, &self.claims[&target]))
    }

    /// Judgment history for one claim, oldest first (append order).
    fn judgments_for(&self, claim: &[u8; 32]) -> Vec<JudgmentView> {
        self.judgments
            .iter()
            .filter(|j| j.target == *claim)
            .map(|j| JudgmentView {
                id: hex32(&j.id),
                verdict: j.verdict.clone(),
                target: hex32(&j.target),
                replacement: j.replacement.as_ref().map(hex32),
                reason: j.reason.clone(),
                at_ms: j.at_ms,
                judged_by: j.judged_by.clone(),
                policy: j.policy.clone(),
            })
            .collect()
    }

    /// The reducer-derived status a view carries ("pending" until the
    /// fold speaks) — derived at read time, never stored.
    fn claim_status_of(&self, op_hash: &[u8; 32]) -> &'static str {
        self.plane.claim_status(op_hash).unwrap_or("pending")
    }

    fn view(&self, op_hash: &[u8; 32], rec: &ClaimRecord) -> ClaimView {
        let mut view = self.view_with_status(op_hash, rec, self.claim_status_of(op_hash));
        view.judgments = self.judgments_for(op_hash);
        view
    }

    fn view_with_status(
        &self,
        op_hash: &[u8; 32],
        rec: &ClaimRecord,
        status: &'static str,
    ) -> ClaimView {
        ClaimView {
            id: hex32(op_hash),
            kind: rec.kind.as_str().into(),
            statement: rec.statement.clone(),
            sensitivity: rec.sensitivity.as_str().into(),
            status: status.into(),
            session: rec.session.clone(),
            project: rec.project.clone(),
            model: rec.model.clone(),
            labels: rec.labels.clone(),
            created_ms: rec.created_ms,
            proposed_by: rec.proposed_by.clone(),
            durability: self.durability_label().into(),
            // Lean by construction (search results); [`Self::view`]
            // attaches history for single-claim views.
            judgments: Vec::new(),
        }
    }

    /// Test seam for the space-denial exit test: a claim aimed at the
    /// AUDIT space, which the ordinary writer grant does not cover.
    #[cfg(test)]
    fn tenant_op_for_test_in_audit_space(&mut self) -> Result<[u8; 32], MemoryError> {
        let body = Mclaim {
            kind: Kind::Observation,
            statement: "wrong space".into(),
            sensitivity: Class::Private,
            observed_at_ms: Some(1),
            valid_from_ms: None,
            valid_until_ms: None,
            expires_at_ms: None,
            session: None,
            project: None,
            model: None,
            evidence: vec![],
            supersedes: None,
            labels: None,
        };
        self.plane.tenant_op_in_space_for_test(
            self.plane.audit_space,
            Mclaim::OP_TYPE,
            body.to_value(),
        )
    }

    /// Test seam: seal an arbitrary Memory-tenant op on the plane as
    /// the bare daemon actor, BYPASSING the tenant-edge authorization
    /// (the D-201 inert-judgment and §C.2 named-outcome tests exercise
    /// kernel semantics directly, without a public verb existing yet).
    #[cfg(test)]
    pub(crate) fn tenant_op_for_test(
        &mut self,
        op_type: &str,
        body: cbor::Value,
    ) -> Result<[u8; 32], MemoryError> {
        self.plane.tenant_op(ActorKind::Daemon, None, op_type, body)
    }
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
