use super::*;

pub(crate) fn is_public_hosted_control_path(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/hosted-control/bootstrap")
            | ("POST", "/api/hosted-control/requests")
            | ("POST", "/api/hosted-control/requests/poll")
            | ("POST", "/api/hosted-control/anchor-decisions")
            | ("GET", "/api/hosted-control/certificate-ledger")
            | ("POST", "/api/hosted-control/witness-reports")
    )
}

pub(crate) fn is_fleet_only_hosted_control_path(method: &str, path: &str) -> bool {
    is_public_hosted_control_path(method, path)
        && !matches!(
            (method, path),
            ("GET", "/api/hosted-control/certificate-ledger")
        )
}

fn json_value<T: serde::Serialize>(value: T) -> ApiResponse {
    match serde_json::to_value(value) {
        Ok(value) => ApiResponse::json(200, JsonBody::Value(value)),
        Err(error) => {
            ApiResponse::json_error(500, format!("serialize hosted-control response: {error}"))
        }
    }
}

pub(crate) const HOSTED_AUTHORITY_BUSY_ERROR: &str =
    "hosted-control authority work is busy; retry the request";
static HOSTED_AUTHORITY_WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Live authority carried across an HTTP request after its proof nonce has
/// been consumed. Request-body reads can be long enough for the lease, IAM
/// snapshot, or certificate guard to change, so handlers refresh this value
/// immediately before dispatching effects and response streams retain its
/// cheap opening-grant predicate until teardown.
#[derive(Clone)]
pub(crate) struct HostedHttpAuthority {
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    live_grant: crate::dashboard_control::DashboardControlGrant,
    iam_cert_dir: PathBuf,
    verified: crate::access::hosted_control::VerifiedHostedLease,
}

impl HostedHttpAuthority {
    pub(crate) fn new(
        runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
        iam_cert_dir: PathBuf,
        verified: crate::access::hosted_control::VerifiedHostedLease,
    ) -> Self {
        let live_grant = crate::dashboard_control::DashboardControlGrant::UserClient {
            principal: verified.principal.clone(),
            iam_state: Arc::clone(&verified.iam_state),
            iam_cert_dir: Some(iam_cert_dir.clone()),
            authority_memo: Default::default(),
        };
        Self {
            runtime,
            live_grant,
            iam_cert_dir,
            verified,
        }
    }

    pub(crate) fn verified(&self) -> &crate::access::hosted_control::VerifiedHostedLease {
        &self.verified
    }

    pub(crate) fn access_context(&self) -> HttpAccessContext {
        HttpAccessContext {
            principal: self.verified.principal.clone(),
            iam_state: Some(Arc::clone(&self.verified.iam_state)),
            peer_filesystem: None,
        }
    }

    /// Cheap recurring predicate for an already-admitted response pump.
    /// Mirrors the WebSocket guard: the exact opening grant remains live,
    /// including hosted lease status/expiry, ceiling, and certificate guard.
    pub(crate) fn opening_authority_is_current(&self) -> bool {
        self.live_grant.opening_authority_is_current()
    }

    pub(crate) async fn revalidate(&self) -> Result<Self, String> {
        let runtime = Arc::clone(&self.runtime);
        let opening = self.verified.clone();
        let verified =
            run_hosted_authority_io(move || runtime.revalidate_verified_lease(&opening)).await?;
        Ok(Self::new(
            Arc::clone(&self.runtime),
            self.iam_cert_dir.clone(),
            verified,
        ))
    }
}

pub(crate) fn hosted_authority_error_status(error: &str) -> u16 {
    if error == HOSTED_AUTHORITY_BUSY_ERROR {
        429
    } else {
        403
    }
}

async fn run_bounded_authority_io<T: Send + 'static>(
    workers: &'static tokio::sync::Semaphore,
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let permit = workers
        .try_acquire()
        .map_err(|_| HOSTED_AUTHORITY_BUSY_ERROR.to_string())?;
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        operation()
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err("hosted-control authority worker stopped unexpectedly".to_string()),
    }
}

pub(crate) async fn run_hosted_authority_io<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    run_bounded_authority_io(&HOSTED_AUTHORITY_WORKERS, operation).await
}

pub(crate) fn fleet_origin_from_request(header_text: &str, is_tls: bool) -> Result<String, String> {
    if !is_tls {
        return Err("hosted control requires daemon-terminated HTTPS".to_string());
    }
    let authority = extract_host_header(header_text)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "request has no Host authority".to_string())?;
    let url = url::Url::parse(&format!("https://{authority}"))
        .map_err(|_| "request Host authority is invalid".to_string())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("request Host authority is invalid".to_string());
    }
    Ok(url.origin().ascii_serialization())
}

pub(crate) fn public_origin_from_request(
    header_text: &str,
    is_tls: bool,
    tls_server_name: Option<&str>,
    tls_fleet_domain: Option<&str>,
) -> Result<String, String> {
    let origin = fleet_origin_from_request(header_text, is_tls)?;
    let selected_name = tls_server_name
        .ok_or_else(|| "hosted control requires an exact public TLS server name".to_string())?;
    if tls_fleet_domain.is_some_and(|classified| classified != selected_name) {
        return Err("public TLS server-name provenance does not match its lane".to_string());
    }
    let request_name = url::Url::parse(&origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .ok_or_else(|| "request Host authority has no DNS name".to_string())?;
    if request_name != selected_name {
        return Err("request Host name must equal the exact public TLS server name".to_string());
    }
    Ok(origin)
}

pub(crate) fn hosted_request_proof_from_headers(
    header_text: &str,
) -> Result<crate::access::hosted_control::HostedRequestProof, String> {
    let required = |name: &str| {
        http_header_value(header_text, name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| format!("missing {name} header"))
    };
    Ok(crate::access::hosted_control::HostedRequestProof {
        lease_id: required("x-intendant-hosted-lease")?,
        nonce: required("x-intendant-hosted-nonce")?,
        timestamp_unix_ms: required("x-intendant-hosted-timestamp")?
            .parse()
            .map_err(|_| "x-intendant-hosted-timestamp is invalid".to_string())?,
        signature: required("x-intendant-hosted-proof")?,
    })
}

#[allow(clippy::too_many_arguments)] // request-edge dependencies and distinct TLS provenance, not one mutable bundle
pub(crate) async fn handle_hosted_control_bootstrap(
    stream: DemuxStream,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    header_text: &str,
    is_tls: bool,
    tls_server_name: Option<&str>,
    tls_fleet_domain: Option<&str>,
    cors: crate::gateway_routes::CorsPosture,
) {
    let result =
        match public_origin_from_request(header_text, is_tls, tls_server_name, tls_fleet_domain) {
            Ok(origin) => {
                let runtime = Arc::clone(&runtime);
                run_hosted_authority_io(move || runtime.bootstrap(&origin)).await
            }
            Err(error) => Err(error),
        };
    let response = match result {
        Ok(bootstrap) => json_value(bootstrap),
        Err(error) if !runtime.configured() => ApiResponse::json_error(404, error),
        Err(error) if !runtime.enabled() => ApiResponse::json_error(503, error),
        Err(error) if error == HOSTED_AUTHORITY_BUSY_ERROR => ApiResponse::json_error(429, error),
        Err(error) => ApiResponse::json_error(400, error),
    };
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_hosted_control_request_create(
    stream: DemuxStream,
    body: String,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    public_origin: Result<String, String>,
    source_bucket: Option<&str>,
    cors: crate::gateway_routes::CorsPosture,
) {
    let input =
        serde_json::from_str::<crate::access::hosted_control::HostedLeaseRequestInput>(&body)
            .map_err(|error| format!("invalid hosted lease request: {error}"));
    let result = match input.and_then(|input| {
        let origin = public_origin?;
        Ok((input, origin))
    }) {
        Ok((input, origin)) => {
            let runtime = Arc::clone(&runtime);
            let source_bucket = source_bucket.map(str::to_string);
            run_hosted_authority_io(move || {
                runtime.create_request(input, &origin, source_bucket.as_deref())
            })
            .await
        }
        Err(error) => Err(error),
    };
    let response = match result {
        Ok(request) => {
            tokio::spawn(async {
                let _ =
                    crate::connect_rendezvous::notify_attention("hosted_lease", "Hosted control")
                        .await;
            });
            json_value(request)
        }
        Err(error) if !runtime.configured() => ApiResponse::json_error(404, error),
        Err(error) if !runtime.enabled() => ApiResponse::json_error(503, error),
        Err(error) if error == HOSTED_AUTHORITY_BUSY_ERROR => ApiResponse::json_error(429, error),
        Err(error) => ApiResponse::json_error(400, error),
    };
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_hosted_control_request_poll(
    stream: DemuxStream,
    body: String,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    cors: crate::gateway_routes::CorsPosture,
) {
    let result = serde_json::from_str::<crate::access::hosted_control::HostedLeasePollProof>(&body)
        .map_err(|error| format!("invalid hosted lease poll proof: {error}"));
    let result = match result {
        Ok(proof) => {
            let runtime = Arc::clone(&runtime);
            run_hosted_authority_io(move || runtime.poll_request(&proof)).await
        }
        Err(error) => Err(error),
    };
    let response = match result {
        Ok(result) => json_value(result),
        Err(error) if !runtime.configured() => ApiResponse::json_error(404, error),
        Err(error) if !runtime.enabled() => ApiResponse::json_error(503, error),
        Err(error) if error == HOSTED_AUTHORITY_BUSY_ERROR => ApiResponse::json_error(429, error),
        Err(error) => ApiResponse::json_error(400, error),
    };
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_hosted_control_anchor_decision(
    stream: DemuxStream,
    body: String,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    cors: crate::gateway_routes::CorsPosture,
) {
    let result = match serde_json::from_str::<
        crate::access::hosted_control::HostedAnchorDecisionDocument,
    >(&body)
    .map_err(|error| format!("invalid anchor decision document: {error}"))
    {
        Ok(document) => {
            let runtime = Arc::clone(&runtime);
            run_hosted_authority_io(move || runtime.apply_anchor_decision(document))
                .await
                .map_err(AnchorDecisionRefusal::Verification)
        }
        Err(error) => Err(AnchorDecisionRefusal::Parse(error)),
    };
    let response = anchor_decision_response(result, runtime.configured(), runtime.enabled());
    write_api_response(stream, response, cors, None).await;
}

pub(crate) enum AnchorDecisionRefusal {
    Parse(String),
    Verification(String),
}

/// Route-layer status mapping for the public anchor-decision doorbell,
/// pinned by test: a dark lane stays 404 regardless of the refusal, an
/// initialization error is 503, a changed request digest is 409 (the
/// witness lane's changed-evidence posture), malformed documents are 400,
/// and every verification refusal is an undifferentiated 403.
pub(crate) fn anchor_decision_response(
    result: Result<crate::access::hosted_control::HostedLeaseRequestStatus, AnchorDecisionRefusal>,
    configured: bool,
    enabled: bool,
) -> ApiResponse {
    match result {
        Ok(status) => ApiResponse::json(
            200,
            JsonBody::Value(serde_json::json!({
                "ok": true,
                "status": status,
            })),
        ),
        Err(refusal) => {
            let error = match &refusal {
                AnchorDecisionRefusal::Parse(error) => error,
                AnchorDecisionRefusal::Verification(error) => error,
            };
            if !configured {
                return ApiResponse::json_error(404, "hosted control is disabled");
            }
            if !enabled {
                return ApiResponse::json_error(503, error);
            }
            if error == HOSTED_AUTHORITY_BUSY_ERROR {
                return ApiResponse::json_error(429, error);
            }
            if error == crate::access::hosted_control::ANCHOR_DECISION_REQUEST_CHANGED_ERROR {
                return ApiResponse::json_error(409, error);
            }
            match refusal {
                AnchorDecisionRefusal::Parse(error) => ApiResponse::json_error(400, error),
                AnchorDecisionRefusal::Verification(error) => ApiResponse::json_error(403, error),
            }
        }
    }
}

pub(crate) async fn handle_hosted_control_certificate_ledger(
    stream: DemuxStream,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    cors: crate::gateway_routes::CorsPosture,
) {
    let ledger_runtime = Arc::clone(&runtime);
    let result = run_hosted_authority_io(move || ledger_runtime.certificate_ledger()).await;
    let response = match result {
        Ok(ledger) => json_value(ledger),
        Err(error) if !runtime.configured() => ApiResponse::json_error(404, error),
        Err(error) if !runtime.enabled() => ApiResponse::json_error(503, error),
        Err(error) if error == HOSTED_AUTHORITY_BUSY_ERROR => ApiResponse::json_error(429, error),
        Err(error) => ApiResponse::json_error(503, error),
    };
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_hosted_control_witness_report(
    stream: DemuxStream,
    body: String,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    header_text: &str,
    is_tls: bool,
    cors: crate::gateway_routes::CorsPosture,
) {
    let report = serde_json::from_str::<
        crate::access::hosted_control::HostedCertificateWitnessReport,
    >(&body)
    .map_err(|error| format!("invalid certificate witness report: {error}"))
    .and_then(|report| {
        let request_origin = fleet_origin_from_request(header_text, is_tls)?;
        if report.fleet_origin != request_origin {
            return Err("certificate witness fleet origin does not match the request".to_string());
        }
        Ok(report)
    });
    let result = match report {
        Ok(report) => {
            let runtime = Arc::clone(&runtime);
            run_hosted_authority_io(move || runtime.receive_signed_app_witness(report)).await
        }
        Err(error) => Err(error),
    };
    let response = match result {
        Ok(guard) => json_value(crate::access::hosted_control::HostedPublicLaneGuard {
            status: guard.status,
        }),
        Err(error) if !runtime.configured() => ApiResponse::json_error(404, error),
        Err(error) if !runtime.enabled() => ApiResponse::json_error(503, error),
        Err(error) if error == HOSTED_AUTHORITY_BUSY_ERROR => ApiResponse::json_error(429, error),
        Err(error) if error.contains("no qualifying signed application distribution") => {
            ApiResponse::json_error(503, error)
        }
        Err(error) => ApiResponse::json_error(403, error),
    };
    write_api_response(stream, response, cors, None).await;
}

pub(crate) async fn handle_hosted_control_ws_ticket(
    stream: DemuxStream,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    verified: Option<crate::access::hosted_control::VerifiedHostedLease>,
    cors: crate::gateway_routes::CorsPosture,
) {
    let response = match verified {
        Some(verified) => {
            let ticket_runtime = Arc::clone(&runtime);
            match run_hosted_authority_io(move || ticket_runtime.mint_ws_ticket(&verified)).await {
                Ok(ticket) => json_value(ticket),
                Err(error) if error == HOSTED_AUTHORITY_BUSY_ERROR => {
                    ApiResponse::json_error(429, error)
                }
                Err(error) => ApiResponse::json_error(403, error),
            }
        }
        None => ApiResponse::json_error(401, "a valid hosted request proof is required"),
    };
    write_api_response(stream, response, cors, None).await;
}

fn trusted_confirmation_surface(principal: &crate::access::iam::AccessPrincipal) -> bool {
    principal.is_owner_surface() || principal.is_enrolled_root_mtls_user_client()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HostedRevokeInput {
    lease_id: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HostedPolicyInput {
    ceiling: crate::access::hosted_control::HostedPreset,
    max_ttl_secs: u64,
    #[serde(default)]
    operate_acknowledged: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HostedEligibilityInput {
    session_id: String,
    eligible: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HostedWitnessConfirmInput {
    serial_hex: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HostedWitnessOverrideInput {
    evidence_sha256: String,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_hosted_control_management(
    stream: DemuxStream,
    method: &str,
    path: &str,
    body: String,
    runtime: Arc<crate::access::hosted_control::HostedControlRuntime>,
    authority: HttpAccessContext,
    cors: crate::gateway_routes::CorsPosture,
    fleet_origin: Option<&str>,
) {
    if !runtime.configured() {
        write_api_response(
            stream,
            ApiResponse::json_error(404, "hosted control is disabled"),
            cors,
            fleet_origin,
        )
        .await;
        return;
    }
    if !trusted_confirmation_surface(&authority.principal) {
        write_api_response(
            stream,
            ApiResponse::json_error(
                403,
                "hosted lease management requires a local owner or enrolled direct-mTLS root surface",
            ),
            cors,
            fleet_origin,
        )
        .await;
        return;
    }
    let actor = &authority.principal;
    let response = match (method, path) {
        ("GET", "/api/access/hosted-control") => match runtime.management_snapshot() {
            Ok(snapshot) => json_value(snapshot),
            Err(error) => ApiResponse::json_error(500, error.to_string()),
        },
        ("POST", "/api/access/hosted-control/requests/decide") => match serde_json::from_str::<
            crate::access::hosted_control::HostedLeaseDecisionInput,
        >(&body)
        .map_err(|error| format!("invalid lease decision: {error}"))
        .and_then(|input| runtime.decide_request(input, actor))
        {
            Ok(lease) => ApiResponse::json(
                200,
                JsonBody::Value(serde_json::json!({"ok": true, "lease": lease})),
            ),
            Err(error) => ApiResponse::json_error(400, error),
        },
        ("POST", "/api/access/hosted-control/leases/revoke") => {
            match serde_json::from_str::<HostedRevokeInput>(&body)
                .map_err(|error| format!("invalid lease revocation: {error}"))
                .and_then(|input| {
                    runtime
                        .revoke_lease(&input.lease_id, actor)
                        .map_err(|error| error.to_string())
                }) {
                Ok(revoked) => ApiResponse::json(
                    200,
                    JsonBody::Value(serde_json::json!({"ok": true, "revoked": revoked})),
                ),
                Err(error) => ApiResponse::json_error(400, error),
            }
        }
        ("POST", "/api/access/hosted-control/policy") => {
            match serde_json::from_str::<HostedPolicyInput>(&body)
                .map_err(|error| format!("invalid hosted policy: {error}"))
                .and_then(|input| {
                    runtime
                        .set_policy(
                            input.ceiling,
                            input.max_ttl_secs,
                            actor,
                            input.operate_acknowledged,
                        )
                        .map_err(|error| error.to_string())
                }) {
                Ok(policy) => json_value(policy),
                Err(error) => ApiResponse::json_error(400, error),
            }
        }
        ("POST", "/api/access/hosted-control/sessions/eligibility") => {
            match serde_json::from_str::<HostedEligibilityInput>(&body)
                .map_err(|error| format!("invalid session eligibility update: {error}"))
                .and_then(|input| {
                    runtime
                        .set_session_eligibility(&input.session_id, input.eligible, actor)
                        .map_err(|error| error.to_string())
                }) {
                Ok(changed) => ApiResponse::json(
                    200,
                    JsonBody::Value(serde_json::json!({"ok": true, "changed": changed})),
                ),
                Err(error) => ApiResponse::json_error(400, error),
            }
        }
        ("POST", "/api/access/hosted-control/witnesses/confirm") => {
            match serde_json::from_str::<HostedWitnessConfirmInput>(&body)
                .map_err(|error| format!("invalid certificate confirmation: {error}"))
                .and_then(|input| {
                    runtime
                        .confirm_witness_serial(&input.serial_hex, actor)
                        .map_err(|error| error.to_string())
                }) {
                Ok(guard) => json_value(guard),
                Err(error) => ApiResponse::json_error(400, error),
            }
        }
        ("POST", "/api/access/hosted-control/witnesses/override") => {
            match serde_json::from_str::<HostedWitnessOverrideInput>(&body)
                .map_err(|error| format!("invalid certificate override: {error}"))
                .and_then(|input| {
                    runtime
                        .override_witness_guard(&input.evidence_sha256, actor)
                        .map_err(|error| error.to_string())
                }) {
                Ok(guard) => json_value(guard),
                Err(error)
                    if error == crate::access::hosted_control::WITNESS_EVIDENCE_CHANGED_ERROR =>
                {
                    ApiResponse::json_error(409, error)
                }
                Err(error) => ApiResponse::json_error(400, error),
            }
        }
        ("POST", "/api/access/hosted-control/anchors") => {
            match serde_json::from_str::<
                crate::access::hosted_control::SignedAppAnchorEnrollmentInput,
            >(&body)
            .map_err(|error| format!("invalid signed-app anchor enrollment: {error}"))
            {
                Ok(input) => match runtime.enroll_signed_app_anchor(input, actor).await {
                    Ok(anchor) => ApiResponse::json(
                        200,
                        JsonBody::Value(serde_json::json!({"ok": true, "anchor": anchor})),
                    ),
                    Err(error) => ApiResponse::json_error(400, error.to_string()),
                },
                Err(error) => ApiResponse::json_error(400, error),
            }
        }
        _ => ApiResponse::json_error(404, "unknown hosted-control management operation"),
    };
    write_api_response(stream, response, cors, fleet_origin).await;
}
