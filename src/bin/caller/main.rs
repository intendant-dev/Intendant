mod access;
mod agenda;
mod agent_runner;
mod app_state_pricing;
mod approval;
mod atspi_read;
mod attention_nudge;
mod audio_routing;
mod auth_ceremony;
pub(crate) use intendant_core::autonomy;
#[cfg(target_os = "macos")]
mod ax;
mod backend_install;
mod backend_model_catalog;
mod background_tasks;
mod boot_readopt;
mod bounded_cu_task;
mod browser_workspace;
#[path = "../../build_info.rs"]
mod build_info;
mod builtin_skills;
mod capacity;
mod claude_auth_ceremony;
mod codex_auth_ceremony;
mod codex_cloud;
mod codex_cloud_attach;
mod commission_sweep;
mod computer_use;
mod connect_rendezvous;
mod context_rewind;
mod control;
mod control_plane;
mod coordination;
mod custom_domain;
mod cutover_absence;
mod kimi_auth_ceremony;
pub(crate) use intendant_core::conversation;
mod cli_descriptor;
mod command_log;
mod credential_audit;
mod credential_egress;
mod credential_leases;
mod credential_watch;
mod ctl;
mod cu_observation;
mod cu_readiness;
mod daemon_identity;
mod daemon_log_tee;
mod dashboard_control;
mod debug;
mod diagnostics;
mod display_requests;
mod github_pr;
pub(crate) use intendant_core::error;
pub(crate) use intendant_display as display;
mod display_peer_ids;
mod event;
mod event_ring;
mod external_agent;
mod external_wrapper_index;
mod file_watcher;
mod fission_ledger;
mod fission_lifecycle;
mod fleet_cert;
pub(crate) use intendant_core::frames;
mod frontend;
mod gateway_routes;
mod global_store;
mod handover;
mod hosted_verify;
mod key_custody;
mod landing_shepherd;
mod lease_transcript_staging;
mod lineage_ledger;
mod linux_display_env;
mod live_audio;
mod live_audio_types;
mod loopback_token;
mod mcp;
mod mcp_client;
mod memory;
mod message_search;
mod native_wakeup;
mod openai_chatgpt_auth;
mod peer;
mod peer_file_transfer;
mod pgp_identity;
mod plugin_registry;
pub(crate) use intendant_platform::platform;
mod presence;
mod presence_dots;
mod project;
mod prompts;
mod provider;
mod provider_mock;
mod quarantine;
mod recording;
mod relay_tunnel;
mod remote_compute;
mod safeguards_recast;
mod sandbox;
mod schema_validator;
mod service_mode;
mod session_activity;
mod session_config;
mod session_fork;
mod session_identity;
mod session_log;
mod session_names;
mod session_supervisor;
mod session_vitals;
mod session_vitals_restore;
mod setup;
mod shared_view_lifecycle;
mod skill_catalog;
mod skill_install;
mod skill_state;
mod usage_rail;
mod user_skills;
mod user_templates;
pub(crate) use intendant_core::skills;
mod macos_monitor;
mod sub_agent;
mod task_dispatch;
mod terminal;
#[cfg(test)]
mod test_support;
mod tool_batch;
mod tools;
mod transcription;
mod transfer_store;
mod types;
mod upload_store;
mod vault_deposits;
mod vault_store;
mod virtual_display;
pub(crate) use intendant_platform::vision;
mod voice_broker;
mod web_gateway;
mod web_tls;
#[cfg(windows)]
#[path = "../../win_sandbox.rs"]
mod win_sandbox;
mod windows_uia;
mod worktree;
mod worktree_inventory;
#[cfg(target_os = "linux")]
pub(crate) use intendant_display::x11_input;

// God-file split (see CLAUDE.md "File size budget"): regions extracted from
// this file live in the modules below; the glob re-exports keep existing
// crate:: and unqualified references resolving unchanged.
mod claude_history;
pub(crate) use claude_history::*;
mod codex_history;
pub(crate) use codex_history::*;
mod external_output;
pub(crate) use external_output::*;
mod steering;
pub(crate) use steering::*;
mod managed_context_ops;
pub(crate) use managed_context_ops::*;
mod thread_actions;
pub(crate) use thread_actions::*;
mod external_events;
pub(crate) use external_events::*;
mod startup;
pub(crate) use startup::*;
mod agent_loop;
pub(crate) use agent_loop::*;
mod run_modes;
pub(crate) use run_modes::*;
mod external_mode;
pub(crate) use external_mode::*;
mod external_supervision;
pub(crate) use external_supervision::*;
mod display_glue;
pub(crate) use display_glue::*;

use autonomy::{AutonomyLevel, AutonomyState, SharedAutonomy};
use conversation::{Conversation, MessageProvenance};
use error::CallerError;
use event::{AppEvent, ControlMsg, EventBus};
use project::Project;
use std::collections::{HashMap, HashSet};
use std::env;
use std::io::{self, BufRead, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tool_batch::{assemble_batch_from_tool_calls, map_results_to_tool_responses, BatchFacts};

type SharedSessionLog = Arc<Mutex<session_log::SessionLog>>;

/// The legacy browser-key owner bootstrap is retired on every CLI entry point,
/// including the service install/supervisor boundaries that bypass the normal
/// daemon flag parser.
const RETIRED_OWNER_ERROR: &str =
    "--owner is retired: browser identity keys cannot anchor root authority. \
Run `intendant access setup`, then use the generated mTLS certificate over an \
independently verified direct daemon URL. Loopback access remains local root; \
this release has no signed-native remote anchor.";

fn is_retired_owner_arg(arg: &str) -> bool {
    arg == "--owner" || arg.starts_with("--owner=")
}

/// Session log directory for the panic hook to write panic.log into.
/// Set once when a session starts; read by the panic hook on crash.
static PANIC_LOG_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Shared slot for JSON-mode approval responses.
/// The stdin reader stores approval senders here; the agent loop awaits them.
type JsonApprovalSlot =
    Arc<Mutex<Option<(u64, tokio::sync::oneshot::Sender<event::ApprovalResponse>)>>>;

fn new_json_approval_slot() -> JsonApprovalSlot {
    Arc::new(Mutex::new(None))
}

/// Helper to write to the session log without propagating errors.
fn slog(log: &SharedSessionLog, f: impl FnOnce(&mut session_log::SessionLog)) {
    if let Ok(mut l) = log.lock() {
        f(&mut l);
    }
}

fn session_log_id(session_log: &SharedSessionLog) -> Option<String> {
    session_log
        .lock()
        .ok()
        .map(|log| log.session_id().to_string())
        .filter(|id| !id.is_empty())
}

fn event_targets_session(target: &Option<String>, session_id: &Option<String>) -> bool {
    match target {
        Some(target) => session_id.as_deref() == Some(target.as_str()),
        None => true,
    }
}

/// Emit a "[runtime] Task dispatched" log entry from a backend task acceptance
/// point. Writes to the session log on disk and broadcasts a `LogEntry` event
/// for external consumers (web dashboard, control socket).
///
/// This is the single source of truth for the dispatch log line: it lives in
/// the backend (where the task is actually accepted for processing) rather
/// than in any frontend, so the log is consistent across dashboard, MCP,
/// JSON, and headless daemon modes regardless of which interface originated
/// the task.
fn emit_task_dispatched_log(
    bus: &EventBus,
    session_log: &SharedSessionLog,
    task: &str,
    attachment_count: usize,
) {
    // Synthesized empty envelopes (the persistent lane's idle queued-steer
    // flush) are delivery plumbing, not task acceptance: logging them
    // printed a contentless "[runtime] Task dispatched: " row per flush.
    // The external CLI lane's flush logs nothing — match it. A task that is
    // only attachments still logs (the attachment suffix carries meaning).
    if task.trim().is_empty() && attachment_count == 0 {
        return;
    }
    let suffix = if attachment_count > 0 {
        format!(
            " with {} attachment{}",
            attachment_count,
            if attachment_count == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let message = format!(
        "[runtime] Task dispatched{}: {}",
        suffix,
        types::truncate_str(task, 80)
    );
    slog(session_log, |l| l.info(&message));
    bus.send(AppEvent::LogEntry {
        session_id: None,
        level: "info".to_string(),
        source: "system".to_string(),
        content: message,
        turn: None,
    });
}

/// CLI flags parsed from command-line arguments.
struct CliFlags {
    task: Option<String>,
    /// --task-file <PATH>: Read the initial task from a file instead of argv.
    task_file: Option<String>,
    /// Immutable owner approval: explicit process argv only, never env/config.
    browser_extension_policy: Option<String>,
    browser_extension_policy_sha256: Option<String>,
    provider: Option<String>,
    /// --openai-auth <MODE>: OpenAI credential/transport selection
    /// (`auto`, `api-key`, or `chatgpt`).
    openai_auth: Option<String>,
    model: Option<String>,
    verbose: bool,
    /// --no-tui: accepted for compatibility (the terminal TUI was removed);
    /// has no effect. Headless output is --no-web; the dashboard is the UI.
    #[allow(dead_code)]
    no_tui: bool,
    mcp: bool,
    autonomy: AutonomyLevel,
    /// Whether `--autonomy` was passed explicitly (vs the parser
    /// default). Only [`CliFlags::successor_replay_args`] reads this:
    /// an unpassed default must not be replayed onto a successor, where
    /// it would override the config file's choice.
    autonomy_explicit: bool,
    log_file: Option<String>,
    /// --continue / -c: resume the most recent session for this project.
    continue_last: bool,
    /// --resume / -r [id]: resume a specific session by ID or path.
    resume_id: Option<String>,
    control_socket: bool,
    /// --json: Emit JSONL events to stdout (headless stdio; implies --no-web).
    json_output: bool,
    /// --sandbox: Force the runtime filesystem write sandbox ON. This
    /// overrides both a config-file opt-out and --no-sandbox (the platform
    /// default is on for macOS/Linux and off for Windows).
    sandbox: bool,
    /// --no-sandbox: Disable the runtime filesystem write sandbox for this
    /// run (an explicit escape hatch from the macOS/Linux default).
    no_sandbox: bool,
    /// --direct: Force single-agent mode (skip orchestrator/sub-agent delegation).
    /// Does NOT disable the UI — use --no-web for headless output.
    direct: bool,
    /// --takeover: After boot, ask the current scheduler-lease holder to
    /// drain and acquire the lease as its successor (Track HS handover).
    /// No-op when this boot already acquired the lease.
    takeover: bool,
    /// --no-presence: Disable the presence layer (direct agent interaction).
    no_presence: bool,
    /// --web [PORT]: Serve the web dashboard (on by default).
    web: bool,
    web_port: u16,
    /// --bind <ADDR>: IP address for the web dashboard listener. Defaults
    /// to wildcard dual-stack when available. Use 127.0.0.1 with --no-tls
    /// for local automation.
    web_bind: Option<IpAddr>,
    /// --no-tls: Explicitly serve the web dashboard over plain HTTP. The
    /// dashboard defaults to mTLS; this flag is the debug/programmatic escape
    /// hatch for callers that knowingly want cleartext.
    no_tls: bool,
    /// --allow-public-plaintext: Acknowledge that --no-tls on a wildcard
    /// listener can expose the dashboard on public interfaces.
    allow_public_plaintext: bool,
    /// --tls: Serve the `--web` dashboard over HTTPS/WSS without requiring a
    /// certificate at the TLS handshake. Certless dashboard authority remains
    /// loopback-only; remote protected routes still require a verified client
    /// certificate or authenticated peer identity.
    tls: bool,
    /// --tls-cert <PATH>: PEM cert (chain) overriding default cert selection.
    /// Must be paired with `--tls-key`. Implies `--tls`.
    tls_cert: Option<String>,
    /// --tls-key <PATH>: PEM private key matching `--tls-cert`.
    tls_key: Option<String>,
    /// --mtls: Explicitly require a browser/client certificate signed by the
    /// configured client CA. This is also the default when web is enabled.
    mtls: bool,
    /// --mtls-ca <PATH>: PEM CA bundle used to verify client certs.
    /// Defaults to the installed access CA when present.
    mtls_ca: Option<String>,
    /// --transcription: Enable user speech transcription.
    transcription: bool,
    /// --record-display <ID>: Record an existing X11 display (repeatable).
    record_displays: Vec<u32>,

    /// --agent <BACKEND>: Use external agent backend (codex, claude-code, kimi, pi, agy).
    agent_backend: Option<external_agent::AgentBackend>,

    /// --no-web: Disable web gateway (on by default).
    no_web: bool,

    /// --advertise-url <URL>: WebSocket URL to advertise in this daemon's
    /// Agent Card (repeatable). Each occurrence appends one URL in the
    /// preference order they're given. When non-empty, the entire list
    /// replaces both the `[server.advertise]` config value and the
    /// auto-detected single URL — operator at the CLI wins.
    advertise_urls: Vec<String>,
}

impl CliFlags {
    /// The argv a spawned successor daemon boots with (the ruled
    /// successor-exec lane): every STANDING daemon-shaping flag the
    /// owner passed explicitly — bind/TLS posture, autonomy, provider
    /// selection, the external-agent default — replayed verbatim, so
    /// the successor's exposure and behavior do not silently reset to
    /// defaults. ONE-SHOT argv never replays: the task and --task-file
    /// (would re-run work), --continue/--resume (would hijack a session
    /// the drainer still serves), --takeover (the successor must never
    /// race the incumbent at boot — ruling binding 3), and the --web
    /// port (the successor binds its own via `--web 0`). Flags absent
    /// here re-resolve from config/env on the successor, which is the
    /// point: only explicit CLI choices pin. A NEW daemon-shaping flag
    /// must be added here to survive a successor hand-off.
    pub(crate) fn successor_replay_args(&self) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        let mut valued = |flag: &str, value: &Option<String>| {
            if let Some(value) = value {
                args.push(flag.to_string());
                args.push(value.clone());
            }
        };
        valued("--browser-extension-policy", &self.browser_extension_policy);
        valued(
            "--browser-extension-policy-sha256",
            &self.browser_extension_policy_sha256,
        );
        valued("--provider", &self.provider);
        valued("--openai-auth", &self.openai_auth);
        valued("--model", &self.model);
        valued("--log-file", &self.log_file);
        valued("--tls-cert", &self.tls_cert);
        valued("--tls-key", &self.tls_key);
        valued("--mtls-ca", &self.mtls_ca);
        if self.autonomy_explicit {
            args.push("--autonomy".to_string());
            // Display renders "Full"; from_str_loose reads it back
            // case-insensitively — lowercase for the conventional argv.
            args.push(self.autonomy.to_string().to_lowercase());
        }
        if let Some(bind) = self.web_bind {
            args.push("--bind".to_string());
            args.push(bind.to_string());
        }
        if let Some(backend) = &self.agent_backend {
            args.push("--agent".to_string());
            args.push(backend.as_short_str().to_string());
        }
        for flag in [
            ("--verbose", self.verbose),
            ("--control-socket", self.control_socket),
            ("--sandbox", self.sandbox),
            ("--no-sandbox", self.no_sandbox),
            ("--no-presence", self.no_presence),
            ("--no-tls", self.no_tls),
            ("--allow-public-plaintext", self.allow_public_plaintext),
            ("--tls", self.tls),
            ("--mtls", self.mtls),
            ("--transcription", self.transcription),
        ]
        .into_iter()
        .filter_map(|(flag, set)| set.then_some(flag))
        {
            args.push(flag.to_string());
        }
        for url in &self.advertise_urls {
            args.push("--advertise-url".to_string());
            args.push(url.clone());
        }
        for id in &self.record_displays {
            args.push("--record-display".to_string());
            args.push(id.to_string());
        }
        args
    }
}

fn print_help() {
    println!("intendant - AI agent runtime with process lifecycle management");
    println!();
    println!("USAGE:");
    println!("    intendant [OPTIONS] [TASK]");
    println!("    echo \"task\" | intendant [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("    --provider <NAME>     API provider (openai, anthropic, or gemini)");
    println!("    --openai-auth <MODE>  OpenAI auth transport (auto, api-key, or chatgpt)");
    println!("    --model <NAME>        Model name to use");
    println!("    --task-file <PATH>    Read initial task from file instead of argv");
    println!("    --autonomy <LEVEL>    Autonomy level: low, medium, high, full");
    println!("    --log-file <DIR>      Override session log directory (default: ~/.intendant/logs/<uuid>/)");
    println!("    --continue, -c        Resume the most recent session for this project");
    println!("    --resume, -r [ID]     Resume a specific session by ID, prefix, or path");
    println!("    --no-tui              Deprecated no-op (the terminal TUI was removed)");
    println!("    --mcp                 Run as MCP server on stdio");
    println!("    --verbose, -v         Enable verbose output");
    println!("    --control-socket      Enable Unix control socket");
    println!("    --json                Emit JSONL events to stdout (headless stdio)");
    println!("    --sandbox             Force the runtime write sandbox on (default: on macOS/Linux, off Windows)");
    println!("    --no-sandbox          Disable the runtime write sandbox (Landlock/Seatbelt/restricted token)");
    println!("    --direct              Force single-agent mode (skip orchestrator/sub-agent delegation)");
    println!("    --takeover            Ask the current scheduler-lease holder to drain, then acquire the lease (daemon handover)");
    println!(
        "    --browser-extension-policy PATH  Startup-only extension approvals (default: deny all)"
    );
    println!("    --browser-extension-policy-sha256 HEX  Required exact raw policy SHA256 pin");
    println!("    --no-presence         Disable the presence layer (direct agent interaction)");
    println!("    --web [PORT]          Web dashboard (default: on, port 8765; idle start runs the daemon)");
    println!("    --bind <ADDR>         IP address for the web dashboard listener");
    println!(
        "    --no-tls              Serve the web dashboard over plain HTTP (explicit debug escape)"
    );
    println!("    --allow-public-plaintext  Allow --no-tls wildcard bind when public IPs exist");
    println!(
        "    --tls                 Serve HTTPS/WSS; certless dashboard authority stays loopback-only"
    );
    println!("    --tls-cert <PATH>     PEM cert overriding default cert selection (with --tls-key; implies --tls)");
    println!("    --tls-key <PATH>      PEM private key matching --tls-cert");
    println!(
        "    --mtls                Require client certificates signed by the Intendant access CA (default)"
    );
    println!("    --mtls-ca <PATH>      PEM CA bundle for --mtls client certificate verification");
    println!("    --no-web              Disable web dashboard and run headless in the terminal");
    println!("    --transcription       Enable user speech transcription");
    println!(
        "    --record-display <ID> Record an existing X11 display (e.g. 50 for :50, repeatable)"
    );
    println!(
        "    --agent <BACKEND>     Use external agent backend (codex, claude-code, kimi, pi, agy)"
    );
    println!("    --advertise-url <URL> WebSocket URL to advertise to peers in this daemon's");
    println!("                          Agent Card (repeatable, preference order). Overrides");
    println!("                          [server.advertise] in intendant.toml when given.");
    println!("                          Example: --advertise-url wss://192.168.1.42:8765/ws");
    println!(
        "                                   --advertise-url wss://node.tail-abcd.ts.net:8443/ws"
    );
    println!("    --help, -h            Show this help message");
    println!(
        "    --version, -V         Print version and build provenance (commit, timestamp, target)"
    );
    println!();
    println!("SUBCOMMANDS:");
    println!("    ctl                   Control a running Intendant daemon over MCP");
    println!("    access                Configure dashboard TLS/mTLS access certificates");
    println!("    coordination          Coordination bus, keyless: space dir + message list/read/send/delete");
    println!("    custody               Show, migrate, or restore OS-keystore custody of access private keys");
    println!("    hosted-verify         Verify a rendezvous serves the code its transparency log commits to (--releases: app release artifacts)");
    println!("    org                   Create or print a local org root key");
    println!("    peer                  Pair and configure federated Intendant peers");
    println!("    service               Install, remove, inspect, or run the boot service");
    println!("    setup                 Install or verify host-level Intendant dependencies");
    println!("    auth                  Manage native provider authentication");
    println!("    codex-cloud           Submit and track ephemeral Codex Cloud workers");
    println!("    presence-dots         Experimental dots diagnostics and explicitly elected test probes");
    println!();
    println!("SESSION LOGS:");
    println!("    Default: $INTENDANT_HOME/logs/<uuid>/ when INTENDANT_HOME is non-empty;");
    println!("             otherwise ~/.intendant/logs/<uuid>/ (override with --log-file).");
    println!("    The log directory contains:");
    println!("      session.jsonl           Structured JSONL event log (one JSON object per line)");
    println!("      turns/turn_NNN_*.txt    Full model responses, agent I/O per turn");
    println!("      summary.json            Terminal task/outcome/turn summary");
    println!("      session_summary.json    Rich post-session statistics");
    println!();
    println!("    AI agents can grep session.jsonl by event type, turn number, or level,");
    println!("    then read specific turn files for full content.");
    println!();
    println!("ENVIRONMENT:");
    println!("    OPENAI_API_KEY        OpenAI API key (for openai provider)");
    println!("    OPENAI_AUTH_MODE      OpenAI auth transport (auto, api-key, or chatgpt)");
    println!("    ANTHROPIC_API_KEY     Anthropic API key (for anthropic provider)");
    println!("    GEMINI_API_KEY        Google AI API key (for gemini provider)");
    println!("    PROVIDER              Default provider (openai, anthropic, or gemini)");
    println!("    MODEL_NAME            Default model name");
    println!("    STRUCTURED_OUTPUT     Enable JSON structured output (true/false)");
    println!("    REASONING_EFFORT      Reasoning effort: low, medium, high");
    println!("    REASONING_SUMMARY     Reasoning summary: auto, concise, detailed");
}

fn parse_cli_flags() -> Result<CliFlags, CallerError> {
    parse_cli_flags_from(env::args().skip(1).collect())
}

enum CliParseOutcome {
    Flags(Box<CliFlags>),
    Help,
}

/// Testable wrapper for normal process startup. The reusable parser below
/// reports help as data so service installation can validate daemon argv
/// without accidentally exiting the installer process.
fn parse_cli_flags_from(args: Vec<String>) -> Result<CliFlags, CallerError> {
    match parse_cli_flags_outcome(args)? {
        CliParseOutcome::Flags(flags) => Ok(*flags),
        CliParseOutcome::Help => {
            print_help();
            std::process::exit(0);
        }
    }
}

/// Pure CLI parser: `args` is argv minus the binary name. Service mode uses
/// this same parser before persisting/spawning daemon arguments, so value
/// consumption and the `--` task delimiter cannot drift from real startup.
fn parse_cli_flags_outcome(args: Vec<String>) -> Result<CliParseOutcome, CallerError> {
    let mut flags = CliFlags {
        task: None,
        task_file: None,
        browser_extension_policy: None,
        browser_extension_policy_sha256: None,
        provider: None,
        openai_auth: None,
        model: None,
        verbose: false,
        no_tui: false,
        mcp: false,
        autonomy: AutonomyLevel::Medium,
        autonomy_explicit: false,
        log_file: None,
        continue_last: false,
        resume_id: None,
        control_socket: false,
        json_output: false,
        sandbox: false,
        no_sandbox: false,
        direct: false,
        takeover: false,
        no_presence: false,
        web: false,
        web_port: web_gateway::DEFAULT_PORT,
        web_bind: None,
        no_tls: false,
        allow_public_plaintext: false,
        tls: false,
        tls_cert: None,
        tls_key: None,
        mtls: false,
        mtls_ca: None,
        transcription: false,
        record_displays: Vec::new(),

        agent_backend: None,

        no_web: false,

        advertise_urls: Vec::new(),
    };

    let mut task_parts = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                return Ok(CliParseOutcome::Help);
            }
            "--version" | "-V" => {
                println!("{}", build_info::version_line("intendant"));
                std::process::exit(0);
            }
            "--browser-extension-policy" | "--browser-extension-policy-sha256" => {
                let field = if args[i] == "--browser-extension-policy" {
                    &mut flags.browser_extension_policy
                } else {
                    &mut flags.browser_extension_policy_sha256
                };
                let value = args
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| CallerError::Config(format!("Missing value for {}", args[i])))?;
                if field.is_some() {
                    return Err(CallerError::Config(format!(
                        "Duplicate startup flag {}",
                        args[i]
                    )));
                }
                *field = Some(value.clone());
                i += 2;
            }
            "--provider" => {
                if i + 1 < args.len() {
                    flags.provider = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --provider".to_string(),
                    ));
                }
            }
            "--openai-auth" => {
                if i + 1 < args.len() {
                    flags.openai_auth = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --openai-auth".to_string(),
                    ));
                }
            }
            "--model" => {
                if i + 1 < args.len() {
                    flags.model = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    return Err(CallerError::Config("Missing value for --model".to_string()));
                }
            }
            "--task-file" => {
                if i + 1 < args.len() {
                    flags.task_file = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --task-file".to_string(),
                    ));
                }
            }
            "--verbose" | "-v" => {
                flags.verbose = true;
                i += 1;
            }
            "--no-tui" => {
                // Deprecated no-op, accepted for compatibility (the terminal
                // TUI was removed; the dashboard is the UI, --no-web is
                // headless).
                flags.no_tui = true;
                i += 1;
            }
            "--autonomy" => {
                if i + 1 < args.len() {
                    flags.autonomy = AutonomyLevel::from_str_loose(&args[i + 1]);
                    flags.autonomy_explicit = true;
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --autonomy".to_string(),
                    ));
                }
            }
            "--log-file" => {
                if i + 1 < args.len() {
                    flags.log_file = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --log-file".to_string(),
                    ));
                }
            }
            "--continue" | "-c" => {
                flags.continue_last = true;
                i += 1;
            }
            "--resume" | "-r" => {
                // Optional-value flag: `--resume` without an id acts like
                // `--continue`, so a dash-leading next token is read as the
                // next flag, not as an id. That is only safe because resume
                // ids are UUIDs (SessionLog::resolve_path) or external-CLI
                // session ids (also UUIDs) — both hex-leading. If a resume
                // id mint ever moves to a dashable alphabet (base64url), the
                // id must get a fixed alphanumeric prefix (see 8c9c0d96).
                if i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    flags.resume_id = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    // --resume without argument acts like --continue
                    flags.continue_last = true;
                    i += 1;
                }
            }
            "--mcp" => {
                flags.mcp = true;
                i += 1;
            }
            "--json" => {
                flags.json_output = true;
                flags.no_tui = true; // --json implies --no-tui
                i += 1;
            }
            "--sandbox" => {
                flags.sandbox = true;
                i += 1;
            }
            "--no-sandbox" => {
                flags.no_sandbox = true;
                i += 1;
            }
            "--control-socket" => {
                flags.control_socket = true;
                i += 1;
            }
            "--direct" => {
                flags.direct = true;
                i += 1;
            }
            "--takeover" => {
                flags.takeover = true;
                i += 1;
            }
            "--no-presence" => {
                flags.no_presence = true;
                i += 1;
            }
            "--no-web" => {
                flags.no_web = true;
                i += 1;
            }
            "--web" => {
                flags.web = true;
                // --web enables the dashboard. Idle web startup uses the
                // daemon/no-terminal-TUI path; a task still runs through the
                // normal frontend selection below.
                // Optional port argument (next arg if it's numeric)
                if i + 1 < args.len() && args[i + 1].parse::<u16>().is_ok() {
                    flags.web_port = args[i + 1].parse().unwrap();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--bind" => {
                if i + 1 < args.len() {
                    let ip = args[i + 1].parse::<IpAddr>().map_err(|_| {
                        CallerError::Config(format!(
                            "--bind: '{}' is not a valid IP address",
                            args[i + 1]
                        ))
                    })?;
                    flags.web_bind = Some(ip);
                    i += 2;
                } else {
                    return Err(CallerError::Config("Missing value for --bind".to_string()));
                }
            }
            arg if is_retired_owner_arg(arg) => {
                return Err(CallerError::Config(RETIRED_OWNER_ERROR.to_string()));
            }
            "--no-tls" => {
                flags.no_tls = true;
                i += 1;
            }
            "--allow-public-plaintext" => {
                flags.allow_public_plaintext = true;
                i += 1;
            }
            "--tls" => {
                // Serve the dashboard over HTTPS/WSS. Installed access certs
                // are preferred unless --tls-cert/--tls-key override them.
                flags.tls = true;
                i += 1;
            }
            "--tls-cert" => {
                if i + 1 < args.len() {
                    flags.tls_cert = Some(args[i + 1].clone());
                    flags.tls = true; // a cert override implies TLS
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --tls-cert".to_string(),
                    ));
                }
            }
            "--tls-key" => {
                if i + 1 < args.len() {
                    flags.tls_key = Some(args[i + 1].clone());
                    flags.tls = true; // a key override implies TLS
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --tls-key".to_string(),
                    ));
                }
            }
            "--mtls" => {
                flags.mtls = true;
                flags.tls = true; // mTLS necessarily implies TLS.
                i += 1;
            }
            "--mtls-ca" => {
                if i + 1 < args.len() {
                    flags.mtls_ca = Some(args[i + 1].clone());
                    flags.mtls = true;
                    flags.tls = true;
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --mtls-ca".to_string(),
                    ));
                }
            }
            "--transcription" => {
                flags.transcription = true;
                i += 1;
            }
            "--agent" => {
                if i + 1 < args.len() {
                    let backend = external_agent::AgentBackend::from_str_loose(&args[i + 1])
                        .ok_or_else(|| {
                            CallerError::Config(format!(
                                "Unknown agent backend: '{}'. Valid options: codex, claude-code, kimi, pi, agy",
                                args[i + 1]
                            ))
                        })?;
                    flags.agent_backend = Some(backend);
                    i += 2;
                } else {
                    return Err(CallerError::Config("Missing value for --agent".to_string()));
                }
            }
            "--advertise-url" => {
                // Repeatable: every occurrence appends one URL in the
                // order given. The full list replaces config + auto-
                // detection when non-empty.
                if i + 1 < args.len() {
                    flags.advertise_urls.push(args[i + 1].clone());
                    i += 2;
                } else {
                    return Err(CallerError::Config(
                        "Missing value for --advertise-url".to_string(),
                    ));
                }
            }
            "--record-display" => {
                if i + 1 >= args.len() {
                    return Err(CallerError::Config(
                        "--record-display requires a display ID (e.g. 50 for :50)".to_string(),
                    ));
                }
                let raw = args[i + 1].trim_start_matches(':');
                let id: u32 = raw.parse().map_err(|_| {
                    CallerError::Config(format!(
                        "--record-display: '{}' is not a valid display ID",
                        args[i + 1]
                    ))
                })?;
                flags.record_displays.push(id);
                i += 2;
            }
            "--" => {
                // Standard end-of-flags separator: everything after is task
                // text, however it starts — the escape hatch for prose (or a
                // pasted token) that would otherwise read as a flag.
                task_parts.extend(args[i + 1..].iter().cloned());
                break;
            }
            other => {
                if other.starts_with('-') {
                    return Err(CallerError::Config(format!(
                        "Unknown CLI flag: {}. Use --help to see valid options.",
                        other
                    )));
                }
                task_parts.push(other.to_string());
                i += 1;
            }
        }
    }

    if !task_parts.is_empty() {
        flags.task = Some(task_parts.join(" "));
    }
    if flags.task.is_some() && flags.task_file.is_some() {
        return Err(CallerError::Config(
            "`--task-file` cannot be combined with a positional task".to_string(),
        ));
    }
    if flags.browser_extension_policy.is_some() != flags.browser_extension_policy_sha256.is_some() {
        return Err(CallerError::Config("--browser-extension-policy and --browser-extension-policy-sha256 must be supplied together".into()));
    }
    validate_tls_cli_flags(&flags)?;

    Ok(CliParseOutcome::Flags(Box::new(flags)))
}

/// Wire the fission branch lifecycle into a startup path: spawn the bus
/// watcher that feeds branch session lifecycle/diff events into the durable
/// fission ledger, and rehydrate routes for branches that were still running
/// when the previous process exited. Every startup path that can host a
/// managed Codex conversation (and therefore a `fission_spawn`) must call
/// this, or spawned branches complete without their ledger statuses ever
/// flipping.
fn start_fission_lifecycle(
    bus: &EventBus,
    session_log: &SharedSessionLog,
) -> tokio::task::JoinHandle<()> {
    let watcher = fission_lifecycle::spawn_fission_lifecycle_watcher(bus);
    match fission_lifecycle::rehydrate_from_logs(&platform::intendant_home().join("logs")) {
        Ok(0) => {}
        Ok(count) => slog(session_log, |l| {
            l.info(&format!(
                "Rehydrated {count} fission branch route(s) from persisted ledgers"
            ))
        }),
        Err(err) => slog(session_log, |l| {
            l.warn(&format!("Fission branch route rehydration failed: {err}"))
        }),
    }
    watcher
}

fn extract_json(text: &str) -> Option<&str> {
    // Try to find JSON in ```json code fences
    if let Some(start) = text.find("```json") {
        let json_start = start + 7;
        if let Some(end) = text[json_start..].find("```") {
            let candidate = text[json_start..json_start + end].trim();
            if candidate.starts_with('{') {
                return Some(candidate);
            }
        }
    }

    // Try generic code fences
    if let Some(start) = text.find("```") {
        let after_fence = start + 3;
        let json_start = if let Some(nl) = text[after_fence..].find('\n') {
            after_fence + nl + 1
        } else {
            after_fence
        };
        if let Some(end) = text[json_start..].find("```") {
            let candidate = text[json_start..json_start + end].trim();
            if candidate.starts_with('{') {
                return Some(candidate);
            }
        }
    }

    // Try bare JSON - find first { and last }
    if let Some(start) = text.find('{') {
        if let Some(end) = text.rfind('}') {
            if end > start {
                let candidate = &text[start..=end];
                if serde_json::from_str::<serde_json::Value>(candidate).is_ok() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// Parse a `BRIEF: ...` line from the model's last response.
/// Returns `(brief_text, was_explicit)` — `was_explicit` is false when falling back.
fn parse_brief(text: &str) -> (String, bool) {
    // Look for explicit BRIEF: marker (scan from end for last occurrence)
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("BRIEF:") {
            let brief = rest.trim();
            if !brief.is_empty() {
                return (brief.to_string(), true);
            }
        }
    }
    // Fallback: extract first 1-2 sentences from the text
    (extract_brief_from_text(text), false)
}

/// Extract a short brief from freeform text by taking the first 1-2 sentences.
fn extract_brief_from_text(text: &str) -> String {
    let cleaned = text.trim();
    if cleaned.is_empty() {
        return "Task completed.".to_string();
    }
    // Skip markdown headers and blank lines to find the first content line(s)
    let mut sentences = String::new();
    let mut sentence_count = 0;
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("```")
            || trimmed.starts_with("BRIEF:")
        {
            if sentence_count > 0 {
                break; // Stop at first blank/header after content
            }
            continue;
        }
        // Strip markdown formatting
        let plain = trimmed
            .trim_start_matches("- ")
            .trim_start_matches("* ")
            .trim_start_matches("> ");
        if !sentences.is_empty() {
            sentences.push(' ');
        }
        sentences.push_str(plain);
        sentence_count += 1;
        if sentence_count >= 2 || sentences.len() > 200 {
            break;
        }
    }
    if sentences.is_empty() {
        return "Task completed.".to_string();
    }
    // Truncate if still too long
    if sentences.len() > 200 {
        let cut = char_boundary_at_or_before(&sentences, 200);
        if let Some(pos) = sentences[..cut].rfind(". ") {
            sentences.truncate(pos + 1);
        } else {
            sentences.truncate(cut);
            sentences.push_str("...");
        }
    }
    sentences
}

/// Returns (json_string, had_context_directives).
/// Empty json_string means no commands to execute.
fn apply_context_directives(json_str: &str, conversation: &mut Conversation) -> (String, bool) {
    let mut value: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(_) => return (json_str.to_string(), false),
    };

    let mut had_context = false;

    if let Some(context) = value.get("context").cloned() {
        had_context = true;

        // Apply drop_turns
        if let Some(drops) = context.get("drop_turns").and_then(|d| d.as_array()) {
            let indices: Vec<usize> = drops
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect();
            conversation.drop_turns(&indices);
        }

        // Apply summarize
        if let Some(summarize) = context.get("summarize") {
            if let (Some(turns), Some(summary)) = (
                summarize.get("turns").and_then(|t| t.as_array()),
                summarize.get("summary").and_then(|s| s.as_str()),
            ) {
                let indices: Vec<usize> = turns
                    .iter()
                    .filter_map(|v| v.as_u64().map(|n| n as usize))
                    .collect();
                conversation.summarize_turns(&indices, summary);
            }
        }

        // Strip context field before passing to agent
        if let Some(obj) = value.as_object_mut() {
            obj.remove("context");
        }
    }

    // Check if there are commands; if not, return empty to signal no commands
    let has_commands = value
        .get("commands")
        .and_then(|c| c.as_array())
        .is_some_and(|a| !a.is_empty());

    if !has_commands {
        return (String::new(), had_context);
    }

    (
        serde_json::to_string(&value).unwrap_or_else(|_| json_str.to_string()),
        had_context,
    )
}

/// Finalize a command batch before dispatch by normalizing legacy command
/// aliases (`writeFile` → `editFile`) in one parse and serialize.
pub(crate) fn finalize_command_batch(json_str: &str) -> String {
    let mut value: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(_) => return json_str.to_string(),
    };

    if let Some(commands) = value.get_mut("commands").and_then(|c| c.as_array_mut()) {
        for cmd in commands.iter_mut() {
            if let Some("writeFile") = cmd.get("function").and_then(|f| f.as_str()) {
                cmd["function"] = serde_json::Value::String("editFile".to_string());
                if cmd.get("operation").is_none() {
                    cmd["operation"] = serde_json::Value::String("write".to_string());
                }
            }
        }
    }

    serde_json::to_string(&value).unwrap_or_else(|_| json_str.to_string())
}

/// Try to encode a captureScreen result as base64 image data.
/// Returns `Some(vec![ImageData])` on success, `None` on any failure.
fn encode_screenshot(result_text: &str) -> Option<Vec<conversation::ImageData>> {
    let parsed: serde_json::Value = serde_json::from_str(result_text).ok()?;
    if parsed.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let path_str = parsed.get("screenshot_path").and_then(|v| v.as_str())?;
    let bytes = std::fs::read(path_str).ok()?;
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(vec![conversation::ImageData {
        media_type: "image/png".to_string(),
        data: encoded,
    }])
}

/// Auto-launch Xvfb when no working display exists and the batch needs one.
///
/// Detection flow:
/// 1. Already launched (`xvfb_guard` is `Some`)? → skip
/// 2. User display is granted and current DISPLAY is accessible? Yes → skip
/// 3. Batch contains `captureScreen`, any `execAsAgent`, or native CU? No → skip
/// 4. Launch Xvfb and retain its id in the session-owned guard
/// 5. On failure → reject this batch so the runtime cannot discover another
///    session's Xvfb from host-global lock files
///
/// We launch on execAsAgent (not just captureScreen) because GUI applications
/// started in early turns must share the same display that captureScreen will
/// later capture. The guard's display id is applied only to this session's
/// runtime children; launching only on captureScreen is too late — the app
/// would already be running on a different (or no) display.
///
/// `facts` carries the batch's trigger booleans, derived once per batch —
/// this function used to re-parse the full batch JSON (twice) to answer them.
async fn maybe_auto_launch_xvfb(
    facts: &BatchFacts,
    xvfb_guard: &mut Option<vision::XvfbGuard>,
    provider_name: &str,
    session_log: &SharedSessionLog,
    user_display_granted: bool,
    has_cu_calls: bool,
) -> Result<(), String> {
    maybe_auto_launch_xvfb_with(
        facts,
        xvfb_guard,
        provider_name,
        session_log,
        user_display_granted,
        has_cu_calls,
        display::synthetic::armed(),
        vision::virtual_displays_supported(),
        vision::display_config_for_provider,
        |config| async move { vision::launch_display(&config).await },
    )
    .await
}

/// Injectable core of [`maybe_auto_launch_xvfb`]. The production wrapper
/// supplies the platform allocator and launcher; tests inject hostile launch
/// outcomes without depending on the host having (or not having) Xvfb.
#[allow(clippy::too_many_arguments)]
async fn maybe_auto_launch_xvfb_with<ConfigFn, LaunchFn, LaunchFuture>(
    facts: &BatchFacts,
    xvfb_guard: &mut Option<vision::XvfbGuard>,
    provider_name: &str,
    session_log: &SharedSessionLog,
    user_display_granted: bool,
    has_cu_calls: bool,
    synthetic_display_armed: bool,
    virtual_displays_supported: bool,
    display_config_for_provider: ConfigFn,
    launch_display: LaunchFn,
) -> Result<(), String>
where
    ConfigFn: FnOnce(&str) -> Option<vision::DisplayConfig>,
    LaunchFn: FnOnce(vision::DisplayConfig) -> LaunchFuture,
    LaunchFuture: std::future::Future<Output = Result<vision::XvfbGuard, CallerError>>,
{
    if xvfb_guard.is_some() {
        return Ok(());
    }
    if !facts.has_capture_screen && !facts.has_exec && !has_cu_calls {
        return Ok(());
    }
    // The fail-closed mock rig's synthetic backend is explicitly OS-free.
    // Allocating Xvfb here contradicts that contract, consumes the shared
    // host display range, and can leave stale sockets when CI cancels a job.
    // Native CU and capture continue through the already-armed synthetic
    // backend; ordinary shell commands need no display at all. The legacy
    // runtime captureScreen command cannot reach that backend, so reject it
    // before the runtime can invoke an OS capture tool against inherited X11.
    if synthetic_display_armed {
        if facts.has_capture_screen {
            return Err(
                "Legacy captureScreen is unavailable in synthetic display mode; the batch was \
                 not executed and no OS display was touched. Use native screenshot computer use."
                    .to_string(),
            );
        }
        return Ok(());
    }
    // Xvfb is a Linux-only isolation backend. Native-display platforms keep
    // their existing runtime-side permission handling and never treat the
    // absence of Xvfb as a batch failure.
    if !virtual_displays_supported {
        return Ok(());
    }
    // Memoized accessible-display verdict: this function runs on every
    // exec/captureScreen batch, `is_display_accessible()` forks `xdpyinfo`
    // per call on Linux, and the probe result feeds only the one-time log
    // line below. Only the accessible outcome is memoized — while no display
    // exists we keep probing, so a machine that gains an X server later (or
    // retries after a failed Xvfb launch) is still picked up. The memo is
    // NOT blindly sticky: before trusting it, revalidate fork-free that the
    // display is still alive (`existing_display_memo_still_valid`) — a
    // session can latch onto another session's Xvfb, and once that owner's
    // guard kills the server, a sticky memo would pin every later batch to
    // a dead display and auto-launch could never self-heal.
    static EXISTING_DISPLAY: std::sync::Mutex<Option<(u32, u32, u32)>> =
        std::sync::Mutex::new(None);
    if user_display_granted {
        let mut memo = EXISTING_DISPLAY.lock().unwrap_or_else(|e| e.into_inner());
        if memo.is_some() {
            if existing_display_memo_still_valid() {
                return Ok(());
            }
            // The memoized display died — clear and fall through to the
            // full probe so Xvfb auto-launch can recover.
            *memo = None;
        }
    }
    // If a display is already accessible (e.g. DISPLAY was set before launch,
    // or on macOS where the native display is always available), skip Xvfb.
    // Don't emit DisplayReady — no DisplaySession exists, so the web dashboard
    // can't connect via WebRTC. Recording uses the legacy platform ffmpeg path
    // directly (x11grab on Linux, screencapture/image2pipe on macOS).
    if user_display_granted && vision::is_display_accessible() {
        let default_display = if cfg!(target_os = "macos") { 0 } else { 99 };
        let display_id = std::env::var("DISPLAY")
            .ok()
            .and_then(|d| d.trim_start_matches(':').parse::<u32>().ok())
            .unwrap_or(default_display);
        let (width, height) = query_display_resolution(display_id);
        *EXISTING_DISPLAY.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((display_id, width, height));
        slog(session_log, |l| {
            l.info(&format!(
                "Using existing display :{} ({}x{}) — no web slot (no DisplaySession)",
                display_id, width, height
            ))
        });
        return Ok(());
    }
    let Some(config) = display_config_for_provider(provider_name) else {
        let message = "No unoccupied virtual display is available; the batch was not executed.";
        slog(session_log, |l| l.warn(message));
        return Err(message.to_string());
    };
    let trigger = if facts.has_capture_screen {
        "captureScreen"
    } else if facts.has_exec {
        "execAsAgent (display needed)"
    } else {
        "native computer use"
    };
    let virtual_id = match config.target {
        computer_use::DisplayTarget::Virtual { id } => id,
        _ => return Err("Virtual-display allocation returned a non-virtual target.".to_string()),
    };
    slog(session_log, |l| {
        l.info(&format!(
            "Auto-launching Xvfb :{} at {}x{} for {}",
            virtual_id, config.width, config.height, trigger
        ))
    });
    match launch_display(config).await {
        Ok(guard) => {
            // Phase 1: no DisplayReady for virtual displays — no DisplaySession means no web slot.
            // The agent uses this display for CU via X11 tools directly.
            slog(session_log, |l| {
                l.info(&format!(
                    "Xvfb :{} launched (no web slot in phase 1)",
                    virtual_id
                ))
            });
            *xvfb_guard = Some(guard);
            Ok(())
        }
        Err(e) => {
            let message = format!(
                "Virtual display launch failed; the batch was not executed and may be retried: {e}"
            );
            slog(session_log, |l| l.warn(&message));
            Err(message)
        }
    }
}

/// Whether the display the accessible-display memo trusted is still
/// plausibly alive, without forking a probe.
///
/// macOS: the native display is always accessible
/// (`vision::is_display_accessible` is constant `true` there), so the memo
/// cannot go stale. X11: stat the current `DISPLAY`'s socket — an Xvfb
/// killed by its owning session's `XvfbGuard` removes `/tmp/.X11-unix/X<n>`.
/// Non-local `DISPLAY` values (ssh forwarding, `host:10.0`) have no socket
/// to stat: treat as not-validated so the full probe re-runs each batch,
/// matching pre-memo behavior for those setups.
fn existing_display_memo_still_valid() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    match std::env::var("DISPLAY") {
        Ok(display) => x11_socket_path_in(std::path::Path::new("/tmp/.X11-unix"), &display)
            .map(|path| path.exists())
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// `<socket_dir>/X<n>` for a local `:<n>[.screen]` DISPLAY value; `None`
/// for non-local forms (anything not starting with `:`).
fn x11_socket_path_in(socket_dir: &std::path::Path, display: &str) -> Option<std::path::PathBuf> {
    let rest = display.strip_prefix(':')?;
    let num: u32 = rest.split('.').next()?.parse().ok()?;
    Some(socket_dir.join(format!("X{num}")))
}

/// Query the resolution of the native display.
/// Returns the logical (point) resolution, not device pixels
/// (e.g. 1339x837 on a Retina display, not the 2x device pixel size).
/// Primary method is an in-process CoreGraphics query; falls back to
/// system_profiler, then a default.
#[cfg(target_os = "macos")]
pub(crate) fn query_display_resolution(_display_id: u32) -> (u32, u32) {
    // Primary method: in-process CoreGraphics (works in VMs where
    // system_profiler is empty). Same CGDisplayPixels* calls the retired
    // `swift -e` subprocess made — that spawn JIT-compiled a Swift snippet
    // (~0.5-2s) per query; the FFI call is microseconds and topology-fresh.
    if let Some((w, h)) = platform::main_display_pixel_size() {
        return (w, h);
    }
    // Fallback: system_profiler (may be empty in VMs)
    if let Ok(out) = std::process::Command::new("system_profiler")
        .arg("SPDisplaysDataType")
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("Resolution:") {
                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                if parts.len() >= 4 {
                    if let (Ok(w), Ok(h)) = (parts[1].parse::<u32>(), parts[3].parse::<u32>()) {
                        let is_retina = trimmed.to_lowercase().contains("retina");
                        if is_retina {
                            return (w / 2, h / 2);
                        }
                        return (w, h);
                    }
                }
            }
        }
    }
    (1920, 1080)
}

/// Query the resolution of an existing X11 display via xdpyinfo.
/// Returns (width, height) or a default of (1280, 720) if detection fails.
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub(crate) fn query_display_resolution(display_id: u32) -> (u32, u32) {
    let output = std::process::Command::new("xdpyinfo")
        .arg("-display")
        .arg(format!(":{}", display_id))
        .output();
    if let Ok(out) = output {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("dimensions:") {
                // "dimensions:    1280x720 pixels (338x190 millimeters)"
                if let Some(dims) = trimmed.split_whitespace().nth(1) {
                    let parts: Vec<&str> = dims.split('x').collect();
                    if parts.len() == 2 {
                        if let (Ok(w), Ok(h)) = (parts[0].parse(), parts[1].parse()) {
                            return (w, h);
                        }
                    }
                }
            }
        }
    }
    (1280, 720)
}

/// No X11 / `xdpyinfo` on Windows. Return the same conservative default
/// the X11 path falls back to; Tier-1's DXGI backend will report the real
/// resolution via the display enumeration path instead.
#[cfg(target_os = "windows")]
pub(crate) fn query_display_resolution(_display_id: u32) -> (u32, u32) {
    (1280, 720)
}

/// Start recording external displays (--record-display) directly on the registry.
/// Does NOT emit DisplayReady — external displays have no DisplaySession, so the
/// web dashboard can't connect. Recording captures independently: x11grab on
/// Linux, in-process ScreenCaptureKit on macOS.
async fn start_external_display_recordings(
    displays: &[u32],
    registry: &std::sync::Arc<tokio::sync::RwLock<recording::RecordingRegistry>>,
    bus: &EventBus,
) {
    for &id in displays {
        let (width, height) = query_display_resolution(id);
        eprintln!("Recording external display :{} ({}x{})", id, width, height);
        let mut reg = registry.write().await;
        if !reg.is_enabled() {
            eprintln!("Recording not enabled in config — skipping :{}", id);
            continue;
        }
        if !recording::is_ffmpeg_available() {
            eprintln!("ffmpeg not available — skipping :{}", id);
            continue;
        }
        match reg.start_external_display(id, width, height, bus).await {
            Ok(stream_name) => {
                bus.send(AppEvent::RecordingStarted { stream_name });
            }
            Err(e) => {
                eprintln!("Failed to start recording for :{}: {}", id, e);
                bus.send(AppEvent::RecordingError {
                    stream_name: format!("display_{id}"),
                    message: e,
                });
            }
        }
    }
}

/// Side effects a user approval carries beyond unblocking the waiting
/// command: dedup recording for plain approvals, autonomy escalation for
/// approve-all, and the first DisplayControl approval granting user-display
/// access session-wide. Every approval surface (JSON stdin, dashboard/MCP
/// registry) must apply these identically, or an approval "succeeds" and
/// the action still fails its grant check afterwards.
/// Shared side effects for NATIVE approvals (runtime batches and
/// controller-dispatched tool calls), applied identically by every surface
/// (JSON stdin, web, MCP): Approve records the action's dedup source —
/// scoped to `session_id` and content-aware for content-bearing actions
/// (see `autonomy::batch_dedup_source`) — ApproveAll escalates autonomy to
/// Full for exactly the card's session (its dial override; the owner's
/// ratified session-scoped approve-all — daemon-wide Full moves only
/// through Settings/`ctl settings autonomy`/`SetAutonomy`), and
/// DisplayControl grants user display access. `session_id: None` — the
/// single-session shapes sharing the `""` dedup bucket — keeps the global
/// raise: those shapes ARE the whole daemon, and a pseudo-session there
/// would lie.
///
/// External-agent approvals deliberately do NOT route here: their
/// "Approve all" is Intendant-enforced per external session
/// (`DrainApprovalGrants` in the agent event loop) — the same
/// one-session blast radius this arm now gives native cards.
async fn apply_user_approval(
    response: event::ApprovalResponse,
    cat: autonomy::ActionCategory,
    session_id: Option<&str>,
    dedup_source: &str,
    autonomy: &SharedAutonomy,
    bus: &EventBus,
) {
    let mut state = autonomy.write().await;
    match response {
        event::ApprovalResponse::Approve => state.record_approved_command(session_id, dedup_source),
        event::ApprovalResponse::ApproveAll => match session_id {
            Some(session) => state.set_session_autonomy_full(session),
            None => state.level = AutonomyLevel::Full,
        },
        // Answer resolves question prompts; it grants nothing.
        event::ApprovalResponse::Skip
        | event::ApprovalResponse::Deny
        | event::ApprovalResponse::Answer { .. } => return,
    }
    if cat == autonomy::ActionCategory::DisplayControl && !state.user_display_granted {
        state.user_display_granted = true;
        // Approving an agent display-control action IS the agent opt-in.
        bus.send(AppEvent::UserDisplayGranted {
            display_id: 0,
            agent_visible: true,
        });
    }
}

/// Format a human-readable command preview from raw JSON (for approval display).
fn format_command_preview(json_str: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json_str) {
        if let Some(commands) = parsed.get("commands").and_then(|c| c.as_array()) {
            let summaries: Vec<String> = commands
                .iter()
                .map(|cmd| {
                    let func = cmd.get("function").and_then(|f| f.as_str()).unwrap_or("?");
                    match func {
                        "execAsAgent" => {
                            let command =
                                cmd.get("command").and_then(|c| c.as_str()).unwrap_or("?");
                            format!("exec: {}", command)
                        }
                        "writeFile" | "editFile" => {
                            let path = cmd.get("file_path").and_then(|p| p.as_str()).unwrap_or("?");
                            format!("{}: {}", func, path)
                        }
                        "inspectPath" => {
                            let path = cmd.get("path").and_then(|p| p.as_str()).unwrap_or("?");
                            format!("inspect: {}", path)
                        }
                        "browse" => {
                            let url = cmd.get("url").and_then(|u| u.as_str()).unwrap_or("?");
                            format!("browse: {}", url)
                        }
                        _ => func.to_string(),
                    }
                })
                .collect();
            if !summaries.is_empty() {
                return summaries.join(" | ");
            }
        }
    }
    // Fallback: full raw JSON (UI handles collapsing)
    json_str.to_string()
}

/// Set up a fresh conversation with the working directory, project instructions,
/// and skills (without a task).
/// Used by both `setup_fresh_conversation` and the persistent presence conversation.
fn setup_fresh_conversation_no_task(conv: &mut Conversation, project: &Project) {
    // Inject project root so the model knows which directory to work in
    conv.add_user(
        MessageProvenance::SystemInjection,
        format!(
            "Working directory: {}\nThis is the project you should examine and modify. \
All relative paths and commands execute from this directory.",
            project.root.display()
        ),
    );
    conv.add_assistant(
        "Understood. I will work within the specified project directory.".to_string(),
    );

    // Inject INTENDANT.md instructions
    if let Some(instructions) = prompts::load_project_instructions(Some(&project.root)) {
        conv.add_user(MessageProvenance::SystemInjection, instructions);
        conv.add_assistant("Acknowledged. I will follow the project instructions.".to_string());
    }

    // Inject skill catalog
    let discovered_skills = skills::discover_skills(Some(&project.root));
    if !discovered_skills.is_empty() {
        let catalog = skills::format_skill_catalog(&discovered_skills);
        conv.add_user(MessageProvenance::SystemInjection, catalog);
        conv.add_assistant("Acknowledged. I see the available skills.".to_string());
    }
}

/// Set up a fresh conversation with the working directory, project instructions,
/// skills, and a task.
#[allow(dead_code)]
fn setup_fresh_conversation(conv: &mut Conversation, project: &Project, task: &str) -> u64 {
    setup_fresh_conversation_no_task(conv, project);
    conv.add_user(MessageProvenance::Task, task.to_string())
}

/// Set up a fresh conversation with the working directory, project instructions,
/// skills, a task, and optional user-attached images. When images are present,
/// they are added to the same user message as the task so the model sees them
/// as inline context.
/// Returns the seq of the task message, so callers can emit its canonical
/// `conversation_message` record (this helper has no session-log handle).
fn setup_fresh_conversation_with_attachments(
    conv: &mut Conversation,
    project: &Project,
    task: &str,
    images: Vec<conversation::ImageData>,
) -> u64 {
    setup_fresh_conversation_no_task(conv, project);
    if images.is_empty() {
        conv.add_user(MessageProvenance::Task, task.to_string())
    } else {
        conv.add_user_with_images(MessageProvenance::Task, task.to_string(), images)
    }
}

/// Spawn a listener that reacts to display grant/revoke events.
/// On grant: create a DisplaySession (Wayland) and emit DisplayReady.
/// On revoke: stop the session and remove it from the registry.
///
/// Also the owner of dashboard-created virtual displays: it consumes
/// `ControlMsg::CreateVirtualDisplay` off the lossless intent lane (this task is the one
/// place with the session/frame registries the create needs), and holds
/// their `XvfbGuard`s as task-local state — created displays die with the
/// daemon, on tile close (revoke of their id), or on capture loss.
pub fn spawn_user_display_listener(
    bus: EventBus,
    session_registry: display::SharedSessionRegistry,
    frame_registry: Option<std::sync::Arc<tokio::sync::RwLock<frames::FrameRegistry>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Every event this task acts on rides the lossless intent lane. A
        // virtual-display create can take long enough for the best-effort
        // broadcast ring to lap; dropping either a create request or a
        // grant/revoke/capture-loss transition would leave the caller and
        // display registry out of sync.
        let mut rx = bus.subscribe_intents();
        let mut virtual_display_guards = virtual_display::VirtualDisplayGuards::new();
        while let Some(event) = rx.recv().await {
            match event {
                AppEvent::UserDisplayGranted {
                    display_id,
                    agent_visible,
                } => {
                    activate_user_display(
                        &bus,
                        &session_registry,
                        frame_registry.clone(),
                        display_id,
                        agent_visible,
                    )
                    .await;
                }
                AppEvent::ControlCommand(ControlMsg::CreateVirtualDisplay {
                    request_id,
                    width,
                    height,
                    minimum_display_id,
                    maximum_display_id,
                }) => {
                    virtual_display::create_virtual_display(
                        &bus,
                        &session_registry,
                        frame_registry.clone(),
                        &mut virtual_display_guards,
                        virtual_display::VirtualDisplayCreateOptions {
                            width,
                            height,
                            minimum_display_id,
                            maximum_display_id,
                        },
                        request_id,
                    )
                    .await;
                }
                AppEvent::ControlCommand(ControlMsg::DestroyVirtualDisplay {
                    request_id,
                    display_id,
                    capture_generation,
                    note,
                }) => {
                    virtual_display::destroy_virtual_display(
                        &bus,
                        &session_registry,
                        &mut virtual_display_guards,
                        &request_id,
                        display_id,
                        &capture_generation,
                        note.as_deref(),
                    )
                    .await;
                }
                AppEvent::UserDisplayRevoked { display_id, .. } => {
                    virtual_display::fail_pending_virtual_display_create(
                        &bus,
                        &mut virtual_display_guards,
                        display_id,
                        "virtual display create was revoked before completion",
                    );
                    deactivate_user_display(&session_registry, display_id).await;
                    // Closing the tile of a dashboard-created display IS its
                    // destroy: nothing else owns it, and leaving the Xvfb
                    // running would leak displays with no way to kill them.
                    virtual_display::reap_virtual_display(
                        &bus,
                        &mut virtual_display_guards,
                        display_id,
                        "tile closed",
                    )
                    .await;
                }
                AppEvent::DisplayCaptureLost {
                    display_id,
                    capture_generation: None,
                    ref reason,
                } => {
                    // Capture backend stopped unexpectedly (portal session
                    // ended, backend crashed, etc.).  Remove the session from
                    // the registry so a re-grant creates a fresh one.
                    eprintln!(
                        "[user_display] Capture lost for display {}: {}",
                        display_id, reason,
                    );
                    if let Some(session) = session_registry.write().await.remove(display_id) {
                        session.stop().await;
                    }
                    virtual_display::reap_virtual_display(
                        &bus,
                        &mut virtual_display_guards,
                        display_id,
                        "capture lost",
                    )
                    .await;
                }
                AppEvent::DisplayCaptureLost {
                    capture_generation: Some(_),
                    ..
                } => {
                    // Generation-bound public retirements are emitted only
                    // after the virtual-display owner has already validated
                    // and cleaned the exact generation. Their lossless-lane
                    // copy must not touch a replacement that reused the id.
                }
                AppEvent::VirtualDisplayCaptureLost {
                    display_id,
                    ref capture_generation,
                    ref reason,
                } => {
                    virtual_display::handle_virtual_display_capture_lost(
                        &bus,
                        &session_registry,
                        &mut virtual_display_guards,
                        display_id,
                        capture_generation,
                        reason,
                    )
                    .await;
                }
                AppEvent::VirtualDisplayCaptureReadiness {
                    display_id,
                    ref capture_generation,
                    ready,
                    ref reason,
                } => {
                    virtual_display::handle_virtual_display_capture_readiness(
                        &bus,
                        &session_registry,
                        &mut virtual_display_guards,
                        display_id,
                        capture_generation,
                        ready,
                        reason.clone(),
                    )
                    .await;
                }
                _ => {}
            }
        }
    })
}

fn is_simple_task(task: &str) -> bool {
    // A simple task is a single line with no complex indicators
    let lines: Vec<&str> = task.lines().collect();
    if lines.len() > 3 {
        return false;
    }

    let lower = task.to_lowercase();
    let complex_indicators = [
        "research",
        "investigate",
        "implement",
        "build",
        "refactor",
        "migrate",
        "deploy",
        "set up",
        "analyze",
        "compare",
        "design",
        "create a",
    ];

    for indicator in &complex_indicators {
        if lower.contains(indicator) {
            return false;
        }
    }

    // Short tasks are simple
    task.len() < 100
}

/// Effective write-sandbox enablement: ON by default on macOS/Linux and
/// opt-in on Windows. `--sandbox` forces it on (winning over
/// `--no-sandbox` — when both are given, keep the confinement),
/// `--no-sandbox` forces it off, otherwise an explicit `[sandbox] enabled`
/// in intendant.toml decides before the platform default.
fn sandbox_enabled(flags: &CliFlags, config_enabled: Option<bool>) -> bool {
    // Default ON everywhere except Windows: a Windows write grant is an
    // inheritable ACE, and `SetNamedSecurityInfoW` propagates it through
    // the whole granted subtree synchronously — on a real project tree
    // (or a shared toolchain cache) that turns daemon startup into a
    // minutes-long DACL rewrite (proven live: every e2e daemon hit its
    // boot timeout on the CI runner). Until the Windows mechanism is
    // redesigned (scoped per-spawn stamping like the scoped shells, not
    // whole-tree startup grants), the Windows sandbox stays opt-in via
    // `--sandbox` / `[sandbox] enabled = true`, and enabling it accepts
    // the first-stamp propagation cost on large trees.
    let platform_default = !cfg!(windows);
    flags.sandbox || (!flags.no_sandbox && config_enabled.unwrap_or(platform_default))
}

fn configure_sandbox_env(
    flags: &CliFlags,
    project: &Project,
    log_dir: &std::path::Path,
    // `None` = projectless daemon: the write scope is scratch + the session
    // log dir + the daemon state root's `logs/` subtree + explicit absolute
    // grants only — the launch cwd and credential-bearing state siblings never
    // become writable by accident. Every other path passes the project root.
    project_write_scope: Option<&std::path::Path>,
) {
    let enabled = sandbox_enabled(flags, project.config.sandbox.enabled);

    // Record the startup resolution so the dashboard settings surface and
    // the denial-consent flow can recompute the grant env live (the flag
    // lock pins the state for this daemon's lifetime).
    let base_cfg = match project_write_scope {
        Some(root) => {
            // Coordination-space bind (Track C): env override → derived
            // worktree-normalized key, resolved here at the edge so the
            // sandbox constructor stays pure.
            let (space_dir, _) = crate::coordination::paths::resolve_space_dir(
                crate::coordination::paths::env_override().as_deref(),
                &crate::platform::intendant_home(),
                root,
            );
            sandbox::SandboxConfig::default_for_project(root, log_dir, Some(&space_dir))
        }
        None => sandbox::SandboxConfig::projectless(log_dir),
    };
    sandbox::record_sandbox_startup(sandbox::SandboxRuntimeState {
        base_write_paths: base_cfg.write_paths,
        project_write_scope: project_write_scope.map(|p| p.to_path_buf()),
        flag_lock: if flags.sandbox {
            Some(true)
        } else if flags.no_sandbox {
            Some(false)
        } else {
            None
        },
    });

    let effective =
        match sandbox::apply_sandbox_state(enabled, &project.config.sandbox.extra_write_paths) {
            Ok(paths) => paths,
            Err(e) => {
                eprintln!("[sandbox] {e}; sandbox disabled");
                env::remove_var("INTENDANT_SANDBOX_WRITE_PATHS");
                return;
            }
        };
    if !enabled {
        return;
    }

    // Windows: the runtime child enforces writes via a WRITE_RESTRICTED
    // token, which needs RESTRICTED-write ACEs on the allowed paths. Stamp
    // them once for the daemon's lifetime (paths granted live later are
    // stamped per spawn through the refcounted table); the guard's Drop
    // and the startup journal sweep handle removal.
    #[cfg(windows)]
    {
        static DAEMON_WRITE_GRANTS: std::sync::Mutex<Option<win_sandbox::AceGuard>> =
            std::sync::Mutex::new(None);
        match win_sandbox::stamp_daemon_write_grants(&effective) {
            Ok(guard) => {
                *DAEMON_WRITE_GRANTS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(guard);
            }
            Err(e) => {
                // Fail closed: without the grants the restricted runtime
                // cannot write anywhere and its operations will error.
                eprintln!(
                    "[sandbox] failed to stamp Windows write grants ({e});                      sandboxed runtime writes will be denied"
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = effective;
}

/// The `--scoped-shell-exec` wrapper (see terminal::scoped_shell_command):
/// confine this PTY to the filesystem scope in INTENDANT_SCOPED_SHELL_POLICY
/// and run the shell given in argv. Never returns — on any failure it exits
/// non-zero with a message on stderr (which lands in the terminal pane),
/// and it FAILS CLOSED rather than running an unconfined shell.
///
/// Linux: apply Landlock to this process, then exec the shell in place.
/// Windows: stamp temporary RESTRICTED ACEs on the scope roots, spawn the
/// shell under a fully-restricted token (inheriting this wrapper's ConPTY),
/// wait, remove the ACEs, and exit with the shell's code — see
/// win_sandbox.rs for the model. macOS never reaches this wrapper (scoped
/// shells run under sandbox-exec directly).
fn run_scoped_shell_exec() -> ! {
    let fail = |message: String| -> ! {
        eprintln!("scoped shell: {message}");
        std::process::exit(1);
    };
    #[cfg(target_os = "linux")]
    {
        let policy_json = match env::var(terminal::SCOPED_SHELL_POLICY_ENV) {
            Ok(value) => value,
            Err(_) => fail(format!(
                "{} is not set; this mode is spawned internally by the daemon",
                terminal::SCOPED_SHELL_POLICY_ENV
            )),
        };
        let policy: terminal::ScopedShellPolicy = match serde_json::from_str(&policy_json) {
            Ok(policy) => policy,
            Err(e) => fail(format!("invalid sandbox policy: {e}")),
        };
        let config = sandbox::SandboxConfig {
            read_paths: policy.read,
            write_paths: policy.write,
            enabled: true,
        };
        match config.apply_to_current_process() {
            Ok(true) => {}
            Ok(false) => fail(
                "this kernel does not support Landlock, so the filesystem scope on your \
                 grant cannot be enforced; refusing to start an unconfined shell"
                    .to_string(),
            ),
            Err(e) => fail(format!("applying Landlock failed: {e}")),
        }

        let args: Vec<String> = env::args().skip(2).collect();
        let Some((shell, shell_args)) = args.split_first() else {
            fail("no shell given".to_string());
        };
        use std::os::unix::process::CommandExt as _;
        let mut command = std::process::Command::new(shell);
        command
            .args(shell_args)
            .env_remove(terminal::SCOPED_SHELL_POLICY_ENV);
        let e = command.exec();
        fail(format!("exec {shell}: {e}"));
    }
    #[cfg(windows)]
    {
        // The scope-root ACEs were stamped daemon-side (held by the
        // PtySession) — this wrapper only creates the restricted token,
        // runs the shell under the ConPTY it inherited, and proxies the
        // exit code.
        let args: Vec<String> = env::args().skip(2).collect();
        let Some((shell, shell_args)) = args.split_first() else {
            fail("no shell given".to_string());
        };
        match win_sandbox::run_scoped_shell(shell, shell_args) {
            Ok(code) => std::process::exit(code),
            Err(e) => fail(format!("Windows scoped shell failed: {e}")),
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        fail(
            "--scoped-shell-exec is the Linux/Windows scoped-shell wrapper; macOS scoped \
             shells run under sandbox-exec directly"
                .to_string(),
        );
    }
}

fn main() -> Result<(), CallerError> {
    // Private helper interception precedes even runtime/crypto/panic-hook setup,
    // config, auth, lease cleanup, logging, sockets and normal argument parsing.
    #[cfg(target_os = "macos")]
    if let Some(result) = browser_workspace::managed_keyboard::intercept_foreground_probe() {
        return result.map_err(CallerError::Display);
    }
    #[cfg(target_os = "macos")]
    if let Some(result) = intendant_platform::macos_browser::intercept_supervisor() {
        return result.map_err(CallerError::Display);
    }
    if let Some(result) = macos_monitor::intercept_helper() {
        return result.map_err(CallerError::Display);
    }
    normal_main()
}

#[tokio::main]
async fn normal_main() -> Result<(), CallerError> {
    // Install the process-wide rustls `CryptoProvider`. **Required
    // by rustls 0.23+**: without this, the first DTLS handshake
    // (typically when the WebRTC driver answers a federated peer's
    // offer — see `display::webrtc::driver`) panics with
    //   "Could not automatically determine the process-level
    //    CryptoProvider from Rustls crate features."
    // The panic kills the worker thread, the in-flight encoder is
    // torn down, and every subsequent offer also panics. Tests
    // call this via the `ensure_rustls_crypto_provider` helper in
    // `display::webrtc::tests`; production never installed it,
    // which surfaced during the 4d.3 E2E smoke test.
    //
    // `install_default()` returns `Err(Arc<CryptoProvider>)` if a
    // provider is already installed (idempotent); we ignore that.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Materialized OAuth credentials must never outlive the process:
    // this guard revokes all leases on every normal return from main
    // (the signal handler and the startup sweep cover the other exits).
    let _lease_shutdown_guard = credential_leases::LeaseShutdownGuard::new();

    // Panic hook: handle broken pipe gracefully and persist panic info
    // to the active session's log directory for post-mortem auditing.
    {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Broken pipe from println!/write! — exit cleanly
            let is_broken_pipe = if let Some(s) = info.payload().downcast_ref::<String>() {
                s.contains("Broken pipe")
            } else if let Some(s) = info.payload().downcast_ref::<&str>() {
                s.contains("Broken pipe")
            } else {
                false
            };
            if is_broken_pipe {
                std::process::exit(0);
            }

            // Write panic info to the session log directory if available.
            // This makes panics discoverable by audit agents alongside
            // session.jsonl and transcript files — no need to hunt for
            // app-backend.log or stderr captures.
            if let Some(dir) = PANIC_LOG_DIR.get() {
                let panic_path = dir.join("panic.log");
                let msg = format!(
                    "{}\n\nBacktrace:\n{:?}\n",
                    info,
                    std::backtrace::Backtrace::force_capture(),
                );
                let _ = std::fs::write(&panic_path, &msg);
            }

            default_hook(info);
        }));
    }

    // Ensure platform tool directories (Homebrew etc.) are in PATH.
    platform::ensure_tool_paths();

    // Internal wrapper mode for filesystem-scoped dashboard shells (Linux):
    // `intendant --scoped-shell-exec <shell> [args…]` with the sandbox
    // policy in INTENDANT_SCOPED_SHELL_POLICY. Applies Landlock to this
    // process (fail-closed) and execs the shell. Spawned only by
    // terminal::PtySession — not a user-facing command.
    if env::args().nth(1).as_deref() == Some("--scoped-shell-exec") {
        run_scoped_shell_exec();
    }

    // Windows: replay ACE journals orphaned by crashed scoped-shell
    // wrappers or runtime parents, so temporary RESTRICTED grants never
    // outlive a crash (see win_sandbox.rs).
    #[cfg(windows)]
    win_sandbox::sweep_stale_journals(&win_sandbox::journal_dir());

    // `intendant lan` was removed when the native dashboard certificate flow
    // became `intendant access`. Fail explicitly so the old command cannot be
    // misread as an ordinary task prompt.
    if env::args().nth(1).as_deref() == Some("lan") {
        eprintln!("error: `intendant lan` was removed; use `intendant access`");
        std::process::exit(1);
    }

    // Intercept `intendant org init <handle>` — creates (or prints) an org
    // root key on this daemon. Like `access`, this is a local path with no
    // project or provider setup. See docs/src/trust-architecture.md.
    if env::args().nth(1).as_deref() == Some("org") {
        let action = env::args().nth(2).unwrap_or_default();
        let handle = env::args().nth(3).unwrap_or_default();
        if action != "init" || handle.trim().is_empty() {
            eprintln!("usage: intendant org init <handle>");
            std::process::exit(2);
        }
        let cert_dir = access::backend::select_backend().cert_dir();
        return match access::org::load_or_create_org_identity(&cert_dir, handle.trim()) {
            Ok(identity) => {
                println!("org handle:   {}", handle.trim());
                println!("org root key: {}", identity.public_key_b64u());
                println!(
                    "key file:     {}",
                    access::org::org_key_path(&cert_dir, handle.trim()).display()
                );
                println!();
                println!(
                    "Daemons accept this org's grants after a root session trusts the key\n                     (Access → Advanced → Organizations, or POST /api/access/orgs/trust).\n                     Issue member grants from this daemon's Access page or\n                     POST /api/access/org-grants/issue."
                );
                Ok(())
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Intercept `intendant coordination …` — the keyless, daemonless
    // administrative surface over the coordination bus: `dir` prints the
    // resolved space directory; the C3 message-lane verbs (`messages`,
    // `read`, `send`, `delete`) go straight to the space's stores. Like
    // `org` (ruled §3.6/R5 + the C3 slice): local computation and direct
    // file access, no daemon reach, no IAM surface — the floor for sessions
    // the daemon didn't launch. Honors INTENDANT_COORDINATION_DIR so every
    // consumer shares one resolution rule; env/cwd/stdin are read inside
    // `coordination::cli::run`, the one process edge.
    if env::args().nth(1).as_deref() == Some("coordination") {
        let argv: Vec<String> = env::args().skip(2).collect();
        match coordination::cli::run(&argv) {
            0 => return Ok(()),
            code => std::process::exit(code),
        }
    }

    // Intercept `intendant transcripts …` — the keyless, daemonless
    // prose-export lane (Track NS, ruled R1): enumerates the raw
    // per-backend transcript stores and emits deterministic prose-only
    // JSONL through the message-search extractors, with export-time
    // redaction on by default (R8). Like `org`/`coordination`: local file
    // access only — no daemon reach, no provider keys, no IAM surface.
    if env::args().nth(1).as_deref() == Some("transcripts") {
        let argv: Vec<String> = env::args().skip(2).collect();
        match message_search::transcripts_cli(&argv) {
            0 => return Ok(()),
            code => std::process::exit(code),
        }
    }

    // Intercept `intendant custody <action>` — show, migrate, or restore
    // OS-keystore custody of the access private-key estate (Track K).
    // Keyless and local like `org`; migration is opt-in by ruling, never
    // an ambient side effect of some other command.
    if env::args().nth(1).as_deref() == Some("custody") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match key_custody::run_cli(argv) {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Intercept `intendant auth chatgpt <action>` before project and
    // provider initialization. Native ChatGPT OAuth owns its own account
    // store; this path must remain runnable on an otherwise unfueled daemon.
    if env::args().nth(1).as_deref() == Some("auth") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match openai_chatgpt_auth::run_cli(argv).await {
            Ok(()) => Ok(()),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };
    }

    // Intercept `intendant hosted-verify` — the out-of-band code-transparency
    // check against a rendezvous (docs/src/self-hosted-rendezvous.md). Like
    // `org`, a local path with no project or provider setup: deliberately
    // runnable from any machine, since page JS can never honestly
    // self-verify the origin that serves it.
    if env::args().nth(1).as_deref() == Some("hosted-verify") {
        let argv: Vec<String> = env::args().skip(2).collect();
        std::process::exit(hosted_verify::run_cli(argv).await);
    }

    // Intercept `intendant service <action>` — install/remove/inspect the
    // boot service for this binary (native supervisor per platform:
    // systemd / launchd / Task Scheduler / cron @reboot). Local path, no
    // project or provider setup. `service run` is the built-in
    // supervisor loop the Task Scheduler and cron backends point at.
    if env::args().nth(1).as_deref() == Some("service") {
        let args: Vec<String> = env::args().skip(2).collect();
        std::process::exit(service_mode::run_service_cli(&args));
    }

    // Intercept `intendant access <action>` before the main runtime setup.
    // This is a local certificate/enrollment path with no project, no .env,
    // and no provider selection.
    if env::args().nth(1).as_deref() == Some("vault") {
        let argv: Vec<String> = env::args().skip(2).collect();
        std::process::exit(vault_deposits::run_vault_cli(argv).await);
    }
    if env::args().nth(1).as_deref() == Some("access") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match access::run(argv).await {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Intercept `intendant peer <action>` before normal project/provider
    // initialization. Pairing creates or imports peer-issued mTLS client
    // identities and writes `[[peer]]` config; it should not need an API key.
    if env::args().nth(1).as_deref() == Some("peer") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match peer::pairing::run(argv).await {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Intercept `intendant setup <action>` before normal project/provider
    // initialization. These are host setup/repair commands and must not need
    // an API key or a detected project.
    if env::args().nth(1).as_deref() == Some("setup") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match setup::run(argv).await {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Intercept `intendant codex-cloud <action>` before project/provider
    // initialization. Codex Cloud is a provider-owned task/lease surface, not
    // a permanently configured peer, and only needs the authenticated local
    // Codex CLI plus Intendant's own small state file.
    if env::args().nth(1).as_deref() == Some("codex-cloud") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match codex_cloud::run(argv).await {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Explicit read-only diagnostic; this does not select a Presence provider
    // or start a daemon, dot, call, or desktop session.
    if env::args().nth(1).as_deref() == Some("presence-dots") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match presence_dots::run(argv).await {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Intercept `intendant ctl <command>` before normal project/provider
    // initialization. The ctl namespace talks to a running daemon over MCP and
    // should stay a lightweight agent-facing control surface.
    if env::args().nth(1).as_deref() == Some("ctl") {
        let argv: Vec<String> = env::args().skip(2).collect();
        return match ctl::run(argv).await {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
    }

    // Seal extension authority from explicit argv before reading any project
    // environment or starting any frontend/MCP listener. Successors replay both
    // pins; a changed file refuses startup instead of silently changing authority.
    let flags = parse_cli_flags()?;
    browser_workspace::initialize_testing_notice_policy()
        .map_err(|error| CallerError::Config(error.to_string()))?;
    browser_workspace::initialize_extension_policy(
        flags.browser_extension_policy.as_deref(),
        flags.browser_extension_policy_sha256.as_deref(),
    )
    .map_err(|error| CallerError::Config(error.to_string()))?;

    // Load .env: cwd (+ parents) first, then project root, then ~/.config/intendant/
    // — recorded so credential errors can name the concrete paths searched
    // (under a daemon, "project root" is the launch dir, not the project a
    // session was created with; see provider::EnvSearchReport).
    let cwd_env = dotenvy::dotenv().ok();
    let mut project = Project::detect()?;
    // A root without a project marker (.git / intendant.toml) is just the
    // launch cwd — its .env, if any, was already covered by the cwd walk
    // above. Don't load (or report) it a second time as a "project root"
    // layer: under a daemon that label misled credential errors.
    let project_has_marker = project::root_has_project_marker(&project.root);
    let project_env = project_has_marker.then(|| {
        let path = project.root.join(".env");
        let loaded = dotenvy::from_path(&path).is_ok();
        (path, loaded)
    });
    let global_env = dirs::config_dir().map(|config_dir| {
        let path = config_dir.join("intendant").join(".env");
        let loaded = dotenvy::from_path(&path).is_ok();
        (path, loaded)
    });
    provider::record_env_search(provider::EnvSearchReport {
        cwd_env,
        project_env,
        global_env,
    });

    // Override env vars from CLI flags before provider selection
    if let Some(ref p) = flags.provider {
        env::set_var("PROVIDER", p);
    }
    if let Some(ref mode) = flags.openai_auth {
        env::set_var("OPENAI_AUTH_MODE", mode);
    }
    if let Some(ref m) = flags.model {
        env::set_var("MODEL_NAME", m);
    }
    // Idle web/dashboard startup defaults to the daemon path (the session
    // supervisor owns all launches). Compute the execution shape before
    // applying config-derived env so a projectless daemon can first load its
    // durable machine-wide defaults.
    let web_daemon_requested =
        should_start_idle_web_daemon(!flags.no_web && !flags.mcp && !flags.json_output, &flags);
    // Projectless: a daemon launched from a directory with no project marker
    // must not adopt cwd as its sandbox/watcher/session root. It does still
    // load daemon-wide defaults from `<state-root>/intendant.toml`; config
    // scope and project scope deliberately remain separate.
    let projectless_daemon = web_daemon_requested && !project_has_marker;
    let daemon_project_root: Option<PathBuf> = (!projectless_daemon).then(|| project.root.clone());
    if projectless_daemon {
        let settings_root = project::daemon_settings_config_root();
        project.config = Project::from_root(settings_root.clone())?.config;
        eprintln!(
            "Projectless daemon: {} has no project marker (.git or intendant.toml) — \
             running without a default project; sessions choose their own project directory; \
             daemon defaults load from {}/intendant.toml",
            project.root.display(),
            settings_root.display()
        );
    }
    // DNS issuance credentials belong to the daemon, never a supervised
    // coding-agent child. Initialize this from parsed project state even on
    // --no-web paths; projectless web daemons replace it from connect.toml
    // when the gateway wires the Connect client.
    credential_leases::configure_dns_credential_child_scrub(&project.config.connect.custom_domain);
    custom_domain::configure_pending_credential_child_scrub();
    // Synthetic display for headless test rigs (INTENDANT_MOCK_DISPLAY=
    // synthetic; fail-closed: honored only under PROVIDER=mock). Evaluated
    // here — after the .env load and the --provider override settle the
    // provider, and before any display machinery exists (the Windows
    // user-display auto-activation at daemon startup included).
    display_glue::arm_synthetic_display_if_requested();
    // Apply project model config when CLI/env did not override.
    if env::var("MODEL_CONTEXT_WINDOW").is_err() {
        if let Some(ctx) = project.config.model.context_window {
            env::set_var("MODEL_CONTEXT_WINDOW", ctx.to_string());
        }
    }
    if env::var("MAX_OUTPUT_TOKENS").is_err() {
        if let Some(max_out) = project.config.model.max_output_tokens {
            env::set_var("MAX_OUTPUT_TOKENS", max_out.to_string());
        }
    }
    // Create or resume session log.
    //
    // Under the default-web daemon, --continue/--resume are owned by the
    // SUPERVISOR: the daemon starts on a fresh base log and resumes the
    // target session through ResumeSession at startup. (These flags used to
    // be silently swallowed — the daemon adopted the old session's log dir
    // and then idled.)
    let daemon_owns_resume =
        web_daemon_requested && (flags.continue_last || flags.resume_id.is_some());
    let mut daemon_startup_resume_dir: Option<PathBuf> = None;
    let log_dir = if let Some(ref session_id) = flags.resume_id {
        // --resume <id>: find a specific session by ID or path
        let dir = session_log::SessionLog::find_session_by_id(session_id).ok_or_else(|| {
            CallerError::Config(format!(
                "Resume requested, but session '{}' was not found",
                session_id
            ))
        })?;
        if daemon_owns_resume {
            daemon_startup_resume_dir = Some(dir);
            session_log::SessionLog::resolve_path(None)
        } else {
            dir
        }
    } else if flags.continue_last {
        // --continue: find the most recent session for this project
        let dir = session_log::SessionLog::find_latest_session(&project.root)
            .map(|(_, dir)| dir)
            .ok_or_else(|| {
                CallerError::Config(
                    "Continue requested, but no existing session was found for this project"
                        .to_string(),
                )
            })?;
        if daemon_owns_resume {
            daemon_startup_resume_dir = Some(dir);
            session_log::SessionLog::resolve_path(None)
        } else {
            dir
        }
    } else {
        session_log::SessionLog::resolve_path(flags.log_file.as_deref())
    };
    let session_log: SharedSessionLog = match session_log::SessionLog::open(log_dir.clone()) {
        Ok(log) => {
            eprintln!("Session log: {}/session.jsonl", log.dir().display());
            eprintln!("Session ID: {}", log.session_id());
            // Register session dir for the panic hook
            let _ = PANIC_LOG_DIR.set(log.dir().to_path_buf());
            Arc::new(Mutex::new(log))
        }
        Err(e) => {
            eprintln!(
                "Warning: Could not create session log at {}: {}",
                log_dir.display(),
                e
            );
            // Fallback to /tmp
            let fallback = PathBuf::from("/tmp/intendant_session");
            let log = session_log::SessionLog::open(fallback)
                .map_err(|e| CallerError::Config(format!("Cannot create session log: {}", e)))?;
            eprintln!(
                "Session log (fallback): {}/session.jsonl",
                log.dir().display()
            );
            Arc::new(Mutex::new(log))
        }
    };

    // Tee controller stderr/stdout into {session_dir}/daemon.log so the
    // "Download session report" button in Settings → Debug can include
    // controller-side output (eprintln!, panics, tracing) in the zip
    // alongside session.jsonl and turn files.
    {
        let daemon_log_path = log_dir.join("daemon.log");
        if let Err(e) = daemon_log_tee::install(&daemon_log_path) {
            eprintln!(
                "daemon_log_tee: could not tee stderr/stdout to {}: {}",
                daemon_log_path.display(),
                e
            );
        }
    }

    // Create shared frame registry for video frame storage.
    let frame_registry: Arc<tokio::sync::RwLock<frames::FrameRegistry>> = Arc::new(
        tokio::sync::RwLock::new(frames::FrameRegistry::new(&log_dir)),
    );

    // Create recording registry (listener spawned after bus creation in each mode).
    if project.config.recording.enabled && !recording::is_ffmpeg_available() {
        slog(&session_log, |l| {
            l.warn("Recording enabled in intendant.toml but ffmpeg is not installed — recording will be disabled. Install with: sudo apt-get install ffmpeg")
        });
    }
    let recording_registry: Arc<tokio::sync::RwLock<recording::RecordingRegistry>> =
        Arc::new(tokio::sync::RwLock::new(recording::RecordingRegistry::new(
            &log_dir,
            project.config.recording.clone(),
        )));

    // Create shared display session registry (WebRTC display transport).
    let session_registry: display::SharedSessionRegistry =
        Arc::new(tokio::sync::RwLock::new(display::SessionRegistry::new()));

    configure_sandbox_env(&flags, &project, &log_dir, daemon_project_root.as_deref());

    // Credential custody: leases never survive a restart, so stale
    // materialized auth files (a crash's leftovers) are deleted before
    // anything can spawn an external agent; the timer keeps expiry
    // deleting materializations even when the lease store sees no calls.
    credential_leases::startup_materialization_sweep();
    // Message-search retention: expired shards die at boot (plan §6 —
    // the sweep's own GC rides a slow cadence).
    message_search::startup_gc();
    // The message-search indexer: a 30s cursor-driven sweep over this
    // box's session logs, Codex/Claude/Kimi/Pi homes (including leased-active
    // ones), and staged lease remnants. First sweep runs one interval
    // after boot, so one-shot CLI runs exit before paying for it.
    message_search::spawn_indexer();
    tokio::spawn(async {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            // The sweep's deferred half does synchronous filesystem work
            // (staging scans, directory deletion) — keep it off the
            // async workers.
            let _ = tokio::task::spawn_blocking(credential_leases::sweep_now).await;
        }
    });

    // CLI --transcription flag overrides config file setting
    if flags.transcription {
        project.config.transcription.enabled = true;
    }

    // Install signal handler to mark session as interrupted before exit.
    // Rust's Drop trait does not run when the process is killed by a signal,
    // so we need an explicit handler to update session_meta.json. We catch
    // both SIGTERM (external shutdown) and SIGINT (Ctrl+C) so the session
    // doesn't linger as `"status": "running"` in ~/.intendant/logs/ forever.
    {
        let signal_session_log = session_log.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let mut sigterm =
                    signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
                let mut sigint =
                    signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
                tokio::select! {
                    _ = sigterm.recv() => {}
                    _ = sigint.recv() => {}
                }
                if let Ok(mut log) = signal_session_log.lock() {
                    log.mark_interrupted();
                }
                let interrupted_session_logs =
                    session_log::mark_registered_session_logs_interrupted_now();
                if !interrupted_session_logs.is_empty() {
                    eprintln!(
                        "Marked open session logs interrupted during signal shutdown: {:?}",
                        interrupted_session_logs
                    );
                }
                let cleaned_external_children =
                    external_agent::cleanup_spawned_child_processes_now();
                if !cleaned_external_children.is_empty() {
                    eprintln!(
                        "Cleaned up external-agent child processes during signal shutdown: {:?}",
                        cleaned_external_children
                    );
                }
                // Drop every credential lease (zeroizes memory, deletes
                // materialized oauth auth files) before the process dies.
                let _ = credential_leases::revoke(None, "daemon shutdown", "local");
                // Clean up control socket
                control::cleanup();
                std::process::exit(130);
            }
        });
    }

    // Write session metadata (project root, task will be filled in later if
    // available). A projectless daemon's base session honestly records no
    // project instead of attributing itself to the launch cwd. The daemon's
    // own base session is marked `resident` so the catalog labels it as the
    // daemon's resident session instead of an abandoned user task; the
    // marker is dropped by the next write_meta if a task ever lands on it.
    slog(&session_log, |l| {
        if web_daemon_requested {
            l.write_meta_with_role(daemon_project_root.as_deref(), None, Some("resident"));
        } else {
            l.write_meta(daemon_project_root.as_deref(), None);
        }
    });

    // Web gateway is on by default unless explicitly disabled, or when running
    // in MCP/JSON modes that own stdio.
    let use_web = !flags.no_web && !flags.mcp && !flags.json_output;
    let web_bind_ip = effective_web_bind_ip(&flags, &project.config.server);
    if use_web {
        validate_plaintext_web_bind(&flags, web_bind_ip)?;
    }

    // Resolve CLI/config external-agent choice once and share the effective
    // runtime value with dashboard APIs. This intentionally happens before
    // provider selection so `--agent codex` runs do not warn as if no worker is
    // available when only native provider API keys are missing.
    let initial_agent_backend =
        resolve_agent_backend_from_config(flags.agent_backend.clone(), &project);
    let shared_external_agent: Arc<tokio::sync::RwLock<Option<external_agent::AgentBackend>>> =
        Arc::new(tokio::sync::RwLock::new(initial_agent_backend.clone()));
    let startup_external_resume_session = external_resume_session_for_startup(
        initial_agent_backend.as_ref(),
        &flags,
        session_log_id(&session_log).as_deref(),
    );
    let runtime_presence_enabled = !flags.no_presence && project.config.presence.enabled;

    // Resolve web port via auto-discovery, keeping the listener alive (no TOCTOU).
    let (web_port, web_listener) = if use_web {
        let (port, listener) = find_available_port(flags.web_port, web_bind_ip).await?;
        (port, Some(listener))
    } else {
        (flags.web_port, None)
    };
    // Only expose the web port to external agents when the web gateway is actually running.
    let web_port_for_agent: Option<u16> = if use_web { Some(web_port) } else { None };

    // The CLI discovery descriptor (F1.5) is written at LEASE ACQUISITION
    // (Track HS5, Q7): the holder — the daemon running standing
    // automations — owns it, so its port stays holder-authoritative and
    // co-homed secondaries stop clobbering it at boot. See
    // `handover::write_holder_descriptor`; the boot-time write that
    // lived here moved there.

    // Build the dashboard's TLS acceptor once (cheap to clone into each
    // gateway spawn site). Defaults to mTLS; `--no-tls` is the explicit
    // plaintext escape.
    // A misconfiguration (bad cert/key, half-specified pair) fails startup
    // here rather than silently degrading to plain HTTP. The bind address
    // feeds the self-signed cert's SAN list.
    let web_tls_client_cert_required = if use_web {
        web_mtls_enabled(
            &flags,
            &project.config.server.tls,
            &project.config.server.mtls,
        )
    } else {
        false
    };
    let web_tls_acceptor = if use_web {
        let bind_addr = web_listener.as_ref().and_then(|l| l.local_addr().ok());
        build_web_tls_acceptor(
            &flags,
            &project.config.server.tls,
            &project.config.server.mtls,
            bind_addr,
        )?
    } else {
        None
    };
    if web_tls_acceptor.is_some() {
        eprintln!(
            "[web_gateway] TLS enabled — dashboard is HTTPS/WSS-only on port {web_port} \
             (cleartext HTTP/WS connections are refused){}",
            if web_tls_client_cert_required {
                "; mTLS client certificates are required except for peer access and public Connect bootstrap/status requests"
            } else {
                ""
            }
        );
    }

    let provider_result = provider::select_provider();
    let provider = match provider_result {
        Ok(p) => {
            slog(&session_log, |l| {
                l.debug(&format!("Provider: {}", p.name()));
                l.debug(&format!("Model: {}", p.model()));
            });
            Some(p)
        }
        Err(ref e) if use_web || flags.mcp || initial_agent_backend.is_some() => {
            // No API keys — this is not an error. External backends bring
            // their own authentication, and the dashboard's display control,
            // session browsing, annotations, and clipping all work without
            // inference. Keep the console note calm and free of error-shaped
            // text ("No API key found…") — automation reading stderr kept
            // mistaking that for a fatal startup failure. The full cause
            // stays in the session log.
            if let Some(backend) = &initial_agent_backend {
                eprintln!(
                    "Note: running without a native model provider — {} authenticates on its own. \
                     Native-model features (presence, sub-agents, voice) stay off until an API key is configured.",
                    backend
                );
            } else {
                eprintln!(
                    "Note: starting without a model provider — the built-in agent stays off until an API key is configured. \
                     External agents signed in with their own accounts (Claude Code, Codex, Kimi Code, Pi, Antigravity) still work, \
                     as do the dashboard, display control, and session browsing.",
                );
            }
            slog(&session_log, |l| {
                if let Some(backend) = &initial_agent_backend {
                    l.warn(&format!(
                        "No native model provider: {}; external agent configured: {}",
                        e, backend
                    ));
                } else {
                    l.warn(&format!("No AI provider: {}", e));
                }
            });
            None
        }
        Err(e) => return Err(e),
    };
    slog(&session_log, |l| {
        match daemon_project_root.as_deref() {
            Some(root) => l.debug(&format!("Project root: {}", root.display())),
            None => l.debug(&format!(
                "Project root: none (projectless daemon; launched from {})",
                project.root.display()
            )),
        }
        l.debug(&format!("Autonomy: {}", flags.autonomy));
    });

    // web_daemon_requested (computed above, before the session log): idle
    // web/dashboard startup defaults to the daemon path — the session
    // supervisor owns all launches. A task on the command line runs it as
    // the foreground (headless) session under the same gateway.

    // Task resolution: the daemon starts idle; MCP mode allows starting
    // without a task (it honors an explicit --task-file but must not
    // otherwise call get_task_from_flags_or_env() because it would print to
    // stdout and read from stdin, both reserved for JSON-RPC). The
    // foreground (headless) mode requires a task upfront — on a terminal,
    // get_task_from_flags_or_env prompts for one.
    let task = resolve_initial_task_for_startup(&flags, web_daemon_requested)?;

    if let Some(ref t) = task {
        slog(&session_log, |l| l.info(&format!("Task: {}", t)));
    }

    // Build autonomy state from project config + CLI flags
    let autonomy_state = AutonomyState::new(flags.autonomy, project.config.approval.clone());
    let autonomy = autonomy::shared_autonomy(autonomy_state);
    // The Vault install lane consults the same live dial for its
    // CommandExec wall (backend_install.rs); unregistered shapes ask.
    backend_install::register_autonomy(autonomy.clone());

    if web_daemon_requested {
        return startup::daemon::run_daemon(
            &flags,
            &project,
            daemon_project_root,
            autonomy,
            session_log,
            log_dir,
            web_port,
            web_bind_ip,
            web_port_for_agent,
            web_listener,
            web_tls_client_cert_required,
            web_tls_acceptor,
            runtime_presence_enabled,
            initial_agent_backend,
            shared_external_agent,
            frame_registry,
            session_registry,
            recording_registry,
            daemon_startup_resume_dir,
            usage_rail::ProviderIdentity::from_provider(provider.as_deref()),
        )
        .await;
    }

    if flags.mcp {
        startup::mcp_mode::run_mcp_mode(
            &flags,
            &project,
            autonomy,
            session_log,
            log_dir,
            task,
            provider,
            use_web,
            web_port,
            web_bind_ip,
            web_port_for_agent,
            web_listener,
            web_tls_client_cert_required,
            web_tls_acceptor,
            runtime_presence_enabled,
            initial_agent_backend,
            shared_external_agent,
            frame_registry,
            session_registry,
            recording_registry,
        )
        .await?;
    } else {
        startup::headless::run_headless_mode(
            &flags,
            project,
            autonomy,
            session_log,
            log_dir,
            task,
            provider,
            use_web,
            web_port,
            web_bind_ip,
            web_port_for_agent,
            web_listener,
            web_tls_client_cert_required,
            web_tls_acceptor,
            runtime_presence_enabled,
            initial_agent_backend,
            shared_external_agent,
            frame_registry,
            session_registry,
            recording_registry,
            startup_external_resume_session,
        )
        .await?;
    }

    Ok(())
}
