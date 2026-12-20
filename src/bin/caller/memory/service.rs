//! The Memory service: propose / judge / search / read over a local
//! append-only claim log with derived status and effective durability
//! on every view.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

use crate::access::actor::{ActorBinding, ActorKind as GateActorKind};

use super::store::{rand32, unhex32, DurableStore, JournalEntry, StoreError};
use super::types::{
    hex32, ClaimProvenance, ClaimView, JudgeArgs, JudgmentView, MemoryError, ProposeArgs,
    SearchArgs, MAX_REASON_CHARS, MINTED_VERDICTS,
};

/// Search results are hard-capped regardless of the caller's ask.
const SEARCH_LIMIT_CEILING: usize = 50;

const KINDS: &[&str] = &[
    "observation",
    "decision",
    "episode",
    "procedure",
    "preference",
];

const SENSITIVITIES: &[&str] = &["public", "internal", "private", "sensitive"];

const DEFAULT_POLICY: &str = "workflow-v1";

struct ClaimRecord {
    kind: String,
    statement: String,
    sensitivity: String,
    session: Option<String>,
    project: Option<String>,
    model: Option<String>,
    labels: Vec<String>,
    created_ms: u64,
    proposed_by: ClaimProvenance,
}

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

fn validate_vocab(
    what: &'static str,
    got: &str,
    allowed: &'static [&'static str],
) -> Result<&'static str, MemoryError> {
    allowed
        .iter()
        .copied()
        .find(|&v| v == got)
        .ok_or_else(|| MemoryError::Vocabulary {
            what,
            got: got.to_string(),
            allowed: allowed.join(", "),
        })
}

/// Prefix-match lowercase hex `p` against a 32-byte key without allocating.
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

fn mint_id(domain: &[u8], plane_id: &[u8; 32], ts_ms: u64, payload: &[u8]) -> [u8; 32] {
    let mut nonce = [0u8; 16];
    {
        use rand::RngCore;
        rand::rngs::OsRng.fill_bytes(&mut nonce);
    }
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(plane_id);
    hasher.update(ts_ms.to_be_bytes());
    hasher.update(nonce);
    hasher.update(payload);
    hasher.finalize().into()
}

pub(crate) struct MemoryService {
    plane_id: [u8; 32],
    claims: BTreeMap<[u8; 32], ClaimRecord>,
    judgments: Vec<JudgmentRecord>,
    store: Option<DurableStore>,
}

impl MemoryService {
    /// Bootstrap an in-memory store with a fresh random plane id.
    pub(crate) fn new() -> Result<MemoryService, MemoryError> {
        Ok(MemoryService {
            plane_id: rand32(),
            claims: BTreeMap::new(),
            judgments: Vec::new(),
            store: None,
        })
    }

    /// Open (or create) the durable JSONL store at `dir` and replay its entries.
    pub(crate) fn new_durable(dir: &std::path::Path) -> Result<MemoryService, StoreError> {
        let (store, plane_id, entries) = DurableStore::open_or_create(dir)?;
        let mut claims = BTreeMap::new();
        let mut judgments = Vec::new();
        for entry in entries {
            match entry {
                JournalEntry::Claim {
                    id,
                    kind,
                    statement,
                    sensitivity,
                    session,
                    project,
                    model,
                    labels,
                    created_ms,
                    proposed_by,
                } => {
                    let Some(id_bytes) = unhex32(&id) else {
                        return Err(StoreError::LogCorrupt {
                            file: "claims.jsonl",
                            why: format!("invalid claim id {id:?}"),
                        });
                    };
                    claims.insert(
                        id_bytes,
                        ClaimRecord {
                            kind,
                            statement,
                            sensitivity,
                            session,
                            project,
                            model,
                            labels,
                            created_ms,
                            proposed_by,
                        },
                    );
                }
                JournalEntry::Judgment {
                    id,
                    verdict,
                    target,
                    replacement,
                    reason,
                    at_ms,
                    judged_by,
                    policy,
                } => {
                    let Some(id_bytes) = unhex32(&id) else {
                        return Err(StoreError::LogCorrupt {
                            file: "claims.jsonl",
                            why: format!("invalid judgment id {id:?}"),
                        });
                    };
                    let Some(target_bytes) = unhex32(&target) else {
                        return Err(StoreError::LogCorrupt {
                            file: "claims.jsonl",
                            why: format!("invalid judgment target {target:?}"),
                        });
                    };
                    let replacement_bytes = match replacement {
                        Some(ref r) => Some(unhex32(r).ok_or_else(|| StoreError::LogCorrupt {
                            file: "claims.jsonl",
                            why: format!("invalid judgment replacement {r:?}"),
                        })?),
                        None => None,
                    };
                    judgments.push(JudgmentRecord {
                        id: id_bytes,
                        verdict,
                        target: target_bytes,
                        replacement: replacement_bytes,
                        reason,
                        at_ms,
                        judged_by,
                        policy,
                    });
                }
            }
        }
        Ok(MemoryService {
            plane_id,
            claims,
            judgments,
            store: Some(store),
        })
    }

    pub(crate) fn durability_label(&self) -> &'static str {
        if self.store.is_some() {
            "durable"
        } else {
            "ephemeral"
        }
    }

    pub(crate) fn plane_id_hex(&self) -> String {
        hex32(&self.plane_id)
    }

    /// Owner surfaces (dashboard + owner's local processes) may propose
    /// and judge. Supervised agent sessions, peers, daemon tasks, and
    /// unattributed callers may propose candidates only. Enrolled R1
    /// foreign agent clients are refused by name.
    fn authorize_write(actor: &ActorBinding, verb: &'static str) -> Result<(), MemoryError> {
        let owner_surface = matches!(
            actor.kind,
            GateActorKind::Dashboard | GateActorKind::LocalProcess
        );
        if matches!(actor.kind, GateActorKind::Agent) {
            return Err(MemoryError::NotPermitted {
                verb,
                actor: actor.kind.as_str(),
            });
        }
        if owner_surface || verb == "propose" {
            return Ok(());
        }
        Err(MemoryError::NotPermitted {
            verb,
            actor: actor.kind.as_str(),
        })
    }

    /// Author a candidate claim. Only judgments move its derived status.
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
        let kind = validate_vocab("kind", &args.kind, KINDS)?;
        let sensitivity = validate_vocab("sensitivity", &args.sensitivity, SENSITIVITIES)?;
        Self::authorize_write(actor, "propose")?;

        let created_ms = now_ms();
        let session = args.session.clone().or_else(|| actor.session_id.clone());
        let proposed_by = ClaimProvenance::from_binding(actor);
        let id = mint_id(
            b"intendant-memory-claim-v1",
            &self.plane_id,
            created_ms,
            args.statement.as_bytes(),
        );

        let entry = JournalEntry::Claim {
            id: hex32(&id),
            kind: kind.into(),
            statement: args.statement.clone(),
            sensitivity: sensitivity.into(),
            session: session.clone(),
            project: args.project.clone(),
            model: args.model.clone(),
            labels: args.labels.clone(),
            created_ms,
            proposed_by: proposed_by.clone(),
        };
        if let Some(store) = &mut self.store {
            store
                .append(&entry)
                .map_err(|e| MemoryError::InvalidArg(e.to_string()))?;
        }

        self.claims.insert(
            id,
            ClaimRecord {
                kind: kind.into(),
                statement: args.statement,
                sensitivity: sensitivity.into(),
                session,
                project: args.project,
                model: args.model,
                labels: args.labels,
                created_ms,
                proposed_by,
            },
        );
        Ok(self.view(&id, &self.claims[&id]))
    }

    /// Bounded lexical search. Candidates are excluded unless opted in.
    pub(crate) fn search(&self, args: &SearchArgs) -> Vec<ClaimView> {
        let limit = args.limit.clamp(1, SEARCH_LIMIT_CEILING);
        let needle = args.query.to_lowercase();
        let mut out = Vec::new();
        for (id, rec) in &self.claims {
            if !needle.is_empty() {
                let hay = format!(
                    "{} {} {}",
                    rec.statement.to_lowercase(),
                    rec.labels.join(" ").to_lowercase(),
                    rec.kind
                );
                if !hay.contains(&needle) {
                    continue;
                }
            }
            let status = self.claim_status_of(id);
            if status == "candidate" && !args.include_candidates {
                continue;
            }
            out.push(self.view_with_status(id, rec, status));
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// Read one claim by id prefix (>= 8 hex chars).
    pub(crate) fn read(&self, id_prefix: &str) -> Result<ClaimView, MemoryError> {
        let id = self.resolve(id_prefix)?;
        Ok(self.view(&id, &self.claims[&id]))
    }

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

    /// Judge a claim (owner curation).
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
        let replacement = match args.verdict.as_str() {
            v @ ("accept" | "dispute" | "retire") => {
                if args.replacement.is_some() {
                    return Err(MemoryError::InvalidArg(format!(
                        "replacement only applies to supersede (verdict: {v})"
                    )));
                }
                None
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
                Some(replacement)
            }
            other => {
                return Err(MemoryError::Vocabulary {
                    what: "verdict",
                    got: other.to_string(),
                    allowed: MINTED_VERDICTS.join(", "),
                });
            }
        };

        Self::authorize_write(actor, "judge.full")?;

        let at_ms = now_ms();
        let id = mint_id(
            b"intendant-memory-judge-v1",
            &self.plane_id,
            at_ms,
            args.verdict.as_bytes(),
        );
        let judged_by = ClaimProvenance {
            v: 1,
            actor: "owner".into(),
            principal: None,
            session: None,
        };
        let policy = DEFAULT_POLICY.to_string();

        let entry = JournalEntry::Judgment {
            id: hex32(&id),
            verdict: args.verdict.clone(),
            target: hex32(&target),
            replacement: replacement.as_ref().map(hex32),
            reason: args.reason.clone(),
            at_ms,
            judged_by: judged_by.clone(),
            policy: policy.clone(),
        };
        if let Some(store) = &mut self.store {
            store
                .append(&entry)
                .map_err(|e| MemoryError::InvalidArg(e.to_string()))?;
        }

        self.judgments.push(JudgmentRecord {
            id,
            verdict: args.verdict,
            target,
            replacement,
            reason: args.reason,
            at_ms,
            judged_by,
            policy,
        });
        Ok(self.view(&target, &self.claims[&target]))
    }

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

    /// Derive claim status from counting (owner) judgments:
    /// 1. retract / retire -> "retired"
    /// 2. supersede with accepted replacement -> "superseded" (cycle -> "disputed")
    /// 3. dispute -> "disputed"
    /// 4. accept -> "accepted"
    /// 5. otherwise -> "candidate"
    fn claim_status_of(&self, target: &[u8; 32]) -> &'static str {
        self.claim_status_inner(target, &mut Vec::new())
    }

    fn claim_status_inner(&self, target: &[u8; 32], visiting: &mut Vec<[u8; 32]>) -> &'static str {
        let counting: Vec<&JudgmentRecord> = self
            .judgments
            .iter()
            .filter(|j| j.target == *target && j.judged_by.actor == "owner")
            .collect();

        if counting
            .iter()
            .any(|j| matches!(j.verdict.as_str(), "retract" | "retire"))
        {
            return "retired";
        }
        for j in &counting {
            if j.verdict != "supersede" {
                continue;
            }
            let Some(r) = j.replacement else {
                continue;
            };
            if visiting.contains(&r) || r == *target {
                return "disputed";
            }
            visiting.push(*target);
            let r_status = self.claim_status_inner(&r, visiting);
            visiting.pop();
            if r_status == "accepted" {
                return "superseded";
            }
        }
        if counting.iter().any(|j| j.verdict == "dispute") {
            return "disputed";
        }
        if counting.iter().any(|j| j.verdict == "accept") {
            return "accepted";
        }
        "candidate"
    }

    fn view(&self, id: &[u8; 32], rec: &ClaimRecord) -> ClaimView {
        let mut view = self.view_with_status(id, rec, self.claim_status_of(id));
        view.judgments = self.judgments_for(id);
        view
    }

    fn view_with_status(
        &self,
        id: &[u8; 32],
        rec: &ClaimRecord,
        status: &'static str,
    ) -> ClaimView {
        ClaimView {
            id: hex32(id),
            kind: rec.kind.clone(),
            statement: rec.statement.clone(),
            sensitivity: rec.sensitivity.clone(),
            status: status.into(),
            session: rec.session.clone(),
            project: rec.project.clone(),
            model: rec.model.clone(),
            labels: rec.labels.clone(),
            created_ms: rec.created_ms,
            proposed_by: rec.proposed_by.clone(),
            durability: self.durability_label().into(),
            judgments: Vec::new(),
        }
    }
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner_actor() -> ActorBinding {
        ActorBinding {
            kind: GateActorKind::Dashboard,
            principal_id: None,
            session_id: None,
        }
    }

    fn session_actor() -> ActorBinding {
        ActorBinding {
            kind: GateActorKind::AgentSession,
            principal_id: Some("session:abc".into()),
            session_id: Some("abc".into()),
        }
    }

    fn agent_actor() -> ActorBinding {
        ActorBinding {
            kind: GateActorKind::Agent,
            principal_id: Some("agent:xyz".into()),
            session_id: None,
        }
    }

    fn propose_args(statement: &str) -> ProposeArgs {
        ProposeArgs {
            kind: "observation".into(),
            statement: statement.into(),
            sensitivity: "private".into(),
            session: None,
            project: Some("proj".into()),
            model: None,
            labels: vec!["tag1".into()],
        }
    }

    #[test]
    fn propose_judge_status_and_rings() {
        let mut svc = MemoryService::new().unwrap();
        assert_eq!(svc.durability_label(), "ephemeral");

        // Enrolled foreign agent is refused even for propose.
        assert!(matches!(
            svc.propose(propose_args("blocked"), &agent_actor()),
            Err(MemoryError::NotPermitted {
                verb: "propose",
                ..
            })
        ));

        // Agent session can propose, enters as candidate.
        let c1 = svc
            .propose(propose_args("first fact"), &session_actor())
            .unwrap();
        assert_eq!(c1.status, "candidate");
        assert_eq!(c1.proposed_by.actor, "agent_session");
        assert_eq!(c1.session.as_deref(), Some("abc"));

        // Hidden from default search until accepted or opted in.
        assert!(svc.search(&SearchArgs::default()).is_empty());
        assert_eq!(
            svc.search(&SearchArgs {
                include_candidates: true,
                ..Default::default()
            })
            .len(),
            1
        );

        // Ring-2 cannot judge.
        assert!(matches!(
            svc.judge(
                JudgeArgs {
                    verdict: "accept".into(),
                    id: c1.id[..8].into(),
                    reason: None,
                    replacement: None,
                },
                &session_actor()
            ),
            Err(MemoryError::NotPermitted {
                verb: "judge.full",
                ..
            })
        ));

        // Owner accepts -> visible in default search.
        let c1_acc = svc
            .judge(
                JudgeArgs {
                    verdict: "accept".into(),
                    id: c1.id[..8].into(),
                    reason: Some("verified".into()),
                    replacement: None,
                },
                &owner_actor(),
            )
            .unwrap();
        assert_eq!(c1_acc.status, "accepted");
        assert_eq!(c1_acc.judgments.len(), 1);
        assert_eq!(svc.search(&SearchArgs::default()).len(), 1);

        // Supersede only takes effect once replacement is accepted.
        let c2 = svc
            .propose(propose_args("newer fact"), &owner_actor())
            .unwrap();
        let c1_after = svc
            .judge(
                JudgeArgs {
                    verdict: "supersede".into(),
                    id: c1.id[..8].into(),
                    reason: None,
                    replacement: Some(c2.id[..8].into()),
                },
                &owner_actor(),
            )
            .unwrap();
        assert_eq!(c1_after.status, "accepted");

        svc.judge(
            JudgeArgs {
                verdict: "accept".into(),
                id: c2.id[..8].into(),
                reason: None,
                replacement: None,
            },
            &owner_actor(),
        )
        .unwrap();
        assert_eq!(svc.read(&c1.id[..8]).unwrap().status, "superseded");

        // Retire beats supersede.
        let c1_ret = svc
            .judge(
                JudgeArgs {
                    verdict: "retire".into(),
                    id: c1.id[..8].into(),
                    reason: None,
                    replacement: None,
                },
                &owner_actor(),
            )
            .unwrap();
        assert_eq!(c1_ret.status, "retired");
    }

    #[test]
    fn durable_roundtrip_lock_and_torn_tail_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let claim_id;
        let plane_id;
        {
            let mut svc = MemoryService::new_durable(dir.path()).unwrap();
            assert_eq!(svc.durability_label(), "durable");
            plane_id = svc.plane_id_hex();

            // Second concurrent opener gets LockDenied.
            assert!(matches!(
                MemoryService::new_durable(dir.path()),
                Err(StoreError::LockDenied)
            ));

            let c = svc
                .propose(propose_args("persisted claim"), &owner_actor())
                .unwrap();
            claim_id = c.id.clone();
            svc.judge(
                JudgeArgs {
                    verdict: "accept".into(),
                    id: c.id[..12].into(),
                    reason: Some("solid".into()),
                    replacement: None,
                },
                &owner_actor(),
            )
            .unwrap();
        }

        // Simulate a torn trailing write (unterminated partial JSON).
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.path().join("claims.jsonl"))
                .unwrap();
            f.write_all(b"{\"op\":\"claim\",\"id\":\"partial").unwrap();
        }

        // Reopen recovers valid entries and truncates the torn tail.
        let svc = MemoryService::new_durable(dir.path()).unwrap();
        assert_eq!(svc.plane_id_hex(), plane_id);
        let view = svc.read(&claim_id[..12]).unwrap();
        assert_eq!(view.statement, "persisted claim");
        assert_eq!(view.status, "accepted");
        assert_eq!(view.judgments.len(), 1);
        assert_eq!(view.judgments[0].reason.as_deref(), Some("solid"));
    }
}
