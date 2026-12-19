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
    let _runtime = env!("CARGO_BIN_EXE_intendant-runtime");
    env!("CARGO_BIN_EXE_intendant")
}

struct TestRig {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl TestRig {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().expect("temp home"),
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

async fn spawn_daemon(client: &reqwest::Client, script: &serde_json::Value) -> DaemonRig {
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the daemon rig's project root");
    let script_path = rig.write_script(script);
    let log = std::fs::File::create(rig.home.path().join("daemon.log")).expect("daemon log");
    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script_path)
        .stdout(log.try_clone().expect("clone daemon log"))
        .stderr(log)
        .args([
            "--web",
            "0",
            "--bind",
            "127.0.0.1",
            "--no-tls",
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

    let mut daemon = DaemonRig { child, rig, port };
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
