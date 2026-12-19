//! Pure-Rust app state for the web dashboard.
//!
//! All event routing, log filtering, usage tracking, cost calculation,
//! and status bar state live here. Methods return `Vec<UiCommand>` which
//! the thin JS layer executes as DOM updates.

use serde::{Deserialize, Serialize};

fn is_false(value: &bool) -> bool {
    !*value
}

// ── UiCommand ──────────────────────────────────────────────────────

/// Commands sent from WASM to JS for DOM updates.
/// Batched as `Vec<UiCommand>` and serialized as a JSON array.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum UiCommand {
    AddLogEntry {
        ts: String,
        level: String,
        source: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
        /// The backend transcript line the row rides on (Claude Code
        /// envelope `uuid`) — the anchor-chip fork affordance keys on it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_uuid: Option<String>,
        #[serde(default)]
        collapsible: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_turn_index: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_turn_revision: Option<u32>,
        #[serde(default, skip_serializing_if = "is_false")]
        superseded: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replacement_for_user_turn_index: Option<u32>,
        /// Base64-encoded images (screenshots) associated with this entry.
        /// Sent separately from content so JS can lazy-load them on expand.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
    },
    MarkActivityContextRewind {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        user_turn_index: u32,
        turns_removed: u32,
    },
    ClearLogs,
    AddTurnSeparator {
        turn: u64,
    },
    UpdateStatusBar {
        #[serde(skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        budget_pct: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        autonomy: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        external_agent: Option<String>,
    },
    SetPhase {
        phase: String,
    },
    ShowApproval {
        id: u64,
        command: String,
        category: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    HideApproval,
    /// Structured user question: JS renders the option buttons and free-text
    /// input, and answers with `{action: "answer_question", id, answers}`.
    /// `questions` is the raw `UserQuestion[]` JSON from the wire event.
    /// `expires_at_ms`/`held` mirror the wire event's countdown state
    /// (absent on lanes that don't know it — JS treats "no info" as
    /// keep-current for an already-shown id).
    ShowUserQuestion {
        id: u64,
        questions: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at_ms: Option<u64>,
        #[serde(default)]
        held: bool,
    },
    ShowHumanInput {
        question: String,
    },
    HideHumanInput,
    HideAllPanels,
    UpdateUsage {
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        main_json: Option<String>,
        presence_json: Option<String>,
        live_json: Option<String>,
        cost_json: Option<String>,
        history_json: Option<String>,
    },
    AddDisplay {
        display_id: u64,
        #[serde(default)]
        width: u64,
        #[serde(default)]
        height: u64,
    },
    AddRecording {
        stream_name: String,
    },
    RemoveRecording {
        stream_name: String,
    },
    DeleteRecording {
        stream_name: String,
    },
    RecordingError {
        stream_name: String,
        message: String,
    },
    SessionStarted {
        session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        task: Option<String>,
    },
    SessionAttached {
        session_id: String,
        source: String,
    },
    SessionEnded {
        session_id: String,
        reason: String,
        /// Structured failure class ("unfueled" → the dashboard offers an
        /// Add-API-keys action). Absent for normal ends.
        #[serde(skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
    },
    DebugScreenReady {
        display_id: u64,
    },
    DebugScreenTornDown,
    ShowBadge {
        tab: String,
        text: String,
    },
    HideBadge {
        tab: String,
    },
    /// Write raw base64 ANSI data to the terminal.
    TermData {
        base64: String,
    },
    SetConnected {
        connected: bool,
    },
    FileChanged {
        path: String,
        kind: String,
        lines_added: u64,
        lines_removed: u64,
    },
    /// A user-uploaded file was committed to the session's upload store
    /// (via `POST /api/upload`). The dashboard adds it to the "pending
    /// attachments" panel under the task input.
    UploadReady {
        descriptor: serde_json::Value,
    },
    /// An upload was removed from the store (by this or another browser).
    UploadDeleted {
        id: String,
    },
    /// A peer was added to the registry. `peer` is the
    /// `PeerSnapshot` JSON unchanged from the wire — JS treats it
    /// the same shape as a `/api/peers` list entry.
    PeerAdded {
        peer: serde_json::Value,
    },
    /// A peer was removed from the registry. JS drops the matching
    /// row from the daemons list.
    PeerRemoved {
        id: String,
    },
    /// A peer's connection state, status, or card changed. `peer`
    /// is the fresh `PeerSnapshot` JSON; JS replaces the matching
    /// row in-place.
    PeerStateChanged {
        peer: serde_json::Value,
    },
    /// A log line emitted by a federated peer's PeerEvent stream.
    /// Same shape as AddLogEntry but `host_id`-tagged so JS routes it
    /// to the per-peer log surface instead of the local stream.
    /// Replaces the secondary AppState's per-host `add_log_entry +
    /// JS-side host_id mutation` pattern with a typed first-class field.
    PeerLog {
        host_id: String,
        ts: String,
        level: String,
        source: String,
        content: String,
    },
    /// A peer reported a usage snapshot. The `snapshot` is the
    /// PeerEvent::Usage payload JSON unchanged — JS treats it the
    /// same shape it gets from /api/peers usage queries (token counts,
    /// cost, optional per-model breakdown). Cached + conditionally
    /// rendered into the Stats host picker.
    PeerUsage {
        host_id: String,
        snapshot: serde_json::Value,
    },
    /// A peer is asking for approval. JS adds it to the per-peer
    /// pending-approvals list rendered in the Daemons row's controls
    /// panel. Replaces slice 4's secondary `show_approval` interception.
    PeerApprovalRequested {
        host_id: String,
        id: String,
        command: String,
        category: String,
        /// The peer-side session the approval belongs to. Additive
        /// (RC-C2): absent from peers predating the fold's session
        /// attribution — JS attributes those to the peer daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// A peer's approval got resolved (locally by us via
    /// /api/peers/{id}/approval, by the peer's own auto-approval, or
    /// by another dashboard session). JS drops the matching pending
    /// entry. Replaces slice 4's raw `approval_resolved` tap.
    PeerApprovalResolved {
        host_id: String,
        id: String,
    },
    /// One of a peer's sessions was announced or its folded snapshot
    /// changed. The `session` payload is the wire `SessionInfo` JSON
    /// unchanged (session_id, label, phase, source, parent, goal,
    /// vitals, …) — JS upserts it into the peer row's session list by
    /// `session.session_id` and refreshes the Station scene. Both
    /// `session_started` and `session_updated` land here: each carries
    /// the full current snapshot, so folding is idempotent.
    PeerSessionUpdated {
        host_id: String,
        session: serde_json::Value,
    },
    /// One of a peer's sessions ended; JS drops it from the peer row's
    /// session list.
    PeerSessionEnded {
        host_id: String,
        session_id: String,
    },
    /// A display became available (or changed geometry) on a federated
    /// peer. Change-only stream folded daemon-side from the peer's
    /// `display_ready` / `display_resize` wire events; JS upserts it
    /// into the peer row's `displays` list by `display_id` (mirror of
    /// `PeerSessionUpdated`) and refreshes the Station peer chips.
    PeerDisplayReady {
        host_id: String,
        display_id: u32,
        width: u32,
        height: u32,
    },
    /// A federated peer's display stopped being available (capture
    /// lost, or the peer's user revoked their grant); JS drops it from
    /// the peer row's `displays` list.
    PeerDisplayRemoved {
        host_id: String,
        display_id: u32,
    },
    /// One leg of a federation-driven WebRTC signaling exchange
    /// arriving from a peer. JS feeds the `signal` payload to the
    /// matching per-peer `RTCPeerConnection` keyed by
    /// `(host_id, display_id, session_id)`:
    ///
    /// - `Answer` → `pc.setRemoteDescription({type:"answer", sdp})`
    /// - `IceCandidate` → `pc.addIceCandidate(JSON.parse(candidate_json))`
    /// - other / unknown → ignored (forward-compat)
    ///
    /// The `signal` field is the raw `PeerEvent::WebRtcSignal::signal`
    /// JSON value forwarded verbatim — JS dispatches on `signal.kind`
    /// directly so newer signal kinds added to the wire don't require
    /// a coordinated WASM rebuild on the dashboard side.
    ///
    /// Explicit `rename`: serde's `rename_all = "snake_case"` mangles
    /// `WebRtc` to `web_rtc`, producing `peer_web_rtc_signal` on the
    /// wire — but JS dispatches on `case 'peer_webrtc_signal'` (and
    /// every primer / doc reference uses the unbroken `webrtc`
    /// spelling, matching the W3C name). Without this rename the
    /// answer SDP arrives at the WS layer, gets translated to a
    /// well-formed UiCommand, and then silently misses the JS switch
    /// — no error, just a dead pipeline. The
    /// `peer_webrtc_signal_wire_name` test below is the invariant
    /// guard. Same hazard the wire-format policy in
    /// `src/bin/caller/peer/mod.rs` calls out for `A2A`/`OpenClaw`/etc.
    #[serde(rename = "peer_webrtc_signal")]
    PeerWebRtcSignal {
        host_id: String,
        display_id: u32,
        session_id: String,
        signal: serde_json::Value,
    },
    /// One leg of a direct peer file-transfer WebRTC signaling exchange.
    /// Unlike display WebRTC, this is daemon-scoped rather than display-scoped,
    /// so JS routes by `(host_id, session_id)`.
    #[serde(rename = "peer_file_transfer_signal")]
    PeerFileTransferSignal {
        host_id: String,
        session_id: String,
        signal: serde_json::Value,
    },
    /// One leg of the shared browser-to-peer dashboard-control WebRTC
    /// exchange. Same daemon-scoped routing shape as file transfer; the
    /// JS connection uses the resulting DataChannel for peer session
    /// loading, stats, file bytes, terminal frames, and future dashboard
    /// RPC.
    #[serde(rename = "peer_dashboard_control_signal")]
    PeerDashboardControlSignal {
        host_id: String,
        session_id: String,
        signal: serde_json::Value,
    },
    /// A Codex thread action (/compact, /fork, /undo, /review, /init,
    /// /memory-reset, /new) finished. `success` + `message` drive a
    /// dashboard toast and the Activity log entry.
    CodexThreadActionResult {
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        action: String,
        success: bool,
        message: String,
    },
    /// A generic session rename finished after being persisted by the daemon.
    SessionRenameResult {
        session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        success: bool,
        message: String,
    },
    /// Codex runtime config changed. Fields not included were not changed.
    /// The `_cleared` booleans distinguish "no change" (field None, bool
    /// false) from "override removed" (field None, bool true) so the
    /// Control sub-tab can zero the corresponding input.
    CodexConfigChanged {
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        managed_command: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        managed_command_cleared: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        sandbox: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        approval_policy: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        model_cleared: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reasoning_effort_cleared: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        service_tier: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        service_tier_cleared: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        web_search: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        network_access: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        writable_roots: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        managed_context: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context_archive: Option<String>,
    },
    /// Claude Code runtime config changed. Mirror of `CodexConfigChanged`
    /// for the Activity → Control sub-tab.
    ClaudeConfigChanged {
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        model_cleared: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        allowed_tools: Option<Vec<String>>,
    },
    /// Kimi Code runtime config changed.
    KimiConfigChanged {
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        model_cleared: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        thinking_cleared: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        plan_mode: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        swarm_mode: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        allowed_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allowed_tools_cleared: bool,
    },
    /// Session history changed (snapshot_created / rolled_back / redone /
    /// history_pruned). The JS layer re-fetches `/api/session/current/history`
    /// and re-renders the Timeline UI in the Changes sub-tab.
    HistoryChanged,
    /// Status update for an in-flight mid-turn steer. Emitted when the
    /// browser sends a steer (pending), when the backend reports it
    /// accepted, queued, delivered, or cancelled. The JS layer
    /// maintains an "in-flight steers" strip above the activity log and
    /// updates the row keyed by `id`. `status` is one of
    /// `"pending"` | `"accepted"` | `"queued"` | `"delivered"` | `"cancelled"`.
    SteerStatusUpdate {
        id: String,
        text: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

// ── File change tracking ──────────────────────────────────────────

/// Tracks a single file change for the Changes sub-tab.
#[derive(Debug, Clone)]
pub struct FileChangeEntry {
    pub kind: String,
    pub lines_added: u64,
    pub lines_removed: u64,
}

// ── Steer tracking ────────────────────────────────────────────────

/// Delivery state for an in-flight mid-turn steer message.
#[derive(Debug, Clone, PartialEq)]
pub enum SteerStatus {
    /// Sent by the browser, awaiting backend acknowledgement.
    Pending,
    /// Backend/runtime accepted the steer. The model may not see it until the
    /// backend reaches a checkpoint.
    Accepted,
    /// Backend acknowledged but can't deliver mid-turn — message
    /// is queued and will be delivered at the next turn boundary.
    Queued,
    /// Agent actually received the message (mid-turn or on boundary).
    Delivered,
    /// User/admin explicitly cleared Intendant's pending steer state.
    Cancelled,
}

/// A mid-turn steer message awaiting or undergoing delivery.
/// Keyed in `AppState::queued_steers` by the client-generated id.
#[derive(Debug, Clone)]
pub struct QueuedSteer {
    pub text: String,
    pub status: SteerStatus,
    /// Backend-supplied reason for queuing (e.g. "agent does not
    /// support mid-turn steering"). Filled in when SteerQueued arrives.
    pub reason: Option<String>,
}

// ── Pricing ────────────────────────────────────────────────────────

/// Per-token pricing in USD.
#[derive(Debug, Clone, Copy)]
pub struct ModelPricing {
    pub input: f64,
    pub cache_write: f64,
    pub cached: f64,
    pub output: f64,
}

/// Static pricing table. Searched by exact match then longest version-prefix match.
const PRICING_TABLE: &[(&str, ModelPricing)] = &[
    // OpenAI
    (
        "gpt-5.6",
        ModelPricing {
            input: 5.0e-6,
            cache_write: 6.25e-6,
            cached: 0.5e-6,
            output: 30.0e-6,
        },
    ),
    (
        "gpt-5.6-sol",
        ModelPricing {
            input: 5.0e-6,
            cache_write: 6.25e-6,
            cached: 0.5e-6,
            output: 30.0e-6,
        },
    ),
    (
        "gpt-5.6-terra",
        ModelPricing {
            input: 2.5e-6,
            cache_write: 3.125e-6,
            cached: 0.25e-6,
            output: 15.0e-6,
        },
    ),
    (
        "gpt-5.6-luna",
        ModelPricing {
            input: 1.0e-6,
            cache_write: 1.25e-6,
            cached: 0.1e-6,
            output: 6.0e-6,
        },
    ),
    (
        "gpt-5.5",
        ModelPricing {
            input: 5.0e-6,
            cache_write: 5.0e-6,
            cached: 0.5e-6,
            output: 30.0e-6,
        },
    ),
    (
        "gpt-5.4",
        ModelPricing {
            input: 2.5e-6,
            cache_write: 2.5e-6,
            cached: 0.25e-6,
            output: 15.0e-6,
        },
    ),
    (
        "gpt-5.4-mini",
        ModelPricing {
            input: 0.75e-6,
            cache_write: 0.75e-6,
            cached: 0.075e-6,
            output: 4.5e-6,
        },
    ),
    (
        "gpt-5.4-nano",
        ModelPricing {
            input: 0.2e-6,
            cache_write: 0.2e-6,
            cached: 0.02e-6,
            output: 1.25e-6,
        },
    ),
    (
        "gpt-5.2",
        ModelPricing {
            input: 1.75e-6,
            cache_write: 1.75e-6,
            cached: 0.175e-6,
            output: 14.0e-6,
        },
    ),
    (
        "gpt-5.2-codex",
        ModelPricing {
            input: 1.75e-6,
            cache_write: 1.75e-6,
            cached: 0.175e-6,
            output: 14.0e-6,
        },
    ),
    (
        "gpt-5.3-codex",
        ModelPricing {
            input: 1.75e-6,
            cache_write: 1.75e-6,
            cached: 0.175e-6,
            output: 14.0e-6,
        },
    ),
    (
        "gpt-5",
        ModelPricing {
            input: 1.25e-6,
            cache_write: 1.25e-6,
            cached: 0.125e-6,
            output: 10.0e-6,
        },
    ),
    (
        "gpt-5-mini",
        ModelPricing {
            input: 0.25e-6,
            cache_write: 0.25e-6,
            cached: 0.025e-6,
            output: 2.0e-6,
        },
    ),
    (
        "gpt-4.1",
        ModelPricing {
            input: 2.0e-6,
            cache_write: 2.0e-6,
            cached: 0.5e-6,
            output: 8.0e-6,
        },
    ),
    (
        "gpt-4.1-mini",
        ModelPricing {
            input: 0.4e-6,
            cache_write: 0.4e-6,
            cached: 0.1e-6,
            output: 1.6e-6,
        },
    ),
    (
        "gpt-4.1-nano",
        ModelPricing {
            input: 0.1e-6,
            cache_write: 0.1e-6,
            cached: 0.025e-6,
            output: 0.4e-6,
        },
    ),
    (
        "o3",
        ModelPricing {
            input: 2.0e-6,
            cache_write: 2.0e-6,
            cached: 1.0e-6,
            output: 8.0e-6,
        },
    ),
    (
        "o3-pro",
        ModelPricing {
            input: 150.0e-6,
            cache_write: 150.0e-6,
            cached: 75.0e-6,
            output: 600.0e-6,
        },
    ),
    (
        "o4-mini",
        ModelPricing {
            input: 1.1e-6,
            cache_write: 1.1e-6,
            cached: 0.55e-6,
            output: 4.4e-6,
        },
    ),
    // Anthropic
    (
        "claude-opus-4-8",
        ModelPricing {
            input: 5.0e-6,
            cache_write: 6.25e-6,
            cached: 0.5e-6,
            output: 25.0e-6,
        },
    ),
    (
        "claude-fable-5",
        ModelPricing {
            input: 10.0e-6,
            cache_write: 12.5e-6,
            cached: 1.0e-6,
            output: 50.0e-6,
        },
    ),
    (
        "claude-opus-4-6",
        ModelPricing {
            input: 5.0e-6,
            cache_write: 6.25e-6,
            cached: 0.5e-6,
            output: 25.0e-6,
        },
    ),
    (
        "claude-opus-4-7",
        ModelPricing {
            input: 5.0e-6,
            cache_write: 6.25e-6,
            cached: 0.5e-6,
            output: 25.0e-6,
        },
    ),
    (
        "claude-sonnet-4-6",
        ModelPricing {
            input: 3.0e-6,
            cache_write: 3.75e-6,
            cached: 0.3e-6,
            output: 15.0e-6,
        },
    ),
    (
        "claude-sonnet-4-5-20250929",
        ModelPricing {
            input: 3.0e-6,
            cache_write: 3.75e-6,
            cached: 0.3e-6,
            output: 15.0e-6,
        },
    ),
    (
        "claude-opus-4-5-20250929",
        ModelPricing {
            input: 5.0e-6,
            cache_write: 6.25e-6,
            cached: 0.5e-6,
            output: 25.0e-6,
        },
    ),
    (
        "claude-haiku-4-5",
        ModelPricing {
            input: 1.0e-6,
            cache_write: 1.25e-6,
            cached: 0.1e-6,
            output: 5.0e-6,
        },
    ),
    // Gemini
    (
        "gemini-3-flash",
        ModelPricing {
            input: 0.5e-6,
            cache_write: 0.5e-6,
            cached: 0.05e-6,
            output: 3.0e-6,
        },
    ),
    (
        "gemini-3.1-flash",
        ModelPricing {
            input: 0.5e-6,
            cache_write: 0.5e-6,
            cached: 0.05e-6,
            output: 3.0e-6,
        },
    ),
    (
        "gemini-2.5-pro",
        ModelPricing {
            input: 1.25e-6,
            cache_write: 1.25e-6,
            cached: 0.125e-6,
            output: 10.0e-6,
        },
    ),
    (
        "gemini-2.5-flash",
        ModelPricing {
            input: 0.3e-6,
            cache_write: 0.3e-6,
            cached: 0.03e-6,
            output: 2.5e-6,
        },
    ),
    (
        "gemini-2.5-flash-lite",
        ModelPricing {
            input: 0.1e-6,
            cache_write: 0.1e-6,
            cached: 0.01e-6,
            output: 0.4e-6,
        },
    ),
    (
        "gemini-2.0-flash",
        ModelPricing {
            input: 0.1e-6,
            cache_write: 0.1e-6,
            cached: 0.01e-6,
            output: 0.4e-6,
        },
    ),
];

fn model_key_matches(model: &str, key: &str) -> bool {
    model == key || model.starts_with(&format!("{key}-"))
}

/// Find pricing for a model by exact match, then longest version-prefix match.
pub fn find_pricing(model: &str) -> Option<ModelPricing> {
    let model = model.rsplit('/').next().unwrap_or(model);
    for &(key, pricing) in PRICING_TABLE {
        if model == key {
            return Some(pricing);
        }
    }
    PRICING_TABLE
        .iter()
        .filter(|(key, _)| model_key_matches(model, key))
        .max_by_key(|(key, _)| key.len())
        .map(|(_, pricing)| *pricing)
}

/// Calculate cost from token counts and pricing.
pub fn calculate_cost(
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    cache_creation_tokens: u64,
    pricing: &ModelPricing,
) -> CostBreakdown {
    let uncached = prompt_tokens
        .saturating_sub(cached_tokens)
        .saturating_sub(cache_creation_tokens);
    let input_cost = uncached as f64 * pricing.input
        + cache_creation_tokens as f64 * pricing.cache_write
        + cached_tokens as f64 * pricing.cached;
    let output_cost = completion_tokens as f64 * pricing.output;
    CostBreakdown {
        input_cost,
        output_cost,
        total: input_cost + output_cost,
    }
}

/// Per-token pricing in USD for realtime/live multimodal models.
#[derive(Debug, Clone, Copy)]
pub struct LiveModelPricing {
    pub text_input: f64,
    pub text_cached: f64,
    pub text_output: f64,
    pub audio_input: f64,
    pub audio_cached: f64,
    pub audio_output: f64,
    pub image_input: f64,
    pub image_cached: f64,
}

const LIVE_PRICING_TABLE: &[(&str, LiveModelPricing)] = &[
    (
        "gpt-realtime-1.5",
        LiveModelPricing {
            text_input: 4.0e-6,
            text_cached: 0.4e-6,
            text_output: 16.0e-6,
            audio_input: 32.0e-6,
            audio_cached: 0.4e-6,
            audio_output: 64.0e-6,
            image_input: 5.0e-6,
            image_cached: 0.5e-6,
        },
    ),
    (
        "gpt-realtime",
        LiveModelPricing {
            text_input: 4.0e-6,
            text_cached: 0.4e-6,
            text_output: 16.0e-6,
            audio_input: 32.0e-6,
            audio_cached: 0.4e-6,
            audio_output: 64.0e-6,
            image_input: 5.0e-6,
            image_cached: 0.5e-6,
        },
    ),
    (
        "gpt-realtime-mini",
        LiveModelPricing {
            text_input: 0.6e-6,
            text_cached: 0.06e-6,
            text_output: 2.4e-6,
            audio_input: 10.0e-6,
            audio_cached: 0.3e-6,
            audio_output: 20.0e-6,
            image_input: 0.6e-6,
            image_cached: 0.06e-6,
        },
    ),
    (
        "gpt-4o-realtime-preview",
        LiveModelPricing {
            text_input: 5.0e-6,
            text_cached: 2.5e-6,
            text_output: 20.0e-6,
            audio_input: 40.0e-6,
            audio_cached: 2.5e-6,
            audio_output: 80.0e-6,
            image_input: 5.0e-6,
            image_cached: 2.5e-6,
        },
    ),
    (
        "gemini-3.1-flash-live-preview",
        LiveModelPricing {
            text_input: 0.75e-6,
            text_cached: 0.75e-6,
            text_output: 4.5e-6,
            audio_input: 3.0e-6,
            audio_cached: 3.0e-6,
            audio_output: 12.0e-6,
            image_input: 1.0e-6,
            image_cached: 1.0e-6,
        },
    ),
    (
        "gemini-2.5-flash-native-audio-preview-12-2025",
        LiveModelPricing {
            text_input: 0.5e-6,
            text_cached: 0.5e-6,
            text_output: 3.0e-6,
            audio_input: 3.0e-6,
            audio_cached: 3.0e-6,
            audio_output: 12.0e-6,
            image_input: 1.0e-6,
            image_cached: 1.0e-6,
        },
    ),
];

fn find_live_pricing(model: &str) -> Option<LiveModelPricing> {
    let model = model.rsplit('/').next().unwrap_or(model);
    for &(key, pricing) in LIVE_PRICING_TABLE {
        if model == key {
            return Some(pricing);
        }
    }
    LIVE_PRICING_TABLE
        .iter()
        .filter(|(key, _)| model_key_matches(model, key))
        .max_by_key(|(key, _)| key.len())
        .map(|(_, pricing)| *pricing)
}

fn billed_input_cost(tokens: u64, cached: u64, input_rate: f64, cached_rate: f64) -> f64 {
    let cached = cached.min(tokens);
    tokens.saturating_sub(cached) as f64 * input_rate + cached as f64 * cached_rate
}

pub fn calculate_live_cost(usage: &LiveUsageSnapshot) -> Option<CostBreakdown> {
    if let Some(pricing) = find_live_pricing(&usage.model) {
        let has_details = usage.input_text_tokens
            + usage.input_audio_tokens
            + usage.input_image_tokens
            + usage.cached_text_tokens
            + usage.cached_audio_tokens
            + usage.cached_image_tokens
            + usage.output_text_tokens
            + usage.output_audio_tokens
            > 0;
        if has_details {
            let input_cost = billed_input_cost(
                usage.input_text_tokens,
                usage.cached_text_tokens,
                pricing.text_input,
                pricing.text_cached,
            ) + billed_input_cost(
                usage.input_audio_tokens,
                usage.cached_audio_tokens,
                pricing.audio_input,
                pricing.audio_cached,
            ) + billed_input_cost(
                usage.input_image_tokens,
                usage.cached_image_tokens,
                pricing.image_input,
                pricing.image_cached,
            );
            let output_cost = (usage.output_text_tokens + usage.thinking_tokens) as f64
                * pricing.text_output
                + usage.output_audio_tokens as f64 * pricing.audio_output;
            return Some(CostBreakdown {
                input_cost,
                output_cost,
                total: input_cost + output_cost,
            });
        }

        let cached = usage.cached_tokens.min(usage.input_tokens);
        let input_cost = usage.input_tokens.saturating_sub(cached) as f64 * pricing.audio_input
            + cached as f64 * pricing.audio_cached;
        let output_cost =
            (usage.output_tokens + usage.thinking_tokens) as f64 * pricing.audio_output;
        return Some(CostBreakdown {
            input_cost,
            output_cost,
            total: input_cost + output_cost,
        });
    }

    find_pricing(&usage.model).map(|pricing| {
        calculate_cost(
            usage.input_tokens,
            usage.output_tokens + usage.thinking_tokens,
            usage.cached_tokens,
            0,
            &pricing,
        )
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub input_cost: f64,
    pub output_cost: f64,
    pub total: f64,
}

// ── Usage snapshot ─────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub provider: String,
    pub model: String,
    pub tokens_used: u64,
    pub context_window: u64,
    #[serde(default)]
    pub hard_context_window: Option<u64>,
    pub usage_pct: f64,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CostSummary {
    pub lines: Vec<CostLine>,
    pub total: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostLine {
    pub label: String,
    pub model: String,
    pub cost: f64,
    pub input_cost: f64,
    pub output_cost: f64,
}

// ── Live usage snapshot ───────────────────────────────────────────

/// Usage snapshot for live models (Gemini Live / OpenAI Realtime).
/// Separate from `UsageSnapshot` because live models report thinking_tokens
/// and don't have a context window concept.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveUsageSnapshot {
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub total_tokens: u64,
    pub thinking_tokens: u64,
    #[serde(default)]
    pub input_text_tokens: u64,
    #[serde(default)]
    pub input_audio_tokens: u64,
    #[serde(default)]
    pub input_image_tokens: u64,
    #[serde(default)]
    pub cached_text_tokens: u64,
    #[serde(default)]
    pub cached_audio_tokens: u64,
    #[serde(default)]
    pub cached_image_tokens: u64,
    #[serde(default)]
    pub output_text_tokens: u64,
    #[serde(default)]
    pub output_audio_tokens: u64,
}

// ── Token history entry ────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenHistoryEntry {
    pub turn: u64,
    pub tokens: u64,
}

// ── Source labels ──────────────────────────────────────────────────

fn source_label(source: &str) -> &str {
    match source {
        "system" => "\u{2139}", // ℹ
        "worker" => "Model",
        "agent" => "Run",
        "server" => "Servr",
        "presence" => "Prsnc",
        "live" => "Live",
        "sub" => "Sub",
        "orch" => "Orch",
        // External agent sources pass through as-is (e.g. "Codex", "Claude Code", "Kimi")
        other if !other.is_empty() => other,
        _ => "\u{2139}",
    }
}

// ── Verbosity ──────────────────────────────────────────────────────

fn visible_levels(verbosity: &str) -> &'static [&'static str] {
    match verbosity {
        "verbose" => &[
            "info", "model", "agent", "error", "warn", "subagent", "detail", "presence",
        ],
        "debug" => &[
            "info", "model", "agent", "error", "warn", "subagent", "detail", "debug", "presence",
        ],
        _ => &[
            "info", "model", "agent", "error", "warn", "subagent", "presence",
        ], // normal
    }
}

const COLLAPSE_LINE_THRESHOLD: usize = 3;
const COLLAPSE_CHAR_THRESHOLD: usize = 300;
const MAX_LOG_ENTRIES: usize = 10000;
/// Turn-delta entries kept for the Usage tab's history chart. The chart is
/// a fixed-width bar strip, so entries past ~this count add serialization
/// cost to every UpdateUsage command without adding legibility.
const MAX_TOKEN_HISTORY: usize = 120;

/// Daemon events this reducer deliberately ignores: they are consumed by
/// plain-JS dashboard layers (vitals chips, goal rail, transport/WebRTC
/// signaling, display metrics, config panels, …) or carry nothing this
/// state renders. Swallowed like the `cu_action` arm so the unknown-event
/// catch-all doesn't serialize each one (`session_vitals` fires on a 5s
/// cadence, `context_snapshot` per turn with payloads up to 128KB,
/// `webrtc_signal` carries full SDP) into an invisible debug row — over
/// hours those rows pin the buffer at cap with junk, evicting real
/// activity.
///
/// Every name must be a real `OutboundEvent` wire name: a caller-side
/// parity test (`js_handled_events_match_outbound_event_vocabulary` in
/// `src/bin/caller/types.rs`) deserializes each one and fails on drift,
/// so a daemon-side rename can't silently turn a swallow back into
/// debug-row noise.
pub const JS_HANDLED_EVENTS: &[&str] = &[
    "capacity_state",
    "session_vitals",
    "session_goal",
    "session_relationship",
    "session_capabilities",
    "session_note",
    "session_agent_config_result",
    "approval_resolved",
    "user_message_edit_status",
    "follow_up_status",
    "webrtc_signal",
    "peer_file_transfer_signal",
    "peer_dashboard_control_signal",
    "display_metrics",
    "display_resize",
    "display_request_raised",
    "display_request_resolved",
    "display_capture_lost",
    "display_approval_pending",
    "user_display_granted",
    "user_display_revoked",
    "shared_view",
    "browser_workspace_changed",
    "autonomy_changed",
    "codex_thread_action_requested",
    "context_snapshot",
    "model_summary",
    "task_received",
    "user_notification",
];

// ── Log entry (stored for re-filtering) ────────────────────────────

#[derive(Debug, Clone)]
struct LogEntry {
    ts: String,
    level: String,
    source: String,
    content: String,
    session_id: Option<String>,
    kind: Option<String>,
    output_id: Option<String>,
    item_id: Option<String>,
    message_uuid: Option<String>,
    collapsible: bool,
    turn: Option<u64>,
    user_turn_index: Option<u32>,
    user_turn_revision: Option<u32>,
    superseded: bool,
    replacement_for_user_turn_index: Option<u32>,
}

// ── AppState ───────────────────────────────────────────────────────

pub struct AppState {
    // Status bar
    provider: String,
    model: String,
    turn: u64,
    budget_pct: f64,
    autonomy: String,
    session_id: String,
    phase: String,

    // Approval
    pending_approval_id: Option<u64>,
    pending_question_id: Option<u64>,

    // Logs
    // Ring-buffered: eviction at MAX_LOG_ENTRIES pops the front, so it must
    // be a VecDeque — a Vec::remove(0) memmoves the whole buffer (~1MB+)
    // on every log event once a long-running dashboard reaches the cap.
    log_buffer: std::collections::VecDeque<LogEntry>,
    verbosity: String,
    /// When set, `add_log_with_images` uses this as the timestamp for
    /// emitted entries instead of the wallclock.  Used by replay so the
    /// historical `ts` from session.jsonl flows through the live rendering
    /// path.  Live callers pass `None` and wallclock is used as before.
    ///
    /// Set at the top of `handle_event` when the inbound message carries
    /// a `ts` field; cleared before `handle_event` returns.
    replay_ts: Option<String>,
    event_session_id: Option<String>,
    /// Undirected identity links from `session_identity` events: the
    /// Intendant session id and the backend-native id name the SAME
    /// conversation. External sessions (Claude Code) re-key mid-run —
    /// `session_attached` switches `session_id` to the native id while
    /// usage/status events keep the Intendant id — so "is this event for
    /// the selected session" must match across the link group or the HUD
    /// freezes at the moment of the re-key.
    session_identity_links: std::collections::HashMap<String, std::collections::HashSet<String>>,

    // Usage
    main_usage: Option<UsageSnapshot>,
    session_main_usage: std::collections::HashMap<String, UsageSnapshot>,
    usage_log_bands: std::collections::HashMap<String, u8>,
    presence_usage: Option<UsageSnapshot>,
    live_usage: Option<LiveUsageSnapshot>,
    /// Per-turn token deltas for the selected session, windowed at
    /// `MAX_TOKEN_HISTORY` (front-evicted) and reset on session switch —
    /// it is re-serialized into every UpdateUsage command.
    token_history: std::collections::VecDeque<TokenHistoryEntry>,
    last_total_tokens: u64,

    // Active tab (for badge logic)
    active_tab: String,

    // Displays
    known_displays: Vec<u64>, // display_id

    // Recordings
    known_recordings: Vec<String>,

    /// Tracks files changed during this session for the Changes sub-tab.
    pub changed_files: std::collections::HashMap<String, FileChangeEntry>,

    /// In-flight mid-turn steer messages keyed by client-generated id.
    /// Populated when the browser sees `steer_requested`, updated on
    /// `steer_accepted` / `steer_queued`, and removed on terminal delivery
    /// or cancellation. The UI renders
    /// the remaining entries as a strip above the activity log so the
    /// user can see which interjections are still pending.
    pub queued_steers: std::collections::HashMap<String, QueuedSteer>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        Self {
            provider: String::new(),
            model: String::new(),
            turn: 0,
            budget_pct: 0.0,
            autonomy: "Medium".to_string(),
            session_id: String::new(),
            phase: "idle".to_string(),
            pending_approval_id: None,
            pending_question_id: None,
            log_buffer: std::collections::VecDeque::new(),
            verbosity: "normal".to_string(),
            replay_ts: None,
            event_session_id: None,
            session_identity_links: std::collections::HashMap::new(),
            main_usage: None,
            session_main_usage: std::collections::HashMap::new(),
            usage_log_bands: std::collections::HashMap::new(),
            presence_usage: None,
            live_usage: None,
            token_history: std::collections::VecDeque::new(),
            last_total_tokens: 0,
            active_tab: "activity".to_string(),
            known_displays: Vec::new(),
            known_recordings: Vec::new(),
            changed_files: std::collections::HashMap::new(),
            queued_steers: std::collections::HashMap::new(),
        }
    }

    /// Notify the state which tab is active (for badge logic).
    pub fn set_active_tab(&mut self, tab: &str) -> Vec<UiCommand> {
        self.active_tab = tab.to_string();
        let mut cmds = Vec::new();
        if tab == "activity" {
            cmds.push(UiCommand::HideBadge {
                tab: "activity".into(),
            });
        }
        cmds
    }

    /// Select which agent session should drive session-scoped UI updates.
    pub fn select_session(&mut self, session_id: &str) -> Vec<UiCommand> {
        if self.session_id != session_id {
            // The history chart shows per-turn deltas of the *selected*
            // session; carrying entries (and the delta anchor) across a
            // switch mixes turn deltas from different sessions.
            self.token_history.clear();
            self.last_total_tokens = self
                .session_main_usage
                .get(session_id)
                .map(|u| u.tokens_used)
                .unwrap_or(0);
        }
        let switched = self.session_id != session_id;
        self.session_id = session_id.to_string();
        let mut cmds = Vec::new();
        match self.session_main_usage.get(session_id).cloned() {
            Some(usage) => {
                self.budget_pct = usage.usage_pct;
                self.main_usage = Some(usage.clone());
                cmds.push(UiCommand::UpdateStatusBar {
                    provider: None,
                    model: None,
                    turn: None,
                    budget_pct: Some(usage.usage_pct),
                    autonomy: None,
                    // Attributed to the selected session: the dashboard's status
                    // gate only lets the focused session drive the header meter,
                    // so an unattributed push would be dropped whenever any
                    // window is focused — exactly when selection happens.
                    session_id: Some(session_id.to_string()),
                    external_agent: None,
                });
            }
            None => {
                // Switching to a session with no cached usage must not carry
                // the previous session's snapshot: it would be re-emitted
                // tagged as the new session, and the next turn_started would
                // push a giant cross-session delta against the re-based
                // anchor. `main_usage` repopulates from the destination's
                // first usage event. (Deselecting to the empty/global id
                // keeps the aggregate snapshot — old behavior.)
                if switched && !session_id.is_empty() {
                    self.main_usage = None;
                }
            }
        }
        cmds.push(
            self.build_usage_command_for_session((!session_id.is_empty()).then_some(session_id)),
        );
        cmds
    }

    /// Change verbosity and return commands to re-filter visible logs.
    pub fn set_verbosity(&mut self, level: &str) -> Vec<UiCommand> {
        self.verbosity = level.to_string();
        // Re-emit all logs with new visibility
        let mut cmds = vec![UiCommand::ClearLogs];
        let visible = visible_levels(level);
        let mut last_turn: Option<u64> = None;

        for entry in &self.log_buffer {
            if !visible.contains(&entry.level.as_str()) {
                continue;
            }
            // Turn separator
            if let Some(t) = entry.turn {
                if last_turn != Some(t) {
                    cmds.push(UiCommand::AddTurnSeparator { turn: t });
                    last_turn = Some(t);
                }
            }
            cmds.push(UiCommand::AddLogEntry {
                ts: entry.ts.clone(),
                level: entry.level.clone(),
                source: entry.source.clone(),
                content: entry.content.clone(),
                session_id: entry.session_id.clone(),
                kind: entry.kind.clone(),
                output_id: entry.output_id.clone(),
                item_id: entry.item_id.clone(),
                message_uuid: entry.message_uuid.clone(),
                collapsible: entry.collapsible,
                turn: None, // separator already handled
                user_turn_index: entry.user_turn_index,
                user_turn_revision: entry.user_turn_revision,
                superseded: entry.superseded,
                replacement_for_user_turn_index: entry.replacement_for_user_turn_index,
                images: vec![],
            });
        }
        cmds
    }

    /// Process a raw server message and return UI commands.
    pub fn handle_message(&mut self, msg: &serde_json::Value) -> Vec<UiCommand> {
        let t = msg.get("t").and_then(|v| v.as_str());

        match t {
            Some("term") => {
                if let Some(d) = msg["d"].as_str() {
                    vec![UiCommand::TermData {
                        base64: d.to_string(),
                    }]
                } else {
                    vec![]
                }
            }
            Some("state_snapshot") => self.handle_state_snapshot(msg),
            Some("log_replay") => {
                let entries = msg.get("entries").and_then(|v| v.as_array());
                match entries {
                    Some(arr) => self.handle_log_replay(arr),
                    None => vec![],
                }
            }
            _ => {
                // OutboundEvent (has "event" field)
                if msg.get("event").is_some() {
                    self.handle_event(msg)
                } else {
                    vec![]
                }
            }
        }
    }

    /// Bootstrap from state_snapshot.
    fn handle_state_snapshot(&mut self, msg: &serde_json::Value) -> Vec<UiCommand> {
        let mut cmds = Vec::new();
        let s = match msg.get("state") {
            Some(s) => s,
            None => return cmds,
        };

        let turn = s["turn"].as_u64().unwrap_or(0);
        let budget_pct = s["budget_pct"].as_f64().unwrap_or(0.0);
        let phase = s["phase"].as_str().unwrap_or("idle");

        self.turn = turn;
        self.budget_pct = budget_pct;
        self.phase = phase.to_string();

        cmds.push(UiCommand::UpdateStatusBar {
            provider: None,
            model: None,
            turn: Some(turn),
            budget_pct: Some(budget_pct),
            autonomy: None,
            session_id: None,
            external_agent: None,
        });

        // Provider/model from config
        if let Some(cfg) = msg.get("config") {
            if let Some(p) = cfg["provider"].as_str() {
                self.provider = p.to_string();
                cmds.push(UiCommand::UpdateStatusBar {
                    provider: Some(p.to_string()),
                    model: None,
                    turn: None,
                    budget_pct: None,
                    autonomy: None,
                    session_id: None,
                    external_agent: None,
                });
            }
            if let Some(m) = cfg["model"].as_str() {
                self.model = m.to_string();
                cmds.push(UiCommand::UpdateStatusBar {
                    provider: None,
                    model: Some(m.to_string()),
                    turn: None,
                    budget_pct: None,
                    autonomy: None,
                    session_id: None,
                    external_agent: None,
                });
            }
        }

        // Session ID
        if let Some(sid) = msg["session_id"].as_str() {
            self.session_id = sid.to_string();
            cmds.push(UiCommand::UpdateStatusBar {
                provider: None,
                model: None,
                turn: None,
                budget_pct: None,
                autonomy: None,
                session_id: Some(sid.to_string()),
                external_agent: None,
            });
        }

        cmds.push(UiCommand::SetPhase {
            phase: phase.to_string(),
        });

        // Restore pending approval
        if let Some(pa) = s.get("pending_approval") {
            if let Some(id) = pa["id"].as_u64() {
                if id > 0 {
                    self.pending_approval_id = Some(id);
                    let command = pa["command_preview"].as_str().unwrap_or("").to_string();
                    let category = pa["category"].as_str().unwrap_or("").to_string();
                    cmds.push(UiCommand::ShowApproval {
                        id,
                        command: command.clone(),
                        category,
                        session_id: None,
                    });
                    cmds.extend(self.add_log(
                        "warn",
                        &format!("Approval required: {}", command),
                        None,
                        "worker",
                    ));
                }
            }
        }

        // Restore pending structured question (questions routinely outlive
        // page loads — the panel must come back for a late-joining browser).
        if let Some(pq) = s.get("pending_question") {
            if let Some(id) = pq["id"].as_u64() {
                if id > 0 {
                    self.pending_question_id = Some(id);
                    cmds.push(UiCommand::ShowUserQuestion {
                        id,
                        questions: pq["questions"].clone(),
                        session_id: None,
                        // The presence bootstrap snapshot carries no
                        // countdown state — "no info", not "no deadline";
                        // JS keeps whatever the event lane already showed.
                        expires_at_ms: None,
                        held: false,
                    });
                }
            }
        }

        cmds
    }

    /// Replay historical log entries on connect.
    ///
    /// The gateway converts each session.jsonl line into an `OutboundEvent`
    /// JSON object (matching the live broadcast shape) and prepends a
    /// `replay_start` marker carrying persisted provider/model/autonomy.
    /// This function clears the log buffer, seeds the status bar from the
    /// marker, and delegates every other entry to `handle_event` so the
    /// live rendering path is the single source of truth.
    fn handle_log_replay(&mut self, entries: &[serde_json::Value]) -> Vec<UiCommand> {
        let mut cmds = vec![UiCommand::ClearLogs];
        self.log_buffer.clear();

        for entry in entries {
            if entry.get("event").and_then(|v| v.as_str()) == Some("replay_start") {
                if let Some(p) = entry.get("provider").and_then(|v| v.as_str()) {
                    self.provider = p.to_string();
                    cmds.push(UiCommand::UpdateStatusBar {
                        provider: Some(p.to_string()),
                        model: None,
                        turn: None,
                        budget_pct: None,
                        autonomy: None,
                        session_id: None,
                        external_agent: None,
                    });
                }
                if let Some(m) = entry.get("model").and_then(|v| v.as_str()) {
                    self.model = m.to_string();
                    cmds.push(UiCommand::UpdateStatusBar {
                        provider: None,
                        model: Some(m.to_string()),
                        turn: None,
                        budget_pct: None,
                        autonomy: None,
                        session_id: None,
                        external_agent: None,
                    });
                }
                if let Some(a) = entry.get("autonomy").and_then(|v| v.as_str()) {
                    self.autonomy = a.to_string();
                    cmds.push(UiCommand::UpdateStatusBar {
                        provider: None,
                        model: None,
                        turn: None,
                        budget_pct: None,
                        autonomy: Some(a.to_string()),
                        session_id: None,
                        external_agent: None,
                    });
                }
                continue;
            }

            // All other entries are `OutboundEvent` JSON — run the live path,
            // but strip `SetPhase`: replay is history and must not drive the
            // live oversight phase pill. A tail-replayed `turn_started` for a
            // session that has since finished otherwise parks the pill on
            // "Thinking…" indefinitely — a supervised session's own log has
            // no terminal phase row to supersede it (round_complete /
            // session_ended are bus-written to the daemon log only). Standing
            // phases still reach the pill through the bootstrap state-line
            // frames (session_started / approval_required / user_question
            // arrive as live frames outside the replay bundle) and the next
            // live event; per-window phases already ignore replayed status
            // the same way (`update_status_bar` gate in
            // 37-uicommand-changes-control.js).
            let mut event_cmds = self.handle_event(entry);
            event_cmds.retain(|cmd| !matches!(cmd, UiCommand::SetPhase { .. }));
            cmds.extend(event_cmds);
        }

        cmds
    }

    /// Handle an OutboundEvent.
    ///
    /// If `msg` carries a `ts` field (injected by replay), that timestamp is
    /// threaded through to the log entries emitted by this handler.  Live
    /// broadcasts don't include `ts`, so wallclock is used in that path.
    fn handle_event(&mut self, msg: &serde_json::Value) -> Vec<UiCommand> {
        let event = msg["event"].as_str().unwrap_or("");
        // Replay-path timestamp override: set for the duration of this call
        // so every add_log_with_images emission picks up the historical ts.
        self.replay_ts = msg.get("ts").and_then(|v| v.as_str()).map(String::from);
        self.event_session_id = msg
            .get("session_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);
        let current_session_event = self.current_event_matches_selected_session();
        let mut cmds = Vec::new();

        match event {
            "turn_started" => {
                let turn = msg["turn"].as_u64().unwrap_or(0);
                let budget = msg["budget_pct"].as_f64().unwrap_or(0.0);

                cmds.extend(self.add_log(
                    "info",
                    &format!("Turn {} started", turn),
                    Some(turn),
                    "system",
                ));
                if current_session_event {
                    self.turn = turn;
                    self.budget_pct = budget;
                    cmds.push(UiCommand::UpdateStatusBar {
                        provider: None,
                        model: None,
                        turn: Some(turn),
                        budget_pct: Some(budget),
                        autonomy: None,
                        session_id: self.event_session_id.clone(),
                        external_agent: None,
                    });
                    cmds.push(UiCommand::SetPhase {
                        phase: "thinking".into(),
                    });
                    self.phase = "thinking".to_string();

                    // Token history delta
                    if let Some(ref usage) = self.main_usage {
                        if turn > 1 {
                            let delta = usage.tokens_used.saturating_sub(self.last_total_tokens);
                            self.token_history.push_back(TokenHistoryEntry {
                                turn: turn - 1,
                                tokens: delta,
                            });
                            // Window the history: it is re-serialized into
                            // every UpdateUsage command (one per usage event),
                            // so unbounded growth makes that serialization —
                            // and the Usage tab's bar chart — grow linearly
                            // for the tab's lifetime.
                            if self.token_history.len() > MAX_TOKEN_HISTORY {
                                self.token_history.pop_front();
                            }
                            self.last_total_tokens = usage.tokens_used;
                        }
                    }
                }
            }

            "model_response" => {
                let summary = msg["summary"].as_str().unwrap_or("");
                let reasoning = msg["reasoning_summary"].as_str();
                let source = msg["source"].as_str().unwrap_or("worker");
                // Skip spurious empty "Model response" rows.  Replay emits
                // a reasoning-only ModelResponse (empty content + reasoning
                // set) when the on-disk session has a `reasoning` event
                // without a preceding model_response; rendering "Model
                // response" in that case is drift.
                if !summary.is_empty() {
                    cmds.extend(self.add_log("model", summary, None, source));
                } else if reasoning.is_none() {
                    // Live path with no summary and no reasoning — keep the
                    // old placeholder so debugging stays possible.
                    cmds.extend(self.add_log("model", "Model response", None, source));
                }
                if let Some(rs) = reasoning {
                    let rs = rs.trim();
                    if !rs.is_empty() {
                        // First-class thinking row: level "model" (visible at
                        // Normal verbosity) + kind "reasoning". The dashboard
                        // renders it as a calm one-line summary that expands
                        // to the full text (41b-reasoning-log.js); the
                        // transcript-sync and replay record builders emit the
                        // same level/kind/content grammar so the dedupe
                        // signatures collapse live and hydrated copies.
                        cmds.extend(self.add_log_with_metadata(
                            "model",
                            rs,
                            None,
                            source,
                            Vec::new(),
                            Some("reasoning"),
                            None,
                            None,
                            None,
                            None,
                            None,
                            false,
                            None,
                        ));
                    }
                }
            }

            "model_response_delta" => {
                // Streaming text — no UI command needed
            }

            "agent_started" => {
                let preview = msg["commands_preview"].as_str().unwrap_or("");
                let source = msg["source"].as_str().unwrap_or("agent");
                let item_id = msg["item_id"].as_str().map(str::to_string);
                // The call's transcript line uuid — rides the row so the
                // anchor-chip fork affordance works in the live lane.
                let message_uuid = msg["message_uuid"].as_str().map(str::to_string);
                if !self.known_displays.is_empty() {
                    cmds.extend(self.add_log("detail", "Running on display", None, source));
                }
                // kind tool_call: a command ANNOUNCEMENT row, never command
                // output — without the kind, the level-'agent' fallback in
                // isCommandOutputLog swallowed these into output groups
                // (external tool calls showed no command line at all).
                cmds.extend(self.add_log_with_metadata(
                    "agent",
                    preview,
                    None,
                    source,
                    Vec::new(),
                    Some("tool_call"),
                    None,
                    item_id,
                    message_uuid,
                    None,
                    None,
                    false,
                    None,
                ));
                if current_session_event {
                    cmds.push(UiCommand::SetPhase {
                        phase: "running".into(),
                    });
                    self.phase = "running".to_string();
                }
            }

            "agent_output" => {
                let source = msg["source"].as_str().unwrap_or("agent");
                let output_id = msg["output_id"].as_str().map(str::to_string);
                // Originating tool call — groups output under its command
                // row instead of coalescing consecutive tools' output.
                let item_id = msg["item_id"].as_str().map(str::to_string);
                // The result envelope's transcript line uuid (fork anchor).
                let message_uuid = msg["message_uuid"].as_str().map(str::to_string);
                if let Some(stdout) = msg["stdout"].as_str() {
                    if !stdout.is_empty() {
                        let out = format_agent_output(stdout);
                        if !out.text.is_empty() || !out.images.is_empty() {
                            cmds.extend(self.add_log_with_metadata(
                                "agent",
                                &out.text,
                                None,
                                source,
                                out.images,
                                Some("agent_output"),
                                output_id.clone(),
                                item_id.clone(),
                                message_uuid.clone(),
                                None,
                                None,
                                false,
                                None,
                            ));
                        }
                    }
                }
                if let Some(stderr) = msg["stderr"].as_str() {
                    if !stderr.is_empty() {
                        cmds.extend(self.add_log_with_metadata(
                            "warn",
                            stderr,
                            None,
                            source,
                            Vec::new(),
                            Some("agent_output"),
                            output_id.clone(),
                            item_id.clone(),
                            message_uuid.clone(),
                            None,
                            None,
                            false,
                            None,
                        ));
                    }
                }
                if current_session_event {
                    cmds.push(UiCommand::SetPhase {
                        phase: "running".into(),
                    });
                    self.phase = "running".to_string();
                }
            }

            "auto_approved" => {
                let preview = msg["preview"].as_str().unwrap_or("");
                cmds.extend(self.add_log(
                    "info",
                    &format!("Auto-approved: {}", preview),
                    None,
                    "system",
                ));
            }

            "done_signal" => {
                let message = msg["message"].as_str().unwrap_or("");
                let text = if message.is_empty() {
                    "Done signal".to_string()
                } else {
                    format!("Done signal: {}", message)
                };
                cmds.extend(self.add_log("detail", &text, None, "worker"));
            }

            "context_management" => {
                let turn = msg["turn"].as_u64().unwrap_or(0);
                cmds.extend(self.add_log(
                    "info",
                    &format!("Context compacted at turn {}", turn),
                    None,
                    "system",
                ));
            }

            "budget_warning" => {
                let pct = msg["pct"].as_f64().unwrap_or(0.0);
                cmds.extend(self.add_log(
                    "warn",
                    &format!("Budget warning: {:.1}% used", pct),
                    None,
                    "system",
                ));
            }

            "budget_exhausted" => {
                let remaining = msg["remaining"].as_u64().unwrap_or(0);
                cmds.extend(self.add_log(
                    "error",
                    &format!("Budget exhausted ({} tokens remaining)", remaining),
                    None,
                    "system",
                ));
            }

            "loop_error" => {
                let message = msg["message"].as_str().unwrap_or("");
                cmds.extend(self.add_log("error", message, None, "system"));
            }

            "sub_agent_result" => {
                let summary = msg["summary"].as_str().unwrap_or("");
                cmds.extend(self.add_log("subagent", summary, None, "sub"));
            }

            "orchestrator_progress" => {
                let status = msg["status"].as_str().unwrap_or("");
                cmds.extend(self.add_log("info", status, None, "orch"));
            }

            "approval_required" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                let command = msg["command"].as_str().unwrap_or("").to_string();
                let category = msg["category"].as_str().unwrap_or("").to_string();
                self.pending_approval_id = Some(id);
                self.phase = "waiting".to_string();

                cmds.push(UiCommand::ShowApproval {
                    id,
                    command: command.clone(),
                    category,
                    session_id: self.event_session_id.clone(),
                });
                cmds.push(UiCommand::SetPhase {
                    phase: "waiting".into(),
                });
                cmds.extend(self.add_log(
                    "warn",
                    &format!("Approval required: {}", command),
                    None,
                    "worker",
                ));

                if self.active_tab != "activity" {
                    cmds.push(UiCommand::ShowBadge {
                        tab: "activity".into(),
                        text: "!".into(),
                    });
                }
            }

            "ask_human" => {
                let question = msg["question"].as_str().unwrap_or("").to_string();
                self.phase = "waiting".to_string();

                cmds.push(UiCommand::ShowHumanInput {
                    question: question.clone(),
                });
                cmds.push(UiCommand::SetPhase {
                    phase: "waiting".into(),
                });
                cmds.extend(self.add_log(
                    "info",
                    &format!("Question: {}", question),
                    None,
                    "worker",
                ));

                if self.active_tab != "activity" {
                    cmds.push(UiCommand::ShowBadge {
                        tab: "activity".into(),
                        text: "?".into(),
                    });
                }
            }

            "user_question" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                let questions = msg["questions"].clone();
                self.pending_question_id = Some(id);
                self.phase = "waiting".to_string();

                cmds.push(UiCommand::ShowUserQuestion {
                    id,
                    questions: questions.clone(),
                    session_id: self.event_session_id.clone(),
                    expires_at_ms: msg["expires_at_ms"].as_u64(),
                    held: msg["held"].as_bool().unwrap_or(false),
                });
                cmds.push(UiCommand::SetPhase {
                    phase: "waiting".into(),
                });
                let preview = questions
                    .as_array()
                    .and_then(|qs| qs.first())
                    .and_then(|q| q["question"].as_str())
                    .unwrap_or("")
                    .to_string();
                cmds.extend(self.add_log(
                    "info",
                    &format!("Question: {}", preview),
                    None,
                    "worker",
                ));

                if self.active_tab != "activity" {
                    cmds.push(UiCommand::ShowBadge {
                        tab: "activity".into(),
                        text: "?".into(),
                    });
                }
            }

            "task_complete" => {
                let reason = msg["reason"].as_str().unwrap_or("");
                let summary = msg["summary"].as_str();
                let text = match summary {
                    Some(s) if !s.is_empty() => format!("Task complete: {} \u{2014} {}", reason, s),
                    _ => format!("Task complete: {}", reason),
                };
                cmds.extend(self.add_log("info", &text, None, "worker"));
                if current_session_event {
                    self.phase = "done".to_string();
                    self.pending_approval_id = None;
                    self.pending_question_id = None;
                    cmds.push(UiCommand::HideAllPanels);
                    cmds.push(UiCommand::SetPhase {
                        phase: "done".into(),
                    });
                }
            }

            "interrupt_requested" => {
                cmds.extend(self.add_log("info", "Interrupt requested", None, "system"));
                if current_session_event {
                    self.phase = "interrupting".to_string();
                    cmds.push(UiCommand::SetPhase {
                        phase: "interrupting".into(),
                    });
                }
            }

            "interrupted" => {
                let reason = msg["reason"]
                    .as_str()
                    .unwrap_or("user requested")
                    .to_string();
                cmds.extend(self.add_log(
                    "warn",
                    &format!("Agent interrupted: {}", reason),
                    None,
                    "system",
                ));
                if current_session_event {
                    self.phase = "interrupted".to_string();
                    self.pending_approval_id = None;
                    self.pending_question_id = None;
                    cmds.push(UiCommand::HideAllPanels);
                    cmds.push(UiCommand::SetPhase {
                        phase: "interrupted".into(),
                    });
                }
            }

            // ---- Mid-turn steering (interjection) ----
            //
            // The browser submits a steer by calling `send_steer(text)` in
            // WASM, which sends `{action: "steer", text, id}` to the
            // server. The backend dispatcher echoes three events back:
            //
            //   steer_requested  → we saw the request (matches what we sent)
            //   steer_accepted   → backend/runtime accepted it; waiting for checkpoint
            //   steer_queued     → backend can't deliver mid-turn, queued for turn boundary
            //   steer_delivered  → agent actually received it (mid_turn or at turn boundary)
            //   steer_cancelled  → user/admin cleared pending queue state
            //
            // For each event we update `queued_steers[id]` and emit a
            // `SteerStatusUpdate` UiCommand so the JS layer can refresh
            // the in-flight steer strip without reparsing raw WS messages.
            "steer_requested" => {
                let text = msg["text"].as_str().unwrap_or("").to_string();
                let id = msg["id"].as_str().unwrap_or("").to_string();
                self.queued_steers.insert(
                    id.clone(),
                    QueuedSteer {
                        text: text.clone(),
                        status: SteerStatus::Pending,
                        reason: None,
                    },
                );
                cmds.extend(self.add_log(
                    "info",
                    &format!("\u{23F3} Steer sent: {}", truncate(&text, 80)),
                    None,
                    "steer",
                ));
                cmds.push(UiCommand::SteerStatusUpdate {
                    id,
                    text,
                    status: "pending".into(),
                    reason: None,
                });
            }

            "steer_queued" => {
                let id = msg["id"].as_str().unwrap_or("").to_string();
                let reason = msg["reason"].as_str().unwrap_or("").to_string();
                if let Some(q) = self.queued_steers.get_mut(&id) {
                    q.status = SteerStatus::Queued;
                    q.reason = Some(reason.clone());
                }
                cmds.extend(self.add_log(
                    "warn",
                    &format!("\u{23F0} Steer queued: {}", reason),
                    None,
                    "steer",
                ));
                // Prefer the stored text so late/out-of-order queue
                // events still render the original message in the strip.
                let text = self
                    .queued_steers
                    .get(&id)
                    .map(|q| q.text.clone())
                    .unwrap_or_default();
                cmds.push(UiCommand::SteerStatusUpdate {
                    id,
                    text,
                    status: "queued".into(),
                    reason: Some(reason),
                });
            }

            "steer_accepted" => {
                let id = msg["id"].as_str().unwrap_or("").to_string();
                let reason = msg["reason"].as_str().unwrap_or("").to_string();
                if let Some(q) = self.queued_steers.get_mut(&id) {
                    q.status = SteerStatus::Accepted;
                    q.reason = Some(reason.clone());
                }
                cmds.extend(self.add_log(
                    "info",
                    &format!("\u{21AA} Steer accepted: {}", reason),
                    None,
                    "steer",
                ));
                let text = self
                    .queued_steers
                    .get(&id)
                    .map(|q| q.text.clone())
                    .unwrap_or_default();
                cmds.push(UiCommand::SteerStatusUpdate {
                    id,
                    text,
                    status: "accepted".into(),
                    reason: Some(reason),
                });
            }

            "steer_delivered" => {
                let id = msg["id"].as_str().unwrap_or("").to_string();
                let mid_turn = msg["mid_turn"].as_bool().unwrap_or(false);
                let entry = self.queued_steers.remove(&id);
                let text = entry.as_ref().map(|q| q.text.clone()).unwrap_or_default();
                let where_ = if mid_turn {
                    "mid-turn"
                } else {
                    "at turn boundary"
                };
                cmds.extend(self.add_log(
                    "info",
                    &format!(
                        "\u{2713} Steer delivered ({}): {}",
                        where_,
                        truncate(&text, 80)
                    ),
                    None,
                    "steer",
                ));
                cmds.push(UiCommand::SteerStatusUpdate {
                    id,
                    text,
                    status: "delivered".into(),
                    reason: None,
                });
            }

            "steer_cancelled" => {
                let id = msg["id"].as_str().unwrap_or("").to_string();
                let reason = msg["reason"].as_str().unwrap_or("").to_string();
                let entry = self.queued_steers.remove(&id);
                let text = entry.as_ref().map(|q| q.text.clone()).unwrap_or_default();
                cmds.extend(self.add_log(
                    "warn",
                    &format!(
                        "\u{2715} Steer cancelled: {}",
                        if reason.is_empty() {
                            truncate(&text, 80)
                        } else {
                            reason.clone()
                        }
                    ),
                    None,
                    "steer",
                ));
                cmds.push(UiCommand::SteerStatusUpdate {
                    id,
                    text,
                    status: "cancelled".into(),
                    reason: if reason.is_empty() {
                        None
                    } else {
                        Some(reason)
                    },
                });
            }

            // A cancel that found nothing to clear — the message already
            // delivered or converted to a follow-up. Renders as a failed
            // clear, never as a successful one. The entry is READ, not
            // removed: the steer is still on its way to the model (that is
            // what the failed clear means), so a later `steer_delivered`
            // must still find the original text — removing here made that
            // delivery render blank. Terminal cleanup stays with
            // delivered/cancelled.
            "steer_cancel_failed" => {
                let id = msg["id"].as_str().unwrap_or("").to_string();
                let reason = msg["reason"].as_str().unwrap_or("").to_string();
                let text = self
                    .queued_steers
                    .get(&id)
                    .map(|q| q.text.clone())
                    .unwrap_or_default();
                cmds.extend(self.add_log(
                    "warn",
                    &format!("\u{2715} Couldn't clear message: {}", reason),
                    None,
                    "steer",
                ));
                cmds.push(UiCommand::SteerStatusUpdate {
                    id,
                    text,
                    status: "failed".into(),
                    reason: if reason.is_empty() {
                        None
                    } else {
                        Some(reason)
                    },
                });
            }

            "round_complete" => {
                let round = msg["round"].as_u64().unwrap_or(0);
                let turns = msg["turns_in_round"].as_u64().unwrap_or(0);
                cmds.extend(self.add_log(
                    "info",
                    &format!("Round {} complete ({} turns)", round, turns),
                    None,
                    "system",
                ));
                if current_session_event {
                    self.phase = "idle".to_string();
                    cmds.push(UiCommand::SetPhase {
                        phase: "idle".into(),
                    });
                }
            }

            "status" => {
                if !current_session_event {
                    self.replay_ts = None;
                    self.event_session_id = None;
                    return cmds;
                }
                let sb = UiCommand::UpdateStatusBar {
                    provider: msg["provider"].as_str().map(String::from),
                    model: msg["model"].as_str().map(String::from),
                    turn: msg["turn"].as_u64(),
                    budget_pct: msg["budget_pct"].as_f64(),
                    autonomy: msg["autonomy"].as_str().map(String::from),
                    session_id: msg["session_id"].as_str().map(String::from),
                    external_agent: msg["external_agent"].as_str().map(String::from),
                };
                if let Some(p) = msg["provider"].as_str() {
                    self.provider = p.to_string();
                }
                if let Some(m) = msg["model"].as_str() {
                    self.model = m.to_string();
                }
                if let Some(t) = msg["turn"].as_u64() {
                    self.turn = t;
                }
                if let Some(a) = msg["autonomy"].as_str() {
                    self.autonomy = a.to_string();
                }
                if let Some(s) = msg["session_id"].as_str() {
                    self.session_id = s.to_string();
                }
                // Drop the binding and push
                cmds.push(sb);
                if let Some(phase) = msg["phase"].as_str() {
                    self.phase = phase.to_string();
                    cmds.push(UiCommand::SetPhase {
                        phase: phase.to_string(),
                    });
                }
            }

            "external_agent_changed" => {
                cmds.push(UiCommand::UpdateStatusBar {
                    provider: None,
                    model: None,
                    turn: None,
                    budget_pct: None,
                    autonomy: None,
                    session_id: None,
                    external_agent: Some(msg["agent"].as_str().unwrap_or("").to_string()),
                });
            }

            "codex_thread_action_result" => {
                let session_id = msg
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let action = msg
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let success = msg
                    .get("success")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let message = msg
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                cmds.push(UiCommand::CodexThreadActionResult {
                    session_id,
                    action: action.clone(),
                    success,
                    message: message.clone(),
                });
                // Also surface in the Activity log so users have a record
                // beyond the transient toast.
                let level = if success { "info" } else { "warn" };
                let line = if success {
                    format!("Codex /{}: {}", action, message)
                } else {
                    format!("Codex /{}: FAILED — {}", action, message)
                };
                cmds.extend(self.add_log(level, &line, None, "server"));
            }

            "session_rename_result" => {
                let session_id = msg
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let source = msg.get("source").and_then(|v| v.as_str()).map(String::from);
                let name = msg.get("name").and_then(|v| v.as_str()).map(String::from);
                let success = msg
                    .get("success")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let message = msg
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                cmds.push(UiCommand::SessionRenameResult {
                    session_id,
                    source,
                    name,
                    success,
                    message,
                });
            }

            "codex_config_changed" => {
                let command = msg
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let sandbox = msg
                    .get("sandbox")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let approval_policy = msg
                    .get("approval_policy")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let model = msg.get("model").and_then(|v| v.as_str()).map(String::from);
                let model_cleared = msg
                    .get("model_cleared")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let reasoning_effort = msg
                    .get("reasoning_effort")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let reasoning_effort_cleared = msg
                    .get("reasoning_effort_cleared")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let web_search = msg.get("web_search").and_then(|v| v.as_bool());
                let network_access = msg.get("network_access").and_then(|v| v.as_bool());
                let writable_roots =
                    msg.get("writable_roots")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        });
                // This translation used to enumerate a SUBSET of the wire
                // fields, silently dropping managed_context /
                // context_archive / service_tier — the dashboard's handler
                // had arms for them that never fired. Forward everything
                // the daemon's CodexConfigChanged carries.
                let managed_command = msg
                    .get("managed_command")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let managed_command_cleared = msg
                    .get("managed_command_cleared")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let service_tier = msg
                    .get("service_tier")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let service_tier_cleared = msg
                    .get("service_tier_cleared")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let managed_context = msg
                    .get("managed_context")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let context_archive = msg
                    .get("context_archive")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                cmds.push(UiCommand::CodexConfigChanged {
                    command,
                    managed_command,
                    managed_command_cleared,
                    sandbox,
                    approval_policy,
                    model,
                    model_cleared,
                    reasoning_effort,
                    reasoning_effort_cleared,
                    service_tier,
                    service_tier_cleared,
                    web_search,
                    network_access,
                    writable_roots,
                    managed_context,
                    context_archive,
                });
            }

            "claude_config_changed" => {
                let model = msg.get("model").and_then(|v| v.as_str()).map(String::from);
                let model_cleared = msg
                    .get("model_cleared")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let permission_mode = msg
                    .get("permission_mode")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let allowed_tools =
                    msg.get("allowed_tools")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        });
                cmds.push(UiCommand::ClaudeConfigChanged {
                    model,
                    model_cleared,
                    permission_mode,
                    allowed_tools,
                });
            }

            "kimi_config_changed" => {
                cmds.push(UiCommand::KimiConfigChanged {
                    command: msg
                        .get("command")
                        .and_then(|value| value.as_str())
                        .map(String::from),
                    model: msg
                        .get("model")
                        .and_then(|value| value.as_str())
                        .map(String::from),
                    model_cleared: msg
                        .get("model_cleared")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    thinking: msg
                        .get("thinking")
                        .and_then(|value| value.as_str())
                        .map(String::from),
                    thinking_cleared: msg
                        .get("thinking_cleared")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    permission_mode: msg
                        .get("permission_mode")
                        .and_then(|value| value.as_str())
                        .map(String::from),
                    plan_mode: msg.get("plan_mode").and_then(|value| value.as_bool()),
                    swarm_mode: msg.get("swarm_mode").and_then(|value| value.as_bool()),
                    allowed_tools: msg
                        .get("allowed_tools")
                        .and_then(|value| value.as_array())
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(|value| value.as_str().map(String::from))
                                .collect()
                        }),
                    allowed_tools_cleared: msg
                        .get("allowed_tools_cleared")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                });
            }

            "usage" | "usage_update" => {
                if let Some(main) = msg.get("main") {
                    if let Ok(u) = serde_json::from_value::<UsageSnapshot>(main.clone()) {
                        if let Some(sid) = self.event_session_id.clone() {
                            self.session_main_usage.insert(sid, u.clone());
                        }
                        // Mirror under the selected id when the event rides a
                        // linked identity, so per-session lookups keyed by
                        // either id see the freshest numbers.
                        if current_session_event && !self.session_id.is_empty() {
                            self.session_main_usage
                                .insert(self.session_id.clone(), u.clone());
                        }
                        cmds.extend(self.add_usage_log_if_milestone(&u));
                        if current_session_event {
                            self.budget_pct = u.usage_pct;
                            cmds.push(UiCommand::UpdateStatusBar {
                                provider: None,
                                model: None,
                                turn: None,
                                budget_pct: Some(u.usage_pct),
                                autonomy: None,
                                session_id: self.event_session_id.clone(),
                                external_agent: None,
                            });
                            self.main_usage = Some(u);
                        }
                    }
                }
                if let Some(presence) = msg.get("presence") {
                    if let Ok(u) = serde_json::from_value::<UsageSnapshot>(presence.clone()) {
                        self.presence_usage = Some(u);
                    }
                }
                cmds.push(self.build_usage_command_for_session(self.event_session_id.as_deref()));
            }

            "display_ready" => {
                let display_id = msg["display_id"].as_u64().unwrap_or(0);
                let width = msg["width"].as_u64().unwrap_or(0);
                let height = msg["height"].as_u64().unwrap_or(0);
                cmds.extend(self.add_log(
                    "info",
                    &format!("Display :{} ready", display_id),
                    None,
                    "system",
                ));
                if !self.known_displays.contains(&display_id) {
                    self.known_displays.push(display_id);
                }
                cmds.push(UiCommand::AddDisplay {
                    display_id,
                    width,
                    height,
                });
            }

            "display_taken" => {
                let id = msg["display_id"].as_u64().unwrap_or(0);
                cmds.extend(self.add_log(
                    "info",
                    &format!("Display :{} in use", id),
                    None,
                    "system",
                ));
            }

            "display_released" => {
                let id = msg["display_id"].as_u64().unwrap_or(0);
                let note = msg["note"].as_str().unwrap_or("");
                let text = if note.is_empty() {
                    format!("Display :{} released", id)
                } else {
                    format!("Display :{} released: {}", id, note)
                };
                cmds.extend(self.add_log("info", &text, None, "system"));
            }

            // Live CU action-visualization events: consumed by the plain-JS
            // Live-tab overlay layer (45b-cu-overlays.js), not by this app
            // state. Swallow them here so the unknown-event catch-all below
            // doesn't dump one debug log line per executed agent action.
            "cu_action" => {}

            "recording_started" => {
                let stream = msg["stream_name"].as_str().unwrap_or("").to_string();
                cmds.extend(self.add_log(
                    "info",
                    &format!("Recording started: {}", stream),
                    None,
                    "system",
                ));
                if !self.known_recordings.contains(&stream) {
                    self.known_recordings.push(stream.clone());
                }
                cmds.push(UiCommand::AddRecording {
                    stream_name: stream,
                });
            }

            "recording_stopped" => {
                let stream = msg["stream_name"].as_str().unwrap_or("").to_string();
                cmds.extend(self.add_log(
                    "info",
                    &format!("Recording stopped: {}", stream),
                    None,
                    "system",
                ));
                self.known_recordings.retain(|s| s != &stream);
                cmds.push(UiCommand::RemoveRecording {
                    stream_name: stream,
                });
            }

            "recording_deleted" => {
                let stream = msg["stream_name"].as_str().unwrap_or("").to_string();
                cmds.extend(self.add_log(
                    "info",
                    &format!("Recording deleted: {}", stream),
                    None,
                    "system",
                ));
                self.known_recordings.retain(|s| s != &stream);
                cmds.push(UiCommand::DeleteRecording {
                    stream_name: stream,
                });
            }

            "recording_error" => {
                let stream = msg["stream_name"].as_str().unwrap_or("").to_string();
                let message = msg["message"].as_str().unwrap_or("").to_string();
                cmds.extend(self.add_log(
                    "warn",
                    &format!("Recording error ({}): {}", stream, message),
                    None,
                    "system",
                ));
                cmds.push(UiCommand::RecordingError {
                    stream_name: stream,
                    message,
                });
            }

            "session_started" => {
                let session_id = msg["session_id"].as_str().unwrap_or("").to_string();
                let task = msg["task"].as_str().map(|s| s.to_string());
                self.session_id = session_id.clone();
                cmds.extend(self.add_log(
                    "info",
                    &format!("Session started: {}", session_id),
                    None,
                    "system",
                ));
                cmds.push(UiCommand::SessionStarted { session_id, task });
            }

            "session_identity" => {
                // Browser JS keeps the richer wrapper ↔ backend-native id
                // map for its own views; the reducer records the link so
                // current-session matching survives external re-keys. No
                // activity noise is emitted.
                let session_id = msg["session_id"].as_str().unwrap_or("").trim().to_string();
                let backend_id = msg["backend_session_id"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !session_id.is_empty() && !backend_id.is_empty() && session_id != backend_id {
                    self.session_identity_links
                        .entry(session_id.clone())
                        .or_default()
                        .insert(backend_id.clone());
                    self.session_identity_links
                        .entry(backend_id)
                        .or_default()
                        .insert(session_id);
                }
            }

            "session_attached" => {
                let session_id = msg["session_id"].as_str().unwrap_or("").to_string();
                let source = msg["source"].as_str().unwrap_or("").to_string();
                self.session_id = session_id.clone();
                cmds.extend(self.add_log(
                    "info",
                    &format!("Session attached: {} ({})", session_id, source),
                    None,
                    "system",
                ));
                cmds.push(UiCommand::SessionAttached { session_id, source });
            }

            "session_ended" => {
                let session_id = msg["session_id"].as_str().unwrap_or("").to_string();
                let reason = msg["reason"].as_str().unwrap_or("").to_string();
                let error_kind = msg["error_kind"].as_str().map(|s| s.to_string());
                if current_session_event {
                    self.phase = "idle".to_string();
                    cmds.push(UiCommand::SetPhase {
                        phase: "idle".into(),
                    });
                }
                if self.session_id == session_id {
                    self.session_id.clear();
                }
                cmds.extend(self.add_log(
                    "info",
                    &format!("Session ended: {} — {}", session_id, reason),
                    None,
                    "system",
                ));
                cmds.push(UiCommand::SessionEnded {
                    session_id,
                    reason,
                    error_kind,
                });
            }

            "debug_screen_ready" => {
                let display_id = msg["display_id"].as_u64().unwrap_or(0);
                cmds.extend(self.add_log(
                    "info",
                    &format!("Debug screen ready on :{}", display_id),
                    None,
                    "system",
                ));
                cmds.push(UiCommand::DebugScreenReady { display_id });
            }

            "debug_screen_torn_down" => {
                let display_id = msg["display_id"].as_u64().unwrap_or(0);
                cmds.extend(self.add_log(
                    "info",
                    &format!("Debug screen :{} torn down", display_id),
                    None,
                    "system",
                ));
                cmds.push(UiCommand::DebugScreenTornDown);
            }

            "command_result" => {
                let ok = msg["ok"].as_bool().unwrap_or(false);
                let action = msg["action"].as_str().unwrap_or("");
                let message = msg["message"].as_str().unwrap_or("");
                let level = if ok { "detail" } else { "error" };
                cmds.extend(self.add_log(
                    level,
                    &format!("[{}] {}", action, message),
                    None,
                    "system",
                ));
            }

            "presence_log" => {
                let level = msg["level"].as_str().unwrap_or("info");
                let message = msg["message"].as_str().unwrap_or("");
                cmds.extend(self.add_log(level, message, None, "presence"));
            }

            "presence_usage_update" => {
                let u = UsageSnapshot {
                    provider: msg["provider"].as_str().unwrap_or("").to_string(),
                    model: msg["model"].as_str().unwrap_or("").to_string(),
                    tokens_used: msg["total_tokens"].as_u64().unwrap_or(0),
                    context_window: msg["context_window"].as_u64().unwrap_or(0),
                    hard_context_window: msg["hard_context_window"].as_u64(),
                    usage_pct: msg["usage_pct"].as_f64().unwrap_or(0.0),
                    prompt_tokens: msg["prompt_tokens"].as_u64().unwrap_or(0),
                    completion_tokens: msg["completion_tokens"].as_u64().unwrap_or(0),
                    cached_tokens: msg["cached_tokens"].as_u64().unwrap_or(0),
                    cache_creation_tokens: msg["cache_creation_tokens"].as_u64().unwrap_or(0),
                };
                self.presence_usage = Some(u);
                cmds.push(self.build_usage_command());
            }

            "live_usage_update" => {
                self.live_usage = Some(LiveUsageSnapshot {
                    provider: msg["provider"].as_str().unwrap_or("").to_string(),
                    model: msg["model"].as_str().unwrap_or("").to_string(),
                    input_tokens: msg["input_tokens"].as_u64().unwrap_or(0),
                    output_tokens: msg["output_tokens"].as_u64().unwrap_or(0),
                    cached_tokens: msg["cached_tokens"].as_u64().unwrap_or(0),
                    total_tokens: msg["total_tokens"].as_u64().unwrap_or(0),
                    thinking_tokens: msg["thinking_tokens"].as_u64().unwrap_or(0),
                    input_text_tokens: msg["input_text_tokens"].as_u64().unwrap_or(0),
                    input_audio_tokens: msg["input_audio_tokens"].as_u64().unwrap_or(0),
                    input_image_tokens: msg["input_image_tokens"].as_u64().unwrap_or(0),
                    cached_text_tokens: msg["cached_text_tokens"].as_u64().unwrap_or(0),
                    cached_audio_tokens: msg["cached_audio_tokens"].as_u64().unwrap_or(0),
                    cached_image_tokens: msg["cached_image_tokens"].as_u64().unwrap_or(0),
                    output_text_tokens: msg["output_text_tokens"].as_u64().unwrap_or(0),
                    output_audio_tokens: msg["output_audio_tokens"].as_u64().unwrap_or(0),
                });
                cmds.push(self.build_usage_command());
            }

            "user_transcript" => {
                let text = msg["text"].as_str().unwrap_or("");
                cmds.extend(self.add_log("presence", &format!("[You] {}", text), None, "live"));
            }

            "human_response_sent" => {
                cmds.extend(self.add_log("detail", "Human response sent", None, "system"));
            }

            "safety_cap_reached" => {
                cmds.extend(self.add_log("error", "Safety cap reached", None, "system"));
                cmds.push(UiCommand::SetPhase {
                    phase: "done".into(),
                });
                self.phase = "done".to_string();
            }

            "log_entry" => {
                let level = msg["level"].as_str().unwrap_or("info");
                let source = msg["source"].as_str().unwrap_or("system");
                let content = msg["content"].as_str().unwrap_or("");
                let turn = msg["turn"].as_u64();
                let user_turn_index = msg["user_turn_index"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok());
                let user_turn_revision = msg["user_turn_revision"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok());
                let superseded = msg["superseded"].as_bool().unwrap_or(false);
                let replacement_for_user_turn_index = msg["replacement_for_user_turn_index"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok());
                let kind = msg["kind"].as_str();
                cmds.extend(self.add_log_with_metadata(
                    level,
                    content,
                    turn,
                    source,
                    Vec::new(),
                    kind,
                    None,
                    None,
                    None,
                    user_turn_index,
                    user_turn_revision,
                    superseded,
                    replacement_for_user_turn_index,
                ));
            }

            "user_message_rewind" => {
                let session_id = msg
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let user_turn_index = msg["user_turn_index"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let turns_removed = msg["turns_removed"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                if user_turn_index > 0 && turns_removed > 0 {
                    self.mark_log_buffer_rewound(
                        session_id.as_deref(),
                        user_turn_index,
                        turns_removed,
                    );
                    cmds.push(UiCommand::MarkActivityContextRewind {
                        session_id: session_id.clone(),
                        user_turn_index,
                        turns_removed,
                    });
                }
                let content = if turns_removed == 1 {
                    "Rewound 1 user turn; overwritten entries are no longer active context."
                        .to_string()
                } else {
                    format!(
                        "Rewound {turns_removed} user turns; overwritten entries are no longer active context."
                    )
                };
                cmds.extend(self.add_log_with_metadata(
                    "warn",
                    &content,
                    None,
                    "system",
                    Vec::new(),
                    Some("rollback_marker"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    false,
                    None,
                ));
            }

            "file_changed" => {
                let path = msg["path"].as_str().unwrap_or("").to_string();
                let kind = msg["kind"].as_str().unwrap_or("modified").to_string();
                let added = msg["lines_added"].as_u64().unwrap_or(0);
                let removed = msg["lines_removed"].as_u64().unwrap_or(0);

                self.changed_files.insert(
                    path.clone(),
                    FileChangeEntry {
                        kind: kind.clone(),
                        lines_added: added,
                        lines_removed: removed,
                    },
                );

                cmds.extend(self.add_log(
                    "detail",
                    &format!(
                        "{} {} (+{}/-{})",
                        match kind.as_str() {
                            "created" => "+",
                            "deleted" => "-",
                            _ => "*",
                        },
                        path,
                        added,
                        removed
                    ),
                    None,
                    "fs",
                ));

                cmds.push(UiCommand::FileChanged {
                    path,
                    kind,
                    lines_added: added,
                    lines_removed: removed,
                });
            }

            // ---- Upload store events ----
            //
            // Server broadcasts one `upload_ready` after `POST /api/upload`
            // finishes, and `upload_deleted` after `DELETE /api/uploads/<id>`.
            // We pass the full descriptor through to JS so it can render the
            // pending-attachments row without round-tripping to the
            // `/api/uploads` list endpoint.
            "upload_ready" => {
                let descriptor = msg
                    .get("descriptor")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let name = descriptor
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("(upload)");
                let dest = descriptor
                    .get("destination")
                    .and_then(|v| v.as_str())
                    .unwrap_or("task");
                cmds.extend(self.add_log(
                    "detail",
                    &format!("upload ready: {} ({})", name, dest),
                    None,
                    "fs",
                ));
                cmds.push(UiCommand::UploadReady { descriptor });
            }
            "upload_deleted" => {
                let id = msg
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                cmds.extend(self.add_log("detail", &format!("upload deleted: {}", id), None, "fs"));
                cmds.push(UiCommand::UploadDeleted { id });
            }

            // ---- Session history events (rollback / redo / prune) ----
            //
            // The authoritative timeline lives on the server. These events
            // are just a signal that it changed — the JS layer re-fetches
            // `/api/session/current/history` and re-renders the Timeline UI.
            // We also surface short log entries at `detail` verbosity so
            // users can trace rollback/redo chronologically in the Activity
            // log.
            "snapshot_created" => {
                let id = msg["round_id"].as_u64().unwrap_or(0);
                cmds.push(UiCommand::HistoryChanged);
                cmds.extend(self.add_log(
                    "detail",
                    &format!("Snapshot created (round {})", id),
                    None,
                    "fs",
                ));
            }
            "rolled_back" => {
                let from = msg["from_id"].as_u64().unwrap_or(0);
                let to = msg["to_id"].as_u64().unwrap_or(0);
                let n = msg["files_reverted"].as_u64().unwrap_or(0);
                cmds.push(UiCommand::HistoryChanged);
                cmds.extend(self.add_log(
                    "info",
                    &format!(
                        "Rolled back from round {} to round {} ({} files reverted)",
                        from, to, n
                    ),
                    None,
                    "fs",
                ));
            }
            // Conversation-side rollback. Fired in addition to (or instead
            // of) `rolled_back` when the user asked to revert the agent's
            // memory. The backend distinguishes two methods: "truncated"
            // means the provider supports in-place truncation; "session-
            // reset" means we had to scrap the whole session (Claude Code,
            // Gemini) — surface the heavier warning for that case.
            "conversation_rolled_back" => {
                let round_id = msg["round_id"].as_str().unwrap_or("").to_string();
                let turns_removed = msg["turns_removed"].as_u64().unwrap_or(0);
                let backend = msg["backend"].as_str().unwrap_or("").to_string();
                let method = msg["method"].as_str().unwrap_or("truncated").to_string();
                let summary = if method == "session-reset" {
                    format!(
                        "Session reset for {} ({} turns lost)",
                        backend, turns_removed
                    )
                } else {
                    format!("Conversation rolled back ({} turns removed)", turns_removed)
                };
                // round_id is kept in the message for future use (e.g.
                // correlating with the timeline); we don't currently need
                // it for the log text itself.
                let _ = round_id;
                cmds.extend(self.add_log("warn", &summary, None, "system"));
            }
            "redone" => {
                let to = msg["to_id"].as_u64().unwrap_or(0);
                cmds.push(UiCommand::HistoryChanged);
                cmds.extend(self.add_log("info", &format!("Redone to round {}", to), None, "fs"));
            }
            "history_pruned" => {
                let removed = msg["branches_removed"].as_u64().unwrap_or(0);
                let bytes = msg["bytes_freed"].as_u64().unwrap_or(0);
                let mb = bytes as f64 / (1024.0 * 1024.0);
                cmds.push(UiCommand::HistoryChanged);
                cmds.extend(self.add_log(
                    "info",
                    &format!(
                        "History pruned: {} branches removed, {:.1} MB freed",
                        removed, mb
                    ),
                    None,
                    "fs",
                ));
            }
            // ---- Peer registry push events ----
            //
            // Forwarded as opaque JSON: the WASM layer doesn't interpret
            // the snapshot — it hands it to JS, which treats it as the
            // same shape as a `/api/peers` list entry (one update path
            // for both surfaces).
            "peer_added" => {
                cmds.push(UiCommand::PeerAdded {
                    peer: msg["peer"].clone(),
                });
            }

            "peer_removed" => {
                cmds.push(UiCommand::PeerRemoved {
                    id: msg["id"].as_str().unwrap_or("").to_string(),
                });
            }

            "peer_state_changed" => {
                cmds.push(UiCommand::PeerStateChanged {
                    peer: msg["peer"].clone(),
                });
            }

            // ---- Per-peer event stream (phase B) ----
            //
            // Wraps a peer's PeerEvent for per-host rendering. The
            // WASM layer can't `use crate::peer::PeerEvent` from
            // intendant's binary (cross-crate boundary), so dispatch
            // happens on the inner JSON's `event` discriminator. Each
            // emitted UiCommand carries the peer's id as a typed
            // first-class field (vs. the legacy `c.host_id = hostId`
            // mutation hack the secondary path uses) so JS routes
            // straightforwardly per-host.
            "peer_event_forwarded" => {
                let host_id = msg["peer_id"].as_str().unwrap_or("").to_string();
                let payload = &msg["payload"];
                cmds.extend(render_peer_event(&host_id, payload));
            }

            // Known JS-handled/ignored daemon events — see the
            // `JS_HANDLED_EVENTS` doc for why they must be swallowed here
            // and how the list is pinned against the daemon vocabulary.
            e if JS_HANDLED_EVENTS.contains(&e) => {}

            _ => {
                // Genuinely unknown events (new daemon broadcasts this build
                // predates): only pay the full-message serialization when the
                // current verbosity would actually show a debug row, and
                // truncate the preview — an unbounded payload otherwise sits
                // invisibly in the capped buffer. Entries received while
                // verbosity is above debug are dropped rather than buffered;
                // switching to debug surfaces unknown events from then on.
                if visible_levels(&self.verbosity).contains(&"debug") {
                    let preview = serde_json::to_string(msg).unwrap_or_default();
                    const UNKNOWN_EVENT_PREVIEW_MAX: usize = 512;
                    let mut end = preview.len().min(UNKNOWN_EVENT_PREVIEW_MAX);
                    while end > 0 && !preview.is_char_boundary(end) {
                        end -= 1;
                    }
                    let suffix = if end < preview.len() {
                        "…(truncated)"
                    } else {
                        ""
                    };
                    let text = format!("[{}] {}{}", event, &preview[..end], suffix);
                    cmds.extend(self.add_log("debug", &text, None, "system"));
                }
            }
        }

        // Clear replay timestamp override so subsequent live calls revert
        // to wallclock.
        self.replay_ts = None;
        self.event_session_id = None;
        cmds
    }

    fn mark_log_buffer_rewound(
        &mut self,
        session_id: Option<&str>,
        user_turn_index: u32,
        turns_removed: u32,
    ) {
        let end_turn = user_turn_index
            .saturating_add(turns_removed)
            .saturating_sub(1);
        let mut in_rewound_region = false;
        for entry in &mut self.log_buffer {
            if let Some(sid) = session_id {
                if entry.session_id.as_deref() != Some(sid) {
                    continue;
                }
            }
            if entry.kind.as_deref() == Some("rollback_marker") {
                continue;
            }
            if let Some(turn) = entry.user_turn_index {
                if !in_rewound_region && turn >= user_turn_index && turn <= end_turn {
                    in_rewound_region = true;
                } else if in_rewound_region && turn > end_turn {
                    break;
                }
            }
            if in_rewound_region {
                entry.superseded = true;
            }
        }
    }

    fn current_event_matches_selected_session(&self) -> bool {
        match self.event_session_id.as_deref() {
            Some(sid) if !self.session_id.is_empty() => {
                sid == self.session_id || self.same_identity_group(sid, &self.session_id)
            }
            _ => true,
        }
    }

    /// True when two session ids name the same conversation through
    /// `session_identity` links (Intendant id ↔ backend-native id, possibly
    /// via a shared intermediate). Small breadth-first walk — groups hold a
    /// handful of ids at most.
    fn same_identity_group(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut queue: Vec<&str> = vec![a];
        while let Some(id) = queue.pop() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(linked) = self.session_identity_links.get(id) {
                for next in linked {
                    if next == b {
                        return true;
                    }
                    if !seen.contains(next.as_str()) {
                        queue.push(next);
                    }
                }
            }
        }
        false
    }

    /// Add a log entry, respecting verbosity. Returns AddLogEntry command if visible.
    fn add_log(
        &mut self,
        level: &str,
        content: &str,
        turn: Option<u64>,
        source: &str,
    ) -> Vec<UiCommand> {
        self.add_log_with_images(level, content, turn, source, Vec::new())
    }

    /// Add a log entry with optional images, respecting verbosity.
    ///
    /// When `self.replay_ts` is set (during replay), that timestamp is used
    /// for the emitted entry instead of the wallclock.  Callers in live mode
    /// leave `replay_ts` as `None` so wallclock is used as before.
    fn add_log_with_images(
        &mut self,
        level: &str,
        content: &str,
        turn: Option<u64>,
        source: &str,
        images: Vec<String>,
    ) -> Vec<UiCommand> {
        self.add_log_with_metadata(
            level, content, turn, source, images, None, None, None, None, None, None, false, None,
        )
    }

    #[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
    fn add_log_with_metadata(
        &mut self,
        level: &str,
        content: &str,
        turn: Option<u64>,
        source: &str,
        images: Vec<String>,
        kind: Option<&str>,
        output_id: Option<String>,
        item_id: Option<String>,
        message_uuid: Option<String>,
        user_turn_index: Option<u32>,
        user_turn_revision: Option<u32>,
        superseded: bool,
        replacement_for_user_turn_index: Option<u32>,
    ) -> Vec<UiCommand> {
        // Preserve replay timestamps verbatim. The browser owns compact label
        // formatting; this value also backs the timestamp tooltip.
        let ts = self.replay_ts.clone().unwrap_or_else(current_time_str);
        let source_str = source_label(source).to_string();
        let is_collapsible = !images.is_empty()
            || content.split('\n').count() > COLLAPSE_LINE_THRESHOLD
            || content.len() > COLLAPSE_CHAR_THRESHOLD;
        let kind_string = kind.map(str::to_string);
        let discardable_output = kind == Some("agent_output") && output_id.is_some();
        let buffered_content = if discardable_output {
            String::new()
        } else {
            content.to_string()
        };

        let entry = LogEntry {
            ts: ts.clone(),
            level: level.to_string(),
            source: source_str.clone(),
            session_id: self.event_session_id.clone(),
            content: buffered_content,
            kind: kind_string.clone(),
            output_id: output_id.clone(),
            item_id: item_id.clone(),
            message_uuid: message_uuid.clone(),
            collapsible: is_collapsible,
            turn,
            user_turn_index,
            user_turn_revision,
            superseded,
            replacement_for_user_turn_index,
        };
        self.log_buffer.push_back(entry);

        // Cap buffer (VecDeque: O(1), vs the old Vec::remove(0) memmove)
        if self.log_buffer.len() > MAX_LOG_ENTRIES {
            self.log_buffer.pop_front();
        }

        let visible = visible_levels(&self.verbosity);
        if !visible.contains(&level) {
            return vec![];
        }

        let mut cmds = Vec::new();
        if let Some(t) = turn {
            cmds.push(UiCommand::AddTurnSeparator { turn: t });
        }
        cmds.push(UiCommand::AddLogEntry {
            ts,
            level: level.to_string(),
            source: source_str,
            content: content.to_string(),
            session_id: self.event_session_id.clone(),
            kind: kind_string,
            output_id,
            item_id,
            message_uuid,
            collapsible: is_collapsible,
            turn: None, // separator already emitted
            user_turn_index,
            user_turn_revision,
            superseded,
            replacement_for_user_turn_index,
            images,
        });
        cmds
    }

    fn add_usage_log_if_milestone(&mut self, usage: &UsageSnapshot) -> Vec<UiCommand> {
        let Some(band) = usage_log_band(usage) else {
            return Vec::new();
        };
        let key = self
            .event_session_id
            .as_deref()
            .filter(|sid| !sid.is_empty())
            .unwrap_or("__global__")
            .to_string();
        let previous = self.usage_log_bands.get(&key).copied();
        let should_log = match previous {
            None => true,
            Some(prev) => band > prev || band.saturating_add(10) <= prev,
        };
        if !should_log {
            return Vec::new();
        }

        self.usage_log_bands.insert(key, band);
        self.add_log(
            "detail",
            &format!(
                "tokens: {} / {} ({:.1}%)",
                format_number(usage.tokens_used),
                format_number(usage.context_window),
                usage.usage_pct
            ),
            None,
            "system",
        )
    }

    /// Update live model usage and return commands to re-render the Usage tab.
    pub fn update_live_usage(&mut self, usage: LiveUsageSnapshot) -> Vec<UiCommand> {
        self.live_usage = Some(usage);
        vec![self.build_usage_command()]
    }

    /// Build an UpdateUsage command from current state.
    fn build_usage_command(&self) -> UiCommand {
        let selected_session = (!self.session_id.is_empty()).then_some(self.session_id.as_str());
        self.build_usage_command_for_session(selected_session)
    }

    fn build_usage_command_for_session(&self, session_id: Option<&str>) -> UiCommand {
        // Strict per-session resolution: an explicitly named session gets
        // its own cached usage or nothing — falling back to the global
        // snapshot here re-emitted the previously selected session's
        // numbers tagged as the named one. `None` (no session context)
        // keeps the aggregate/global snapshot for the single-session path.
        let selected_main = match session_id {
            Some(sid) => self.session_main_usage.get(sid),
            None => self.main_usage.as_ref(),
        };
        let main_json = selected_main.and_then(|u| serde_json::to_string(u).ok());
        let presence_json = self
            .presence_usage
            .as_ref()
            .and_then(|u| serde_json::to_string(u).ok());
        let live_json = self
            .live_usage
            .as_ref()
            .and_then(|u| serde_json::to_string(u).ok());

        // Cost calculation
        let cost_json = {
            let mut summary = CostSummary::default();
            if let Some(u) = selected_main {
                if let Some(pricing) = find_pricing(&u.model) {
                    let cost = calculate_cost(
                        u.prompt_tokens,
                        u.completion_tokens,
                        u.cached_tokens,
                        u.cache_creation_tokens,
                        &pricing,
                    );
                    summary.total += cost.total;
                    summary.lines.push(CostLine {
                        label: "Main Model".into(),
                        model: u.model.clone(),
                        cost: cost.total,
                        input_cost: cost.input_cost,
                        output_cost: cost.output_cost,
                    });
                }
            }
            if let Some(ref u) = self.presence_usage {
                if let Some(pricing) = find_pricing(&u.model) {
                    let cost = calculate_cost(
                        u.prompt_tokens,
                        u.completion_tokens,
                        u.cached_tokens,
                        u.cache_creation_tokens,
                        &pricing,
                    );
                    summary.total += cost.total;
                    summary.lines.push(CostLine {
                        label: "Presence Model".into(),
                        model: u.model.clone(),
                        cost: cost.total,
                        input_cost: cost.input_cost,
                        output_cost: cost.output_cost,
                    });
                }
            }
            if let Some(ref u) = self.live_usage {
                if let Some(cost) = calculate_live_cost(u) {
                    summary.total += cost.total;
                    summary.lines.push(CostLine {
                        label: "Live Model".into(),
                        model: u.model.clone(),
                        cost: cost.total,
                        input_cost: cost.input_cost,
                        output_cost: cost.output_cost,
                    });
                }
            }
            if summary.lines.is_empty() {
                None
            } else {
                serde_json::to_string(&summary).ok()
            }
        };

        let history_json = if self.token_history.is_empty() {
            None
        } else {
            serde_json::to_string(&self.token_history).ok()
        };

        UiCommand::UpdateUsage {
            session_id: session_id.map(str::to_string),
            main_json,
            presence_json,
            live_json,
            cost_json,
            history_json,
        }
    }

    /// Process an approval action. Returns commands to send to server + update UI.
    pub fn approve_action(&mut self, action: &str) -> Option<(u64, Vec<UiCommand>)> {
        let id = self.pending_approval_id.take()?;
        let mut cmds = vec![
            UiCommand::HideAllPanels,
            UiCommand::SetPhase {
                phase: "running".into(),
            },
        ];
        cmds.extend(self.add_log("info", &format!("Action: {}", action), None, "system"));
        self.phase = "running".to_string();
        Some((id, cmds))
    }

    /// Process a human response. Returns commands.
    pub fn human_response(&mut self, text: &str) -> Vec<UiCommand> {
        let mut cmds = vec![
            UiCommand::HideAllPanels,
            UiCommand::SetPhase {
                phase: "thinking".into(),
            },
        ];
        cmds.extend(self.add_log("info", &format!("Response: {}", text), None, "system"));
        self.phase = "thinking".to_string();
        cmds
    }

    /// Process a follow-up message. Returns commands.
    pub fn follow_up(&mut self, text: &str) -> Vec<UiCommand> {
        let mut cmds = vec![
            UiCommand::HideAllPanels,
            UiCommand::SetPhase {
                phase: "thinking".into(),
            },
        ];
        cmds.extend(self.add_log("info", &format!("Follow-up: {}", text), None, "system"));
        self.phase = "thinking".to_string();
        cmds
    }

    /// Get the current pending approval id.
    pub fn pending_approval_id(&self) -> Option<u64> {
        self.pending_approval_id
    }

    /// Get the current pending structured-question id.
    pub fn pending_question_id(&self) -> Option<u64> {
        self.pending_question_id
    }

    /// Build the `answer_question` control message for the pending
    /// question. `answers` is the `{question text → answer}` JSON object
    /// assembled by the panel. Clears the pending id.
    pub fn process_question_answer(
        &mut self,
        answers: serde_json::Value,
    ) -> Option<serde_json::Value> {
        let id = self.pending_question_id.take()?;
        self.phase = "running_agent".to_string();
        Some(serde_json::json!({
            "action": "answer_question",
            "id": id,
            "answers": answers,
        }))
    }
}

// ── Helpers ────────────────────────────────────────────────────────

// Agent output parsing is shared with the native TUI/MCP paths and lives in
// `presence_core::format` so there is exactly one parser for both targets.
// It is re-exported here so the existing call sites below don't need to
// qualify `presence_core::` at every use.
pub use presence_core::{format_agent_output, FormattedOutput};

/// Truncate a string to `max` characters, appending an ellipsis if truncated.
/// Char-boundary safe so we never split in the middle of a UTF-8 codepoint.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{}\u{2026}", cut)
    }
}

/// Translate one peer-emitted [`crate::peer::PeerEvent`] (in JSON form
/// — WASM can't import the type across the crate boundary) into zero
/// or more [`UiCommand`]s tagged with the originating peer's id.
///
/// Most variants render as host-tagged log entries via `UiCommand::PeerLog`
/// — the lean PeerEvent vocabulary doesn't carry the source-level richness
/// AppEvent does, so log entries pull `level` and `source` either from
/// the event's own fields (Log) or from synthetic mappings (ActivityKind
/// → source, MessageRole → level, etc.). The four variants that get
/// typed UiCommands of their own (`PeerUsage`, `PeerApprovalRequested`,
/// `PeerApprovalResolved`) feed dedicated dashboard surfaces (Stats
/// host picker, per-peer pending approvals).
///
/// Variants intentionally dropped:
/// - `connected`/`disconnected`/`status_changed` are already covered by
///   the registry's `PeerAdded`/`PeerRemoved`/`PeerStateChanged` push
///   events — surfacing them again here would duplicate.
/// - `task_update` has no per-peer task list yet to render into.
pub fn render_peer_event(host_id: &str, payload: &serde_json::Value) -> Vec<UiCommand> {
    let event = payload["event"].as_str().unwrap_or("");
    let now = current_time_str();
    let host = host_id.to_string();
    match event {
        // Connection lifecycle covered by PeerStateChanged.
        "connected" | "disconnected" | "status_changed" => vec![],

        "log" => {
            let ts = payload["ts"].as_str().unwrap_or(&now).to_string();
            let level = payload["level"].as_str().unwrap_or("info").to_string();
            let source = payload["source"].as_str().unwrap_or("peer").to_string();
            let content = payload["message"].as_str().unwrap_or("").to_string();
            vec![UiCommand::PeerLog {
                host_id: host,
                ts,
                level,
                source,
                content,
            }]
        }

        "approval_requested" => {
            let req = &payload["request"];
            let id = req["request_id"].as_str().unwrap_or("").to_string();
            let command = req["preview"].as_str().unwrap_or("").to_string();
            let category = req["category"].as_str().unwrap_or("").to_string();
            let session_id = req["session_id"].as_str().map(str::to_string);
            vec![UiCommand::PeerApprovalRequested {
                host_id: host,
                id,
                command,
                category,
                session_id,
            }]
        }

        "approval_resolved" => {
            let id = payload["request_id"].as_str().unwrap_or("").to_string();
            vec![UiCommand::PeerApprovalResolved { host_id: host, id }]
        }

        "usage" => {
            let snapshot = payload["snapshot"].clone();
            vec![UiCommand::PeerUsage {
                host_id: host,
                snapshot,
            }]
        }

        "activity_started" => {
            // Synthetic source from kind so the per-peer log threads
            // multi-turn activities under a meaningful column.
            let kind = payload["kind"].as_str().unwrap_or("activity");
            let label = payload["label"].as_str().unwrap_or("").to_string();
            vec![UiCommand::PeerLog {
                host_id: host,
                ts: now,
                level: "info".to_string(),
                source: peer_activity_source(kind).to_string(),
                content: label,
            }]
        }

        "activity_progress" => {
            let text = payload["text"].as_str().unwrap_or("");
            if text.is_empty() {
                // Heartbeat per PeerEvent::ActivityProgress docs — drop.
                return vec![];
            }
            vec![UiCommand::PeerLog {
                host_id: host,
                ts: now,
                level: "info".to_string(),
                source: "activity".to_string(),
                content: text.to_string(),
            }]
        }

        "activity_completed" => {
            // Render the outcome compactly. Failed/Cancelled get a
            // warn level so they stand out in the per-peer log.
            let outcome = &payload["outcome"];
            let status = outcome["status"].as_str().unwrap_or("");
            let (level, content) = match status {
                "success" => ("info", "Activity completed".to_string()),
                "failed" => (
                    "warn",
                    format!(
                        "Activity failed: {}",
                        outcome["message"].as_str().unwrap_or("(no message)")
                    ),
                ),
                "cancelled" => ("warn", "Activity cancelled".to_string()),
                "suspended" => (
                    "warn",
                    format!(
                        "Activity suspended: {}",
                        outcome["reason"].as_str().unwrap_or("(no reason)")
                    ),
                ),
                _ => ("info", format!("Activity ended ({status})")),
            };
            vec![UiCommand::PeerLog {
                host_id: host,
                ts: now,
                level: level.to_string(),
                source: "activity".to_string(),
                content,
            }]
        }

        "message" => {
            // Surface text/reasoning content as log entries; non-text
            // content (image, parts) collapses to a placeholder for
            // now since the per-peer log can't render them inline.
            let role = payload["role"].as_str().unwrap_or("assistant");
            let content_obj = &payload["content"];
            let ctype = content_obj["type"].as_str().unwrap_or("");
            let text = match ctype {
                "text" | "reasoning" => content_obj["text"].as_str().unwrap_or("").to_string(),
                "image" => "(image attachment)".to_string(),
                "parts" => "(multi-part content)".to_string(),
                _ => return vec![],
            };
            if text.is_empty() {
                return vec![];
            }
            vec![UiCommand::PeerLog {
                host_id: host,
                ts: now,
                level: peer_message_level(role).to_string(),
                source: peer_message_source(role).to_string(),
                content: text,
            }]
        }

        "capability_engaged" | "capability_released" => {
            let cap = payload["capability"].clone();
            let cap_label = cap["kind"].as_str().unwrap_or("capability").to_string();
            let verb = if event == "capability_engaged" {
                "engaged"
            } else {
                "released"
            };
            vec![UiCommand::PeerLog {
                host_id: host,
                ts: now,
                level: "detail".to_string(),
                source: "capability".to_string(),
                content: format!("{cap_label} {verb}"),
            }]
        }

        // Display availability: log line + model update, so the peer's
        // displays are discoverable (chips / runway / pickers), not just
        // narrated. The daemon-side fold is change-only, so every
        // arrival is a real transition.
        "display_ready" => {
            let display = &payload["display"];
            let display_id = display["display_id"].as_u64().unwrap_or(0) as u32;
            let width = display["width"].as_u64().unwrap_or(0) as u32;
            let height = display["height"].as_u64().unwrap_or(0) as u32;
            vec![
                UiCommand::PeerLog {
                    host_id: host.clone(),
                    ts: now,
                    level: "info".to_string(),
                    source: "display".to_string(),
                    content: format!("display :{display_id} ready ({width}x{height})"),
                },
                UiCommand::PeerDisplayReady {
                    host_id: host,
                    display_id,
                    width,
                    height,
                },
            ]
        }

        "display_lost" => {
            let display_id = payload["display_id"].as_u64().unwrap_or(0) as u32;
            let reason = payload["reason"].as_str().unwrap_or("gone");
            vec![
                UiCommand::PeerLog {
                    host_id: host.clone(),
                    ts: now,
                    level: "info".to_string(),
                    source: "display".to_string(),
                    content: format!("display :{display_id} lost ({reason})"),
                },
                UiCommand::PeerDisplayRemoved {
                    host_id: host,
                    display_id,
                },
            ]
        }

        // Shared-view (visual collaboration) announcements: narrated in
        // the per-peer log only — the folded state itself rides the
        // PeerStateChanged snapshot push (PeerSnapshot.shared_view), so
        // the model/banner update needs no per-event command here.
        "shared_view" => {
            let action = payload["action"].as_str().unwrap_or("show");
            let target = payload["display_target"]
                .as_str()
                .map(str::to_string)
                .or_else(|| {
                    payload["display_id"]
                        .as_u64()
                        .map(|id| format!("display_{id}"))
                })
                .unwrap_or_else(|| "a display".to_string());
            let detail = payload["reason"]
                .as_str()
                .or_else(|| payload["note"].as_str())
                .unwrap_or("");
            let content = match action {
                "hide" => "shared view hidden".to_string(),
                "focus_clear" => "shared-view focus cleared".to_string(),
                "focus" if !detail.is_empty() => format!("agent focusing {target}: {detail}"),
                "focus" => format!("agent focusing {target}"),
                "input_request" | "input" if !detail.is_empty() => {
                    format!("agent requesting input on {target}: {detail}")
                }
                "input_request" | "input" => format!("agent requesting input on {target}"),
                _ if !detail.is_empty() => format!("agent presenting {target}: {detail}"),
                _ => format!("agent presenting {target}"),
            };
            vec![UiCommand::PeerLog {
                host_id: host,
                ts: now,
                level: "info".to_string(),
                source: "display".to_string(),
                content,
            }]
        }

        "session_started" => {
            let session = &payload["session"];
            let label = session["label"].as_str().unwrap_or("");
            let session_id = session["session_id"].as_str().unwrap_or("");
            let content = if label.is_empty() {
                format!("Session started: {session_id}")
            } else {
                format!("Session started: {label} ({session_id})")
            };
            let mut cmds = vec![UiCommand::PeerLog {
                host_id: host.clone(),
                ts: now,
                level: "info".to_string(),
                source: "session".to_string(),
                content,
            }];
            if !session_id.is_empty() {
                cmds.push(UiCommand::PeerSessionUpdated {
                    host_id: host,
                    session: session.clone(),
                });
            }
            cmds
        }

        // Folded per-session snapshot — store-only (no log line: the
        // fold re-emits on every phase/tokens/vitals change and would
        // drown the per-peer log). JS upserts by session.session_id.
        "session_updated" => {
            let session = &payload["session"];
            if session["session_id"].as_str().unwrap_or("").is_empty() {
                return vec![];
            }
            vec![UiCommand::PeerSessionUpdated {
                host_id: host,
                session: session.clone(),
            }]
        }

        "session_ended" => {
            let session_id = payload["session_id"].as_str().unwrap_or("");
            let reason = payload["reason"].as_str().unwrap_or("");
            let mut cmds = vec![UiCommand::PeerLog {
                host_id: host.clone(),
                ts: now,
                level: "info".to_string(),
                source: "session".to_string(),
                content: format!("Session ended ({reason}): {session_id}"),
            }];
            if !session_id.is_empty() {
                cmds.push(UiCommand::PeerSessionEnded {
                    host_id: host,
                    session_id: session_id.to_string(),
                });
            }
            cmds
        }

        // task_update: not surfaced per-peer yet (no task list UI).
        "task_update" => vec![],

        // WebRTC signaling forwarded to the per-peer RTCPeerConnection
        // glue in JS. The `signal` payload is opaque here — JS reads
        // its `kind` field to dispatch to setRemoteDescription /
        // addIceCandidate / close-cleanup.
        "webrtc_signal" => {
            let display_id = payload["display_id"].as_u64().unwrap_or(0) as u32;
            let session_id = payload["session_id"].as_str().unwrap_or("").to_string();
            let signal = payload["signal"].clone();
            if session_id.is_empty() {
                // No session_id means we can't route to the right
                // RTCPeerConnection; drop with a diagnostic log
                // entry so the operator can spot the protocol drift.
                return vec![UiCommand::PeerLog {
                    host_id: host,
                    ts: now,
                    level: "warn".to_string(),
                    source: "webrtc".to_string(),
                    content: format!("WebRTC signal missing session_id: {payload}"),
                }];
            }
            vec![UiCommand::PeerWebRtcSignal {
                host_id: host,
                display_id,
                session_id,
                signal,
            }]
        }

        // Direct browser-to-peer file-transfer signaling. This mirrors
        // `webrtc_signal` but omits display_id because file transfer is
        // daemon-scoped.
        "peer_file_transfer_signal" => {
            let session_id = payload["session_id"].as_str().unwrap_or("").to_string();
            let signal = payload["signal"].clone();
            if session_id.is_empty() {
                return vec![UiCommand::PeerLog {
                    host_id: host,
                    ts: now,
                    level: "warn".to_string(),
                    source: "peer-file-transfer".to_string(),
                    content: format!("Peer file-transfer signal missing session_id: {payload}"),
                }];
            }
            vec![UiCommand::PeerFileTransferSignal {
                host_id: host,
                session_id,
                signal,
            }]
        }

        // Shared browser-to-peer dashboard-control signaling. This
        // intentionally mirrors file-transfer signaling; both are
        // daemon-scoped RTCPeerConnections routed by host/session.
        "peer_dashboard_control_signal" => {
            let session_id = payload["session_id"].as_str().unwrap_or("").to_string();
            let signal = payload["signal"].clone();
            if session_id.is_empty() {
                return vec![UiCommand::PeerLog {
                    host_id: host,
                    ts: now,
                    level: "warn".to_string(),
                    source: "peer-dashboard-control".to_string(),
                    content: format!("Peer dashboard-control signal missing session_id: {payload}"),
                }];
            }
            vec![UiCommand::PeerDashboardControlSignal {
                host_id: host,
                session_id,
                signal,
            }]
        }

        // Unknown / forward-compat: render as a debug log so the user
        // can see something arrived rather than dropping silently.
        other => vec![UiCommand::PeerLog {
            host_id: host,
            ts: now,
            level: "debug".to_string(),
            source: "peer".to_string(),
            content: format!("[{other}] {}", payload),
        }],
    }
}

/// Map a `PeerEvent::ActivityKind` wire string to a per-peer log
/// source label so the activity column groups consistently in the UI.
fn peer_activity_source(kind: &str) -> &'static str {
    match kind {
        "model_turn" => "model",
        "tool_call" => "tool",
        "sub_agent" => "sub-agent",
        "delegated_task" => "task",
        _ => "activity",
    }
}

fn peer_message_level(role: &str) -> &'static str {
    match role {
        "assistant" => "model",
        "user" => "info",
        "system" => "info",
        "tool" => "info",
        _ => "info",
    }
}

fn peer_message_source(role: &str) -> &'static str {
    match role {
        "assistant" => "model",
        "user" => "user",
        "system" => "system",
        "tool" => "tool",
        _ => "peer",
    }
}

/// Format a number with commas (e.g. 1234567 → "1,234,567").
fn format_number(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

fn usage_log_band(usage: &UsageSnapshot) -> Option<u8> {
    if usage.context_window == 0 || !usage.usage_pct.is_finite() || usage.usage_pct < 10.0 {
        return None;
    }
    let pct = usage.usage_pct.clamp(0.0, 100.0);
    if pct >= 95.0 {
        Some(95)
    } else if pct >= 90.0 {
        Some(90)
    } else if pct >= 75.0 {
        Some(75)
    } else {
        Some(((pct / 10.0).floor() as u8) * 10)
    }
}

/// Get current time as HH:MM:SS string.
/// In WASM, uses js_sys::Date. In tests, returns a fixed string.
#[cfg(target_arch = "wasm32")]
fn current_time_str() -> String {
    let d = js_sys::Date::new_0();
    format!(
        "{:02}:{:02}:{:02}",
        d.get_hours(),
        d.get_minutes(),
        d.get_seconds()
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn current_time_str() -> String {
    "00:00:00".to_string()
}

// ── Tests ──────────────────────────────────────────────────────────
