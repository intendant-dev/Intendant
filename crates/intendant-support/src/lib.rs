//! Operational support services for Intendant: client-egress relay,
//! ChatGPT OAuth custody, write-only vault deposits, daemon-local vault
//! blob storage, OS service management, background-task registry, leased
//! OAuth transcript staging, daemon log tee, CLI discovery descriptor,
//! and visual-freshness diagnostics.

#[allow(unused_imports)]
pub(crate) use intendant_access::{
    access, credential_audit, daemon_identity, fleet_cert, hosted_verify, key_custody,
    loopback_token, pgp_identity, sandbox, web_tls,
};
#[allow(unused_imports)]
pub(crate) use intendant_core::{autonomy, conversation, error, frames, skills};
#[allow(unused_imports)]
pub(crate) use intendant_platform::platform;
#[allow(unused_imports)]
pub(crate) use intendant_storage::{
    app_state_pricing, builtin_skills, capacity, command_log, display_peer_ids, global_store,
    live_audio_types, quarantine, schema_validator, tool_batch, worktree, worktree_inventory,
};

pub mod background_tasks;
pub mod cli_descriptor;
pub mod credential_egress;
pub mod daemon_log_tee;
pub mod diagnostics;
pub mod hooks;
pub mod lease_transcript_staging;
pub mod openai_chatgpt_auth;
pub mod service_mode;
pub mod vault_deposits;
pub mod vault_store;

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_support {
    pub(crate) static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}
