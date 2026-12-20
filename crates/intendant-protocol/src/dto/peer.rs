//! Pure peer-federation wire DTOs (`AgentCard`, `PeerEvent`, `WebRtcSignal`,
//! `PeerSnapshot`, `PeerWitnessVantage`, and their nested serde types).

use intendant_core::peer_id::{PeerId, PeerKind};
use serde::{Deserialize, Serialize};

/// Re-export of the shared approval decision type. The canonical
/// definition lives in [`crate::approval`] — both peer and
/// `external_agent` consume it so the four-way vocabulary stays in
/// exactly one place.
pub use crate::approval::ApprovalDecision;

// ---------------------------------------------------------------------------
// Witness vantage
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerWitnessVantage {
    SameLan,
    Remote,
    #[default]
    Unknown,
}

// ---------------------------------------------------------------------------
// Agent Card
// ---------------------------------------------------------------------------

impl AgentCard {
    /// Construct an `AgentCard` for the local Intendant daemon from
    /// resolved runtime state. Centralizes the "this is me" assembly
    /// so `web_gateway::spawn_web_gateway` doesn't reinvent the
    /// shape of the card at its only call site.
    pub fn local_intendant(
        label: String,
        version: String,
        git_sha: Option<String>,
        transports: Vec<TransportSpec>,
        capabilities: Vec<Capability>,
        auth: AuthRequirements,
    ) -> Self {
        Self {
            id: PeerId::new(PeerKind::Intendant, &label),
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
    /// is supported and reachable.
    pub transports: Vec<TransportSpec>,

    /// What this peer can do. The federation coordinator routes work
    /// by matching required capabilities against this list.
    pub capabilities: Vec<Capability>,

    /// What this peer requires of inbound connections — wire-layer
    /// (TLS) plus optional application-layer (per-request token /
    /// signature).
    pub auth: AuthRequirements,

    /// Daemon-identity-signed binding of this daemon's current TLS leaf
    /// fingerprints (`access::identity_attestation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_attestation:
        Option<crate::access::identity_attestation::DaemonIdentityAttestation>,
}

/// One way to reach a peer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TransportSpec {
    /// Native Intendant↔Intendant WebSocket.
    IntendantWs {
        url: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relay: bool,
    },

    /// Linux Foundation Agent2Agent — JSON-RPC over HTTPS + SSE.
    #[serde(rename = "a2a")]
    A2A { url: String },

    /// MCP server (any transport variant).
    Mcp {
        url: String,
        transport: McpTransportKind,
    },

    /// Forward-compat fallback. Cannot be serialized.
    #[serde(other)]
    Unknown,
}

/// MCP wire transport variant — nested inside [`TransportSpec::Mcp`].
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

/// Capabilities advertised by a peer.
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
    /// WhatsApp, Telegram).
    MessageRelay,
    /// Named custom capability — string-tagged for explicit extensions.
    Custom(String),
    /// Forward-compat fallback. Cannot be serialized.
    #[serde(other)]
    Unknown,
}

impl Capability {
    /// Parse a `Capability` from a URL-friendly string.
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthRequirements {
    /// Wire-layer (TLS) requirement.
    pub transport: TransportAuth,
    /// Per-request (HTTP/WS) requirement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<ApplicationAuth>,
}

impl AuthRequirements {
    #[allow(dead_code)]
    pub fn none() -> Self {
        Self {
            transport: TransportAuth::None,
            application: None,
        }
    }

    #[allow(dead_code)]
    pub fn mutual_tls() -> Self {
        Self {
            transport: TransportAuth::MutualTls,
            application: None,
        }
    }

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
    /// mTLS — TLS handshake authenticates the peer via a client cert.
    MutualTls,
    /// Cert pinning — server cert must match one of the listed SHA-256 fingerprints.
    #[serde(rename = "pinned-mutual-tls")]
    PinnedMutualTls {
        server_cert_fingerprints: Vec<String>,
    },
    /// Forward-compat fallback. Cannot be serialized.
    #[serde(other)]
    Unknown,
}

/// Application-layer authentication requirement, satisfied per request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scheme", rename_all = "kebab-case")]
pub enum ApplicationAuth {
    /// Static bearer token in `Authorization: Bearer <token>` header.
    Bearer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotation_url: Option<String>,
    },
    /// Forward-compat fallback. Cannot be serialized.
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// Peer events & WebRTC signaling
// ---------------------------------------------------------------------------

/// One event from a peer.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PeerEvent {
    // ---- Connection lifecycle ----
    Connected {
        card: AgentCard,
    },
    Disconnected {
        reason: String,
    },
    StatusChanged {
        status: PeerStatus,
    },
    GrantAdvertised {
        profile: String,
        operations: Vec<String>,
    },
    PairingStateChanged {
        pending: Option<PeerPairingInfo>,
    },

    // ---- Activity stream ----
    ActivityStarted {
        id: ActivityId,
        kind: ActivityKind,
        label: String,
    },
    ActivityProgress {
        id: ActivityId,
        text: Option<String>,
    },
    ActivityCompleted {
        id: ActivityId,
        outcome: ActivityOutcome,
    },

    // ---- Conversation ----
    Message {
        id: MessageId,
        role: MessageRole,
        content: MessageContent,
        partial: bool,
    },

    // ---- Task delegation lifecycle ----
    TaskUpdate {
        task: TaskId,
        update: TaskUpdate,
    },
    TaskReceipt {
        delegation_id: String,
        task: TaskId,
    },

    // ---- Approval flow (federated) ----
    ApprovalRequested {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        request_id: String,
        decision: ApprovalDecision,
    },

    // ---- Capability state ----
    CapabilityEngaged {
        capability: Capability,
        detail: serde_json::Value,
    },
    CapabilityReleased {
        capability: Capability,
        reason: Option<String>,
    },

    // ---- Display availability ----
    DisplayReady {
        display: PeerDisplayInfo,
    },
    DisplayLost {
        display_id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    SharedView {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<crate::types::SharedViewRegion>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },

    // ---- Resource accounting ----
    Usage {
        snapshot: UsageSnapshot,
    },

    // ---- Session lifecycle ----
    SessionStarted {
        session: SessionInfo,
    },
    SessionUpdated {
        session: SessionInfo,
    },
    SessionEnded {
        session_id: String,
        reason: String,
    },

    // ---- Structured log line ----
    Log {
        level: LogLevel,
        source: String,
        message: String,
        ts: String,
    },

    // ---- Per-peer WebRTC signaling ----
    #[serde(rename = "webrtc_signal")]
    WebRtcSignal {
        display_id: u32,
        session_id: WebRtcSessionId,
        signal: WebRtcSignal,
    },
    PeerFileTransferSignal {
        session_id: WebRtcSessionId,
        signal: WebRtcSignal,
    },
    PeerDashboardControlSignal {
        session_id: WebRtcSessionId,
        signal: WebRtcSignal,
    },
}

/// Browser-generated UUID identifying one WebRTC session to one peer's
/// one display.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WebRtcSessionId(pub String);

impl WebRtcSessionId {
    #[allow(dead_code)]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for WebRtcSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One leg of a WebRTC signaling exchange.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebRtcSignal {
    Offer {
        sdp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        advertise_tcp_via_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_nonce: Option<String>,
        #[serde(default, flatten)]
        client_key: crate::access::client_key::ClientKeyOfferFields,
    },
    Answer {
        sdp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<serde_json::Value>,
    },
    IceCandidate {
        candidate_json: String,
    },
    Close,
    #[serde(other)]
    Unknown,
}

/// Operational status reported by a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerStatus {
    Idle,
    Working,
    NeedsApproval,
    Error,
    Unknown,
}

impl PeerStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::NeedsApproval => "needs_approval",
            Self::Error => "error",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "idle" => Self::Idle,
            "working" => Self::Working,
            "needs_approval" => Self::NeedsApproval,
            "error" => Self::Error,
            _ => Self::Unknown,
        }
    }
}

impl Serialize for PeerStatus {
    fn serialize<S>(&self, s: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PeerStatus {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = <String>::deserialize(d)?;
        Ok(Self::from_wire(&s))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActivityId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskId(pub String);

/// What kind of activity a peer is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    ModelTurn,
    ToolCall,
    SubAgent,
    DelegatedTask,
    Other,
    Unknown,
}

impl ActivityKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ModelTurn => "model_turn",
            Self::ToolCall => "tool_call",
            Self::SubAgent => "sub_agent",
            Self::DelegatedTask => "delegated_task",
            Self::Other => "other",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "model_turn" => Self::ModelTurn,
            "tool_call" => Self::ToolCall,
            "sub_agent" => Self::SubAgent,
            "delegated_task" => Self::DelegatedTask,
            "other" => Self::Other,
            _ => Self::Unknown,
        }
    }
}

impl Serialize for ActivityKind {
    fn serialize<S>(&self, s: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ActivityKind {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = <String>::deserialize(d)?;
        Ok(Self::from_wire(&s))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ActivityOutcome {
    Success,
    Failed {
        message: String,
    },
    Cancelled,
    Suspended {
        reason: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum TaskUpdate {
    Accepted,
    Progress {
        pct: Option<f32>,
        message: Option<String>,
    },
    Completed {
        result: serde_json::Value,
    },
    Failed {
        message: String,
    },
    Cancelled,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    System,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageContent {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Image {
        mime_type: String,
        base64: String,
    },
    Parts {
        parts: Vec<MessagePart>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePart {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        base64: String,
    },
    ToolCall {
        name: String,
        args: serde_json::Value,
    },
    ToolResult {
        name: String,
        result: serde_json::Value,
    },
    #[serde(other)]
    Unknown,
}

/// A message to send *to* a peer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeerMessage {
    pub session: Option<String>,
    pub role: MessageRole,
    pub content: MessageContent,
}

/// One available display on a federated peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerDisplayInfo {
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
}

/// The peer's live shared-view state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeerSharedViewInfo {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<crate::types::SharedViewRegion>,
}

/// A pending out-of-band enrollment approval gating this daemon's
/// connection to a peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPairingInfo {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub request_id: String,
    pub category: String,
    pub preview: String,
    pub auto_resolvable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cached: u64,
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model: Vec<ModelUsage>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub provider: String,
    pub model: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost_usd: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

/// One of a peer's sessions, as visible over the federation wire.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub label: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub relationship: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_used: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_approval: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<crate::types::SessionGoal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub published_prs: Vec<crate::types::SessionPublishedPr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vitals: Option<crate::types::SessionVitals>,
}

/// `PeerEvent` tagged with the originating `PeerId` and a per-peer
/// monotonic sequence number.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaggedPeerEvent {
    pub peer: PeerId,
    pub payload: PeerEvent,
    pub seq: u64,
}

// ---------------------------------------------------------------------------
// Connection state & Snapshot
// ---------------------------------------------------------------------------

/// Transport lifecycle state, owned by the per-peer actor task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnectionState {
    Initializing,
    Connecting,
    Connected,
    Reconnecting { attempt: u32 },
    Disconnecting,
    Disconnected,
}

/// Class of the transport candidate a live federation link is using.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerTransportClass {
    Direct,
    Relayed,
}

/// The transport candidate a live federation link is using.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerLinkInfo {
    pub url: String,
    pub transport_class: PeerTransportClass,
}

impl PeerLinkInfo {
    /// Derive link info from the connected candidate's spec.
    pub fn from_spec(spec: &TransportSpec) -> Option<Self> {
        let (url, transport_class) = match spec {
            TransportSpec::IntendantWs { url, relay } => (
                url.clone(),
                if *relay {
                    PeerTransportClass::Relayed
                } else {
                    PeerTransportClass::Direct
                },
            ),
            TransportSpec::A2A { url } => (url.clone(), PeerTransportClass::Direct),
            TransportSpec::Mcp { url, .. } => (url.clone(), PeerTransportClass::Direct),
            TransportSpec::Unknown => return None,
        };
        Some(Self {
            url,
            transport_class,
        })
    }
}

/// The federation grant the peer advertised for this daemon's identity
/// on the current connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGrantInfo {
    pub profile: String,
    pub operations: Vec<String>,
}

/// Serializable snapshot of one peer's externally-visible state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerSnapshot {
    pub id: String,
    pub label: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    pub connection_state: ConnectionState,
    pub status: PeerStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    pub capabilities: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_tcp_via_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SessionInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<PeerDisplayInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_view: Option<PeerSharedViewInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PeerLinkInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<PeerGrantInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PeerPairingInfo>,
}
