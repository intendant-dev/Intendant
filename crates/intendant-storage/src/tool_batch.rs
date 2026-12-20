/// A tool call returned by the model.
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Provider item identity when the provider exposes one.
    pub id: String,
    /// Local correlation key used to pair calls with tool results.
    /// For some providers this is distinct from `id`; for others it equals
    /// the provider item identity or a synthetic local id.
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}

/// Check if a tool name belongs to an MCP server.
pub fn is_mcp_tool(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// Maps a snake_case tool name to the runtime's camelCase function name.
pub fn tool_name_to_function(tool_name: &str) -> Option<&'static str> {
    match tool_name {
        "exec_command" => Some("execAsAgent"),
        "capture_screen" => Some("captureScreen"),
        "inspect_path" => Some("inspectPath"),
        "edit_file" => Some("editFile"),
        "browse_url" => Some("browse"),
        "ask_human" => Some("askHuman"),
        "exec_pty" => Some("execPty"),
        _ => None,
    }
}

/// Facts about a runtime command batch, derived in ONE parse of the final
/// (post `finalize_command_batch`) AgentInput JSON.
///
/// The agent loop used to answer each of these questions with its own helper
/// (`has_ask_human`, `has_ask_human_command`, `batch_is_all_ask_human`,
/// `extract_ask_human_question`, `has_capture_screen_command`,
/// `has_exec_command`, `format_commands_preview`), every one re-parsing the
/// complete batch — including full editFile payloads that can run to
/// megabytes — into a fresh `serde_json::Value` tree, up to ~8 times per
/// runtime spawn on the hottest controller path.
#[derive(Debug, Clone, Default)]
pub struct BatchFacts {
    /// Any command is `askHuman` (selects the runtime's no-timeout path;
    /// under the daemon, the question rail consumes the whole batch —
    /// mixed batches included, whose other commands answer with a
    /// re-issue note).
    pub has_ask_human: bool,
    /// Question text of the first `askHuman` command that carries one.
    pub ask_human_question: Option<String>,
    /// Any command is `captureScreen` (Xvfb auto-launch trigger).
    pub has_capture_screen: bool,
    /// Any command is `execAsAgent`/`execPty` (Xvfb auto-launch trigger).
    pub has_exec: bool,
    /// Human-readable one-line preview for the Activity tab; falls back to
    /// the raw JSON when the batch is unparseable or previews to nothing
    /// (the UI handles collapsing).
    pub commands_preview: String,
    /// `file_path` of every file-mutating command (`editFile`/`writeFile`)
    /// in the batch, verbatim and in batch order. Feeds
    /// `AppEvent::SessionFileActivity` — the git-vitals activity-locus
    /// signal; the consumer ignores relative entries.
    pub write_paths: Vec<String>,
}

impl BatchFacts {
    pub fn from_json(json_str: &str) -> Self {
        let parsed: serde_json::Value = match serde_json::from_str(json_str) {
            Ok(v) => v,
            Err(_) => return Self::opaque(json_str),
        };
        let Some(commands) = parsed.get("commands").and_then(|v| v.as_array()) else {
            return Self::opaque(json_str);
        };
        let mut facts = Self::default();
        let mut preview_parts: Vec<String> = Vec::with_capacity(commands.len());
        for cmd in commands {
            let function = cmd.get("function").and_then(|v| v.as_str()).unwrap_or("?");
            match function {
                "askHuman" => {
                    facts.has_ask_human = true;
                    if facts.ask_human_question.is_none() {
                        facts.ask_human_question = cmd
                            .get("question")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                    }
                }
                "captureScreen" => facts.has_capture_screen = true,
                "execAsAgent" | "execPty" => facts.has_exec = true,
                "editFile" | "writeFile" => {
                    if let Some(path) = cmd.get("file_path").and_then(|v| v.as_str()) {
                        facts.write_paths.push(path.to_string());
                    }
                }
                _ => {}
            }
            if let Some(part) = command_preview_part(function, cmd) {
                preview_parts.push(part);
            }
        }
        facts.commands_preview = if preview_parts.is_empty() {
            json_str.to_string()
        } else {
            preview_parts.join(" | ")
        };
        facts
    }

    /// Facts for an unparseable (or command-less) batch: nothing detected,
    /// raw JSON as the preview — matching what each replaced helper answered
    /// for that input.
    fn opaque(json_str: &str) -> Self {
        BatchFacts {
            commands_preview: json_str.to_string(),
            ..Self::default()
        }
    }
}

/// One command's contribution to the Activity-tab preview line. `None` drops
/// the command from the preview (e.g. an exec with no command string).
fn command_preview_part(function: &str, cmd: &serde_json::Value) -> Option<String> {
    match function {
        "execAsAgent" => cmd
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| format!("exec: {}", c)),
        "inspectPath" => cmd
            .get("path")
            .and_then(|v| v.as_str())
            .map(|p| format!("inspect: {}", p)),
        "editFile" | "writeFile" => cmd
            .get("file_path")
            .and_then(|v| v.as_str())
            .map(|p| format!("{}: {}", function, p)),
        "spawn_live_audio" => Some(format!(
            "spawn_live_audio ({})",
            cmd.get("provider").and_then(|v| v.as_str()).unwrap_or("?")
        )),
        _ => Some(function.to_string()),
    }
}

/// Context directives extracted from manage_context / signal_done tool calls.
pub struct ToolBatchResult {
    /// JSON string of AgentInput to send to the runtime (None if no runtime commands).
    pub agent_input_json: Option<String>,
    /// Whether to apply context directives (from manage_context tool calls).
    pub context_directives: Option<serde_json::Value>,
    /// Whether the model signaled completion (signal_done).
    pub is_done: bool,
    /// Done message, if any.
    pub done_message: Option<String>,
    /// Map of nonce → tool call ID for routing results back.
    pub nonce_to_call_id: std::collections::HashMap<u64, String>,
    /// All tool call IDs and their names (for result routing).
    pub call_id_names: Vec<(String, String)>,
    /// MCP tool calls that should be routed through the MCP client manager.
    /// Vec of (call_id, tool_name, arguments_json). The agent loop
    /// dispatches these behind the controller-tool approval gate
    /// (`[approval] tool_call`), never directly.
    pub mcp_calls: Vec<(String, String, String)>,
    /// Tool-level validation errors generated before runtime execution.
    pub precomputed_results: Vec<(String, String, String)>,
    /// Skill invocations extracted from invoke_skill tool calls.
    /// Vec of (call_id, skill_name, arguments).
    pub skill_invocations: Vec<(String, String, String)>,
    /// Shared-view calls extracted from shared_view tool calls.
    /// Vec of (call_id, raw_args_json).
    pub shared_view_calls: Vec<(String, serde_json::Value)>,
    /// Peer-federation calls extracted from peer tool calls.
    /// Vec of (call_id, raw_args_json).
    pub peer_calls: Vec<(String, serde_json::Value)>,
    /// Live audio spawn requests extracted from spawn_live_audio tool calls.
    /// Vec of (call_id, session_id, full_args_json).
    pub live_audio_spawns: Vec<(String, String, serde_json::Value)>,
    /// Workflow-checkpoint calls (coordination files, §9 v0).
    /// Vec of (call_id, args).
    pub workflow_checkpoints: Vec<(String, serde_json::Value)>,
    /// Sub-agent spawn requests extracted from spawn_sub_agent tool calls.
    /// Vec of (call_id, args).
    pub sub_agent_spawns: Vec<(String, serde_json::Value)>,
    /// Sub-agent wait requests extracted from wait_sub_agents tool calls.
    /// Vec of (call_id, args).
    pub sub_agent_waits: Vec<(String, serde_json::Value)>,
    /// Structured results extracted from submit_result tool calls
    /// (sub-agent sessions reporting to their parent). Vec of (call_id, args).
    pub sub_agent_results: Vec<(String, serde_json::Value)>,
}

/// Assemble an AgentInput batch from individual tool calls.
/// Separates manage_context/signal_done from runtime commands.
pub fn assemble_batch_from_tool_calls(tool_calls: &[ToolCall]) -> ToolBatchResult {
    let mut commands = Vec::new();
    let mut nonce_to_call_id = std::collections::HashMap::new();
    let mut call_id_names = Vec::new();
    let mut context_directives = None;
    let mut is_done = false;
    let mut done_message = None;
    let mut mcp_calls = Vec::new();
    let mut precomputed_results = Vec::new();
    let mut skill_invocations = Vec::new();
    let mut shared_view_calls = Vec::new();
    let mut peer_calls = Vec::new();
    let mut live_audio_spawns = Vec::new();
    let mut workflow_checkpoints = Vec::new();
    let mut sub_agent_spawns = Vec::new();
    let mut sub_agent_waits = Vec::new();
    let mut sub_agent_results = Vec::new();

    for tc in tool_calls {
        call_id_names.push((tc.call_id.clone(), tc.name.clone()));

        match tc.name.as_str() {
            "manage_context" => {
                if let Ok(args) = serde_json::from_str::<serde_json::Value>(&tc.arguments) {
                    context_directives = Some(args);
                }
            }
            "invoke_skill" => {
                if let Ok(args) = serde_json::from_str::<serde_json::Value>(&tc.arguments) {
                    let skill_name = args
                        .get("skill_name")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string();
                    let arguments = args
                        .get("arguments")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string();
                    skill_invocations.push((tc.call_id.clone(), skill_name, arguments));
                }
            }
            "shared_view" => {
                if let Ok(args) = serde_json::from_str::<serde_json::Value>(&tc.arguments) {
                    shared_view_calls.push((tc.call_id.clone(), args));
                }
            }
            "peer" => {
                let args =
                    serde_json::from_str::<serde_json::Value>(&tc.arguments).unwrap_or_default();
                peer_calls.push((tc.call_id.clone(), args));
            }
            "spawn_live_audio" => {
                if let Ok(args) = serde_json::from_str::<serde_json::Value>(&tc.arguments) {
                    let session_id = args
                        .get("id")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string();
                    live_audio_spawns.push((tc.call_id.clone(), session_id, args));
                }
            }
            "workflow_checkpoint" => {
                let args =
                    serde_json::from_str::<serde_json::Value>(&tc.arguments).unwrap_or_default();
                workflow_checkpoints.push((tc.call_id.clone(), args));
            }
            "spawn_sub_agent" => {
                let args =
                    serde_json::from_str::<serde_json::Value>(&tc.arguments).unwrap_or_default();
                sub_agent_spawns.push((tc.call_id.clone(), args));
            }
            "wait_sub_agents" => {
                let args =
                    serde_json::from_str::<serde_json::Value>(&tc.arguments).unwrap_or_default();
                sub_agent_waits.push((tc.call_id.clone(), args));
            }
            "submit_result" => {
                let args =
                    serde_json::from_str::<serde_json::Value>(&tc.arguments).unwrap_or_default();
                sub_agent_results.push((tc.call_id.clone(), args));
            }
            "signal_done" => {
                is_done = true;
                if let Ok(args) = serde_json::from_str::<serde_json::Value>(&tc.arguments) {
                    done_message = args
                        .get("message")
                        .and_then(|m| m.as_str())
                        .map(String::from);
                }
            }
            tool_name if is_mcp_tool(tool_name) => {
                mcp_calls.push((
                    tc.call_id.clone(),
                    tool_name.to_string(),
                    tc.arguments.clone(),
                ));
            }
            tool_name => {
                if let Some(function) = tool_name_to_function(tool_name) {
                    if let Ok(mut args) = serde_json::from_str::<serde_json::Value>(&tc.arguments) {
                        args["function"] = serde_json::Value::String(function.to_string());

                        if let Some(nonce) = args.get("nonce").and_then(|n| n.as_u64()) {
                            if nonce_to_call_id.contains_key(&nonce) {
                                precomputed_results.push((
                                    tc.call_id.clone(),
                                    tc.name.clone(),
                                    format!(
                                        "Error: duplicate nonce {} in tool-call batch; each runtime command must use a unique nonce.",
                                        nonce
                                    ),
                                ));
                                continue;
                            }
                            nonce_to_call_id.insert(nonce, tc.call_id.clone());
                        }

                        commands.push(args);
                    }
                }
            }
        }
    }

    let agent_input_json = if commands.is_empty() {
        None
    } else {
        let input = serde_json::json!({
            "commands": commands,
        });
        Some(serde_json::to_string(&input).unwrap_or_default())
    };

    ToolBatchResult {
        agent_input_json,
        context_directives,
        is_done,
        done_message,
        nonce_to_call_id,
        call_id_names,
        mcp_calls,
        precomputed_results,
        skill_invocations,
        shared_view_calls,
        peer_calls,
        live_audio_spawns,
        workflow_checkpoints,
        sub_agent_spawns,
        sub_agent_waits,
        sub_agent_results,
    }
}

/// Map agent runtime output back to individual tool call responses.
/// Returns Vec<(call_id, tool_name, response_text)>.
pub fn map_results_to_tool_responses(
    agent_stdout: &str,
    agent_stderr: &str,
    nonce_to_call_id: &std::collections::HashMap<u64, String>,
    call_id_names: &[(String, String)],
) -> Vec<(String, String, String)> {
    let mut nonce_status: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
    let mut nonce_results: std::collections::HashMap<u64, Vec<String>> =
        std::collections::HashMap::new();
    let mut other_lines = Vec::new();

    for line in agent_stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let msg_type = parsed.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let nonce = parsed.get("nonce").and_then(|n| n.as_u64());
            match (msg_type, nonce) {
                ("status", Some(n)) => {
                    let status_char = parsed.get("status").and_then(|s| s.as_str()).unwrap_or("?");
                    let exit_code = parsed
                        .get("exit_code")
                        .and_then(|e| e.as_i64())
                        .unwrap_or(0);
                    nonce_status.insert(n, format!("{}{}{}", n, status_char, exit_code));
                }
                ("result", Some(n)) => {
                    if let Some(data) = parsed.get("data").and_then(|d| d.as_str()) {
                        nonce_results.entry(n).or_default().push(data.to_string());
                    }
                }
                _ => {
                    other_lines.push(trimmed.to_string());
                }
            }
        } else {
            other_lines.push(trimmed.to_string());
        }
    }

    let other_output = other_lines.join("\n");
    let mut results = Vec::new();

    for (call_id, tool_name) in call_id_names {
        let nonce = nonce_to_call_id
            .iter()
            .find(|(_, cid)| *cid == call_id)
            .map(|(&n, _)| n);

        let mut parts = Vec::new();
        if let Some(n) = nonce {
            if let Some(status) = nonce_status.get(&n) {
                parts.push(status.clone());
            }
            if let Some(result_data) = nonce_results.get(&n) {
                for data in result_data {
                    parts.push(data.clone());
                }
            }
        }

        if tool_name == "manage_context"
            || tool_name == "signal_done"
            || tool_name == "invoke_skill"
            || tool_name == "shared_view"
            || tool_name == "peer"
            || tool_name == "spawn_live_audio"
            || tool_name == "spawn_sub_agent"
            || tool_name == "wait_sub_agents"
            || tool_name == "submit_result"
        {
            results.push((call_id.clone(), tool_name.clone(), "OK".to_string()));
            continue;
        }

        if !other_output.is_empty() {
            parts.push(other_output.clone());
        }
        if !agent_stderr.is_empty() {
            parts.push(format!("stderr: {}", agent_stderr));
        }

        let response_text = if parts.is_empty() {
            "OK".to_string()
        } else {
            parts.join("\n")
        };
        results.push((call_id.clone(), tool_name.clone(), response_text));
    }

    results
}
