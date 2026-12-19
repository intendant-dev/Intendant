//! Keyless scripted [`ChatProvider`] for headless end-to-end tests and
//! demos.
//!
//! Never auto-selected: only an explicit `PROVIDER=mock` opts in
//! (`provider::select_provider`), with the script supplied via
//! `INTENDANT_MOCK_SCRIPT=<path to JSON>`. The provider makes no network
//! calls and needs no API key, so the full production stack — CLI, agent
//! loop, tool dispatch, the sandboxed runtime subprocess, session logging,
//! the daemon — can run under CI exactly as shipped (see `tests/e2e/`).
//!
//! A script is a set of **profiles**, each a linear sequence of scripted
//! responses. Every session constructs its own provider instance
//! (`select_provider` per session), picks the first profile whose `match`
//! string appears in its conversation (falling back to a `match`-less
//! profile), and serves that profile's steps in order. Profiles are how one
//! script drives an orchestrator parent and its sub-agent children to
//! different behavior. Steps fail loudly: an unmet
//! `expect_transcript_contains` or a chat call past the last step returns a
//! provider error rather than improvising, so a drifted test dies instead
//! of green-looping.
//!
//! ```json
//! {
//!   "model": "mock-1",
//!   "profiles": [{
//!     "match": "",
//!     "steps": [
//!       { "content": "Running.",
//!         "tool_calls": [{ "name": "exec_command",
//!                          "arguments": { "nonce": 1, "command": "echo HI" } }] },
//!       { "expect_transcript_contains": "HI",
//!         "content": "Done.",
//!         "tool_calls": [{ "name": "signal_done",
//!                          "arguments": { "message": "complete" } }] }
//!     ]
//!   }]
//! }
//! ```

use crate::conversation::Message;
use crate::error::CallerError;
use crate::provider::{ChatProvider, ChatResponse, TokenUsage, ToolCall};
use async_trait::async_trait;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub const MOCK_SCRIPT_ENV: &str = "INTENDANT_MOCK_SCRIPT";
/// Opt-in request tap for prefix-stability e2es (coordination §2.6):
/// when set to a path, every chat call appends one JSONL record
/// `{"n":…,"messages_json":"…"}` whose `messages_json` field is the
/// exact serde serialization of the request's message Vec — so two
/// consecutive requests can be byte-compared for the tail-append-only
/// property. Test-only and off by default; requests are recorded as
/// received, before any script bookkeeping.
pub const MOCK_REQUEST_DUMP_ENV: &str = "INTENDANT_MOCK_REQUEST_DUMP";
const MOCK_FILE_BARRIER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Deserialize)]
struct MockScript {
    #[serde(default)]
    model: Option<String>,
    profiles: Vec<MockProfile>,
}

#[derive(Debug, Deserialize)]
struct MockProfile {
    /// Substring that selects this profile from the conversation text; an
    /// empty (or omitted) match is the fallback profile.
    #[serde(default, rename = "match")]
    match_text: String,
    steps: Vec<MockStep>,
}

#[derive(Debug, Deserialize)]
struct MockStep {
    /// Assert the transcript contains this before answering — proves a
    /// prior tool result actually round-tripped through the runtime.
    #[serde(default)]
    expect_transcript_contains: Option<String>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    tool_calls: Vec<MockScriptToolCall>,
    /// Prompt-cache TTL stated by this step's usage (default 300). Smokes
    /// use short TTLs to walk the cache countdown → expiry-alert → cold
    /// pipeline on real timing.
    #[serde(default)]
    cache_ttl_seconds: Option<u32>,
    /// When set, this step's usage carries a "5h" rate-limit window at
    /// this used percentage (resets two hours out) — exercises the vitals
    /// limit gauges keyless.
    #[serde(default)]
    limit_used_pct: Option<u8>,
    /// Optional provider status for the scripted "5h" window
    /// ("allowed_warning", "rejected", …) — exercises the status-driven
    /// severity path (warning ingestion) keyless. Only meaningful
    /// alongside `limit_used_pct`.
    #[serde(default)]
    limit_status: Option<String>,
    /// Scripted think-time before this step answers. E2e rigs use it to
    /// hold a boot-started task's first step until their dashboard
    /// connection is up — nothing replays missed rail events (e.g.
    /// `user_question`) to late-joining websockets.
    #[serde(default)]
    delay_ms: u64,
    /// Optional deterministic test barrier. The step does not answer until
    /// this file exists, or fails loudly after a bounded wait. This is the
    /// race-free counterpart to `delay_ms` for boot-started tasks whose
    /// non-replayed rail events require a client to attach first.
    #[serde(default)]
    wait_for_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct MockScriptToolCall {
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

#[derive(Debug)]
pub struct MockProvider {
    model: String,
    script: MockScript,
    /// (selected profile, next step) — chosen on first chat() call.
    cursor: Mutex<Option<(usize, usize)>>,
    /// Per-instance request ordinal for the [`MOCK_REQUEST_DUMP_ENV`] tap.
    dump_seq: AtomicUsize,
}

impl MockProvider {
    /// Construct from `INTENDANT_MOCK_SCRIPT`. Errors are configuration
    /// errors: mock is only ever explicitly selected, so a missing or
    /// malformed script is the operator's to fix.
    pub fn from_env() -> Result<Self, CallerError> {
        let path = std::env::var(MOCK_SCRIPT_ENV).map_err(|_| {
            CallerError::Config(format!(
                "PROVIDER=mock requires {MOCK_SCRIPT_ENV}=<path to script JSON>"
            ))
        })?;
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| CallerError::Config(format!("mock script {path} is unreadable: {e}")))?;
        Self::from_json(&raw)
    }

    pub fn from_json(raw: &str) -> Result<Self, CallerError> {
        let script: MockScript = serde_json::from_str(raw)
            .map_err(|e| CallerError::Config(format!("mock script is invalid JSON: {e}")))?;
        if script.profiles.is_empty() {
            return Err(CallerError::Config(
                "mock script declares no profiles".to_string(),
            ));
        }
        Ok(Self {
            model: script.model.clone().unwrap_or_else(|| "mock-1".to_string()),
            script,
            cursor: Mutex::new(None),
            dump_seq: AtomicUsize::new(0),
        })
    }

    /// The [`MOCK_REQUEST_DUMP_ENV`] tap: append one JSONL record for a
    /// request as received. The env read lives at this transport edge;
    /// tests exercise [`Self::dump_request_to`] with an injected path
    /// (hermetic — no process-global env mutation).
    fn dump_request_if_enabled(&self, messages: &[Message]) -> Result<(), CallerError> {
        match std::env::var(MOCK_REQUEST_DUMP_ENV) {
            Ok(path) if !path.is_empty() => self.dump_request_to(&path, messages),
            _ => Ok(()),
        }
    }

    /// Append one `{"n":…,"model":…,"messages_json":…}` JSONL record.
    /// Failures are loud config errors — the tap only exists inside
    /// tests, where a silent miss would fake a pass.
    fn dump_request_to(&self, path: &str, messages: &[Message]) -> Result<(), CallerError> {
        use std::io::Write;
        let n = self.dump_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let messages_json = serde_json::to_string(messages)
            .map_err(|e| CallerError::Config(format!("mock request dump serialize: {e}")))?;
        let record =
            serde_json::json!({ "n": n, "model": self.model, "messages_json": messages_json });
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| CallerError::Config(format!("mock request dump {path}: {e}")))?;
        writeln!(file, "{record}")
            .map_err(|e| CallerError::Config(format!("mock request dump {path}: {e}")))
    }

    /// First profile whose `match` appears in the conversation, else the
    /// first match-less profile.
    fn select_profile(&self, transcript: &str) -> Option<usize> {
        self.script
            .profiles
            .iter()
            .position(|profile| {
                !profile.match_text.is_empty() && transcript.contains(&profile.match_text)
            })
            .or_else(|| {
                self.script
                    .profiles
                    .iter()
                    .position(|profile| profile.match_text.is_empty())
            })
    }

    fn tool_call(scripted: &MockScriptToolCall) -> ToolCall {
        static NEXT_CALL: AtomicUsize = AtomicUsize::new(1);
        let n = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
        ToolCall {
            id: format!("mock_call_{n}"),
            call_id: format!("mock_call_{n}"),
            name: scripted.name.clone(),
            arguments: scripted.arguments.to_string(),
        }
    }
}

#[async_trait]
impl ChatProvider for MockProvider {
    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, CallerError> {
        self.dump_request_if_enabled(messages)?;
        let transcript: String = messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        // The guard protects only the cursor, and it must not live across
        // the think-time await below — scope it (async-Send analysis does
        // not credit an explicit drop).
        let (profile_index, step_index) = {
            let mut cursor = self.cursor.lock().expect("mock cursor poisoned");
            let (profile_index, step_index) = match *cursor {
                Some(state) => state,
                None => {
                    let profile = self.select_profile(&transcript).ok_or_else(|| {
                        CallerError::Config(
                            "mock script has no profile matching this conversation and no \
                             fallback profile (empty match)"
                                .to_string(),
                        )
                    })?;
                    (profile, 0)
                }
            };

            let profile = &self.script.profiles[profile_index];
            let Some(step) = profile.steps.get(step_index) else {
                return Err(CallerError::Config(format!(
                    "mock script exhausted: profile {profile_index} (match {:?}) has only {} steps \
                     but the loop asked for step {} — scripts must end in signal_done/submit_result",
                    profile.match_text,
                    profile.steps.len(),
                    step_index + 1,
                )));
            };

            if let Some(expected) = &step.expect_transcript_contains {
                if !transcript.contains(expected) {
                    return Err(CallerError::Config(format!(
                        "mock expectation failed at profile {profile_index} step {step_index}: \
                         transcript does not contain {expected:?}"
                    )));
                }
            }

            *cursor = Some((profile_index, step_index + 1));
            (profile_index, step_index)
        };
        let profile = &self.script.profiles[profile_index];
        let step = &profile.steps[step_index];
        if step.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(step.delay_ms)).await;
        }
        if let Some(path) = &step.wait_for_file {
            let deadline = tokio::time::Instant::now() + MOCK_FILE_BARRIER_TIMEOUT;
            loop {
                match std::fs::metadata(path) {
                    Ok(_) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(CallerError::Config(format!(
                            "mock step file barrier {} is unreadable: {error}",
                            path.display()
                        )));
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(CallerError::Config(format!(
                        "mock step timed out after {}s waiting for file barrier {}",
                        MOCK_FILE_BARRIER_TIMEOUT.as_secs(),
                        path.display()
                    )));
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        // Plausible non-zero usage so budget and usage accounting run.
        // Cache counters emulate a warm prompt cache (first request writes,
        // later requests read half) so cache-vitals plumbing runs keyless.
        let prompt_tokens = (transcript.len() as u64 / 4).max(1);
        let completion_tokens = (step.content.len() as u64 / 4).max(1);
        let cached_tokens = if step_index == 0 {
            0
        } else {
            prompt_tokens / 2
        };
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let rate_limit_windows = step
            .limit_used_pct
            .map(|used_pct| {
                vec![crate::types::SessionLimitWindow {
                    label: "5h".to_string(),
                    used_pct: Some(used_pct),
                    resets_at_epoch: Some(now_epoch + 7200),
                    status: step.limit_status.clone(),
                    observed_at_epoch: Some(now_epoch),
                    account: None,
                    account_prior: false,
                }]
            })
            .unwrap_or_default();
        Ok(ChatResponse {
            content: step.content.clone(),
            usage: TokenUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens + completion_tokens,
                cached_tokens,
                cache_creation_tokens: prompt_tokens / 4,
                cache_ttl_seconds: Some(step.cache_ttl_seconds.unwrap_or(300)),
                rate_limit_windows,
            },
            reasoning_summary: None,
            reasoning_content: None,
            tool_calls: step.tool_calls.iter().map(Self::tool_call).collect(),
            cu_calls: Vec::new(),
            raw_output: None,
        })
    }

    fn name(&self) -> &str {
        "mock"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn context_window(&self) -> u64 {
        200_000
    }

    fn max_output_tokens(&self) -> u64 {
        8_192
    }

    fn use_tools(&self) -> bool {
        true
    }
}
