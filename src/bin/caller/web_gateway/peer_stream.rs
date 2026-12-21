//! Minimal event stream for a mutually authenticated peer that cannot
//! receive the general dashboard stream. Only project what Intendant's
//! federation transport can consume. Unknown envelopes and events stay local.
use crate::dashboard_control::DashboardControlGrant;
use crate::peer::access_policy::{self as policy, PeerOperation};
use crate::types::OutboundEvent as Event;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;

/// One instance per socket, shared by its reader and writer. Delegation
/// receipts are broadcast by the supervisor, even to unrelated sockets.
pub(super) struct PeerStream {
    profile: String,
    pending: Mutex<VecDeque<String>>,
}

impl PeerStream {
    pub(super) fn open(grant: &DashboardControlGrant) -> Option<Self> {
        let DashboardControlGrant::Peer {
            profile,
            fingerprint,
            identity_record: Some(record),
            iam_cert_dir: Some(_),
            ..
        } = grant
        else {
            return None;
        };
        if !record.class.is_peer()
            || record.profile != *profile
            || record.fingerprint != *fingerprint
            || !grant.opening_authority_is_current()
        {
            return None;
        }
        let profile = policy::require_known_profile(profile).ok()?;
        Some(Self {
            profile,
            pending: Mutex::default(),
        })
    }

    fn allows(&self, op: PeerOperation) -> bool {
        policy::profile_allows_operation(&self.profile, op)
    }

    pub(super) fn reads_sessions(&self) -> bool {
        self.allows(PeerOperation::SessionInspect)
    }

    pub(super) fn expect_receipt(&self, id: &str) {
        if id.is_empty() || id.len() > 256 || !self.allows(PeerOperation::Task) {
            return;
        }
        let mut ids = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if ids.len() == 256 {
            ids.pop_front();
        }
        ids.push_back(id.to_owned());
    }

    fn take_receipt(&self, id: &str) -> bool {
        let mut ids = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        ids.iter()
            .position(|known| known == id)
            .and_then(|i| ids.remove(i))
            .is_some()
    }

    // Re-serialize only known wire fields. Do not forward the original
    // event with arbitrary extra fields, or a blanket dashboard snapshot.
    fn event(&self, value: Value, replay: bool) -> Option<Event> {
        use PeerOperation::*;
        if value.get("t").is_some() || value.get("agent_visible") == Some(&Value::Bool(false)) {
            return None;
        }
        let event = serde_json::from_value::<Event>(value).ok()?;
        let allow = match &event {
            Event::SessionStarted { .. }
            | Event::SessionIdentity { .. }
            | Event::SessionRelationship { .. }
            | Event::SessionEnded { .. }
            | Event::SessionGoal { .. }
            | Event::SessionPrPublished { .. }
            | Event::SessionVitals { .. }
            | Event::TurnStarted { .. }
            | Event::AgentStarted { .. }
            | Event::DoneSignal { .. }
            | Event::TaskComplete { .. }
            | Event::Status { .. } => self.reads_sessions(),
            Event::Usage { .. } | Event::UsageUpdate { .. } => {
                self.allows(StatsRead) && self.reads_sessions()
            }
            Event::ApprovalRequired { .. }
            | Event::ApprovalResolved { .. }
            | Event::UserQuestion { .. } => self.allows(Approval) && self.reads_sessions(),
            // A historical receipt or signaling frame must never be
            // mistaken for an answer to the current connection.
            _ if replay => false,
            Event::PeerGrant { profile, .. }
                if policy::require_known_profile(profile).ok().as_ref() == Some(&self.profile) =>
            {
                return Some(Event::PeerGrant {
                    profile: self.profile.clone(),
                    operations: policy::profile_operation_permission_ids(&self.profile),
                });
            }
            Event::TaskReceived { delegation_id, .. } => self.take_receipt(delegation_id),
            Event::ModelResponse { .. }
            | Event::ModelResponseDelta { .. }
            | Event::ModelSummary { .. }
            | Event::AgentOutput { .. }
            | Event::RoundComplete { .. }
            | Event::SessionNote { .. } => self.reads_sessions(),
            Event::DisplayReady {
                agent_visible: true,
                ..
            }
            | Event::DisplayResize { .. }
            | Event::DisplayCaptureLost { .. }
            | Event::WebRtcSignal { .. } => self.allows(DisplayView),
            Event::SharedView { .. } => self.allows(DisplayView) && self.reads_sessions(),
            Event::PeerFileTransferSignal { .. } => self.allows(FilesystemRead),
            Event::PeerDashboardControlSignal { .. } => {
                policy::profile_allows_dashboard_control_tunnel(&self.profile)
            }
            _ => false,
        };
        allow.then_some(event)
    }

    pub(super) fn project(&self, line: &str) -> Option<String> {
        let mut frame: Value = serde_json::from_str(line).ok()?;
        if let Some(tag) = frame.get("t") {
            return match tag.as_str()? {
                "state_snapshot" if self.reads_sessions() => {
                    let session_id = frame.get("session_id")?.as_str()?;
                    Some(json!({"t":"state_snapshot","session_id":session_id}).to_string())
                }
                "log_replay" if self.reads_sessions() => {
                    let entries = frame.get_mut("entries")?.take();
                    let Value::Array(entries) = entries else {
                        return None;
                    };
                    let entries: Vec<_> = entries
                        .into_iter()
                        .filter_map(|v| self.event(v, true))
                        .collect();
                    (!entries.is_empty())
                        .then(|| json!({"t":"log_replay","entries":entries}).to_string())
                }
                _ => None,
            };
        }
        serde_json::to_string(&self.event(frame, false)?).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::super::ws_session::WsAuthorityGuard;
    use super::*;

    fn stream(profile: &str) -> PeerStream {
        PeerStream {
            profile: profile.into(),
            pending: Mutex::default(),
        }
    }

    #[test]
    fn admission_requires_a_live_bound_peer_and_rechecks_revocation() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let fingerprint = "cd".repeat(32);
        let record =
            policy::write_approved_identity(dir, &fingerprint, "qa", "peer-operator", None, None)
                .unwrap();
        let grant = DashboardControlGrant::Peer {
            fingerprint: fingerprint.clone(),
            label: "qa".into(),
            profile: record.profile.clone(),
            filesystem: record.filesystem.clone(),
            identity_record: Some(record),
            iam_cert_dir: Some(dir.into()),
            attributed: None,
        };
        assert!(!grant.allows_unfiltered_websocket_stream());
        assert!(WsAuthorityGuard::admit(&grant).is_some());
        assert!(PeerStream::open(&DashboardControlGrant::TrustedLocal).is_none());
        assert!(!grant.access_decision(PeerOperation::AccessInspect).allowed);
        assert!(!grant.access_decision(PeerOperation::PeerInspect).allowed);
        policy::revoke_identity(dir, &fingerprint).unwrap();
        assert!(!grant.opening_authority_is_current());
        assert!(WsAuthorityGuard::admit(&grant).is_none());
    }

    #[test]
    fn bootstrap_and_replay_project_only_typed_session_events() {
        let operator = stream("peer-operator");
        let read_only = stream("read-only-display");
        let snapshot = json!({"t":"state_snapshot","session_id":"s1","config":{"secrets":true},"state":{"private":"never"}});
        let projected = operator.project(&snapshot.to_string()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&projected).unwrap(),
            json!({"t":"state_snapshot","session_id":"s1"})
        );
        assert!(read_only.project(&snapshot.to_string()).is_none());
        let session =
            json!({"event":"session_started","session_id":"s1","task":"fixture","unknown":"never"});
        let forbidden = [
            json!({"event":"memory_changed","claim":"never"}),
            json!({"event":"peer_removed","peer_id":"never"}),
            json!({"t":"terminal_output","data":"never"}),
            json!({"event":"unrecognized","secret":"never"}),
            json!({"event":"display_ready","display_id":2,"width":640,"height":480,"agent_visible":false}),
            json!({"t":"other","event":"session_started","session_id":"never"}),
            json!({"event":"presence_log","message":"never"}),
        ];
        for entry in &forbidden {
            assert!(operator.project(&entry.to_string()).is_none());
        }
        let mut entries = forbidden.to_vec();
        entries.push(session.clone());
        let replay = json!({"t":"log_replay","entries":entries,"config":"never"}).to_string();
        let projection = operator.project(&replay).unwrap();
        assert!(!projection.contains("never"));
        assert!(projection.contains("fixture"));
        assert!(read_only.project(&replay).is_none());
        assert!(read_only.project(&session.to_string()).is_none());
        assert!(operator.project("malformed").is_none());
    }

    #[test]
    fn receipts_are_bound_to_the_sending_socket_and_never_replayed() {
        let caller = stream("task-runner");
        let another = stream("task-runner");
        let observer = stream("session-reader");
        let receipt = json!({"event":"task_received","delegation_id":"d1","session_id":"s1"});
        let wire = receipt.to_string();
        caller.expect_receipt("d1");
        observer.expect_receipt("d1");
        assert!(another.project(&wire).is_none());
        assert!(observer.project(&wire).is_none());
        assert!(caller.event(receipt, true).is_none());
        assert!(caller.project(&wire).is_some());
        assert!(caller.project(&wire).is_none());
    }

    #[test]
    fn grant_echo_uses_real_permissions_and_frames_obey_independent_roles() {
        let display=json!({"event":"display_ready","display_id":2,"width":640,"height":480,"agent_visible":true}).to_string();
        let approval =
            json!({"event":"approval_required","session_id":"s","id":3,"command":"fixture"})
                .to_string();
        for (profile, _) in policy::PROFILES {
            let connection = stream(profile);
            let echo = connection
                .project(
                    &json!({"event":"peer_grant","profile":profile,"operations":["access.manage"]})
                        .to_string(),
                )
                .unwrap();
            let projected: Value = serde_json::from_str(&echo).unwrap();
            assert_eq!(
                projected["operations"],
                json!(policy::profile_operation_permission_ids(profile))
            );
            assert_eq!(
                connection.project(&display).is_some(),
                connection.allows(PeerOperation::DisplayView)
            );
            assert_eq!(
                connection.project(&approval).is_some(),
                connection.allows(PeerOperation::Approval)
            );
        }
    }
}
