//! Agent Card — the canonical identity and capability descriptor for a peer.
//!
//! Served at `/.well-known/agent-card.json` by every Intendant daemon, and
//! fetched from non-Intendant peers via the same path (A2A-style discovery).
//! The card is the single source of truth for: who this peer is, what it
//! can do, how to reach it, and how to authenticate against it. Replaces
//! the host_label/version/git_sha fields of the gateway's `WebGatewayConfig`,
//! which now carries only voice runtime config.
//!
//! ## Forward-compat fallback variants
//!
//! Every wire-format enum in this module has an `Unknown` variant —
//! either marked `#[serde(other)]` for internally / adjacently tagged
//! enums, or handled through a custom `from_wire` helper for plain
//! unit enums that externally serialize to a bare string. Deserializing
//! a card that advertises a future transport, capability, or auth
//! scheme we don't recognize silently produces `Unknown` for that
//! position rather than failing the whole card parse — the registry
//! then filters `Unknown` out when picking a transport or auth method.
//!
//! Note that `#[serde(other)]` variants cannot be *serialized* (serde
//! rejects that at runtime). This is fine in practice because we never
//! round-trip cards that came from the wire: locally constructed cards
//! never contain `Unknown` variants, and wire-originated cards are
//! consumed, not re-emitted.

use crate::peer::id::PeerId;
use serde::{Deserialize, Serialize};

impl AgentCard {
    /// Construct an `AgentCard` for the local Intendant daemon from
    /// resolved runtime state. Centralizes the "this is me" assembly
    /// so `web_gateway::spawn_web_gateway` doesn't reinvent the
    /// shape of the card at its only call site.
    ///
    /// `label` should come from [`crate::access::resolve_host_label`],
    /// `version` from `env!("CARGO_PKG_VERSION")`, and `git_sha` from
    /// `env!("INTENDANT_GIT_SHA")` (wrapped in `Some` — it's a
    /// build-time constant in Intendant). `transports` is the list of
    /// addresses peers should try in preference order (highest-pref
    /// first); each will become a `TransportSpec` in the card. The
    /// list comes from `web_gateway::resolve_advertise_urls`, which
    /// merges operator overrides (`--advertise-url`, `[server.advertise]`)
    /// with the auto-detected listener URL. `capabilities` is the set
    /// of services this daemon actually exposes at runtime — compute
    /// it from feature flags and configured subsystems, not as a
    /// static maximum.
    ///
    /// Auth defaults to [`AuthRequirements::none`] (trust-the-network)
    /// unless the caller opts into a stricter combination; the LAN
    /// mTLS case is enforced by the native dashboard gateway when the
    /// operator enables `--mtls` / `[server.mtls]`.
    pub fn local_intendant(
        label: String,
        version: String,
        git_sha: Option<String>,
        transports: Vec<TransportSpec>,
        capabilities: Vec<Capability>,
        auth: AuthRequirements,
    ) -> Self {
        Self {
            id: PeerId::new(crate::peer::id::PeerKind::Intendant, &label),
            label,
            version,
            git_sha,
            transports,
            capabilities,
            auth,
            identity_attestation: None,
        }
    }
}

/// Identity + capability + transport descriptor for one peer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentCard {
    /// Stable opaque ID. The peer identifies itself with this in every
    /// event and request. `id.kind()` is the source of truth for the
    /// peer's daemon kind — there is no separate `kind` field on the
    /// card, by design (one source of truth).
    pub id: PeerId,

    /// Human-readable display name. May change without affecting `id`.
    pub label: String,

    /// Cargo package version (or equivalent) of the daemon binary.
    pub version: String,

    /// Short git commit SHA the binary was built from, if known.
    /// `None` for non-Intendant peers that don't expose build metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,

    /// One or more transports this peer can be reached on. Listed in
    /// preference order — the registry picks the first one whose type
    /// is supported and reachable. A peer may offer several (e.g. an
    /// Intendant daemon will expose its native WebSocket *and* an MCP
    /// server *and*, once shipped, an A2A endpoint, all in one card).
    /// Unknown transports deserialize as [`TransportSpec::Unknown`]
    /// so older builds can still pick a known transport from the list.
    pub transports: Vec<TransportSpec>,

    /// What this peer can do. The federation coordinator routes work
    /// by matching required capabilities against this list.
    pub capabilities: Vec<Capability>,

    /// What this peer requires of inbound connections — wire-layer
    /// (TLS) plus optional application-layer (per-request token /
    /// signature). Connecting peers consult this to decide what
    /// credentials to send.
    pub auth: AuthRequirements,

    /// Daemon-identity-signed binding of this daemon's current TLS leaf
    /// fingerprints (`access::identity_attestation`). Content-signed
    /// discovery data: dialers that persisted this daemon's identity key
    /// at pairing verify fleet-name/relayed candidates against it (the
    /// fetch transport is untrusted; the signature is the authority).
    /// Absent on pre-B2 daemons and on daemons without a loadable
    /// identity; grafted at serve time, so locally constructed cards
    /// leave it `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_attestation:
        Option<crate::access::identity_attestation::DaemonIdentityAttestation>,
}

/// One way to reach a peer.
///
/// Serde renames: `A2A` and `OpenClawWs` have explicit `#[serde(rename)]`
/// attributes because the default kebab-case conversion mangles them
/// (`a2-a` and `open-claw-ws`) — the canonical spellings are `a2a`
/// and `openclaw-ws`, matching how their respective ecosystems name
/// themselves. The `transport_spec_canonical_wire_strings` test is
/// the invariant guard.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TransportSpec {
    /// Native Intendant↔Intendant WebSocket. Carries the full `AppEvent`
    /// stream, mapped through the upcaster into `PeerEvent` variants.
    /// This is the highest-fidelity transport between Intendants.
    IntendantWs {
        url: String,
        /// True for the auto-appended fleet-name candidate a relay-mode
        /// daemon advertises (Track RC Stage B): the URL transits the
        /// Connect relay, so a link on this candidate classifies
        /// [`crate::peer::handle::PeerTransportClass::Relayed`] and the
        /// dashboard renders media/datachannel capability honestly.
        /// The card's constructor is the one place that sets it; old
        /// daemons ignore the field on the wire and dial the candidate
        /// as a plain URL.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relay: bool,
    },

    /// Linux Foundation Agent2Agent — JSON-RPC over HTTPS + SSE.
    /// The standardizing bet for cross-daemon-kind federation.
    #[serde(rename = "a2a")]
    A2A { url: String },

    /// MCP server (any transport variant). Used for peers that expose
    /// themselves as MCP servers — Hermes Agent's `hermes mcp serve`,
    /// Intendant's own MCP server, etc. Lossy compared to native or A2A
    /// because MCP is structurally vertical (agent→tool) rather than
    /// peer-symmetric, but covers a lot of ground cheaply.
    Mcp {
        url: String,
        transport: McpTransportKind,
    },

    /// OpenClaw Gateway WebSocket. Intendant connects as an `operator`
    /// (drive sessions) and/or a `node` (lend capabilities back to the
    /// gateway). One peer entry corresponds to one role; a daemon that
    /// wants both registers two peers with the same underlying URL.
    #[serde(rename = "openclaw-ws")]
    OpenClawWs { url: String, role: OpenClawRole },

    /// Forward-compat fallback. Unknown transport types on the wire
    /// deserialize to `Unknown` so the card still parses; the registry
    /// filters these out when picking a transport. Cannot be
    /// serialized — do not construct this variant from local code.
    #[serde(other)]
    Unknown,
}

/// MCP wire transport variant — nested inside [`TransportSpec::Mcp`].
///
/// Uses custom Serialize/Deserialize impls so unknown values fall
/// through to [`McpTransportKind::Unknown`] rather than failing the
/// parent transport parse. (Internally tagged enums can use
/// `#[serde(other)]`, but this one is externally tagged as a bare
/// string — no `tag = "..."` attribute — so the custom impls are the
/// idiomatic way to get forward-compat fallback here.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    Sse,
    StreamableHttp,
    /// Forward-compat fallback for MCP transport kinds we don't recognize.
    Unknown,
}

impl McpTransportKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Sse => "sse",
            Self::StreamableHttp => "streamable-http",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "stdio" => Self::Stdio,
            "sse" => Self::Sse,
            "streamable-http" => Self::StreamableHttp,
            _ => Self::Unknown,
        }
    }
}

impl Serialize for McpTransportKind {
    fn serialize<S>(&self, s: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for McpTransportKind {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = <String>::deserialize(d)?;
        Ok(Self::from_wire(&s))
    }
}

/// Role Intendant takes when connecting to an OpenClaw Gateway.
///
/// Custom Serialize/Deserialize for the same reason as
/// [`McpTransportKind`] — bare-string external form, no `#[serde(tag)]`,
/// so we hand-roll the fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenClawRole {
    /// Control-plane client — drive OpenClaw sessions, send chat,
    /// invoke nodes, resolve approvals.
    Operator,
    /// Capability host — OpenClaw routes `node.invoke` calls to us so
    /// we can offer screen, voice, computer-use back to the gateway.
    Node,
    /// Forward-compat fallback for OpenClaw roles we don't recognize.
    Unknown,
}

impl OpenClawRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Node => "node",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "operator" => Self::Operator,
            "node" => Self::Node,
            _ => Self::Unknown,
        }
    }
}

impl Serialize for OpenClawRole {
    fn serialize<S>(&self, s: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for OpenClawRole {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = <String>::deserialize(d)?;
        Ok(Self::from_wire(&s))
    }
}

/// Capabilities advertised by a peer. The coordinator routes work by
/// matching required capabilities against this list.
///
/// Note the two escape hatches: `Custom(String)` is for *named*
/// capabilities the peer wants to advertise explicitly (e.g. a
/// `"vortex-audio"` capability specific to Intendant's audio stack).
/// `Unknown` is for capability kinds the peer sends that we don't
/// recognize at all — forward-compat catch that keeps the card
/// parseable when a new known-name capability lands in a future version.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "kebab-case")]
pub enum Capability {
    /// Has a graphical display the peer can show / control / share.
    Display,
    /// Has a live voice / audio session.
    Voice,
    /// Can place phone calls (e.g. Intendant's phone-call skill).
    Phone,
    /// Has computer-use (screen + keyboard + mouse) on its own host.
    ComputerUse,
    /// Has display / session recording.
    Recording,
    /// Accepts task delegation from peers (implements `PeerDelegator`).
    TaskDelegation,
    /// Forwards messages to / from external channels (chat, sms, email,
    /// WhatsApp, Telegram). The OpenClaw category, basically.
    MessageRelay,
    /// Named custom capability — string-tagged for explicit extensions.
    Custom(String),
    /// Forward-compat fallback for capability kinds we don't recognize
    /// at all. Distinct from `Custom` — `Custom` is a peer explicitly
    /// saying "here's a named extension"; `Unknown` is us saying "this
    /// peer advertised something the parser doesn't know yet." Cannot
    /// be serialized.
    #[serde(other)]
    Unknown,
}

impl Capability {
    /// Parse a `Capability` from a URL-friendly string.
    ///
    /// Accepts the kebab-case kind names that match the JSON wire
    /// format (`"display"`, `"computer-use"`, `"task-delegation"`,
    /// etc.) plus a `"custom:<name>"` form for the `Custom` variant.
    /// Returns `None` for unrecognized values so callers can return
    /// a clean 400 instead of silently routing through `Unknown`
    /// (which would never match any real peer's advertised list).
    ///
    /// Used by the `/api/peers/eligible?capability=...` and
    /// `/api/coordinator/route` endpoints to keep the URL/JSON
    /// surface free of nested object syntax.
    pub fn from_query_string(s: &str) -> Option<Self> {
        if let Some(rest) = s.strip_prefix("custom:") {
            if rest.is_empty() {
                return None;
            }
            return Some(Self::Custom(rest.to_string()));
        }
        match s {
            "display" => Some(Self::Display),
            "voice" => Some(Self::Voice),
            "phone" => Some(Self::Phone),
            "computer-use" => Some(Self::ComputerUse),
            "recording" => Some(Self::Recording),
            "task-delegation" => Some(Self::TaskDelegation),
            "message-relay" => Some(Self::MessageRelay),
            _ => None,
        }
    }
}

/// What a peer requires of inbound connections.
///
/// Layered: a [`TransportAuth`] requirement at the wire layer (TLS-
/// level, satisfied during handshake) plus an optional
/// [`ApplicationAuth`] requirement at the request layer (HTTP/WS-
/// level, satisfied per request). Defense in depth — a WAN-exposed
/// daemon should typically advertise both, so a TLS compromise
/// alone doesn't grant access. For trusted-LAN federation, `transport
/// = MutualTls` with no application requirement is fine; for fully
/// trusted networks (loopback, tailnet, hypervisor-private) `none()`
/// is the right default.
///
/// Construct via the [`AuthRequirements::none`], [`AuthRequirements::mutual_tls`],
/// [`AuthRequirements::bearer`], [`AuthRequirements::mutual_tls_and_bearer`]
/// helpers in the common cases — direct field access is for the
/// less common combinations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthRequirements {
    /// Wire-layer (TLS) requirement. Verified during the connection
    /// handshake before any HTTP/WS frames flow.
    pub transport: TransportAuth,
    /// Per-request (HTTP/WS) requirement. Verified by the gateway
    /// after the connection is established, before serving each
    /// request. `None` means "no application-layer auth, transport
    /// is sufficient."
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<ApplicationAuth>,
}

impl AuthRequirements {
    /// No auth at any layer. Trust the network (loopback, tailnet,
    /// trusted LAN behind a firewall). Default for phase-1
    /// federation between Intendants on a trusted LAN.
    #[allow(dead_code)]
    pub fn none() -> Self {
        Self {
            transport: TransportAuth::None,
            application: None,
        }
    }

    /// mTLS-only — TLS handshake authenticates the peer via a client
    /// cert. No application-layer requirement. Right for trusted-LAN
    /// federation behind native `--mtls`. Inadequate alone for WAN exposure; pair with
    /// [`AuthRequirements::mutual_tls_and_bearer`] for that.
    #[allow(dead_code)]
    pub fn mutual_tls() -> Self {
        Self {
            transport: TransportAuth::MutualTls,
            application: None,
        }
    }

    /// Application-layer bearer token only, no transport
    /// requirement. Use over already-secured transports like a
    /// Tailscale tailnet (where the WireGuard layer authenticates
    /// peers and bearer adds a per-app secret on top).
    #[allow(dead_code)]
    pub fn bearer(hint: Option<String>) -> Self {
        Self {
            transport: TransportAuth::None,
            application: Some(ApplicationAuth::Bearer {
                hint,
                rotation_url: None,
            }),
        }
    }

    /// Defense-in-depth combo for WAN exposure: mTLS at the wire
    /// layer plus bearer-per-request at the application layer. Even
    /// if one CVE breaks TLS verification, requests still need a
    /// valid bearer to reach the daemon's handler.
    #[allow(dead_code)]
    pub fn mutual_tls_and_bearer(hint: Option<String>) -> Self {
        Self {
            transport: TransportAuth::MutualTls,
            application: Some(ApplicationAuth::Bearer {
                hint,
                rotation_url: None,
            }),
        }
    }
}

/// Wire-layer authentication requirement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scheme", rename_all = "kebab-case")]
pub enum TransportAuth {
    /// Trust the wire (loopback, tailnet, mTLS-terminated proxy).
    None,
    /// mTLS — TLS handshake authenticates the peer via a client
    /// cert signed by a CA both sides trust. Reuses the
    /// `intendant access` CA infrastructure when both peers are
    /// Intendants on the same LAN.
    MutualTls,
    /// Cert pinning — the connecting peer requires the server cert
    /// to match one of the listed SHA-256 fingerprints exactly,
    /// regardless of whether a CA in the system trust store also
    /// signed it. Defense in depth on top of (or instead of) mTLS:
    /// even if the CA is compromised or a wildcard cert leaks,
    /// attacker still can't pose as a specific pinned peer.
    ///
    /// `server_cert_fingerprints` is a list of SHA-256 fingerprints
    /// in lowercase hex (with optional `:` separators stripped before
    /// comparison — both `aabbcc...` and `aa:bb:cc:...` are
    /// accepted). The presented end-entity cert's DER is hashed and
    /// matched against every entry; a single hit accepts.
    ///
    /// Enforced via a custom `rustls::ServerCertVerifier` plumbed
    /// into both the WebSocket connect path and the agent-card HTTP
    /// fetch. See `peer::transport::pinning` for the verifier impl.
    #[serde(rename = "pinned-mutual-tls")]
    PinnedMutualTls {
        /// SHA-256 fingerprints of acceptable server certs (lowercase
        /// hex, optional `:` separators). Empty list rejects every
        /// connection — operator must supply at least one fingerprint.
        server_cert_fingerprints: Vec<String>,
    },
    /// Forward-compat fallback for transport schemes the parser
    /// doesn't recognize. Cards still parse; the registry rejects
    /// connection attempts against `Unknown` auth at connect time
    /// with a clear error. Cannot be serialized.
    #[serde(other)]
    Unknown,
}

/// Application-layer authentication requirement, satisfied per
/// request rather than per connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scheme", rename_all = "kebab-case")]
pub enum ApplicationAuth {
    /// Static bearer token in `Authorization: Bearer <token>` header.
    /// `hint` is an optional human-readable credential reference
    /// (`"intendant.toml [peer.foo] bearer_token"`, `"env:..."`,
    /// etc.) so the registry can locate the actual secret without
    /// leaking it into the card. `rotation_url` is reserved for
    /// future automatic token rotation — clients fetch a new token
    /// from this URL before the current one expires; unused in
    /// this slice but the field is in place so adding rotation
    /// later is non-breaking.
    Bearer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotation_url: Option<String>,
    },
    /// Device keypair challenge/response, OpenClaw-style. The
    /// `nonce_url` is where the challenge is fetched; clients sign
    /// it with a per-device key registered via a pairing flow.
    /// Defined for forward-compat with OpenClaw integration; not
    /// implemented in this slice.
    DeviceKeypair { nonce_url: String },
    /// Forward-compat fallback. Cards still parse; the registry
    /// rejects connection attempts against `Unknown` auth at
    /// connect time with a clear error. Cannot be serialized.
    #[serde(other)]
    Unknown,
}
