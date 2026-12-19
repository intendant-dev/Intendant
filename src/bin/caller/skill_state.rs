//! Per-skill enable state (skills/plugins unification S3): the
//! daemon-owned disabled-set the materialization sweep applies over both
//! discovery roots (`~/.agents/skills` for native discovery,
//! `~/.claude/skills` for the Claude Code bridge).
//!
//! One small versioned JSON file `<state_root>/skills/state.json`,
//! mirroring the plugin enable-state discipline
//! ([`crate::plugin_registry`]): loads are tolerant (missing/corrupt/
//! foreign version ⇒ empty — the shipped default is every builtin
//! active), writes are private (0600) and atomic, and both entries and
//! top-level fields this binary does not recognize are preserved across
//! rewrites, so an older daemon never disarms a newer one's records.
//!
//! The same file carries the USER SKILL REGISTRY (S4): one
//! [`UserSkillRecord`] per dashboard-added skill — name, the add's
//! gate-resolved attribution, and the sha256 of the accepted bytes. The
//! record is the provenance seal over the library copy
//! ([`crate::user_skills`] owns the files); the library materializes only
//! bytes the registry attests.
//!
//! …and the USER TEMPLATE REGISTRY (S5): the same record shape
//! ([`UserTemplateRecord`] = [`UserSkillRecord`]), one per
//! dashboard-added automation definition under
//! `<state_root>/automations/<name>/SKILL.md` ([`crate::user_templates`]
//! owns the files). Templates have no enable state and no
//! materialization — a definition does nothing until stamped — so the
//! record carries provenance only: the add's attribution and the sha256
//! seal the definition catalog renders and the remove lane targets. A
//! personal definition WITHOUT a record (hand-placed in the library) is
//! owner-managed exactly like an unmarked skill directory: the dashboard
//! lanes never touch it.
//!
//! **The set outranks the sweep.** Every sweep call site derives its
//! desired set through [`disabled_skill_names`], so rebuilds, daemon
//! restarts, plugin refreshes, and re-materializations all re-apply the
//! set — a disabled skill can never silently resurrect
//! (`crate::skill_install` subtracts it on every pass).
//!
//! **Per-kind law** (the intake's gesture table): builtin skills disable
//! via this set — the bytes stay in the binary, deactivate is the honest
//! verb; user skills disable via the same set and re-enable re-verifies
//! the library bytes against the recorded sha256 (drift refuses, named);
//! plugin-materialized skills are managed ONLY by their plugin's toggle
//! (one authority, no second switch) and are never in this set; unknown
//! names refuse. One classification ([`skill_lifecycle_with`]) drives
//! both the catalog row's toggle availability and the mutation gate, so
//! the two can never skew.
//!
//! Each disabled entry records the flip's gate-resolved attribution
//! (principal + actor kind + timestamp) in the skills plane's own
//! versioned record shape — mapped from
//! [`crate::access::actor::ActorBinding`] at the authenticated edge,
//! never serde of the seam type, never request-body claims.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const STATE_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct SkillsStateFile {
    version: u32,
    #[serde(default)]
    disabled: BTreeMap<String, DisabledRecord>,
    /// The user-skill registry (S4): one record per dashboard-added
    /// skill. Elements are objects within state v1; unknown fields inside
    /// a record ride its own `foreign` map.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    user: Vec<UserSkillRecord>,
    /// The user-template registry (S5): one record per dashboard-added
    /// automation definition, same element shape as `user`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    templates: Vec<UserTemplateRecord>,
    /// Top-level fields a newer binary owns — carried through rewrites
    /// verbatim.
    #[serde(flatten)]
    foreign: serde_json::Map<String, serde_json::Value>,
}

/// A gate-resolved attribution stamp: who performed one authority-bearing
/// act on this plane, mapped at the authenticated edge. Records the
/// disabling flip on `disabled` entries and the add on
/// [`UserSkillRecord::added_by`]. All fields optional by design —
/// attribution must never block the act — and unknown fields from newer
/// binaries ride `foreign`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct DisabledRecord {
    /// The IAM principal exactly as the gate named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) principal: Option<String>,
    /// Actor class (`dashboard`, `local_process`, `peer`, …) so the row
    /// can say "by you" without parsing principal ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
    /// Flip time, unix ms.
    #[serde(default)]
    pub(crate) at_ms: u64,
    /// Record fields a newer binary owns — preserved verbatim.
    #[serde(flatten)]
    pub(crate) foreign: serde_json::Map<String, serde_json::Value>,
}

impl DisabledRecord {
    /// Map the shared actor seam into the skills plane's own record shape
    /// at the authenticated edge (the `AgendaActor::from_binding`
    /// discipline transplanted).
    pub(crate) fn from_actor(binding: &crate::access::actor::ActorBinding, at_ms: u64) -> Self {
        let kind = (binding.kind != crate::access::actor::ActorKind::Unattributed)
            .then(|| binding.kind.as_str().to_string());
        Self {
            principal: binding.principal_id.clone(),
            kind,
            at_ms,
            foreign: serde_json::Map::new(),
        }
    }
}

/// One dashboard-added user skill's registry record (S4): the name, the
/// add's gate-resolved attribution, and the sha256 (lowercase hex) of the
/// accepted SKILL.md bytes. The record attests the library copy under
/// `<state_root>/skills/<name>/SKILL.md` ([`crate::user_skills`]) — the
/// installer materializes only bytes whose hash matches, and re-enable
/// re-verifies (ruling R3). Every field is defaulted so any v1 object
/// element parses; unknown fields ride `foreign` verbatim.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct UserSkillRecord {
    #[serde(default)]
    pub(crate) name: String,
    /// The add's gate-resolved attribution stamp — the same shape the
    /// disabling flip records, mapped at the authenticated edge.
    #[serde(default)]
    pub(crate) added_by: DisabledRecord,
    /// sha256 (lowercase hex) of the accepted SKILL.md bytes.
    #[serde(default)]
    pub(crate) sha256: String,
    /// Record fields a newer binary owns — preserved verbatim.
    #[serde(flatten)]
    pub(crate) foreign: serde_json::Map<String, serde_json::Value>,
}

/// One dashboard-added automation definition's registry record (S5):
/// deliberately the SAME shape as the skill family — name, gate-resolved
/// attribution, sha256 seal over the accepted bytes — persisted under the
/// `templates` key of the same state file. The alias names the family at
/// call sites; the shape is shared by design (intake S5: reuse S4's
/// record shape, extend-don't-fork).
pub(crate) type UserTemplateRecord = UserSkillRecord;

/// `<state_root>/skills/state.json`.
pub(crate) fn skills_state_path_in(state_root: &Path) -> PathBuf {
    state_root.join("skills").join("state.json")
}

/// Tolerant load: missing, unreadable, corrupt, or foreign-version state
/// reads as the shipped default — nothing disabled (ruling R4).
fn load_state_in(state_root: &Path) -> SkillsStateFile {
    let raw = match std::fs::read(skills_state_path_in(state_root)) {
        Ok(raw) => raw,
        Err(_) => return SkillsStateFile::default(),
    };
    match serde_json::from_slice::<SkillsStateFile>(&raw) {
        Ok(state) if state.version == STATE_VERSION => state,
        _ => SkillsStateFile::default(),
    }
}

/// The persisted disabled-set with each entry's attribution — including
/// names this binary does not ship (a newer daemon's entries survive).
pub(crate) fn disabled_skills_in(state_root: &Path) -> BTreeMap<String, DisabledRecord> {
    load_state_in(state_root).disabled
}

/// Just the disabled names, for the installer's desired-set subtraction.
pub(crate) fn disabled_skill_names_in(state_root: &Path) -> BTreeSet<String> {
    disabled_skills_in(state_root).into_keys().collect()
}

/// [`disabled_skill_names_in`] against the daemon's own state root — the
/// read every sweep call site goes through (the set outranks the sweep).
pub(crate) fn disabled_skill_names() -> BTreeSet<String> {
    disabled_skill_names_in(&intendant_core::state_paths::intendant_home())
}

/// The user-skill registry records, in file order. Records without a name
/// (a defaulted parse of some malformed element) are invisible: nothing
/// can address, materialize, or remove them, so they simply ride the file
/// like any other foreign payload.
pub(crate) fn user_skill_records_in(state_root: &Path) -> Vec<UserSkillRecord> {
    load_state_in(state_root)
        .user
        .into_iter()
        .filter(|record| !record.name.is_empty())
        .collect()
}

/// Insert one user-skill record (replacing any same-name record in
/// place). The dumb writer: collision policy lives with the add
/// validation in [`crate::user_skills`].
pub(crate) fn upsert_user_skill_record_in(
    state_root: &Path,
    record: UserSkillRecord,
) -> Result<(), String> {
    let mut state = load_state_in(state_root);
    match state.user.iter_mut().find(|have| have.name == record.name) {
        Some(have) => *have = record,
        None => state.user.push(record),
    }
    persist_state_in(state_root, &mut state)
}

/// Remove one user-skill record. Returns whether a record was removed;
/// a miss writes nothing.
pub(crate) fn remove_user_skill_record_in(state_root: &Path, name: &str) -> Result<bool, String> {
    let mut state = load_state_in(state_root);
    let before = state.user.len();
    state.user.retain(|record| record.name != name);
    if state.user.len() == before {
        return Ok(false);
    }
    persist_state_in(state_root, &mut state)?;
    Ok(true)
}

/// The user-template registry records, in file order — the S5 family's
/// twin of [`user_skill_records_in`], with the same nameless-element
/// tolerance.
pub(crate) fn user_template_records_in(state_root: &Path) -> Vec<UserTemplateRecord> {
    load_state_in(state_root)
        .templates
        .into_iter()
        .filter(|record| !record.name.is_empty())
        .collect()
}

/// Insert one user-template record (replacing any same-name record in
/// place). The dumb writer: collision policy lives with the add
/// validation in [`crate::user_templates`].
pub(crate) fn upsert_user_template_record_in(
    state_root: &Path,
    record: UserTemplateRecord,
) -> Result<(), String> {
    let mut state = load_state_in(state_root);
    match state
        .templates
        .iter_mut()
        .find(|have| have.name == record.name)
    {
        Some(have) => *have = record,
        None => state.templates.push(record),
    }
    persist_state_in(state_root, &mut state)
}

/// Remove one user-template record. Returns whether a record was
/// removed; a miss writes nothing.
pub(crate) fn remove_user_template_record_in(
    state_root: &Path,
    name: &str,
) -> Result<bool, String> {
    let mut state = load_state_in(state_root);
    let before = state.templates.len();
    state.templates.retain(|record| record.name != name);
    if state.templates.len() == before {
        return Ok(false);
    }
    persist_state_in(state_root, &mut state)?;
    Ok(true)
}

/// Atomic private rewrite of the state file (tmp + rename, 0600). Foreign
/// entries, record fields, and top-level fields all survive by
/// construction — they were loaded into the same structures being
/// serialized.
fn persist_state_in(state_root: &Path, state: &mut SkillsStateFile) -> Result<(), String> {
    state.version = STATE_VERSION;
    let path = skills_state_path_in(state_root);
    let parent = path
        .parent()
        .ok_or_else(|| "skills state path has no parent".to_string())?;
    intendant_core::state_paths::create_private_dir_all(parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|error| format!("encode skills state: {error}"))?;
    let tmp = path.with_extension("json.tmp");
    intendant_core::state_paths::write_private_file(&tmp, &bytes)
        .map_err(|error| format!("write {}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|error| format!("rename {}: {error}", path.display()))
}

// ── Per-kind classification (one authority for row + mutation) ──────────────

/// Which lifecycle door manages one skill name. Derived from the shipped
/// registries plus the user-skill registry; the catalog row's toggle
/// availability and the mutation gate both read THIS, so they cannot
/// skew. Shipped names win: a user record shadowed by a later-shipping
/// builtin or plugin payload classifies as the shipped kind (the shipped
/// row is THE row; the orphaned record stays removable through
/// [`crate::user_skills::remove_user_skill_in`], which targets records).
pub(crate) enum SkillLifecycle {
    /// A builtin: deactivate/re-enable via the persisted disabled-set.
    Builtin(&'static crate::builtin_skills::BuiltinSkill),
    /// A bundled plugin's payload: its lifecycle IS the plugin's toggle.
    PluginManaged(&'static crate::plugin_registry::BundledPlugin),
    /// A dashboard-added user skill: toggle via the same disabled-set
    /// (re-enable re-verifies the library), removable.
    User(UserSkillRecord),
    /// Not a name the registries know.
    Unknown,
}

/// Classify against the shipped registries plus the given user records
/// (pure — no I/O; callers load the records once per pass).
pub(crate) fn skill_lifecycle_with(name: &str, user: &[UserSkillRecord]) -> SkillLifecycle {
    if let Some(skill) = crate::builtin_skills::BUILTIN_SKILLS
        .iter()
        .find(|skill| skill.name == name)
    {
        return SkillLifecycle::Builtin(skill);
    }
    for plugin in crate::plugin_registry::BUNDLED_PLUGINS {
        if plugin.skills.iter().any(|skill| skill.name == name) {
            return SkillLifecycle::PluginManaged(plugin);
        }
    }
    if let Some(record) = user.iter().find(|record| record.name == name) {
        return SkillLifecycle::User(record.clone());
    }
    SkillLifecycle::Unknown
}

/// [`skill_lifecycle_with`] loading the user registry from one state
/// root.
pub(crate) fn skill_lifecycle_in(state_root: &Path, name: &str) -> SkillLifecycle {
    skill_lifecycle_with(name, &user_skill_records_in(state_root))
}

/// The catalog row's `lifecycle` body, derived from
/// [`skill_lifecycle_with`] plus the persisted set. `control` names the
/// door: `"toggle"` rows are flippable here (with `enabled` + the
/// disabling attribution when off); user rows additionally carry
/// `removable: true` (the daemon declaring the remove door), the add's
/// gate-resolved attribution, and the recorded sha256 (ruling R3);
/// `"plugin"` rows carry their managing plugin — the one authority, no
/// second switch. The frontend renders this verbatim and holds no kind
/// vocabulary of its own.
pub(crate) fn skill_lifecycle_json(
    name: &str,
    disabled: &BTreeMap<String, DisabledRecord>,
    user: &[UserSkillRecord],
) -> serde_json::Value {
    match skill_lifecycle_with(name, user) {
        SkillLifecycle::Builtin(_) => match disabled.get(name) {
            None => serde_json::json!({ "control": "toggle", "enabled": true }),
            Some(record) => serde_json::json!({
                "control": "toggle",
                "enabled": false,
                "disabled_by": serde_json::to_value(record).unwrap_or_default(),
            }),
        },
        SkillLifecycle::User(record) => {
            let mut body = serde_json::json!({
                "control": "toggle",
                "removable": true,
                "added_by": serde_json::to_value(&record.added_by).unwrap_or_default(),
                "sha256": record.sha256,
            });
            match disabled.get(name) {
                None => body["enabled"] = serde_json::json!(true),
                Some(flip) => {
                    body["enabled"] = serde_json::json!(false);
                    body["disabled_by"] = serde_json::to_value(flip).unwrap_or_default();
                }
            }
            body
        }
        SkillLifecycle::PluginManaged(plugin) => serde_json::json!({
            "control": "plugin",
            "plugin_id": plugin.id,
            "plugin_display_name": plugin.display_name,
        }),
        SkillLifecycle::Unknown => serde_json::json!({ "control": "unknown" }),
    }
}

// ── The mutation (refusals named per kind) ──────────────────────────────────

/// A refused or failed toggle. Refusal text is composed here — beside the
/// classification — so the per-kind shapes are pinned in one place.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SkillToggleRefusal {
    /// The row's lifecycle door is its plugin's toggle (intake §2b /
    /// ruling H5: the refusal NAMES the managing plugin).
    PluginManaged { message: String },
    /// Not a name the registries know.
    UnknownSkill { message: String },
    /// Re-enable of a user skill whose library copy no longer matches the
    /// recorded sha256 (§3b: the named stale refusal; the door is remove
    /// and re-add — the daemon never re-teaches unattested bytes).
    UserLibraryStale { message: String },
    /// State write failure.
    Io { message: String },
}

impl SkillToggleRefusal {
    fn plugin_managed(plugin: &'static crate::plugin_registry::BundledPlugin) -> Self {
        Self::PluginManaged {
            message: format!(
                "a plugin-materialized skill is managed by its plugin — toggle '{}' ({})",
                plugin.id, plugin.display_name
            ),
        }
    }

    fn unknown(name: &str) -> Self {
        Self::UnknownSkill {
            message: format!(
                "unknown skill '{name}' — not a builtin, bundled plugin payload, or user-added skill"
            ),
        }
    }

    pub(crate) fn io(message: impl Into<String>) -> Self {
        Self::Io {
            message: message.into(),
        }
    }

    pub(crate) fn http_status(&self) -> u16 {
        match self {
            Self::PluginManaged { .. } | Self::UserLibraryStale { .. } => 409,
            Self::UnknownSkill { .. } => 404,
            Self::Io { .. } => 500,
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::PluginManaged { message }
            | Self::UnknownSkill { message }
            | Self::UserLibraryStale { message }
            | Self::Io { message } => message,
        }
    }
}

/// Flip one skill's enable state in the persisted set. Idempotent: a
/// no-change flip writes nothing (a repeat disable keeps the ORIGINAL
/// attribution — the record is who disabled it, not who last asked).
/// Re-enabling a user skill first re-verifies the library bytes against
/// the record's sha256 (ruling R3) and refuses named on drift. Foreign
/// entries and top-level fields survive the rewrite; the write is private
/// (0600) and atomic (tmp + rename). Callers reconcile the installed
/// roots after a successful flip.
pub(crate) fn set_skill_enabled_in(
    state_root: &Path,
    name: &str,
    enabled: bool,
    record: DisabledRecord,
) -> Result<(), SkillToggleRefusal> {
    let mut state = load_state_in(state_root);
    match skill_lifecycle_with(name, &state.user) {
        SkillLifecycle::Builtin(_) => {}
        SkillLifecycle::User(user_record) => {
            if enabled {
                if let Err(issue) =
                    crate::user_skills::verify_user_library_in(state_root, &user_record)
                {
                    return Err(SkillToggleRefusal::UserLibraryStale {
                        message: format!(
                            "user skill '{name}' cannot be re-enabled: its library copy is \
                             {issue} — remove the skill and add it again"
                        ),
                    });
                }
            }
        }
        SkillLifecycle::PluginManaged(plugin) => {
            return Err(SkillToggleRefusal::plugin_managed(plugin))
        }
        SkillLifecycle::Unknown => return Err(SkillToggleRefusal::unknown(name)),
    }
    let changed = if enabled {
        state.disabled.remove(name).is_some()
    } else if state.disabled.contains_key(name) {
        false
    } else {
        state.disabled.insert(name.to_string(), record);
        true
    };
    if !changed {
        return Ok(());
    }
    persist_state_in(state_root, &mut state).map_err(SkillToggleRefusal::io)
}

/// [`set_skill_enabled_in`] against the daemon's own state root.
pub(crate) fn set_skill_enabled(
    name: &str,
    enabled: bool,
    record: DisabledRecord,
) -> Result<(), SkillToggleRefusal> {
    set_skill_enabled_in(
        &intendant_core::state_paths::intendant_home(),
        name,
        enabled,
        record,
    )
}
