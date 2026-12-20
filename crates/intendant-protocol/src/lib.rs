//! Wire protocol, event bus, project/session configuration, session logging,
//! file watching, upload/transfer stores, and shared DTOs for Intendant.

#[allow(unused_imports)]
pub(crate) use intendant_access::{
    access, credential_audit, daemon_identity, fleet_cert, hosted_verify, key_custody,
    loopback_token, pgp_identity, sandbox, web_tls,
};
#[allow(unused_imports)]
pub(crate) use intendant_core::{autonomy, conversation, error, frames, skills};
#[allow(unused_imports)]
pub(crate) use intendant_desktop::{
    audio_routing, computer_use, cu_observation, cu_readiness, macos_monitor,
};
#[allow(unused_imports)]
pub(crate) use intendant_display as display;
#[allow(unused_imports)]
pub(crate) use intendant_platform::{platform, vision};
#[allow(unused_imports)]
pub(crate) use intendant_storage::{
    app_state_pricing, builtin_skills, capacity, command_log, display_peer_ids, global_store,
    live_audio_types, quarantine, schema_validator, tool_batch, worktree, worktree_inventory,
};

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_support {
    pub(crate) static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}

pub mod approval;
pub mod display_requests;
pub mod dto;
pub mod event;
pub mod event_ring;
pub mod external_output;
pub mod external_wrapper_index;
pub mod file_watcher;
pub mod frontend;
pub mod project;
pub mod session_config;
pub mod session_identity;
pub mod session_log;
pub mod session_names;
pub mod transfer_store;
pub mod types;
pub mod upload_store;

pub type SharedSessionLog = std::sync::Arc<std::sync::Mutex<session_log::SessionLog>>;
