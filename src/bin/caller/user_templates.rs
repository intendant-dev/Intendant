//! The dashboard-added PERSONAL automation definitions (skills/plugins
//! unification S5): the S4 user-skill lane retargeted at the automation
//! library — `<state_root>/automations/<name>/SKILL.md`, the exact home
//! the documented shadow-resolution order already reads
//! (`agenda::definitions::resolve_definition`: personal shadows house) — with
//! a [`crate::skill_state::UserTemplateRecord`] (S4's record shape:
//! gate-resolved attribution + sha256 of the accepted bytes) persisted
//! under the `templates` family of `skills/state.json`.
//!
//! **Validation is the REAL definition intake.** The submitted bytes go
//! through [`crate::agenda::parse_definition`] — the ONE validator every
//! stamp resolves through (deny-unknown config blocks, spec frontmatter,
//! node arity, the whole set) — so a definition that would refuse at
//! stamp time refuses at ADD time with the parser's own error. The add
//! executes nothing and arms nothing: a definition does nothing until
//! stamped, and stamping still seals the file under an approval digest
//! through the untouched stamp lane (intake §5.1).
//!
//! **House definitions stay sealed.** The embedded house set lives under
//! `automations/.house/` and is never written here; adding a personal
//! definition under a house NAME is the documented override mechanism —
//! it shadows the house twin visibly (the catalog lists both) and
//! removing it un-shadows. That is the ONE collision the add lane
//! accepts; everything else refuses by name.
//!
//! **Hand-placed stays owner-owned.** Personal definitions the owner
//! placed by hand (no registry record) are the automations library's
//! ordinary tenants — the dashboard lanes never overwrite or delete
//! them (the S4 unmarked-directory law transplanted): an add refusing
//! toward the existing directory and a remove refusing toward "manage
//! it by hand" are both fail-closed walls. The recorded sha256 is
//! provenance, not a gate: a hand-edited recorded file still lists and
//! still stamps (the stamp ceremony re-reads, re-hashes, and seals), but
//! the catalog stops presenting the add's attribution as covering the
//! current bytes — the row reads `stale` and the door is remove + re-add.

use std::path::{Path, PathBuf};

use crate::skill_state::UserTemplateRecord;
use crate::user_skills::UserSkillRefusal;

/// Request-body cap for the template add route
/// (`POST /api/agenda/definitions`), pinned by the routes table test —
/// derived from the S4 skill cap (one prose budget for both libraries);
/// the library add re-checks it so the tunnel lane (params-as-body) is
/// equally bounded.
pub(crate) const ADD_BODY_CAP_BYTES: usize = crate::user_skills::ADD_BODY_CAP_BYTES;

/// `<state_root>/automations/<name>/SKILL.md` — the personal library
/// path the shadow-resolution order reads first.
///
/// Drift between a record's sha256 and this file's current bytes is
/// judged in ONE place — the served catalog
/// (`agenda::definitions::definition_catalog`), against the same read
/// that serves the text — never re-derived here.
pub(crate) fn user_template_md_path_in(state_root: &Path, name: &str) -> PathBuf {
    crate::agenda::automations_dir_in(state_root)
        .join(name)
        .join("SKILL.md")
}

/// Add one personal definition: cap + slug walls, then the REAL definition
/// intake ([`crate::agenda::parse_definition`] — its error verbatim),
/// then the collision walls (an existing record refuses remove-first; a
/// hand-placed directory refuses fail-closed; a HOUSE name is the one
/// accepted collision — the documented shadow mechanism). Accepted bytes
/// seal into the library (private, tmp + rename) and the record lands
/// last with the caller's gate-resolved attribution + sha256 — a library
/// write without a record is a hand-placed-looking orphan at worst, and
/// registration-last keeps a failed add retryable.
pub(crate) fn add_user_template_in(
    state_root: &Path,
    name: &str,
    skill_md: &str,
    added_by: crate::skill_state::DisabledRecord,
) -> Result<UserTemplateRecord, UserSkillRefusal> {
    if skill_md.len() > ADD_BODY_CAP_BYTES {
        return Err(UserSkillRefusal::Invalid {
            message: format!(
                "definition SKILL.md is {} bytes — the definition cap is {} KiB",
                skill_md.len(),
                ADD_BODY_CAP_BYTES / 1024
            ),
        });
    }
    if !crate::agenda::valid_slug(name) {
        return Err(UserSkillRefusal::Invalid {
            message: format!(
                "definition name {name:?} violates the slug grammar (1..=64 lowercase \
                 alphanumerics with single interior hyphens)"
            ),
        });
    }
    // The ONE validator, at add time: whatever would refuse at stamp
    // time refuses here, with the parser's own reason.
    crate::agenda::parse_definition(skill_md, name)
        .map_err(|error| UserSkillRefusal::Invalid { message: error })?;
    if crate::skill_state::user_template_records_in(state_root)
        .iter()
        .any(|record| record.name == name)
    {
        return Err(UserSkillRefusal::NameCollision {
            message: format!(
                "a personal definition named '{name}' already exists — remove it first to \
                 replace its bytes"
            ),
        });
    }
    let dir = crate::agenda::automations_dir_in(state_root).join(name);
    if dir.exists() {
        // Hand-placed personal definitions are owner-owned: the
        // dashboard lane never writes into a directory it did not
        // create (the S4 unmarked-directory law).
        return Err(UserSkillRefusal::NameCollision {
            message: format!(
                "a personal definition directory named '{name}' already exists in the \
                 automations library (hand-placed, not dashboard-added) — manage it by \
                 hand or pick another name"
            ),
        });
    }

    intendant_core::state_paths::create_private_dir_all(&dir).map_err(|error| {
        UserSkillRefusal::Io {
            message: format!("create {}: {error}", dir.display()),
        }
    })?;
    let path = user_template_md_path_in(state_root, name);
    let tmp = dir.join("SKILL.md.tmp");
    intendant_core::state_paths::write_private_file(&tmp, skill_md.as_bytes()).map_err(
        |error| UserSkillRefusal::Io {
            message: format!("write {}: {error}", tmp.display()),
        },
    )?;
    std::fs::rename(&tmp, &path).map_err(|error| UserSkillRefusal::Io {
        message: format!("rename {}: {error}", path.display()),
    })?;

    let record = UserTemplateRecord {
        name: name.to_string(),
        added_by,
        sha256: crate::agenda::digest_bytes(skill_md.as_bytes()),
        foreign: serde_json::Map::new(),
    };
    crate::skill_state::upsert_user_template_record_in(state_root, record.clone())
        .map_err(|message| UserSkillRefusal::Io { message })?;
    Ok(record)
}

/// Remove one dashboard-added template: delete the library directory,
/// then the registry record (record last keeps a failed removal
/// retryable, exactly the S4 order). The record is the target — never
/// house bytes (which live under `.house/` and are untouchable here) and
/// never a hand-placed directory (no record ⇒ the refusal names the
/// managing door). Removing a house-named record un-shadows the house
/// twin: resolution falls back to the materialized house copy.
pub(crate) fn remove_user_template_in(
    state_root: &Path,
    name: &str,
) -> Result<UserTemplateRecord, UserSkillRefusal> {
    let record = crate::skill_state::user_template_records_in(state_root)
        .into_iter()
        .find(|record| record.name == name);
    let Some(record) = record else {
        if user_template_md_path_in(state_root, name).is_file() {
            return Err(UserSkillRefusal::WrongLane {
                message: format!(
                    "personal definition '{name}' was not added from the dashboard — its \
                     directory is hand-placed in the automations library; manage it by hand"
                ),
            });
        }
        if crate::agenda::is_house_definition_name(name) {
            return Err(UserSkillRefusal::WrongLane {
                message: format!(
                    "house definition '{name}' ships in the binary — there is nothing to \
                     remove; add a personal definition of the same name to shadow it instead"
                ),
            });
        }
        return Err(UserSkillRefusal::UnknownSkill {
            message: format!(
                "unknown definition '{name}' — not a house definition or a dashboard-added \
                 personal one"
            ),
        });
    };

    let dir = crate::agenda::automations_dir_in(state_root).join(name);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(UserSkillRefusal::Io {
                message: format!("remove {}: {error}", dir.display()),
            })
        }
    }
    crate::skill_state::remove_user_template_record_in(state_root, name)
        .map_err(|message| UserSkillRefusal::Io { message })?;
    Ok(record)
}
