//! Control-frame dispatch: the method match (control_frame_response) and
//! the per-channel frame handlers it fans into -- uploads, terminals,
//! presence and voice, live usage, tool requests, async queries, display
//! input spawn, cached bootstrap, and status.

use super::*;

/// Tunnel adapter for the transport-neutral api core (transport-
/// unification design §2.1): render a JSON [`crate::web_gateway::ApiResponse`]
/// into the tunnel's historical envelope — `http_body_response`, which
/// wraps the body as `{t:"response", id, ok:true, result:<body>}` and
/// injects `_httpStatus`/`_httpOk` into the result object. A byte
/// response on a JSON-only method is a wiring bug and fails closed.
pub(crate) fn frame_api_response(
    id: String,
    response: crate::web_gateway::ApiResponse,
    label: &str,
) -> serde_json::Value {
    match response {
        crate::web_gateway::ApiResponse::Json { status, body, .. } => {
            http_body_response(id, status, body.into_string(), label)
        }
        crate::web_gateway::ApiResponse::Bytes { .. } => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("{label} returned an unexpected byte response"),
        }),
        // The Stream lane never renders as a single response frame; its
        // writer is the stream_* framer (S10). Reaching a buffered
        // adapter is a wiring bug.
        crate::web_gateway::ApiResponse::Stream { .. } => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("{label} returned an unexpected stream response"),
        }),
    }
}

/// Tunnel adapter for the pre-`_httpStatus` methods (the sessions
/// list/detail/search trio predates the injected-status envelope):
/// render only the neutral response's JSON body through the historical
/// `json_body_response` wrapper — `{t:"response", id, ok:true,
/// result:<body>}` with NO status metadata injected — so the wire stays
/// byte-identical through the delegation. A byte response on these
/// methods is a wiring bug and fails closed.
pub(crate) fn frame_api_json_body_response(
    id: String,
    response: crate::web_gateway::ApiResponse,
    label: &str,
) -> serde_json::Value {
    match response {
        crate::web_gateway::ApiResponse::Json { body, .. } => {
            json_body_response(id, body.into_string(), label)
        }
        crate::web_gateway::ApiResponse::Bytes { .. } => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("{label} returned an unexpected byte response"),
        }),
        // The Stream lane never renders as a single response frame; its
        // writer is the stream_* framer (S10). Reaching a buffered
        // adapter is a wiring bug.
        crate::web_gateway::ApiResponse::Stream { .. } => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("{label} returned an unexpected stream response"),
        }),
    }
}

/// `frame_api_json_body_response`, pre-serialized (see
/// `json_body_response_preserialized`): the JSON arm splices the core's
/// already-serialized body into a complete envelope string instead of
/// parse→wrap→re-serialize — for the multi-MB session list/detail/search
/// family, that re-parse was measurably hot on every poll. Only legal on
/// the spawned task-response lane, where `send_control_task_response`
/// recognizes the `Value::String` carrier.
pub(crate) fn frame_api_json_body_response_preserialized(
    id: String,
    response: crate::web_gateway::ApiResponse,
    label: &str,
) -> serde_json::Value {
    match response {
        crate::web_gateway::ApiResponse::Json { body, .. } => {
            json_body_response_preserialized(&id, body.into_string(), label)
        }
        other => frame_api_json_body_response(id, other, label),
    }
}

/// Tunnel adapter for the access family's historical ok/error envelope:
/// a 2xx JSON body renders as `{t:"response", id, ok:true,
/// result:<body>}` — the body-only shape, no `_httpStatus` metadata
/// (this family predates the injected-status envelope) — while an error
/// status surfaces the body's `error` string as the frame-level
/// `{ok:false, error}` shape the family has always answered with. A
/// byte response on these JSON-only methods is a wiring bug and fails
/// closed.
pub(crate) fn frame_api_ok_error_response(
    id: String,
    response: crate::web_gateway::ApiResponse,
    label: &str,
) -> serde_json::Value {
    match response {
        crate::web_gateway::ApiResponse::Json { status, body, .. } => {
            let body = body.into_string();
            if (200..300).contains(&status) {
                return json_body_response(id, body, label);
            }
            // The family's error bodies are the shared cores'
            // `{"error": <string>}` shape; the frame carries the string
            // itself (with the whole body as a defensive fallback).
            let error = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(|error| error.as_str())
                        .map(str::to_string)
                })
                .unwrap_or(body);
            serde_json::json!({
                "t": "response",
                "id": id,
                "ok": false,
                "error": error,
            })
        }
        crate::web_gateway::ApiResponse::Bytes { .. } => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("{label} returned an unexpected byte response"),
        }),
        // The Stream lane never renders as a single response frame; its
        // writer is the stream_* framer (S10). Reaching a buffered
        // adapter is a wiring bug.
        crate::web_gateway::ApiResponse::Stream { .. } => serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("{label} returned an unexpected stream response"),
        }),
    }
}

/// Tunnel adapter for byte-capable methods: `Bytes` becomes a
/// `byte_stream_start/chunk/end` sequence — chunking, credits, and
/// backpressure stay wire.rs-owned — with the neutral fn's `meta`
/// object emitted verbatim as `byte_stream_end.result` (and the
/// stream's filename lifted from it); JSON responses (the error
/// shapes) ride the plain response envelope.
pub(crate) fn frame_api_task_response(
    id: String,
    response: crate::web_gateway::ApiResponse,
    stream_suffix: &str,
    label: &str,
) -> ControlTaskResponse {
    match response {
        crate::web_gateway::ApiResponse::Bytes {
            content_type,
            bytes: crate::web_gateway::BytesPayload::InMemory(bytes),
            meta,
            ..
        } => {
            let filename = meta
                .get("filename")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            ControlTaskResponse {
                id: id.clone(),
                frame: serde_json::Value::Null,
                byte_stream: Some(ControlByteStream {
                    id: id.clone(),
                    stream_id: format!("{id}:{stream_suffix}"),
                    content_type,
                    filename,
                    bytes,
                    result: meta,
                }),
                done: true,
            }
        }
        json @ crate::web_gateway::ApiResponse::Json { .. } => ControlTaskResponse {
            id: id.clone(),
            frame: frame_api_response(id, json, label),
            byte_stream: None,
            done: true,
        },
        // The Stream lane's writer is the stream_* framer (S10); a
        // byte-capable buffered method never answers on it.
        crate::web_gateway::ApiResponse::Stream { .. } => ControlTaskResponse {
            id: id.clone(),
            frame: serde_json::json!({
                "t": "response",
                "id": id,
                "ok": false,
                "error": format!("{label} returned an unexpected stream response"),
            }),
            byte_stream: None,
            done: true,
        },
    }
}

#[allow(clippy::too_many_arguments)] // established internal signature: the params are distinct dependencies, not a bundle
pub(crate) fn control_frame_response(
    text: &str,
    runtime: &mut ControlRuntime,
    task_tx: &mpsc::Sender<SequencedTaskResponse>,
    pending_requests: &mut PendingControlRequests,
    outbound_queue: &mut OutboundControlQueue,
    inbound_uploads: &mut HashMap<String, InboundUploadState>,
    terminal_events_tx: &mpsc::UnboundedSender<serde_json::Value>,
    terminal_output_tx: &mpsc::Sender<serde_json::Value>,
    terminal_forwarders: &mut HashMap<(String, String), tokio::task::JoinHandle<()>>,
    display_input_tx: &DisplayInputForwarder,
) -> Option<serde_json::Value> {
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    let t = parsed.get("t").and_then(|v| v.as_str()).unwrap_or("");
    let id = parsed
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !matches!(t, "hello" | "ping" | "request") {
        if let Err(error) = authorize_dashboard_control_frame(runtime, t) {
            return Some(dashboard_control_error_response(id, error));
        }
    }
    match t {
        "hello" => {
            runtime.response_credit_enabled = parsed
                .get("features")
                .and_then(|features| features.as_array())
                .map(|features| {
                    features.iter().any(|feature| {
                        matches!(feature.as_str(), Some("response_credit") | Some("credit"))
                    })
                })
                .unwrap_or(false);
            Some(serde_json::json!({
                "t": "hello_ack",
                "id": id,
                "protocol": CONTROL_PROTOCOL_VERSION,
                "session_id": runtime.session_id,
                "daemon_public_key": runtime.daemon_public_key,
                "features": control_features(),
            }))
        }
        "ping" => Some(serde_json::json!({
            "t": "pong",
            "id": id,
            "unix_ms": chrono::Utc::now().timestamp_millis(),
        })),
        "display_input" => {
            // Cloud hosts: the event rides the attachment; ordering is
            // preserved because the wire loop dispatches sequentially and
            // the attachment sender is a single ordered channel.
            if let Some(task_id) = parsed
                .get("host_id")
                .and_then(|value| value.as_str())
                .and_then(crate::codex_cloud_attach::cloud_host_task_id)
            {
                let _ = forward_cloud_frame(&parsed, task_id);
                return None;
            }
            // Ordered handoff to the per-connection forwarder (see
            // `spawn_display_input_forwarder`): the wire loop dispatches
            // frames sequentially and this send preserves that order —
            // never a per-event spawn, which would race events across
            // runtime workers and could invert kd/ku or md/mu pairs.
            display_input_tx.try_forward(parsed);
            None
        }
        "terminal_open" => {
            control_terminal_open_frame(parsed, runtime, terminal_output_tx, terminal_forwarders)
        }
        "terminal_input" => control_terminal_input_frame(parsed, runtime),
        "terminal_resize" => control_terminal_resize_frame(parsed, runtime),
        "terminal_close" => control_terminal_close_frame(parsed, runtime, terminal_forwarders),
        "terminal_share" => control_terminal_share_frame(parsed, runtime, terminal_events_tx),
        "display_open" => {
            control_cloud_display_open_frame(parsed, terminal_output_tx, terminal_forwarders)
        }
        "display_close" => control_cloud_display_close_frame(parsed, terminal_forwarders),
        "presence_frame" => control_presence_frame(parsed, runtime.clone()),
        "egress_response" | "egress_chunk" | "egress_end" | "egress_error"
        | "egress_request_ack" => {
            crate::credential_egress::handle_browser_frame(&runtime.session_id, t, &parsed);
            None
        }
        "upload_start" => {
            control_upload_start_frame(id, parsed, runtime, pending_requests, inbound_uploads)
        }
        "upload_chunk" => control_upload_chunk_frame(id, parsed, pending_requests, inbound_uploads),
        "upload_end" => control_upload_end_frame(
            id,
            parsed,
            runtime,
            task_tx,
            pending_requests,
            inbound_uploads,
        ),
        "request" => {
            // Root rejection of empty/absent ids, BEFORE any spawn: a
            // request without an id cannot receive a correlated response,
            // so it has no legitimate use on this lane (the dashboard
            // client always mints `dc-<ts>-<seq>` ids) — while an
            // empty-id response would bypass the outbound queue (it is
            // unaddressable) and response chunking, direct-sending
            // successful payloads even on a congested wire. The rejection
            // itself is an ok:false frame, budgeted at the error-class
            // seam like every other cheap-to-mint refusal.
            if id.is_empty() {
                return Some(dashboard_control_error_response(
                    id,
                    "request frames require a non-empty id",
                ));
            }
            let method = parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let params = parsed.get("params").cloned();
            if let Err(error) = authorize_dashboard_control_method(runtime, method, params.as_ref())
            {
                return Some(dashboard_control_error_response(id, error));
            }
            match method {
                "status" => Some(status_response_frame(id, runtime)),
                "api_credential_lease_grant" => {
                    let params_ref = params.as_ref();
                    let kind = params_ref
                        .and_then(|p| optional_string_param(p, &["kind"]))
                        .unwrap_or_default();
                    let label = params_ref
                        .and_then(|p| optional_string_param(p, &["label"]))
                        .unwrap_or_default();
                    let material = params_ref
                        .and_then(|p| optional_string_param(p, &["material", "secret"]))
                        .unwrap_or_default();
                    // Oauth kinds only: "access_token" (browser-refreshed,
                    // refresh token never leaves the vault) vs the
                    // "full_credential" opt-in; omitted means full.
                    let mode = params_ref.and_then(|p| optional_string_param(p, &["mode"]));
                    let ttl_ms = match params_ref {
                        Some(p) => match optional_u64_param(p, &["ttl_ms"]) {
                            Ok(value) => value,
                            Err(error) => return Some(dashboard_control_error_response(id, error)),
                        },
                        None => None,
                    };
                    let offline_ms = match params_ref {
                        Some(p) => match optional_u64_param(p, &["offline_ms"]) {
                            Ok(value) => value,
                            Err(error) => return Some(dashboard_control_error_response(id, error)),
                        },
                        None => None,
                    };
                    Some(
                        match crate::credential_leases::grant(
                            &kind,
                            &label,
                            &material,
                            mode.as_deref(),
                            runtime.grant.label(),
                            runtime.grant.custody_origin_class(),
                            ttl_ms,
                            offline_ms,
                        ) {
                            Ok(outcome) => serde_json::json!({
                                "t": "response",
                                "id": id,
                                "ok": true,
                                "result": {
                                    "lease_id": outcome.lease_id,
                                    "kind": outcome.kind,
                                    "expires_at_unix_ms": outcome.expires_at_unix_ms,
                                    "replaced": outcome.replaced,
                                },
                            }),
                            Err(error) => dashboard_control_error_response(
                                id,
                                format!("credential lease grant failed: {error}"),
                            ),
                        },
                    )
                }
                "api_credential_lease_renew" => {
                    let lease_id = params
                        .as_ref()
                        .and_then(|p| optional_string_param(p, &["lease_id", "leaseId"]))
                        .unwrap_or_default();
                    Some(match crate::credential_leases::renew(&lease_id) {
                        Ok(expires_at_unix_ms) => serde_json::json!({
                            "t": "response",
                            "id": id,
                            "ok": true,
                            "result": {
                                "lease_id": lease_id,
                                "expires_at_unix_ms": expires_at_unix_ms,
                            },
                        }),
                        Err(error) => dashboard_control_error_response(
                            id,
                            format!("credential lease renew failed: {error}"),
                        ),
                    })
                }
                "api_credential_lease_revoke" => {
                    // Selector: lease_id or kind revokes one; omitted
                    // revokes every lease on this daemon.
                    let selector = params
                        .as_ref()
                        .and_then(|p| optional_string_param(p, &["lease_id", "leaseId", "kind"]));
                    let revoked = crate::credential_leases::revoke(
                        selector.as_deref(),
                        runtime.grant.label(),
                        runtime.grant.custody_origin_class(),
                    );
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": { "revoked": revoked },
                    }))
                }
                "api_credential_lease_status" => {
                    let leases: Vec<serde_json::Value> = crate::credential_leases::status_entries()
                        .into_iter()
                        .map(|entry| {
                            serde_json::json!({
                                "lease_id": entry.lease_id,
                                "kind": entry.kind,
                                "label": entry.label,
                                "mode": entry.mode.as_str(),
                                "granted_by": entry.granted_by,
                                "granted_at_unix_ms": entry.granted_at_unix_ms,
                                "renewed_at_unix_ms": entry.renewed_at_unix_ms,
                                "expires_at_unix_ms": entry.expires_at_unix_ms,
                                "ttl_ms": entry.ttl_ms,
                                "offline_ms": entry.offline_ms,
                                "use_count": entry.use_count,
                            })
                        })
                        .collect();
                    // The per-session path indicator: which providers are
                    // currently fueled by a browser relay instead of a lease.
                    let egress: Vec<serde_json::Value> = crate::credential_egress::relay_status()
                        .into_iter()
                        .map(|relay| {
                            serde_json::json!({
                                "kind": relay.kind,
                                "label": relay.label,
                                "session_id": relay.session_id,
                                "since_unix_ms": relay.since_unix_ms,
                            })
                        })
                        .collect();
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": {
                            "leases": leases,
                            "egress": egress,
                            "expired_note": crate::credential_leases::expired_lease_note(),
                        },
                    }))
                }
                "api_credential_custody_trail" => {
                    // The daemon's own record of custody lifecycle events —
                    // metadata only, never material (see credential_audit.rs).
                    let events: Vec<serde_json::Value> = crate::credential_audit::recent(100)
                        .into_iter()
                        .map(|event| {
                            serde_json::json!({
                                "at_unix_ms": event.at_unix_ms,
                                "event": event.event,
                                "kind": event.kind,
                                "label": event.label,
                                "actor": event.actor,
                                "origin": event.origin,
                                "detail": event.detail,
                            })
                        })
                        .collect();
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": { "events": events },
                    }))
                }
                "api_daemon_vault_fetch" => {
                    // Blind storage: the blob is E2E ciphertext this daemon
                    // can neither read nor forge (vault_store.rs).
                    let result = match crate::vault_store::fetch() {
                        Some((revision, vault, updated_unix_ms)) => serde_json::json!({
                            "revision": revision,
                            "vault": vault,
                            "updated_unix_ms": updated_unix_ms,
                        }),
                        None => serde_json::json!({ "revision": 0, "vault": null }),
                    };
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": result,
                    }))
                }
                "api_daemon_vault_publish" => {
                    let params_ref = params.as_ref();
                    let revision = match params_ref
                        .map(|p| optional_u64_param(p, &["revision"]))
                        .unwrap_or(Ok(None))
                    {
                        Ok(value) => value.unwrap_or(0),
                        Err(error) => return Some(dashboard_control_error_response(id, error)),
                    };
                    let vault = params_ref
                        .and_then(|p| p.get("vault"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
                    Some(match crate::vault_store::publish(revision, vault, now) {
                        Ok(stored) => serde_json::json!({
                            "t": "response",
                            "id": id,
                            "ok": true,
                            "result": { "stored": stored, "revision": revision },
                        }),
                        Err(error) => dashboard_control_error_response(id, error.message()),
                    })
                }
                "api_daemon_vault_deposit_key_fetch" => {
                    let result = match crate::vault_deposits::load_deposit_key_in(
                        &crate::vault_deposits::deposit_key_path(),
                    ) {
                        Ok(Some(key)) => serde_json::json!({
                            "present": true,
                            "alg": key.alg,
                            "pub_raw_b64u": key.pub_raw_b64u,
                            "published_unix_ms": key.published_unix_ms,
                        }),
                        Ok(None) => serde_json::json!({ "present": false }),
                        Err(error) => return Some(dashboard_control_error_response(id, error)),
                    };
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": result,
                    }))
                }
                "api_daemon_vault_deposit_key_publish" => {
                    let params_ref = params.as_ref();
                    let pub_raw_b64u = params_ref
                        .and_then(|p| p.get("pub_raw_b64u"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_default();
                    let alg = params_ref
                        .and_then(|p| p.get("alg"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("ECDH-P256")
                        .to_string();
                    let key = crate::vault_deposits::DepositKey {
                        alg,
                        pub_raw_b64u,
                        published_unix_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
                    };
                    Some(
                        match crate::vault_deposits::save_deposit_key_in(
                            &crate::vault_deposits::deposit_key_path(),
                            &key,
                        ) {
                            Ok(()) => serde_json::json!({
                                "t": "response",
                                "id": id,
                                "ok": true,
                                "result": { "stored": true },
                            }),
                            Err(error) => dashboard_control_error_response(id, error),
                        },
                    )
                }
                "api_daemon_vault_deposits_fetch" => Some(
                    match crate::vault_deposits::list_deposits_in(
                        &crate::vault_deposits::deposits_dir(),
                    ) {
                        Ok(deposits) => serde_json::json!({
                            "t": "response",
                            "id": id,
                            "ok": true,
                            "result": {
                                "deposits": serde_json::to_value(&deposits)
                                    .unwrap_or(serde_json::Value::Null),
                            },
                        }),
                        Err(error) => dashboard_control_error_response(id, error),
                    },
                ),
                "api_daemon_vault_deposits_consume" => {
                    let ids: Vec<String> = params
                        .as_ref()
                        .and_then(|p| p.get("ids"))
                        .and_then(|v| v.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|v| v.as_str())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let removed = crate::vault_deposits::consume_deposits_in(
                        &crate::vault_deposits::deposits_dir(),
                        &ids,
                    );
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": { "removed": removed },
                    }))
                }
                "api_credential_egress_register" => {
                    let kinds: Vec<String> = params
                        .as_ref()
                        .and_then(|p| p.get("kinds"))
                        .and_then(|v| v.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|v| v.as_str())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    // Relay-attach capability: absent (old/cached relay
                    // pages) keeps the legacy push-all request path.
                    let request_credits = params
                        .as_ref()
                        .and_then(|p| p.get("request_credits"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    Some(match runtime.control_frames_tx.clone() {
                        None => dashboard_control_error_response(
                            id,
                            "this transport cannot carry egress frames",
                        ),
                        Some(frames_tx) => match crate::credential_egress::register(
                            &runtime.session_id,
                            runtime.grant.label(),
                            runtime.grant.custody_origin_class(),
                            &kinds,
                            request_credits,
                            frames_tx,
                        ) {
                            Ok(registered) => serde_json::json!({
                                "t": "response",
                                "id": id,
                                "ok": true,
                                "result": { "registered": registered },
                            }),
                            Err(error) => dashboard_control_error_response(
                                id,
                                format!("egress registration failed: {error}"),
                            ),
                        },
                    })
                }
                "api_credential_egress_unregister" => {
                    let kinds: Option<Vec<String>> = params
                        .as_ref()
                        .and_then(|p| p.get("kinds"))
                        .and_then(|v| v.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|v| v.as_str())
                                .map(str::to_string)
                                .collect()
                        });
                    let unregistered =
                        crate::credential_egress::unregister(&runtime.session_id, kinds.as_deref());
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": { "unregistered": unregistered },
                    }))
                }
                "api_peers" => match runtime.peer_registry.as_ref() {
                    Some(registry) => {
                        let result = serde_json::from_str::<serde_json::Value>(
                            &crate::web_gateway::peers_list_response_body(registry),
                        )
                        .unwrap_or_else(|_| serde_json::json!({"peers":[]}));
                        Some(serde_json::json!({
                            "t": "response",
                            "id": id,
                            "ok": true,
                            "result": result,
                        }))
                    }
                    None => Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": false,
                        "error": "peer registry unavailable",
                    })),
                },
                // The access inspect/connect/tier twins delegate to the
                // S6 neutral cores under the family's historical
                // ok/error envelope; the transport edge resolves the
                // ambient cert dir (hermeticity convention).
                "api_dashboard_targets" => {
                    let current_principal = runtime.grant.access_principal();
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::dashboard_targets_api_response(
                            &runtime.agent_card,
                            runtime.peer_registry.as_ref(),
                            crate::web_gateway::local_daemon_tier(
                                &crate::access::backend::select_backend().cert_dir(),
                            )
                            .as_deref(),
                            Some(&current_principal),
                        ),
                        "dashboard targets",
                    ))
                }
                "api_dashboard_tabs" => Some(frame_api_ok_error_response(
                    id,
                    crate::web_gateway::dashboard_tabs_api_response(&runtime.tabs),
                    "dashboard tabs",
                )),
                "api_access_overview" => {
                    let current_principal = runtime.grant.access_principal();
                    let cert_dir = crate::access::backend::select_backend().cert_dir();
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::access_overview_api_response(
                            &cert_dir,
                            &runtime.agent_card,
                            runtime.peer_registry.as_ref(),
                            &current_principal,
                        ),
                        "access overview",
                    ))
                }
                "api_access_iam_state" => Some(frame_api_ok_error_response(
                    id,
                    crate::web_gateway::access_iam_state_api_response(
                        &crate::access::backend::select_backend().cert_dir(),
                    ),
                    "access iam state",
                )),
                "api_access_enrollment_requests" => Some(frame_api_ok_error_response(
                    id,
                    crate::web_gateway::access_enrollment_requests_api_response(
                        &crate::access::backend::select_backend().cert_dir(),
                    ),
                    "access enrollment requests",
                )),
                "api_access_enrollment_decide" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    // Transport edge resolves the ambient cert dir
                    // (hermeticity convention).
                    let cert_dir = crate::access::backend::select_backend().cert_dir();
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::access_enrollment_decide_api_response(
                            &cert_dir,
                            params,
                            &runtime.grant.access_principal(),
                        ),
                        "enrollment decide",
                    ))
                }
                "api_access_connect_status" => Some(frame_api_ok_error_response(
                    id,
                    crate::web_gateway::access_connect_status_api_response(),
                    "connect status",
                )),
                "api_access_connect_claim_code" => Some(frame_api_ok_error_response(
                    id,
                    crate::web_gateway::access_connect_claim_code_api_response(),
                    "connect claim code",
                )),
                "api_access_connect_config" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::access_connect_config_api_response(
                            params,
                            runtime.project_root.as_deref(),
                        ),
                        "connect config",
                    ))
                }
                "api_access_set_tier" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    let actor = runtime.grant.access_principal();
                    // Transport edge resolves the ambient cert dir
                    // (hermeticity convention).
                    let cert_dir = crate::access::backend::select_backend().cert_dir();
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::access_tier_settings_api_response(
                            &cert_dir, params, &actor,
                        ),
                        "trust tier settings",
                    ))
                }
                "api_fleet_cert_request" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::fleet_cert_request_api_response(params),
                        "fleet cert request",
                    ))
                }
                // The seven org-manage twins delegate to the S6 neutral
                // core (leaf addressed by method name); the signed-org
                // doorbell quartet below keeps its legacy path until its
                // own slice ports it.
                "api_access_org_trust"
                | "api_access_org_revoke"
                | "api_access_org_issue"
                | "api_access_org_revoke_member"
                | "api_access_org_issuer_init"
                | "api_access_org_issuer_delegate"
                | "api_access_org_issuer_install" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    let leaf = crate::web_gateway::OrgManageLeaf::from_control_method(method)
                        .expect("org-manage arm methods all map to leaves");
                    // Transport edge resolves the ambient cert dir
                    // (hermeticity convention).
                    let cert_dir = crate::access::backend::select_backend().cert_dir();
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::access_org_manage_api_response(&cert_dir, leaf, params),
                        "org manage",
                    ))
                }
                // The signed-org doorbell twins delegate to the S6
                // neutral cores under the family's ok/error envelope.
                // Their route rows are Public — the tunnel methods gate
                // stricter on purpose (documented op overrides on the
                // rows): a bound session is required to courier a
                // document through the tunnel.
                "api_access_org_present"
                | "api_access_org_orl"
                | "api_access_org_orl_apply"
                | "api_access_org_renew" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    // Transport edge resolves the ambient cert dir
                    // (hermeticity convention).
                    let cert_dir = crate::access::backend::select_backend().cert_dir();
                    let response = match method {
                        "api_access_org_orl" => crate::web_gateway::access_org_orl_api_response(
                            &cert_dir,
                            // Transport-owned addressing: the tunnel
                            // names the org in params; HTTP by path
                            // capture.
                            params.get("handle").and_then(|v| v.as_str()).unwrap_or(""),
                        ),
                        "api_access_org_orl_apply" => {
                            crate::web_gateway::access_org_orl_apply_api_response(&cert_dir, params)
                        }
                        "api_access_org_renew" => {
                            crate::web_gateway::access_org_renew_api_response(&cert_dir, params)
                        }
                        _ => crate::web_gateway::access_org_present_api_response(
                            &cert_dir,
                            params,
                            &runtime.agent_card,
                        ),
                    };
                    Some(frame_api_ok_error_response(id, response, "org doorbell"))
                }
                "api_access_iam_upsert_user_client_grant" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    // Transport edge resolves the ambient cert dir
                    // (hermeticity convention).
                    let cert_dir = crate::access::backend::select_backend().cert_dir();
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::access_iam_upsert_user_client_grant_api_response(
                            &cert_dir,
                            params,
                            &runtime.grant.access_principal(),
                        ),
                        "iam grant upsert",
                    ))
                }
                "api_access_iam_update_grant" => {
                    let params = params.unwrap_or_else(|| serde_json::json!({}));
                    // Transport edge resolves the ambient cert dir
                    // (hermeticity convention).
                    let cert_dir = crate::access::backend::select_backend().cert_dir();
                    Some(frame_api_ok_error_response(
                        id,
                        crate::web_gateway::access_iam_update_grant_api_response(
                            &cert_dir,
                            params,
                            &runtime.grant.access_principal(),
                        ),
                        "iam grant update",
                    ))
                }
                "subscribe_events" => {
                    runtime.events_subscribed = true;
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": {
                            "subscribed": true,
                        },
                    }))
                }
                "unsubscribe_events" => {
                    runtime.events_subscribed = false;
                    Some(serde_json::json!({
                        "t": "response",
                        "id": id,
                        "ok": true,
                        "result": {
                            "subscribed": false,
                        },
                    }))
                }
                "config" => Some(serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": true,
                    "result": &*runtime.config,
                })),
                "api_agent_card" => Some(serde_json::json!({
                    "t": "response",
                    "id": id,
                    "ok": true,
                    "result": &*runtime.agent_card,
                })),
                "api_cached_bootstrap_events" => Some(cached_bootstrap_events_response_frame(
                    id,
                    &runtime.bootstrap_caches,
                    &runtime.grant,
                )),
                "api_sessions_stream" => {
                    if pending_requests_at_capacity(pending_requests) {
                        return Some(dashboard_control_error_response(
                            id,
                            "too many in-flight requests on this connection",
                        ));
                    }
                    spawn_control_stream(
                        id,
                        method.to_string(),
                        params,
                        task_tx.clone(),
                        pending_requests,
                    );
                    None
                }
                // Every other declared method rides the spawned request
                // lane (transport-unification S11): the authorizer above
                // fail-closes undeclared names against the effective
                // method table (route-row tunnel specs ∪ the
                // `CONTROL_ONLY_METHODS` residue), so reaching this arm
                // means the method is declared — the per-name mirror list
                // this arm replaces could only drift out of sync with
                // those declarations. The spawned lane owns the
                // method→handler binding (byte-stream tasks and JSON
                // arms alike); a declared name it does not bind answers
                // with the same `unknown method` shape this match used to
                // return inline.
                _ => {
                    // Reservation at spawn time: each spawned handler may
                    // construct a response as large as the fs-read cap
                    // before queue admission runs, so unbounded spawns
                    // could build N full payloads the queue would then
                    // refuse. Same-id replacement stays allowed (it
                    // cancels its predecessor).
                    if pending_requests_at_capacity(pending_requests) {
                        return Some(dashboard_control_error_response(
                            id,
                            "too many in-flight requests on this connection",
                        ));
                    }
                    spawn_control_request(
                        id,
                        method.to_string(),
                        params,
                        runtime.clone(),
                        task_tx.clone(),
                        pending_requests,
                    );
                    None
                }
            }
        }
        "cancel" => {
            let pending_existed = pending_requests.cancel_remove(&id);
            let queued_existed = outbound_queue.cancel(&id);
            let upload_existed = inbound_uploads.remove(&id).is_some();
            let existed = pending_existed || queued_existed || upload_existed;
            Some(cancelled_control_response(id, existed))
        }
        "credit" => {
            let chunks = parsed
                .get("chunks")
                .and_then(|value| value.as_u64())
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(0);
            let chunk_id = parsed.get("chunk_id").and_then(|value| value.as_str());
            outbound_queue.grant_credit(&id, chunk_id, chunks);
            None
        }
        _ => Some(serde_json::json!({
            "t": "response",
            "id": id,
            "ok": false,
            "error": format!("unknown frame type: {t}"),
        })),
    }
}

/// Spawn-time admission for the spawned-work lanes
/// (`MAX_PENDING_CONTROL_REQUESTS`, live-work slots). No same-id
/// exemption: a replacement cannot make its predecessor's in-flight work
/// disappear, so it must fit under the same bound.
fn pending_requests_at_capacity(pending_requests: &PendingControlRequests) -> bool {
    pending_requests.at_capacity()
}

pub(crate) fn control_upload_error_response(
    id: String,
    status: u16,
    error: impl Into<String>,
) -> serde_json::Value {
    http_body_response(
        id,
        status,
        serde_json::json!({
            "ok": false,
            "error": error.into(),
        })
        .to_string(),
        "dashboard upload",
    )
}

pub(crate) fn control_upload_start_frame(
    id: String,
    frame: serde_json::Value,
    runtime: &ControlRuntime,
    pending_requests: &mut PendingControlRequests,
    inbound_uploads: &mut HashMap<String, InboundUploadState>,
) -> Option<serde_json::Value> {
    if id.is_empty() {
        return Some(control_upload_error_response(id, 400, "missing request id"));
    }
    let method = frame.get("method").and_then(|v| v.as_str()).unwrap_or("");
    // Derived, not mirrored (transport-unification S11): a method is
    // upload-deliverable iff its declaration says so — the `upload` flag
    // on its route-row tunnel spec or `CONTROL_ONLY_METHODS` residue
    // entry — replacing the per-name list this gate used to restate.
    // Undeclared names keep the historical 400 shape; the operation gate
    // below answers 403 like every other authorization failure.
    if !control_method_spec(method).is_some_and(|spec| spec.upload) {
        return Some(control_upload_error_response(
            id,
            400,
            format!("unknown upload method: {method}"),
        ));
    }
    if let Err(error) = authorize_dashboard_control_upload(runtime, method) {
        return Some(control_upload_error_response(id, 403, error));
    }
    let total_bytes = frame
        .get("total_bytes")
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    let expected_chunks = frame
        .get("chunks")
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    if total_bytes > crate::web_gateway::UPLOAD_MAX_BYTES {
        return Some(control_upload_error_response(
            id,
            413,
            format!(
                "body too large: {} bytes (cap is {})",
                total_bytes,
                crate::web_gateway::UPLOAD_MAX_BYTES
            ),
        ));
    }
    if total_bytes > 0 && expected_chunks == 0 {
        return Some(control_upload_error_response(
            id,
            400,
            "missing upload chunks",
        ));
    }
    if total_bytes == 0 && expected_chunks != 0 {
        return Some(control_upload_error_response(
            id,
            400,
            "empty upload declared chunks",
        ));
    }
    // Connection-level admission (same-id restart replaces its own slot):
    // a burst of upload_starts must not reserve unbounded spool space.
    // The live-work bound covers uploads too — the slot minted below is
    // held from the first frame through commit completion.
    if pending_requests_at_capacity(pending_requests) {
        return Some(control_upload_error_response(
            id,
            429,
            "too many in-flight requests on this connection",
        ));
    }
    // Committing uploads left `inbound_uploads` but their work and spool
    // live until the commit finishes — they count against the cap.
    let concurrent_elsewhere = inbound_uploads.keys().filter(|key| *key != &id).count()
        + pending_requests.committing_uploads();
    if concurrent_elsewhere >= MAX_INBOUND_UPLOADS_PER_CONNECTION {
        return Some(control_upload_error_response(
            id,
            429,
            format!("too many concurrent uploads (max {MAX_INBOUND_UPLOADS_PER_CONNECTION})"),
        ));
    }
    let declared_elsewhere: usize = inbound_uploads
        .iter()
        .filter(|(key, _)| *key != &id)
        .map(|(_, upload)| upload.total_bytes)
        .sum::<usize>()
        .saturating_add(pending_requests.committing_upload_bytes());
    if declared_elsewhere.saturating_add(total_bytes) > MAX_INBOUND_UPLOAD_TOTAL_BYTES {
        return Some(control_upload_error_response(
            id,
            429,
            "concurrent uploads exceed the connection's declared-bytes budget",
        ));
    }
    let spool = match UploadSpool::for_declared_size(total_bytes) {
        Ok(spool) => spool,
        Err(e) => {
            return Some(control_upload_error_response(
                id,
                500,
                format!("create tempfile: {e}"),
            ));
        }
    };
    inbound_uploads.remove(&id);
    // Reserve through the same generation-bearing admission the request
    // lane uses: the terminal task's response must match this generation,
    // and the RAII slot rides the receiving state into the commit task —
    // one continuous live-work slot from first frame to commit end.
    let (_cancel, generation, slot) = pending_requests.admit(&id);
    inbound_uploads.insert(
        id,
        InboundUploadState {
            method: method.to_string(),
            params: frame
                .get("params")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
            spool,
            total_bytes,
            expected_chunks,
            next_seq: 0,
            received_bytes: 0,
            generation,
            slot: Some(slot),
        },
    );
    None
}

pub(crate) fn control_upload_chunk_frame(
    id: String,
    frame: serde_json::Value,
    pending_requests: &mut PendingControlRequests,
    inbound_uploads: &mut HashMap<String, InboundUploadState>,
) -> Option<serde_json::Value> {
    let Some(upload) = inbound_uploads.get_mut(&id) else {
        pending_requests.cancel_remove(&id);
        return Some(control_upload_error_response(id, 400, "unknown upload id"));
    };
    let seq = frame
        .get("seq")
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(usize::MAX);
    if seq != upload.next_seq {
        inbound_uploads.remove(&id);
        pending_requests.cancel_remove(&id);
        return Some(control_upload_error_response(
            id,
            400,
            "upload chunk sequence mismatch",
        ));
    }
    let data = match frame.get("data").and_then(|value| value.as_str()) {
        Some(data) => data,
        None => {
            inbound_uploads.remove(&id);
            pending_requests.cancel_remove(&id);
            return Some(control_upload_error_response(
                id,
                400,
                "missing upload chunk data",
            ));
        }
    };
    let bytes = match base64::engine::general_purpose::STANDARD.decode(data) {
        Ok(bytes) => bytes,
        Err(_) => {
            inbound_uploads.remove(&id);
            pending_requests.cancel_remove(&id);
            return Some(control_upload_error_response(
                id,
                400,
                "invalid upload chunk data",
            ));
        }
    };
    upload.received_bytes = upload.received_bytes.saturating_add(bytes.len());
    if upload.received_bytes > upload.total_bytes {
        inbound_uploads.remove(&id);
        pending_requests.cancel_remove(&id);
        return Some(control_upload_error_response(
            id,
            400,
            "upload exceeded declared size",
        ));
    }
    if let Err(e) = upload.spool.append(&bytes) {
        inbound_uploads.remove(&id);
        pending_requests.cancel_remove(&id);
        return Some(control_upload_error_response(
            id,
            500,
            format!("write upload tempfile: {e}"),
        ));
    }
    upload.next_seq = upload.next_seq.saturating_add(1);
    None
}

pub(crate) fn control_upload_end_frame(
    id: String,
    frame: serde_json::Value,
    runtime: &ControlRuntime,
    task_tx: &mpsc::Sender<SequencedTaskResponse>,
    pending_requests: &mut PendingControlRequests,
    inbound_uploads: &mut HashMap<String, InboundUploadState>,
) -> Option<serde_json::Value> {
    let Some(mut upload) = inbound_uploads.remove(&id) else {
        pending_requests.cancel_remove(&id);
        return Some(control_upload_error_response(id, 400, "unknown upload id"));
    };
    let final_chunks = frame
        .get("chunks")
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(usize::MAX);
    if final_chunks != upload.expected_chunks
        || upload.next_seq != upload.expected_chunks
        || upload.received_bytes != upload.total_bytes
    {
        pending_requests.cancel_remove(&id);
        return Some(control_upload_error_response(id, 400, "incomplete upload"));
    }
    if let Err(e) = upload.spool.finish() {
        pending_requests.cancel_remove(&id);
        return Some(control_upload_error_response(
            id,
            500,
            format!("flush upload tempfile: {e}"),
        ));
    }
    let runtime = runtime.clone();
    let task_tx = task_tx.clone();
    // Commit tasks run to completion (abandoning a store commit at an
    // arbitrary await point is worse than finishing it); the generation
    // gate on the response is what keeps a superseded commit from
    // reaching the wire or freeing its replacement's reservation.
    // Run-to-completion is fine — UNBOUNDED run-to-completion is not:
    // the commit occupies its live-work slot (taken out of the state so
    // it survives the handlers consuming `upload`) plus a committing-
    // upload slot that the upload 8-cap counts, both until the commit
    // actually finishes.
    let generation = upload.generation;
    let commit_slot = pending_requests.upload_commit_slot(upload.received_bytes);
    tokio::spawn(async move {
        let mut upload = upload;
        let _slot = upload.slot.take();
        let _commit_slot = commit_slot;
        let response = match upload.method.as_str() {
            "api_session_current_upload" => {
                api_session_current_upload_task_response(id.clone(), upload, runtime).await
            }
            "api_transfer_upload_chunk" => {
                api_transfer_upload_chunk_task_response(id.clone(), upload, runtime).await
            }
            "api_fs_write" => api_fs_write_upload_task_response(id.clone(), upload, runtime).await,
            "api_media_annotation_attach" => {
                api_media_annotation_upload_task_response(id.clone(), upload, runtime, false).await
            }
            "api_media_annotation_submit" => {
                api_media_annotation_upload_task_response(id.clone(), upload, runtime, true).await
            }
            "api_media_clip_frame" => {
                api_media_clip_frame_upload_task_response(id.clone(), upload, runtime).await
            }
            "api_presence_video_frame" => {
                api_presence_video_frame_upload_task_response(id.clone(), upload, runtime).await
            }
            method => ControlTaskResponse {
                id: id.clone(),
                frame: control_upload_error_response(
                    id.clone(),
                    400,
                    format!("unknown upload method: {method}"),
                ),
                byte_stream: None,
                done: true,
            },
        };
        let _ = task_tx.send((generation, response)).await;
    });
    None
}

pub(crate) fn terminal_frame_key(frame: &serde_json::Value) -> (String, String) {
    let host_id = frame
        .get("host_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("local")
        .to_string();
    let terminal_id = frame
        .get("terminal_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("shell-0")
        .to_string();
    (host_id, terminal_id)
}

pub(crate) fn terminal_frame_dimension(frame: &serde_json::Value, key: &str, default: u16) -> u16 {
    frame
        .get(key)
        .and_then(|value| value.as_u64())
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

/// Push one dashboard frame onto a connected cloud worker's attachment.
/// The per-frame IAM gate already cleared the same terminal operations
/// the local registry would demand; past it, home spends its own (total)
/// authority on the worker.
/// Reserved forwarder-map slot for a connection's cloud display
/// subscription. Terminal forwarders key by (host_id, terminal_id); the
/// display viewer is one-per-host, so it parks under a slot no browser
/// terminal_id can collide with (control characters never survive the
/// frame field extraction as meaningful ids).
const CLOUD_DISPLAY_FORWARDER_SLOT: &str = "\u{1}cloud-display";

/// `display_open` for `cloud:<task_id>` hosts: forward the open over the
/// task's attachment and subscribe this connection to the worker's
/// display reply frames (opened/tiles/closed/error), routed onto the same
/// bounded outbound lane terminal output rides. Re-open replaces the
/// forwarder (slice-2 dedup parity). The DisplayView floor was enforced
/// by the frame table before dispatch.
pub(crate) fn control_cloud_display_open_frame(
    frame: serde_json::Value,
    terminal_output_tx: &mpsc::Sender<serde_json::Value>,
    terminal_forwarders: &mut HashMap<(String, String), tokio::task::JoinHandle<()>>,
) -> Option<serde_json::Value> {
    let host_id = frame
        .get("host_id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let error_host = host_id.clone();
    let error_frame = move |error: String| {
        serde_json::json!({
            "t": "display_error",
            "host_id": error_host.clone(),
            "error": error,
        })
    };
    let Some(task_id) = crate::codex_cloud_attach::cloud_host_task_id(&host_id) else {
        // Local displays bootstrap via api_display_bootstrap + WebRTC;
        // this frame kind exists for cloud hosts alone.
        let refusal = error_frame("display_open addresses cloud: hosts only".to_string());
        let tx = terminal_output_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(refusal).await;
        });
        return None;
    };
    let forwarder_key = (host_id.clone(), CLOUD_DISPLAY_FORWARDER_SLOT.to_string());
    if let Some(handle) = terminal_forwarders.remove(&forwarder_key) {
        handle.abort();
    }
    let channel = crate::codex_cloud_attach::attachment_channel(task_id)
        .ok_or_else(|| "cloud worker has no live attachment".to_string());
    let terminal_output_tx = terminal_output_tx.clone();
    let host = host_id.clone();
    let handle = tokio::spawn(async move {
        let (to_worker, mut from_worker) = match channel {
            Ok(channel) => channel,
            Err(error) => {
                let _ = terminal_output_tx.send(error_frame(error)).await;
                return;
            }
        };
        if to_worker.send(frame.to_string()).await.is_err() {
            let _ = terminal_output_tx
                .send(error_frame("cloud worker detached".to_string()))
                .await;
            return;
        }
        loop {
            match from_worker.recv().await {
                Ok(text) => {
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    let kind = value.get("t").and_then(|v| v.as_str()).unwrap_or("");
                    let reply_host = value.get("host_id").and_then(|v| v.as_str()).unwrap_or("");
                    if reply_host == host
                        && matches!(
                            kind,
                            "display_opened" | "display_tiles" | "display_closed" | "display_error"
                        )
                        && terminal_output_tx.send(value).await.is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    let _ = terminal_output_tx
                        .send(error_frame("cloud worker detached".to_string()))
                        .await;
                    break;
                }
            }
        }
    });
    terminal_forwarders.insert(forwarder_key, handle);
    None
}

/// `display_close` for cloud hosts: tell the worker to stop its stream,
/// then drop this connection's subscription. The browser initiated the
/// close and tears down its own viewer, so the forwarder need not
/// survive to relay the worker's `display_closed` ack.
pub(crate) fn control_cloud_display_close_frame(
    frame: serde_json::Value,
    terminal_forwarders: &mut HashMap<(String, String), tokio::task::JoinHandle<()>>,
) -> Option<serde_json::Value> {
    let host_id = frame
        .get("host_id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    if let Some(task_id) = crate::codex_cloud_attach::cloud_host_task_id(&host_id) {
        let _ = forward_cloud_frame(&frame, task_id);
    }
    if let Some(handle) =
        terminal_forwarders.remove(&(host_id, CLOUD_DISPLAY_FORWARDER_SLOT.to_string()))
    {
        handle.abort();
    }
    None
}

fn forward_cloud_frame(frame: &serde_json::Value, task_id: &str) -> Result<(), String> {
    let Some((to_worker, _)) = crate::codex_cloud_attach::attachment_channel(task_id) else {
        return Err("cloud worker has no live attachment".to_string());
    };
    to_worker
        .try_send(frame.to_string())
        .map_err(|_| "cloud worker attachment is congested; frame dropped".to_string())
}

pub(crate) fn control_terminal_open_frame(
    frame: serde_json::Value,
    runtime: &ControlRuntime,
    terminal_output_tx: &mpsc::Sender<serde_json::Value>,
    terminal_forwarders: &mut HashMap<(String, String), tokio::task::JoinHandle<()>>,
) -> Option<serde_json::Value> {
    let (host_id, terminal_id) = terminal_frame_key(&frame);
    let cols = terminal_frame_dimension(&frame, "cols", 80);
    let rows = terminal_frame_dimension(&frame, "rows", 24);
    let forwarder_key = (host_id.clone(), terminal_id.clone());
    if let Some(handle) = terminal_forwarders.remove(&forwarder_key) {
        handle.abort();
    }
    if let Some(task_id) = crate::codex_cloud_attach::cloud_host_task_id(&host_id) {
        // A cloud open always attaches-or-spawns ON THE WORKER, so it
        // demands the same shell.spawn a local create would; view-only
        // grants stop here.
        let error_host = host_id.clone();
        let error_term = terminal_id.clone();
        let error_frame = move |error: String| {
            serde_json::json!({
                "t": "terminal_error",
                "host_id": error_host.clone(),
                "terminal_id": error_term.clone(),
                "error": error,
            })
        };
        let spawn_allowed = runtime_operation_decision(
            runtime,
            crate::peer::access_policy::PeerOperation::ShellSpawn,
        )
        .allowed;
        let channel = if spawn_allowed {
            crate::codex_cloud_attach::attachment_channel(task_id)
                .ok_or_else(|| "cloud worker has no live attachment".to_string())
        } else {
            Err("shell.spawn is required to open a cloud worker terminal".to_string())
        };
        let terminal_output_tx = terminal_output_tx.clone();
        let host = host_id.clone();
        let term = terminal_id.clone();
        let handle = tokio::spawn(async move {
            let (to_worker, mut from_worker) = match channel {
                Ok(channel) => channel,
                Err(error) => {
                    let _ = terminal_output_tx.send(error_frame(error)).await;
                    return;
                }
            };
            if to_worker.send(frame.to_string()).await.is_err() {
                let _ = terminal_output_tx
                    .send(error_frame("cloud worker detached".to_string()))
                    .await;
                return;
            }
            loop {
                match from_worker.recv().await {
                    Ok(text) => {
                        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                            continue;
                        };
                        let (reply_host, reply_term) = terminal_frame_key(&value);
                        if reply_host == host
                            && reply_term == term
                            && terminal_output_tx.send(value).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let _ = terminal_output_tx
                            .send(error_frame("cloud worker detached".to_string()))
                            .await;
                        break;
                    }
                }
            }
        });
        terminal_forwarders.insert(forwarder_key, handle);
        return None;
    }
    let registry = runtime.terminal_registry.clone();
    // Everything this task emits — the open ack/error and the output
    // stream — rides the BOUNDED terminal lane, so the ack keeps FIFO
    // order ahead of the first output frame, and when the wire congests
    // the `send().await` parks this task while terminal.rs's per-listener
    // drop-oldest bound holds the memory line (see `control_driver`).
    let terminal_output_tx = terminal_output_tx.clone();
    // Attach needs only the terminal.view floor already enforced by the
    // frame table; creating a shell needs shell.spawn, decided at frame
    // time so expiry mid-connection is honored. A grant-level fs scope
    // makes the new shell a sandboxed one.
    let actor = runtime.grant.terminal_actor();
    let spawn_policy = crate::terminal::ShellSpawnPolicy {
        may_spawn: runtime_operation_decision(
            runtime,
            crate::peer::access_policy::PeerOperation::ShellSpawn,
        )
        .allowed,
        shared: frame
            .get("shared")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        scope: runtime.grant.filesystem(),
    };
    let handle = tokio::spawn(async move {
        let key = crate::terminal::TerminalKey {
            host_id: host_id.clone(),
            terminal_id: terminal_id.clone(),
        };
        match registry
            .open_or_attach(key, cols, rows, &actor, spawn_policy)
            .await
        {
            Ok((session, _created)) => {
                let mut rx = session.attach();
                let ack = serde_json::json!({
                    "t": "terminal_opened",
                    "host_id": host_id.clone(),
                    "terminal_id": terminal_id.clone(),
                    "shared": session.shared(),
                    "can_share": session.managed_by(&actor),
                });
                if terminal_output_tx.send(ack).await.is_err() {
                    return;
                }
                while let Some(event) = rx.recv().await {
                    let frame = match event {
                        crate::terminal::TerminalEvent::Output(bytes) => {
                            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            serde_json::json!({
                                "t": "terminal_output",
                                "host_id": host_id.clone(),
                                "terminal_id": terminal_id.clone(),
                                "data": data,
                            })
                        }
                        crate::terminal::TerminalEvent::Exited { status } => {
                            serde_json::json!({
                                "t": "terminal_exited",
                                "host_id": host_id.clone(),
                                "terminal_id": terminal_id.clone(),
                                "status": status,
                            })
                        }
                    };
                    if terminal_output_tx.send(frame).await.is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = terminal_output_tx
                    .send(serde_json::json!({
                        "t": "terminal_error",
                        "host_id": host_id,
                        "terminal_id": terminal_id,
                        "error": e.to_string(),
                    }))
                    .await;
            }
        }
    });
    terminal_forwarders.insert(forwarder_key, handle);
    None
}

pub(crate) fn control_terminal_input_frame(
    frame: serde_json::Value,
    runtime: &ControlRuntime,
) -> Option<serde_json::Value> {
    let (host_id, terminal_id) = terminal_frame_key(&frame);
    let data_b64 = frame
        .get("data")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let Ok(data) = base64::engine::general_purpose::STANDARD.decode(data_b64) else {
        return None;
    };
    if let Some(task_id) = crate::codex_cloud_attach::cloud_host_task_id(&host_id) {
        let _ = forward_cloud_frame(&frame, task_id);
        return None;
    }
    let registry = runtime.terminal_registry.clone();
    let actor = runtime.grant.terminal_actor();
    tokio::spawn(async move {
        let key = crate::terminal::TerminalKey {
            host_id,
            terminal_id,
        };
        if let Some(session) = registry.get_visible(&key, &actor).await {
            session.write_input_as(&data, &actor, "dashboard-tunnel");
        }
    });
    None
}

pub(crate) fn control_terminal_resize_frame(
    frame: serde_json::Value,
    runtime: &ControlRuntime,
) -> Option<serde_json::Value> {
    let (host_id, terminal_id) = terminal_frame_key(&frame);
    let cols = terminal_frame_dimension(&frame, "cols", 80);
    let rows = terminal_frame_dimension(&frame, "rows", 24);
    if let Some(task_id) = crate::codex_cloud_attach::cloud_host_task_id(&host_id) {
        let _ = forward_cloud_frame(&frame, task_id);
        return None;
    }
    let registry = runtime.terminal_registry.clone();
    let actor = runtime.grant.terminal_actor();
    tokio::spawn(async move {
        let key = crate::terminal::TerminalKey {
            host_id,
            terminal_id,
        };
        if let Some(session) = registry.get_visible(&key, &actor).await {
            session.resize(cols, rows);
        }
    });
    None
}

pub(crate) fn control_terminal_close_frame(
    frame: serde_json::Value,
    runtime: &ControlRuntime,
    terminal_forwarders: &mut HashMap<(String, String), tokio::task::JoinHandle<()>>,
) -> Option<serde_json::Value> {
    let (host_id, terminal_id) = terminal_frame_key(&frame);
    if let Some(handle) = terminal_forwarders.remove(&(host_id.clone(), terminal_id.clone())) {
        handle.abort();
    }
    if let Some(task_id) = crate::codex_cloud_attach::cloud_host_task_id(&host_id) {
        let _ = forward_cloud_frame(&frame, task_id);
        return None;
    }
    let registry = runtime.terminal_registry.clone();
    let actor = runtime.grant.terminal_actor();
    tokio::spawn(async move {
        let key = crate::terminal::TerminalKey {
            host_id,
            terminal_id,
        };
        registry.close_visible(&key, &actor).await;
    });
    None
}

pub(crate) fn control_terminal_share_frame(
    frame: serde_json::Value,
    runtime: &ControlRuntime,
    terminal_events_tx: &mpsc::UnboundedSender<serde_json::Value>,
) -> Option<serde_json::Value> {
    let (host_id, terminal_id) = terminal_frame_key(&frame);
    let shared = frame
        .get("shared")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    if crate::codex_cloud_attach::cloud_host_task_id(&host_id).is_some() {
        let _ = terminal_events_tx.send(serde_json::json!({
            "t": "terminal_error",
            "host_id": host_id,
            "terminal_id": terminal_id,
            "error": "sharing is not available on a cloud worker terminal",
        }));
        return None;
    }
    let registry = runtime.terminal_registry.clone();
    let actor = runtime.grant.terminal_actor();
    let terminal_events_tx = terminal_events_tx.clone();
    tokio::spawn(async move {
        let key = crate::terminal::TerminalKey {
            host_id: host_id.clone(),
            terminal_id: terminal_id.clone(),
        };
        let msg = match registry.set_shared(&key, &actor, shared).await {
            Some(state) => serde_json::json!({
                "t": "terminal_shared",
                "host_id": host_id,
                "terminal_id": terminal_id,
                "shared": state,
            }),
            None => serde_json::json!({
                "t": "terminal_error",
                "host_id": host_id,
                "terminal_id": terminal_id,
                "error": "not allowed: only the session owner or root can change sharing",
            }),
        };
        let _ = terminal_events_tx.send(msg);
    });
    None
}

pub(crate) fn control_presence_frame(
    frame: serde_json::Value,
    runtime: ControlRuntime,
) -> Option<serde_json::Value> {
    let id = frame
        .get("id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let payload = frame
        .get("frame")
        .or_else(|| frame.get("payload"))
        .cloned()
        .unwrap_or(frame);
    tokio::spawn(async move {
        handle_dashboard_presence_frame(payload, runtime).await;
    });
    if id.is_empty() {
        None
    } else {
        Some(serde_json::json!({
            "t": "presence_ack",
            "id": id,
            "ok": true,
        }))
    }
}

pub(crate) async fn handle_dashboard_presence_frame(
    frame: serde_json::Value,
    runtime: ControlRuntime,
) {
    let frame_type = frame
        .get("t")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    match frame_type {
        "presence_connect" => dashboard_presence_connect(frame, runtime).await,
        "presence_disconnect" => dashboard_presence_disconnect(runtime).await,
        "make_active" => dashboard_make_active(frame, runtime).await,
        "voice_log" => dashboard_voice_log(frame, runtime).await,
        "presence_checkpoint" => dashboard_presence_checkpoint(frame, runtime).await,
        "voice_diagnostic" => dashboard_voice_diagnostic(frame, runtime).await,
        "live_usage_update" => dashboard_live_usage_update(frame, runtime).await,
        "tool_request" => dashboard_tool_request(frame, runtime).await,
        "async_query" => dashboard_async_query(frame, runtime).await,
        _ => {
            eprintln!("[dashboard/control] ignored unsupported presence frame: {frame_type}");
        }
    }
}

pub(crate) fn dashboard_control_emit_browser_event(
    runtime: &ControlRuntime,
    payload: serde_json::Value,
) {
    if let Some(tx) = &runtime.control_frames_tx {
        let _ = tx.send(serde_json::json!({
            "t": "event",
            "payload": payload,
        }));
    }
}

pub(crate) async fn dashboard_presence_connect(frame: serde_json::Value, runtime: ControlRuntime) {
    let server_session_id = frame
        .get("server_session_id")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let last_event_seq = frame
        .get("last_event_seq")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let provider = frame
        .get("provider")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            runtime
                .config
                .get("provider")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    let model = frame
        .get("model")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            runtime
                .config
                .get("model")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    let passive = frame
        .get("passive")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    if let (Some(bridge), Some(control_tx)) =
        (runtime.presence.as_ref(), runtime.control_frames_tx.clone())
    {
        bridge
            .connect(DashboardPresenceConnectRequest {
                session_id: runtime.session_id.clone(),
                control_tx,
                server_session_id,
                last_event_seq,
                provider,
                model,
                passive,
            })
            .await;
        return;
    }

    let active = runtime.shared_session.read().await;
    let query_ctx = active.query_ctx.clone();
    let session_log = active.session_log.clone();
    drop(active);

    if let Some(ctx) = &query_ctx {
        let conversation_ctx = crate::presence::build_conversation_context(&ctx.log_dir, 20);
        if let Some(ps) = &ctx.presence_session {
            let mut session = ps.lock().unwrap_or_else(|e| e.into_inner());
            session.set_connected(true);
            let state = ctx
                .agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let welcome = session.build_welcome(last_event_seq, &state);
            dashboard_control_emit_browser_event(
                &runtime,
                serde_json::json!({
                    "t": "presence_welcome",
                    "session_id": welcome.session_id,
                    "state": welcome.state,
                    "events": welcome.events,
                    "last_checkpoint_summary": welcome.last_checkpoint_summary,
                    "current_seq": welcome.current_seq,
                    "is_active": true,
                    "conversation_context": conversation_ctx,
                }),
            );
        } else {
            dashboard_control_emit_browser_event(
                &runtime,
                serde_json::json!({
                    "t": "presence_welcome",
                    "is_active": true,
                    "conversation_context": conversation_ctx,
                }),
            );
        }
    } else {
        dashboard_control_emit_browser_event(
            &runtime,
            serde_json::json!({
                "t": "presence_welcome",
                "is_active": true,
            }),
        );
    }

    if let Some(sl) = session_log {
        if let Ok(mut log) = sl.lock() {
            log.presence_connected(provider.as_deref(), model.as_deref());
        }
    }
    runtime.bus.send(AppEvent::PresenceConnected {
        server_session_id,
        last_event_seq,
        live_provider: provider,
        live_model: model,
    });
}

pub(crate) async fn dashboard_presence_disconnect(runtime: ControlRuntime) {
    if let Some(bridge) = runtime.presence.as_ref() {
        bridge
            .disconnect(DashboardPresenceDisconnectRequest {
                session_id: runtime.session_id.clone(),
            })
            .await;
        return;
    }

    let active = runtime.shared_session.read().await;
    let query_ctx = active.query_ctx.clone();
    let session_log = active.session_log.clone();
    drop(active);
    if let Some(ctx) = query_ctx {
        if let Some(ps) = ctx.presence_session {
            ps.lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_connected(false);
        }
    }
    if let Some(sl) = session_log {
        if let Ok(mut log) = sl.lock() {
            log.presence_disconnected();
        }
    }
    runtime.bus.send(AppEvent::PresenceDisconnected);
}

pub(crate) async fn dashboard_make_active(frame: serde_json::Value, runtime: ControlRuntime) {
    let provider = frame
        .get("provider")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            runtime
                .config
                .get("provider")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    let model = frame
        .get("model")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            runtime
                .config
                .get("model")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    if let (Some(bridge), Some(control_tx)) =
        (runtime.presence.as_ref(), runtime.control_frames_tx.clone())
    {
        bridge
            .make_active(DashboardPresenceMakeActiveRequest {
                session_id: runtime.session_id.clone(),
                control_tx,
                provider,
                model,
            })
            .await;
        return;
    }
    dashboard_control_emit_browser_event(
        &runtime,
        serde_json::json!({
            "t": "active_granted",
            "is_active": true,
            "handover_context": "",
            "conversation_context": null,
        }),
    );
}

pub(crate) async fn dashboard_voice_log(frame: serde_json::Value, runtime: ControlRuntime) {
    let text = frame
        .get("text")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let seq = frame
        .get("seq")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let tool_context = frame
        .get("tool_context")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    if let Some(bridge) = runtime.presence.as_ref() {
        bridge.record_voice_log(text.clone());
    }
    let active = runtime.shared_session.read().await;
    let session_log = active.session_log.clone();
    drop(active);
    if let Some(sl) = session_log {
        if let Ok(mut log) = sl.lock() {
            log.voice_log(&text, seq, tool_context.as_deref());
        }
    }
    runtime.bus.send(AppEvent::VoiceLog {
        text,
        seq,
        tool_context,
    });
}

pub(crate) async fn dashboard_presence_checkpoint(
    frame: serde_json::Value,
    runtime: ControlRuntime,
) {
    let summary = frame
        .get("summary")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let last_event_seq = frame
        .get("last_event_seq")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let active = runtime.shared_session.read().await;
    let query_ctx = active.query_ctx.clone();
    let session_log = active.session_log.clone();
    drop(active);
    if let Some(ctx) = query_ctx {
        if let Some(ps) = ctx.presence_session {
            let checkpoint = presence_core::PresenceCheckpoint {
                summary: summary.clone(),
                last_event_seq,
            };
            let ack = ps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_checkpoint(checkpoint);
            dashboard_control_emit_browser_event(
                &runtime,
                serde_json::json!({
                    "t": "presence_checkpoint_ack",
                    "seq": ack.seq,
                }),
            );
        }
    }
    if let Some(sl) = session_log {
        if let Ok(mut log) = sl.lock() {
            log.presence_checkpoint(&summary, last_event_seq);
        }
    }
    runtime.bus.send(AppEvent::PresenceCheckpointReceived {
        summary,
        last_event_seq,
    });
}

pub(crate) async fn dashboard_voice_diagnostic(frame: serde_json::Value, runtime: ControlRuntime) {
    let kind = frame
        .get("kind")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown")
        .to_string();
    let detail = frame
        .get("detail")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let active = runtime.shared_session.read().await;
    let session_log = active.session_log.clone();
    drop(active);
    if let Some(sl) = session_log {
        if let Ok(mut log) = sl.lock() {
            log.voice_diagnostic(&kind, &detail);
        }
    }
    runtime.bus.send(AppEvent::VoiceDiagnostic { kind, detail });
}

pub(crate) fn json_u64(frame: &serde_json::Value, key: &str) -> u64 {
    frame.get(key).and_then(|value| value.as_u64()).unwrap_or(0)
}

pub(crate) async fn dashboard_live_usage_update(frame: serde_json::Value, runtime: ControlRuntime) {
    runtime.bus.send(AppEvent::LiveUsageUpdate {
        provider: frame
            .get("provider")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        model: frame
            .get("model")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        input_tokens: json_u64(&frame, "input_tokens"),
        output_tokens: json_u64(&frame, "output_tokens"),
        cached_tokens: json_u64(&frame, "cached_tokens"),
        total_tokens: json_u64(&frame, "total_tokens"),
        thinking_tokens: json_u64(&frame, "thinking_tokens"),
        input_text_tokens: json_u64(&frame, "input_text_tokens"),
        input_audio_tokens: json_u64(&frame, "input_audio_tokens"),
        input_image_tokens: json_u64(&frame, "input_image_tokens"),
        cached_text_tokens: json_u64(&frame, "cached_text_tokens"),
        cached_audio_tokens: json_u64(&frame, "cached_audio_tokens"),
        cached_image_tokens: json_u64(&frame, "cached_image_tokens"),
        output_text_tokens: json_u64(&frame, "output_text_tokens"),
        output_audio_tokens: json_u64(&frame, "output_audio_tokens"),
    });
}

pub(crate) fn dashboard_preview_text(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", truncate_str(s, max))
    }
}

pub(crate) fn dashboard_tool_result_frame(
    kind: &str,
    req_id: String,
    tool: Option<String>,
    query_result: crate::presence::ToolQueryResult,
) -> serde_json::Value {
    let mut response = serde_json::json!({
        "t": kind,
        "id": req_id,
        "result": query_result.text,
    });
    if let Some(tool) = tool {
        response["tool"] = serde_json::Value::String(tool);
    }
    if !query_result.images.is_empty() {
        let images = query_result
            .images
            .iter()
            .map(|img| {
                serde_json::json!({
                    "mime_type": img.media_type,
                    "data": img.data,
                })
            })
            .collect();
        response["images"] = serde_json::Value::Array(images);
    }
    response
}

pub(crate) async fn dashboard_tool_request(frame: serde_json::Value, runtime: ControlRuntime) {
    let req_id = frame
        .get("id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let tool = frame
        .get("tool")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let args = frame
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Object(Default::default()));

    let args_preview = serde_json::to_string(&args)
        .map(|s| dashboard_preview_text(&s, 200))
        .unwrap_or_default();
    runtime.bus.send(AppEvent::PresenceLog {
        message: format!("[tool_request] {}({})", tool, args_preview),
        level: Some(LogLevel::Debug),
        turn: None,
    });

    let active = runtime.shared_session.read().await;
    let query_ctx = active.query_ctx.clone();
    let frame_registry = active.frame_registry.clone();
    drop(active);

    let state = query_ctx
        .as_ref()
        .map(|ctx| {
            ctx.agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
        .unwrap_or_default();
    let action = crate::presence::dispatch_tool_call(&tool, &args, &state);

    let query_result = if let crate::presence::PresenceAction::SubmitTask(envelope) = action {
        let msg = format!("Task submitted: {}", envelope.task);
        if let Some(tx) = runtime.task_tx.as_ref() {
            let _ = tx.send(envelope).await;
        } else {
            let ctrl_action = crate::presence::PresenceAction::SubmitTask(envelope);
            if let Some((ctrl, _)) = crate::presence::action_to_control_msg(&ctrl_action) {
                runtime.bus.send(AppEvent::ControlCommand(ctrl));
            }
        }
        crate::presence::ToolQueryResult::text(msg)
    } else if let Some((ctrl, msg)) = crate::presence::action_to_control_msg(&action) {
        runtime.bus.send(AppEvent::ControlCommand(ctrl));
        crate::presence::ToolQueryResult::text(msg)
    } else {
        match action {
            crate::presence::PresenceAction::TextResult(text) => {
                crate::presence::ToolQueryResult::text(text)
            }
            crate::presence::PresenceAction::NeedsIO {
                tool_name,
                args: io_args,
            } => {
                if let Some(ctx) = query_ctx.as_ref() {
                    crate::presence::handle_tool_query(
                        &ctx.agent_state,
                        &ctx.project_root,
                        &ctx.log_dir,
                        &tool_name,
                        &io_args,
                        frame_registry.as_ref(),
                        ctx.context_injection.as_ref(),
                    )
                    .await
                    .unwrap_or_else(|| {
                        crate::presence::ToolQueryResult::text(format!("Unknown tool: {}", tool))
                    })
                } else {
                    crate::presence::ToolQueryResult::text(
                        "Presence query context not available".to_string(),
                    )
                }
            }
            _ => unreachable!(),
        }
    };

    runtime.bus.send(AppEvent::PresenceLog {
        message: format!(
            "[tool_response] {} -> {}",
            tool,
            dashboard_preview_text(&query_result.text, 200)
        ),
        level: Some(LogLevel::Debug),
        turn: None,
    });

    dashboard_control_emit_browser_event(
        &runtime,
        dashboard_tool_result_frame("tool_response", req_id, None, query_result),
    );
}

pub(crate) async fn dashboard_async_query(frame: serde_json::Value, runtime: ControlRuntime) {
    let req_id = frame
        .get("id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let tool = frame
        .get("tool")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let args = frame
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Object(Default::default()));

    runtime.bus.send(AppEvent::PresenceLog {
        message: format!("[async_query] {}", tool),
        level: Some(LogLevel::Debug),
        turn: None,
    });

    let active = runtime.shared_session.read().await;
    let query_ctx = active.query_ctx.clone();
    let frame_registry = active.frame_registry.clone();
    drop(active);

    let query_result = if let Some(ctx) = query_ctx.as_ref() {
        crate::presence::handle_tool_query(
            &ctx.agent_state,
            &ctx.project_root,
            &ctx.log_dir,
            &tool,
            &args,
            frame_registry.as_ref(),
            ctx.context_injection.as_ref(),
        )
        .await
        .unwrap_or_else(|| {
            crate::presence::ToolQueryResult::text(format!("Unknown query tool: {}", tool))
        })
    } else {
        crate::presence::ToolQueryResult::text("Presence query context not available".to_string())
    };

    runtime.bus.send(AppEvent::PresenceLog {
        message: format!(
            "[async_query_result] {} -> {}",
            tool,
            dashboard_preview_text(&query_result.text, 200)
        ),
        level: Some(LogLevel::Debug),
        turn: None,
    });

    dashboard_control_emit_browser_event(
        &runtime,
        dashboard_tool_result_frame("async_query_result", req_id, Some(tool), query_result),
    );
}

/// Spawn the per-connection display-input forwarder (F1, 2026-07-13
/// display review): ONE task per control connection that consumes
/// `display_input` frames from an ordered channel and routes each to the
/// display session's ordered input queue.
///
/// The previous shape — one `tokio::spawn` per input event — discarded
/// the data channel's wire ordering: two spawned tasks race across
/// runtime workers, and a `kd`/`ku` or `md`/`mu` inversion wedges a key
/// or scrambles a click (the window widens under host load). The wire
/// loop (`drain_control_outputs`) dispatches frames sequentially, its
/// a non-blocking bounded send into this channel preserves that order, and
/// the single consumer here preserves it into `enqueue_input` — whose
/// per-session pump preserves it into the backend. Saturation cancels the
/// connection instead of dropping one edge-triggered key/button frame and
/// leaving the lane alive in a potentially stuck state.
///
/// The forwarder ends when the wire loop drops the sender (connection
/// teardown) or the shared shutdown token fires.
pub(crate) struct DisplayInputForwarder {
    tx: mpsc::Sender<serde_json::Value>,
    shutdown: CancellationToken,
    overload_reported: Arc<AtomicBool>,
    sources:
        Arc<std::sync::Mutex<HashMap<u32, std::sync::Weak<crate::display::BrowserInputSource>>>>,
}

impl DisplayInputForwarder {
    fn new(tx: mpsc::Sender<serde_json::Value>, shutdown: CancellationToken) -> Self {
        Self {
            tx,
            shutdown,
            overload_reported: Arc::new(AtomicBool::new(false)),
            sources: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    fn trip_active_sources(&self, reason: &str) {
        let sources: Vec<_> = self
            .sources
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        for source in sources {
            source.invalidate(reason);
        }
    }

    /// Sync/non-blocking handoff from the sans-I/O control driver. A full
    /// queue means the async resolver is not keeping up with an authorized
    /// input flood; fail closed by ending the connection and letting its
    /// authority cleanup run instead of silently dropping a key/button edge.
    fn try_forward(&self, frame: serde_json::Value) -> bool {
        match self.tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.overload_reported.swap(true, Ordering::SeqCst) {
                    eprintln!(
                        "[dashboard/control] display-input handoff reached its {}-frame hard cap; closing the control connection",
                        crate::display::BROWSER_INPUT_QUEUE_HARD_CAP,
                    );
                }
                self.trip_active_sources("the dashboard-control input handoff overloaded");
                self.shutdown.cancel();
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.trip_active_sources("the dashboard-control input handoff closed");
                self.shutdown.cancel();
                false
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn test_sink() -> Self {
        let (tx, _rx) = mpsc::channel(1);
        Self::new(tx, CancellationToken::new())
    }
}

pub(crate) fn spawn_display_input_forwarder(
    runtime: ControlRuntime,
    shutdown: CancellationToken,
) -> DisplayInputForwarder {
    let (tx, mut rx) =
        mpsc::channel::<serde_json::Value>(crate::display::BROWSER_INPUT_QUEUE_HARD_CAP);
    let forwarder = DisplayInputForwarder::new(tx, shutdown.clone());
    let sources = Arc::clone(&forwarder.sources);
    let runtime = Arc::new(runtime);
    tokio::spawn(async move {
        let mut input_sources: HashMap<
            u32,
            (
                std::sync::Weak<crate::display::DisplaySession>,
                Arc<crate::display::BrowserInputSource>,
            ),
        > = HashMap::new();
        loop {
            let frame = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                frame = rx.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };
            forward_dashboard_display_input(
                frame,
                &runtime,
                &shutdown,
                &sources,
                &mut input_sources,
            )
            .await;
        }
    });
    forwarder
}

/// Route one `display_input` frame: parse, authority-gate, resolve the
/// display session, and enqueue onto its ordered input queue. Gating
/// happens before enqueue (per-event, so authority revocation applies to
/// every later event), preserving the pre-queue semantics.
async fn forward_dashboard_display_input(
    frame: serde_json::Value,
    runtime: &Arc<ControlRuntime>,
    shutdown: &CancellationToken,
    sources: &Arc<
        std::sync::Mutex<HashMap<u32, std::sync::Weak<crate::display::BrowserInputSource>>>,
    >,
    input_sources: &mut HashMap<
        u32,
        (
            std::sync::Weak<crate::display::DisplaySession>,
            Arc<crate::display::BrowserInputSource>,
        ),
    >,
) {
    let Some(display_id) = frame
        .get("display_id")
        .and_then(|value| value.as_u64())
        .and_then(|value| u32::try_from(value).ok())
    else {
        return;
    };
    let Some(event) = frame.get("event").cloned() else {
        return;
    };
    let Ok(input_event) = serde_json::from_value::<crate::display::InputEvent>(event) else {
        return;
    };
    if !dashboard_display_input_remains_authorized(runtime, display_id, shutdown) {
        return;
    }
    let session_registry = {
        let session = runtime.shared_session.read().await;
        session.session_registry.clone()
    };
    let Some(session_registry) = session_registry else {
        return;
    };
    // Retain the registry read guard through the final synchronous enqueue.
    // Removal/replacement closes the old queue under the write guard, so each
    // raw frame is linearized wholly before or wholly after that lifecycle
    // boundary. The grant-aware lookup keeps private views owner-only.
    let registry = session_registry.read().await;
    if let Some(display_session) = runtime.grant.display_session(&registry, display_id) {
        // The registry reads above yield. Re-check after them so a live IAM,
        // peer-identity, or holder change cannot race the final enqueue.
        if !dashboard_display_input_remains_authorized(runtime, display_id, shutdown) {
            return;
        }
        let replace = input_sources
            .get(&display_id)
            .and_then(|(known, _)| known.upgrade())
            .is_none_or(|known| !Arc::ptr_eq(&known, &display_session));
        if replace {
            let input_authorized: Arc<dyn Fn() -> bool + Send + Sync> = {
                let runtime = Arc::clone(runtime);
                let shutdown = shutdown.clone();
                Arc::new(move || {
                    dashboard_display_input_remains_authorized(&runtime, display_id, &shutdown)
                })
            };
            let source = display_session.browser_input_source(
                crate::display::BrowserInputAuthorization::versioned(
                    input_authorized,
                    runtime
                        .display_authority
                        .as_ref()
                        .expect("authorized display input requires authority bridge")
                        .input_revision(display_id),
                ),
            );
            sources
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(display_id, Arc::downgrade(&source));
            input_sources.insert(display_id, (Arc::downgrade(&display_session), source));
        }
        if let Some((_, source)) = input_sources.get(&display_id) {
            // Fire-and-forget: the source binds buffered events to this
            // dashboard-control worker; the session pump preserves order and
            // performs the final live check.
            source.enqueue(input_event);
        }
    }
    drop(registry);
}

/// Revalidate a frame that already passed the operation gate in
/// [`control_frame_response`]. Exact opening-grant equality implies the
/// original DisplayInput permission is unchanged; the remaining checks bind
/// the buffered event to the live transport and current display holder.
fn dashboard_display_input_remains_authorized(
    runtime: &ControlRuntime,
    display_id: u32,
    shutdown: &CancellationToken,
) -> bool {
    !shutdown.is_cancelled()
        && runtime.grant.opening_authority_is_current()
        && runtime
            .display_authority
            .as_ref()
            .is_some_and(|bridge| bridge.input_authorized(&runtime.session_id, display_id))
}

pub(crate) fn cached_bootstrap_events_response_frame(
    id: String,
    caches: &DashboardBootstrapCaches,
    grant: &DashboardControlGrant,
) -> serde_json::Value {
    let mut events = Vec::new();
    let mut malformed = Vec::new();
    push_cached_bootstrap_event(
        &mut events,
        &mut malformed,
        "usage",
        &caches.last_usage_json,
    );
    push_cached_bootstrap_event(
        &mut events,
        &mut malformed,
        "live_usage",
        &caches.last_live_usage_json,
    );
    push_cached_bootstrap_event(
        &mut events,
        &mut malformed,
        "status",
        &caches.last_status_json,
    );
    push_cached_bootstrap_event(
        &mut events,
        &mut malformed,
        "autonomy",
        &caches.last_autonomy_json,
    );
    push_cached_bootstrap_event(
        &mut events,
        &mut malformed,
        "external_agent",
        &caches.last_external_agent_json,
    );
    push_cached_bootstrap_event(
        &mut events,
        &mut malformed,
        "user_display",
        &caches.last_user_display_json,
    );
    // Per-session change-detected state (vitals/goal) — same rationale
    // as the singleton caches above, but keyed per session.
    if let Ok(guard) = caches.session_state_lines.lock() {
        for kinds in guard.values() {
            for line in kinds.values() {
                match serde_json::from_str::<serde_json::Value>(line) {
                    Ok(v) => events.push(v),
                    Err(_) => malformed.push("session_state"),
                }
            }
        }
    }
    // Pending daemon-scoped approvals (sessionless `approval_required` —
    // Vault installs, live-audio consent): the arming gates' pending sets
    // are process memory, so this replay is how a reconnecting dashboard
    // re-derives which approval cards still stand.
    if let Ok(guard) = caches.daemon_approval_lines.lock() {
        for line in guard.values() {
            match serde_json::from_str::<serde_json::Value>(line) {
                Ok(v) => events.push(v),
                Err(_) => malformed.push("daemon_approval"),
            }
        }
    }
    events.retain(|event| {
        serde_json::to_string(event)
            .ok()
            .is_some_and(|line| grant.allows_dashboard_event_line(&line))
    });
    let event_count = events.len();

    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": {
            "events": events,
            "event_count": event_count,
            "malformed_sources": malformed,
            "omitted": [
                "state_snapshot",
                "browser_workspace_snapshot",
                "display_ready",
                "display_input_authority_state",
                "session_log_replay",
                "external_session_activity_replay"
            ],
        },
    })
}

pub(crate) fn push_cached_bootstrap_event(
    events: &mut Vec<serde_json::Value>,
    malformed: &mut Vec<&'static str>,
    name: &'static str,
    cache: &Arc<std::sync::Mutex<Option<String>>>,
) {
    let Some(line) = cache.lock().ok().and_then(|guard| guard.clone()) else {
        return;
    };
    match serde_json::from_str::<serde_json::Value>(&line) {
        Ok(value) => events.push(value),
        Err(_) => malformed.push(name),
    }
}

pub(crate) fn status_response_frame(id: String, runtime: &ControlRuntime) -> serde_json::Value {
    let mut result = serde_json::Map::new();
    result.insert(
        "protocol".to_string(),
        serde_json::json!(CONTROL_PROTOCOL_VERSION),
    );
    result.insert(
        "session_id".to_string(),
        serde_json::json!(runtime.session_id),
    );
    result.insert(
        "daemon_public_key".to_string(),
        serde_json::json!(runtime.daemon_public_key),
    );
    result.insert(
        "created_unix_ms".to_string(),
        serde_json::json!(runtime.created_unix_ms),
    );
    result.insert(
        "features".to_string(),
        serde_json::json!(control_features()),
    );
    result.insert(
        "transport".to_string(),
        serde_json::json!("webrtc-datachannel"),
    );
    result.insert(
        "events_subscribed".to_string(),
        serde_json::json!(runtime.events_subscribed),
    );
    result.insert(
        "events_sent".to_string(),
        serde_json::json!(runtime.events_sent),
    );
    result.insert(
        "response_credit_enabled".to_string(),
        serde_json::json!(runtime.response_credit_enabled),
    );
    result.insert(
        "grant_kind".to_string(),
        serde_json::json!(runtime.grant.wire_kind()),
    );
    result.insert(
        "grant_label".to_string(),
        serde_json::json!(runtime.grant.label()),
    );
    if let Some(profile) = runtime.grant.profile() {
        result.insert("grant_profile".to_string(), serde_json::json!(profile));
    }
    // Delegation-lane attribution, when the relayed offer was signed by a
    // browser identity key: the raw material for the routing badge ("via
    // <daemon> · <profile> · you"). Never widens authority.
    if let crate::dashboard_control::DashboardControlGrant::Peer {
        attributed: Some(attributed),
        ..
    } = &runtime.grant
    {
        result.insert(
            "attributed_fingerprint".to_string(),
            serde_json::json!(attributed.fingerprint),
        );
        if let Some(label) = attributed.enrolled_label.as_deref() {
            result.insert("attributed_label".to_string(), serde_json::json!(label));
        }
    }
    let access_principal = runtime.grant.access_principal();
    result.insert("access_principal".to_string(), access_principal.as_value());
    // Whether ANY provider credential is usable (.env key or active lease).
    // A single aggregate boolean — deliberately not per-provider — so every
    // binding can drive the first-run "fuel this daemon" nudge without the
    // settings.manage permission the per-provider api_key_status needs.
    result.insert(
        "fueled".to_string(),
        serde_json::json!(crate::web_gateway::any_provider_credential_usable()),
    );
    result.insert(
        "iam_enforcement".to_string(),
        serde_json::json!({
            "operation_evaluator": true,
            "principal_kind": access_principal.kind,
            "principal_binding": match runtime.grant {
                DashboardControlGrant::TrustedLocal => "root_session",
                DashboardControlGrant::UserClient { .. } => "user_client",
                DashboardControlGrant::Peer { .. } => "peer_daemon",
            },
            "user_client_grants": matches!(runtime.grant, DashboardControlGrant::UserClient { .. })
        }),
    );

    let peer_registry_available = runtime.peer_registry.is_some();
    let session_inspect = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::SessionInspect,
    );
    let session_manage = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::SessionManage,
    );
    let fs_write = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::FilesystemWrite,
    );
    let terminal = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::TerminalView,
    );
    let display_input = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::DisplayInput,
    );
    let runtime_control = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::RuntimeControl,
    );
    let access_inspect = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::AccessInspect,
    );
    let access_manage = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::AccessManage,
    );
    let peer_inspect = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::PeerInspect,
    );
    let peer_manage = runtime_allows_operation(
        runtime,
        crate::peer::access_policy::PeerOperation::PeerManage,
    );
    let peer_use =
        runtime_allows_operation(runtime, crate::peer::access_policy::PeerOperation::PeerUse);
    // The presence-envelope booleans follow the envelope's FRAME_LANES
    // gate (runtime control: the envelope injects into the live
    // presence/voice session) instead of a hand-kept operation copy.
    let presence_frames = dashboard_control_frame_operation("presence_frame")
        .map(|op| runtime_allows_operation(runtime, op))
        .unwrap_or(true);

    // Every gated api_* method derives its `<method>_available` boolean from
    // the effective method table (route-row tunnel specs ∪ the
    // CONTROL_ONLY_METHODS residue): operation granted && backing subsystem wired
    // (`control_method_runtime_ready`). One boolean per advertised RPC lets
    // the SPA distinguish "denied for this session" from "unsupported
    // daemon" (feature list) without probing calls.
    for spec in all_control_methods() {
        if !spec.name.starts_with("api_") {
            continue;
        }
        let Some(op) = spec.op else { continue };
        let available = runtime_allows_operation(runtime, op)
            && control_method_runtime_ready(runtime, spec.name);
        result.insert(
            format!("{}_available", spec.name),
            serde_json::json!(available),
        );
    }

    // Operation aggregates, composite rollups, and frame-transport
    // availability the SPA reads — none has a single backing method in
    // the method table, so they stay hand-written.
    let capabilities = [
        ("access_inspect_available", access_inspect),
        ("access_manage_available", access_manage),
        ("peer_inspect_available", peer_inspect),
        ("peer_manage_available", peer_manage),
        ("peer_use_available", peer_use),
        // The three display-input-authority methods roll up for the SPA's
        // single input-authority readiness check.
        (
            "api_display_input_authority_available",
            runtime.display_authority.is_some() && display_input,
        ),
        ("byte_streams_available", true),
        // Upload frames authorize per delivered method; the transport is
        // available as soon as any upload-capable operation is granted.
        (
            "upload_frames_available",
            fs_write || session_manage || runtime_control,
        ),
        ("terminal_frames_available", terminal),
        ("presence_frames_available", presence_frames),
        (
            "presence_active_handoff_available",
            runtime.presence.is_some() && presence_frames,
        ),
        ("presence_tool_request_available", presence_frames),
        ("api_media_editor_available", runtime_control),
        ("api_managed_context_available", session_inspect),
        (
            "api_peer_mutations_available",
            peer_registry_available && peer_manage,
        ),
        // message/task/approval act *through* a peer rather than mutating
        // the registry, so they ride peer.use like the signaling relays.
        (
            "api_peer_quick_controls_available",
            peer_registry_available && peer_use,
        ),
        ("api_peer_pairing_available", peer_manage || access_manage),
        // Coordinator routing acts *through* a peer too (owner decision
        // 2026-07-11): the aggregate follows the method's PeerUse gate.
        (
            "api_coordinator_available",
            peer_registry_available && peer_use,
        ),
        // Host capability, not a grant: dashboards derive the "New virtual
        // display" affordance from this (Xvfb-based, Linux-only).
        (
            "virtual_displays_available",
            crate::vision::virtual_displays_supported(),
        ),
    ];
    for (name, available) in capabilities {
        result.insert(name.to_string(), serde_json::json!(available));
    }

    serde_json::json!({
        "t": "response",
        "id": id,
        "ok": true,
        "result": serde_json::Value::Object(result),
    })
}
