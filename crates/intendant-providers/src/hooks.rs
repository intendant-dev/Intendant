//! Runtime hooks injected by the `intendant` controller binary so
//! `intendant-providers` can invoke external-agent helpers (Codex carried
//! config sanitization and Kimi managed-bridge flushing) without depending
//! on the caller's `external_agent` modules.

use std::io;
use std::path::Path;
use std::sync::{Arc, OnceLock};

pub trait ExternalLeaseHook: Send + Sync {
    /// Sanitize a Codex `config.toml` carried into a lease-materialized
    /// `CODEX_HOME`: `Some(rewritten)` to substitute, `None` to keep the
    /// original bytes verbatim.
    fn sanitize_carried_codex_config(&self, bytes: &[u8]) -> Option<Vec<u8>>;

    /// Flush every managed Kimi bridge below a primary leased Kimi home into
    /// its primary `sessions/` tree before transcript staging and home deletion.
    fn sync_managed_bridges_to_primary(&self, primary_home: &Path) -> io::Result<()>;
}

static EXTERNAL_LEASE_HOOK: OnceLock<Arc<dyn ExternalLeaseHook>> = OnceLock::new();

/// Register the controller's external-agent lease hook once at startup.
pub fn register_external_lease_hook(hook: Arc<dyn ExternalLeaseHook>) {
    let _ = EXTERNAL_LEASE_HOOK.set(hook);
}

#[cfg(test)]
std::thread_local! {
    static TEST_EXTERNAL_LEASE_HOOK: std::cell::RefCell<Option<Arc<dyn ExternalLeaseHook>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestExternalLeaseHookGuard {
    previous: Option<Arc<dyn ExternalLeaseHook>>,
}

#[cfg(test)]
impl Drop for TestExternalLeaseHookGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_EXTERNAL_LEASE_HOOK.with(|slot| {
            *slot.borrow_mut() = previous;
        });
    }
}

#[cfg(test)]
pub(crate) fn set_test_external_lease_hook(
    hook: Arc<dyn ExternalLeaseHook>,
) -> TestExternalLeaseHookGuard {
    let previous = TEST_EXTERNAL_LEASE_HOOK.with(|slot| slot.borrow_mut().replace(hook));
    TestExternalLeaseHookGuard { previous }
}

fn active_hook() -> Option<Arc<dyn ExternalLeaseHook>> {
    #[cfg(test)]
    if let Some(hook) = TEST_EXTERNAL_LEASE_HOOK.with(|slot| slot.borrow().clone()) {
        return Some(hook);
    }
    EXTERNAL_LEASE_HOOK.get().cloned()
}

pub(crate) fn sanitize_carried_codex_config(bytes: &[u8]) -> Option<Vec<u8>> {
    active_hook().and_then(|hook| hook.sanitize_carried_codex_config(bytes))
}

pub(crate) fn sync_managed_bridges_to_primary(primary_home: &Path) -> io::Result<()> {
    match active_hook() {
        Some(hook) => hook.sync_managed_bridges_to_primary(primary_home),
        None => Ok(()),
    }
}
