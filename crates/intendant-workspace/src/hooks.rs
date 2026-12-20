//! Runtime hooks injected by the `intendant` controller binary so
//! `intendant-workspace` can invalidate gateway session-list caches, verify
//! live supervised MCP sessions against gateway IAM state, and query/retire
//! daemon-owned browser-bindable virtual displays without depending on the
//! caller's `web_gateway`, `session_supervisor`, or `virtual_display` modules.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait WorkspaceHook: Send + Sync {
    /// Invalidate cached session-list HTTP responses when the handover
    /// sibling wait set changes (`handover::sibling_wait_set`).
    fn invalidate_session_list_response_caches(&self);

    /// Verify a live supervised MCP session against the live session registry,
    /// current registration epoch, and ingress IAM policy, returning the live
    /// session incarnation (`browser_workspace::task_access`).
    fn verify_live_mcp_session<'a>(
        &'a self,
        cert_dir: &'a Path,
        session: &'a str,
        principal: &'a str,
        epoch: &'a str,
        require_input: bool,
    ) -> BoxFuture<'a, Result<u64, String>>;

    /// Whether `display_id` is currently owned by the daemon's correlated
    /// virtual-display create/reap lifecycle (`browser_workspace`).
    fn process_owns_browser_bindable_display(&self, display_id: u32) -> bool;

    /// Remove `display_id` from the browser-bindable virtual-display set
    /// under the browser registry write lock (`browser_workspace`).
    fn unregister_browser_bindable_display(&self, display_id: u32);
}

static WORKSPACE_HOOK: OnceLock<Arc<dyn WorkspaceHook>> = OnceLock::new();

/// Register the controller's workspace runtime hook once at startup.
pub fn register_workspace_hook(hook: Arc<dyn WorkspaceHook>) {
    let _ = WORKSPACE_HOOK.set(hook);
}

pub(crate) fn invalidate_session_list_response_caches() {
    if let Some(hook) = WORKSPACE_HOOK.get() {
        hook.invalidate_session_list_response_caches();
    }
}

pub(crate) async fn verify_live_mcp_session(
    cert_dir: &Path,
    session: &str,
    principal: &str,
    epoch: &str,
    require_input: bool,
) -> Result<u64, String> {
    let Some(hook) = WORKSPACE_HOOK.get() else {
        return Err("workspace hook not registered".to_string());
    };
    hook.verify_live_mcp_session(cert_dir, session, principal, epoch, require_input)
        .await
}

pub(crate) fn process_owns_browser_bindable_display(display_id: u32) -> bool {
    WORKSPACE_HOOK
        .get()
        .is_some_and(|hook| hook.process_owns_browser_bindable_display(display_id))
}

pub(crate) fn unregister_browser_bindable_display(display_id: u32) {
    if let Some(hook) = WORKSPACE_HOOK.get() {
        hook.unregister_browser_bindable_display(display_id);
    }
}
