//! Normalize ACP v1 session/update notifications for one Antigravity session.

use crate::external_agent::{
    normalize_plan_status, AgentEvent, AgentUsageSnapshot, ApprovalCategory, ToolCompletionStatus,
};
use crate::session_activity::{epoch_seconds, ActivityMachine, ActivityObservation};
use crate::types::SessionConfigVitals;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Updates {
    activity: ActivityMachine,
    model: String,
    message_id: Option<String>,
    thought: bool,
    text: String,
    tools: BTreeMap<String, Tool>,
}

#[derive(Default)]
struct Tool {
    // A later permission request can contain just the toolCallId.
    kind: Option<String>,
    title: Option<String>,
    input: Option<Value>,
    output: String,
    // ACP can send proposed edits before permission is granted. Publish
    // changes only after the tool actually reports success.
    diffs: BTreeMap<String, String>,
}

impl Updates {
    fn observe(&mut self, observation: ActivityObservation) -> Option<AgentEvent> {
        self.activity
            .observe(observation, epoch_seconds())
            .map(|activity| AgentEvent::ActivityUpdate { activity })
    }

    pub(super) fn dispatched(&mut self) -> Vec<AgentEvent> {
        self.observe(ActivityObservation::TurnDispatched)
            .into_iter()
            .collect()
    }

    /// Session creation, resume, set_config_option and asynchronous option
    /// changes all carry the same configOptions array.
    pub(super) fn config(&mut self, result: &Value) -> Vec<AgentEvent> {
        use intendant_core::vitals::{
            PERMISSION_KIND_ASK, PERMISSION_KIND_AUTO_EDITS, PERMISSION_KIND_AUTO_SAFE,
            PERMISSION_KIND_PLAN,
        };
        let option = |id: &str| {
            result["configOptions"]
                .as_array()?
                .iter()
                .find(|entry| entry["id"] == id)?["currentValue"]
                .as_str()
                .filter(|s| !s.is_empty())
        };
        let model = option("model").or_else(|| result["models"]["currentModelId"].as_str());
        let mode = option("mode")
            .or_else(|| result["modes"]["currentModeId"].as_str())
            .or_else(|| result["currentModeId"].as_str());
        let effort = option("thought_level");
        if model.is_none() && mode.is_none() && effort.is_none() {
            return vec![];
        }
        if let Some(model) = model {
            self.model = model.to_owned();
        }
        let permission_kind = match mode {
            Some("default") => Some(PERMISSION_KIND_ASK),
            Some("accept-edits") => Some(PERMISSION_KIND_AUTO_EDITS),
            Some("auto") => Some(PERMISSION_KIND_AUTO_SAFE),
            Some("plan") => Some(PERMISSION_KIND_PLAN),
            _ => None,
        };
        vec![AgentEvent::ConfigFacts {
            facts: SessionConfigVitals {
                model: model.map(str::to_owned),
                effort: effort.map(str::to_owned),
                permission_mode: mode.map(str::to_owned),
                permission_kind: permission_kind.map(str::to_owned),
                permission_echoed: mode.is_some(),
                ..Default::default()
            },
        }]
    }

    pub(super) fn translate(&mut self, update: &Value) -> Vec<AgentEvent> {
        let mut events = vec![];
        match update["sessionUpdate"].as_str() {
            Some("config_option_update" | "current_mode_update") => return self.config(update),
            Some("usage_update") => {
                if let (Some(used), Some(size)) = (update["used"].as_u64(), update["size"].as_u64())
                {
                    // This is context occupancy. ACP doesn't provide a split
                    // into billable prompt, completion and cache tokens here.
                    events.push(AgentEvent::Usage {
                        usage: AgentUsageSnapshot {
                            provider: "agy".into(),
                            model: self.model.clone(),
                            tokens_used: used,
                            context_window: size,
                            usage_pct: if size == 0 {
                                0.0
                            } else {
                                (100.0 * used as f64 / size as f64).min(100.0)
                            },
                            ..Default::default()
                        },
                    });
                }
            }
            Some("user_message_chunk") => {
                if let Some(text) = text_content(&update["content"]) {
                    events.push(AgentEvent::UserMessage {
                        text: text.to_owned(),
                    });
                }
            }
            Some(kind @ ("agent_message_chunk" | "agent_thought_chunk")) => {
                let Some(text) = text_content(&update["content"]) else {
                    return events;
                };
                let thought = kind == "agent_thought_chunk";
                let id = update["messageId"].as_str();
                if self.thought != thought || self.message_id.as_deref() != id {
                    self.flush_text(&mut events);
                    self.thought = thought;
                    self.message_id = id.map(str::to_owned);
                }
                self.text.push_str(text);
                if thought {
                    events.extend(self.observe(ActivityObservation::ReasoningDelta));
                } else {
                    events.extend(self.observe(ActivityObservation::ResponseDelta));
                    events.push(AgentEvent::MessageDelta {
                        text: text.to_owned(),
                    });
                }
            }
            Some("plan") => {
                if let Some(entries) = update["entries"].as_array() {
                    self.flush_text(&mut events);
                    let entries = entries
                        .iter()
                        .filter_map(|entry| {
                            Some((
                                entry["content"].as_str()?.to_owned(),
                                entry["priority"].as_str()?.to_owned(),
                                normalize_plan_status(entry["status"].as_str()?),
                            ))
                        })
                        .collect();
                    events.push(AgentEvent::PlanUpdate { entries });
                }
            }
            Some("tool_call" | "tool_call_update") => self.tool(update, &mut events),
            _ => {}
        }
        events
    }

    // Deltas feed the live view. A complete message is also required to
    // persist the reply and return it to a parent waiting for a sub-agent.
    fn flush_text(&mut self, events: &mut Vec<AgentEvent>) {
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            events.push(if self.thought {
                AgentEvent::Reasoning { text }
            } else {
                AgentEvent::Message { text }
            });
        }
    }

    fn tool(&mut self, update: &Value, events: &mut Vec<AgentEvent>) {
        let Some(id) = update["toolCallId"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        if update["sessionUpdate"] == "tool_call" && !self.tools.contains_key(id) {
            self.flush_text(events);
            let name = ["name", "title", "kind"]
                .iter()
                .find_map(|key| update[*key].as_str().filter(|s| !s.is_empty()))
                .unwrap_or("tool");
            let preview = update
                .get("rawInput")
                .filter(|v| !v.is_null())
                .map(agy_tool_preview)
                .unwrap_or_default();
            events.push(AgentEvent::ToolStarted {
                item_id: id.to_owned(),
                tool_name: name.to_owned(),
                preview,
                message_uuid: None,
            });
            if matches!(update["kind"].as_str(), Some("edit" | "delete" | "move")) {
                if let Some(locations) = update["locations"].as_array() {
                    let paths: Vec<_> = locations
                        .iter()
                        .filter_map(|loc| loc["path"].as_str().map(str::to_owned))
                        .collect();
                    if !paths.is_empty() {
                        events.push(AgentEvent::FileActivity { paths });
                    }
                }
            }
            self.tools.insert(id.to_owned(), Tool::default());
        }
        // Late or duplicate updates must not reopen a closed call.
        let Some(tool) = self.tools.get_mut(id) else {
            return;
        };
        if let Some(kind) = update["kind"].as_str() {
            tool.kind = Some(kind.to_owned());
        }
        if let Some(title) = update["title"].as_str() {
            tool.title = Some(title.to_owned());
        }
        if !update["rawInput"].is_null() {
            tool.input = Some(update["rawInput"].clone());
        }
        tool.update_output(id, update, events);
        let status = match update["status"].as_str() {
            Some("completed") => {
                if !tool.diffs.is_empty() {
                    let (files_changed, unified_diff) =
                        std::mem::take(&mut tool.diffs).into_iter().unzip();
                    events.push(AgentEvent::DiffUpdated {
                        files_changed,
                        unified_diff,
                    });
                }
                ToolCompletionStatus::Success
            }
            Some("failed") => ToolCompletionStatus::Failed {
                message: if tool.output.is_empty() {
                    "Antigravity tool failed".into()
                } else {
                    tool.output.chars().take(1024).collect()
                },
            },
            Some("cancelled") => ToolCompletionStatus::Cancelled,
            _ => {
                events.extend(self.observe(ActivityObservation::ToolsRunning));
                return;
            }
        };
        self.tools.remove(id);
        events.push(AgentEvent::ToolCompleted {
            item_id: id.to_owned(),
            status,
            message_uuid: None,
        });
        if self.tools.is_empty() {
            events.extend(self.observe(ActivityObservation::SegmentSettled));
        }
    }

    /// ACP permission requests carry a partial ToolCallUpdate. Don't
    /// silently reclassify a known file edit as a generic permission.
    pub(super) fn permission_event(&self, request_id: String, call: &Value) -> Option<AgentEvent> {
        let id = call["toolCallId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())?;
        let tool = self.tools.get(id);
        let prior_kind = tool.and_then(|t| t.kind.as_deref());
        let kind = call["kind"].as_str().or(prior_kind);
        if prior_kind.is_some() && prior_kind != kind {
            return None;
        }
        let category = match kind {
            Some("execute") => ApprovalCategory::CommandExecution,
            Some("edit" | "move" | "delete") => ApprovalCategory::FileChange,
            // ACP's opaque _meta is not proof of an MCP tool. Unknown
            // requests must not inherit a more permissive tool policy.
            _ => ApprovalCategory::PermissionGrant,
        };
        let mut preview = call["title"]
            .as_str()
            .or_else(|| tool.and_then(|t| t.title.as_deref()))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if category == ApprovalCategory::FileChange {
            let diffs = match call["content"].as_array() {
                Some(blocks) => tool_diffs(blocks),
                None => tool.map(|t| t.diffs.clone()).unwrap_or_default(),
            };
            if diffs.len() == 1 {
                let (path, diff) = diffs.into_iter().next()?;
                return Some(AgentEvent::FileApprovalRequest {
                    request_id,
                    path,
                    diff,
                });
            }
            for (path, diff) in diffs {
                preview.push_str(&format!("\n{path}\n{diff}"));
            }
        }
        if let Some(input) = call
            .get("rawInput")
            .filter(|v| !v.is_null())
            .or_else(|| tool.and_then(|t| t.input.as_ref()))
        {
            // Agy often sends the exact command as both title and input.
            // Keep all arguments when the title differs or the tool passes
            // anything beyond its display summary and wait duration.
            let duplicate = category == ApprovalCategory::CommandExecution
                && input["CommandLine"].as_str() == Some(preview.as_str())
                && input.as_object().is_some_and(|args| {
                    args.keys().all(|key| {
                        matches!(
                            key.as_str(),
                            "CommandLine" | "WaitMsBeforeAsync" | "toolSummary"
                        )
                    })
                });
            if !duplicate {
                if !preview.is_empty() {
                    preview.push('\n');
                }
                preview.push_str(&input.to_string());
            }
        }
        (!preview.is_empty()).then_some(AgentEvent::ApprovalRequest {
            request_id,
            command: preview,
            category,
        })
    }

    pub(super) fn finish(&mut self) -> Vec<AgentEvent> {
        let mut events = vec![];
        self.flush_text(&mut events);
        self.message_id = None;
        for item_id in std::mem::take(&mut self.tools).into_keys() {
            events.push(AgentEvent::ToolCompleted {
                item_id,
                status: ToolCompletionStatus::Cancelled,
                message_uuid: None,
            });
        }
        events.extend(self.observe(ActivityObservation::TurnSettled));
        events
    }
}

impl Tool {
    fn update_output(&mut self, id: &str, update: &Value, events: &mut Vec<AgentEvent>) {
        // ACP replaces the entire content collection when present. A
        // status-only update leaves the preceding snapshot in force.
        let mut output = String::new();
        if let Some(blocks) = update["content"].as_array() {
            self.diffs = tool_diffs(blocks);
            for block in blocks {
                if let Some(text) = text_content(&block["content"]) {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(text);
                }
            }
        }
        if output.is_empty() {
            let raw = &update["rawOutput"];
            if let Some(text) = raw
                .as_str()
                .or_else(|| raw["error"].as_str())
                .or_else(|| raw["message"].as_str())
            {
                output.push_str(text);
            } else if !update["content"].is_array() {
                return;
            }
        }
        let delta = output.strip_prefix(&self.output).unwrap_or(&output);
        if !delta.is_empty() {
            events.push(AgentEvent::ToolOutputDelta {
                item_id: id.to_owned(),
                text: delta.to_owned(),
                message_uuid: None,
            });
        }
        self.output = output;
    }
}

fn text_content(content: &Value) -> Option<&str> {
    content["text"]
        .as_str()
        .filter(|s| content["type"] == "text" && !s.is_empty())
}

// The timeline gets a bounded preview. Permission prompts use the full
// request above, including any command arguments or file changes.
fn agy_tool_preview(input: &Value) -> String {
    [
        "CommandLine",
        "AbsolutePath",
        "Path",
        "TargetFile",
        "SearchPath",
        "toolSummary",
    ]
    .iter()
    .find_map(|key| input[*key].as_str().filter(|s| !s.is_empty()))
    .map(|s| s.chars().take(200).collect())
    .unwrap_or_else(|| crate::external_agent::claude_code::tool_input_preview(input))
}

// Agy sends one diff block per replacement, including many replacements
// within a single file. Keep every hunk in order under one file header.
fn tool_diffs(blocks: &[Value]) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for (path, diff) in blocks.iter().filter_map(tool_diff) {
        let entry: &mut String = files.entry(path.to_owned()).or_default();
        if entry.is_empty() {
            *entry = diff;
        } else {
            // compute_unified_diff emits exactly two file header lines.
            entry.extend(diff.split_inclusive('\n').skip(2));
        }
    }
    files
}

fn tool_diff(block: &Value) -> Option<(&str, String)> {
    if block["type"] != "diff" {
        return None;
    }
    let path = block["path"].as_str()?;
    if path.trim().is_empty() || path.contains(char::is_control) {
        return None;
    }
    let old = match &block["oldText"] {
        Value::Null => "",
        old => old.as_str()?,
    };
    let new = block["newText"].as_str()?;
    Some((
        path,
        // Keep the leading slash. The tracker removes the a/ and b/
        // prefixes itself, then matches this path against files_changed.
        crate::file_watcher::compute_unified_diff(old, new, path),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SessionActivityState;
    use serde_json::json;

    #[test]
    fn chunks_stream_and_persist_once_per_message() {
        let mut updates = Updates::default();
        assert!(matches!(
            updates.dispatched().as_slice(),
            [AgentEvent::ActivityUpdate { activity }]
                if activity.state == SessionActivityState::AwaitingApi
        ));
        let chunk = |kind: &str, id: &str, text: &str| {
            json!({
                "sessionUpdate": kind, "messageId": id, "content": {"type": "text", "text": text}
            })
        };
        updates.translate(&chunk("agent_thought_chunk", "a", "Look "));
        updates.translate(&chunk("agent_thought_chunk", "a", "here"));
        let output = updates.translate(&chunk("agent_message_chunk", "a", "One"));
        assert!(
            matches!(output.first(), Some(AgentEvent::Reasoning { text }) if text == "Look here")
        );
        assert!(matches!(output.last(), Some(AgentEvent::MessageDelta { text }) if text == "One"));
        updates.translate(&chunk("agent_message_chunk", "a", "!"));
        let next = updates.translate(&chunk("agent_message_chunk", "b", "Two"));
        assert!(matches!(next.first(), Some(AgentEvent::Message { text }) if text == "One!"));
        let done = updates.finish();
        assert!(matches!(
            done.as_slice(),
            [AgentEvent::Message { text }, AgentEvent::ActivityUpdate { activity }]
                if text == "Two" && activity.state == SessionActivityState::Idle
        ));
        assert!(updates.finish().is_empty());
    }

    #[test]
    fn tool_content_is_a_snapshot_and_status_can_arrive_separately() {
        let mut updates = Updates::default();
        let start = updates.translate(&json!({
            "sessionUpdate": "tool_call", "toolCallId": "run", "kind": "execute", "title": "Running",
            "rawInput": {"command": "cargo check"}, "status": "pending"
        }));
        assert!(matches!(
            start.as_slice(),
            [AgentEvent::ToolStarted { tool_name, preview, .. }]
                if tool_name == "Running" && preview == "cargo check"
        ));
        let snapshot = |text: &str| {
            json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "run",
                "content": [{"type": "content", "content": {"type": "text", "text": text}}]
            })
        };
        updates.translate(&snapshot("compiling"));
        let more = updates.translate(&snapshot("compiling… error"));
        assert!(
            matches!(more.as_slice(), [AgentEvent::ToolOutputDelta { text, .. }] if text == "… error")
        );
        assert!(updates.translate(&snapshot("compiling… error")).is_empty());
        let failure =
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "run", "status": "failed"});
        assert!(matches!(
            updates.translate(&failure).as_slice(),
            [AgentEvent::ToolCompleted {
                status: ToolCompletionStatus::Failed { message }, ..
            }] if message == "compiling… error"
        ));
        assert!(updates.translate(&failure).is_empty());
    }

    #[test]
    fn only_completed_edits_publish_diffs() {
        let mut updates = Updates::default();
        let edit = json!({
            "sessionUpdate": "tool_call", "toolCallId": "edit", "kind": "edit", "status": "pending",
            "locations": [{"path": "a.txt"}],
            "content": [{"type": "diff", "path": "a.txt", "oldText": "old\n", "newText": "new\n"}]
        });
        let start = updates.translate(&edit);
        assert!(matches!(
            start.as_slice(),
            [AgentEvent::ToolStarted { .. }, AgentEvent::FileActivity { paths }] if paths == &["a.txt"]
        ));
        assert!(matches!(
            updates.finish().as_slice(),
            [AgentEvent::ToolCompleted {
                status: ToolCompletionStatus::Cancelled,
                ..
            }]
        ));
        updates.translate(&edit);
        let done = updates.translate(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "edit", "status": "completed"}),
        );
        assert!(matches!(done.as_slice(), [
            AgentEvent::DiffUpdated { files_changed, unified_diff },
            AgentEvent::ToolCompleted { status: ToolCompletionStatus::Success, .. }
        ] if files_changed == &["a.txt"] && unified_diff.contains("-old\n+new\n")));
        assert!(tool_diff(&json!({"type": "diff", "path": "a\nb", "newText": "bad"})).is_none());
        assert!(tool_diff(
            &json!({"type": "diff", "path": "file", "oldText": [], "newText": "bad"})
        )
        .is_none());
    }

    #[test]
    fn repeated_edits_share_a_file_approval_and_a_single_change() {
        let mut updates = Updates::default();
        let mut edit = json!({"sessionUpdate":"tool_call","kind":"edit","toolCallId":"e",
            "content":[{"type":"diff","path":"file","oldText":"old","newText":"new"},
                       {"type":"diff","path":"file","oldText":"two","newText":"three"}]});
        updates.translate(&edit);
        for request in [edit.clone(), json!({"toolCallId":"e"})] {
            assert!(matches!(updates.permission_event("gate".into(),&request),
                Some(AgentEvent::FileApprovalRequest{path,diff,..}) if path=="file"
                    && diff.matches("--- a/file").count() == 1
                    && diff.contains("+new") && diff.contains("+three")));
        }
        edit["content"][1]["path"] = json!("other");
        assert!(matches!(updates.permission_event("gate".into(), &edit),
            Some(AgentEvent::ApprovalRequest{command,category: ApprovalCategory::FileChange,..})
                if command.contains("+++ b/file") && command.contains("+++ b/other")));
        let done = updates.translate(&json!({
            "sessionUpdate":"tool_call_update","toolCallId":"e","status":"completed"
        }));
        assert!(
            matches!(&done[0], AgentEvent::DiffUpdated{files_changed, unified_diff}
            if files_changed == &["file"] && unified_diff.contains("+new") && unified_diff.contains("+three"))
        );
    }

    #[test]
    fn absolute_edit_does_not_create_a_second_whole_file_addition() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("existing file.txt");
        std::fs::write(&path, "unchanged\nnew\n").unwrap();
        let mut updates = Updates::default();
        let events = updates.translate(&json!({
            "sessionUpdate":"tool_call","kind":"edit","toolCallId":"e","status":"completed",
            "content":[{"type":"diff","path":path,"oldText":"old\n","newText":"new\n"}]
        }));
        let AgentEvent::DiffUpdated {
            files_changed,
            unified_diff,
        } = &events[1]
        else {
            panic!("expected a completed edit");
        };
        let delta = crate::ExternalDiffDeltaTracker::default()
            .delta(root.path(), files_changed, unified_diff)
            .unwrap();
        assert_eq!(delta.files_changed, [path.to_str().unwrap()]);
        assert_eq!(delta.unified_diff, *unified_diff);
        assert!(!delta.unified_diff.contains("+unchanged"));
    }

    #[test]
    fn agy_previews_keep_command_approvals_complete() {
        let updates = Updates::default();
        let mut call = json!({"toolCallId":"cmd","kind":"execute","title":"cargo test",
            "rawInput":{"CommandLine":"cargo test","WaitMsBeforeAsync":5000,"toolSummary":"Test"}});
        assert_eq!(agy_tool_preview(&call["rawInput"]), "cargo test");
        assert_eq!(
            agy_tool_preview(&json!({"Path":"src/main.rs","Edits":[]})),
            "src/main.rs"
        );
        let command = |call: &Value| match updates.permission_event("gate".into(), call) {
            Some(AgentEvent::ApprovalRequest { command, .. }) => command,
            other => panic!("expected command approval, got {other:?}"),
        };
        assert_eq!(command(&call), "cargo test");
        call["rawInput"]["Cwd"] = json!("/workspace/test");
        assert!(command(&call).contains("/workspace/test"));
        call["rawInput"] = json!({"CommandLine": "cargo build"});
        assert!(command(&call).contains("cargo build"));
    }

    #[test]
    fn permission_uses_pending_diff_without_reclassifying_commands() {
        let mut updates = Updates::default();
        let edit = json!({"sessionUpdate":"tool_call","kind":"edit","toolCallId":"e",
            "content":[{"type":"diff","path":"file","oldText":"old","newText":"new"}]});
        updates.translate(&edit);
        for request in [edit.clone(), json!({"toolCallId":"e"})] {
            assert!(matches!(updates.permission_event("gate".into(),&request),
                Some(AgentEvent::FileApprovalRequest{path,diff,..}) if path=="file" && diff.contains("+new")));
        }
        let mut command = edit;
        command["kind"] = json!("execute");
        command["title"] = json!("execute command");
        assert!(updates.permission_event("gate".into(), &command).is_none());
        command["toolCallId"] = json!("another");
        assert!(matches!(
            updates.permission_event("gate".into(), &command),
            Some(AgentEvent::ApprovalRequest {
                category: ApprovalCategory::CommandExecution,
                ..
            })
        ));
    }

    #[test]
    fn opaque_metadata_cannot_select_the_mcp_policy() {
        let request =
            json!({"toolCallId":"t","kind":"other","title":"unknown","_meta":{"mcpServer":"tool"}});
        assert!(matches!(
            Updates::default().permission_event("gate".into(), &request),
            Some(AgentEvent::ApprovalRequest {
                category: ApprovalCategory::PermissionGrant,
                ..
            })
        ));
    }

    #[test]
    fn config_and_usage_report_only_the_facts_given_by_acp() {
        let mut updates = Updates::default();
        let config = updates.config(&json!({
            "configOptions": [
                {"id": "model", "currentValue": "configured"},
                {"id": "thought_level", "currentValue": "high"},
                {"id": "mode", "currentValue": "accept-edits"}
            ]
        }));
        let [AgentEvent::ConfigFacts { facts }] = config.as_slice() else {
            panic!("missing config facts");
        };
        assert_eq!(facts.model.as_deref(), Some("configured"));
        assert_eq!(facts.effort.as_deref(), Some("high"));
        assert!(facts.permission_echoed);
        assert_eq!(
            facts.permission_kind.as_deref(),
            Some(intendant_core::vitals::PERMISSION_KIND_AUTO_EDITS)
        );
        updates
            .translate(&json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"}));
        let usage =
            updates.translate(&json!({"sessionUpdate": "usage_update", "used": 400, "size": 1600}));
        let [AgentEvent::Usage { usage }] = usage.as_slice() else {
            panic!("missing usage");
        };
        assert_eq!(usage.model, "configured");
        assert_eq!(usage.tokens_used, 400);
        assert_eq!(usage.usage_pct, 25.0);
        assert_eq!(usage.prompt_tokens, 0);
        let plan = updates.translate(&json!({"sessionUpdate": "plan", "entries": [
            {"content": "Write tests", "priority": "high", "status": "in_progress"}
        ]}));
        assert!(
            matches!(plan.as_slice(), [AgentEvent::PlanUpdate { entries }] if entries[0].2 == "inprogress")
        );
        assert!(updates
            .translate(&json!({"sessionUpdate": "tool_call"}))
            .is_empty());
        assert!(updates
            .translate(&json!({"sessionUpdate": "future"}))
            .is_empty());
    }
}
