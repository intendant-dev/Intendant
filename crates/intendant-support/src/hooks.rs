//! Runtime hooks injected by the `intendant` controller binary so
//! `intendant-support` can query active credential leases (for
//! `openai_chatgpt_auth`) and validate daemon CLI flags (for
//! `service_mode`) without depending on the caller binary.

use std::sync::{Arc, OnceLock};

/// Request-boundary copy of an active credential lease (mirrors
/// `credential_leases::LeasedSecretSnapshot`).
#[derive(Debug, Clone)]
pub struct LeasedSecretSnapshot {
    pub lease_id: String,
    pub material: String,
}

pub trait CredentialLeaseHook: Send + Sync {
    fn kind_is_active(&self, kind: &str) -> bool;
    fn leased_secret_snapshot(&self, kind: &str) -> Option<LeasedSecretSnapshot>;
    fn rotate_leased_secret_if_current(
        &self,
        kind: &str,
        lease_id: &str,
        replacement: String,
    ) -> Result<bool, String>;
}

pub trait DaemonArgsValidatorHook: Send + Sync {
    fn validate_daemon_args(&self, daemon_args: &[String]) -> Result<(), String>;
}

static CREDENTIAL_LEASE_HOOK: OnceLock<Arc<dyn CredentialLeaseHook>> = OnceLock::new();
static DAEMON_ARGS_VALIDATOR_HOOK: OnceLock<Arc<dyn DaemonArgsValidatorHook>> = OnceLock::new();

/// Register the controller's credential-lease hook once at startup.
pub fn register_credential_lease_hook(hook: Arc<dyn CredentialLeaseHook>) {
    let _ = CREDENTIAL_LEASE_HOOK.set(hook);
}

/// Register the controller's CLI flag validator hook once at startup.
pub fn register_daemon_args_validator_hook(hook: Arc<dyn DaemonArgsValidatorHook>) {
    let _ = DAEMON_ARGS_VALIDATOR_HOOK.set(hook);
}

pub(crate) fn kind_is_active(kind: &str) -> bool {
    CREDENTIAL_LEASE_HOOK
        .get()
        .is_some_and(|hook| hook.kind_is_active(kind))
}

pub(crate) fn leased_secret_snapshot(kind: &str) -> Option<LeasedSecretSnapshot> {
    CREDENTIAL_LEASE_HOOK
        .get()
        .and_then(|hook| hook.leased_secret_snapshot(kind))
}

pub(crate) fn rotate_leased_secret_if_current(
    kind: &str,
    lease_id: &str,
    replacement: String,
) -> Result<bool, String> {
    let Some(hook) = CREDENTIAL_LEASE_HOOK.get() else {
        return Err("credential lease hook not registered".to_string());
    };
    hook.rotate_leased_secret_if_current(kind, lease_id, replacement)
}

pub(crate) fn validate_daemon_args(daemon_args: &[String]) -> Result<(), String> {
    let Some(hook) = DAEMON_ARGS_VALIDATOR_HOOK.get() else {
        return Err("daemon args validator hook not registered".to_string());
    };
    hook.validate_daemon_args(daemon_args)
}
