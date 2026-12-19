//! Independent certificate observations for the dark hosted-control lane.
//!
//! A peer obtains the target's signed serial ledger through the already
//! authenticated direct peer route, then separately opens the target's
//! public fleet-name TLS endpoint with ordinary WebPKI verification. Only a
//! serial outside the signed ledger is reported, over the typed peer
//! transport. Connectivity failures remain diagnostics and never become
//! certificate evidence.
//!
//! Scheduling hygiene: a peer card can advertise candidate addresses that
//! are unreachable from this daemon's network, and dialing them every sweep
//! floods the log with an identical diagnostic while wasting timeout-bound
//! dials. [`WitnessProbeSchedule`] governs the dials — per-peer,
//! per-candidate-address exponential backoff with deterministic jitter and
//! a cap (never a cutoff: witnessing stays fail-open, every address is
//! eventually re-probed), candidate ordering that prefers addresses that
//! have ever answered, and state-change-only diagnostics (first failure,
//! backoff escalation, recovery — each carrying the backoff horizon)
//! instead of one line per failed attempt. This is scheduling and logging
//! only; witness-verdict semantics are untouched.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;

use crate::access::hosted_control::{
    verify_certificate_ledger, HostedCertificateLedger, HostedControlRuntime, HostedWitnessVantage,
};
use crate::peer::card::{AgentCard, TransportSpec};
use crate::peer::handle::PeerHandle;
use crate::peer::registry::PeerRegistry;
use crate::peer::transport::intendant::{
    TransportCredentials, PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE,
};
use crate::peer::transport::ws_url_to_http_base;
use crate::peer::PeerWitnessVantage;

const LEDGER_PATH: &str = "/api/hosted-control/certificate-ledger";
const LEDGER_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const LEDGER_RESPONSE_CAP: usize = 64 * 1024;
const CERTIFICATE_DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const WITNESS_INITIAL_DELAY: Duration = Duration::from_secs(2 * 60);
const WITNESS_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// First backoff horizon after a probe target's first consecutive failure.
const PROBE_BACKOFF_BASE: Duration = Duration::from_secs(30);
/// Ceiling for a failing probe target's backoff horizon. A cap, not a
/// cutoff — witness checks stay fail-open: even a persistently unreachable
/// address is re-probed at least this often (pre-jitter).
const PROBE_BACKOFF_CAP: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetCertificateObservation {
    pub serial_hex: String,
    pub vantage: HostedWitnessVantage,
}

pub fn certificate_ledger_endpoints(card: &AgentCard) -> Vec<String> {
    let mut endpoints: Vec<String> = card
        .transports
        .iter()
        .filter_map(|transport| match transport {
            TransportSpec::IntendantWs { url, .. } => {
                Some(format!("{}{LEDGER_PATH}", ws_url_to_http_base(url)))
            }
            _ => None,
        })
        .collect();
    let mut seen = HashSet::new();
    endpoints.retain(|endpoint| seen.insert(endpoint.clone()));
    endpoints
}

// ---------------------------------------------------------------------------
// Probe scheduling (backoff + state-change diagnostics)
// ---------------------------------------------------------------------------

/// A probe state change worth exactly one log line. Steady states — healthy
/// attempts and repeat failures at the backoff cap — stay silent.
#[derive(Debug, PartialEq, Eq)]
enum ProbeTransition {
    /// A healthy (or never-tried) target failed: first line of this outage.
    FirstFailure { horizon: Duration },
    /// A further failure grew the backoff (it had not reached the cap yet).
    BackoffEscalated { horizon: Duration },
    /// A failing target answered again.
    Recovered,
}

/// One probe target's scheduling state (a ledger candidate address or the
/// fleet origin). Pure data driven by an injected millisecond clock — tests
/// never sleep.
#[derive(Debug)]
struct ProbeState {
    /// Consecutive failures since the last success (0 = healthy).
    consecutive_failures: u32,
    /// Whether this target has ever answered — ranks candidates that have
    /// worked ahead of persistently-failing strangers.
    ever_succeeded: bool,
    /// Nominal (pre-jitter) backoff currently in force; zero when healthy.
    backoff: Duration,
    /// Injected-clock instant (ms) from which the next attempt is allowed.
    eligible_at_ms: u64,
    /// Deterministic jitter phase (FNV-1a of the probe key) — decorrelates
    /// targets while keeping tests reproducible, the same scheme as the
    /// peer actor's reconnect backoff.
    seed: u32,
}

impl ProbeState {
    fn new(key: &str) -> Self {
        Self {
            consecutive_failures: 0,
            ever_succeeded: false,
            backoff: Duration::ZERO,
            eligible_at_ms: 0,
            seed: probe_seed(key),
        }
    }

    fn eligible(&self, now_ms: u64) -> bool {
        now_ms >= self.eligible_at_ms
    }

    fn record_success(&mut self) -> Option<ProbeTransition> {
        let recovered = self.consecutive_failures > 0;
        self.consecutive_failures = 0;
        self.ever_succeeded = true;
        self.backoff = Duration::ZERO;
        self.eligible_at_ms = 0;
        recovered.then_some(ProbeTransition::Recovered)
    }

    /// Advance the backoff ladder and re-arm the horizon. Returns the
    /// state change to log, if any: the first failure and every escalation
    /// get one line; repeat failures at the cap are silent (the horizon
    /// still re-arms, so the target keeps being re-probed).
    fn record_failure(&mut self, now_ms: u64) -> Option<ProbeTransition> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let previous = self.backoff;
        self.backoff = if self.consecutive_failures == 1 {
            PROBE_BACKOFF_BASE
        } else {
            (previous * 2).min(PROBE_BACKOFF_CAP)
        };
        // ±20% deterministic jitter, stepping through 40 positions by the
        // consecutive-failure count, phase-shifted per target.
        let jitter_bps =
            ((i64::from(self.consecutive_failures) * 137) + i64::from(self.seed)) % 40 - 20;
        let horizon_ms =
            ((self.backoff.as_millis() as i64) * (100 + jitter_bps) / 100).max(0) as u64;
        let horizon = Duration::from_millis(horizon_ms);
        self.eligible_at_ms = now_ms.saturating_add(horizon_ms);
        if self.consecutive_failures == 1 {
            Some(ProbeTransition::FirstFailure { horizon })
        } else if self.backoff > previous {
            Some(ProbeTransition::BackoffEscalated { horizon })
        } else {
            None
        }
    }
}

/// Stable jitter seed from the probe key (FNV-1a over the bytes).
fn probe_seed(key: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in key.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// One peer's probe targets plus its residual-diagnostic dedupe state.
#[derive(Debug, Default)]
struct PeerProbes {
    /// Ledger-candidate probes, keyed by candidate endpoint URL.
    candidates: HashMap<String, ProbeState>,
    /// The fleet-origin dial probe; replaced when the signed ledger names
    /// a different origin (fresh targets start eligible).
    fleet: Option<(String, ProbeState)>,
    /// Last non-dial diagnostic (missing routes, report build/submit
    /// errors), logged only when its text changes.
    residual: Option<String>,
}

/// Per-peer, per-address dial scheduler for the witness loop. Pure state:
/// callers inject the clock (`now_ms`, any monotonic millisecond source)
/// and emit the log lines the returned [`ProbeTransition`]s call for.
/// Backoff here is connectivity scheduling only — it never contributes to,
/// or suppresses, a certificate verdict.
#[derive(Debug, Default)]
struct WitnessProbeSchedule {
    peers: HashMap<String, PeerProbes>,
}

impl WitnessProbeSchedule {
    /// Filter and order one peer's advertised candidate addresses for this
    /// sweep: drop candidates whose backoff horizon has not elapsed, rank
    /// addresses that have ever answered ahead of ones that never have
    /// (stable within each group, preserving the card's fallback order),
    /// and prune state for addresses the card no longer advertises.
    fn plan_candidates(&mut self, peer: &str, advertised: &[String], now_ms: u64) -> Vec<String> {
        let probes = self.peers.entry(peer.to_string()).or_default();
        probes
            .candidates
            .retain(|endpoint, _| advertised.iter().any(|advert| advert == endpoint));
        let mut planned: Vec<&String> = advertised
            .iter()
            .filter(|endpoint| {
                probes
                    .candidates
                    .get(*endpoint)
                    .is_none_or(|probe| probe.eligible(now_ms))
            })
            .collect();
        planned.sort_by_key(|endpoint| {
            probes
                .candidates
                .get(*endpoint)
                .is_none_or(|probe| !probe.ever_succeeded)
        });
        planned.into_iter().cloned().collect()
    }

    fn record_candidate_success(&mut self, peer: &str, endpoint: &str) -> Option<ProbeTransition> {
        self.candidate_probe(peer, endpoint).record_success()
    }

    fn record_candidate_failure(
        &mut self,
        peer: &str,
        endpoint: &str,
        now_ms: u64,
    ) -> Option<ProbeTransition> {
        self.candidate_probe(peer, endpoint).record_failure(now_ms)
    }

    fn candidate_probe(&mut self, peer: &str, endpoint: &str) -> &mut ProbeState {
        self.peers
            .entry(peer.to_string())
            .or_default()
            .candidates
            .entry(endpoint.to_string())
            .or_insert_with(|| ProbeState::new(&format!("{peer}|{endpoint}")))
    }

    /// Whether the fleet-origin dial may run now.
    fn fleet_origin_eligible(&mut self, peer: &str, origin: &str, now_ms: u64) -> bool {
        self.fleet_probe(peer, origin).eligible(now_ms)
    }

    fn record_fleet_success(&mut self, peer: &str, origin: &str) -> Option<ProbeTransition> {
        self.fleet_probe(peer, origin).record_success()
    }

    fn record_fleet_failure(
        &mut self,
        peer: &str,
        origin: &str,
        now_ms: u64,
    ) -> Option<ProbeTransition> {
        self.fleet_probe(peer, origin).record_failure(now_ms)
    }

    fn fleet_probe(&mut self, peer: &str, origin: &str) -> &mut ProbeState {
        let probes = self.peers.entry(peer.to_string()).or_default();
        let stale = probes
            .fleet
            .as_ref()
            .is_none_or(|(current, _)| current != origin);
        if stale {
            probes.fleet = Some((
                origin.to_string(),
                ProbeState::new(&format!("{peer}|fleet|{origin}")),
            ));
        }
        &mut probes
            .fleet
            .as_mut()
            .expect("fleet probe installed above")
            .1
    }

    /// Record a non-dial diagnostic; true when it should be logged (first
    /// occurrence, or its text changed).
    fn record_residual(&mut self, peer: &str, message: &str) -> bool {
        let probes = self.peers.entry(peer.to_string()).or_default();
        if probes.residual.as_deref() == Some(message) {
            return false;
        }
        probes.residual = Some(message.to_string());
        true
    }

    /// Clear the residual diagnostic after a fully successful pass; true
    /// when one was standing (worth a recovery line).
    fn clear_residual(&mut self, peer: &str) -> bool {
        self.peers
            .get_mut(peer)
            .is_some_and(|probes| probes.residual.take().is_some())
    }

    /// Drop scheduling state for peers no longer in the registry.
    fn retain_peers(&mut self, live: &HashSet<String>) {
        self.peers.retain(|peer, _| live.contains(peer));
    }
}

/// Human horizon for the state-change lines: seconds under two minutes,
/// rounded-up minutes beyond.
fn format_backoff_horizon(horizon: Duration) -> String {
    let secs = horizon.as_secs();
    if secs < 120 {
        format!("{secs}s")
    } else {
        format!("{}m", secs.div_ceil(60))
    }
}

/// One line per probe state change; `error` carries the failing attempt's
/// text (absent for recoveries). The horizon tells operators when the next
/// attempt is due, so a quiet log still reads as alive.
fn log_probe_transition(
    peer: &str,
    target: &str,
    error: Option<&str>,
    transition: &ProbeTransition,
) {
    match transition {
        ProbeTransition::FirstFailure { horizon } => eprintln!(
            "[hosted-control] certificate witness probe for peer {peer} failing at {target}: {} \
             (next attempt in ~{}; repeats logged only on backoff change)",
            error.unwrap_or("unknown error"),
            format_backoff_horizon(*horizon)
        ),
        ProbeTransition::BackoffEscalated { horizon } => eprintln!(
            "[hosted-control] certificate witness probe for peer {peer} still failing at {target}: \
             {} (backing off, next attempt in ~{})",
            error.unwrap_or("unknown error"),
            format_backoff_horizon(*horizon)
        ),
        ProbeTransition::Recovered => eprintln!(
            "[hosted-control] certificate witness probe for peer {peer} recovered at {target}"
        ),
    }
}

// ---------------------------------------------------------------------------
// Ledger fetch
// ---------------------------------------------------------------------------

/// Build the direct-route HTTPS client from the peer's transport
/// credentials (same pinned/mTLS policy as the peer transport).
fn build_ledger_client(credentials: &TransportCredentials) -> Result<reqwest::Client, String> {
    let tls_config = credentials
        .tls
        .client_config_for_policy(
            &credentials.effective_tls_policy(),
            credentials.client_identity.as_ref(),
        )
        .map_err(|error| format!("build peer ledger TLS policy: {error}"))?;
    let mut client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if let Some(tls_config) = tls_config {
        client = client.use_preconfigured_tls(rustls::ClientConfig::clone(&tls_config));
    }
    client
        .build()
        .map_err(|error| format!("build peer ledger client: {error}"))
}

/// The result of walking one planned candidate list: the first ledger that
/// answered (with the address that produced it), plus every failed attempt
/// before it in attempt order — so the caller can record each address's
/// outcome in the schedule.
struct CandidateSweep {
    ledger: Option<(String, HostedCertificateLedger)>,
    failures: Vec<(String, String)>,
}

async fn fetch_certificate_ledger_from_candidates(
    client: &reqwest::Client,
    endpoints: &[String],
    bearer_token: Option<&str>,
) -> CandidateSweep {
    let mut failures = Vec::new();
    for endpoint in endpoints {
        match fetch_certificate_ledger_from_endpoint(client, endpoint, bearer_token).await {
            Ok(ledger) => {
                return CandidateSweep {
                    ledger: Some((endpoint.clone(), ledger)),
                    failures,
                }
            }
            Err(error) => failures.push((endpoint.clone(), error)),
        }
    }
    CandidateSweep {
        ledger: None,
        failures,
    }
}

async fn fetch_certificate_ledger_from_endpoint(
    client: &reqwest::Client,
    endpoint: &str,
    bearer_token: Option<&str>,
) -> Result<HostedCertificateLedger, String> {
    let mut request = client
        .get(endpoint)
        .timeout(LEDGER_FETCH_TIMEOUT)
        .header(PEER_CLIENT_HEADER, PEER_CLIENT_HEADER_VALUE);
    if let Some(token) = bearer_token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("fetch peer certificate ledger: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "peer certificate ledger returned HTTP {}",
            response.status()
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > LEDGER_RESPONSE_CAP as u64)
    {
        return Err("peer certificate ledger response exceeds its size limit".to_string());
    }
    let mut bytes = Vec::new();
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| format!("read peer certificate ledger: {error}"))?;
        if bytes.len().saturating_add(chunk.len()) > LEDGER_RESPONSE_CAP {
            return Err("peer certificate ledger response exceeds its size limit".to_string());
        }
        bytes.extend_from_slice(&chunk);
    }
    let ledger: HostedCertificateLedger = serde_json::from_slice(&bytes)
        .map_err(|error| format!("decode peer certificate ledger: {error}"))?;
    verify_certificate_ledger(&ledger)?;
    ensure_independent_ledger_source(endpoint, &ledger.fleet_origin)?;
    Ok(ledger)
}

fn ensure_independent_ledger_source(endpoint: &str, fleet_origin: &str) -> Result<(), String> {
    let source = url::Url::parse(endpoint)
        .map_err(|error| format!("parse peer certificate ledger route: {error}"))?;
    let fleet = url::Url::parse(fleet_origin)
        .map_err(|error| format!("parse fleet certificate origin: {error}"))?;
    if source.origin() == fleet.origin() {
        return Err(
            "peer certificate ledger route must be independent of the observed fleet origin"
                .to_string(),
        );
    }
    Ok(())
}

pub async fn observe_fleet_certificate(
    ledger: &HostedCertificateLedger,
) -> Result<FleetCertificateObservation, String> {
    let roots = crate::web_tls::load_native_root_store()
        .map_err(|error| format!("load native certificate roots: {error}"))?;
    let origin = url::Url::parse(&ledger.fleet_origin)
        .map_err(|error| format!("parse fleet origin: {error}"))?;
    let host = origin
        .host_str()
        .ok_or_else(|| "fleet origin has no host".to_string())?
        .to_string();
    let port = origin
        .port_or_known_default()
        .ok_or_else(|| "fleet origin has no TLS port".to_string())?;
    let tcp = tokio::time::timeout(
        CERTIFICATE_DIAL_TIMEOUT,
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map_err(|_| "fleet certificate dial timed out".to_string())?
    .map_err(|error| format!("fleet certificate dial failed: {error}"))?;
    observe_fleet_certificate_on_stream(&host, tcp, roots).await
}

async fn observe_fleet_certificate_on_stream(
    host: &str,
    tcp: tokio::net::TcpStream,
    roots: rustls::RootCertStore,
) -> Result<FleetCertificateObservation, String> {
    let peer_addr = tcp
        .peer_addr()
        .map_err(|error| format!("read fleet certificate peer address: {error}"))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|error| format!("configure fleet certificate TLS: {error}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| "fleet origin host is not a valid TLS server name".to_string())?;
    let tls = tokio::time::timeout(
        CERTIFICATE_DIAL_TIMEOUT,
        connector.connect(server_name, tcp),
    )
    .await
    .map_err(|_| "fleet certificate TLS handshake timed out".to_string())?
    .map_err(|error| format!("fleet certificate TLS handshake failed: {error}"))?;
    let certificates = tls
        .get_ref()
        .1
        .peer_certificates()
        .ok_or_else(|| "fleet certificate endpoint presented no certificate".to_string())?;
    let leaf = certificates
        .first()
        .ok_or_else(|| "fleet certificate endpoint presented an empty chain".to_string())?;
    let (_, parsed) = x509_parser::parse_x509_certificate(leaf.as_ref())
        .map_err(|error| format!("parse fleet certificate: {error}"))?;
    let serial_hex = parsed
        .raw_serial()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(FleetCertificateObservation {
        serial_hex: crate::fleet_cert::normalize_serial_hex(&serial_hex),
        vantage: classify_destination_vantage(peer_addr),
    })
}

fn classify_destination_vantage(peer_addr: SocketAddr) -> HostedWitnessVantage {
    match peer_addr.ip() {
        IpAddr::V4(ip) if ip.is_private() || ip.is_loopback() || ip.is_link_local() => {
            HostedWitnessVantage::SameLan
        }
        IpAddr::V6(ip)
            if ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local() =>
        {
            HostedWitnessVantage::SameLan
        }
        IpAddr::V4(ip) if ip.is_unspecified() || ip.is_multicast() => HostedWitnessVantage::Unknown,
        IpAddr::V6(ip) if ip.is_unspecified() || ip.is_multicast() => HostedWitnessVantage::Unknown,
        // A public destination can still be a hairpinned route from a
        // co-located observer. It becomes strong only through explicit local
        // operator configuration for this peer relationship.
        _ => HostedWitnessVantage::Unknown,
    }
}

fn effective_peer_vantage(
    destination: HostedWitnessVantage,
    configured: PeerWitnessVantage,
) -> HostedWitnessVantage {
    if destination == HostedWitnessVantage::SameLan {
        return HostedWitnessVantage::SameLan;
    }
    match configured {
        PeerWitnessVantage::SameLan => HostedWitnessVantage::SameLan,
        PeerWitnessVantage::Remote => HostedWitnessVantage::Remote,
        PeerWitnessVantage::Unknown => HostedWitnessVantage::Unknown,
    }
}

/// One peer's sweep outcome. Probe connectivity state changes are logged
/// inline where they are recorded; the caller only maintains the residual
/// diagnostic from this.
enum ObserveOutcome {
    /// Peer disconnected or witnessing unsupported; nothing attempted.
    Idle,
    /// Every would-be dial is inside its backoff horizon; nothing dialed.
    Skipped,
    /// A dial failed; its state change (if any) is already logged.
    ProbeFailed,
    /// The full pass ran (serial in ledger, or a witness report submitted).
    Complete,
}

/// Milliseconds since the loop's epoch — the injected monotonic clock the
/// probe schedule runs on.
fn probe_now_ms(epoch: std::time::Instant) -> u64 {
    epoch.elapsed().as_millis() as u64
}

async fn observe_peer_once(
    runtime: &HostedControlRuntime,
    handle: &PeerHandle,
    schedule: &tokio::sync::Mutex<WitnessProbeSchedule>,
    epoch: std::time::Instant,
) -> Result<ObserveOutcome, String> {
    if !handle.is_connected() || !handle.features().certificate_witness {
        return Ok(ObserveOutcome::Idle);
    }
    let peer_id = handle.id().to_string();
    let advertised = certificate_ledger_endpoints(&handle.card_snapshot());
    if advertised.is_empty() {
        return Err(format!(
            "peer {peer_id} advertises no direct route for a certificate ledger"
        ));
    }
    let candidates =
        schedule
            .lock()
            .await
            .plan_candidates(&peer_id, &advertised, probe_now_ms(epoch));
    if candidates.is_empty() {
        return Ok(ObserveOutcome::Skipped);
    }
    let credentials = handle.transport_credentials();
    let client = build_ledger_client(credentials)?;
    let sweep = fetch_certificate_ledger_from_candidates(
        &client,
        &candidates,
        credentials.bearer_token.as_deref(),
    )
    .await;
    {
        let mut schedule = schedule.lock().await;
        let now_ms = probe_now_ms(epoch);
        for (endpoint, error) in &sweep.failures {
            if let Some(transition) = schedule.record_candidate_failure(&peer_id, endpoint, now_ms)
            {
                log_probe_transition(&peer_id, endpoint, Some(error.as_str()), &transition);
            }
        }
        if let Some((endpoint, _)) = &sweep.ledger {
            if let Some(transition) = schedule.record_candidate_success(&peer_id, endpoint) {
                log_probe_transition(&peer_id, endpoint, None, &transition);
            }
        }
    }
    let Some((_, ledger)) = sweep.ledger else {
        return Ok(ObserveOutcome::ProbeFailed);
    };
    let origin = ledger.fleet_origin.clone();
    if !schedule
        .lock()
        .await
        .fleet_origin_eligible(&peer_id, &origin, probe_now_ms(epoch))
    {
        return Ok(ObserveOutcome::Skipped);
    }
    let observation = match observe_fleet_certificate(&ledger).await {
        Ok(observation) => {
            if let Some(transition) = schedule
                .lock()
                .await
                .record_fleet_success(&peer_id, &origin)
            {
                log_probe_transition(&peer_id, &origin, None, &transition);
            }
            observation
        }
        Err(error) => {
            if let Some(transition) =
                schedule
                    .lock()
                    .await
                    .record_fleet_failure(&peer_id, &origin, probe_now_ms(epoch))
            {
                log_probe_transition(&peer_id, &origin, Some(error.as_str()), &transition);
            }
            return Ok(ObserveOutcome::ProbeFailed);
        }
    };
    if ledger.serials.contains(&observation.serial_hex) {
        return Ok(ObserveOutcome::Complete);
    }
    let vantage = effective_peer_vantage(observation.vantage, handle.certificate_witness_vantage());
    let report = runtime.build_peer_witness_report(&ledger, &observation.serial_hex, vantage)?;
    handle
        .submit_certificate_witness(report)
        .await
        .map_err(|error| format!("submit peer certificate witness: {error}"))?;
    Ok(ObserveOutcome::Complete)
}

async fn observe_all_peers(
    runtime: Arc<HostedControlRuntime>,
    registry: PeerRegistry,
    schedule: Arc<tokio::sync::Mutex<WitnessProbeSchedule>>,
    epoch: std::time::Instant,
) {
    let handles = registry.list();
    {
        let live: HashSet<String> = handles
            .iter()
            .map(|handle| handle.id().to_string())
            .collect();
        schedule.lock().await.retain_peers(&live);
    }
    let mut tasks = tokio::task::JoinSet::new();
    for handle in handles {
        let runtime = Arc::clone(&runtime);
        let schedule = Arc::clone(&schedule);
        tasks.spawn(async move {
            let peer_id = handle.id().to_string();
            let outcome = observe_peer_once(&runtime, &handle, &schedule, epoch).await;
            (peer_id, outcome)
        });
    }
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((peer_id, Ok(outcome))) => {
                if matches!(outcome, ObserveOutcome::Complete)
                    && schedule.lock().await.clear_residual(&peer_id)
                {
                    eprintln!(
                        "[hosted-control] certificate witness diagnostic cleared for peer {peer_id}"
                    );
                }
            }
            Ok((peer_id, Err(error))) => {
                if schedule.lock().await.record_residual(&peer_id, &error) {
                    eprintln!(
                        "[hosted-control] certificate witness diagnostic for peer {peer_id}: \
                         {error} (repeats suppressed until the diagnostic changes)"
                    );
                }
            }
            Err(error) => {
                eprintln!("[hosted-control] certificate witness task failed: {error}");
            }
        }
    }
}

pub fn spawn_certificate_witness_loop(runtime: Arc<HostedControlRuntime>, registry: PeerRegistry) {
    tokio::spawn(async move {
        let schedule = Arc::new(tokio::sync::Mutex::new(WitnessProbeSchedule::default()));
        let epoch = std::time::Instant::now();
        tokio::time::sleep(WITNESS_INITIAL_DELAY).await;
        let mut interval = tokio::time::interval(WITNESS_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            observe_all_peers(
                Arc::clone(&runtime),
                registry.clone(),
                Arc::clone(&schedule),
                epoch,
            )
            .await;
        }
    });
}
