//! The daemon-owned USER skill library (skills/plugins unification S4):
//! dashboard-added skills' source of truth under
//! `<state_root>/skills/<name>/SKILL.md`, registered in
//! [`crate::skill_state`] with the add's gate-resolved attribution and
//! the sha256 of the accepted bytes.
//!
//! **Add is an authority-bearing act**: a skill is instructions every
//! backend on this machine will obey — its description is injected
//! ambiently into every native session's catalog and its body loads on
//! invoke. The ONLY input lanes are pasted or uploaded SKILL.md bytes
//! (both land the same request field); there is deliberately NO
//! URL/marketplace fetch and NO local-path adoption lane — provenance
//! stays "the owner held these bytes", and a live directory the daemon
//! re-reads forever is a mutable-authority hazard (intake §3a, ruling
//! H4; parked vocabulary refuses by name until its own ruling).
//!
//! **Why a library and not a direct write into the discovery roots**: an
//! unmarked root directory is user-owned forever — the installer could
//! never deactivate, refresh, or remove it. Library + marked
//! materialization (`source: user (dashboard-added)`, the third marker
//! class in [`crate::skill_install`]) is the only shape that yields the
//! full lifecycle without weakening the user-owned law.
//!
//! Validation is fail-closed with named refusals: frontmatter must parse,
//! `name` must equal the submitted slug, the slug grammar holds, the
//! description is non-empty, and a name colliding with any builtin,
//! plugin payload, or existing user skill refuses by name. The recorded
//! sha256 is the provenance seal: materialization and re-enable both
//! re-verify the library bytes against it (ruling R3), so a hand-edited
//! library copy is never re-taught — it reads `stale` and the door is
//! remove + re-add.

use std::path::{Path, PathBuf};

use crate::skill_state::{DisabledRecord, UserSkillRecord};

/// Request-body cap for the add route (`POST /api/skills`), pinned by the
/// routes table test. 64 KiB is generous for prose; the library add
/// re-checks it so the tunnel lane (params-as-body) is equally bounded.
pub(crate) const ADD_BODY_CAP_BYTES: usize = 64 * 1024;

/// One materializable user skill: the library bytes the installer copies
/// into both discovery roots (verified against the registry sha before
/// they ever enter a desired set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserSkillPayload {
    pub(crate) name: String,
    pub(crate) skill_md: String,
}

/// A refused or failed library mutation. Text is composed here — beside
/// the validation — so the per-kind shapes are pinned in one place (the
/// S3 refusal conventions: 409 wrong-lane naming the door, 404 unknown).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UserSkillRefusal {
    /// The submitted bytes fail validation (parse error, slug grammar,
    /// name mismatch, empty description, size).
    Invalid { message: String },
    /// The name collides with a builtin, plugin payload, or existing
    /// user skill — refused by name.
    NameCollision { message: String },
    /// The gesture aimed at a kind another door manages (remove of a
    /// builtin or plugin payload) — the refusal names that door.
    WrongLane { message: String },
    /// Not a name any registry knows.
    UnknownSkill { message: String },
    /// Filesystem/state failure.
    Io { message: String },
}

impl UserSkillRefusal {
    pub(crate) fn http_status(&self) -> u16 {
        match self {
            Self::Invalid { .. } => 400,
            Self::NameCollision { .. } | Self::WrongLane { .. } => 409,
            Self::UnknownSkill { .. } => 404,
            Self::Io { .. } => 500,
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Invalid { message }
            | Self::NameCollision { message }
            | Self::WrongLane { message }
            | Self::UnknownSkill { message }
            | Self::Io { message } => message,
        }
    }

    fn io(message: impl Into<String>) -> Self {
        Self::Io {
            message: message.into(),
        }
    }
}

/// Why a library copy fails verification against its registry record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UserLibraryIssue {
    /// The file exists but its bytes no longer hash to the recorded
    /// sha256 (a hand edit — the provenance seal is broken).
    Stale,
    /// No library SKILL.md on disk.
    Missing,
}

impl std::fmt::Display for UserLibraryIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stale => write!(f, "stale (bytes no longer match the recorded sha256)"),
            Self::Missing => write!(f, "missing (no SKILL.md in the library)"),
        }
    }
}

/// `<state_root>/skills/<name>` — the library directory for one skill.
/// Sibling of the registry file (`skills/state.json`); a collision is
/// impossible because the slug grammar admits no dots.
pub(crate) fn user_skill_dir_in(state_root: &Path, name: &str) -> PathBuf {
    state_root.join("skills").join(name)
}

/// `<state_root>/skills/<name>/SKILL.md`.
pub(crate) fn user_skill_md_path_in(state_root: &Path, name: &str) -> PathBuf {
    user_skill_dir_in(state_root, name).join("SKILL.md")
}

/// The raw library bytes for one skill, if present (the catalog reads
/// these for the row's description even when the copy is stale — display
/// is not teaching).
pub(crate) fn user_skill_library_bytes_in(state_root: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(user_skill_md_path_in(state_root, name)).ok()
}

/// Verify one registry record's library copy against its recorded
/// sha256. Re-enable and every materialization pass go through this: the
/// daemon only teaches bytes the attributed record attests.
pub(crate) fn verify_user_library_in(
    state_root: &Path,
    record: &UserSkillRecord,
) -> Result<(), UserLibraryIssue> {
    let Some(bytes) = user_skill_library_bytes_in(state_root, &record.name) else {
        return Err(UserLibraryIssue::Missing);
    };
    if crate::agenda::digest_bytes(bytes.as_bytes()) == record.sha256 {
        Ok(())
    } else {
        Err(UserLibraryIssue::Stale)
    }
}

/// The row-facing library status vocabulary.
pub(crate) fn user_library_status_in(state_root: &Path, record: &UserSkillRecord) -> &'static str {
    match verify_user_library_in(state_root, record) {
        Ok(()) => "ok",
        Err(UserLibraryIssue::Stale) => "stale",
        Err(UserLibraryIssue::Missing) => "missing",
    }
}

/// Every registry record whose library copy verifies, as installable
/// payloads. Drifted or missing copies are EXCLUDED fail-closed — they
/// leave the desired set, so the next sweep clears their root copies
/// (the row's `library` status names why). The disabled-set is NOT
/// subtracted here: the installer subtracts it on every pass, so the set
/// outranks the sweep at that layer for user skills exactly as for
/// builtins.
pub(crate) fn active_user_skill_payloads_in(state_root: &Path) -> Vec<UserSkillPayload> {
    crate::skill_state::user_skill_records_in(state_root)
        .into_iter()
        .filter_map(|record| {
            verify_user_library_in(state_root, &record).ok()?;
            let skill_md = user_skill_library_bytes_in(state_root, &record.name)?;
            Some(UserSkillPayload {
                name: record.name,
                skill_md,
            })
        })
        .collect()
}

/// [`active_user_skill_payloads_in`] against the daemon's own state root.
pub(crate) fn active_user_skill_payloads() -> Vec<UserSkillPayload> {
    active_user_skill_payloads_in(&intendant_core::state_paths::intendant_home())
}

/// The §3a validation set, fail-closed with named refusals. Pure: no
/// filesystem access, no registry mutation.
fn validate_user_skill(name: &str, skill_md: &str) -> Result<(), UserSkillRefusal> {
    if skill_md.len() > ADD_BODY_CAP_BYTES {
        return Err(UserSkillRefusal::Invalid {
            message: format!(
                "SKILL.md is {} bytes — the user-skill cap is {} KiB",
                skill_md.len(),
                ADD_BODY_CAP_BYTES / 1024
            ),
        });
    }
    if !crate::agenda::valid_slug(name) {
        return Err(UserSkillRefusal::Invalid {
            message: format!(
                "skill name {name:?} violates the slug grammar (1..=64 lowercase \
                 alphanumerics with single interior hyphens)"
            ),
        });
    }
    let (config, _body) = intendant_core::skills::parse_skill_md(skill_md, Path::new(name))
        .map_err(|error| UserSkillRefusal::Invalid {
            message: format!("SKILL.md does not parse: {error}"),
        })?;
    if config.name != name {
        return Err(UserSkillRefusal::Invalid {
            message: format!(
                "frontmatter name {:?} must equal the submitted skill name {name:?}",
                config.name
            ),
        });
    }
    if config.description.trim().is_empty() {
        return Err(UserSkillRefusal::Invalid {
            message: "description must be non-empty — it becomes the ambient catalog line \
                      injected into every session"
                .to_string(),
        });
    }
    Ok(())
}

/// The collision wall: a user skill may never take a name any registry
/// already owns (builtin, plugin payload, or existing user record) — the
/// refusal names the holder.
fn refuse_name_collision_in(state_root: &Path, name: &str) -> Result<(), UserSkillRefusal> {
    match crate::skill_state::skill_lifecycle_in(state_root, name) {
        crate::skill_state::SkillLifecycle::Builtin(_) => Err(UserSkillRefusal::NameCollision {
            message: format!(
                "skill name '{name}' collides with the builtin skill of the same name — \
                 builtins ship in the binary; pick another name"
            ),
        }),
        crate::skill_state::SkillLifecycle::PluginManaged(plugin) => {
            Err(UserSkillRefusal::NameCollision {
                message: format!(
                    "skill name '{name}' collides with a payload of plugin '{}' ({}) — \
                     pick another name",
                    plugin.id, plugin.display_name
                ),
            })
        }
        crate::skill_state::SkillLifecycle::User(_) => Err(UserSkillRefusal::NameCollision {
            message: format!(
                "a user skill named '{name}' already exists — remove it first to replace \
                 its bytes"
            ),
        }),
        crate::skill_state::SkillLifecycle::Unknown => Ok(()),
    }
}

/// Add one user skill: validate, refuse collisions by name, seal the
/// bytes into the library (private, tmp + rename), and register the
/// record with the caller's gate-resolved attribution and the sha256 of
/// the accepted bytes. The caller reconciles the installed roots
/// afterwards so materialization lands in the same request. Registration
/// is last: a library write without a record is invisible (not listed,
/// not materialized) and simply overwritten on retry.
pub(crate) fn add_user_skill_in(
    state_root: &Path,
    name: &str,
    skill_md: &str,
    added_by: DisabledRecord,
) -> Result<UserSkillRecord, UserSkillRefusal> {
    validate_user_skill(name, skill_md)?;
    refuse_name_collision_in(state_root, name)?;

    let dir = user_skill_dir_in(state_root, name);
    intendant_core::state_paths::create_private_dir_all(&dir)
        .map_err(|error| UserSkillRefusal::io(format!("create {}: {error}", dir.display())))?;
    let path = user_skill_md_path_in(state_root, name);
    let tmp = dir.join("SKILL.md.tmp");
    intendant_core::state_paths::write_private_file(&tmp, skill_md.as_bytes())
        .map_err(|error| UserSkillRefusal::io(format!("write {}: {error}", tmp.display())))?;
    std::fs::rename(&tmp, &path)
        .map_err(|error| UserSkillRefusal::io(format!("rename {}: {error}", path.display())))?;

    let record = UserSkillRecord {
        name: name.to_string(),
        added_by,
        sha256: crate::agenda::digest_bytes(skill_md.as_bytes()),
        foreign: serde_json::Map::new(),
    };
    crate::skill_state::upsert_user_skill_record_in(state_root, record.clone())
        .map_err(UserSkillRefusal::io)?;
    Ok(record)
}

/// Remove one user skill: delete the library copy, then the registry
/// record (record last keeps a failed removal retryable — the record
/// still classifies as user, and the already-deleted library reads as
/// missing). The caller reconciles the installed roots afterwards, which
/// sweeps the marked copies from both discovery roots — never an
/// unmarked user-owned twin (the installer's ownership law).
///
/// The record is the target, not the row classification: a record
/// shadowed by a later-shipping builtin of the same name stays removable
/// (its shipped twin is untouched — the desired set already prefers
/// shipped payloads). Builtin and plugin names without a record refuse
/// toward their own lifecycle door; unknown names refuse by name.
pub(crate) fn remove_user_skill_in(
    state_root: &Path,
    name: &str,
) -> Result<UserSkillRecord, UserSkillRefusal> {
    let record = crate::skill_state::user_skill_records_in(state_root)
        .into_iter()
        .find(|record| record.name == name);
    let Some(record) = record else {
        return match crate::skill_state::skill_lifecycle_in(state_root, name) {
            crate::skill_state::SkillLifecycle::Builtin(_) => Err(UserSkillRefusal::WrongLane {
                message: format!(
                    "builtin skill '{name}' cannot be removed — its bytes ship in the \
                     binary; deactivate it instead"
                ),
            }),
            crate::skill_state::SkillLifecycle::PluginManaged(plugin) => {
                Err(UserSkillRefusal::WrongLane {
                    message: format!(
                        "a plugin-materialized skill is managed by its plugin — toggle '{}' ({})",
                        plugin.id, plugin.display_name
                    ),
                })
            }
            _ => Err(UserSkillRefusal::UnknownSkill {
                message: format!(
                    "unknown skill '{name}' — not a builtin, bundled plugin payload, or \
                     user-added skill"
                ),
            }),
        };
    };

    let dir = user_skill_dir_in(state_root, name);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(UserSkillRefusal::io(format!(
                "remove {}: {error}",
                dir.display()
            )))
        }
    }
    crate::skill_state::remove_user_skill_record_in(state_root, name)
        .map_err(UserSkillRefusal::io)?;
    Ok(record)
}
