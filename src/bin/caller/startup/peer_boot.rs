//! Peer-federation startup: the advertised auth requirements and
//! URLs this daemon publishes, and peer-registry construction and
//! hydration from config.

use crate::access;
use crate::error::CallerError;
use crate::peer;
use crate::project::{self, Project};
use crate::CliFlags;
use std::path::{Path, PathBuf};

/// Build the [`peer::AuthRequirements`] this daemon advertises in
/// its own Agent Card from the project's `[server.auth]` config and
/// the access cert dir.
///
/// Resolution rules:
///
/// - `transport`:
///   - `advertised_transport = "none"` (default) → [`peer::TransportAuth::None`]
///   - `"mutual-tls"` → [`peer::TransportAuth::MutualTls`]
///   - `"pin-self-cert"` → read this daemon's own `server.crt` from
///     the access cert dir, compute its SHA-256 fingerprint, embed it
///     in [`peer::TransportAuth::PinnedMutualTls`]. Errors if no
///     cert is present (operator forgot to run `intendant access
///     setup`).
///   - any other value → config error
/// - `application`:
///   - `bearer_token = "..."` set → `Some(Bearer { hint, rotation_url: None })`
///     where `hint` documents where the token comes from so peers
///     can give operators a useful "configure me" message
///   - unset → `None`
///
/// Called once per spawn_web_gateway invocation, at daemon startup.
/// Errors propagate as `CallerError::Config` so the operator sees
/// a clean startup failure rather than a silent misconfigure.
pub(crate) fn build_local_advertised_auth(
    server_auth: &project::ServerAuthConfig,
    cert_dir: &std::path::Path,
) -> Result<peer::AuthRequirements, CallerError> {
    let transport = match server_auth.advertised_transport.as_str() {
        "none" => peer::TransportAuth::None,
        "mutual-tls" => peer::TransportAuth::MutualTls,
        "pin-self-cert" => {
            // `pin-self-cert` reads the local server cert produced by
            // `intendant access setup`. The cert store is per-user and is
            // consumed directly by native `--tls` / `--mtls`.
            let fp = access::certs::read_server_cert_fingerprint(cert_dir).ok_or_else(|| {
                CallerError::Config(format!(
                    "[server.auth] advertised_transport = \"pin-self-cert\" requires \
                     a local server cert at {}/server.crt — run `intendant access setup` \
                     first, or change advertised_transport to \"none\" / \"mutual-tls\"",
                    cert_dir.display()
                ))
            })?;
            peer::TransportAuth::PinnedMutualTls {
                server_cert_fingerprints: vec![fp],
            }
        }
        other => {
            return Err(CallerError::Config(format!(
                "[server.auth] advertised_transport = {other:?} is not a valid value \
                 (accepted: \"none\", \"mutual-tls\", \"pin-self-cert\")"
            )));
        }
    };
    let application = server_auth
        .bearer_token
        .as_ref()
        .map(|_| peer::ApplicationAuth::Bearer {
            hint: Some("[server.auth] bearer_token".to_string()),
            rotation_url: None,
        });
    Ok(peer::AuthRequirements {
        transport,
        application,
    })
}

/// Resolve the advertise-URL list passed to `spawn_web_gateway`,
/// applying CLI > config > auto-detect precedence.
///
/// - If `--advertise-url` was given (one or more times), the CLI list
///   wins entirely. The operator at the command line beats the
///   operator at the config file.
/// - Otherwise, if `[server.advertise]` in `intendant.toml` is non-
///   empty, that list is used.
/// - If both are empty, an empty `Vec` is returned, which signals
///   `spawn_web_gateway` to fall back to its single-URL auto-detection
///   from the listener's bind address (the historical behavior).
///
/// Returns owned `String`s so the caller can move the list directly
/// into `spawn_web_gateway` without an extra clone.
pub(crate) fn resolve_advertise_urls_from_flags_and_config(
    flags: &CliFlags,
    project: &Project,
) -> Vec<String> {
    if !flags.advertise_urls.is_empty() {
        flags.advertise_urls.clone()
    } else {
        project.config.server.advertise.clone()
    }
}

/// Build a peer registry for this daemon and hydrate it from the
/// `[[peer]]` sections in `intendant.toml`.
///
/// Spawns the durable log writer task (appending
/// `TaggedPeerEvent`s as JSONL to `<log_dir>/peers.jsonl`) and
/// creates a [`crate::peer::PeerRegistry`] wired to its sender.
/// Each config entry fires a background `add_peer` task so
/// slow/unreachable peers don't block daemon startup — the
/// registry's own reconnect state machine handles those
/// asynchronously once the card fetch returns.
///
/// The returned registry is cheaply cloneable (`Arc`-backed) and
/// gets passed into `spawn_web_gateway` so the `/api/peers`
/// handlers can inspect and mutate the same store. The log
/// writer's join handle is intentionally dropped — the writer
/// exits cleanly when all its senders go away (peer actors +
/// registry clones), and we don't currently have an explicit
/// daemon shutdown path that would await it.
pub(crate) fn build_and_hydrate_peer_registry(
    log_dir: &Path,
    peer_configs: &[project::PeerConfig],
) -> peer::PeerRegistry {
    let log_path = log_dir.join("peers.jsonl");
    let (log_tx, _log_handle) = peer::spawn_peer_log_writer(log_path);
    let registry = peer::PeerRegistry::new(log_tx);
    // Durable root for attestation anti-rollback floors (RC-B2, A4):
    // beside the peer credential dirs in the access store, resolved here
    // at the production edge (tests build their own registries and
    // inject temp dirs).
    registry.set_attestation_state_dir(
        crate::access::identity_attestation::default_high_water_dir(
            &access::backend::select_backend().cert_dir(),
        ),
    );
    for cfg in peer_configs {
        // Per-entry failures degrade to a startup diagnostic and skip
        // that one peer — a typo'd [[peer]] block must not take down
        // the daemon or the other peers.
        let kind = match classify_peer_config(cfg) {
            Ok(kind) => kind,
            Err(e) => {
                eprintln!(
                    "intendant: failed to register peer from intendant.toml \
                     ({}): {e}",
                    describe_peer_config(cfg)
                );
                continue;
            }
        };
        // One token-resolution path for every entry kind: inline
        // `bearer_token` (legacy) or the `_env` / `_file` secret
        // references, resolved once here at the production edge.
        let bearer_token = match resolve_peer_bearer_token(cfg, |name| std::env::var(name).ok()) {
            Ok(token) => token,
            Err(e) => {
                eprintln!(
                    "intendant: failed to register peer from intendant.toml \
                         ({}): {e}",
                    describe_peer_config(cfg)
                );
                continue;
            }
        };
        let registry_for_task = registry.clone();
        let label = cfg.label.clone();
        let certificate_witness_vantage = cfg.certificate_witness_vantage;
        match kind {
            PeerConfigKind::CardDriven { card_url } => {
                let via_urls = cfg.via_urls.clone();
                let pinned_fingerprints = cfg.pinned_fingerprints.clone();
                let identity_public_key = cfg.identity_public_key.clone();
                let browser_tcp_via_url = cfg.browser_tcp_via_url.clone();
                let explicit_client_identity = match peer_client_identity_from_config(cfg) {
                    Ok(identity) => identity,
                    Err(e) => {
                        eprintln!(
                            "intendant: failed to register peer from intendant.toml \
                             ({card_url}): {e}"
                        );
                        continue;
                    }
                };
                tokio::spawn(async move {
                    // via_urls, when non-empty, overrides the peer's self-advertised
                    // transports. pinned_fingerprints, when non-empty, replaces the
                    // card's auth.transport with
                    // PinnedMutualTls — operator distrusts the card's claim
                    // and pins against fingerprints they got out-of-band.
                    // browser_tcp_via_url, when set, overrides the dashboard's
                    // default `d.ws_url` fallback when opening WebRTC display
                    // — used when the browser and primary can't share the
                    // same URL (primary-side localhost tunnel, split
                    // browser/primary machines, etc.).
                    if let Err(e) = registry_for_task
                        .add_peer_full(
                            &card_url,
                            via_urls,
                            bearer_token,
                            pinned_fingerprints,
                            browser_tcp_via_url,
                            explicit_client_identity,
                            label,
                            certificate_witness_vantage,
                            identity_public_key,
                        )
                        .await
                    {
                        eprintln!(
                            "intendant: failed to register peer from intendant.toml \
                             ({card_url}): {e}"
                        );
                    }
                });
            }
        }
    }
    registry
}

/// The `[[peer]]` entry shape — see [`classify_peer_config`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PeerConfigKind {
    /// Fetch the peer's Agent Card from `card_url`.
    CardDriven { card_url: String },
}

/// Entry identifier for boot diagnostics: whichever address the entry
/// configured, so the operator can find the offending block.
fn describe_peer_config(cfg: &project::PeerConfig) -> String {
    cfg.card_url
        .clone()
        .or_else(|| cfg.label.clone())
        .unwrap_or_else(|| "<address-less [[peer]] entry>".to_string())
}

/// Validate one `[[peer]]` block and resolve its kind.
///
/// Boot-time (not parse-time) by design: an invalid entry degrades to
/// a clear per-peer startup diagnostic instead of failing the whole
/// config load.
pub(crate) fn classify_peer_config(
    cfg: &project::PeerConfig,
) -> Result<PeerConfigKind, CallerError> {
    let card_url = cfg
        .card_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| CallerError::Config("[[peer]] requires card_url".to_string()))?;
    Ok(PeerConfigKind::CardDriven {
        card_url: card_url.to_string(),
    })
}

/// Resolve the outbound bearer token for one `[[peer]]` entry from
/// exactly one of its three sources: inline `bearer_token` (legacy),
/// `bearer_token_env` (the name of an environment variable), or
/// `bearer_token_file` (a file whose trimmed contents are the token).
/// More than one source set is a config error; none set is
/// `Ok(None)`.
///
/// `env` is injected (production passes a `std::env::var` wrapper) so
/// tests stay hermetic — no process-global environment mutation.
pub(crate) fn resolve_peer_bearer_token(
    cfg: &project::PeerConfig,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, CallerError> {
    let sources = [
        cfg.bearer_token.is_some(),
        cfg.bearer_token_env.is_some(),
        cfg.bearer_token_file.is_some(),
    ]
    .iter()
    .filter(|set| **set)
    .count();
    if sources > 1 {
        return Err(CallerError::Config(format!(
            "[[peer]] ({}) sets more than one of bearer_token, bearer_token_env, \
             bearer_token_file — configure exactly one token source",
            describe_peer_config(cfg)
        )));
    }
    if let Some(token) = &cfg.bearer_token {
        return Ok(Some(token.clone()));
    }
    if let Some(name) = &cfg.bearer_token_env {
        let name = name.trim();
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            return Err(CallerError::Config(format!(
                "[[peer]] ({}) bearer_token_env {name:?} is not a valid environment \
                 variable name",
                describe_peer_config(cfg)
            )));
        }
        let value = env(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                CallerError::Config(format!(
                    "[[peer]] ({}) bearer_token_env names {name}, but that environment \
                     variable is unset or empty",
                    describe_peer_config(cfg)
                ))
            })?;
        return Ok(Some(value));
    }
    if let Some(path) = &cfg.bearer_token_file {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            CallerError::Config(format!(
                "[[peer]] ({}) bearer_token_file {path}: {e}",
                describe_peer_config(cfg)
            ))
        })?;
        let token = raw.trim();
        if token.is_empty() {
            return Err(CallerError::Config(format!(
                "[[peer]] ({}) bearer_token_file {path} is empty",
                describe_peer_config(cfg)
            )));
        }
        return Ok(Some(token.to_string()));
    }
    Ok(None)
}

pub(crate) fn peer_client_identity_from_config(
    cfg: &project::PeerConfig,
) -> Result<Option<peer::transport::tls_client::ClientIdentityPaths>, CallerError> {
    match (&cfg.client_cert, &cfg.client_key) {
        (Some(cert), Some(key)) => Ok(Some(peer::transport::tls_client::ClientIdentityPaths {
            cert_path: PathBuf::from(cert),
            key_path: PathBuf::from(key),
        })),
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(CallerError::Config(format!(
            "[[peer]] ({}) must set client_cert and client_key together",
            describe_peer_config(cfg)
        ))),
    }
}
