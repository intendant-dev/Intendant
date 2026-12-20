//! Browser-synced user records: signed fleet targets (sync, forget,
//! sanitization, owned-daemon canonicalization) with daemon label/revoke,
//! and the end-to-end-encrypted credential vault blob (publish/fetch with
//! its revision + MAC-presence ratchets).

use super::*;

pub(crate) async fn api_daemons(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    let store = state.store.lock().await;
    let daemons = store
        .daemons
        .iter()
        .filter(|d| d.owner_user_id == Some(user.id))
        .map(|daemon| {
            let url = daemon_hosted_control_url(&state, &store, daemon);
            daemon_view(daemon, url.as_deref())
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "ok": true,
        "daemons": daemons,
    })))
}

pub(crate) async fn api_fleet_targets(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    let store = state.store.lock().await;
    let targets = fleet_targets_for_user(&state.config, &store, user.id);
    Ok(Json(json!({
        "ok": true,
        "schema_version": 1,
        "targets": targets,
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct FleetTargetsSyncRequest {
    #[serde(default)]
    targets: Vec<FleetTargetInput>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct FleetTargetInput {
    #[serde(default)]
    id: String,
    #[serde(default, alias = "hostId")]
    host_id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    local: bool,
    #[serde(default)]
    source: String,
    #[serde(default, alias = "accessDomain")]
    access_domain: String,
    #[serde(default, alias = "accessDomainLabel")]
    access_domain_label: String,
    #[serde(default)]
    route: String,
    #[serde(default)]
    route_key: String,
    #[serde(default, alias = "routeLabel")]
    route_label: String,
    #[serde(default)]
    auth: String,
    #[serde(default, alias = "authLabel")]
    auth_label: String,
    #[serde(default, alias = "effectiveRole")]
    effective_role: String,
    #[serde(default, alias = "effectiveRoleLabel")]
    effective_role_label: String,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    ws_url: String,
    #[serde(default)]
    browser_tcp_via_url: String,
    #[serde(default, alias = "connectSignalingBase")]
    connect_signaling_base: String,
    #[serde(default, alias = "encFields")]
    enc_fields: String,
    #[serde(default)]
    tier: String,
    #[serde(default)]
    petname: String,
    #[serde(default)]
    origin: String,
    #[serde(default, alias = "connectDaemonId")]
    connect_daemon_id: String,
    #[serde(default)]
    capabilities: Vec<serde_json::Value>,
    #[serde(default, alias = "recordKey")]
    record_key: String,
    #[serde(default, alias = "recordSig")]
    record_sig: String,
    #[serde(default, alias = "recordSignedAtUnixMs")]
    record_signed_at_unix_ms: u64,
    #[serde(default, alias = "firstSeenUnixMs")]
    first_seen_unix_ms: u64,
    #[serde(default, alias = "lastSeenUnixMs")]
    last_seen_unix_ms: u64,
}

pub(crate) async fn api_fleet_targets_sync(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<FleetTargetsSyncRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    require_csrf(&state, &headers).await?;
    check_rate_limit(&state, &headers, "fleet_targets_sync", 60, 60_000).await?;
    let now = now_unix_ms();
    let mut incoming = Vec::new();
    for input in body.targets.into_iter().take(FLEET_TARGET_LIMIT) {
        if let Some(target) = normalize_fleet_target_input(user.id, input, now) {
            incoming.push(target);
        }
    }
    let mut store = state.store.lock().await;
    if merge_fleet_targets(&mut store, user.id, incoming) {
        persist_locked(&state, &store).await?;
    }
    let targets = fleet_targets_for_user(&state.config, &store, user.id);
    Ok(Json(json!({
        "ok": true,
        "schema_version": 1,
        "targets": targets,
    })))
}

/// Merge one user's incoming (already normalized) targets over their stored
/// partition. Returns whether the stored partition actually changed:
/// `normalize_fleet_target_input` stamps `updated_unix_ms = now` on every
/// input, so a content-identical re-sync (the dashboard pushes its whole
/// list on a debounced dirty flag) would otherwise rewrite and re-persist
/// the entire store on every push.
pub(crate) fn merge_fleet_targets(
    store: &mut Store,
    user_id: Uuid,
    incoming: Vec<FleetTargetRecord>,
) -> bool {
    let owned_daemon_ids = owned_daemon_ids(store, user_id);
    let mut by_host: HashMap<String, FleetTargetRecord> = store
        .fleet_targets
        .iter()
        .filter(|target| target.user_id == user_id)
        .map(|target| {
            let mut target = target.clone();
            canonicalize_fleet_target_for_owned_daemon(&mut target, &owned_daemon_ids);
            (target.host_id.clone(), target)
        })
        .collect();
    for mut target in incoming {
        canonicalize_fleet_target_for_owned_daemon(&mut target, &owned_daemon_ids);
        let first_seen_unix_ms = by_host
            .get(&target.host_id)
            .map(|record| record.first_seen_unix_ms)
            .filter(|value| *value > 0)
            .unwrap_or(target.first_seen_unix_ms);
        // Signature fields ride through verbatim (normalize bounded them):
        // the browser signs its records and re-verifies after the round
        // trip, so stripping them here would turn every synced row into
        // "unverified" and defeat the provenance badges.
        by_host.insert(
            target.host_id.clone(),
            FleetTargetRecord {
                first_seen_unix_ms,
                ..target
            },
        );
    }
    let mut user_targets = by_host.into_values().collect::<Vec<_>>();
    user_targets.sort_by(|a, b| {
        b.updated_unix_ms
            .cmp(&a.updated_unix_ms)
            .then_with(|| a.label.cmp(&b.label))
    });
    user_targets.truncate(FLEET_TARGET_LIMIT);
    let unchanged = {
        // Count rows (not deduped map entries): a legacy partition holding
        // duplicate host rows must read as changed so the rewrite dedupes it.
        let existing_rows = store
            .fleet_targets
            .iter()
            .filter(|target| target.user_id == user_id)
            .count();
        let existing: HashMap<&str, &FleetTargetRecord> = store
            .fleet_targets
            .iter()
            .filter(|target| target.user_id == user_id)
            .map(|target| (target.host_id.as_str(), target))
            .collect();
        existing_rows == user_targets.len()
            && user_targets.iter().all(|next| {
                existing
                    .get(next.host_id.as_str())
                    .is_some_and(|previous| fleet_targets_equal_ignoring_updated(previous, next))
            })
    };
    if unchanged {
        return false;
    }
    store
        .fleet_targets
        .retain(|target| target.user_id != user_id);
    store.fleet_targets.extend(user_targets);
    true
}

/// `updated_unix_ms` is stamped with the sync time on every normalized
/// input, so no-op detection patches it out; the derived `PartialEq` keeps
/// every OTHER field — including ones added later — in the comparison
/// automatically.
fn fleet_targets_equal_ignoring_updated(
    previous: &FleetTargetRecord,
    next: &FleetTargetRecord,
) -> bool {
    let mut next = next.clone();
    next.updated_unix_ms = previous.updated_unix_ms;
    *previous == next
}

pub(crate) async fn api_fleet_target_forget(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(target_id): AxumPath<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    require_csrf(&state, &headers).await?;
    check_rate_limit(&state, &headers, "fleet_target_forget", 60, 60_000).await?;
    let target_id = clean_fleet_text(&target_id, FLEET_TEXT_MAX);
    if target_id.is_empty() {
        return Err(ApiError::bad_request("target_id is required"));
    }
    let mut store = state.store.lock().await;
    let before = store.fleet_targets.len();
    store.fleet_targets.retain(|target| {
        !(target.user_id == user.id
            && (target.host_id == target_id
                || target.id == target_id
                || target.connect_daemon_id.as_deref() == Some(target_id.as_str())))
    });
    let removed = before.saturating_sub(store.fleet_targets.len());
    if removed > 0 {
        audit(
            &mut store,
            "fleet_target_forgotten",
            Some(user.id),
            Some(target_id.clone()),
            json!({ "removed": removed }),
        );
        persist_locked(&state, &store).await?;
    }
    let targets = fleet_targets_for_user(&state.config, &store, user.id);
    Ok(Json(json!({
        "ok": true,
        "removed": removed,
        "schema_version": 1,
        "targets": targets,
    })))
}

pub(crate) fn fleet_targets_for_user(
    config: &ServiceConfig,
    store: &Store,
    user_id: Uuid,
) -> Vec<serde_json::Value> {
    let owned_daemon_ids = owned_daemon_ids(store, user_id);
    let mut by_host: HashMap<String, serde_json::Value> = HashMap::new();
    for target in store
        .fleet_targets
        .iter()
        .filter(|target| target.user_id == user_id)
    {
        let key = fleet_target_storage_key(target, &owned_daemon_ids);
        by_host.insert(key, fleet_target_view(target));
    }
    for daemon in store
        .daemons
        .iter()
        .filter(|daemon| daemon.owner_user_id == Some(user_id))
    {
        by_host.insert(
            daemon.daemon_id.clone(),
            daemon_fleet_target_view(config, daemon),
        );
    }
    let mut targets = by_host.into_values().collect::<Vec<_>>();
    targets.sort_by(|a, b| {
        let a_label = a.get("label").and_then(|v| v.as_str()).unwrap_or("");
        let b_label = b.get("label").and_then(|v| v.as_str()).unwrap_or("");
        a_label.cmp(b_label)
    });
    targets
}

pub(crate) fn owned_daemon_ids(store: &Store, user_id: Uuid) -> HashSet<String> {
    store
        .daemons
        .iter()
        .filter(|daemon| daemon.owner_user_id == Some(user_id))
        .map(|daemon| daemon.daemon_id.clone())
        .collect()
}

pub(crate) fn fleet_target_storage_key(
    target: &FleetTargetRecord,
    owned_daemon_ids: &HashSet<String>,
) -> String {
    target
        .connect_daemon_id
        .as_ref()
        .filter(|daemon_id| owned_daemon_ids.contains(*daemon_id))
        .cloned()
        .unwrap_or_else(|| target.host_id.clone())
}

pub(crate) fn canonicalize_fleet_target_for_owned_daemon(
    target: &mut FleetTargetRecord,
    owned_daemon_ids: &HashSet<String>,
) {
    let Some(connect_daemon_id) = target
        .connect_daemon_id
        .as_ref()
        .filter(|daemon_id| owned_daemon_ids.contains(*daemon_id))
        .cloned()
    else {
        return;
    };
    if target.id == connect_daemon_id && target.host_id == connect_daemon_id {
        return;
    }
    target.id = connect_daemon_id.clone();
    target.host_id = connect_daemon_id;
    // The owner signature covers host_id; rewriting it here makes that
    // signature permanently unverifiable, so drop it — the record honestly
    // reads as unsigned instead of carrying a signature that can never
    // match again.
    target.record_key = String::new();
    target.record_sig = String::new();
    target.record_signed_at_unix_ms = 0;
}

pub(crate) fn normalize_fleet_target_input(
    user_id: Uuid,
    input: FleetTargetInput,
    now: u64,
) -> Option<FleetTargetRecord> {
    let host_id = clean_fleet_text(
        first_non_empty(&[input.host_id.as_str(), input.id.as_str()]),
        FLEET_TEXT_MAX,
    );
    if host_id.is_empty() {
        return None;
    }
    let id = clean_fleet_text(
        first_non_empty(&[input.id.as_str(), host_id.as_str()]),
        FLEET_TEXT_MAX,
    );
    let label = clean_fleet_text(&input.label, FLEET_LABEL_MAX);
    let source = clean_fleet_token(
        first_non_empty(&[input.source.as_str(), "browser_fleet"]),
        FLEET_TEXT_MAX,
    );
    let route = clean_fleet_token(
        first_non_empty(&[input.route.as_str(), input.route_key.as_str()]),
        FLEET_TEXT_MAX,
    );
    let connect_daemon_id = clean_fleet_text(&input.connect_daemon_id, FLEET_TEXT_MAX);
    let first_seen_unix_ms = nonzero_past_or_now(input.first_seen_unix_ms, now);
    let last_seen_unix_ms = nonzero_past_or_now(input.last_seen_unix_ms, now);
    Some(FleetTargetRecord {
        user_id,
        id: if id.is_empty() { host_id.clone() } else { id },
        host_id: host_id.clone(),
        label: if label.is_empty() {
            host_id.clone()
        } else {
            label
        },
        local: input.local,
        source: if source.is_empty() {
            "browser_fleet".to_string()
        } else {
            source
        },
        access_domain: clean_fleet_token(&input.access_domain, FLEET_TEXT_MAX),
        access_domain_label: clean_fleet_text(&input.access_domain_label, FLEET_LABEL_MAX),
        route,
        route_label: clean_fleet_text(&input.route_label, FLEET_LABEL_MAX),
        auth: clean_fleet_token(&input.auth, FLEET_TEXT_MAX),
        auth_label: clean_fleet_text(&input.auth_label, FLEET_LABEL_MAX),
        effective_role: clean_fleet_token(&input.effective_role, FLEET_TEXT_MAX),
        effective_role_label: clean_fleet_text(&input.effective_role_label, FLEET_LABEL_MAX),
        profile: clean_fleet_token(&input.profile, FLEET_TEXT_MAX),
        url: clean_fleet_url(&input.url),
        ws_url: clean_fleet_url(&input.ws_url),
        browser_tcp_via_url: clean_fleet_url(&input.browser_tcp_via_url),
        connect_signaling_base: clean_fleet_url(&input.connect_signaling_base),
        enc_fields: clean_fleet_text(&input.enc_fields, FLEET_ENC_MAX),
        // Signed v4/v5 payload lines — relayed verbatim-but-bounded like
        // the signature fields; the store interprets neither.
        tier: clean_fleet_token(&input.tier, FLEET_TEXT_MAX),
        petname: clean_fleet_text(&input.petname, FLEET_LABEL_MAX),
        origin: clean_fleet_url(&input.origin),
        connect_daemon_id: if connect_daemon_id.is_empty() {
            None
        } else {
            Some(connect_daemon_id)
        },
        capabilities: clean_fleet_capabilities(input.capabilities),
        record_key: clean_fleet_text(&input.record_key, FLEET_SIG_MAX),
        record_sig: clean_fleet_text(&input.record_sig, FLEET_SIG_MAX),
        record_signed_at_unix_ms: if input.record_signed_at_unix_ms > now {
            now
        } else {
            input.record_signed_at_unix_ms
        },
        first_seen_unix_ms,
        last_seen_unix_ms,
        updated_unix_ms: now,
    })
}

pub(crate) fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    values
        .iter()
        .copied()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or("")
}

pub(crate) fn clean_fleet_text(value: &str, max_chars: usize) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect::<String>()
}

pub(crate) fn clean_fleet_token(value: &str, max_chars: usize) -> String {
    clean_fleet_text(value, max_chars)
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
        .collect()
}

pub(crate) fn clean_fleet_url(value: &str) -> String {
    let value = clean_fleet_text(value, FLEET_URL_MAX);
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with('/') && !value.starts_with("//") {
        return value;
    }
    let Ok(url) = Url::parse(&value) else {
        return String::new();
    };
    match url.scheme() {
        "http" | "https" | "ws" | "wss" => value,
        _ => String::new(),
    }
}

pub(crate) fn clean_fleet_capabilities(values: Vec<serde_json::Value>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in values.into_iter().take(FLEET_CAPABILITY_LIMIT * 2) {
        let Some(text) = value.as_str() else {
            continue;
        };
        let capability = clean_fleet_token(text, FLEET_TEXT_MAX);
        if capability.is_empty() || !seen.insert(capability.clone()) {
            continue;
        }
        out.push(capability);
        if out.len() >= FLEET_CAPABILITY_LIMIT {
            break;
        }
    }
    out
}

pub(crate) fn nonzero_past_or_now(value: u64, now: u64) -> u64 {
    if value == 0 || value > now {
        now
    } else {
        value
    }
}

pub(crate) async fn api_daemon_revoke(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(daemon_id): AxumPath<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    require_csrf(&state, &headers).await?;
    check_rate_limit(&state, &headers, "daemon_revoke", 30, 60_000).await?;
    let daemon_id = daemon_id.trim().to_string();
    let route_link_revision = {
        let store = state.store.lock().await;
        let daemon = store
            .daemons
            .iter()
            .find(|daemon| daemon.daemon_id == daemon_id)
            .ok_or_else(|| ApiError::not_found("daemon not found"))?;
        if daemon.owner_user_id != Some(user.id) {
            return Err(ApiError::forbidden("daemon belongs to a different account"));
        }
        daemon.route_link_revision
    };
    let active_session_ids = active_dashboard_session_ids(&state, &daemon_id).await;
    let closed_sessions = active_session_ids.len();
    let mut store = state.store.lock().await;
    update_store_transaction(
        &mut store,
        |next| {
            let daemon_index = next
                .daemons
                .iter()
                .position(|d| d.daemon_id == daemon_id)
                .ok_or_else(|| ApiError::not_found("daemon not found"))?;
            if next.daemons[daemon_index].owner_user_id != Some(user.id)
                || next.daemons[daemon_index].route_link_revision != route_link_revision
            {
                return Err(ApiError::conflict(
                    "daemon route link changed while release was being processed",
                ));
            }
            let daemon = &mut next.daemons[daemon_index];
            daemon.owner_user_id = None;
            daemon.claim_code_hash = None;
            daemon.claim_code_created_unix_ms = None;
            daemon.route_link_revision = daemon.route_link_revision.saturating_add(1);
            daemon.updated_unix_ms = now_unix_ms();
            let revoked_daemon_public_key = daemon.daemon_public_key.clone();
            next.fleet_targets.retain(|target| {
                !(target.user_id == user.id
                    && (target.host_id == daemon_id
                        || target.id == daemon_id
                        || target.connect_daemon_id.as_deref() == Some(daemon_id.as_str())))
            });
            // Binding removals belong in the transparency log just like the
            // claims that created them — otherwise re-claim history is ambiguous.
            append_log_entry(
                next,
                "daemon_unclaimed",
                json!({
                    "daemon_id": daemon_id,
                    "daemon_public_key": revoked_daemon_public_key,
                    "handle": user.account_name.clone(),
                    "initiated_by": "account",
                }),
            );
            audit(
                next,
                "daemon_revoked",
                Some(user.id),
                Some(daemon_id.clone()),
                json!({ "closed_sessions": closed_sessions }),
            );
            Ok(())
        },
        async |next| persist_locked(&state, next).await,
    )
    .await?;
    drop(store);
    close_active_dashboard_sessions(&state, &daemon_id, active_session_ids).await;
    log_json(
        "daemon_revoked",
        json!({ "daemon_id": daemon_id, "closed_sessions": closed_sessions }),
    );
    Ok(Json(
        json!({ "ok": true, "closed_sessions": closed_sessions }),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct DaemonLabelRequest {
    label: String,
}

pub(crate) async fn api_daemon_label(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(daemon_id): AxumPath<String>,
    Json(body): Json<DaemonLabelRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    require_csrf(&state, &headers).await?;
    check_rate_limit(&state, &headers, "daemon_label", 60, 60_000).await?;
    let daemon_id = daemon_id.trim().to_string();
    let label = body.label.trim();
    if label.len() > 80 {
        return Err(ApiError::bad_request(
            "label must be 80 characters or shorter",
        ));
    }
    let mut store = state.store.lock().await;
    let daemon_index = store
        .daemons
        .iter()
        .position(|d| d.daemon_id == daemon_id)
        .ok_or_else(|| ApiError::not_found("daemon not found"))?;
    if store.daemons[daemon_index].owner_user_id != Some(user.id) {
        return Err(ApiError::forbidden("daemon belongs to a different account"));
    }
    {
        let daemon = &mut store.daemons[daemon_index];
        daemon.label = if label.is_empty() {
            None
        } else {
            Some(label.to_string())
        };
        daemon.updated_unix_ms = now_unix_ms();
    }
    let daemon = &store.daemons[daemon_index];
    let hosted_control_url = daemon_hosted_control_url(&state, &store, daemon);
    let view = daemon_view(daemon, hosted_control_url.as_deref());
    let target_label = if label.is_empty() {
        daemon_id.clone()
    } else {
        label.to_string()
    };
    let now = now_unix_ms();
    for target in store.fleet_targets.iter_mut().filter(|target| {
        target.user_id == user.id
            && (target.host_id == daemon_id
                || target.id == daemon_id
                || target.connect_daemon_id.as_deref() == Some(daemon_id.as_str()))
    }) {
        target.label = target_label.clone();
        target.updated_unix_ms = now;
    }
    audit(
        &mut store,
        "daemon_label_updated",
        Some(user.id),
        Some(daemon_id.clone()),
        json!({ "label": label }),
    );
    persist_locked(&state, &store).await?;
    Ok(Json(json!({ "ok": true, "daemon": view })))
}

/* ── Credential vault sync (credential custody) ──
One end-to-end encrypted vault blob per account. The service stores it
blind: the body is ciphertext under the user's vault master key, and
that key travels only wrapped per enrolled unlocker (passkey PRF /
recovery phrase) — nothing here can be decrypted or forged
server-side. Blobs additionally carry a client-side HMAC keyed to the
master key (`mac`); this service cannot verify it (by design), but it
enforces the presence ratchet: once an account's stored vault carries
a MAC, a MAC-less replacement is refused so a tampering store cannot
quietly strip the integrity guarantee. The monotonic revision check
only prevents rollback (the ORL `seq` trick); a malicious store can
still withhold or serve stale, detectably once any device has seen a
newer revision. */

pub(crate) const MAX_VAULT_BLOB_BYTES: usize = 128 * 1024;

pub(crate) fn validate_vault_blob(
    revision: u64,
    vault: &serde_json::Value,
) -> Result<(), ApiError> {
    if serde_json::to_string(vault)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > MAX_VAULT_BLOB_BYTES
    {
        return Err(ApiError::bad_request("vault blob is too large"));
    }
    if vault.get("v").and_then(|v| v.as_u64()) != Some(1)
        || vault.get("kind").and_then(|v| v.as_str()) != Some("intendant-vault")
    {
        return Err(ApiError::bad_request("not an intendant vault blob"));
    }
    if revision == 0 {
        return Err(ApiError::bad_request("vault revision must be positive"));
    }
    if vault.get("revision").and_then(|v| v.as_u64()) != Some(revision) {
        return Err(ApiError::bad_request("vault revision does not match blob"));
    }
    let has_envelopes = vault
        .get("envelopes")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if !has_envelopes {
        return Err(ApiError::bad_request("vault blob has no key envelopes"));
    }
    if !vault.get("body").map(|b| b.is_object()).unwrap_or(false) {
        return Err(ApiError::bad_request("vault blob has no body"));
    }
    if let Some(mac) = vault.get("mac") {
        // Blind shape check only — an HMAC-SHA-256 in base64url is 43
        // chars; the service cannot (and must not be able to) verify it.
        let plausible = mac
            .as_str()
            .map(|s| !s.is_empty() && s.len() <= 88)
            .unwrap_or(false);
        if !plausible {
            return Err(ApiError::bad_request("vault mac is malformed"));
        }
    }
    Ok(())
}

/// Store a user's vault blob if it is newer than what we hold. Returns
/// `true` when stored, `false` for an idempotent same-revision republish
/// of identical content. Rollback — and a same-revision write with
/// different content (two devices bumped independently) — is rejected
/// with 409 so the losing client refetches, merges, and bumps.
pub(crate) fn apply_vault_publish(
    store: &mut Store,
    user_id: Uuid,
    revision: u64,
    vault: serde_json::Value,
    now: u64,
) -> Result<bool, ApiError> {
    validate_vault_blob(revision, &vault)?;
    if let Some(existing) = store.vault_blobs.iter_mut().find(|b| b.user_id == user_id) {
        // Downgrade ratchet: this service is blind to the MAC's validity
        // but not to its presence — once the stored vault is
        // authenticated, a MAC-less replacement is refused rather than
        // silently stripping the integrity guarantee clients rely on.
        if existing.vault.get("mac").is_some() && vault.get("mac").is_none() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "unauthenticated vault refused: the stored vault carries an integrity MAC \
                 (update this dashboard to one that signs vault blobs)"
                    .to_string(),
            ));
        }
        if revision < existing.revision
            || (revision == existing.revision && existing.vault != vault)
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!(
                    "stale vault: revision {revision} conflicts with stored revision {}",
                    existing.revision
                ),
            ));
        }
        let changed = revision > existing.revision;
        if changed {
            existing.revision = revision;
            existing.vault = vault;
            existing.updated_unix_ms = now;
        }
        Ok(changed)
    } else {
        store.vault_blobs.push(VaultBlobRecord {
            user_id,
            revision,
            vault,
            updated_unix_ms: now,
        });
        Ok(true)
    }
}

pub(crate) async fn api_vault_fetch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    check_rate_limit(&state, &headers, "vault_fetch", 240, 60_000).await?;
    let store = state.store.lock().await;
    match store.vault_blobs.iter().find(|b| b.user_id == user.id) {
        Some(record) => Ok(Json(json!({
            "ok": true,
            "revision": record.revision,
            "updated_unix_ms": record.updated_unix_ms,
            "vault": record.vault,
        }))),
        None => Ok(Json(
            json!({ "ok": true, "revision": 0, "vault": serde_json::Value::Null }),
        )),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct VaultPublishRequest {
    revision: u64,
    vault: serde_json::Value,
}

pub(crate) async fn api_vault_publish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<VaultPublishRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let user = require_user(&state, &headers).await?;
    require_csrf(&state, &headers).await?;
    check_rate_limit(&state, &headers, "vault_publish", 60, 60_000).await?;
    let mut store = state.store.lock().await;
    let stored = apply_vault_publish(
        &mut store,
        user.id,
        body.revision,
        body.vault,
        now_unix_ms(),
    )?;
    if stored {
        persist_locked(&state, &store).await?;
    }
    Ok(Json(
        json!({ "ok": true, "stored": stored, "revision": body.revision }),
    ))
}
