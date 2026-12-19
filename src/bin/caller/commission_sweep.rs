//! The unfinished-commission boot sweep: the readopt pass's
//! commission-lens complement.
//!
//! Boot auto-readopt resumes what died MID-WORK — the transport lens
//! (`running`/`interrupted` metas, pending limit parks, the dead boot's
//! fail-closed occurrences) — and idle sessions stay down by ruled
//! design. But "idle" and "finished" are different claims: a seat whose
//! commission is unfinished (occurrence started, never attested, never
//! deliberately terminaled) looks exactly like a finished one to the
//! mid-work lens, so a crash-boot used to strand paused commissioned
//! work silently (three live specimens, 2026-07-29/30). This sweep runs
//! ONCE per boot, inside the readopt pass after the ordinary mid-work
//! loop, and keys on UNFINISHED COMMISSIONS, never idleness — the
//! idle-stays-down law is untouched for everything without agenda debt.
//!
//! The classifier is the AO safe-to-stop conjunction read at boot (the
//! grid envelope's rule: safe-to-stop is fail-closed from durable
//! journal facts alone — process state can never talk the debt away).
//! NOT safe to stop AND not running = stranded: an open item's effect
//! whose `last_run` a crash left `unknown`, unattested, with no live
//! wrapper anywhere in its resume lineage. Everything derives from the
//! item store's fold, the occurrence journal, and the shared lineage
//! walker — the sweep keeps no bookkeeping of its own.
//!
//! Three lanes, nothing else:
//! - **Wake** — occurrences THIS boot's recovery fail-closed (the
//!   readopt seeds): the standard delivery-aware
//!   continue-where-you-left-off resume, through the readopt guard
//!   ladder under [`crate::boot_readopt::ResumeLens::OpenCommission`] —
//!   identical rungs (owner stop, staleness, live tip, admission CAS)
//!   except that a concluded/idle lineage tip resumes instead of
//!   staying down, because the commission — not the session status —
//!   is the question. Bounded by the agenda streak brake and the shared
//!   per-boot cap; the scheduler's readopt watch re-keys the occurrence
//!   onto the admitted successor exactly as for ordinary readopts, so
//!   the woken seat can still attest.
//! - **List** — what the sweep must not or cannot wake, parked in ONE
//!   needs-you agenda task (found or created by
//!   [`COMMISSION_SWEEP_TAG`], annotated once per boot) beside one
//!   attention notification: `failed` runs (a deliberate terminal —
//!   NEVER auto re-fired; the owner re-arms by re-approving the
//!   unchanged digest), suspended series (the brake), strandings older
//!   than this boot, spawnless fail-closes, and wakes that were
//!   refused or died inside the verify window. Never silence, never a
//!   re-fire.
//! - **Settled** (silent) — attested runs (the seat self-reported; even
//!   `blocked` is a delivered outcome, not a stranding), `completed`
//!   terminals, items no longer open, effects the planner will fire
//!   again (`next_fire_ms`: an armed standing series or a trigger
//!   walk's bounded regeneration carries its own continuity — waking
//!   beside it would race the planner), and lineages with a live
//!   wrapper or a resume already dispatched this boot.

use crate::agenda::{
    AgendaActor, AgendaCommand, AgendaHandle, AgendaItem, AgendaKind, AgendaStatus,
};
use crate::boot_readopt::{
    decide_candidate_with_lens, MidWorkClass, ReadoptCandidate, ReadoptDecision, ResumeLens,
};
use crate::event::{AppEvent, ControlMsg, EventBus};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The stable tag naming THE needs-you task (find-or-create key, the
/// PRs-hub pattern): one open item carries every boot's stranded list.
pub(crate) const COMMISSION_SWEEP_TAG: &str = "commission-sweep";

/// The sweep's self-described `source` label on its agenda writes.
const COMMISSION_SWEEP_SOURCE: &str = "commission-sweep";

const NEEDS_YOU_TITLE: &str = "Stranded commissions need attention";

const NEEDS_YOU_BODY: &str = "Commissioned sessions stranded across daemon crash-boots land \
     here when the boot sweep cannot wake them: failed runs (never auto re-fired), suspended \
     series (the failure-streak brake), strandings older than the latest boot, and wakes that \
     could not be dispatched. Re-approve an item's manifest to re-arm it (one click on the \
     unchanged digest), resume its session from the Sessions tab, or retire the item. Each \
     boot's sweep appends the current list below; nothing on it is ever re-fired \
     automatically.";

/// Listed entries named in full per annotation/notification; overflow is
/// counted, never dropped silently.
const LIST_DETAIL_CAP: usize = 16;

/// One stranded commission, as the classifier named it — derived
/// entirely from the item store's fold (`effect.last_run`), never
/// stored anywhere by the sweep.
#[derive(Debug, Clone)]
pub(crate) struct CommissionRef {
    pub(crate) occurrence_id: String,
    pub(crate) item_id: String,
    /// Item-authored text: render quoted, like every title.
    pub(crate) item_title: String,
    /// The write-back state that made it a candidate: `failed` |
    /// `unknown`.
    pub(crate) run_state: String,
    /// The journal lineage tip (`last_run.session_id`) — `None` for a
    /// spawnless fail-close (the dispatch died with the process).
    pub(crate) session_id: Option<String>,
}

/// The classifier's per-commission verdict. Settled commissions are not
/// represented — absence claims nothing.
#[derive(Debug)]
pub(crate) enum CommissionStanding {
    /// Stranded by this boot's classification with a resume lineage to
    /// wake: dispatch the standard continue-where-you-left-off resume.
    Wake(CommissionRef),
    /// Owner lane: listed in the needs-you task with the reason —
    /// never woken, never re-fired.
    List(CommissionRef, String),
    /// A `completed` transport terminal with NO attestation: the
    /// write-back records the transport ending, not arc completion (the
    /// 19:00 limit-wave class), so it may dress an interrupted mid-arc
    /// seat as done. Whether the arc concluded needs the session's own
    /// durable status — `plan_sweep` consults it and LISTS the
    /// interrupted ones (never a wake: by sweep time the stranding
    /// predates this boot, the stale-stranding law's lane); every other
    /// completed run stays settled.
    CompletedUnattested(CommissionRef),
}

/// The open-commission conjunction (the AO safe-to-stop rule read at
/// boot), pure over the decorated item fold. `fresh_fail_closes` is the
/// set of occurrence ids THIS boot's recovery fail-closed (the readopt
/// seeds): only those are wake-eligible — the wake resumes what this
/// crash stranded, while older strandings (whose 15-minute re-key watch
/// is long gone, so a woken seat could never attest) go to the owner
/// lane instead of looping a wake every boot.
pub(crate) fn classify_commissions(
    items: &[AgendaItem],
    fresh_fail_closes: &HashSet<String>,
) -> Vec<CommissionStanding> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut standings = Vec::new();
    for item in items {
        if item.status != AgendaStatus::Open {
            continue; // the commission was completed or retired — settled
        }
        for effect in &item.effects {
            let Some(run) = effect.last_run.as_ref() else {
                continue; // never fired — nothing started, nothing stranded
            };
            if !seen.insert(run.occurrence_id.clone()) {
                continue;
            }
            if run.attestation.is_some() {
                // The fired session self-reported (achieved, partial,
                // blocked, or abandoned alike): a delivered outcome,
                // not a silent stranding — idle-done stays down.
                continue;
            }
            if effect.next_fire_ms.is_some() {
                // The planner will fire this effect again (armed
                // standing series, trigger regeneration): machinery
                // already carries the continuity — waking the old seat
                // beside it would race the next fire.
                continue;
            }
            let cref = CommissionRef {
                occurrence_id: run.occurrence_id.clone(),
                item_id: item.id.clone(),
                item_title: item.title.clone(),
                run_state: run.state.clone(),
                session_id: run.session_id.clone(),
            };
            if run.state == "completed" {
                // The interrupted-mid-arc blindness (2026-08-01 owner
                // specimen): "completed" is a TRANSPORT ending, and
                // unattested it proves nothing about the arc — the
                // session's own status decides in plan_sweep.
                standings.push(CommissionStanding::CompletedUnattested(cref));
                continue;
            }
            if !matches!(run.state.as_str(), "failed" | "unknown") {
                // `started` = a live (or co-homed) run owns it;
                // `missed` = a settled terminal with its own lane.
                continue;
            }
            if run.state == "failed" {
                standings.push(CommissionStanding::List(
                    cref,
                    "the run failed — never auto re-fired; re-approve the manifest to re-arm"
                        .to_string(),
                ));
            } else if effect.suspended() {
                standings.push(CommissionStanding::List(
                    cref,
                    "standing series suspended after repeated failures — re-approve the \
                     unchanged digest to re-arm"
                        .to_string(),
                ));
            } else if !fresh_fail_closes.contains(&run.occurrence_id) {
                standings.push(CommissionStanding::List(
                    cref,
                    "stranded before this boot — resume the session by hand or re-approve \
                     the manifest"
                        .to_string(),
                ));
            } else if cref.session_id.is_none() {
                standings.push(CommissionStanding::List(
                    cref,
                    "crashed before its session dispatched — re-approve the manifest to \
                     reschedule"
                        .to_string(),
                ));
            } else {
                standings.push(CommissionStanding::Wake(cref));
            }
        }
    }
    standings
}

/// The sweep's dispatch plan: wire messages for the wake lane, reasons
/// for the owner lane. Wakes carry the ladder candidate session id so
/// the verify pass can walk its lineage.
#[derive(Debug, Default)]
pub(crate) struct SweepPlan {
    pub(crate) wakes: Vec<(CommissionRef, String, Box<ControlMsg>)>,
    pub(crate) listed: Vec<(CommissionRef, String)>,
}

/// Decide deliverability for each wake-shaped standing: resolve the
/// occurrence's resume lineage (journal `started_history` ∪ the
/// write-back tip, closed over the shared walker), drop candidates a
/// live wrapper or an already-dispatched resume covers, and run the
/// readopt guard ladder under the open-commission lens. Undispatchable
/// wakes fall to the owner lane — never silence.
pub(crate) fn plan_sweep(
    home: &Path,
    standings: Vec<CommissionStanding>,
    lineage_history: &HashMap<String, Vec<String>>,
    now_secs: u64,
    live: &HashSet<String>,
    dispatched_sessions: &HashSet<String>,
) -> SweepPlan {
    let mut plan = SweepPlan::default();
    for standing in standings {
        let (cref, session, wake) = match standing {
            CommissionStanding::List(cref, reason) => {
                plan.listed.push((cref, reason));
                continue;
            }
            CommissionStanding::Wake(cref) => match cref.session_id.clone() {
                Some(session) => (cref, session, true),
                // Unreachable by classification; fail toward the owner
                // lane rather than dropping it.
                None => {
                    plan.listed.push((
                        cref,
                        "wake undispatchable — no session recorded for the occurrence".to_string(),
                    ));
                    continue;
                }
            },
            CommissionStanding::CompletedUnattested(cref) => {
                let Some(session) = cref.session_id.clone() else {
                    continue; // no session ever ran — nothing mid-arc
                };
                if !session_ended_interrupted(home, &session) {
                    // The transport ending stands unchallenged: the
                    // session's own durable status shows no
                    // interrupted-mid-arc evidence — settled, today's
                    // behavior.
                    continue;
                }
                (cref, session, false)
            }
        };
        let mut seeds: Vec<String> = lineage_history
            .get(&cref.occurrence_id)
            .cloned()
            .unwrap_or_default();
        if !seeds.iter().any(|seed| seed == &session) {
            seeds.push(session.clone());
        }
        let seed_refs: Vec<&str> = seeds.iter().map(String::as_str).collect();
        let lineage =
            crate::session_supervisor::resume_lineage::resolve_resume_lineage(home, &seed_refs);
        let mut members: HashSet<&str> = lineage
            .wrapper_records
            .iter()
            .map(|record| record.intendant_session_id.as_str())
            .collect();
        members.extend(seeds.iter().map(String::as_str));
        if members.iter().any(|id| live.contains(*id)) {
            // Not stranded after all: a wrapper in the lineage is live
            // (a co-homed daemon's seat, a manual resume) — the running
            // session owns the outcome. Silent, like every live lineage.
            continue;
        }
        if members.iter().any(|id| dispatched_sessions.contains(*id)) {
            // The mid-work pass already dispatched this lineage's
            // resume; the commission rides that seat and the readopt
            // summary reports its outcome.
            continue;
        }
        if !wake {
            // The interrupted-mid-arc lane: a "completed"-dressed run
            // whose seat's durable status says interrupted, with no
            // live or already-resumed lineage — LISTED, never woken
            // (prior-boot by construction; the stale-stranding law).
            plan.listed.push((
                cref,
                "ended interrupted mid-task without attesting — the arc looks unconcluded; \
                 resume the session by hand or re-approve the manifest"
                    .to_string(),
            ));
            continue;
        }
        let mut candidate = ReadoptCandidate {
            session_id: session.clone(),
            class: MidWorkClass::Agenda,
            suspended: false,
            activity_secs: 0,
        };
        if let Some(dir) =
            crate::session_log::SessionLog::find_session_by_id_in_home(home, &session)
        {
            candidate.activity_secs = crate::boot_readopt::activity_mtime_secs(&dir);
        }
        match decide_candidate_with_lens(
            home,
            &candidate,
            now_secs,
            live,
            ResumeLens::OpenCommission,
        ) {
            ReadoptDecision::Readopt(resume) => plan.wakes.push((cref, session, resume)),
            ReadoptDecision::LeftDead(reason) => plan
                .listed
                .push((cref, format!("wake undispatchable — {reason}"))),
        }
    }
    plan
}

/// The per-boot annotation appended to the needs-you task: the CURRENT
/// stranded list, one line per commission. Pure text — data, never
/// instructions (bodies doctrine). Stable across identical boots so the
/// caller can skip consecutive duplicates.
pub(crate) fn stranded_annotation(listed: &[(CommissionRef, String)]) -> String {
    let mut lines = vec![format!(
        "Boot sweep: {} stranded commission(s) need you.",
        listed.len()
    )];
    for (cref, reason) in listed.iter().take(LIST_DETAIL_CAP) {
        lines.push(format!(
            "- {} \u{201c}{}\u{201d} (item {}, occurrence {}) — {}",
            cref.run_state,
            cref.item_title,
            short_id(&cref.item_id),
            short_id(&cref.occurrence_id),
            reason
        ));
    }
    if listed.len() > LIST_DETAIL_CAP {
        lines.push(format!("…and {} more.", listed.len() - LIST_DETAIL_CAP));
    }
    lines.join("\n")
}

/// Find or create THE needs-you task (oldest open item carrying the
/// tag — ULID order, the PRs-hub convention) and append this boot's
/// list, skipping an identical consecutive annotation so a
/// crash-looping daemon never stacks copies of the same list.
fn park_needs_you(
    handle: &AgendaHandle,
    listed: &[(CommissionRef, String)],
) -> Result<String, String> {
    let snapshot = handle.snapshot();
    let mut anchors: Vec<&AgendaItem> = snapshot
        .iter()
        .filter(|item| {
            item.status == AgendaStatus::Open
                && item.tags.iter().any(|tag| tag == COMMISSION_SWEEP_TAG)
        })
        .collect();
    anchors.sort_by(|a, b| a.id.cmp(&b.id));
    let text = stranded_annotation(listed);
    let item_id = match anchors.first() {
        Some(item) => {
            if item
                .annotations
                .last()
                .is_some_and(|note| note.text == text)
            {
                return Ok(item.id.clone());
            }
            item.id.clone()
        }
        None => {
            handle
                .apply(
                    AgendaCommand::Add {
                        kind: AgendaKind::Task,
                        title: NEEDS_YOU_TITLE.to_string(),
                        body: NEEDS_YOU_BODY.to_string(),
                        tags: vec![COMMISSION_SWEEP_TAG.to_string()],
                        due_ms: None,
                        source: Some(COMMISSION_SWEEP_SOURCE.to_string()),
                        refs: Vec::new(),
                    },
                    Some(AgendaActor::daemon()),
                )
                .map_err(|err| format!("park needs-you task: {err}"))?
                .id
        }
    };
    handle
        .apply(
            AgendaCommand::Annotate {
                id: item_id.clone(),
                text,
                source: Some(COMMISSION_SWEEP_SOURCE.to_string()),
            },
            Some(AgendaActor::daemon()),
        )
        .map_err(|err| format!("annotate needs-you task: {err}"))?;
    Ok(item_id)
}

/// One visible summary per boot (id keyed by boot so repeats never
/// stack), silence when the sweep found nothing. Only VERIFIED
/// continuations count as woken — the caller has already reclassified
/// dispatches that died into `listed`.
pub(crate) fn sweep_notification(
    boot_id: &str,
    woken: &[(CommissionRef, String)],
    listed: &[(CommissionRef, String)],
    needs_you_item: Option<&str>,
) -> Option<AppEvent> {
    if woken.is_empty() && listed.is_empty() {
        return None;
    }
    let mut title_parts = Vec::new();
    if !woken.is_empty() {
        title_parts.push(format!("{} session(s) woken", woken.len()));
    }
    if !listed.is_empty() {
        title_parts.push(format!("{} need(s) you", listed.len()));
    }
    let mut lines = Vec::new();
    if !woken.is_empty() {
        lines.push(format!(
            "Woken to continue: {}.",
            woken
                .iter()
                .take(LIST_DETAIL_CAP)
                .map(|(cref, session)| {
                    format!(
                        "\u{201c}{}\u{201d} ({})",
                        cref.item_title,
                        short_id(session)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !listed.is_empty() {
        lines.push(format!(
            "Needs you (never auto re-fired): {}.",
            listed
                .iter()
                .take(LIST_DETAIL_CAP)
                .map(|(cref, reason)| {
                    format!("\u{201c}{}\u{201d} — {}", cref.item_title, reason)
                })
                .collect::<Vec<_>>()
                .join("; ")
        ));
        match needs_you_item {
            Some(id) => lines.push(format!(
                "Full list on agenda task {} (\u{201c}{NEEDS_YOU_TITLE}\u{201d}).",
                short_id(id)
            )),
            None => lines.push(
                "The list could not be parked on the agenda — see the daemon log.".to_string(),
            ),
        }
    }
    Some(AppEvent::UserNotification {
        session_id: None,
        id: format!("commission-sweep-{boot_id}"),
        title: Some(format!("Commission sweep: {}", title_parts.join(", "))),
        text: lines.join(" "),
        urgency: crate::types::NotificationUrgency::Attention,
        ts: now_ms(),
    })
}

/// Park the owner lane and emit the boot summary — the sweep's entire
/// visible surface. A missing agenda handle degrades to the
/// notification alone (the log names the loss); parking failures never
/// swallow the notification.
pub(crate) fn report_sweep(
    bus: &EventBus,
    handle: Option<&AgendaHandle>,
    boot_id: &str,
    woken: &[(CommissionRef, String)],
    listed: &[(CommissionRef, String)],
) {
    if woken.is_empty() && listed.is_empty() {
        return;
    }
    let mut needs_you_item = None;
    if !listed.is_empty() {
        match handle {
            Some(handle) => match park_needs_you(handle, listed) {
                Ok(id) => needs_you_item = Some(id),
                Err(err) => {
                    eprintln!("[commission-sweep] {err} — the notification carries the list");
                }
            },
            None => {
                eprintln!("[commission-sweep] agenda handle unavailable — stranded list not parked")
            }
        }
    }
    if let Some(notification) =
        sweep_notification(boot_id, woken, listed, needs_you_item.as_deref())
    {
        bus.send(notification);
    }
}

/// Whether the session's own durable status says it ended interrupted —
/// the arc evidence a "completed" transport terminal cannot see. Read
/// through the shared meta reader; an unreadable meta claims nothing.
fn session_ended_interrupted(home: &Path, session_id: &str) -> bool {
    crate::boot_readopt::session_meta_for(home, session_id)
        .and_then(|meta| meta.status)
        .is_some_and(|status| status == "interrupted")
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}
