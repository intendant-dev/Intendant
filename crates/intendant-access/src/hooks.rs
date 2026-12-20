//! Runtime hooks injected by the `intendant` controller binary so
//! `intendant-access` can query Connect rendezvous state and drive ACME /
//! fleet-DNS operations without depending on the caller's rendezvous or
//! relay modules.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Default)]
pub struct RendezvousStatusInfo {
    pub configured: bool,
    pub phone_service: bool,
    pub rendezvous_url: Option<String>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait RendezvousHook: Send + Sync {
    fn status_snapshot(&self) -> RendezvousStatusInfo;
    fn dns_acme_set<'a>(&'a self, txt_value: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn dns_acme_clear<'a>(&'a self) -> BoxFuture<'a, Result<(), String>>;
    fn publish_fleet_dns_addresses<'a>(
        &'a self,
        addresses: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<String>, String>>;
}

static RENDEZVOUS_HOOK: OnceLock<Arc<dyn RendezvousHook>> = OnceLock::new();

/// Register the controller's rendezvous + relay-DNS hook once at daemon startup.
pub fn register_rendezvous_hook(hook: Arc<dyn RendezvousHook>) {
    let _ = RENDEZVOUS_HOOK.set(hook);
}

pub(crate) fn status_snapshot() -> RendezvousStatusInfo {
    match RENDEZVOUS_HOOK.get() {
        Some(hook) => hook.status_snapshot(),
        None => RendezvousStatusInfo::default(),
    }
}

pub(crate) async fn dns_acme_set(txt_value: &str) -> Result<(), String> {
    let Some(hook) = RENDEZVOUS_HOOK.get() else {
        return Err("rendezvous hook not registered".to_string());
    };
    hook.dns_acme_set(txt_value).await
}

pub(crate) async fn dns_acme_clear() -> Result<(), String> {
    let Some(hook) = RENDEZVOUS_HOOK.get() else {
        return Err("rendezvous hook not registered".to_string());
    };
    hook.dns_acme_clear().await
}

pub(crate) async fn publish_fleet_dns_addresses(
    addresses: &[String],
) -> Result<Vec<String>, String> {
    let Some(hook) = RENDEZVOUS_HOOK.get() else {
        return Err("rendezvous hook not registered".to_string());
    };
    hook.publish_fleet_dns_addresses(addresses).await
}
