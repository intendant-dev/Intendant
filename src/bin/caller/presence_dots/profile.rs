//! Read-only stable-dot/root cross-check. Provider-selected primary metadata
//! is discovery, not consent to bind Presence or to mutate that dot. No IDs,
//! names, account details, room contents, or raw responses enter the report.

use super::http::{HttpReport, ProfileClient, ProfileRoute};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::future::Future;

// No Debug/Serialize: these are private provider identities, not diagnostics.
#[derive(PartialEq, Eq)]
struct Selection {
    thread: String,
    generation: String,
    selected_at: String,
    // Optional internal aeon identity is NOT the TBO profile's route id.
    // Preserve it only for primary-selection consistency; never build a URL
    // or infer a stable profile, account or local authority from it.
    runtime_aeon: Option<String>,
    room: Option<String>,
}

struct Profile {
    dot: String,
    active_root: Option<String>,
    room: Option<String>,
}

// Controller-private identities. Never put these in diagnostic reports or
// treat them as local IAM; the test-dot journal is the only persistence edge.
pub(super) struct VerifiedDot {
    pub(super) dot: String,
    pub(super) root: String,
    pub(super) room: Option<String>,
}

pub(super) struct PrimarySnapshot {
    pub(super) identity: VerifiedDot,
    pub(super) selection_guard: String,
    pub(super) selected_thread: String,
    rotated: bool,
    room_linked: bool,
}

impl PrimarySnapshot {
    pub(super) fn room_linked(&self) -> bool {
        self.room_linked
    }
}

fn selection_guard(selection: &Selection) -> String {
    // Hash only the closed, validated consistency vocabulary. Unknown profile
    // keys, names, previews and unrelated account data are not retained.
    let closed = serde_json::json!([
        selection.thread,
        selection.generation,
        selection.selected_at,
        selection.runtime_aeon,
        selection.room
    ]);
    format!("{:x}", Sha256::digest(closed.to_string().as_bytes()))
}

pub(super) async fn read_selection_guard(client: &ProfileClient) -> Result<String, HttpReport> {
    let selection = selection_response(client.read(ProfileRoute::Primary).await?)?;
    Ok(selection_guard(&selection))
}

pub(super) async fn read_current_root(
    client: &ProfileClient,
    dot: &str,
) -> Result<String, HttpReport> {
    root_response(client.read(ProfileRoute::RootThread(dot)).await?)
}

/// Closed diagnostic vocabulary: field names are chosen here, and only JSON
/// type/contract booleans escape. Never copy a key, value, length, scalar or
/// parse error from a provider body into this observation.
#[derive(Debug, Serialize)]
pub(super) struct SchemaObservation {
    phase: &'static str,
    document_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    selection_type: Option<&'static str>,
    fields: Vec<SchemaField>,
}

#[derive(Debug, Serialize)]
struct SchemaField {
    name: &'static str,
    json_type: &'static str,
    contract_valid: bool,
}

fn json_type(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

impl SchemaObservation {
    fn new(
        phase: &'static str,
        document: &Value,
        value: &Value,
        checks: &[(&'static str, bool)],
    ) -> Self {
        Self {
            phase,
            document_type: json_type(Some(document)),
            selection_type: None,
            fields: checks
                .iter()
                .map(|&(name, contract_valid)| SchemaField {
                    name,
                    json_type: json_type(value.get(name)),
                    contract_valid,
                })
                .collect(),
        }
    }

    fn selection(document: &Value) -> Self {
        let null = Value::Null;
        let value = document.get("selection").unwrap_or(&null);
        let mut observed = Self::new(
            "primary_selection",
            document,
            value,
            &[
                (
                    "thread_id",
                    value
                        .get("thread_id")
                        .and_then(Value::as_str)
                        .is_some_and(valid_thread_id),
                ),
                ("generation", bounded_token(value, "generation").is_some()),
                ("selected_at", bounded_token(value, "selected_at").is_some()),
                (
                    "available",
                    value.get("available").is_some_and(Value::is_boolean),
                ),
                ("aeon_id", optional_opaque(value, "aeon_id").is_ok()),
                (
                    "messaging_room_id",
                    optional_id(value, "messaging_room_id", false).is_ok(),
                ),
            ],
        );
        observed.selection_type = Some(json_type(document.get("selection")));
        observed
    }

    fn profile(value: &Value) -> Self {
        Self::new(
            "dot_profile",
            value,
            value,
            &[
                (
                    "id",
                    value
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(valid_resource_id),
                ),
                (
                    "aeon_kind",
                    value.get("aeon_kind").and_then(Value::as_str) == Some("orbit"),
                ),
                (
                    "status",
                    value.get("status").and_then(Value::as_str) == Some("active"),
                ),
                (
                    "active_root_thread_id",
                    optional_id(value, "active_root_thread_id", true).is_ok(),
                ),
                (
                    "messaging_room_id",
                    optional_id(value, "messaging_room_id", false).is_ok(),
                ),
            ],
        )
    }

    fn root(value: &Value) -> Self {
        Self::new(
            "current_root",
            value,
            value,
            &[(
                "root_thread_id",
                matches!(value.get("root_thread_id"), Some(Value::Null))
                    || value
                        .get("root_thread_id")
                        .and_then(Value::as_str)
                        .is_some_and(valid_thread_id),
            )],
        )
    }
}

#[derive(Clone, Copy)]
enum Failure {
    SelectionSchema,
    PrimaryUnavailable,
    ProfileSchema,
    ProfileInactive,
    IdentityMismatch,
    RootSchema,
    RootUnavailable,
    RootChanged,
    SelectionChanged,
    RootMetadata,
}

impl Failure {
    fn report(self) -> HttpReport {
        let state = match self {
            Self::SelectionSchema => "primary_selection_schema_changed",
            Self::PrimaryUnavailable => "primary_dot_unavailable",
            Self::ProfileSchema => "dot_profile_schema_changed",
            Self::ProfileInactive => "dot_profile_inactive_or_unsupported",
            Self::IdentityMismatch => "dot_identity_mismatch",
            Self::RootSchema => "dot_root_schema_changed",
            Self::RootUnavailable => "dot_current_root_unavailable",
            Self::RootChanged => "dot_root_changed_during_inspection",
            Self::SelectionChanged => "primary_selection_changed_during_inspection",
            Self::RootMetadata => "dot_current_root_metadata_refused",
        };
        HttpReport::new(state, true, Some(200))
    }
}

// Plain atoms still validate room metadata. TBO ids have a different private
// contract: opaque strings encoded as ONE path component, never interpolated.
pub(super) fn valid_segment(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub(super) fn valid_resource_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id.trim() == id
        && !matches!(id, "." | "..")
        && !id.chars().any(char::is_control)
}

pub(super) fn valid_thread_id(id: &str) -> bool {
    // Require a canonical UUID path, not parse_str's braced/URN forms.
    id.len() == 36 && uuid::Uuid::parse_str(id).is_ok() && valid_segment(id)
}

fn optional_id(value: &Value, field: &str, thread: bool) -> Result<Option<String>, ()> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id))
            if if thread {
                valid_thread_id(id)
            } else {
                valid_segment(id)
            } =>
        {
            Ok(Some(id.clone()))
        }
        _ => Err(()),
    }
}

fn optional_opaque(value: &Value, field: &str) -> Result<Option<String>, ()> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() <= 256 && !s.chars().any(char::is_control) => {
            Ok(Some(s.clone()))
        }
        _ => Err(()),
    }
}

fn bounded_token(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
        .map(str::to_string)
}

fn parse_selection(value: &Value) -> Result<Selection, Failure> {
    let value = match value.get("selection") {
        Some(Value::Null) => return Err(Failure::PrimaryUnavailable),
        Some(value) if value.is_object() => value,
        _ => return Err(Failure::SelectionSchema),
    };
    match value.get("available").and_then(Value::as_bool) {
        Some(true) => {}
        Some(false) => return Err(Failure::PrimaryUnavailable),
        None => return Err(Failure::SelectionSchema),
    }
    let thread = value
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|id| valid_thread_id(id))
        .ok_or(Failure::SelectionSchema)?;
    Ok(Selection {
        thread: thread.into(),
        generation: bounded_token(value, "generation").ok_or(Failure::SelectionSchema)?,
        selected_at: bounded_token(value, "selected_at").ok_or(Failure::SelectionSchema)?,
        runtime_aeon: optional_opaque(value, "aeon_id").map_err(|_| Failure::SelectionSchema)?,
        room: optional_id(value, "messaging_room_id", false)
            .map_err(|_| Failure::SelectionSchema)?,
    })
}

fn parse_profile(value: &Value) -> Result<Profile, Failure> {
    if !value.is_object() {
        return Err(Failure::ProfileSchema);
    }
    let dot = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| valid_resource_id(id))
        .ok_or(Failure::ProfileSchema)?;
    let kind = value.get("aeon_kind").and_then(Value::as_str);
    let status = value.get("status").and_then(Value::as_str);
    if kind.is_none() || status.is_none() {
        return Err(Failure::ProfileSchema);
    }
    if kind != Some("orbit") || status != Some("active") {
        return Err(Failure::ProfileInactive);
    }
    Ok(Profile {
        dot: dot.into(),
        active_root: optional_id(value, "active_root_thread_id", true)
            .map_err(|_| Failure::ProfileSchema)?,
        room: optional_id(value, "messaging_room_id", false).map_err(|_| Failure::ProfileSchema)?,
    })
}

fn parse_root(value: &Value) -> Result<String, Failure> {
    match value.get("root_thread_id") {
        Some(Value::Null) => Err(Failure::RootUnavailable),
        Some(Value::String(id)) if valid_thread_id(id) => Ok(id.clone()),
        _ => Err(Failure::RootSchema),
    }
}

fn selection_response(value: Value) -> Result<Selection, HttpReport> {
    parse_selection(&value).map_err(|failure| {
        failure
            .report()
            .with_schema(SchemaObservation::selection(&value))
    })
}

fn profile_response(value: Value) -> Result<Profile, HttpReport> {
    parse_profile(&value).map_err(|failure| {
        failure
            .report()
            .with_schema(SchemaObservation::profile(&value))
    })
}

fn root_response(value: Value) -> Result<String, HttpReport> {
    parse_root(&value).map_err(|failure| {
        failure
            .report()
            .with_schema(SchemaObservation::root(&value))
    })
}

fn cross_check(
    selection: &Selection,
    selected_profile: &Profile,
    root: &str,
    current_profile: &Profile,
) -> Result<bool, Failure> {
    if selected_profile.dot != current_profile.dot {
        return Err(Failure::IdentityMismatch);
    }
    if [selected_profile, current_profile]
        .iter()
        .any(|p| p.active_root.as_deref().is_some_and(|id| id != root))
    {
        return Err(Failure::RootChanged);
    }
    let rooms: Vec<&str> = [
        selection.room.as_deref(),
        selected_profile.room.as_deref(),
        current_profile.room.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect();
    if rooms.iter().any(|room| room != &rooms[0]) {
        return Err(Failure::IdentityMismatch);
    }
    // Missing room metadata does not invalidate the stable dot. It also does
    // not establish an address for messaging, so keep that fact distinct.
    Ok(current_profile.room.is_some()
        && (selection.room.is_some() || selected_profile.room.is_some()))
}

pub(super) async fn diagnose<F, Fut>(client: &ProfileClient, verify_root: F) -> HttpReport
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    match inspect_primary(client, verify_root).await {
        Ok(snapshot) => HttpReport::identity_verified(snapshot.rotated, snapshot.room_linked),
        Err(report) => report,
    }
}

pub(super) async fn inspect_primary<F, Fut>(
    client: &ProfileClient,
    verify_root: F,
) -> Result<PrimarySnapshot, HttpReport>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let selection = selection_response(client.read(ProfileRoute::Primary).await?)?;
    let selected_profile = profile_response(
        client
            .read(ProfileRoute::ByThread(&selection.thread))
            .await?,
    )?;
    let root = root_response(
        client
            .read(ProfileRoute::RootThread(&selected_profile.dot))
            .await?,
    )?;
    let current_profile = profile_response(client.read(ProfileRoute::ByThread(&root)).await?)?;
    let room_linked = cross_check(&selection, &selected_profile, &root, &current_profile)
        .map_err(Failure::report)?;

    verify_root(root.clone())
        .await
        .map_err(|_| Failure::RootMetadata.report())?;

    // Roots and selections are mutable provider state. Reject observed drift
    // without automatic retry; these are consistency observations, not locks.
    let final_root = root_response(
        client
            .read(ProfileRoute::RootThread(&current_profile.dot))
            .await?,
    )?;
    if final_root != root {
        return Err(Failure::RootChanged.report());
    }
    let final_value = client.read(ProfileRoute::Primary).await?;
    let final_selection = parse_selection(&final_value).map_err(|_| {
        Failure::SelectionChanged
            .report()
            .with_schema(SchemaObservation::selection(&final_value))
    })?;
    if final_selection != selection {
        return Err(Failure::SelectionChanged.report());
    }
    Ok(PrimarySnapshot {
        rotated: root != selection.thread,
        room_linked,
        selection_guard: selection_guard(&selection),
        selected_thread: selection.thread,
        identity: VerifiedDot {
            dot: current_profile.dot,
            root,
            room: current_profile.room,
        },
    })
}

/// Resolve a dedicated, explicitly journaled TBO id. Never substitute the
/// current primary, a catalog candidate, or the opaque internal aeon id.
pub(super) async fn inspect_dedicated<F, Fut>(
    client: &ProfileClient,
    dot: &str,
    expected_label: &str,
    verify_root: F,
) -> Result<VerifiedDot, HttpReport>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let root = root_response(client.read(ProfileRoute::RootThread(dot)).await?)?;
    let value = client.read(ProfileRoute::ByThread(&root)).await?;
    if value.get("display_name").and_then(Value::as_str) != Some(expected_label) {
        return Err(HttpReport::new("test_dot_label_mismatch", true, Some(200)));
    }
    let profile = profile_response(value)?;
    if profile.dot != dot {
        return Err(Failure::IdentityMismatch.report());
    }
    if profile.active_root.as_deref().is_some_and(|id| id != root) {
        return Err(Failure::RootChanged.report());
    }
    verify_root(root.clone())
        .await
        .map_err(|_| Failure::RootMetadata.report())?;
    let final_root = root_response(client.read(ProfileRoute::RootThread(dot)).await?)?;
    if final_root != root {
        return Err(Failure::RootChanged.report());
    }
    Ok(VerifiedDot {
        dot: profile.dot,
        root,
        room: profile.room,
    })
}
