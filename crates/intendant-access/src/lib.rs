//! Access, identity, TLS, custody, verification, and sandbox subsystem for
//! Intendant.

pub(crate) use intendant_core::error;
pub(crate) use intendant_platform::platform;

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_support {
    pub(crate) static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}

pub mod access;
pub mod credential_audit;
pub mod daemon_identity;
pub mod fleet_cert;
pub mod hooks;
pub mod hosted_verify;
pub mod key_custody;
pub mod loopback_token;
pub mod pgp_identity;
pub mod sandbox;
pub mod web_tls;
