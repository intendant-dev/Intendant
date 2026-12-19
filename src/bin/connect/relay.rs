//! SNI-passthrough reachability relay (docs/src/self-hosted-rendezvous.md).
//!
//! A NAT'd daemon is unreachable at its fleet name except on the LAN: fleet
//! DNS publishes addresses, it does not tunnel. This subsystem adds a lane
//! that makes the fleet name reachable from anywhere WITHOUT the relay ever
//! seeing plaintext:
//!
//!   - The daemon holds a persistent authenticated control channel to this
//!     service (`POST /api/relay/next`, daemon-signed with the same freshness
//!     discipline as the fleet-DNS publishes). Each poll refreshes the
//!     daemon's tunnel presence, keyed by its derived fleet label.
//!   - A separate raw TCP listener (`--relay-listen`) receives browser TLS
//!     connections. It PEEKS the ClientHello to read the SNI **without
//!     terminating TLS**. When the SNI names a fleet label with an active
//!     tunnel, the relay mints a single-use nonce, hands it to the daemon over
//!     the control channel, waits for the daemon to dial back a data
//!     connection carrying that nonce, and then splices raw bytes both ways.
//!   - The browser's TLS handshake therefore completes against the DAEMON's
//!     own fleet certificate; this service moves only ciphertext.
//!
//! Trust posture: availability-only. The relay terminates no TLS, holds no
//! certificate, mints no authority, and never inspects plaintext. Routing a
//! fleet SNI to a daemon does not change how the daemon classifies that
//! connection — it still arrives bearing the fleet SNI, which the daemon
//! gateway treats as discovery-only exactly as it does today. Abuse is bounded
//! by pre-demux global and per-source-IP connection caps, a per-tunnel
//! connection cap, a per-connection byte cap, and idle teardown.
//!
//! All of this is dark by default and gated behind the `--relay-*` config
//! group (all-or-nothing, mirroring the `--dns-*` group).

use super::*;

use std::net::IpAddr;
use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::net::{TcpListener, TcpStream};

/// Daemon-signed control-channel protocol tag. The daemon long-polls this
/// endpoint to receive dial-back requests; the signature proves the poll comes
/// from the registered identity key, mirroring the fleet-DNS publish auth.
pub(crate) const RELAY_CONTROL_PROTOCOL_V1: &str = "intendant-connect-relay-control-v1";
pub(crate) const RELAY_CONTROL_PROTOCOL: &str = "intendant-connect-relay-control-v2";
pub(crate) const RELAY_DISCONNECT_PROTOCOL: &str = "intendant-connect-relay-disconnect-v1";
const RELAY_NAME_PROOF_PROTOCOL: &str = "intendant-connect-relay-name-proof-v1";
const RELAY_MAX_SERVER_NAMES: usize = 8;
const RELAY_NAME_PROOF_CHAIN_MAX_BYTES: usize = 128 * 1024;
const RELAY_NAME_PROOF_CHAIN_MAX_CERTS: usize = 8;
/// Daemon-signed DNS relay-mode protocol tag: "answer my fleet label with the
/// relay's address instead of my own".
pub(crate) const DNS_RELAY_PROTOCOL: &str = "intendant-connect-dns-relay-v1";

/// First line a daemon writes on a dial-back data connection: this magic and
/// the single-use nonce it received on the control channel. Deliberately does
/// NOT begin with the TLS handshake content type (`0x16`), so the relay's
/// first-byte demux never confuses a dial-back with a browser ClientHello.
const DIALBACK_MAGIC: &str = "ITRLY1";
/// Bytes read while looking for the dial-back hello's terminating newline.
const DIALBACK_HELLO_MAX_BYTES: usize = 160;
/// Overall budget for reading the entire hello line, equal to the browser
/// waiter's dial-back window: past it the waiting splicer has already given
/// up, so a slower hello could never produce a usable handoff. This must be
/// one deadline for the whole read — a per-read timeout resets on every
/// byte, so a byte-at-a-time writer could otherwise hold the connection for
/// timeout × byte cap.
#[cfg(test)]
const DIALBACK_HELLO_DEADLINE: Duration = RELAY_DIALBACK_TIMEOUT;

/// Max concurrent relay connections accepted in total. Admission happens
/// before the first byte is inspected, so silent and malformed sockets count.
pub(crate) const RELAY_MAX_CONNS_GLOBAL: u32 = 4096;
/// Max concurrent relay connections accepted from one source IP. Browser,
/// daemon dial-back, silent, and malformed sockets all count.
pub(crate) const RELAY_MAX_CONNS_PER_IP: u32 = 64;
/// Max concurrent spliced browser connections routed into one daemon tunnel.
pub(crate) const RELAY_MAX_CONNS_PER_TUNNEL: u32 = 128;
/// Max unclaimed dial-back nonces queued for one tunnel's control poll.
pub(crate) const RELAY_MAX_PENDING_PER_TUNNEL: usize = 64;
/// Max independently proved v2 pollers retained for one daemon label. Poller
/// state is process-scoped, so bound it separately from the daemon registry.
const RELAY_MAX_EXACT_POLLERS_PER_TUNNEL: usize = 16;
/// Idle teardown: a spliced connection with no bytes in either direction for
/// this long is closed.
pub(crate) const RELAY_SPLICE_IDLE: Duration = Duration::from_secs(120);
/// Per-direction byte cap on a single spliced connection. Generous — it bounds
/// one abusive connection, not a legitimate session — and both directions are
/// capped independently.
pub(crate) const RELAY_SPLICE_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// How long a browser connection waits for the daemon's dial-back before the
/// relay gives up and closes it.
pub(crate) const RELAY_DIALBACK_TIMEOUT: Duration = Duration::from_secs(10);
/// A tunnel counts as active only if its control channel polled within this
/// window (mirrors the daemon "online" liveness used elsewhere).
pub(crate) const RELAY_TUNNEL_LIVENESS_MS: u64 = 45_000;
/// Cap on bytes peeked while waiting for a complete ClientHello, and the wait
/// budget for it to arrive. A ClientHello far larger than this, or one that
/// never completes, is refused.
pub(crate) const RELAY_CLIENT_HELLO_PEEK_CAP: usize = 8192;
pub(crate) const RELAY_CLIENT_HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Long-poll cap for the control channel — kept below the global request
/// deadline so a parked poll always ends naturally inside the shutdown drain.
const RELAY_CONTROL_POLL_CAP_MS: u64 = 15_000;

// ── ClientHello SNI peek parser ─────────────────────────────────────────────

/// Outcome of peeking a (possibly partial) TLS ClientHello for its SNI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SniPeek {
    /// A valid TLS ClientHello prefix, but truncated — peek more bytes.
    NeedMore,
    /// Not a TLS handshake ClientHello at all — refuse.
    NotTls,
    /// A complete ClientHello carrying no SNI host_name — refuse (the relay
    /// routes solely by SNI).
    NoSni,
    /// The SNI host_name.
    Sni(String),
}

/// Why a structural read could not complete.
enum Take {
    NeedMore,
    NotTls,
}

fn read_u8(b: &[u8], pos: &mut usize) -> Result<u8, Take> {
    let v = *b.get(*pos).ok_or(Take::NeedMore)?;
    *pos += 1;
    Ok(v)
}

fn read_u16(b: &[u8], pos: &mut usize) -> Result<usize, Take> {
    let hi = read_u8(b, pos)? as usize;
    let lo = read_u8(b, pos)? as usize;
    Ok((hi << 8) | lo)
}

fn skip(b: &[u8], pos: &mut usize, n: usize) -> Result<(), Take> {
    let end = pos.checked_add(n).ok_or(Take::NotTls)?;
    if end > b.len() {
        return Err(Take::NeedMore);
    }
    *pos = end;
    Ok(())
}

/// Parse a TLS record + ClientHello prefix for its SNI host_name. Panic-free
/// on ANY input: every read is bounds-checked, so non-TLS garbage refuses
/// cleanly and a truncated handshake asks for more bytes.
pub(crate) fn parse_client_hello_sni(buf: &[u8]) -> SniPeek {
    match parse_sni_inner(buf) {
        Ok(Some(name)) => SniPeek::Sni(name),
        Ok(None) => SniPeek::NoSni,
        Err(Take::NeedMore) => SniPeek::NeedMore,
        Err(Take::NotTls) => SniPeek::NotTls,
    }
}

fn parse_sni_inner(buf: &[u8]) -> Result<Option<String>, Take> {
    let mut pos = 0;
    // TLS record header: content_type(1) legacy_version(2) length(2).
    if read_u8(buf, &mut pos)? != 0x16 {
        return Err(Take::NotTls); // not a handshake record
    }
    if read_u8(buf, &mut pos)? != 0x03 {
        return Err(Take::NotTls); // TLS legacy record version is 3.x
    }
    let _record_minor = read_u8(buf, &mut pos)?;
    let _record_len = read_u16(buf, &mut pos)?; // bound by the buffer, not this
                                                // Handshake header: msg_type(1) length(3).
    if read_u8(buf, &mut pos)? != 0x01 {
        return Err(Take::NotTls); // not a ClientHello
    }
    let _hi = read_u8(buf, &mut pos)?;
    let _mid = read_u8(buf, &mut pos)?;
    let _lo = read_u8(buf, &mut pos)?;
    // ClientHello body: legacy_version(2) random(32) then variable fields.
    let _legacy_version = read_u16(buf, &mut pos)?;
    skip(buf, &mut pos, 32)?;
    let sid_len = read_u8(buf, &mut pos)? as usize;
    skip(buf, &mut pos, sid_len)?;
    let cipher_len = read_u16(buf, &mut pos)?;
    skip(buf, &mut pos, cipher_len)?;
    let comp_len = read_u8(buf, &mut pos)? as usize;
    skip(buf, &mut pos, comp_len)?;
    // Extensions block.
    let ext_total = read_u16(buf, &mut pos)?;
    let ext_end = pos.checked_add(ext_total).ok_or(Take::NotTls)?;
    if ext_end > buf.len() {
        return Err(Take::NeedMore);
    }
    while pos < ext_end {
        if pos + 4 > ext_end {
            return Err(Take::NotTls); // extension header straddles the block end
        }
        let ext_type = read_u16(buf, &mut pos)?;
        let ext_len = read_u16(buf, &mut pos)?;
        let ext_data_end = pos.checked_add(ext_len).ok_or(Take::NotTls)?;
        if ext_data_end > ext_end {
            return Err(Take::NotTls);
        }
        if ext_type == 0x0000 {
            return parse_server_name_ext(&buf[pos..ext_data_end]);
        }
        pos = ext_data_end;
    }
    Ok(None)
}

fn parse_server_name_ext(data: &[u8]) -> Result<Option<String>, Take> {
    let mut pos = 0;
    let list_len = read_u16(data, &mut pos)?;
    let list_end = pos.checked_add(list_len).ok_or(Take::NotTls)?;
    if list_end > data.len() {
        return Err(Take::NotTls); // the extension declared its own length already
    }
    while pos < list_end {
        if pos + 3 > list_end {
            return Err(Take::NotTls);
        }
        let name_type = read_u8(data, &mut pos)?;
        let name_len = read_u16(data, &mut pos)?;
        let name_end = pos.checked_add(name_len).ok_or(Take::NotTls)?;
        if name_end > list_end {
            return Err(Take::NotTls);
        }
        if name_type == 0x00 {
            let raw = &data[pos..name_end];
            return match std::str::from_utf8(raw) {
                Ok(name) if is_plausible_sni(name) => Ok(Some(name.to_ascii_lowercase())),
                _ => Err(Take::NotTls),
            };
        }
        pos = name_end;
    }
    Ok(None)
}

/// A defensive shape check on the SNI before it is used as a routing key: DNS
/// names only, bounded length, no path/scheme/control characters. Routing is
/// still by exact label match against registered tunnels; this only keeps
/// junk out of logs and lookups.
fn is_plausible_sni(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// The leftmost DNS label of a fleet SNI (`d-<hash>.<zone>` -> `d-<hash>`).
/// This is the routing key: it equals `dns::daemon_label(daemon_id)` for the
/// daemon that owns the name.
fn sni_route_label(sni: &str) -> Option<String> {
    let label = sni.trim().trim_end_matches('.').split('.').next()?;
    if label.is_empty() {
        None
    } else {
        Some(label.to_ascii_lowercase())
    }
}

// ── Relay state ─────────────────────────────────────────────────────────────

struct ExactTunnelSession {
    last_seen_unix_ms: u64,
    pending: VecDeque<PendingDialback>,
    notify: Arc<Notify>,
    server_names: Vec<String>,
}

/// A daemon label's legacy-v1 fallback presence plus independently proved v2
/// pollers. Exact pollers can also serve the daemon-label fallback, but their
/// liveness must not overwrite the legacy timestamp: a signed v2 disconnect
/// removes only that exact session while a rolling v1 sibling remains live.
struct TunnelEntry {
    legacy_fallback_last_seen_unix_ms: Option<u64>,
    fallback_pending: VecDeque<PendingDialback>,
    fallback_notify: Arc<Notify>,
    exact_sessions: HashMap<String, ExactTunnelSession>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingDialback {
    nonce: String,
    source_bucket: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TunnelRoute {
    Fallback {
        label: String,
    },
    Exact {
        label: String,
        poller_id: String,
        server_name: String,
    },
}

impl TunnelRoute {
    fn label(&self) -> &str {
        match self {
            Self::Fallback { label } | Self::Exact { label, .. } => label,
        }
    }
}

#[derive(Default)]
struct ConnectionAdmission {
    total: u32,
    by_ip: HashMap<IpAddr, u32>,
}

/// Shared relay state, hung off `AppState` (None when the relay is disabled),
/// exactly as `dns_zone` hangs the fleet DNS zone.
pub(crate) struct RelayState {
    /// Where the raw relay listener binds.
    listen: SocketAddr,
    /// Public address(es) advertised in fleet DNS for relay-mode daemons.
    advertise_addrs: Vec<IpAddr>,
    /// label -> control-channel presence.
    tunnels: StdMutex<HashMap<String, TunnelEntry>>,
    /// nonce -> the browser splicer waiting for the daemon's dial-back.
    pending_dialbacks: StdMutex<HashMap<String, oneshot::Sender<(TcpStream, ConnectionGuard)>>>,
    /// Per-process salt for availability-only source buckets returned to a
    /// daemon. The opaque value is used only for admission fairness.
    source_bucket_salt: String,
    /// Global and per-source-IP raw-socket admission, taken before protocol
    /// demux and retained for the physical connection's lifetime.
    connection_admission: StdMutex<ConnectionAdmission>,
    /// Per-tunnel concurrent spliced browser connections.
    tunnel_splices: StdMutex<HashMap<String, u32>>,
    /// Trust roots used to validate exact-name certificate ownership proofs.
    name_proof_roots: Arc<rustls::RootCertStore>,
}

enum PendingPoll {
    Dialback(PendingDialback),
    Woken,
    TimedOut,
    RegistrationRejected,
}

impl RelayState {
    pub(crate) fn new(listen: SocketAddr, advertise_addrs: Vec<IpAddr>) -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Self::new_with_name_proof_roots(listen, advertise_addrs, Arc::new(roots))
    }

    fn new_with_name_proof_roots(
        listen: SocketAddr,
        advertise_addrs: Vec<IpAddr>,
        name_proof_roots: Arc<rustls::RootCertStore>,
    ) -> Self {
        Self {
            listen,
            advertise_addrs,
            tunnels: StdMutex::new(HashMap::new()),
            pending_dialbacks: StdMutex::new(HashMap::new()),
            source_bucket_salt: random_b64u(32),
            connection_admission: StdMutex::new(ConnectionAdmission::default()),
            tunnel_splices: StdMutex::new(HashMap::new()),
            name_proof_roots,
        }
    }

    pub(crate) fn advertise_addrs(&self) -> &[IpAddr] {
        &self.advertise_addrs
    }

    pub(crate) fn listen(&self) -> SocketAddr {
        self.listen
    }

    fn fallback_is_live(entry: &TunnelEntry, now: u64) -> bool {
        entry
            .legacy_fallback_last_seen_unix_ms
            .is_some_and(|last_seen| now.saturating_sub(last_seen) <= RELAY_TUNNEL_LIVENESS_MS)
            || entry.exact_sessions.values().any(|session| {
                now.saturating_sub(session.last_seen_unix_ms) <= RELAY_TUNNEL_LIVENESS_MS
            })
    }

    /// Register one control poll and return its keyed wake token. Replacing an
    /// exact poller's token fences an older overlapping request without
    /// dropping queued work; a signed disconnect removes the token entirely.
    /// Exact names have one live incumbent: a second daemon is rejected at
    /// admission so the incumbent retains one unambiguous route. Resolution
    /// still retains its ambiguity check as defense in depth for rolling
    /// state.
    fn register_tunnel(
        &self,
        label: &str,
        now: u64,
        poller_id: Option<&str>,
        server_names: Option<&[String]>,
    ) -> Option<Arc<Notify>> {
        debug_assert_eq!(poller_id.is_some(), server_names.is_some());
        let mut tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let conflicts = server_names.into_iter().flatten().any(|name| {
            tunnels.iter().any(|(other_label, entry)| {
                other_label != label
                    && entry.exact_sessions.values().any(|session| {
                        now.saturating_sub(session.last_seen_unix_ms) <= RELAY_TUNNEL_LIVENESS_MS
                            && session.server_names.iter().any(|claimed| claimed == name)
                    })
            })
        });
        if conflicts {
            return None;
        }
        let entry = tunnels
            .entry(label.to_string())
            .or_insert_with(|| TunnelEntry {
                legacy_fallback_last_seen_unix_ms: None,
                fallback_pending: VecDeque::new(),
                fallback_notify: Arc::new(Notify::new()),
                exact_sessions: HashMap::new(),
            });
        entry.exact_sessions.retain(|_, session| {
            now.saturating_sub(session.last_seen_unix_ms) <= RELAY_TUNNEL_LIVENESS_MS
        });
        if let Some(poller_id) = poller_id {
            if !entry.exact_sessions.contains_key(poller_id)
                && entry.exact_sessions.len() >= RELAY_MAX_EXACT_POLLERS_PER_TUNNEL
            {
                return None;
            }
        }
        // Exact-name ownership and its nonce queue belong to the v2 poller
        // that supplied the certificate proof. A v1 sibling may refresh only
        // the fleet-label fallback and can never keep or consume this state.
        if let (Some(poller_id), Some(server_names)) = (poller_id, server_names) {
            let notify = Arc::new(Notify::new());
            let session = entry
                .exact_sessions
                .entry(poller_id.to_string())
                .or_insert_with(|| ExactTunnelSession {
                    last_seen_unix_ms: now,
                    pending: VecDeque::new(),
                    notify: Arc::clone(&notify),
                    server_names: Vec::new(),
                });
            let previous_notify = std::mem::replace(&mut session.notify, Arc::clone(&notify));
            session.last_seen_unix_ms = now;
            let cancelled = if session.server_names != server_names {
                session.pending.drain(..).collect()
            } else {
                Vec::new()
            };
            session.server_names = server_names.to_vec();
            drop(tunnels);
            previous_notify.notify_waiters();
            self.cancel_browser_waiters(cancelled);
            Some(notify)
        } else {
            entry.legacy_fallback_last_seen_unix_ms = Some(now);
            Some(Arc::clone(&entry.fallback_notify))
        }
    }

    #[cfg(test)]
    fn touch_tunnel(
        &self,
        label: &str,
        now: u64,
        poller_id: Option<&str>,
        server_names: Option<&[String]>,
    ) -> bool {
        self.register_tunnel(label, now, poller_id, server_names)
            .is_some()
    }

    /// Refresh only the registration that supplied `notify`. This never
    /// creates state: disconnect, expiry, or a newer poll makes the token
    /// unusable, so a stale waiter cannot resurrect or overwrite a route.
    fn refresh_registered_tunnel(
        &self,
        label: &str,
        now: u64,
        poller_id: Option<&str>,
        server_names: Option<&[String]>,
        notify: &Arc<Notify>,
    ) -> bool {
        debug_assert_eq!(poller_id.is_some(), server_names.is_some());
        let mut tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let Some(entry) = tunnels.get_mut(label) else {
            return false;
        };
        if let (Some(poller_id), Some(server_names)) = (poller_id, server_names) {
            let Some(session) = entry.exact_sessions.get_mut(poller_id) else {
                return false;
            };
            if !Arc::ptr_eq(&session.notify, notify)
                || session.server_names != server_names
                || now.saturating_sub(session.last_seen_unix_ms) > RELAY_TUNNEL_LIVENESS_MS
            {
                return false;
            }
            session.last_seen_unix_ms = now;
        } else {
            if !Arc::ptr_eq(&entry.fallback_notify, notify)
                || !entry
                    .legacy_fallback_last_seen_unix_ms
                    .is_some_and(|last_seen| {
                        now.saturating_sub(last_seen) <= RELAY_TUNNEL_LIVENESS_MS
                    })
            {
                return false;
            }
            entry.legacy_fallback_last_seen_unix_ms = Some(now);
        }
        true
    }

    fn cancel_browser_waiters(&self, dialbacks: impl IntoIterator<Item = PendingDialback>) {
        let mut pending = self
            .pending_dialbacks
            .lock()
            .expect("relay dialbacks poisoned");
        for dialback in dialbacks {
            pending.remove(&dialback.nonce);
        }
    }

    fn remove_tunnel(&self, label: &str, poller_id: &str, now: u64) {
        let mut tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let mut cancelled = Vec::new();
        let mut notifies = Vec::new();
        let mut remove_entry = false;
        if let Some(entry) = tunnels.get_mut(label) {
            if let Some(mut removed) = entry.exact_sessions.remove(poller_id) {
                cancelled.extend(removed.pending.drain(..));
                notifies.push(removed.notify);
            }
            if !Self::fallback_is_live(entry, now) {
                remove_entry = true;
            }
        }
        if remove_entry {
            if let Some(mut removed) = tunnels.remove(label) {
                cancelled.extend(removed.fallback_pending.drain(..));
                notifies.push(removed.fallback_notify);
                for (_, mut session) in removed.exact_sessions {
                    cancelled.extend(session.pending.drain(..));
                    notifies.push(session.notify);
                }
            }
        }
        drop(tunnels);
        for notify in notifies {
            notify.notify_waiters();
        }
        self.cancel_browser_waiters(cancelled);
    }

    /// Pop the next unclaimed dial-back nonce for a tunnel, if any.
    #[cfg(test)]
    fn pop_pending(&self, label: &str, poller_id: Option<&str>) -> Option<PendingDialback> {
        let mut tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let entry = tunnels.get_mut(label)?;
        if let Some(poller_id) = poller_id {
            if let Some(nonce) = entry
                .exact_sessions
                .get_mut(poller_id)
                .and_then(|session| session.pending.pop_front())
            {
                return Some(nonce);
            }
        }
        entry.fallback_pending.pop_front()
    }

    #[cfg(test)]
    fn pending_notify(&self, label: &str, poller_id: Option<&str>) -> Option<Arc<Notify>> {
        let tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let entry = tunnels.get(label)?;
        poller_id
            .and_then(|poller_id| {
                entry
                    .exact_sessions
                    .get(poller_id)
                    .map(|session| Arc::clone(&session.notify))
            })
            .or_else(|| Some(Arc::clone(&entry.fallback_notify)))
    }

    fn pop_pending_for_registration(
        &self,
        label: &str,
        poller_id: Option<&str>,
        notify: &Arc<Notify>,
    ) -> Result<Option<PendingDialback>, ()> {
        let mut tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let entry = tunnels.get_mut(label).ok_or(())?;
        if let Some(poller_id) = poller_id {
            let session = entry.exact_sessions.get_mut(poller_id).ok_or(())?;
            if !Arc::ptr_eq(&session.notify, notify) {
                return Err(());
            }
            if let Some(dialback) = session.pending.pop_front() {
                return Ok(Some(dialback));
            }
        } else if !Arc::ptr_eq(&entry.fallback_notify, notify)
            || entry.legacy_fallback_last_seen_unix_ms.is_none()
        {
            return Err(());
        }
        Ok(entry.fallback_pending.pop_front())
    }

    async fn pop_pending_or_wait(
        &self,
        label: &str,
        poller_id: Option<&str>,
        notify: &Arc<Notify>,
        remaining: Duration,
        before_park: impl FnOnce() -> bool,
    ) -> PendingPoll {
        let notify = Arc::clone(notify);
        // Enable the keyed waiter before observing the queue and before
        // refreshing registration so an enqueue at either boundary cannot
        // strand this poll. `notify_one` also retains one permit.
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        match self.pop_pending_for_registration(label, poller_id, &notify) {
            Ok(Some(dialback)) => return PendingPoll::Dialback(dialback),
            Ok(None) => {}
            Err(()) => return PendingPoll::RegistrationRejected,
        }
        if !before_park() {
            return PendingPoll::RegistrationRejected;
        }
        match tokio::time::timeout(remaining, notified).await {
            Ok(()) => PendingPoll::Woken,
            Err(_) => PendingPoll::TimedOut,
        }
    }

    /// Whether a tunnel has an active (recently polled) control channel.
    #[cfg(test)]
    fn tunnel_active(&self, label: &str, now: u64) -> bool {
        let tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        tunnels
            .get(label)
            .is_some_and(|entry| Self::fallback_is_live(entry, now))
    }

    /// Resolve an SNI to one active daemon tunnel. Exact v2 registrations take
    /// precedence. If more than one live daemon claims the same exact name,
    /// refuse rather than choosing one. With no exact registration, retain the
    /// v1 fleet-label route for rolling upgrades.
    fn resolve_tunnel(&self, sni: &str, now: u64) -> Option<TunnelRoute> {
        let normalized = normalize_server_name(sni)?;
        let tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let mut exact = tunnels
            .iter()
            .flat_map(|(label, entry)| {
                entry
                    .exact_sessions
                    .iter()
                    .filter(|(_, session)| {
                        now.saturating_sub(session.last_seen_unix_ms) <= RELAY_TUNNEL_LIVENESS_MS
                            && session.server_names.iter().any(|name| name == &normalized)
                    })
                    .map(move |(poller_id, session)| {
                        (
                            label.as_str(),
                            poller_id.as_str(),
                            session.last_seen_unix_ms,
                        )
                    })
            })
            .collect::<Vec<_>>();
        exact.sort_by(|left, right| {
            right
                .2
                .cmp(&left.2)
                .then_with(|| left.0.cmp(right.0))
                .then_with(|| left.1.cmp(right.1))
        });
        let first = exact.first().copied();
        if first.is_some_and(|(label, _, _)| {
            exact
                .iter()
                .skip(1)
                .any(|(other_label, _, _)| *other_label != label)
        }) {
            return None;
        }
        if let Some((label, poller_id, _)) = first {
            return Some(TunnelRoute::Exact {
                label: label.to_string(),
                poller_id: poller_id.to_string(),
                server_name: normalized.clone(),
            });
        }
        let label = sni_route_label(&normalized)?;
        tunnels.get(&label).and_then(|entry| {
            Self::fallback_is_live(entry, now).then_some(TunnelRoute::Fallback { label })
        })
    }

    /// Queue a dial-back nonce for a tunnel's control poll. Fails closed if the
    /// tunnel is not active or its queue is at capacity.
    fn enqueue_dialback(
        &self,
        route: &TunnelRoute,
        nonce: String,
        source_ip: IpAddr,
        now: u64,
    ) -> bool {
        let mut tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
        let Some(entry) = tunnels.get_mut(route.label()) else {
            return false;
        };
        let source_bucket = self.source_bucket(route.label(), source_ip);
        let dialback = PendingDialback {
            nonce,
            source_bucket,
        };
        let notifies = match route {
            TunnelRoute::Fallback { .. } => {
                if !Self::fallback_is_live(entry, now)
                    || entry.fallback_pending.len() >= RELAY_MAX_PENDING_PER_TUNNEL
                {
                    None
                } else {
                    entry.fallback_pending.push_back(dialback);
                    // A v2 poller consumes both its exact-name queue and the
                    // daemon-label fallback queue. Wake every eligible poller
                    // for this one daemon, while keeping unrelated tunnels
                    // fully isolated.
                    let mut notifies = Vec::with_capacity(1 + entry.exact_sessions.len());
                    notifies.push(Arc::clone(&entry.fallback_notify));
                    notifies.extend(
                        entry
                            .exact_sessions
                            .values()
                            .map(|session| Arc::clone(&session.notify)),
                    );
                    Some(notifies)
                }
            }
            TunnelRoute::Exact {
                poller_id,
                server_name,
                ..
            } => {
                let Some(session) = entry.exact_sessions.get_mut(poller_id) else {
                    return false;
                };
                if now.saturating_sub(session.last_seen_unix_ms) > RELAY_TUNNEL_LIVENESS_MS
                    || !session.server_names.iter().any(|name| name == server_name)
                    || session.pending.len() >= RELAY_MAX_PENDING_PER_TUNNEL
                {
                    None
                } else {
                    session.pending.push_back(dialback);
                    Some(vec![Arc::clone(&session.notify)])
                }
            }
        };
        let Some(notifies) = notifies else {
            return false;
        };
        drop(tunnels);
        for notify in notifies {
            notify.notify_one();
        }
        true
    }

    /// Reclaim a browser request from both the route queue and the global
    /// nonce waiter. The route lookup is exact to the registration selected
    /// for that browser, so a timeout cannot consume capacity in another
    /// poller's queue.
    fn cancel_queued_dialback(&self, route: &TunnelRoute, nonce: &str) {
        {
            let mut tunnels = self.tunnels.lock().expect("relay tunnels poisoned");
            if let Some(entry) = tunnels.get_mut(route.label()) {
                let queue = match route {
                    TunnelRoute::Fallback { .. } => Some(&mut entry.fallback_pending),
                    TunnelRoute::Exact { poller_id, .. } => entry
                        .exact_sessions
                        .get_mut(poller_id)
                        .map(|session| &mut session.pending),
                };
                if let Some(queue) = queue {
                    queue.retain(|dialback| dialback.nonce != nonce);
                }
            }
        }
        self.pending_dialbacks
            .lock()
            .expect("relay dialbacks poisoned")
            .remove(nonce);
    }

    fn source_bucket(&self, label: &str, source_ip: IpAddr) -> String {
        sha256_b64u(
            format!(
                "intendant-relay-source-v1\n{}\n{label}\n{source_ip}\n",
                self.source_bucket_salt
            )
            .as_bytes(),
        )
    }

    /// Drop tunnels whose control channel has gone quiet, and reap any nonces
    /// queued under them. Called periodically so a daemon that stops polling
    /// stops being routable.
    fn sweep(&self, now: u64) {
        self.tunnels
            .lock()
            .expect("relay tunnels poisoned")
            .retain(|_, entry| {
                entry.exact_sessions.retain(|_, session| {
                    now.saturating_sub(session.last_seen_unix_ms) <= RELAY_TUNNEL_LIVENESS_MS
                });
                Self::fallback_is_live(entry, now)
            });
    }

    fn acquire_connection(self: &Arc<Self>, ip: IpAddr) -> Option<ConnectionGuard> {
        let mut admission = self
            .connection_admission
            .lock()
            .expect("relay connection admission poisoned");
        if admission.total >= RELAY_MAX_CONNS_GLOBAL
            || admission.by_ip.get(&ip).copied().unwrap_or(0) >= RELAY_MAX_CONNS_PER_IP
        {
            return None;
        }
        admission.total += 1;
        *admission.by_ip.entry(ip).or_insert(0) += 1;
        Some(ConnectionGuard {
            relay: self.clone(),
            ip,
        })
    }

    fn release_connection(&self, ip: IpAddr) {
        let mut admission = self
            .connection_admission
            .lock()
            .expect("relay connection admission poisoned");
        admission.total = admission.total.saturating_sub(1);
        if let Some(count) = admission.by_ip.get_mut(&ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                admission.by_ip.remove(&ip);
            }
        }
    }

    fn acquire_tunnel_splice(self: &Arc<Self>, label: &str) -> Option<TunnelSpliceGuard> {
        let mut map = self.tunnel_splices.lock().expect("relay splices poisoned");
        let count = map.entry(label.to_string()).or_insert(0);
        if *count >= RELAY_MAX_CONNS_PER_TUNNEL {
            return None;
        }
        *count += 1;
        Some(TunnelSpliceGuard {
            relay: self.clone(),
            label: label.to_string(),
        })
    }

    fn release_tunnel_splice(&self, label: &str) {
        let mut map = self.tunnel_splices.lock().expect("relay splices poisoned");
        if let Some(count) = map.get_mut(label) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(label);
            }
        }
    }
}

struct ConnectionGuard {
    relay: Arc<RelayState>,
    ip: IpAddr,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.relay.release_connection(self.ip);
    }
}

struct TunnelSpliceGuard {
    relay: Arc<RelayState>,
    label: String,
}

impl Drop for TunnelSpliceGuard {
    fn drop(&mut self) {
        self.relay.release_tunnel_splice(&self.label);
    }
}

// ── Control channel: daemon long-poll for dial-back requests ────────────────

#[derive(Debug, Deserialize)]
pub(crate) struct RelayNextRequest {
    protocol: String,
    daemon_id: String,
    daemon_public_key: String,
    issued_at_unix_ms: u64,
    signature: String,
    #[serde(default)]
    poller_id: Option<String>,
    #[serde(default)]
    server_names: Vec<String>,
    #[serde(default)]
    server_name_proofs: Vec<RelayServerNameProof>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RelayServerNameProof {
    server_name: String,
    certificate_chain_pem: String,
    signature: String,
}

fn relay_control_signing_payload(
    protocol: &str,
    daemon_id: &str,
    daemon_public_key: &str,
    issued_at_unix_ms: u64,
    poller_id: Option<&str>,
    server_names: &[String],
) -> Vec<u8> {
    let mut payload =
        format!("{protocol}\n{daemon_id}\n{daemon_public_key}\n{issued_at_unix_ms}\n").into_bytes();
    if matches!(protocol, RELAY_CONTROL_PROTOCOL | RELAY_DISCONNECT_PROTOCOL) {
        let poller_id = poller_id.unwrap_or_default();
        payload.extend_from_slice(poller_id.len().to_string().as_bytes());
        payload.push(b'\n');
        payload.extend_from_slice(poller_id.as_bytes());
        payload.push(b'\n');
    }
    for name in server_names {
        payload.extend_from_slice(name.len().to_string().as_bytes());
        payload.push(b'\n');
        payload.extend_from_slice(name.as_bytes());
        payload.push(b'\n');
    }
    payload
}

fn canonical_poller_id(value: Option<&str>) -> Result<String, ApiError> {
    let value = value.unwrap_or_default().trim();
    if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request(
            "relay control v2 requires a 32-character poller id",
        ));
    }
    Ok(value.to_ascii_lowercase())
}

fn relay_name_proof_signing_payload(
    daemon_id: &str,
    daemon_public_key: &str,
    issued_at_unix_ms: u64,
    server_name: &str,
) -> Vec<u8> {
    format!(
        "{RELAY_NAME_PROOF_PROTOCOL}\n{daemon_id}\n{daemon_public_key}\n{issued_at_unix_ms}\n{}\n{server_name}\n",
        server_name.len(),
    )
    .into_bytes()
}

fn normalize_server_name(name: &str) -> Option<String> {
    let normalized = name.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = normalized.split('.').collect();
    if normalized.is_empty()
        || normalized.len() > 253
        || !normalized.is_ascii()
        || normalized.parse::<std::net::IpAddr>().is_ok()
        || labels.len() < 2
        || labels
            .last()
            .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_digit()))
        || labels.iter().any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return None;
    }
    let parsed = url::Url::parse(&format!("https://{normalized}")).ok()?;
    if parsed.host_str() != Some(normalized.as_str()) {
        return None;
    }
    Some(normalized)
}

fn canonical_server_names(names: &[String]) -> Result<Vec<String>, ApiError> {
    if names.len() > RELAY_MAX_SERVER_NAMES {
        return Err(ApiError::bad_request("too many relay server names"));
    }
    let mut normalized = names
        .iter()
        .map(|name| {
            normalize_server_name(name)
                .ok_or_else(|| ApiError::bad_request("invalid relay server name"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    normalized.sort();
    normalized.dedup();
    if normalized.len() != names.len() || normalized != names {
        return Err(ApiError::bad_request(
            "relay server names must be normalized, sorted, and unique",
        ));
    }
    if normalized.iter().any(|name| {
        name.split_once('.')
            .map(|(label, _)| is_derived_fleet_label(label))
            .unwrap_or(false)
    }) {
        return Err(ApiError::bad_request(
            "exact relay names cannot use the derived fleet-label form",
        ));
    }
    Ok(normalized)
}

fn verify_server_name_proofs(
    relay: &RelayState,
    daemon_id: &str,
    daemon_public_key: &str,
    issued_at_unix_ms: u64,
    server_names: &[String],
    proofs: &[RelayServerNameProof],
) -> Result<(), ApiError> {
    use rustls::client::danger::ServerCertVerifier as _;
    use rustls::pki_types::pem::PemObject as _;

    if proofs.len() != server_names.len() {
        return Err(ApiError::forbidden(
            "each exact relay name requires one certificate ownership proof",
        ));
    }
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        relay.name_proof_roots.clone(),
        Arc::new(rustls::crypto::ring::default_provider()),
    )
    .build()
    .map_err(|error| ApiError::internal(format!("build relay name verifier: {error}")))?;

    for (name, proof) in server_names.iter().zip(proofs) {
        if proof.server_name != *name {
            return Err(ApiError::forbidden(
                "relay certificate proof does not match its exact server name",
            ));
        }
        if proof.certificate_chain_pem.len() > RELAY_NAME_PROOF_CHAIN_MAX_BYTES {
            return Err(ApiError::forbidden(
                "relay certificate proof chain is too large",
            ));
        }
        let certs = rustls::pki_types::CertificateDer::pem_slice_iter(
            proof.certificate_chain_pem.as_bytes(),
        )
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ApiError::forbidden("relay certificate proof chain is invalid"))?;
        if certs.is_empty() || certs.len() > RELAY_NAME_PROOF_CHAIN_MAX_CERTS {
            return Err(ApiError::forbidden(
                "relay certificate proof chain has an invalid length",
            ));
        }
        let server_name = rustls::pki_types::ServerName::try_from(name.clone())
            .map_err(|_| ApiError::forbidden("relay certificate proof name is invalid"))?;
        verifier
            .verify_server_cert(
                &certs[0],
                &certs[1..],
                &server_name,
                &[],
                rustls::pki_types::UnixTime::now(),
            )
            .map_err(|_| {
                ApiError::forbidden(
                    "relay certificate proof is not valid for the exact server name",
                )
            })?;

        let (_, parsed) = x509_parser::parse_x509_certificate(certs[0].as_ref())
            .map_err(|_| ApiError::forbidden("relay certificate proof leaf is invalid"))?;
        let san = parsed
            .subject_alternative_name()
            .map_err(|_| ApiError::forbidden("relay certificate proof SAN is invalid"))?
            .ok_or_else(|| ApiError::forbidden("relay certificate proof has no DNS SAN"))?;
        let dns_names = san
            .value
            .general_names
            .iter()
            .filter_map(|entry| match entry {
                x509_parser::extensions::GeneralName::DNSName(value) => {
                    Some(value.trim().trim_end_matches('.').to_ascii_lowercase())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if dns_names.as_slice() != [name.as_str()] {
            return Err(ApiError::forbidden(
                "relay certificate proof must contain only the exact server-name SAN",
            ));
        }
        let signature = b64u_decode(proof.signature.trim())
            .map_err(|_| ApiError::forbidden("relay certificate proof signature is invalid"))?;
        let payload =
            relay_name_proof_signing_payload(daemon_id, daemon_public_key, issued_at_unix_ms, name);
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_ASN1,
            parsed.public_key().subject_public_key.data.as_ref(),
        )
        .verify(&payload, &signature)
        .map_err(|_| ApiError::forbidden("relay certificate ownership proof is invalid"))?;
    }
    Ok(())
}

fn is_derived_fleet_label(label: &str) -> bool {
    label.strip_prefix("d-").is_some_and(|digest| {
        digest.len() == 20 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn server_name_overlaps_zone(name: &str, zone: &str) -> bool {
    let zone = zone.trim().trim_end_matches('.').to_ascii_lowercase();
    name == zone
        || name
            .strip_suffix(zone.as_str())
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Require the relay to be enabled, then run the shared daemon-signed
/// verification (bearer gate, rate limit, protocol + freshness, key pin).
/// `protocol` is `(got, expected)`, mirroring `verified_daemon_request`.
async fn relay_request_daemon(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    rate_key: &str,
    protocol: (&str, &str),
    daemon_id: &str,
    daemon_public_key: &str,
    issued_at_unix_ms: u64,
) -> ApiResult<DaemonRecord> {
    if state.relay.is_none() {
        return Err(ApiError::not_found(
            "reachability relay is not enabled on this rendezvous",
        ));
    }
    verified_daemon_request(
        state,
        headers,
        (rate_key, 120, 60_000),
        protocol,
        daemon_id,
        daemon_public_key,
        issued_at_unix_ms,
    )
    .await
}

/// Daemon control-channel long-poll. Authenticated by the daemon identity key
/// (same signed/freshness discipline as `/api/dns/publish`). Registers the
/// daemon's tunnel presence, then parks until a dial-back nonce is available
/// or the poll times out.
pub(crate) async fn relay_next(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<RelayNextRequest>,
) -> ApiResult<Response> {
    let daemon_id = body.daemon_id.trim().to_string();
    let (poller_id, server_names, disconnect) = match body.protocol.as_str() {
        RELAY_CONTROL_PROTOCOL => (
            Some(canonical_poller_id(body.poller_id.as_deref())?),
            Some(canonical_server_names(&body.server_names)?),
            false,
        ),
        RELAY_DISCONNECT_PROTOCOL
            if body.server_names.is_empty() && body.server_name_proofs.is_empty() =>
        {
            (
                Some(canonical_poller_id(body.poller_id.as_deref())?),
                Some(Vec::new()),
                true,
            )
        }
        RELAY_DISCONNECT_PROTOCOL => {
            return Err(ApiError::bad_request(
                "relay disconnect cannot register server names or proofs",
            ));
        }
        RELAY_CONTROL_PROTOCOL_V1
            if body.poller_id.is_none()
                && body.server_names.is_empty()
                && body.server_name_proofs.is_empty() =>
        {
            (None, None, false)
        }
        RELAY_CONTROL_PROTOCOL_V1 => {
            return Err(ApiError::bad_request(
                "relay control v1 cannot register a poller id, server names, or proofs",
            ));
        }
        _ => {
            return Err(ApiError::bad_request("relay control protocol mismatch"));
        }
    };
    if let Some(zone) = state.dns_zone.as_ref().map(|zone| zone.origin_utf8()) {
        if server_names
            .iter()
            .flatten()
            .any(|name| server_name_overlaps_zone(name, &zone))
        {
            return Err(ApiError::bad_request(
                "exact relay names cannot overlap the service fleet zone",
            ));
        }
    }
    let daemon = relay_request_daemon(
        &state,
        &headers,
        "relay_next",
        (&body.protocol, &body.protocol),
        &daemon_id,
        &body.daemon_public_key,
        body.issued_at_unix_ms,
    )
    .await?;
    let payload = relay_control_signing_payload(
        &body.protocol,
        &daemon_id,
        &daemon.daemon_public_key,
        body.issued_at_unix_ms,
        poller_id.as_deref(),
        server_names.as_deref().unwrap_or_default(),
    );
    if !verify_ed25519_b64u(&daemon.daemon_public_key, &payload, body.signature.trim()) {
        return Err(ApiError::bad_request("relay control signature invalid"));
    }
    let relay = state
        .relay
        .as_ref()
        .expect("relay presence checked in relay_request_daemon")
        .clone();
    if !disconnect {
        if let Some(server_names) = server_names.as_deref() {
            verify_server_name_proofs(
                &relay,
                &daemon_id,
                &daemon.daemon_public_key,
                body.issued_at_unix_ms,
                server_names,
                &body.server_name_proofs,
            )?;
        }
    }
    let Some(label) = daemon_label(&daemon_id) else {
        return Err(ApiError::bad_request(
            "daemon id does not derive a fleet label",
        ));
    };
    if disconnect {
        relay.remove_tunnel(
            &label,
            poller_id
                .as_deref()
                .expect("disconnect requires a canonical poller id"),
            now_unix_ms(),
        );
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let Some(registration_notify) = relay.register_tunnel(
        &label,
        now_unix_ms(),
        poller_id.as_deref(),
        server_names.as_deref(),
    ) else {
        return Err(ApiError::conflict(
            "relay exact-name registration conflicts with live ownership or exceeds its poller bound",
        ));
    };

    let timeout = Duration::from_millis(
        body.timeout_ms
            .unwrap_or(RELAY_CONTROL_POLL_CAP_MS)
            .min(RELAY_CONTROL_POLL_CAP_MS),
    );
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let remaining = deadline.saturating_duration_since(now);
        match relay
            .pop_pending_or_wait(
                &label,
                poller_id.as_deref(),
                &registration_notify,
                remaining,
                || {
                    // Re-touch keeps the tunnel live across a full parked poll.
                    relay.refresh_registered_tunnel(
                        &label,
                        now_unix_ms(),
                        poller_id.as_deref(),
                        server_names.as_deref(),
                        &registration_notify,
                    )
                },
            )
            .await
        {
            PendingPoll::Dialback(dialback) => {
                return Ok(Json(json!({
                    "ok": true,
                    "dialback": {
                        "nonce": dialback.nonce,
                        "source_bucket": dialback.source_bucket,
                    },
                }))
                .into_response());
            }
            PendingPoll::Woken => {}
            PendingPoll::TimedOut => return Ok(StatusCode::NO_CONTENT.into_response()),
            PendingPoll::RegistrationRejected => {
                return Err(ApiError::conflict(
                    "relay exact-name registration conflicts with live ownership or exceeds its poller bound",
                ));
            }
        }
    }
}

// ── DNS relay-mode publish ──────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub(crate) struct DnsRelayRequest {
    protocol: String,
    daemon_id: String,
    daemon_public_key: String,
    issued_at_unix_ms: u64,
    signature: String,
    /// true = answer this daemon's fleet label with the relay's address;
    /// false = stop (the daemon reverts to direct address publishing).
    #[serde(default)]
    enable: bool,
}

fn dns_relay_signing_payload(
    daemon_id: &str,
    daemon_public_key: &str,
    issued_at_unix_ms: u64,
    enable: bool,
) -> String {
    let enable = if enable { "1" } else { "0" };
    format!(
        "{DNS_RELAY_PROTOCOL}\n{daemon_id}\n{daemon_public_key}\n{issued_at_unix_ms}\n{enable}\n"
    )
}

/// Daemon-signed relay-mode DNS publish: point the daemon's fleet label at the
/// relay's public address instead of the daemon's own addresses. Requires BOTH
/// the fleet DNS zone and the relay to be enabled (the former to serve the
/// record, the latter to supply the advertised address). The zone serves the
/// substituted address verbatim — the store/serve split is intact.
pub(crate) async fn dns_relay(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<DnsRelayRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let daemon_id = body.daemon_id.trim().to_string();
    if state.dns_zone.is_none() {
        return Err(ApiError::not_found(
            "fleet dns is not enabled on this rendezvous",
        ));
    }
    let daemon = relay_request_daemon(
        &state,
        &headers,
        "dns_relay",
        (&body.protocol, DNS_RELAY_PROTOCOL),
        &daemon_id,
        &body.daemon_public_key,
        body.issued_at_unix_ms,
    )
    .await?;
    let payload = dns_relay_signing_payload(
        &daemon_id,
        &daemon.daemon_public_key,
        body.issued_at_unix_ms,
        body.enable,
    );
    if !verify_ed25519_b64u(
        &daemon.daemon_public_key,
        payload.as_bytes(),
        body.signature.trim(),
    ) {
        return Err(ApiError::bad_request("dns relay signature invalid"));
    }
    let relay = state
        .relay
        .as_ref()
        .expect("relay presence checked in relay_request_daemon")
        .clone();
    let advertise: Vec<IpAddr> = relay.advertise_addrs().to_vec();
    if body.enable && advertise.is_empty() {
        return Err(ApiError::not_found(
            "this relay advertises no public address (set --relay-address)",
        ));
    }
    let zone = state.dns_zone.as_ref().expect("checked above").clone();
    let name = zone
        .daemon_fqdn(&daemon_id)
        .ok_or_else(|| ApiError::bad_request("daemon id does not derive a DNS label"))?;
    let addresses = if body.enable {
        advertise.clone()
    } else {
        Vec::new()
    };
    commit_dns_record_update(
        Arc::clone(&state),
        Arc::clone(&zone),
        DnsRecordMutation {
            daemon_id: daemon_id.clone(),
            addresses: addresses.clone(),
            via_relay: body.enable,
            issued_at_unix_ms: body.issued_at_unix_ms,
            request_fingerprint: dns_mutation_fingerprint(
                DNS_RELAY_PROTOCOL,
                if body.enable { "1" } else { "0" },
            ),
            audit: DnsRecordAudit {
                event: "dns_relay",
                user_id: daemon.owner_user_id,
                detail: json!({ "name": name, "enable": body.enable }),
            },
        },
    )
    .await?;
    Ok(Json(json!({
        "ok": true,
        "zone": zone.origin_utf8(),
        "name": name,
        "via_relay": body.enable,
        "addresses": addresses.iter().map(|ip| ip.to_string()).collect::<Vec<_>>(),
    })))
}

// ── Raw relay listener: browser TLS splice + daemon dial-back ───────────────

/// Bind the raw relay TCP socket and return the accept loop future. Binding is
/// eager so a misconfigured listener fails startup loudly, matching
/// `bind_fleet_dns`.
pub(crate) async fn bind_relay(
    state: Arc<AppState>,
    relay: Arc<RelayState>,
) -> Result<impl std::future::Future<Output = ()>, String> {
    let listener = TcpListener::bind(relay.listen)
        .await
        .map_err(|e| format!("bind relay listener {}: {e}", relay.listen))?;
    Ok(run_relay_accept_loop(state, relay, listener))
}

async fn run_relay_accept_loop(
    _state: Arc<AppState>,
    relay: Arc<RelayState>,
    listener: TcpListener,
) {
    // Periodic sweep of quiet tunnels alongside accepting.
    let sweep_relay = relay.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            sweep_relay.sweep(now_unix_ms());
        }
    });
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                // Transient accept errors: back off briefly and continue. The
                // relay is best-effort availability, so it never tears itself
                // down on an accept hiccup.
                eprintln!("[relay] accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        let Some(connection_guard) = relay.acquire_connection(peer.ip()) else {
            continue;
        };
        let relay = relay.clone();
        tokio::spawn(async move {
            handle_relay_connection(relay, stream, connection_guard).await;
        });
    }
}

async fn handle_relay_connection(
    relay: Arc<RelayState>,
    stream: TcpStream,
    connection_guard: ConnectionGuard,
) {
    // One peeked byte disambiguates a browser TLS ClientHello (0x16) from a
    // daemon dial-back hello (ASCII magic). `peek` leaves the bytes in the
    // kernel buffer so the browser path can forward the ClientHello verbatim.
    // The same absolute deadline covers this peek and the entire dial-back
    // hello, so a trickle cannot renew its budget byte by byte.
    let preamble_deadline = tokio::time::Instant::now() + RELAY_DIALBACK_TIMEOUT;
    let Some(first) = peek_first_byte_until(&stream, preamble_deadline).await else {
        return;
    };
    if first == 0x16 {
        handle_browser_connection(relay, stream, connection_guard).await;
    } else {
        handle_dialback_connection(relay, stream, connection_guard, preamble_deadline).await;
    }
}

async fn peek_first_byte_until(stream: &TcpStream, deadline: tokio::time::Instant) -> Option<u8> {
    let mut first = [0u8; 1];
    match tokio::time::timeout_at(deadline, stream.peek(&mut first)).await {
        Ok(Ok(1..)) => Some(first[0]),
        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => None,
    }
}

/// A browser TLS connection: peek the ClientHello for its SNI (no
/// termination), route to the matching active tunnel, and splice.
async fn handle_browser_connection(
    relay: Arc<RelayState>,
    stream: TcpStream,
    connection_guard: ConnectionGuard,
) {
    let sni = match peek_sni(&stream).await {
        Some(sni) => sni,
        None => return, // fragmented-forever, oversized, non-TLS, or no-SNI: refuse
    };
    let now = now_unix_ms();
    let Some(route) = relay.resolve_tunnel(&sni, now) else {
        return; // no unique active tunnel for this exact or fleet-label name
    };
    let Some(_splice_guard) = relay.acquire_tunnel_splice(route.label()) else {
        return; // per-tunnel cap
    };

    // Mint a single-use nonce, register the browser waiter, and ask the daemon
    // to dial back.
    let nonce = random_b64u(32);
    let (tx, rx) = oneshot::channel::<(TcpStream, ConnectionGuard)>();
    {
        let mut pending = relay
            .pending_dialbacks
            .lock()
            .expect("relay dialbacks poisoned");
        pending.insert(nonce.clone(), tx);
    }
    if !relay.enqueue_dialback(&route, nonce.clone(), connection_guard.ip, now) {
        relay.cancel_queued_dialback(&route, &nonce);
        return;
    }

    let (data_stream, _dialback_guard) =
        match tokio::time::timeout(RELAY_DIALBACK_TIMEOUT, rx).await {
            Ok(Ok(data_stream)) => data_stream,
            _ => {
                // Timed out or the waiter was dropped: reclaim both the
                // browser waiter and its bounded per-route queue slot.
                relay.cancel_queued_dialback(&route, &nonce);
                return;
            }
        };
    // Pure ciphertext splice: the browser's TLS records flow to the daemon,
    // whose fleet certificate completes the handshake. This service never sees
    // plaintext.
    splice(
        stream,
        data_stream,
        RELAY_SPLICE_MAX_BYTES,
        RELAY_SPLICE_IDLE,
    )
    .await;
}

/// A daemon dial-back data connection: read `ITRLY1 <nonce>\n`, hand this
/// stream to the waiting browser splicer.
async fn handle_dialback_connection(
    relay: Arc<RelayState>,
    mut stream: TcpStream,
    connection_guard: ConnectionGuard,
    preamble_deadline: tokio::time::Instant,
) {
    let Some(nonce) = read_dialback_nonce_until(&mut stream, preamble_deadline).await else {
        return;
    };
    let sender = relay
        .pending_dialbacks
        .lock()
        .expect("relay dialbacks poisoned")
        .remove(&nonce);
    let Some(sender) = sender else {
        return; // unknown / expired / already-claimed nonce
    };
    // The browser splicer owns the splice; hand off this (post-hello) stream.
    let _ = sender.send((stream, connection_guard));
}

/// Test helper that starts a fresh overall dial-back hello deadline. The
/// production demultiplexer passes its accept-time preamble deadline to
/// `read_dialback_nonce_until` so the initial peek and every byte share one
/// budget.
#[cfg(test)]
async fn read_dialback_nonce<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    read_dialback_nonce_until(
        stream,
        tokio::time::Instant::now() + DIALBACK_HELLO_DEADLINE,
    )
    .await
}

async fn read_dialback_nonce_until<S: AsyncRead + Unpin>(
    stream: &mut S,
    deadline: tokio::time::Instant,
) -> Option<String> {
    let mut buf = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        match tokio::time::timeout_at(deadline, stream.read(&mut byte)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
            Ok(Ok(_)) => {}
        }
        if byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
        if buf.len() > DIALBACK_HELLO_MAX_BYTES {
            return None;
        }
    }
    let line = std::str::from_utf8(&buf).ok()?;
    let mut parts = line.trim().splitn(2, ' ');
    if parts.next()? != DIALBACK_MAGIC {
        return None;
    }
    let nonce = parts.next()?.trim();
    if nonce.is_empty() || nonce.len() > 64 {
        return None;
    }
    Some(nonce.to_string())
}

/// Interval between re-peeks while waiting for a fragmented ClientHello to
/// complete. `peek` does not consume, so the buffered bytes keep the socket
/// readable — polling on a fixed interval (rather than on readability) is what
/// keeps a stalled partial ClientHello from spinning the CPU.
const RELAY_CLIENT_HELLO_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Peek a complete ClientHello (up to a cap / timeout) and return its SNI.
/// Handles fragmented ClientHellos by re-peeking as more bytes arrive.
async fn peek_sni(stream: &TcpStream) -> Option<String> {
    let deadline = tokio::time::Instant::now() + RELAY_CLIENT_HELLO_TIMEOUT;
    let mut buf = vec![0u8; RELAY_CLIENT_HELLO_PEEK_CAP];
    loop {
        // `peek` always returns from byte zero, so a later peek with more
        // arrived bytes re-parses the growing prefix.
        let n = match stream.peek(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => n,
        };
        match parse_client_hello_sni(&buf[..n]) {
            SniPeek::Sni(name) => return Some(name),
            SniPeek::NoSni | SniPeek::NotTls => return None,
            SniPeek::NeedMore => {
                if n >= buf.len() {
                    return None; // ClientHello larger than the peek cap: refuse
                }
                if tokio::time::Instant::now() >= deadline {
                    return None;
                }
                // Poll on a fixed interval: peeked bytes stay buffered, so
                // waiting on readability would busy-loop until the deadline.
                tokio::time::sleep(RELAY_CLIENT_HELLO_POLL_INTERVAL).await;
            }
        }
    }
}

/// Bidirectional byte splice with a per-direction byte cap and idle teardown.
async fn splice(browser: TcpStream, daemon: TcpStream, max_bytes: u64, idle: Duration) {
    intendant_core::net::splice_bidirectional_bounded(browser, daemon, max_bytes, idle).await;
}
