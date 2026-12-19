//! The sealed credentials document: one versioned JSON blob carrying
//! the App's whole identity — App ID, installation id, and the RS256
//! private key. Sealed as a single custody entry
//! (`key_custody::GITHUB_APP_ENTRY`) because the ids are discovery
//! topology on a PUBLIC-origin repo and splitting them across stores
//! invites split-brain: one entry, one status, one atomic replace.
//! Born in custody — this document never exists as a plaintext file,
//! and there is deliberately no env/file fallback lane for this class.

use serde::{Deserialize, Serialize};

/// The sealed-document version this build writes.
const SEALED_DOC_VERSION: u32 = 1;

fn default_doc_version() -> u32 {
    SEALED_DOC_VERSION
}

/// The GitHub App identity as sealed into custody.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GithubAppCredentials {
    /// Document version; bump only on a breaking shape change. A newer
    /// version fails the parse by name rather than being half-read.
    /// (The pending-install and `slug` fields below are additive within
    /// v1: completed documents stay byte-compatible with older builds,
    /// and a pending document read by an older build fails its parse by
    /// name — the named pause lane — never a mis-read.)
    #[serde(default = "default_doc_version")]
    pub(crate) v: u32,
    /// The App ID (numeric) or client ID — either is a valid JWT `iss`.
    pub(crate) app_id: String,
    /// The installation of the App on the watched org/repos. Absent =
    /// sealed-pending-install: the manifest ceremony created the App
    /// and sealed its key, but the owner has not installed it yet, so
    /// no installation token can be minted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) installation_id: Option<u64>,
    /// The App's slug (the `github.com/apps/{slug}` segment), recorded
    /// by the manifest ceremony for the install link. Navigation only —
    /// never authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) slug: Option<String>,
    /// The App's RS256 private key, PEM (PKCS#1 or PKCS#8), normalized
    /// at intake by [`GithubAppCredentials::validate`].
    pub(crate) private_key_pem: String,
}

impl GithubAppCredentials {
    /// Serialize for sealing. Material bytes — callers hand these to
    /// custody, never to disk or logs.
    pub(crate) fn sealed_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self).map_err(|error| format!("serialize credentials: {error}"))
    }

    /// Parse an unsealed custody document, failing by name on an
    /// unsupported version — never a half-read of a newer shape.
    pub(crate) fn from_sealed_bytes(bytes: &[u8]) -> Result<Self, String> {
        let parsed: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("sealed credentials document: {error}"))?;
        if parsed.v != SEALED_DOC_VERSION {
            return Err(format!(
                "sealed credentials document version {} is not supported by this build \
                 (expected {SEALED_DOC_VERSION})",
                parsed.v
            ));
        }
        Ok(parsed)
    }

    /// Intake validation: non-empty identity fields and a private key
    /// that actually parses as an RSA signing key. Trims stray
    /// whitespace so a pasted PEM round-trips byte-stable. An absent
    /// installation_id is valid (sealed-pending-install); a present one
    /// must be positive.
    pub(crate) fn validate(&mut self) -> Result<(), String> {
        self.app_id = self.app_id.trim().to_string();
        if self.app_id.is_empty() {
            return Err("app_id must not be empty".to_string());
        }
        if self.installation_id == Some(0) {
            return Err("installation_id must be a positive integer".to_string());
        }
        if let Some(slug) = self.slug.as_mut() {
            *slug = slug.trim().to_string();
            if slug.is_empty() {
                self.slug = None;
            }
        }
        let trimmed = self.private_key_pem.trim();
        if trimmed.is_empty() {
            return Err("private_key_pem must not be empty".to_string());
        }
        self.private_key_pem = format!("{trimmed}\n");
        super::client::rsa_key_from_pem(&self.private_key_pem).map(|_| ())
    }
}
