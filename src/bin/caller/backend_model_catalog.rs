//! Daemon-side per-backend model catalogs learned from live backend runs
//! (card 01KZR0QP9A — the stale-model-catalog session-death class).
//!
//! The dashboard used to hardcode each backend's model vocabulary in the
//! SPA. When a backend's real vocabulary moved (Kimi 0.34 refuses model ids
//! its older builds shipped with, and a fresh install starts with an empty
//! configured-model list), a picker built from that mirror produced launches
//! that spawned and then died on the backend's "model not configured"
//! refusal. This module is the daemon's single source of model-vocabulary
//! truth for backends whose catalog can only be learned from their own
//! running harness:
//!
//! - **Capture**: an adapter that reaches its backend's catalog service
//!   records what the backend actually reported (the Kimi adapter records
//!   `modelResolver.listModels` at every successful spawn). Nothing is ever
//!   fabricated — an empty list is a legitimate catalog (a fresh Kimi
//!   install has no configured models).
//! - **Serve**: the `/api/external-agents` availability rows carry the
//!   stored catalog (`models` + provenance) when one is known, and an
//!   honest `models: null` + `models_reason` when it is not; every SPA
//!   model picker derives from that payload ("derive, don't mirror").
//! - **Validate**: the session-launch path refuses a model pin that a
//!   KNOWN catalog does not contain — before any session spawns — naming
//!   what is available. An unknown catalog never refuses (and never
//!   invents); the adapter's mid-launch degrade covers that path.
//!
//! Storage is `<state root>/external-agents/model-catalogs.json` plus a
//! process-wide cache keyed by state root (a real daemon has exactly one;
//! tests inject tempdir roots — the hermeticity convention).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Backends whose model catalog this daemon can learn (and therefore serve
/// and validate). Only these ids get a `models`/`models_reason` field on
/// their availability row — advertising an always-null catalog for a
/// backend the daemon never captures would misread as "a run will fill
/// this in".
pub(crate) const CATALOG_CAPABLE_BACKEND_IDS: &[&str] = &["kimi"];

/// One compiled-baseline model suggestion: an alias the backend's current
/// public lineup is known to use, with a short human label. Suggestions are
/// picker vocabulary only — they are never recorded as observed catalog
/// truth, and a launch that pins one the install refuses degrades to the
/// backend default (the card-01KZR0QP9A mid-launch degrade).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompiledModelSuggestion {
    /// The exact alias the backend accepts as a model selection.
    pub(crate) id: &'static str,
    /// Short human label for pickers.
    pub(crate) label: &'static str,
}

/// Kimi's compiled baseline (card 01KZR67RHT): the managed `kimi-code`
/// lineup a signed-in install exposes, so a fresh install's picker offers
/// real choices instead of Default + Custom only. THE one declaration —
/// every serving surface and picker derives from it; update the lineup
/// here and the parity tests keep every consumer honest.
///
/// Provenance (validated live, kimi 0.34.0, 2026-08-11): Kimi resolves
/// model aliases strictly through `config.toml`'s `[models."<id>"]` tables
/// — `kimi login` populates the managed lineup ("Login will populate
/// managed Kimi provider and model entries" per the CLI's own materialized
/// config header), and `modelResolver.listModels` on a populated install
/// reports exactly these ids and display names. A pre-login install
/// refuses every alias form (code 50001), which the adapter's degrade-once
/// turns into a default-model launch with a visible note — so a stale or
/// premature suggestion can never kill a session. Order: the managed
/// default (`config.toml` `default_model`) first.
pub(crate) const KIMI_COMPILED_MODEL_SUGGESTIONS: &[CompiledModelSuggestion] = &[
    CompiledModelSuggestion {
        id: "kimi-code/k3",
        label: "K3",
    },
    CompiledModelSuggestion {
        id: "kimi-code/k3-256k",
        label: "K3-256k",
    },
    CompiledModelSuggestion {
        id: "kimi-code/kimi-for-coding",
        label: "K2.7 Coding",
    },
    CompiledModelSuggestion {
        id: "kimi-code/kimi-for-coding-highspeed",
        label: "K2.7 Coding Highspeed",
    },
];

/// The compiled baseline for one backend id (empty when none is vendored).
pub(crate) fn compiled_model_suggestions(backend_id: &str) -> &'static [CompiledModelSuggestion] {
    match backend_id {
        "kimi" => KIMI_COMPILED_MODEL_SUGGESTIONS,
        _ => &[],
    }
}

/// One model choice as the backend itself reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CatalogModel {
    /// The exact id the backend accepts as a model selection
    /// (e.g. Kimi's `kimi-code/k3`).
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_context_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) support_efforts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_effort: Option<String>,
}

/// One backend's stored catalog with capture provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BackendModelCatalog {
    pub(crate) models: Vec<CatalogModel>,
    /// The backend server version that reported this catalog, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) server_version: Option<String>,
    pub(crate) captured_at_epoch_secs: u64,
}

/// Disk format under `<state root>/external-agents/model-catalogs.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct CatalogFile {
    version: u32,
    #[serde(default)]
    backends: HashMap<String, BackendModelCatalog>,
}

const CATALOG_FILE_VERSION: u32 = 1;
const MAX_CATALOG_FILE_BYTES: u64 = 1024 * 1024;

fn catalog_path(state_root: &Path) -> PathBuf {
    state_root
        .join("external-agents")
        .join("model-catalogs.json")
}

/// Process-wide cache of loaded catalog files, keyed by state root so tests
/// with injected tempdir roots never observe each other or the live daemon.
fn store() -> &'static Mutex<HashMap<PathBuf, HashMap<String, BackendModelCatalog>>> {
    static STORE: OnceLock<Mutex<HashMap<PathBuf, HashMap<String, BackendModelCatalog>>>> =
        OnceLock::new();
    STORE.get_or_init(Default::default)
}

fn load_from_disk(state_root: &Path) -> HashMap<String, BackendModelCatalog> {
    let path = catalog_path(state_root);
    let oversized = std::fs::metadata(&path)
        .map(|meta| meta.len() > MAX_CATALOG_FILE_BYTES)
        .unwrap_or(false);
    if oversized {
        return HashMap::new();
    }
    // A missing or malformed file is honestly "no catalog known" — never a
    // fabricated list, and never a hard error on a serving path.
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CatalogFile>(&bytes).ok())
        .filter(|file| file.version == CATALOG_FILE_VERSION)
        .map(|file| file.backends)
        .unwrap_or_default()
}

fn with_loaded<R>(
    state_root: &Path,
    body: impl FnOnce(&mut HashMap<String, BackendModelCatalog>) -> R,
) -> R {
    let mut store = store().lock().expect("model catalog store poisoned");
    let entry = store
        .entry(state_root.to_path_buf())
        .or_insert_with(|| load_from_disk(state_root));
    body(entry)
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Record the catalog a live backend run reported. Returns `true` when the
/// stored catalog changed (new backend, different models, or a different
/// server version) — the signal serving layers use to re-broadcast.
/// Failures to persist are non-fatal: the in-memory catalog still serves
/// this daemon run, and the next capture retries the write.
pub(crate) fn record_backend_models(
    state_root: &Path,
    backend_id: &str,
    models: Vec<CatalogModel>,
    server_version: Option<String>,
) -> bool {
    record_backend_models_at(
        state_root,
        backend_id,
        models,
        server_version,
        now_epoch_secs(),
    )
}

pub(crate) fn record_backend_models_at(
    state_root: &Path,
    backend_id: &str,
    models: Vec<CatalogModel>,
    server_version: Option<String>,
    now_epoch_secs: u64,
) -> bool {
    with_loaded(state_root, |backends| {
        let unchanged = backends.get(backend_id).is_some_and(|existing| {
            existing.models == models && existing.server_version == server_version
        });
        if unchanged {
            return false;
        }
        backends.insert(
            backend_id.to_string(),
            BackendModelCatalog {
                models,
                server_version,
                captured_at_epoch_secs: now_epoch_secs,
            },
        );
        let file = CatalogFile {
            version: CATALOG_FILE_VERSION,
            backends: backends.clone(),
        };
        let path = catalog_path(state_root);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_vec_pretty(&file) {
            Ok(bytes) => {
                if let Err(error) = crate::file_watcher::atomic_write(&path, &bytes) {
                    eprintln!(
                        "[model-catalog] {backend_id} catalog was not persisted to {}: {error}",
                        path.display()
                    );
                }
            }
            Err(error) => {
                eprintln!("[model-catalog] {backend_id} catalog did not encode: {error}");
            }
        }
        true
    })
}

/// The stored catalog for one backend, if any run has ever reported one.
pub(crate) fn backend_catalog(state_root: &Path, backend_id: &str) -> Option<BackendModelCatalog> {
    with_loaded(state_root, |backends| backends.get(backend_id).cloned())
}

/// The availability-row projection: `(models value, reason-when-null)`.
///
/// `models` is `null` when no catalog was ever captured; the caller (which
/// knows `installed`) picks between the two honest reasons. When a catalog
/// exists — including a legitimately EMPTY one (fresh Kimi installs have no
/// configured models) — it is served with capture provenance.
pub(crate) fn row_models_json(
    state_root: &Path,
    backend_id: &str,
    installed: bool,
) -> (serde_json::Value, Option<&'static str>) {
    row_models_json_at(state_root, backend_id, installed, now_epoch_secs())
}

pub(crate) fn row_models_json_at(
    state_root: &Path,
    backend_id: &str,
    installed: bool,
    now_epoch_secs: u64,
) -> (serde_json::Value, Option<&'static str>) {
    match backend_catalog(state_root, backend_id) {
        Some(catalog) => {
            let value = serde_json::json!({
                "list": catalog.models,
                "server_version": catalog.server_version,
                "captured_secs_ago":
                    now_epoch_secs.saturating_sub(catalog.captured_at_epoch_secs),
            });
            (value, None)
        }
        None => {
            let reason = if installed {
                "no-run-observed"
            } else {
                "not-installed"
            };
            (serde_json::Value::Null, Some(reason))
        }
    }
}

/// The availability-row `compiled_suggestions` projection: the compiled
/// baseline minus every id the learned catalog already contains (a learned
/// catalog, once observed, overrides/extends the baseline — an id must
/// never be offered as both observed truth and unverified suggestion).
/// `None` for backends without a compiled baseline; `Some` — possibly an
/// empty array, when the learned catalog covers the whole baseline — keeps
/// the field shape stable for consumers.
pub(crate) fn row_compiled_suggestions_json(
    state_root: &Path,
    backend_id: &str,
) -> Option<serde_json::Value> {
    let compiled = compiled_model_suggestions(backend_id);
    if compiled.is_empty() {
        return None;
    }
    let learned = backend_catalog(state_root, backend_id)
        .map(|catalog| {
            catalog
                .models
                .iter()
                .map(|model| model.id.clone())
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();
    Some(serde_json::Value::Array(
        compiled
            .iter()
            .filter(|suggestion| !learned.contains(suggestion.id))
            .map(|suggestion| {
                serde_json::json!({
                    "id": suggestion.id,
                    "display_name": suggestion.label,
                })
            })
            .collect(),
    ))
}

/// Fingerprint of one backend's stored catalog for change detection on the
/// serving side (`None` = no catalog captured).
pub(crate) fn catalog_fingerprint(state_root: &Path, backend_id: &str) -> Option<u64> {
    backend_catalog(state_root, backend_id).map(|catalog| catalog.captured_at_epoch_secs)
}

/// Launch-gate verdict for a Kimi model pin: `Some(refusal message)` when
/// the daemon KNOWS Kimi's catalog and the pin is neither in it nor in the
/// compiled baseline. A compiled suggestion always passes — the pickers
/// offer it, so refusing it here would break the daemon's own offering;
/// it is unverified, and the adapter's mid-launch degrade covers a
/// harness refusal. An unknown catalog returns `None` — the daemon must
/// never refuse (or approve) from invented knowledge.
pub(crate) fn kimi_launch_model_refusal(state_root: &Path, model: &str) -> Option<String> {
    launch_model_refusal(
        backend_catalog(state_root, "kimi").as_ref(),
        KIMI_COMPILED_MODEL_SUGGESTIONS,
        "Kimi",
        model,
    )
}

fn launch_model_refusal(
    catalog: Option<&BackendModelCatalog>,
    compiled: &[CompiledModelSuggestion],
    backend_label: &str,
    model: &str,
) -> Option<String> {
    let catalog = catalog?;
    if catalog.models.iter().any(|entry| entry.id == model) {
        return None;
    }
    if compiled.iter().any(|suggestion| suggestion.id == model) {
        return None;
    }
    let provenance = match catalog.server_version.as_deref() {
        Some(version) => format!("{backend_label} {version} reported"),
        None => format!("the last {backend_label} run reported"),
    };
    if catalog.models.is_empty() {
        return Some(format!(
            "{backend_label} model \"{model}\" is not configured: {provenance} an empty \
             configured-model catalog (a fresh install has none). Launch without a model pin \
             to use the backend default, or configure models in {backend_label}'s config; \
             running any {backend_label} session refreshes this catalog."
        ));
    }
    let available = catalog
        .models
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "{backend_label} model \"{model}\" is not configured in this {backend_label} install. \
         {provenance} these models: {available}. Pick one of those, launch without a model pin \
         for the backend default, or update {backend_label}'s config (running any \
         {backend_label} session refreshes this catalog)."
    ))
}
