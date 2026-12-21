//! Deliver the existing QR invitation via one elected helper. The helper
//! cannot issue a phone credential or approve the six-digit challenge.
//! The phone makes its own pinned connection to the destination.
use super::{phone_pairing::PhonePairing, ApiResponse, JsonBody, PeerConnectionIdentity};
use crate::access::iam::AccessPrincipal;
use crate::peer::{access_policy, introduction, PeerId, PeerRegistry};
use serde::Deserialize;
use serde_json::json;
use std::path::Path;

pub(super) fn active_helper(dir: &Path, fingerprint: &str) -> bool {
    fingerprint.len() == 64
        && fingerprint.bytes().all(|c| c.is_ascii_hexdigit())
        && matches!(access_policy::lookup_identity(dir, fingerprint), Ok(Some(record))
        if record.class.is_peer() && record.is_active(access_policy::unix_timestamp()))
}

fn invitation(qr: String) -> ApiResponse {
    ApiResponse::Json {
        status: 200,
        body: JsonBody::Value(json!({"invitation": qr})),
        headers: vec![("Cache-Control", "no-store".into())],
    }
}

pub(super) fn offer(
    pairing: &PhonePairing,
    dir: &Path,
    peer: Option<&PeerConnectionIdentity>,
    direct: bool,
) -> ApiResponse {
    // A generic browser, an agent and even a different approved peer
    // all see the same refusal. The certificate comes only from TLS.
    let qr = peer
        .filter(|p| direct && p.class.is_peer() && active_helper(dir, &p.fingerprint))
        .and_then(|p| pairing.collect(&p.fingerprint));
    qr.map(invitation)
        .unwrap_or_else(|| ApiResponse::json_error(404, "No invitation for this computer."))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    peer_id: String,
    address: String,
}

pub(super) async fn collect(
    registry: Option<&PeerRegistry>,
    body: &str,
    actor: &AccessPrincipal,
    protected: bool,
) -> ApiResponse {
    if !protected || actor.hosted_connect || !actor.is_enrolled_root_mtls_user_client() {
        return ApiResponse::json_error(403, "Use a paired owner device to request an invitation.");
    }
    let Ok(request) = serde_json::from_str::<Request>(body) else {
        return ApiResponse::json_error(400, "Choose a connected computer.");
    };
    let Some(handle) = registry.and_then(|r| r.get(&PeerId(request.peer_id))) else {
        return ApiResponse::json_error(404, "Reconnect to the destination computer.");
    };
    let Some(target) = introduction::Introduction::from_connected(&handle, &handle.snapshot())
        .filter(|t| t.address == request.address)
    else {
        return ApiResponse::json_error(409, "The connection changed. Refresh the list.");
    };
    match crate::peer::http_api::collect_phone_offer(&handle, &target).await {
        Some(qr) => invitation(qr),
        None => ApiResponse::json_error(
            409,
            "Open Pair phone on the destination and share a new invitation through this computer.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn collection_rejects_peer_authority_and_arbitrary_targets() {
        let actor = AccessPrincipal::peer_daemon("aa".repeat(32), "peer", "peer-root", "test");
        let response = collect(None, "{}", &actor, true).await;
        assert!(matches!(response, ApiResponse::Json { status: 403, .. }));
        assert!(serde_json::from_str::<Request>(
            r#"{"peer_id":"abc","address":"anything","url":"https://elsewhere/"}"#
        )
        .is_err());
    }
}
