//! Local runtime environment and daemon coordination subsystems for Intendant:
//! browser workspaces, PTY terminals, setup helpers, daemon handover, owner
//! memory, multi-session coordination, session vitals, and session activity.

#[allow(unused_imports)]
pub(crate) use intendant_access::{
    access, credential_audit, daemon_identity, fleet_cert, hosted_verify, key_custody,
    loopback_token, pgp_identity, sandbox, web_tls,
};
#[allow(unused_imports)]
pub(crate) use intendant_build_info as build_info;
#[allow(unused_imports)]
pub(crate) use intendant_core::{autonomy, conversation, error, frames, skills};
#[cfg(target_os = "macos")]
#[allow(unused_imports)]
pub(crate) use intendant_desktop::ax;
#[allow(unused_imports)]
pub(crate) use intendant_desktop::{
    atspi_read, audio_routing, computer_use, cu_observation, cu_readiness, linux_display_env,
    macos_monitor, windows_uia,
};
#[allow(unused_imports)]
pub(crate) use intendant_display as display;
#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub(crate) use intendant_display::x11_input;
#[allow(unused_imports)]
pub(crate) use intendant_platform::{platform, vision};
#[allow(unused_imports)]
pub(crate) use intendant_protocol::{
    approval, display_requests, dto, event, event_ring, external_output, external_wrapper_index,
    file_watcher, frontend, project, session_config, session_identity, session_log, session_names,
    transfer_store, types, upload_store,
};
#[allow(unused_imports)]
pub(crate) use intendant_storage::{
    app_state_pricing, builtin_skills, capacity, command_log, display_peer_ids, global_store,
    live_audio_types, quarantine, schema_validator, tool_batch, worktree, worktree_inventory,
};
#[allow(unused_imports)]
pub(crate) use intendant_support::{
    background_tasks, cli_descriptor, credential_egress, daemon_log_tee, diagnostics,
    lease_transcript_staging, openai_chatgpt_auth, service_mode, vault_deposits, vault_store,
};

#[cfg(windows)]
#[path = "../../../crates/intendant-runtime/src/win_sandbox.rs"]
pub(crate) mod win_sandbox;

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_support {
    pub(crate) static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}

pub mod browser_workspace;
pub mod coordination;
pub mod handover;
pub mod hooks;
pub mod memory;
pub mod session_activity;
pub mod session_vitals;
pub mod setup;
pub mod terminal;
