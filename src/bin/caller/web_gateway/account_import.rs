//! Import a login the owner selected in their own browser. No export API,
//! background discovery of login files, arbitrary destination or replacement.
//! Sending always requires an owner and credentials.manage. Receiving a
//! create-only file requires a direct full-control peer and cannot chain.
use super::PeerConnectionIdentity;
use super::{ApiResponse, JsonBody};
use crate::access::iam::AccessPrincipal;
use crate::peer::{
    access_policy,
    handle::PeerTransportClass,
    transport::{
        intendant::{PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE},
        pinning::format_fingerprint,
    },
    PeerHandle, PeerId, PeerRegistry, PeerSnapshot,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{io::Write, path::Path};

const INVALID: &str = "Choose a supported login file for this agent.";
const EXISTS: &str = "A login file already exists. Sign in on this computer to change accounts.";
const UNSAFE: &str =
    "The login directory is not private or uses a custom path. Use sign-in instead.";
const FAILED: &str =
    "Could not save the login. Check the account on this computer before retrying.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    provider: Provider,
    login: Value,
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Provider {
    Codex,
    Claude,
    Kimi,
    Pi,
    Agy,
}

impl Provider {
    fn destination(
        self,
    ) -> (
        &'static str,
        Option<&'static str>,
        &'static str,
        &'static str,
    ) {
        match self {
            Self::Agy => (
                "oauth:agy",
                None,
                ".gemini/antigravity-cli",
                "antigravity-oauth-token",
            ),
            Self::Codex => ("oauth:codex", Some("CODEX_HOME"), ".codex", "auth.json"),
            Self::Claude => (
                "oauth:claude-code",
                Some("CLAUDE_CONFIG_DIR"),
                ".claude",
                ".credentials.json",
            ),
            Self::Pi => (
                "oauth:pi",
                Some("PI_CODING_AGENT_DIR"),
                ".pi/agent",
                "auth.json",
            ),
            Self::Kimi => (
                "oauth:kimi",
                Some("KIMI_CODE_HOME"),
                ".kimi-code",
                "credentials/kimi-code.json",
            ),
        }
    }

    fn managed(self) -> bool {
        match self {
            Self::Codex => crate::codex_auth_ceremony::custody_refusal().is_some(),
            Self::Claude => crate::claude_auth_ceremony::custody_refusal().is_some(),
            Self::Kimi => crate::kimi_auth_ceremony::custody_refusal().is_some(),
            Self::Pi | Self::Agy => crate::credential_leases::kind_is_active(self.destination().0),
        }
    }
}

pub(super) fn owner(actor: &AccessPrincipal, hosted: bool) -> bool {
    !hosted
        && !actor.hosted_connect
        && (actor.is_owner_surface() || actor.is_enrolled_root_mtls_user_client())
}

/// The owner confirms this exact destination. The receiver's agent card
/// and caller-supplied URLs are never dialed. A loopback SSH forward is a
/// valid local route provided it has a single pinned mTLS identity.
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Destination {
    peer_id: String,
    label: String,
    origin: String,
    pin: String,
}

impl Destination {
    pub(super) fn connected(handle: &PeerHandle, snapshot: &PeerSnapshot) -> Option<Self> {
        let grant = snapshot.grant.as_ref()?;
        let link = snapshot.link.as_ref()?;
        if !handle.is_connected()
            || link.transport_class != PeerTransportClass::Direct
            || access_policy::profile_class(&grant.profile)
                != access_policy::ProfileClass::AdminPeer
        {
            return None;
        }
        let credentials = handle.transport_credentials();
        credentials.client_identity.as_ref()?;
        let policy = credentials.effective_tls_policy();
        let [pin] = policy.pins.as_slice() else {
            return None;
        };
        let mut url = url::Url::parse(&link.url).ok()?;
        if url.scheme() != "wss"
            || !matches!(url.path(), "/ws" | "/")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        url.set_scheme("https").ok()?;
        Some(Self {
            peer_id: snapshot.id.clone(),
            label: snapshot.label.clone(),
            origin: url.origin().ascii_serialization(),
            pin: format_fingerprint(pin),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendSelection {
    destination: Destination,
    selection: Import,
}

pub(crate) async fn import_agent_account(
    registry: Option<&PeerRegistry>,
    actor: &AccessPrincipal,
    hosted: bool,
    body: &str,
) -> ApiResponse {
    if !owner(actor, hosted) {
        return ApiResponse::json_error(
            403,
            "Open this computer’s trusted owner dashboard to copy an account.",
        );
    }
    if body.len() > crate::gateway_routes::ACCOUNT_IMPORT_BODY_CAP_BYTES {
        return ApiResponse::json_error(413, "Login file is too large.");
    }
    if let Ok(send) = serde_json::from_str::<SendSelection>(body) {
        let Ok(login) = project_login(&send.selection) else {
            return ApiResponse::json_error(400, INVALID);
        };
        let Some(handle) = send.destination.handle(registry) else {
            return ApiResponse::json_error(409, RECONNECT);
        };
        let provider = send.selection.provider;
        let result = send_selected(&handle, &send.destination, provider, login).await;
        crate::credential_audit::record_with_origin(
            "account_copy",
            provider.destination().0,
            "",
            &actor.id,
            if actor.is_owner_surface() {
                "local"
            } else {
                "direct"
            },
            if result.is_ok() {
                "saved"
            } else {
                "unconfirmed"
            }
            .to_string(),
        );
        return match result {
            Ok(()) if provider == Provider::Agy => agy_verified(),
            Ok(()) => saved(),
            Err(NOT_PORTABLE) => ApiResponse::json_error(422, NOT_PORTABLE),
            Err(message) => ApiResponse::json_error(409, message),
        };
    }
    save_selected(
        actor,
        body,
        if actor.is_owner_surface() {
            "local"
        } else {
            "direct"
        },
    )
}

const RECONNECT: &str = "The computer or its connection changed. Select it again.";
const REFUSED: &str = "Check that the computer is online, up to date and allows Full control.";
const UNCONFIRMED: &str = "Couldn’t confirm the result. Check the destination before trying again.";
const ACK: &str = "x-intendant-account";
const SKIPPED: &str = "Skipped. A login already exists on the destination.";
const NOT_PORTABLE: &str =
    "Antigravity did not accept the copy. Nothing was saved. Use Sign in instead.";
const AGY_MAX_BYTES: usize = 16 * 1024;

impl Destination {
    pub(super) fn handle(&self, registry: Option<&PeerRegistry>) -> Option<PeerHandle> {
        registry?.get(&PeerId(self.peer_id.clone()))
    }

    /// All callers supply a static Intendant route, never a user URL.
    pub(super) fn post(
        &self,
        handle: &PeerHandle,
        path: &'static str,
    ) -> Result<reqwest::RequestBuilder, &'static str> {
        let target = Destination::connected(handle, &handle.snapshot())
            .filter(|d| d == self)
            .ok_or(RECONNECT)?;
        let creds = handle.transport_credentials();
        let policy = creds.effective_tls_policy();
        let [leaf] = policy.pins.as_slice() else {
            return Err(RECONNECT);
        };
        if format_fingerprint(leaf) != target.pin {
            return Err(RECONNECT);
        }
        let config = creds
            .tls
            .client_config_for_policy(
                &policy,
                Some(creds.client_identity.as_ref().ok_or(RECONNECT)?),
            )
            .ok()
            .flatten()
            .ok_or(RECONNECT)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(8))
            .use_preconfigured_tls((*config).clone())
            .build()
            .map_err(|_| RECONNECT)?;

        let mut request = client
            .post(format!("{}{path}", target.origin))
            .header(PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE);
        if let Some(token) = &creds.bearer_token {
            request = request.bearer_auth(token);
        }
        Ok(request)
    }
}

/// Never forward an arbitrary request, follow a redirect, relay a response
/// body or fall back to local storage. Check the recipient before sending any
/// login data, then the recipient checks the live grant again on the write.
async fn send_selected(
    handle: &PeerHandle,
    expected: &Destination,
    provider: Provider,
    login: Value,
) -> Result<(), &'static str> {
    let post = || expected.post(handle, "/api/agent-accounts/receive");
    let (prepare, expected_ack) = if provider == Provider::Agy {
        (json!({"prepare":"agy"}), "agy-ready")
    } else {
        (json!({}), "ready")
    };
    let check = post()?.json(&prepare).send().await.map_err(|_| REFUSED)?;
    if check.status().as_u16() == 409 && check.headers().get(ACK).is_some_and(|v| v == "exists") {
        return Err(SKIPPED);
    }
    if check.status() != reqwest::StatusCode::OK
        || !check.headers().get(ACK).is_some_and(|v| v == expected_ack)
    {
        return Err(REFUSED);
    }
    if Destination::connected(handle, &handle.snapshot()).as_ref() != Some(expected) {
        return Err(RECONNECT);
    }
    let reply = post()?
        .timeout(std::time::Duration::from_secs(20))
        .json(&json!({"provider":provider, "login":login}))
        .send()
        .await
        .map_err(|_| UNCONFIRMED)?;
    match reply.status().as_u16() {
        200 if reply.headers().get(ACK).is_some_and(|v| {
            v == if provider == Provider::Agy {
                "agy-verified"
            } else {
                "saved"
            }
        }) =>
        {
            Ok(())
        }
        422 if provider == Provider::Agy => Err(NOT_PORTABLE),
        403 => Err(REFUSED),
        400 => Err(INVALID),
        409 if reply.headers().get(ACK).is_some_and(|v| v == "exists") => Err(SKIPPED),
        409 => Err(
            "The destination cannot save this login. Check its account settings or sign in there.",
        ),
        _ => Err(UNCONFIRMED),
    }
}

pub(super) fn direct_full_control(
    cert_dir: &Path,
    actor: &AccessPrincipal,
    peer: Option<&PeerConnectionIdentity>,
    direct: bool,
) -> bool {
    direct
        && !actor.hosted_connect
        && peer.is_some_and(|p| {
            p.class.is_peer()
                && p.record.filesystem_scope().is_none()
                && matches!(access_policy::lookup_identity(cert_dir, &p.fingerprint),
            Ok(Some(current)) if current == p.record && current.filesystem_scope().is_none())
        })
}

pub(super) async fn receive(
    project: Option<&Path>,
    cert_dir: &Path,
    actor: &AccessPrincipal,
    peer: Option<&PeerConnectionIdentity>,
    direct: bool,
    body: &str,
) -> ApiResponse {
    let authorized = direct_full_control(cert_dir, actor, peer, direct);
    if !authorized {
        return ApiResponse::json_error(403, REFUSED);
    }
    if body.trim() == "{}" {
        return ApiResponse::Json {
            status: 200,
            body: JsonBody::Value(json!({"ready":true})),
            headers: vec![(ACK, "ready".into()), ("Cache-Control", "no-store".into())],
        };
    }
    // Only the versioned Antigravity preflight permits the sender to
    // transmit the opaque profile. Earlier receivers will refuse this.
    if serde_json::from_str::<Value>(body).is_ok_and(|v| v == json!({"prepare":"agy"})) {
        return match agy_destination(project).await {
            Ok(_) => ApiResponse::Json {
                status: 200,
                body: JsonBody::Value(json!({"ready":true})),
                headers: vec![
                    (ACK, "agy-ready".into()),
                    ("Cache-Control", "no-store".into()),
                ],
            },
            Err(message) => agy_error(message),
        };
    }
    // The receiver accepts a selection, never a forwarding destination.
    let Ok(request) = serde_json::from_str::<Import>(body) else {
        return ApiResponse::json_error(400, INVALID);
    };
    if request.provider == Provider::Agy {
        let Ok(_change) = super::account_action::CHANGE.try_lock() else {
            return agy_error(REFUSED);
        };
        let result = verify_and_install_agy(project, &request, || {
            direct_full_control(cert_dir, actor, peer, direct)
        })
        .await;
        crate::credential_audit::record_with_origin(
            "account_import",
            "oauth:agy",
            "",
            &actor.id,
            "peer",
            if result.is_ok() {
                "verified"
            } else {
                "refused"
            }
            .to_string(),
        );
        return result.map_or_else(agy_error, |()| agy_verified());
    }
    let mut response = save_selected(actor, body, "peer");
    if let ApiResponse::Json {
        status,
        body: JsonBody::Value(value),
        headers,
    } = &mut response
    {
        if *status == 200 {
            headers.push((ACK, "saved".into()));
        } else if value["error"] == EXISTS {
            headers.push((ACK, "exists".into()));
        }
    }
    response
}

fn agy_verified() -> ApiResponse {
    ApiResponse::Json {
        status: 200,
        body: JsonBody::Value(json!({"saved":true,"verified":true})),
        headers: vec![
            (ACK, "agy-verified".into()),
            ("Cache-Control", "no-store".into()),
        ],
    }
}

fn agy_error(message: &'static str) -> ApiResponse {
    let status = match message {
        INVALID => 400,
        NOT_PORTABLE => 422,
        REFUSED => 403,
        _ => 409,
    };
    let mut response = ApiResponse::json_error(status, message);
    if let ApiResponse::Json { headers, .. } = &mut response {
        headers.push(("Cache-Control", "no-store".into()));
        if message == EXISTS {
            headers.push((ACK, "exists".into()));
        }
    }
    response
}

fn agy_bytes(login: &Value) -> Result<Vec<u8>, &'static str> {
    let object = login
        .as_object()
        .filter(|obj| obj.len() == 1)
        .ok_or(INVALID)?;
    let encoded = object
        .get("profile")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= AGY_MAX_BYTES.div_ceil(3) * 4)
        .ok_or(INVALID)?;
    let bytes = BASE64.decode(encoded).map_err(|_| INVALID)?;
    if bytes.is_empty() || bytes.len() > AGY_MAX_BYTES || bytes.iter().all(u8::is_ascii_whitespace)
    {
        return Err(INVALID);
    }
    Ok(bytes)
}

async fn agy_destination(project: Option<&Path>) -> Result<std::path::PathBuf, &'static str> {
    if Provider::Agy.managed() || crate::auth_ceremony::manager().live_provider().is_some() {
        return Err(REFUSED);
    }
    let home = standard_home(Provider::Agy).ok_or(UNSAFE)?;
    let (_, _, directory, file) = Provider::Agy.destination();
    if home.join(directory).join(file).symlink_metadata().is_ok() {
        return Err(EXISTS);
    }
    match super::routes_agy_auth::logged_in(project).await {
        Some(false) => Ok(home),
        Some(true) => Err(EXISTS),
        None => Err(REFUSED),
    }
}

async fn verify_and_install_agy(
    project: Option<&Path>,
    request: &Import,
    still_allowed: impl Fn() -> bool,
) -> Result<(), &'static str> {
    agy_bytes(&request.login)?;
    let home = agy_destination(project).await?;
    let trial = tempfile::Builder::new()
        .prefix("intendant-login-")
        .tempdir()
        .map_err(|_| FAILED)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(trial.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(|_| UNSAFE)?;
    }
    #[cfg(windows)]
    crate::platform::set_owner_private_permissions(trial.path()).map_err(|_| UNSAFE)?;
    // An OS login, shared service or cache must not pass the test by itself.
    if super::routes_agy_auth::login_status_in(Some(trial.path())).await != Some(false) {
        return Err(REFUSED);
    }
    save(trial.path(), request)?;
    if super::routes_agy_auth::login_status_in(Some(trial.path())).await != Some(true) {
        return Err(NOT_PORTABLE);
    }
    // A CLI may rotate its credential while checking. Never install stale
    // input or adopt unrelated output from the verification process.
    let staged = login_path(trial.path(), Provider::Agy)?;
    if crate::platform::path_leaf_is_symlink_or_reparse(&staged).unwrap_or(true)
        || std::fs::read(&staged).map_err(|_| NOT_PORTABLE)? != agy_bytes(&request.login)?
    {
        return Err(NOT_PORTABLE);
    }
    trial.close().map_err(|_| FAILED)?;
    if agy_destination(project).await? != home || !still_allowed() {
        return Err(REFUSED);
    }
    save(&home, request)
}

fn saved() -> ApiResponse {
    ApiResponse::Json {
        status: 200,
        body: JsonBody::Value(json!({"saved": true})),
        headers: vec![("Cache-Control", "no-store".into())],
    }
}

fn standard_home(provider: Provider) -> Option<std::path::PathBuf> {
    // A daemon without a real home must not write credentials to a
    // platform fallback such as /tmp.
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
    else {
        return None;
    };
    let (_, variable, directory, _) = provider.destination();
    if variable
        .and_then(std::env::var_os)
        .filter(|v| !v.is_empty())
        .is_some_and(|dir| Path::new(&dir) != home.join(directory))
    {
        return None;
    }
    Some(home)
}

// Current Kimi Code has no noninteractive logout verb. Forget only
// this login. Preserve the provider configuration, workspace and sessions.
pub(super) fn remove_kimi_login() -> bool {
    let Some(home) = standard_home(Provider::Kimi) else {
        return false;
    };
    let (_, _, directory, file) = Provider::Kimi.destination();
    if !home.join(directory).join(file).is_file() {
        return false;
    }
    let Ok(path) = login_path(&home, Provider::Kimi) else {
        return false;
    };
    if !path.is_file() || crate::platform::path_leaf_is_symlink_or_reparse(&path).unwrap_or(true) {
        return false;
    }
    std::fs::remove_file(path).is_ok()
}

fn save_selected(actor: &AccessPrincipal, body: &str, origin: &str) -> ApiResponse {
    let Ok(_change) = super::account_action::CHANGE.try_lock() else {
        return ApiResponse::json_error(409, "Finish the current account change first.");
    };
    let Ok(request) = serde_json::from_str::<Import>(body) else {
        return ApiResponse::json_error(400, INVALID);
    };
    let provider = request.provider;
    if provider == Provider::Agy {
        return ApiResponse::json_error(400, "Choose Antigravity on the sending Mac.");
    }
    if cfg!(target_os = "macos") && provider == Provider::Claude {
        return ApiResponse::json_error(
            409,
            "Use Claude sign-in on macOS to save the login in Keychain.",
        );
    }
    if crate::auth_ceremony::manager().live_provider().is_some() || provider.managed() {
        return ApiResponse::json_error(
            409,
            "Finish sign-in or end managed access for this account first.",
        );
    }
    let Some(home) = standard_home(provider) else {
        return ApiResponse::json_error(409, UNSAFE);
    };
    let kind = provider.destination().0;
    let outcome = save(&home, &request);
    crate::credential_audit::record_with_origin(
        "account_import",
        kind,
        "",
        &actor.id,
        origin,
        if outcome.is_ok() { "saved" } else { "refused" }.to_string(),
    );
    match outcome {
        Ok(()) => saved(),
        Err(message) => {
            ApiResponse::json_error(if message == INVALID { 400 } else { 409 }, message)
        }
    }
}

// A CLI login store can contain unrelated MCP secrets or credentials for
// additional services. Keep only fields belonging to the selected OAuth login.
fn project_login(request: &Import) -> Result<Value, &'static str> {
    let raw = &request.login;
    let (tokens, access, refresh, metadata): (&Value, _, _, &[&str]) = match request.provider {
        Provider::Agy => {
            agy_bytes(raw)?;
            return Ok(raw.clone());
        }
        Provider::Pi => {
            // A Pi file may also contain other accounts or a command that
            // resolves a secret. Only a literal OpenRouter key can travel.
            let entry = &raw["openrouter"];
            let key = entry["key"]
                .as_str()
                .filter(|k| {
                    k.starts_with("sk-or-")
                        && k.len() > 6
                        && k.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                })
                .ok_or(INVALID)?;
            if entry["type"] != "api_key" {
                return Err(INVALID);
            }
            return Ok(json!({"openrouter":{"type":"api_key","key":key}}));
        }
        Provider::Codex => {
            if !raw["OPENAI_API_KEY"].is_null()
                || !matches!(raw["auth_mode"].as_str(), None | Some("chatgpt"))
            {
                return Err(INVALID);
            }
            (
                &raw["tokens"],
                "access_token",
                "refresh_token",
                &["account_id", "id_token"],
            )
        }
        Provider::Claude => (
            &raw["claudeAiOauth"],
            "accessToken",
            "refreshToken",
            &["expiresAt", "subscriptionType", "rateLimitTier", "scopes"],
        ),
        Provider::Kimi => (
            raw,
            "access_token",
            "refresh_token",
            &["expires_at", "expires_in", "token_type", "scope"],
        ),
    };
    let mut login = json!({});
    for key in [access, refresh] {
        let value = tokens[key]
            .as_str()
            .filter(|v| !v.trim().is_empty() && !v.chars().any(char::is_control))
            .ok_or(INVALID)?;
        login[key] = json!(value);
    }
    for &key in metadata {
        let value = &tokens[key];
        if value.is_null() {
            continue;
        }
        let valid = match key {
            "scopes" => value
                .as_array()
                .is_some_and(|a| a.iter().all(Value::is_string)),
            "expiresAt" | "expires_at" | "expires_in" => value.is_number(),
            _ => value.is_string(),
        };
        if !valid {
            return Err(INVALID);
        }
        login[key] = value.clone();
    }
    Ok(match request.provider {
        Provider::Codex => {
            let mut file = json!({"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":login});
            if let Some(last) = raw["last_refresh"].as_str() {
                file["last_refresh"] = json!(last);
            }
            file
        }
        Provider::Claude => json!({"claudeAiOauth":login}),
        Provider::Kimi => login,
        Provider::Pi | Provider::Agy => unreachable!("handled above"),
    })
}

fn private_parent(path: &Path) -> Result<(), &'static str> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {
            #[cfg(windows)]
            crate::platform::set_owner_private_permissions(path).map_err(|_| UNSAFE)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(UNSAFE),
    }
    if crate::platform::path_leaf_is_symlink_or_reparse(path).map_err(|_| UNSAFE)? || !path.is_dir()
    {
        return Err(UNSAFE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).map_err(|_| UNSAFE)?;
        if meta.uid() != crate::platform::unix_effective_uid() || meta.mode() & 0o022 != 0 {
            return Err(UNSAFE);
        }
    }
    #[cfg(windows)]
    crate::platform::validate_owner_private_permissions(path).map_err(|_| UNSAFE)?;
    Ok(())
}

fn login_path(home: &Path, provider: Provider) -> Result<std::path::PathBuf, &'static str> {
    if !home.is_absolute() {
        return Err(UNSAFE);
    }
    let (_, _, directory, file) = provider.destination();
    let mut parent = home.canonicalize().map_err(|_| UNSAFE)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = parent.metadata().map_err(|_| UNSAFE)?;
        if meta.uid() != crate::platform::unix_effective_uid() || meta.mode() & 0o022 != 0 {
            return Err(UNSAFE);
        }
    }
    for component in Path::new(directory).iter() {
        parent.push(component);
        private_parent(&parent)?;
    }
    if let Some(dir) = Path::new(file)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        parent.push(dir);
        private_parent(&parent)?;
    }
    let path = parent.join(Path::new(file).file_name().ok_or(UNSAFE)?);
    Ok(path)
}

// Pi leaves auth.json in place after logout and may share it with
// other providers. Coordinate with its proper-lockfile writer, insert
// only a previously absent provider, and never replace an existing key.
struct PiWriteLock(std::path::PathBuf);
impl Drop for PiWriteLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}
fn save(home: &Path, request: &Import) -> Result<(), &'static str> {
    let mut login = project_login(request)?;
    let path = login_path(home, request.provider)?;
    let parent = path.parent().ok_or(UNSAFE)?;
    let mut old = None;
    let mut lock = None;
    if std::fs::symlink_metadata(&path).is_ok() {
        if request.provider != Provider::Pi {
            return Err(EXISTS);
        }
        let dir = path.with_extension("json.lock");
        std::fs::create_dir(&dir).map_err(|_| FAILED)?;
        lock = Some(PiWriteLock(dir));
        let meta = std::fs::symlink_metadata(&path).map_err(|_| UNSAFE)?;
        if !meta.is_file()
            || meta.len() > 131072
            || crate::platform::path_leaf_is_symlink_or_reparse(&path).unwrap_or(true)
        {
            return Err(UNSAFE);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != crate::platform::unix_effective_uid() || meta.mode() & 0o022 != 0 {
                return Err(UNSAFE);
            }
        }
        #[cfg(windows)]
        crate::platform::validate_owner_private_permissions(&path).map_err(|_| UNSAFE)?;
        let bytes = std::fs::read(&path).map_err(|_| UNSAFE)?;
        let mut existing: Value = serde_json::from_slice(&bytes).map_err(|_| UNSAFE)?;
        if !existing.is_object() || existing.get("openrouter").is_some() {
            return Err(EXISTS);
        }
        existing["openrouter"] = login["openrouter"].take();
        login = existing;
        old = Some(bytes);
    }
    // Make a private sibling before writing anything, then publish only if
    // the CLI (or a concurrent owner import) hasn't won the race.
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| FAILED)?;
    #[cfg(windows)]
    crate::platform::set_owner_private_permissions(temp.path()).map_err(|_| UNSAFE)?;
    if request.provider == Provider::Agy {
        temp.write_all(&agy_bytes(&login)?).map_err(|_| FAILED)?;
    } else {
        serde_json::to_writer(&mut temp, &login).map_err(|_| FAILED)?;
    }
    temp.flush().map_err(|_| FAILED)?;
    temp.as_file().sync_all().map_err(|_| FAILED)?;
    if let Some(bytes) = old {
        if std::fs::read(&path).map_err(|_| FAILED)? != bytes {
            return Err(FAILED);
        }
        temp.persist(&path).map_err(|_| FAILED)?;
        drop(lock);
        return Ok(());
    }
    temp.persist_noclobber(&path).map_err(|e| {
        if e.error.kind() == std::io::ErrorKind::AlreadyExists {
            EXISTS
        } else {
            FAILED
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_home() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    #[test]
    fn import_requires_owner_even_with_a_broad_profile() {
        let mut user = AccessPrincipal::root_dashboard_session("test", "dashboard");
        assert!(owner(&user, false));
        assert!(!owner(&user, true));
        user.hosted_connect = true;
        assert!(!owner(&user, false));
        let peer = AccessPrincipal::peer_daemon("aa".repeat(32), "test", "peer-root", "test");
        assert!(!owner(&peer, false));
        assert!(!crate::peer::access_policy::profile_allows_operation(
            "peer-root",
            crate::peer::access_policy::PeerOperation::CredentialsManage
        ));
    }

    #[test]
    fn import_is_create_only_and_excludes_other_secrets() {
        let home = private_home();
        for (provider, login) in [
            (
                Provider::Codex,
                json!({"tokens":{"access_token":"fixture","refresh_token":"mock"},"unrelated":"other"}),
            ),
            (
                Provider::Claude,
                json!({"claudeAiOauth":{"accessToken":"fixture","refreshToken":"mock","scopes":["read"]},"mcpOAuth":{"example":"other"}}),
            ),
            (
                Provider::Kimi,
                json!({"access_token":"fixture","refresh_token":"mock","expires_at":1234,"extra":"other"}),
            ),
        ] {
            let request = Import { provider, login };
            save(home.path(), &request).unwrap();
            let (_, _, directory, file) = provider.destination();
            let path = home.path().join(directory).join(file);
            let bytes = std::fs::read_to_string(&path).unwrap();
            assert!(bytes.contains("fixture") && !bytes.contains("other"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
            assert_eq!(save(home.path(), &request), Err(EXISTS));
            assert_eq!(std::fs::read_to_string(path).unwrap(), bytes);
        }
    }

    #[test]
    fn pi_import_keeps_only_the_selected_static_openrouter_key() {
        let home = private_home();
        let request = |key: &str| Import {
            provider: Provider::Pi,
            login: json!({
                "openrouter":{"type":"api_key","key":key,"unrelated":"omit"},
                "another":{"type":"api_key","key":"omit"}
            }),
        };
        for invalid in ["!cat something", "OPENROUTER_API_KEY", "sk-or-!unsafe", ""] {
            assert_eq!(save(home.path(), &request(invalid)), Err(INVALID));
        }
        assert!(!home.path().join(".pi").exists());
        let selected = request("sk-or-offline-fixture");
        save(home.path(), &selected).unwrap();
        let data = std::fs::read(home.path().join(".pi/agent/auth.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&data).unwrap(),
            json!({"openrouter":{"type":"api_key","key":"sk-or-offline-fixture"}})
        );
        assert_eq!(save(home.path(), &selected), Err(EXISTS));
    }

    #[test]
    fn pi_reconnect_after_logout_preserves_existing_providers() {
        let home = private_home();
        let file = login_path(home.path(), Provider::Pi).unwrap();
        let login = Import {
            provider: Provider::Pi,
            login: json!({"openrouter":{"type":"api_key","key":"sk-or-offline-test"}}),
        };
        for previous in [
            json!({}),
            json!({"elsewhere":{"type":"api_key","key":"fixture"}}),
        ] {
            std::fs::write(&file, previous.to_string()).unwrap();
            std::fs::create_dir(file.with_extension("json.lock")).unwrap();
            assert_eq!(save(home.path(), &login), Err(FAILED));
            std::fs::remove_dir(file.with_extension("json.lock")).unwrap();
            save(home.path(), &login).unwrap();
            let actual: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(actual["elsewhere"], previous["elsewhere"]);
            assert_eq!(actual["openrouter"], login.login["openrouter"]);
            assert_eq!(save(home.path(), &login), Err(EXISTS));
        }
    }

    #[test]
    fn agy_import_is_bounded_opaque_and_create_only() {
        let home = private_home();
        let sample = [0x80, 0, 1, 0xff, 10];
        for malformed in [
            json!({}),
            json!({"profile":""}),
            json!({"profile":"!!!"}),
            json!({"profile":"IA=="}),
            json!({"profile":BASE64.encode(sample),"extra":true}),
            json!({"profile":BASE64.encode(vec![4;AGY_MAX_BYTES+1])}),
        ] {
            assert_eq!(agy_bytes(&malformed), Err(INVALID));
        }
        let req = Import {
            provider: Provider::Agy,
            login: json!({"profile":BASE64.encode(sample)}),
        };
        save(home.path(), &req).unwrap();
        let path = home
            .path()
            .join(".gemini/antigravity-cli/antigravity-oauth-token");
        assert_eq!(std::fs::read(&path).unwrap(), sample);
        assert_eq!(save(home.path(), &req), Err(EXISTS));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn rejected_input_has_no_effect_or_secret_echo() {
        let home = private_home();
        for login in [
            json!({"OPENAI_API_KEY":"sensitive","tokens":{"access_token":"mock","refresh_token":"mock"}}),
            json!({"tokens":{"refresh_token":"sensitive"}}),
        ] {
            assert_eq!(
                save(
                    home.path(),
                    &Import {
                        provider: Provider::Codex,
                        login
                    }
                ),
                Err(INVALID)
            );
        }
        assert!(!home.path().join(".codex").exists());
        assert!(serde_json::from_str::<Import>(
            r#"{"provider":"codex","login":{},"path":"elsewhere"}"#
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn linked_cli_home_is_refused() {
        let home = private_home();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), home.path().join(".codex")).unwrap();
        let request = Import {
            provider: Provider::Codex,
            login: json!({"tokens":{"access_token":"example","refresh_token":"fake"}}),
        };
        assert_eq!(save(home.path(), &request), Err(UNSAFE));
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }
}
