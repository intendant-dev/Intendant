//! Headless end-to-end tests: spawn the real `intendant` binary and drive
//! the production stack — CLI parsing, provider selection, the agent loop,
//! tool dispatch, the sandboxed `intendant-runtime` subprocess, and session
//! logging — with no API keys, no network beyond loopback, and no display.
//!
//! The model is the scripted mock provider (`PROVIDER=mock` +
//! `INTENDANT_MOCK_SCRIPT`, see `src/bin/caller/provider_mock.rs`): each
//! test writes a JSON script of responses/tool calls, runs the binary in an
//! isolated HOME + project dir, and asserts on the exit status, the session
//! log, and on-disk effects. Scripts fail loudly (unmet expectation or
//! exhausted steps error out), so a hung or drifted loop fails the test
//! instead of green-looping.
//!
//! Besides one-shot runs, the suite can host persistent `--web` daemons on
//! ephemeral loopback ports (see [`DaemonRig`]) and federate them over
//! `POST /api/peers` — still keyless and with no network beyond loopback.
//!
//! Run: cargo test --test e2e -- --nocapture

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Generous ceiling for one binary run: a debug build on a cold CI runner
/// spawns the runtime several times but each chat turn is local.
const RUN_TIMEOUT: Duration = Duration::from_secs(180);

/// Ceiling for a `--web` daemon to bind its port and serve the agent card
/// on a cold CI runner. The deadline guards a daemon that comes up wedged —
/// alive but never serving its gateway — a permanent failure class that any
/// bound catches; a *crashed* daemon is caught immediately by the boot
/// poll's child-exit check regardless of this value, and a healthy boot
/// returns on its first successful poll, so headroom costs green runs
/// nothing. 60s was blown once by a healthy debug-build boot on the fleet
/// Mac leg at load >20 on 12 cores (2026-07-12), so 180s — the same scale
/// as RUN_TIMEOUT's one-shot ceiling — shrugs off runner load without
/// weakening the guard.
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(180);

/// Deadline for the load-sensitive cross-daemon waits in the federated peer
/// test (the A->B connection forming, the delegated task completing on B).
/// A 90s ceiling was blown twice by a healthy tree on a loaded CI box —
/// debug binaries, several daemons, and concurrent jobs stack up — and the
/// suite's wall-clock cost is bounded by how fast the waits *succeed*, not
/// by this deadline, so be generous. (The Windows leg blew even 240s on the
/// task-completion wait on 2026-07-12; that incident's likely mechanism — a
/// StartTask lost to a fire-and-forget wire — is now fixed at the product
/// level: delegation resolves through an application delivery receipt with
/// at-least-once re-send + receiver dedup, so by the time `ctl peer task`
/// reports `delivery: "acknowledged"` the task is dispatched on B and this
/// deadline only covers the scripted run itself.)
const PEER_WAIT_TIMEOUT: Duration = Duration::from_secs(240);

fn intendant_bin() -> &'static str {
    // Referencing the runtime binary's env var makes Cargo build it too —
    // the caller resolves `intendant-runtime` as its sibling on disk.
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
            // Isolate from the host: fresh HOME (session logs, config,
            // credential leases) and no real provider keys.
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            // Windows Known Folders ignore HOME/USERPROFILE, and the host may
            // export its own state root. Pin access-certs/IAM and all state
            // consumers to this rig, including ctl and daemonless children.
            .env("INTENDANT_HOME", self.home.path().join(".intendant"))
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("MODEL_NAME")
            .env_remove("PRESENCE_PROVIDER")
            .env_remove("PRESENCE_MODEL")
            .env_remove("CU_PROVIDER")
            .env_remove("CU_MODEL")
            // Session-log retention toggles: an ambient debug gate would
            // satisfy the snapshot-less-provider fallback assertion without
            // exercising the fallback, and keep-all would mask rotation.
            .env_remove("INTENDANT_LOG_MESSAGES_JSON")
            .env_remove("INTENDANT_CONTEXT_SNAPSHOT_KEEP_ALL")
            // A host shell exporting the Connect rendezvous URL would make
            // the daemon-lane tests dial out; the suite is no-network.
            .env_remove("INTENDANT_CONNECT_RENDEZVOUS_URL")
            // Supervised shells (native runtime children, external
            // backends) inherit a coordination-space bind; honoring it
            // here would write this rig's session declarations into the
            // HOST's live bus space instead of the fresh HOME below.
            .env_remove("INTENDANT_COORDINATION_DIR")
            // The mock provider's request tap is per-test opt-in (the
            // coordination prefix e2e sets it on its own daemon); an
            // inherited path would make unrelated rigs cross-write one
            // dump file.
            .env_remove("INTENDANT_MOCK_REQUEST_DUMP")
            // The suite is display-free by contract, but a host with a live
            // X session at :0 (a self-hosted runner doubling as a desktop)
            // breaks that hermeticity: the caller's vision probe finds the
            // socket, exports DISPLAY=:0, and the runtime's fail-closed
            // user-display gate then refuses every exec_command without a
            // grant. Pin the virtual-display convention instead — nothing
            // here opens an X connection, and display ids > 0 need no grant.
            .env("DISPLAY", ":99")
            // The macOS/Windows half of the same contract: display
            // enumeration and capture serve a deterministic 1280×720
            // synthetic source instead of touching ScreenCaptureKit or
            // GDI/DXGI. Without this, a Windows daemon's startup
            // auto-activation BitBlts the runner's real desktop (or spins
            // in an Access-denied retry storm when the runner's screen is
            // locked), and a macOS grant starts a real SCK stream of the
            // runner account's screen. Honored only alongside
            // PROVIDER=mock — fail closed, like the provider itself.
            .env("INTENDANT_MOCK_DISPLAY", "synthetic")
            // Hermeticity of the capacity plane: the monitor otherwise
            // probes the HOST's real memory, so a loaded CI box flips
            // stage defer at zero residents and suffixes every
            // untargeted dispatch ack — three exact-ack pins broke live
            // this way (2026-08-07 merge groups). Same fail-closed
            // contract: honored only alongside PROVIDER=mock. The
            // capacity e2e still exercises the RESIDENT-BOUND path via
            // INTENDANT_CAPACITY_MAX_RESIDENT, which reads no host
            // state.
            .env("INTENDANT_MOCK_MEMORY", "nominal")
            .env("PROVIDER", "mock");
        cmd
    }

    /// Run to completion with a hard timeout; on expiry the child is
    /// killed (kill_on_drop) and the test fails with captured output.
    async fn run(&self, mut cmd: tokio::process::Command) -> std::process::Output {
        let child = cmd.spawn().expect("spawn intendant");
        match tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output()).await {
            Ok(output) => output.expect("collect output"),
            Err(_) => panic!("intendant did not exit within {RUN_TIMEOUT:?}"),
        }
    }

    /// Concatenated session.jsonl contents from every session dir the run
    /// produced under the isolated home.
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

    /// Concatenated per-turn artifacts (`turns/*.txt`, `turns/*.json`) —
    /// large payloads like runtime stdout are offloaded there rather than
    /// inlined in session.jsonl.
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

/// Last `max` bytes of `contents`, starting on a char boundary —
/// panic-message-sized views of daemon logs and session state.
fn tail(contents: &str, max: usize) -> String {
    let mut start = contents.len().saturating_sub(max);
    while !contents.is_char_boundary(start) {
        start += 1;
    }
    contents[start..].to_string()
}

/// The port from a daemon's `Dashboard: http(s)://127.0.0.1:<port>`
/// startup line, if `log` contains it yet. The daemon prints that line
/// only after its listener is bound, reporting the port it actually
/// holds — under `--web 0` (kernel-assigned port) the line is the one
/// truthful source for where it landed. Same contract the CI
/// dashboard-boot step consumes from the same log with sed
/// (`.github/workflows/windows.yml`).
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

/// A persistent-daemon variant of [`TestRig`]: the same isolated binary
/// invocation, but running as an idle `--web` daemon on a loopback port
/// instead of a one-shot task.
struct DaemonRig {
    /// Declared first so drop kills the daemon (kill_on_drop) before the
    /// rig's temp dirs are removed — fields drop in declaration order, and
    /// a still-running process holds open log handles on Windows.
    child: tokio::process::Child,
    rig: TestRig,
    /// The port the daemon actually bound (parsed from its `Dashboard:`
    /// startup line; the daemon picks it itself under `--web 0`).
    port: u16,
}

impl DaemonRig {
    /// This daemon's per-boot loopback admission token, read from the
    /// rig home the way any owner process discovers it — the same file
    /// `intendant ctl` auto-reads. Raw HTTP/WS tests attach it because
    /// tokenless loopback stopped binding the trusted-local lane; `ctl`
    /// tests need nothing (discovery is built in).
    fn loopback_token(&self) -> String {
        rig_loopback_token(&self.rig, self.port)
    }

    /// A reqwest client presenting this daemon's loopback admission
    /// token on every request (default header) — the raw-HTTP twin of
    /// the discovery `ctl` performs automatically. Tests shadow their
    /// boot-probe client with this after `spawn_daemon`.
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

    /// Tail of the daemon's combined stdout/stderr log, for failure context.
    fn log_tail(&self) -> String {
        let path = self.rig.home.path().join("daemon.log");
        let contents = std::fs::read_to_string(&path).unwrap_or_default();
        tail(&contents, 4000)
    }

    /// The daemon's durable federated peer-event record (`peers.jsonl`;
    /// see `peer::spawn_peer_log_writer`), in full: connection
    /// transitions and delegation-time activity live here, on the
    /// *sending* daemon, where a lost cross-daemon message leaves its
    /// only trace. The file lives in the daemon's *session* log dir —
    /// `build_and_hydrate_peer_registry(log_dir, …)` is called with the
    /// daemon session's directory (startup/wiring.rs), not the logs
    /// root — so scan every session dir like [`TestRig::session_logs`]
    /// does. (This helper originally read a flat
    /// `.intendant/logs/peers.jsonl` that nothing writes, so the
    /// forensics rail dumped empty; the receipt assertion made that
    /// visible.)
    ///
    /// Wait probes must search this full record, never
    /// [`Self::peer_log_tail`]'s bounded window: the record only ever
    /// grows, so a line that landed early is pushed further above any
    /// fixed-size tail by every later event — a probe reading the tail
    /// can permanently miss what it waits for (the 2026-07-16
    /// `task_receipt` merge-queue ejections).
    fn peer_log(&self) -> String {
        let logs_dir = self.rig.home.path().join(".intendant").join("logs");
        let mut combined = String::new();
        if let Ok(entries) = std::fs::read_dir(&logs_dir) {
            for entry in entries.flatten() {
                if let Ok(contents) = std::fs::read_to_string(entry.path().join("peers.jsonl")) {
                    combined.push_str(&contents);
                    combined.push('\n');
                }
            }
        }
        combined
    }

    /// Bounded tail of [`Self::peer_log`], for failure-dump context only
    /// — dumps ride inside panic messages and must stay
    /// panic-message-sized.
    fn peer_log_tail(&self) -> String {
        tail(&self.peer_log(), 4000)
    }
}

/// Spawn an idle daemon (no task) with the given mock script on a
/// kernel-assigned port and wait until its gateway serves the agent card —
/// the same readiness probe as the peer-sessions smoke rig
/// (`tests/skills/peer-sessions-smoke`). The bound port is on the returned
/// rig (`DaemonRig::port`).
async fn spawn_daemon(client: &reqwest::Client, script: &serde_json::Value) -> DaemonRig {
    spawn_daemon_on_rig(client, TestRig::new(), script, false).await
}

/// [`spawn_daemon`] against a caller-prepared rig — used when the rig's
/// state root needs provisioning (e.g. `access setup`) before boot. With
/// `tls` the daemon is left on its default TLS+mTLS path (it auto-loads
/// the rig's provisioned access certs), so `client` must tolerate the
/// self-signed server cert.
async fn spawn_daemon_on_rig(
    client: &reqwest::Client,
    rig: TestRig,
    script: &serde_json::Value,
    tls: bool,
) -> DaemonRig {
    spawn_daemon_on_rig_with_autonomy(client, rig, script, tls, "full").await
}

/// [`spawn_daemon_on_rig`] with the daemon's `--autonomy` level chosen by
/// the caller — approval-flow scenarios need a level where the gated
/// action actually stages an approval instead of auto-approving.
async fn spawn_daemon_on_rig_with_autonomy(
    client: &reqwest::Client,
    rig: TestRig,
    script: &serde_json::Value,
    tls: bool,
    autonomy: &str,
) -> DaemonRig {
    // These rigs model a *rooted* daemon: an idle --web daemon launched
    // from a markerless cwd runs projectless and then requires an explicit
    // per-session project root — but a peer-delegated task
    // (PeerOp::DelegateTask → ControlMsg::StartTask) carries none, so the
    // daemon's default project must exist for it to run. An empty
    // intendant.toml is the minimal project marker (parses to config
    // defaults; pinned by project.rs's empty-config unit test). A test
    // that seeded its own project config keeps it.
    let project_marker = rig.project.path().join("intendant.toml");
    if !project_marker.exists() {
        std::fs::write(&project_marker, "").expect("mark the daemon rig's project root");
    }
    let script_path = rig.write_script(script);
    let log = std::fs::File::create(rig.home.path().join("daemon.log")).expect("daemon log");
    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script_path)
        // A daemon outlives the test body's reads; piped-but-unread stdio
        // would deadlock once the pipe buffer fills, so tee both streams
        // to a file instead.
        .stdout(log.try_clone().expect("clone daemon log"))
        .stderr(log);
    // `--web 0`: the daemon binds a kernel-assigned port and reports it
    // in its `Dashboard:` startup line — the race-free way to boot a
    // suite's worth of daemons in parallel. (Handing each daemon a
    // pre-picked free port left a window between releasing the probe
    // listener and the daemon's own bind; under concurrent test boots —
    // and macOS's sequential ephemeral-port allocator — the number got
    // re-taken, the daemon truthfully walked to the next free port, and
    // the readiness poll below burned its whole deadline probing the
    // stale one.) No `--advertise-url` either: with a specific loopback
    // bind the daemon auto-advertises exactly
    // `ws(s)://127.0.0.1:<bound port>/ws` (the specific-bind rule in
    // web_gateway/agent_card.rs), the same URL the flag used to spell
    // out, now guaranteed to match the real port.
    cmd.arg("--web")
        .arg("0")
        .args(["--bind", "127.0.0.1", "--no-tui", "--autonomy", autonomy]);
    let http_scheme = if tls {
        "https"
    } else {
        cmd.arg("--no-tls");
        "http"
    };
    let mut child = cmd.spawn().expect("spawn intendant daemon");

    // Phase one of boot: the daemon's actual port, from its startup
    // line (teed into daemon.log). One deadline spans both boot phases —
    // this wait and the gateway readiness poll below.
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
            "daemon did not print its Dashboard startup line within \
             {DAEMON_START_TIMEOUT:?}:\n{}",
            tail(&contents, 4000)
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let mut daemon = DaemonRig { child, rig, port };

    // Readiness. Plain rigs poll the agent card as before. TLS rigs
    // cannot: the gateway's default-mTLS policy requires a client cert
    // for everything except peer access and Connect bootstrap, and the
    // card is not exempt — so a certless probe would spin forever.
    // The pairing doorbell IS deliberately certless (it exists for
    // pre-identity bootstrap), so any HTTP response from it proves the
    // TLS listener is up (the vm pairing script probes the same path).
    let probe_url = if tls {
        format!("{http_scheme}://127.0.0.1:{port}/api/peer-pairing/requests/not-found")
    } else {
        format!("{http_scheme}://127.0.0.1:{port}/.well-known/agent-card.json")
    };
    loop {
        let ready = if tls {
            client.get(&probe_url).send().await.is_ok()
        } else {
            http_get_json(client, &probe_url).await.is_some()
        };
        if ready {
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
            "daemon on port {port} did not answer {probe_url} within \
             {DAEMON_START_TIMEOUT:?}:\n{}",
            daemon.log_tail()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Run `intendant ctl --port <daemon port> <args…>` against a daemon,
/// isolated the same way as the daemon itself. `intendant ctl` honors
/// INTENDANT_MCP_URL / INTENDANT_PORT / INTENDANT_SESSION_ID /
/// INTENDANT_MANAGED_CONTEXT from the environment — a test run from inside a
/// supervised session inherits them and would target the wrong daemon — so
/// scrub them and let `--port` select exactly this daemon. Authentication
/// is the real discovery path: ctl reads the daemon's per-boot loopback
/// admission token from the rig HOME the way any owner process would, and
/// the request binds the root-capable `local_process` default on a fresh,
/// grant-less HOME.
async fn ctl(daemon: &DaemonRig, args: &[&str]) -> std::process::Output {
    ctl_on_rig(&daemon.rig, daemon.port, args).await
}

/// [`ctl`] for the few tests that hand-spawn a daemon before wrapping it in
/// `DaemonRig` (fixed-port approval/display fixtures). Authentication and env
/// isolation must stay identical to the normal helper.
async fn ctl_on_rig(rig: &TestRig, port: u16, args: &[&str]) -> std::process::Output {
    let mut cmd = rig.command();
    cmd.env_remove("INTENDANT_MCP_URL")
        .env_remove("INTENDANT_PORT")
        .env_remove("INTENDANT_SESSION_ID")
        .env_remove("INTENDANT_MANAGED_CONTEXT");
    cmd.arg("ctl")
        .arg("--port")
        .arg(port.to_string())
        .args(args);
    rig.run(cmd).await
}

/// The loopback admission token a daemon booted against `rig`'s home
/// minted for `port` — for tests that spawn the daemon by hand instead
/// of through [`spawn_daemon`]. Same file every owner process reads.
fn rig_loopback_token(rig: &TestRig, port: u16) -> String {
    let path = rig
        .home
        .path()
        .join(".intendant")
        .join("loopback-tokens")
        .join(format!("{port}.token"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read loopback token {}: {e}", path.display()))
        .trim()
        .to_string()
}

/// Acceptance for the per-boot loopback admission token: the 2026-07-19
/// scavenge shape — a permissive-looking `--no-tls` dev/QA daemon on a
/// home — no longer grants owner posture to whatever can reach its
/// port. Tokenless raw HTTP and tokenless ctl are refused with the
/// named, actionable error; discovery-driven ctl and token'd raw HTTP
/// round-trip an agenda write. The token is default-ON for every
/// posture: this daemon is exactly the `--no-tls` shape that used to be
/// wide open.
#[tokio::test]
async fn loopback_token_closes_tokenless_drive_by_on_no_tls_daemons() {
    let client = reqwest::Client::new();
    let idle_script = serde_json::json!({ "profiles": [] });
    let daemon = spawn_daemon(&client, &idle_script).await;
    let port = daemon.port;

    // Raw tokenless loopback HTTP to an owner surface: named refusal.
    let refused = client
        .get(format!("http://127.0.0.1:{port}/api/sessions"))
        .send()
        .await
        .expect("tokenless request completes");
    assert_eq!(refused.status(), 401, "tokenless loopback must be refused");
    let body = refused.text().await.expect("refusal body");
    assert!(
        body.contains("loopback-tokens") && body.contains("INTENDANT_LOOPBACK_TOKEN"),
        "refusal must name the token file and env override: {body}"
    );

    // Tokenless /mcp (the ctl lane's endpoint) is refused the same way.
    let mcp_refused = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "get_status", "arguments": {} }
        }))
        .send()
        .await
        .expect("tokenless mcp request completes");
    assert_eq!(
        mcp_refused.status(),
        401,
        "tokenless loopback /mcp must be refused"
    );

    // Tokenless ctl — a foreign home holds no token file, modeling a
    // caller that can reach the port but cannot read the owner's home.
    let foreign = TestRig::new();
    let mut cmd = foreign.command();
    cmd.env_remove("INTENDANT_MCP_URL")
        .env_remove("INTENDANT_PORT")
        .env_remove("INTENDANT_SESSION_ID")
        .env_remove("INTENDANT_MANAGED_CONTEXT")
        .env_remove("INTENDANT_LOOPBACK_TOKEN");
    cmd.arg("ctl")
        .arg("--port")
        .arg(port.to_string())
        .args(["agenda", "add", "scavenged note"]);
    let output = foreign.run(cmd).await;
    assert!(
        !output.status.success(),
        "tokenless ctl must be refused:\n{}",
        text_of(&output)
    );
    assert!(
        text_of(&output).contains("loopback"),
        "ctl refusal must surface the named loopback-token error:\n{}",
        text_of(&output)
    );

    // ctl from the daemon's own home: zero-friction file discovery.
    let added = ctl(&daemon, &["agenda", "add", "token accepted"]).await;
    assert!(added.status.success(), "{}", text_of(&added));
    let listed = ctl(&daemon, &["agenda", "list", "--open", "--json"]).await;
    assert!(listed.status.success(), "{}", text_of(&listed));
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("token accepted"),
        "agenda write must round-trip:\n{}",
        text_of(&listed)
    );

    // The ctl read verbs ride the loopback /api lane with the same
    // zero-friction token: the raw op-log page serves the add op just
    // written, `--json` verbatim.
    let ops = ctl(&daemon, &["agenda", "ops", "--json"]).await;
    assert!(ops.status.success(), "{}", text_of(&ops));
    let ops_stdout = String::from_utf8_lossy(&ops.stdout);
    let ops_page: serde_json::Value = serde_json::from_str(ops_stdout.trim()).unwrap_or_else(|e| {
        panic!("agenda ops --json must print the endpoint body: {e}\n{ops_stdout}")
    });
    assert!(
        ops_page["ops"].as_array().is_some_and(|entries| entries
            .iter()
            .any(|entry| entry["op"]["op"]["type"] == "add"
                && entry["op"]["op"]["title"] == "token accepted")),
        "the op-log page must serve the add op: {ops_page}"
    );
    assert!(
        ops_page["log_len"].as_u64().is_some_and(|len| len >= 1),
        "{ops_page}"
    );
    // The human rendering resolves too (same lane, formatted rows).
    let ops_human = ctl(&daemon, &["agenda", "ops"]).await;
    assert!(ops_human.status.success(), "{}", text_of(&ops_human));
    assert!(
        String::from_utf8_lossy(&ops_human.stdout).contains("add"),
        "{}",
        text_of(&ops_human)
    );
    // The occurrence journal serves through the same lane (empty on a
    // fresh daemon — the page shape is the assertion).
    let occurrences = ctl(&daemon, &["agenda", "occurrences", "--json"]).await;
    assert!(occurrences.status.success(), "{}", text_of(&occurrences));
    let occurrences_stdout = String::from_utf8_lossy(&occurrences.stdout);
    let occurrences_page: serde_json::Value = serde_json::from_str(occurrences_stdout.trim())
        .unwrap_or_else(|e| {
            panic!(
                "agenda occurrences --json must print the endpoint body: {e}\n{occurrences_stdout}"
            )
        });
    assert!(
        occurrences_page["occurrences"].is_array(),
        "{occurrences_page}"
    );
    assert!(
        occurrences_page["next_since"].is_u64(),
        "{occurrences_page}"
    );

    // Raw HTTP with the discovered token reaches the same surface that
    // refused above.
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

    // The admitted write recorded the unchanged owner actor: the token
    // authenticates admission to the loopback posture, it does not mint
    // a new principal class.
    let agenda = http_get_json(&authed, &format!("http://127.0.0.1:{port}/api/agenda"))
        .await
        .expect("GET /api/agenda");
    let item = agenda["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["title"] == "token accepted")
        .cloned()
        .unwrap_or_else(|| panic!("added item missing from agenda: {agenda}"));
    assert_eq!(
        item["provenance"]["kind"], "local_process",
        "token'd ctl must record the local_process actor: {item}"
    );

    // The env override is a first-class discovery rung: a foreign home
    // WITH the exported token succeeds.
    let mut cmd = foreign.command();
    cmd.env_remove("INTENDANT_MCP_URL")
        .env_remove("INTENDANT_PORT")
        .env_remove("INTENDANT_SESSION_ID")
        .env_remove("INTENDANT_MANAGED_CONTEXT")
        .env("INTENDANT_LOOPBACK_TOKEN", daemon.loopback_token());
    cmd.arg("ctl")
        .arg("--port")
        .arg(port.to_string())
        .args(["status"]);
    let output = foreign.run(cmd).await;
    assert!(
        output.status.success(),
        "env-override ctl must succeed:\n{}",
        text_of(&output)
    );
}

/// Acceptance for the ratified transport ruling (option (i),
/// 2026-07-20): a TLS-posture daemon admits token'd CLEARTEXT loopback
/// for CLI-class owner clients through the one shared admission
/// predicate — so an unsupervised shell driving a TLS daemon
/// out-of-session (the original failure shape behind the loopback
/// program) round-trips for the first time. Tokenless cleartext keeps
/// the strict-TLS 426.
#[tokio::test]
async fn tls_daemon_admits_tokened_cleartext_ctl_round_trip() {
    let insecure_probe = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .expect("probe client");
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the daemon rig's project root");
    let setup = {
        let mut cmd = rig.command();
        cmd.args([
            "access",
            "setup",
            "--ip",
            "127.0.0.1",
            "--host",
            "localhost",
            "--name",
            "loopback-token-tls",
            "--no-serve-certs",
            "--force",
        ]);
        rig.run(cmd).await
    };
    assert!(
        setup.status.success(),
        "access setup failed:\n{}",
        text_of(&setup)
    );
    let idle_script = serde_json::json!({ "profiles": [] });
    let daemon = spawn_daemon_on_rig(&insecure_probe, rig, &idle_script, true).await;
    let port = daemon.port;

    // Tokenless cleartext to the secure port keeps the 426 refusal.
    let plain = reqwest::Client::new();
    let refused = plain
        .get(format!("http://127.0.0.1:{port}/api/sessions"))
        .send()
        .await
        .expect("tokenless cleartext request completes");
    assert_eq!(
        refused.status(),
        426,
        "tokenless cleartext must keep the strict-TLS refusal"
    );

    // The unsupervised-shell shape: explicit binary path, scrubbed
    // session env, HOME = the daemon's home. ctl auto-discovers the
    // per-boot token and speaks token'd cleartext through the shared
    // admission predicate — 426 carved out, mTLS gate exempted, the
    // /mcp ladder binds local_process.
    let added = ctl(&daemon, &["agenda", "add", "tls cleartext admitted"]).await;
    assert!(added.status.success(), "{}", text_of(&added));
    let listed = ctl(&daemon, &["agenda", "list", "--open", "--json"]).await;
    assert!(listed.status.success(), "{}", text_of(&listed));
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("tls cleartext admitted"),
        "agenda write must round-trip over token'd cleartext:\n{}",
        text_of(&listed)
    );
}

/// The daemon's HTTP/ctl MCP facade has no in-process `TaskLauncher`; new
/// work must ride `ControlMsg::StartTask` to the session supervisor. This
/// pins the public CLI seam that previously returned "no task launcher
/// configured" from an otherwise healthy idle daemon.
#[tokio::test]
async fn ctl_task_start_dispatches_a_new_managed_session() {
    let client = reqwest::Client::new();
    let script = serde_json::json!({
        "profiles": [{
            "steps": [{
                "content": "ctl task start reached the model",
                "tool_calls": [{
                    "name": "signal_done",
                    "arguments": { "message": "ctl task start complete" }
                }]
            }]
        }]
    });
    let daemon = spawn_daemon(&client, &script).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={}",
        daemon.port,
        rig_loopback_token(&daemon.rig, daemon.port)
    ))
    .await
    .expect("connect dashboard websocket");

    let output = ctl(
        &daemon,
        &["task", "start", "--task", "exercise ctl task dispatch"],
    )
    .await;
    assert!(
        output.status.success(),
        "ctl task start failed:\n{}",
        text_of(&output)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("ok (new session dispatched)"),
        "ctl returned a non-dispatch acknowledgment: {stdout}"
    );

    let started = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(serde_json::Value::as_str) == Some("session_started")
            && json.get("task").and_then(serde_json::Value::as_str)
                == Some("exercise ctl task dispatch")
    })
    .await
    .unwrap_or_else(|| panic!("ctl task never started a session:\n{}", daemon.log_tail()));
    let session_id = started
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .expect("started session id")
        .to_string();

    complete_and_stop_session(&mut ws, &session_id, || daemon.log_tail()).await;
}

/// The same-home sibling-token handoff (ratified follow-up to the
/// loopback admission token): an owner-posture caller on daemon A asks
/// `/api/local-daemons/tokens` and receives the per-instance tokens A's
/// state root holds — including sibling daemon B booted on the SAME
/// home — and B's returned token admits B's owner surfaces. The route
/// itself is owner-posture: tokenless callers are refused before it.
#[tokio::test]
async fn same_home_sibling_token_handoff_admits_the_sibling() {
    let client = reqwest::Client::new();
    let idle_script = serde_json::json!({ "profiles": [] });
    let daemon_a = spawn_daemon(&client, &idle_script).await;
    let port_a = daemon_a.port;

    // Daemon B: booted by hand against the SAME rig home (`--web 0`,
    // its own log file for the port parse).
    let script_path = daemon_a.rig.write_script(&idle_script);
    let log_b = daemon_a.rig.home.path().join("daemon-b.log");
    let log_file = std::fs::File::create(&log_b).expect("daemon-b log");
    let mut cmd = daemon_a.rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script_path)
        .stdout(log_file.try_clone().expect("clone daemon-b log"))
        .stderr(log_file)
        .arg("--web")
        .arg("0")
        .args([
            "--bind",
            "127.0.0.1",
            "--no-tui",
            "--no-tls",
            "--autonomy",
            "full",
        ]);
    let mut child_b = cmd.spawn().expect("spawn sibling daemon");
    let deadline = tokio::time::Instant::now() + DAEMON_START_TIMEOUT;
    let port_b = loop {
        let contents = std::fs::read_to_string(&log_b).unwrap_or_default();
        if let Some(port) = dashboard_port(&contents) {
            break port;
        }
        if let Ok(Some(status)) = child_b.try_wait() {
            panic!("sibling daemon exited during startup ({status}):\n{contents}");
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "sibling daemon never printed its Dashboard line:\n{contents}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_ne!(port_a, port_b);

    // Tokenless callers never reach the handoff (owner-posture only).
    let refused = client
        .get(format!(
            "http://127.0.0.1:{port_a}/api/local-daemons/tokens"
        ))
        .send()
        .await
        .expect("tokenless handoff request completes");
    assert_eq!(refused.status(), 401);

    // The owner-posture caller receives both same-home instances…
    let authed = daemon_a.authed_client();
    let payload: serde_json::Value = authed
        .get(format!(
            "http://127.0.0.1:{port_a}/api/local-daemons/tokens"
        ))
        .send()
        .await
        .expect("handoff request completes")
        .error_for_status()
        .expect("handoff must serve the owner")
        .json()
        .await
        .expect("handoff JSON");
    let instances = payload["instances"].as_array().expect("instances array");
    let entry = |port: u16| {
        instances
            .iter()
            .find(|inst| inst["port"] == port)
            .unwrap_or_else(|| panic!("port {port} missing from handoff: {payload}"))
    };
    assert_eq!(entry(port_a)["self"], true);
    let sibling = entry(port_b);
    assert_eq!(sibling["self"], false);
    let sibling_token = sibling["token"].as_str().expect("sibling token");

    // …and the sibling's token admits the sibling's owner surface.
    let admitted = client
        .get(format!("http://127.0.0.1:{port_b}/api/sessions"))
        .header("x-intendant-loopback-token", sibling_token)
        .send()
        .await
        .expect("sibling request completes");
    assert!(
        admitted.status().is_success(),
        "sibling token must admit the sibling: {}",
        admitted.status()
    );
    let denied = client
        .get(format!("http://127.0.0.1:{port_b}/api/sessions"))
        .send()
        .await
        .expect("tokenless sibling request completes");
    assert_eq!(denied.status(), 401);

    let _ = child_b.start_kill();
}

/// Parse a ctl run's stdout as the single JSON document the command prints.
fn stdout_json(output: &std::process::Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "ctl did not print one JSON document ({e}):\n{}",
            text_of(output)
        )
    })
}

/// A successful process can still return a structured tool refusal. Preserve
/// its stdout/stderr when an agenda write did not actually mint an item.
fn minted_item_id(output: &std::process::Output) -> String {
    assert!(output.status.success(), "{}", text_of(output));
    stdout_json(output)["item"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| {
            panic!(
                "agenda add returned no minted item id:\n{}",
                text_of(output)
            )
        })
        .to_string()
}

async fn http_get_json(client: &reqwest::Client, url: &str) -> Option<serde_json::Value> {
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

/// The first peer in `GET /api/peers` whose connection is up, if any.
async fn connected_peer(client: &reqwest::Client, port: u16) -> Option<serde_json::Value> {
    let peers = http_get_json(client, &format!("http://127.0.0.1:{port}/api/peers")).await?;
    peers
        .get("peers")?
        .as_array()?
        .iter()
        .find(|peer| {
            peer.pointer("/connection_state/state")
                .and_then(|v| v.as_str())
                == Some("connected")
        })
        .cloned()
}

/// [`poll_until`]'s non-panicking core: poll `probe` every 250 ms until it
/// yields `Some`, or return `None` once `timeout` elapses — for
/// opportunistic waits where the caller has a recovery move on a miss
/// (e.g. re-delegating a possibly-lost peer task) rather than a verdict.
async fn try_poll_until<T, Fut>(timeout: Duration, mut probe: impl FnMut() -> Fut) -> Option<T>
where
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(found) = probe().await {
            return Some(found);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Poll `probe` every 250 ms until it yields `Some`, panicking after
/// `timeout` — the suite's polling convention for daemon-shaped tests
/// (one-shot runs use [`TestRig::run`]'s hard timeout instead). On timeout
/// the panic carries `context()`: pass the relevant daemon log/session
/// tails so the failure says *why* it stalled, not just that it did
/// (`String::new` when there is nothing useful to dump).
async fn poll_until<T, Fut>(
    what: &str,
    timeout: Duration,
    probe: impl FnMut() -> Fut,
    context: impl Fn() -> String,
) -> T
where
    Fut: std::future::Future<Output = Option<T>>,
{
    match try_poll_until(timeout, probe).await {
        Some(found) => found,
        None => panic!(
            "timed out after {timeout:?} waiting for {what}:\n{}",
            context()
        ),
    }
}

#[tokio::test]
async fn direct_mode_completes_a_scripted_task_through_the_real_stack() {
    let rig = TestRig::new();
    // The marker appears nowhere in the task or scripted content — only the
    // runtime's tool result can introduce it, so step two's expectation
    // proves the exec round-tripped through the sandboxed runtime.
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
    // The exec dispatched to the runtime (runtime function name) and was
    // auto-approved under --autonomy full.
    assert!(
        logs.contains("execAsAgent"),
        "session log missing the runtime dispatch:\n{logs}"
    );
    assert!(
        logs.contains("auto_approved"),
        "session log missing the autonomy decision:\n{logs}"
    );
    // The mock provider has no request_snapshot, so no context snapshot
    // exists for any turn — the messages dump must then be written as the
    // turn's only exact input record, debug gate or not.
    let logs_dir = rig.home.path().join(".intendant").join("logs");
    let messages_dump_present = std::fs::read_dir(&logs_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|session| {
            session
                .path()
                .join("turns/turn_001_messages.json")
                .is_file()
        });
    assert!(
        messages_dump_present,
        "snapshot-less provider must fall back to the messages dump"
    );
    // The done signal fires only after the mock's expectation saw the
    // runtime's output in the transcript — the round-trip proof.
    assert!(
        logs.contains("mock run complete"),
        "session log missing the done signal:\n{logs}"
    );
    // Direct evidence too: the offloaded runtime stdout artifact.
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

/// Append a child pipe's lines into a shared buffer as they arrive.
fn drain_pipe_into(
    pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    buf: std::sync::Arc<std::sync::Mutex<String>>,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::AsyncBufReadExt;
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(pipe).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(mut guard) = buf.lock() {
                guard.push_str(&line);
                guard.push('\n');
            }
        }
    })
}

/// Poll a shared output buffer until `needle` appears (returning the full
/// buffer) or the timeout elapses (panicking with the buffer for context).
async fn wait_for_output(
    buf: &std::sync::Arc<std::sync::Mutex<String>>,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snapshot = buf.lock().map(|guard| guard.clone()).unwrap_or_default();
        if snapshot.contains(needle) {
            return snapshot;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {needle:?} in daemon output:\n{snapshot}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Read WebSocket text frames until one satisfies `pred`; `None` on
/// timeout (callers decide whether that is fatal and what context to dump).
async fn next_matching_ws_event<S>(
    ws: &mut S,
    timeout: Duration,
    mut pred: impl FnMut(&serde_json::Value) -> bool,
) -> Option<serde_json::Value>
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    use futures_util::StreamExt;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
        let msg = tokio::time::timeout(remaining, ws.next())
            .await
            .ok()?
            .expect("/ws stream ended unexpectedly")
            .expect("/ws read failed");
        if let tokio_tungstenite::tungstenite::Message::Text(text) = msg {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                if pred(&json) {
                    return Some(json);
                }
            }
        }
    }
}

/// Drive a supervised session over `/ws` through its happy-path completion
/// contract: wait for the session's `round_complete`, then send an explicit
/// `stop_session`, then require a `session_ended` without an `error_kind`.
///
/// This encodes what "done" means for a supervised daemon session — after
/// its done signal the loop finishes the round and the session *parks*
/// awaiting follow-ups; `session_ended` fires only on an explicit stop or an
/// error. A scenario that asserts `session_ended` straight after completion
/// therefore hangs for the full harness timeout (a real past failure on
/// this suite) — use this helper instead. Scenario-specific completion
/// evidence (done-signal messages, runtime round-trip markers in the
/// session log) stays in the test; `context` supplies the daemon
/// stderr/log tail for panic messages when an event never arrives.
async fn complete_and_stop_session<S>(ws: &mut S, session_id: &str, context: impl Fn() -> String)
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + futures_util::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
{
    use futures_util::SinkExt;

    // Task completion: the loop finishes its round (done signal) and the
    // session parks for follow-ups — by design there is no SessionEnded
    // here, so round_complete is the completion signal.
    next_matching_ws_event(ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "session {session_id} never completed its round; daemon context:\n{}",
            context()
        )
    });

    // The parked session ends when explicitly stopped — the one place a
    // supervised session emits session_ended on the happy path.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "stop_session",
            "session_id": session_id,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send stop_session");
    let ended = next_matching_ws_event(ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_ended")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "stopped session {session_id} never ended; daemon context:\n{}",
            context()
        )
    });
    assert!(
        ended.get("error_kind").is_none_or(|v| v.is_null()),
        "user-stopped session must end without an error class, got {ended}"
    );
}

/// The daemon lane, projectless: booted from an empty (markerless) temp
/// cwd it must come up serving — no cwd baseline scan, `project_root:
/// null` on the gateway — run a CreateSession that carries an explicit
/// `project_root` to completion, and fail one without it with the
/// structured `no_project` error kind instead of adopting cwd.
///
/// "Completion" for a supervised session is `round_complete` plus the done
/// signal in its log: by design the session then parks awaiting follow-ups
/// (no SessionEnded on task completion); [`complete_and_stop_session`]
/// encodes that contract, ending with an explicit stop.
#[tokio::test]
async fn projectless_daemon_serves_and_requires_an_explicit_session_project() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    // Projectless daemons keep durable dashboard defaults under their state
    // root without turning that root into a session project.
    let daemon_state = rig.home.path().join(".intendant");
    std::fs::create_dir_all(&daemon_state).expect("create daemon state root");
    std::fs::write(
        daemon_state.join("intendant.toml"),
        "[agent.codex]\nmodel = \"gpt-5.6-sol\"\n\n[agent.claude_code]\nmodel = \"fable\"\n",
    )
    .expect("seed daemon-wide settings");
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Working in the explicit project.",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 1, "command": "echo PROJECTLESS_E2E_ROUNDTRIP" } }] },
                { "expect_transcript_contains": "PROJECTLESS_E2E_ROUNDTRIP",
                  "content": "All work finished.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "projectless mock run complete" } }] }
            ]
        }]
    }));
    // The session's project: a real directory, distinct from the daemon's
    // (empty, markerless) launch cwd, passed explicitly per session.
    let session_project = tempfile::tempdir().expect("session project dir");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script).args([
        "--no-tls",
        "--autonomy",
        "full",
        "--web",
        "18921", // base only: the daemon scans forward if taken; the real
                 // port is parsed from the "Dashboard:" startup line.
    ]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    // (a) It comes up projectless and serves.
    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    assert!(
        stderr_so_far.contains("Projectless daemon:"),
        "missing the projectless startup line:\n{stderr_so_far}"
    );
    assert!(
        stderr_so_far.contains("rewind snapshots off: the daemon has no project"),
        "the projectless daemon still tried to watch a project root:\n{stderr_so_far}"
    );
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");

    // Owner-posture API calls need the boot's admission token like any
    // raw-HTTP consumer; the daemon minted it before printing the
    // Dashboard line this fn just waited for.
    let http = {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-intendant-loopback-token",
            rig_loopback_token(&rig, port)
                .parse()
                .expect("token header value"),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("token-authed client")
    };
    let base = format!("http://127.0.0.1:{port}");
    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    let project_root_body: serde_json::Value = loop {
        match http.get(format!("{base}/api/project-root")).send().await {
            Ok(resp) if resp.status().is_success() => {
                break resp.json().await.expect("project-root JSON")
            }
            _ if tokio::time::Instant::now() >= deadline => {
                panic!("gateway never served /api/project-root");
            }
            _ => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    };
    assert!(
        project_root_body
            .get("project_root")
            .is_some_and(|v| v.is_null()),
        "projectless daemon must report project_root: null, got {project_root_body}"
    );

    // Config scope is independent of project scope: Settings loads and saves
    // against the daemon root while /api/project-root remains null.
    let mut settings: serde_json::Value = http
        .get(format!("{base}/api/settings"))
        .send()
        .await
        .expect("GET projectless settings")
        .error_for_status()
        .expect("projectless settings status")
        .json()
        .await
        .expect("projectless settings JSON");
    assert_eq!(settings["codex_model"], "gpt-5.6-sol");
    assert_eq!(settings["claude_model"], "fable");
    assert!(settings["codex_models"]
        .as_array()
        .is_some_and(|models| models.iter().all(|model| model["id"] != "gpt-5.6")));
    settings["codex_model"] = serde_json::json!("gpt-5.6-terra");
    settings["claude_model"] = serde_json::json!("sonnet");
    let save: serde_json::Value = http
        .post(format!("{base}/api/settings"))
        .json(&settings)
        .send()
        .await
        .expect("POST projectless settings")
        .error_for_status()
        .expect("projectless settings save status")
        .json()
        .await
        .expect("projectless settings save JSON");
    assert_eq!(save["ok"], true);
    let saved = std::fs::read_to_string(daemon_state.join("intendant.toml"))
        .expect("read daemon-wide settings");
    assert!(saved.contains("model = \"gpt-5.6-terra\""), "{saved}");
    assert!(saved.contains("model = \"sonnet\""), "{saved}");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");

    // (c) CreateSession WITHOUT a project root: the structured failure,
    // not a dead session and not a cwd-rooted one. The very first control
    // message can race daemon startup on a saturated box — the gateway
    // task accepts /ws a beat before the supervisor's bus subscription —
    // so retry the send until the structured failure arrives.
    let mut ended = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "must not start without a project",
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send projectless create_session");
        ended = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("session_ended")
        })
        .await;
        if ended.is_some() {
            break;
        }
    }
    let ended = ended.unwrap_or_else(|| {
        panic!(
            "no session_ended for the projectless create; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    assert_eq!(
        ended.get("error_kind").and_then(|v| v.as_str()),
        Some("no_project"),
        "expected the structured no_project failure, got {ended}"
    );
    assert!(
        ended
            .get("reason")
            .and_then(|v| v.as_str())
            .is_some_and(|reason| reason.contains("no project selected")),
        "no_project reason should tell the user to pick a project, got {ended}"
    );

    // (b) CreateSession WITH an explicit project root runs the scripted
    // task through the real stack to completion.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "create_session",
            "task": "run the scripted command in the explicit project",
            "project_root": session_project.path().to_string_lossy(),
            "direct": true,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send rooted create_session");
    let started = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_started")
            && json
                .get("task")
                .and_then(|v| v.as_str())
                .is_some_and(|task| task.contains("explicit project"))
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "rooted create never started; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let started_id = started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("session_started carries a session id")
        .to_string();
    // Completion + shutdown ride the suite's supervised-session contract:
    // round_complete, an explicit stop, then a clean session_ended.
    complete_and_stop_session(&mut ws, &started_id, || {
        stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
    })
    .await;
    let logs = rig.session_logs();
    assert!(
        logs.contains("projectless mock run complete"),
        "session log missing the done signal:\n{logs}"
    );
    assert!(
        logs.contains("PROJECTLESS_E2E_ROUNDTRIP")
            || rig.turn_artifacts().contains("PROJECTLESS_E2E_ROUNDTRIP"),
        "missing the runtime round-trip evidence"
    );

    child.kill().await.expect("stop the daemon");
}

/// Worktree sessions, the daemon lane: `CreateSession { worktree: true }`
/// must branch a fresh worktree off the project's HEAD and run the session
/// INSIDE it. The scripted loop proves the cwd through the real runtime by
/// writing a relative-path probe file — it must land in the worktree
/// checkout, not the base project — and the session's recorded meta pins
/// the linkage (branch, checkout path, base branch/sha) plus the effective
/// project root.
#[tokio::test]
async fn create_session_with_worktree_runs_inside_the_worktree() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    // The daemon's default project is a real git repo with one commit
    // (worktree launches branch from HEAD, so an empty repo is an error by
    // design). intendant.toml doubles as the rooted-daemon marker
    // spawn_daemon_on_rig would write; committing it keeps the base clean.
    let project = rig.project.path().to_path_buf();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&project)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "e2e@test.com"]);
    git(&["config", "user.name", "E2E"]);
    std::fs::write(project.join("intendant.toml"), "").expect("project marker");
    std::fs::write(project.join("README.md"), "# worktree e2e\n").expect("seed file");
    git(&["add", "."]);
    git(&["commit", "-m", "initial"]);
    let base_head = {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&project)
            .output()
            .expect("read base HEAD");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // `echo MARKER && echo done > wt_probe.txt` works under both sh and
    // cmd; the relative redirect target is the cwd proof.
    let script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Writing the cwd probe.",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 1,
                                                  "command": "echo WORKTREE_E2E_ROUNDTRIP && echo done > wt_probe.txt" } }] },
                { "expect_transcript_contains": "WORKTREE_E2E_ROUNDTRIP",
                  "content": "Probe written.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "worktree session complete" } }] }
            ]
        }]
    });

    let client = reqwest::Client::new();
    let mut daemon = spawn_daemon_on_rig(&client, rig, &script, false).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={}",
        daemon.port,
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    // The very first control message can race daemon startup on a
    // saturated box (the gateway accepts /ws a beat before the
    // supervisor's bus subscription), so retry until session_started.
    let mut started = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "write the probe file in the isolated checkout",
                "direct": true,
                "worktree": true,
                "worktree_branch": "wt-e2e",
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send worktree create_session");
        started = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("session_started")
                && json
                    .get("task")
                    .and_then(|v| v.as_str())
                    .is_some_and(|task| task.contains("isolated checkout"))
        })
        .await;
        if started.is_some() {
            break;
        }
    }
    let started = started.unwrap_or_else(|| {
        panic!(
            "worktree create_session never started; daemon log:\n{}",
            daemon.log_tail()
        )
    });
    let session_id = started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("session_started carries a session id")
        .to_string();

    complete_and_stop_session(&mut ws, &session_id, || daemon.log_tail()).await;

    // The worktree exists where the launch contract says (a `.git` file,
    // not a directory, marks a linked worktree checkout).
    let worktree_path = project.join(".intendant").join("worktrees").join("wt-e2e");
    assert!(
        worktree_path.join(".git").is_file(),
        "expected a linked worktree checkout at {}",
        worktree_path.display()
    );

    // cwd proof: the relative-path probe landed inside the worktree, and
    // did NOT land in the base project.
    assert!(
        worktree_path.join("wt_probe.txt").is_file(),
        "probe file missing from the worktree — the session did not run inside it; daemon log:\n{}",
        daemon.log_tail()
    );
    assert!(
        !project.join("wt_probe.txt").exists(),
        "probe file leaked into the base project — the session ran in the wrong cwd"
    );

    // Recorded linkage: effective project root is the worktree, and the
    // worktree meta names the branch and where it branched from.
    let meta_raw = std::fs::read_to_string(
        daemon
            .rig
            .home
            .path()
            .join(".intendant")
            .join("logs")
            .join(&session_id)
            .join("session_meta.json"),
    )
    .expect("session_meta.json for the worktree session");
    let meta: serde_json::Value = serde_json::from_str(&meta_raw).expect("meta parses");
    let recorded_root = meta
        .get("project_root")
        .and_then(|v| v.as_str())
        .expect("meta records a project root");
    assert!(
        std::fs::canonicalize(recorded_root).expect("recorded root exists")
            == std::fs::canonicalize(&worktree_path).expect("worktree exists"),
        "meta project_root {recorded_root} is not the worktree {}",
        worktree_path.display()
    );
    let linkage = meta.get("worktree").expect("meta records worktree linkage");
    assert_eq!(linkage["branch"], "wt-e2e", "{linkage}");
    assert_eq!(linkage["base_branch"], "main", "{linkage}");
    assert_eq!(
        linkage["base_sha"],
        serde_json::json!(base_head),
        "{linkage}"
    );
    assert!(
        linkage
            .get("base_root")
            .and_then(|v| v.as_str())
            .is_some_and(
                |root| std::fs::canonicalize(root).ok() == std::fs::canonicalize(&project).ok()
            ),
        "{linkage}"
    );

    // The done signal only fired after the runtime round-trip, and the
    // base checkout never left its branch.
    assert!(
        daemon
            .rig
            .session_logs()
            .contains("worktree session complete"),
        "session log missing the done signal"
    );
    let base_branch_now = std::process::Command::new("git")
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .current_dir(&project)
        .output()
        .expect("read base branch");
    assert_eq!(
        String::from_utf8_lossy(&base_branch_now.stdout).trim(),
        "main",
        "worktree launch must not move the base checkout"
    );

    daemon.child.kill().await.expect("stop the daemon");
}

#[tokio::test]
async fn mock_provider_without_a_script_fails_closed() {
    let rig = TestRig::new();
    let mut cmd = rig.command();
    // PROVIDER=mock but no INTENDANT_MOCK_SCRIPT: the run must fail with a
    // configuration error, not fall through to a real provider.
    cmd.args([
        "--direct",
        "--no-web",
        "--no-tui",
        "--autonomy",
        "full",
        "should never run",
    ]);
    let output = rig.run(cmd).await;
    assert!(!output.status.success(), "{}", text_of(&output));
    // The configuration error surfaces on stderr on some platforms and in
    // the session log on others (the loop's error sink) — accept either,
    // but it must name the missing variable.
    let evidence = format!("{}\n{}", text_of(&output), rig.session_logs());
    assert!(
        evidence.contains("INTENDANT_MOCK_SCRIPT"),
        "expected the mock-script configuration error, got:\n{evidence}"
    );
}

/// `intendant ctl session note` against a live daemon, end to end:
/// (1) the note broadcasts as an `OutboundEvent::SessionNote` on `/ws`
/// with the text, source, and attachment *references* (never bytes);
/// (2) the referenced blob really serves from the upload store's `/raw`
/// route with the stored MIME and exact bytes; (3) the note persists as a
/// `session_note` row in the session log — the replay source of truth.
#[tokio::test]
async fn ctl_session_note_posts_a_display_only_note_with_image() {
    const NOTE_TEXT: &str = "E2E_SESSION_NOTE milestone reached";
    // Not a decodable PNG — the note rail stores and serves bytes verbatim,
    // so any payload proves the round trip.
    const IMAGE_BYTES: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];

    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;
    let client = daemon.authed_client();
    let port = daemon.port;

    let image_path = daemon.rig.project.path().join("note-image.png");
    std::fs::write(&image_path, IMAGE_BYTES).expect("write note image");

    // Subscribe before posting so the broadcast cannot race the assert.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    let output = ctl(
        &daemon,
        &[
            "--json",
            "session",
            "note",
            NOTE_TEXT,
            "--image",
            image_path.to_str().expect("utf8 image path"),
            "--session",
            "note-e2e-session",
            "--source",
            "e2e",
        ],
    )
    .await;
    assert!(output.status.success(), "{}", text_of(&output));
    let posted = stdout_json(&output);
    assert_eq!(posted["status"], "posted", "{posted}");
    assert_eq!(posted["session_id"], "note-e2e-session", "{posted}");
    let note_id = posted["note_id"].as_str().expect("note_id").to_string();
    let attachment_url = posted["attachments"][0]["url"]
        .as_str()
        .expect("attachment url")
        .to_string();

    // (1) The /ws broadcast carries the note as references, not bytes.
    let event = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_note")
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "session_note never broadcast on /ws:\n{}",
            daemon.log_tail()
        )
    });
    assert_eq!(event["note_id"], note_id.as_str(), "{event}");
    assert_eq!(event["text"], NOTE_TEXT, "{event}");
    assert_eq!(event["source"], "e2e", "{event}");
    assert_eq!(event["session_id"], "note-e2e-session", "{event}");
    assert_eq!(
        event["attachments"][0]["url"],
        attachment_url.as_str(),
        "{event}"
    );
    assert_eq!(event["attachments"][0]["mime"], "image/png", "{event}");
    assert!(
        event["attachments"][0].get("data").is_none(),
        "attachments must be references, never inline bytes: {event}"
    );

    // (2) The referenced blob serves with the stored MIME and exact bytes.
    let response = client
        .get(format!("http://127.0.0.1:{port}{attachment_url}"))
        .send()
        .await
        .expect("GET note attachment");
    assert!(
        response.status().is_success(),
        "attachment fetch failed: HTTP {}\n{}",
        response.status(),
        daemon.log_tail()
    );
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    let bytes = response.bytes().await.expect("attachment bytes");
    assert_eq!(&bytes[..], IMAGE_BYTES, "blob bytes must round-trip");

    // (3) The note persisted to the session log for replay.
    poll_until(
        "the session_note row in the session log",
        RUN_TIMEOUT,
        || {
            let logs = daemon.rig.session_logs();
            let note_id = note_id.clone();
            async move {
                (logs.contains("\"event\":\"session_note\"") && logs.contains(&note_id))
                    .then_some(())
            }
        },
        || {
            format!(
                "--- session logs ---\n{}\n--- daemon log tail ---\n{}",
                tail(&daemon.rig.session_logs(), 2000),
                daemon.log_tail()
            )
        },
    )
    .await;
}

/// F1 attribution coverage, end to end: a NATIVE supervised session runs
/// `intendant ctl agenda add` as an ordinary shell command through the
/// sandboxed runtime, and the parked item's durable actor is
/// `agent_session` with that session's id — proof the session-scoped
/// `INTENDANT_MCP_URL` injection reaches the runtime's command env and the
/// gate resolves it (before this, native-session ctl recorded an anonymous
/// `local_process`). The in-session command refuses to run without the
/// injected URL, so a broken injection fails HERE and can never fall back
/// onto some other daemon's default port.
#[tokio::test]
async fn native_session_ctl_agenda_add_attributes_to_the_session() {
    let intendant = intendant_bin();
    // Three steps, portable across sh and cmd (no POSIX-only syntax — the
    // Windows runtime shells through cmd, where `[`/`{` broke this test in
    // the merge queue). Step 1 echoes the injected URL: `%VAR%` expands on
    // cmd while `$VAR` expands on sh, so EITHER platform puts
    // `/mcp?session_id=` in the transcript iff the injection reached the
    // runtime env. Step 2's expectation gates the actual ctl write on that
    // proof (an unmet expectation is a loud provider error), so a broken
    // injection can never fall back onto some other daemon's default port.
    // Step 3 gates completion on ctl echoing the minted item back.
    let script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Probing the injected bootstrap.",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 1, "command":
                                       "echo INJECTED %INTENDANT_MCP_URL%$INTENDANT_MCP_URL" } }] },
                { "expect_transcript_contains": "/mcp?session_id=",
                  "content": "Parking the follow-up on the agenda.",
                  // Unquoted binary path: cmd mishandles a quote-leading
                  // command string (`'"C:\…\intendant.exe"' is not
                  // recognized` — the second queue failure), and every CI
                  // and fleet target path is space-free.
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 2, "command": format!(
                                       "{intendant} ctl --json agenda add parked-from-inside --task"
                                   ) } }] },
                { "expect_transcript_contains": "parked-from-inside",
                  "content": "Parked.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "agenda write done" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &script).await;
    let port = daemon.port;
    let client = daemon.authed_client();

    // A SUPERVISED session (the dashboard's create_session lane — the
    // supervisor launch arm that computes the bootstrap), not the daemon's
    // resident head session. First control message can race startup on a
    // saturated box; retry until session_started.
    use futures_util::SinkExt;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");
    let mut started = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "park an agenda follow-up",
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        started = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("session_started")
                && json
                    .get("task")
                    .and_then(|v| v.as_str())
                    .is_some_and(|task| task.contains("agenda follow-up"))
        })
        .await;
        if started.is_some() {
            break;
        }
    }
    let started = started.unwrap_or_else(|| {
        panic!(
            "create_session never started; daemon log:\n{}",
            daemon.log_tail()
        )
    });
    let session_id = started["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("session_started must carry the id: {started}"))
        .to_string();

    // The durable proof: the item exists with session-grade attribution.
    let item = poll_until(
        "the agenda item parked from inside the session",
        RUN_TIMEOUT,
        || async {
            let agenda =
                http_get_json(&client, &format!("http://127.0.0.1:{port}/api/agenda")).await?;
            agenda
                .get("items")?
                .as_array()?
                .iter()
                .find(|item| item["title"] == "parked-from-inside")
                .cloned()
        },
        || {
            format!(
                "--- turn artifacts (runtime stdout/stderr) ---\n{}\n\
                 --- session logs ---\n{}\n--- daemon log tail ---\n{}",
                tail(&daemon.rig.turn_artifacts(), 4000),
                tail(&daemon.rig.session_logs(), 3000),
                daemon.log_tail()
            )
        },
    )
    .await;
    let provenance = &item["provenance"];
    assert_eq!(
        provenance["kind"], "agent_session",
        "ctl from inside a native session must attribute as the session, \
         not local_process: {item}"
    );
    let recorded_sid = provenance["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("provenance must carry the session id: {item}"));
    assert_eq!(
        recorded_sid, session_id,
        "the durable actor must be exactly the supervised session that ran \
         the command: {item}"
    );

    // `--source` from an UNSUPERVISED caller (the ctl helper scrubs the
    // bootstrap env): the item records `local_process` plus the
    // self-described label as data beside the attribution — the exact
    // inputs the card renders as "local ctl — self-described: LABEL".
    let labeled = ctl(
        &daemon,
        &[
            "agenda",
            "add",
            "labeled-from-hook",
            "--task",
            "--source",
            "deploy-hook",
        ],
    )
    .await;
    assert!(labeled.status.success(), "{}", text_of(&labeled));
    let agenda = http_get_json(&client, &format!("http://127.0.0.1:{port}/api/agenda"))
        .await
        .expect("GET /api/agenda");
    let labeled_item = agenda["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["title"] == "labeled-from-hook")
        .unwrap_or_else(|| panic!("labeled item missing from {agenda}"));
    assert_eq!(labeled_item["provenance"]["source"], "deploy-hook");
    assert_eq!(labeled_item["provenance"]["kind"], "local_process");
    assert!(
        labeled_item["provenance"].get("session_id").is_none(),
        "a self-described label must never become session attribution: {labeled_item}"
    );
}

/// F1.5 CLI discovery, hermetic: with `$INTENDANT` unset and a PATH that
/// cannot resolve `intendant`, the skills' canonical resolver preamble
/// finds the controller through the boot-written discovery descriptor
/// (`<state root>/cli-path`, no jq needed) and a real `ctl agenda list`
/// round-trips against the booted daemon. Unix-gated: the preamble is the
/// skills' POSIX one-liner.
#[cfg(unix)]
#[tokio::test]
async fn cli_descriptor_resolves_the_cli_for_unsupervised_shells() {
    let script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &script).await;
    let port = daemon.port;

    // The daemon's boot wrote the descriptor into the rig's state root.
    let cli_path_file = daemon.rig.home.path().join(".intendant").join("cli-path");
    let recorded = std::fs::read_to_string(&cli_path_file)
        .unwrap_or_else(|e| panic!("boot must write {}: {e}", cli_path_file.display()));
    assert_eq!(
        recorded.trim(),
        intendant_bin(),
        "descriptor names this build"
    );

    // The exact canonical preamble every CLI-invoking skill carries
    // (pinned against skills/ by the repo grep test).
    let preamble = r#"INTENDANT="${INTENDANT:-$(command -v intendant || cat "${INTENDANT_HOME:-$HOME/.intendant}/cli-path" 2>/dev/null || echo intendant)}""#;
    let shell = format!(
        "{preamble}\necho RESOLVED=$INTENDANT\nexec \"$INTENDANT\" ctl --url http://127.0.0.1:{port}/mcp agenda list"
    );
    let output = tokio::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&shell)
        .env_clear()
        // A PATH with shell basics but no cargo bins: `command -v
        // intendant` must fail so the descriptor is the resolving rung.
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", daemon.rig.home.path())
        .env("INTENDANT_HOME", daemon.rig.home.path().join(".intendant"))
        .output()
        .await
        .expect("run the resolver shell");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "resolver round-trip failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(&format!("RESOLVED={}", intendant_bin())),
        "the descriptor rung must resolve this build's controller:\n{stdout}"
    );
    assert!(
        stdout.contains("open ·"),
        "ctl agenda list must answer through the resolved CLI:\n{stdout}"
    );
}

/// F3 owner start-now, end to end against the real binaries: one owner
/// gesture (`ctl agenda start` — local_process is an owner surface) mints
/// and approves a manifest from the item and fires it through the SAME
/// scheduled lane as any timed firing — proven by the occurrence journal
/// carrying exactly one prepared→started→completed arc and the DoneSignal
/// outcome writing back to the item. Also proves the tenant edge refuses
/// the combined verb to non-owner actors at the HTTP surface.
#[tokio::test]
async fn agenda_start_now_fires_one_occurrence_and_writes_back() {
    const DONE_MESSAGE: &str = "start-now follow-through complete";
    let script = serde_json::json!({
        "profiles": [
            { "match": "Agenda follow-through for item", "steps": [
                { "content": "Working the started item.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": DONE_MESSAGE } }] }
            ]},
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &script).await;
    let port = daemon.port;
    let client = daemon.authed_client();

    let added = ctl(
        &daemon,
        &["--json", "agenda", "add", "start-now-e2e-item", "--task"],
    )
    .await;
    assert!(added.status.success(), "{}", text_of(&added));
    let item_id = minted_item_id(&added);

    let started = ctl(&daemon, &["agenda", "start", &item_id[..10]]).await;
    assert!(started.status.success(), "{}", text_of(&started));

    // The outcome writes back through the standard lane.
    let item = poll_until(
        "the start-now outcome write-back",
        RUN_TIMEOUT,
        || async {
            let agenda =
                http_get_json(&client, &format!("http://127.0.0.1:{port}/api/agenda")).await?;
            let item = agenda
                .get("items")?
                .as_array()?
                .iter()
                .find(|item| item["id"] == item_id.as_str())?
                .clone();
            (item.pointer("/effects/0/last_run/state")? == "completed").then_some(item)
        },
        || {
            format!(
                "--- session logs ---\n{}\n--- daemon log tail ---\n{}",
                tail(&daemon.rig.session_logs(), 2000),
                daemon.log_tail()
            )
        },
    )
    .await;
    let run = &item["effects"][0]["last_run"];
    assert_eq!(run["note"], DONE_MESSAGE, "{item}");
    assert!(
        run["session_id"].as_str().is_some_and(|s| !s.is_empty()),
        "{item}"
    );
    let occurrence_id = run["occurrence_id"].as_str().expect("occurrence id");
    let approval = &item["effects"][0]["approval"];
    assert_eq!(
        approval["digest"], item["effects"][0]["digest"],
        "the gesture's approval binds the minted digest: {item}"
    );

    // The occurrence journal carries exactly one arc for this firing:
    // prepared → started → completed, one occurrence id, no duplicates.
    let journal_path = daemon
        .rig
        .home
        .path()
        .join(".intendant")
        .join("agenda")
        .join("occurrences.jsonl");
    let journal = std::fs::read_to_string(&journal_path).expect("occurrence journal");
    let states: Vec<String> = journal
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["occurrence_id"] == occurrence_id)
        .filter_map(|row| row["state"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        states,
        vec!["prepared", "started", "completed"],
        "one clean occurrence arc, never a bypass:\n{journal}"
    );

    // The non-owner refusal (NotPermitted{verb:"start_now"} for
    // agent_session/peer/unattributed/None) is pinned at unit level on
    // the tenant-edge funnel every lane converges through
    // (`start_now_is_owner_surface_and_binds_its_own_digest`).
}

/// The spawn governor's responsiveness rig leg (2026-07-30: eight
/// manifests approved in seven seconds dispatched in one second — the
/// spawn storm pinned the daemon at 230% CPU and starved its control
/// plane for ~10 minutes, session chips STALLED and ctl hanging): an
/// eight-fire start-now wave against the real binaries dispatches
/// exactly ONE occurrence inside the first stagger interval — the
/// governor holds the rest for their slots — and the daemon keeps
/// answering mid-wave (`ctl status` under the card's 2s bound). The
/// stagger cadence and approval ordering are pinned at unit level
/// (`eight_simultaneous_dues_stagger_in_approval_order`); waiting out
/// 30s slots has no place in CI, so this leg pins the wave shape and
/// the responsiveness floor, not the drip.
#[tokio::test]
async fn eight_fire_wave_staggers_and_daemon_stays_responsive() {
    let script = serde_json::json!({
        "profiles": [
            { "match": "Agenda follow-through for item", "steps": [
                { "content": "Working the wave item.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "wave item done" } }] }
            ]},
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &script).await;

    // Eight items, eight start-now gestures in quick succession — the
    // storm's sliding shape (approvals seconds apart, all due at once).
    let mut item_ids = Vec::new();
    for n in 0..8 {
        let added = ctl(
            &daemon,
            &[
                "--json",
                "agenda",
                "add",
                &format!("wave-item-{n}"),
                "--task",
            ],
        )
        .await;
        assert!(added.status.success(), "{}", text_of(&added));
        let item_id = minted_item_id(&added);
        let started = ctl(&daemon, &["agenda", "start", &item_id]).await;
        assert!(started.status.success(), "{}", text_of(&started));
        item_ids.push(item_id);
    }

    let journal_path = daemon
        .rig
        .home
        .path()
        .join(".intendant")
        .join("agenda")
        .join("occurrences.jsonl");
    let prepared_count = |journal: &str| {
        journal
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|row| row["state"] == "prepared")
            .count()
    };
    // The wave's head dispatches...
    poll_until(
        "the wave's first governed dispatch",
        RUN_TIMEOUT,
        || async {
            let journal = std::fs::read_to_string(&journal_path).ok()?;
            (prepared_count(&journal) >= 1).then_some(())
        },
        || daemon.log_tail(),
    )
    .await;

    // ...and the daemon keeps answering mid-wave, under the card's 2s
    // bound.
    let asked = std::time::Instant::now();
    let status = ctl(&daemon, &["status"]).await;
    let answered_in = asked.elapsed();
    assert!(status.status.success(), "{}", text_of(&status));
    assert!(
        answered_in < Duration::from_secs(2),
        "status must answer under 2s during the wave (took {answered_in:?})"
    );

    // The governor held the rest of the wave: exactly one occurrence
    // dispatched inside the first stagger interval, while every gesture
    // armed its manifest.
    let journal = std::fs::read_to_string(&journal_path).expect("occurrence journal");
    assert_eq!(
        prepared_count(&journal),
        1,
        "one spawn start per slot — the wave must not burst:\n{journal}"
    );
    let agenda = http_get_json(
        &daemon.authed_client(),
        &format!("http://127.0.0.1:{}/api/agenda", daemon.port),
    )
    .await
    .expect("GET /api/agenda");
    let approved = agenda["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter(|item| {
            item_ids.iter().any(|id| item["id"] == id.as_str())
                && item
                    .pointer("/effects/0/approval")
                    .is_some_and(|approval| !approval.is_null())
        })
        .count();
    assert_eq!(
        approved, 8,
        "all eight gestures armed their manifests: {agenda}"
    );
}

/// Task #6 end to end, against the real binaries: a resumable upload
/// rides direct HTTP as job create → capped raw chunks → commit,
/// survives a "client restart" (re-list by handle, resume at the
/// received extent, wrong-offset refusal), verifies the declared
/// sha256 at commit, and the finished file rides back out over the
/// download row — full read with `X-Content-Sha256`, then a `Range`
/// request answering 206 with the `X-Transfer-*` resume echoes. Both
/// delete shapes (native DELETE + the WKWebView POST fallback) tear the
/// jobs down.
#[tokio::test]
async fn transfer_jobs_round_trip_over_direct_http() {
    use sha2::Digest as _;

    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;
    let client = daemon.authed_client();
    let port = daemon.port;
    let base = format!("http://127.0.0.1:{port}");

    // Two uneven chunks force a mid-file resume boundary.
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (head, tail_bytes) = payload.split_at(180_000);
    let sha256 = {
        let digest = sha2::Sha256::digest(&payload);
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let dest = daemon.rig.project.path().join("received").join("big.bin");
    std::fs::create_dir_all(dest.parent().expect("dest parent")).expect("mk dest dir");

    // Create the upload job (declared size + checksum).
    let created: serde_json::Value = client
        .post(format!("{base}/api/transfers"))
        .json(&serde_json::json!({
            "kind": "upload",
            "destination": dest.to_string_lossy(),
            "name": "big.bin",
            "total_size": payload.len(),
            "sha256": sha256,
        }))
        .send()
        .await
        .expect("create upload job")
        .json()
        .await
        .expect("create body");
    assert_eq!(created["ok"], true, "{created}");
    let job_id = created["job"]["id"].as_str().expect("job id").to_string();
    let resume_token = created["job"]["resume_token"]
        .as_str()
        .expect("resume token")
        .to_string();
    assert_eq!(created["job"]["completed_bytes"], 0, "{created}");

    // First chunk.
    let first = client
        .post(format!("{base}/api/transfers/{job_id}/chunk?offset=0"))
        .body(head.to_vec())
        .send()
        .await
        .expect("first chunk");
    assert_eq!(first.status().as_u16(), 200);
    let first: serde_json::Value = first.json().await.expect("first chunk body");
    assert_eq!(first["job"]["status"], "running", "{first}");
    assert_eq!(first["job"]["completed_bytes"], head.len(), "{first}");

    // "Client restart": re-list by handle and read the received extent.
    let listed: serde_json::Value = client
        .get(format!("{base}/api/transfers?id={job_id}"))
        .send()
        .await
        .expect("list jobs")
        .json()
        .await
        .expect("list body");
    let jobs = listed["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 1, "{listed}");
    let boundary = jobs[0]["completed_bytes"].as_u64().expect("extent") as usize;
    assert_eq!(boundary, head.len(), "{listed}");

    // A wrong-offset chunk that overlaps the persisted extent without
    // being covered by it is refused — the resume contract (a fully
    // covered duplicate would be answered idempotently instead).
    let conflict = client
        .post(format!(
            "{base}/api/transfers/{job_id}/chunk?offset={}",
            boundary - 1
        ))
        .body(tail_bytes.to_vec())
        .send()
        .await
        .expect("conflicting chunk");
    assert_eq!(conflict.status().as_u16(), 409);

    // Resume at the boundary, addressing the job by resume token.
    let second = client
        .post(format!(
            "{base}/api/transfers/{resume_token}/chunk?offset={boundary}"
        ))
        .body(tail_bytes.to_vec())
        .send()
        .await
        .expect("second chunk");
    assert_eq!(second.status().as_u16(), 200);
    let second: serde_json::Value = second.json().await.expect("second chunk body");
    assert_eq!(second["job"]["status"], "ready", "{second}");

    // Commit verifies size + sha256 and renames into place.
    let committed = client
        .post(format!("{base}/api/transfers/{job_id}/commit"))
        .send()
        .await
        .expect("commit");
    assert_eq!(committed.status().as_u16(), 200);
    let committed: serde_json::Value = committed.json().await.expect("commit body");
    assert_eq!(committed["job"]["status"], "completed", "{committed}");
    assert_eq!(std::fs::read(&dest).expect("committed file"), payload);

    // Round-trip back out: a download job over the same lane.
    let download: serde_json::Value = client
        .post(format!("{base}/api/transfers"))
        .json(&serde_json::json!({
            "kind": "download",
            "path": dest.to_string_lossy(),
        }))
        .send()
        .await
        .expect("create download job")
        .json()
        .await
        .expect("download job body");
    assert_eq!(download["ok"], true, "{download}");
    let download_id = download["job"]["id"].as_str().expect("dl id").to_string();

    // Full read: 200 with the content hash + resume echoes.
    let full = client
        .get(format!("{base}/api/transfers/{download_id}/download"))
        .send()
        .await
        .expect("full download");
    assert_eq!(full.status().as_u16(), 200);
    assert_eq!(
        full.headers()
            .get("X-Content-Sha256")
            .and_then(|value| value.to_str().ok()),
        Some(sha256.as_str())
    );
    assert_eq!(
        full.headers()
            .get("X-Transfer-Total-Size")
            .and_then(|value| value.to_str().ok()),
        Some(payload.len().to_string().as_str())
    );
    assert_eq!(full.bytes().await.expect("full body").as_ref(), payload);

    // Ranged read: standard 206/Content-Range plus the end-exclusive
    // X-Transfer resume echoes.
    let ranged = client
        .get(format!("{base}/api/transfers/{download_id}/download"))
        .header("Range", "bytes=100-199")
        .send()
        .await
        .expect("ranged download");
    assert_eq!(ranged.status().as_u16(), 206);
    assert_eq!(
        ranged
            .headers()
            .get("Content-Range")
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 100-199/{}", payload.len()).as_str())
    );
    assert_eq!(
        ranged
            .headers()
            .get("X-Transfer-Range-End")
            .and_then(|value| value.to_str().ok()),
        Some("200")
    );
    assert_eq!(
        ranged.bytes().await.expect("ranged body").as_ref(),
        &payload[100..200]
    );

    // Teardown over both delete shapes.
    let deleted: serde_json::Value = client
        .delete(format!("{base}/api/transfers/{job_id}"))
        .send()
        .await
        .expect("native delete")
        .json()
        .await
        .expect("delete body");
    assert_eq!(deleted["deleted"], true, "{deleted}");
    let fallback: serde_json::Value = client
        .post(format!("{base}/api/transfers/{download_id}/delete"))
        .send()
        .await
        .expect("fallback delete")
        .json()
        .await
        .expect("fallback delete body");
    assert_eq!(fallback["deleted"], true, "{fallback}");
}

/// The Stream lane over direct HTTP (transport-unification S10):
/// `GET /api/sessions/stream` answers the NDJSON head (EOF-delimited,
/// `application/x-ndjson`) and the shared line source's lifecycle —
/// start, the hydrating phase marker, the replace payload, done — as
/// parseable one-object lines, against the real daemon binary.
#[tokio::test]
async fn sessions_stream_serves_ndjson_over_direct_http() {
    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;
    let client = daemon.authed_client();
    let port = daemon.port;

    let response = client
        .get(format!(
            "http://127.0.0.1:{port}/api/sessions/stream?limit=50"
        ))
        .send()
        .await
        .expect("stream response");
    assert_eq!(response.status().as_u16(), 200, "{}", daemon.log_tail());
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/x-ndjson")
    );
    // EOF-delimited: no Content-Length on the streamed head.
    assert!(response.headers().get("content-length").is_none());

    let body = response.text().await.expect("stream body");
    let events: Vec<serde_json::Value> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("one JSON object per NDJSON line"))
        .collect();
    assert!(events.len() >= 3, "{body}");
    assert_eq!(events.first().unwrap()["type"], "start", "{body}");
    assert_eq!(events.first().unwrap()["limit"], 50, "{body}");
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "phase" && event["phase"] == "hydrating"),
        "{body}"
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "replace" && event["sessions"].is_array()),
        "{body}"
    );
    assert_eq!(events.last().unwrap()["type"], "done", "{body}");
}

/// The display-request rail end to end: a caller rings the user-display
/// doorbell (`ctl display request` → the `request_user_display` tool), a
/// dashboard surface (here: a raw `/ws` client) receives the dedicated
/// `display_request_raised` event and resolves it with the dedicated
/// `resolve_display_request` action — approve mints the real grant
/// (`user_display_granted` broadcast) and the blocked ctl call returns the
/// structured approved result. The daemon runs at `--autonomy full`, which
/// proves the rail's core invariant live: even full autonomy never
/// auto-approves a display request — it waits for the click. The deny leg
/// exercises deny + the per-session cooldown (the following ask is refused
/// without raising anything).
///
/// Leg 0 pins the held-grant short-circuit, which is also what makes the
/// test platform-uniform: a Windows daemon auto-registers the user desktop
/// and holds the grant from startup
/// (`display_glue::auto_activate_windows_user_display` — capture consent
/// is implicit there by design), so a request on a fresh Windows daemon
/// correctly answers `already_granted` without ringing. Granting
/// explicitly first makes every platform take that same path, and the
/// revoke that follows gives the popup legs one clean, grantless starting
/// state everywhere.
#[tokio::test]
async fn display_request_rail_round_trips_over_ws() {
    use futures_util::SinkExt;

    const REASON: &str = "E2E_DISPLAY_REQUEST verify the deploy output";

    // Displayless contract: with the suite-wide synthetic display backend
    // (`INTENDANT_MOCK_DISPLAY=synthetic`), the whole rail round-trip is
    // fast on every platform. A platform capture stack sneaking back in
    // shows up here as seconds-to-minutes (Windows GDI Access-denied retry
    // storms on a locked runner, SCK/TCC stalls) — so pin the wall clock.
    // Generous versus the single-digit-second measured times: the fleet
    // Mac leg breached a 30s bound at 35s while 3x oversubscribed (load
    // avg 39 on 12 cores, two merge-queue ejections on 2026-07-12), and
    // the failure classes this guards are minutes-scale, so 90s keeps
    // the guard while shrugging off runner load.
    let wall_clock = std::time::Instant::now();
    const RAIL_WALL_CLOCK_BOUND: Duration = Duration::from_secs(90);

    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;
    let port = daemon.port;

    // Subscribe before requesting so the broadcast cannot race the assert.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    // ── Leg 0: a held grant short-circuits without ringing ──
    let output = ctl(&daemon, &["display", "grant-user"]).await;
    assert!(output.status.success(), "{}", text_of(&output));
    let output = ctl(
        &daemon,
        &[
            "--json",
            "display",
            "request",
            "--reason",
            "is the door already open?",
            "--session",
            "display-e2e-pregrant",
        ],
    )
    .await;
    assert!(output.status.success(), "{}", text_of(&output));
    let result = stdout_json(&output);
    assert_eq!(result["status"], "already_granted", "{result}");

    // Clean slate for the popup legs (this also revokes the Windows
    // startup auto-grant like any other grant).
    let output = ctl(&daemon, &["display", "revoke-user"]).await;
    assert!(output.status.success(), "{}", text_of(&output));

    // ── Leg 1: request(view_and_control) → user approves ──
    let request = ctl(
        &daemon,
        &[
            "--json",
            "display",
            "request",
            "--reason",
            REASON,
            "--access",
            "control",
            "--wait",
            "60",
            "--session",
            "display-e2e-approve",
        ],
    );
    let resolver = async {
        let raised = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("display_request_raised")
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "display_request_raised never broadcast on /ws:\n{}",
                daemon.log_tail()
            )
        });
        assert_eq!(raised["session_id"], "display-e2e-approve", "{raised}");
        assert_eq!(raised["access"], "view_and_control", "{raised}");
        assert_eq!(raised["reason"], REASON, "{raised}");
        assert!(
            raised["expires_unix_ms"].as_u64().unwrap_or(0) > 0,
            "{raised}"
        );
        let id = raised["id"].as_u64().expect("request id");

        // The user's click: the dedicated resolution action (a display
        // request is NEVER resolvable through approve/approve_all).
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "resolve_display_request",
                "session_id": "display-e2e-approve",
                "id": id,
                "decision": "approve",
                "duration": "until_revoked",
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send resolve_display_request");

        // The approval minted the real grant through the existing path.
        // The grant event is emitted before the resolution inside the
        // control plane's approve arm, so `user_display_granted` strictly
        // precedes `display_request_resolved` on the wire — wait for it
        // first.
        let granted = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("user_display_granted")
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "user_display_granted never broadcast after approval:\n{}",
                daemon.log_tail()
            )
        });
        assert_eq!(granted["display_id"], 0, "{granted}");
        assert_eq!(granted["agent_visible"], true, "{granted}");

        // The grant the approval minted also activated a capture session,
        // and under the suite-wide synthetic display mode that session is
        // the deterministic synthetic source on every platform: 1280×720,
        // no ScreenCaptureKit / GDI / X11 involved. Its `display_ready`
        // geometry is the end-to-end proof — a platform backend would
        // report the host's real resolution (or never come up at all on a
        // headless runner). Any leg-0 display events were consumed by the
        // raised-matcher above, so the next display_ready is this leg's.
        //
        // `display_ready` and `display_request_resolved` are UNORDERED
        // relative to each other: the resolution is sent by the approve
        // arm after the grant event, but the activation runs concurrently
        // on the display-lifecycle listener, so its `display_ready` can
        // legally land between the grant and the resolution (observed on
        // a loaded merge-group runner 2026-07-17 — a matcher that waited
        // for `resolved` first silently consumed the interleaved
        // `display_ready` and then starved for 180 s). Collect both
        // order-tolerantly.
        let mut resolved: Option<serde_json::Value> = None;
        let mut ready: Option<serde_json::Value> = None;
        while resolved.is_none() || ready.is_none() {
            let event = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
                matches!(
                    json.get("event").and_then(|v| v.as_str()),
                    Some("display_request_resolved") | Some("display_ready")
                )
            })
            .await
            .unwrap_or_else(|| {
                panic!(
                    "approve leg still missing {}{} after the approved grant:\n{}",
                    if resolved.is_none() {
                        "display_request_resolved "
                    } else {
                        ""
                    },
                    if ready.is_none() { "display_ready" } else { "" },
                    daemon.log_tail()
                )
            });
            match event.get("event").and_then(|v| v.as_str()) {
                Some("display_request_resolved") => resolved = Some(event),
                _ => ready = Some(event),
            }
        }
        let resolved = resolved.expect("loop exits only with both events");
        let ready = ready.expect("loop exits only with both events");
        assert_eq!(resolved["id"], id, "{resolved}");
        assert_eq!(resolved["outcome"], "approved", "{resolved}");
        assert_eq!(resolved["duration"], "until_revoked", "{resolved}");
        assert_eq!(ready["display_id"], 0, "{ready}");
        assert_eq!(ready["width"], 1280, "{ready}");
        assert_eq!(ready["height"], 720, "{ready}");
        assert_eq!(ready["agent_visible"], true, "{ready}");
    };
    let (output, ()) = tokio::join!(request, resolver);
    assert!(output.status.success(), "{}", text_of(&output));
    let result = stdout_json(&output);
    assert_eq!(result["status"], "approved", "{result}");
    assert_eq!(result["access"], "view_and_control", "{result}");
    assert_eq!(result["duration"], "until_revoked", "{result}");

    // ── Leg 2: revoke, then a request the user denies ──
    let output = ctl(&daemon, &["display", "revoke-user"]).await;
    assert!(output.status.success(), "{}", text_of(&output));

    let request = ctl(
        &daemon,
        &[
            "--json",
            "display",
            "request",
            "--reason",
            "second look please",
            "--access",
            "view",
            "--wait",
            "60",
            "--session",
            "display-e2e-deny",
        ],
    );
    let resolver = async {
        let raised = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("display_request_raised")
                && json.get("session_id").and_then(|v| v.as_str()) == Some("display-e2e-deny")
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "deny-leg display_request_raised never broadcast:\n{}",
                daemon.log_tail()
            )
        });
        assert_eq!(raised["access"], "view", "{raised}");
        let id = raised["id"].as_u64().expect("request id");
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "resolve_display_request",
                "session_id": "display-e2e-deny",
                "id": id,
                "decision": "deny",
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send deny");
        let resolved = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("display_request_resolved")
                && json.get("id").and_then(|v| v.as_u64()) == Some(id)
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "deny-leg display_request_resolved never broadcast:\n{}",
                daemon.log_tail()
            )
        });
        assert_eq!(resolved["outcome"], "denied", "{resolved}");
    };
    let (output, ()) = tokio::join!(request, resolver);
    assert!(output.status.success(), "{}", text_of(&output));
    let result = stdout_json(&output);
    assert_eq!(result["status"], "denied", "{result}");
    assert!(
        result["retry_after_secs"].as_u64().unwrap_or(0) > 0,
        "{result}"
    );

    // ── Leg 3: the cooldown refuses the next ask without a popup ──
    let output = ctl(
        &daemon,
        &[
            "--json",
            "display",
            "request",
            "--reason",
            "asking again immediately",
            "--session",
            "display-e2e-deny",
        ],
    )
    .await;
    assert!(output.status.success(), "{}", text_of(&output));
    let result = stdout_json(&output);
    assert_eq!(result["status"], "cooldown", "{result}");
    assert!(
        result["retry_after_secs"].as_u64().unwrap_or(0) > 0,
        "{result}"
    );

    let elapsed = wall_clock.elapsed();
    assert!(
        elapsed < RAIL_WALL_CLOCK_BOUND,
        "display-request rail e2e took {elapsed:?} (bound {RAIL_WALL_CLOCK_BOUND:?}) — \
         is a real capture backend in play?\n{}",
        daemon.log_tail()
    );
}

/// The CU action-visualization lane end to end: grant the (synthetic) user
/// display, execute one `screenshot` action through `ctl cu actions` (the
/// MCP `execute_cu_actions` tool → `computer_use::execute_actions` → the
/// `CuActionObserver`), and require the display-scoped `cu_action` event
/// the Live tab's overlays/feed render from to broadcast on `/ws` with the
/// pinned wire shape. A screenshot is the one action that is safe on every
/// backend here: it is input-free and the suite-wide synthetic display
/// serves the frame (no SCK/GDI/X11). Also pins the lane's ephemerality —
/// the event must never land in session.jsonl (no replay).
#[tokio::test]
async fn cu_actions_broadcast_display_scoped_events_over_ws() {
    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;
    let port = daemon.port;

    // Subscribe before acting so the broadcast cannot race the assert.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    // Synthetic user-display capture session (1280×720 on every platform).
    let output = ctl(&daemon, &["display", "grant-user"]).await;
    assert!(output.status.success(), "{}", text_of(&output));

    // The grant returns once RECORDED; the capture session registers
    // asynchronously — "capture is ready after DisplayReady" is the
    // command's own contract. A CU call racing past registration misses
    // the session lookup and falls to the subprocess capture path, which
    // for a user-session target on Linux is a real X server — correctly
    // absent on a headless runner, so the action fails and the observer
    // (by design) emits nothing. Proven live on the Linux fleet box:
    // firing immediately after grant-user loses that race 5/5 with
    // "cannot connect to X display". Screenshots are idempotent, so
    // retry the action itself until its per-action result reports ok —
    // this also avoids racing the /ws broadcast for the grant's own
    // display_ready, and `ctl cu actions` exits 0 even for failed
    // actions (failures are informational summaries), so only the
    // per-action text is trustworthy. A persistent real failure
    // surfaces here with its actual error text instead of as a /ws
    // timeout downstream.
    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    loop {
        let output = ctl(
            &daemon,
            &[
                "--json",
                "cu",
                "actions",
                "--actions",
                r#"[{"type":"screenshot"}]"#,
                "--target",
                "user_session",
            ],
        )
        .await;
        assert!(output.status.success(), "{}", text_of(&output));
        if String::from_utf8_lossy(&output.stdout).contains("(screenshot): ok") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "CU screenshot never succeeded (capture session still absent?):\n{}\n{}",
            text_of(&output),
            daemon.log_tail()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let event = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("cu_action")
    })
    .await
    .unwrap_or_else(|| panic!("cu_action never broadcast on /ws:\n{}", daemon.log_tail()));
    assert_eq!(event["display_id"], 0, "{event}");
    assert_eq!(event["kind"], "screenshot", "{event}");
    assert_eq!(event["raw"], "screenshot()", "{event}");
    // Coordinate reference = the synthetic session resolution, the space
    // viewers normalize overlay geometry against.
    assert_eq!(event["ref_w"], 1280, "{event}");
    assert_eq!(event["ref_h"], 720, "{event}");
    // A screenshot has no landing point, and the MCP surface is
    // sessionless — absent fields are omitted from the wire, not nulled.
    assert!(event.get("x").is_none(), "{event}");
    assert!(event.get("y").is_none(), "{event}");
    assert!(event.get("session_id").is_none(), "{event}");
    assert!(event["ts"].as_u64().unwrap_or(0) > 0, "{event}");
    assert!(
        event["event_id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("cu-"),
        "{event}"
    );

    // Ephemeral lane: the broadcast above is the event's ONLY life — it
    // must never be written to session.jsonl (and hence never replays).
    // An absence check can pass early by timing alone; the authoritative
    // pin is event.rs's cu_action_events_never_reach_the_session_log —
    // this asserts the same contract at the wire edge.
    assert!(
        !daemon.rig.session_logs().contains("\"cu_action\""),
        "cu_action must not be written to session.jsonl"
    );
}

/// The CU observation policy end to end on the synthetic rig: `--observe`
/// drives what the batch result carries, and the result names the
/// observation and why. A `wait` action is the safe probe on every backend
/// (no OS input path, no capture race): `ax`/`auto`/`none` never capture
/// pixels, and under the armed synthetic backend the element walk serves the
/// deterministic synthetic tree instead of touching a native accessibility
/// API (macOS AX / AT-SPI / UIA) — this must stay true or CI walks a fleet
/// runner's real desktop.
#[tokio::test]
async fn cu_observe_modes_choose_ax_pixels_or_nothing() {
    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;

    // user_session CU requires the display grant (the synthetic backend
    // serves the capture session it registers).
    let output = ctl(&daemon, &["display", "grant-user"]).await;
    assert!(output.status.success(), "{}", text_of(&output));

    let run = |observe: &'static str| {
        let daemon = &daemon;
        async move {
            let output = ctl(
                daemon,
                &[
                    "cu",
                    "actions",
                    "--actions",
                    r#"[{"type":"wait","ms":1}]"#,
                    "--target",
                    "user_session",
                    "--observe",
                    observe,
                ],
            )
            .await;
            assert!(output.status.success(), "{}", text_of(&output));
            String::from_utf8_lossy(&output.stdout).to_string()
        }
    };

    // The grant returns once RECORDED; the capture session registers
    // asynchronously, and on the session-only backends (Windows) a CU call
    // racing past registration fails with the no-session guidance — same
    // race as cu_actions_broadcast_display_scoped_events_over_ws, same
    // remedy: retry the (idempotent) batch until its per-action result
    // reports ok. On X11/macOS a `wait` needs no session, so the first
    // attempt already passes there.
    let text = {
        let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
        loop {
            let text = run("ax").await;
            if text.contains("(wait 1ms): ok") {
                break text;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "CU wait batch never succeeded (capture session still absent?):\n{text}\n{}",
                daemon.log_tail()
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };

    // observe=ax: the element tree IS the observation — synthetic tree text
    // inline, no screenshot capture at all.
    assert!(
        text.contains("observation: ax (observe=ax"),
        "result must name the ax observation:\n{text}"
    );
    assert!(
        text.contains("Synthetic Desktop") && text.contains("button \"OK\""),
        "synthetic element tree must ride the result:\n{text}"
    );
    assert!(
        !text.contains("post-action screenshot captured"),
        "ax observation must not capture pixels:\n{text}"
    );

    // observe=auto: the synthetic tree is above the usability floor, so auto
    // deterministically picks ax and says so.
    let text = run("auto").await;
    assert!(
        text.contains("(wait 1ms): ok"),
        "wait action must verify (auto):\n{text}"
    );
    assert!(
        text.contains("observation: ax (auto: ax usable ("),
        "auto must pick the usable tree and give the reason:\n{text}"
    );
    assert!(
        text.contains("--- screen elements ---"),
        "auto-chosen ax observation must carry the tree:\n{text}"
    );

    // observe=none: results only.
    let text = run("none").await;
    assert!(
        text.contains("(wait 1ms): ok"),
        "wait action must verify (none):\n{text}"
    );
    assert!(
        text.contains("observation: none (observe=none)"),
        "none must be named:\n{text}"
    );
    assert!(
        !text.contains("post-action screenshot captured")
            && !text.contains("--- screen elements ---"),
        "observe=none must attach nothing:\n{text}"
    );

    // settle: the synthetic test card free-runs (its counter strip changes
    // every frame), so it has no quiescence semantics — settle must degrade
    // to the fixed minimal wait AND SAY SO, deterministically, on every
    // platform (session present → "synthetic display has no damage signal";
    // session still absent on the subprocess backends → "no live capture
    // session" — both are the honest fixed-wait label).
    let output = ctl(
        &daemon,
        &[
            "cu",
            "actions",
            "--actions",
            r#"[{"type":"wait","ms":1}]"#,
            "--target",
            "user_session",
            "--observe",
            "none",
            "--settle",
            "1000",
        ],
    )
    .await;
    assert!(output.status.success(), "{}", text_of(&output));
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        text.contains("settle: fixed 300ms wait ("),
        "settle on the synthetic rig must report the honest fixed wait:\n{text}"
    );
}

/// `intendant ctl ask` end to end: the ctl process BLOCKS while the daemon
/// renders the question on the rail (`user_question` on /ws), a frontend
/// answers via `answer_question`, and the blocked ctl returns the exact
/// answer — plus `approval_resolved` so every other dashboard clears.
/// This is the codex/MCP/ctl path to the question rail that previously
/// only the native loop and supervised Claude Code could reach.
#[tokio::test]
async fn ctl_ask_blocks_until_the_dashboard_answers() {
    const QUESTION: &str = "Which color should the widget be?";
    const ANSWER: &str = "cerulean";

    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;
    let port = daemon.port;

    // Subscribe before asking so the broadcast cannot race the assert.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    // Spawn `ctl ask` WITHOUT awaiting: it must stay blocked until the
    // answer lands (same construction as the ctl() helper).
    let mut cmd = daemon.rig.command();
    cmd.env_remove("INTENDANT_MCP_URL")
        .env_remove("INTENDANT_PORT")
        .env_remove("INTENDANT_SESSION_ID")
        .env_remove("INTENDANT_MANAGED_CONTEXT");
    cmd.arg("ctl")
        .arg("--port")
        .arg(daemon.port.to_string())
        .args([
            "--json",
            "ask",
            QUESTION,
            "--option",
            "red:Warm and bold",
            "--option",
            "blue",
            "--header",
            "Paint",
            "--session",
            "ask-e2e-session",
        ]);
    let ask_child = cmd.spawn().expect("spawn ctl ask");

    // (1) The existing question rail event announces the structured ask.
    let question = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("user_question")
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "user_question never broadcast on /ws:\n{}",
            daemon.log_tail()
        )
    });
    assert_eq!(question["session_id"], "ask-e2e-session", "{question}");
    assert_eq!(question["questions"][0]["question"], QUESTION, "{question}");
    assert_eq!(question["questions"][0]["header"], "Paint", "{question}");
    assert_eq!(
        question["questions"][0]["options"][0]["label"], "red",
        "{question}"
    );
    assert_eq!(
        question["questions"][0]["options"][0]["description"], "Warm and bold",
        "{question}"
    );
    assert_eq!(
        question["questions"][0]["options"][1]["label"], "blue",
        "{question}"
    );
    let question_id = question
        .get("id")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| panic!("user_question must carry an id, got {question}"));

    // (2) Answer from the dashboard wire (free text — always allowed).
    {
        use futures_util::SinkExt;
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "answer_question",
                "session_id": "ask-e2e-session",
                "id": question_id,
                "answers": { QUESTION: ANSWER },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send answer_question");
    }

    // (3) The blocked ctl returns the structured outcome with the answer.
    let output = tokio::time::timeout(RUN_TIMEOUT, ask_child.wait_with_output())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "ctl ask did not return after the answer:\n{}",
                daemon.log_tail()
            )
        })
        .expect("collect ctl ask output");
    assert!(output.status.success(), "{}", text_of(&output));
    let outcome = stdout_json(&output);
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert_eq!(outcome["answer"], ANSWER, "{outcome}");
    assert_eq!(outcome["answers"][QUESTION], ANSWER, "{outcome}");
    assert_eq!(outcome["id"], question_id, "{outcome}");

    // (4) The resolution broadcast clears the rail on other dashboards.
    let resolved = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("approval_resolved")
            && json.get("id").and_then(|v| v.as_u64()) == Some(question_id)
    })
    .await
    .unwrap_or_else(|| panic!("approval_resolved never broadcast:\n{}", daemon.log_tail()));
    assert_eq!(resolved["action"], "answer", "{resolved}");
}

/// Track VP R1: the composed voice-approval proof. A `voice_start` over the
/// REAL `/ws` spawns the scripted mock App Server through the real
/// `[presence.voice] app_server_command` seam; the daemon stages a REAL
/// approval (a shell exec at `--autonomy medium`); the broker's injection
/// lane speaks it into the "call"; the fixture parses the approval id OUT
/// OF THAT SPEECH (it has no other input channel), fails the evidence gate
/// once, "speaks" the instruction, and repeats the `item/tool/call
/// approve_action` — which must resolve the staged approval and let the
/// gated command actually execute.
///
/// Structural immunity to self-staging (the C1 false-positive class): every
/// assertion targets a daemon-side effect that cannot be produced by the
/// rig's own inputs —
/// - the gated command computes its result with shell arithmetic at
///   execution time (`$((6291*4093))`): the literal product exists in no
///   input the daemon sees (the mock script holds only the factors and an
///   `expect_transcript_contains` inside the rig-home script file, which
///   the daemon never copies into its logs), so the proof file on disk and
///   the `agent_output` row's stdout preview can only exist if the runtime
///   actually ran the command;
/// - the approval id is asserted to round-trip daemon → appendSpeech →
///   tool call → `ControlMsg::Approve` (the test never tells the fixture
///   the id, and the id is minted daemon-side);
/// - the grant is read from the session log's approval rows
///   (`waiting` strictly before `approved`) and the `approval_resolved`
///   broadcast, not from any marker the rig planted;
/// - the mock model's second step refuses to `signal_done` until the
///   runtime's REAL output round-tripped, so task completion itself fails
///   if the gated command never ran.
///
/// Unix-gated like the suite's other shebang-exec fixtures (the mock App
/// Server is a committed `#!/bin/sh` script).
#[cfg(unix)]
#[tokio::test]
async fn voice_composed_approval_resolves_real_staged_approval_end_to_end() {
    use futures_util::SinkExt;

    // Computed at runtime here AND at execution time in the gated shell
    // command; the literal product appears in the mock script's
    // round-trip expectation only (rig-home file, never a daemon log).
    let computed = (6291u64 * 4093u64).to_string();
    const GATED_COMMAND: &str =
        "printf %s \"$((6291*4093))\" > vpfix-proof.txt; cat vpfix-proof.txt";

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let rig = TestRig::new();

    // Voice-lane project config: the chatgpt live provider with the App
    // Server override pointed at the committed scripted fixture — the
    // exact seam a bundled desktop-app codex would ride.
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/e2e/fixtures/mock-voice-app-server.sh"
    );
    std::fs::write(
        rig.project.path().join("intendant.toml"),
        format!(
            "[presence]\nlive_provider = \"chatgpt\"\n\n\
             [presence.voice]\napp_server_command = \"{fixture}\"\n"
        ),
    )
    .expect("write voice project config");

    let script = serde_json::json!({
        "profiles": [
            {
                "match": "vpfix approval target",
                "steps": [
                    { "content": "Running the gated command.",
                      "tool_calls": [{ "name": "exec_command",
                                       "arguments": { "nonce": 1, "command": GATED_COMMAND } }] },
                    { "expect_transcript_contains": computed,
                      "content": "Gated command output received.",
                      "tool_calls": [{ "name": "signal_done",
                                       "arguments": { "message": "vpfix run complete" } }] }
                ]
            },
            {
                "steps": [
                    { "content": "fallback profile (unexpected session)",
                      "tool_calls": [{ "name": "signal_done",
                                       "arguments": { "message": "unexpected session" } }] }
                ]
            }
        ]
    });

    // `--autonomy medium`: a shell exec stages a REAL approval (the
    // shell rule is the strictest configured effect rule = Ask) — and no
    // other approver exists in this rig, so only the voice tool lane can
    // resolve it.
    let daemon = spawn_daemon_on_rig_with_autonomy(&client, rig, &script, false, "medium").await;
    let port = daemon.port;

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    // Become the active presence connection — the broker's owner anchor.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({"t": "presence_connect"})
            .to_string()
            .into(),
    ))
    .await
    .expect("send presence_connect");
    let welcome = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("t").and_then(|v| v.as_str()) == Some("presence_welcome")
    })
    .await
    .unwrap_or_else(|| panic!("presence_welcome never arrived:\n{}", daemon.log_tail()));
    assert_eq!(
        welcome["is_active"], true,
        "first presence connection must win the active slot: {welcome}"
    );

    // Open the voice call over the real /ws: the daemon spawns the
    // fixture App Server, relays the offer, and returns its SDP answer.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({"t": "voice_start", "sdp": "vpfix-offer-sdp"})
            .to_string()
            .into(),
    ))
    .await
    .expect("send voice_start");
    let answer = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("t").and_then(|v| v.as_str()) == Some("voice_answer")
    })
    .await
    .unwrap_or_else(|| panic!("voice_answer never arrived:\n{}", daemon.log_tail()));
    assert_eq!(answer["sdp"], "vpfix-answer-sdp", "{answer}");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("t").and_then(|v| v.as_str()) == Some("voice_status")
            && json["status"]["active"] == true
    })
    .await
    .unwrap_or_else(|| panic!("voice never reported active:\n{}", daemon.log_tail()));

    // With the call live, start the task whose exec stages the approval.
    let output = ctl(
        &daemon,
        &[
            "task",
            "start",
            "--task",
            "vpfix approval target: run the gated command",
        ],
    )
    .await;
    assert!(output.status.success(), "{}", text_of(&output));
    let started = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_started")
    })
    .await
    .unwrap_or_else(|| panic!("gated session never started:\n{}", daemon.log_tail()));
    let session_id = started["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    // The REAL staged approval reaches the dashboard rail…
    let approval = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("approval_required")
    })
    .await
    .unwrap_or_else(|| panic!("approval_required never broadcast:\n{}", daemon.log_tail()));
    let approval_id = approval["id"].as_u64().expect("approval id");
    assert!(
        approval["command"]
            .as_str()
            .unwrap_or_default()
            .contains("6291"),
        "staged approval must preview the gated command: {approval}"
    );
    // …and at this moment the gated command has NOT run: the approval
    // actually gates (the computed proof cannot exist yet).
    let proof_path = daemon.rig.project.path().join("vpfix-proof.txt");
    assert!(
        !proof_path.exists(),
        "the gated command ran before the approval resolved"
    );

    // The fixture now plays its half autonomously (refused probe →
    // spoken evidence → verified approve_action). The grant event is the
    // daemon's own resolution broadcast for the SAME id.
    let resolved = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("approval_resolved")
            && json.get("id").and_then(|v| v.as_u64()) == Some(approval_id)
    })
    .await
    .unwrap_or_else(|| panic!("approval_resolved never broadcast:\n{}", daemon.log_tail()));
    assert_eq!(resolved["action"], "approve", "{resolved}");

    // Completion requires the mock model to have SEEN the runtime's real
    // output (expect_transcript_contains) — execution, not resolution
    // alone, finishes this session.
    complete_and_stop_session(&mut ws, &session_id, || daemon.log_tail()).await;

    // Daemon-side effect #1: the gated command's computed artifact.
    let proof = std::fs::read_to_string(&proof_path).unwrap_or_else(|e| {
        panic!(
            "gated command's proof file missing after approval ({e}):\n{}",
            daemon.log_tail()
        )
    });
    assert_eq!(
        proof.trim(),
        computed,
        "proof file must hold the computed product"
    );

    // Daemon-side effect #2: the session log's approval rows — `waiting`
    // strictly before `approved`, and the runtime's stdout preview on an
    // `agent_output` row carrying the computed product. Structural parse:
    // an error row quoting the expectation can never satisfy these.
    let logs = daemon.rig.session_logs();
    let rows: Vec<serde_json::Value> = logs
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let approval_decisions: Vec<String> = rows
        .iter()
        .filter(|r| r["event"] == "approval")
        .filter(|r| {
            r["data"]["preview"]
                .as_str()
                .unwrap_or_default()
                .contains("6291")
        })
        .filter_map(|r| r["data"]["decision"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        approval_decisions,
        vec!["waiting".to_string(), "approved".to_string()],
        "session log must record the staged wait and the voice-lane grant:\n{logs}"
    );
    assert!(
        rows.iter().any(|r| {
            r["event"] == "agent_output"
                && r["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(&computed)
        }),
        "no agent_output row carries the computed product — the gated command \
         did not actually execute:\n{logs}"
    );

    // Daemon-side effect #3: the two-principal authority audit — the
    // evidence-less probe REFUSED, the spoken-evidence call DISPATCHED.
    let audit_raw = std::fs::read_to_string(
        daemon
            .rig
            .home
            .path()
            .join(".intendant/presence/voice_authority_audit.jsonl"),
    )
    .unwrap_or_else(|e| {
        panic!(
            "voice authority audit missing ({e}):\n{}",
            daemon.log_tail()
        )
    });
    let audit: Vec<serde_json::Value> = audit_raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(
        audit.len(),
        2,
        "expected exactly the refused probe and the dispatch:\n{audit_raw}"
    );
    assert_eq!(
        audit[0]["verdict"], "refused-evidence-unmatched",
        "{audit_raw}"
    );
    assert_eq!(audit[0]["evidence_verified"], false, "{audit_raw}");
    assert_eq!(audit[1]["verdict"], "dispatched", "{audit_raw}");
    assert_eq!(audit[1]["evidence_verified"], true, "{audit_raw}");
    assert_eq!(audit[1]["tool"], "approve_action", "{audit_raw}");
    assert_eq!(
        audit[1]["acting_principal"], "presence-voice-broker",
        "{audit_raw}"
    );
    assert!(
        audit[1]["attributed_owner"]["connection_id"]
            .as_str()
            .is_some_and(|c| !c.is_empty()),
        "dispatch must attribute the owner surface:\n{audit_raw}"
    );
    assert!(
        audit.iter().all(|r| r["machine_mediated"] == true),
        "{audit_raw}"
    );

    // The id round-trip: the fixture could only learn the approval id
    // from the broker's appendSpeech injection — pin that the speech it
    // received named exactly the id the daemon staged, and that the
    // broker's verdicts answered the fixture's two tool calls.
    let io_raw = std::fs::read_to_string(
        daemon
            .rig
            .home
            .path()
            .join(".intendant/presence/neutral-cwd/io.jsonl"),
    )
    .unwrap_or_else(|e| panic!("fixture io log missing ({e}):\n{}", daemon.log_tail()));
    let io_rows: Vec<serde_json::Value> = io_raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert!(
        io_rows.iter().any(|r| {
            r["method"] == "thread/realtime/appendSpeech"
                && r["params"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(&format!("Approval needed (id={approval_id},"))
        }),
        "the staged approval id never reached the call as speech:\n{io_raw}"
    );
    let verdict_for = |id: u64| -> Option<bool> {
        io_rows
            .iter()
            .find(|r| r.get("method").is_none() && r["id"].as_u64() == Some(id))
            .and_then(|r| r["result"]["success"].as_bool())
    };
    assert_eq!(
        verdict_for(9001),
        Some(false),
        "the evidence-less probe must be refused:\n{io_raw}"
    );
    assert_eq!(
        verdict_for(9002),
        Some(true),
        "the spoken-evidence call must be granted:\n{io_raw}"
    );

    // Clean voice teardown over the same /ws.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({"t": "voice_stop"}).to_string().into(),
    ))
    .await
    .expect("send voice_stop");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("t").and_then(|v| v.as_str()) == Some("voice_closed")
    })
    .await
    .unwrap_or_else(|| panic!("voice_closed never arrived:\n{}", daemon.log_tail()));
}

/// `intendant ctl notify` end to end: fire-and-forget returns immediately,
/// the `user_notification` event reaches /ws with its urgency, and the
/// notification persists into the session log for replay.
#[tokio::test]
async fn ctl_notify_broadcasts_and_persists() {
    const TEXT: &str = "E2E_NOTIFY deploy finished";

    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon = spawn_daemon(&client, &idle_script).await;
    let port = daemon.port;

    // Subscribe before notifying so the broadcast cannot race the assert.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    let output = ctl(
        &daemon,
        &[
            "--json",
            "notify",
            TEXT,
            "--title",
            "CI",
            "--urgency",
            "attention",
            "--session",
            "notify-e2e-session",
        ],
    )
    .await;
    assert!(output.status.success(), "{}", text_of(&output));
    let sent = stdout_json(&output);
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["session_id"], "notify-e2e-session", "{sent}");
    assert_eq!(sent["urgency"], "attention", "{sent}");
    let notification_id = sent["id"].as_str().expect("notification id").to_string();

    // (1) The /ws broadcast carries the notification for toast/attention.
    let event = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("user_notification")
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "user_notification never broadcast on /ws:\n{}",
            daemon.log_tail()
        )
    });
    assert_eq!(event["id"], notification_id.as_str(), "{event}");
    assert_eq!(event["text"], TEXT, "{event}");
    assert_eq!(event["title"], "CI", "{event}");
    assert_eq!(event["urgency"], "attention", "{event}");
    assert_eq!(event["session_id"], "notify-e2e-session", "{event}");

    // (2) The notification persisted to the session log for replay.
    poll_until(
        "the user_notification row in the session log",
        RUN_TIMEOUT,
        || {
            let logs = daemon.rig.session_logs();
            let notification_id = notification_id.clone();
            async move {
                (logs.contains("\"event\":\"user_notification\"")
                    && logs.contains(&notification_id))
                .then_some(())
            }
        },
        || {
            format!(
                "--- session logs ---\n{}\n--- daemon log tail ---\n{}",
                tail(&daemon.rig.session_logs(), 2000),
                daemon.log_tail()
            )
        },
    )
    .await;
}

/// `intendant ctl peer …` against a live federated pair: daemon A federates
/// to daemon B over `POST /api/peers` (the peer-sessions smoke's pattern),
/// then the ctl surface — which reaches A's `/mcp` over tokenless loopback —
/// must (1) print `{"peers":[]}` before any peer exists, (2) list B with its
/// snapshot id/label and a connected connection_state, and (3) delegate a
/// task to B via `peer task`, printing a task_id while B's supervisor starts
/// a child session that really executes the instructions. B-side execution
/// is proven the same way the smoke rig proves it: the instructions carry a
/// marker that selects B's scripted mock profile, and that profile's done
/// signal — gated on the runtime echo reaching the transcript — lands in
/// B's session log (any other session would consume the fallback profile
/// and log "unexpected session" instead).
#[tokio::test]
async fn ctl_peer_list_and_task_drive_a_federated_peer_daemon() {
    const TASK_MARK: &str = "PEER_E2E_DELEGATED_TASK";
    const DONE_MESSAGE: &str = "peer delegated task complete";

    // Daemon A idles; ctl drives it. The fallback profile only exists so an
    // unexpected session fails the test legibly instead of hanging the mock.
    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let peer_script = serde_json::json!({
        "profiles": [
            { "match": TASK_MARK, "steps": [
                { "content": "Running the delegated command.",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 1, "command": "echo PEER_E2E_ROUNDTRIP" } }] },
                { "expect_transcript_contains": "PEER_E2E_ROUNDTRIP",
                  "content": "Delegated work finished.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": DONE_MESSAGE } }] }
            ]},
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    });

    // Everything here is loopback; ignore any ambient HTTP(S)_PROXY.
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let mut a = spawn_daemon(&client, &idle_script).await;
    let mut b = spawn_daemon(&client, &peer_script).await;
    let client = a.authed_client();
    let (port_a, port_b) = (a.port, b.port);

    // Failure forensics shared by every cross-daemon wait below. Always
    // dump BOTH sides: the narrative of a delegation lost in flight lives
    // on A (connection transitions in its daemon log, the durable
    // peer-event record in its peers.jsonl), while only session activity
    // shows on B — a B-only dump cannot distinguish "B is slow" from "B
    // never received the task" (the blind spot of the 2026-07-12 Windows
    // timeout, which dumped B alone).
    let dump_daemons = || {
        format!(
            "--- daemon A log tail ---\n{}\n\
             --- daemon A peers.jsonl tail ---\n{}\n\
             --- daemon B log tail ---\n{}\n\
             --- daemon B session logs (tail) ---\n{}",
            a.log_tail(),
            a.peer_log_tail(),
            b.log_tail(),
            tail(&b.rig.session_logs(), 4000),
        )
    };

    // Zero peers: a fresh daemon lists an empty registry.
    let empty = ctl(&a, &["peer", "list"]).await;
    assert!(empty.status.success(), "{}", text_of(&empty));
    let parsed = stdout_json(&empty);
    assert_eq!(
        parsed.get("peers").and_then(|v| v.as_array()).map(Vec::len),
        Some(0),
        "expected an empty peers list:\n{}",
        text_of(&empty)
    );

    // Federate A -> B by B's card URL and wait for the connection to
    // form. A's dial presents B's loopback admission token as the peer
    // bearer — plain-ws loopback federation no longer rides the
    // tokenless trusted-local lane, and a same-box operator wires
    // exactly this: the target daemon's token as `bearer_token`.
    let response = client
        .post(format!("http://127.0.0.1:{port_a}/api/peers"))
        .json(&serde_json::json!({
            "card_url": format!("http://127.0.0.1:{port_b}/.well-known/agent-card.json"),
            "label": "e2e-peer-b",
            "bearer_token": b.loopback_token(),
        }))
        .send()
        .await
        .expect("POST /api/peers");
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "federating A->B failed (HTTP {status}): {body}\n--- daemon A ---\n{}",
        a.log_tail()
    );
    let peer = poll_until(
        "daemon A reporting peer B connected",
        PEER_WAIT_TIMEOUT,
        || {
            let client = client.clone();
            async move { connected_peer(&client, port_a).await }
        },
        &dump_daemons,
    )
    .await;
    let peer_id = peer
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("peer snapshot missing id: {peer}"))
        .to_string();
    let peer_label = peer
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    // `ctl peer list` prints the same snapshot GET /api/peers serves.
    let list = ctl(&a, &["peer", "list"]).await;
    assert!(list.status.success(), "{}", text_of(&list));
    let listed = stdout_json(&list);
    let entry = listed
        .get("peers")
        .and_then(|v| v.as_array())
        .and_then(|peers| {
            peers
                .iter()
                .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(peer_id.as_str()))
        })
        .unwrap_or_else(|| {
            panic!(
                "ctl peer list is missing peer {peer_id}:\n{}",
                text_of(&list)
            )
        })
        .clone();
    assert_eq!(
        entry
            .pointer("/connection_state/state")
            .and_then(|v| v.as_str()),
        Some("connected"),
        "ctl peer list did not report B connected:\n{}",
        text_of(&list)
    );
    assert_eq!(
        entry.get("label").and_then(|v| v.as_str()),
        Some(peer_label.as_str()),
        "ctl peer list label diverges from the /api/peers snapshot:\n{}",
        text_of(&list)
    );

    // Delegate a task to B through A. Delegation now resolves through the
    // application-level delivery receipt (`delegation_id` on the StartTask
    // frame; B acks with `task_received` when it actually dispatches):
    // `delivery: "acknowledged"` means the task is running on B and
    // `task_id` is B's real session id — not the sender-minted
    // `task-out-{n}` marker of the fire-and-forget era. A StartTask lost
    // before B reads it is re-sent under the same delegation id and B
    // dedups, so this test's former arrival gate + one-shot re-delegation
    // is retired: the product owns the retry now.
    let instructions = format!("{TASK_MARK} - run the scripted delegated steps");
    let task = ctl(&a, &["peer", "task", &peer_id, &instructions]).await;
    assert!(task.status.success(), "{}", text_of(&task));
    let task_json = stdout_json(&task);
    let task_id = task_json
        .get("task_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    assert!(
        !task_id.is_empty(),
        "ctl peer task did not print a task_id:\n{}",
        text_of(&task)
    );
    assert_eq!(
        task_json.get("delivery").and_then(|v| v.as_str()),
        Some("acknowledged"),
        "peer delegation was not acknowledged by B:\n{}\n{}",
        text_of(&task),
        dump_daemons()
    );
    let delegation_id = task_json
        .get("delegation_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    assert!(
        !delegation_id.is_empty(),
        "acknowledged delegation must report its delegation_id:\n{}",
        text_of(&task)
    );
    assert!(
        !task_id.starts_with("task-out-"),
        "acknowledged delivery must carry B's session id, not the \
         sender-side marker {task_id}:\n{}",
        dump_daemons()
    );
    // The acknowledged id is real on B: its session log directory exists
    // (created before dispatch, so by receipt time it must be on disk).
    assert!(
        b.rig
            .home
            .path()
            .join(".intendant")
            .join("logs")
            .join(&task_id)
            .join("session.jsonl")
            .exists(),
        "B has no session log for acknowledged session {task_id}:\n{}",
        dump_daemons()
    );
    // And the receipt leaves a durable trace on A's federated peer-event
    // record (`peers.jsonl`). The actor writes it durable-first — the
    // log-sink send is awaited, under a monotonic seq, before the event
    // is broadcast — so it is in the file promptly; what it does NOT do
    // is stay inside a bounded tail window. This wait once probed
    // peer_log_tail()'s last 4000 chars, and on a fast box the scripted
    // run's completion flood (a dozen-plus peer events behind the
    // receipt) had scrolled the receipt above that window before the
    // first 250 ms poll — the 2026-07-16 merge-queue ejections, misread
    // at the time as the write trailing the ctl response on a loaded
    // box. The record only grows, so that miss was permanent: probe the
    // FULL record. PEER_WAIT_TIMEOUT like the test's other cross-daemon
    // waits: the deadline only bounds failing runs, never green ones.
    poll_until(
        "the task_receipt landing in daemon A's peers.jsonl",
        PEER_WAIT_TIMEOUT,
        || {
            let log = a.peer_log();
            let delegation_id = delegation_id.clone();
            async move {
                (log.contains("task_receipt") && log.contains(&delegation_id)).then_some(())
            }
        },
        &dump_daemons,
    )
    .await;

    // B really ran it: only the TASK_MARK-matched profile emits the done
    // message, and the mock releases it only after the runtime's echo
    // reached the transcript — instructions crossed, session ran, exec
    // round-tripped.
    poll_until(
        "the delegated task completing on peer daemon B",
        PEER_WAIT_TIMEOUT,
        || {
            let logs = b.rig.session_logs();
            async move { logs.contains(DONE_MESSAGE).then_some(()) }
        },
        &dump_daemons,
    )
    .await;
    let artifacts = b.rig.turn_artifacts();
    assert!(
        artifacts.contains("PEER_E2E_ROUNDTRIP"),
        "peer B turn artifacts missing the delegated runtime stdout:\n{artifacts}"
    );

    // Explicit shutdown (kill_on_drop remains the panic-path backstop) so
    // both daemons are dead before their temp homes are removed.
    let _ = a.child.kill().await;
    let _ = b.child.kill().await;
}

/// The remainder of a stdout line beginning with `prefix` — the pairing
/// CLI's contract for machine consumption (`:: request id: …`).
fn line_suffix(text: &str, prefix: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no line starts with {prefix:?} in:\n{text}"))
        .trim()
        .to_string()
}

/// Run `intendant ctl --peer <peer> <args…>` from side A's project —
/// deliberately no `--port` and no daemon on side A: peer routing reads
/// `[[peer]]` from the project config and dials the peer directly.
async fn ctl_peer(rig: &TestRig, peer: &str, args: &[&str]) -> std::process::Output {
    let mut cmd = rig.command();
    cmd.env_remove("INTENDANT_MCP_URL")
        .env_remove("INTENDANT_PORT")
        .env_remove("INTENDANT_SESSION_ID")
        .env_remove("INTENDANT_MANAGED_CONTEXT");
    cmd.arg("ctl").args(["--peer", peer]).args(args);
    rig.run(cmd).await
}

/// The full mTLS peer-principal path over a real pairing ceremony — what
/// the `--no-tls` federation test above deliberately cannot exercise:
/// there every /mcp request binds the tokenless-loopback principal, never
/// a peer identity. Here daemon B serves TLS+mTLS from a provisioned
/// access store; side A (no daemon and no pre-provisioned store — `peer
/// request` mints its own keypair) pairs via request → headless approve →
/// complete under the scoped `read-only-display` profile, then drives B's
/// /mcp daemon-lessly with `ctl --peer`.
///
/// The allowed call proves the issued client cert resolved to the granted
/// profile: ctl's `x-intendant-peer` marker makes an unresolvable cert a
/// hard 403, so success cannot be an anonymous fallback. The denied call
/// proves the same principal is refused display input, and the diagnostic
/// must name the peer-daemon principal — a transport failure or a
/// non-peer denial would not. A second ceremony under `peer-operator`
/// then completes the matrix: the swapped-in cert clears the
/// display-input gate for the very tool the read-only principal was
/// refused (pinned via the handler's pre-display "No actions provided"
/// reply, so the leg holds on headless rigs).
///
/// Not on Windows: the `intendant access` provisioning CLI is
/// `#[cfg(not(target_os = "windows"))]` and `WindowsBackend::cert_dir()`
/// ignores the sandboxed state root, so the rig cannot provision there.
#[cfg(not(windows))]
#[tokio::test]
async fn ctl_peer_mtls_pairing_binds_scoped_profile_and_gates_display_input() {
    let insecure_probe = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(4))
        .build()
        .expect("build insecure probe client");

    // Side B: provision an isolated access store under the rig's state
    // root, then boot the daemon on its default TLS+mTLS path (no
    // `--no-tls` ⇒ it auto-loads the store's server cert and verifies
    // client certs against the store's CA). No `--port`: the daemon
    // picks its own port at spawn below, and setup's `--port` only
    // shapes the dashboard URL it *prints* — nothing in the store
    // (certs are SAN-bound to hosts/IPs, never ports) depends on it.
    let rig_b = TestRig::new();
    std::fs::write(rig_b.project.path().join("intendant.toml"), "")
        .expect("mark side B's project root");
    let setup = {
        let mut cmd = rig_b.command();
        cmd.args([
            "access",
            "setup",
            "--ip",
            "127.0.0.1",
            "--host",
            "localhost",
            "--name",
            "peer-e2e-b",
            "--no-serve-certs",
            "--force",
        ]);
        rig_b.run(cmd).await
    };
    assert!(
        setup.status.success(),
        "access setup failed:\n{}",
        text_of(&setup)
    );

    let idle_script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]
        }]
    });
    let mut daemon_b = spawn_daemon_on_rig(&insecure_probe, rig_b, &idle_script, true).await;
    let port_b = daemon_b.port;

    // Side A: a bare project, nothing else.
    let rig_a = TestRig::new();
    std::fs::write(rig_a.project.path().join("intendant.toml"), "")
        .expect("mark side A's project root");
    let request = {
        let mut cmd = rig_a.command();
        cmd.args([
            "peer",
            "request",
            &format!("https://127.0.0.1:{port_b}"),
            "--label",
            "peer-e2e-a",
            "--profile",
            "read-only-display",
        ]);
        rig_a.run(cmd).await
    };
    assert!(
        request.status.success(),
        "peer request failed:\n{}\ndaemon B log:\n{}",
        text_of(&request),
        daemon_b.log_tail()
    );
    let request_stdout = String::from_utf8_lossy(&request.stdout).into_owned();
    let request_id = line_suffix(&request_stdout, ":: request id: ");
    let approval_code = line_suffix(&request_stdout, ":: approval code: ");

    // Approve headlessly on B: a direct state-file write against B's
    // cert store (the running daemon rereads the file per status poll).
    // The profile is stated explicitly again — approval, not the
    // request, is what grants — and canonically: the CLI validates
    // profile names loudly, while unknown strings arriving on the wire
    // are stored as-is and stay fail-closed (presence-only) at
    // authorization time.
    let approve = {
        let mut cmd = daemon_b.rig.command();
        cmd.args([
            "peer",
            "approve",
            &approval_code,
            "--profile",
            "read-only-display",
        ]);
        daemon_b.rig.run(cmd).await
    };
    assert!(
        approve.status.success(),
        "peer approve failed:\n{}",
        text_of(&approve)
    );

    // Complete on A. `peer complete` exits 0 even while the request is
    // still pending, so the install lines — not the exit status — are
    // the assertion.
    let complete = {
        let mut cmd = rig_a.command();
        cmd.args(["peer", "complete", &request_id, "--label", "peer-e2e-b"]);
        rig_a.run(cmd).await
    };
    let complete_text = text_of(&complete);
    assert!(
        complete.status.success(),
        "peer complete failed:\n{complete_text}"
    );
    assert!(
        complete_text.contains(":: client cert:"),
        "peer complete did not install an identity (still pending?):\n{complete_text}"
    );
    let peer_config = std::fs::read_to_string(rig_a.project.path().join("intendant.toml"))
        .expect("read side A's intendant.toml");
    assert!(
        peer_config.contains("[[peer]]") && peer_config.contains("pinned_fingerprints"),
        "completion did not persist the [[peer]] entry:\n{peer_config}"
    );

    // B recorded the inbound identity under the scoped profile — this
    // guards the assertions below against the alias/degradation traps
    // in profile handling (an accidental peer-root grant would make the
    // deny leg vacuous… by passing, not failing, so pin the profile).
    let identities = {
        let mut cmd = daemon_b.rig.command();
        cmd.args(["peer", "identities"]);
        daemon_b.rig.run(cmd).await
    };
    let identities_text = text_of(&identities);
    assert!(
        identities_text.contains("Approved")
            && identities_text.contains("profile=read-only-display"),
        "approved identity with the scoped profile not recorded on B:\n{identities_text}"
    );

    // Allowed: display list is display-view, within read-only-display.
    let allowed = ctl_peer(&rig_a, "peer-e2e-b", &["display", "list"]).await;
    let allowed_text = text_of(&allowed);
    assert!(
        allowed.status.success(),
        "peer-routed display list failed:\n{allowed_text}\ndaemon B log:\n{}",
        daemon_b.log_tail()
    );
    assert!(
        !allowed_text.contains("Permission denied"),
        "display view should be within read-only-display:\n{allowed_text}"
    );

    // Denied: cu actions is display-input, above the profile ceiling.
    let denied = ctl_peer(
        &rig_a,
        "peer-e2e-b",
        &["cu", "actions", "--actions", r#"[{"type":"screenshot"}]"#],
    )
    .await;
    let denied_text = text_of(&denied);
    assert!(
        denied_text.contains("Permission denied for tool 'execute_cu_actions'"),
        "display input should be denied under read-only-display:\n{denied_text}\ndaemon B log:\n{}",
        daemon_b.log_tail()
    );
    assert!(
        denied_text.contains("principal:peer-daemon:"),
        "denial should carry the peer-daemon principal:\n{denied_text}"
    );

    // Upgrade: a second ceremony under `peer-operator` completes the
    // gate matrix. `peer complete` upserts keyed by card_url, so side
    // A's single [[peer]] entry swaps in place to the operator label
    // and cert pair — B then resolves the newly presented cert to the
    // higher profile (both identities stay approved on B; the
    // presented cert decides).
    let request_op = {
        let mut cmd = rig_a.command();
        cmd.args([
            "peer",
            "request",
            &format!("https://127.0.0.1:{port_b}"),
            "--label",
            "peer-e2e-a-op",
            "--profile",
            "peer-operator",
        ]);
        rig_a.run(cmd).await
    };
    assert!(
        request_op.status.success(),
        "operator peer request failed:\n{}\ndaemon B log:\n{}",
        text_of(&request_op),
        daemon_b.log_tail()
    );
    let request_op_stdout = String::from_utf8_lossy(&request_op.stdout).into_owned();
    let request_op_id = line_suffix(&request_op_stdout, ":: request id: ");
    let approval_op_code = line_suffix(&request_op_stdout, ":: approval code: ");

    let approve_op = {
        let mut cmd = daemon_b.rig.command();
        cmd.args([
            "peer",
            "approve",
            &approval_op_code,
            "--profile",
            "peer-operator",
        ]);
        daemon_b.rig.run(cmd).await
    };
    assert!(
        approve_op.status.success(),
        "operator peer approve failed:\n{}",
        text_of(&approve_op)
    );

    let complete_op = {
        let mut cmd = rig_a.command();
        cmd.args([
            "peer",
            "complete",
            &request_op_id,
            "--label",
            "peer-e2e-b-op",
        ]);
        rig_a.run(cmd).await
    };
    let complete_op_text = text_of(&complete_op);
    assert!(
        complete_op.status.success(),
        "operator peer complete failed:\n{complete_op_text}"
    );
    assert!(
        complete_op_text.contains(":: client cert:"),
        "operator peer complete did not install an identity (still pending?):\n{complete_op_text}"
    );
    let peer_config = std::fs::read_to_string(rig_a.project.path().join("intendant.toml"))
        .expect("read side A's intendant.toml after upgrade");
    assert!(
        peer_config.contains("peer-e2e-b-op"),
        "upgrade did not relabel the [[peer]] entry:\n{peer_config}"
    );
    assert_eq!(
        peer_config.matches("[[peer]]").count(),
        1,
        "same-card_url completion must update in place, not duplicate:\n{peer_config}"
    );

    let identities = {
        let mut cmd = daemon_b.rig.command();
        cmd.args(["peer", "identities"]);
        daemon_b.rig.run(cmd).await
    };
    let identities_text = text_of(&identities);
    assert!(
        identities_text.contains("profile=peer-operator"),
        "operator identity not recorded on B:\n{identities_text}"
    );

    // Allowed input: the same tool the read-only principal was refused
    // now reaches its handler. `--args {"actions":[]}` deliberately
    // bypasses ctl's client-side validation (`cu actions` rejects empty
    // arrays locally), so the affirmative signal is the handler's own
    // "No actions provided" — emitted before any display-target
    // resolution, which is what makes the leg meaningful on a headless
    // rig: the gate opened, and only the (absent) display stops it.
    let allowed_input = ctl_peer(
        &rig_a,
        "peer-e2e-b-op",
        &[
            "tools",
            "call",
            "execute_cu_actions",
            "--args",
            r#"{"actions":[]}"#,
        ],
    )
    .await;
    let allowed_input_text = text_of(&allowed_input);
    assert!(
        !allowed_input_text.contains("Permission denied"),
        "display input should be allowed under peer-operator:\n{allowed_input_text}\ndaemon B log:\n{}",
        daemon_b.log_tail()
    );
    assert!(
        allowed_input_text.contains("No actions provided"),
        "the empty-actions probe should reach the tool handler:\n{allowed_input_text}\ndaemon B log:\n{}",
        daemon_b.log_tail()
    );

    let _ = daemon_b.child.kill().await;
}

/// A supervised session under the web gateway surfaces Ask-category
/// approvals on the dashboard instead of failing closed. The launch used
/// to hard-code `headless: true`, so a CreateSession'd session auto-denied
/// gated commands with "Approval required in headless mode" even though
/// the dispatch table routes Approve/Deny/Skip into the session's own
/// approval registry — and the spawn_sub_agent contract documents children
/// as having "their own approvals". Pin the whole loop and both owner rails:
/// the approval event arrives tagged with the session id, `ctl approval
/// pending` observes the exact prompt, `ctl approval approve` routes it back
/// to that session's registry, and the gated command really runs (the seeded
/// marker file disappears).
#[tokio::test]
async fn supervised_session_surfaces_approvals_on_the_dashboard() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                // `rmdir`, not `rm`: it is in the classifier's destructive
                // list AND exists on every platform this e2e runs on — a
                // POSIX utility and a cmd.exe built-in (`rm` is neither on
                // Windows, where the approved command then fails and the
                // marker survives; that exact miss ejected this test's PR
                // from the merge queue on the windows leg).
                { "content": "Deleting the marker.",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 1, "command": "rmdir approval-pin-marker" } }] },
                // No transcript expectation: a successful rmdir prints
                // nothing — the test's proof is the marker directory itself
                // disappearing from the session project.
                { "content": "Marker removed.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "approval pin complete" } }] }
            ]
        }]
    }));
    // The session's project: seeded with the empty marker directory the
    // gated `rmdir` deletes.
    let session_project = tempfile::tempdir().expect("session project dir");
    let marker = session_project.path().join("approval-pin-marker");
    std::fs::create_dir(&marker).expect("seed marker dir");

    // Default autonomy (Medium): `rmdir` classifies destructive → Ask.
    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script)
        .args(["--no-tls", "--web", "18941"]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");

    // The very first control message can race daemon startup (the gateway
    // accepts /ws a beat before the supervisor subscribes) — retry the
    // send until the approval surfaces. A duplicate create is harmless
    // here: we approve the first approval's session and stop it; the rig
    // kills the daemon on drop.
    let mut approval = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "delete the pinned marker directory",
                "project_root": session_project.path().to_string_lossy(),
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        approval = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("approval_required")
        })
        .await;
        if approval.is_some() {
            break;
        }
    }
    let approval = approval.unwrap_or_else(|| {
        panic!(
            "no approval_required from the supervised session (fail-closed regression?); daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let session_id = approval
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("approval event must carry its session id, got {approval}"))
        .to_string();
    let approval_id = approval
        .get("id")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| panic!("approval event must carry an id, got {approval}"));

    let pending = ctl_on_rig(&rig, port, &["approval", "pending", "--json"]).await;
    assert!(
        pending.status.success(),
        "ctl approval pending failed:\n{}",
        String::from_utf8_lossy(&pending.stderr)
    );
    let pending = stdout_json(&pending);
    assert_eq!(
        pending.get("id").and_then(serde_json::Value::as_u64),
        Some(approval_id),
        "ctl must observe the exact dashboard prompt: {pending}"
    );
    assert_eq!(
        pending
            .get("command_preview")
            .and_then(serde_json::Value::as_str),
        approval.get("command").and_then(serde_json::Value::as_str),
        "ctl and dashboard must describe the same prompt"
    );

    let approval_id_arg = approval_id.to_string();
    let approved = ctl_on_rig(
        &rig,
        port,
        &["approval", "approve", approval_id_arg.as_str()],
    )
    .await;
    assert!(
        approved.status.success(),
        "ctl approval approve failed:\n{}\n{}",
        String::from_utf8_lossy(&approved.stdout),
        String::from_utf8_lossy(&approved.stderr)
    );

    // The released command really runs: the seeded marker disappears.
    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    while marker.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "approved rmdir never ran; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let stderr_ctx = stderr_buf.clone();
    complete_and_stop_session(&mut ws, &session_id, move || {
        stderr_ctx.lock().map(|b| b.clone()).unwrap_or_default()
    })
    .await;

    let _ = child.kill().await;
}

/// The native askHuman command reaches the dashboard question rail: a
/// supervised session's question arrives as a `user_question` event tagged
/// with the session id, the dashboard's `answer_question` resolves it, and
/// the answer text reaches the model as the tool result (pinned by the mock
/// script's transcript expectation on the next step).
#[tokio::test]
async fn supervised_session_ask_human_reaches_the_question_rail() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "I need to know the color before painting.",
                  "tool_calls": [{ "name": "ask_human",
                                   "arguments": { "nonce": 1, "question": "Which color should the widget be?" } }] },
                // The transcript gate proves the rail answer became the
                // askHuman tool result the model actually read.
                { "content": "Painting it cerulean.",
                  "expect_transcript_contains": "cerulean",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "question answered" } }] }
            ]
        }]
    }));
    let session_project = tempfile::tempdir().expect("session project dir");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script)
        .args(["--no-tls", "--web", "18942"]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");

    // Same startup race + retry shape as the approvals e2e above.
    let mut question = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "paint the widget the right color",
                "project_root": session_project.path().to_string_lossy(),
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        question = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("user_question")
        })
        .await;
        if question.is_some() {
            break;
        }
    }
    let question = question.unwrap_or_else(|| {
        panic!(
            "no user_question from the supervised session's askHuman (file-park regression?); daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let session_id = question
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("user_question must carry its session id, got {question}"))
        .to_string();
    let question_id = question
        .get("id")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| panic!("user_question must carry an id, got {question}"));
    let question_text = question
        .pointer("/questions/0/question")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("user_question must carry the question text, got {question}"));
    assert_eq!(question_text, "Which color should the widget be?");

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "answer_question",
            "session_id": session_id,
            "id": question_id,
            "answers": { question_text: "cerulean" },
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send answer_question");

    // signal_done only fires after the transcript gate saw "cerulean" —
    // reaching a completed round IS the proof the answer landed.
    let stderr_ctx = stderr_buf.clone();
    complete_and_stop_session(&mut ws, &session_id, move || {
        stderr_ctx.lock().map(|b| b.clone()).unwrap_or_default()
    })
    .await;

    let _ = child.kill().await;
}

/// The sandbox denial-consent loop, end to end against the real binaries
/// with the write sandbox at its default (ON): a write outside the grant
/// set is denied by the OS wall, the model sees the [intendant] sandbox
/// note on the tool result, the user gets a "Sandbox" card on the question
/// rail, answering "Always allow" persists the grant to intendant.toml and
/// live-applies it, and the retried write then succeeds — no restart.
#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "the write sandbox is opt-in on Windows (ACE-propagation cost) and the \
              restricted-runtime consent chain there is unvalidated — Windows consent-path \
              e2e rides the Windows sandbox redesign follow-up"
)]
async fn sandbox_denial_raises_consent_card_and_always_allow_unblocks_retry() {
    use futures_util::SinkExt;

    // On macOS the checkout (and CARGO_TARGET_TMPDIR) may itself be under
    // /private/tmp, which Seatbelt always grants. Put the denied fixture in
    // the runner's per-user temp directory instead, and give only the child
    // daemon a different, private scratch root. Both are owned TempDirs;
    // neither machine configuration nor the sandbox policy is changed.
    #[cfg(target_os = "macos")]
    let denied_fixture = tempfile::tempdir().expect("denied fixture outside literal /tmp");
    #[cfg(not(target_os = "macos"))]
    let denied_fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("denied fixture outside the daemon's grants");
    let denied_zone = denied_fixture
        .path()
        .canonicalize()
        .expect("canonical denied zone");
    #[cfg(target_os = "macos")]
    assert!(
        !denied_zone.starts_with("/private/tmp") && !denied_zone.starts_with("/private/var/tmp"),
        "the consent fixture must be outside Seatbelt's literal scratch grants: {}",
        denied_zone.display(),
    );
    let scratch = tempfile::tempdir().expect("daemon scratch root");
    let target = denied_zone.join("probe.txt");
    // Shell write (not a structured file tool): exercises the exec
    // extraction lane of the denial classifier end to end. Quoting keeps
    // Windows PowerShell and POSIX shells on the same one-liner.
    let probe_cmd = if cfg!(windows) {
        format!("Set-Content -Path \"{}\" -Value granted!", target.display())
    } else {
        format!("printf granted! > \"{}\"", target.display())
    };

    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Writing the probe file.",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 1,
                                                  "command": probe_cmd } }] },
                // The transcript gate proves the model saw the sandbox
                // note (denial classified, consent offered) — not just a
                // raw permission error.
                { "content": "Waiting for the grant decision.",
                  "expect_transcript_contains": "blocked by the runtime sandbox",
                  "tool_calls": [{ "name": "ask_human",
                                   "arguments": { "nonce": 2, "question": "Grant settled?" } }] },
                // Gated on the ask answer so the retry only fires after
                // the test observed the grant landing.
                { "content": "Retrying the probe write.",
                  "expect_transcript_contains": "settled-go",
                  "tool_calls": [{ "name": "exec_command",
                                   "arguments": { "nonce": 3,
                                                  "command": probe_cmd } }] },
                { "content": "Probe write done.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "sandbox consent loop complete" } }] }
            ]
        }]
    }));
    let session_project = tempfile::tempdir().expect("session project dir");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script)
        .env("TMPDIR", scratch.path())
        .env("TMP", scratch.path())
        .env("TEMP", scratch.path())
        // --sandbox explicitly: the write sandbox is the mechanism under
        // test, and Windows defaults it off (ACE-propagation cost) — the
        // flag makes the denial real on all three platforms.
        .args(["--sandbox", "--no-tls", "--web", "18946"]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");

    // Same startup race + retry shape as the askHuman e2e above, with one
    // extra leg: the out-of-project write first trips the APPROVAL gate
    // (fail-closed default), so approve every approval prompt as it
    // arrives — the OS sandbox then denies the approved write, which is
    // exactly the layering under test (approval = consent to try; the
    // wall decides what can land). The consent card is the first Sandbox
    // user_question after that.
    let mut consent = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "write the probe file",
                "project_root": session_project.path().to_string_lossy(),
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while consent.is_none() && std::time::Instant::now() < deadline {
            let Some(event) = next_matching_ws_event(&mut ws, Duration::from_secs(10), |json| {
                matches!(
                    json.get("event").and_then(|v| v.as_str()),
                    Some("approval_required") | Some("user_question")
                )
            })
            .await
            else {
                break;
            };
            match event.get("event").and_then(|v| v.as_str()) {
                Some("approval_required") => {
                    let session = event
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let id = event.get("id").and_then(|v| v.as_u64()).unwrap_or_default();
                    ws.send(tokio_tungstenite::tungstenite::Message::Text(
                        serde_json::json!({
                            "action": "approve",
                            "session_id": session,
                            "id": id,
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .expect("send approve");
                }
                Some("user_question")
                    if event
                        .pointer("/questions/0/header")
                        .and_then(|v| v.as_str())
                        == Some("Sandbox") =>
                {
                    consent = Some(event);
                }
                _ => {}
            }
        }
        if consent.is_some() {
            break;
        }
    }
    let consent = consent.unwrap_or_else(|| {
        panic!(
            "no Sandbox consent card from the denied write; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let consent_session = consent
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("consent card carries its session id")
        .to_string();
    let consent_id = consent
        .get("id")
        .and_then(|v| v.as_u64())
        .expect("consent card carries an id");
    let consent_text = consent
        .pointer("/questions/0/question")
        .and_then(|v| v.as_str())
        .expect("consent card carries the question text")
        .to_string();
    assert!(
        consent_text.contains(&*denied_zone.to_string_lossy()),
        "consent card must name the denied path, got: {consent_text}"
    );

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "answer_question",
            "session_id": consent_session,
            "id": consent_id,
            "answers": { consent_text: "Always allow" },
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send consent answer");

    // Closed loop: the resolver live-applies the grant then persists it —
    // the persisted intendant.toml entry is the observable that the env
    // grant precedes.
    let toml_path = session_project.path().join("intendant.toml");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let persisted = std::fs::read_to_string(&toml_path)
            .map(|s| s.contains(&*denied_zone.to_string_lossy()))
            .unwrap_or(false);
        if persisted {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "grant never persisted to {}; daemon stderr:\n{}",
            toml_path.display(),
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Now release the barrier ask — the retry batch spawns with the
    // granted path in its write set.
    let ask = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("user_question")
            && json
                .pointer("/questions/0/question")
                .and_then(|v| v.as_str())
                == Some("Grant settled?")
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "no barrier ask after the consent grant; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let ask_session = ask
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("ask carries its session id")
        .to_string();
    let ask_id = ask.get("id").and_then(|v| v.as_u64()).expect("ask id");
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "answer_question",
            "session_id": ask_session,
            "id": ask_id,
            "answers": { "Grant settled?": "settled-go" },
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send barrier answer");

    let stderr_ctx = stderr_buf.clone();
    complete_and_stop_session(&mut ws, &consent_session, move || {
        stderr_ctx.lock().map(|b| b.clone()).unwrap_or_default()
    })
    .await;

    // The retried write really landed on disk — the grant unblocked the
    // exact operation the sandbox denied.
    let written = std::fs::read_to_string(&target).unwrap_or_else(|e| {
        panic!(
            "granted probe write never landed at {} ({e}); daemon stderr:\n{}",
            target.display(),
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    // trim: Windows Set-Content appends a newline; printf does not.
    assert_eq!(written.trim_end(), "granted!");

    let _ = child.kill().await;
}

/// Shared assertions for the message-search wire contract (plan §4/§11):
/// the intendant extractor consumes exactly these `session.jsonl` shapes,
/// and its unit tests use fixtures of them — these helpers pin the shapes
/// to the real binary so schema drift fails here instead of silently
/// unindexing. Returns the parsed `conversation_message` rows.
fn canonical_message_rows(rows: &[serde_json::Value]) -> Vec<&serde_json::Value> {
    let messages: Vec<&serde_json::Value> = rows
        .iter()
        .filter(|row| row.get("event").and_then(|v| v.as_str()) == Some("conversation_message"))
        .collect();
    for row in &messages {
        assert!(
            msg_field(row, "message_id")
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "conversation_message without a message_id: {row}"
        );
        assert!(
            msg_field(row, "message_seq").as_u64().is_some(),
            "conversation_message without a message_seq: {row}"
        );
        assert!(
            row.get("ts_ms").and_then(|v| v.as_i64()).is_some(),
            "conversation_message without ts_ms: {row}"
        );
    }
    let seqs: Vec<u64> = messages
        .iter()
        .filter_map(|row| msg_field(row, "message_seq").as_u64())
        .collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        seqs.len(),
        sorted.len(),
        "message seqs must be unique: {seqs:?}"
    );
    messages
}

fn msg_field(row: &serde_json::Value, name: &str) -> serde_json::Value {
    row.pointer(&format!("/data/{name}"))
        .cloned()
        .unwrap_or_default()
}

/// The user-side row with exactly this RAW text (no attachment preludes,
/// no tool-result envelopes, no delivery wrappers).
fn user_message_row<'rows>(
    messages: &[&'rows serde_json::Value],
    text: &str,
) -> &'rows serde_json::Value {
    messages
        .iter()
        .find(|row| {
            msg_field(row, "role").as_str() == Some("user")
                && msg_field(row, "text").as_str() == Some(text)
        })
        .unwrap_or_else(|| {
            panic!(
                "no user conversation_message with raw text {text:?}; rows:\n{}",
                messages
                    .iter()
                    .map(|row| row.to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
}

/// Resolve an assistant row's sidecar span byte-for-byte, exactly like
/// the extractor does.
fn resolve_assistant_span(log_dir: &std::path::Path, row: &serde_json::Value) -> String {
    let file = row
        .get("file")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("assistant row without a sidecar file: {row}"));
    let offset = msg_field(row, "model_offset")
        .as_u64()
        .unwrap_or_else(|| panic!("assistant row without model_offset: {row}"));
    let len = msg_field(row, "model_bytes")
        .as_u64()
        .unwrap_or_else(|| panic!("assistant row without model_bytes: {row}"));
    let bytes = std::fs::read(log_dir.join(file)).expect("read sidecar");
    String::from_utf8_lossy(&bytes[offset as usize..(offset + len) as usize]).into_owned()
}

fn assert_assistant_spans_resolve(
    log_dir: &std::path::Path,
    messages: &[&serde_json::Value],
    expected: &[&str],
) {
    let assistant_texts: Vec<String> = messages
        .iter()
        .filter(|row| msg_field(row, "role").as_str() == Some("assistant"))
        .map(|row| resolve_assistant_span(log_dir, row))
        .collect();
    for text in expected {
        assert!(
            assistant_texts.iter().any(|resolved| resolved == text),
            "no assistant span resolved to {text:?}; got {assistant_texts:?}"
        );
    }
}

fn parsed_session_rows(log_dir: &std::path::Path) -> Vec<serde_json::Value> {
    let log = std::fs::read_to_string(log_dir.join("session.jsonl")).expect("read session.jsonl");
    log.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Message-lane wire contract, supervised-session half: a create_session
/// child run through task → askHuman answer → between-rounds steer writes
/// canonical `conversation_message` rows with RAW user text (provenances
/// `task` / `ask_human_answer` / `steer`), the askHuman projection's
/// `ref_seq`, and assistant sidecar spans that resolve byte-for-byte. The
/// steer rides the supervisor's parked-delivery fallback (`route_steer`
/// queues an id-carrying steer as a follow-up when no active turn acks
/// it) — the shape the dashboard uses. Conversation rollback deliberately
/// lives in the OTHER half: a child parks in `run_round_loop`'s follow-up
/// drain, which never sees `ConversationRollbackRequested`.
#[tokio::test]
async fn supervised_session_writes_task_ask_human_and_steer_message_rows() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Need input before charting.",
                  "tool_calls": [{ "name": "ask_human",
                                   "arguments": { "nonce": 1, "question": "Which payload?" } }] },
                { "content": "Round one done, payload chosen.",
                  "expect_transcript_contains": "the emerald payload",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round one" } }] },
                { "content": "Steered round two.",
                  "expect_transcript_contains": "steer toward the vault",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round two" } }] }
            ]
        }]
    }));
    let session_project = tempfile::tempdir().expect("session project dir");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script)
        .args(["--no-tls", "--web", "0"]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");

    // Same startup race + retry shape as the askHuman e2e above.
    let mut question = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "chart the payload course",
                "project_root": session_project.path().to_string_lossy(),
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        question = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("user_question")
        })
        .await;
        if question.is_some() {
            break;
        }
    }
    let question = question.unwrap_or_else(|| {
        panic!(
            "no user_question from the session's askHuman; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let session_id = question
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("user_question carries its session id")
        .to_string();
    let question_id = question
        .get("id")
        .and_then(|v| v.as_u64())
        .expect("user_question carries an id");
    let question_text = question
        .pointer("/questions/0/question")
        .and_then(|v| v.as_str())
        .expect("user_question carries the question text")
        .to_string();

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "answer_question",
            "session_id": session_id,
            "id": question_id,
            "answers": { question_text: "the emerald payload" },
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send answer_question");

    // Round 1 completes (the transcript gate proved the answer landed).
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "round 1 never completed; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });

    // A between-rounds steer. The id is load-bearing: only an id-carrying
    // steer arms route_steer's no-active-turn fallback that delivers to a
    // parked session, and the dashboard always sends one.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "steer",
            "session_id": session_id,
            "id": "steer-e2e-1",
            "text": "steer toward the vault",
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send steer");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "steered round 2 never completed; daemon stderr:\n{}\nsession logs:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default(),
            tail(&rig.session_logs(), 6000)
        )
    });

    // Both rounds are already consumed above — only the stop half of the
    // usual completion ritual remains (the session parks by design).
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({ "action": "stop_session", "session_id": session_id })
            .to_string()
            .into(),
    ))
    .await
    .expect("send stop_session");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_ended")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "stopped session never ended; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let _ = child.kill().await;

    // ---- The wire contract the extractor consumes ----
    let log_dir = rig
        .home
        .path()
        .join(".intendant")
        .join("logs")
        .join(&session_id);
    let rows = parsed_session_rows(&log_dir);
    let messages = canonical_message_rows(&rows);

    let task_row = user_message_row(&messages, "chart the payload course");
    assert_eq!(msg_field(task_row, "provenance").as_str(), Some("task"));
    let answer_row = user_message_row(&messages, "the emerald payload");
    assert_eq!(
        msg_field(answer_row, "provenance").as_str(),
        Some("ask_human_answer")
    );
    assert!(
        msg_field(answer_row, "ref_seq").as_u64().is_some(),
        "the native-tool askHuman projection must reference its tool result: {answer_row}"
    );
    let steer_row = user_message_row(&messages, "steer toward the vault");
    assert_eq!(msg_field(steer_row, "provenance").as_str(), Some("steer"));

    assert_assistant_spans_resolve(
        &log_dir,
        &messages,
        &[
            "Need input before charting.",
            "Round one done, payload chosen.",
            "Steered round two.",
        ],
    );
}

/// Track C C3, RULED acceptance (the slice mapping's "round-trip incl.
/// daemonless writer"): the keyless `intendant coordination` message
/// verbs round-trip through the real binary with NO daemon, no keys,
/// and no env identity — send as an explicit guest → meta listed
/// (summaries only — body bytes must not reach the listing) → read
/// returns the exact body → delete. Also the edge behaviors only the
/// binary exercises: writer identity from INTENDANT_SESSION_ID through
/// the one session→writer mapping, the refuse-don't-mint identity
/// usage (exit 2), the reserved daemon writer surfacing the store's
/// error (exit 1), and the stdin body lane.
#[tokio::test]
async fn coordination_message_verbs_daemonless_round_trip() {
    let rig = TestRig::new();
    // One invocation = one short-lived keyless process. The host may
    // itself run under a supervised Intendant shell, so scrub the
    // identity env the verbs would otherwise inherit; the rig's command()
    // already scrubs INTENDANT_COORDINATION_DIR and pins INTENDANT_HOME.
    let run_verb = |args: Vec<String>, stdin_body: Option<String>, session_env: Option<String>| {
        let mut cmd = rig.command();
        cmd.env_remove("INTENDANT_SESSION_ID");
        if let Some(session_id) = session_env {
            cmd.env("INTENDANT_SESSION_ID", session_id);
        }
        cmd.arg("coordination").args(args);
        if stdin_body.is_some() {
            cmd.stdin(Stdio::piped());
        }
        async move {
            let mut child = cmd.spawn().expect("spawn coordination verb");
            if let Some(body) = stdin_body {
                use tokio::io::AsyncWriteExt;
                let mut stdin = child.stdin.take().expect("piped stdin");
                stdin
                    .write_all(body.as_bytes())
                    .await
                    .expect("write stdin body");
                drop(stdin); // EOF ends the bounded slurp
            }
            tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
                .await
                .expect("coordination verb exits")
                .expect("collect verb output")
        }
    };
    let argv = |raw: &[&str]| raw.iter().map(|s| s.to_string()).collect::<Vec<_>>();

    // `dir` (the moved C1 verb): exactly one line, under the rig home.
    let out = run_verb(argv(&["dir"]), None, None).await;
    assert!(out.status.success(), "{}", text_of(&out));
    let space_dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let expected_root = rig.home.path().join(".intendant").join("coordination");
    assert!(
        Path::new(&space_dir).starts_with(&expected_root),
        "space dir {space_dir} must live under {}",
        expected_root.display()
    );

    // Guest send through the full flag grammar; stdout is the id.
    const BODY: &str = "XYZZY_BODY_SENTINEL hands off tools.rs until #560 lands";
    let out = run_verb(
        argv(&[
            "send",
            "--as",
            "guest-e2e-writer",
            "--to",
            "s-native-7f2a",
            "--ttl-s",
            "3600",
            BODY,
        ]),
        None,
        None,
    )
    .await;
    assert!(out.status.success(), "{}", text_of(&out));
    let guest_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(guest_id.starts_with("m-"), "{}", text_of(&out));

    // Listing: the meta record, scripts-stable — and the ruled
    // summary-not-content pin at the binary level (sentinel absent).
    let out = run_verb(argv(&["messages"]), None, None).await;
    assert!(out.status.success(), "{}", text_of(&out));
    let listing = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        listing.contains(&format!(
            "id={guest_id} from=guest-e2e-writer to=s-native-7f2a kind=message age_s="
        )) && listing.contains(" ttl_s=3600 expired=false"),
        "listing record drifted:\n{listing}"
    );
    assert!(
        !listing.contains("XYZZY") && !listing.contains("hands off"),
        "listing leaked body bytes:\n{listing}"
    );

    // The explicit lazy read: summary line, then the body verbatim.
    let out = run_verb(argv(&["read", "guest-e2e-writer", &guest_id]), None, None).await;
    assert!(out.status.success(), "{}", text_of(&out));
    let read = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        read.starts_with(&format!("id={guest_id} from=guest-e2e-writer ")),
        "summary line first:\n{read}"
    );
    assert!(
        read.ends_with(&format!("\n{BODY}\n")),
        "body verbatim:\n{read}"
    );

    // No identity, no --as: refuse (exit 2) and teach the guest form —
    // never mint one implicitly.
    let out = run_verb(argv(&["send", "an", "orphan", "note"]), None, None).await;
    assert_eq!(out.status.code(), Some(2), "{}", text_of(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--as guest-"),
        "identity refusal must name the guest form:\n{}",
        text_of(&out)
    );

    // Supervised lane: INTENDANT_SESSION_ID resolves through the one
    // session→writer mapping (sanitized, s- prefixed).
    let out = run_verb(
        argv(&["send", "supervised", "broadcast"]),
        None,
        Some("E2E-Sess-9".to_string()),
    )
    .await;
    assert!(out.status.success(), "{}", text_of(&out));
    let supervised_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let out = run_verb(argv(&["messages"]), None, None).await;
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("from=s-e2e-sess-9 to=* "),
        "supervised writer mapping drifted:\n{}",
        text_of(&out)
    );

    // Reserved writer: the store's refusal surfaces, exit 1.
    let out = run_verb(argv(&["send", "--as", "daemon", "forged"]), None, None).await;
    assert_eq!(out.status.code(), Some(1), "{}", text_of(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("reserved"),
        "{}",
        text_of(&out)
    );

    // Stdin body lane: multiline bodies arrive byte-exact.
    let stdin_body = "line one\nline two with XYZZY_STDIN_SENTINEL";
    let out = run_verb(
        argv(&["send", "--as", "guest-e2e-writer"]),
        Some(stdin_body.to_string()),
        None,
    )
    .await;
    assert!(out.status.success(), "{}", text_of(&out));
    let stdin_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let out = run_verb(argv(&["read", "guest-e2e-writer", &stdin_id]), None, None).await;
    assert!(
        String::from_utf8_lossy(&out.stdout).ends_with(&format!("\n{stdin_body}\n")),
        "stdin body must round-trip verbatim:\n{}",
        text_of(&out)
    );

    // Deletes: own-writer via --as and via the supervised env identity;
    // a second delete reports absence (exit 1).
    for (id, session_env) in [
        (&guest_id, None),
        (&stdin_id, None),
        (&supervised_id, Some("E2E-Sess-9".to_string())),
    ] {
        let mut args = vec!["delete".to_string(), id.clone()];
        if session_env.is_none() {
            args.extend(["--as".to_string(), "guest-e2e-writer".to_string()]);
        }
        let out = run_verb(args, None, session_env).await;
        assert!(out.status.success(), "delete {id}: {}", text_of(&out));
    }
    let out = run_verb(
        argv(&["delete", &guest_id, "--as", "guest-e2e-writer"]),
        None,
        None,
    )
    .await;
    assert_eq!(out.status.code(), Some(1), "{}", text_of(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no message"),
        "{}",
        text_of(&out)
    );
    let out = run_verb(argv(&["messages"]), None, None).await;
    assert!(out.status.success(), "{}", text_of(&out));
    assert!(
        out.stdout.is_empty(),
        "emptied space lists nothing:\n{}",
        text_of(&out)
    );
}

/// Track C C2, RULED binding (§2.6/R6): the coordination radar block
/// arrives as a NEW tail message and the prior request's serialized
/// message prefix stays byte-identical — the prefix-cache proof
/// enacted through the real binaries. Round 1 runs before any bus
/// signal exists; two fixture declarations sharing a dirty path then
/// hand the daemon radar a §2.7 overlap, whose radar-note file on disk
/// is the observable "a tick saw it" gate (the same tick publishes the
/// snapshot right after writing notes); the steered round 2's first
/// turn injects the block, gated a second time by the mock script's
/// own transcript expectation. Request payloads come from the mock
/// provider's opt-in tap (INTENDANT_MOCK_REQUEST_DUMP): each record's
/// `messages_json` is the exact serde serialization of that request's
/// message Vec, so "nothing before the tail changed" is a literal
/// `starts_with` over bytes.
#[tokio::test]
async fn coordination_radar_block_injects_as_a_pure_tail_append() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Radar round one.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round one" } }] },
                { "expect_transcript_contains": "[System] coordination v1",
                  "content": "Radar block received.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round two" } }] }
            ]
        }]
    }));
    let session_project = tempfile::tempdir().expect("session project dir");
    let dump_path = rig.home.path().join("mock-requests.jsonl");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script)
        .env("INTENDANT_MOCK_REQUEST_DUMP", &dump_path)
        .args(["--no-tls", "--web", "0"]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());
    let daemon_log = {
        let stderr_buf = stderr_buf.clone();
        move || {
            stderr_buf
                .lock()
                .map(|b| tail(&b, 4000))
                .unwrap_or_default()
        }
    };

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");
    // Gateway readiness (the hand-spawn twin of spawn_daemon's poll), so
    // a single create_session suffices.
    let client = reqwest::Client::new();
    let card_url = format!("http://127.0.0.1:{port}/.well-known/agent-card.json");
    poll_until(
        "the gateway to serve the agent card",
        DAEMON_START_TIMEOUT,
        || {
            let client = client.clone();
            let card_url = card_url.clone();
            async move { http_get_json(&client, &card_url).await }
        },
        &daemon_log,
    )
    .await;

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "create_session",
            "task": "coordinate the radar prefix run",
            "project_root": session_project.path().to_string_lossy(),
            "direct": true,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send create_session");
    let started = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_started")
            && json.get("task").and_then(|v| v.as_str()) == Some("coordinate the radar prefix run")
    })
    .await
    .unwrap_or_else(|| panic!("session never started:\n{}", daemon_log()));
    let session_id = started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("started session id")
        .to_string();
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| panic!("round 1 never completed:\n{}", daemon_log()));

    // The parked session's own §1.5 declaration marks the live space.
    let coordination_root = rig.home.path().join(".intendant").join("coordination");
    let space_dir = poll_until(
        "the session's coordination space to appear",
        RUN_TIMEOUT,
        || {
            let root = coordination_root.clone();
            async move {
                std::fs::read_dir(&root)
                    .ok()?
                    .flatten()
                    .map(|e| e.path())
                    .find(|p| {
                        std::fs::read_dir(p.join("sessions"))
                            .is_ok_and(|mut entries| entries.next().is_some())
                    })
            }
        },
        &daemon_log,
    )
    .await;
    let space_key = space_dir
        .file_name()
        .expect("space dir basename")
        .to_string_lossy()
        .to_string();

    // Give the real session and one fixture peer the same dirty path.
    // Written AFTER round 1, so round 1's request predates any
    // coordination signal by construction. Involving the real session
    // also gives the test a post-publication rail event to await below.
    let writer_id = format!("s-{session_id}");
    let own_declaration = space_dir.join("sessions").join(format!("{writer_id}.md"));
    let mut own_doc =
        std::fs::read_to_string(&own_declaration).expect("read the session's declaration");
    assert!(
        !own_doc.contains("## dirty"),
        "fixture expects a clean declaration"
    );
    own_doc.push_str("\n## dirty\n- shared/hot.rs\n");
    std::fs::write(&own_declaration, own_doc).expect("add the session fixture path");
    let peer_id = "s-fake-peer";
    let peer_doc = format!(
        "---\nv: 1\nkind: session-declaration\nid: {peer_id}\nbackend: native\ncreated_ms: 1\n---\n\
         ## intent\noccupying the same space\n\n## dirty\n- shared/hot.rs\n"
    );
    std::fs::write(
        space_dir.join("sessions").join(format!("{peer_id}.md")),
        peer_doc,
    )
    .expect("write fixture peer declaration");
    // The radar's deduplicated note is one acceptance surface of the
    // overlap. The rail transition below separately proves that the
    // same tick's snapshot has reached the in-process delivery seam.
    let radar_note_id = poll_until(
        "a radar note for the fixture overlap",
        RUN_TIMEOUT,
        || {
            let notes_dir = space_dir.join("messages").join("daemon");
            let writer_id = writer_id.clone();
            async move {
                std::fs::read_dir(&notes_dir)
                    .ok()?
                    .flatten()
                    .find_map(|entry| {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !name.starts_with("rn-") {
                            return None;
                        }
                        let doc = std::fs::read_to_string(entry.path()).ok()?;
                        doc.contains(&format!("\nto: {writer_id}\n"))
                            .then(|| name.trim_end_matches(".md").to_string())
                    })
            }
        },
        &daemon_log,
    )
    .await;

    // Radar notes are written before the in-process snapshot publish.
    // Await the real session's rail transition too: that event is emitted
    // after publish, so round 2 cannot race the few instructions between
    // the note rename and the state becoming visible to the agent loop.
    let raised = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("coordination_radar")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
            && json.get("state").and_then(|v| v.as_str()) == Some("raised")
    })
    .await
    .unwrap_or_else(|| panic!("radar flag never raised:\n{}", daemon_log()));
    assert_eq!(
        raised.get("id").and_then(|v| v.as_str()),
        Some(space_key.as_str())
    );

    // Round 2 via the parked-steer fallback; the mock's own transcript
    // expectation gates on the injected block.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "steer",
            "session_id": session_id,
            "id": "steer-radar-1",
            "text": "continue with round two",
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send steer");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "steered round 2 never completed:\n{}\nsession logs:\n{}",
            daemon_log(),
            tail(&rig.session_logs(), 6000)
        )
    });
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({ "action": "stop_session", "session_id": session_id })
            .to_string()
            .into(),
    ))
    .await
    .expect("send stop_session");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_ended")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| panic!("stopped session never ended:\n{}", daemon_log()));
    let _ = child.kill().await;

    // ---- The §2.6 byte proof, from the provider-side request tap ----
    let dumped = std::fs::read_to_string(&dump_path).expect("request dump exists");
    let records: Vec<serde_json::Value> = dumped
        .lines()
        .map(|line| serde_json::from_str(line).expect("dump line parses"))
        .collect();
    assert_eq!(
        records.len(),
        2,
        "one request per round, nothing else:\n{dumped}"
    );
    let first = records[0]["messages_json"].as_str().expect("first request");
    let second = records[1]["messages_json"]
        .as_str()
        .expect("second request");
    let first_open = first.strip_suffix(']').expect("array serialization");
    assert!(
        second.starts_with(first_open),
        "round 2's request must extend round 1's byte-for-byte:\n{first}\n{second}"
    );
    assert_eq!(
        second.as_bytes()[first_open.len()],
        b',',
        "the extension is a pure append after the prior tail"
    );

    let first_messages: Vec<serde_json::Value> =
        serde_json::from_str(first).expect("first request parses");
    let second_messages: Vec<serde_json::Value> =
        serde_json::from_str(second).expect("second request parses");
    assert!(second_messages.len() > first_messages.len());
    let expected_core = format!(
        "[System] coordination v1 space={space_key}\n\
         sessions: 1 active, 0 stale — s-fake-p(native)\n\
         ! overlap shared/hot.rs — with s-fake-p (declared)"
    );
    // The tick scans before it writes its radar note, then publishes the
    // scanned snapshot. A fast round 2 therefore sees the overlap but not
    // the note until the next scan; a slower platform may see both. The
    // note poll above proves the separate acceptance surface, while this
    // byte proof admits exactly those two ruled renderings.
    let expected_with_note =
        format!("{expected_core}\nmessages: 1 unread — from daemon: {radar_note_id}");
    let tail_message = second_messages.last().expect("non-empty request");
    assert_eq!(tail_message["role"].as_str(), Some("user"));
    let actual_block = tail_message["content"]
        .as_str()
        .expect("the new tail message has text content");
    assert!(
        actual_block == expected_core || actual_block == expected_with_note,
        "the §2.2 block is the NEW tail message:\n{actual_block}"
    );
    assert!(
        !first_messages.iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|c| c.starts_with("[System] coordination v1 space="))),
        "round 1 predates the signal — no block before the tail append"
    );

    // ---- §2.9: the block's conversation row in the turn record ----
    let log_dir = rig
        .home
        .path()
        .join(".intendant")
        .join("logs")
        .join(&session_id);
    let rows = parsed_session_rows(&log_dir);
    let messages = canonical_message_rows(&rows);
    let block_row = user_message_row(&messages, actual_block);
    assert_eq!(
        msg_field(block_row, "provenance").as_str(),
        Some("system_injection"),
        "the ruled steer-shaped record carries the injection provenance"
    );
}

/// A steer WITHOUT an id delivered to a parked session must still start
/// the next round (regression: nothing consumed SteerRequested for a
/// parked session — the supervisor's queue-as-follow-up fallback only
/// arms for id-carrying steers, and the round watcher dies with its
/// round — so id-less steers, the API/MCP default, vanished silently;
/// the parked drain now picks them up directly). Also covers the
/// round-boundary acceptance race: a steer arriving as the round dies
/// may be "accepted" by the doomed watcher, and the drain must deliver
/// it anyway.
#[tokio::test]
async fn parked_session_delivers_an_id_less_steer() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Round one answer.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round one" } }] },
                { "content": "Steered onward.",
                  "expect_transcript_contains": "quiet steer text",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round two" } }] }
            ]
        }]
    }));
    let session_project = tempfile::tempdir().expect("session project dir");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script)
        .args(["--no-tls", "--web", "0"]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");

    // Same startup race + retry shape as the sibling tests.
    let mut completed = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "run the first round",
                "project_root": session_project.path().to_string_lossy(),
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        completed = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
        })
        .await;
        if completed.is_some() {
            break;
        }
    }
    let completed = completed.unwrap_or_else(|| {
        panic!(
            "round 1 never completed; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let session_id = completed
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("round_complete carries its session id")
        .to_string();

    // The id-less steer (API/MCP default shape) to the parked session.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "steer",
            "session_id": session_id,
            "text": "quiet steer text",
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send steer");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "id-less steered round never completed; daemon stderr:\n{}\nsession logs:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default(),
            tail(&rig.session_logs(), 6000)
        )
    });
    let _ = child.kill().await;

    // The steer text entered the message lane with steer provenance.
    let log_dir = rig
        .home
        .path()
        .join(".intendant")
        .join("logs")
        .join(&session_id);
    let rows = parsed_session_rows(&log_dir);
    let messages = canonical_message_rows(&rows);
    let steer_row = user_message_row(&messages, "quiet steer text");
    assert_eq!(msg_field(steer_row, "provenance").as_str(), Some("steer"));
}

/// Targeted conversation rollback: a SUPERVISED session's parked drain
/// executes `POST /api/session/current/rollback { session_id, round_id,
/// revert_conversation: true, revert_files: false }` — previously the
/// signal was only handled by the headless boot-session loop, so the
/// pure-daemon rollback rail was dead (the gap the B2 message-lane e2e
/// documented). Two rounds run, the conversation rolls back to round 1,
/// and a third round proves the session keeps working on the truncated
/// conversation; the session log carries the same `conversation_rewound`
/// cut the message-search extractor derives supersession from, and the
/// completion event carries the session id.
#[tokio::test]
async fn supervised_session_rolls_back_conversation_to_a_round() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Round one done.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round one" } }] },
                { "content": "Round two done.",
                  "expect_transcript_contains": "start round two",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round two" } }] },
                { "content": "Post-rollback round done.",
                  "expect_transcript_contains": "after the rewind",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round three" } }] }
            ]
        }]
    }));
    let session_project = tempfile::tempdir().expect("session project dir");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script)
        .args(["--no-tls", "--web", "0"]);
    let mut child = cmd.spawn().expect("spawn intendant daemon");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");

    // Same startup race + retry shape as the sibling tests.
    let mut completed = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "run round one",
                "project_root": session_project.path().to_string_lossy(),
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        completed = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
        })
        .await;
        if completed.is_some() {
            break;
        }
    }
    let completed = completed.unwrap_or_else(|| {
        panic!(
            "round 1 never completed; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let session_id = completed
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("round_complete carries its session id")
        .to_string();

    // Round 2 via a follow-up steer (id-carrying, the delivered path).
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "steer",
            "session_id": session_id,
            "id": "rollback-e2e-steer-1",
            "text": "start round two",
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send round-2 steer");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
            && json.get("round").and_then(|v| v.as_u64()) == Some(2)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "round 2 never completed; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });

    // Targeted conversation rollback to round 1 through the route.
    let client = reqwest::Client::new();
    let response = client
        .post(format!(
            "http://127.0.0.1:{port}/api/session/current/rollback"
        ))
        .header("x-intendant-loopback-token", rig_loopback_token(&rig, port))
        .json(&serde_json::json!({
            "session_id": session_id,
            "round_id": 1,
            "revert_conversation": true,
            "revert_files": false,
        }))
        .send()
        .await
        .expect("send targeted rollback");
    assert!(
        response.status().is_success(),
        "targeted rollback rejected: {:?}",
        response.text().await
    );
    let rolled = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("conversation_rolled_back")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "targeted rollback never completed; daemon stderr:\n{}\nsession logs:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default(),
            tail(&rig.session_logs(), 6000)
        )
    });
    assert!(
        rolled
            .get("turns_removed")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0,
        "rollback must remove round 2's messages: {rolled}"
    );

    // The session still works: round 3 on the truncated conversation.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "steer",
            "session_id": session_id,
            "id": "rollback-e2e-steer-2",
            "text": "after the rewind",
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send post-rollback steer");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json.get("session_id").and_then(|v| v.as_str()) == Some(session_id.as_str())
            && json.get("round").and_then(|v| v.as_u64()) == Some(2)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "post-rollback round never completed; daemon stderr:\n{}\nsession logs:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default(),
            tail(&rig.session_logs(), 6000)
        )
    });
    let _ = child.kill().await;

    // The wire contract: the cut partitions round 2, round 3's steer rides
    // after it with a fresh seq.
    let log_dir = rig
        .home
        .path()
        .join(".intendant")
        .join("logs")
        .join(&session_id);
    let rows = parsed_session_rows(&log_dir);
    let messages = canonical_message_rows(&rows);
    let round2_seq = msg_field(
        user_message_row(&messages, "start round two"),
        "message_seq",
    )
    .as_u64()
    .unwrap();
    let round3_seq = msg_field(
        user_message_row(&messages, "after the rewind"),
        "message_seq",
    )
    .as_u64()
    .unwrap();
    let rewound = rows
        .iter()
        .find(|row| row.get("event").and_then(|v| v.as_str()) == Some("conversation_rewound"))
        .expect("conversation_rewound row exists");
    let cut_after_seq = msg_field(rewound, "cut_after_seq").as_u64().unwrap();
    assert!(
        cut_after_seq < round2_seq && round2_seq < round3_seq,
        "cut {cut_after_seq} must supersede round 2 (seq {round2_seq}) and precede          round 3 (seq {round3_seq})"
    );
}

/// Message-lane wire contract, rollback half: the HEADLESS shape (task on
/// argv) is the one execution shape whose outer loop (run_with_presence)
/// handles `ConversationRollbackRequested`, so the round-rollback rail —
/// `GET /api/session/current/history` + `POST
/// /api/session/current/rollback` — runs here. Two rounds (boot task with
/// an askHuman answer, then a second task into the same primary session),
/// then a conversation-only revert to round 1 must write a
/// `conversation_rewound` row whose cut keeps round 1 and supersedes
/// round 2 — exactly the SeqCut semantics the extractor derives
/// supersession from.
#[tokio::test]
async fn headless_rollback_writes_a_conversation_rewound_cut() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let client_attached = rig.home.path().join("rollback-client-attached");
    let script = rig.write_script(&serde_json::json!({
        "profiles": [{
            "steps": [
                // The boot task starts before any websocket can connect,
                // and rail events do not replay to late joiners — the
                // file barrier holds the question back until this test's
                // connection is up, without a scheduler-dependent sleep.
                { "content": "Need input before charting.",
                  "wait_for_file": client_attached,
                  "tool_calls": [{ "name": "ask_human",
                                   "arguments": { "nonce": 1, "question": "Which payload?" } }] },
                { "content": "Round one done, payload chosen.",
                  "expect_transcript_contains": "the emerald payload",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round one" } }] },
                { "content": "Second round response.",
                  "expect_transcript_contains": "chase the decoy",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round two" } }] }
            ]
        }]
    }));
    // The rollback rail needs the file watcher's round history, which a
    // projectless run turns off — mark the rig project.
    std::fs::write(rig.project.path().join("intendant.toml"), "").expect("project marker");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script).args([
        "--no-tls",
        "--web",
        "0",
        "--direct",
        "chart the payload course",
    ]);
    let mut child = cmd.spawn().expect("spawn intendant with a boot task");
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let _stderr_drain = drain_pipe_into(child.stderr.take().expect("stderr"), stderr_buf.clone());
    let _stdout_drain = drain_pipe_into(child.stdout.take().expect("stdout"), stdout_buf.clone());

    let stderr_so_far = wait_for_output(&stderr_buf, "Dashboard: http://", RUN_TIMEOUT).await;
    let port: u16 = stderr_so_far
        .lines()
        .find_map(|line| {
            let url = line.strip_prefix("Dashboard: http://")?;
            url.rsplit(':').next()?.trim().parse().ok()
        })
        .expect("parse the dashboard port from the startup line");
    // The primary (boot) session announces its id and log dir at startup.
    let primary_id = stderr_so_far
        .lines()
        .find_map(|line| line.strip_prefix("Session ID: "))
        .expect("parse the primary session id from the startup lines")
        .trim()
        .to_string();

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        rig_loopback_token(&rig, port)
    ))
    .await
    .expect("connect /ws");
    std::fs::write(&client_attached, b"ready").expect("release mock provider barrier");

    let question = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("user_question")
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "no user_question from the boot task's askHuman; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });
    let session_id = question
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or(&primary_id)
        .to_string();
    let question_id = question
        .get("id")
        .and_then(|v| v.as_u64())
        .expect("user_question carries an id");
    let question_text = question
        .pointer("/questions/0/question")
        .and_then(|v| v.as_str())
        .expect("user_question carries the question text")
        .to_string();

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "answer_question",
            "session_id": session_id,
            "id": question_id,
            "answers": { question_text: "the emerald payload" },
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send answer_question");

    let round_complete_for_primary = |json: &serde_json::Value, session_id: &str| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
            && json
                .get("session_id")
                .and_then(|v| v.as_str())
                .is_none_or(|id| id == session_id)
    };
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        round_complete_for_primary(json, &session_id)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "round 1 never completed; daemon stderr:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default()
        )
    });

    // Round 2: a second task into the SAME primary session (the dispatcher
    // claims start_task for the primary id; the supervisor would claim an
    // id-less one as a fresh child session).
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "start_task",
            "session_id": primary_id,
            "task": "chase the decoy",
            "direct": true,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send start_task");
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        round_complete_for_primary(json, &session_id)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "round 2 never completed; daemon stderr:\n{}\nsession logs:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default(),
            tail(&rig.session_logs(), 6000)
        )
    });

    // Conversation-only revert to the first recorded round, through the
    // dashboard's route (the production `conversation_rewound` path).
    // Idle-state and history-visibility race the round_complete event, so
    // poll both. Owner-surface polls present the boot's admission token
    // as a default header (the daemon printed its Dashboard line above,
    // so the token file exists).
    let client = {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-intendant-loopback-token",
            rig_loopback_token(&rig, port)
                .parse()
                .expect("token header value"),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("token-authed client")
    };
    let stderr_ctx = stderr_buf.clone();
    let first_round_id = poll_until(
        "the session history to list its first round",
        Duration::from_secs(30),
        || {
            let client = client.clone();
            async move {
                let history = http_get_json(
                    &client,
                    &format!("http://127.0.0.1:{port}/api/session/current/history"),
                )
                .await?;
                history
                    .get("rounds")?
                    .as_array()?
                    .first()?
                    .get("id")?
                    .as_u64()
            }
        },
        move || stderr_ctx.lock().map(|b| b.clone()).unwrap_or_default(),
    )
    .await;
    let stderr_ctx = stderr_buf.clone();
    poll_until(
        "the rollback route to accept the revert",
        Duration::from_secs(30),
        || {
            let client = client.clone();
            let loopback_token = rig_loopback_token(&rig, port);
            async move {
                let response = client
                    .post(format!(
                        "http://127.0.0.1:{port}/api/session/current/rollback"
                    ))
                    .header("x-intendant-loopback-token", loopback_token)
                    .json(&serde_json::json!({
                        "round_id": first_round_id,
                        "revert_conversation": true,
                        "revert_files": false,
                    }))
                    .send()
                    .await
                    .ok()?;
                response.status().is_success().then_some(())
            }
        },
        move || stderr_ctx.lock().map(|b| b.clone()).unwrap_or_default(),
    )
    .await;
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("conversation_rolled_back")
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "conversation rollback never completed; daemon stderr:\n{}\nsession logs:\n{}",
            stderr_buf.lock().map(|b| b.clone()).unwrap_or_default(),
            tail(&rig.session_logs(), 6000)
        )
    });

    // Every event row is flushed per write; killing the daemon loses
    // nothing, and the primary session is not user-stoppable anyway.
    let _ = child.kill().await;

    // ---- The wire contract the extractor consumes ----
    let log_dir = rig
        .home
        .path()
        .join(".intendant")
        .join("logs")
        .join(&session_id);
    let rows = parsed_session_rows(&log_dir);
    let messages = canonical_message_rows(&rows);

    let task_row = user_message_row(&messages, "chart the payload course");
    assert_eq!(msg_field(task_row, "provenance").as_str(), Some("task"));
    let answer_row = user_message_row(&messages, "the emerald payload");
    assert_eq!(
        msg_field(answer_row, "provenance").as_str(),
        Some("ask_human_answer")
    );
    assert!(
        msg_field(answer_row, "ref_seq").as_u64().is_some(),
        "the native-tool askHuman projection must reference its tool result: {answer_row}"
    );
    let round2_row = user_message_row(&messages, "chase the decoy");
    assert_assistant_spans_resolve(
        &log_dir,
        &messages,
        &[
            "Need input before charting.",
            "Round one done, payload chosen.",
            "Second round response.",
        ],
    );

    // The rollback cut partitions round 2 strictly after the cut, with
    // all of round 1 surviving — the SeqCut semantics the extractor
    // derives supersession from.
    let rewound = rows
        .iter()
        .find(|row| row.get("event").and_then(|v| v.as_str()) == Some("conversation_rewound"))
        .unwrap_or_else(|| {
            panic!(
                "no conversation_rewound row; session log:\n{}",
                tail(&rig.session_logs(), 6000)
            )
        });
    assert_eq!(msg_field(rewound, "kind").as_str(), Some("tail_rollback"));
    assert!(
        msg_field(rewound, "superseded_at_ms").as_i64().is_some(),
        "conversation_rewound must stamp superseded_at_ms: {rewound}"
    );
    let cut_after_seq = msg_field(rewound, "cut_after_seq")
        .as_u64()
        .expect("conversation_rewound carries cut_after_seq");
    let round1_max = ["chart the payload course", "the emerald payload"]
        .iter()
        .map(|text| {
            msg_field(user_message_row(&messages, text), "message_seq")
                .as_u64()
                .unwrap()
        })
        .max()
        .unwrap();
    let round2_seq = msg_field(round2_row, "message_seq").as_u64().unwrap();
    assert!(
        round1_max <= cut_after_seq && cut_after_seq < round2_seq,
        "cut_after_seq {cut_after_seq} must keep round 1 (max seq {round1_max}) and \
         supersede round 2 (seq {round2_seq})"
    );
}

/// Fork-from-anchor, native lane: a two-round scripted session forked at
/// the round boundary before round two. The child must materialize as a
/// prefix-only session (round one, nothing of round two), the parent's
/// persisted conversation must be byte-identical afterwards, the
/// `anchor-fork` lineage edge must be durable in the child's spine, and
/// the `session_fork_result` must ride the event lane with the request's
/// correlation id. A stale anchor must fail as a structured result, not
/// a dead session.
#[tokio::test]
async fn native_session_forks_at_a_round_boundary() {
    use futures_util::SinkExt;

    let script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Round one answer.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round one complete" } }] },
                { "content": "Round two answer.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "round two complete" } }] }
            ]
        }]
    });
    let client = reqwest::Client::new();
    let mut daemon = spawn_daemon(&client, &script).await;
    let client = daemon.authed_client();
    let port = daemon.port;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    // Round one (retry the first send: it can race daemon startup).
    let mut started = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "fork-anchor round one",
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send create_session");
        started = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("session_started")
                && json
                    .get("task")
                    .and_then(|v| v.as_str())
                    .is_some_and(|task| task.contains("fork-anchor round one"))
        })
        .await;
        if started.is_some() {
            break;
        }
    }
    let started = started.unwrap_or_else(|| {
        panic!(
            "create_session never started; daemon log:\n{}",
            daemon.log_tail()
        )
    });
    let parent_id = started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("session_started carries a session id")
        .to_string();
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("round_complete")
    })
    .await
    .unwrap_or_else(|| panic!("round one never completed:\n{}", daemon.log_tail()));

    // Round two via follow-up, so the boundary between the rounds exists.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "follow_up",
            "session_id": parent_id,
            "text": "fork-anchor round two",
            "direct": true,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send follow_up");
    // Stop the parent after round two: the native conversation persists at
    // session stop, and the Recent-tab fork UX targets cold sessions.
    complete_and_stop_session(&mut ws, &parent_id, || daemon.log_tail()).await;

    // The catalog must offer the boundary before round two.
    let fork_points = http_get_json(
        &client,
        &format!("http://127.0.0.1:{port}/api/session/{parent_id}/fork-points"),
    )
    .await
    .expect("fork-points response");
    assert_eq!(fork_points["source"], "intendant", "{fork_points}");
    assert_eq!(fork_points["supported"], true, "{fork_points}");
    let round_point = fork_points["fork_points"]
        .as_array()
        .expect("fork_points array")
        .iter()
        .find(|point| point["kind"] == "round" && point["eligible"] == true)
        .unwrap_or_else(|| panic!("no eligible round boundary in {fork_points}"))
        .clone();
    let cut_seq = round_point["seq"].as_u64().expect("round point seq");

    // Parent's persisted conversation, byte-pinned across the fork.
    let logs_root = daemon.rig.home.path().join(".intendant").join("logs");
    let parent_conversation = logs_root.join(&parent_id).join("conversation.jsonl");
    let parent_bytes_before =
        std::fs::read(&parent_conversation).expect("parent conversation exists");

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "fork_session_at_anchor",
            "source": "intendant",
            "session_id": parent_id,
            "anchor": { "kind": "round", "seq": cut_seq },
            "request_id": "e2e-fork-1",
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send fork_session_at_anchor");
    let result = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_fork_result")
            && json.get("request_id").and_then(|v| v.as_str()) == Some("e2e-fork-1")
    })
    .await
    .unwrap_or_else(|| panic!("no session_fork_result; daemon log:\n{}", daemon.log_tail()));
    assert!(
        result.get("error").and_then(|v| v.as_str()).is_none(),
        "fork failed: {result}"
    );
    assert_eq!(result["relationship"], "anchor-fork", "{result}");
    let child_id = result["child_session_id"]
        .as_str()
        .expect("fork result carries the child id")
        .to_string();

    // Child = strict prefix; parent untouched; durable lineage edge.
    let child_dir = logs_root.join(&child_id);
    let child_conversation =
        std::fs::read_to_string(child_dir.join("conversation.jsonl")).expect("child conversation");
    let parent_text = String::from_utf8_lossy(&parent_bytes_before).to_string();
    assert!(
        child_conversation.lines().count() < parent_text.lines().count(),
        "child must be a strict prefix: child\n{child_conversation}\nparent\n{parent_text}"
    );
    assert!(
        !child_conversation.contains("round two"),
        "child leaked round two:\n{child_conversation}"
    );
    assert_eq!(
        std::fs::read(&parent_conversation).expect("parent conversation still exists"),
        parent_bytes_before,
        "parent conversation mutated by the fork"
    );
    let child_spine =
        std::fs::read_to_string(child_dir.join("session.jsonl")).expect("child spine");
    assert!(
        child_spine.contains("\"anchor-fork\"") && child_spine.contains(&parent_id),
        "child spine missing the anchor-fork edge:\n{child_spine}"
    );

    // The child is visible in the catalog.
    let sessions = http_get_json(&client, &format!("http://127.0.0.1:{port}/api/sessions"))
        .await
        .expect("sessions list");
    let rows = sessions["sessions"]
        .as_array()
        .cloned()
        .or_else(|| sessions.as_array().cloned())
        .expect("sessions array");
    assert!(
        rows.iter()
            .any(|row| row["session_id"].as_str() == Some(child_id.as_str())),
        "child session missing from the catalog: {sessions}"
    );

    // A stale anchor fails as a structured result.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "fork_session_at_anchor",
            "source": "intendant",
            "session_id": parent_id,
            "anchor": { "kind": "round", "seq": 999_999 },
            "request_id": "e2e-fork-stale",
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send stale fork");
    let stale = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_fork_result")
            && json.get("request_id").and_then(|v| v.as_str()) == Some("e2e-fork-stale")
    })
    .await
    .unwrap_or_else(|| panic!("no stale-fork result; daemon log:\n{}", daemon.log_tail()));
    assert!(
        stale
            .get("error")
            .and_then(|v| v.as_str())
            .is_some_and(|err| err.contains("not found")),
        "stale fork should fail with a not-found error: {stale}"
    );

    daemon.child.kill().await.expect("stop the daemon");
}

/// Memory P1's zero-injection exit criterion (stewardship package §5.4 /
/// umbrella §15.2): **a fresh session receives zero unrequested
/// memory.** With the daemon's Memory plane demonstrably holding a
/// claim, a session created under that daemon must see none of it —
/// not in its system prompt, not in any message, nowhere in the
/// provider-visible request (`turns/*_messages.json` records the full
/// array the loop sent, system message included) and nowhere in its
/// session log. Retrieval is pull-only by contract: the plane serves
/// exactly what a caller searches for, and this test is the regression
/// gate that keeps every future memory surface honest about that.
#[tokio::test]
async fn fresh_sessions_receive_zero_unrequested_memory() {
    use futures_util::SinkExt;
    // The nonce appears ONLY as a claim statement proposed onto the
    // plane — never in the task text or the scripted content — so any
    // occurrence inside the fresh session's record is an injection.
    const NONCE: &str = "ZEROINJ_9f3a_the_deploy_runs_at_0600_utc";

    let script = serde_json::json!({
        "profiles": [{
            "steps": [
                { "content": "Checked my context: nothing arrived unrequested.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "zero-injection mock run complete" } }] }
            ]
        }]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let mut daemon = spawn_daemon(&client, &script).await;
    let port = daemon.port;

    // Seed the plane through the real ctl → MCP-gate lane, then prove
    // the claim is retrievable ON REQUEST — the guarantee below is
    // meaningless if the plane were empty.
    let propose = ctl(
        &daemon,
        &["memory", "propose", NONCE, "--kind", "observation"],
    )
    .await;
    assert!(propose.status.success(), "{}", text_of(&propose));
    let search = ctl(&daemon, &["memory", "search", NONCE, "--candidates"]).await;
    assert!(search.status.success(), "{}", text_of(&search));
    assert!(
        String::from_utf8_lossy(&search.stdout).contains(NONCE),
        "the plane must hold the seeded claim before the guarantee means anything:\n{}",
        text_of(&search)
    );

    // A fresh session in its own project root, through the real stack.
    let session_project = tempfile::tempdir().expect("session project");
    std::fs::write(session_project.path().join("intendant.toml"), "")
        .expect("mark session project");
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/ws?token={}",
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "create_session",
            "task": "confirm your context is exactly the task you were given",
            "project_root": session_project.path().to_string_lossy(),
            "direct": true,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send create_session");
    let started = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_started")
            && json
                .get("task")
                .and_then(|v| v.as_str())
                .is_some_and(|task| task.contains("exactly the task"))
    })
    .await
    .unwrap_or_else(|| panic!("session never started; daemon log:\n{}", daemon.log_tail()));
    let session_id = started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("session_started carries a session id")
        .to_string();
    complete_and_stop_session(&mut ws, &session_id, || daemon.log_tail()).await;

    // The fresh session's OWN full record: session.jsonl plus every
    // per-turn artifact (including the request-message dumps). Scoped to
    // this session's directory — the daemon head session legitimately
    // saw the nonce ride through the ctl propose call above.
    let session_dir = daemon
        .rig
        .home
        .path()
        .join(".intendant")
        .join("logs")
        .join(&session_id);
    let mut record = std::fs::read_to_string(session_dir.join("session.jsonl"))
        .unwrap_or_else(|e| panic!("fresh session log missing at {session_dir:?}: {e}"));
    if let Ok(turns) = std::fs::read_dir(session_dir.join("turns")) {
        for turn in turns.flatten() {
            if let Ok(contents) = std::fs::read_to_string(turn.path()) {
                record.push_str(&contents);
                record.push('\n');
            }
        }
    }
    assert!(
        record.contains("turn"),
        "the fresh session must have actually run a turn:\n{}",
        tail(&record, 2000)
    );
    assert!(
        !record.contains(NONCE),
        "ZERO-INJECTION VIOLATED: the plane's claim reached a fresh session's \
         record without being requested (session {session_id})"
    );

    daemon.child.kill().await.expect("stop the daemon");
}

// ---------------------------------------------------------------------------
// Track HS2: the active-scheduler lease across two REAL co-homed daemons.
// One state root (agenda, occurrence journal, lease, presence), two
// controller processes on their own ports — the dual-run topology that used
// to double-fire standing automations and clobber a live peer's in-flight
// occurrences at boot.
// ---------------------------------------------------------------------------

/// A second daemon booted against ANOTHER rig's home. Kept separate from
/// [`DaemonRig`] because the rig's tempdirs stay owned by the first
/// daemon; the child still dies on drop (`kill_on_drop`).
struct CoDaemon {
    /// Held for `kill_on_drop` — dropping the rig kills the process.
    _child: tokio::process::Child,
    port: u16,
}

/// Boot a co-homed daemon on `rig` (same HOME, same mock script, own
/// port), teeing its log to `<log_name>` so the port parse never reads
/// the first daemon's line. `extra_env` carries per-test knobs
/// (`INTENDANT_LEASE_POLL_MS` for takeover legs).
async fn spawn_co_daemon(
    client: &reqwest::Client,
    rig: &TestRig,
    log_name: &str,
    extra_env: &[(&str, &str)],
    extra_args: &[&str],
) -> CoDaemon {
    let script_path = rig.home.path().join("mock_script.json");
    let log_path = rig.home.path().join(log_name);
    let log = std::fs::File::create(&log_path).expect("co-daemon log");
    let mut cmd = rig.command();
    cmd.env("INTENDANT_MOCK_SCRIPT", &script_path)
        .stdout(log.try_clone().expect("clone co-daemon log"))
        .stderr(log);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.arg("--web").arg("0").args([
        "--bind",
        "127.0.0.1",
        "--no-tui",
        "--autonomy",
        "full",
        "--no-tls",
    ]);
    cmd.args(extra_args);
    let mut child = cmd.spawn().expect("spawn co-homed intendant daemon");

    let deadline = tokio::time::Instant::now() + DAEMON_START_TIMEOUT;
    let port = loop {
        let contents = std::fs::read_to_string(&log_path).unwrap_or_default();
        if let Some(port) = dashboard_port(&contents) {
            break port;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "co-daemon exited during startup ({status}):\n{}",
                tail(&contents, 4000)
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "co-daemon did not print its Dashboard startup line within \
             {DAEMON_START_TIMEOUT:?}:\n{}",
            tail(&contents, 4000)
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let probe_url = format!("http://127.0.0.1:{port}/.well-known/agent-card.json");
    loop {
        if http_get_json(client, &probe_url).await.is_some() {
            return CoDaemon {
                _child: child,
                port,
            };
        }
        if let Ok(Some(status)) = child.try_wait() {
            let contents = std::fs::read_to_string(&log_path).unwrap_or_default();
            panic!(
                "co-daemon on port {port} exited during startup ({status}):\n{}",
                tail(&contents, 4000)
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "co-daemon on port {port} did not serve its agent card within \
             {DAEMON_START_TIMEOUT:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The lease sidecar as it sits in the shared home (`None` until a holder
/// writes it, or on a torn read — tolerant like every sidecar reader).
fn lease_sidecar(rig: &TestRig) -> Option<serde_json::Value> {
    let path = rig
        .home
        .path()
        .join(".intendant")
        .join("scheduler-lease")
        .join("lease.json");
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The shared occurrence journal's parsed rows.
fn journal_rows(rig: &TestRig) -> Vec<serde_json::Value> {
    let path = rig
        .home
        .path()
        .join(".intendant")
        .join("agenda")
        .join("occurrences.jsonl");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The journal's state sequence for one item's occurrences. Recovery
/// `unknown` rows carry an empty `item_id` (the journal row retains only
/// the occurrence id), so membership is by the occurrence-id set the
/// item's attributed rows establish — never by `item_id` alone.
fn journal_states_for_item(rig: &TestRig, item_id: &str) -> Vec<String> {
    let rows = journal_rows(rig);
    let occurrence_ids: std::collections::HashSet<&str> = rows
        .iter()
        .filter(|row| row["item_id"] == item_id)
        .filter_map(|row| row["occurrence_id"].as_str())
        .collect();
    rows.iter()
        .filter(|row| {
            row["occurrence_id"]
                .as_str()
                .is_some_and(|occ| occurrence_ids.contains(occ))
        })
        .filter_map(|row| row["state"].as_str().map(str::to_string))
        .collect()
}

/// Schedule + approve a one-shot manifest on a fresh item through owner
/// ctl against `port`, due at `fire_at_ms`. Returns the item id.
async fn approve_manifest_at(rig: &TestRig, port: u16, fire_at_ms: u64, title: &str) -> String {
    let added = ctl_on_rig(rig, port, &["--json", "agenda", "add", title, "--task"]).await;
    assert!(added.status.success(), "{}", text_of(&added));
    let item_id = minted_item_id(&added);
    let scheduled = ctl_on_rig(
        rig,
        port,
        &[
            "agenda",
            "schedule",
            &item_id[..10],
            "--goal",
            "handover rig follow-through",
            "--at",
            &fire_at_ms.to_string(),
        ],
    )
    .await;
    assert!(scheduled.status.success(), "{}", text_of(&scheduled));
    // Review-then-bind: approval requires echoing the exact digest the
    // proposal minted (digestless `approve` only prints the manifest).
    let listed = ctl_on_rig(rig, port, &["--json", "agenda", "list", "--all"]).await;
    assert!(listed.status.success(), "{}", text_of(&listed));
    let listed_json = stdout_json(&listed);
    let items = listed_json
        .get("items")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .or_else(|| listed_json.as_array().cloned())
        .expect("agenda list items");
    let digest = items
        .iter()
        .find(|item| item["id"] == item_id.as_str())
        .and_then(|item| item.pointer("/effects/0/digest"))
        .and_then(serde_json::Value::as_str)
        .expect("scheduled effect digest")
        .to_string();
    let approved = ctl_on_rig(
        rig,
        port,
        &["agenda", "approve", &item_id[..10], "--digest", &digest],
    )
    .await;
    assert!(approved.status.success(), "{}", text_of(&approved));
    item_id
}

/// A mock script whose scheduled-session profile parks on `barrier` (the
/// provider's race-free file barrier) before signalling done — the
/// cross-platform way to hold an occurrence in `started` while the test
/// acts. `None` = complete immediately.
fn handover_script(barrier: Option<&std::path::Path>) -> serde_json::Value {
    let mut steps = Vec::new();
    if let Some(barrier) = barrier {
        steps.push(serde_json::json!({
            "content": "Working until released.",
            "wait_for_file": barrier,
        }));
    }
    steps.push(serde_json::json!({
        "content": "All work finished.",
        "tool_calls": [{ "name": "signal_done",
                         "arguments": { "message": "handover fire complete" } }]
    }));
    serde_json::json!({
        "profiles": [
            { "match": "handover rig follow-through", "steps": steps },
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    })
}

/// Intake §4 rig pin: a due, owner-approved manifest under TWO live
/// co-homed daemons fires EXACTLY once, and every journal row is stamped
/// by the lease holder's boot. The secondary is provably alive (it
/// answers agenda ops) yet never plans.
#[tokio::test]
async fn due_manifest_fires_exactly_once_across_two_live_daemons() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon_a = spawn_daemon(&client, &handover_script(None)).await;
    let daemon_b = spawn_co_daemon(&client, &daemon_a.rig, "daemon-b.log", &[], &[]).await;

    // A booted first: it holds the lease; B runs secondary.
    let sidecar = lease_sidecar(&daemon_a.rig).expect("holder wrote the sidecar");
    let holder_boot = sidecar["boot_id"].as_str().expect("boot id").to_string();

    // The due manifest, minted through A; a nudge op through B proves B
    // is live and writing the same ledger while never firing.
    let fire_at = now_epoch_ms() + 4_000;
    let item_id =
        approve_manifest_at(&daemon_a.rig, daemon_a.port, fire_at, "exactly-once-item").await;
    let nudge = ctl_on_rig(
        &daemon_a.rig,
        daemon_b.port,
        &["agenda", "add", "secondary-is-alive-nudge", "--note"],
    )
    .await;
    assert!(nudge.status.success(), "{}", text_of(&nudge));

    // The outcome writes back through the standard lane on the holder.
    let client_a = daemon_a.authed_client();
    let port_a = daemon_a.port;
    poll_until(
        "the exactly-once outcome write-back",
        RUN_TIMEOUT,
        || async {
            let agenda =
                http_get_json(&client_a, &format!("http://127.0.0.1:{port_a}/api/agenda")).await?;
            let item = agenda
                .get("items")?
                .as_array()?
                .iter()
                .find(|item| item["id"] == item_id.as_str())?
                .clone();
            (item.pointer("/effects/0/last_run/state")? == "completed").then_some(())
        },
        || {
            format!(
                "--- journal ---\n{:?}\n--- daemon A tail ---\n{}",
                journal_rows(&daemon_a.rig),
                daemon_a.log_tail()
            )
        },
    )
    .await;

    // Exactly one prepared→started→completed arc, all rows stamped by
    // the holder's boot — the secondary wrote nothing.
    assert_eq!(
        journal_states_for_item(&daemon_a.rig, &item_id),
        vec!["prepared", "started", "completed"],
        "one clean arc under two live daemons:\n{:?}",
        journal_rows(&daemon_a.rig)
    );
    for row in journal_rows(&daemon_a.rig)
        .iter()
        .filter(|row| row["item_id"] == item_id.as_str())
    {
        assert_eq!(
            row["boot_id"].as_str(),
            Some(holder_boot.as_str()),
            "every row stamped by the lease holder:\n{row}"
        );
    }
    drop(daemon_b);
}

/// Intake §4 rig pin: kill -9 the holder → the secondary poll-acquires
/// (generation bumps in the shared sidecar) and the dead generation's
/// in-flight row fail-closes `unknown` without any daemon restart.
#[tokio::test]
async fn holder_crash_secondary_poll_acquires_and_resolves_dead_rows() {
    let rig = TestRig::new();
    // A barrier file the test never creates: the holder's fired session
    // parks in `started` (the provider's bounded 30s barrier outlives
    // the few seconds until the kill).
    let barrier = rig.home.path().join("never-released");
    let script = handover_script(Some(&barrier));
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let mut daemon_a = spawn_daemon_on_rig(&client, rig, &script, false).await;
    let daemon_b = spawn_co_daemon(
        &client,
        &daemon_a.rig,
        "daemon-b.log",
        &[("INTENDANT_LEASE_POLL_MS", "500")],
        &[],
    )
    .await;
    let first_generation = lease_sidecar(&daemon_a.rig).expect("holder sidecar")["generation"]
        .as_u64()
        .expect("generation");

    // Fire the parked session on A and wait for its `started` row.
    let item_id = approve_manifest_at(
        &daemon_a.rig,
        daemon_a.port,
        now_epoch_ms() + 1_500,
        "crash-recovery-item",
    )
    .await;
    poll_until(
        "the holder's in-flight started row",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_id)
                .contains(&"started".to_string())
                .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;

    // SIGKILL the holder: the OS frees its lease flock and presence lock.
    daemon_a.child.start_kill().expect("kill -9 the holder");
    let _ = daemon_a.child.wait().await;

    // The secondary converges: fresh holder, bumped generation…
    poll_until(
        "the secondary's poll-acquire",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["generation"].as_u64()? > first_generation).then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;
    // …and the dead generation's row fail-closes without any restart.
    poll_until(
        "the dead holder's row resolving unknown",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_id)
                .contains(&"unknown".to_string())
                .then_some(())
        },
        || format!("journal: {:?}", journal_rows(&daemon_a.rig)),
    )
    .await;
    drop(daemon_b);
}

/// THE §2.2 regression pin: a second daemon booting while the holder's
/// scheduled session RUNS must spare the live row — the session then
/// completes on the holder and its `completed` terminal stands; no
/// `unknown` is ever written over it. (Pre-HS2, the booting daemon
/// marked every started-without-terminal row unknown and polluted the
/// item — the burn class that commissioned this track.)
#[tokio::test]
async fn handover_boot_spares_live_scheduled_session_and_completed_stands() {
    let rig = TestRig::new();
    let barrier = rig.home.path().join("release-the-session");
    let script = handover_script(Some(&barrier));
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon_a = spawn_daemon_on_rig(&client, rig, &script, false).await;

    // Fire on the holder and hold the session in-flight on the barrier.
    let item_id = approve_manifest_at(
        &daemon_a.rig,
        daemon_a.port,
        now_epoch_ms() + 1_500,
        "spare-live-row-item",
    )
    .await;
    poll_until(
        "the in-flight started row",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_id)
                .contains(&"started".to_string())
                .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;

    // A second daemon boots MID-SESSION: its boot recovery runs against
    // the shared journal and must spare the live generation's row.
    let daemon_b = spawn_co_daemon(&client, &daemon_a.rig, "daemon-b.log", &[], &[]).await;
    assert!(
        !journal_states_for_item(&daemon_a.rig, &item_id).contains(&"unknown".to_string()),
        "the co-booting daemon must not clobber a live session's row:\n{:?}",
        journal_rows(&daemon_a.rig)
    );

    // Release the barrier; the session completes ON THE HOLDER and the
    // terminal stands.
    std::fs::write(&barrier, b"go").expect("release the barrier");
    let client_a = daemon_a.authed_client();
    let port_a = daemon_a.port;
    poll_until(
        "the spared session's completed write-back",
        RUN_TIMEOUT,
        || async {
            let agenda =
                http_get_json(&client_a, &format!("http://127.0.0.1:{port_a}/api/agenda")).await?;
            let item = agenda
                .get("items")?
                .as_array()?
                .iter()
                .find(|item| item["id"] == item_id.as_str())?
                .clone();
            (item.pointer("/effects/0/last_run/state")? == "completed").then_some(())
        },
        || {
            format!(
                "--- journal ---\n{:?}\n--- A tail ---\n{}",
                journal_rows(&daemon_a.rig),
                daemon_a.log_tail()
            )
        },
    )
    .await;
    assert_eq!(
        journal_states_for_item(&daemon_a.rig, &item_id),
        vec!["prepared", "started", "completed"],
        "the completed terminal stands; no unknown was ever written:\n{:?}",
        journal_rows(&daemon_a.rig)
    );
    drop(daemon_b);
}

/// Track HS3, end to end (the conformance names `drainer_exits_at_last_
/// session_end` + `takeover_request_drains_then_transfers_flock`'s rig
/// twin + the HS2 ruling's N4 leg): a successor boots with `--takeover`
/// while the holder's scheduled session RUNS. The holder drains — lease
/// transfers, its live session is SPARED by the new holder (no `unknown`
/// ever), session-creating work refuses with `daemon_draining` — the
/// released session completes ON the drainer, and the drained daemon
/// EXITS on its own after that last session ends. The successor carries
/// on as the active daemon.
#[tokio::test]
async fn drainer_exits_at_last_session_end() {
    let rig = TestRig::new();
    let barrier = rig.home.path().join("release-the-drain-session");
    let script = handover_script(Some(&barrier));
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let mut daemon_a = spawn_daemon_on_rig(&client, rig, &script, false).await;
    let holder_boot = lease_sidecar(&daemon_a.rig).expect("holder sidecar")["boot_id"]
        .as_str()
        .expect("boot id")
        .to_string();

    // The holder fires a session and parks it on the barrier.
    let item_id = approve_manifest_at(
        &daemon_a.rig,
        daemon_a.port,
        now_epoch_ms() + 1_500,
        "drain-exit-item",
    )
    .await;
    poll_until(
        "the holder's in-flight started row",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_id)
                .contains(&"started".to_string())
                .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;

    // The successor: boots co-homed with --takeover.
    let daemon_b = spawn_co_daemon(
        &client,
        &daemon_a.rig,
        "daemon-b.log",
        &[("INTENDANT_LEASE_POLL_MS", "500")],
        &["--takeover"],
    )
    .await;
    poll_until(
        "the lease transferring to the successor",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["boot_id"] != holder_boot.as_str() && sidecar["state"] == "active")
                .then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;

    // HS5 (the HS4 ruling's N2 recommendation): on the durable-default
    // OS the Memory plane rides the same handover — the drainer's
    // drain-entry hook freed plane.lock BEFORE the lease flock, so the
    // successor's role watch opens the SAME plane within its poll
    // cadence. Other platforms run ephemeral by policy and skip this.
    #[cfg(target_os = "macos")]
    poll_until(
        "the successor opening the durable memory plane",
        RUN_TIMEOUT,
        || async {
            // The OPEN line exactly ("durable plane <id> at <dir>") —
            // the unavailable→ephemeral failure line shares the prefix,
            // so a genuine store failure must not false-pass (HS5-N2).
            std::fs::read_to_string(daemon_a.rig.home.path().join("daemon-b.log"))
                .unwrap_or_default()
                .lines()
                .any(|line| {
                    line.contains("[memory] durable plane")
                        && line.contains(" at ")
                        && !line.contains("unavailable")
                })
                .then_some(())
        },
        || {
            std::fs::read_to_string(daemon_a.rig.home.path().join("daemon-b.log"))
                .map(|log| tail(&log, 2000))
                .unwrap_or_default()
        },
    )
    .await;

    // The drainer's presence records the drain; its live session is
    // SPARED by the new holder (N4: the drainer's in-flight rows carry a
    // LIVE boot id — no unknown, ever).
    let presence_path = daemon_a
        .rig
        .home
        .path()
        .join(".intendant")
        .join("daemons")
        .join(format!("{holder_boot}.json"));
    poll_until(
        "the drainer's presence flipping to draining",
        RUN_TIMEOUT,
        || async {
            let presence: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&presence_path).ok()?).ok()?;
            (presence["state"] == "draining").then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;
    // Drain-holdout honesty: the drainer NAMES its wait set — the
    // running session rides the presence record (the successor-side
    // banner's only channel) as a holdout row with its phase, beside
    // the count. A silent "draining" with no named holdouts is the
    // 40-minute-mystery class this exists to kill.
    poll_until(
        "the drainer's presence naming its holdout row",
        RUN_TIMEOUT,
        || async {
            let presence: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&presence_path).ok()?).ok()?;
            let rows = presence.get("holdouts")?.as_array()?;
            (presence["session_count"] == 1
                && rows.len() == 1
                && rows[0]["session_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
                && rows[0]["phase"]
                    .as_str()
                    .is_some_and(|phase| phase != "done"))
            .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;
    assert!(
        !journal_states_for_item(&daemon_a.rig, &item_id).contains(&"unknown".to_string()),
        "the new holder must spare the draining daemon's live session:\n{:?}",
        journal_rows(&daemon_a.rig)
    );

    // Session-creating work refuses on the drainer with the structured
    // pointer (the agenda immediacy verb rides the same drain state).
    let refused = ctl_on_rig(
        &daemon_a.rig,
        daemon_a.port,
        &["--json", "agenda", "add", "refused-on-drainer", "--task"],
    )
    .await;
    assert!(
        refused.status.success(),
        "ordinary agenda writes still serve while draining: {}",
        text_of(&refused)
    );
    let refused_item_id = minted_item_id(&refused);
    let start_refused = ctl_on_rig(
        &daemon_a.rig,
        daemon_a.port,
        &["agenda", "start", &refused_item_id[..10]],
    )
    .await;
    let start_text = text_of(&start_refused);
    assert!(
        !start_refused.status.success() && start_text.contains("daemon_draining"),
        "start_now must refuse on the drainer with the structured error: {start_text}"
    );

    // Release the barrier: the session completes ON the drainer…
    std::fs::write(&barrier, b"go").expect("release the barrier");
    poll_until(
        "the drained session's completed row",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_id)
                .contains(&"completed".to_string())
                .then_some(())
        },
        || {
            format!(
                "--- journal ---\n{:?}\n--- A tail ---\n{}",
                journal_rows(&daemon_a.rig),
                daemon_a.log_tail()
            )
        },
    )
    .await;

    // …and the drainer EXITS on its own — no kill, no signal.
    let exited = tokio::time::timeout(Duration::from_secs(60), daemon_a.child.wait())
        .await
        .expect("the drained daemon must exit after its last session ends")
        .expect("collect drainer exit status");
    assert!(
        exited.success(),
        "graceful drain exit, not a crash: {exited:?}\n{}",
        daemon_a.log_tail()
    );
    let states = journal_states_for_item(&daemon_a.rig, &item_id);
    assert_eq!(
        states,
        vec!["prepared", "started", "completed"],
        "the completed terminal stands through the whole handover"
    );
    // The drainer recorded its terminal presence state on the way out.
    let presence: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&presence_path).expect("presence file"))
            .expect("presence json");
    assert_eq!(presence["state"], "exited");

    // The successor's predecessor-exit watch closed the post-drain
    // readopt gap: the drainer's dead presence record (drain lineage,
    // lock free) triggers ONE scoped pass over the released set. In
    // this leg the drained session COMPLETED, so the honest outcome is
    // an empty release ("nothing released mid-work") — but any
    // per-candidate adjudication line equally proves the pass ran; the
    // point pinned here is that the exit is ACTED on, not slept
    // through until the next restart. The armed line proves the watch
    // task itself is alive (and names its poll cadence for diagnosis).
    let b_log_path = daemon_a.rig.home.path().join("daemon-b.log");
    poll_until(
        "the successor's predecessor-exit watch arming",
        RUN_TIMEOUT,
        || async {
            std::fs::read_to_string(&b_log_path)
                .unwrap_or_default()
                .contains("predecessor-exit watch armed")
                .then_some(())
        },
        || {
            std::fs::read_to_string(&b_log_path)
                .map(|log| tail(&log, 2000))
                .unwrap_or_default()
        },
    )
    .await;
    poll_until(
        "the successor's scoped pass running at the predecessor's exit",
        RUN_TIMEOUT,
        || async {
            let log = std::fs::read_to_string(&b_log_path).unwrap_or_default();
            (log.contains("nothing released mid-work")
                || log.contains("released when draining daemon")
                || log.contains("[readopt] leaving"))
            .then_some(())
        },
        || {
            std::fs::read_to_string(&b_log_path)
                .map(|log| tail(&log, 2000))
                .unwrap_or_default()
        },
    )
    .await;
    drop(daemon_b);
}

/// Update-abstraction slice 3 (§3 residual R4 + the owner-amended
/// composer lane), acceptance (c)(e)(f), amended by card 01KZ8X8DWK
/// (gate 01KZ8X8DWZ's endorsement): a drainer's parked-for-follow-ups
/// session appears in the SUCCESSOR's catalog wearing `boot.held_by` —
/// the drainer's boot/port, the R-A1 build compare (same binary here,
/// so `same_build`), and the holdout phase — and, since the amendment,
/// era:"current"/ghost:false beside it however old the transcript
/// reads: a provably live hold counts like a live wrapper in the era
/// computation, so the held row is grid-visible (never ghost-folded,
/// never branded safe to close) and the strict era claim is
/// deterministic mid-drain again (#796 had moved it to drain-clear
/// while mid-drain era was a boot-speed accident). The holder-side
/// composer contract then runs end to end as the scripted tab: the
/// sibling token map on the holder names the drainer's OWN admission
/// token, a targeted `start_task` through the drainer's own gateway is
/// SERVED during drain (the gate refuses only session-creating
/// intents), the held session ANSWERS on the drainer (never
/// reattached), and the reply reads back through the successor's
/// served view of shared disk (the Q5 disk-tail posture). After the
/// drainer's last session ends and it exits on its own, the join
/// self-clears, and the sibling lane's refusal constituent is honest
/// and named: the drainer's gateway stops answering — the class the
/// SPA's refusal copy renders.
#[tokio::test]
async fn held_by_rows_ride_the_successor_catalog_and_serve_the_composer_lane() {
    use futures_util::SinkExt;
    let script = serde_json::json!({
        "profiles": [
            { "match": "drain composer target",
              "steps": [
                { "content": "turn one done — parked for follow-ups." },
                { "content": "composer reply delivered through the drain." }
              ] },
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let rig = TestRig::new();
    let mut daemon_a = spawn_daemon_on_rig(&client, rig, &script, false).await;
    let port_a = daemon_a.port;
    let holder_boot = lease_sidecar(&daemon_a.rig).expect("holder sidecar")["boot_id"]
        .as_str()
        .expect("boot id")
        .to_string();

    // The held session: a managed session on A that completes round one
    // and PARKS for follow-ups — alive, so it holds the coming drain.
    let (mut ws_a, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={}",
        port_a,
        rig_loopback_token(&daemon_a.rig, port_a)
    ))
    .await
    .expect("connect drainer websocket");
    let started = ctl(
        &daemon_a,
        &["task", "start", "--task", "drain composer target"],
    )
    .await;
    assert!(started.status.success(), "{}", text_of(&started));
    let session_started = next_matching_ws_event(&mut ws_a, RUN_TIMEOUT, |json| {
        json.get("event").and_then(serde_json::Value::as_str) == Some("session_started")
            && json.get("task").and_then(serde_json::Value::as_str) == Some("drain composer target")
    })
    .await
    .unwrap_or_else(|| panic!("held session never started:\n{}", daemon_a.log_tail()));
    let sid = session_started
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .expect("held session id")
        .to_string();
    next_matching_ws_event(&mut ws_a, RUN_TIMEOUT, |json| {
        json.get("event").and_then(serde_json::Value::as_str) == Some("round_complete")
            && json.get("session_id").and_then(serde_json::Value::as_str) == Some(sid.as_str())
    })
    .await
    .unwrap_or_else(|| panic!("round one never completed:\n{}", daemon_a.log_tail()));

    // The successor boots with --takeover: the lease transfers, A drains.
    let daemon_b = spawn_co_daemon(
        &client,
        &daemon_a.rig,
        "daemon-b.log",
        &[("INTENDANT_LEASE_POLL_MS", "500")],
        &["--takeover"],
    )
    .await;
    let port_b = daemon_b.port;
    poll_until(
        "the lease transferring to the successor",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["boot_id"] != holder_boot.as_str() && sidecar["state"] == "active")
                .then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;

    // (c) The successor's catalog carries the join while the drainer
    // still runs the session: held_by names the drainer, the R-A1
    // compare reads same-build (one binary in the rig) — and the
    // strict era claim RETURNS to this poll (the 01KZ8X8DWK
    // amendment): a hold by a provably live drainer counts like a live
    // wrapper in the era computation, so the held row serves
    // current/not-ghost REGARDLESS of the transcript-mtime-vs-
    // successor-registration compare that made pinning "current" here
    // a boot-speed coin toss before the amendment (two merge-queue
    // ejections in one night, mac + windows, 2026-08-05: era sat at
    // "preboot"/ghost=true for the full 180s because the next
    // transcript append — the composer round — is sequenced AFTER this
    // poll; #796 then parked the strict claim at drain-clear).
    // ghost:false is also the acceptance's grid-visibility bit: the
    // dashboard folds ghost rows away and brands them "safe to close"
    // (a real hotswap showed 5 of 22 sessions — the 17 held drainer
    // rows hidden entirely), so a held row must never serve it.
    let mut headers_b = reqwest::header::HeaderMap::new();
    headers_b.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&daemon_a.rig, port_b)
            .parse()
            .expect("token header value"),
    );
    let client_b = reqwest::Client::builder()
        .no_proxy()
        .default_headers(headers_b)
        .build()
        .expect("successor-authed client");
    let held_row = |sessions: &serde_json::Value, sid: &str| -> Option<serde_json::Value> {
        // The plain GET serves a bare row array; the stream lane nests
        // rows under "sessions" — accept both like the catalog's other
        // e2e consumers.
        sessions["sessions"]
            .as_array()
            .or_else(|| sessions.as_array())?
            .iter()
            .find(|row| row["session_id"] == sid)
            .cloned()
    };
    let drainer_presence_path = daemon_a
        .rig
        .home
        .path()
        .join(".intendant")
        .join("daemons")
        .join(format!("{holder_boot}.json"));
    let transcript_path = daemon_a
        .rig
        .home
        .path()
        .join(".intendant")
        .join("logs")
        .join(&sid)
        .join("session.jsonl");
    let last_served_row = std::sync::Mutex::new(String::from("(row never served)"));
    poll_until(
        "the successor serving held_by on the drained row",
        RUN_TIMEOUT,
        || async {
            let sessions = http_get_json(
                &client_b,
                &format!("http://127.0.0.1:{port_b}/api/sessions"),
            )
            .await?;
            let row = held_row(&sessions, &sid)?;
            *last_served_row.lock().unwrap() = row.to_string();
            let held = row.pointer("/boot/held_by")?;
            (held["boot_id"] == holder_boot.as_str()
                && held["port"] == port_a
                && held["same_build"] == true
                && held["phase"]
                    .as_str()
                    .is_some_and(|phase| !phase.is_empty())
                && row["boot"]["live_wrapper"] == false
                && row["boot"]["era"] == "current"
                && row["boot"]["ghost"] == false)
                .then_some(())
        },
        || {
            // The era inputs, spelled out: a held row is current by the
            // provably live hold (the 01KZ8X8DWK amendment); without a
            // hold, era reads "current" iff the transcript mtime (secs)
            // is >= the successor's presence-registration instant (its
            // record's updated_ms / 1000).
            let transcript_mtime_secs = std::fs::metadata(&transcript_path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let successor_presence = lease_sidecar(&daemon_a.rig)
                .and_then(|sidecar| {
                    let boot = sidecar["boot_id"].as_str()?.to_string();
                    std::fs::read_to_string(
                        daemon_a
                            .rig
                            .home
                            .path()
                            .join(".intendant")
                            .join("daemons")
                            .join(format!("{boot}.json")),
                    )
                    .ok()
                })
                .unwrap_or_default();
            format!(
                "--- drainer presence record ---\n{}\n\
                 --- successor presence record ---\n{}\n\
                 --- transcript mtime secs (era watershed compare) ---\n{}\n\
                 --- last served row ---\n{}\n--- A tail ---\n{}",
                std::fs::read_to_string(&drainer_presence_path).unwrap_or_default(),
                successor_presence,
                transcript_mtime_secs,
                last_served_row.lock().unwrap(),
                daemon_a.log_tail()
            )
        },
    )
    .await;

    // (e) The composer contract, as the scripted tab: the sibling token
    // map on the HOLDER names the drainer's OWN admission token…
    let tokens = http_get_json(
        &client_b,
        &format!("http://127.0.0.1:{port_b}/api/local-daemons/tokens"),
    )
    .await
    .expect("sibling token map");
    let drainer_token = tokens["instances"]
        .as_array()
        .expect("token map instances")
        .iter()
        .find(|inst| inst["port"] == port_a)
        .and_then(|inst| inst["token"].as_str())
        .expect("the drainer's instance rides the map")
        .to_string();
    assert_eq!(
        drainer_token,
        rig_loopback_token(&daemon_a.rig, port_a),
        "the map serves the drainer's own admission token"
    );

    // …and a targeted start_task through the drainer's own gateway is
    // SERVED mid-drain — the drain gate refuses only session-creating
    // intents. The send is exactly the dashboard lane's frame.
    let (mut ws_tab, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port_a}/ws?token={drainer_token}"
    ))
    .await
    .expect("the map token admits the drainer's gateway");
    ws_tab
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "start_task",
                "task": "composer follow-up through the drain",
                "session_id": sid,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send the composer follow-up");

    // The held session answers ON the drainer (round two, no reattach)…
    next_matching_ws_event(&mut ws_a, RUN_TIMEOUT, |json| {
        json.get("event").and_then(serde_json::Value::as_str) == Some("round_complete")
            && json.get("session_id").and_then(serde_json::Value::as_str) == Some(sid.as_str())
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "the composer follow-up never ran on the drainer:\n{}",
            daemon_a.log_tail()
        )
    });

    // …and the reply reads back through the SUCCESSOR's served view of
    // shared disk (Q5's disk-tail posture — the holder dashboard shows
    // the answer without any cross-daemon proxying).
    poll_until(
        "the reply landing in the successor-served transcript",
        RUN_TIMEOUT,
        || async {
            let detail = http_get_json(
                &client_b,
                &format!("http://127.0.0.1:{port_b}/api/session/{sid}"),
            )
            .await?;
            serde_json::to_string(&detail)
                .ok()?
                .contains("composer reply delivered through the drain")
                .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;

    // The held session ends through the drainer's own lane (stop is not
    // session-creating), the drain completes, and the drainer exits on
    // its own.
    ws_tab
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "stop_session",
                "session_id": sid,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send stop_session to the drainer");
    let exited = tokio::time::timeout(Duration::from_secs(60), daemon_a.child.wait())
        .await
        .expect("the drained daemon must exit after its last session ends")
        .expect("collect drainer exit status");
    assert!(
        exited.success(),
        "graceful drain exit, not a crash: {exited:?}\n{}",
        daemon_a.log_tail()
    );

    // The join self-clears: the drainer's boot lock freed, `live` reads
    // false, and the successor's rows drop held_by. The strict era
    // claim stays pinned here WITHOUT the hold carrying it: round two
    // appended to the transcript within the successor's boot, so the
    // served boot block must read current/not-ghost on transcript
    // arithmetic alone — and requiring the block also keeps "held_by
    // cleared" distinct from "boot block momentarily omitted" (the
    // joins resolve per build; an unpublished registry omits the block
    // entirely).
    poll_until(
        "held_by clearing after the drainer exits",
        RUN_TIMEOUT,
        || async {
            let sessions = http_get_json(
                &client_b,
                &format!("http://127.0.0.1:{port_b}/api/sessions"),
            )
            .await?;
            let row = held_row(&sessions, &sid)?;
            (row.pointer("/boot/held_by").is_none()
                && row["boot"]["era"] == "current"
                && row["boot"]["ghost"] == false)
                .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;

    // (f) The refusal constituent the SPA's named copy renders: the
    // drainer's gateway no longer answers (its stale token file may
    // keep the map row — as-found-on-disk semantics — but the port
    // refusing is the truth the honest refusal names).
    let refused = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port_a}/ws?token={drainer_token}"
    ))
    .await;
    assert!(
        refused.is_err(),
        "the exited drainer's gateway must not answer the composer lane"
    );
    drop(daemon_b);
}

/// Card 01KZD84XEC (the 17-of-22 night's tail): a takeover from a
/// drainer holding MORE sessions than the presence holdout cap (16).
/// The presence record deliberately keeps the cap — it crosses the
/// handover wire — so the successor derives the rest from the DRAINER'S
/// OWN uncapped wait set through the sibling doorway (loopback + the
/// drainer's admission token, `GET /api/daemon/handover`). Pins:
/// - every draining sibling session appears in the successor catalog
///   regardless of count — all 18 rows serve `boot.held_by` +
///   era:"current"/ghost:false, the two beyond-cap rows included (the
///   #812 never-ghost fix extended past the cap);
/// - the successor's served handover status names all 18 holdouts on
///   the drainer's daemons entry (the banner list's source) while
///   `session_count` stays the untouched full truth;
/// - the on-disk presence record still itemizes only the cap (it never
///   grows);
/// - the claim self-clears with the drainer's death: floor and fetched
///   rows alike drop the instant the boot lock frees — the beyond-cap
///   row loses held_by with no wrapper behind it, and a dead sibling's
///   cached rows never resurrect the claim (the strict never-suppress-
///   ghost direction is unit-pinned where fixture mtimes are
///   controlled; here the drain-entry transcript notice honestly lands
///   inside the successor's era).
/// The 18 sessions are deliberately CHEAP (the e2e footprint law): one
/// scripted mock turn each, then parked idle for follow-ups — an idle
/// session holds the drain, needs no barrier or timer, and its store is
/// a few hundred bytes of transcript.
#[tokio::test]
async fn drain_map_widens_past_presence_cap_on_the_successor() {
    const PRESENCE_CAP: usize = 16; // handover::presence::PRESENCE_HOLDOUT_ROWS_CAP
    const FULL: usize = PRESENCE_CAP + 2;
    let script = serde_json::json!({
        "profiles": [
            { "match": "bulk hold",
              "steps": [
                { "content": "turn one done — parked for follow-ups." }
              ] },
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "").expect("project marker");
    rig.write_script(&script);
    // The drainer boots first (a free lease makes it the holder), with
    // the resident bound raised explicitly: the default is RAM-derived
    // (one per GiB — 16 on a 16 GiB box), which would capacity-queue the
    // sessions past the cap and starve the fixture on exactly the boxes
    // it must run on. The env override reads no host state.
    let mut daemon_a = spawn_co_daemon(
        &client,
        &rig,
        "daemon-a.log",
        &[("INTENDANT_CAPACITY_MAX_RESIDENT", "64")],
        &[],
    )
    .await;
    let port_a = daemon_a.port;
    let a_log = || {
        std::fs::read_to_string(rig.home.path().join("daemon-a.log"))
            .map(|log| tail(&log, 3000))
            .unwrap_or_default()
    };
    let holder_boot = lease_sidecar(&rig).expect("holder sidecar")["boot_id"]
        .as_str()
        .expect("boot id")
        .to_string();

    // 18 cheap held sessions: each does one mock turn and parks idle —
    // alive, so each holds the coming drain. Every profile instance is
    // per-session (provider selection constructs one per loop), so one
    // "bulk hold" profile serves them all.
    let (mut ws_a, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={}",
        port_a,
        rig_loopback_token(&rig, port_a)
    ))
    .await
    .expect("connect drainer websocket");
    for n in 0..FULL {
        let task = format!("bulk hold {n:02}");
        let started = ctl_on_rig(&rig, port_a, &["task", "start", "--task", &task]).await;
        assert!(started.status.success(), "{}", text_of(&started));
    }
    let mut held_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut completed: std::collections::HashSet<String> = std::collections::HashSet::new();
    while held_ids.len() < FULL || completed.len() < FULL {
        let event = next_matching_ws_event(&mut ws_a, RUN_TIMEOUT, |json| {
            matches!(
                json.get("event").and_then(serde_json::Value::as_str),
                Some("session_started") | Some("round_complete")
            )
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "held sessions never settled ({} started, {} completed):\n{}",
                held_ids.len(),
                completed.len(),
                a_log()
            )
        });
        let Some(sid) = event.get("session_id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        match event.get("event").and_then(serde_json::Value::as_str) {
            Some("session_started")
                if event
                    .get("task")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|task| task.starts_with("bulk hold")) =>
            {
                held_ids.insert(sid.to_string());
            }
            Some("round_complete") if held_ids.contains(sid) => {
                completed.insert(sid.to_string());
            }
            _ => {}
        }
    }

    // The successor boots with --takeover: the lease transfers, A drains.
    let daemon_b = spawn_co_daemon(
        &client,
        &rig,
        "daemon-b.log",
        &[("INTENDANT_LEASE_POLL_MS", "500")],
        &["--takeover"],
    )
    .await;
    let port_b = daemon_b.port;
    poll_until(
        "the lease transferring to the successor",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&rig)?;
            (sidecar["boot_id"] != holder_boot.as_str() && sidecar["state"] == "active")
                .then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&rig)),
    )
    .await;

    // The drainer's presence record: draining, the FULL count, and
    // exactly the capped rows — the record never grows past the cap.
    let drainer_presence_path = rig
        .home
        .path()
        .join(".intendant")
        .join("daemons")
        .join(format!("{holder_boot}.json"));
    let read_presence = || -> Option<serde_json::Value> {
        serde_json::from_slice(&std::fs::read(&drainer_presence_path).ok()?).ok()
    };
    poll_until(
        "the drainer's presence reporting the full drain wait set",
        RUN_TIMEOUT,
        || async {
            let presence = read_presence()?;
            (presence["state"] == "draining"
                && presence["session_count"] == FULL as u64
                && presence["holdouts"].as_array().map(Vec::len) == Some(PRESENCE_CAP))
            .then_some(())
        },
        || {
            format!(
                "--- drainer presence record ---\n{}\n--- A tail ---\n{}",
                std::fs::read_to_string(&drainer_presence_path).unwrap_or_default(),
                a_log()
            )
        },
    )
    .await;
    let floor_ids: std::collections::HashSet<String> = read_presence()
        .and_then(|presence| {
            Some(
                presence["holdouts"]
                    .as_array()?
                    .iter()
                    .filter_map(|row| row["session_id"].as_str().map(str::to_string))
                    .collect(),
            )
        })
        .expect("itemized floor rows");
    let beyond_cap: Vec<String> = held_ids.difference(&floor_ids).cloned().collect();
    assert_eq!(
        beyond_cap.len(),
        FULL - PRESENCE_CAP,
        "the cap hid exactly the beyond-cap sessions"
    );

    // Pin 1 — the successor catalog: EVERY held session serves the
    // held_by claim with era current / ghost false, the beyond-cap rows
    // included. Until the doorway fetch lands the successor legitimately
    // serves only the 16 floor rows (the fast-path hint) — the poll
    // crosses exactly when the fetched wait set widens the map.
    let mut headers_b = reqwest::header::HeaderMap::new();
    headers_b.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, port_b)
            .parse()
            .expect("token header value"),
    );
    let client_b = reqwest::Client::builder()
        .no_proxy()
        .default_headers(headers_b)
        .build()
        .expect("successor-authed client");
    let row_of = |sessions: &serde_json::Value, sid: &str| -> Option<serde_json::Value> {
        sessions["sessions"]
            .as_array()
            .or_else(|| sessions.as_array())?
            .iter()
            .find(|row| row["session_id"] == sid)
            .cloned()
    };
    let last_diag = std::sync::Mutex::new(String::from("(no row served yet)"));
    poll_until(
        "the successor serving held_by on every row past the cap",
        RUN_TIMEOUT,
        || async {
            let sessions = http_get_json(
                &client_b,
                &format!("http://127.0.0.1:{port_b}/api/sessions"),
            )
            .await?;
            for sid in &held_ids {
                let Some(row) = row_of(&sessions, sid) else {
                    *last_diag.lock().unwrap() = format!("row {sid} missing from the catalog");
                    return None;
                };
                let held = row.pointer("/boot/held_by").cloned().unwrap_or_default();
                if held["boot_id"] != holder_boot.as_str()
                    || row["boot"]["ghost"] != false
                    || row["boot"]["era"] != "current"
                {
                    *last_diag.lock().unwrap() = format!("row {sid}: {row}");
                    return None;
                }
            }
            Some(())
        },
        || {
            format!(
                "--- last failing row ---\n{}\n--- drainer presence ---\n{}\n--- A tail ---\n{}",
                last_diag.lock().unwrap(),
                std::fs::read_to_string(&drainer_presence_path).unwrap_or_default(),
                a_log()
            )
        },
    )
    .await;

    // Pin 2 — the successor's served handover status (the banner list's
    // source): the drainer's daemons entry names all 18 holdouts while
    // session_count stays the full truth beside them.
    poll_until(
        "the successor's handover status widening the drainer's rows",
        RUN_TIMEOUT,
        || async {
            let status = http_get_json(
                &client_b,
                &format!("http://127.0.0.1:{port_b}/api/daemon/handover"),
            )
            .await?;
            let entry = status["daemons"]
                .as_array()?
                .iter()
                .find(|daemon| daemon["boot_id"] == holder_boot.as_str())
                .cloned()?;
            (entry["live"] == true
                && entry["session_count"] == FULL as u64
                && entry["holdouts"].as_array().map(Vec::len) == Some(FULL))
            .then_some(())
        },
        || {
            format!(
                "--- drainer presence ---\n{}\n--- A tail ---\n{}",
                std::fs::read_to_string(&drainer_presence_path).unwrap_or_default(),
                a_log()
            )
        },
    )
    .await;

    // Pin 3 — the record itself still itemizes only the cap: the
    // widening is a served join, never presence growth.
    assert_eq!(
        read_presence().expect("drainer presence")["holdouts"]
            .as_array()
            .map(Vec::len),
        Some(PRESENCE_CAP),
        "the on-disk presence record never grows past the cap"
    );

    // Pin 4 — self-clear: kill the drainer. Its boot lock frees, the
    // serve-time liveness gate fails, and the cached doorway rows are
    // inert — the beyond-cap row loses the held_by claim entirely, and
    // no wrapper stands behind it (idle released sessions are
    // adjudicated left-dead, never readopted). The row then reads by
    // the ordinary transcript arithmetic — here "current", HONESTLY:
    // the drain-entry bus notice appended to every held transcript
    // during the takeover, inside the successor's era (the strict
    // dead-claim-never-suppresses-ghost direction is unit-pinned in
    // grid_envelope, where fixture mtimes really predate the
    // watershed).
    daemon_a._child.kill().await.expect("kill the drainer");
    let dead_probe = beyond_cap[0].clone();
    let last_dead_row = std::sync::Mutex::new(String::from("(row never served)"));
    poll_until(
        "the dead drainer's claim clearing from the successor catalog",
        RUN_TIMEOUT,
        || async {
            let sessions = http_get_json(
                &client_b,
                &format!("http://127.0.0.1:{port_b}/api/sessions"),
            )
            .await?;
            let row = row_of(&sessions, &dead_probe)?;
            *last_dead_row.lock().unwrap() = row.to_string();
            (row.pointer("/boot/held_by").is_none() && row["boot"]["live_wrapper"] == false)
                .then_some(())
        },
        || {
            format!(
                "--- drainer boot lock held (test-side probe) ---\n{}\n\
                 --- last served row ({dead_probe}) ---\n{}\n\
                 --- drainer presence ---\n{}\n--- B tail ---\n{}",
                boot_lock_is_held(&rig, &holder_boot),
                last_dead_row.lock().unwrap(),
                std::fs::read_to_string(&drainer_presence_path).unwrap_or_default(),
                std::fs::read_to_string(rig.home.path().join("daemon-b.log"))
                    .map(|log| tail(&log, 3000))
                    .unwrap_or_default(),
            )
        },
    )
    .await;
    drop(daemon_b);
}

/// A mock script whose scheduled-session profile parks mid-turn on a
/// long provider delay — the holdout that keeps each drainer in the
/// three-daemon chain below alive (and draining) for the whole
/// choreography. The 30s file-barrier bound is too tight for two
/// takeovers plus a third boot on a slow runner, so the park is a
/// plain delay; the sessions never complete inside the test and
/// teardown kills the daemons.
fn chain_park_script() -> serde_json::Value {
    serde_json::json!({
        "profiles": [
            { "match": "handover rig follow-through",
              "steps": [
                { "content": "Working until the test ends.", "delay_ms": 600_000 },
                { "content": "All work finished.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "handover fire complete" } }] }
              ] },
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    })
}

/// The §5.1 live-holder resolution rule exactly as the dashboard's
/// `resolveLiveHolder` applies it to a served handover payload: the
/// sidecar target iff its daemons entry is live and neither draining
/// nor exited; else the first live non-draining sibling; else none.
/// (The SPA's on-disk-build preference needs no twin here — the rig
/// runs one binary, so every candidate matches.)
fn resolve_live_holder_port(body: &serde_json::Value) -> Option<u16> {
    let daemons = body["daemons"].as_array().cloned().unwrap_or_default();
    let self_boot = body["boot_id"].as_str().unwrap_or_default();
    let eligible = |d: &serde_json::Value| {
        d["live"] == true
            && d["boot_id"].as_str().is_some_and(|boot| boot != self_boot)
            && d["state"] != "draining"
            && d["state"] != "exited"
    };
    let port_of = |d: &serde_json::Value| d["port"].as_u64().map(|p| p as u16);
    if let Some(sidecar_boot) = body["sidecar"]["boot_id"].as_str() {
        if sidecar_boot != self_boot {
            if let Some(entry) = daemons.iter().find(|d| d["boot_id"] == sidecar_boot) {
                if eligible(entry) {
                    return port_of(entry);
                }
            }
        }
    }
    daemons.iter().find(|d| eligible(d)).and_then(port_of)
}

/// Update-abstraction slice 1, acceptance (b): the three-daemon chain.
/// A drains toward B, then B drains before any C exists — the 6c
/// entry→acquisition window where the shared sidecar names a DRAINING
/// daemon. A's served handover payload must let the §5.1 resolution
/// rule refuse B during that window and reach C once C acquires; the
/// drainer's `/api/local-daemons/tokens` must name the successor's own
/// admission token, and that token must actually admit a doorway-shaped
/// request (the tokened-doorway half). The drainers' refusal pointers
/// (R-D1's server-side mirror) ride the same rule: "pending" during
/// the window, `:C` after.
#[tokio::test]
async fn chained_drain_payload_resolves_only_live_non_draining_holder() {
    let rig = TestRig::new();
    let script = chain_park_script();
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon_a = spawn_daemon_on_rig(&client, rig, &script, false).await;
    let boot_a = lease_sidecar(&daemon_a.rig).expect("holder sidecar")["boot_id"]
        .as_str()
        .expect("boot id")
        .to_string();

    // A fires a session that parks mid-turn: the holdout that keeps A
    // alive (and draining, below) through the whole choreography.
    let item_a = approve_manifest_at(
        &daemon_a.rig,
        daemon_a.port,
        now_epoch_ms() + 1_500,
        "chain-park-a",
    )
    .await;
    poll_until(
        "A's in-flight started row",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_a)
                .contains(&"started".to_string())
                .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;

    // B boots with --takeover: A drains, B acquires.
    let daemon_b = spawn_co_daemon(
        &client,
        &daemon_a.rig,
        "daemon-b.log",
        &[("INTENDANT_LEASE_POLL_MS", "500")],
        &["--takeover"],
    )
    .await;
    poll_until(
        "the lease transferring to B",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["boot_id"] != boot_a.as_str() && sidecar["state"] == "active").then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;
    let boot_b = lease_sidecar(&daemon_a.rig).expect("B sidecar")["boot_id"]
        .as_str()
        .expect("boot id")
        .to_string();

    // B — the holder now — fires its own parked session, so its drain
    // below holds it alive too: a LIVE draining sibling (the intake's
    // 6c shape), not a corpse.
    let item_b = approve_manifest_at(
        &daemon_a.rig,
        daemon_b.port,
        now_epoch_ms() + 1_500,
        "chain-park-b",
    )
    .await;
    poll_until(
        "B's in-flight started row",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_b)
                .contains(&"started".to_string())
                .then_some(())
        },
        || format!("journal: {:?}", journal_rows(&daemon_a.rig)),
    )
    .await;

    // Drain B with no successor running: the 6c window opens — the
    // shared sidecar now names B, DRAINING, and nobody has acquired.
    let takeover = client
        .post(format!(
            "http://127.0.0.1:{}/api/daemon/takeover",
            daemon_b.port
        ))
        .header(
            "x-intendant-loopback-token",
            rig_loopback_token(&daemon_a.rig, daemon_b.port),
        )
        .json(&serde_json::json!({ "requested_by": "chain e2e" }))
        .send()
        .await
        .expect("takeover request reaches B");
    assert!(
        takeover.status().is_success(),
        "drain request on B refused: {}",
        takeover.status()
    );
    poll_until(
        "the sidecar naming B draining",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["boot_id"] == boot_b.as_str() && sidecar["state"] == "draining").then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;

    // A's served payload during the window: the sidecar names a
    // draining daemon, the daemons array carries B live+draining, and
    // the resolution rule refuses it — no doorway into a drain.
    let a_client = daemon_a.authed_client();
    let handover_url = format!("http://127.0.0.1:{}/api/daemon/handover", daemon_a.port);
    let payload = http_get_json(&a_client, &handover_url)
        .await
        .expect("A's handover payload");
    assert_eq!(payload["draining"], true, "{payload}");
    assert_eq!(payload["sidecar"]["boot_id"], boot_b.as_str(), "{payload}");
    assert_eq!(payload["sidecar"]["state"], "draining", "{payload}");
    let b_entry = payload["daemons"]
        .as_array()
        .and_then(|daemons| {
            daemons
                .iter()
                .find(|d| d["boot_id"] == boot_b.as_str())
                .cloned()
        })
        .expect("B's presence entry in A's payload");
    assert_eq!(
        b_entry["live"], true,
        "the window is a LIVE draining sibling: {b_entry}"
    );
    assert_eq!(b_entry["state"], "draining", "{b_entry}");
    assert_eq!(
        resolve_live_holder_port(&payload),
        None,
        "the rule must refuse a draining sidecar target: {payload}"
    );

    // R-D1's server-side mirror, observed end to end: A's refusal
    // pointer says "pending" during the window — never ":B".
    let probe = ctl_on_rig(
        &daemon_a.rig,
        daemon_a.port,
        &["--json", "agenda", "add", "chain-refusal-probe", "--task"],
    )
    .await;
    assert!(probe.status.success(), "{}", text_of(&probe));
    let probe_id = minted_item_id(&probe);
    let refused = ctl_on_rig(
        &daemon_a.rig,
        daemon_a.port,
        &["agenda", "start", &probe_id[..10]],
    )
    .await;
    let refused_text = text_of(&refused);
    assert!(
        !refused.status.success() && refused_text.contains("daemon_draining"),
        "start_now must refuse on the drainer: {refused_text}"
    );
    assert!(
        refused_text.contains("has not acquired"),
        "the window's refusal says pending, never a draining port: {refused_text}"
    );
    assert!(
        !refused_text.contains(&format!(":{}", daemon_b.port)),
        "the refusal must not point into B's drain: {refused_text}"
    );

    // C boots plain — the lease is already free, so boot-time
    // acquisition takes it.
    let daemon_c = spawn_co_daemon(
        &client,
        &daemon_a.rig,
        "daemon-c.log",
        &[("INTENDANT_LEASE_POLL_MS", "500")],
        &[],
    )
    .await;
    poll_until(
        "C acquiring the lease",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["state"] == "active"
                && sidecar["boot_id"] != boot_a.as_str()
                && sidecar["boot_id"] != boot_b.as_str())
            .then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;

    // A's payload now reaches C through the rule (the sidecar arm:
    // live, non-draining) while B still shows live+draining beside it —
    // the daemons array carries the multi-predecessor truth.
    let payload = http_get_json(&a_client, &handover_url)
        .await
        .expect("A's handover payload after C acquired");
    assert_eq!(
        resolve_live_holder_port(&payload),
        Some(daemon_c.port),
        "the rule reaches C once C acquires: {payload}"
    );
    let b_entry = payload["daemons"]
        .as_array()
        .and_then(|daemons| {
            daemons
                .iter()
                .find(|d| d["boot_id"] == boot_b.as_str())
                .cloned()
        })
        .expect("B's presence entry beside C");
    assert_eq!(b_entry["live"], true, "{b_entry}");
    assert_eq!(b_entry["state"], "draining", "{b_entry}");

    // …and A's refusal pointer follows the healed sidecar to C.
    let redirected = ctl_on_rig(
        &daemon_a.rig,
        daemon_a.port,
        &["agenda", "start", &probe_id[..10]],
    )
    .await;
    let redirected_text = text_of(&redirected);
    assert!(
        !redirected.status.success() && redirected_text.contains(&format!("(:{})", daemon_c.port)),
        "the refusal pointer names C once C acquires: {redirected_text}"
    );

    // The tokened doorway's map: the DRAINER serves the same-home
    // instance map, it names the successor's own admission token, and
    // that token admits a doorway-shaped request (the URL
    // `withSiblingLoopbackToken` builds).
    let tokens = http_get_json(
        &a_client,
        &format!(
            "http://127.0.0.1:{}/api/local-daemons/tokens",
            daemon_a.port
        ),
    )
    .await
    .expect("the drainer serves the token map");
    let c_entry = tokens["instances"]
        .as_array()
        .and_then(|instances| {
            instances
                .iter()
                .find(|inst| inst["port"].as_u64() == Some(u64::from(daemon_c.port)))
                .cloned()
        })
        .expect("the successor appears in the drainer's token map");
    let c_token = c_entry["token"].as_str().unwrap_or_default().to_string();
    assert!(
        !c_token.is_empty(),
        "the successor's entry carries its token: {tokens}"
    );
    assert_eq!(
        c_token,
        rig_loopback_token(&daemon_a.rig, daemon_c.port),
        "the map's token IS the successor's own admission token"
    );
    let doorway = client
        .get(format!(
            "http://127.0.0.1:{}/?token={}",
            daemon_c.port, c_token
        ))
        .send()
        .await
        .expect("doorway request reaches C");
    assert!(
        doorway.status().is_success(),
        "the tokened doorway lands authed on C: {}",
        doorway.status()
    );

    drop(daemon_c);
    drop(daemon_b);
}

/// Update-abstraction slice 2, acceptance (a): the served follow
/// contract, walked exactly as the scripted tab. While A drains with no
/// successor (the entry→acquisition window), A's payload resolves
/// NOBODY, and A's token map — the §2.1(a) pre-fetch — cannot name a
/// successor that has not booted yet (R-A2's resilience floor). Once C
/// boots and acquires, the re-fetched payload resolves :C, the
/// RE-fetched map (the read of record) names C's own admission token,
/// the target origin answers a probe, and the follow URL the watch
/// builds — ?token= plus the route hash; the carry rides the fragment
/// and never reaches the server — lands an authed 200 on C. Both ends
/// of the completion-honesty compare ride the same payloads: each
/// daemon's own presence entry names its build as the git_sha+built_at
/// PAIR (R-A1's substrate).
#[tokio::test]
async fn follow_contract_carries_the_scripted_tab_to_the_successor() {
    let rig = TestRig::new();
    let barrier = rig.home.path().join("follow-barrier");
    let script = handover_script(Some(&barrier));
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let daemon_a = spawn_daemon_on_rig(&client, rig, &script, false).await;
    let boot_a = lease_sidecar(&daemon_a.rig).expect("holder sidecar")["boot_id"]
        .as_str()
        .expect("boot id")
        .to_string();

    // A's holdout: a scheduled session parked on the file barrier keeps
    // A alive — and draining, below — while the tab walks the contract.
    let item_a = approve_manifest_at(
        &daemon_a.rig,
        daemon_a.port,
        now_epoch_ms() + 1_500,
        "follow-park-a",
    )
    .await;
    poll_until(
        "A's in-flight started row",
        RUN_TIMEOUT,
        || async {
            journal_states_for_item(&daemon_a.rig, &item_a)
                .contains(&"started".to_string())
                .then_some(())
        },
        || daemon_a.log_tail(),
    )
    .await;

    // Drain A with no successor running: the window opens.
    let takeover = client
        .post(format!(
            "http://127.0.0.1:{}/api/daemon/takeover",
            daemon_a.port
        ))
        .header(
            "x-intendant-loopback-token",
            rig_loopback_token(&daemon_a.rig, daemon_a.port),
        )
        .json(&serde_json::json!({ "requested_by": "follow e2e" }))
        .send()
        .await
        .expect("takeover request reaches A");
    assert!(
        takeover.status().is_success(),
        "drain request on A refused: {}",
        takeover.status()
    );
    poll_until(
        "the sidecar naming A draining",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["boot_id"] == boot_a.as_str() && sidecar["state"] == "draining").then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;

    // The scripted tab's mid-window reads. The payload: draining, this
    // boot's own presence entry carrying the R-A1 stamp pair (the
    // pre-swap capture the carry ships), and NO resolvable holder.
    let a_client = daemon_a.authed_client();
    let handover_url = format!("http://127.0.0.1:{}/api/daemon/handover", daemon_a.port);
    let payload = http_get_json(&a_client, &handover_url)
        .await
        .expect("A's handover payload");
    assert_eq!(payload["draining"], true, "{payload}");
    let a_entry = payload["daemons"]
        .as_array()
        .and_then(|daemons| {
            daemons
                .iter()
                .find(|d| d["boot_id"] == payload["boot_id"])
                .cloned()
        })
        .expect("A's own presence entry in its payload");
    for stamp in ["git_sha", "built_at"] {
        assert!(
            a_entry["version"][stamp]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "the pre-swap stamp pair rides the drainer's own entry: {a_entry}"
        );
    }
    assert_eq!(
        resolve_live_holder_port(&payload),
        None,
        "nobody resolvable during the window: {payload}"
    );

    // §2.1(a)'s pre-fetch, taken mid-window: a resilience floor that
    // cannot name a successor that has not booted.
    let tokens_url = format!(
        "http://127.0.0.1:{}/api/local-daemons/tokens",
        daemon_a.port
    );
    let prefetch = http_get_json(&a_client, &tokens_url)
        .await
        .expect("the drainer serves the token map mid-window");
    let prefetched_ports: std::collections::HashSet<u64> = prefetch["instances"]
        .as_array()
        .map(|instances| {
            instances
                .iter()
                .filter_map(|inst| inst["port"].as_u64())
                .collect()
        })
        .unwrap_or_default();

    // C boots plain — the freed lease lands on it.
    let daemon_c = spawn_co_daemon(
        &client,
        &daemon_a.rig,
        "daemon-c.log",
        &[("INTENDANT_LEASE_POLL_MS", "500")],
        &[],
    )
    .await;
    poll_until(
        "C acquiring the lease",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&daemon_a.rig)?;
            (sidecar["state"] == "active" && sidecar["boot_id"] != boot_a.as_str()).then_some(())
        },
        || format!("sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;
    assert!(
        !prefetched_ports.contains(&u64::from(daemon_c.port)),
        "the pre-fetch predates C — only the re-fetch can name it: {prefetched_ports:?}"
    );

    // The watch's per-tick re-resolution reaches :C on a fresh payload.
    poll_until(
        "A's payload resolving :C",
        RUN_TIMEOUT,
        || async {
            let payload = http_get_json(&a_client, &handover_url).await?;
            (resolve_live_holder_port(&payload) == Some(daemon_c.port)).then_some(())
        },
        || format!("last sidecar: {:?}", lease_sidecar(&daemon_a.rig)),
    )
    .await;

    // R-A2: the RE-fetched map is the read of record — it now names
    // C's own admission token, still served by the DRAINING daemon.
    let tokens = http_get_json(&a_client, &tokens_url)
        .await
        .expect("the drainer re-serves the token map");
    let c_token = tokens["instances"]
        .as_array()
        .and_then(|instances| {
            instances
                .iter()
                .find(|inst| inst["port"].as_u64() == Some(u64::from(daemon_c.port)))
                .cloned()
        })
        .expect("the re-fetched map names the successor")["token"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        c_token,
        rig_loopback_token(&daemon_a.rig, daemon_c.port),
        "the map's token IS the successor's own admission token"
    );

    // §2.1(c)'s probe: the successor origin ANSWERS — any HTTP answer
    // proves a listener (the browser probe is opaque no-cors; a named
    // 401 on a tokenless read is still an answering daemon).
    client
        .get(format!("http://127.0.0.1:{}/", daemon_c.port))
        .send()
        .await
        .expect("the successor origin answers the readiness probe");

    // The follow URL the watch builds: ?token= plus the route hash and
    // the carry (both fragment-side, never on the wire). Authed 200.
    let follow = client
        .get(format!(
            "http://127.0.0.1:{}/?token={}",
            daemon_c.port, c_token
        ))
        .send()
        .await
        .expect("the follow navigation reaches C");
    assert!(
        follow.status().is_success(),
        "the follow lands authed on the successor: {}",
        follow.status()
    );

    // The landing side's compare substrate: C's own payload names C's
    // build as the same stamp pair, under a different boot.
    let mut c_headers = reqwest::header::HeaderMap::new();
    c_headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&daemon_a.rig, daemon_c.port)
            .parse()
            .expect("token header value"),
    );
    let c_client = reqwest::Client::builder()
        .no_proxy()
        .default_headers(c_headers)
        .build()
        .expect("authed client for C");
    let c_payload = http_get_json(
        &c_client,
        &format!("http://127.0.0.1:{}/api/daemon/handover", daemon_c.port),
    )
    .await
    .expect("C's handover payload");
    assert_ne!(
        c_payload["boot_id"],
        boot_a.as_str(),
        "the landing is a different boot: {c_payload}"
    );
    let c_entry = c_payload["daemons"]
        .as_array()
        .and_then(|daemons| {
            daemons
                .iter()
                .find(|d| d["boot_id"] == c_payload["boot_id"])
                .cloned()
        })
        .expect("C's own presence entry in its payload");
    for stamp in ["git_sha", "built_at"] {
        assert!(
            c_entry["version"][stamp]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "the landing-side stamp pair rides the successor's own entry: {c_entry}"
        );
    }

    drop(daemon_c);
}

/// A probe-able fake "binary": a shell script printing exactly
/// `build_info::version_line`'s shape with the given sha. Unix-only —
/// the update watch execs it for `--version`.
#[cfg(unix)]
fn write_fake_watched_binary(path: &std::path::Path, sha: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\necho \"intendant 9.9.9 (commit {sha}, built \
             2026-07-29T00:00:00Z, e2e-fake-triple)\"\n"
        ),
    )
    .expect("write fake watched binary");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("mark fake watched binary executable");
}

/// HS6 (intake §4): the update-surface stat→provenance flow against a
/// swapped binary file, end to end — the daemon stats its watched
/// image on the poll cadence, probes the change with a bounded
/// `--version`, and serves the `update` block on GET
/// /api/daemon/handover (running + on-disk provenance side by side).
/// The watched path rides the mock-gated `INTENDANT_UPDATE_WATCH_PATH`
/// override: the real `current_exe` is the suite's SHARED test binary,
/// which must never be swapped under concurrent tests. Unix-gated —
/// the probe-able fake needs shebang exec.
#[cfg(unix)]
#[tokio::test]
async fn update_surface_probes_swapped_binary_and_serves_the_chip_block() {
    let client = reqwest::Client::new();
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the rig's project root");
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // The fake watched image sits in place BEFORE boot: its stamp is
    // the boot baseline, so nothing reads as an update until it changes.
    let fake = rig.home.path().join("fake-intendant.sh");
    write_fake_watched_binary(&fake, "fakesha1");
    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "daemon.log",
        &[
            (
                "INTENDANT_UPDATE_WATCH_PATH",
                fake.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_POLL_MS", "300"),
        ],
        &[],
    )
    .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, daemon.port)
            .parse()
            .expect("token header value"),
    );
    let authed = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .expect("build token-authed client");
    let url = format!("http://127.0.0.1:{}/api/daemon/handover", daemon.port);

    // The unchanged boot image: no update block, ever.
    let body = http_get_json(&authed, &url)
        .await
        .expect("handover status body");
    assert!(
        body.get("update").is_none(),
        "no update chip may render before the image changes: {body}"
    );

    // Subscribe BEFORE the swap: the one-per-sha notification must
    // reach the normal notification lane (/ws → toast + log rail), and
    // subscribing first means the broadcast cannot race the assert.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={}",
        daemon.port,
        rig_loopback_token(&rig, daemon.port)
    ))
    .await
    .expect("connect /ws");

    // Swap the image: the stat flips within a poll tick, the probe
    // reads the NEW provenance, and the block serves both builds.
    write_fake_watched_binary(&fake, "fakesha2");
    let body = poll_until(
        "the update block naming the swapped on-disk sha",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &url).await?;
            (body["update"]["on_disk"]["git_sha"] == "fakesha2").then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    assert_eq!(
        body["update"]["on_disk"]["built_at"],
        "2026-07-29T00:00:00Z"
    );
    assert!(
        body["update"]["running"]["git_sha"].is_string(),
        "the running provenance rides beside the on-disk build: {body}"
    );

    // Card 01KYV4K2EK… (c): the ONE notification per distinct on-disk
    // sha really fires into the notification surfaces — stable id,
    // info urgency, provenance in the text (dedup itself is pinned at
    // the unit level: `one_notification_per_distinct_on_disk_sha`).
    let event = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("user_notification")
            && json.get("id").and_then(|v| v.as_str()) == Some("update-available-fakesha2")
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "the update notification never broadcast on /ws:\n{}",
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        )
    });
    assert_eq!(event["urgency"], "info", "{event}");
    assert!(
        event["text"]
            .as_str()
            .is_some_and(|text| text.contains("commit fakesha2")),
        "the notification names the on-disk build: {event}"
    );
}

/// Card 01KYV4K2EK… (a), the live wrapper-parent shape: a daemon whose
/// SPAWNING SUPERVISOR announced itself (`INTENDANT_APP_SUPERVISOR_PID`
/// naming this test process, which really is the daemon's parent)
/// serves `app_supervised: true` on the handover payload — the fact the
/// chip's one-click gates on beyond the app's own webview — and the
/// swap relay carries a dashboard click end to end: request parks,
/// claim consumes exactly once, a failure report lands on the payload
/// AND the notification lane. A daemon carrying a MISMATCHED claim (the
/// dead-wrapper / inherited-env shape) stays honestly unsupervised and
/// refuses the relay — the CLI honest-reach posture unchanged. Unix
/// scope: the fact itself is parent-pid-verified, which non-unix
/// platforms answer `None` (no app wrapper ships there).
#[cfg(unix)]
#[tokio::test]
async fn app_supervised_daemon_offers_and_relays_the_one_click_swap() {
    let client = reqwest::Client::new();
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the rig's project root");
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // The supervised daemon: the claimed pid IS its live parent (this
    // test process spawns it directly).
    let supervisor_pid = std::process::id().to_string();
    let supervised = spawn_co_daemon(
        &client,
        &rig,
        "supervised.log",
        &[("INTENDANT_APP_SUPERVISOR_PID", supervisor_pid.as_str())],
        &[],
    )
    .await;
    // The dead-wrapper / inherited-env shape: a claim that mismatches
    // the live parent (pid 1 is never this test process).
    let orphaned = spawn_co_daemon(
        &client,
        &rig,
        "orphaned.log",
        &[("INTENDANT_APP_SUPERVISOR_PID", "1")],
        &[],
    )
    .await;

    let authed_for = |port: u16| {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-intendant-loopback-token",
            rig_loopback_token(&rig, port)
                .parse()
                .expect("token header value"),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("build token-authed client")
    };
    let authed = authed_for(supervised.port);
    let base = format!("http://127.0.0.1:{}", supervised.port);
    let status_url = format!("{base}/api/daemon/handover");

    // (1) The detection fact, positive branch.
    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    assert_eq!(
        body["app_supervised"], true,
        "an app-supervised daemon must say so: {body}"
    );

    // (2) The relay arc: request parks (idempotently) …
    let requested: serde_json::Value = authed
        .post(format!("{base}/api/daemon/update-swap"))
        .json(&serde_json::json!({ "requested_by": "dashboard update chip e2e" }))
        .send()
        .await
        .expect("POST update-swap")
        .error_for_status()
        .expect("request accepted")
        .json()
        .await
        .expect("request body");
    assert_eq!(requested["requested"], true, "{requested}");
    let pending_ms = requested["swap_pending_ms"]
        .as_u64()
        .expect("pending instant");
    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    assert_eq!(
        body["swap_pending_ms"].as_u64(),
        Some(pending_ms),
        "the pending swap rides the payload (surviving surface reloads): {body}"
    );

    // … the supervisor's claim consumes exactly once …
    let claim_url = format!("{base}/api/daemon/update-swap/claim");
    let claimed: serde_json::Value = authed
        .post(&claim_url)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("POST claim")
        .error_for_status()
        .expect("claim accepted")
        .json()
        .await
        .expect("claim body");
    assert_eq!(claimed["pending"], true, "{claimed}");
    assert_eq!(
        claimed["requested_by"], "dashboard update chip e2e",
        "{claimed}"
    );
    let reclaimed: serde_json::Value = authed
        .post(&claim_url)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("POST second claim")
        .error_for_status()
        .expect("second claim accepted")
        .json()
        .await
        .expect("second claim body");
    assert_eq!(reclaimed["pending"], false, "claim consumes: {reclaimed}");
    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    assert!(
        body.get("swap_pending_ms").is_none(),
        "a claimed request no longer reads pending: {body}"
    );

    // … and a failure report reaches the payload AND the notification
    // lane (the asking surface may be a browser tab that is gone).
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={}",
        supervised.port,
        rig_loopback_token(&rig, supervised.port)
    ))
    .await
    .expect("connect /ws");
    let recorded: serde_json::Value = authed
        .post(format!("{base}/api/daemon/update-swap/result"))
        .json(&serde_json::json!({ "ok": false, "detail": "e2e: the new daemon exited during startup" }))
        .send()
        .await
        .expect("POST result")
        .error_for_status()
        .expect("result accepted")
        .json()
        .await
        .expect("result body");
    assert_eq!(recorded["recorded"], true, "{recorded}");
    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    assert_eq!(body["swap_result"]["ok"], false, "{body}");
    assert_eq!(
        body["swap_result"]["detail"], "e2e: the new daemon exited during startup",
        "{body}"
    );
    let event = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("user_notification")
            && json.get("id").and_then(|v| v.as_str()) == Some("update-swap-failed")
    })
    .await
    .unwrap_or_else(|| panic!("the swap-failure notification never broadcast on /ws"));
    assert_eq!(event["urgency"], "attention", "{event}");

    // (3) The false branch: a mismatched claim is not supervision, and
    // the relay refuses with the honest reach line's premise intact.
    let orphaned_authed = authed_for(orphaned.port);
    let orphaned_base = format!("http://127.0.0.1:{}", orphaned.port);
    let body = http_get_json(
        &orphaned_authed,
        &format!("{orphaned_base}/api/daemon/handover"),
    )
    .await
    .expect("orphaned handover status body");
    assert_eq!(
        body["app_supervised"], false,
        "a mismatched supervisor claim must read unsupervised: {body}"
    );
    let refused = orphaned_authed
        .post(format!("{orphaned_base}/api/daemon/update-swap"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("POST update-swap on the orphaned daemon");
    assert_eq!(
        refused.status().as_u16(),
        409,
        "refused without a live supervisor"
    );
    let refusal: serde_json::Value = refused.json().await.expect("refusal body");
    assert_eq!(refusal["error"], "update_swap_refused", "{refusal}");
    assert!(
        refusal["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("no app supervisor")),
        "{refusal}"
    );
}

/// Run one git command in the update-lane fixture repos, with a pinned
/// identity so commits work on a bare CI account.
#[cfg(unix)]
fn fixture_git(cwd: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "-c",
            "user.name=e2e",
            "-c",
            "user.email=e2e@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .expect("run fixture git");
    assert!(
        output.status.success(),
        "fixture git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The self-update lane's source leg (commission
/// 01KYSWZC7BBPJGT48G9WYFF7J3 acceptance): a daemon whose running build
/// is behind origin/main runs the bounded compare, the owner's click
/// produces the artifact — REAL `git pull --ff-only` against a local
/// origin, the build stubbed by the mock-gated
/// `INTENDANT_UPDATE_LANE_BUILD_CMD` (a cargo build is not payable in
/// CI) landing a new probe-able image at the watched path — and the
/// EXISTING update watch then serves the chip block for the shipped
/// one-click swap lane (whose drain half `drainer_exits_at_last_
/// session_end` proves). Zero kills: the daemon's boot_id answers
/// unchanged, undrained, through the whole flow. Unix-gated like its
/// sibling (shebang-exec fakes).
#[cfg(unix)]
#[tokio::test]
async fn update_lane_source_click_produces_artifact_and_chips() {
    let client = reqwest::Client::new();
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the rig's project root");
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // A real origin one commit ahead of the checkout: clone, seed the
    // buildable-checkout shape, push commit A; commit B lands on origin
    // through a second clone, so the checkout itself never sees it
    // until the lane's own fetch/pull.
    let origin = rig.home.path().join("origin.git");
    std::fs::create_dir_all(&origin).expect("origin dir");
    fixture_git(&origin, &["init", "--bare", "--initial-branch=main", "."]);
    let checkout = rig.home.path().join("checkout");
    fixture_git(
        rig.home.path(),
        &["clone", origin.to_str().expect("utf8"), "checkout"],
    );
    std::fs::write(checkout.join("Cargo.toml"), "[workspace]\n").expect("seed Cargo.toml");
    std::fs::write(checkout.join(".gitignore"), "/target\n").expect("seed gitignore");
    std::fs::create_dir_all(checkout.join("scripts")).expect("seed scripts dir");
    std::fs::write(
        checkout.join("scripts").join("bundle-macos.sh"),
        "#!/bin/bash\n",
    )
    .expect("seed bundle script");
    fixture_git(&checkout, &["add", "."]);
    fixture_git(&checkout, &["commit", "-m", "commit A"]);
    fixture_git(&checkout, &["push", "origin", "main"]);
    let sha_a = fixture_git(&checkout, &["rev-parse", "HEAD"]);
    let ahead = rig.home.path().join("ahead");
    fixture_git(
        rig.home.path(),
        &["clone", origin.to_str().expect("utf8"), "ahead"],
    );
    std::fs::write(ahead.join("NEWS.md"), "commit B\n").expect("seed ahead change");
    fixture_git(&ahead, &["add", "."]);
    fixture_git(&ahead, &["commit", "-m", "commit B"]);
    fixture_git(&ahead, &["push", "origin", "main"]);
    let sha_b = fixture_git(&ahead, &["rev-parse", "HEAD"]);

    // The "running" image sits at the checkout's release path (the
    // watched path AND what makes flavor detection read "source"), and
    // the mock build script stands in for cargo: it writes a NEW
    // probe-able image there, exactly what a real build does.
    let watched = checkout.join("target").join("release").join("intendant");
    std::fs::create_dir_all(watched.parent().expect("target dir")).expect("target dirs");
    write_fake_watched_binary(&watched, "fakesha1");
    let build_cmd = rig.home.path().join("mock-build.sh");
    std::fs::write(
        &build_cmd,
        "#!/bin/bash\necho building...\ncat > target/release/intendant << 'FAKE'\n#!/bin/sh\n\
         echo \"intendant 9.9.10 (commit fakesha2, built 2026-07-30T00:00:00Z, e2e-fake-triple)\"\n\
         FAKE\nchmod +x target/release/intendant\n",
    )
    .expect("write mock build script");

    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "daemon.log",
        &[
            (
                "INTENDANT_UPDATE_WATCH_PATH",
                watched.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_POLL_MS", "300"),
            ("INTENDANT_UPDATE_LANE_RUNNING_SHA", sha_a.as_str()),
            (
                "INTENDANT_UPDATE_LANE_BUILD_CMD",
                build_cmd.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_LANE_HEADROOM", "ok"),
        ],
        &[],
    )
    .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, daemon.port)
            .parse()
            .expect("token header value"),
    );
    let authed = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .expect("build token-authed client");
    let base = format!("http://127.0.0.1:{}", daemon.port);
    let status_url = format!("{base}/api/daemon/handover");

    // Flavor detected + no chip yet (the watched image is the boot one).
    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    let boot_id = body["boot_id"].as_str().expect("boot id").to_string();
    assert_eq!(body["update_lane"]["flavor"], "source", "{body}");
    assert!(body.get("update").is_none(), "no chip before any change");

    // The two-channel front door: a produce click on the channel this
    // install cannot use refuses by name BEFORE touching anything (the
    // fixture daemon is source-flavored; releases would install an app).
    let cross: reqwest::Response = authed
        .post(format!("{base}/api/daemon/update-lane/produce"))
        .json(&serde_json::json!({"channel": "releases"}))
        .send()
        .await
        .expect("POST cross-channel produce");
    assert_eq!(cross.status(), 409, "cross-channel produce refuses");
    let cross: serde_json::Value = cross.json().await.expect("refusal body");
    // Platform-stable pin: on a host with a published release asset
    // (macOS) the refusal names the install-shape mismatch; on one
    // without (the Linux leg) it names the missing platform — both
    // point the source install at the Dev channel.
    assert!(
        cross["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("build from main"),
        "the refusal names the mismatch: {cross}"
    );
    // And the vocabulary is exactly two: an unknown channel is a 400.
    let unknown = authed
        .post(format!("{base}/api/daemon/update-lane/check"))
        .json(&serde_json::json!({"channel": "nightly"}))
        .send()
        .await
        .expect("POST unknown-channel check");
    assert_eq!(unknown.status(), 400, "unknown channel refused by name");

    // The bounded dev compare (named explicitly): behind origin/main by
    // exactly commit B, with the shortlog riding as data.
    let check: serde_json::Value = authed
        .post(format!("{base}/api/daemon/update-lane/check"))
        .json(&serde_json::json!({"channel": "dev"}))
        .send()
        .await
        .expect("POST update-lane check")
        .error_for_status()
        .expect("check accepted")
        .json()
        .await
        .expect("check body");
    assert_eq!(check["started"], true, "{check}");
    let body = poll_until(
        "the behind-main compare verdict",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            (body["update_lane"]["checks"]["dev"]["behind"] == 1).then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    assert_eq!(
        body["update_lane"]["checks"]["dev"]["tip_sha"], sha_b,
        "the compare names origin/main's tip: {body}"
    );
    assert_eq!(body["update_lane"]["checks"]["dev"]["dirty"], false);
    let shortlog = body["update_lane"]["checks"]["dev"]["shortlog"]
        .as_array()
        .expect("shortlog rides the dev check");
    assert_eq!(shortlog.len(), 1, "{body}");
    assert!(
        shortlog[0]
            .as_str()
            .unwrap_or_default()
            .contains("commit B"),
        "the shortlog carries the behind commit's subject: {body}"
    );
    assert_eq!(
        body["update_lane"]["channels"]["dev"]["produce"], true,
        "the catalog offers dev produce on a source install: {body}"
    );
    assert_eq!(
        body["update_lane"]["channels"]["releases"]["produce"], false,
        "the catalog withholds releases produce on a source install: {body}"
    );
    assert_eq!(body["update_lane"]["default_channel"], "releases");

    // The owner's click: pull (real) + build (mock) + verify. The job
    // finishes ok and reports the produced commit.
    let produce: serde_json::Value = authed
        .post(format!("{base}/api/daemon/update-lane/produce"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("POST update-lane produce")
        .error_for_status()
        .expect("produce accepted")
        .json()
        .await
        .expect("produce body");
    assert_eq!(produce["started"], true, "{produce}");
    let body = poll_until(
        "the produce job finishing ok",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            (body["update_lane"]["job"]["ok"] == true).then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 4000))
                .unwrap_or_default()
        },
    )
    .await;
    assert!(
        body["update_lane"]["job"]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("fakesha2"),
        "the job reports the produced commit: {body}"
    );
    let pulled = fixture_git(&checkout, &["rev-parse", "HEAD"]);
    assert_eq!(pulled, sha_b, "the pull really fast-forwarded the checkout");

    // Hand-off: the EXISTING watch sees the produced image and serves
    // the chip block — from here the shipped one-click swap lane owns
    // the story.
    let body = poll_until(
        "the update chip naming the produced sha",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            (body["update"]["on_disk"]["git_sha"] == "fakesha2").then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    // Zero kills: the same boot answers, undrained, end to end.
    assert_eq!(
        body["boot_id"],
        boot_id.as_str(),
        "same daemon boot: {body}"
    );
    assert_eq!(body["draining"], false);
}

/// Steward card 01KZ8YN35TVRKTEHD6HK6G3XVE: a daemon born under
/// launchd, the packaged app, or a Windows service inherits the bare
/// system PATH — no `~/.cargo/bin` — and the produce click died as
/// `bundle: bash exited exit status: 127` (bundle) or a bare spawn
/// miss (direct `cargo`). The sibling leg's mock_build_override stands
/// in for the build child, which is exactly why CI never saw it; this
/// leg drives the REAL (non-mock) build branch under that env shape —
/// a fixture PATH carrying git/bash but no cargo, CARGO_HOME pointing
/// nowhere — so the lane must resolve `$HOME/.cargo/bin/cargo` and
/// prepend its bin dir to the child PATH. Act one, before the fake
/// toolchain exists, pins the NAMED refusal that replaces the bare
/// 127. Unix-gated like its siblings (shebang-exec fakes).
#[cfg(unix)]
#[tokio::test]
async fn update_lane_produce_resolves_cargo_for_bare_path_daemons() {
    use std::os::unix::fs::PermissionsExt;
    let client = reqwest::Client::new();
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the rig's project root");
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // The buildable-checkout fixture with a real origin (the produce's
    // pull leg is real; origin holds the same commit, so the pull is a
    // no-op fast-forward).
    let origin = rig.home.path().join("origin.git");
    std::fs::create_dir_all(&origin).expect("origin dir");
    fixture_git(&origin, &["init", "--bare", "--initial-branch=main", "."]);
    let checkout = rig.home.path().join("checkout");
    fixture_git(
        rig.home.path(),
        &["clone", origin.to_str().expect("utf8"), "checkout"],
    );
    std::fs::write(checkout.join("Cargo.toml"), "[workspace]\n").expect("seed Cargo.toml");
    std::fs::write(checkout.join(".gitignore"), "/target\n").expect("seed gitignore");
    std::fs::create_dir_all(checkout.join("scripts")).expect("seed scripts dir");
    std::fs::write(
        checkout.join("scripts").join("bundle-macos.sh"),
        "#!/bin/bash\n",
    )
    .expect("seed bundle script");
    fixture_git(&checkout, &["add", "."]);
    fixture_git(&checkout, &["commit", "-m", "commit A"]);
    fixture_git(&checkout, &["push", "origin", "main"]);
    let watched = checkout.join("target").join("release").join("intendant");
    std::fs::create_dir_all(watched.parent().expect("target dir")).expect("target dirs");
    write_fake_watched_binary(&watched, "fakesha1");

    // The launchd/service shape, deterministically: the daemon's PATH
    // becomes a single fixture dir carrying exactly the tools this flow
    // and its fakes need — git, bash, mkdir, cat, chmod — and no cargo.
    // (Filtering cargo-bearing dirs out of the inherited PATH is not
    // enough: a distro cargo in /usr/bin would drop git with it.)
    // CARGO_HOME points at nothing.
    let tool_bin = rig.home.path().join("tool-bin");
    std::fs::create_dir_all(&tool_bin).expect("fixture tool bin");
    for tool in ["git", "bash", "mkdir", "cat", "chmod"] {
        let source = std::env::split_paths(&std::env::var_os("PATH").expect("test PATH"))
            .map(|dir| dir.join(tool))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| panic!("{tool} not found on the test PATH"));
        std::os::unix::fs::symlink(&source, tool_bin.join(tool)).expect("symlink fixture tool");
    }
    let bare_path = tool_bin.display().to_string();
    let no_cargo_home = rig.home.path().join("no-cargo-home");

    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "daemon.log",
        &[
            (
                "INTENDANT_UPDATE_WATCH_PATH",
                watched.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_LANE_HEADROOM", "ok"),
            ("PATH", bare_path.as_str()),
            ("CARGO_HOME", no_cargo_home.to_str().expect("utf8 rig path")),
        ],
        &[],
    )
    .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, daemon.port)
            .parse()
            .expect("token header value"),
    );
    let authed = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .expect("build token-authed client");
    let base = format!("http://127.0.0.1:{}", daemon.port);
    let status_url = format!("{base}/api/daemon/handover");
    let produce_url = format!("{base}/api/daemon/update-lane/produce");

    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    assert_eq!(body["update_lane"]["flavor"], "source", "{body}");

    // Act one: no toolchain anywhere — the job fails with the NAMED
    // refusal, never a bash 127.
    let produce: serde_json::Value = authed
        .post(&produce_url)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("POST update-lane produce")
        .error_for_status()
        .expect("produce accepted")
        .json()
        .await
        .expect("produce body");
    assert_eq!(produce["started"], true, "{produce}");
    let body = poll_until(
        "the toolchainless produce refusing by name",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            (body["update_lane"]["job"]["ok"] == false).then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 4000))
                .unwrap_or_default()
        },
    )
    .await;
    let error = body["update_lane"]["job"]["error"]
        .as_str()
        .unwrap_or_default();
    assert!(
        error.contains("cargo was not found on the daemon's PATH or in ~/.cargo/bin"),
        "the refusal names the miss: {body}"
    );
    assert!(error.contains("install rustup"), "…and the remedy: {body}");

    // Act two: rustup's default install target appears — a fake cargo
    // that records the PATH it was spawned with, then lands the
    // artifact exactly where a real build would.
    let cargo_bin = rig.home.path().join(".cargo").join("bin");
    std::fs::create_dir_all(&cargo_bin).expect("fake cargo bin dir");
    let path_dump = rig.home.path().join("fake-cargo-path.txt");
    let fake_cargo = cargo_bin.join("cargo");
    std::fs::write(
        &fake_cargo,
        format!(
            "#!/bin/bash\nprintf '%s' \"$PATH\" > '{dump}'\n\
             mkdir -p target/release\ncat > target/release/intendant << 'FAKE'\n#!/bin/sh\n\
             echo \"intendant 9.9.10 (commit fakesha2, built 2026-08-05T00:00:00Z, \
             e2e-fake-triple)\"\nFAKE\nchmod +x target/release/intendant\n",
            dump = path_dump.display()
        ),
    )
    .expect("write fake cargo");
    std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))
        .expect("mark fake cargo executable");

    // Re-click (poll: the finished job releases its running flag just
    // after the outcome lands, so the first re-click can race a 409).
    let produce = poll_until(
        "the second produce click arming",
        RUN_TIMEOUT,
        || async {
            let response = authed
                .post(&produce_url)
                .json(&serde_json::json!({}))
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            let body: serde_json::Value = response.json().await.ok()?;
            (body["started"] == true).then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 4000))
                .unwrap_or_default()
        },
    )
    .await;
    assert_eq!(produce["started"], true, "{produce}");
    let body = poll_until(
        "the produce job finishing ok via the resolved cargo",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            (body["update_lane"]["job"]["ok"] == true).then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 4000))
                .unwrap_or_default()
        },
    )
    .await;
    assert!(
        body["update_lane"]["job"]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("fakesha2"),
        "the job reports the produced commit: {body}"
    );

    // The needles the mock lane could never carry: the REAL branch's
    // direct spawn used the resolved absolute cargo…
    let log_tail = body["update_lane"]["job"]["log_tail"]
        .as_array()
        .expect("job log tail")
        .iter()
        .filter_map(|line| line.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        log_tail.contains(&format!("$ {} build --release", fake_cargo.display())),
        "the direct spawn used the resolved absolute cargo: {log_tail}"
    );
    // …and its spawn env carried the prepended bin dir (what the bundle
    // script's bare `cargo` and the rustup shims resolve with),
    // prepended to — not replacing — the curated PATH. The daemon's own
    // boot prepends existing tool dirs (`ensure_tool_paths`: Homebrew
    // prefixes on macOS — deliberately never `~/.cargo/bin`), so the
    // pin is head + tail, not the exact middle.
    let child_path = std::fs::read_to_string(&path_dump).expect("fake cargo PATH dump");
    assert!(
        child_path.starts_with(&format!("{}:", cargo_bin.display())),
        "the build child's PATH leads with the resolved bin dir: {child_path}"
    );
    assert!(
        child_path.ends_with(&format!(":{bare_path}")),
        "…prepended to, not replacing, the curated PATH: {child_path}"
    );
}

/// The release-availability surface (the slice-6 amendment card): a
/// releases-channel check that verifies a NEWER release promotes the
/// fact onto the handover payload as the DISTINCT `release_update`
/// block — the docked chip's state — with one-click honesty derived
/// from the install flavor. The check rides the mock-gated
/// `INTENDANT_UPDATE_LANE_LATEST_RELEASE` knob (the network
/// transparency-log ritual is not payable in CI; the operator-run
/// consumer dry-run exercises it against a live release), and the
/// fixture is a stray binary — an unmanaged install — so the
/// one_click=false + reason arm is the deterministic cross-platform
/// assertion. The on-disk `update` block stays absent throughout:
/// distinct facts, never conflated.
#[tokio::test]
async fn release_availability_check_promotes_the_distinct_chip_block() {
    let client = reqwest::Client::new();
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the rig's project root");
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // A stray watched file far from any checkout or app bundle: the
    // unmanaged flavor. Never probed (the image never changes), so a
    // plain file works on every platform.
    let watched = rig.home.path().join("bin").join("intendant");
    std::fs::create_dir_all(watched.parent().expect("bin dir")).expect("bin dir");
    std::fs::write(&watched, b"stray").expect("stray watched file");

    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "daemon.log",
        &[
            (
                "INTENDANT_UPDATE_WATCH_PATH",
                watched.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_LANE_LATEST_RELEASE", "v9.9.9"),
        ],
        &[],
    )
    .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, daemon.port)
            .parse()
            .expect("token header value"),
    );
    let authed = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .expect("build token-authed client");
    let base = format!("http://127.0.0.1:{}", daemon.port);
    let status_url = format!("{base}/api/daemon/handover");

    // No check yet, no availability fact.
    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    assert_eq!(body["update_lane"]["flavor"], "unmanaged", "{body}");
    assert!(
        body.get("release_update").is_none(),
        "no check yet, no availability block: {body}"
    );

    // The releases check is honest data on every install shape — the
    // click starts it; the mock knob answers for the network ritual.
    let check: serde_json::Value = authed
        .post(format!("{base}/api/daemon/update-lane/check"))
        .json(&serde_json::json!({"channel": "releases"}))
        .send()
        .await
        .expect("POST releases check")
        .error_for_status()
        .expect("check accepted")
        .json()
        .await
        .expect("check body");
    assert_eq!(check["started"], true, "{check}");

    let body = poll_until(
        "the release-availability block",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            body.get("release_update").is_some().then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    let release = &body["release_update"];
    assert_eq!(release["latest_tag"], "v9.9.9", "{body}");
    assert_eq!(release["latest_version"], "9.9.9", "{body}");
    assert_eq!(
        release["one_click"], false,
        "an unmanaged install is honest about the click: {body}"
    );
    assert!(
        release["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("no update lane"),
        "the no-click arm carries the produce refusal's own reason: {body}"
    );
    assert!(
        body.get("update").is_none(),
        "the availability fact never fabricates an on-disk chip: {body}"
    );
    // The panel's own releases slot tells the same story.
    assert_eq!(
        body["update_lane"]["checks"]["releases"]["latest_tag"], "v9.9.9",
        "{body}"
    );
    assert_eq!(
        body["update_lane"]["checks"]["releases"]["behind"], 1,
        "{body}"
    );
}

/// The Windows release-install circuit (the RELEASE_ASSET_LANES row +
/// the plain-binary flavor): a daemon whose watched binary sits beside
/// its `intendant-runtime` sibling — the unzipped-release shape — reads
/// as the plain-binary consumer install on every OS, and the release
/// gate derives per host from the one asset table: on Windows the
/// availability chip is one-click and the catalog offers the release
/// produce (asserted on the real Windows CI leg); on Linux the refusal
/// names the missing platform; on macOS it names the asset-shape
/// mismatch (the macOS asset is the app bundle). The check rides the
/// mock-gated `INTENDANT_UPDATE_LANE_LATEST_RELEASE` knob like its
/// sibling leg — the install path itself (verify → unpack → land) is
/// pinned at the unit seams, and no produce click happens here (the
/// consumer produce path would reach the real network ritual).
#[tokio::test]
async fn plain_binary_install_release_gate_lights_per_platform() {
    let client = reqwest::Client::new();
    let rig = TestRig::new();
    std::fs::write(rig.project.path().join("intendant.toml"), "")
        .expect("mark the rig's project root");
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // The unzipped-release shape: the watched binary with its runtime
    // sibling at their final names, far from any checkout or bundle.
    // Never probed (the image never changes), so plain files work on
    // every platform.
    let install = rig.home.path().join("install");
    std::fs::create_dir_all(&install).expect("install dir");
    let watched = install.join(format!("intendant{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&watched, b"installed-daemon").expect("watched binary");
    std::fs::write(
        install.join(format!("intendant-runtime{}", std::env::consts::EXE_SUFFIX)),
        b"installed-runtime",
    )
    .expect("runtime sibling");

    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "daemon.log",
        &[
            (
                "INTENDANT_UPDATE_WATCH_PATH",
                watched.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_LANE_LATEST_RELEASE", "v9.9.9"),
        ],
        &[],
    )
    .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, daemon.port)
            .parse()
            .expect("token header value"),
    );
    let authed = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .expect("build token-authed client");
    let base = format!("http://127.0.0.1:{}", daemon.port);
    let status_url = format!("{base}/api/daemon/handover");

    // The flavor reads plain-binary consumer everywhere, with the
    // install dir named on the block.
    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    assert_eq!(body["update_lane"]["flavor"], "consumer-binary", "{body}");
    assert_eq!(
        body["update_lane"]["install_dir"],
        install.to_str().expect("utf8 rig path"),
        "{body}"
    );

    // A releases check (the mock knob answers the network ritual)
    // promotes the availability block with per-platform one-click
    // honesty derived from the asset table.
    let check: serde_json::Value = authed
        .post(format!("{base}/api/daemon/update-lane/check"))
        .json(&serde_json::json!({"channel": "releases"}))
        .send()
        .await
        .expect("POST releases check")
        .error_for_status()
        .expect("check accepted")
        .json()
        .await
        .expect("check body");
    assert_eq!(check["started"], true, "{check}");
    let body = poll_until(
        "the release-availability block",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            body.get("release_update").is_some().then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    let release = &body["release_update"];
    assert_eq!(release["latest_tag"], "v9.9.9", "{body}");
    let produce_offered = body["update_lane"]["channels"]["releases"]["produce"]
        .as_bool()
        .expect("catalog produce fact");
    if cfg!(windows) {
        // The circuit the Windows asset row closed: the chip is one
        // click and the catalog offers the release install.
        assert_eq!(release["one_click"], true, "{body}");
        assert!(release.get("reason").is_none(), "{body}");
        assert!(produce_offered, "{body}");
    } else {
        // No plain-binary asset for this host: the refusal names the
        // platform (Linux: nothing published) or the asset-shape
        // mismatch (macOS: the asset is the app bundle).
        assert_eq!(release["one_click"], false, "{body}");
        assert!(!produce_offered, "{body}");
        let reason = release["reason"].as_str().unwrap_or_default();
        if cfg!(target_os = "linux") {
            assert!(
                reason.contains("no Linux release assets are published yet"),
                "{body}"
            );
        } else if cfg!(target_os = "macos") {
            assert!(
                reason.contains("does not install over a plain daemon binary"),
                "{body}"
            );
        }
    }
    assert!(
        body.get("update").is_none(),
        "the availability fact never fabricates an on-disk chip: {body}"
    );
}

// ---------------------------------------------------------------------------
// Successor exec (the update-channels gate's ruled deferred question): the
// CLI-launched daemon's own spawn → readiness → drain one-click, with the
// exec target pinned by path AND hash.
// ---------------------------------------------------------------------------

/// The specimen refusals, over the wire on a REAL daemon: the click must
/// name the offered build (400 without it); an offered sha the on-disk
/// target does not match refuses without spawning (the artifact changed
/// under the button); the on-disk target matching the RUNNING build
/// refuses as build-neutral (the launch-before-replace specimen's exact
/// silent failure, now a named refusal). The watched path is a tiny
/// probe-able fake and the running sha rides the mock knob — this leg
/// deliberately never execs the real (150 MB debug) binary, so it adds
/// no load spike to the concurrently running suite. Unix-gated like the
/// other shebang-fake legs.
#[cfg(unix)]
#[tokio::test]
async fn successor_exec_refuses_mismatch_and_build_neutral() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let rig = TestRig::new();
    rig.write_script(&serde_json::json!({ "profiles": [] }));
    // The watched "binary": a shebang fake whose --version reports a
    // fixed sha, which the mock knob also declares as the RUNNING build
    // — probing it is milliseconds, and offered == running is exactly
    // the build-neutral shape under test.
    let running_sha = "e2erunning0";
    let watched = rig.home.path().join("watched-intendant");
    write_fake_watched_binary(&watched, running_sha);
    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "daemon.log",
        &[
            (
                "INTENDANT_UPDATE_WATCH_PATH",
                watched.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_LANE_RUNNING_SHA", running_sha),
        ],
        &[],
    )
    .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, daemon.port)
            .parse()
            .expect("token header value"),
    );
    let authed = reqwest::Client::builder()
        .no_proxy()
        .default_headers(headers)
        .build()
        .expect("build token-authed client");
    let base = format!("http://127.0.0.1:{}", daemon.port);

    // The lane is wired and idle.
    let body = http_get_json(&authed, &format!("{base}/api/daemon/handover"))
        .await
        .expect("handover status body");
    assert_eq!(body["successor_exec"]["available"], true, "{body}");

    // No offered sha: refused before anything runs.
    let unnamed = authed
        .post(format!("{base}/api/daemon/successor-exec"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("POST successor-exec without sha");
    assert_eq!(
        unnamed.status(),
        400,
        "a click that names no build never runs"
    );

    // Offered sha ≠ on-disk target: the mismatch refusal, no spawn.
    let mismatch = authed
        .post(format!("{base}/api/daemon/successor-exec"))
        .json(&serde_json::json!({"expected_git_sha": "0000000000"}))
        .send()
        .await
        .expect("POST successor-exec with stale sha");
    assert_eq!(
        mismatch.status(),
        200,
        "the flow starts, then refuses at the probe"
    );
    let refusal = poll_until(
        "the mismatch refusal landing on the status block",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &format!("{base}/api/daemon/handover")).await?;
            (body["successor_exec"]["ok"] == false).then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    let error = refusal["successor_exec"]["error"]
        .as_str()
        .unwrap_or_default();
    assert!(
        error.contains("changed since the panel rendered") && error.contains("Nothing was spawned"),
        "the mismatch refusal names the race: {refusal}"
    );

    // Offered sha == running build (the real binary IS the running
    // build): the build-neutral refusal — the specimen's silent no-op,
    // refused out loud. Also proves the probe really exec'd the target.
    let neutral = authed
        .post(format!("{base}/api/daemon/successor-exec"))
        .json(&serde_json::json!({"expected_git_sha": running_sha}))
        .send()
        .await
        .expect("POST successor-exec with the running sha");
    assert_eq!(neutral.status(), 200);
    let refusal = poll_until(
        "the build-neutral refusal landing on the status block",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &format!("{base}/api/daemon/handover")).await?;
            let exec = &body["successor_exec"];
            (exec["ok"] == false
                && exec["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("would not change builds"))
            .then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    // Nothing was ever spawned: this boot is the only registered daemon.
    assert_eq!(
        refusal["daemons"].as_array().map(Vec::len),
        Some(1),
        "no successor presence appeared: {refusal}"
    );
    assert_eq!(refusal["draining"], false, "never drained: {refusal}");
}

/// The ruled flow, end to end on REAL binaries: an "update" lands at the
/// watched path (a fresh copy of the test daemon binary; the mock
/// running-sha knob makes the running build read older), the chip block
/// offers its sha, the click spawns THAT build as a plain secondary
/// (`--web 0`, never `--takeover`), readiness is confirmed (presence +
/// gateway), the incumbent drains, the successor acquires the lease
/// inside the young-boot fast-poll window, and the post-takeover
/// verification reports the offered build landed. The incumbent exits
/// on its own (zero sessions); the spawned successor is drained via its
/// own takeover route at cleanup.
#[tokio::test]
async fn successor_exec_spawns_verified_build_and_hands_off() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let rig = TestRig::new();
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // The watched path exists at boot (a tiny placeholder — just the
    // boot stamp) and the real daemon binary LANDS there after boot —
    // a new stamp, a probe, and the chip block, exactly the produce
    // lane's ending. The landing is a hardlink where the tempdir shares
    // the volume (zero bytes moved — the 150 MB debug binary must not
    // become suite-wide disk pressure; the probe-timeout class this
    // avoids was observed live), a copy across devices. The mock
    // running-sha knob back-dates the RUNNING build so the real
    // binary's sha reads as the update.
    let watched = rig
        .home
        .path()
        .join(format!("watched-intendant{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&watched, b"placeholder-not-yet-a-binary").expect("seed watched placeholder");
    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "daemon.log",
        &[
            (
                "INTENDANT_UPDATE_WATCH_PATH",
                watched.to_str().expect("utf8 rig path"),
            ),
            ("INTENDANT_UPDATE_POLL_MS", "300"),
            ("INTENDANT_UPDATE_LANE_RUNNING_SHA", "e2eoldsha00"),
            ("INTENDANT_LEASE_POLL_MS", "500"),
        ],
        &[],
    )
    .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-intendant-loopback-token",
        rig_loopback_token(&rig, daemon.port)
            .parse()
            .expect("token header value"),
    );
    let authed = reqwest::Client::builder()
        .no_proxy()
        .default_headers(headers)
        .build()
        .expect("build token-authed client");
    let base = format!("http://127.0.0.1:{}", daemon.port);
    let status_url = format!("{base}/api/daemon/handover");

    let body = http_get_json(&authed, &status_url)
        .await
        .expect("handover status body");
    let incumbent_boot = body["boot_id"].as_str().expect("boot id").to_string();
    assert_eq!(body["held"], true, "the first boot holds the lease: {body}");

    // Land the "update": the real binary replaces the placeholder (new
    // stamp); the probe reads its provenance, which differs from the
    // mocked running sha — the chip appears.
    let staged = rig.home.path().join("staged-intendant");
    if std::fs::hard_link(intendant_bin(), &staged).is_err() {
        std::fs::copy(intendant_bin(), &staged).expect("stage new binary");
    }
    std::fs::rename(&staged, &watched).expect("land new binary at the watched path");
    let body = poll_until(
        "the update chip offering the on-disk build",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            body["update"]["on_disk"]["git_sha"]
                .as_str()
                .is_some()
                .then_some(body)
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;
    let offered_sha = body["update"]["on_disk"]["git_sha"]
        .as_str()
        .expect("offered sha")
        .to_string();
    assert_ne!(offered_sha, "e2eoldsha00", "the offer IS the new build");

    // The click, carrying the offered sha.
    let started = authed
        .post(format!("{base}/api/daemon/successor-exec"))
        .json(&serde_json::json!({
            "expected_git_sha": offered_sha,
            "requested_by": "e2e successor-exec leg",
        }))
        .send()
        .await
        .expect("POST successor-exec")
        .error_for_status()
        .expect("click accepted");
    let started: serde_json::Value = started.json().await.expect("click body");
    assert_eq!(started["started"], true, "{started}");

    // Arm the leak guard the moment the child pid is knowable: the
    // successor is a DETACHED grandchild — on a failed assertion below,
    // nothing else would reap it and a mock daemon would idle on the
    // runner forever. Disarmed after the clean drain at the end.
    let child_pid = poll_until(
        "the spawned successor's pid on the status block",
        RUN_TIMEOUT,
        || async {
            let body = http_get_json(&authed, &status_url).await?;
            body["successor_exec"]["child_pid"].as_u64()
        },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await as u32;
    let mut successor_guard = SuccessorKillGuard {
        pid: Some(child_pid),
    };

    // The ruled sequence lands. The incumbent has ZERO sessions, so it
    // exits within moments of its own drain entry — every assertion
    // from here reads DISK truth (the lease sidecar, presence records,
    // the successor's log), never the incumbent's racing status block.
    // The sidecar naming the successor, active, with the offered build
    // IS the post-takeover verification's ground truth.
    let sidecar = poll_until(
        "the lease sidecar naming an active successor",
        RUN_TIMEOUT,
        || async {
            let sidecar = lease_sidecar(&rig)?;
            (sidecar["boot_id"] != incumbent_boot.as_str() && sidecar["state"] == "active")
                .then_some(sidecar)
        },
        || {
            let daemon_log = std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default();
            let successor_log = std::fs::read_to_string(
                rig.home
                    .path()
                    .join(".intendant")
                    .join("successor-exec.log"),
            )
            .map(|log| tail(&log, 2000))
            .unwrap_or_default();
            format!("daemon.log:\n{daemon_log}\n\nsuccessor-exec.log:\n{successor_log}")
        },
    )
    .await;
    assert_eq!(
        sidecar["version"]["git_sha"],
        offered_sha.as_str(),
        "the new holder runs the offered build: {sidecar}"
    );
    let successor_boot = sidecar["boot_id"]
        .as_str()
        .expect("successor boot")
        .to_string();
    let successor_port = sidecar["port"].as_u64().expect("successor port") as u16;
    assert_ne!(
        successor_port, daemon.port,
        "the successor bound its own port"
    );

    // The successor-side acquisition verdict (the durable half of the
    // post-takeover verification — the drainer may already be gone):
    // its own log states the offered build landed.
    poll_until(
        "the successor's acquisition verdict in its log",
        RUN_TIMEOUT,
        || async {
            let log = std::fs::read_to_string(
                rig.home
                    .path()
                    .join(".intendant")
                    .join("successor-exec.log"),
            )
            .ok()?;
            log.contains("runs the offered build").then_some(())
        },
        || {
            std::fs::read_to_string(
                rig.home
                    .path()
                    .join(".intendant")
                    .join("successor-exec.log"),
            )
            .map(|log| tail(&log, 2000))
            .unwrap_or_default()
        },
    )
    .await;

    // The incumbent had zero sessions: it exits on its own.
    poll_until(
        "the drained incumbent exiting",
        RUN_TIMEOUT,
        || async { (!boot_lock_is_held(&rig, &incumbent_boot)).then_some(()) },
        || {
            std::fs::read_to_string(rig.home.path().join("daemon.log"))
                .map(|log| tail(&log, 3000))
                .unwrap_or_default()
        },
    )
    .await;

    // Cleanup: drain the spawned successor through its own takeover
    // route (zero sessions → it exits on its own), with a bounded wait
    // on its per-boot lock freeing. It is a detached grandchild — the
    // rig's kill_on_drop does not cover it.
    let successor_authed = {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-intendant-loopback-token",
            rig_loopback_token(&rig, successor_port)
                .parse()
                .expect("successor token header"),
        );
        reqwest::Client::builder()
            .no_proxy()
            .default_headers(headers)
            .build()
            .expect("successor client")
    };
    successor_authed
        .post(format!(
            "http://127.0.0.1:{successor_port}/api/daemon/takeover"
        ))
        .json(&serde_json::json!({"requested_by": "e2e cleanup"}))
        .send()
        .await
        .expect("POST successor takeover")
        .error_for_status()
        .expect("successor drains");
    poll_until(
        "the drained successor exiting",
        RUN_TIMEOUT,
        || async { (!boot_lock_is_held(&rig, &successor_boot)).then_some(()) },
        || format!("successor :{successor_port} still live"),
    )
    .await;
    successor_guard.pid = None; // clean exit confirmed — nothing to reap
}

/// Kills the detached successor by explicit pid on drop unless disarmed
/// — the failure-path backstop keeping a panicked run from leaking a
/// daemon onto the runner.
struct SuccessorKillGuard {
    pid: Option<u32>,
}

impl Drop for SuccessorKillGuard {
    fn drop(&mut self) {
        let Some(pid) = self.pid.take() else { return };
        eprintln!("[e2e] reaping leaked successor pid {pid}");
        #[cfg(unix)]
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
        #[cfg(windows)]
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status();
    }
}

/// Is a boot's per-boot presence lock still held (the daemon alive)?
/// The e2e mirror of `handover::boot_id_is_live`: takeable or absent =
/// dead. Errors read as live — the fail-safe direction for a wait that
/// asserts death.
fn boot_lock_is_held(rig: &TestRig, boot_id: &str) -> bool {
    let path = rig
        .home
        .path()
        .join(".intendant")
        .join("daemons")
        .join(format!("{boot_id}.lock"));
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => true,
    }
}

/// The first session meta under the rig's store carrying a limit-park
/// marker (parsed as raw JSON — the e2e asserts on-disk bytes, not
/// internal types).
#[cfg(unix)]
fn park_meta_of(rig: &TestRig) -> Option<serde_json::Value> {
    let logs_dir = rig.home.path().join(".intendant").join("logs");
    for entry in std::fs::read_dir(logs_dir).ok()?.flatten() {
        if let Ok(raw) = std::fs::read_to_string(entry.path().join("session_meta.json")) {
            if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) {
                if meta.get("limit_park").is_some_and(|park| !park.is_null()) {
                    return Some(meta);
                }
            }
        }
    }
    None
}

/// Answer the supervisor's local auth probe without entering the turn script.
/// In particular, probes must not consume a first-spawn marker or stdin turn.
#[cfg(unix)]
fn write_fake_claude(path: &Path, turn_script: &str) {
    use std::os::unix::fs::PermissionsExt;

    let auth_probe = r#"#!/bin/sh
previous=
for argument in "$@"; do
  if [ "$previous" = auth ] && [ "$argument" = status ]; then
    printf '%s\n' '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
    exit 0
  fi
  previous=$argument
done
"#;
    std::fs::write(path, [auth_probe, turn_script].concat()).expect("write fake claude");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake claude");
}

#[cfg(unix)]
#[test]
fn fake_claude_auth_probe_does_not_consume_turn_state() {
    let dir = tempfile::tempdir().expect("fake claude fixture");
    let fake = dir.path().join("fake-claude.sh");
    let marker = dir.path().join("turn-started");
    write_fake_claude(
        &fake,
        "printf '%s\\n' started > \"$INTENDANT_TEST_TURN_MARKER\"\nread -r _line || exit 1\n",
    );

    let settings = r#"{"env":{},"apiKeyHelper":""}"#;
    for args in [
        vec!["auth", "status"],
        vec!["--settings", settings, "auth", "status"],
    ] {
        let output = std::process::Command::new(&fake)
            .args(args)
            .env_clear()
            .env("INTENDANT_TEST_TURN_MARKER", &marker)
            .stdin(Stdio::null())
            .output()
            .expect("probe fake claude");
        assert!(output.status.success(), "{}", text_of(&output));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
            serde_json::json!({
                "loggedIn": true,
                "authMethod": "claude.ai",
                "apiProvider": "firstParty",
            })
        );
        assert!(!marker.exists(), "auth probe entered the turn script");
    }

    // Auth-looking text inside a settings argument is not the subcommand.
    let output = std::process::Command::new(&fake)
        .args(["--settings", r#"{"description":"auth status"}"#])
        .env_clear()
        .env("INTENDANT_TEST_TURN_MARKER", &marker)
        .stdin(Stdio::null())
        .output()
        .expect("run fake claude turn script");
    assert!(!output.status.success(), "turn script must read stdin");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "started\n");
}

/// The park-then-die race end to end (card 01KZ07Q0PX, specimen e883a2db
/// 2026-08-01): a fake claude binary rejects the first turn on a rate
/// limit and DIES with the rejection. The armed park must hold the
/// session resident through the backend terminal, leave the
/// daemon-restart-survivable meta on disk while parked (the exact
/// predicate the boot sweep's `midwork_class` candidates on), and at the
/// reset respawn the backend resume-attached and deliver the parked
/// re-send to completion. Unix-only for the /bin/sh fake; the underlying
/// seams carry platform-neutral unit pins.
#[cfg(unix)]
#[tokio::test]
async fn limit_park_survives_backend_death_and_resumes_at_reset() {
    let rig = TestRig::new();
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // The fake claude: the FIRST spawn (no `--resume` argv — the session's
    // fresh backend) waits for the first user message, announces a
    // rejected five_hour window resetting ~15s out, ends the turn with
    // the limit-text error result, and exits — the death rattle. The
    // wake's respawn carries `--resume <id>` (resume-attached by
    // construction), and that argv discriminates run 2: answer the parked
    // re-send with a clean result and stay alive reading stdin. Argv
    // keying over a marker file is deliberate: it needs no external
    // binaries and no filesystem state, so a platform's extra probe spawn
    // of the command (observed on the Linux leg, where a marker-file
    // discriminator was consumed before the session's real spawn) cannot
    // desynchronize the runs — auth probes return before the turn script,
    // and other stdin-less probes die at `read` with zero side effects.
    // The reset clock starts only after the wrapper is fully up and
    // delivering, so the 15s window prices in a loaded CI box: only the
    // wrapper's own line-drain sits between the fake's emit and the park
    // arming.
    let fake = rig.home.path().join("fake-claude.sh");
    write_fake_claude(
        &fake,
        concat!(
            "SID=\"11111111-2222-4333-8444-555555555555\"\n",
            "resumed=0\n",
            "for a in \"$@\"; do\n",
            "  [ \"$a\" = \"--resume\" ] && resumed=1\n",
            "done\n",
            "read -r _line || exit 1\n",
            "printf '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"%s\",\"model\":\"fake-sonnet\",\"permissionMode\":\"default\",\"tools\":[],\"cwd\":\".\"}\\n' \"$SID\"\n",
            "if [ \"$resumed\" = \"0\" ]; then\n",
            "  RESET=$(( $(/bin/date +%s) + 15 ))\n",
            "  printf '{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",\"rateLimitType\":\"five_hour\",\"resetsAt\":%d},\"session_id\":\"%s\"}\\n' \"$RESET\" \"$SID\"\n",
            "  printf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"result\":\"You have hit your session limit\",\"session_id\":\"%s\"}\\n' \"$SID\"\n",
            "  exit 1\n",
            "fi\n",
            "printf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"resumed after the park wake\",\"session_id\":\"%s\"}\\n' \"$SID\"\n",
            "while read -r _line; do :; done\n",
        ),
    );

    std::fs::write(
        rig.project.path().join("intendant.toml"),
        format!("[agent.claude_code]\ncommand = \"{}\"\n", fake.display()),
    )
    .expect("write project config");

    let mut cmd = rig.command();
    cmd.env("INTENDANT_LIMIT_PARK_JITTER_SECS", "0")
        .stdin(Stdio::piped())
        .args([
            "--no-web",
            "--json",
            "--agent",
            "claude-code",
            "park race task",
        ]);
    let mut child = cmd.spawn().expect("spawn intendant");
    // Hold stdin open for the whole run: the --json stdin reader owns a
    // follow-up sender, so the parked idle wait survives instead of
    // ending on a closed follow-up channel.
    let _stdin = child.stdin.take().expect("piped stdin");

    // Phase 1: the park arms and then HOLDS through the backend's death
    // (the terminal classification differs by which death signal lands —
    // Terminated event or channel close — and the shared hold line
    // covers both).
    let logs = poll_until(
        "the armed park holding through the backend terminal",
        RUN_TIMEOUT,
        || async {
            let logs = rig.session_logs();
            (logs.contains("Rate-limited — parked")
                && logs.contains("holds through a backend terminal while parked"))
            .then_some(logs)
        },
        || tail(&rig.session_logs(), 4000),
    )
    .await;
    assert!(
        !logs.contains("session_end"),
        "the session must stay resident while parked:\n{}",
        tail(&logs, 4000)
    );

    // The daemon-restart-survival shape, read mid-park exactly as a boot
    // sweep would: the durable meta advertises the pending park under a
    // non-completed status (`midwork_class`'s candidate predicate, pinned
    // in boot_readopt's unit tests against these same bytes).
    let meta = park_meta_of(&rig).expect("a session meta with a limit park");
    assert_eq!(meta["limit_park"]["has_pending"], true, "meta: {meta}");
    assert_ne!(meta["status"], "completed", "meta: {meta}");

    // Phase 2: the wake respawns the dead backend resume-attached and
    // the parked re-send completes on the fresh process.
    poll_until(
        "the wake respawn and the delivered parked message",
        RUN_TIMEOUT,
        || async {
            let logs = rig.session_logs();
            (logs.contains("resume-attached to deliver the parked message")
                && logs.contains("elapsed — re-sending the parked message")
                && logs.contains("resumed after the park wake"))
            .then_some(())
        },
        || tail(&rig.session_logs(), 4000),
    )
    .await;
    // The delivered wake released the park: the durable marker is gone.
    let meta = park_meta_of(&rig);
    assert!(
        meta.is_none(),
        "the delivered wake clears the durable park marker: {meta:?}"
    );

    child.kill().await.ok();
}

/// The mid-turn-reload swallowed-by-limit-exit race end to end (card
/// 01KZ0HVNCM, specimen 2c6ea80d 2026-08-02): a reload-credentials
/// request lands MID-TURN on a daemon-supervised claude-code session —
/// the deferral lane interrupts the backend and defers the respawn to
/// the turn's end — and the turn then exits on a rate-limit rejection
/// whose reset sits an hour out (the OLD account's window). The deferred
/// reload must survive that exit: the wrapper respawns resume-attached
/// on the fresh credential store and the synthesized continuation
/// re-drives the cut work immediately, instead of parking until the
/// stale reset (the specimen parked 3h46m on an account the owner had
/// already rotated away from, with the fresh store sitting unread).
/// The turn is a backend-started round observed from idle — the exact
/// specimen lane, where the pre-fix loop swallowed the deferral because
/// only the top of the outer loop consumed it. Unix-only for the /bin/sh
/// fake; run 2 is discriminated by `--resume` argv keying like the
/// park-then-die e2e above.
#[cfg(unix)]
#[tokio::test]
async fn midturn_reload_survives_limit_exit_and_respawns_on_fresh_credentials() {
    use futures_util::SinkExt;

    let rig = TestRig::new();
    let script = serde_json::json!({ "profiles": [] });

    // The fake claude. Run 1 (no `--resume`): answer the task turn
    // cleanly, then start a SPONTANEOUS round (an assistant event while
    // the wrapper idles — enters the observe drain and marks the round
    // started), hold that turn open until the test's go-marker appears
    // (the test writes it only after the reload deferral armed
    // mid-turn), then exit the turn on a five_hour rejection resetting
    // an hour out. Stays alive reading stdin — the specimen's backend
    // survived its rejection; dying here would smear this into the
    // park-then-die class instead. The `claimed` mkdir is a first-spawn
    // mutex: create_session retries on a saturated boot could spawn a
    // twin, and an unclaimed twin running the choreography would arm an
    // honest park that breaks the no-park asserts — losers idle inert.
    // Run 2 (`--resume`, the reload's respawn by construction): answer
    // whatever arrives first — the synthesized continuation — with the
    // proof text and stay alive.
    let fake = rig.home.path().join("fake-claude.sh");
    let go_marker = rig.home.path().join("reload-go");
    let claim = rig.home.path().join("choreography-claim");
    write_fake_claude(
        &fake,
        &format!(
            concat!(
                "SID=\"21111111-2222-4333-8444-555555555555\"\n",
                "resumed=0\n",
                "for a in \"$@\"; do\n",
                "  [ \"$a\" = \"--resume\" ] && resumed=1\n",
                "done\n",
                "read -r _line || exit 1\n",
                "printf '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"%s\",\"model\":\"fake-sonnet\",\"permissionMode\":\"default\",\"tools\":[],\"cwd\":\".\"}}\\n' \"$SID\"\n",
                "if [ \"$resumed\" = \"0\" ]; then\n",
                "  printf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"turn one done\",\"session_id\":\"%s\"}}\\n' \"$SID\"\n",
                "  /bin/sleep 1\n",
                "  if ! /bin/mkdir {claim} 2>/dev/null; then\n",
                "    while read -r _line; do :; done\n",
                "    exit 0\n",
                "  fi\n",
                "  printf '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"observed work in flight\"}}]}},\"session_id\":\"%s\"}}\\n' \"$SID\"\n",
                "  while [ ! -e {go} ]; do /bin/sleep 0.1; done\n",
                "  RESET=$(( $(/bin/date +%s) + 3600 ))\n",
                "  printf '{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"rejected\",\"rateLimitType\":\"five_hour\",\"resetsAt\":%d}},\"session_id\":\"%s\"}}\\n' \"$RESET\" \"$SID\"\n",
                "  printf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"result\":\"You have hit your session limit\",\"session_id\":\"%s\"}}\\n' \"$SID\"\n",
                "  while read -r _line; do :; done\n",
                "  exit 0\n",
                "fi\n",
                "printf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"resumed on fresh credentials after the swallowed reload\",\"session_id\":\"%s\"}}\\n' \"$SID\"\n",
                "while read -r _line; do :; done\n",
            ),
            claim = claim.display(),
            go = go_marker.display(),
        ),
    );

    let client = reqwest::Client::new();
    let mut daemon = spawn_daemon_on_rig(&client, rig, &script, false).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={}",
        daemon.port,
        daemon.loopback_token()
    ))
    .await
    .expect("connect /ws");

    // The very first control message can race daemon startup on a
    // saturated box, so retry until session_started (the mkdir claim in
    // the fake keeps a retry-spawned twin inert).
    let mut started = None;
    for _ in 0..6 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "midturn reload race task",
                "agent": "claude-code",
                "agent_command": daemon.rig.home.path().join("fake-claude.sh").to_string_lossy(),
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send claude-code create_session");
        started = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("session_started")
                && json
                    .get("task")
                    .and_then(|v| v.as_str())
                    .is_some_and(|task| task.contains("midturn reload race"))
        })
        .await;
        if started.is_some() {
            break;
        }
    }
    let started = started.unwrap_or_else(|| {
        panic!(
            "claude-code create_session never started; daemon log:\n{}",
            daemon.log_tail()
        )
    });
    let session_id = started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("session_started carries a session id")
        .to_string();

    // Phase 1: the spontaneous round is live in the observe drain.
    poll_until(
        "the backend-started round observed from idle",
        RUN_TIMEOUT,
        || async {
            let logs = daemon.rig.session_logs();
            logs.contains("observed work in flight").then_some(())
        },
        || tail(&daemon.rig.session_logs(), 4000),
    )
    .await;

    // Phase 2: the reload lands MID-TURN — the deferral lane interrupts
    // the backend and parks the respawn on the turn's end.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "reload_credentials",
            "session_id": session_id,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send reload_credentials");
    poll_until(
        "the mid-turn reload deferral",
        RUN_TIMEOUT,
        || async {
            let logs = daemon.rig.session_logs();
            logs.contains("Reload-credentials requested mid-turn")
                .then_some(())
        },
        || tail(&daemon.rig.session_logs(), 4000),
    )
    .await;

    // Phase 3: release the fake — the deferred turn now exits on the
    // OLD account's five_hour rejection (reset an hour out).
    std::fs::write(&go_marker, b"go").expect("write go marker");

    // Phase 4: the deferral survives the limit exit — the wrapper
    // respawns on the fresh store and the synthesized continuation
    // re-drives the cut work to completion on run 2.
    let logs = poll_until(
        "the reload respawn and the delivered continuation",
        RUN_TIMEOUT,
        || async {
            let logs = daemon.rig.session_logs();
            (logs.contains("Credential reload complete")
                && logs.contains("queued a continuation")
                && logs.contains("resumed on fresh credentials after the swallowed reload"))
            .then_some(logs)
        },
        || tail(&daemon.rig.session_logs(), 4000),
    )
    .await;

    // The race's losing outcome never happens: no park on the old
    // account's window — neither the in-memory arm's log row nor the
    // durable meta marker the boot sweep would readopt.
    assert!(
        !logs.contains("Rate-limited — parked"),
        "the deferred reload must preempt the stale-window park:\n{}",
        tail(&logs, 4000)
    );
    let meta = park_meta_of(&daemon.rig);
    assert!(
        meta.is_none(),
        "no durable park marker may survive the rescued exit: {meta:?}"
    );

    daemon.child.kill().await.ok();
}

/// Capacity slice-1 acceptance: with the resident bound pinned to 1, a
/// second admission is honestly refused-or-queued and a queued admission
/// fires when headroom returns. The holder session occupies the only
/// slot on a mock-script barrier; a fork attempt refuses with the stable
/// `capacity_deferred:` prefix naming the bound; an undelegated create
/// queues with a visible position on the `capacity_state` view; stopping
/// the holder frees the slot and the queued create starts and completes.
#[tokio::test]
async fn capacity_bound_refuses_forks_and_queues_creates_until_headroom() {
    use futures_util::SinkExt;

    let client = reqwest::Client::new();
    let rig = TestRig::new();
    // Project marker: the daemon roots itself in the rig project like
    // spawn_daemon_on_rig's daemons.
    std::fs::write(rig.project.path().join("intendant.toml"), "").expect("project marker");
    let barrier = rig.home.path().join("release-holder");
    rig.write_script(&serde_json::json!({
        "profiles": [
            { "match": "capacity-holder", "steps": [
                { "content": "Holding the only capacity slot.",
                  "wait_for_file": barrier },
                { "content": "Done holding.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "holder complete" } }] }
            ]},
            { "match": "capacity-queued", "steps": [
                { "content": "Admitted after the slot freed.",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "queued admission complete" } }] }
            ]},
            { "steps": [
                { "content": "fallback profile (unexpected session)",
                  "tool_calls": [{ "name": "signal_done",
                                   "arguments": { "message": "unexpected session" } }] }
            ]}
        ]
    }));
    let daemon = spawn_co_daemon(
        &client,
        &rig,
        "capacity-daemon.log",
        &[("INTENDANT_CAPACITY_MAX_RESIDENT", "1")],
        &[],
    )
    .await;
    let log_path = rig.home.path().join("capacity-daemon.log");
    let daemon_log = move || {
        let contents = std::fs::read_to_string(&log_path).unwrap_or_default();
        tail(&contents, 4000)
    };
    let token = rig_loopback_token(&rig, daemon.port);
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{}/ws?token={token}",
        daemon.port
    ))
    .await
    .expect("ws connect");

    // The holder takes the only slot. The first control message can race
    // the supervisor's bus subscription in the boot window — re-send
    // after a quiet 30s (registration is subsecond once subscribed, so a
    // quiet window means the send was lost, not slow).
    let mut started = None;
    for _ in 0..4 {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "action": "create_session",
                "task": "capacity-holder — occupy the only resident slot",
                "direct": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send holder create");
        started = next_matching_ws_event(&mut ws, Duration::from_secs(30), |json| {
            json.get("event").and_then(|v| v.as_str()) == Some("session_started")
                && json
                    .get("task")
                    .and_then(|v| v.as_str())
                    .is_some_and(|task| task.contains("capacity-holder"))
        })
        .await;
        if started.is_some() {
            break;
        }
    }
    let started = started.unwrap_or_else(|| {
        panic!(
            "holder session never started; daemon log:\n{}",
            daemon_log()
        )
    });
    let holder_id = started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("holder session id")
        .to_string();

    // A fork is an additional resident session: at the bound it refuses
    // with the stable prefix, naming the bound.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "fork_session_at_anchor",
            "source": "intendant",
            "session_id": holder_id,
            "anchor": { "kind": "head" },
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send fork attempt");
    let refusal = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("loop_error")
            && json
                .get("message")
                .and_then(|v| v.as_str())
                .is_some_and(|message| message.starts_with("capacity_deferred:"))
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "fork at the bound never refused with the capacity prefix; daemon log:\n{}",
            daemon_log()
        )
    });
    let refusal_message = refusal
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(
        refusal_message.contains("1 of 1"),
        "the refusal names the bound: {refusal_message}"
    );

    // An undelegated create queues with an honest position on the view.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "action": "create_session",
            "task": "capacity-queued — wait for headroom",
            "direct": true,
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send queued create");
    let queued_view = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("capacity_state")
            && json
                .get("view")
                .and_then(|view| view.get("queued"))
                .and_then(|v| v.as_u64())
                == Some(1)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "the queued create never surfaced on the capacity view; daemon log:\n{}",
            daemon_log()
        )
    });
    let position = queued_view
        .get("view")
        .and_then(|view| view.get("queue"))
        .and_then(|rows| rows.get(0))
        .and_then(|row| row.get("position"))
        .and_then(|v| v.as_u64());
    assert_eq!(
        position,
        Some(1),
        "the queue row names position 1: {queued_view}"
    );

    // Release the holder and stop it: the slot frees, the queue drains
    // (queued back to 0), and the held create starts and completes.
    std::fs::write(&barrier, "go").expect("release barrier");
    complete_and_stop_session(&mut ws, &holder_id, &daemon_log).await;
    next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("capacity_state")
            && json
                .get("view")
                .and_then(|view| view.get("queued"))
                .and_then(|v| v.as_u64())
                == Some(0)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "the queue never drained after the slot freed; daemon log:\n{}",
            daemon_log()
        )
    });
    let queued_started = next_matching_ws_event(&mut ws, RUN_TIMEOUT, |json| {
        json.get("event").and_then(|v| v.as_str()) == Some("session_started")
            && json
                .get("task")
                .and_then(|v| v.as_str())
                .is_some_and(|task| task.contains("capacity-queued"))
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "the queued admission never fired after headroom returned; daemon log:\n{}",
            daemon_log()
        )
    });
    let queued_id = queued_started
        .get("session_id")
        .and_then(|v| v.as_str())
        .expect("queued session id")
        .to_string();
    complete_and_stop_session(&mut ws, &queued_id, &daemon_log).await;
}

/// The auth-lapse classification end to end (card 01KZCSD1972XYH1PVKZ9A91WN9,
/// the 2026-08-07T00:00Z nightly): a fake claude whose turn output is an
/// auth-shaped failure — a 401 stderr line plus the error result envelope —
/// must surface the ONE named honest state ("… sign in from the Vault tab",
/// with the credential-file-missing flavor where the probe can prove
/// absence) while the raw lines keep flowing to the session log, and the
/// zero-turn round must end FAILED with the named reason instead of a
/// success-shaped completion. Unix-only for the /bin/sh fake; the
/// classifier, copy, fold, and supersede rules carry platform-neutral
/// unit pins.
#[cfg(unix)]
#[tokio::test]
async fn backend_auth_failure_classifies_to_the_named_signed_out_state() {
    let rig = TestRig::new();
    rig.write_script(&serde_json::json!({ "profiles": [] }));

    // The fake claude passes the local auth probe, then answers the first
    // turn with a 401 stderr line (the reconnect-storm shape) and the
    // auth-error result envelope, then stays alive reading stdin — the
    // round must die on the CLASSIFIED
    // fatal through the grace path, not on a process-exit terminal
    // racing it.
    let fake = rig.home.path().join("fake-claude.sh");
    write_fake_claude(
        &fake,
        concat!(
            "SID=\"21111111-2222-4333-8444-555555555555\"\n",
            "read -r _line || exit 1\n",
            "printf '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"%s\",\"model\":\"fake-sonnet\",\"permissionMode\":\"default\",\"tools\":[],\"cwd\":\".\"}\\n' \"$SID\"\n",
            "echo 'failed to connect to websocket: HTTP error: 401 Unauthorized, url: wss://api.example.com/v1/responses' >&2\n",
            "printf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"result\":\"unexpected status 401 Unauthorized: Missing bearer or basic authentication in header\",\"session_id\":\"%s\"}\\n' \"$SID\"\n",
            "while read -r _line; do :; done\n",
        ),
    );

    std::fs::write(
        rig.project.path().join("intendant.toml"),
        format!("[agent.claude_code]\ncommand = \"{}\"\n", fake.display()),
    )
    .expect("write project config");

    let mut cmd = rig.command();
    cmd.stdin(Stdio::piped()).args([
        "--no-web",
        "--json",
        "--agent",
        "claude-code",
        "auth lapse task",
    ]);
    let mut child = cmd.spawn().expect("spawn intendant");
    let _stdin = child.stdin.take().expect("piped stdin");

    let logs = poll_until(
        "the named signed-out state and the failed terminal",
        RUN_TIMEOUT,
        || async {
            let logs = rig.session_logs();
            (logs.contains("sign in from the Vault tab")
                && logs.contains("External agent round failed before any turn completed"))
            .then_some(logs)
        },
        || tail(&rig.session_logs(), 4000),
    )
    .await;

    // Log truth untouched: the raw 401 lines (stderr and the wire error)
    // still flow to the session log alongside the classification.
    assert!(
        logs.contains("401 Unauthorized"),
        "raw auth lines must stay in the session log:\n{}",
        tail(&logs, 4000)
    );
    // The named copy is the round's honest cause (not the raw refusal):
    // the failed-terminal row carries it.
    assert!(
        logs.contains("External agent round failed before any turn completed: Claude Code"),
        "the failed terminal must carry the named signed-out reason:\n{}",
        tail(&logs, 4000)
    );

    child.kill().await.ok();
}

/// Exercise real HTTP admission and task serialization against an isolated,
/// synthetic-display daemon. The explicit unattached host fails locally: no
/// provider acquisition, remote command execution or external network is used.
#[tokio::test]
async fn http_tasks_negotiate_fail_poll_isolate_and_delete_on_the_wire() {
    use serde_json::{json, Value};
    let plain = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let mut daemon = spawn_daemon(&plain, &json!({"profiles":[]})).await;
    let client = daemon.authed_client();
    let url = format!("http://127.0.0.1:{}/mcp", daemon.port);
    let post = |method: &str, params: Value, session: Option<&str>| {
        let request = client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/json")
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}));
        match session {
            Some(id) => request.header("Mcp-Session-Id", id),
            None => request,
        }
    };
    let legacy = post("initialize", json!({"protocolVersion":"2025-06-18", "capabilities":{}, "clientInfo":{"name":"wire-fixture","version":"1"}}), None).send().await.unwrap();
    assert_eq!(legacy.status(), 200);
    assert!(!legacy.headers().contains_key("mcp-session-id"));
    let legacy: Value = legacy.json().await.unwrap();
    assert!(legacy["result"]["capabilities"].get("extensions").is_none());

    let mut sessions = Vec::new();
    for _ in 0..2 {
        let response = post("initialize", json!({"protocolVersion":"2025-06-18", "capabilities":{"extensions":{"io.modelcontextprotocol/tasks":{}}}, "clientInfo":{"name":"wire-fixture","version":"1"}}), None).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let id = response
            .headers()
            .get("mcp-session-id")
            .expect("negotiated session header")
            .to_str()
            .unwrap()
            .to_owned();
        let body: Value = response.json().await.unwrap();
        assert!(body["result"]["capabilities"]["extensions"]
            .get("io.modelcontextprotocol/tasks")
            .is_some());
        assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
        let initialized = client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .header("Mcp-Session-Id", &id)
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(initialized.status(), 202);
        sessions.push(id);
    }
    assert_ne!(sessions[0], sessions[1]);
    let first = sessions[0].as_str();
    let second = sessions[1].as_str();
    let started: Value = post("tools/call", json!({"name":"remote_command","arguments":{"op":"start","host":"cloud:wire-fixture-unattached","argv":["fixture-never-executed"],"expected_revision":"0123456","timeout_s":1}}), Some(first)).send().await.unwrap().json().await.unwrap();
    assert_eq!(started["result"]["resultType"], "task", "{started}");
    let task_id = started["result"]["taskId"].as_str().expect("task ID");
    let query = json!({"taskId":task_id});
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let result: Value = post("tasks/get", query.clone(), Some(first))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(result.get("error").is_none(), "{result}");
        if result["result"]["status"] == "failed" {
            assert!(result["result"]["error"]["message"].is_string(), "{result}");
            assert_eq!(result["result"]["error"]["data"]["job"]["state"], "failed");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "task failed to terminate: {result}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let other: Value = post("tasks/get", query.clone(), Some(second))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(other["error"]["code"], -32602, "{other}");
    let unauthenticated = plain
        .post(&url)
        .header("Mcp-Session-Id", first)
        .json(&json!({"id":2,"method":"tasks/get","params":query}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        unauthenticated.status(),
        401,
        "session ID is not a credential"
    );
    let legacy_call: Value = post(
        "tools/call",
        json!({"name":"remote_command","arguments":{"op":"status","job_id":"not-found"}}),
        None,
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(legacy_call["result"]["resultType"], "complete");
    assert!(legacy_call["result"].get("taskId").is_none());
    for session in &sessions {
        let closed = client
            .delete(&url)
            .timeout(Duration::from_secs(15))
            .header("Mcp-Session-Id", session)
            .send()
            .await
            .unwrap();
        assert_eq!(closed.status(), 202);
        let replay = post("tasks/get", query.clone(), Some(session))
            .send()
            .await
            .unwrap();
        assert_eq!(
            replay.status(),
            404,
            "deleted session is no longer routable"
        );
    }
    let stateless_delete = client
        .delete(&url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .unwrap();
    assert_eq!(stateless_delete.status(), 405);
    daemon
        .child
        .kill()
        .await
        .expect("stop and reap test daemon");
}

/// Revocation must be enforced before session activity, including notifications
/// that do not pass through a tool-operation gate. A second real daemon with
/// the same loopback grant must remain authorized in its separate state root.
#[tokio::test]
async fn http_tasks_revocation_denies_session_notifications_on_the_wire() {
    use serde_json::{json, Value};
    let plain = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let mut daemon = spawn_daemon(&plain, &json!({"profiles":[]})).await;
    let mut sibling = spawn_daemon(&plain, &json!({"profiles":[]})).await;
    let client = daemon.authed_client();
    let sibling_client = sibling.authed_client();
    let base = format!("http://127.0.0.1:{}", daemon.port);
    let mcp = format!("{base}/mcp");
    let sibling_mcp = format!("http://127.0.0.1:{}/mcp", sibling.port);
    let grant = |client: &reqwest::Client, port: u16, status: &str| {
        client
            .post(format!(
                "http://127.0.0.1:{port}/api/access/iam/user-client-grants"
            ))
            .timeout(Duration::from_secs(15))
            .json(&json!({"kind":"local_process", "role_id":"role:root", "status":status}))
    };
    let original: Value = grant(&client, daemon.port, "active")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sibling_grant: Value = grant(&sibling_client, sibling.port, "active")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    // These identifiers are deliberately identical. Isolation must come from
    // the state roots, not from test-specific principal or grant names.
    assert!(original["grant"]["id"].is_string(), "{original}");
    assert_eq!(original["grant"]["id"], sibling_grant["grant"]["id"]);
    let iam_path = |rig: &TestRig| {
        rig.home
            .path()
            .join(".intendant")
            .join("access-certs")
            .join("iam.json")
    };
    let daemon_iam = iam_path(&daemon.rig);
    let sibling_iam = iam_path(&sibling.rig);
    assert_ne!(daemon_iam, sibling_iam);
    let read_iam = |path: &Path| {
        std::fs::read(path).unwrap_or_else(|e| {
            panic!(
                "IAM must be inside the fixture root {}: {e}",
                path.display()
            )
        })
    };
    let daemon_iam_before = read_iam(&daemon_iam);
    let sibling_iam_before = read_iam(&sibling_iam);

    let initialize = |client: &reqwest::Client, url: &str| {
        client.post(url).timeout(Duration::from_secs(15)).json(
            &json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                "protocolVersion":"2025-06-18",
                "capabilities":{"extensions":{"io.modelcontextprotocol/tasks":{}}},
                "clientInfo":{"name":"revocation-fixture", "version":"1"}
            }}),
        )
    };
    let response = initialize(&client, &mcp)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let session = response
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let _: Value = response.json().await.unwrap();
    let response = initialize(&sibling_client, &sibling_mcp)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let sibling_session = response
        .headers()
        .get("mcp-session-id")
        .expect("sibling negotiated a Tasks session before revocation")
        .to_str()
        .unwrap()
        .to_string();
    let _: Value = response.json().await.unwrap();
    let revoked: Value = grant(&client, daemon.port, "revoked")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(original["grant"]["id"], revoked["grant"]["id"]);
    assert_ne!(
        read_iam(&daemon_iam),
        daemon_iam_before,
        "revocation must persist on A"
    );
    assert_eq!(
        read_iam(&sibling_iam),
        sibling_iam_before,
        "A must not rewrite B's IAM"
    );

    for method in [
        "notifications/progress",
        "notifications/initialized",
        "tools/list",
        "tasks/get",
    ] {
        let mut body = json!({"jsonrpc":"2.0", "method":method, "params":{"taskId":"unknown"}});
        if !method.starts_with("notifications/") {
            body["id"] = json!(2);
        }
        let response = client
            .post(&mcp)
            .timeout(Duration::from_secs(15))
            .header("Mcp-Session-Id", &session)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            403,
            "{method} must not renew a revoked session"
        );
        assert!(!response.headers().contains_key("mcp-session-id"));
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], -32603, "{method}: {body}");
    }
    let denied_delete = client
        .delete(&mcp)
        .timeout(Duration::from_secs(15))
        .header("Mcp-Session-Id", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_delete.status(), 403);

    // While A remains revoked, B's existing Tasks session and a fresh ctl
    // agenda write both traverse real authorization successfully. No re-grant
    // on B and no retries can conceal a shared access store.
    let response = sibling_client
        .post(&sibling_mcp)
        .timeout(Duration::from_secs(15))
        .header("Mcp-Session-Id", &sibling_session)
        .json(&json!({"jsonrpc":"2.0", "method":"notifications/progress"}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 202, "revoking A must not deny B's session: {body}");
    let added = ctl(
        &sibling,
        &[
            "--json",
            "agenda",
            "add",
            "unaffected-by-sibling-revocation",
            "--task",
        ],
    )
    .await;
    let _item_id = minted_item_id(&added);
    assert_eq!(
        read_iam(&sibling_iam),
        sibling_iam_before,
        "B's IAM must stay unchanged"
    );

    // Revocation does not break ordinary initialization or allocate Tasks.
    let response = initialize(&client, &mcp)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(!response.headers().contains_key("mcp-session-id"));
    let body: Value = response.json().await.unwrap();
    assert!(body["result"]["capabilities"].get("extensions").is_none());

    // Explicitly restoring the same fixture grant proves denied requests and
    // DELETE did not remove/cancel the session as an unauthorized side effect.
    let restored: Value = grant(&client, daemon.port, "active")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(original["grant"]["id"], restored["grant"]["id"]);
    let resumed = client
        .post(&mcp)
        .timeout(Duration::from_secs(15))
        .header("Mcp-Session-Id", &session)
        .json(&json!({"jsonrpc":"2.0", "method":"notifications/progress"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resumed.status(), 202);
    let closed = client
        .delete(&mcp)
        .timeout(Duration::from_secs(15))
        .header("Mcp-Session-Id", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status(), 202);
    daemon
        .child
        .kill()
        .await
        .expect("stop and reap test daemon");
    sibling
        .child
        .kill()
        .await
        .expect("stop and reap sibling daemon");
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
