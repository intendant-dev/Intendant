//! Lean transport-neutral event vocabulary for peer federation — re-exported
//! from `intendant_protocol::dto::peer`.

pub use intendant_protocol::dto::peer::{
    ActivityId, ActivityKind, ActivityOutcome, ApprovalDecision, ApprovalRequest, LogLevel,
    MessageContent, MessageId, MessagePart, MessageRole, ModelUsage, PeerDisplayInfo, PeerEvent,
    PeerMessage, PeerPairingInfo, PeerSharedViewInfo, PeerStatus, SessionInfo, TaggedPeerEvent,
    TaskId, TaskUpdate, UsageSnapshot, WebRtcSessionId, WebRtcSignal,
};
