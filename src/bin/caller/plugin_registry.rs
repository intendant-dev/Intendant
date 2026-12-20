//! Bundled first-party plugin registry: descriptors, persisted enable
//! state, readiness, and the skill payloads a plugin materializes.
//!
//! A plugin here is a declarative bundle — a dashboard catalog card, agent
//! skill payloads, and a bounded readiness probe — not a runtime extension
//! system. The catalog UI is host-owned; plugins supply no code, hooks, or
//! frames. Payload bytes are embedded at compile time from `plugins/` (the
//! parity test pins them to the packages on disk), but unlike
//! [`crate::builtin_skills`], they are materialized into the global skill
//! roots only while their plugin is enabled AND its readiness probe
//! passes, and are swept again when either stops being true — a skill that
//! teaches a dead lane is worse than no skill.
//!
//! Enable state is one small versioned JSON file under the daemon state
//! root. Loads are tolerant (missing/corrupt/foreign version ⇒ default),
//! writes are private and atomic, and ids this binary does not recognize
//! are preserved across rewrites so an older daemon never disarms a newer
//! one's plugins.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::builtin_skills::BuiltinSkill;
use crate::cu_readiness::ReadinessLayer;

/// One bundled first-party plugin.
pub(crate) struct BundledPlugin {
    /// Stable id; equals the package directory name under `plugins/` and
    /// the `name` field of its `.codex-plugin/plugin.json`.
    pub(crate) id: &'static str,
    pub(crate) display_name: &'static str,
    /// One-paragraph catalog card summary.
    pub(crate) summary: &'static str,
    /// Skill payloads materialized while the plugin is active.
    pub(crate) skills: &'static [BuiltinSkill],
}

/// Every plugin bundled into this binary, in catalog order.
pub(crate) const BUNDLED_PLUGINS: &[BundledPlugin] = &[];

pub(crate) fn bundled_plugin(id: &str) -> Option<&'static BundledPlugin> {
    BUNDLED_PLUGINS.iter().find(|plugin| plugin.id == id)
}

// ── Persisted enable state ──────────────────────────────────────────────────

const STATE_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct PluginStateFile {
    version: u32,
    #[serde(default)]
    enabled: BTreeSet<String>,
}

/// `<state_root>/plugins/state.json`.
pub(crate) fn plugin_state_path_in(state_root: &Path) -> PathBuf {
    state_root.join("plugins").join("state.json")
}

/// Enabled plugin ids as persisted — including ids this binary does not
/// bundle. Tolerant: missing or unreadable state reads as "nothing
/// enabled" (the shipped default).
pub(crate) fn enabled_plugins_in(state_root: &Path) -> BTreeSet<String> {
    let raw = match std::fs::read(plugin_state_path_in(state_root)) {
        Ok(raw) => raw,
        Err(_) => return BTreeSet::new(),
    };
    match serde_json::from_slice::<PluginStateFile>(&raw) {
        Ok(state) if state.version == STATE_VERSION => state.enabled,
        _ => BTreeSet::new(),
    }
}

/// Persist one plugin's enabled flag. Unknown ids are rejected; ids from
/// other (newer) binaries already in the file are carried through
/// untouched. The write is private (0600) and atomic (tmp + rename).
pub(crate) fn set_plugin_enabled_in(
    state_root: &Path,
    plugin_id: &str,
    enabled: bool,
) -> Result<(), String> {
    if bundled_plugin(plugin_id).is_none() {
        return Err(format!("unknown plugin id '{plugin_id}'"));
    }
    let mut set = enabled_plugins_in(state_root);
    let changed = if enabled {
        set.insert(plugin_id.to_string())
    } else {
        set.remove(plugin_id)
    };
    if !changed {
        return Ok(());
    }
    let path = plugin_state_path_in(state_root);
    let parent = path
        .parent()
        .ok_or_else(|| "plugin state path has no parent".to_string())?;
    intendant_core::state_paths::create_private_dir_all(parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;
    let state = PluginStateFile {
        version: STATE_VERSION,
        enabled: set,
    };
    let bytes = serde_json::to_vec_pretty(&state)
        .map_err(|error| format!("encode plugin state: {error}"))?;
    let tmp = path.with_extension("json.tmp");
    intendant_core::state_paths::write_private_file(&tmp, &bytes)
        .map_err(|error| format!("write {}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|error| format!("rename {}: {error}", path.display()))
}

// ── Readiness ───────────────────────────────────────────────────────────────

/// Bounded plugin readiness: cheap, read-only, never cached. Probes only
/// local state (env, config files, the in-memory attach registry) — a
/// readiness read must never mint enrollments, spawn external CLIs, or
/// submit tasks.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PluginReadiness {
    /// True only when every gating layer is `ready`.
    pub ready: bool,
    pub summary: String,
    pub layers: Vec<ReadinessLayer>,
    /// Informational worker facts.
    pub workers: serde_json::Value,
}

/// Live readiness for one bundled plugin id. Unknown ids report a
/// degenerate not-ready (callers validate ids first).
pub(crate) fn plugin_readiness(plugin_id: &str) -> PluginReadiness {
    PluginReadiness {
        ready: false,
        summary: format!("unknown plugin '{plugin_id}'"),
        layers: Vec::new(),
        workers: serde_json::Value::Null,
    }
}

// ── Active payloads (what the installer materializes) ───────────────────────

/// The skill payloads that should exist on disk right now: every skill of
/// every plugin that is both enabled and ready. One source of truth for
/// boot reconcile and the enable/disable handlers.
pub(crate) fn active_plugin_skills_in(
    state_root: &Path,
) -> Vec<(&'static str, &'static BuiltinSkill)> {
    let enabled = enabled_plugins_in(state_root);
    BUNDLED_PLUGINS
        .iter()
        .filter(|plugin| enabled.contains(plugin.id))
        .filter(|plugin| plugin_readiness(plugin.id).ready)
        .flat_map(|plugin| plugin.skills.iter().map(|skill| (plugin.id, skill)))
        .collect()
}

/// [`active_plugin_skills_in`] against the daemon's own state root.
pub(crate) fn active_plugin_skills() -> Vec<(&'static str, &'static BuiltinSkill)> {
    active_plugin_skills_in(&intendant_core::state_paths::intendant_home())
}

// ── Catalog (the one body the API serves) ───────────────────────────────────

/// Derived lifecycle headline for a catalog card.
fn plugin_state_label(enabled: bool, ready: bool, skills_settled: bool) -> &'static str {
    match (enabled, ready, skills_settled) {
        (false, _, _) => "available",
        (true, false, _) => "needs_setup",
        (true, true, true) => "enabled",
        (true, true, false) => "setup_failed",
    }
}

/// The full catalog as one JSON body: per plugin — identity, enabled flag,
/// derived lifecycle state, live readiness, and per-skill install facts
/// for both global roots. Everything the dashboard renders derives from
/// this body; the frontend holds no plugin vocabulary of its own.
fn entry_json(
    plugin: &'static BundledPlugin,
    enabled_set: &BTreeSet<String>,
    home: &Path,
) -> serde_json::Value {
    let enabled = enabled_set.contains(plugin.id);
    let readiness = plugin_readiness(plugin.id);
    // Settled = every root either carries our current copy or is
    // legitimately out of our hands (a user-owned root or dir). Only
    // consulted while enabled && ready; `absent`/`stale` there means the
    // last reconcile did not stick.
    let mut skills_settled = true;
    let skills: Vec<serde_json::Value> = plugin
        .skills
        .iter()
        .map(|skill| {
            let statuses = crate::skill_install::skill_install_status_in(home, skill);
            if !statuses.iter().all(|(_, status)| {
                matches!(*status, "installed" | "user_owned" | "root_user_owned")
            }) {
                skills_settled = false;
            }
            let roots: serde_json::Map<String, serde_json::Value> = statuses
                .into_iter()
                .map(|(root, status)| (root.to_string(), serde_json::json!(status)))
                .collect();
            serde_json::json!({ "name": skill.name, "roots": roots })
        })
        .collect();
    serde_json::json!({
        "id": plugin.id,
        "display_name": plugin.display_name,
        "summary": plugin.summary,
        "enabled": enabled,
        "state": plugin_state_label(enabled, readiness.ready, skills_settled),
        "readiness": readiness,
        "skills": skills,
    })
}

pub(crate) fn plugin_catalog_json_in(state_root: &Path, home: &Path) -> serde_json::Value {
    let enabled_set = enabled_plugins_in(state_root);
    let plugins: Vec<serde_json::Value> = BUNDLED_PLUGINS
        .iter()
        .map(|plugin| entry_json(plugin, &enabled_set, home))
        .collect();
    serde_json::json!({ "plugins": plugins })
}

/// One plugin's catalog entry (the same shape the list serves), or `None`
/// for an unknown id.
pub(crate) fn plugin_entry_json_in(
    state_root: &Path,
    home: &Path,
    plugin_id: &str,
) -> Option<serde_json::Value> {
    let plugin = bundled_plugin(plugin_id)?;
    Some(entry_json(plugin, &enabled_plugins_in(state_root), home))
}

/// [`plugin_catalog_json_in`] against the daemon's own roots.
pub(crate) fn plugin_catalog_json() -> serde_json::Value {
    let home = dirs::home_dir().unwrap_or_default();
    plugin_catalog_json_in(&intendant_core::state_paths::intendant_home(), &home)
}

/// [`plugin_entry_json_in`] against the daemon's own roots.
pub(crate) fn plugin_entry_json(plugin_id: &str) -> Option<serde_json::Value> {
    let home = dirs::home_dir().unwrap_or_default();
    plugin_entry_json_in(
        &intendant_core::state_paths::intendant_home(),
        &home,
        plugin_id,
    )
}

/// [`set_plugin_enabled_in`] against the daemon's own state root.
pub(crate) fn set_plugin_enabled(plugin_id: &str, enabled: bool) -> Result<(), String> {
    set_plugin_enabled_in(
        &intendant_core::state_paths::intendant_home(),
        plugin_id,
        enabled,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_table_matches_the_plugins_directory() {
        let plugins_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
        let mut on_disk: Vec<String> = if plugins_root.exists() {
            std::fs::read_dir(&plugins_root)
                .expect("plugins/ readable")
                .flatten()
                .filter(|entry| {
                    entry
                        .path()
                        .join(".codex-plugin")
                        .join("plugin.json")
                        .exists()
                })
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        } else {
            Vec::new()
        };
        on_disk.sort();
        let mut bundled: Vec<String> = BUNDLED_PLUGINS
            .iter()
            .map(|plugin| plugin.id.to_string())
            .collect();
        bundled.sort();
        assert_eq!(
            bundled, on_disk,
            "bundled plugin table drifted from plugins/"
        );

        for plugin in BUNDLED_PLUGINS {
            let package_root = plugins_root.join(plugin.id);
            let manifest_path = package_root.join(".codex-plugin").join("plugin.json");
            let manifest: serde_json::Value = serde_json::from_slice(
                &std::fs::read(&manifest_path).expect("plugin.json readable"),
            )
            .unwrap_or_else(|error| panic!("{} does not parse: {error}", manifest_path.display()));
            assert_eq!(
                manifest["name"].as_str(),
                Some(plugin.id),
                "plugin.json name must equal the package directory"
            );
            assert!(
                manifest["description"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "plugin.json description must be non-empty"
            );
            let declared: Vec<&str> = manifest["skills"]
                .as_array()
                .expect("plugin.json skills array")
                .iter()
                .filter_map(|value| value.as_str())
                .collect();
            let embedded: Vec<String> = plugin
                .skills
                .iter()
                .map(|skill| format!("skills/{}", skill.name))
                .collect();
            assert_eq!(
                declared,
                embedded.iter().map(String::as_str).collect::<Vec<_>>(),
                "plugin.json skills must list exactly the embedded payloads"
            );

            for skill in plugin.skills {
                let disk = std::fs::read_to_string(
                    package_root
                        .join("skills")
                        .join(skill.name)
                        .join("SKILL.md"),
                )
                .expect("plugin skill SKILL.md readable");
                assert_eq!(
                    disk, skill.skill_md,
                    "embedded bytes for {}/{} are stale",
                    plugin.id, skill.name
                );
                let (config, _) =
                    intendant_core::skills::parse_skill_md(skill.skill_md, Path::new(skill.name))
                        .unwrap_or_else(|error| {
                            panic!(
                                "plugin skill {}/SKILL.md does not parse: {error}",
                                skill.name
                            )
                        });
                assert_eq!(
                    config.name, skill.name,
                    "frontmatter name must match the skill directory"
                );
                assert!(
                    !config.description.trim().is_empty(),
                    "plugin skill description must carry the ambient rule"
                );
            }
        }
    }

    #[test]
    fn plugin_skill_names_never_collide_with_builtins_or_each_other() {
        let mut seen = BTreeSet::new();
        for builtin in crate::builtin_skills::BUILTIN_SKILLS {
            seen.insert(builtin.name);
        }
        let mut ids = BTreeSet::new();
        for plugin in BUNDLED_PLUGINS {
            assert!(ids.insert(plugin.id), "duplicate plugin id {}", plugin.id);
            for skill in plugin.skills {
                assert!(
                    seen.insert(skill.name),
                    "plugin skill '{}' collides with a builtin or another plugin \
                     — both would fight over the same installed directory",
                    skill.name
                );
            }
        }
    }

    /// The dev-only `skills-internal/` tier must stay disjoint from every
    /// shipped skill name: `scripts/install-dev-skills.sh` symlinks those
    /// into the same global roots, and the daemon installer skips
    /// user-owned entries — so a name collision would silently block the
    /// shipped copy's install on every dev machine. Also pins hygiene:
    /// each internal SKILL.md parses and its frontmatter name equals the
    /// directory.
    #[test]
    fn internal_skills_stay_disjoint_from_shipped_names_and_parse() {
        let internal_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills-internal");
        let mut shipped = BTreeSet::new();
        for builtin in crate::builtin_skills::BUILTIN_SKILLS {
            shipped.insert(builtin.name);
        }
        for plugin in BUNDLED_PLUGINS {
            for skill in plugin.skills {
                shipped.insert(skill.name);
            }
        }
        let mut seen_any = false;
        for entry in std::fs::read_dir(&internal_root)
            .expect("skills-internal/ readable")
            .flatten()
        {
            let skill_md = entry.path().join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            seen_any = true;
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !shipped.contains(name.as_str()),
                "skills-internal/{name} collides with a shipped skill — the \
                 dev symlink would block the daemon install of the shipped copy"
            );
            let body = std::fs::read_to_string(&skill_md).expect("internal SKILL.md readable");
            let (config, _) =
                intendant_core::skills::parse_skill_md(&body, Path::new(name.as_str()))
                    .unwrap_or_else(|error| {
                        panic!("skills-internal/{name}/SKILL.md does not parse: {error}")
                    });
            assert_eq!(
                config.name, name,
                "frontmatter name must match the directory"
            );
            assert!(
                !config.description.trim().is_empty(),
                "internal skill description must carry its trigger"
            );
        }
        assert!(seen_any, "skills-internal/ holds at least one skill");
    }

    #[test]
    fn enable_state_preserves_foreign_ids_and_rejects_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(
            enabled_plugins_in(root).is_empty(),
            "shipped default is off"
        );

        let path = plugin_state_path_in(root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, br#"{"version":1,"enabled":["future-plugin"]}"#).unwrap();
        assert!(enabled_plugins_in(root).contains("future-plugin"));
        assert!(set_plugin_enabled_in(root, "no-such-plugin", true).is_err());
    }

    #[test]
    fn corrupt_or_foreign_version_state_reads_as_default() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = plugin_state_path_in(root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"not json").unwrap();
        assert!(enabled_plugins_in(root).is_empty());
        std::fs::write(&path, br#"{"version":99,"enabled":["future-plugin"]}"#).unwrap();
        assert!(enabled_plugins_in(root).is_empty());
    }

    #[test]
    fn state_labels_derive_from_the_three_facts() {
        assert_eq!(plugin_state_label(false, false, false), "available");
        assert_eq!(plugin_state_label(false, true, true), "available");
        assert_eq!(plugin_state_label(true, false, true), "needs_setup");
        assert_eq!(plugin_state_label(true, true, true), "enabled");
        assert_eq!(plugin_state_label(true, true, false), "setup_failed");
    }
}
