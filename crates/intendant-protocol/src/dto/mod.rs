//! Pure wire/config DTOs shared between `intendant-protocol` and the controller
//! binary (`src/bin/caller/`).

pub mod agenda;
pub mod browser;
pub mod external_agent;
pub mod memory;
pub mod misc;
pub mod peer;

pub use agenda::*;
pub use browser::*;
pub use external_agent::*;
pub use memory::*;
pub use misc::*;
pub use peer::{
    ActivityId, ActivityKind, ActivityOutcome, AgentCard, ApplicationAuth, ApprovalRequest,
    AuthRequirements, Capability, ConnectionState, McpTransportKind, MessageContent, MessageId,
    MessagePart, MessageRole, ModelUsage, PeerDisplayInfo, PeerEvent, PeerGrantInfo, PeerLinkInfo,
    PeerMessage, PeerPairingInfo, PeerSharedViewInfo, PeerSnapshot, PeerStatus, PeerTransportClass,
    PeerWitnessVantage, SessionInfo, TaggedPeerEvent, TaskId, TaskUpdate, TransportAuth,
    TransportSpec, WebRtcSessionId, WebRtcSignal,
};
pub use presence_core::PresenceConfig;
