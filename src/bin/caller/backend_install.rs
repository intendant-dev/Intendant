//! Owner-facing per-backend CLI install lane (the Vault cards' Install
//! button, deferred from the #791 wave).
//!
//! Daemon-runs-installers is arbitrary code execution, so the whole lane
//! is built around the approval rail:
//!
//! 1. The **install-command matrix** below is the single declaration of
//!    each backend's official installer per platform. The served
//!    `/api/external-agents` payload, the dashboard button availability,
//!    and the approval-wall copy all derive from it (derive-don't-mirror).
//! 2. `POST /api/external-agents/install` (Settings-grade — hosted
//!    provenance `role:none` never reaches it, like the skills S3/S4
//!    walls) **proposes**: it never executes. Under the CommandExec wall
//!    conventions the proposal consults the daemon's live autonomy state:
//!    a Deny rule covering shell execution refuses by name with nothing
//!    raised; Low/Medium raise an `ApprovalRequired` on the shared rail
//!    (category `command_exec`, the exact command verbatim in the
//!    preview); High/Full — where the dial says commands run unprompted —
//!    run the owner's clicked command directly, exactly as the native
//!    loop would.
//! 3. On approval the command runs through the **sandboxed runtime lane**
//!    (`agent_runner::run_install_batch`): the keyless `intendant-runtime`
//!    executor with its provider-key and host-credential env scrub, and on
//!    macOS the sensitive-directory Seatbelt profile. The per-session
//!    *write* restriction is deliberately not applied — installers write
//!    package prefixes (`~/.local/bin`, npm/brew trees) by definition, and
//!    a write set scoped to session grants would fail every install by
//!    construction. Full output lands under
//!    `<state root>/logs/installs/<backend>-<ts>/`, and the outcome
//!    (exit code, output tail, log path) surfaces honestly on the card.
//! 4. The resolution waiter mirrors the live-audio consent gate: it
//!    observes `AppEvent::ControlCommand` approval verbs on the bus, and
//!    the session supervisor consults [`install_pending`] before warning
//!    about an approval id it does not own.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use crate::autonomy::{ActionCategory, ApprovalRule, AutonomyState};
use crate::event::{AppEvent, ControlMsg, EventBus};
use crate::external_agent::AgentBackend;

// ---------------------------------------------------------------------------
// The install-command matrix (declared ONCE; everything else derives)
// ---------------------------------------------------------------------------

/// Platform axis of the matrix. Compile-time: a daemon only ever serves
/// (and executes) its own platform's lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallPlatform {
    MacOs,
    Linux,
    Windows,
}

impl InstallPlatform {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }

    /// The platform this daemon runs on. `None` on an untargeted OS —
    /// the matrix then has no lane and the button honestly never renders.
    pub(crate) fn current() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::MacOs)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else if cfg!(windows) {
            Some(Self::Windows)
        } else {
            None
        }
    }
}

/// One cell of the matrix: the official, vendor-documented install
/// command for `backend` on `platform`, verbatim as the approval wall
/// announces and the runtime executes it — plus the destination
/// directories that installer places the CLI's launcher in.
pub(crate) struct InstallLane {
    pub(crate) backend: AgentBackend,
    pub(crate) platform: InstallPlatform,
    pub(crate) command: &'static str,
    /// Where the declared installer lands the launcher: home-relative
    /// directories (components `/`-separated; joined per component so
    /// Windows paths come out native), in search priority order. This is
    /// the declaration backend *detection and launch* resolve through
    /// when the daemon's inherited `PATH` misses — the daemon commonly
    /// boots from launchd/a service with a minimal PATH, and an installer
    /// that patched the owner's shell rc can never reach an
    /// already-running daemon. The narrowed genuinely-not-found PATH hint
    /// derives its named location from the same cell.
    pub(crate) dest_dirs: &'static [&'static str],
}

/// The matrix. Sources ([external] claims, fetched 2026-08-08;
/// destination dirs re-verified against the live install scripts
/// 2026-08-11):
///
/// - **Claude Code** — code.claude.com/docs/en/setup, "Native Install
///   (Recommended)": `curl -fsSL https://claude.ai/install.sh | bash`
///   (macOS/Linux/WSL); the Windows CMD lane is the vendor's own CMD tab
///   (the runtime's Windows shell is `cmd.exe /C`). npm/brew/winget lanes
///   exist but the native installer is the documented primary. Both
///   lanes download the versioned binary and run its own `claude
///   install`, which lands the launcher in `~/.local/bin`
///   (`%USERPROFILE%\.local\bin` on Windows; versions live under
///   `~/.claude`).
/// - **Codex** — github.com/openai/codex README: shell installer
///   `curl -fsSL https://chatgpt.com/codex/install.sh | sh` (macOS/Linux)
///   and the vendor's own PowerShell one-liner for Windows (documented in
///   the exact `powershell -ExecutionPolicy ByPass -c "…"` form, which is
///   cmd.exe-invokable). npm (`npm install -g @openai/codex`) and
///   `brew install --cask codex` are documented alternatives. install.sh
///   symlinks the launcher into `BIN_DIR="${CODEX_INSTALL_DIR:-$HOME/.local/bin}"`
///   (releases under `~/.codex`); install.ps1's default visible bin dir
///   is `$env:LOCALAPPDATA\Programs\OpenAI\Codex\bin` (declared here via
///   LOCALAPPDATA's home-relative default — a registry-redirected
///   LOCALAPPDATA falls back to the PATH rung).
/// - **Kimi Code** — moonshotai.github.io/kimi-code getting-started:
///   install script (recommended, no Node required)
///   `curl -fsSL https://code.kimi.ai/kimi-code/install.sh | bash`;
///   Windows is the vendor's `irm https://code.kimi.ai/kimi-code/install.ps1 | iex`
///   PowerShell lane, wrapped for the runtime's cmd.exe shell the same
///   way the Codex vendor documents theirs. npm alternative:
///   `npm install -g @moonshot-ai/kimi-code`. Both scripts default
///   `KIMI_INSTALL_DIR` to `~/.kimi-code` and land the launcher in its
///   `bin/` (the 2026-08-11 owner e2e incident: the installer succeeded
///   into `~/.kimi-code/bin` and patched `~/.zshrc`, which an
///   already-running daemon can never inherit).
/// - Pi and Antigravity publish native installers for all three hosts.
///   Each uses its own latest channel. Run the Unix pipelines with pipefail
///   so a failed download cannot register as a successful empty install.
const INSTALL_MATRIX: &[InstallLane] = &[
    InstallLane {
        backend: AgentBackend::ClaudeCode,
        platform: InstallPlatform::MacOs,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://claude.ai/install.sh | bash'",
        dest_dirs: &[".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::ClaudeCode,
        platform: InstallPlatform::Linux,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://claude.ai/install.sh | bash'",
        dest_dirs: &[".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::ClaudeCode,
        platform: InstallPlatform::Windows,
        command: "curl -fsSL https://claude.ai/install.cmd -o install.cmd && install.cmd && del install.cmd",
        dest_dirs: &[".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::Codex,
        platform: InstallPlatform::MacOs,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://chatgpt.com/codex/install.sh | sh'",
        dest_dirs: &[".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::Codex,
        platform: InstallPlatform::Linux,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://chatgpt.com/codex/install.sh | sh'",
        dest_dirs: &[".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::Codex,
        platform: InstallPlatform::Windows,
        command: "powershell -ExecutionPolicy ByPass -c \"irm https://chatgpt.com/codex/install.ps1 | iex\"",
        dest_dirs: &["AppData/Local/Programs/OpenAI/Codex/bin"],
    },
    InstallLane {
        backend: AgentBackend::Kimi,
        platform: InstallPlatform::MacOs,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://code.kimi.ai/kimi-code/install.sh | bash'",
        dest_dirs: &[".kimi-code/bin"],
    },
    InstallLane {
        backend: AgentBackend::Kimi,
        platform: InstallPlatform::Linux,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://code.kimi.ai/kimi-code/install.sh | bash'",
        dest_dirs: &[".kimi-code/bin"],
    },
    InstallLane {
        backend: AgentBackend::Kimi,
        platform: InstallPlatform::Windows,
        command: "powershell -ExecutionPolicy Bypass -c \"irm https://code.kimi.ai/kimi-code/install.ps1 | iex\"",
        dest_dirs: &[".kimi-code/bin"],
    },
    InstallLane {
        backend: AgentBackend::Pi,
        platform: InstallPlatform::MacOs,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://pi.dev/install.sh | sh'",
        dest_dirs: &[".pi/agent/bin", ".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::Pi,
        platform: InstallPlatform::Linux,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://pi.dev/install.sh | sh'",
        dest_dirs: &[".pi/agent/bin", ".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::Pi,
        platform: InstallPlatform::Windows,
        command: "powershell -NoProfile -NonInteractive -Command \"$ErrorActionPreference='Stop'; irm https://pi.dev/install.ps1 | iex\"",
        dest_dirs: &[".pi/agent/bin", "AppData/Roaming/npm"],
    },
    InstallLane {
        backend: AgentBackend::Agy,
        platform: InstallPlatform::MacOs,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://antigravity.google/cli/install.sh | bash'",
        dest_dirs: &[".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::Agy,
        platform: InstallPlatform::Linux,
        command: "bash -o pipefail -c 'curl -fsSL --proto =https --proto-redir =https https://antigravity.google/cli/install.sh | bash'",
        dest_dirs: &[".local/bin"],
    },
    InstallLane {
        backend: AgentBackend::Agy,
        platform: InstallPlatform::Windows,
        command: "powershell -NoProfile -NonInteractive -Command \"$ErrorActionPreference='Stop'; irm https://antigravity.google/cli/install.ps1 | iex\"",
        dest_dirs: &["AppData/Local/agy/bin"],
    },
];

/// The matrix cell for (`backend`, `platform`), if declared.
fn install_lane(backend: &AgentBackend, platform: InstallPlatform) -> Option<&'static InstallLane> {
    INSTALL_MATRIX
        .iter()
        .find(|lane| lane.backend == *backend && lane.platform == platform)
}

/// The install command for (`backend`, `platform`), if declared.
pub(crate) fn install_command(
    backend: &AgentBackend,
    platform: InstallPlatform,
) -> Option<&'static str> {
    install_lane(backend, platform).map(|lane| lane.command)
}

/// The declared installer destination directories for (`backend`,
/// `platform`), resolved under `home`, in search priority order. Empty
/// when the matrix has no lane (Pi, untargeted platforms). Detection and
/// launch resolve through these when the daemon's inherited `PATH`
/// misses; the genuinely-not-found hint names the first one. `home` is
/// injected (tests-are-hermetic).
pub(crate) fn declared_install_dirs(
    backend: &AgentBackend,
    platform: InstallPlatform,
    home: &std::path::Path,
) -> Vec<PathBuf> {
    install_lane(backend, platform)
        .map(|lane| {
            lane.dest_dirs
                .iter()
                .map(|spec| {
                    let mut dir = home.to_path_buf();
                    for component in spec.split('/') {
                        dir.push(component);
                    }
                    dir
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The approval-rail preview: the backend, the EXACT command verbatim on
/// its own line, and the plain sentence saying what approving does. This
/// is the whole approval-wall copy — it derives from the matrix cell and
/// nothing else re-states the command.
pub(crate) fn install_approval_preview(backend: &AgentBackend, command: &str) -> String {
    format!(
        "Install {backend}\n\n{command}\n\nIntendant will run this in a terminal session on this machine."
    )
}

// ---------------------------------------------------------------------------
// Install state registry
// ---------------------------------------------------------------------------

/// Lifecycle of one backend's install lane. `Declined` and `Refused` are
/// deliberately distinct from `Failed`: they mean **nothing executed**.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum InstallState {
    Idle,
    /// Proposed and waiting on the approval rail. Nothing has executed.
    WaitingApproval {
        approval_id: u64,
    },
    Running,
    Succeeded {
        exit_code: i32,
        output_tail: String,
        log_dir: PathBuf,
        finished_ms: u64,
    },
    Failed {
        detail: String,
        exit_code: Option<i32>,
        output_tail: String,
        log_dir: Option<PathBuf>,
        finished_ms: u64,
    },
    /// The user declined/skipped the approval, or it timed out unanswered.
    /// Nothing executed.
    Declined {
        detail: String,
        finished_ms: u64,
    },
    /// Refused before the wall (approval-policy deny, no matrix lane,
    /// unknown backend). Nothing executed and no approval was raised.
    Refused {
        detail: String,
        finished_ms: u64,
    },
}

impl InstallState {
    fn is_in_flight(&self) -> bool {
        matches!(self, Self::WaitingApproval { .. } | Self::Running)
    }
}

/// Per-backend install states, keyed by `AgentBackend::as_short_str`.
/// Injectable so tests never share the process-global map.
#[derive(Clone, Default)]
pub(crate) struct InstallRegistry(Arc<StdMutex<HashMap<String, InstallState>>>);

impl InstallRegistry {
    pub(crate) fn state(&self, backend: &AgentBackend) -> InstallState {
        self.0
            .lock()
            .ok()
            .and_then(|map| map.get(backend.as_short_str()).cloned())
            .unwrap_or(InstallState::Idle)
    }

    fn set(&self, backend: &AgentBackend, state: InstallState) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(backend.as_short_str().to_string(), state);
        }
    }
}

/// The daemon's live registry (what the gateway serves and mutates).
pub(crate) fn global_registry() -> InstallRegistry {
    static REGISTRY: OnceLock<InstallRegistry> = OnceLock::new();
    REGISTRY.get_or_init(InstallRegistry::default).clone()
}

/// Approval ids of install proposals currently blocked on a decision.
/// Same contract as `live_audio::spawn_consent_pending` /
/// `mcp::ask_user_question_pending`: the gate's own waiter resolves the
/// id, and the session supervisor consults this set so the id is not
/// misreported as unknown. Process-wide on purpose — ids are process-wide.
fn pending_install_approvals() -> &'static StdMutex<std::collections::HashSet<u64>> {
    static PENDING: OnceLock<StdMutex<std::collections::HashSet<u64>>> = OnceLock::new();
    PENDING.get_or_init(|| StdMutex::new(std::collections::HashSet::new()))
}

/// Whether `id` is an install proposal still waiting for a decision.
pub(crate) fn install_pending(id: u64) -> bool {
    pending_install_approvals()
        .lock()
        .map(|set| set.contains(&id))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Autonomy consultation (the CommandExec wall conventions)
// ---------------------------------------------------------------------------

static AUTONOMY: OnceLock<crate::autonomy::SharedAutonomy> = OnceLock::new();

/// Hand the install gate the daemon's live autonomy state. Called once at
/// startup where the shared state is built; later calls are no-ops.
pub(crate) fn register_autonomy(handle: crate::autonomy::SharedAutonomy) {
    let _ = AUTONOMY.set(handle);
}

/// What the proposal does next, per the CommandExec wall conventions at
/// daemon scope (session `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallGateDecision {
    /// A Deny rule covers shell execution: refuse by name, raise nothing.
    Refused(String),
    /// Low/Medium: raise the approval wall and wait.
    Wall,
    /// High/Full: the dial says commands run unprompted — the click is
    /// the human act; run the announced command directly.
    Run,
}

/// Pure decision over an autonomy snapshot — pinned exhaustively in tests.
pub(crate) fn install_gate_decision(state: &AutonomyState) -> InstallGateDecision {
    if state
        .effective_rules(None)
        .rule_for(ActionCategory::CommandExec)
        == ApprovalRule::Deny
    {
        return InstallGateDecision::Refused(
            "Denied by approval policy: an [approval] deny rule covers shell execution on this \
             daemon, so the installer was not proposed."
                .to_string(),
        );
    }
    if state.needs_approval(None, ActionCategory::CommandExec) {
        InstallGateDecision::Wall
    } else {
        InstallGateDecision::Run
    }
}

async fn live_gate_decision() -> InstallGateDecision {
    match AUTONOMY.get() {
        Some(shared) => install_gate_decision(&*shared.read().await),
        // No registered autonomy (shouldn't happen in served shapes):
        // fail toward asking, never toward running.
        None => InstallGateDecision::Wall,
    }
}

// ---------------------------------------------------------------------------
// Proposal + gate waiter + executor
// ---------------------------------------------------------------------------

/// How long a raised install approval waits on the rail before returning
/// to a decline-shaped terminal state. Generous: the owner may be reading
/// the command.
const INSTALL_APPROVAL_WAIT: Duration = Duration::from_secs(600);

/// Per-command timeout handed to the runtime (installers legitimately run
/// minutes on cold networks). The batch hard timeout adds a margin so the
/// runtime's own kill fires first and its salvage tails survive.
const INSTALL_COMMAND_TIMEOUT_MS: u64 = 900_000;
const INSTALL_BATCH_HARD_TIMEOUT: Duration = Duration::from_secs(960);

/// Bound on the output tail kept in the served status (full output stays
/// in the log dir).
const INSTALL_OUTPUT_TAIL_CHARS: usize = 2000;

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Named refusals for `propose_install` (HTTP 4xx shapes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProposeRefusal {
    UnknownBackend(String),
    /// The matrix has no lane for this backend on this platform.
    NoLane {
        backend: String,
        platform: &'static str,
    },
}

/// Propose installing `backend` on this machine. Never executes in this
/// call: it either refuses by name, records a policy refusal, raises the
/// approval wall (spawning a detached waiter), or — when the autonomy
/// dial says commands run unprompted — spawns the executor. Returns the
/// resulting state for the response body. Idempotent while in flight:
/// re-clicks return the current state instead of double-arming.
pub(crate) async fn propose_install(
    bus: EventBus,
    registry: InstallRegistry,
    state_root: PathBuf,
    backend_raw: &str,
) -> Result<InstallState, ProposeRefusal> {
    let platform = InstallPlatform::current().ok_or_else(|| ProposeRefusal::NoLane {
        backend: backend_raw.to_owned(),
        platform: "unsupported",
    })?;
    let mut plan = install_plan(backend_raw, platform)?;
    let state = match live_gate_decision().await {
        InstallGateDecision::Refused(detail) => InstallState::Refused {
            detail,
            finished_ms: unix_ms(),
        },
        InstallGateDecision::Wall => InstallState::WaitingApproval {
            approval_id: crate::event::next_approval_id(),
        },
        InstallGateDecision::Run => InstallState::Running,
    };
    if let Some(current) = registry.reserve(&mut plan, &state) {
        return Ok(current);
    }
    match &state {
        InstallState::WaitingApproval { approval_id } => {
            if let Ok(mut set) = pending_install_approvals().lock() {
                set.insert(*approval_id);
            }
            tokio::spawn(install_gate_waiter(
                bus,
                registry,
                state_root,
                plan,
                *approval_id,
            ));
        }
        InstallState::Running => {
            tokio::spawn(run_plan(registry, state_root, plan));
        }
        _ => {}
    }
    Ok(state)
}

type InstallPlan = Vec<(AgentBackend, &'static str)>;

fn install_plan(raw: &str, platform: InstallPlatform) -> Result<InstallPlan, ProposeRefusal> {
    let backends = if raw == "all" {
        AgentBackend::ALL.to_vec()
    } else {
        vec![AgentBackend::from_str_loose(raw)
            .ok_or_else(|| ProposeRefusal::UnknownBackend(raw.into()))?]
    };
    backends
        .into_iter()
        .map(|backend| {
            let command =
                install_command(&backend, platform).ok_or_else(|| ProposeRefusal::NoLane {
                    backend: backend.as_short_str().into(),
                    platform: platform.as_str(),
                })?;
            Ok((backend, command))
        })
        .collect()
}

impl InstallRegistry {
    // Reserve under one lock. A second click joins pending work and never
    // submits a second approval for the same executable.
    fn reserve(&self, plan: &mut InstallPlan, state: &InstallState) -> Option<InstallState> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut existing = None;
        plan.retain(|(backend, _)| {
            let key = backend.as_short_str();
            if let Some(active) = map.get(key).filter(|s| s.is_in_flight()) {
                existing = Some(active.clone());
                return false;
            }
            map.insert(key.to_owned(), state.clone());
            true
        });
        if plan.is_empty() {
            existing
        } else {
            None
        }
    }
}

fn plan_preview(plan: &InstallPlan) -> String {
    if let [(backend, command)] = &plan[..] {
        return install_approval_preview(backend, command);
    }
    let steps = plan
        .iter()
        .map(|(b, c)| format!("{b}\n{c}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "Install or update {} coding agents on this computer\n\n{steps}",
        plan.len()
    )
}

async fn run_plan(registry: InstallRegistry, state_root: PathBuf, plan: InstallPlan) {
    // These installers can share a prefix, a package cache or shell profile.
    // Run in order. A failure on one row must not hide later results.
    for (backend, command) in plan {
        run_install(registry.clone(), state_root.clone(), backend, command).await;
    }
}

/// Wait for the rail decision on `approval_id`, then execute or record the
/// decline. Subscribes BEFORE announcing (an instant resolution must find
/// the waiter listening) and always clears the pending entry + emits
/// `ApprovalResolved`, so a dead prompt never leaves a zombie on the rail.
async fn install_gate_waiter(
    bus: EventBus,
    registry: InstallRegistry,
    state_root: PathBuf,
    plan: InstallPlan,
    approval_id: u64,
) {
    let mut events = bus.subscribe();
    bus.send(AppEvent::ApprovalRequired {
        session_id: None,
        id: approval_id,
        command_preview: plan_preview(&plan),
        category: ActionCategory::CommandExec,
    });

    let resolve = |action: &str| {
        // Record the consumption BEFORE dropping the pending entry: the
        // session supervisor observes the same decision broadcast
        // concurrently and checks `install_pending` then the
        // recently-resolved register — this order leaves no window where
        // the id is in neither and a first, legitimate decision gets
        // misreported as stale (routing.rs `resolve_approval`).
        crate::event::record_approval_resolved(approval_id);
        if let Ok(mut set) = pending_install_approvals().lock() {
            set.remove(&approval_id);
        }
        bus.send(AppEvent::ApprovalResolved {
            session_id: None,
            id: approval_id,
            action: action.to_string(),
        });
    };

    let deadline = tokio::time::Instant::now() + INSTALL_APPROVAL_WAIT;
    let verdict: Result<(), String> = loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Err(_) => {
                break Err(format!(
                    "No approval arrived within {}s — the installer was not run. Propose it \
                     again when you are ready to approve.",
                    INSTALL_APPROVAL_WAIT.as_secs()
                ));
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                break Err(
                    "The approval channel closed before a decision arrived — the \
                           installer was not run."
                        .to_string(),
                );
            }
            Ok(Ok(AppEvent::ControlCommand(msg))) => match msg {
                // Approval ids are process-wide — match on id alone (the
                // same contract as ask_user and the live-audio gate).
                ControlMsg::Approve { id, .. } | ControlMsg::ApproveAll { id, .. }
                    if id == approval_id =>
                {
                    break Ok(());
                }
                ControlMsg::Deny { id, .. } if id == approval_id => {
                    break Err("You declined the install — nothing was run.".to_string());
                }
                ControlMsg::Skip { id, .. } if id == approval_id => {
                    break Err("You skipped the install — nothing was run.".to_string());
                }
                _ => continue,
            },
            Ok(Ok(_)) => continue,
        }
    };

    match verdict {
        Ok(()) => {
            resolve("approve");
            for (backend, _) in &plan {
                registry.set(backend, InstallState::Running);
            }
            run_plan(registry, state_root, plan).await;
        }
        Err(detail) => {
            let action = if detail.starts_with("You declined") {
                "deny"
            } else if detail.starts_with("You skipped") {
                "skip"
            } else {
                "timeout"
            };
            resolve(action);
            for (backend, _) in &plan {
                registry.set(
                    backend,
                    InstallState::Declined {
                        detail: detail.clone(),
                        finished_ms: unix_ms(),
                    },
                );
            }
        }
    }
}

/// The runtime result line for nonce 1, decoded. `data` is either the
/// exec JSON (`exit_code`, `stdout_tail`, `stderr_tail`) or an
/// `"Error: …"` string from the runtime.
fn decode_install_result(stdout: &str) -> Option<(Option<i32>, String)> {
    for line in stdout.lines() {
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if parsed.get("type").and_then(|v| v.as_str()) != Some("result")
            || parsed.get("nonce").and_then(|v| v.as_u64()) != Some(1)
        {
            continue;
        }
        let data = parsed.get("data").and_then(|v| v.as_str()).unwrap_or("");
        if let Ok(exec) = serde_json::from_str::<serde_json::Value>(data) {
            let exit_code = exec
                .get("exit_code")
                .and_then(|v| v.as_i64())
                .map(|c| c as i32);
            let mut tail = String::new();
            for key in ["stdout_tail", "stderr_tail"] {
                if let Some(text) = exec.get(key).and_then(|v| v.as_str()) {
                    if !text.trim().is_empty() {
                        if !tail.is_empty() {
                            tail.push('\n');
                        }
                        tail.push_str(text);
                    }
                }
            }
            if let Some(err) = exec.get("error").and_then(|v| v.as_str()) {
                if !tail.is_empty() {
                    tail.push('\n');
                }
                tail.push_str(err);
            }
            return Some((exit_code, tail));
        }
        // Non-JSON data: the runtime's own error string.
        return Some((None, data.to_string()));
    }
    None
}

fn bounded_tail(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= INSTALL_OUTPUT_TAIL_CHARS {
        return text.to_string();
    }
    chars[chars.len() - INSTALL_OUTPUT_TAIL_CHARS..]
        .iter()
        .collect()
}

/// Execute the announced command through the sandboxed runtime lane and
/// record the honest outcome. `state_root` is injected (hermeticity).
async fn run_install(
    registry: InstallRegistry,
    state_root: PathBuf,
    backend: AgentBackend,
    command: &'static str,
) {
    let log_dir = state_root.join("logs").join("installs").join(format!(
        "{}-{}",
        backend.as_short_str(),
        unix_ms()
    ));
    if let Err(err) = std::fs::create_dir_all(&log_dir) {
        registry.set(
            &backend,
            InstallState::Failed {
                detail: format!("could not create the install log dir: {err}"),
                exit_code: None,
                output_tail: String::new(),
                log_dir: None,
                finished_ms: unix_ms(),
            },
        );
        return;
    }

    let input = serde_json::json!({
        "commands": [{
            "function": "execAsAgent",
            "command": command,
            "nonce": 1,
            "timeout_ms": INSTALL_COMMAND_TIMEOUT_MS,
        }]
    })
    .to_string();

    let outcome =
        crate::agent_runner::run_install_batch(&input, &log_dir, INSTALL_BATCH_HARD_TIMEOUT).await;

    let finished_ms = unix_ms();
    let state = match outcome {
        Ok(output) => match decode_install_result(&output.stdout) {
            Some((Some(0), tail)) => InstallState::Succeeded {
                exit_code: 0,
                output_tail: bounded_tail(&tail),
                log_dir: log_dir.clone(),
                finished_ms,
            },
            Some((exit_code, tail)) => InstallState::Failed {
                detail: match exit_code {
                    Some(-3) => format!(
                        "the installer was killed after {}s without finishing",
                        INSTALL_COMMAND_TIMEOUT_MS / 1000
                    ),
                    Some(code) => format!("the installer exited with code {code}"),
                    None => "the runtime could not run the installer".to_string(),
                },
                exit_code,
                output_tail: bounded_tail(&tail),
                log_dir: Some(log_dir.clone()),
                finished_ms,
            },
            None => InstallState::Failed {
                detail: "the runtime returned no result for the install command".to_string(),
                exit_code: None,
                output_tail: bounded_tail(&output.stderr),
                log_dir: Some(log_dir.clone()),
                finished_ms,
            },
        },
        Err(err) => InstallState::Failed {
            detail: format!("could not spawn the sandboxed runtime: {err}"),
            exit_code: None,
            output_tail: String::new(),
            log_dir: Some(log_dir.clone()),
            finished_ms,
        },
    };
    registry.set(&backend, state);
    // No broadcast here: the dashboard's in-flight poll re-fetches
    // /api/external-agents through the explicit refresh lane until the
    // install reaches a terminal state, and the availability serving
    // cache (web_gateway::settings, the #823 lane) itself broadcasts
    // `ExternalAgentsChanged` when a re-probe observes the `installed`
    // flip — every open dashboard repaints without this executor knowing
    // about frontends. `ExternalAgentChanged` (singular) is deliberately
    // NOT reused — it means "the selected backend changed" and frontends
    // feed it into the backend picker.
}

// ---------------------------------------------------------------------------
// Served shape (rides each /api/external-agents row)
// ---------------------------------------------------------------------------

/// The `install` object served on each `/api/external-agents` row —
/// derived from the matrix (availability + command) and the registry
/// (state). The dashboard renders the button from `available`, shows
/// `command` verbatim, and narrates `state` honestly.
pub(crate) fn install_status_json(
    registry: &InstallRegistry,
    backend: &AgentBackend,
) -> serde_json::Value {
    let lane = InstallPlatform::current().and_then(|platform| install_command(backend, platform));
    let mut value = serde_json::json!({
        "available": lane.is_some(),
        "command": lane,
        "state": "idle",
    });
    let obj = value.as_object_mut().expect("install status is an object");
    match registry.state(backend) {
        InstallState::Idle => {}
        InstallState::WaitingApproval { approval_id } => {
            obj.insert("state".into(), "waiting_approval".into());
            obj.insert("approval_id".into(), approval_id.into());
        }
        InstallState::Running => {
            obj.insert("state".into(), "running".into());
        }
        InstallState::Succeeded {
            exit_code,
            output_tail,
            log_dir,
            finished_ms,
        } => {
            obj.insert("state".into(), "succeeded".into());
            obj.insert("exit_code".into(), exit_code.into());
            obj.insert("output_tail".into(), output_tail.into());
            obj.insert("log_dir".into(), log_dir.display().to_string().into());
            obj.insert("finished_ms".into(), finished_ms.into());
        }
        InstallState::Failed {
            detail,
            exit_code,
            output_tail,
            log_dir,
            finished_ms,
        } => {
            obj.insert("state".into(), "failed".into());
            obj.insert("detail".into(), detail.into());
            if let Some(code) = exit_code {
                obj.insert("exit_code".into(), code.into());
            }
            obj.insert("output_tail".into(), output_tail.into());
            if let Some(dir) = log_dir {
                obj.insert("log_dir".into(), dir.display().to_string().into());
            }
            obj.insert("finished_ms".into(), finished_ms.into());
        }
        InstallState::Declined {
            detail,
            finished_ms,
        } => {
            obj.insert("state".into(), "declined".into());
            obj.insert("detail".into(), detail.into());
            obj.insert("finished_ms".into(), finished_ms.into());
        }
        InstallState::Refused {
            detail,
            finished_ms,
        } => {
            obj.insert("state".into(), "refused".into());
            obj.insert("detail".into(), detail.into());
            obj.insert("finished_ms".into(), finished_ms.into());
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_official_commands_share_one_approval_and_are_reserved_once() {
        for os in [
            InstallPlatform::MacOs,
            InstallPlatform::Linux,
            InstallPlatform::Windows,
        ] {
            let mut plan = install_plan("all", os).unwrap();
            assert_eq!(plan.len(), AgentBackend::ALL.len());
            let preview = plan_preview(&plan);
            for (backend, command) in &plan {
                assert_eq!(install_command(backend, os), Some(*command));
                assert!(preview.contains(command) && command.contains("https://"));
            }
            let registry = InstallRegistry::default();
            let pending = InstallState::WaitingApproval { approval_id: 11 };
            assert!(registry.reserve(&mut plan, &pending).is_none());
            for agent in AgentBackend::ALL {
                assert_eq!(registry.state(&agent), pending);
            }
            let mut again = install_plan("all", os).unwrap();
            assert_eq!(
                registry.reserve(&mut again, &InstallState::Running),
                Some(pending)
            );
            assert!(again.is_empty());
            assert!(install_plan("all && echo unexpected", os).is_err());
        }
    }
}
