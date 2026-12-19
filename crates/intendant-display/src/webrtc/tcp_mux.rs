//! ICE-TCP multiplexing: the shared TCP peer registry (ufrag -> per-peer
//! connection channel), the federation TCP relay registry (ufrag -> outbound
//! peer address), ufrag/SDP manipulation helpers, RFC 4571 framing, and the
//! minimal STUN USERNAME parser the registries route on.

use super::*;
use tokio::io::AsyncReadExt;

// ---------------------------------------------------------------------------
// TCP peer registry (ufrag → per-peer connection channel)
// ---------------------------------------------------------------------------
//
// `TcpPeerRegistry` is a pure demux registry with no listener of its own.
// One instance is created at web_gateway startup and shared across all
// display sessions. The web_gateway's accept loop (which already peeks
// every incoming TCP connection for HTTP vs. WebSocket) grows a third
// branch: if the first bytes look like an RFC 4571-framed STUN binding
// request, read one full frame, then call `route_accepted` to hand the
// connection to the matching peer. HTTP-on-the-same-port works untouched
// because the peek is non-destructive and STUN traffic is
// byte-distinguishable from HTTP methods (no printable ASCII at offset 0)
// and TLS handshakes (no 0x16 at offset 0).

/// Shared peer registry: ufrag → handoff channel. Peers register at
/// construction time; `route_accepted` looks up the matching peer for an
/// incoming TCP connection.
pub struct TcpPeerRegistry {
    registry: std::sync::Mutex<HashMap<String, mpsc::Sender<AcceptedTcpConnection>>>,
}

/// A TCP connection that has been matched to a peer by its first STUN frame.
/// Carries the first frame (which the peer still needs to process) alongside
/// the stream so the peer can read subsequent frames and write outbound
/// transmits.
pub struct AcceptedTcpConnection {
    pub remote_addr: SocketAddr,
    pub local_addr: SocketAddr,
    /// The first frame we already read off the wire (needed for STUN ufrag
    /// matching). The peer's driver must feed this to the sans-I/O RTC core.
    pub first_frame: Vec<u8>,
    pub stream: TcpStream,
}

impl TcpPeerRegistry {
    /// Create an empty registry. Share the returned `Arc` across every
    /// caller that needs to register a peer or route a connection.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            registry: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Register a peer's local ufrag and return the receiver side of the
    /// per-peer connection channel. Drop the returned `PeerRegistration` to
    /// unregister on peer close.
    pub fn register(
        self: &Arc<Self>,
        local_ufrag: String,
    ) -> (PeerRegistration, mpsc::Receiver<AcceptedTcpConnection>) {
        let (tx, rx) = mpsc::channel::<AcceptedTcpConnection>(8);
        self.registry
            .lock()
            .unwrap()
            .insert(local_ufrag.clone(), tx);
        (
            PeerRegistration {
                registry: Arc::clone(self),
                local_ufrag,
            },
            rx,
        )
    }

    /// Route an already-accepted TCP connection plus its peeked first RFC
    /// 4571 frame to the peer whose local ufrag matches the STUN USERNAME
    /// in that frame. Called by the web_gateway's accept loop when it
    /// detects STUN-framed traffic on the HTTP port.
    pub async fn route_accepted(
        self: &Arc<Self>,
        stream: TcpStream,
        first_frame: Vec<u8>,
        remote_addr: SocketAddr,
    ) -> Result<(), String> {
        let local_addr = stream
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;

        let username = parse_stun_username(&first_frame)
            .ok_or_else(|| "first frame is not a STUN binding request with USERNAME".to_string())?;

        // Per RFC 8445 §7.2.2, the STUN USERNAME attribute for an ICE
        // connectivity check sent from A to B is formatted as
        // `<B_ufrag>:<A_ufrag>` — target peer's ufrag first, sender's
        // ufrag second. When a browser → server request arrives at the
        // server, the FIRST segment is the server's ufrag (us, the
        // demux key) and the second is the browser's ufrag (which we
        // don't care about here). Getting this backwards makes every
        // incoming TCP connection fail routing lookup.
        let local_ufrag = username
            .split_once(':')
            .map(|(target, _sender)| target.to_string())
            .ok_or_else(|| format!("bad USERNAME format: {username:?}"))?;

        let tx = {
            let guard = self.registry.lock().unwrap();
            guard.get(&local_ufrag).cloned()
        };
        let Some(tx) = tx else {
            return Err(format!("no peer registered for ufrag {local_ufrag:?}"));
        };

        let accepted = AcceptedTcpConnection {
            remote_addr,
            local_addr,
            first_frame,
            stream,
        };
        tx.send(accepted).await.map_err(|_| {
            "peer channel closed before we could hand over the connection".to_string()
        })?;
        Ok(())
    }
}

/// RAII guard that unregisters a peer's ufrag from the registry on drop.
pub struct PeerRegistration {
    registry: Arc<TcpPeerRegistry>,
    local_ufrag: String,
}

impl Drop for PeerRegistration {
    fn drop(&mut self) {
        self.registry
            .registry
            .lock()
            .unwrap()
            .remove(&self.local_ufrag);
    }
}

impl TcpPeerRegistry {
    /// Return `true` if a peer with this ufrag is currently registered.
    /// Non-consuming — used by the gateway's accept loop to decide
    /// between local dispatch (this registry) and relay dispatch
    /// ([`TcpRelayRegistry`]). Separate from `route_accepted` because
    /// that call takes the stream by value, and we need to commit to
    /// one registry before handing over.
    pub fn contains_ufrag(&self, ufrag: &str) -> bool {
        self.registry.lock().unwrap().contains_key(ufrag)
    }
}

// ---------------------------------------------------------------------------
// TCP relay registry (ufrag → outbound peer address)
// ---------------------------------------------------------------------------
//
// Slice 3b: the federation-level equivalent of `TcpPeerRegistry`. Each
// entry maps a REMOTE peer's ICE ufrag to an outbound `SocketAddr`
// pointing at that peer's HTTP listener. When the gateway's accept
// loop sees an incoming STUN-framed TCP connection whose ufrag is
// here (and not in the local `TcpPeerRegistry`), the primary opens a
// fresh TCP connection to the outbound address, re-frames the peeked
// first frame, writes it, then bidirectionally shuttles bytes between
// the browser's stream and the peer's stream.
//
// The entries get populated by the `OutboundEvent::PeerEventForwarded`
// translator when it sees a federated `WebRtcSignal::Answer` flowing
// back from a peer to the browser: the translator parses the Answer's
// SDP for the peer's ICE ufrag, resolves the peer's
// `browser_tcp_via_url` / `ws_url` to a SocketAddr, and registers
// (ufrag → SocketAddr) here.
//
// When the browser's `RTCPeerConnection` tries the primary-relay TCP
// candidate (injected into the Answer SDP by the same translator
// alongside the peer's direct candidate), the connection lands on the
// primary's HTTP listener with the peer's ufrag in its first STUN
// USERNAME. `TcpPeerRegistry::contains_ufrag` returns false (no local
// match), `TcpRelayRegistry::contains_ufrag` returns true, the accept
// loop dispatches to the relay path.

/// Lifetime bounds for federation relay registrations and splices.
///
/// A relay entry only needs to be live from the moment a peer's Answer
/// is forwarded until the browser's ICE finishes forming the TCP
/// candidate pair (seconds, occasionally re-formed on an ICE restart).
/// Once the byte splice is running it no longer consults the registry,
/// so entries past their useful window are stale weight. Expiring them
/// closes the exposure where a registration that never expires lets any
/// host that can reach the gateway port drive the relay indefinitely.
const RELAY_ENTRY_TTL: Duration = Duration::from_secs(30 * 60);
/// Ceiling on concurrently live relay registrations. Bounds how many
/// entries a misbehaving or compromised peer can accumulate; expired
/// entries are pruned first, and a table full of live entries refuses
/// new *distinct* ufrags (a re-registration of an existing ufrag always
/// succeeds — it just refreshes the session's own entry).
const MAX_RELAY_ENTRIES: usize = 256;
/// Max concurrent relayed TCP connections per registered ufrag. One
/// healthy session forms a single TCP candidate pair; a small allowance
/// covers ICE restarts and retries. Caps the open-relay blast radius of
/// a single registration.
const MAX_RELAY_CONNS_PER_UFRAG: usize = 8;
/// Idle cutoff for a relayed splice: no bytes in EITHER direction for
/// this long tears it down. Media relay is asymmetric (mostly
/// peer→browser), so idleness is measured across both directions
/// together, never per-direction.
const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Absolute lifetime cap for a single relayed splice, regardless of
/// activity — a backstop against a splice pinned open forever.
const RELAY_MAX_LIFETIME: Duration = Duration::from_secs(4 * 60 * 60);

/// A live relay registration: where to dial, which signaling session it
/// belongs to, and when it was (re-)registered (for TTL expiry).
struct RelayEntry {
    outbound: SocketAddr,
    /// The signaling session this registration belongs to. A relay
    /// entry only exists for a genuine, session-scoped Answer — the
    /// registrar refuses to key an entry that carries no session id,
    /// and [`TcpRelayRegistry::unregister_session`] tears the session's
    /// entries down on Close.
    session_id: String,
    registered_at: Instant,
}

/// Registry of `ufrag → outbound peer address` entries for federation-
/// level TCP relay. See the module-level comment above for flow.
pub struct TcpRelayRegistry {
    registry: std::sync::Mutex<HashMap<String, RelayEntry>>,
    /// Per-ufrag count of in-flight relayed connections, so the splice
    /// path can enforce [`MAX_RELAY_CONNS_PER_UFRAG`]. Decremented via
    /// [`RelayConnGuard`] when a splice ends.
    active: std::sync::Mutex<HashMap<String, usize>>,
}

/// Drop expired entries in place. Cheap `retain` — the map is bounded
/// by [`MAX_RELAY_ENTRIES`], so this stays O(entries) on the register /
/// lookup paths that call it.
fn prune_expired_entries(registry: &mut HashMap<String, RelayEntry>, now: Instant) {
    registry.retain(|_, entry| now.duration_since(entry.registered_at) < RELAY_ENTRY_TTL);
}

impl TcpRelayRegistry {
    /// Create an empty registry. Share the returned `Arc` across every
    /// caller that needs to register relay targets or route incoming
    /// TCP connections.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            registry: std::sync::Mutex::new(HashMap::new()),
            active: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Associate a remote peer's ICE ufrag with the outbound
    /// [`SocketAddr`] the primary will dial for that peer's signaled
    /// session. Re-registering the same ufrag refreshes the entry
    /// (address, session, and TTL) — the peer-reconnect / ICE-restart
    /// case. A new ufrag is refused once the table is full of unexpired
    /// entries, so a peer cannot grow the registry without bound.
    pub fn register(&self, ufrag: String, outbound: SocketAddr, session_id: String) {
        let now = Instant::now();
        let mut registry = self.registry.lock().unwrap();
        prune_expired_entries(&mut registry, now);
        if !registry.contains_key(&ufrag) && registry.len() >= MAX_RELAY_ENTRIES {
            return;
        }
        registry.insert(
            ufrag,
            RelayEntry {
                outbound,
                session_id,
                registered_at: now,
            },
        );
    }

    /// Remove a ufrag entry. Called when the corresponding federated
    /// WebRTC session closes (browser-initiated close, peer teardown,
    /// transport disconnect). Missing entries are silently ignored
    /// — idempotent cleanup.
    pub fn unregister(&self, ufrag: &str) {
        self.registry.lock().unwrap().remove(ufrag);
    }

    /// Remove every entry registered under `session_id` — the prompt
    /// cleanup path for a signaled session's teardown (Close). The TTL
    /// remains the guaranteed lifecycle bound when no Close arrives.
    pub fn unregister_session(&self, session_id: &str) {
        self.registry
            .lock()
            .unwrap()
            .retain(|_, entry| entry.session_id != session_id);
    }

    /// Look up the outbound address for a ufrag, skipping (and pruning)
    /// entries past their TTL. Returns `None` when no live relay entry
    /// exists (typical case for ufrags belonging to locally-hosted
    /// WebRTC peers handled by `TcpPeerRegistry`).
    pub fn lookup(&self, ufrag: &str) -> Option<SocketAddr> {
        let now = Instant::now();
        let mut registry = self.registry.lock().unwrap();
        prune_expired_entries(&mut registry, now);
        registry.get(ufrag).map(|entry| entry.outbound)
    }

    /// Return `true` if a live (unexpired) entry exists for this ufrag.
    /// Non-consuming — used by the gateway's accept loop to dispatch
    /// between local and relay paths.
    pub fn contains_ufrag(&self, ufrag: &str) -> bool {
        let now = Instant::now();
        let mut registry = self.registry.lock().unwrap();
        prune_expired_entries(&mut registry, now);
        registry.contains_key(ufrag)
    }

    /// Route an already-accepted STUN-framed TCP connection through
    /// the relay: dial the peer, re-frame and write the peeked first
    /// frame, then spawn a bounded bidirectional byte-forwarding task
    /// for the remainder. Returns an error if the lookup misses, the
    /// per-ufrag connection cap is reached, or the outbound connect
    /// fails — caller closes the stream in that case.
    ///
    /// `first_frame` is the RFC 4571 payload (without the 2-byte length
    /// prefix) that the gateway already consumed from the stream; we
    /// re-wrap it before writing to the peer so the peer's own accept
    /// loop sees the same framed STUN bytes it would have seen from a
    /// direct browser connection.
    pub async fn route_accepted(
        self: &Arc<Self>,
        stream: TcpStream,
        first_frame: Vec<u8>,
    ) -> Result<(), String> {
        let username = parse_stun_username(&first_frame)
            .ok_or_else(|| "first frame is not a STUN binding request with USERNAME".to_string())?;
        // Target ufrag is the first half of `target:sender`, same as
        // TcpPeerRegistry's dispatch — RFC 8445 §7.2.2.
        let local_ufrag = username
            .split_once(':')
            .map(|(target, _sender)| target.to_string())
            .ok_or_else(|| format!("bad USERNAME format: {username:?}"))?;

        let outbound_addr = self
            .lookup(&local_ufrag)
            .ok_or_else(|| format!("no relay registered for ufrag {local_ufrag:?}"))?;

        // Cap concurrent splices per ufrag before dialing anything: a
        // single healthy session forms one candidate pair, so a peer's
        // registration can only ever fan out to a bounded number of
        // open relay connections. The guard decrements on splice end.
        let guard = RelayConnGuard::acquire(self, &local_ufrag)
            .ok_or_else(|| format!("relay connection cap reached for ufrag {local_ufrag:?}"))?;

        // Dial the peer. If this fails, the browser's ICE will see
        // the TCP pair as unformable and (usually) fall back to UDP
        // or time out — no retry at this layer.
        let mut outbound = TcpStream::connect(outbound_addr)
            .await
            .map_err(|e| format!("dial {outbound_addr}: {e}"))?;

        // Re-frame the peeked first frame and write it to the peer so
        // the peer's accept loop sees the same RFC 4571-framed STUN
        // bytes the browser originally sent.
        write_rfc4571_frame(&mut outbound, &first_frame)
            .await
            .map_err(|e| format!("write first frame to {outbound_addr}: {e}"))?;

        // Shuttle bytes both ways under an idle timeout and an absolute
        // lifetime cap — an unauthenticated splice never lives longer
        // than a real ICE-TCP session needs it to.
        tokio::spawn(async move {
            let _guard = guard;
            relay_splice(stream, outbound).await;
        });
        Ok(())
    }
}

#[cfg(test)]
impl TcpRelayRegistry {
    /// Plant an entry with an explicit age, bypassing capacity/prune, so
    /// TTL expiry can be exercised without a real clock.
    fn register_with_age(&self, ufrag: String, outbound: SocketAddr, age: Duration) {
        let registered_at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        self.registry.lock().unwrap().insert(
            ufrag,
            RelayEntry {
                outbound,
                session_id: "test".into(),
                registered_at,
            },
        );
    }
}

/// RAII counter guard for [`TcpRelayRegistry::active`]: increments a
/// ufrag's in-flight relay count on acquire, decrements on drop.
struct RelayConnGuard {
    registry: Arc<TcpRelayRegistry>,
    ufrag: String,
}

impl RelayConnGuard {
    /// Acquire a slot for `ufrag`, or `None` if it is already at
    /// [`MAX_RELAY_CONNS_PER_UFRAG`] in-flight connections.
    fn acquire(registry: &Arc<TcpRelayRegistry>, ufrag: &str) -> Option<Self> {
        let mut active = registry.active.lock().unwrap();
        let count = active.entry(ufrag.to_string()).or_insert(0);
        if *count >= MAX_RELAY_CONNS_PER_UFRAG {
            return None;
        }
        *count += 1;
        Some(Self {
            registry: Arc::clone(registry),
            ufrag: ufrag.to_string(),
        })
    }
}

impl Drop for RelayConnGuard {
    fn drop(&mut self) {
        let mut active = self.registry.active.lock().unwrap();
        if let Some(count) = active.get_mut(&self.ufrag) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                active.remove(&self.ufrag);
            }
        }
    }
}

/// Copy one direction of a relay splice, recording activity so the
/// bidirectional idle watchdog can see it. `last_activity_ms` holds the
/// elapsed-milliseconds (relative to `start`) of the most recent byte
/// moved in EITHER direction.
async fn relay_copy_direction<R, W>(
    mut reader: R,
    mut writer: W,
    last_activity_ms: &AtomicU64,
    start: Instant,
) where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        last_activity_ms.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        if writer.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

/// Bidirectionally shuttle bytes between the browser stream and the
/// dialed peer stream until either side closes, the connection goes idle
/// for [`RELAY_IDLE_TIMEOUT`], or it reaches [`RELAY_MAX_LIFETIME`].
/// Dropping the streams on return closes both sockets, unblocking the
/// other direction.
async fn relay_splice(mut browser: TcpStream, mut peer: TcpStream) {
    let start = Instant::now();
    let last_activity_ms = AtomicU64::new(0);
    let (browser_read, browser_write) = browser.split();
    let (peer_read, peer_write) = peer.split();
    let browser_to_peer = relay_copy_direction(browser_read, peer_write, &last_activity_ms, start);
    let peer_to_browser = relay_copy_direction(peer_read, browser_write, &last_activity_ms, start);
    let lifetime = tokio::time::sleep(RELAY_MAX_LIFETIME);
    tokio::pin!(browser_to_peer, peer_to_browser, lifetime);
    let idle_ms = RELAY_IDLE_TIMEOUT.as_millis() as u64;
    loop {
        let idle_tick = tokio::time::sleep(RELAY_IDLE_TIMEOUT);
        tokio::pin!(idle_tick);
        tokio::select! {
            _ = &mut browser_to_peer => break,
            _ = &mut peer_to_browser => break,
            _ = &mut lifetime => break,
            _ = &mut idle_tick => {
                let elapsed = start.elapsed().as_millis() as u64;
                if elapsed.saturating_sub(last_activity_ms.load(Ordering::Relaxed)) >= idle_ms {
                    break;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public helpers for ufrag / SDP manipulation (slice 3b)
// ---------------------------------------------------------------------------

/// Parse the ICE `ufrag` out of an SDP Answer. Looks for the first
/// session-level or media-level `a=ice-ufrag:<value>` attribute and
/// returns the value. Returns `None` if no such attribute is present,
/// which is a malformed SDP per RFC 5245 — callers treat it as
/// "this Answer isn't relay-able, skip the rewrite."
///
/// Exposed publicly so the gateway's federated-answer translator in
/// `web_gateway/peer_requests.rs` can extract the ufrag from an incoming
/// `WebRtcSignal::Answer` and register it in [`TcpRelayRegistry`] keyed to
/// the outbound peer address.
pub fn parse_sdp_ice_ufrag(sdp: &str) -> Option<String> {
    for line in sdp.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("a=ice-ufrag:") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Parse just the STUN USERNAME attribute's ufrag out of an RFC 4571
/// frame payload. Wrapper around `parse_stun_username` + the
/// `target:sender` split used by ICE. Returns the TARGET ufrag (the
/// first half) — the one keyed in the ufrag registries.
///
/// Returns `None` when the frame isn't a STUN binding request, lacks
/// a USERNAME attribute, or the username isn't in the expected
/// `target:sender` format.
pub fn parse_first_frame_ufrag(first_frame: &[u8]) -> Option<String> {
    let username = parse_stun_username(first_frame)?;
    username
        .split_once(':')
        .map(|(target, _sender)| target.to_string())
}

/// Inject an additional ICE-TCP host candidate into an SDP Answer,
/// pointing at the primary daemon's own address so the browser has a
/// relay-path candidate alongside the peer's direct candidate.
///
/// The injected line is placed immediately after the first existing
/// `a=candidate:` line (or, if there are no candidate lines, at the
/// end of the first media section). `foundation` is deliberately
/// distinct from normal local candidate values to avoid collision; `priority`
/// is set lower than a typical host-TCP-passive candidate so ICE
/// prefers the peer's direct candidate when reachable and only falls
/// back to the relay when direct fails.
///
/// IPv6 addresses are emitted in canonical form; IPv4 addresses as
/// dotted-quad. `component_id` is always 1
/// (RTP; same-stream RTCP multiplexed per `a=rtcp-mux`).
///
/// Returns the modified SDP as a new `String`. Pure function — never
/// mutates the input.
pub fn inject_relay_tcp_candidate(sdp: &str, primary_addr: SocketAddr) -> String {
    // Priority formula per RFC 5245 §4.1.2.1:
    //   priority = (2^24)*type_pref + (2^8)*local_pref + (256 - component_id)
    //
    // type_pref for host is 126; we use 100 so the relay candidate's
    // priority is strictly below a typical peer-direct host TCP
    // candidate (host candidates normally use type_pref 126). local_pref
    // is 0 (single interface) since the distinction doesn't help here.
    //
    // Result: priority = (2^24)*100 + 0 + 255 = 1_677_721_855.
    let type_pref: u32 = 100;
    let local_pref: u32 = 0;
    let component_id: u32 = 1;
    let priority =
        (1u32 << 24).saturating_mul(type_pref) + (1u32 << 8) * local_pref + (256 - component_id);
    let ip = match primary_addr.ip() {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => v6.to_string(),
    };
    let port = primary_addr.port();
    // Foundation 9001 is arbitrary; picked to not collide with common
    // typical sequential foundations (1, 2, ...). Same foundation for
    // every injected candidate is fine per RFC 5245 since foundations
    // only need to be unique-per-stream within a single side's set.
    let candidate_line = format!(
        "a=candidate:9001 {component_id} tcp {priority} {ip} {port} typ host tcptype passive generation 0"
    );

    // Walk the SDP line by line. Insert the new candidate immediately
    // after the first existing `a=candidate:` line (keeps the candidate
    // block contiguous, which matches how SDP is conventionally laid
    // out). If there are no existing candidate lines, append at the
    // end. Preserve line endings as they were (CRLF or LF).
    let newline = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut inserted = false;
    let mut out = String::with_capacity(sdp.len() + candidate_line.len() + 2);
    for line in sdp.split_inclusive('\n') {
        out.push_str(line);
        if !inserted
            && line
                .trim_end_matches(['\r', '\n'])
                .starts_with("a=candidate:")
        {
            out.push_str(&candidate_line);
            out.push_str(newline);
            inserted = true;
        }
    }
    if !inserted {
        // No existing candidates — append at end, making sure we've
        // got a newline separator first.
        if !out.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&candidate_line);
        out.push_str(newline);
    }
    out
}

// ---------------------------------------------------------------------------
// RFC 4571 framing
// ---------------------------------------------------------------------------

/// Read one RFC 4571 framed payload from a `tokio::io::AsyncRead`:
/// 2-byte big-endian length header followed by `length` bytes of payload.
///
/// Generic over the read source so we can reuse it for a `TcpStream`
/// (during dispatcher probe) and an `OwnedReadHalf` (inside the per-peer
/// reader task after `into_split`).
pub async fn read_rfc4571_frame<R>(r: &mut R) -> std::io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut len_buf = [0u8; 2];
    r.read_exact(&mut len_buf).await?;
    let len = u16::from_be_bytes(len_buf) as usize;
    if len == 0 || len > TCP_MAX_FRAME_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("RFC 4571 frame length {len} out of bounds"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Public wrapper around `read_rfc4571_frame` for the web gateway's
/// ICE-TCP detection path. The gateway peeks the first bytes to decide
/// between HTTP/WS/ICE-TCP, and when it picks ICE-TCP it needs to consume
/// that first frame from the stream before handing ownership to the
/// `TcpPeerRegistry`. We don't want to re-export the generic helper
/// cross-module, so this is a concrete version for `TcpStream`.
pub async fn read_rfc4571_frame_pub(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    read_rfc4571_frame(stream).await
}

/// Write one RFC 4571 framed payload: prepend a 2-byte BE length header,
/// then the payload bytes.
///
/// Header + payload are coalesced into a single `write_all`: the write
/// halves this feeds are unbuffered, so two writes meant two syscalls
/// (and potentially two TCP segments) per RTP packet — ~600 syscalls/s
/// per connection at typical media rates. One small copy beats that.
pub async fn write_rfc4571_frame<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    payload: &[u8],
) -> std::io::Result<()> {
    if payload.len() > TCP_MAX_FRAME_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("RFC 4571 frame too large: {}", payload.len()),
        ));
    }
    let len = payload.len() as u16;
    let mut framed = Vec::with_capacity(2 + payload.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(payload);
    w.write_all(&framed).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal STUN parser (USERNAME attribute only)
// ---------------------------------------------------------------------------

/// Parse just enough of a STUN message (RFC 5389) to extract the USERNAME
/// attribute value (type 0x0006). Returns `None` for non-STUN or malformed
/// input, or STUN messages without a USERNAME attribute.
pub(crate) fn parse_stun_username(bytes: &[u8]) -> Option<String> {
    // Header: 20 bytes
    //   type (2) | length (2) | magic cookie (4) | transaction id (12)
    if bytes.len() < 20 {
        return None;
    }
    // Magic cookie must be 0x2112A442 per RFC 5389.
    if bytes[4..8] != [0x21, 0x12, 0xA4, 0x42] {
        return None;
    }
    let msg_length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
    let attrs_end = 20usize.checked_add(msg_length)?;
    if bytes.len() < attrs_end {
        return None;
    }

    let mut offset = 20usize;
    while offset + 4 <= attrs_end {
        let attr_type = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        let attr_length = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]) as usize;
        let value_start = offset + 4;
        let value_end = value_start.checked_add(attr_length)?;
        if value_end > attrs_end {
            return None;
        }
        if attr_type == 0x0006 {
            // USERNAME — UTF-8 string per RFC 5389 §15.3.
            return std::str::from_utf8(&bytes[value_start..value_end])
                .ok()
                .map(String::from);
        }
        // Advance past value, padded to a 4-byte boundary.
        let pad = (4 - (attr_length % 4)) % 4;
        offset = value_end + pad;
    }
    None
}
