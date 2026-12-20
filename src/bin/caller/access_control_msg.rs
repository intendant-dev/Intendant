//! Caller-side policy helpers that inspect `crate::event::ControlMsg` and
//! caller-coupled tests/helpers extracted from `intendant-access`.

use crate::access::access_policy::{
    profile_allows_dashboard_control_tunnel, profile_allows_operation, PeerOperation,
};
use crate::access::hosted_control::{session_is_hosted_eligible, HostedPreset};
use crate::access::iam::LocalIamState;
use crate::event::ControlMsg;
use std::sync::Arc;

struct CallerRendezvousHook;

impl intendant_access::hooks::RendezvousHook for CallerRendezvousHook {
    fn status_snapshot(&self) -> intendant_access::hooks::RendezvousStatusInfo {
        let status = crate::connect_rendezvous::status_snapshot();
        intendant_access::hooks::RendezvousStatusInfo {
            configured: status.configured,
            phone_service: status.phone_service(),
            rendezvous_url: status.rendezvous_url,
        }
    }

    fn dns_acme_set<'a>(
        &'a self,
        txt_value: &'a str,
    ) -> intendant_access::hooks::BoxFuture<'a, Result<(), String>> {
        Box::pin(crate::connect_rendezvous::dns_acme_set(txt_value))
    }

    fn dns_acme_clear<'a>(&'a self) -> intendant_access::hooks::BoxFuture<'a, Result<(), String>> {
        Box::pin(crate::connect_rendezvous::dns_acme_clear())
    }

    fn publish_fleet_dns_addresses<'a>(
        &'a self,
        addresses: &'a [String],
    ) -> intendant_access::hooks::BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(crate::relay_tunnel::publish_fleet_dns_addresses(addresses))
    }
}

pub(crate) fn register_access_hooks() {
    intendant_access::hooks::register_rendezvous_hook(Arc::new(CallerRendezvousHook));
}

#[allow(dead_code)]
pub fn profile_allows_control_msg(profile: &str, ctrl: &ControlMsg) -> bool {
    if matches!(ctrl, ControlMsg::HostedCertificateWitness { .. }) {
        // This transport-only verb is admitted from an authenticated peer
        // certificate at the gateway edge, independent of general peer
        // control profiles.
        return false;
    }
    if matches!(ctrl, ControlMsg::PeerDashboardControlSignal { .. }) {
        return profile_allows_dashboard_control_tunnel(profile);
    }
    let op = control_msg_operation(ctrl);
    profile_allows_operation(profile, op)
}

pub fn control_msg_operation(ctrl: &ControlMsg) -> PeerOperation {
    match ctrl {
        ControlMsg::Status { .. } => PeerOperation::PresenceRead,
        ControlMsg::Usage => PeerOperation::StatsRead,
        ControlMsg::WebRtcSignal { .. } => PeerOperation::DisplayView,
        // Fallback classification only: gates special-case this variant
        // through `profile_allows_dashboard_control_tunnel` (the tunnel is
        // multi-capability, so its door is any-of, not this single op).
        ControlMsg::PeerDashboardControlSignal { .. } => PeerOperation::SessionInspect,
        // Fallback classification only: the gateway admits this exact
        // transport verb solely from a verified peer identity.
        ControlMsg::HostedCertificateWitness { .. } => PeerOperation::PresenceRead,
        ControlMsg::PeerFileTransferSignal { .. } => PeerOperation::FilesystemRead,
        ControlMsg::RequestDisplayInputAuthority { .. }
        | ControlMsg::ReleaseDisplayInputAuthority { .. }
        | ControlMsg::TakeDisplay { .. }
        | ControlMsg::ReleaseDisplay { .. }
        | ControlMsg::GrantUserDisplay { .. }
        | ControlMsg::RevokeUserDisplay { .. }
        | ControlMsg::ResolveDisplayRequest { .. }
        | ControlMsg::CreateVirtualDisplay { .. }
        | ControlMsg::DestroyVirtualDisplay { .. }
        | ControlMsg::SetDiagnosticsVisualMarker { .. } => PeerOperation::DisplayInput,
        ControlMsg::Input { .. }
        | ControlMsg::FollowUp { .. }
        | ControlMsg::CancelFollowUp { .. } => PeerOperation::Message,
        ControlMsg::StartTask { .. }
        | ControlMsg::CreateSession { .. }
        | ControlMsg::SpawnSubAgent { .. }
        | ControlMsg::ResumeSession { .. }
        | ControlMsg::ForkSessionAtAnchor { .. }
        | ControlMsg::EditUserMessage { .. } => PeerOperation::Task,
        ControlMsg::Approve { .. }
        | ControlMsg::Deny { .. }
        | ControlMsg::Skip { .. }
        | ControlMsg::ApproveAll { .. }
        | ControlMsg::AnswerQuestion { .. }
        | ControlMsg::HoldQuestion { .. } => PeerOperation::Approval,
        // Executable repointing is credential-adjacent, not Settings: the
        // command path decides WHICH binary external-agent sessions run
        // with the owner's credentials and workspace, so it takes the same
        // credentials.manage authority as /api/api-keys (an operation no
        // peer profile grants). POST /api/settings enforces the same rule
        // per-field (`executable_repoint_denials`); `claude_command` has no
        // ControlMsg twin and is covered there alone.
        ControlMsg::SetCodexCommand { .. }
        | ControlMsg::SetCodexManagedCommand { .. }
        | ControlMsg::SetKimiCommand { .. } => PeerOperation::CredentialsManage,
        ControlMsg::SetAutonomy { .. }
        | ControlMsg::SetApprovalRule { .. }
        | ControlMsg::SetExternalAgent { .. }
        | ControlMsg::SetCodexSandbox { .. }
        | ControlMsg::SetCodexApprovalPolicy { .. }
        | ControlMsg::SetCodexModel { .. }
        | ControlMsg::SetCodexReasoningEffort { .. }
        | ControlMsg::SetCodexServiceTier { .. }
        | ControlMsg::SetCodexWebSearch { .. }
        | ControlMsg::SetCodexNetworkAccess { .. }
        | ControlMsg::SetCodexWritableRoots { .. }
        | ControlMsg::SetCodexManagedContext { .. }
        | ControlMsg::SetCodexContextArchive { .. }
        | ControlMsg::ConfigureSessionAgent { .. }
        | ControlMsg::SetClaudeModel { .. }
        | ControlMsg::SetClaudeEffort { .. }
        | ControlMsg::SetClaudePermissionMode { .. }
        | ControlMsg::SetClaudeAllowedTools { .. }
        | ControlMsg::SetKimiModel { .. }
        | ControlMsg::SetKimiThinking { .. }
        | ControlMsg::SetKimiPermissionMode { .. }
        | ControlMsg::SetKimiPlanMode { .. }
        | ControlMsg::SetKimiSwarmMode { .. }
        | ControlMsg::SetKimiAllowedTools { .. }
        | ControlMsg::SetVerbosity { .. } => PeerOperation::Settings,
        ControlMsg::CodexThreadAction { .. }
        | ControlMsg::RenameSession { .. }
        | ControlMsg::StopSession { .. }
        | ControlMsg::RestartSession { .. }
        // Reload-credentials is session lifecycle (interrupt + in-place
        // respawn), not credential access: the respawned backend reads
        // whatever store already exists — the ceremony that WRITES the
        // store is gated on credentials.manage separately.
        | ControlMsg::ReloadCredentials { .. }
        | ControlMsg::ReloadCredentialsAll { .. }
        | ControlMsg::Interrupt { .. } => PeerOperation::SessionManage,
        ControlMsg::Steer { .. } | ControlMsg::CancelSteer { .. } => PeerOperation::Message,
        ControlMsg::ListDisplays => PeerOperation::DisplayView,
        ControlMsg::QueryDetail { .. } => PeerOperation::StatsRead,
        ControlMsg::CreateBrowserWorkspace { .. }
        | ControlMsg::CloseBrowserWorkspace { .. }
        | ControlMsg::AcquireBrowserWorkspace { .. }
        | ControlMsg::ReleaseBrowserWorkspace { .. }
        | ControlMsg::InvokeSkill { .. }
        | ControlMsg::Quit
        | ControlMsg::SetupDebugScreen
        | ControlMsg::TeardownDebugScreen
        | ControlMsg::StartDebugRecording
        | ControlMsg::StopDebugRecording
        | ControlMsg::StartRecording { .. }
        | ControlMsg::StopRecording { .. }
        | ControlMsg::DeleteRecording { .. } => PeerOperation::RuntimeControl,
        ControlMsg::ScheduleControllerRestart { .. }
        | ControlMsg::ControllerTurnComplete { .. }
        | ControlMsg::GetRestartStatus
        | ControlMsg::CancelControllerRestart { .. }
        | ControlMsg::RequestControllerLoopHalt { .. }
        | ControlMsg::ClearControllerLoopHalt
        | ControlMsg::InterveneControllerLoop { .. }
        | ControlMsg::GetControllerLoopStatus => PeerOperation::RuntimeControl,
    }
}

/// Actions whose operation permission is only a coarse floor. These mutate
/// owner-only display state or initiate durable capture, so they additionally
/// require an authenticated owner dashboard at the transport edge. The
/// recording layer separately rejects private and absent displays.
pub fn control_msg_requires_owner_dashboard(ctrl: &ControlMsg) -> bool {
    matches!(
        ctrl,
        ControlMsg::GrantUserDisplay { .. }
            | ControlMsg::ResolveDisplayRequest { .. }
            | ControlMsg::SetupDebugScreen
            | ControlMsg::StartDebugRecording
            | ControlMsg::StartRecording { .. }
            | ControlMsg::SetDiagnosticsVisualMarker { .. }
    )
}

/// Concrete action wall for the multiplexed `ControlMsg` lane.
pub fn hosted_control_msg_allowed(
    state: &LocalIamState,
    preset: HostedPreset,
    ctrl: &ControlMsg,
) -> bool {
    let eligible = |session_id: &Option<String>| {
        session_id
            .as_deref()
            .is_some_and(|session_id| session_is_hosted_eligible(state, session_id))
    };
    match ctrl {
        ControlMsg::Status { session_id } => {
            session_id.as_ref().is_none_or(|_| eligible(session_id))
        }
        ControlMsg::Usage | ControlMsg::ListDisplays => true,
        ControlMsg::QueryDetail { scope, target } => {
            matches!(scope.as_str(), "status" | "usage" | "session")
                && (scope != "session"
                    || target
                        .as_deref()
                        .is_some_and(|session_id| session_is_hosted_eligible(state, session_id)))
        }
        ControlMsg::CreateSession {
            task,
            name: _,
            project_root,
            agent,
            agent_command,
            claude_model,
            claude_permission_mode,
            claude_effort,
            claude_auth_mode,
            kimi_model,
            kimi_thinking,
            kimi_permission_mode,
            kimi_plan_mode,
            kimi_swarm_mode,
            kimi_allowed_tools,
            agy_model,
            pi_model,
            pi_thinking,
            pi_allowed_tools,
            codex_model,
            codex_reasoning_effort,
            codex_sandbox,
            codex_approval_policy,
            codex_managed_context,
            codex_context_archive,
            codex_service_tier,
            dial,
            orchestrate,
            direct,
            reference_frame_ids,
            display_target,
            attachments,
            worktree,
            worktree_branch,
            hosted_lease_id: _,
        } => {
            preset >= HostedPreset::Tasks
                && !task.trim().is_empty()
                && !task.trim_start().starts_with('/')
                && project_root.is_none()
                && agent.is_none()
                && agent_command.is_none()
                && claude_model.is_none()
                && claude_permission_mode.is_none()
                && claude_effort.is_none()
                && claude_auth_mode.is_none()
                && kimi_model.is_none()
                && kimi_thinking.is_none()
                && kimi_permission_mode.is_none()
                && kimi_plan_mode.is_none()
                && kimi_swarm_mode.is_none()
                && kimi_allowed_tools.is_none()
                && agy_model.is_none()
                && pi_model.is_none()
                && pi_thinking.is_none()
                && pi_allowed_tools.is_none()
                && codex_model.is_none()
                && codex_reasoning_effort.is_none()
                && codex_sandbox.is_none()
                && codex_approval_policy.is_none()
                && codex_managed_context.is_none()
                && codex_context_archive.is_none()
                && codex_service_tier.is_none()
                // A hosted caller may not set a session dial: the dial is
                // an owner-signed override layer, and hosted provenance is
                // not the owner's signature.
                && dial.is_none()
                && orchestrate.is_none()
                && direct.is_none()
                && reference_frame_ids.is_empty()
                && display_target.is_none()
                && attachments.is_empty()
                && worktree.is_none()
                && worktree_branch.is_none()
        }
        ControlMsg::StartTask {
            session_id,
            task,
            orchestrate,
            direct,
            project_root,
            reference_frame_ids,
            display_target,
            attachments,
            follow_up_id: _,
            delegation_id,
            // A display name selects no capability — permitted exactly as
            // CreateSession's `name` above.
            session_name: _,
            launch_config,
        } => {
            preset >= HostedPreset::Tasks
                && eligible(session_id)
                && !task.trim().is_empty()
                && !task.trim_start().starts_with('/')
                && orchestrate.is_none()
                && direct.is_none()
                && project_root.is_none()
                && reference_frame_ids.is_empty()
                && display_target.is_none()
                && attachments.is_empty()
                && delegation_id.is_none()
                // Fail-closed like CreateSession's per-field pins: a hosted
                // caller may not select backends, models, efforts, or any
                // other launch pin. `is_empty` destructures exhaustively,
                // so a future config field extends this pin at compile
                // time.
                && launch_config.is_empty()
        }
        ControlMsg::FollowUp {
            session_id,
            text,
            direct,
            follow_up_id: _,
        } => {
            preset >= HostedPreset::Tasks
                && eligible(session_id)
                && !text.trim().is_empty()
                && !text.trim_start().starts_with('/')
                && direct.is_none()
        }
        ControlMsg::Steer {
            session_id,
            text,
            attachments,
            id: _,
        } => {
            preset >= HostedPreset::Tasks
                && eligible(session_id)
                && !text.trim().is_empty()
                && !text.trim_start().starts_with('/')
                && attachments.is_empty()
        }
        ControlMsg::StopSession { session_id } => {
            preset == HostedPreset::Operate && session_is_hosted_eligible(state, session_id)
        }
        ControlMsg::RenameSession {
            session_id,
            backend_session_id,
            source: _,
            name: _,
        } => {
            preset == HostedPreset::Operate
                && session_is_hosted_eligible(state, session_id)
                && backend_session_id
                    .as_deref()
                    .is_none_or(|backend_id| backend_id == session_id)
        }
        ControlMsg::Interrupt {
            session_id,
            expected_turn: _,
        } => preset == HostedPreset::Operate && eligible(session_id),
        ControlMsg::RestartSession {
            source: _,
            session_id,
            resume_id,
            project_root,
            task,
            direct,
            attachments,
            agent_command,
            codex_sandbox,
            codex_approval_policy,
            codex_managed_context,
            codex_context_archive,
            claude_model,
            claude_permission_mode,
            claude_allowed_tools,
            claude_effort,
            claude_auth_mode,
            kimi_model,
            kimi_thinking,
            kimi_permission_mode,
            kimi_plan_mode,
            kimi_swarm_mode,
            kimi_allowed_tools,
            pi_model,
            pi_thinking,
            pi_allowed_tools,
        } => {
            preset == HostedPreset::Operate
                && session_is_hosted_eligible(state, session_id)
                && resume_id.is_none()
                && project_root.is_none()
                && task.is_none()
                && direct.is_none()
                && attachments.is_empty()
                && agent_command.is_none()
                && codex_sandbox.is_none()
                && codex_approval_policy.is_none()
                && codex_managed_context.is_none()
                && codex_context_archive.is_none()
                && claude_model.is_none()
                && claude_permission_mode.is_none()
                && claude_allowed_tools.is_none()
                && claude_effort.is_none()
                && claude_auth_mode.is_none()
                && kimi_model.is_none()
                && kimi_thinking.is_none()
                && kimi_permission_mode.is_none()
                && kimi_plan_mode.is_none()
                && kimi_swarm_mode.is_none()
                && kimi_allowed_tools.is_none()
                && pi_model.is_none()
                && pi_thinking.is_none()
                && pi_allowed_tools.is_none()
        }
        ControlMsg::RequestDisplayInputAuthority { display_id: _ }
        | ControlMsg::ReleaseDisplayInputAuthority { display_id: _ }
        | ControlMsg::TakeDisplay { display_id: _ }
        | ControlMsg::ReleaseDisplay {
            display_id: _,
            note: _,
        } => preset == HostedPreset::Operate,
        ControlMsg::Approve { .. }
        | ControlMsg::Deny { .. }
        | ControlMsg::Skip { .. }
        | ControlMsg::ApproveAll { .. }
        | ControlMsg::AnswerQuestion { .. }
        | ControlMsg::HoldQuestion { .. }
        | ControlMsg::Input { .. }
        | ControlMsg::SetAutonomy { .. }
        | ControlMsg::SetApprovalRule { .. }
        | ControlMsg::SetExternalAgent { .. }
        | ControlMsg::SetCodexCommand { .. }
        | ControlMsg::SetCodexManagedCommand { .. }
        | ControlMsg::SetCodexSandbox { .. }
        | ControlMsg::SetCodexApprovalPolicy { .. }
        | ControlMsg::SetCodexModel { .. }
        | ControlMsg::SetCodexReasoningEffort { .. }
        | ControlMsg::SetCodexServiceTier { .. }
        | ControlMsg::SetCodexWebSearch { .. }
        | ControlMsg::SetCodexNetworkAccess { .. }
        | ControlMsg::SetCodexWritableRoots { .. }
        | ControlMsg::SetCodexManagedContext { .. }
        | ControlMsg::SetCodexContextArchive { .. }
        | ControlMsg::CodexThreadAction { .. }
        | ControlMsg::ConfigureSessionAgent { .. }
        | ControlMsg::ReloadCredentials { .. }
        | ControlMsg::ReloadCredentialsAll { .. }
        | ControlMsg::SetClaudeModel { .. }
        | ControlMsg::SetClaudeEffort { .. }
        | ControlMsg::SetClaudePermissionMode { .. }
        | ControlMsg::SetClaudeAllowedTools { .. }
        | ControlMsg::SetKimiCommand { .. }
        | ControlMsg::SetKimiModel { .. }
        | ControlMsg::SetKimiThinking { .. }
        | ControlMsg::SetKimiPermissionMode { .. }
        | ControlMsg::SetKimiPlanMode { .. }
        | ControlMsg::SetKimiSwarmMode { .. }
        | ControlMsg::SetKimiAllowedTools { .. }
        | ControlMsg::SetVerbosity { .. }
        | ControlMsg::ScheduleControllerRestart { .. }
        | ControlMsg::ControllerTurnComplete { .. }
        | ControlMsg::GetRestartStatus
        | ControlMsg::CancelControllerRestart { .. }
        | ControlMsg::RequestControllerLoopHalt { .. }
        | ControlMsg::ClearControllerLoopHalt
        | ControlMsg::InterveneControllerLoop { .. }
        | ControlMsg::GetControllerLoopStatus
        | ControlMsg::SpawnSubAgent { .. }
        | ControlMsg::ResumeSession { .. }
        | ControlMsg::ForkSessionAtAnchor { .. }
        | ControlMsg::CancelFollowUp { .. }
        | ControlMsg::EditUserMessage { .. }
        | ControlMsg::GrantUserDisplay { .. }
        | ControlMsg::RevokeUserDisplay { .. }
        | ControlMsg::ResolveDisplayRequest { .. }
        | ControlMsg::CreateVirtualDisplay { .. }
        | ControlMsg::DestroyVirtualDisplay { .. }
        | ControlMsg::SetDiagnosticsVisualMarker { .. }
        | ControlMsg::PeerFileTransferSignal { .. }
        | ControlMsg::PeerDashboardControlSignal { .. }
        | ControlMsg::HostedCertificateWitness { .. }
        | ControlMsg::CreateBrowserWorkspace { .. }
        | ControlMsg::CloseBrowserWorkspace { .. }
        | ControlMsg::AcquireBrowserWorkspace { .. }
        | ControlMsg::ReleaseBrowserWorkspace { .. }
        | ControlMsg::InvokeSkill { .. }
        | ControlMsg::Quit
        | ControlMsg::SetupDebugScreen
        | ControlMsg::TeardownDebugScreen
        | ControlMsg::StartDebugRecording
        | ControlMsg::StopDebugRecording
        | ControlMsg::StartRecording { .. }
        | ControlMsg::StopRecording { .. }
        | ControlMsg::DeleteRecording { .. }
        | ControlMsg::CancelSteer { .. }
        | ControlMsg::WebRtcSignal { .. } => false,
    }
}

pub fn hosted_ws_frame_allowed(
    state: &LocalIamState,
    preset: HostedPreset,
    value: &serde_json::Value,
) -> bool {
    match value.get("t").and_then(serde_json::Value::as_str) {
        Some("ping") => true,
        Some("display_offer" | "display_ice") => preset >= HostedPreset::View,
        Some(
            "terminal_open" | "terminal_input" | "terminal_resize" | "terminal_close"
            | "terminal_share",
        ) => preset == HostedPreset::Operate,
        Some("display_input") => preset == HostedPreset::Operate,
        Some(_) => false,
        None => serde_json::from_value::<ControlMsg>(value.clone())
            .ok()
            .is_some_and(|ctrl| hosted_control_msg_allowed(state, preset, &ctrl)),
    }
}

/// Test-only: peer-transport credentials that present this process's
/// admission token as the bearer — in-process test gateways enforce the
/// loopback gate like every daemon, and same-box federation dials
/// authenticate with the target daemon's token (here: the shared
/// process token). Central so every peer test module builds dials the
/// same way.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn test_transport_credentials() -> crate::peer::transport::intendant::TransportCredentials
{
    crate::peer::transport::intendant::TransportCredentials {
        bearer_token: Some(crate::loopback_token::loopback_admission_token().to_string()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::access_policy::profile_allows_federated_display_input;
    use crate::access::hosted_control::hosted_outbound_line_allowed;

    fn control(value: serde_json::Value) -> ControlMsg {
        serde_json::from_value(value).expect("test ControlMsg must parse")
    }

    /// The frozen realtime-frame IAM contract: every frame kind either
    /// per-frame gate explicitly maps, on both transports. The fixture
    /// was committed byte-for-byte BEFORE the `FRAME_LANES` unification
    /// (its history proves the table rewrite re-plumbed without
    /// re-gating) and stays frozen after it: with both gates reading one
    /// table, this pin is what makes silent re-gating impossible on
    /// either lane. Columns: frame kind, the
    /// operation `web_gateway::ws_frame_operation` answers (the direct
    /// `/ws` session), the operation
    /// `dashboard_control::dashboard_control_frame_operation` answers
    /// (the datachannel tunnel). `None` = the frame carries no blanket
    /// authority on that lane (off-lane kinds, no-authority dispatch
    /// machinery, and unknown kinds all answer `None` — per-frame gating
    /// here fails open by design; handlers own the stateful checks).
    ///
    /// Changing ANY cell is an IAM change: make it deliberately, with the
    /// grant model in view — never to satisfy a refactor.
    #[test]
    fn realtime_frame_operation_golden_mapping_is_frozen() {
        use PeerOperation::*;
        #[rustfmt::skip]
        const GOLDEN: &[(&str, Option<PeerOperation>, Option<PeerOperation>)] = &[
            // frame kind                      /ws lane              tunnel lane
            // -- carried on both lanes, same floor operation --
            ("terminal_open",                  Some(TerminalView),   Some(TerminalView)),
            ("terminal_input",                 Some(TerminalWrite),  Some(TerminalWrite)),
            ("terminal_resize",                Some(TerminalWrite),  Some(TerminalWrite)),
            ("terminal_close",                 Some(TerminalWrite),  Some(TerminalWrite)),
            ("terminal_share",                 Some(TerminalWrite),  Some(TerminalWrite)),
            ("display_input",                  Some(DisplayInput),   Some(DisplayInput)),
            // -- /ws only: display signaling + diagnostics marker --
            ("set_diagnostics_visual_marker",  Some(DisplayInput),   None),
            ("display_offer",                  Some(DisplayView),    None),
            ("display_ice",                    Some(DisplayView),    None),
            // -- dropped: the legacy web-TUI lane (owner decision,
            //    2026-07-11). Handlers were gutted with the TUI
            //    (84afe9d8); the gate rows are now gone too, so these
            //    kinds answer like any unknown kind — no blanket
            //    authority, no denial frame, /ws unknown-frame silence.
            //    Pinned at `None` so a merge can't resurrect the rows. --
            ("key",                            None,                 None),
            ("resize",                         None,                 None),
            ("term_subscribe",                 None,                 None),
            ("term_unsubscribe",               None,                 None),
            // -- /ws only: live voice/media presence machinery --
            ("presence_connect",               Some(RuntimeControl), None),
            ("presence_disconnect",            Some(RuntimeControl), None),
            ("make_active",                    Some(RuntimeControl), None),
            ("user_audio",                     Some(RuntimeControl), None),
            ("video_frame",                    Some(RuntimeControl), None),
            ("voice_log",                      Some(RuntimeControl), None),
            ("voice_diagnostic",               Some(RuntimeControl), None),
            ("presence_checkpoint",            Some(RuntimeControl), None),
            ("live_usage_update",              Some(RuntimeControl), None),
            ("voice_start",                    Some(RuntimeControl), None),
            ("voice_stop",                     Some(RuntimeControl), None),
            ("voice_usage",                    Some(RuntimeControl), None),
            ("voice_thread_purge",             Some(RuntimeControl), None),
            ("annotation_attach",              Some(RuntimeControl), None),
            ("annotation_submit",              Some(RuntimeControl), None),
            ("clip_start",                     Some(RuntimeControl), None),
            ("clip_frame",                     Some(RuntimeControl), None),
            ("clip_end",                       Some(RuntimeControl), None),
            // -- /ws only: presence tool dispatch --
            ("tool_request",                   Some(Message),        None),
            ("async_query",                    Some(Message),        None),
            // -- /ws only: tunnel-establishment signaling stays open (the
            //    tunnel enforces this very grant per-frame itself) --
            ("dashboard_control_offer",        None,                 None),
            ("dashboard_control_ice",          None,                 None),
            ("dashboard_control_close",        None,                 None),
            // -- tunnel only: the presence wrapper envelope (injects into
            //    the live presence/voice session, so it carries the raw
            //    family's runtime-control floor) --
            ("presence_frame",                 None,                 Some(RuntimeControl)),
            // -- tunnel only: upload frames are authorized by the method
            //    they deliver, never by a blanket grant --
            ("upload_start",                   None,                 None),
            ("upload_chunk",                   None,                 None),
            ("upload_end",                     None,                 None),
            // -- tunnel only: client-egress relay answers --
            ("egress_response",                None,                 Some(CredentialsManage)),
            ("egress_chunk",                   None,                 Some(CredentialsManage)),
            ("egress_end",                     None,                 Some(CredentialsManage)),
            ("egress_error",                   None,                 Some(CredentialsManage)),
            ("egress_request_ack",             None,                 Some(CredentialsManage)),
            // -- no-authority dispatch machinery + unknown kinds --
            ("ping",                           None,                 None),
            ("hello",                          None,                 None),
            ("request",                        None,                 None),
            ("response",                       None,                 None),
            ("cancel",                         None,                 None),
            ("credit",                         None,                 None),
            ("event",                          None,                 None),
            ("no_such_frame_kind",             None,                 None),
        ];
        for (frame, ws_expected, tunnel_expected) in GOLDEN {
            assert_eq!(
                crate::web_gateway::ws_frame_operation(frame),
                *ws_expected,
                "/ws frame {frame:?} drifted from the golden mapping",
            );
            assert_eq!(
                crate::dashboard_control::dashboard_control_frame_operation(frame),
                *tunnel_expected,
                "tunnel frame {frame:?} drifted from the golden mapping",
            );
        }
    }

    #[test]
    fn profile_permissions_downgrade_task_runner() {
        let task = ControlMsg::StartTask {
            session_id: None,
            task: "run".into(),
            orchestrate: None,
            direct: None,
            project_root: None,
            reference_frame_ids: Vec::new(),
            display_target: None,
            attachments: Vec::new(),
            follow_up_id: None,
            delegation_id: None,
            session_name: None,
            launch_config: Default::default(),
        };
        let approval = ControlMsg::Approve {
            session_id: None,
            id: 7,
        };

        assert!(profile_allows_control_msg("task-runner", &task));
        assert!(!profile_allows_control_msg("task-runner", &approval));
    }

    #[test]
    fn profile_permissions_read_only_display_cannot_request_input() {
        let view = ControlMsg::WebRtcSignal {
            display_id: 0,
            session_id: "s".into(),
            signal: crate::peer::WebRtcSignal::Unknown,
        };
        let input = ControlMsg::RequestDisplayInputAuthority { display_id: 0 };

        assert!(profile_allows_control_msg("read-only-display", &view));
        assert!(!profile_allows_control_msg("read-only-display", &input));
        assert!(!profile_allows_federated_display_input("read-only-display"));
        assert!(profile_allows_federated_display_input("operator"));
    }

    #[test]
    fn dashboard_control_tunnel_door_opens_for_any_tunnel_capability() {
        // Every profile that can use something inside the tunnel gets
        // through the door; per-method authorization inside does the rest.
        for profile in [
            "file-operator",
            "file-reader",
            "session-reader",
            "terminal-operator",
            "read-only-display",
            "task-runner",
            "operator",
            "peer-root",
        ] {
            assert!(
                profile_allows_dashboard_control_tunnel(profile),
                "{profile} should reach the dashboard-control tunnel"
            );
        }
        // Nothing inside the tunnel is reachable for these; door stays shut.
        for profile in ["presence-only", "stats"] {
            assert!(
                !profile_allows_dashboard_control_tunnel(profile),
                "{profile} should not reach the dashboard-control tunnel"
            );
        }

        let signal = ControlMsg::PeerDashboardControlSignal {
            session_id: "s".into(),
            signal: crate::peer::WebRtcSignal::Unknown,
        };
        assert!(profile_allows_control_msg("file-operator", &signal));
        assert!(profile_allows_control_msg("file-reader", &signal));
        assert!(!profile_allows_control_msg("stats", &signal));
    }

    #[test]
    fn tasks_action_wall_requires_defaults_and_explicit_eligible_targets() {
        let mut state = LocalIamState::default();
        state
            .hosted_control
            .policy
            .eligible_session_ids
            .push("session-eligible".to_string());

        let create = control(serde_json::json!({
            "action": "create_session",
            "task": "run the task"
        }));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::View,
            &create
        ));
        assert!(hosted_control_msg_allowed(
            &state,
            HostedPreset::Tasks,
            &create
        ));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Tasks,
            &control(serde_json::json!({
                "action": "create_session",
                "task": "run the task",
                "project_root": "/tmp"
            }))
        ));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Tasks,
            &control(serde_json::json!({
                "action": "create_session",
                "task": "run the task",
                "direct": true
            }))
        ));

        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Tasks,
            &control(serde_json::json!({
                "action": "create_session",
                "task": "run the task",
                "agy_model": "model-id"
            }))
        ));

        for action in ["start_task", "follow_up", "steer"] {
            let text_key = if action == "start_task" {
                "task"
            } else {
                "text"
            };
            let mut eligible = serde_json::json!({
                "action": action,
                "session_id": "session-eligible",
            });
            eligible[text_key] = serde_json::json!("continue");
            assert!(hosted_control_msg_allowed(
                &state,
                HostedPreset::Tasks,
                &control(eligible.clone())
            ));
            eligible["session_id"] = serde_json::json!("session-other");
            assert!(!hosted_control_msg_allowed(
                &state,
                HostedPreset::Tasks,
                &control(eligible)
            ));
            let mut slash = serde_json::json!({
                "action": action,
                "session_id": "session-eligible",
            });
            slash[text_key] = serde_json::json!("/fork hidden");
            assert!(
                !hosted_control_msg_allowed(&state, HostedPreset::Operate, &control(slash)),
                "{action} must not translate a slash command behind the hosted action wall"
            );
        }
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Tasks,
            &control(serde_json::json!({
                "action": "start_task",
                "task": "implicit target"
            }))
        ));
        // The launch-config vocabulary is pinned closed like CreateSession's
        // per-field pins: a hosted caller may not select backends, models,
        // or efforts.
        for (key, value) in [
            ("agent", serde_json::json!("claude-code")),
            ("claude_effort", serde_json::json!("max")),
            ("claude_auth_mode", serde_json::json!("api-key")),
            ("claude_model", serde_json::json!("haiku")),
            ("agy_model", serde_json::json!("model-id")),
            ("codex_reasoning_effort", serde_json::json!("xhigh")),
            ("agent_command", serde_json::json!("/tmp/evil")),
        ] {
            let mut msg = serde_json::json!({
                "action": "start_task",
                "session_id": "session-eligible",
                "task": "continue",
            });
            msg[key] = value;
            assert!(
                !hosted_control_msg_allowed(&state, HostedPreset::Tasks, &control(msg)),
                "start_task with {key} must be refused behind the hosted action wall"
            );
        }
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "approve",
                "id": 7
            }))
        ));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "set_autonomy",
                "level": "full"
            }))
        ));
    }

    #[test]
    fn operate_lifecycle_and_display_actions_remain_target_bounded() {
        let mut state = LocalIamState::default();
        state
            .hosted_control
            .policy
            .eligible_session_ids
            .push("session-eligible".to_string());
        assert!(hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "stop_session",
                "session_id": "session-eligible"
            }))
        ));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "stop_session",
                "session_id": "session-other"
            }))
        ));
        assert!(hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "rename_session",
                "session_id": "session-eligible",
                "name": "Hosted task"
            }))
        ));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "rename_session",
                "session_id": "session-eligible",
                "backend_session_id": "session-other",
                "source": "codex",
                "name": "Wrong target"
            }))
        ));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "restart_session",
                "source": "codex",
                "session_id": "session-eligible",
                "resume_id": "session-other"
            }))
        ));
        assert!(hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "request_display_input_authority",
                "display_id": 4
            }))
        ));
        assert!(!hosted_control_msg_allowed(
            &state,
            HostedPreset::Operate,
            &control(serde_json::json!({
                "action": "grant_user_display",
                "display_id": 4
            }))
        ));
    }

    #[test]
    fn hosted_ws_frame_rejects_unknown_and_gates_terminal_share() {
        assert!(!hosted_ws_frame_allowed(
            &LocalIamState::default(),
            HostedPreset::Operate,
            &serde_json::json!({
                "t": "future_frame",
                "action": "create_session",
                "task": "must stay denied"
            })
        ));
        assert!(hosted_ws_frame_allowed(
            &LocalIamState::default(),
            HostedPreset::Operate,
            &serde_json::json!({
                "t": "terminal_share",
                "host_id": "local",
                "terminal_id": "shell-0",
                "shared": true
            })
        ));
        assert!(!hosted_ws_frame_allowed(
            &LocalIamState::default(),
            HostedPreset::Tasks,
            &serde_json::json!({
                "t": "terminal_share",
                "host_id": "local",
                "terminal_id": "shell-0",
                "shared": true
            })
        ));
    }

    /// The XR surface's hosted-lease contract (docs/src/xr.md § Testing):
    /// over a lease the room must fully RENDER — the dashboard feed and
    /// display offers clear the projection at View — while the approval
    /// verb stays refused at EVERY preset. Approving is the action wall's
    /// trust-critical line; the headset approves over the trusted
    /// loopback/mTLS lane instead. Widening approve/deny onto hosted
    /// surfaces is a deliberate policy change that must move this pin and
    /// the XR chapter together.
    #[test]
    fn xr_over_hosted_lease_watches_everything_approves_nothing() {
        let state = LocalIamState::default();

        // Watch side, at the weakest preset: the XR scene's inputs.
        assert!(hosted_outbound_line_allowed(
            HostedPreset::View,
            r#"{"t":"state_snapshot","state":{},"config":{}}"#
        ));
        for event in [
            "session_started",
            "session_goal",
            "session_vitals",
            "session_capabilities",
            "usage",
            "status",
            "round_complete",
        ] {
            let line = format!(r#"{{"event":"{event}","session_id":"s1"}}"#);
            assert!(
                hosted_outbound_line_allowed(HostedPreset::View, &line),
                "XR feed event {event} must clear the outbound projection"
            );
        }
        assert!(hosted_ws_frame_allowed(
            &state,
            HostedPreset::View,
            &serde_json::json!({"t": "display_offer", "display_id": "display_1", "sdp": "v=0"})
        ));
        assert!(hosted_ws_frame_allowed(
            &state,
            HostedPreset::View,
            &serde_json::json!({"t": "ping"})
        ));

        // Approval side: refused at every preset, through the same WS
        // seam the gateway classifies (access_gates →
        // hosted_ws_frame_allowed). Wire shapes proven in event.rs serde
        // tests.
        for preset in HostedPreset::ALL {
            for action in ["approve", "deny"] {
                assert!(
                    !hosted_ws_frame_allowed(
                        &state,
                        preset,
                        &serde_json::json!({"action": action, "id": 7})
                    ),
                    "{action} must stay behind the action wall at {preset:?}"
                );
            }
        }
    }
}
