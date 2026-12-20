//! Model providers (OpenAI, Anthropic, Gemini, mock), tool definitions,
//! credential leases, server-side presence layer, audio transcription, and
//! session screen/frame recording for Intendant.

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

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_support {
    pub(crate) static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}

pub mod credential_leases;
pub mod hooks;
pub mod presence;
pub mod provider;
pub mod provider_mock;
pub mod recording;
pub mod tools;
pub mod transcription;
