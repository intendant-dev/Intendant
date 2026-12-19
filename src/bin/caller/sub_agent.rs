use crate::error::CallerError;
use crate::provider::TokenUsage;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum SubAgentRole {
    Research,
    Implementation,
    Testing,
    Orchestrator,
    LiveAudio,
    Custom(String),
}

impl SubAgentRole {
    pub fn as_str(&self) -> &str {
        match self {
            SubAgentRole::Research => "research",
            SubAgentRole::Implementation => "implementation",
            SubAgentRole::Testing => "testing",
            SubAgentRole::Orchestrator => "orchestrator",
            SubAgentRole::LiveAudio => "live_audio",
            SubAgentRole::Custom(s) => s,
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "research" => SubAgentRole::Research,
            "implementation" => SubAgentRole::Implementation,
            "testing" => SubAgentRole::Testing,
            "orchestrator" => SubAgentRole::Orchestrator,
            "live_audio" => SubAgentRole::LiveAudio,
            other => SubAgentRole::Custom(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum SubAgentStatus {
    Completed,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubAgentResult {
    pub id: String,
    pub status: SubAgentStatus,
    pub summary: String,
    pub brief: String,
    pub findings: Vec<String>,
    pub artifacts: Vec<PathBuf>,
    pub usage: TokenUsage,
}

pub fn format_result_message(result: &SubAgentResult) -> String {
    let status_str = match &result.status {
        SubAgentStatus::Completed => "completed".to_string(),
        SubAgentStatus::Failed(reason) => format!("failed: {}", reason),
    };

    let mut msg = format!(
        "[Sub-Agent Result: {}]\nStatus: {}\nSummary: {}",
        result.id, status_str, result.summary
    );

    if !result.findings.is_empty() {
        msg.push_str("\nFindings:");
        for finding in &result.findings {
            msg.push_str(&format!("\n  - {}", finding));
        }
    }

    if !result.artifacts.is_empty() {
        msg.push_str("\nArtifacts:");
        for artifact in &result.artifacts {
            msg.push_str(&format!("\n  - {}", artifact.display()));
        }
    }

    msg.push_str(&format!(
        "\nTokens used: prompt={} completion={} total={}",
        result.usage.prompt_tokens, result.usage.completion_tokens, result.usage.total_tokens
    ));

    msg
}

/// PARKED: disk form for orchestrator project state checkpoints.
///
/// The live checkpoint path is the workflow_checkpoint coordination
/// `project_state` channel). These disk helpers remain unwired.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectState {
    pub completed_tasks: Vec<String>,
    pub active_tasks: Vec<String>,
    pub constraints: Vec<String>,
    pub decisions: Vec<String>,
    pub updated_at: String,
}

/// Write the parked disk project-state checkpoint to the given directory.
#[allow(dead_code)]
pub fn write_project_state(dir: &Path, state: &ProjectState) -> Result<(), CallerError> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir_all(dir)?;

    // Write JSON (machine-readable)
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| CallerError::SubAgent(format!("Failed to serialize project state: {}", e)))?;
    std::fs::write(dir.join("project_state.json"), &json)?;

    // Write Markdown (human-readable)
    let mut md = String::new();
    md.push_str("# Project State Checkpoint\n\n");
    md.push_str(&format!("Updated: {}\n\n", state.updated_at));
    if !state.completed_tasks.is_empty() {
        md.push_str("## Completed Tasks\n");
        for task in &state.completed_tasks {
            md.push_str(&format!("- {}\n", task));
        }
        md.push('\n');
    }
    if !state.active_tasks.is_empty() {
        md.push_str("## Active Tasks\n");
        for task in &state.active_tasks {
            md.push_str(&format!("- {}\n", task));
        }
        md.push('\n');
    }
    if !state.decisions.is_empty() {
        md.push_str("## Decisions\n");
        for d in &state.decisions {
            md.push_str(&format!("- {}\n", d));
        }
        md.push('\n');
    }
    if !state.constraints.is_empty() {
        md.push_str("## Constraints\n");
        for c in &state.constraints {
            md.push_str(&format!("- {}\n", c));
        }
        md.push('\n');
    }
    std::fs::write(dir.join("project_state.md"), &md)?;

    Ok(())
}

/// Read the parked disk project-state checkpoint from the given directory.
#[allow(dead_code)]
pub fn read_project_state(dir: &Path) -> Result<ProjectState, CallerError> {
    let path = dir.join("project_state.json");
    let content = std::fs::read_to_string(&path)
        .map_err(|e| CallerError::SubAgent(format!("Failed to read project state: {}", e)))?;
    serde_json::from_str(&content)
        .map_err(|e| CallerError::SubAgent(format!("Failed to parse project state: {}", e)))
}
