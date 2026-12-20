//! The daemon-side agenda authority. One [`AgendaHandle`] exists per daemon
//! process; every surface that mutates the agenda — HTTP route, dashboard
//! tunnel twin, MCP tool — funnels through [`AgendaHandle::apply`], which
//! serializes writes under one lock, appends + folds, and broadcasts the
//! change. That single funnel *is* the control plane's single-writer
//! contract for this store: frontends emit intents (commands) and only the
//! daemon appends. A bus intent lane was deliberately not used — commands
//! need synchronous results (the minted id, a 400/404), which the
//! request/response surfaces already provide.

use super::reminders::{
    OccurrenceJournal, OccurrenceState, ReminderPolicy, ReminderPolicyPatch, ReminderPolicyStore,
};
use super::spawn_project::{resolve_spawn_project, SessionSpawnContext};
use super::store::{AgendaError, AgendaStore, OccurrenceWriteBack};
use super::types::{AgendaActor, AgendaCommand, AgendaCounts, AgendaItem};
use crate::event::{AppEvent, EventBus};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A serving read at both grains (Track AS): `all` = the full decorated
/// fold (cross-item derivation context), `served` = the delta-selected
/// subset actually leaving the daemon (= `all` without a cursor), plus
/// status counts, the preserved-but-unfolded line count, and the fold's
/// `seq` — the op-log line cursor ([`AgendaStore::read_ops`]'s `log_len`
/// space) a client can hold to resume from later without refetching the
/// world. See [`AgendaHandle::serving_read`].
pub(crate) struct AgendaServingRead {
    pub(crate) all: Vec<AgendaItem>,
    pub(crate) served: Vec<AgendaItem>,
    pub(crate) counts: AgendaCounts,
    pub(crate) skipped_lines: u64,
    pub(crate) seq: u64,
}

struct DecoratedRead {
    all: Vec<AgendaItem>,
    counts: AgendaCounts,
    skipped_lines: u64,
    seq: u64,
    seq_by_id: std::collections::HashMap<String, u64>,
}

/// Resolution of a user-supplied item id or unique prefix (Track AS S4,
/// ruling Q5): an EXACT id match always wins; otherwise a unique prefix
/// resolves; an ambiguous prefix refuses by name with a bounded
/// candidate list (ids + titles only) so the caller can disambiguate
/// without refetching the world.
pub(crate) enum AgendaPrefixResolution {
    One(Box<AgendaItem>),
    Ambiguous(Vec<(String, String)>),
    None,
}

/// The seq riding an `agenda_changed` broadcast: the seq of the last op
/// that folded into the broadcast item — recorded by the append that
/// just ran, so the map hit is unconditional in practice. The fallback
/// (the last appended line) keeps the impossible branch monotonic-safe:
/// it never exceeds the true frontier, so a client cursor built from it
/// can under-count but never skip history.
fn broadcast_seq(store: &AgendaStore, item_id: &str) -> u64 {
    store
        .item_seq(item_id)
        .unwrap_or_else(|| store.seq().saturating_sub(1))
}

pub(crate) struct AgendaHandle {
    store: Mutex<AgendaStore>,
    bus: EventBus,
    /// The agenda dir (op log, reminder policy, occurrence journal).
    dir: PathBuf,
    /// Owner-controlled reminder delivery policy (see `reminders.rs`).
    reminder_policy: Mutex<ReminderPolicyStore>,
    /// Wakes the reminder scheduler after any change that can move the
    /// plan: an applied op (due patched, item completed) or a policy edit.
    reminder_nudge: tokio::sync::Notify,
    /// Daemon-level spawn facts (state home + default project root) the
    /// scheduled lane resolves projects against. `new` defaults to a
    /// nothing-resolves context scoped to the agenda dir — hermetic for
    /// tests; the wiring edge installs the real one via
    /// [`Self::with_spawn_context`].
    spawn_ctx: SessionSpawnContext,
    /// Read-only occurrence-journal reader for the display-only planner
    /// decorations (`effects[].next_fire_ms`, `deferred_until`) — lazily
    /// opened, staleness-refreshed per read. The scheduler owns its own
    /// writer instance; both converge on the same file exactly like
    /// co-homed daemons do.
    decoration_journal: Mutex<Option<OccurrenceJournal>>,
    /// Track HS3 (wiring edge via [`Self::with_handover`]): drain state
    /// for the immediacy-verb refusals. `None` = hermetic tests / shapes
    /// without a gateway — no refusal, today's semantics.
    handover: Option<std::sync::Arc<crate::handover::HandoverRuntime>>,
}

impl AgendaHandle {
    pub(crate) fn new(store: AgendaStore, bus: EventBus, dir: &Path) -> Self {
        Self {
            store: Mutex::new(store),
            bus,
            dir: dir.to_path_buf(),
            reminder_policy: Mutex::new(ReminderPolicyStore::open(dir)),
            reminder_nudge: tokio::sync::Notify::new(),
            spawn_ctx: SessionSpawnContext {
                // The agenda dir contains no session records, so the
                // default context resolves no provenance, no default
                // project, and no default agent — and never touches the
                // real home.
                home: dir.to_path_buf(),
                default_project_root: None,
                default_agent: None,
            },
            decoration_journal: Mutex::new(None),
            handover: None,
        }
    }

    /// Install the daemon's real spawn context (wiring edge; tests inject
    /// tempdir-scoped ones to exercise resolution). Pushed down into the
    /// store too: the fireability legs of the propose/approve intake
    /// resolve against it there, so the ONE validator lives in the ONE
    /// lane (`command_to_op`) every mint surface routes through.
    pub(crate) fn with_spawn_context(mut self, spawn_ctx: SessionSpawnContext) -> Self {
        self.spawn_ctx = spawn_ctx.clone();
        if let Ok(store) = self.store.get_mut() {
            store.set_spawn_context(spawn_ctx);
        }
        self
    }

    /// Install the daemon-handover runtime (wiring edge, Track HS3): the
    /// immediacy verbs (`start_now`, `request_occurrence`) refuse while
    /// draining — they promise a firing only the lease holder performs,
    /// and an honest redirect beats a silent never (intake §3.3/Q5).
    pub(crate) fn with_handover(
        mut self,
        handover: std::sync::Arc<crate::handover::HandoverRuntime>,
    ) -> Self {
        self.handover = Some(handover);
        self
    }

    pub(crate) fn spawn_ctx(&self) -> &SessionSpawnContext {
        &self.spawn_ctx
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The boot-fold gauge the store recorded when it opened (design
    /// gate Q9): fold duration + log size/lines/ops. The daemon wiring
    /// logs it once per boot; the trend line decides whether a
    /// fold-snapshot sidecar (S9, unscheduled) ever becomes worth
    /// building.
    pub(crate) fn boot_fold_vital(&self) -> super::store::AgendaFoldVital {
        self.lock().boot_fold_vital()
    }

    pub(crate) fn bus(&self) -> &EventBus {
        &self.bus
    }

    pub(crate) fn reminder_policy(&self) -> ReminderPolicy {
        match self.reminder_policy.lock() {
            Ok(guard) => guard.policy().clone(),
            Err(poisoned) => poisoned.into_inner().policy().clone(),
        }
    }

    pub(crate) fn update_reminder_policy(
        &self,
        patch: ReminderPolicyPatch,
    ) -> std::io::Result<ReminderPolicy> {
        let policy = {
            let mut guard = match self.reminder_policy.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.update(patch)?.clone()
        };
        self.reminder_nudge.notify_waiters();
        Ok(policy)
    }

    /// Await the next plan-moving change (op applied or policy edited).
    /// `notify_waiters` carries no permit, so only a PARKED waiter hears
    /// it — but item ops are also broadcast as `AgendaChanged` on the
    /// bus the scheduler selects over, and that subscription queues, so
    /// an op landing mid-pass still wakes the next iteration (this is
    /// what makes approve-to-fire event-driven — see the scheduler's
    /// select). Policy edits ride the nudge alone: one landing exactly
    /// inside a pass waits for the safety tick — accepted, the stakes
    /// are presentation cadence only.
    pub(crate) async fn reminder_nudged(&self) {
        self.reminder_nudge.notified().await;
    }

    /// Validate and apply one command, then broadcast `agenda_changed` so
    /// every connected frontend updates live. Returns the item as it now
    /// stands (with its minted id for `add`).
    /// The rider's tenant-edge rule (mirrors Memory P1.2's
    /// `authorize_write`): manifest approval and revocation are
    /// owner-surface acts — dashboard and local-process actors only.
    /// Agent sessions, peers, and unattributed callers may propose but
    /// never approve, refused here with a named denial: this is where
    /// every surface funnels, so no lane can route around it.
    fn authorize_command(
        cmd: &AgendaCommand,
        actor: Option<&AgendaActor>,
    ) -> Result<(), AgendaError> {
        if matches!(cmd, AgendaCommand::PickUp { .. }) {
            let attributed_session = actor.is_some_and(|actor| {
                actor.kind.as_deref() == Some("agent_session")
                    && actor
                        .session_id
                        .as_deref()
                        .is_some_and(|id| !id.trim().is_empty())
            });
            if attributed_session {
                return Ok(());
            }
            return Err(AgendaError::SessionRequired {
                verb: "pick_up",
                actor: actor
                    .and_then(|actor| actor.kind.clone())
                    .unwrap_or_else(|| "unattributed".to_string()),
            });
        }
        let verb = match cmd {
            AgendaCommand::ApproveEffect { .. } => "approve_effect",
            AgendaCommand::RevokeEffect { .. } => "revoke_effect",
            // The combined mint+approve gesture embeds an approval, so it
            // is owner-surface exactly like the approval alone.
            AgendaCommand::StartNow { .. } => "start_now",
            // Exercising a standing approval (one extra occurrence of the
            // approved digest) is an execution gesture — owner-surface
            // like the approval whose authority it spends (G3-pre).
            AgendaCommand::RequestOccurrence { .. } => "request_occurrence",
            _ => return Ok(()),
        };
        let owner_surface = matches!(
            actor.and_then(|actor| actor.kind.as_deref()),
            Some("dashboard") | Some("local_process")
        );
        if owner_surface {
            return Ok(());
        }
        Err(AgendaError::NotPermitted {
            verb,
            actor: actor
                .and_then(|actor| actor.kind.clone())
                .unwrap_or_else(|| "unattributed".to_string()),
        })
    }

    pub(crate) fn apply(
        &self,
        cmd: AgendaCommand,
        actor: Option<AgendaActor>,
    ) -> Result<AgendaItem, AgendaError> {
        // Stamp (Track AW) has a graph-shaped twin; the generic op lane
        // gets the primary item (the hub, or an action's single item).
        if matches!(cmd, AgendaCommand::Stamp { .. }) {
            return self
                .stamp(cmd, actor)
                .map(|outcome| outcome.primary().clone());
        }
        Self::authorize_command(&cmd, actor.as_ref())?;
        // Track HS3: the immediacy verbs promise a firing only the lease
        // holder performs — a draining daemon refuses them with the
        // successor pointer instead of parking a request its scheduler
        // will never pass over (intake §3.3: honest redirect beats a
        // silent never). Ordinary agenda writes keep serving: the op log
        // converges and the holder's next pass sees everything.
        if matches!(
            cmd,
            AgendaCommand::StartNow { .. } | AgendaCommand::RequestOccurrence { .. }
        ) {
            if let Some(runtime) = self.handover.as_ref().filter(|rt| rt.is_draining()) {
                return Err(AgendaError::Invalid(match runtime.successor_port() {
                    Some(port) => format!(
                        "daemon_draining: this daemon is draining and will not fire \
                         new occurrences — use the successor daemon (:{port})"
                    ),
                    None => "daemon_draining: this daemon is draining and will not \
                             fire new occurrences — the successor has not acquired \
                             yet; retry shortly"
                        .to_string(),
                }));
            }
        }
        // Unique-prefix ids resolve at the tenant edge for the verbs
        // this handle pre-validates: the attest journal binding and the
        // start-now item lookup below read the id BEFORE the store's
        // write-intake resolver would run, so a documented prefix form
        // must already be exact here. Scoped to those two verbs — their
        // checks already read this same (possibly unrefreshed) state,
        // so resolving here adds no new staleness, while every other
        // command keeps resolving after the store's refresh. Exact ids
        // are fixpoints, so the store's re-resolution is idempotent
        // (review round 28).
        let mut cmd = cmd;
        if matches!(
            cmd,
            AgendaCommand::StartNow { .. } | AgendaCommand::Attest { .. }
        ) {
            let mut store = self.lock();
            // Refreshed first: a prefix must resolve against the fold's
            // CURRENT items — on stale state a prefix another instance
            // has since made ambiguous would silently expand to the
            // older item instead of refusing (review round 29).
            store.refresh_if_stale()?;
            store.resolve_command_ids(&mut cmd)?;
        }
        let cmd = cmd;
        // Attest binds HERE, at the tenant edge (Track AO): the handle
        // holds the occurrence journal, so the journal-side intake
        // checks — occurrence-belongs-to-item, actor in the started
        // lineage — run before the store validates the rest. Every
        // refusal is named (ruling R5).
        if let AgendaCommand::Attest { id, occurrence, .. } = &cmd {
            self.verify_attest_binding(id, occurrence, actor.as_ref())?;
        }
        // Start-now resolves its project HERE, at the tenant edge where the
        // daemon context lives: explicit pick → the parking session's
        // recorded root → the daemon default — refused with a named error
        // before anything is minted, so a projectless daemon can never
        // launch (and instantly kill) a project-less session. The store
        // then records the resolved root on the manifest verbatim.
        let cmd = match cmd {
            AgendaCommand::StartNow {
                id,
                goal,
                project_root,
                interactive,
                agent_config,
            } => {
                let item = self
                    .lock()
                    .item(&id)
                    .ok_or_else(|| AgendaError::NotFound(id.clone()))?;
                // A standing approved recurring manifest fires AS APPROVED
                // (the store routes this to request_occurrence): its
                // project resolves at fire time from the approved bytes,
                // so resolving here would only invent a spurious refusal.
                let standing = item.effects.first().is_some_and(|effect| {
                    effect.manifest.recurrence.is_some() && effect.approval.is_some()
                });
                if standing {
                    AgendaCommand::StartNow {
                        id,
                        goal,
                        project_root,
                        interactive,
                        agent_config,
                    }
                } else {
                    let provenance_session = item.provenance.session_id;
                    let (resolved, _source) = resolve_spawn_project(
                        project_root.as_deref(),
                        provenance_session.as_deref(),
                        &self.spawn_ctx,
                    )
                    .map_err(AgendaError::Invalid)?;
                    AgendaCommand::StartNow {
                        id,
                        goal,
                        project_root: Some(resolved.to_string_lossy().into_owned()),
                        interactive,
                        agent_config,
                    }
                }
            }
            other => other,
        };
        let asked = matches!(
            &cmd,
            AgendaCommand::Add {
                kind: super::types::AgendaKind::Question,
                ..
            }
        );
        let parked_ask = matches!(&cmd, AgendaCommand::Ask { .. });
        let reopened = matches!(&cmd, AgendaCommand::Reopen { .. });
        // (rail-clear action for ApprovalResolved, true verb for the
        // outcome event). Intake refuses repeat transitions (re-answer,
        // complete-on-done), so an accepted closing op left Open exactly
        // once — the outcome event fires exactly once per resolution.
        let closing = match &cmd {
            AgendaCommand::Answer { .. } => Some(("answer", "answer")),
            // Complete/Retire from another surface (the Agenda tab, ctl)
            // still clears every rail holding the ask.
            AgendaCommand::Complete { .. } => Some(("skip", "complete")),
            AgendaCommand::Retire { .. } => Some(("skip", "retire")),
            _ => None,
        };
        let proposed = matches!(&cmd, AgendaCommand::ProposeEffect { .. });
        let actor_session = actor.as_ref().and_then(|actor| actor.session_id.clone());
        let (mut item, counts, seq) = {
            let mut store = self.lock();
            let item = store.apply_command(cmd, actor, now_ms())?;
            let counts = store.counts();
            let seq = broadcast_seq(&store, &item.id);
            (item, counts, seq)
        };
        // Decorate once, outside the store lock: the broadcast, the ask
        // emissions below, and the returned command response all carry
        // the same display-only planner fields.
        self.decorate_item(&mut item);
        self.bus.send(AppEvent::AgendaChanged {
            item: item.clone(),
            counts,
            seq,
        });
        // A parked question is a durable ask: surface it on the attention
        // rail (attention = tab badge + hidden-tab browser notification)
        // so the owner finds it without watching the agenda tab. The
        // notification is display-only; the reply rides the `answer` op.
        // The copy classifies the audience — a question an armed
        // automation already covers (the freshly decorated `watched_by`)
        // says so instead of claiming the owner is needed; delivery and
        // urgency stay identical either way (the owner asked to SEE
        // every parked question — only the classification was wrong).
        if asked {
            let title = match item.watched_by.as_ref() {
                Some(watched) => format!(
                    "Question parked — watched by \u{201c}{}\u{201d}",
                    truncate(&watched.watcher_title, 120)
                ),
                None => "Question parked on the agenda".to_string(),
            };
            self.bus.send(AppEvent::UserNotification {
                session_id: None,
                id: format!("agenda-question-{}", item.id),
                title: Some(title),
                text: item.title.clone(),
                urgency: crate::types::NotificationUrgency::Attention,
                ts: now_ms(),
            });
        }
        // A parked RICH ask rides the live question rail instead: the
        // existing UserQuestionRequired pipeline (panel, previews,
        // state-line reconnect replay, attention nudge) renders it exactly
        // like a blocking ask — no daemon-side deadline, nothing waiting.
        // Reopen re-asks: the same emission surfaces the question again.
        if parked_ask {
            self.announce_ask(&item, actor_session);
        } else if reopened {
            let session = item.provenance.session_id.clone();
            self.announce_ask(&item, session);
        }
        // Any resolution of an ask-backed item — a rail answer recorded by
        // the resolver, a text answer typed on the Agenda tab, a
        // complete/retire — clears every connected rail, then broadcasts
        // the outcome so a live blocking waiter returns it and (when no
        // waiter holds the ask) the supervisor delivers it into the
        // still-live asking session.
        if let Some((rail_action, outcome_action)) = closing {
            if item.status != super::types::AgendaStatus::Open {
                if let Some(ask) = &item.ask {
                    self.bus.send(AppEvent::ApprovalResolved {
                        session_id: item.provenance.session_id.clone(),
                        id: ask.ask_id,
                        action: rail_action.to_string(),
                    });
                    self.emit_ask_outcome(&item, outcome_action);
                }
            }
        }
        // A proposed manifest is a pending owner decision: badge the
        // attention rail so it gets reviewed. Nothing fires unapproved.
        if proposed {
            let goal = item
                .effects
                .first()
                .map(|effect| effect.manifest.goal.clone())
                .unwrap_or_default();
            self.bus.send(AppEvent::UserNotification {
                session_id: None,
                id: format!("agenda-effect-{}", item.id),
                title: Some("Scheduled session awaits your approval".to_string()),
                text: format!("{} — {}", item.title, truncate(&goal, 160)),
                urgency: crate::types::NotificationUrgency::Attention,
                ts: now_ms(),
            });
        }
        self.reminder_nudge.notify_waiters();
        Ok(item)
    }

    /// Exception-only product dogfood intake: decide create-vs-merge while
    /// holding the Agenda writer lock, then append exactly ONE validated op.
    /// The fingerprint is daemon-derived by the MCP report tool; callers cannot
    /// select an existing item id or gain generic agenda-write authority through
    /// this seam. Only OPEN feedback items dedupe — a repeated report after the
    /// owner completed/retired an item is a new occurrence worth re-triage.
    /// Saturated items stay intact; the next report creates a successor instead
    /// of exceeding the annotation cap or requiring a second durable operation.
    pub(crate) fn apply_dogfood_report(
        &self,
        fingerprint_tag: String,
        title: String,
        first_body: String,
        occurrence: String,
        tags: Vec<String>,
        actor: Option<AgendaActor>,
    ) -> Result<serde_json::Value, AgendaError> {
        let (mut item, counts, seq, status) = {
            let mut store = self.lock();
            store.refresh_if_stale()?;
            let existing = store
                .snapshot()
                .into_iter()
                .find(|item| {
                    item.status == super::types::AgendaStatus::Open
                        && item.annotations.len() < super::types::MAX_ANNOTATIONS_PER_ITEM
                        && item.tags.iter().any(|tag| tag == "dogfood-feedback")
                        && item.tags.iter().any(|tag| tag == &fingerprint_tag)
                })
                .map(|item| item.id);
            let (cmd, status) = match existing {
                Some(id) => (
                    AgendaCommand::Annotate {
                        id,
                        text: occurrence,
                        source: Some("dogfood-report".to_string()),
                    },
                    "merged",
                ),
                None => (
                    AgendaCommand::Add {
                        kind: super::types::AgendaKind::Note,
                        title,
                        body: first_body,
                        tags,
                        due_ms: None,
                        source: Some("dogfood-report".to_string()),
                        refs: Vec::new(),
                    },
                    "created",
                ),
            };
            let item = store.apply_command(cmd, actor, now_ms())?;
            let counts = store.counts();
            let seq = broadcast_seq(&store, &item.id);
            (item, counts, seq, status)
        };
        self.decorate_item(&mut item);
        let occurrences = item
            .annotations
            .iter()
            .filter(|annotation| annotation.source.as_deref() == Some("dogfood-report"))
            .count()
            .saturating_add(1);
        self.bus.send(AppEvent::AgendaChanged {
            item: item.clone(),
            counts,
            seq,
        });
        self.reminder_nudge.notify_waiters();
        Ok(serde_json::json!({
            "status": status,
            "item_id": item.id,
            "occurrences": occurrences,
            "fingerprint": fingerprint_tag.strip_prefix("dogfood-fp-").unwrap_or(&fingerprint_tag),
        }))
    }

    /// Stamp an automation definition (Track AW): the graph-shaped twin
    /// of [`Self::apply`] for the `stamp` command. Parks and proposes
    /// only — approval stays the owner's per-effect act (the workflow
    /// approval sheet batches the clicks through its single pinned
    /// emitter; an action lands on the ordinary card). Broadcasts every
    /// touched item and badges the attention rail ONCE for the whole
    /// instance instead of once per node.
    pub(crate) fn stamp(
        &self,
        cmd: AgendaCommand,
        actor: Option<AgendaActor>,
    ) -> Result<super::store::AgendaStampOutcome, AgendaError> {
        Self::authorize_command(&cmd, actor.as_ref())?;
        let (mut outcome, counts, hub_seq, node_seqs) = {
            let mut store = self.lock();
            let outcome = store.apply_stamp_command(cmd, actor, now_ms())?;
            let counts = store.counts();
            let hub_seq = outcome
                .hub
                .as_ref()
                .map(|hub| broadcast_seq(&store, &hub.id));
            let node_seqs: Vec<u64> = outcome
                .nodes
                .iter()
                .map(|node| broadcast_seq(&store, &node.item.id))
                .collect();
            (outcome, counts, hub_seq, node_seqs)
        };
        // One decoration context for the whole stamped graph (Track AS
        // S8, the post-#649 batch reuse): a workflow's hub + N nodes
        // decorate against one fold snapshot instead of cloning it per
        // broadcast.
        let context = {
            let mut store = self.lock();
            if let Err(err) = store.refresh_if_stale() {
                eprintln!("[agenda] refresh before decoration failed: {err}");
            }
            store.snapshot()
        };
        if let Some(hub) = outcome.hub.as_mut() {
            self.decorate_in_context(Some(&context), std::slice::from_mut(hub));
            self.bus.send(AppEvent::AgendaChanged {
                item: hub.clone(),
                counts,
                seq: hub_seq.unwrap_or_default(),
            });
        }
        for (node, seq) in outcome.nodes.iter_mut().zip(node_seqs) {
            self.decorate_in_context(Some(&context), std::slice::from_mut(&mut node.item));
            self.bus.send(AppEvent::AgendaChanged {
                item: node.item.clone(),
                counts,
                seq,
            });
        }
        let manifests = outcome.nodes.len();
        self.bus.send(AppEvent::UserNotification {
            session_id: None,
            id: format!("agenda-effect-{}", outcome.primary().id),
            title: Some("Stamped automation awaits your approval".to_string()),
            text: format!(
                "{} — {manifests} manifest{} proposed; nothing runs unapproved.",
                outcome.title,
                if manifests == 1 { "" } else { "s" }
            ),
            urgency: crate::types::NotificationUrgency::Attention,
            ts: now_ms(),
        });
        self.reminder_nudge.notify_waiters();
        Ok(outcome)
    }

    /// The automation-definition catalog (Track AW slice 2): every
    /// discovered definition under the state root's library, validated,
    /// with provenance and shadowing visible. Read-only; discovery
    /// grants nothing.
    pub(crate) fn definition_catalog(&self) -> Vec<super::definitions::DefinitionCatalogEntry> {
        match self.dir.parent() {
            Some(state_root) => super::definitions::definition_catalog(state_root),
            None => Vec::new(),
        }
    }

    /// Add one dashboard-added personal definition (S5) against the SAME
    /// state root the catalog reads and the stamp lane resolves —
    /// validation, collision walls, and registration live in
    /// [`crate::user_templates`].
    pub(crate) fn add_personal_definition(
        &self,
        name: &str,
        skill_md: &str,
        added_by: crate::skill_state::DisabledRecord,
    ) -> Result<crate::skill_state::UserTemplateRecord, crate::user_skills::UserSkillRefusal> {
        let Some(state_root) = self.dir.parent() else {
            return Err(crate::user_skills::UserSkillRefusal::Io {
                message: "agenda dir has no parent state root".to_string(),
            });
        };
        crate::user_templates::add_user_template_in(state_root, name, skill_md, added_by)
    }

    /// Remove one dashboard-added personal definition (S5). Refusals are
    /// per-kind and named; house bytes and hand-placed directories are
    /// never touched.
    pub(crate) fn remove_personal_definition(
        &self,
        name: &str,
    ) -> Result<crate::skill_state::UserTemplateRecord, crate::user_skills::UserSkillRefusal> {
        let Some(state_root) = self.dir.parent() else {
            return Err(crate::user_skills::UserSkillRefusal::Io {
                message: "agenda dir has no parent state root".to_string(),
            });
        };
        crate::user_templates::remove_user_template_in(state_root, name)
    }

    /// One sealed snapshot's bytes by its pin (Track AW slice 2): the
    /// read lane behind sealed-content rendering. Read-only and
    /// content-addressed — the served bytes are re-hashed against the
    /// pin so a corrupt blob errors instead of serving silently;
    /// `Ok(None)` is the honest 404.
    pub(crate) fn sealed_content(&self, sha256: &str) -> Result<Option<Vec<u8>>, String> {
        let sha = sha256.trim().to_ascii_lowercase();
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("sha256 must be 64 hex characters".into());
        }
        let path = super::sealed_blobs::sealed_blob_path(&self.dir, &sha);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("reading sealed blob: {err}")),
        };
        if super::sealed_blobs::digest_bytes(&bytes) != sha {
            return Err(
                "sealed blob corrupt (bytes no longer hash to the pin) — re-propose and \
                 re-approve to reseal"
                    .into(),
            );
        }
        Ok(Some(bytes))
    }

    /// Emit the rail announcement for an open ask-backed item. `session`
    /// attributes the question to the asking session while it lives; the
    /// panel copes with a gone session (answers match on the ask id
    /// alone).
    fn announce_ask(&self, item: &AgendaItem, session: Option<String>) {
        let Some(ask) = &item.ask else { return };
        if item.status != super::types::AgendaStatus::Open {
            return;
        }
        self.bus.send(AppEvent::UserQuestionRequired {
            session_id: session,
            id: ask.ask_id,
            questions: ask.questions.clone(),
            // Parked questions never expire and cannot be held — the
            // whole point is durability.
            expires_at_ms: None,
            held: false,
        });
    }

    /// Record the rail's structured answer on the open ask-backed item
    /// holding `ask_id`, completing it. The joined text summary is built
    /// in item-question order; `ApprovalResolved` (emitted by
    /// [`AgendaHandle::apply`]'s closing path) clears every connected
    /// rail. Attribution is the daemon's own resolver lane (Track PR
    /// adopt-rider): the uniform `ControlCommand` bus lane carries no
    /// gate-resolved human actor (see `agenda/ask.rs`), and the honest
    /// record of who *wrote* is the daemon — never a fabricated
    /// principal for the human whose identity the lane lost.
    pub(crate) fn answer_ask(
        &self,
        ask_id: u64,
        resolution: super::types::AgendaAskResolution,
    ) -> Result<AgendaItem, AgendaError> {
        let item = self
            .open_ask_item(ask_id)
            .ok_or_else(|| AgendaError::NotFound(format!("no open ask {ask_id}")))?;
        let questions = item
            .ask
            .as_ref()
            .map(|ask| ask.questions.as_slice())
            .unwrap_or_default();
        let text = super::ask::answer_summary(questions, &resolution);
        if text.trim().is_empty() {
            return Err(AgendaError::Invalid("empty answer".into()));
        }
        self.apply(
            AgendaCommand::Answer {
                id: item.id.clone(),
                text,
                structured: Some(resolution),
                source: None,
            },
            Some(super::types::AgendaActor::daemon()),
        )
    }

    /// Record a rail dismissal (skip/deny/approve verbs) on the open
    /// ask-backed item holding `ask_id`: a marker in the log, the item
    /// stays OPEN — a parked question survives dismissal. Emits
    /// `ApprovalResolved` so every connected rail clears now; the question
    /// re-surfaces on the next dashboard load while it stays open.
    pub(crate) fn dismiss_ask(&self, ask_id: u64, action: &str) -> Result<AgendaItem, AgendaError> {
        let target = self
            .open_ask_item(ask_id)
            .ok_or_else(|| AgendaError::NotFound(format!("no open ask {ask_id}")))?;
        let (mut item, counts, seq) = {
            let mut store = self.lock();
            let item = store.dismiss_question(
                &target.id,
                action,
                Some(super::types::AgendaActor::daemon()),
                now_ms(),
            )?;
            let counts = store.counts();
            let seq = broadcast_seq(&store, &item.id);
            (item, counts, seq)
        };
        self.decorate_item(&mut item);
        self.bus.send(AppEvent::AgendaChanged {
            item: item.clone(),
            counts,
            seq,
        });
        self.bus.send(AppEvent::ApprovalResolved {
            session_id: item.provenance.session_id.clone(),
            id: ask_id,
            action: action.to_string(),
        });
        self.emit_ask_outcome(&item, action);
        self.reminder_nudge.notify_waiters();
        Ok(item)
    }

    /// Broadcast the recorded outcome of an agenda-backed ask. Fired
    /// exactly once per accepted op — command intake refuses re-answers
    /// and repeat transitions. `inline_waiter` is stamped HERE, by the
    /// item's single writer: a live blocking waiter deregisters from the
    /// pending registry only after observing this event, so the stamp
    /// cannot race the waiter's return (see `mcp/tools_ask.rs`).
    fn emit_ask_outcome(&self, item: &AgendaItem, action: &str) {
        let Some(ask) = &item.ask else { return };
        self.bus.send(AppEvent::AgendaAskOutcome {
            item: item.clone(),
            action: action.to_string(),
            inline_waiter: crate::mcp::ask_user_question_pending(ask.ask_id),
        });
    }

    /// Park a rich ask on behalf of a live blocking `ask_user` waiter
    /// (blocking-as-sugar): the item is created exactly like a park —
    /// same validation, blob custody into the agenda store, minted item
    /// and rail ids — but the rail announcement is left to the waiter
    /// (which stamps its deadline and hold state), and the waiter is
    /// registered in the pending-ask registry BEFORE the item becomes
    /// visible to any other surface, so no outcome recorded after this
    /// call can miss the `inline_waiter` stamp.
    pub(crate) fn park_ask_for_waiter(
        &self,
        questions: Vec<crate::mcp::AskUserQuestionParams>,
        due_ms: Option<u64>,
        actor: Option<AgendaActor>,
    ) -> Result<AgendaItem, AgendaError> {
        let (mut item, counts, seq) = {
            let mut store = self.lock();
            let item = store.apply_command(
                AgendaCommand::ask_with_due(questions, due_ms),
                actor,
                now_ms(),
            )?;
            if let Some(ask) = &item.ask {
                crate::mcp::register_pending_ask(ask.ask_id);
            }
            let counts = store.counts();
            let seq = broadcast_seq(&store, &item.id);
            (item, counts, seq)
        };
        self.decorate_item(&mut item);
        self.bus.send(AppEvent::AgendaChanged {
            item: item.clone(),
            counts,
            seq,
        });
        self.reminder_nudge.notify_waiters();
        Ok(item)
    }

    /// The item currently holding `ask_id` as an OPEN rich ask, if any.
    pub(crate) fn open_ask_item(&self, ask_id: u64) -> Option<AgendaItem> {
        self.lock().open_ask(ask_id)
    }

    /// The item with `item_id`, whatever its status (fresh fold). The
    /// blocking waiter's timeout path uses it to heal a lagged broadcast:
    /// an outcome recorded moments before the wait lapsed is read back
    /// from the ledger instead of being lost.
    pub(crate) fn item_by_id(&self, item_id: &str) -> Option<AgendaItem> {
        self.lock().item(item_id)
    }

    /// The item's served WORKING SET (agenda ontology P3): its own and
    /// its placed subtree's file/dir refs, newest attach per locator,
    /// recency-ordered, capped — the territory an adopting session
    /// starts from instead of cold. Derived on demand from the fold
    /// exactly like placed-children counts; never stored. `None` when
    /// no item matches.
    pub(crate) fn working_set(&self, item_id: &str) -> Option<super::working_set::WorkingSet> {
        super::working_set::working_set(&self.snapshot(), item_id)
    }

    /// Resolve a full id or unique id-prefix to one DECORATED item
    /// (Track AS S4, ruling Q5): exact match always wins, then a unique
    /// prefix; an ambiguous prefix returns the bounded candidate list
    /// (ids + titles). The single-item route and tooling (`ctl agenda
    /// show`, prefix-resolving write verbs) ride this instead of
    /// full-ledger fetches.
    pub(crate) fn resolve_prefix(&self, prefix: &str) -> AgendaPrefixResolution {
        if prefix.is_empty() {
            return AgendaPrefixResolution::None;
        }
        let matches: Vec<AgendaItem> = {
            let mut store = self.lock();
            if let Err(err) = store.refresh_if_stale() {
                eprintln!("[agenda] refresh before read failed: {err}");
            }
            if let Some(exact) = store.item(prefix) {
                vec![exact]
            } else {
                store
                    .snapshot()
                    .into_iter()
                    .filter(|item| item.id.starts_with(prefix))
                    .collect()
            }
        };
        match matches.len() {
            0 => AgendaPrefixResolution::None,
            1 => {
                let mut item = matches.into_iter().next().expect("len checked");
                self.decorate_item(&mut item);
                AgendaPrefixResolution::One(Box::new(item))
            }
            _ => AgendaPrefixResolution::Ambiguous(
                matches
                    .into_iter()
                    .take(16)
                    .map(|item| (item.id, item.title))
                    .collect(),
            ),
        }
    }

    /// Boot re-announcement (loud-badges guardrail): re-emit the rail
    /// announcement for every OPEN agenda-backed ask so the state-line
    /// cache, the attention nudge, and every connecting rail repopulate
    /// without waiting for the Agenda tab's JS bootstrap. Parked form —
    /// no expiry, not held (a live waiter re-arms its own deadline by
    /// re-announcing); the attention nudge dedups by id, and same-id
    /// re-shows are harmless on every rail. DISMISSED items stay off it:
    /// the owner cleared those rails deliberately and a restart must not
    /// undo the gesture — the Agenda card's open-panel affordance is the
    /// way back, and answer/reopen clears the marker (the log keeps the
    /// dismissal as history). Returns how many were announced.
    pub(crate) fn announce_open_asks(&self) -> usize {
        let items = self.snapshot();
        let mut announced = 0;
        for item in &items {
            if item.status == super::types::AgendaStatus::Open
                && item.ask.is_some()
                && item.dismissed.is_none()
            {
                let session = item.provenance.session_id.clone();
                self.announce_ask(item, session);
                announced += 1;
            }
        }
        announced
    }

    /// Daemon-internal ask-delivery write-back (the session supervisor's
    /// delivery arm only — no command twin): records whether the answered
    /// ask reached a live asking session on `answer.delivered`, and
    /// broadcasts the change so the "answered · awaiting pickup" chip
    /// updates live.
    pub(crate) fn record_ask_delivery(
        &self,
        item_id: &str,
        delivered: bool,
        session_id: Option<String>,
    ) -> Result<AgendaItem, AgendaError> {
        let (mut item, counts, seq) = {
            let mut store = self.lock();
            let item = store.record_ask_delivery(item_id, delivered, session_id, now_ms())?;
            let counts = store.counts();
            let seq = broadcast_seq(&store, &item.id);
            (item, counts, seq)
        };
        self.decorate_item(&mut item);
        self.bus.send(AppEvent::AgendaChanged {
            item: item.clone(),
            counts,
            seq,
        });
        Ok(item)
    }

    /// Daemon-internal occurrence write-back (scheduler only): appends the
    /// `record_occurrence` op and broadcasts the change.
    pub(crate) fn record_occurrence(
        &self,
        write: OccurrenceWriteBack<'_>,
    ) -> Result<AgendaItem, AgendaError> {
        let (mut item, counts, seq) = {
            let mut store = self.lock();
            let item = store.record_occurrence(write, now_ms())?;
            let counts = store.counts();
            let seq = broadcast_seq(&store, &item.id);
            (item, counts, seq)
        };
        self.decorate_item(&mut item);
        self.bus.send(AppEvent::AgendaChanged {
            item: item.clone(),
            counts,
            seq,
        });
        Ok(item)
    }

    /// Lightweight full fold snapshot for in-process planners (scheduler) that
    /// only inspect raw item/effect state: refreshes from disk if stale and
    /// clones the items once, skipping client-facing decoration (`decorate_items`,
    /// disk fireability validation, `blocked_on`) and the `served` double-clone.
    /// If a stale refresh absorbed foreign daemon appends, decorates and
    /// broadcasts only those changed items so connected frontends still converge.
    pub(crate) fn raw_snapshot(&self) -> Vec<AgendaItem> {
        let (items, counts, seq, foreign) = {
            let mut store = self.lock();
            if let Err(err) = store.refresh_if_stale() {
                eprintln!("[agenda] refresh before read failed: {err}");
            }
            let items = store.snapshot();
            let foreign = store.drain_foreign_changes();
            let counts = if foreign.is_empty() {
                AgendaCounts::default()
            } else {
                store.counts()
            };
            (items, counts, store.seq(), foreign)
        };
        if !foreign.is_empty() {
            let batch_seq = seq.saturating_sub(1);
            let mut changed: Vec<AgendaItem> = foreign
                .into_iter()
                .filter_map(|id| items.iter().find(|item| item.id == id).cloned())
                .collect();
            if !changed.is_empty() {
                self.decorate_in_context(Some(&items), &mut changed);
                for item in changed {
                    self.bus.send(AppEvent::AgendaChanged {
                        item,
                        counts,
                        seq: batch_seq,
                    });
                }
            }
        }
        items
    }

    /// Fresh full snapshot: every item oldest-first, decorated with this
    /// read's clock — the in-process consumers' view (triggers, PR scanner,
    /// boot re-announce; ruling R-AS5: no serving window ever filters what
    /// they see). Serving lanes that also need counts/seq/delta grain use
    /// [`Self::serving_read`]; planners that only need raw fold fields use
    /// [`Self::raw_snapshot`].
    pub(crate) fn snapshot(&self) -> Vec<AgendaItem> {
        self.read_decorated_all(false).all
    }

    /// One serving read carrying BOTH grains (Track AS S4): the full
    /// decorated fold (`all` — cross-item derivations and the summary
    /// projection's served flags need it even when only a subset is
    /// served) and the `served` subset a delta cursor selects (equal to
    /// `all` without a cursor). Decorated once, against the whole fold.
    pub(crate) fn serving_read(&self, since_seq: Option<u64>) -> AgendaServingRead {
        let DecoratedRead {
            all,
            counts,
            skipped_lines,
            seq,
            seq_by_id,
        } = self.read_decorated_all(since_seq.is_some());
        let served = match since_seq {
            // Missing map entries (unreachable by construction — every
            // folded item got there via an op that recorded its seq)
            // INCLUDE rather than drop: this is a healing lane, and
            // over-returning is safe where under-returning loses data.
            // A future cursor serves the full set — resync as repair.
            Some(cursor) if cursor <= seq => all
                .iter()
                .filter(|item| seq_by_id.get(&item.id).copied().unwrap_or(u64::MAX) >= cursor)
                .cloned()
                .collect(),
            _ => all.clone(),
        };
        AgendaServingRead {
            all,
            served,
            counts,
            skipped_lines,
            seq,
        }
    }

    fn read_decorated_all(&self, need_seq_map: bool) -> DecoratedRead {
        let (mut all, counts, skipped_lines, seq, seq_by_id, foreign) = {
            let mut store = self.lock();
            if let Err(err) = store.refresh_if_stale() {
                eprintln!("[agenda] refresh before read failed: {err}");
            }
            let items = store.snapshot();
            let seq_by_id = if need_seq_map {
                items
                    .iter()
                    .filter_map(|item| store.item_seq(&item.id).map(|seq| (item.id.clone(), seq)))
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
            (
                items,
                store.counts(),
                store.skipped_lines(),
                store.seq(),
                seq_by_id,
                store.drain_foreign_changes(),
            )
        };
        self.decorate_items(&mut all);
        // The refold-diff broadcast (Track AS S8, ruling Q6): items a
        // stale refresh absorbed from ANOTHER daemon's appends emit one
        // coalesced `agenda_changed` batch — every event carrying the
        // same post-refold seq (the last folded line) and the same
        // fresh counts — so daemon A's browsers hear daemon B's writes
        // without polling. Damped by construction: the buffer drains
        // once per refresh.
        if !foreign.is_empty() {
            let batch_seq = seq.saturating_sub(1);
            for id in foreign {
                if let Some(item) = all.iter().find(|item| item.id == id) {
                    self.bus.send(AppEvent::AgendaChanged {
                        item: item.clone(),
                        counts,
                        seq: batch_seq,
                    });
                }
            }
        }
        DecoratedRead {
            all,
            counts,
            skipped_lines,
            seq,
            seq_by_id,
        }
    }

    /// Whether one of `session_ids` fired an occurrence whose latest run
    /// carries an attestation — the "this seat honestly finished" half
    /// of the external wrapper's terminal-goodbye conclude shape (see
    /// [`AgendaStore::session_occurrence_attested`]; the store freshens
    /// from disk first, so an attest applied through a co-homed daemon
    /// counts).
    pub(crate) fn session_occurrence_attested(&self, session_ids: &[&str]) -> bool {
        self.lock().session_occurrence_attested(session_ids)
    }

    /// One page of the raw op log (read-only; the `GET /api/agenda/ops`
    /// surface). Holds the same store lock every append completes under,
    /// so a page can never contain a torn in-process line — see
    /// [`AgendaStore::read_ops`] for the cursor and forward-compat
    /// contract.
    pub(crate) fn read_ops(
        &self,
        since: u64,
        item: Option<&str>,
        limit: usize,
    ) -> std::io::Result<super::store::AgendaOpsPage> {
        self.lock().read_ops(since, item, limit)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AgendaStore> {
        // Poison recovery is sound here: disk is authoritative, and the
        // staleness check refolds from disk whenever lengths diverge.
        match self.store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Track AO intake, the journal-side checks (ruling Q2): the
    /// occurrence exists and belongs to the named item, and the
    /// gate-resolved actor session is in its `started_history` —
    /// Rider A's lineage law, with NO second resolver: superseded
    /// originals and admitted successors both attest (last-wins is the
    /// fold's concern). Non-session actors are refused by name (R5):
    /// attestation is the fired session's self-report; an owner
    /// statement about a run is a verification lane and must not wear
    /// this label. Accepted while `started` and after a terminal alike
    /// (late attests are display-only downstream); a prepared-only
    /// occurrence has no started lineage and refuses on membership.
    /// The session id is gate-bound by token possession — never echoed
    /// from request fields — so membership here is attribution, not
    /// claim.
    fn verify_attest_binding(
        &self,
        id: &str,
        occurrence: &str,
        actor: Option<&super::types::AgendaActor>,
    ) -> Result<(), AgendaError> {
        let Some(session_id) = actor.and_then(|actor| actor.session_id.as_deref()) else {
            return Err(AgendaError::Invalid(
                "attest is the fired session's self-report — non-session actors cannot \
                 attest (an owner statement about a run is a verification lane, not \
                 self-report)"
                    .into(),
            ));
        };
        let progress = self
            .with_journal(|journal| {
                journal
                    .refresh_if_stale()
                    .map(|()| journal.progress(occurrence))
            })
            .ok_or_else(|| {
                AgendaError::Invalid(
                    "attest: the occurrence journal is unavailable — cannot verify the \
                     attestation binding"
                        .into(),
                )
            })?
            .map_err(|err| {
                AgendaError::Invalid(format!(
                    "attest: the occurrence journal is unreadable ({err}) — cannot verify \
                     the attestation binding"
                ))
            })?;
        match progress.item_id.as_deref() {
            None => {
                return Err(AgendaError::NotFound(format!(
                    "attest: occurrence {occurrence} is not in this daemon's journal"
                )))
            }
            Some(owner) if owner != id => {
                return Err(AgendaError::Invalid(format!(
                    "attest: occurrence {occurrence} belongs to item {owner}, not {id}"
                )))
            }
            Some(_) => {}
        }
        if !progress
            .started_history
            .iter()
            .any(|started| started == session_id)
        {
            return Err(AgendaError::Invalid(format!(
                "attest: session {session_id} is not in occurrence {occurrence}'s started \
                 lineage — only the fired session (or its resume successors) attests"
            )));
        }
        Ok(())
    }

    /// Run `f` with the handle's journal reader (lazily opened, its own
    /// mutex — never nested with the store lock). `None` when the
    /// journal cannot be opened; callers degrade honestly.
    fn with_journal<T>(&self, f: impl FnOnce(&mut OccurrenceJournal) -> T) -> Option<T> {
        let mut guard = match self.decoration_journal.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.is_none() {
            match OccurrenceJournal::open(&self.dir) {
                Ok(journal) => *guard = Some(journal),
                Err(err) => {
                    eprintln!("[agenda] opening occurrence journal failed: {err}");
                    return None;
                }
            }
        }
        guard.as_mut().map(f)
    }

    /// Stamp the display-only planner derivations
    /// (`effects[].next_fire_ms`, `deferred_until`, `watched_by`) onto
    /// freshly folded item clones, with the clock of this read — the
    /// serving seam for every client-facing copy (list snapshots,
    /// command responses, `agenda_changed` broadcasts). Computed by the
    /// REAL planner functions
    /// ([`super::reminders::decorate_planner_fields`]), so frontends
    /// never reimplement the math. Journal trouble degrades to
    /// undecorated items (absence claims nothing). Never called under
    /// the store lock — the journal reader has its own. `items` here is
    /// the FULL folded set (the list snapshot); a partial slice goes
    /// through [`Self::decorate_item`], which supplies the full-fold
    /// context the cross-item derivations need.
    fn decorate_items(&self, items: &mut [AgendaItem]) {
        self.decorate_in_context(None, items);
    }

    /// Decorate one item copy (command responses, `agenda_changed`
    /// broadcasts) against the FULL current fold: the trigger-lane
    /// derivations read across items (match candidates, dependency
    /// targets, watcher effects), so a lone item decorated against
    /// itself under-reports `next_fire_ms` and never carries
    /// `watched_by`. Sequential locks, never nested: the store lock for
    /// the context snapshot drops before the journal lock is taken.
    fn decorate_item(&self, item: &mut AgendaItem) {
        let context = {
            let mut store = self.lock();
            if let Err(err) = store.refresh_if_stale() {
                eprintln!("[agenda] refresh before decoration failed: {err}");
            }
            store.snapshot()
        };
        self.decorate_in_context(Some(&context), std::slice::from_mut(item));
    }

    fn decorate_in_context(&self, context: Option<&[AgendaItem]>, items: &mut [AgendaItem]) {
        let policy = self.reminder_policy();
        let now_ms = now_ms();
        self.with_journal(|journal| {
            if let Err(err) = journal.refresh_if_stale() {
                eprintln!("[agenda] journal refresh for decoration failed: {err}");
            }
            super::reminders::decorate_planner_fields(
                context,
                items,
                journal,
                &policy,
                now_ms,
                &super::scheduler::local_minute_of_day_at,
            );
        });
        // Fireability decoration (display-only, the `next_fire_ms`
        // pattern): stamped exactly where an approve/re-arm affordance
        // could render — an open item's pending-review or suspended
        // effect — so the dashboard withholds Approve on an unfireable
        // manifest and opens the editor on the named field instead. The
        // SAME validator the propose/approve intake runs, so the served
        // verdict and the refusal a click would meet can never disagree.
        let staleness_ms = policy.staleness_ms();
        for item in items.iter_mut() {
            if item.status != super::types::AgendaStatus::Open {
                continue;
            }
            let provenance = item.provenance.session_id.clone();
            for effect in item.effects.iter_mut() {
                // A withdrawn husk offers no Approve/re-arm affordance —
                // it is never approvable, so it gets no fireability stamp
                // (the serving decoration reflects no-pending-effect).
                let approvable =
                    (effect.approval.is_none() || effect.suspended()) && effect.withdrawn.is_none();
                if !approvable {
                    continue;
                }
                effect.fireability_refusal = super::fireability::validate(
                    super::fireability::FireabilityCandidate::of_manifest(&effect.manifest),
                    provenance.as_deref(),
                    &self.spawn_ctx,
                    staleness_ms,
                    now_ms,
                )
                .err()
                .map(|refusal| refusal.view());
            }
        }
        // Approve-while-blocked decoration (the `next_fire_ms` pattern),
        // served BESIDE the fireability verdicts above: the named causes
        // keeping each open item blocked, resolved against the full fold
        // so a dependency target outside the served slice still gets its
        // live title/status served — approve surfaces derive their
        // confirm from this, never from a client-side join. Advisory by
        // doctrine: it names, it never gates (the fireability stamp is
        // what withholds Approve; this one only makes the confirm
        // honest). The same pass stamps the OWED-COMPLETION verdict
        // (`completable` — [`super::summary::item_owed_completion`]),
        // so event-lane copies carry the needs-you rail's Complete
        // classification as fresh as their blocked causes. Compute-
        // then-stamp like the planner views: the universe borrow ends
        // before the mutable pass.
        let blocked_views: Vec<(Option<Vec<super::types::AgendaBlockedOn>>, bool)> = {
            let universe: &[AgendaItem] = context.unwrap_or(items);
            items
                .iter()
                .map(|item| {
                    let causes = super::summary::blocked_on(universe, item);
                    (
                        (!causes.is_empty()).then_some(causes),
                        super::summary::item_owed_completion(universe, item),
                    )
                })
                .collect()
        };
        for (item, (causes, completable)) in items.iter_mut().zip(blocked_views) {
            item.blocked_on = causes;
            item.completable = completable;
        }

        // Structural live pickup decoration. The op records WHO picked
        // the item up; the supervisor registry answers whether that
        // session is alive NOW. Lock contention omits the claim for this
        // read instead of serving a stale ownership bit. Closed items
        // keep their pickup history but never advertise active work.
        let live_sessions = crate::session_supervisor::published_live_session_registry()
            .and_then(|registry| registry.live_wrapper_ids());
        for item in items {
            for note in &mut item.annotations {
                note.live = item.status == super::types::AgendaStatus::Open
                    && note.pickup
                    && note.session_id.as_ref().is_some_and(|session_id| {
                        live_sessions
                            .as_ref()
                            .is_some_and(|live| live.contains(session_id))
                    });
            }
        }
    }

    /// One page of the raw occurrence journal (read-only; the
    /// `GET /api/agenda/occurrences` surface). Runs under the handle's
    /// journal mutex — see [`OccurrenceJournal::read_page`] for the
    /// cursor contract and why a page never splits a concurrent
    /// scheduler append.
    pub(crate) fn read_occurrences(
        &self,
        since: u64,
        item: Option<&str>,
        limit: usize,
    ) -> std::io::Result<super::reminders::AgendaOccurrencesPage> {
        self.with_journal(|journal| journal.read_page(since, item, limit))
            .unwrap_or_else(|| {
                Err(std::io::Error::other(
                    "occurrence journal unavailable on this daemon",
                ))
            })
    }

    /// The started-session lineage the journal recorded for one
    /// occurrence (fold view, in journal order — the boot commission
    /// sweep's lineage seeds). `None` when the journal cannot be
    /// opened; callers degrade honestly.
    pub(crate) fn occurrence_started_history(&self, occurrence_id: &str) -> Option<Vec<String>> {
        self.with_journal(|journal| {
            if let Err(err) = journal.refresh_if_stale() {
                eprintln!("[agenda] journal refresh for started history failed: {err}");
            }
            journal.progress(occurrence_id).started_history
        })
    }

    /// Per-session source linkage for the session catalog's grid
    /// envelope, composed here so the catalog never touches the store:
    /// the journal's reverse fold names the occurrence and owning item
    /// (every resume-lineage member resolves to the same occurrence,
    /// whose current state speaks for the lineage), and the item store
    /// contributes the title plus the digest-bound sealed inputs of the
    /// effect whose `last_run` recorded that occurrence.
    /// Derive-don't-mirror: computed per read, nothing persisted. A
    /// deleted item degrades to the id-only block; an effect
    /// re-proposed since the fire loses its ref match (`last_run` is
    /// the durable occurrence↔effect link, and the manifest is the only
    /// record of the refs). `None` when the journal cannot be opened.
    /// Journal mutex and store lock are taken sequentially, never
    /// nested — the [`Self::decorate_items`] discipline.
    pub(crate) fn session_agenda_envelopes(
        &self,
    ) -> Option<std::collections::HashMap<String, SessionAgendaEnvelope>> {
        let links = self.with_journal(|journal| {
            if let Err(err) = journal.refresh_if_stale() {
                eprintln!("[agenda] journal refresh for session links failed: {err}");
            }
            journal.session_links()
        })?;
        let mut items: std::collections::HashMap<String, Option<AgendaItem>> =
            std::collections::HashMap::new();
        for link in links.values() {
            if !items.contains_key(&link.item_id) {
                items.insert(link.item_id.clone(), self.item_by_id(&link.item_id));
            }
        }
        Some(
            links
                .into_iter()
                .map(|(session_id, link)| {
                    let item = items.get(&link.item_id).and_then(|item| item.as_ref());
                    let running_effect = item.and_then(|item| {
                        item.effects.iter().find(|effect| {
                            effect
                                .last_run
                                .as_ref()
                                .is_some_and(|run| run.occurrence_id == link.occurrence_id)
                        })
                    });
                    let sealed_inputs = running_effect
                        .map(|effect| effect.manifest.binding_refs.clone())
                        .unwrap_or_default();
                    let attestation = running_effect
                        .and_then(|effect| effect.last_run.as_ref())
                        .and_then(|run| run.attestation.clone());
                    let envelope = SessionAgendaEnvelope {
                        item_id: link.item_id,
                        item_title: item.map(|item| item.title.clone()),
                        occurrence_id: link.occurrence_id,
                        occurrence_state: link.state,
                        lineage_role: link.lineage_role,
                        attempt: link.attempt,
                        attestation,
                        sealed_inputs,
                    };
                    (session_id, envelope)
                })
                .collect(),
        )
    }
}

/// One fired session's derived source linkage — the grid envelope's
/// agenda block ([`AgendaHandle::session_agenda_envelopes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionAgendaEnvelope {
    pub(crate) item_id: String,
    /// `None` when the item no longer exists (the linkage outlives it).
    pub(crate) item_title: Option<String>,
    pub(crate) occurrence_id: String,
    pub(crate) occurrence_state: OccurrenceState,
    /// This session's place in the occurrence's resume lineage (Track
    /// AO §2.8): the tip is what the next terminal resolves through;
    /// superseded members still belong to the run's lineage.
    pub(crate) lineage_role: super::reminders::SessionLineageRole,
    /// The occurrence's regeneration ordinal (display-only), when it is
    /// a bounded auto-retry.
    pub(crate) attempt: Option<u32>,
    /// The run's self-report (Track AO), present when the effect's
    /// `last_run` still names this occurrence — the same match the
    /// sealed inputs ride; a newer occurrence replacing `last_run`
    /// drops it here while the op log keeps the history (the ruled v1
    /// limit).
    pub(crate) attestation: Option<super::types::AgendaAttestation>,
    /// The digest-bound binding refs of the manifest that ran this
    /// occurrence; empty when unmatched (item gone, or re-proposed
    /// since the fire).
    pub(crate) sealed_inputs: Vec<super::types::BindingRef>,
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}
