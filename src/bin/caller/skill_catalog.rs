//! The unified skill catalog: the one derived body `GET /api/skills`
//! (tunnel twin `api_skills_list`) serves.
//!
//! Registry-driven by construction — rows come from
//! [`crate::builtin_skills::BUILTIN_SKILLS`], the payloads of
//! [`crate::plugin_registry::BUNDLED_PLUGINS`], and the user-skill
//! registry ([`crate::skill_state`] records over the
//! [`crate::user_skills`] library), never from enumerating the installed
//! roots: on-disk directories the registries do not know (user-owned
//! copies, dev-tier symlinks) are structurally out of frame, exactly as
//! they are for the plugin catalog. Per-root install facts are per-entry
//! reads ([`crate::skill_install::skill_install_status_in`]). Everything
//! the dashboard renders derives from this body; the frontend holds no
//! skill vocabulary of its own.
//!
//! Each row's `lifecycle` body (S3) is derived by
//! [`crate::skill_state::skill_lifecycle_json`] — the SAME classification
//! the toggle mutation gates on — so a row's toggle availability and the
//! daemon's accept/refuse can never skew; a deactivated row carries the
//! flip's gate-resolved attribution, and a user row the add's (plus the
//! recorded sha256 and the `removable` door — ruling R3).

use std::path::Path;

use crate::builtin_skills::BuiltinSkill;
use crate::skill_state::UserSkillRecord;

/// One catalog row: identity, kind, provenance, ambient description,
/// trust-posture line (derived from provenance, never free text),
/// per-root install facts in the installer's own status vocabulary, and
/// the lifecycle body (which door manages the row, enable state,
/// disabling attribution). Plugin-payload rows also carry `plugin_id` so
/// the dashboard can link the row to the plugin card that owns its
/// lifecycle — the one-authority rule made visible.
fn skill_row_json(
    provenance: String,
    plugin: Option<&'static crate::plugin_registry::BundledPlugin>,
    skill: &'static BuiltinSkill,
    disabled: &std::collections::BTreeMap<String, crate::skill_state::DisabledRecord>,
    user: &[UserSkillRecord],
    home: &Path,
) -> serde_json::Value {
    let description = intendant_core::skills::parse_skill_md(skill.skill_md, Path::new(skill.name))
        .map(|(config, _)| config.description)
        .unwrap_or_default();
    let trust_posture = match plugin {
        None => "Shipped bytes, parity-pinned in the daemon binary; installed unconditionally."
            .to_string(),
        Some(plugin) => format!(
            "Shipped via plugin '{}'; installed only while that plugin is enabled and ready.",
            plugin.display_name
        ),
    };
    let roots: serde_json::Map<String, serde_json::Value> =
        crate::skill_install::skill_install_status_in(home, skill)
            .into_iter()
            .map(|(root, status)| (root.to_string(), serde_json::json!(status)))
            .collect();
    let mut row = serde_json::json!({
        "name": skill.name,
        "kind": "skill",
        "provenance": provenance,
        "description": description,
        "trust_posture": trust_posture,
        "roots": roots,
        "lifecycle": crate::skill_state::skill_lifecycle_json(skill.name, disabled, user),
    });
    if let Some(plugin) = plugin {
        row["plugin_id"] = serde_json::json!(plugin.id);
    }
    row
}

/// One dashboard-added user skill's catalog row (S4): provenance `user`,
/// the library's own description, an owner-added trust-posture line, the
/// per-root install facts computed against the CURRENT library bytes,
/// and a `library` verification status (`ok`/`stale`/`missing`) so a
/// drifted copy — excluded fail-closed from materialization — is visible
/// instead of a mystery. Attribution + sha256 ride the lifecycle body.
fn user_skill_row_json(
    record: &UserSkillRecord,
    disabled: &std::collections::BTreeMap<String, crate::skill_state::DisabledRecord>,
    user: &[UserSkillRecord],
    state_root: &Path,
    home: &Path,
) -> serde_json::Value {
    let skill_md = crate::user_skills::user_skill_library_bytes_in(state_root, &record.name)
        .unwrap_or_default();
    let description =
        intendant_core::skills::parse_skill_md(&skill_md, Path::new(record.name.as_str()))
            .map(|(config, _)| config.description)
            .unwrap_or_default();
    let payload = crate::skill_install::SkillPayloadRef {
        name: &record.name,
        skill_md: &skill_md,
        support_files: &[],
    };
    let roots: serde_json::Map<String, serde_json::Value> =
        crate::skill_install::skill_install_status_in(home, payload)
            .into_iter()
            .map(|(root, status)| (root.to_string(), serde_json::json!(status)))
            .collect();
    serde_json::json!({
        "name": record.name,
        "kind": "skill",
        "provenance": "user",
        "description": description,
        "trust_posture": "Owner-added instructions, attributed on this row; installed \
                          machine-wide for every backend until deactivated or removed here.",
        "roots": roots,
        "library": crate::user_skills::user_library_status_in(state_root, record),
        "lifecycle": crate::skill_state::skill_lifecycle_json(&record.name, disabled, user),
    })
}

/// The full catalog as one JSON body: every skill the daemon manages, one
/// row each — builtins in table order, then every bundled plugin's
/// payloads in registry order (listed whether or not the plugin is
/// currently enabled: the row's install facts and its plugin card carry
/// the live state; the registry is what exists), then the user-skill
/// registry in record order. A user record shadowed by a shipped name
/// serves no row of its own — the shipped row is THE row (one name, one
/// row; the orphaned record stays removable through the remove lane).
pub(crate) fn skills_catalog_json_in(state_root: &Path, home: &Path) -> serde_json::Value {
    let disabled = crate::skill_state::disabled_skills_in(state_root);
    let user = crate::skill_state::user_skill_records_in(state_root);
    let mut rows: Vec<serde_json::Value> = crate::builtin_skills::BUILTIN_SKILLS
        .iter()
        .map(|skill| skill_row_json("builtin".to_string(), None, skill, &disabled, &user, home))
        .collect();
    for plugin in crate::plugin_registry::BUNDLED_PLUGINS {
        for skill in plugin.skills {
            rows.push(skill_row_json(
                format!("plugin:{}", plugin.id),
                Some(plugin),
                skill,
                &disabled,
                &user,
                home,
            ));
        }
    }
    for record in &user {
        if matches!(
            crate::skill_state::skill_lifecycle_with(&record.name, &user),
            crate::skill_state::SkillLifecycle::User(_)
        ) {
            rows.push(user_skill_row_json(
                record, &disabled, &user, state_root, home,
            ));
        }
    }
    serde_json::json!({ "skills": rows })
}

/// One skill's catalog row (the same shape the list serves), or `None`
/// for a name the registries do not know. The mutation handlers re-derive
/// the changed row from this so their responses reflect what the
/// installer actually did.
pub(crate) fn skill_entry_json_in(
    state_root: &Path,
    home: &Path,
    name: &str,
) -> Option<serde_json::Value> {
    let disabled = crate::skill_state::disabled_skills_in(state_root);
    let user = crate::skill_state::user_skill_records_in(state_root);
    match crate::skill_state::skill_lifecycle_with(name, &user) {
        crate::skill_state::SkillLifecycle::Builtin(skill) => Some(skill_row_json(
            "builtin".to_string(),
            None,
            skill,
            &disabled,
            &user,
            home,
        )),
        crate::skill_state::SkillLifecycle::PluginManaged(plugin) => {
            let skill = plugin.skills.iter().find(|skill| skill.name == name)?;
            Some(skill_row_json(
                format!("plugin:{}", plugin.id),
                Some(plugin),
                skill,
                &disabled,
                &user,
                home,
            ))
        }
        crate::skill_state::SkillLifecycle::User(record) => Some(user_skill_row_json(
            &record, &disabled, &user, state_root, home,
        )),
        crate::skill_state::SkillLifecycle::Unknown => None,
    }
}

/// [`skills_catalog_json_in`] against the daemon's own roots.
pub(crate) fn skills_catalog_json() -> serde_json::Value {
    let home = dirs::home_dir().unwrap_or_default();
    skills_catalog_json_in(&intendant_core::state_paths::intendant_home(), &home)
}

/// [`skill_entry_json_in`] against the daemon's own roots.
pub(crate) fn skill_entry_json(name: &str) -> Option<serde_json::Value> {
    let home = dirs::home_dir().unwrap_or_default();
    skill_entry_json_in(&intendant_core::state_paths::intendant_home(), &home, name)
}
