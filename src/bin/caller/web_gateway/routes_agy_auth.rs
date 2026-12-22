//! Antigravity owns its credentials. Run its paste-code login on a private
//! PTY, separate from sessions, terminals and their transcripts.
use super::*;
use crate::auth_ceremony::{self, manager, Provider, StartRefusal};
use crate::external_agent::{self, AgentBackend};
use std::{io::Read, path::Path, process::Stdio, time::Duration};

pub(super) fn command(root: Option<&Path>) -> String {
    root.and_then(|p| crate::project::Project::from_root(p.to_owned()).ok())
        .map(|p| p.config.agent.agy.command)
        .unwrap_or_else(|| "agy".into())
}

pub(super) fn login_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
        || url.host_str() != Some("accounts.google.com")
        || !matches!(url.path(), "/o/oauth2/auth" | "/o/oauth2/v2/auth")
    {
        return None;
    }
    for (name, expected) in [
        ("redirect_uri", "https://antigravity.google/oauth-callback"),
        ("response_type", "code"),
        ("code_challenge_method", "S256"),
    ] {
        let mut values = url.query_pairs().filter(|(k, _)| k == name);
        if values.next()?.1 != expected || values.next().is_some() {
            return None;
        }
    }
    for key in ["client_id", "state", "code_challenge"] {
        if !url.query_pairs().any(|(k, v)| k == key && !v.is_empty()) {
            return None;
        }
    }
    Some(url.to_string())
}

pub(super) fn spawn_login(id: u64, executable: &str) -> Result<(), String> {
    use portable_pty::PtySize;
    let pair = portable_pty::native_pty_system()
        .openpty(PtySize {
            rows: 32,
            cols: 4096,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|_| "Could not prepare sign-in.")?;
    let (program, args) = auth_ceremony::pty_program_invocation(&AgentBackend::Agy, executable);
    let mut cmd = portable_pty::CommandBuilder::new(&program);
    cmd.args(&args);
    cmd.args(["login", "--no-browser"]);
    external_agent::apply_external_child_env_policy_pty(&mut cmd);
    cmd.env("NO_COLOR", "1");
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|_| "Could not read login prompt.")?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|_| "Could not prepare input.")?;
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|_| "Could not launch Antigravity. Check its installation.")?;
    drop(pair.slave);
    manager().install_transport(
        id,
        Box::new(auth_ceremony::PtyTransport {
            writer,
            killer: child.clone_killer(),
            _master: pair.master,
        }),
        None,
    );
    std::thread::Builder::new()
        .name("agy-login".into())
        .spawn(move || {
            let mut bytes = [0; 2048];
            let mut prompt = Vec::new();
            let mut captured = false;
            while let Ok(n) = reader.read(&mut bytes) {
                if n == 0 {
                    break;
                }
                if captured {
                    continue;
                }
                if prompt.len() + n > auth_ceremony::SCAN_BUFFER_CAP {
                    manager().spawn_failed(
                        id,
                        "Antigravity did not provide a valid Google sign-in link.".into(),
                    );
                    break;
                }
                prompt.extend_from_slice(&bytes[..n]);
                let text = auth_ceremony::strip_ansi(&String::from_utf8_lossy(&prompt));
                if let Some(url) = auth_ceremony::find_url_where(&text, false, login_url) {
                    manager().url_captured(id, url);
                    manager().prompt_seen(id);
                    captured = true;
                    prompt.clear();
                }
            }
            let ok = child.wait().is_ok_and(|s| s.success());
            manager().child_exited(id, ok && captured, None);
        })
        .map_err(|_| "Could not start sign-in reader.")?;
    std::thread::Builder::new()
        .name("agy-login-timeout".into())
        .spawn(move || {
            std::thread::sleep(Provider::Agy.ceremony_timeout());
            manager().timeout_fired(id);
        })
        .map_err(|_| "Could not start sign-in timer.")?;
    Ok(())
}

pub(crate) fn agy_auth_start_api_response(
    hosted: bool,
    body: &str,
    root: Option<&Path>,
) -> ApiResponse {
    if hosted {
        return hosted_refusal_response();
    }
    if crate::credential_leases::kind_is_active("oauth:agy") {
        return ApiResponse::json_error(403, "Antigravity is using a managed credential.");
    }
    let Ok(request) = serde_json::from_str::<serde_json::Value>(body) else {
        return ApiResponse::json_error(400, "Invalid sign-in request.");
    };
    if request["mode"] != "google" {
        return ApiResponse::json_error(400, "Choose Google sign-in.");
    }
    let executable = command(root);
    let id = match manager().begin_bound(Provider::Agy, "google", None) {
        Ok(id) => id,
        Err(StartRefusal::Busy) => {
            return ApiResponse::json_error(409, "Finish the current sign-in first.")
        }
        Err(_) => return ApiResponse::json_error(400, "Could not start Google sign-in."),
    };
    if let Err(reason) = spawn_login(id, &executable) {
        manager().spawn_failed(id, reason.clone());
        return ApiResponse::json_error(500, reason);
    }
    ApiResponse::json(
        200,
        JsonBody::Value(
            serde_json::json!({"ok":true,"status":manager().status_value_for(Provider::Agy)}),
        ),
    )
}

pub(super) async fn logged_in(root: Option<&Path>) -> Option<bool> {
    // A read-only probe must not execute an arbitrary project-specified program.
    if command(root) != "agy" {
        return None;
    }
    login_status_in(None).await
}

/// Verify an imported profile using the installed CLI, independently of
/// the daemon's signed-in user, configuration and caches.
pub(super) async fn login_status_in(home: Option<&Path>) -> Option<bool> {
    let mut cmd = external_agent::spawn_backend_command(&AgentBackend::Agy, "agy");
    external_agent::apply_external_child_env_policy(&mut cmd);
    if let Some(home) = home {
        cmd.current_dir(home);
        for var in [
            "HOME",
            "USERPROFILE",
            "TMPDIR",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "APPDATA",
            "LOCALAPPDATA",
        ] {
            cmd.env(var, home);
        }
    }
    cmd.args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(4), cmd.status())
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

pub(crate) async fn agy_auth_status_api_response(hosted: bool, root: Option<&Path>) -> ApiResponse {
    if hosted {
        return hosted_refusal_response();
    }
    let mut payload = auth_status_payload(Provider::Agy).await;
    if matches!(
        payload["phase"].as_str(),
        Some("idle" | "success" | "failed" | "cancelled" | "timed_out")
    ) {
        payload["logged_in"] = serde_json::json!(logged_in(root).await);
        if payload["logged_in"] == false && payload["phase"] == "success" {
            payload = serde_json::json!({"phase":"idle","logged_in":false});
        }
    }
    ApiResponse::Json {
        status: 200,
        body: JsonBody::Value(payload),
        headers: vec![("Cache-Control", "no-store".into())],
    }
}

pub(crate) fn agy_auth_code_api_response(hosted: bool, body: &str) -> ApiResponse {
    if hosted {
        return hosted_refusal_response();
    }
    super::routes_claude_auth::pasted_auth_code(Provider::Agy, body)
}

pub(crate) fn agy_auth_cancel_api_response(hosted: bool) -> ApiResponse {
    if hosted {
        return hosted_refusal_response();
    }
    super::routes_claude_auth::cancel_agent_auth(Provider::Agy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_google_auth_links_returning_to_antigravity_are_allowed() {
        let valid="https://accounts.google.com/o/oauth2/auth?client_id=example&state=a&code_challenge=b&code_challenge_method=S256&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code";
        assert!(login_url(valid).is_some());
        for wrong in [
            valid.replace("accounts.google.com", "other.example"),
            valid.replace("antigravity.google", "other.example"),
            format!("{valid}&redirect_uri=https://other.example"),
        ] {
            assert!(login_url(&wrong).is_none());
        }
    }
}

pub(crate) async fn handle_agy_auth_start(
    stream: DemuxStream,
    body_text: String,
    project_root: Option<PathBuf>,
    access: &RequestAuthority,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agy_auth_start_api_response(
        request_authority_is_hosted(access),
        &body_text,
        project_root.as_deref(),
    );
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_agy_auth_status(
    stream: DemuxStream,
    project_root: Option<PathBuf>,
    access: &RequestAuthority,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response =
        agy_auth_status_api_response(request_authority_is_hosted(access), project_root.as_deref())
            .await;
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_agy_auth_code(
    stream: DemuxStream,
    body_text: String,
    access: &RequestAuthority,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agy_auth_code_api_response(request_authority_is_hosted(access), &body_text);
    write_api_response(stream, response, cors, fleet_origin).await;
}

pub(crate) async fn handle_agy_auth_cancel(
    stream: DemuxStream,
    access: &RequestAuthority,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    let response = agy_auth_cancel_api_response(request_authority_is_hosted(access));
    write_api_response(stream, response, cors, fleet_origin).await;
}
