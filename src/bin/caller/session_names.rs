use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

const OVERLAY_FILE: &str = "session_names.json";
const MAX_SESSION_NAME_CHARS: usize = 180;

pub fn normalize_session_name(raw: &str) -> Result<String, String> {
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err("session name cannot be empty".to_string());
    }
    if name.chars().count() <= MAX_SESSION_NAME_CHARS {
        Ok(name)
    } else {
        let mut out = name
            .chars()
            .take(MAX_SESSION_NAME_CHARS.saturating_sub(3))
            .collect::<String>();
        out.push_str("...");
        Ok(out)
    }
}

pub fn normalize_source(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(backend) = crate::external_agent::AgentBackend::from_str_loose(raw) {
        return backend.as_short_str().to_string();
    }
    let value = raw.to_lowercase();
    match value.as_str() {
        "" | "session" => "intendant".to_string(),
        // Historical overlays remain readable after Gemini CLI's retirement.
        "gemini" | "gemini-cli" | "gemini_cli" | "gemini cli" => "gemini".to_string(),
        _ => value,
    }
}

pub fn rename_session(
    home: &Path,
    source: &str,
    session_id: &str,
    name: &str,
) -> Result<String, String> {
    let name = normalize_session_name(name)?;
    let source = normalize_source(source);
    if source == "intendant" {
        write_intendant_session_name(home, session_id, &name)?;
    } else {
        write_overlay_session_name(home, &source, session_id, &name)?;
    }
    Ok(name)
}

/// Overlay namespace and lookup priority shared by names and launch
/// configuration. Antigravity has no native catalog row. Its overlays
/// belong to the ACP thread even when displayed on an Intendant wrapper.
pub(crate) fn session_overlay_target(session: &Value) -> Option<(String, [&'static str; 3])> {
    let source = session.get("source")?.as_str()?;
    if source == "intendant" {
        return (session.get("backend_source")?.as_str()? == "agy").then(|| {
            (
                "agy".to_string(),
                ["backend_session_id", "resume_id", "session_id"],
            )
        });
    }
    let source = normalize_source(source);
    (source != "intendant").then_some((source, ["session_id", "resume_id", "backend_session_id"]))
}

pub fn apply_session_name_overlays(home: &Path, sessions: &mut [Value]) {
    let overlays = read_overlay_map(home);
    if overlays.is_empty() {
        return;
    }
    for session in sessions {
        let Some((source, keys)) = session_overlay_target(session) else {
            continue;
        };
        let name = keys.into_iter().find_map(|key| {
            let id = session.get(key)?.as_str()?;
            overlay_lookup(&overlays, &source, id)
        });
        if let Some(name) = name {
            if let Some(obj) = session.as_object_mut() {
                obj.insert("name".to_string(), Value::String(name));
            }
        }
    }
}

fn overlay_lookup(
    overlays: &HashMap<String, HashMap<String, String>>,
    source: &str,
    session_id: &str,
) -> Option<String> {
    overlays
        .get(source)
        .and_then(|m| m.get(session_id))
        .cloned()
}

/// Point lookup of an external session's overlay name (the by-id twin of
/// [`apply_session_name_overlays`], for read paths that hold one id — e.g.
/// agenda provenance — instead of a row list).
pub fn external_session_name(home: &Path, source: &str, session_id: &str) -> Option<String> {
    let source = normalize_source(source);
    overlay_lookup(&read_overlay_map(home), &source, session_id.trim())
}

/// Resolve an Intendant-native session id for display: `None` when no
/// session log dir with metadata exists (the caller degrades to the raw
/// id); `Some(name)` when it does, `name` being the human name if one was
/// ever set.
pub fn intendant_session_name(home: &Path, session_id: &str) -> Option<Option<String>> {
    let dir = intendant_session_dir_from_home(home, session_id)?;
    let raw = std::fs::read_to_string(dir.join("session_meta.json")).ok()?;
    let meta = serde_json::from_str::<Value>(&raw).ok()?;
    Some(
        meta.get("name")
            .and_then(|v| v.as_str())
            .and_then(|name| normalize_session_name(name).ok()),
    )
}

fn overlay_path(home: &Path) -> PathBuf {
    crate::platform::intendant_home_in(home).join(OVERLAY_FILE)
}

fn read_overlay_map(home: &Path) -> HashMap<String, HashMap<String, String>> {
    let path = overlay_path(home);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return HashMap::new();
    };
    let Some(obj) = value.as_object() else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (source, entries) in obj {
        let Some(entries) = entries.as_object() else {
            continue;
        };
        let mut source_map = HashMap::new();
        for (session_id, name) in entries {
            let Some(name) = name.as_str() else {
                continue;
            };
            if let Ok(name) = normalize_session_name(name) {
                source_map.insert(session_id.clone(), name);
            }
        }
        if !source_map.is_empty() {
            out.insert(normalize_source(source), source_map);
        }
    }
    out
}

fn write_overlay_session_name(
    home: &Path,
    source: &str,
    session_id: &str,
    name: &str,
) -> Result<(), String> {
    let path = overlay_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create overlay dir: {e}"))?;
    }
    let mut root = match std::fs::read_to_string(&path) {
        Ok(raw) => {
            serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| Value::Object(Map::new()))
        }
        Err(_) => Value::Object(Map::new()),
    };
    if !root.is_object() {
        root = Value::Object(Map::new());
    }
    let root_obj = root.as_object_mut().expect("root is object");
    let source_value = root_obj
        .entry(source.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !source_value.is_object() {
        *source_value = Value::Object(Map::new());
    }
    source_value
        .as_object_mut()
        .expect("source is object")
        .insert(session_id.to_string(), Value::String(name.to_string()));
    let json =
        serde_json::to_string_pretty(&root).map_err(|e| format!("serialize overlay: {e}"))?;
    std::fs::write(path, json).map_err(|e| format!("write overlay: {e}"))
}

fn write_intendant_session_name(home: &Path, session_id: &str, name: &str) -> Result<(), String> {
    let dir = intendant_session_dir_from_home(home, session_id)
        .ok_or_else(|| format!("Intendant session {} not found", session_id))?;
    let meta_path = dir.join("session_meta.json");
    let raw =
        std::fs::read_to_string(&meta_path).map_err(|e| format!("read session metadata: {e}"))?;
    let mut meta: Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse session metadata: {e}"))?;
    let Some(obj) = meta.as_object_mut() else {
        return Err("session metadata is not a JSON object".to_string());
    };
    obj.insert("name".to_string(), Value::String(name.to_string()));
    let json =
        serde_json::to_string_pretty(&meta).map_err(|e| format!("serialize metadata: {e}"))?;
    crate::session_log::write_session_meta_atomic(&dir, &json)
        .map_err(|e| format!("write session metadata: {e}"))
}

fn intendant_session_dir_from_home(home: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id_looks_like_path(session_id) {
        return intendant_session_dir_from_slash_path(home, session_id);
    }

    let logs_dir = crate::platform::intendant_home_in(home).join("logs");
    let direct = logs_dir.join(session_id);
    if direct.is_dir() {
        return Some(direct);
    }

    let entries = std::fs::read_dir(logs_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(session_id) {
            return Some(path);
        }
        let meta_path = path.join("session_meta.json");
        let Ok(meta_str) = std::fs::read_to_string(meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&meta_str) else {
            continue;
        };
        let Some(meta_id) = meta.get("session_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if meta_id == session_id || meta_id.starts_with(session_id) {
            return Some(path);
        }
    }

    None
}

/// True when a session "id" is actually a filesystem path: absolute, or
/// containing '/' or the platform separator. Checking '/' alone would
/// misclassify Windows absolute paths (`C:\...`) as bare ids, while on
/// Unix a backslash stays what it is — a legal filename character.
/// Every resolver that accepts a path-form id must pair this with
/// [`intendant_session_dir_from_slash_path`] so the path stays anchored
/// to the logs root.
pub(crate) fn session_id_looks_like_path(session_id: &str) -> bool {
    Path::new(session_id).is_absolute()
        || session_id.contains('/')
        || session_id.contains(std::path::MAIN_SEPARATOR)
}

/// Resolve a path-form session id. The candidate and the logs root are
/// both canonicalized, and the candidate must land inside
/// `<home>/.intendant/logs` — symlinked homes still work, symlink and
/// `..` escapes do not.
pub(crate) fn intendant_session_dir_from_slash_path(
    home: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    let candidate = PathBuf::from(session_id);
    if !candidate.is_dir() {
        return None;
    }
    let logs_dir = crate::platform::intendant_home_in(home).join("logs");
    let logs_dir = std::fs::canonicalize(logs_dir).ok()?;
    let candidate = std::fs::canonicalize(candidate).ok()?;
    candidate.starts_with(&logs_dir).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_applies_external_session_name() {
        let home = tempfile::tempdir().unwrap();
        rename_session(home.path(), "claude-code", "abc123", "  Nice   name  ").unwrap();
        let mut sessions = vec![serde_json::json!({
            "source": "claude-code",
            "session_id": "abc123",
            "task": "Original task"
        })];

        apply_session_name_overlays(home.path(), &mut sessions);

        assert_eq!(sessions[0]["name"], "Nice name");
        assert_eq!(sessions[0]["task"], "Original task");
    }

    #[test]
    fn kimi_source_aliases_normalize_to_one_overlay_namespace() {
        for alias in ["kimi", "Kimi Code", "kimi-code", "kimi_code"] {
            assert_eq!(normalize_source(alias), "kimi");
        }
    }

    #[test]
    fn antigravity_and_retired_gemini_overlays_are_distinct() {
        let home = tempfile::tempdir().unwrap();
        rename_session(home.path(), "Antigravity", "same-id", "new").unwrap();
        rename_session(home.path(), "Gemini CLI", "same-id", "legacy").unwrap();
        for alias in ["agy", "Antigravity", "antigravity-cli"] {
            assert_eq!(normalize_source(alias), "agy");
            assert_eq!(
                external_session_name(home.path(), alias, "same-id").as_deref(),
                Some("new")
            );
        }
        assert_eq!(
            external_session_name(home.path(), "gemini", "same-id").as_deref(),
            Some("legacy")
        );
    }

    #[test]
    fn intendant_rename_updates_session_meta() {
        let home = tempfile::tempdir().unwrap();
        let session_dir = home.path().join(".intendant/logs/session-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("session_meta.json"),
            serde_json::json!({
                "session_id": "session-1",
                "created_at": "2026-05-20T00:00:00",
                "task": "Original task"
            })
            .to_string(),
        )
        .unwrap();

        rename_session(home.path(), "intendant", "session-1", "Renamed").unwrap();

        let meta: Value = serde_json::from_str(
            &std::fs::read_to_string(session_dir.join("session_meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["name"], "Renamed");
        assert_eq!(meta["task"], "Original task");
    }

    #[test]
    fn session_id_path_detection_is_platform_aware() {
        assert!(session_id_looks_like_path("/abs/olute"));
        assert!(session_id_looks_like_path("rel/ative"));
        assert!(!session_id_looks_like_path("abc123"));
        assert!(!session_id_looks_like_path("sess-2026.07.03"));
        #[cfg(windows)]
        {
            // Windows absolute paths use backslashes; contains('/') alone
            // misclassified them as bare ids.
            assert!(session_id_looks_like_path("C:\\Users\\x\\logs\\sess"));
            assert!(session_id_looks_like_path("rel\\ative"));
        }
        #[cfg(unix)]
        {
            // On Unix a backslash is a legal filename character, not a
            // separator — such an id stays a bare id.
            assert!(!session_id_looks_like_path("weird\\name"));
        }
    }

    #[test]
    fn intendant_slash_session_path_must_stay_under_logs_root() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let session_dir = outside.path().join("session-escape");
        std::fs::create_dir_all(&session_dir).unwrap();

        assert!(
            intendant_session_dir_from_slash_path(home.path(), &session_dir.to_string_lossy())
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn intendant_slash_session_path_rejects_symlink_escape() {
        let home = tempfile::tempdir().unwrap();
        let logs_dir = home.path().join(".intendant").join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_session = outside.path().join("session-escape");
        std::fs::create_dir_all(&outside_session).unwrap();
        let link = logs_dir.join("link-session");
        std::os::unix::fs::symlink(&outside_session, &link).unwrap();

        assert!(
            intendant_session_dir_from_slash_path(home.path(), &link.to_string_lossy()).is_none()
        );
    }
}
