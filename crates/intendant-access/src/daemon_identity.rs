//! Persistent daemon identity for browser-control sessions.
//!
//! This is deliberately separate from the TLS certificate identity. TLS certs
//! bind a browser or peer transport to a reachable network endpoint; this key
//! binds an Intendant daemon installation to a stable per-user, per-machine
//! signing key that survives IP and certificate rotation.

use base64::Engine as _;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const IDENTITY_DIR: &str = "daemon-identity";
const ED25519_PKCS8_FILE: &str = "ed25519.pk8";

#[derive(Clone)]
pub struct DaemonIdentity {
    key_pair: Arc<Ed25519KeyPair>,
}

impl DaemonIdentity {
    pub fn load_or_create_default() -> Result<Self, String> {
        Self::load_or_create(default_identity_path())
    }

    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        // Custody-routed (class 3): a migrated key file is a tombstone
        // naming a sealed custody entry; a plain file serves as-is. The
        // create branch always writes a plain file — custody is entered
        // only through the opt-in `intendant custody migrate` verb.
        match crate::key_custody::read_key_material_opt(path)
            .map_err(|e| format!("daemon identity: {e}"))?
        {
            Some(material) => {
                tighten_identity_dir(path);
                Self::from_pkcs8(material.as_bytes())
            }
            None => {
                let parent = path
                    .parent()
                    .ok_or_else(|| format!("identity path has no parent: {}", path.display()))?;
                intendant_core::state_paths::create_private_dir_all(parent)
                    .map_err(|e| format!("create identity dir {}: {e}", parent.display()))?;
                let rng = ring::rand::SystemRandom::new();
                let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
                    .map_err(|_| "generate daemon identity key".to_string())?;
                // Registration and the relay can start concurrently on a new
                // computer. Publish a complete identity exactly once; a losing
                // writer must use the winner's key, including across processes.
                use std::io::Write as _;
                let mut staged = tempfile::NamedTempFile::new_in(parent)
                    .map_err(|e| format!("stage daemon identity: {e}"))?;
                staged
                    .write_all(pkcs8.as_ref())
                    .and_then(|()| staged.as_file().sync_all())
                    .map_err(|e| format!("write daemon identity: {e}"))?;
                match staged.persist_noclobber(path) {
                    Ok(_) => Self::from_pkcs8(pkcs8.as_ref()),
                    Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        let material = crate::key_custody::read_key_material_opt(path)?
                            .ok_or_else(|| {
                                "daemon identity disappeared during creation".to_string()
                            })?;
                        Self::from_pkcs8(material.as_bytes())
                    }
                    Err(e) => Err(format!("create daemon identity {}: {e}", path.display())),
                }
            }
        }
    }

    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, String> {
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8)
            .map_err(|_| "parse daemon identity key".to_string())?;
        Ok(Self {
            key_pair: Arc::new(key_pair),
        })
    }

    pub fn public_key_bytes(&self) -> &[u8] {
        self.key_pair.public_key().as_ref()
    }

    pub fn public_key_b64u(&self) -> String {
        b64u(self.public_key_bytes())
    }

    pub fn sign_b64u(&self, payload: &[u8]) -> String {
        b64u(self.key_pair.sign(payload).as_ref())
    }
}

/// Verify an Ed25519 signature by a daemon identity key. Promoted from
/// test-only when the doorbell caller-ID started verifying requesting
/// daemons' signatures at runtime.
pub fn verify_b64u(public_key_b64u: &str, payload: &[u8], signature_b64u: &str) -> bool {
    let Ok(public_key) = b64u_decode(public_key_b64u) else {
        return false;
    };
    let Ok(signature) = b64u_decode(signature_b64u) else {
        return false;
    };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(payload, &signature)
        .is_ok()
}

pub fn b64u(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn b64u_decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s)
}

/// Installs that predate the private-dir convention created the identity
/// directory with umask defaults (0755 — group/other-listable, unlike the
/// state-root convention). The key file itself has always been 0600; this
/// tightens the existing directory on load so listings stop leaking.
/// Best-effort: a failure never blocks identity load.
fn tighten_identity_dir(key_path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = key_path.parent() {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(metadata) = std::fs::metadata(parent) {
            if metadata.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = key_path;
}

/// The daemon-identity state directory — also home to small identity-
/// adjacent records (the signed Connect claim acknowledgment) so they
/// live and die with the key they relate to.
pub fn default_identity_dir() -> PathBuf {
    dirs::data_dir()
        .map(|d| d.join("intendant").join(IDENTITY_DIR))
        .unwrap_or_else(|| std::env::temp_dir().join("intendant").join(IDENTITY_DIR))
}

fn default_identity_path() -> PathBuf {
    default_identity_dir().join(ED25519_PKCS8_FILE)
}

/// The default key path [`DaemonIdentity::load_or_create_default`] uses,
/// for callers that inject the path through a config edge instead of
/// loading here (the gateway's attestation signer).
pub fn default_identity_key_path() -> PathBuf {
    default_identity_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_first_launch_publishes_one_complete_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.pk8");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        DaemonIdentity::load_or_create(&path)
                            .unwrap()
                            .public_key_b64u()
                    })
                })
                .collect();
            let keys: Vec<_> = workers.into_iter().map(|t| t.join().unwrap()).collect();
            assert!(keys.iter().all(|k| k == &keys[0]));
        });
    }

    #[test]
    fn identity_persists_and_signatures_verify() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.pk8");
        let first = DaemonIdentity::load_or_create(&path).unwrap();
        let second = DaemonIdentity::load_or_create(&path).unwrap();

        assert_eq!(first.public_key_b64u(), second.public_key_b64u());
        let payload = b"intendant-dashboard-control-v1\nsession\n";
        let sig = first.sign_b64u(payload);
        assert!(verify_b64u(&second.public_key_b64u(), payload, &sig));
        assert!(!verify_b64u(
            &second.public_key_b64u(),
            b"different payload",
            &sig
        ));
    }
}
