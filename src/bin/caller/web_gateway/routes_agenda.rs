//! The agenda's HTTP surface: `GET /api/agenda` (ledger snapshot),
//! `GET /api/agenda/ops` (raw op-log page), `GET /api/agenda/occurrences`
//! (raw occurrence-journal page), and `POST /api/agenda/op`
//! (apply one command), plus the transport-neutral cores their
//! dashboard-control tunnel twins reuse. The IAM gate (`agenda.read` /
//! `agenda.write`) runs pre-dispatch off the route rows; mutations
//! funnel through the daemon's single-writer
//! [`crate::agenda::AgendaHandle`], which broadcasts `agenda_changed`.

use super::*;

/// Transport-neutral core of `GET /api/agenda` (tunnel twin
/// `api_agenda_list`): every item oldest-first plus status counts, the
/// count of preserved-but-unfolded log lines, the fold's `seq` cursor
/// (Track AS — the op-log line count, `read_ops`' space), and the
/// reminder policy (read-only here — mutations ride the Settings-gated
/// policy route).
///
/// `since_seq` (additive, Track AS S2) turns the same shape into a
/// delta: only items whose last folding op seq is `>= since_seq` ride
/// `items` — the healing lane for event gaps, reconnects, and foreign
/// (other-daemon) appends. `shape=summary` and `q=` (additive, Track AS
/// S4) serve the summary projection — cross-item flags computed against
/// the FULL fold — and server-side search (title/body/tags/id + ≥8-hex
/// digest prefixes). The BARE call keeps the full-ledger shape forever
/// (ruling R-AS1); the sibling joins always cover exactly the served
/// set (Q10), so they shrink with delta, search, and window alike.
pub(crate) async fn agenda_list_api_response(
    since_seq: Option<u64>,
    shape: AgendaListShape,
    q: Option<&str>,
    window: crate::agenda::AgendaWindow,
    page: Option<crate::agenda::AgendaArchivePage>,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let read = agenda.serving_read(since_seq);
    let mut served = read.served;
    if let Some(q) = q {
        served.retain(|item| crate::agenda::matches_query(item, q));
    }
    // The serving window (Track AS S6): live = every open item + closed
    // items within the fixed 14-day recency; archive = the paged
    // complement at FULL grain (R-AS2). Applied to the SERVED set only —
    // the fold, the cross-item summary context (`read.all`), and every
    // in-process consumer stay whole (ruling R-AS5).
    let next_page = crate::agenda::apply_window(&mut served, window, page, crate::agenda::now_ms())
        .map(|(before, before_id)| serde_json::json!({ "before": before, "before_id": before_id }));
    let sessions = agenda_sessions_join_blocking(
        crate::platform::home_dir(),
        agenda_referenced_session_ids(&served),
    )
    .await;
    // Tier-1 PR state for the anchors this snapshot serves — the same
    // sibling discipline as `sessions`: keyed by the anchors' url-ref
    // locators, memory-only (the scanner's poll fetched it, not this
    // render), a locator with no entry claims nothing. Omitted entirely
    // when nothing joins.
    let pull_requests = crate::github_pr::join::tier1().for_locators(
        served
            .iter()
            .flat_map(|item| item.refs.iter())
            .map(|r| r.locator.as_str()),
    );
    let items_value = match shape {
        AgendaListShape::Full => serde_json::to_value(&served),
        AgendaListShape::Summary => {
            serde_json::to_value(crate::agenda::summarize(&read.all, &served))
        }
    };
    let items_value = match items_value {
        Ok(value) => value,
        Err(err) => {
            return ApiResponse::json_error(500, format!("encoding agenda items: {err}"));
        }
    };
    let mut body = serde_json::json!({
        "items": items_value,
        "counts": read.counts,
        "skipped_lines": read.skipped_lines,
        "seq": read.seq,
        "reminder_policy": agenda.reminder_policy(),
        "sessions": sessions,
    });
    if let Some(next) = next_page {
        body.as_object_mut()
            .expect("object body")
            .insert("next_page".to_string(), next);
    }
    if !pull_requests.is_empty() {
        body.as_object_mut()
            .expect("object body")
            .insert("pull_requests".to_string(), pull_requests.into());
    }
    ApiResponse::json(200, JsonBody::Value(body))
}

/// The list response's item grain (Track AS S4). `Full` is the frozen
/// bare default; `Summary` is the projection lenses group over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgendaListShape {
    Full,
    Summary,
}

impl AgendaListShape {
    /// Parse the additive `shape` parameter: absent/empty/`full` =
    /// `Full`; `summary` = `Summary`; anything else is a named refusal
    /// (never a silent default — a typo must not quietly serve 700 KB).
    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Full),
            Some("full") => Ok(Self::Full),
            Some("summary") => Ok(Self::Summary),
            Some(other) => Err(format!("unknown shape '{other}' (full or summary)")),
        }
    }
}

/// Transport-neutral core of `GET /api/agenda/items/{item_id}` (tunnel
/// twin `api_agenda_item`, Track AS S4): ONE item at full decorated
/// grain, resolved by exact id or unique prefix (exact always wins —
/// ruling Q5), plus its own sessions join and tier-1 PR sibling. An
/// ambiguous prefix refuses by name with a bounded candidate list
/// (ids + titles) so callers disambiguate without refetching the world.
pub(crate) async fn agenda_item_api_response(
    item_id: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    match agenda.resolve_prefix(item_id) {
        crate::agenda::AgendaPrefixResolution::One(item) => {
            let sessions = agenda_sessions_join_blocking(
                crate::platform::home_dir(),
                agenda_referenced_session_ids(std::slice::from_ref(item.as_ref())),
            )
            .await;
            let pull_requests = crate::github_pr::join::tier1()
                .for_locators(item.refs.iter().map(|r| r.locator.as_str()));
            let mut body = serde_json::json!({
                "item": *item,
                "sessions": sessions,
            });
            if !pull_requests.is_empty() {
                body.as_object_mut()
                    .expect("object body")
                    .insert("pull_requests".to_string(), pull_requests.into());
            }
            // Derived territory sibling (working set): served like the
            // other joins — on the detail lane only, never stored.
            if let Some(working_set) = agenda.working_set(&item.id) {
                if working_set.total > 0 {
                    body.as_object_mut().expect("object body").insert(
                        "working_set".to_string(),
                        serde_json::to_value(&working_set).expect("working set serializes"),
                    );
                }
            }
            ApiResponse::json(200, JsonBody::Value(body))
        }
        crate::agenda::AgendaPrefixResolution::Ambiguous(candidates) => ApiResponse::json(
            400,
            JsonBody::Value(serde_json::json!({
                "error": format!("ambiguous agenda id prefix '{item_id}'"),
                "candidates": candidates
                    .into_iter()
                    .map(|(id, title)| serde_json::json!({ "id": id, "title": title }))
                    .collect::<Vec<_>>(),
            })),
        ),
        crate::agenda::AgendaPrefixResolution::None => {
            ApiResponse::json_error(404, "agenda item not found")
        }
    }
}

pub(crate) async fn handle_agenda_item(
    stream: DemuxStream,
    item_id: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_item_api_response(&item_id, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `GET /api/agenda/items/{item_id}/pr-state`
/// (tunnel twin `api_agenda_pr_state`): the tier-2 render join — checks,
/// review, mergeability — fetched through the daemon cache on card
/// expand, never on list render, never stored, never an op. Absent data
/// claims nothing: no client (integration unconfigured/paused), no PR
/// ref, or any GitHub failure all serve `status: "unavailable"` — the
/// card degrades to the anchor, it never errors.
pub(crate) async fn agenda_pr_state_api_response(
    item_id: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let Some(item) = agenda.item_by_id(item_id) else {
        return ApiResponse::json_error(404, "agenda item not found");
    };
    let Some((locator, repo, number)) = item.refs.iter().find_map(|r| {
        crate::github_pr::scanner::parse_pr_locator(&r.locator)
            .map(|(repo, number)| (r.locator.clone(), repo, number))
    }) else {
        return ApiResponse::json_error(404, "item has no pull-request reference");
    };
    let client = crate::github_pr::join::published_client()
        .read()
        .expect("client slot poisoned")
        .clone();
    let unavailable = |detail: &str| {
        ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({
                "item_id": item_id,
                "status": "unavailable",
                "detail": detail,
            })),
        )
    };
    let Some(client) = client else {
        return unavailable("integration not running");
    };
    match crate::github_pr::join::tier2()
        .fetch_through(&client, &repo, number, &locator)
        .await
    {
        Some(state) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({
                "item_id": item_id,
                "status": "live",
                "state": state,
            })),
        ),
        None => unavailable("GitHub unreachable or the PR is gone"),
    }
}

pub(crate) async fn handle_agenda_pr_state(
    stream: DemuxStream,
    item_id: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_pr_state_api_response(&item_id, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Display-resolution join for the sessions the served items reference:
/// recorded session id → conversation row identity (`source`,
/// `conversation_id`, the Sessions-tab row `key`) + human name where one
/// exists. A **sibling** of `items`, never fields on them — the item DTO
/// stays the pure fold product. A recorded wrapper id resolves through the
/// wrapper index to its backend conversation even when superseded; a
/// dangling id (log dir gone, index pruned) simply has no entry, and every
/// surface degrades to the raw id.
/// The item-walk + resolve composition. Production lanes call the two
/// halves separately (ids collected on the async path, resolution on a
/// blocking thread via [`agenda_sessions_join_blocking`]); tests join
/// in one hop.
#[cfg(test)]
fn agenda_sessions_join(
    home: &std::path::Path,
    items: &[crate::agenda::AgendaItem],
) -> serde_json::Map<String, serde_json::Value> {
    agenda_sessions_join_ids(home, &agenda_referenced_session_ids(items))
}

/// The join's input grain: every distinct non-empty session id the
/// items reference, in first-mention order — cheap to collect on the
/// async path, so the file-IO half below can move to a blocking thread
/// without borrowing the served set.
fn agenda_referenced_session_ids(items: &[crate::agenda::AgendaItem]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in items {
        for recorded_id in item.referenced_session_ids() {
            if recorded_id.is_empty() || !seen.insert(recorded_id.to_string()) {
                continue;
            }
            out.push(recorded_id.to_string());
        }
    }
    out
}

fn agenda_sessions_join_ids(
    home: &std::path::Path,
    ids: &[String],
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for recorded_id in ids {
        if out.contains_key(recorded_id) {
            continue;
        }
        if let Some(entry) = agenda_session_join_entry(home, recorded_id) {
            out.insert(recorded_id.to_string(), entry);
        }
    }
    out
}

/// The sessions join on a blocking thread: per-id resolution pays real
/// file IO (`session_meta.json` reads, wrapper-index lookups, logs-root
/// scans on misses — 13s measured cold on a 350-open-item box), and the
/// list/detail handlers run on tokio reactor threads. A failed join
/// task degrades to "nothing resolved" — the join is a render
/// convenience, never worth failing the request over.
async fn agenda_sessions_join_blocking(
    home: std::path::PathBuf,
    ids: Vec<String>,
) -> serde_json::Map<String, serde_json::Value> {
    if ids.is_empty() {
        return serde_json::Map::new();
    }
    match tokio::task::spawn_blocking(move || agenda_sessions_join_ids(&home, &ids)).await {
        Ok(map) => map,
        Err(e) => {
            eprintln!("[agenda] sessions join task failed: {e}");
            serde_json::Map::new()
        }
    }
}

/// The session-join resolution cache (Track AS S8, ruling Q10): the
/// per-id resolution pays file I/O — `session_meta.json` reads,
/// wrapper-index lookups, and on a miss a full `read_dir` scan of the
/// logs root (~18 ms warm on a 3,600-entry box, once per id per
/// request before this). Entries are keyed by `(home, id)` (hermetic
/// tests inject tempdir homes) and validated by FILE IDENTITY — the
/// session dir's mtime, or the logs root's mtime for unresolved ids
/// (a new session dir bumps it, re-admitting the lookup). A cache
/// entry is never authoritative: any identity change recomputes.
type SessionJoinKey = (std::path::PathBuf, String);
type SessionJoinEntry = (Option<std::time::SystemTime>, Option<serde_json::Value>);
static SESSION_JOIN_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<SessionJoinKey, SessionJoinEntry>>,
> = std::sync::OnceLock::new();

fn session_join_identity(
    home: &std::path::Path,
    recorded_id: &str,
) -> Option<std::time::SystemTime> {
    let session_dir = home.join("logs").join(recorded_id);
    std::fs::metadata(&session_dir)
        .or_else(|_| std::fs::metadata(home.join("logs")))
        .and_then(|meta| meta.modified())
        .ok()
}

/// One recorded session id → its display identity, or `None` when nothing
/// on this daemon resolves it anymore. `project_root` (additive) is the
/// session's recorded project root — the Start-now sheet's provenance
/// prefill and the follow-up resume's launch root derive from it.
/// Cached by file identity (see [`SESSION_JOIN_CACHE`]).
fn agenda_session_join_entry(
    home: &std::path::Path,
    recorded_id: &str,
) -> Option<serde_json::Value> {
    let identity = session_join_identity(home, recorded_id);
    let key = (home.to_path_buf(), recorded_id.to_string());
    let cache = SESSION_JOIN_CACHE.get_or_init(Default::default);
    if let Ok(cache) = cache.lock() {
        if let Some((cached_identity, value)) = cache.get(&key) {
            if *cached_identity == identity {
                return value.clone();
            }
        }
    }
    let value = agenda_session_join_entry_uncached(home, recorded_id);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, (identity, value.clone()));
    }
    value
}

fn agenda_session_join_entry_uncached(
    home: &std::path::Path,
    recorded_id: &str,
) -> Option<serde_json::Value> {
    let project_root = crate::agenda::recorded_session_project_root(home, recorded_id)
        .map(|root| root.to_string_lossy().into_owned());
    // External wrapper (any incarnation) → its backend conversation, which
    // is what the Sessions tab keys rows by.
    if let Some((source, conversation_id)) =
        crate::external_wrapper_index::conversation_for_wrapper(home, recorded_id)
    {
        let name = crate::session_names::external_session_name(home, &source, &conversation_id);
        return Some(serde_json::json!({
            "source": source,
            "conversation_id": conversation_id,
            "key": format!("{source}\u{1f}{conversation_id}"),
            "name": name,
            "project_root": project_root,
        }));
    }
    // Native session: the id itself is the conversation.
    let name = crate::session_names::intendant_session_name(home, recorded_id)?;
    Some(serde_json::json!({
        "source": "intendant",
        "conversation_id": recorded_id,
        "key": format!("intendant\u{1f}{recorded_id}"),
        "name": name,
        "project_root": project_root,
    }))
}

/// Transport-neutral core of `POST /api/agenda/reminders/policy` (tunnel
/// twin `api_agenda_reminder_policy`): body is a merge-patch
/// ([`crate::agenda::ReminderPolicyPatch`] — absent keeps, `null` clears);
/// returns the effective policy. Owner policy, Settings-gated.
pub(crate) async fn agenda_reminder_policy_api_response(
    body_text: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let patch: crate::agenda::ReminderPolicyPatch = match serde_json::from_str(body_text) {
        Ok(patch) => patch,
        Err(err) => {
            return ApiResponse::json_error(400, format!("invalid reminder policy patch: {err}"));
        }
    };
    if patch.is_empty() {
        return ApiResponse::json_error(400, "policy patch changes nothing");
    }
    match agenda.update_reminder_policy(patch) {
        Ok(policy) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({ "reminder_policy": policy })),
        ),
        Err(err) => ApiResponse::json_error(500, format!("saving reminder policy: {err}")),
    }
}

pub(crate) async fn handle_agenda_reminder_policy(
    stream: DemuxStream,
    body_text: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_reminder_policy_api_response(&body_text, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `POST /api/agenda/op` (tunnel twin
/// `api_agenda_op`): the body is one [`crate::agenda::AgendaCommand`];
/// success returns the item as it now stands (with its minted id for
/// `add`). `actor` is the caller's gate-resolved attribution, mapped at
/// the authenticated edge (HTTP dispatch / tunnel grant) — never parsed
/// from the request body.
pub(crate) async fn agenda_op_api_response(
    body_text: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
    actor: Option<crate::agenda::AgendaActor>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let cmd: crate::agenda::AgendaCommand = match serde_json::from_str(body_text) {
        Ok(cmd) => cmd,
        Err(err) => {
            return ApiResponse::json_error(400, format!("invalid agenda command: {err}"));
        }
    };
    match agenda.apply(cmd, actor) {
        Ok(item) => ApiResponse::json(200, JsonBody::Value(serde_json::json!({ "item": item }))),
        Err(err) => ApiResponse::json_error(agenda_error_status(&err), err.to_string()),
    }
}

async fn agenda_handle(
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> Option<Arc<crate::agenda::AgendaHandle>> {
    match mcp_server {
        Some(server) => server.agenda_handle().await,
        None => None,
    }
}

/// Transport-neutral core of `GET /api/agenda/definitions` (tunnel twin
/// `api_agenda_definitions`): the automation-definition catalog — house
/// and personal libraries, each validated, with provenance/shadowing
/// visible and invalid entries listed with their refusal reason.
/// Read-only; listing grants nothing (bindingness requires the stamp
/// seal under an approval digest).
pub(crate) async fn agenda_definitions_api_response(
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let catalog = agenda.definition_catalog();
    match serde_json::to_value(&catalog) {
        Ok(value) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({ "definitions": value })),
        ),
        Err(err) => ApiResponse::json_error(500, format!("encoding definition catalog: {err}")),
    }
}

pub(crate) async fn handle_agenda_definitions(
    stream: DemuxStream,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_definitions_api_response(mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Body of `POST /api/agenda/definitions` (the S5 template add).
/// `skill_md` is the ONLY content lane — pasted and uploaded definition
/// bytes both land here; there is no URL and no path field (the S4 add
/// law transplanted), and unknown keys are ignored so the tunnel twin
/// can pass its whole `params` object through.
#[derive(serde::Deserialize)]
struct AddTemplateBody {
    name: String,
    skill_md: String,
}

/// Transport-neutral core of `POST /api/agenda/definitions` (tunnel twin
/// `api_agenda_definition_add`): validate the submitted definition
/// through the REAL intake parser (a definition that would refuse at
/// stamp time refuses here with the parser's own error), seal it into
/// the personal automations library with the caller's gate-resolved
/// attribution + sha256 recorded in the `templates` registry, then serve
/// the added entry, its recorded sha, and the FULL refreshed catalog —
/// an add can flip a house twin to `shadowed`, so the whole catalog is
/// the honest no-second-fetch response. The body cap is re-checked here
/// so the tunnel lane (params-as-body, no HTTP BodyPolicy) is equally
/// bounded.
pub(crate) async fn agenda_definition_add_api_response(
    body_text: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
    actor: &crate::access::actor::ActorBinding,
) -> ApiResponse {
    if body_text.len() > crate::user_templates::ADD_BODY_CAP_BYTES {
        return ApiResponse::json_error(
            413,
            format!(
                "request body exceeds the {} KiB definition cap",
                crate::user_templates::ADD_BODY_CAP_BYTES / 1024
            ),
        );
    }
    let request: AddTemplateBody = match serde_json::from_str(body_text) {
        Ok(request) => request,
        Err(error) => {
            return ApiResponse::json_error(400, format!("invalid definition request: {error}"))
        }
    };
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default();
    let added_by = crate::skill_state::DisabledRecord::from_actor(actor, at_ms);
    let record = match agenda.add_personal_definition(&request.name, &request.skill_md, added_by) {
        Ok(record) => record,
        Err(refusal) => return ApiResponse::json_error(refusal.http_status(), refusal.message()),
    };
    let catalog = agenda.definition_catalog();
    let template = catalog
        .iter()
        .find(|entry| entry.name == record.name && entry.provenance == "personal")
        .cloned();
    match serde_json::to_value(&catalog) {
        Ok(definitions) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({
                "template": template,
                "sha256": record.sha256,
                "definitions": definitions,
            })),
        ),
        Err(err) => ApiResponse::json_error(500, format!("encoding definition catalog: {err}")),
    }
}

/// Transport-neutral core of `DELETE /api/agenda/definitions/{name}`
/// (tunnel twin `api_agenda_definition_remove`): delete the
/// dashboard-added library entry + registry record — never house bytes,
/// never a hand-placed directory (per-kind named refusals) — then serve
/// the FULL refreshed catalog (removal un-shadows a house twin, so
/// single-row responses would lie).
pub(crate) async fn agenda_definition_remove_api_response(
    name: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let record = match agenda.remove_personal_definition(name) {
        Ok(record) => record,
        Err(refusal) => return ApiResponse::json_error(refusal.http_status(), refusal.message()),
    };
    match serde_json::to_value(agenda.definition_catalog()) {
        Ok(definitions) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({
                "removed": record.name,
                "definitions": definitions,
            })),
        ),
        Err(err) => ApiResponse::json_error(500, format!("encoding definition catalog: {err}")),
    }
}

pub(crate) async fn handle_agenda_definition_add(
    stream: DemuxStream,
    body_text: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    actor: crate::access::actor::ActorBinding,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response =
        agenda_definition_add_api_response(&body_text, mcp_server.as_ref(), &actor).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_agenda_definition_remove(
    stream: DemuxStream,
    name: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_definition_remove_api_response(&name, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `GET /api/agenda/sealed/{sha256}` (tunnel
/// twin `api_agenda_sealed`): one sealed binding-ref snapshot's bytes by
/// pin — read-only and content-addressed (the served bytes re-hash to
/// the requested pin or the request errors; a card visited after
/// "Later" re-renders exactly what was sealed). Text serves as UTF-8;
/// anything else rides base64 so the tunnel twin stays JSON.
pub(crate) async fn agenda_sealed_api_response(
    sha256: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    match agenda.sealed_content(sha256) {
        Ok(Some(bytes)) => {
            let body = match String::from_utf8(bytes) {
                Ok(text) => serde_json::json!({
                    "sha256": sha256.trim().to_ascii_lowercase(),
                    "encoding": "utf8",
                    "content": text,
                }),
                Err(err) => {
                    use base64::Engine as _;
                    serde_json::json!({
                        "sha256": sha256.trim().to_ascii_lowercase(),
                        "encoding": "base64",
                        "content": base64::engine::general_purpose::STANDARD
                            .encode(err.into_bytes()),
                    })
                }
            };
            ApiResponse::json(200, JsonBody::Value(body))
        }
        Ok(None) => ApiResponse::json_error(404, "no sealed snapshot under that pin"),
        Err(err) => {
            let status = if err.contains("64 hex") { 400 } else { 500 };
            ApiResponse::json_error(status, err)
        }
    }
}

pub(crate) async fn handle_agenda_sealed(
    stream: DemuxStream,
    sha256: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_sealed_api_response(&sha256, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// The `POST /api/agenda/stamp` body (tunnel twin `api_agenda_stamp`):
/// the stamp command's fields without the op tag. Deny-unknown so a
/// misspelled override refuses instead of silently inheriting.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StampRequest {
    definition: String,
    #[serde(default)]
    project_root: Option<String>,
    #[serde(default)]
    fire_at_ms: Option<u64>,
    #[serde(default)]
    every_ms: Option<u64>,
    #[serde(default)]
    suspend_after: Option<u32>,
    #[serde(default)]
    agent_config: Option<Box<crate::event::AgentLaunchConfig>>,
    /// Stamp-time owner notes — recorded on the stamped instance's
    /// annotation surface with the caller's gate-resolved attribution
    /// (the sheet's note / spend-cap field rides this).
    #[serde(default)]
    annotations: Vec<String>,
    #[serde(default)]
    source: Option<String>,
}

/// Transport-neutral core of `POST /api/agenda/stamp`: stamp one
/// automation definition — the daemon reads/validates/seals the file,
/// parks the instance graph, and proposes per node; the response is the
/// whole stamped graph (hub, nodes, digests, the sealed pin) for the
/// approval sheet. Parks + proposes ONLY — approval stays the owner's
/// per-effect act. `actor` is gate-resolved at the authenticated edge,
/// never parsed from the body.
pub(crate) async fn agenda_stamp_api_response(
    body_text: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
    actor: Option<crate::agenda::AgendaActor>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let request: StampRequest = match serde_json::from_str(body_text) {
        Ok(request) => request,
        Err(err) => {
            return ApiResponse::json_error(400, format!("invalid stamp request: {err}"));
        }
    };
    let cmd = crate::agenda::AgendaCommand::Stamp {
        definition: request.definition,
        project_root: request.project_root,
        fire_at_ms: request.fire_at_ms,
        every_ms: request.every_ms,
        suspend_after: request.suspend_after,
        agent_config: request.agent_config,
        annotations: request.annotations,
        source: request.source,
    };
    match agenda.stamp(cmd, actor) {
        Ok(outcome) => match serde_json::to_value(&outcome) {
            Ok(value) => {
                ApiResponse::json(200, JsonBody::Value(serde_json::json!({ "stamp": value })))
            }
            Err(err) => ApiResponse::json_error(500, format!("encoding stamp outcome: {err}")),
        },
        Err(err) => ApiResponse::json_error(agenda_error_status(&err), err.to_string()),
    }
}

pub(crate) async fn handle_agenda_stamp(
    stream: DemuxStream,
    body_text: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    actor: Option<crate::agenda::AgendaActor>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_stamp_api_response(&body_text, mcp_server.as_ref(), actor).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

fn agenda_error_status(err: &crate::agenda::AgendaError) -> u16 {
    match err {
        crate::agenda::AgendaError::NotFound(_) => 404,
        crate::agenda::AgendaError::Invalid(_) | crate::agenda::AgendaError::Transition(_) => 400,
        crate::agenda::AgendaError::NotPermitted { .. }
        | crate::agenda::AgendaError::SessionRequired { .. } => 403,
        crate::agenda::AgendaError::Io(_) => 500,
    }
}

pub(crate) async fn handle_agenda_list(
    stream: DemuxStream,
    request_line: &str,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let since_seq = query_param(request_line, "since_seq").and_then(|v| v.parse().ok());
    let shape_raw = query_param(request_line, "shape");
    let shape = match AgendaListShape::parse(shape_raw.as_deref()) {
        Ok(shape) => shape,
        Err(err) => {
            let response = ApiResponse::json_error(400, err);
            return write_api_response(stream, response, cors, fleet_origin).await;
        }
    };
    let q = query_param(request_line, "q").filter(|v| !v.trim().is_empty());
    let window_raw = query_param(request_line, "window");
    let window = match crate::agenda::AgendaWindow::parse(window_raw.as_deref()) {
        Ok(window) => window,
        Err(err) => {
            let response = ApiResponse::json_error(400, err);
            return write_api_response(stream, response, cors, fleet_origin).await;
        }
    };
    let page = crate::agenda::AgendaArchivePage {
        before: query_param(request_line, "before").and_then(|v| v.parse().ok()),
        before_id: query_param(request_line, "before_id").filter(|v| !v.is_empty()),
        limit: query_param(request_line, "limit").and_then(|v| v.parse().ok()),
    };
    let response = agenda_list_api_response(
        since_seq,
        shape,
        q.as_deref(),
        window,
        Some(page),
        mcp_server.as_ref(),
    )
    .await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `GET /api/agenda/ops` (tunnel twin
/// `api_agenda_ops`): one page of the raw append-only op log, for honest
/// per-item history and manifest-revision diffs. `since` is a 0-based
/// line cursor, `item` filters to one item's ops, `limit` defaults to
/// [`crate::agenda::AGENDA_OPS_DEFAULT_LIMIT`] and is clamped by the
/// store. Lines this build cannot fold are served verbatim with
/// `known:false` — never hidden (see [`crate::agenda::AgendaStore::read_ops`]).
pub(crate) async fn agenda_ops_api_response(
    since: u64,
    item: Option<&str>,
    limit: Option<u64>,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let limit = limit
        .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
        .unwrap_or(crate::agenda::AGENDA_OPS_DEFAULT_LIMIT);
    let page: crate::agenda::AgendaOpsPage = match agenda.read_ops(since, item, limit) {
        Ok(page) => page,
        Err(err) => {
            return ApiResponse::json_error(500, format!("reading agenda op log: {err}"));
        }
    };
    match serde_json::to_value(&page) {
        Ok(value) => ApiResponse::json(200, JsonBody::Value(value)),
        Err(err) => ApiResponse::json_error(500, format!("encoding agenda op page: {err}")),
    }
}

pub(crate) async fn handle_agenda_ops(
    stream: DemuxStream,
    request_line: &str,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let since = query_param(request_line, "since")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let item = query_param(request_line, "item").filter(|v| !v.is_empty());
    let limit = query_param(request_line, "limit").and_then(|v| v.parse().ok());
    let response =
        agenda_ops_api_response(since, item.as_deref(), limit, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Transport-neutral core of `GET /api/agenda/occurrences` (tunnel twin
/// `api_agenda_occurrences`): one page of the raw occurrence journal —
/// the delivery/dispatch truth behind reminders and scheduled sessions.
/// Same cursor semantics as the op-log route; records this build cannot
/// fold are served verbatim with `known:false` — never hidden (see
/// [`crate::agenda::AgendaHandle::read_occurrences`]).
pub(crate) async fn agenda_occurrences_api_response(
    since: u64,
    item: Option<&str>,
    limit: Option<u64>,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let limit = limit
        .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
        .unwrap_or(crate::agenda::AGENDA_OCCURRENCES_DEFAULT_LIMIT);
    let page: crate::agenda::AgendaOccurrencesPage =
        match agenda.read_occurrences(since, item, limit) {
            Ok(page) => page,
            Err(err) => {
                return ApiResponse::json_error(500, format!("reading occurrence journal: {err}"));
            }
        };
    match serde_json::to_value(&page) {
        Ok(value) => ApiResponse::json(200, JsonBody::Value(value)),
        Err(err) => ApiResponse::json_error(500, format!("encoding occurrence page: {err}")),
    }
}

pub(crate) async fn handle_agenda_occurrences(
    stream: DemuxStream,
    request_line: &str,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let since = query_param(request_line, "since")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let item = query_param(request_line, "item").filter(|v| !v.is_empty());
    let limit = query_param(request_line, "limit").and_then(|v| v.parse().ok());
    let response =
        agenda_occurrences_api_response(since, item.as_deref(), limit, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_agenda_op(
    stream: DemuxStream,
    body_text: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    actor: Option<crate::agenda::AgendaActor>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_op_api_response(&body_text, mcp_server.as_ref(), actor).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// `GET /api/agenda/blobs/{item_id}/{blob_id}/raw` — raw bytes of one
/// parked-ask preview blob. Same serving posture as the session-upload
/// raw route: attachment `Content-Disposition` + `nosniff`, so blobs can
/// never render by direct navigation — the dashboard consumes via
/// authenticated fetch (html → sandboxed `srcdoc`, images → `<img>`).
pub(crate) async fn agenda_blob_raw_api_response(
    item_id: &str,
    blob_id: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let Some((descriptor, path)) = crate::agenda::find_blob(agenda.dir(), item_id, blob_id) else {
        // Malformed ids and retired items' deleted blobs both land here.
        return ApiResponse::json_error(404, "agenda blob not found");
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return ApiResponse::json_error(500, format!("read agenda blob: {err}"));
        }
    };
    let meta = serde_json::json!({
        "ok": true,
        "id": descriptor.id,
        "name": descriptor.name,
        "mime": descriptor.mime,
        "size": bytes.len() as u64,
    });
    ApiResponse::Bytes {
        status: 200,
        content_type: descriptor.mime.clone(),
        headers: vec![
            (
                "Content-Disposition",
                format!(
                    "attachment; filename=\"{}\"",
                    descriptor.name.replace('"', "")
                ),
            ),
            ("X-Content-Type-Options", "nosniff".to_string()),
            ("Cache-Control", "no-cache".to_string()),
            ("Connection", "close".to_string()),
        ],
        bytes: BytesPayload::InMemory(bytes),
        meta,
    }
}

/// Transport-neutral core of `GET /api/agenda/items/{item_id}/refs/drift`
/// (tunnel twin `api_agenda_ref_drift`): re-hash the item's file refs
/// against their recorded attach digests, on demand. This is the detail
/// view's expand-time honesty check (G1) — deliberately never computed on
/// list render, and nothing is stored: the attach-time digest in the log
/// stays the only durable fact. Digest-less file refs (foreign logs) get
/// no row — absent data claims nothing.
pub(crate) async fn agenda_ref_drift_api_response(
    item_id: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let Some(item) = agenda.item_by_id(item_id) else {
        return ApiResponse::json_error(404, "agenda item not found");
    };
    let refs: Vec<serde_json::Value> = item
        .refs
        .iter()
        .filter_map(|r| {
            let digest = r.digest.as_deref()?;
            Some(serde_json::json!({
                "ref_type": r.ref_type.as_str(),
                "locator": r.locator,
                "status": crate::agenda::file_ref_drift(&r.locator, digest),
            }))
        })
        // Attestation refs (Track AO): the current run's self-report
        // pointers ride the same expand-time honesty check — verify-only
        // pins, re-hashed against the attest-time sha256; nothing is
        // sealed and nothing is stored (Q3/OPEN-3).
        .chain(
            item.effects
                .iter()
                .filter_map(|effect| effect.last_run.as_ref())
                .filter_map(|run| run.attestation.as_ref())
                .flat_map(|attestation| attestation.refs.iter())
                .map(|r| {
                    serde_json::json!({
                        "ref_type": "file",
                        "locator": r.locator,
                        "status": crate::agenda::attestation_ref_drift(&r.locator, &r.sha256),
                    })
                }),
        )
        .collect();
    // The manifests' sealed binding refs get the same expand-time honesty
    // check (Track AW §2.4), plus the live hash/mtime the Review-&-adopt
    // gesture restates as its fresh pin. Presentation only: drift never
    // changes what fires (firings execute the sealed revision), and the
    // propose intake re-verifies any restated pin against the daemon's
    // own read, so nothing served here is authority.
    let binding_refs: Vec<serde_json::Value> = item
        .effects
        .iter()
        .flat_map(|effect| {
            effect.manifest.binding_refs.iter().map(|r| {
                let live = crate::agenda::binding_ref_drift(&r.locator, &r.sha256);
                let mut row = serde_json::json!({
                    "effect_id": effect.effect_id,
                    "locator": r.locator,
                    "pin": r.sha256,
                    "status": live.status,
                });
                if let Some(sha) = live.live_sha256 {
                    row["live_sha256"] = sha.into();
                }
                if let Some(ms) = live.live_mtime_ms {
                    row["live_mtime_ms"] = ms.into();
                }
                row
            })
        })
        .collect();
    ApiResponse::json(
        200,
        JsonBody::Value(serde_json::json!({
            "item_id": item.id,
            "refs": refs,
            "binding_refs": binding_refs,
        })),
    )
}

pub(crate) async fn handle_agenda_ref_drift(
    stream: DemuxStream,
    item_id: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_ref_drift_api_response(&item_id, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

/// Serving cap for one attached ref's bytes through the in-dashboard
/// reader — comfortably above the working artifacts the reader exists
/// for (briefs, findings files, screenshots) while keeping the JSON
/// envelope (base64 inflates 4/3) tunnel-friendly. Deliberately below
/// the 64 MiB attach-hash bound: a ref past THIS cap is still valid
/// agenda data, it just reads on the machine instead of in a panel.
pub(crate) const AGENDA_REF_CONTENT_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Transport-neutral core of `GET /api/agenda/items/{item_id}/refs/content`
/// (tunnel twin `api_agenda_ref_content`): the bytes behind ONE file ref
/// already attached to the item. Ref-scoped by construction — the
/// `locator` must equal an attached file ref's locator verbatim, so this
/// lane can never serve a path the agenda does not point at (it is not a
/// file server). Digest-aware:
///
/// - a pinned ref whose sealed snapshot exists serves the SEALED bytes
///   (content-addressed; a corrupt blob refuses by name, never a silent
///   live fallback), with the live file probed only to report `drift`
///   honestly;
/// - otherwise the LIVE file serves, `drift` naming the served bytes'
///   relation to the attach-time pin (`unchanged`/`changed`) or
///   `unpinned` when the ref never carried one (foreign logs).
///
/// Read-only: nothing is stored and nothing is sealed here — sealing
/// mints approved revisions and stays a propose-time act.
pub(crate) async fn agenda_ref_content_api_response(
    item_id: &str,
    locator: &str,
    mcp_server: Option<&Arc<crate::mcp::IntendantServer>>,
) -> ApiResponse {
    let Some(agenda) = agenda_handle(mcp_server).await else {
        return ApiResponse::json_error(503, "agenda unavailable on this daemon");
    };
    let Some(item) = agenda.item_by_id(item_id) else {
        return ApiResponse::json_error(404, "agenda item not found");
    };
    if locator.is_empty() {
        return ApiResponse::json_error(400, "locator query parameter required");
    }
    let Some(file_ref) = item
        .refs
        .iter()
        .find(|r| r.ref_type == crate::agenda::AgendaRefType::File && r.locator == locator)
    else {
        return ApiResponse::json_error(
            404,
            "no file ref with that locator on this item — the reader serves attached refs only",
        );
    };
    // Pinned ref with a sealed snapshot: the snapshot is the content.
    // Corruption refuses by name — falling back to live bytes here would
    // silently serve something other than what the pin preserves.
    if let Some(pin) = file_ref.digest.as_deref() {
        match agenda.sealed_content(pin) {
            Ok(Some(bytes)) => {
                if bytes.len() as u64 > AGENDA_REF_CONTENT_MAX_BYTES {
                    return ref_content_too_large(locator, bytes.len() as u64);
                }
                let drift = crate::agenda::file_ref_drift(locator, pin);
                return ref_content_response(item_id, locator, "sealed", drift, Some(pin), bytes);
            }
            Ok(None) => {}
            Err(err) => {
                return ApiResponse::json_error(
                    500,
                    format!("sealed snapshot for {locator}: {err}"),
                )
            }
        }
    }
    // Live serving: the ref's verbatim locator, capped, with the served
    // bytes themselves hashed for the drift verdict (no re-read window).
    let path = std::path::Path::new(locator);
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            return ApiResponse::json_error(404, format!("live file unreadable: {locator} ({err})"))
        }
    };
    if !meta.is_file() {
        return ApiResponse::json_error(404, format!("not a regular file: {locator}"));
    }
    if meta.len() > AGENDA_REF_CONTENT_MAX_BYTES {
        return ref_content_too_large(locator, meta.len());
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return ApiResponse::json_error(404, format!("live file unreadable: {locator} ({err})"))
        }
    };
    let drift = match file_ref.digest.as_deref() {
        Some(pin) if crate::agenda::digest_bytes(&bytes) == pin => "unchanged",
        Some(_) => "changed",
        None => "unpinned",
    };
    ref_content_response(
        item_id,
        locator,
        "live",
        drift,
        file_ref.digest.as_deref(),
        bytes,
    )
}

fn ref_content_too_large(locator: &str, size: u64) -> ApiResponse {
    ApiResponse::json_error(
        413,
        format!(
            "{locator} is {size} bytes — beyond the {AGENDA_REF_CONTENT_MAX_BYTES}-byte reader \
             cap; open it on the machine"
        ),
    )
}

/// The reader envelope: JSON on every transport (the tunnel twin needs
/// it), text as UTF-8 and everything else as base64 — exactly the
/// sealed-snapshot route's encoding split. `sha256` is the hash of the
/// bytes actually served; `drift` is the LIVE file's relation to the
/// attach-time pin (probed when serving sealed, computed from the served
/// bytes when serving live, `unpinned` when no pin exists).
fn ref_content_response(
    item_id: &str,
    locator: &str,
    source: &str,
    drift: &str,
    pinned_sha256: Option<&str>,
    bytes: Vec<u8>,
) -> ApiResponse {
    let path = std::path::Path::new(locator);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| locator.to_string());
    let mime = crate::transfer_store::content_type_for_path(path);
    let size = bytes.len() as u64;
    let sha256 = crate::agenda::digest_bytes(&bytes);
    let (encoding, content) = match String::from_utf8(bytes) {
        Ok(text) => ("utf8", text),
        Err(err) => {
            use base64::Engine as _;
            (
                "base64",
                base64::engine::general_purpose::STANDARD.encode(err.into_bytes()),
            )
        }
    };
    let mut body = serde_json::json!({
        "item_id": item_id,
        "locator": locator,
        "name": name,
        "mime": mime,
        "size": size,
        "source": source,
        "sha256": sha256,
        "drift": drift,
        "encoding": encoding,
        "content": content,
    });
    if let Some(pin) = pinned_sha256 {
        body.as_object_mut()
            .expect("object body")
            .insert("pinned_sha256".to_string(), pin.into());
    }
    ApiResponse::json(200, JsonBody::Value(body))
}

pub(crate) async fn handle_agenda_ref_content(
    stream: DemuxStream,
    item_id: String,
    locator: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_ref_content_api_response(&item_id, &locator, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_agenda_blob_raw(
    stream: DemuxStream,
    item_id: String,
    blob_id: String,
    mcp_server: Option<Arc<crate::mcp::IntendantServer>>,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agenda_blob_raw_api_response(&item_id, &blob_id, mcp_server.as_ref()).await;
    write_api_response(stream, response, cors, fleet_origin).await;
}
