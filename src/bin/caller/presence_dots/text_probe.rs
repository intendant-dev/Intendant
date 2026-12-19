//! Explicit owner-elected existing-dot text acceptance. One fixed message,
//! no resume/stop/desktop/call/tool/activation lane, and never an automatic retry.

use super::{
    http::{HttpReport, ProbeOutcome, ProfileClient},
    probe_store::{Journal, Store},
    profile,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{future::Future, path::Path, time::Duration};

const USAGE: &str = "Usage: intendant presence-dots existing-dot <status|observe-probe|send-probe --allow-existing-dot> [--json]";

#[derive(Debug, Serialize)]
struct Report {
    state: &'static str,
    attempt_recorded: bool,
    post_attempted_now: bool,
    delivery_unconfirmed: bool,
    receipt_recorded: bool,
    probe_message_observed: bool,
    probe_reply_observed: bool,
    identity_live_validated: bool,
    primary_unchanged: Option<bool>,
    provider_status: Option<u16>,
    read_window_may_be_incomplete: bool,
    presence_backend_enabled: bool,
    message_send_validated: bool,
    dots_voice_validated: bool,
    cloud_desktop_validated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_failure: Option<HttpReport>,
}

impl Report {
    fn new(state: &'static str) -> Self {
        Self {
            state,
            attempt_recorded: false,
            post_attempted_now: false,
            delivery_unconfirmed: false,
            receipt_recorded: false,
            probe_message_observed: false,
            probe_reply_observed: false,
            identity_live_validated: false,
            primary_unchanged: None,
            provider_status: None,
            read_window_may_be_incomplete: false,
            presence_backend_enabled: false,
            message_send_validated: false,
            dots_voice_validated: false,
            cloud_desktop_validated: false,
            http_failure: None,
        }
    }

    fn recorded(state: &'static str, journal: &Journal) -> Self {
        Self {
            attempt_recorded: true,
            delivery_unconfirmed: !journal.message_observed,
            receipt_recorded: journal.receipt.is_some(),
            probe_message_observed: journal.message_observed,
            probe_reply_observed: journal.reply_observed,
            provider_status: journal.provider_status,
            ..Self::new(state)
        }
    }

    fn failure(state: &'static str, failure: HttpReport, journal: Option<&Journal>) -> Self {
        let mut report = journal.map_or_else(|| Self::new(state), |j| Self::recorded(state, j));
        report.http_failure = Some(failure);
        report
    }
}

pub(super) fn probe_text(attempt: &str) -> String {
    format!("[Intendant Presence connection test {attempt}] Please reply with exactly 'INTENDANT_PRESENCE_OK {attempt}'. This is only a connectivity test: do not stop, reprioritize, or modify your existing work. Do not use any tools or access any files, apps, or computers for this reply.")
}

pub(super) fn request_body(attempt: &str) -> Value {
    json!({
        "content": {"text": probe_text(attempt)},
        "request_id": attempt,
        "idempotency_token": attempt
    })
}

fn command(args: &[String]) -> Result<&str, &'static str> {
    let op = args.first().map(String::as_str).ok_or(USAGE)?;
    if !matches!(op, "status" | "observe-probe" | "send-probe")
        || args[1..]
            .iter()
            .any(|s| s != "--json" && s != "--allow-existing-dot")
        || (op == "send-probe" && !args.iter().any(|s| s == "--allow-existing-dot"))
        || (op != "send-probe" && args.iter().any(|s| s == "--allow-existing-dot"))
    {
        return Err(USAGE);
    }
    Ok(op)
}

pub(super) async fn run(args: &[String]) -> Result<(), String> {
    let op = command(args)?;
    let root = intendant_core::state_paths::intendant_home().join("presence-dots");
    let report = if op == "status" {
        status(&root)?
    } else {
        tokio::time::timeout(Duration::from_secs(180), operation(&root, op)).await
            .map_err(|_| "existing-dot probe timed out; preserve intent and observe, never automatically resend")??
    };
    if args.iter().any(|s| s == "--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|_| "probe_report_failed")?
        );
    } else {
        println!("Dots existing-dot probe: {}", report.state);
        println!(
            "  message observed: {}; exact reply observed: {}",
            report.probe_message_observed, report.probe_reply_observed
        );
        println!("  Presence, voice and desktop: NOT enabled or validated");
        if report.delivery_unconfirmed {
            println!("  preserve the journal; observe-probe reads only and never resends");
        }
    }
    Ok(())
}

fn status(root: &Path) -> Result<Report, String> {
    Ok(match Store::read(root)? {
        None => Report::new("existing_probe_not_prepared"),
        Some(journal) => Report::recorded("existing_probe_recorded_not_live_verified", &journal),
    })
}

fn still_current(fingerprint: &str) -> bool {
    crate::codex_cloud::subscription_cloud_auth()
        .ok()
        .and_then(|auth| auth.dots_binding_fingerprint().ok())
        .is_some_and(|current| current == fingerprint)
}

async fn operation(root: &Path, op: &str) -> Result<Report, String> {
    let store = Store::acquire(root)?;
    let journal = store.load()?;
    if op == "send-probe" {
        if let Some(journal) = &journal {
            return Ok(Report::recorded(
                "existing_probe_attempt_already_recorded",
                journal,
            ));
        }
    } else if journal.is_none() {
        return Ok(Report::new("existing_probe_not_prepared"));
    }
    let auth = crate::codex_cloud::subscription_cloud_auth()
        .map_err(|_| "subscription_login_unavailable")?;
    let fingerprint = auth
        .dots_binding_fingerprint()
        .map_err(|_| "subscription_continuity_identity_unavailable")?;
    if journal
        .as_ref()
        .is_some_and(|j| j.fingerprint != fingerprint)
    {
        return Ok(Report::new("existing_probe_subscription_changed"));
    }
    let client = match ProfileClient::account_bound(&auth).await {
        Ok(client) => client,
        Err(failure) => {
            return Ok(Report::failure(
                "existing_probe_account_discovery_refused",
                failure,
                journal.as_ref(),
            ))
        }
    };
    let verify = |id: String| {
        let auth = &auth;
        async move { super::verify_current_root(auth, &id).await }
    };
    let current = || still_current(&fingerprint);
    if let Some(journal) = journal {
        observe(&store, &client, journal, &current, &verify).await
    } else {
        send(&store, &client, &fingerprint, &current, &verify).await
    }
}

async fn send<C, V, Fut>(
    store: &Store,
    client: &ProfileClient,
    fingerprint: &str,
    current: &C,
    verify: &V,
) -> Result<Report, String>
where
    C: Fn() -> bool,
    V: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if let Some(journal) = store.load()? {
        return Ok(Report::recorded(
            "existing_probe_attempt_already_recorded",
            &journal,
        ));
    }
    let primary = match profile::inspect_primary(client, verify).await {
        Ok(primary) => primary,
        Err(failure) => {
            return Ok(Report::failure(
                "existing_probe_primary_refused",
                failure,
                None,
            ))
        }
    };
    if !current() {
        return Ok(Report::new("existing_probe_subscription_changed"));
    }
    let mut journal = Journal::new(fingerprint.into(), &primary)?;
    // Intent is synced before any POST; a crash or lost response cannot turn
    // into another send. This separate journal never touches test-dot.json.
    store.save(&journal)?;
    if !current() {
        return Ok(Report::recorded(
            "existing_probe_subscription_changed_before_post",
            &journal,
        ));
    }
    let mut report = match client
        .send_existing_probe(&journal.room, &journal.attempt)
        .await
    {
        ProbeOutcome::Unknown { state, status } => {
            journal.provider_status = status;
            Report::recorded(state, &journal)
        }
        ProbeOutcome::Received(value, status) => {
            journal.provider_status = Some(status);
            match receipt(&value, &journal) {
                Ok(id) => {
                    journal.receipt = Some(id);
                    Report::recorded(
                        "existing_probe_receipt_recorded_readback_required",
                        &journal,
                    )
                }
                Err(_) => Report::recorded("existing_probe_receipt_schema_unconfirmed", &journal),
            }
        }
    };
    store.save(&journal)?;
    report.post_attempted_now = true;
    report.identity_live_validated = true;
    report.primary_unchanged = selection_and_root_unchanged(client, &journal).await;
    if !current() {
        report.state = "existing_probe_subscription_changed_requires_review";
        report.identity_live_validated = false;
    } else if report.primary_unchanged != Some(true) {
        report.state = "existing_probe_primary_recheck_requires_review";
        report.identity_live_validated = false;
    }
    Ok(report)
}

async fn selection_and_root_unchanged(client: &ProfileClient, journal: &Journal) -> Option<bool> {
    let selection = profile::read_selection_guard(client).await.ok()?;
    let root = profile::read_current_root(client, &journal.dot)
        .await
        .ok()?;
    Some(selection == journal.selection_guard && root == journal.root)
}

fn matches_binding(primary: &profile::PrimarySnapshot, journal: &Journal) -> bool {
    primary.selection_guard == journal.selection_guard
        && primary.identity.dot == journal.dot
        && primary.identity.root == journal.root
        && primary.identity.room.as_deref() == Some(&journal.room)
        && primary.room_linked()
}

async fn observe<C, V, Fut>(
    store: &Store,
    client: &ProfileClient,
    mut journal: Journal,
    current: &C,
    verify: &V,
) -> Result<Report, String>
where
    C: Fn() -> bool,
    V: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if !current() {
        return Ok(Report::recorded(
            "existing_probe_subscription_changed",
            &journal,
        ));
    }
    let primary = match profile::inspect_primary(client, verify).await {
        Ok(primary) => primary,
        Err(failure) => {
            return Ok(Report::failure(
                "existing_probe_identity_recheck_refused",
                failure,
                Some(&journal),
            ))
        }
    };
    if !matches_binding(&primary, &journal) {
        return Ok(Report::recorded(
            "existing_probe_binding_changed_requires_review",
            &journal,
        ));
    }
    if !current() {
        return Ok(Report::recorded(
            "existing_probe_subscription_changed",
            &journal,
        ));
    }
    let page = match client
        .read_probe_messages(&journal.room, journal.receipt.as_deref())
        .await
    {
        Ok(page) => page,
        Err(failure) => {
            return Ok(Report::failure(
                "existing_probe_readback_refused",
                failure,
                Some(&journal),
            ))
        }
    };
    let evidence = match readback(&page, &journal) {
        Ok(evidence) => evidence,
        Err(_) => {
            return Ok(Report::recorded(
                "existing_probe_readback_schema_unconfirmed",
                &journal,
            ))
        }
    };
    let unchanged = selection_and_root_unchanged(client, &journal).await;
    if !current() || unchanged != Some(true) {
        let mut report = Report::recorded(
            "existing_probe_readback_identity_changed_requires_review",
            &journal,
        );
        report.primary_unchanged = unchanged;
        return Ok(report);
    }
    if let Some(id) = evidence.message {
        journal.receipt = Some(id);
        journal.message_observed = true;
    }
    // An exact assistant nonce without its independently matched user probe
    // is not a validated round trip. Ignore unrelated room contents.
    if journal.message_observed && evidence.reply {
        journal.reply_observed = true;
    }
    store.save(&journal)?;
    let mut report = Report::recorded(
        if journal.reply_observed {
            "existing_probe_round_trip_observed"
        } else if journal.message_observed {
            "existing_probe_message_observed_reply_pending"
        } else {
            "existing_probe_not_observed_outcome_still_unknown"
        },
        &journal,
    );
    report.identity_live_validated = true;
    report.primary_unchanged = Some(true);
    report.message_send_validated = journal.message_observed;
    report.read_window_may_be_incomplete = evidence.incomplete;
    Ok(report)
}

fn receipt(value: &Value, journal: &Journal) -> Result<String, ()> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| profile::valid_resource_id(id))
        .ok_or(())?;
    if value
        .get("account_user_id")
        .and_then(Value::as_str)
        .is_none_or(|id| !profile::valid_resource_id(id))
        || value.pointer("/content/text").and_then(Value::as_str)
            != Some(probe_text(&journal.attempt).as_str())
        || value
            .get("room_id")
            .is_some_and(|id| id.as_str() != Some(&journal.room))
        || value
            .get("request_id")
            .is_some_and(|id| !id.is_null() && id.as_str() != Some(&journal.attempt))
        || value.get("raw_messages").is_some()
        || value.get("deleted_at").is_some_and(|v| !v.is_null())
    {
        return Err(());
    }
    Ok(id.into())
}

struct Evidence {
    message: Option<String>,
    reply: bool,
    incomplete: bool,
}

fn readback(page: &Value, journal: &Journal) -> Result<Evidence, ()> {
    let items = page
        .get("items")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= 20)
        .ok_or(())?;
    let mut message = None;
    let mut reply = false;
    let expected = format!("INTENDANT_PRESENCE_OK {}", journal.attempt);
    for item in items {
        if let Ok(id) = receipt(item, journal) {
            if message.is_some() || journal.receipt.as_ref().is_some_and(|known| known != &id) {
                return Err(());
            }
            message = Some(id);
        }
        if item.get("account_user_id").is_some()
            || item.get("deleted_at").is_some_and(|v| !v.is_null())
            || item
                .get("room_id")
                .is_some_and(|id| id.as_str() != Some(&journal.room))
        {
            continue;
        }
        if let Some(raw) = item
            .get("raw_messages")
            .and_then(Value::as_array)
            .filter(|a| a.len() <= 64)
        {
            for raw in raw {
                if raw.pointer("/author/role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                if let Some(parts) = raw
                    .pointer("/content/parts")
                    .and_then(Value::as_array)
                    .filter(|p| p.len() <= 64)
                {
                    if parts.iter().all(Value::is_string)
                        && parts
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<String>()
                            .trim()
                            == expected
                    {
                        reply = true;
                    }
                }
            }
        }
    }
    Ok(Evidence {
        message,
        reply,
        // A bounded window is not a complete conversation scan. Missing
        // evidence never authorizes another POST, even without a cursor.
        incomplete: items.len() == 20
            || page.get("next_cursor").is_some_and(|v| !v.is_null())
            || page.get("prev_cursor").is_some_and(|v| !v.is_null()),
    })
}
