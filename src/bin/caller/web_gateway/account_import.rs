//! Import a login the owner selected in their own browser. No export API,
//! background discovery of login files, arbitrary destination or replacement.
//! Both transports require credentials.manage AND a current owner on this host.
use super::{ApiResponse, JsonBody};
use crate::access::iam::AccessPrincipal;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{io::Write, path::Path};

const INVALID: &str = "Choose a supported OAuth login file for this agent.";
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

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Provider {
    Codex,
    Claude,
    Kimi,
}

impl Provider {
    fn destination(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Codex => ("oauth:codex", "CODEX_HOME", ".codex", "auth.json"),
            Self::Claude => (
                "oauth:claude-code",
                "CLAUDE_CONFIG_DIR",
                ".claude",
                ".credentials.json",
            ),
            Self::Kimi => (
                "oauth:kimi",
                "KIMI_CODE_HOME",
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
        }
    }
}

fn owner(actor: &AccessPrincipal, hosted: bool) -> bool {
    !hosted
        && !actor.hosted_connect
        && (actor.is_owner_surface() || actor.is_enrolled_root_mtls_user_client())
}

pub(crate) fn import_agent_account(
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
    let Ok(request) = serde_json::from_str::<Import>(body) else {
        return ApiResponse::json_error(400, INVALID);
    };
    let provider = request.provider;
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
    // A daemon without a real home must not write credentials to a
    // platform fallback such as /tmp.
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
    else {
        return ApiResponse::json_error(409, UNSAFE);
    };
    let (kind, variable, directory, _) = provider.destination();
    if std::env::var_os(variable)
        .filter(|v| !v.is_empty())
        .is_some_and(|dir| Path::new(&dir) != home.join(directory))
    {
        return ApiResponse::json_error(409, UNSAFE);
    }
    let outcome = save(&home, &request);
    crate::credential_audit::record_with_origin(
        "account_import",
        kind,
        "",
        &actor.id,
        if actor.is_owner_surface() {
            "local"
        } else {
            "direct"
        },
        if outcome.is_ok() { "saved" } else { "refused" }.to_string(),
    );
    match outcome {
        Ok(()) => ApiResponse::Json {
            status: 200,
            body: JsonBody::Value(json!({"saved": true})),
            headers: vec![("Cache-Control", "no-store".into())],
        },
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

fn save(home: &Path, request: &Import) -> Result<(), &'static str> {
    let login = project_login(request)?;
    if !home.is_absolute() {
        return Err(UNSAFE);
    }
    let (_, _, directory, file) = request.provider.destination();
    let mut parent = home.canonicalize().map_err(|_| UNSAFE)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = parent.metadata().map_err(|_| UNSAFE)?;
        if meta.uid() != crate::platform::unix_effective_uid() || meta.mode() & 0o022 != 0 {
            return Err(UNSAFE);
        }
    }
    parent.push(directory);
    private_parent(&parent)?;
    if let Some(dir) = Path::new(file)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        parent.push(dir);
        private_parent(&parent)?;
    }
    let path = parent.join(Path::new(file).file_name().ok_or(UNSAFE)?);
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(EXISTS);
    }
    // Make a private sibling before writing anything, then publish only if
    // the CLI (or a concurrent owner import) hasn't won the race.
    let mut temp = tempfile::NamedTempFile::new_in(&parent).map_err(|_| FAILED)?;
    #[cfg(windows)]
    crate::platform::set_owner_private_permissions(temp.path()).map_err(|_| UNSAFE)?;
    serde_json::to_writer(&mut temp, &login).map_err(|_| FAILED)?;
    temp.flush().map_err(|_| FAILED)?;
    temp.as_file().sync_all().map_err(|_| FAILED)?;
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
        let home = tempfile::tempdir().unwrap();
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
    fn rejected_input_has_no_effect_or_secret_echo() {
        let home = tempfile::tempdir().unwrap();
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
        let home = tempfile::tempdir().unwrap();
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
