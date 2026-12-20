//! The transparency log (RFC 6962 Merkle tree over name-binding events):
//! hash/proof primitives, the signed tree head, the log read API, and the
//! org-revocation-list bulletin board whose sightings it witnesses.

use super::*;

// ── Transparency log: RFC 6962 Merkle tree over name-binding events ──
//
// The service commits to every consequential binding it hands out
// (daemon_id → daemon key at claim time, handle creation, org
// revocation-list sightings, attestations) in an append-only log.
// Browsers pin the signed tree head and verify consistency on every
// visit, so rewriting or forking history is detectable — the rendezvous
// stays outside the daemon authority mint AND becomes checkable about the
// one thing it could quietly lie about: first introductions.

pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

pub(crate) fn log_leaf_hash(leaf_json: &str) -> [u8; 32] {
    let mut buf = Vec::with_capacity(1 + leaf_json.len());
    buf.push(0x00);
    buf.extend_from_slice(leaf_json.as_bytes());
    sha256(&buf)
}

pub(crate) fn log_node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut buf = Vec::with_capacity(65);
    buf.push(0x01);
    buf.extend_from_slice(left);
    buf.extend_from_slice(right);
    sha256(&buf)
}

/// Largest power of two strictly less than n (n >= 2).
pub(crate) fn log_split_point(n: usize) -> usize {
    let mut k = 1usize;
    while k * 2 < n {
        k *= 2;
    }
    k
}

/// MTH(D[n]) per RFC 6962 §2.1.
pub(crate) fn log_tree_root(leaves: &[[u8; 32]]) -> [u8; 32] {
    match leaves.len() {
        0 => sha256(b""),
        1 => leaves[0],
        n => {
            let k = log_split_point(n);
            log_node_hash(&log_tree_root(&leaves[..k]), &log_tree_root(&leaves[k..]))
        }
    }
}

/// PATH(m, D[n]) per RFC 6962 §2.1.1 — inclusion proof for leaf m.
pub(crate) fn log_inclusion_proof(m: usize, leaves: &[[u8; 32]]) -> Vec<[u8; 32]> {
    let n = leaves.len();
    if n <= 1 {
        return Vec::new();
    }
    let k = log_split_point(n);
    if m < k {
        let mut path = log_inclusion_proof(m, &leaves[..k]);
        path.push(log_tree_root(&leaves[k..]));
        path
    } else {
        let mut path = log_inclusion_proof(m - k, &leaves[k..]);
        path.push(log_tree_root(&leaves[..k]));
        path
    }
}

/// PROOF(m, D[n]) per RFC 6962 §2.1.2 — consistency proof old size m → n.
pub(crate) fn log_consistency_proof(m: usize, leaves: &[[u8; 32]]) -> Vec<[u8; 32]> {
    fn subproof(m: usize, leaves: &[[u8; 32]], complete: bool) -> Vec<[u8; 32]> {
        let n = leaves.len();
        if m == n {
            return if complete {
                Vec::new()
            } else {
                vec![log_tree_root(leaves)]
            };
        }
        let k = log_split_point(n);
        if m <= k {
            let mut proof = subproof(m, &leaves[..k], complete);
            proof.push(log_tree_root(&leaves[k..]));
            proof
        } else {
            let mut proof = subproof(m - k, &leaves[k..], false);
            proof.push(log_tree_root(&leaves[..k]));
            proof
        }
    }
    if m == 0 || m > leaves.len() {
        return Vec::new();
    }
    subproof(m, leaves, true)
}

/// Inclusion verification per RFC 9162 §2.1.3.2. The service only ever
/// PRODUCES proofs (browsers and the E2E validator verify with their own
/// implementations); this verifier exists to test the producers against.
#[cfg(test)]
pub(crate) fn log_verify_inclusion(
    leaf: &[u8; 32],
    index: usize,
    size: usize,
    proof: &[[u8; 32]],
    root: &[u8; 32],
) -> bool {
    if index >= size {
        return false;
    }
    let mut fn_ = index;
    let mut sn = size - 1;
    let mut r = *leaf;
    for p in proof {
        if sn == 0 {
            return false;
        }
        if !fn_.is_multiple_of(2) || fn_ == sn {
            r = log_node_hash(p, &r);
            if fn_.is_multiple_of(2) {
                while fn_.is_multiple_of(2) && fn_ != 0 {
                    fn_ >>= 1;
                    sn >>= 1;
                }
            }
        } else {
            r = log_node_hash(&r, p);
        }
        fn_ >>= 1;
        sn >>= 1;
    }
    sn == 0 && r == *root
}

/// Consistency verification per RFC 9162 §2.1.4.2 (test-only; see above).
#[cfg(test)]
pub(crate) fn log_verify_consistency(
    old_size: usize,
    new_size: usize,
    old_root: &[u8; 32],
    new_root: &[u8; 32],
    proof: &[[u8; 32]],
) -> bool {
    if old_size == new_size {
        return old_root == new_root && proof.is_empty();
    }
    if old_size == 0 || old_size > new_size {
        return false;
    }
    // When the old tree is a complete subtree the prover omits the old
    // root; conceptually it is prepended here.
    let complete = old_size.is_power_of_two();
    let mut iter = proof.iter();
    let first = if complete {
        *old_root
    } else {
        match iter.next() {
            Some(first) => *first,
            None => return false,
        }
    };
    let mut fn_ = old_size - 1;
    let mut sn = new_size - 1;
    while !fn_.is_multiple_of(2) {
        fn_ >>= 1;
        sn >>= 1;
    }
    let mut fr = first;
    let mut sr = first;
    for p in iter.by_ref() {
        if sn == 0 {
            return false;
        }
        if !fn_.is_multiple_of(2) || fn_ == sn {
            fr = log_node_hash(p, &fr);
            sr = log_node_hash(p, &sr);
            if fn_.is_multiple_of(2) {
                while fn_.is_multiple_of(2) && fn_ != 0 {
                    fn_ >>= 1;
                    sn >>= 1;
                }
            }
        } else {
            sr = log_node_hash(&sr, p);
        }
        fn_ >>= 1;
        sn >>= 1;
    }
    fr == *old_root && sr == *new_root && sn == 0
}

pub(crate) fn load_or_create_log_keypair(
    store: &mut Store,
) -> Result<ring::signature::EcdsaKeyPair, String> {
    let rng = ring::rand::SystemRandom::new();
    if store.log_private_pk8_b64.is_none() {
        let document = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .map_err(|_| "log key generation failed".to_string())?;
        store.log_private_pk8_b64 = Some(b64u(document.as_ref()));
    }
    let der = b64u_decode(store.log_private_pk8_b64.as_deref().unwrap_or(""))
        .map_err(|_| "stored log key is not valid base64".to_string())?;
    ring::signature::EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &der,
        &rng,
    )
    .map_err(|_| "stored log key is invalid".to_string())
}

pub(crate) fn log_sth_payload(size: usize, root_b64u: &str, unix_ms: u64) -> String {
    format!("intendant-log-sth-v1\n{size}\n{root_b64u}\n{unix_ms}")
}

/// Hash every leaf from scratch — the reference implementation the cache
/// parity tests compare `cached_log_leaves` against; production reads go
/// through the cache.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn log_leaves(store: &Store) -> Vec<[u8; 32]> {
    store
        .log_entries
        .iter()
        .map(|entry| log_leaf_hash(&entry.leaf_json))
        .collect()
}

/// Derived read caches over the transparency log. The log is strictly
/// append-only in a live process (`append_log_entry` pushes; nothing edits
/// or truncates entries), so caches keyed by length extend incrementally;
/// a shorter log than the cache — impossible live, conceivable only through
/// offline state surgery — triggers a defensive full rebuild.
#[derive(Default)]
pub(crate) struct LogCaches {
    /// `leaf_hashes[i] = log_leaf_hash(log_entries[i].leaf_json)`. Re-hashing
    /// every entry's JSON body per read was the O(log bytes) cost on every
    /// STH / proof / consistency request; combining cached 32-byte pairs
    /// into roots stays per-request work and is cheap.
    leaf_hashes: Arc<Vec<[u8; 32]>>,
    find: LogFindIndex,
}

#[derive(Default)]
struct LogFindIndex {
    built_len: usize,
    /// daemon_id → last index among `kind == "daemon_claimed"` entries.
    daemon_claimed_last: HashMap<String, usize>,
    /// handle → last index among entries of any kind carrying that handle.
    handle_last: HashMap<String, usize>,
}

/// Leaf hashes for the current log, hashing only entries appended since the
/// last call. Callers hold the store lock, which is what keeps
/// `store.log_entries` stable across the extend; the cache lock is a short
/// synchronous hold nested inside it (always store → cache order).
pub(crate) fn cached_log_leaves(state: &AppState, store: &Store) -> Arc<Vec<[u8; 32]>> {
    // Derived, rebuildable state: recover from a poisoned lock instead of
    // propagating the panic — a partially extended cache re-extends (or
    // fully rebuilds) idempotently from the store under the caller's lock.
    let mut caches = state
        .log_caches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let total = store.log_entries.len();
    if caches.leaf_hashes.len() != total {
        let mut hashes = Vec::with_capacity(total);
        if caches.leaf_hashes.len() < total {
            hashes.extend_from_slice(&caches.leaf_hashes);
        }
        for entry in &store.log_entries[hashes.len()..] {
            hashes.push(log_leaf_hash(&entry.leaf_json));
        }
        caches.leaf_hashes = Arc::new(hashes);
    }
    caches.leaf_hashes.clone()
}

fn extend_find_index(index: &mut LogFindIndex, store: &Store) {
    let total = store.log_entries.len();
    if index.built_len > total {
        *index = LogFindIndex::default();
    }
    for (offset, entry) in store.log_entries[index.built_len..].iter().enumerate() {
        let position = index.built_len + offset;
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&entry.leaf_json) else {
            continue;
        };
        if entry.kind == "daemon_claimed" {
            if let Some(daemon_id) = data.get("daemon_id").and_then(|v| v.as_str()) {
                index
                    .daemon_claimed_last
                    .insert(daemon_id.to_string(), position);
            }
        }
        if let Some(handle) = data.get("handle").and_then(|v| v.as_str()) {
            index.handle_last.insert(handle.to_string(), position);
        }
    }
    index.built_len = total;
}

/// The `log_find` lookup over the maintained index — each entry is
/// JSON-parsed once per process instead of once per request during a
/// reverse scan. Semantics match the original linear scan exactly: a
/// non-empty daemon_id matches only the latest `daemon_claimed` entry for
/// that daemon (a handle argument is then ignored, as before); a handle
/// query matches the latest entry of ANY kind carrying that handle.
pub(crate) fn find_log_entry_indexed(
    state: &AppState,
    store: &Store,
    daemon_id: &str,
    handle: &str,
) -> Option<usize> {
    // Same poison-recovery rationale as `cached_log_leaves`.
    let mut caches = state
        .log_caches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    extend_find_index(&mut caches.find, store);
    if !daemon_id.is_empty() {
        caches.find.daemon_claimed_last.get(daemon_id).copied()
    } else if !handle.is_empty() {
        caches.find.handle_last.get(handle).copied()
    } else {
        None
    }
}

/// The signed tree head as a bare object (no `ok` envelope) — nested by
/// responses that carry an STH alongside other data.
pub(crate) fn signed_tree_head_fields(state: &AppState, store: &Store) -> serde_json::Value {
    use ring::signature::KeyPair as _;
    let leaves = cached_log_leaves(state, store);
    let root = b64u(&log_tree_root(&leaves));
    let unix_ms = now_unix_ms();
    let payload = log_sth_payload(leaves.len(), &root, unix_ms);
    let rng = ring::rand::SystemRandom::new();
    let signature = state
        .log_key
        .sign(&rng, payload.as_bytes())
        .map(|sig| b64u(sig.as_ref()))
        .unwrap_or_default();
    json!({
        "size": leaves.len(),
        "root": root,
        "unix_ms": unix_ms,
        "signature": signature,
        "public_key": b64u(state.log_key.public_key().as_ref()),
    })
}

pub(crate) fn signed_tree_head(state: &AppState, store: &Store) -> serde_json::Value {
    let mut sth = signed_tree_head_fields(state, store);
    if let Some(map) = sth.as_object_mut() {
        map.insert("ok".to_string(), json!(true));
    }
    sth
}

pub(crate) async fn log_sth(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "log_read", 240, 60_000).await?;
    let store = state.store.lock().await;
    Ok(orl_cors(
        Json(signed_tree_head(&state, &store)).into_response(),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct LogRangeQuery {
    #[serde(default)]
    start: usize,
    #[serde(default)]
    count: usize,
}

pub(crate) async fn log_entries(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<LogRangeQuery>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "log_read", 240, 60_000).await?;
    let count = query.count.clamp(1, 256);
    let store = state.store.lock().await;
    let total = store.log_entries.len();
    let start = query.start.min(total);
    let end = start.saturating_add(count).min(total);
    let entries: Vec<serde_json::Value> = store.log_entries[start..end]
        .iter()
        .enumerate()
        .map(|(offset, entry)| {
            json!({
                "index": start + offset,
                "kind": entry.kind,
                "unix_ms": entry.unix_ms,
                "leaf_json": entry.leaf_json,
            })
        })
        .collect();
    Ok(orl_cors(
        Json(json!({ "ok": true, "total": total, "start": start, "entries": entries }))
            .into_response(),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct LogProofQuery {
    index: usize,
    #[serde(default)]
    size: usize,
}

pub(crate) async fn log_proof(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<LogProofQuery>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "log_read", 240, 60_000).await?;
    let store = state.store.lock().await;
    let leaves = cached_log_leaves(&state, &store);
    let size = if query.size == 0 {
        leaves.len()
    } else {
        query.size
    };
    if size > leaves.len() || query.index >= size {
        return Err(ApiError::bad_request("index/size out of range"));
    }
    let proof: Vec<String> = log_inclusion_proof(query.index, &leaves[..size])
        .iter()
        .map(|hash| b64u(hash))
        .collect();
    Ok(orl_cors(
        Json(json!({
            "ok": true,
            "index": query.index,
            "size": size,
            "root": b64u(&log_tree_root(&leaves[..size])),
            "proof": proof,
        }))
        .into_response(),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct LogConsistencyQuery {
    old: usize,
    #[serde(default)]
    new: usize,
}

pub(crate) async fn log_consistency(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<LogConsistencyQuery>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "log_read", 240, 60_000).await?;
    let store = state.store.lock().await;
    let leaves = cached_log_leaves(&state, &store);
    let new_size = if query.new == 0 {
        leaves.len()
    } else {
        query.new
    };
    if new_size > leaves.len() || query.old == 0 || query.old > new_size {
        return Err(ApiError::bad_request("old/new out of range"));
    }
    let proof: Vec<String> = log_consistency_proof(query.old, &leaves[..new_size])
        .iter()
        .map(|hash| b64u(hash))
        .collect();
    Ok(orl_cors(
        Json(json!({
            "ok": true,
            "old": query.old,
            "new": new_size,
            "old_root": b64u(&log_tree_root(&leaves[..query.old])),
            "new_root": b64u(&log_tree_root(&leaves[..new_size])),
            "proof": proof,
        }))
        .into_response(),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct LogFindQuery {
    #[serde(default)]
    daemon_id: String,
    #[serde(default)]
    handle: String,
}

/// Latest log entry binding a daemon_id or handle — the lookup a browser
/// does before trusting a first introduction.
pub(crate) async fn log_find(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<LogFindQuery>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "log_read", 240, 60_000).await?;
    let daemon_id = query.daemon_id.trim();
    let handle = query.handle.trim();
    if daemon_id.is_empty() && handle.is_empty() {
        return Err(ApiError::bad_request("daemon_id or handle is required"));
    }
    let store = state.store.lock().await;
    let found = find_log_entry_indexed(&state, &store, daemon_id, handle)
        .map(|index| (index, &store.log_entries[index]));
    let Some((index, entry)) = found else {
        return Ok(orl_cors(
            Json(json!({ "ok": true, "found": false })).into_response(),
        ));
    };
    Ok(orl_cors(
        Json(json!({
            "ok": true,
            "found": true,
            "index": index,
            "size": store.log_entries.len(),
            "kind": entry.kind,
            "unix_ms": entry.unix_ms,
            "leaf_json": entry.leaf_json,
        }))
        .into_response(),
    ))
}

// ── Code transparency: the served Connect bundle, committed ──
//
// The hosted origin's residual power is serving different bytes than it
// claims (trust-architecture.md's "it could serve this page with
// malicious code"). These entries commit what the service SERVES to the
// same append-only log that commits what it SAYS: at startup the service
// hashes every embedded artifact it can serve — the Connect pages exactly
// as this instance renders them — and appends an
// `artifact_manifest` entry when the manifest changed. The install
// scripts are deliberately absent: they are release assets committed to
// this log as `release_manifest` entries by the release pipeline, and
// `/install.sh` + `/install.ps1` serve at most a redirect whose pinned
// target the out-of-band monitor checks instead of body bytes. Out-of-band
// monitors (`intendant hosted-verify`, the daemon tripwire in
// bin/caller/hosted_verify.rs) fetch the live artifacts and compare;
// page JS can never honestly self-verify, so nothing here is
// browser-side. Strictly additive: existing clients see one more entry
// kind in a tree that only ever grows.

pub(crate) const ARTIFACT_MANIFEST_KIND: &str = "artifact_manifest";

/// One served artifact: the URL path a GET fetches it at, and the
/// lowercase-hex sha256 of the exact bytes served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ArtifactRecord {
    pub path: String,
    pub sha256: String,
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    sha256(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The routes served from compiled-in bytes, rendered exactly as this
/// instance serves them (the pages are deterministic functions of the
/// public origin). The `/connect` page matters most:
/// it carries the passkey and log-verification JS — the code a hosted
/// betrayal would most want to swap.
pub(crate) fn embedded_artifacts(config: &ServiceConfig) -> Vec<ArtifactRecord> {
    let origin = config.public_origin.as_str();
    let artifacts = vec![
        (
            "/".to_string(),
            sha256_hex(landing_ui_html(origin).as_bytes()),
        ),
        (
            "/connect".to_string(),
            sha256_hex(connect_page_html(origin).as_bytes()),
        ),
        (
            "/access".to_string(),
            sha256_hex(access_page_html(origin).as_bytes()),
        ),
        (
            "/trust".to_string(),
            sha256_hex(trust_ui_html(origin).as_bytes()),
        ),
        ("/logo.svg".to_string(), sha256_hex(LOGO_SVG.as_bytes())),
        ("/favicon.png".to_string(), sha256_hex(BRAND_ICON_PNG)),
        (
            "/sw.js".to_string(),
            sha256_hex(CONNECT_SERVICE_WORKER_JS.as_bytes()),
        ),
    ];
    artifacts
        .into_iter()
        .map(|(path, sha256)| ArtifactRecord { path, sha256 })
        .collect()
}

/// The full served-artifact manifest: only compiled-in Connect pages and
/// assets, sorted by path. The daemon dashboard, WASM, and every other file
/// under the deprecated static-root input are deliberately outside both the
/// served surface and this manifest.
pub(crate) fn served_artifact_manifest(config: &ServiceConfig) -> Vec<ArtifactRecord> {
    let mut by_path = std::collections::BTreeMap::new();
    for artifact in embedded_artifacts(config) {
        by_path.insert(artifact.path, artifact.sha256);
    }
    by_path
        .into_iter()
        .map(|(path, sha256)| ArtifactRecord { path, sha256 })
        .collect()
}

/// Canonical manifest hash: sha256 (lowercase hex) over
///
/// ```text
/// intendant-artifact-manifest-v1\n
/// {path}\t{sha256}\n      (per artifact, sorted by path, byte order)
/// ```
///
/// Deliberately independent of JSON serialization so external monitors
/// can recompute it from any faithful copy of the list. REPLICATED in
/// `bin/caller/hosted_verify.rs` (the two binaries never link each
/// other); golden tests twin the two implementations.
pub(crate) fn manifest_hash_hex(artifacts: &[ArtifactRecord]) -> String {
    let mut canonical = String::from("intendant-artifact-manifest-v1\n");
    for artifact in artifacts {
        canonical.push_str(&artifact.path);
        canonical.push('\t');
        canonical.push_str(&artifact.sha256);
        canonical.push('\n');
    }
    sha256_hex(canonical.as_bytes())
}

fn latest_artifact_manifest_identity(store: &Store) -> Option<(String, Option<String>)> {
    store
        .log_entries
        .iter()
        .rev()
        .find(|entry| entry.kind == ARTIFACT_MANIFEST_KIND)
        .and_then(|entry| serde_json::from_str::<serde_json::Value>(&entry.leaf_json).ok())
        .and_then(|leaf| {
            let manifest_hash = leaf
                .get("manifest_hash")
                .and_then(|hash| hash.as_str())
                .map(str::to_string)?;
            let artifact_origin = leaf
                .get("artifact_origin")
                .and_then(|origin| origin.as_str())
                .map(str::to_string);
            Some((manifest_hash, artifact_origin))
        })
}

/// Compute the served-artifact manifest and append an
/// `artifact_manifest` entry when its bytes or canonical serving origin
/// differ from the latest logged one.
/// Returns whether an entry was appended (the caller persists). Called
/// at startup, inside the same single-threaded window that loads the
/// store — the log and what the process serves cannot disagree.
pub(crate) fn record_artifact_manifest(store: &mut Store, config: &ServiceConfig) -> bool {
    let artifacts = served_artifact_manifest(config);
    let manifest_hash = manifest_hash_hex(&artifacts);
    let identity = (manifest_hash.clone(), Some(config.public_origin.clone()));
    if latest_artifact_manifest_identity(store).as_ref() == Some(&identity) {
        eprintln!(
            "[connect] artifact manifest unchanged ({} artifacts, {})",
            artifacts.len(),
            &manifest_hash[..12.min(manifest_hash.len())],
        );
        return false;
    }
    eprintln!(
        "[connect] artifact manifest logged: {} artifacts, {} (bundle {} {})",
        artifacts.len(),
        &manifest_hash[..12.min(manifest_hash.len())],
        env!("CARGO_PKG_VERSION"),
        intendant_build_info::git_sha(),
    );
    append_log_entry(
        store,
        ARTIFACT_MANIFEST_KIND,
        json!({
            "bundle_version": env!("CARGO_PKG_VERSION"),
            "git_sha": intendant_build_info::git_sha(),
            "manifest_hash": manifest_hash,
            // Inclusion in the signed tree authenticates this canonical
            // serving origin alongside the artifact list. Keep the v1
            // manifest hash bytes-only so older verifiers can parse new
            // leaves during a rolling upgrade.
            "artifact_origin": config.public_origin,
            "artifacts": artifacts,
        }),
    );
    true
}

/// The current artifact manifest with everything an out-of-band monitor
/// needs in one response: the exact leaf bytes, its index, an inclusion
/// proof, and the signed tree head the proof verifies against — all
/// computed under one store lock so they cohere.
pub(crate) async fn log_artifact_manifest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "log_read", 240, 60_000).await?;
    let store = state.store.lock().await;
    let found = store
        .log_entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, entry)| entry.kind == ARTIFACT_MANIFEST_KIND);
    let Some((index, entry)) = found else {
        return Ok(orl_cors(
            Json(json!({ "ok": true, "found": false })).into_response(),
        ));
    };
    let leaves = cached_log_leaves(&state, &store);
    let proof: Vec<String> = log_inclusion_proof(index, &leaves)
        .iter()
        .map(|hash| b64u(hash))
        .collect();
    Ok(orl_cors(
        Json(json!({
            "ok": true,
            "found": true,
            "index": index,
            "kind": entry.kind,
            "unix_ms": entry.unix_ms,
            "leaf_json": entry.leaf_json,
            "proof": proof,
            "sth": signed_tree_head_fields(&state, &store),
        }))
        .into_response(),
    ))
}

// ── Release transparency: app release artifacts, committed ──
//
// The `artifact_manifest` entries above commit what the service SERVES;
// these commit what the project RELEASES (trust-tiers.md's "update
// channel" thread). The tag-triggered release pipeline
// (.github/workflows/release.yml) hashes every artifact it published to
// the GitHub release and submits a `release_manifest` here, gated by a
// dedicated bearer token (`--release-token` /
// INTENDANT_CONNECT_RELEASE_TOKEN — deliberately not the operator
// `daemon_token`, so the CI secret can only ever append release
// manifests). Reads and proofs are public like every other log
// endpoint; `intendant hosted-verify --releases` is the out-of-band
// monitor, and the macOS app's update check surfaces logged/not-logged
// as an advisory. Strictly additive: one more entry kind in a tree
// that only ever grows.

pub(crate) const RELEASE_MANIFEST_KIND: &str = "release_manifest";

/// Serialized-body cap for a submitted release manifest (the ORL
/// bulletin's bound; a release names a handful of artifacts).
pub(crate) const MAX_RELEASE_MANIFEST_BYTES: usize = 64 * 1024;
const RELEASE_TAG_MAX: usize = 100;
const RELEASE_ARTIFACT_LIMIT: usize = 256;
const RELEASE_ARTIFACT_NAME_MAX: usize = 200;
const RELEASE_PLATFORM_LIMIT: usize = 32;

/// Release-asset name of the PGP public signing key that must accompany
/// every logged release. TWINNED with
/// `bin/caller/pgp_identity.rs::RELEASE_SIGNING_KEY_ASSET` and with
/// `ui.rs::RELEASE_KEY_ASSET_URL`'s tail (the two binaries never link
/// each other); tests on each side pin the literal.
pub(crate) const RELEASE_SIGNING_KEY_ASSET: &str = "RELEASE-SIGNING-KEY.asc";

/// `pgp_fingerprint` vocabulary: a v4 (40 hex) or v6 (64 hex) OpenPGP
/// fingerprint, uppercase only. TWINNED with
/// `bin/caller/pgp_identity.rs::valid_pgp_fingerprint` — the log must
/// never accept what the verifier would not read; change both together.
fn valid_pgp_fingerprint(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64)
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c))
}

/// Fail-closed signature coverage at the log door: a release manifest is
/// loggable only when the public signing key ships beside the artifacts,
/// every non-signature artifact carries its detached `.asc`, and no
/// signature is stray. The read side
/// (`bin/caller/hosted_verify.rs::signature_coverage_mismatches`)
/// re-derives the same judgments from the logged leaf; change both
/// together.
pub(crate) fn release_signature_coverage_errors(
    artifacts: &[ReleaseArtifactRecord],
) -> Vec<String> {
    let mut errors = Vec::new();
    if !artifacts
        .iter()
        .any(|artifact| artifact.name == RELEASE_SIGNING_KEY_ASSET)
    {
        errors.push(format!(
            "artifacts must include the public signing key {RELEASE_SIGNING_KEY_ASSET}"
        ));
    }
    for artifact in artifacts {
        if let Some(base) = artifact.name.strip_suffix(".asc") {
            if artifact.name != RELEASE_SIGNING_KEY_ASSET
                && !artifacts.iter().any(|candidate| candidate.name == base)
            {
                errors.push(format!(
                    "{}: detached signature without its artifact",
                    artifact.name
                ));
            }
        } else if !artifacts
            .iter()
            .any(|candidate| candidate.name == format!("{}.asc", artifact.name))
        {
            errors.push(format!(
                "{}: artifact without a detached .asc signature",
                artifact.name
            ));
        }
    }
    errors
}

/// One released artifact: the GitHub release asset's file name, the
/// lowercase-hex sha256 of its exact bytes, and its size in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReleaseArtifactRecord {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

/// Canonical release-manifest hash: sha256 (lowercase hex) over
///
/// ```text
/// intendant-release-manifest-v1\n
/// {tag}\n
/// {name}\t{sha256}\t{size}\n      (per artifact, sorted by name, byte order)
/// ```
///
/// The artifact-manifest discipline: independent of JSON serialization
/// so external monitors can recompute it from any faithful copy.
/// REPLICATED in `bin/caller/hosted_verify.rs`; golden tests twin the
/// two implementations.
pub(crate) fn release_manifest_hash_hex(tag: &str, artifacts: &[ReleaseArtifactRecord]) -> String {
    let mut canonical = String::from("intendant-release-manifest-v1\n");
    canonical.push_str(tag);
    canonical.push('\n');
    for artifact in artifacts {
        canonical.push_str(&artifact.name);
        canonical.push('\t');
        canonical.push_str(&artifact.sha256);
        canonical.push('\t');
        canonical.push_str(&artifact.size.to_string());
        canonical.push('\n');
    }
    sha256_hex(canonical.as_bytes())
}

/// Bearer gate for release-manifest submission. Mirrors
/// `require_admin_auth`'s stance: an unset token must not mean an open
/// submission endpoint, so unconfigured → 503, wrong/missing → 401.
/// Pure over the configured value so tests need no `AppState`.
pub(crate) fn check_release_token(configured: Option<&str>, headers: &HeaderMap) -> ApiResult<()> {
    let Some(token) = configured.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "release submission requires the service to be started with --release-token",
        ));
    };
    let expected = format!("Bearer {token}");
    if headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        == Some(expected.as_str())
    {
        Ok(())
    } else {
        Err(ApiError::unauthorized(
            "missing or invalid release bearer token",
        ))
    }
}

/// A validated, canonicalized (name-sorted) release manifest as it will
/// be committed to the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedReleaseManifest {
    pub tag: String,
    pub version: String,
    pub platforms: Vec<String>,
    /// Sorted by name — the canonical order the hash covers.
    pub artifacts: Vec<ReleaseArtifactRecord>,
    pub manifest_hash: String,
    /// Primary fingerprint of the release signing key (uppercase hex).
    /// Bound by the log tree like `version`/`platforms`, deliberately
    /// outside the v1 canonical `manifest_hash` (which stays recomputable
    /// from any faithful `{tag, artifacts}` copy).
    pub pgp_fingerprint: String,
}

/// Tags, versions, platform labels, and artifact names share one strict
/// vocabulary: ASCII alphanumerics plus `. _ - +`, no leading `-`/`.`.
/// Every value the pipeline actually submits fits; nothing that could
/// smuggle a path, header, or control character does.
fn valid_release_component(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && !value.starts_with(['-', '.'])
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
}

fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// Shape-validate a submitted release manifest and canonicalize it
/// (artifacts name-sorted, manifest hash computed). Every rejection is
/// a message suitable for a 400 body.
pub(crate) fn validate_release_manifest(
    body: &serde_json::Value,
) -> Result<ValidatedReleaseManifest, String> {
    let tag = body
        .get("tag")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !valid_release_component(&tag, RELEASE_TAG_MAX) {
        return Err(
            "tag must be 1-100 chars of [A-Za-z0-9._+-], not starting with '-' or '.'".to_string(),
        );
    }
    let version = body
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !valid_release_component(&version, RELEASE_TAG_MAX) {
        return Err("version must be 1-100 chars of [A-Za-z0-9._+-]".to_string());
    }
    let platforms: Vec<String> = body
        .get("platforms")
        .and_then(|v| v.as_array())
        .ok_or("platforms must be an array of target labels")?
        .iter()
        .map(|entry| {
            let platform = entry.as_str().unwrap_or("").trim().to_string();
            if valid_release_component(&platform, RELEASE_TAG_MAX) {
                Ok(platform)
            } else {
                Err(format!("invalid platform label {entry}"))
            }
        })
        .collect::<Result<_, String>>()?;
    if platforms.is_empty() || platforms.len() > RELEASE_PLATFORM_LIMIT {
        return Err(format!(
            "platforms must name 1-{RELEASE_PLATFORM_LIMIT} targets"
        ));
    }
    let mut artifacts: Vec<ReleaseArtifactRecord> =
        body.get("artifacts")
            .and_then(|v| v.as_array())
            .ok_or("artifacts must be an array")?
            .iter()
            .map(|entry| {
                let name = entry
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !valid_release_component(&name, RELEASE_ARTIFACT_NAME_MAX) {
                    return Err(format!("invalid artifact name {:?}", name));
                }
                let sha256 = entry
                    .get("sha256")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !valid_sha256_hex(&sha256) {
                    return Err(format!(
                        "artifact {name}: sha256 must be 64 lowercase hex chars"
                    ));
                }
                let size = entry.get("size").and_then(|v| v.as_u64()).ok_or_else(|| {
                    format!("artifact {name}: size must be a non-negative integer")
                })?;
                Ok(ReleaseArtifactRecord { name, sha256, size })
            })
            .collect::<Result<_, String>>()?;
    if artifacts.is_empty() || artifacts.len() > RELEASE_ARTIFACT_LIMIT {
        return Err(format!(
            "artifacts must list 1-{RELEASE_ARTIFACT_LIMIT} files"
        ));
    }
    artifacts.sort_by(|a, b| a.name.cmp(&b.name));
    if artifacts
        .windows(2)
        .any(|pair| pair[0].name == pair[1].name)
    {
        return Err("artifact names must be unique".to_string());
    }
    let pgp_fingerprint = body
        .get("pgp_fingerprint")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !valid_pgp_fingerprint(&pgp_fingerprint) {
        return Err(
            "pgp_fingerprint must be the release signing key's primary fingerprint: 40 or 64 \
             uppercase hex chars"
                .to_string(),
        );
    }
    let coverage_errors = release_signature_coverage_errors(&artifacts);
    if !coverage_errors.is_empty() {
        return Err(format!(
            "unsigned or stray release artifacts: {}",
            coverage_errors.join("; ")
        ));
    }
    let manifest_hash = release_manifest_hash_hex(&tag, &artifacts);
    Ok(ValidatedReleaseManifest {
        tag,
        version,
        platforms,
        artifacts,
        manifest_hash,
        pgp_fingerprint,
    })
}

/// Where a submission landed: a fresh log entry, or the index of the
/// identical one already there (re-runs of the pipeline are idempotent).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReleaseRecordOutcome {
    Logged { index: usize },
    Duplicate { index: usize },
}

/// Append a `release_manifest` entry unless the latest entry for this
/// tag already carries the same manifest hash. A CHANGED manifest for a
/// tag is deliberately appended, not rejected: republished artifacts are
/// exactly the history the log exists to evidence. The caller persists.
pub(crate) fn record_release_manifest(
    store: &mut Store,
    manifest: &ValidatedReleaseManifest,
) -> ReleaseRecordOutcome {
    let existing = store
        .log_entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, entry)| {
            entry.kind == RELEASE_MANIFEST_KIND
                && serde_json::from_str::<serde_json::Value>(&entry.leaf_json)
                    .ok()
                    .and_then(|leaf| leaf.get("tag").and_then(|t| t.as_str()).map(str::to_string))
                    .as_deref()
                    == Some(manifest.tag.as_str())
        });
    if let Some((index, entry)) = existing {
        let same_hash = serde_json::from_str::<serde_json::Value>(&entry.leaf_json)
            .ok()
            .and_then(|leaf| {
                leaf.get("manifest_hash")
                    .and_then(|h| h.as_str())
                    .map(str::to_string)
            })
            .as_deref()
            == Some(manifest.manifest_hash.as_str());
        if same_hash {
            return ReleaseRecordOutcome::Duplicate { index };
        }
    }
    append_log_entry(
        store,
        RELEASE_MANIFEST_KIND,
        json!({
            "tag": manifest.tag,
            "version": manifest.version,
            "platforms": manifest.platforms,
            "manifest_hash": manifest.manifest_hash,
            "pgp_fingerprint": manifest.pgp_fingerprint,
            "artifacts": manifest.artifacts,
        }),
    );
    ReleaseRecordOutcome::Logged {
        index: store.log_entries.len() - 1,
    }
}

/// `POST /api/log/release-manifest` — the release pipeline commits what
/// it published. Token-authed (`check_release_token`), shape-validated,
/// size-bounded; the log stays public to READ.
pub(crate) async fn release_manifest_submit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "release_submit", 30, 60_000).await?;
    check_release_token(state.config.release_token.as_deref(), &headers)?;
    if serde_json::to_string(&body)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > MAX_RELEASE_MANIFEST_BYTES
    {
        return Err(ApiError::bad_request("release manifest is too large"));
    }
    let manifest = validate_release_manifest(&body).map_err(ApiError::bad_request)?;
    let mut store = state.store.lock().await;
    let (logged, index) = match record_release_manifest(&mut store, &manifest) {
        ReleaseRecordOutcome::Logged { index } => (true, index),
        ReleaseRecordOutcome::Duplicate { index } => (false, index),
    };
    if logged {
        persist_locked(&state, &store).await?;
        eprintln!(
            "[connect] release manifest logged: {} ({} artifacts, {})",
            manifest.tag,
            manifest.artifacts.len(),
            &manifest.manifest_hash[..12.min(manifest.manifest_hash.len())],
        );
    }
    Ok(orl_cors(
        Json(json!({
            "ok": true,
            "logged": logged,
            "index": index,
            "tag": manifest.tag,
            "manifest_hash": manifest.manifest_hash,
            "size": store.log_entries.len(),
        }))
        .into_response(),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseManifestQuery {
    #[serde(default)]
    tag: String,
}

/// `GET /api/log/release-manifest[?tag=<tag>]` — the latest release
/// manifest (for a tag, or overall) with everything an out-of-band
/// monitor needs in one response: the exact leaf bytes, its index, an
/// inclusion proof, and the signed tree head — all under one store lock
/// so they cohere (the `log_artifact_manifest` shape).
pub(crate) async fn log_release_manifest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ReleaseManifestQuery>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "log_read", 240, 60_000).await?;
    let tag = query.tag.trim();
    let store = state.store.lock().await;
    let found = store
        .log_entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, entry)| {
            if entry.kind != RELEASE_MANIFEST_KIND {
                return false;
            }
            if tag.is_empty() {
                return true;
            }
            serde_json::from_str::<serde_json::Value>(&entry.leaf_json)
                .ok()
                .and_then(|leaf| leaf.get("tag").and_then(|t| t.as_str()).map(str::to_string))
                .as_deref()
                == Some(tag)
        });
    let Some((index, entry)) = found else {
        return Ok(orl_cors(
            Json(json!({ "ok": true, "found": false })).into_response(),
        ));
    };
    let leaves = cached_log_leaves(&state, &store);
    let proof: Vec<String> = log_inclusion_proof(index, &leaves)
        .iter()
        .map(|hash| b64u(hash))
        .collect();
    Ok(orl_cors(
        Json(json!({
            "ok": true,
            "found": true,
            "index": index,
            "kind": entry.kind,
            "unix_ms": entry.unix_ms,
            "leaf_json": entry.leaf_json,
            "proof": proof,
            "sth": signed_tree_head_fields(&state, &store),
        }))
        .into_response(),
    ))
}

/// The exact byte string an org root signs over its revocation list —
/// mirrors `access::org::orl_signing_payload` in the daemon. Stable
/// protocol, replicated rather than shared: this binary interprets the
/// list only enough to keep the bulletin board clean.
pub(crate) fn orl_signing_payload(list: &serde_json::Value) -> Option<Vec<u8>> {
    let org = list.get("org")?;
    let join = |key: &str| -> Option<String> {
        Some(
            list.get(key)?
                .as_array()?
                .iter()
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
                .join(","),
        )
    };
    Some(
        format!(
            "intendant-org-orl-v1\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            org.get("handle")?.as_str()?,
            org.get("root_key")?.as_str()?,
            list.get("seq")?.as_u64()?,
            join("revoked_grant_ids")?,
            join("revoked_subjects")?,
            join("revoked_issuer_keys")?,
            list.get("issued_at_unix_ms")?.as_u64()?,
        )
        .into_bytes(),
    )
}

/// These two endpoints are cross-origin public by design: anchor-served
/// dashboards publish and fetch lists here, and the payloads carry their
/// own authority (a root signature) or none (a lookup of public data).
pub(crate) fn orl_cors(response: Response) -> Response {
    let mut response = response;
    response.headers_mut().insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
        axum::http::HeaderValue::from_static("*"),
    );
    response
}

pub(crate) async fn orl_preflight() -> Response {
    let mut response = axum::http::StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
        axum::http::HeaderValue::from_static("*"),
    );
    headers.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_METHODS,
        axum::http::HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_HEADERS,
        axum::http::HeaderValue::from_static("content-type"),
    );
    response
}

pub(crate) const MAX_ORL_BULLETIN_BYTES: usize = 64 * 1024;

/// Upper bound on distinct (handle, root key) records on the bulletin
/// board. Publishes are self-certified (any fresh key can mint a new
/// pair), so without a count bound the board — rewritten in full with the
/// rest of the store on every persist — could grow without limit. A
/// legitimate org occupies one record, updated in place: new pairs are
/// refused once the board is full, updates always pass.
pub(crate) const MAX_ORL_BULLETINS: usize = 1024;

/// New (handle, root key) pairs accepted per observed source per hour.
/// Creating an org root is a rare ceremony, so this is generous headroom;
/// the budget slows board-fill and bounds the signature-verification CPU
/// spent on never-seen pairs, while updates from known pairs never touch it.
const MAX_NEW_ORL_PAIRS_PER_HOUR: u32 = 10;

/// Mirrors `access::org::valid_org_handle` in the daemon (replicated like
/// `orl_signing_payload`, and for the same reason): only a handle an org
/// root could actually be minted under is worth a bulletin slot.
pub(crate) fn valid_orl_handle(handle: &str) -> bool {
    (2..=40).contains(&handle.len())
        && handle
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !handle.starts_with('-')
        && !handle.ends_with('-')
}

pub(crate) async fn orl_publish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(list): Json<serde_json::Value>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "orl_publish", 30, 60_000).await?;
    if serde_json::to_string(&list)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > MAX_ORL_BULLETIN_BYTES
    {
        return Err(ApiError::bad_request("revocation list is too large"));
    }
    if list.get("v").and_then(|v| v.as_u64()) != Some(1)
        || list.get("kind").and_then(|v| v.as_str()) != Some("org-revocations")
    {
        return Err(ApiError::bad_request("not an org revocation list"));
    }
    let handle = list
        .pointer("/org/handle")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let root_key = list
        .pointer("/org/root_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let seq = list.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
    if handle.is_empty() || root_key.is_empty() {
        return Err(ApiError::bad_request("missing org handle or root key"));
    }
    if !valid_orl_handle(&handle) {
        return Err(ApiError::bad_request(
            "org handle must be 2..=40 ASCII lowercase letters, digits, or '-', \
             with no leading or trailing '-'",
        ));
    }
    let known_pair = state
        .store
        .lock()
        .await
        .orl_bulletins
        .iter()
        .any(|b| b.handle == handle && b.root_key == root_key);
    if !known_pair {
        // Updates from an org already on the board must not spend the
        // creation budget. Never-seen pairs are separately bounded per
        // observed source, deliberately BEFORE signature verification: the
        // budget bounds verification CPU as well as record creation
        // (mirrors the daemon_register new-identity budget).
        check_rate_limit(
            &state,
            &headers,
            "orl_publish_new_org",
            MAX_NEW_ORL_PAIRS_PER_HOUR,
            60 * 60_000,
        )
        .await?;
    }
    let payload = orl_signing_payload(&list)
        .ok_or_else(|| ApiError::bad_request("malformed revocation list"))?;
    let key = b64u_decode(&root_key).map_err(|_| ApiError::bad_request("invalid root key"))?;
    let sig = b64u_decode(
        list.get("sig")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim(),
    )
    .map_err(|_| ApiError::bad_request("invalid signature encoding"))?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key)
        .verify(&payload, &sig)
        .map_err(|_| ApiError::bad_request("signature verification failed"))?;

    let mut store = state.store.lock().await;
    let now = now_unix_ms();
    let stored = if let Some(existing) = store
        .orl_bulletins
        .iter_mut()
        .find(|b| b.handle == handle && b.root_key == root_key)
    {
        if seq < existing.seq {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!(
                    "stale list: seq {seq} was already superseded by {}",
                    existing.seq
                ),
            ));
        }
        let changed = seq > existing.seq;
        if changed {
            existing.seq = seq;
            existing.list = list;
            existing.updated_unix_ms = now;
        }
        changed
    } else {
        // Never-seen pair: bound the board. Checked under the same lock as
        // the push (the pre-verification probe above only routes the
        // creation budget), so concurrent first publishes cannot overshoot.
        if store.orl_bulletins.len() >= MAX_ORL_BULLETINS {
            return Err(ApiError::too_many_requests(
                "org revocation bulletin capacity is full",
            ));
        }
        store.orl_bulletins.push(OrlBulletinRecord {
            handle: handle.clone(),
            root_key: root_key.clone(),
            seq,
            list,
            updated_unix_ms: now,
        });
        true
    };
    if stored {
        append_log_entry(
            &mut store,
            "org_orl_published",
            json!({ "handle": handle, "root_key": root_key, "seq": seq }),
        );
        persist_locked(&state, &store).await?;
    }
    Ok(orl_cors(
        Json(json!({ "ok": true, "stored": stored, "seq": seq })).into_response(),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct OrlFetchQuery {
    #[serde(default)]
    handle: String,
    #[serde(default)]
    root_key: String,
}

pub(crate) async fn orl_fetch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<OrlFetchQuery>,
) -> ApiResult<Response> {
    check_rate_limit(&state, &headers, "orl_fetch", 240, 60_000).await?;
    let handle = query.handle.trim();
    let root_key = query.root_key.trim();
    if handle.is_empty() || root_key.is_empty() {
        return Err(ApiError::bad_request("handle and root_key are required"));
    }
    let store = state.store.lock().await;
    let Some(record) = store
        .orl_bulletins
        .iter()
        .find(|b| b.handle == handle && b.root_key == root_key)
    else {
        return Err(ApiError::not_found(
            "no revocation list published for that org",
        ));
    };
    Ok(orl_cors(
        Json(json!({
            "ok": true,
            "seq": record.seq,
            "updated_unix_ms": record.updated_unix_ms,
            "orl": record.list,
        }))
        .into_response(),
    ))
}
