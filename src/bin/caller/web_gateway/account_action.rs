//! One target for agent accounts. A trusted owner may choose an existing
//! pinned connection. A recipient has fixed verbs and no next hop.
use super::{account_import::Destination, routes_agy_auth, ApiResponse, InstallAccess, JsonBody};
use crate::{
    auth_ceremony::{manager, Provider, StartRefusal},
    claude_auth_ceremony as claude, codex_auth_ceremony as codex,
    external_agent::{self, AgentBackend as Agent},
    kimi_auth_ceremony as kimi,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{path::Path, process::Stdio, time::Duration};

const LOST: &str =
    "The computer is unavailable or its connection changed. Reconnect and try again.";
const BUSY: &str = "Finish the current sign-in on this computer first.";
const MANAGED: &str =
    "This account uses managed credentials. End managed access before changing accounts.";
const INVALID: &str = "Choose a supported account action.";

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Start,
    Poll,
    Code,
    Cancel,
    SignOut,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<Destination>,
    action: Action,
    provider: Option<Agent>,
    flow: Option<uuid::Uuid>,
    code: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Account {
    provider: Agent,
    installed: bool,
    signed_in: Option<bool>,
    managed: bool,
    incomplete: bool,
}

fn reply(body: Value) -> ApiResponse {
    ApiResponse::Json {
        status: 200,
        body: JsonBody::Value(body),
        headers: vec![("Cache-Control", "no-store".into())],
    }
}

pub(crate) async fn account_action_response(
    access: InstallAccess<'_>,
    actor: &str,
    project: Option<&Path>,
    body: &str,
) -> ApiResponse {
    if matches!(access, InstallAccess::IndividualOnly) {
        return ApiResponse::json_error(
            403,
            "Use the owner dashboard or a direct Full control connection.",
        );
    }
    if body.len() > crate::gateway_routes::ACCOUNT_IMPORT_BODY_CAP_BYTES {
        return ApiResponse::json_error(413, INVALID);
    }
    let Ok(mut req) = serde_json::from_str::<Request>(body) else {
        return ApiResponse::json_error(400, INVALID);
    };
    if (req.action == Action::List) != req.provider.is_none()
        || (req.action == Action::Code) != req.code.is_some()
        || matches!(
            req.action,
            Action::Start | Action::Poll | Action::Code | Action::Cancel
        ) != req.flow.is_some()
    {
        return ApiResponse::json_error(400, INVALID);
    }
    if let Some(target) = req.destination.take() {
        let InstallAccess::Owner(registry) = access else {
            return ApiResponse::json_error(403, "Only the owner can choose a destination.");
        };
        let Some(handle) = target.handle(registry) else {
            return ApiResponse::json_error(409, LOST);
        };
        return match forward(&handle, &target, req).await {
            Ok(value) => reply(value),
            Err((status, msg)) => ApiResponse::json_error(status, msg),
        };
    }
    let Some(agent) = req.provider else {
        return inventory(project).await;
    };
    if req.action == Action::SignOut {
        let response = sign_out(&agent, project).await;
        crate::credential_audit::record_with_origin(
            "account_sign_out",
            &format!("oauth:{}", agent.as_short_str()),
            "",
            actor,
            if matches!(access, InstallAccess::DirectFullControl) {
                "peer"
            } else {
                "direct"
            },
            if matches!(&response, ApiResponse::Json { status: 200, .. }) {
                "signed_out"
            } else {
                "refused"
            }
            .into(),
        );
        return response;
    }
    let Some(provider) = provider_of(&agent) else {
        return ApiResponse::json_error(400, INVALID);
    };
    let Some(flow) = req.flow else {
        return ApiResponse::json_error(400, INVALID);
    };
    let binding = format!("{actor}/{flow}");
    match req.action {
        Action::Start => {
            let Ok(_lock) = CHANGE.try_lock() else {
                return ApiResponse::json_error(409, BUSY);
            };
            if managed(&agent) {
                return ApiResponse::json_error(403, MANAGED);
            }
            match start(provider, project, binding.clone()) {
                Ok(()) => {}
                Err(StartRefusal::Busy) => return ApiResponse::json_error(409, BUSY),
                Err(StartRefusal::BadRequest(_)) => return ApiResponse::json_error(400, INVALID),
                Err(StartRefusal::Spawn(_)) => {
                    return ApiResponse::json_error(
                        502,
                        "Unable to start sign-in. Check the agent installation.",
                    )
                }
            }
        }
        Action::Code if matches!(provider, Provider::Claude | Provider::Agy) => {
            if manager()
                .submit_bound(
                    provider,
                    req.code.as_deref().unwrap_or_default(),
                    Some(&binding),
                )
                .is_err()
            {
                return ApiResponse::json_error(
                    409,
                    "Check the code and make sure this sign-in is still active.",
                );
            }
        }
        Action::Cancel => {
            if manager().cancel_bound(provider, Some(&binding)).is_err() {
                return ApiResponse::json_error(409, "This sign-in is no longer active.");
            }
        }
        Action::Poll => {}
        _ => return ApiResponse::json_error(400, INVALID),
    }
    let state = manager().bound_status(provider, Some(&binding));
    if state["phase"] == "idle" {
        return ApiResponse::json_error(409, "This sign-in ended. Start a new sign-in.");
    }
    reply(state)
}

fn provider_of(agent: &Agent) -> Option<Provider> {
    match agent {
        Agent::ClaudeCode => Some(Provider::Claude),
        Agent::Codex => Some(Provider::Codex),
        Agent::Kimi => Some(Provider::Kimi),
        Agent::Agy => Some(Provider::Agy),
        Agent::Pi => None,
    }
}

fn managed(agent: &Agent) -> bool {
    match agent {
        Agent::ClaudeCode => claude::custody_refusal().is_some(),
        Agent::Codex => codex::custody_refusal().is_some(),
        Agent::Kimi => kimi::custody_refusal().is_some(),
        Agent::Agy => crate::credential_leases::kind_is_active("oauth:agy"),
        Agent::Pi => crate::credential_leases::kind_is_active("oauth:pi"),
    }
}

fn start(provider: Provider, project: Option<&Path>, binding: String) -> Result<(), StartRefusal> {
    match provider {
        Provider::Claude => claude::start_ceremony(
            &claude::configured_claude_command(project),
            claude::SUPPORTED_MODE,
            Some(binding),
        ),
        Provider::Codex => codex::start_ceremony(
            &codex::configured_codex_command(project),
            codex::SUPPORTED_MODE,
            Some(binding),
        ),
        Provider::Kimi => kimi::start_ceremony(
            &kimi::configured_kimi_command(project),
            kimi::SUPPORTED_MODE,
            Some(binding),
        ),
        Provider::Agy => {
            let id = manager().begin_bound(provider, "google", Some(binding))?;
            routes_agy_auth::spawn_login(id, &routes_agy_auth::command(project)).map_err(|err| {
                manager().spawn_failed(id, err.clone());
                StartRefusal::Spawn(err)
            })
        }
    }
}

// Only the official CLI and a fixed argument list. Never run a project
// override as a side effect of viewing the page. Output stays with the CLI.
async fn command_ok(agent: &Agent, program: &str, args: &[&str]) -> Option<bool> {
    let mut command = external_agent::spawn_backend_command(agent, program);
    external_agent::apply_external_child_env_policy(&mut command);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(7), command.status())
        .await
        .ok()?
        .ok()?
        .code()?
    {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

async fn inventory(project: Option<&Path>) -> ApiResponse {
    let cfg = project
        .and_then(|path| crate::project::Project::from_root(path.to_owned()).ok())
        .map(|p| p.config.agent)
        .unwrap_or_default();
    let home = crate::platform::home_dir();
    let rows = external_agent::backend_availability(&cfg, &home);
    let queries = rows.into_iter().map(|r| async move {
        let mut signed = r.local_login;
        let is_managed = r.leased || managed(&r.backend);
        if r.installed && !is_managed {
            signed = match (&r.backend, r.command.as_str()) {
                (Agent::Agy, "agy") => routes_agy_auth::logged_in(project).await,
                (Agent::ClaudeCode, "claude") => {
                    command_ok(&r.backend, "claude", &["auth", "status"]).await
                }
                (Agent::Codex, "codex") => {
                    command_ok(&r.backend, "codex", &["login", "status"]).await
                }
                (Agent::Pi, "pi") if signed == Some(true) => {
                    command_ok(
                        &r.backend,
                        "pi",
                        &[
                            "auth",
                            "check",
                            "--provider",
                            "openrouter",
                            "--credentials",
                            "--no-refresh",
                        ],
                    )
                    .await
                }
                _ => signed,
            }
        }
        Account {
            provider: r.backend,
            installed: r.installed,
            signed_in: signed,
            managed: is_managed,
            incomplete: r.login_incomplete == Some(true),
        }
    });
    reply(json!({"accounts":futures_util::future::join_all(queries).await}))
}

// Serialize account changes. Do not launch login and logout concurrently.
pub(super) static CHANGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
async fn sign_out(agent: &Agent, project: Option<&Path>) -> ApiResponse {
    let Ok(_lock) = CHANGE.try_lock() else {
        return ApiResponse::json_error(409, BUSY);
    };
    if manager().live_provider().is_some() {
        return ApiResponse::json_error(409, BUSY);
    }
    if managed(agent) {
        return ApiResponse::json_error(403, MANAGED);
    }
    let cfg = project
        .and_then(|p| crate::project::Project::from_root(p.into()).ok())
        .map(|p| p.config.agent)
        .unwrap_or_default();
    let ok = match agent {
        Agent::Agy if cfg.agy.command == "agy" => command_ok(agent, "agy", &["logout"]).await,
        Agent::Codex if cfg.codex.command == "codex" => {
            command_ok(agent, "codex", &["logout"]).await
        }
        Agent::ClaudeCode if cfg.claude_code.command == "claude" => {
            command_ok(agent, "claude", &["auth", "logout"]).await
        }
        Agent::Pi if cfg.pi.command == "pi" => {
            command_ok(agent, "pi", &["auth", "logout", "openrouter"]).await
        }
        Agent::Kimi if cfg.kimi.command == "kimi" => {
            Some(super::account_import::remove_kimi_login())
        }
        _ => None,
    };
    if ok == Some(true) {
        reply(json!({"signed_out":true}))
    } else {
        ApiResponse::json_error(
            502,
            "Sign-out failed. Check the CLI and its account settings.",
        )
    }
}

fn validated_link(agent: &Agent, value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return false;
    }
    match agent {
        Agent::ClaudeCode => claude::validated_oauth_url(value),
        Agent::Agy => routes_agy_auth::login_url(value),
        Agent::Codex => codex::validated_device_url(value),
        Agent::Kimi => kimi::validated_device_url(value),
        Agent::Pi => None,
    }
    .is_some()
}

async fn forward(
    handle: &crate::peer::PeerHandle,
    target: &Destination,
    req: Request,
) -> Result<Value, (u16, &'static str)> {
    let lost = (409, LOST);
    let mut res = target
        .post(handle, "/api/agent-accounts/action")
        .map_err(|_| lost)?
        .json(&req)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| lost)?;
    if !res.status().is_success() {
        return Err(match res.status().as_u16() {
            403 => (
                403,
                "Check Full control and whether this account uses managed access.",
            ),
            409 if req.action == Action::Start => (409, BUSY),
            409 if req.action == Action::Code => (409, "Check the code and try again."),
            502 => (
                502,
                "The agent could not complete this action. Check its installation.",
            ),
            _ => lost,
        });
    }
    let mut raw = Vec::new();
    while let Some(part) = res.chunk().await.map_err(|_| lost)? {
        if raw.len() + part.len() > 32 * 1024 {
            return Err(lost);
        }
        raw.extend_from_slice(&part);
    }
    let body: Value = serde_json::from_slice(&raw).map_err(|_| lost)?;
    let Some(agent) = req.provider else {
        let rows: Vec<Account> =
            serde_json::from_value(body["accounts"].clone()).map_err(|_| lost)?;
        if rows.len() != Agent::ALL.len()
            || !Agent::ALL
                .iter()
                .all(|a| rows.iter().any(|r| r.provider == *a))
        {
            return Err(lost);
        }
        return Ok(json!({"accounts":rows}));
    };
    if req.action == Action::SignOut {
        return (body["signed_out"] == true)
            .then(|| json!({"signed_out":true}))
            .ok_or(lost);
    }
    // A compromised destination does not get an arbitrary browser action.
    if !matches!(
        body["phase"].as_str(),
        Some(
            "starting"
                | "awaiting_browser"
                | "awaiting_code"
                | "awaiting_user"
                | "verifying"
                | "success"
                | "cancelled"
                | "failed"
                | "timed_out"
        )
    ) {
        return Err(lost);
    }
    let mut state = json!({"phase":body["phase"]});
    if let Some(link) = body["url"].as_str() {
        if !validated_link(&agent, link) {
            return Err((502, "The sign-in address could not be verified."));
        }
        state["url"] = json!(link);
    }
    if let Some(code) = body["user_code"].as_str() {
        if code.len() > 64
            || !code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b' '))
        {
            return Err(lost);
        }
        state["user_code"] = json!(code);
    }
    if let Some(deadline) = body["deadline_unix_ms"].as_u64() {
        state["deadline_unix_ms"] = json!(deadline);
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_browser_links_are_checked_against_the_requested_provider() {
        assert!(validated_link(
            &Agent::Kimi,
            "https://www.kimi.ai/code/authorize_device?user_code=TEST-1234"
        ));
        assert!(!validated_link(
            &Agent::Codex,
            "https://www.kimi.ai/code/authorize_device"
        ));
        assert!(!validated_link(
            &Agent::ClaudeCode,
            "https://claude.ai.invalid/oauth/authorize"
        ));
        assert!(!validated_link(
            &Agent::Agy,
            "https://accounts.google.com/o/oauth2/auth?redirect_uri=https://example.org"
        ));
    }

    #[tokio::test]
    async fn no_account_actions_on_restricted_surfaces_or_second_hops() {
        for action in ["start", "poll", "cancel", "code", "sign_out", "list"] {
            let result = account_action_response(
                InstallAccess::IndividualOnly,
                "fixture",
                None,
                &json!({"action":action}).to_string(),
            )
            .await;
            assert!(matches!(result, ApiResponse::Json { status: 403, .. }));
        }
        let body = json!({"action":"list","destination":{"peer_id":"another","pin":"00","label":"fixture","origin":"https://example.invalid"}});
        let result = account_action_response(
            InstallAccess::DirectFullControl,
            "fixture",
            None,
            &body.to_string(),
        )
        .await;
        assert!(matches!(result, ApiResponse::Json { status: 403, .. }));
    }
}
