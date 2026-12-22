//! Headless end-to-end smoke tests: spawn the real `intendant` binary and drive
//! the core production stack — CLI parsing, provider selection, the agent loop,
//! tool dispatch, the sandboxed `intendant-runtime` subprocess, loopback auth,
//! and session logging — with no API keys, no network beyond loopback, and no display.
//!
//! Run: cargo test -p intendant --test e2e

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const RUN_TIMEOUT: Duration = Duration::from_secs(180);
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(180);

fn intendant_bin() -> &'static str {
    static RUNTIME_READY: std::sync::Once = std::sync::Once::new();
    let bin = env!("CARGO_BIN_EXE_intendant");
    RUNTIME_READY.call_once(|| {
        let sibling = Path::new(bin)
            .with_file_name(format!("intendant-runtime{}", std::env::consts::EXE_SUFFIX));
        if !sibling.exists() {
            let status = std::process::Command::new(env!("CARGO"))
                .args(["build", "-p", "intendant-runtime"])
                .status()
                .expect("build sibling intendant-runtime for e2e tests");
            assert!(status.success(), "building intendant-runtime failed");
        }
    });
    bin
}

struct TestRig {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl TestRig {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("temp home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self {
            home,
            project: tempfile::tempdir().expect("temp project"),
        }
    }

    fn write_script(&self, script: &serde_json::Value) -> PathBuf {
        let path = self.home.path().join("mock_script.json");
        std::fs::write(&path, serde_json::to_vec_pretty(script).unwrap()).expect("write script");
        path
    }

    fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(intendant_bin());
        cmd.current_dir(self.project.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("INTENDANT_HOME", self.home.path().join(".intendant"))
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("KIMI_CODE_HOME")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("MODEL_NAME")
            .env_remove("PRESENCE_PROVIDER")
            .env_remove("PRESENCE_MODEL")
            .env_remove("CU_PROVIDER")
            .env_remove("CU_MODEL")
            .env_remove("INTENDANT_LOG_MESSAGES_JSON")
            .env_remove("INTENDANT_CONTEXT_SNAPSHOT_KEEP_ALL")
            .env_remove("INTENDANT_CONNECT_RENDEZVOUS_URL")
            .env_remove("INTENDANT_COORDINATION_DIR")
            .env_remove("INTENDANT_MOCK_REQUEST_DUMP")
            .env("DISPLAY", ":99")
            .env("INTENDANT_MOCK_DISPLAY", "synthetic")
            .env("INTENDANT_MOCK_MEMORY", "nominal")
            .env("PROVIDER", "mock");
        cmd
    }

    async fn run(&self, mut cmd: tokio::process::Command) -> std::process::Output {
        let child = cmd.spawn().expect("spawn intendant");
        match tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output()).await {
            Ok(output) => output.expect("collect output"),
            Err(_) => panic!("intendant did not exit within {RUN_TIMEOUT:?}"),
        }
    }

    fn session_logs(&self) -> String {
        let logs_dir = self.home.path().join(".intendant").join("logs");
        let mut combined = String::new();
        if let Ok(entries) = std::fs::read_dir(&logs_dir) {
            for entry in entries.flatten() {
                if let Ok(contents) = std::fs::read_to_string(entry.path().join("session.jsonl")) {
                    combined.push_str(&contents);
                    combined.push('\n');
                }
            }
        }
        combined
    }

    fn turn_artifacts(&self) -> String {
        let logs_dir = self.home.path().join(".intendant").join("logs");
        let mut combined = String::new();
        let Ok(sessions) = std::fs::read_dir(&logs_dir) else {
            return combined;
        };
        for session in sessions.flatten() {
            let Ok(turns) = std::fs::read_dir(session.path().join("turns")) else {
                continue;
            };
            for turn in turns.flatten() {
                if let Ok(contents) = std::fs::read_to_string(turn.path()) {
                    combined.push_str(&contents);
                    combined.push('\n');
                }
            }
        }
        combined
    }
}

fn text_of(output: &std::process::Output) -> String {
    format!(
        "status: {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn marker_file(project: &Path, name: &str) -> PathBuf {
    project.join(name)
}

fn tail(contents: &str, max: usize) -> String {
    let mut start = contents.len().saturating_sub(max);
    while !contents.is_char_boundary(start) {
        start += 1;
    }
    contents[start..].to_string()
}

fn dashboard_port(log: &str) -> Option<u16> {
    log.lines().find_map(|line| {
        let (_, rest) = line.split_once("Dashboard: ")?;
        let rest = rest
            .strip_prefix("https://")
            .or_else(|| rest.strip_prefix("http://"))?;
        let rest = rest.strip_prefix("127.0.0.1:")?;
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse().ok()
    })
}

async fn http_get_json(client: &reqwest::Client, url: &str) -> Option<serde_json::Value> {
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

struct DaemonRig {
    child: tokio::process::Child,
    rig: TestRig,
    port: u16,
}

impl DaemonRig {
    fn loopback_token(&self) -> String {
        let path = self
            .rig
            .home
            .path()
            .join(".intendant")
            .join("loopback-tokens")
            .join(format!("{}.token", self.port));
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read loopback token {}: {e}", path.display()))
            .trim()
            .to_string()
    }

    fn authed_client(&self) -> reqwest::Client {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-intendant-loopback-token",
            self.loopback_token().parse().expect("token header value"),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("build token-authed client")
    }

    fn log_tail(&self) -> String {
        let path = self.rig.home.path().join("daemon.log");
        let contents = std::fs::read_to_string(&path).unwrap_or_default();
        tail(&contents, 4000)
    }
}

async fn launch_daemon(rig: TestRig, script: &serde_json::Value, tls: &str) -> DaemonRig {
    let config = rig.project.path().join("intendant.toml");
    if !config.exists() {
        std::fs::write(config, "").expect("mark the daemon rig's project root");
    }
    let script_path = rig.write_script(script);
    let log = std::fs::File::create(rig.home.path().join("daemon.log")).expect("daemon log");
    let mut cmd = rig.command();
    #[cfg(unix)]
    if rig.project.path().join("fixture-bin").is_dir() {
        cmd.env(
            "PATH",
            std::env::join_paths([
                rig.project.path().join("fixture-bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ])
            .unwrap(),
        );
    }
    cmd.env("INTENDANT_MOCK_SCRIPT", &script_path)
        .stdout(log.try_clone().expect("clone daemon log"))
        .stderr(log)
        .args([
            "--web",
            "0",
            "--bind",
            "127.0.0.1",
            tls,
            "--no-tui",
            "--autonomy",
            "full",
        ]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");

    let log_path = rig.home.path().join("daemon.log");
    let deadline = tokio::time::Instant::now() + DAEMON_START_TIMEOUT;
    let port = loop {
        let contents = std::fs::read_to_string(&log_path).unwrap_or_default();
        if let Some(port) = dashboard_port(&contents) {
            break port;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "daemon exited during startup ({status}):\n{}",
                tail(&contents, 4000)
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon did not print its Dashboard startup line within {DAEMON_START_TIMEOUT:?}:\n{}",
            tail(&contents, 4000)
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };

    DaemonRig { child, rig, port }
}

async fn spawn_daemon(client: &reqwest::Client, script: &serde_json::Value) -> DaemonRig {
    let mut daemon = launch_daemon(TestRig::new(), script, "--no-tls").await;
    let deadline = tokio::time::Instant::now() + DAEMON_START_TIMEOUT;
    let port = daemon.port;
    let probe_url = format!("http://127.0.0.1:{port}/.well-known/agent-card.json");
    loop {
        if http_get_json(client, &probe_url).await.is_some() {
            return daemon;
        }
        if let Ok(Some(status)) = daemon.child.try_wait() {
            panic!(
                "daemon on port {port} exited during startup ({status}):\n{}",
                daemon.log_tail()
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon on port {port} did not answer {probe_url} within {DAEMON_START_TIMEOUT:?}:\n{}",
            daemon.log_tail()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn ctl(daemon: &DaemonRig, args: &[&str]) -> std::process::Output {
    let mut cmd = daemon.rig.command();
    cmd.env_remove("INTENDANT_MCP_URL")
        .env_remove("INTENDANT_PORT")
        .env_remove("INTENDANT_SESSION_ID")
        .env_remove("INTENDANT_MANAGED_CONTEXT");
    cmd.arg("ctl")
        .arg("--port")
        .arg(daemon.port.to_string())
        .args(args);
    daemon.rig.run(cmd).await
}

#[tokio::test]
async fn direct_mode_completes_a_scripted_task_through_the_real_stack() {
    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Running the scripted command.",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 1, "command": "echo MOCK_E2E_ROUNDTRIP" } }] },
                { "expect_transcript_contains": "MOCK_E2E_ROUNDTRIP",
                  "content": "All work finished.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "mock run complete" } }] }
            ]
        }]
    }));

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script).args([
        "--direct",
        "--no-web",
        "--no-tui",
        "--autonomy",
        "full",
        "run the scripted command",
    ]);
    let output = rig.run(cmd).await;
    assert!(output.status.success(), "{}", text_of(&output));

    let logs = rig.session_logs();
    assert!(
        logs.contains("execAsAgent"),
        "session log missing the runtime dispatch:\n{logs}"
    );
    assert!(
        logs.contains("mock run complete"),
        "session log missing the done signal:\n{logs}"
    );
    let artifacts = rig.turn_artifacts();
    assert!(
        artifacts.contains("MOCK_E2E_ROUNDTRIP"),
        "turn artifacts missing the runtime stdout:\n{artifacts}"
    );
}

#[tokio::test]
async fn direct_mode_writes_files_through_the_runtime() {
    let rig = TestRig::new();
    let target = marker_file(rig.project.path(), "e2e_artifact.txt");
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Writing the artifact.",
                  "tool_calls": [{ "name": "edit_file",
                                   "arguments": { "nonce": 1,
                                                  "file_path": target.to_string_lossy(),
                                                  "operation": "write",
                                                  "content": "written by the mock e2e\n" } }] },
                { "content": "File written.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "write complete" } }] }
            ]
        }]
    }));

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script).args([
        "--direct",
        "--no-web",
        "--no-tui",
        "--autonomy",
        "full",
        "write the artifact file",
    ]);
    let output = rig.run(cmd).await;
    assert!(output.status.success(), "{}", text_of(&output));

    let written = std::fs::read_to_string(&target)
        .unwrap_or_else(|e| panic!("artifact not written ({e}):\n{}", text_of(&output)));
    assert_eq!(written, "written by the mock e2e\n");
}

#[tokio::test]
async fn daemon_boots_and_enforces_loopback_token() {
    let client = reqwest::Client::new();
    let idle_script = serde_json::json!({ "profiles": [] });
    let daemon = spawn_daemon(&client, &idle_script).await;
    let port = daemon.port;

    let refused = client
        .get(format!("http://127.0.0.1:{port}/api/sessions"))
        .send()
        .await
        .expect("tokenless request completes");
    assert_eq!(refused.status(), 401, "tokenless loopback must be refused");

    let authed = daemon.authed_client();
    let ok = authed
        .get(format!("http://127.0.0.1:{port}/api/sessions"))
        .send()
        .await
        .expect("token'd request completes");
    assert!(
        ok.status().is_success(),
        "token'd loopback must be admitted: {}",
        ok.status()
    );

    let status = ctl(&daemon, &["status"]).await;
    assert!(status.status.success(), "{}", text_of(&status));
}

/// Drive the real controller through a local ACP peer. Fail immediately if
/// a provider key leaks, the project config isn't honored, or the prompt
/// moves onto argv. No Google account or external process beyond sh needed.
#[cfg(unix)]
#[tokio::test]
async fn agy_acp_launch_streams_an_answer_and_records_the_native_id() {
    use std::os::unix::fs::PermissionsExt;
    let rig = TestRig::new();
    rig.write_script(&serde_json::json!({"profiles":[]}));
    let fake = rig.home.path().join("mock-agy");
    std::fs::write(&fake, r#"#!/bin/sh
set -eu
[ "$*" = "acp --disable-telemetry --sandbox" ]
[ -z "${GEMINI_API_KEY-}" ]
read_request() {
  IFS= read -r request
  printf '%s\n' "$request" >> ./acp-requests.jsonl
}
read_request
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read_request
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"f450b3cd-611e-4daa-a844-f85faac77190"}}'
read_request
echo '{"jsonrpc":"2.0","id":3,"result":{"configOptions":[{"id":"model","currentValue":"test-model"}]}}'
read_request
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"f450b3cd-611e-4daa-a844-f85faac77190","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Answer from "}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"f450b3cd-611e-4daa-a844-f85faac77190","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Antigravity"}}}}'
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
while read -r line; do :; done
"#).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        rig.project.path().join("intendant.toml"),
        format!(
            "[agent.agy]\ncommand = {:?}\nmodel = \"test-model\"\nsandbox = true\n",
            fake
        ),
    )
    .unwrap();
    let mut cmd = rig.command();
    cmd.env("GEMINI_API_KEY", "controller-only").args([
        "--no-web",
        "--json",
        "--agent",
        "agy",
        "check this task",
    ]);
    let output = rig.run(cmd).await;
    let logs = rig.session_logs();
    assert!(
        output.status.success() && logs.contains("Answer from Antigravity"),
        "{}\n{}",
        text_of(&output),
        tail(&logs, 4000)
    );
    assert!(logs.contains("f450b3cd-611e-4daa-a844-f85faac77190"));
    let events: Vec<serde_json::Value> = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSONL {line:?}: {e}"))
        })
        .collect();
    assert!(events
        .iter()
        .any(|event| event["event"] == "model_response"
            && event["summary"] == "Answer from Antigravity"));
    let requests: Vec<serde_json::Value> =
        std::fs::read_to_string(rig.project.path().join("acp-requests.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(requests[0]["method"], "initialize");
    assert_eq!(requests[1]["method"], "session/new");
    assert_eq!(requests[1]["params"]["mcpServers"], serde_json::json!([]));
    assert_eq!(requests[2]["params"]["value"], "test-model");
    assert_eq!(requests[3]["method"], "session/prompt");
    assert!(requests[3]["params"]["prompt"][0]["text"]
        .as_str()
        .unwrap()
        .contains("check this task"));
}

/// Only a deliberate owner import can create the login. No account or
/// provider call is needed, and the CLI home belongs to this fixture.
#[tokio::test]
async fn owner_can_import_a_login_once_without_disclosing_it() {
    let anonymous = reqwest::Client::new();
    let daemon = spawn_daemon(&anonymous, &serde_json::json!({"profiles":[]})).await;
    let owner = daemon.authed_client();
    let origin = format!("http://127.0.0.1:{}", daemon.port);
    let endpoint = format!("{origin}/api/agent-accounts/import");
    let token = "synthetic-qa-login-only";
    let body = serde_json::json!({"provider":"codex","login":{"tokens":{
        "access_token":token, "refresh_token":"fake-refresh"
    }}});
    let file = daemon.rig.home.path().join(".codex/auth.json");
    let refused = anonymous.post(&endpoint).json(&body).send().await.unwrap();
    assert_eq!(refused.status(), 401);
    assert!(!file.exists());

    for expected in [200, 409] {
        let response = owner
            .post(&endpoint)
            .header("origin", &origin)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(!text.contains(token));
        assert_eq!(status, expected, "{text}");
    }
    assert!(std::fs::read_to_string(file).unwrap().contains(token));
    assert!(!daemon.log_tail().contains(token));
    let response = owner
        .post(format!("{origin}/api/access/phone/offer"))
        .header("origin", &origin)
        .send()
        .await
        .unwrap();
    assert!(
        !response.status().is_success(),
        "owner HTTP session cannot pose as a helper certificate"
    );
}

async fn paired_daemon(
    profile: &str,
) -> (
    DaemonRig,
    PathBuf,
    String,
    intendant_peer::peer::transport::tls_client::ClientIdentityPaths,
    [u8; 32],
) {
    use intendant_access::access::{access_policy as policy, certs, state};
    use intendant_peer::peer::transport::{pinning, tls_client};
    let rig = TestRig::new();
    #[cfg(unix)]
    fake_account_agents(&rig);
    let dir = rig.home.path().join(".intendant/access-certs");
    std::fs::create_dir_all(&dir).unwrap();
    let names =
        certs::ServerNames::new("127.0.0.1".parse().unwrap(), [], ["localhost".to_string()])
            .unwrap();
    certs::ensure_certs(&dir, &names, "fixture", false).unwrap();
    state::write_host_label(&dir, "cloud-qa").unwrap();
    let client = certs::issue_client_identity(&dir, "mac").unwrap();
    let fingerprint = policy::fingerprint_pem(&client.cert_pem).unwrap();
    policy::write_approved_identity(&dir, &fingerprint, "mac", profile, None, None).unwrap();
    let identity = tls_client::ClientIdentityPaths {
        cert_path: dir.join("mac.crt"),
        key_path: dir.join("mac.key"),
    };
    std::fs::write(&identity.cert_path, client.cert_pem).unwrap();
    intendant_core::state_paths::write_private_file(&identity.key_path, client.key_pem.as_bytes())
        .unwrap();
    let daemon=launch_daemon(rig,&serde_json::json!({"profiles":[{"steps":[
        {"content":"Scoped reply","tool_calls":[{"name":"signal_done","arguments":{"message":"Scoped reply"}}]}
    ]}]}),"--mtls").await;
    let pin =
        pinning::parse_fingerprint(&certs::read_server_cert_fingerprint(&dir).unwrap()).unwrap();
    (daemon, dir, fingerprint, identity, pin)
}

/// Exercise the actual /ws upgrade, bootstrap, task receipt, filtered
/// broadcasts and live revocation using private fixture certs on loopback.
#[tokio::test]
async fn peer_operator_can_delegate_without_the_dashboard_observer_permissions() {
    use futures_util::{SinkExt, StreamExt};
    use intendant_access::access::access_policy as policy;
    use intendant_peer::peer::transport::{
        intendant::{PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE},
        tls_client,
    };
    use tokio_tungstenite::{
        connect_async_tls_with_config,
        tungstenite::{client::IntoClientRequest, Message},
        Connector,
    };

    let (daemon, dir, fingerprint, identity, pin) = paired_daemon("peer-operator").await;
    let config = tls_client::rustls_client_config(&[pin], Some(&identity), false)
        .unwrap()
        .unwrap();
    let mut request = format!("wss://127.0.0.1:{}/ws", daemon.port)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        PEER_CLIENT_HEADER,
        PEER_CLIENT_HEADER_VALUE.parse().unwrap(),
    );
    let (mut ws, _) = connect_async_tls_with_config(
        request,
        None,
        false,
        Some(Connector::Rustls(std::sync::Arc::new(config))),
    )
    .await
    .expect("scoped mTLS upgrade");
    let mut grant_seen = false;
    let mut accepted = false;
    let mut done = false;
    tokio::time::timeout(Duration::from_secs(30),async {
        while let Some(message)=ws.next().await {
            let Message::Text(line)=message.unwrap() else {continue};
            let value:serde_json::Value=serde_json::from_str(&line).unwrap();
            assert!(value.get("state").is_none() && value.get("config").is_none());
            assert!(!matches!(value["event"].as_str(),Some("peer_state_changed"|"memory_changed"|"agenda_changed"|"presence_log")));
            match value["event"].as_str() {
                Some("peer_grant")=>{
                    assert_eq!(value["profile"],"peer-operator");
                    let ops=value["operations"].as_array().unwrap();
                    assert!(!ops.iter().any(|op| op=="peer.inspect" || op=="access.inspect"));
                    assert!(ops.iter().any(|op| op=="task.run"));
                    grant_seen=true;
                    ws.send(Message::Text(serde_json::json!({
                        "action":"start_task","direct":true,"task":"Scoped test","delegation_id":"dg-scope-test"
                    }).to_string().into())).await.unwrap();
                }
                Some("task_received")=> {
                    assert_eq!(value["delegation_id"],"dg-scope-test");
                    accepted=true;
                }
                Some("task_complete"|"done_signal")=>done=true,
                _=>{}
            }
            if accepted && done {break;}
        }
    }).await.expect("scoped peer should receive a receipt and completion");
    assert!(grant_seen && accepted && done);
    policy::revoke_identity(&dir, &fingerprint).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(Ok(frame)) = ws.next().await {
            if frame.is_close() {
                break;
            }
        }
    })
    .await
    .expect("revocation must close the existing socket");
}

/// Reproduces the Linux Cloud QA failure with a real, independently
/// authenticated peer. A spawn ack alone is insufficient: prove the PTY
/// executes a command, and that the file API sees the same OS-account home.
#[tokio::test]
async fn full_control_peer_terminal_runs_without_folders_and_stops_on_downgrade() {
    use intendant_access::access::access_policy as policy;
    use intendant_peer::peer::transport::{
        intendant::{PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE},
        tls_client,
    };
    use serde_json::{json, Value};
    let (daemon, dir, fingerprint, identity, pin) = paired_daemon("peer-root").await;
    let client =
        tls_client::reqwest_client(Duration::from_secs(20), &[pin], Some(&identity)).unwrap();
    let origin = format!("https://127.0.0.1:{}", daemon.port);
    let rpc = |name: &str, args: Value| {
        let req=client.post(format!("{origin}/mcp")).header(PEER_CLIENT_HEADER,PEER_CLIENT_HEADER_VALUE)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}));
        async move {
            let reply: Value = req.send().await.unwrap().json().await.unwrap();
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("missing tool result: {reply}"));
            serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!({"error":text}))
        }
    };
    let open = rpc("terminal_open", json!({"shared":false})).await;
    assert_eq!(open["created"], true, "{open}");
    let id = open["terminal_id"].as_str().unwrap();
    let marker = daemon.rig.home.path().join("peer-terminal-proof.txt");
    #[cfg(unix)]
    let command = r#"printf '%s\n' "peer-$((6*7))" > "$HOME/peer-terminal-proof.txt""#;
    #[cfg(windows)]
    let command =
        r#"[IO.File]::WriteAllText("$env:USERPROFILE\peer-terminal-proof.txt", "peer-$(6*7)")"#;
    let written = rpc(
        "terminal_write",
        json!({"terminal_id":id,"input":command,"enter":true}),
    )
    .await;
    assert_eq!(written["ok"], true, "{written}");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !std::fs::read_to_string(&marker).is_ok_and(|v| v.trim() == "peer-42") {
            let state = rpc("terminal_read", json!({"terminal_id":id})).await;
            assert_eq!(state["alive"], true, "{state}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the terminal never wrote to the account home");
    let read = || {
        client
            .get(format!("{origin}/api/fs/read"))
            .query(&[("path", &marker)])
            .header(PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE)
            .send()
    };
    let file = read().await.unwrap();
    assert_eq!(file.status(), 200);
    assert_eq!(file.text().await.unwrap().trim(), "peer-42");
    policy::set_identity_profile(&dir, &fingerprint, "terminal-operator").unwrap();
    let stale = rpc(
        "terminal_write",
        json!({"terminal_id":id,"input":"echo stale"}),
    )
    .await;
    assert!(
        stale["error"]
            .as_str()
            .is_some_and(|s| s.contains("scope changed")),
        "{stale}"
    );
    assert_eq!(
        rpc("terminal_close", json!({"terminal_id":id})).await["closed"],
        true
    );
    policy::set_identity_profile_and_folders(
        &dir,
        &fingerprint,
        "file-reader",
        Some(&[daemon.rig.project.path().into()]),
    )
    .unwrap();
    assert_eq!(read().await.unwrap().status(), 403);
}

/// Exercise the source dashboard's owner endpoint, registry, exact pinned
/// mTLS connection and destination. Both CLI homes belong to this test.
#[tokio::test]
async fn owner_copies_a_selected_login_to_one_paired_computer() {
    use intendant_access::access::access_policy as policy;
    use intendant_peer::peer::transport::{
        intendant::{PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE},
        pinning, tls_client,
    };
    use serde_json::{json, Value};
    let (target, dir, fingerprint, identity, pin) = paired_daemon("peer-root").await;
    let rig = TestRig::new();
    let port = target.port;
    std::fs::write(
        rig.project.path().join("intendant.toml"),
        format!(
            r#"[[peer]]
label = "Cloud QA"
card_url = "https://127.0.0.1:{port}/.well-known/agent-card.json"
via_urls = ["wss://127.0.0.1:{port}/ws"]
client_cert = {}
client_key = {}
pinned_fingerprints = ["{}"]
"#,
            json!(identity.cert_path),
            json!(identity.key_path),
            pinning::format_fingerprint(&pin)
        ),
    )
    .unwrap();
    let source = launch_daemon(rig, &json!({"profiles":[]}), "--no-tls").await;
    let origin = format!("http://127.0.0.1:{}", source.port);
    let owner = source.authed_client();
    let dest = tokio::time::timeout(Duration::from_secs(35), async {
        loop {
            if let Some(list) = http_get_json(&owner, &format!("{origin}/api/peers")).await {
                if let Some(d) = list["account_destinations"]
                    .as_array()
                    .and_then(|a| a.first())
                {
                    break d.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no pinned full-control destination: {}", source.log_tail()));
    assert_eq!(dest["pin"], pinning::format_fingerprint(&pin));
    assert_eq!(dest["origin"], format!("https://127.0.0.1:{port}"));
    let endpoint = format!("{origin}/api/agent-accounts/import");
    let marker = "synthetic-peer-copy-regression";
    let selection = json!({"provider":"codex","login":{
        "tokens":{"access_token":marker,"refresh_token":"fixture-refresh"},
        "unused":"excluded-from-copy"}});
    #[cfg(unix)]
    check_remote_accounts(&owner, &origin, &dest, &source, &target).await;
    // Status is a read-only batch request. Never launch an installer in a fixture.
    let installers = |body: Value| {
        owner
            .post(format!("{origin}/api/external-agents/install"))
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    for body in [
        json!({"backend":"all","status_only":true}),
        json!({"backend":"all","status_only":true,"destination":dest}),
    ] {
        let status: Value = installers(body)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let rows = status["installs"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert!(rows
            .iter()
            .all(|r| r["state"] == "idle" && r.get("command").is_none()));
        assert!(rows.iter().any(|r| r["backend"] == "pi"));
        assert!(rows.iter().any(|r| r["backend"] == "agy"));
    }
    let mut altered = dest.clone();
    altered["pin"] = json!("abc");
    assert_eq!(
        installers(json!({"backend":"all","status_only":true,"destination":altered}))
            .await
            .unwrap()
            .status(),
        409
    );
    let local = source.rig.home.path().join(".codex/auth.json");
    let remote = target.rig.home.path().join(".codex/auth.json");
    let send = |d: &Value| {
        owner
            .post(&endpoint)
            .header("origin", &origin)
            .json(&json!({"destination":d,"selection":selection}))
            .send()
    };
    for key in ["origin", "pin", "peer_id", "label"] {
        let mut changed = dest.clone();
        changed[key] = json!("unconfirmed");
        assert_eq!(send(&changed).await.unwrap().status(), 409);
        assert!(!remote.exists() && !local.exists());
    }
    let agent =
        tls_client::reqwest_client(Duration::from_secs(8), &[pin], Some(&identity)).unwrap();
    let peer_post = |path: &str, v: &Value| {
        agent
            .post(format!(
                "https://127.0.0.1:{port}/api/agent-accounts/{path}"
            ))
            .header(PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE)
            .json(v)
            .send()
    };
    let chained = json!({"destination":dest,"selection":selection});
    assert_eq!(peer_post("import", &chained).await.unwrap().status(), 403);
    assert_eq!(peer_post("receive", &chained).await.unwrap().status(), 400);
    assert!(!remote.exists());
    for expected in [200, 409] {
        let response = send(&dest).await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(!text.contains(marker));
        assert_eq!(status, expected, "{text}");
        assert!(!local.exists());
        let stored = std::fs::read_to_string(&remote).unwrap();
        assert!(stored.contains(marker) && !stored.contains("excluded-from-copy"));
    }
    let pi_key = "sk-or-synthetic-integration-only";
    let pi = json!({"provider":"pi","login":{"openrouter":{"type":"api_key","key":pi_key},"another":{"type":"api_key","key":"not-selected"}}});
    let response = owner
        .post(&endpoint)
        .header("origin", &origin)
        .json(&json!({"destination":dest,"selection":pi}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(!response.text().await.unwrap().contains(pi_key));
    assert!(!source.rig.home.path().join(".pi/agent/auth.json").exists());
    let data = std::fs::read(target.rig.home.path().join(".pi/agent/auth.json")).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap(),
        json!({"openrouter":{"type":"api_key","key":pi_key}})
    );
    assert!(!source.log_tail().contains(pi_key) && !target.log_tail().contains(pi_key));
    policy::set_identity_profile_and_folders(
        &dir,
        &fingerprint,
        "file-operator",
        Some(&[target.rig.project.path().into()]),
    )
    .unwrap();
    assert_eq!(
        peer_post("receive", &selection).await.unwrap().status(),
        403
    );
    assert!(!source.log_tail().contains(marker) && !target.log_tail().contains(marker));
    let revoked = owner
        .post(format!("{origin}/api/agent-accounts/action"))
        .header("origin", &origin)
        .json(&json!({"action":"list","destination":dest}))
        .send()
        .await
        .unwrap();
    assert!(!revoked.status().is_success());
    assert_eq!(
        installers(json!({"backend":"all","status_only":true,"destination":dest}))
            .await
            .unwrap()
            .status(),
        409
    );
}

#[cfg(unix)]
fn fake_account_agents(rig: &TestRig) {
    use std::os::unix::fs::PermissionsExt;
    let bin = rig.project.path().join("fixture-bin");
    std::fs::create_dir(&bin).unwrap();
    for agent in ["claude", "codex", "kimi", "pi", "agy"] {
        let path = bin.join(agent);
        let script = r#"#!/bin/sh
set -eu
case "$*" in
    "login --no-browser")
        echo "https://accounts.google.com/o/oauth2/auth?client_id=example&state=a&code_challenge=b&code_challenge_method=S256&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code"
        IFS= read -r token
        test "$token" = fixture-user-code
        touch "$HOME/fixture-logged-in" ;;
    "login --status")
        test -f "$HOME/fixture-logged-in" && exit 0
        path="$HOME/.gemini/antigravity-cli/antigravity-oauth-token"
        test -f "$path" && test "$(cat "$path")" = "fixture-only-profile" ;;
    "logout") rm "$HOME/fixture-logged-in" ;;
    *) exit 1 ;;
esac
"#;
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[cfg(unix)]
async fn check_remote_accounts(
    owner: &reqwest::Client,
    origin: &str,
    dest: &serde_json::Value,
    source: &DaemonRig,
    target: &DaemonRig,
) {
    use serde_json::{json, Value};
    let endpoint = format!("{origin}/api/agent-accounts/action");
    let send = |body: Value| {
        owner
            .post(&endpoint)
            .header("origin", origin)
            .json(&body)
            .send()
    };
    let list = json!({"action":"list","destination":dest});
    let current = || async {
        let response = send(list.clone())
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let body = response.json::<Value>().await.unwrap();
        let entries = body["accounts"].as_array().unwrap();
        assert_eq!(entries.len(), 5);
        entries.iter().find(|e| e["provider"] == "agy").unwrap()["signed_in"].clone()
    };
    assert_eq!(current().await, false);
    let flow = uuid::Uuid::new_v4();
    let action =
        |verb: &str| json!({"destination":dest,"action":verb,"flow":flow,"provider":"agy"});
    send(action("start"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let poll = || async {
        send(action("poll"))
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let status = poll().await;
            if status["phase"] == "awaiting_code" {
                assert!(status["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("https://accounts.google.com/"));
                break;
            }
            assert_ne!(status["phase"], "failed", "{status}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    })
    .await
    .expect("target login link");
    for verb in ["code", "poll", "cancel"] {
        let mut other = action(verb);
        other["flow"] = json!(uuid::Uuid::new_v4());
        if verb == "code" {
            other["code"] = json!("rejected-code");
        }
        let denied = send(other).await.unwrap();
        assert_eq!(denied.status(), 409);
        assert!(!denied.text().await.unwrap().contains("accounts.google.com"));
    }
    let mut code = action("code");
    code["code"] = json!("fixture-user-code");
    send(code).await.unwrap().error_for_status().unwrap();
    tokio::time::timeout(Duration::from_secs(12), async {
        while poll().await["phase"] != "success" {
            tokio::time::sleep(Duration::from_millis(90)).await;
        }
    })
    .await
    .expect("target-only login should succeed");
    assert_eq!(current().await, true);
    assert!(target.rig.home.path().join("fixture-logged-in").is_file());
    assert!(!source.rig.home.path().join("fixture-logged-in").exists());
    send(json!({"action":"sign_out","provider":"agy","destination":dest}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(current().await, false);
    assert!(!target.rig.home.path().join("fixture-logged-in").exists());
    let mut again = action("start");
    again["flow"] = json!(uuid::Uuid::new_v4());
    send(again.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    again["action"] = json!("cancel");
    send(again).await.unwrap().error_for_status().unwrap();
    // The fixture CLI accepts only its own sample bytes. Rejecting a
    // profile must leave no login behind. The transport must not report
    // a verified success simply because a file could be created.
    let file = ".gemini/antigravity-cli/antigravity-oauth-token";
    let test_profile = |content: &str| {
        use base64::{engine::general_purpose::STANDARD, Engine};
        owner
            .post(format!("{origin}/api/agent-accounts/import"))
            .header("origin", origin)
            .json(&json!({"destination":dest,"selection":{"provider":"agy",
                "login":{"profile":STANDARD.encode(content.as_bytes())}}}))
            .send()
    };
    let rejected = test_profile("unusable-fixture").await.unwrap();
    let status = rejected.status();
    let result = rejected.json::<Value>().await.unwrap();
    assert_eq!(status, 422, "{result}");
    assert!(result["error"]
        .as_str()
        .unwrap()
        .contains("Nothing was saved"));
    assert!(!target.rig.home.path().join(file).exists());
    assert_eq!(current().await, false);
    let accepted = test_profile("fixture-only-profile").await.unwrap();
    let status = accepted.status();
    let value = accepted.json::<Value>().await.unwrap();
    assert_eq!(status, 200, "{value}");
    assert_eq!(value, json!({"saved":true,"verified":true}));
    assert_eq!(current().await, true);
    assert_eq!(
        test_profile("a-second-profile").await.unwrap().status(),
        409
    );
    assert_eq!(
        std::fs::read(target.rig.home.path().join(file)).unwrap(),
        b"fixture-only-profile"
    );
    assert!(!source.rig.home.path().join(file).exists());
    for daemon in [source, target] {
        let log = daemon.log_tail();
        assert!(!log.contains("fixture-user-code"));
        assert!(!log.contains("fixture-only-profile"));
        assert!(!log.contains("Zml4dHVyZS1vbmx5LXByb2ZpbGU="));
    }
}
