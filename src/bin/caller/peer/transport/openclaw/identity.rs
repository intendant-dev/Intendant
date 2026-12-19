//! Ed25519 device identity for the OpenClaw Gateway transport:
//! generate/persist/load the keypair, derive the device fingerprint,
//! sign the challenge-bound `connect` device proof, and persist the
//! gateway-minted device token. Pure-Rust crypto via `ring` (house
//! law) — no OpenSSL, no new dependencies.
//!
//! ## Wire derivations (must match the reference client exactly)
//!
//! - **Device id** = lowercase-hex SHA-256 of the **raw 32-byte**
//!   Ed25519 public key (upstream `src/infra/device-identity.ts`
//!   `deriveDeviceIdFromPublicKey` and
//!   `src/infra/device-identity-store.ts` `fingerprintPublicKey`).
//!   The gateway re-derives the id from `device.publicKey` and rejects
//!   the connect on mismatch
//!   (`src/gateway/server/ws-connection/connect-device-proof.ts`).
//! - **Public key wire form** = unpadded base64url of the raw 32 bytes
//!   (upstream `src/infra/ed25519-signature.ts`
//!   `publicKeyRawBase64UrlFromEd25519Pem`; PEM is also accepted
//!   server-side, but the reference client sends base64url).
//! - **Signature wire form** = unpadded base64url of the 64-byte
//!   Ed25519 signature over the **UTF-8 bytes** of the pipe-joined
//!   payload string (upstream `signEd25519Payload`).
//!
//! ## Signed byte layout (device auth payload v3)
//!
//! From `packages/gateway-client/src/device-auth.ts`
//! `buildDeviceAuthPayloadV3` — eleven fields joined with `|`:
//!
//! ```text
//! v3|<deviceId>|<clientId>|<clientMode>|<role>|<scopes.join(",")>|
//! <signedAtMs as decimal>|<token or "">|<nonce>|<platform'>|<deviceFamily'>
//! ```
//!
//! (one line on the wire; wrapped here for readability). `platform'` /
//! `deviceFamily'` are normalized first (`normalizeDeviceMetadataForAuth`:
//! trim, then ASCII `A-Z` → `a-z`; empty/absent → `""`). `signedAtMs`
//! is the challenge's `ts` echoed verbatim; `nonce` is the challenge's
//! nonce; `token` is the credential the connect frame carries, resolved
//! with the gateway's own precedence
//! (`wire::ConnectAuth::signature_token`: `token` → `deviceToken` →
//! `bootstrapToken`; password never signs). The gateway rebuilds this
//! exact string from the connect params and verifies the signature
//! (`src/gateway/server/ws-connection/handshake-auth-helpers.ts`
//! `resolveDeviceSignaturePayloadVersion` — v3 first, legacy v2
//! fallback), enforcing device-id match, a ±2-minute `signedAt` skew
//! window, and nonce equality with the challenge it issued. We
//! implement v3 only — v2 (same layout minus the two metadata fields)
//! is the server-side compat lane for older clients, which we never
//! were.
//!
//! ## At-rest formats (Intendant-local, NOT wire)
//!
//! Upstream stores PEM keypairs in its SQLite state database; only the
//! wire bytes above are contract. We persist the identity as a small
//! JSON file holding the PKCS#8 v2 document `ring` generates, and the
//! device token as a JSON file alongside — both written 0600 on Unix
//! via `state_paths::write_private_file`, under caller-provided paths
//! (the transport seat owns the state-root layout; tests inject
//! tempdirs per the hermetic-tests law).

use std::path::Path;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::signature::KeyPair as _;
use serde::{Deserialize, Serialize};

use super::wire::{ConnectAuth, ConnectChallenge, ConnectClient, ConnectDevice};
use crate::peer::PeerError;

/// Signed-payload version prefix for the v3 layout (the one the
/// reference client sends; the gateway also accepts legacy `v2`, which
/// drops the two trailing metadata fields — we never emit it).
const PAYLOAD_V3_PREFIX: &str = "v3";

/// On-disk identity format version this build reads and writes.
const IDENTITY_FILE_VERSION: u32 = 1;

/// On-disk token format version this build reads and writes.
const TOKEN_FILE_VERSION: u32 = 1;

/// A loaded Ed25519 device identity. Not `Clone` (the `ring` keypair
/// is not); the transport seat shares it behind an `Arc`.
pub(crate) struct DeviceIdentity {
    keypair: ring::signature::Ed25519KeyPair,
    device_id: String,
    public_key_b64url: String,
}

impl std::fmt::Debug for DeviceIdentity {
    /// Manual impl so key material can never leak through debug logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

/// Serialized identity file: `{version, created_at_ms, pkcs8_b64}`.
/// `pkcs8_b64` is standard (padded) base64 of the PKCS#8 v2 document.
#[derive(Serialize, Deserialize)]
struct PersistedDeviceIdentity {
    version: u32,
    created_at_ms: u64,
    pkcs8_b64: String,
}

impl DeviceIdentity {
    /// Load the identity at `path`, or generate + persist a fresh one
    /// (0600 on Unix) when the file does not exist. A present-but-
    /// invalid file is an error, never silently rotated: rotating the
    /// key changes the device id, which orphans the gateway-side
    /// pairing approval — that decision belongs to the operator.
    pub(crate) fn load_or_generate(path: &Path) -> Result<Self, PeerError> {
        if let Some(identity) = Self::load(path)? {
            return Ok(identity);
        }
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|e| PeerError::Auth(format!("generate device keypair: {e}")))?;
        let persisted = PersistedDeviceIdentity {
            version: IDENTITY_FILE_VERSION,
            created_at_ms: now_ms(),
            pkcs8_b64: base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref()),
        };
        write_private_json(path, &persisted)?;
        Self::from_pkcs8(pkcs8.as_ref())
    }

    /// Load the identity at `path`; `Ok(None)` when the file is absent.
    pub(crate) fn load(path: &Path) -> Result<Option<Self>, PeerError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(PeerError::Io(e)),
        };
        let persisted: PersistedDeviceIdentity =
            serde_json::from_slice(&bytes).map_err(PeerError::Json)?;
        if persisted.version != IDENTITY_FILE_VERSION {
            return Err(PeerError::Auth(format!(
                "device identity file {} has unsupported version {} (this build reads {})",
                path.display(),
                persisted.version,
                IDENTITY_FILE_VERSION
            )));
        }
        let pkcs8 = base64::engine::general_purpose::STANDARD
            .decode(&persisted.pkcs8_b64)
            .map_err(|e| {
                PeerError::Auth(format!(
                    "device identity file {} is corrupt: {e}",
                    path.display()
                ))
            })?;
        Self::from_pkcs8(&pkcs8).map(Some)
    }

    fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, PeerError> {
        let keypair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8)
            .map_err(|e| PeerError::Auth(format!("load device keypair: {e}")))?;
        Ok(Self::from_keypair(keypair))
    }

    fn from_keypair(keypair: ring::signature::Ed25519KeyPair) -> Self {
        let public_raw = keypair.public_key().as_ref().to_vec();
        Self {
            device_id: fingerprint_public_key(&public_raw),
            public_key_b64url: URL_SAFE_NO_PAD.encode(&public_raw),
            keypair,
        }
    }

    /// Test-only deterministic construction from a raw 32-byte seed.
    #[cfg(test)]
    fn from_seed(seed: &[u8; 32]) -> Self {
        let keypair = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed)
            .expect("32-byte Ed25519 seed");
        Self::from_keypair(keypair)
    }

    /// The device fingerprint: lowercase-hex SHA-256 of the raw public
    /// key. This is `connect.params.device.id` and the handle shown by
    /// `openclaw devices list` on the gateway host.
    pub(crate) fn device_id(&self) -> &str {
        &self.device_id
    }

    /// The wire public key: unpadded base64url of the raw 32 bytes.
    /// Production callers ride [`Self::connect_proof`]; this accessor
    /// serves the identity tests and the future ctl/dashboard surface
    /// that shows the operator what to expect in `openclaw devices`.
    #[allow(dead_code)]
    pub(crate) fn public_key_base64url(&self) -> &str {
        &self.public_key_b64url
    }

    /// Sign an already-built device-auth payload string: Ed25519 over
    /// the payload's UTF-8 bytes, unpadded-base64url output.
    pub(crate) fn sign_payload(&self, payload: &str) -> String {
        URL_SAFE_NO_PAD.encode(self.keypair.sign(payload.as_bytes()).as_ref())
    }

    /// Build the `connect.params.device` proof for one challenge.
    ///
    /// Reads `client_id`/`client_mode`/`platform`/`device_family` from
    /// the exact [`ConnectClient`] that will ride the same connect
    /// frame, and the signature credential from the frame's
    /// [`ConnectAuth`], so the signed facts cannot drift from the sent
    /// ones (the gateway rebuilds the payload from the frame and
    /// byte-compares). `role`/`scopes` must likewise be the frame's
    /// values, in the same order. Fails when the challenge nonce trims
    /// to empty — the reference client treats such a challenge as
    /// unusable rather than signing a blank nonce.
    pub(crate) fn connect_proof(
        &self,
        client: &ConnectClient,
        role: &str,
        scopes: &[String],
        auth: Option<&ConnectAuth>,
        challenge: &ConnectChallenge,
    ) -> Result<ConnectDevice, PeerError> {
        let nonce = challenge
            .nonce_trimmed()
            .ok_or_else(|| PeerError::Auth("gateway connect challenge missing nonce".into()))?;
        let payload = build_device_auth_payload_v3(&DeviceAuthFactsV3 {
            device_id: &self.device_id,
            client_id: &client.id,
            client_mode: &client.mode,
            role,
            scopes,
            signed_at_ms: challenge.ts,
            token: auth.and_then(ConnectAuth::signature_token),
            nonce,
            platform: Some(&client.platform),
            device_family: client.device_family.as_deref(),
        });
        Ok(ConnectDevice {
            id: self.device_id.clone(),
            public_key: self.public_key_b64url.clone(),
            signature: self.sign_payload(&payload),
            signed_at: challenge.ts,
            nonce: nonce.to_string(),
        })
    }
}

/// The facts bound into a v3 device-auth payload. Field-for-field
/// mirror of upstream `DeviceAuthPayloadV3Params`.
pub(crate) struct DeviceAuthFactsV3<'a> {
    pub device_id: &'a str,
    pub client_id: &'a str,
    pub client_mode: &'a str,
    pub role: &'a str,
    pub scopes: &'a [String],
    pub signed_at_ms: u64,
    /// `ConnectAuth::signature_token` of the same frame; `None` → `""`.
    pub token: Option<&'a str>,
    pub nonce: &'a str,
    pub platform: Option<&'a str>,
    pub device_family: Option<&'a str>,
}

/// Build the exact v3 payload string the gateway byte-compares (layout
/// documented in the module header; source:
/// `packages/gateway-client/src/device-auth.ts` `buildDeviceAuthPayloadV3`).
pub(crate) fn build_device_auth_payload_v3(facts: &DeviceAuthFactsV3<'_>) -> String {
    [
        PAYLOAD_V3_PREFIX,
        facts.device_id,
        facts.client_id,
        facts.client_mode,
        facts.role,
        &facts.scopes.join(","),
        &facts.signed_at_ms.to_string(),
        facts.token.unwrap_or(""),
        facts.nonce,
        &normalize_device_metadata(facts.platform),
        &normalize_device_metadata(facts.device_family),
    ]
    .join("|")
}

/// Upstream `normalizeDeviceMetadataForAuth`: absent → `""`, else trim;
/// empty after trim → `""`; else ASCII `A-Z` lowered (only `A-Z` — the
/// upstream regex is `/[A-Z]/g`, so non-ASCII stays untouched). Both
/// ends normalize identically as long as the values are ASCII — keep
/// `platform`/`deviceFamily` ASCII.
fn normalize_device_metadata(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect()
}

/// Lowercase-hex SHA-256 of the raw 32-byte public key — the device id.
fn fingerprint_public_key(public_key_raw: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, public_key_raw);
    hex_lower(digest.as_ref())
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<(), PeerError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            intendant_core::state_paths::create_private_dir_all(parent).map_err(PeerError::Io)?;
        }
    }
    let mut body = serde_json::to_vec_pretty(value).map_err(PeerError::Json)?;
    body.push(b'\n');
    intendant_core::state_paths::write_private_file(path, &body).map_err(PeerError::Io)
}

// ---------------------------------------------------------------------------
// Device token store
// ---------------------------------------------------------------------------

/// The persisted device token plus the contract it was granted under:
/// `hello-ok.auth.deviceToken` with the granted (not requested) role
/// and scopes, and the gateway URL it belongs to. Reconnects present
/// the token via `auth.deviceToken`; a scope/role widening beyond the
/// stored grant mints a new pairing request on the gateway, so the
/// stored scopes are what later connects should re-request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredDeviceToken {
    pub token: String,
    pub role: String,
    pub scopes: Vec<String>,
    /// The gateway this token was minted by (its WebSocket URL as
    /// configured). A token must never be replayed to another gateway.
    pub gateway_url: String,
    pub saved_at_ms: u64,
}

/// On-disk wrapper so the token file is versioned independently of the
/// in-memory shape.
#[derive(Serialize, Deserialize)]
struct PersistedDeviceToken {
    version: u32,
    #[serde(flatten)]
    token: StoredDeviceToken,
}

/// Load the stored device token; `Ok(None)` when absent. A corrupt or
/// future-versioned file is an error (fail closed — the transport then
/// falls back to bootstrap auth, which is visible, rather than
/// silently replaying a mangled token).
pub(crate) fn load_device_token(path: &Path) -> Result<Option<StoredDeviceToken>, PeerError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PeerError::Io(e)),
    };
    let persisted: PersistedDeviceToken =
        serde_json::from_slice(&bytes).map_err(PeerError::Json)?;
    if persisted.version != TOKEN_FILE_VERSION {
        return Err(PeerError::Auth(format!(
            "device token file {} has unsupported version {} (this build reads {})",
            path.display(),
            persisted.version,
            TOKEN_FILE_VERSION
        )));
    }
    Ok(Some(persisted.token))
}

/// Persist the device token (0600 on Unix), replacing any previous one.
pub(crate) fn save_device_token(path: &Path, token: &StoredDeviceToken) -> Result<(), PeerError> {
    write_private_json(
        path,
        &PersistedDeviceToken {
            version: TOKEN_FILE_VERSION,
            token: token.clone(),
        },
    )
}

/// Remove the stored device token. A missing file is already the
/// requested state. Use on `AUTH_DEVICE_TOKEN_MISMATCH`-class rejects
/// (the gateway rotated/revoked the token) before re-pairing.
pub(crate) fn clear_device_token(path: &Path) -> Result<(), PeerError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(PeerError::Io(e)),
    }
}
