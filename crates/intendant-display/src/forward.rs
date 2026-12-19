//! Legacy helper vocabulary for display forwarding.
//!
//! Runtime forwarding lives in [`crate::webrtc::WebRtcPeer`]: each peer
//! driver subscribes to the shared encoder pool, requests keyframes from that
//! pool on PLI/FIR, checks each frame's payload spec against the negotiated
//! sender codec, and writes RTP through its own `RTCPeerConnection`.
//!
//! This module keeps the pieces that are still shared by that path:
//! [`LayerSelector`] for the active RID, [`ForwarderError`] for offer/payload
//! mismatch vocabulary, [`codec_preferences_from_offer`] for exact codec
//! gating, and [`inject_recv_simulcast_into_video_offer`] for the SDP helper
//! mirrored by the browser.

use crate::encode::pool::{CodecKind, PeerCodecPreferences, SimulcastRid};
use std::fmt;
use tokio::sync::RwLock;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Forwarder-layer errors. These are in-process errors; wire-layer
/// WebRTC errors stay in [`crate::webrtc`].
#[derive(Debug)]
#[allow(dead_code)]
pub enum ForwarderError {
    /// Peer advertised codecs but the pool returned no subscriptions —
    /// the peer's codec set doesn't overlap with any encoder the pool
    /// is producing (or willing to spawn). Surfaces to the WebRTC
    /// handler as "offer rejected: no compatible codec."
    NoCompatibleCodec,
    /// PT translation between encoder PT and peer-negotiated PT
    /// returned `None` — the encoder's payload type doesn't have a
    /// peer-negotiated equivalent. Should be impossible if the pool
    /// subscription set matches the peer's negotiated codec set, so
    /// this represents a bug: fail loud.
    PayloadTypeTranslationFailed { codec: CodecKind, rid: SimulcastRid },
    /// Subscriber channel lagged past recovery. WebRTC's NACK + PLI
    /// feedback handles transient losses, so the forwarder recovers
    /// naturally; this variant exists for logging / metrics not for
    /// failure semantics.
    SubscriptionLagged {
        codec: CodecKind,
        rid: SimulcastRid,
        skipped: u64,
    },
}

impl fmt::Display for ForwarderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCompatibleCodec => {
                write!(f, "peer's codec set does not overlap with pool output")
            }
            Self::PayloadTypeTranslationFailed { codec, rid } => write!(
                f,
                "PT translation returned None for {}:{} (pool/peer codec set mismatch)",
                codec, rid
            ),
            Self::SubscriptionLagged {
                codec,
                rid,
                skipped,
            } => write!(
                f,
                "forwarder skipped {} frames on {}:{} (slow subscriber, self-healing via NACK/PLI)",
                skipped, codec, rid
            ),
        }
    }
}

impl std::error::Error for ForwarderError {}

// ---------------------------------------------------------------------------
// Layer selector
// ---------------------------------------------------------------------------

/// Per-peer simulcast layer selection. Holds the currently-active RID;
/// the forwarder reads it on each frame to decide whether to forward
/// or drop.
///
/// Layer changes are driven by the WebRTC peer path. The selector defaults to
/// `RID_FULL`; callers may switch it with [`LayerSelector::prefer`] when the
/// negotiated/demanded layer changes.
#[allow(dead_code)]
pub struct LayerSelector {
    active: RwLock<SimulcastRid>,
}

impl LayerSelector {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self {
            active: RwLock::new(SimulcastRid::full()),
        }
    }

    #[allow(dead_code)]
    pub fn with_initial(rid: SimulcastRid) -> Self {
        Self {
            active: RwLock::new(rid),
        }
    }

    /// Currently-active RID. Cheap (read lock on a small value).
    #[allow(dead_code)]
    pub async fn active(&self) -> SimulcastRid {
        self.active.read().await.clone()
    }

    /// Switch to a new layer. The caller should also request a
    /// keyframe — P-frames against the new layer's keyframe chain
    /// don't decode against the old layer's keyframe.
    #[allow(dead_code)]
    pub async fn prefer(&self, rid: SimulcastRid) {
        *self.active.write().await = rid;
    }
}

impl Default for LayerSelector {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Why PerPeerForwarder lives inside the WebRtcPeer driver now
// ---------------------------------------------------------------------------
//
// An earlier design stub had a separate `PerPeerForwarder` type with a
// `run()` method that would loop over encoder subscriptions and write
// to the peer's RTP track from a dedicated task. That design can't
// work: the `RTCPeerConnection` instance is owned by the `WebRtcPeer`
// driver task (`display/webrtc/driver.rs`), and a separate forwarder task
// has no path to call into it. Moving the forwarder responsibilities
// into the driver avoids the cross-task-Rtc-access problem entirely:
// each peer's driver select!-loops over its pool subscriptions
// alongside its existing command/event arms, and the pt-caching +
// keyframe-gate logic from the stub merges into `DriverState`.
//
// What stays in this module:
//
// - [`LayerSelector`] — per-peer simulcast layer choice, wired to
//   TWCC bandwidth events in phase 4.
// - [`ForwarderError`] — shared vocabulary for the handful of
//   forwarder-layer failure modes (surfaced from the driver's write
//   path).
// - [`codec_preferences_from_offer`] — SDP-offer → `PeerCodecPreferences`
//   helper used by `handle_offer` before `pool.subscribe`.
//
// What was deleted: `PerPeerForwarder` struct, `PerPeerForwarderState`
// struct, the `should_forward` keyframe-gate helper (now lives in the
// driver's `keyframe_seen` check in `write_video_frame`), and the
// placeholder `run` method that had no path to the peer's RTC
// instance.

// ---------------------------------------------------------------------------
// Helper: derive PeerCodecPreferences from an offer SDP
// ---------------------------------------------------------------------------

/// Build [`PeerCodecPreferences`] from a browser's offer SDP.
///
/// The returned preferences contain only codecs whose **exact**
/// payload spec the encoder pool can actually match via rtc-rs's
/// PT/profile matcher. This matters for H.264: an offer with an
/// rtpmap of `H264/90000` but fmtp of `profile-level-id=64001f`
/// (High) and `packetization-mode=0` would previously end up as
/// `CodecKind::H264` in prefs, get subscribed, and then every
/// encoded frame would fail PT matching because the pool's encoder
/// produces Constrained Baseline / mode 1 — a silent-black-screen
/// class of bug that the whole 3c.0 contract exists to prevent.
///
/// The guard is [`crate::encode::offer_has_poolable_h264_variant`],
/// which requires a variant that exactly matches the encoder pool's cached
/// [`crate::encode::PayloadSpec::h264_constrained_baseline`].
///
/// VP9 / AV1 don't need the guard today (no backend; pool excludes
/// them at `on_demand_spawnable`), but including them unconditionally
/// in prefs is harmless and matches the "prefs advertise what the
/// peer supports, pool decides what's serveable" split.
pub fn codec_preferences_from_offer(sdp: &str) -> PeerCodecPreferences {
    let offered = crate::encode::parse_offered_codecs(sdp);
    let mut supported = Vec::new();
    for name in offered {
        match name.as_str() {
            "VP8" => supported.push(CodecKind::Vp8),
            "H264" => {
                // Only include H.264 if the offer carries a variant
                // that rtc-rs's PT matcher would accept against our
                // encoder's exact PayloadSpec. The older
                // `has_compatible_h264_offer` is broader than that
                // (it accepts packetization-mode 0, missing fmtp,
                // and any profile_idc = 0x42 regardless of
                // constraint_set1_flag) — rtc-rs rejects all of
                // those, so they'd result in silent black-screen
                // frame-drop. See the detailed rules next to
                // `offer_has_poolable_h264_variant`.
                if crate::encode::offer_has_poolable_h264_variant(sdp) {
                    supported.push(CodecKind::H264);
                }
            }
            "VP9" => supported.push(CodecKind::Vp9),
            "AV1" => supported.push(CodecKind::Av1),
            _ => {
                // Non-video or RTX / RED / ULPFEC — ignored; these
                // aren't codecs the encoder produces. The existing
                // parser returns these too.
            }
        }
    }
    PeerCodecPreferences::new(supported)
}

/// Inject `a=rid:<rid> recv` lines + `a=simulcast:recv <rids>` into
/// the m=video section of an Offer SDP. This is the canonical impl
/// for the recv-simulcast hint that rtc 0.20 (the answer side)
/// requires before it'll emit `a=simulcast:send` in the answer.
///
/// **Mirror in JS**: `injectRecvSimulcastIntoVideoOffer` in
/// `static/app.html`. The two implementations MUST stay in sync —
/// the JS version is what real browsers run before
/// `setLocalDescription`, this Rust version exists for unit testing
/// the bug-fix corner cases (video-only SDP with trailing CRLF;
/// video followed by m=application; idempotent re-call). Drift here
/// vs JS means the two sides advertise different RID sets to the
/// answerer and simulcast doesn't wire up.
///
/// ## Insertion-point logic
///
/// Naive `insert at end` breaks for video-only SDPs: an SDP ending
/// with `\r\n` produces a trailing empty string when split on CRLF,
/// and inserting at `lines.len()` puts the rid lines AFTER the blank
/// SDP terminator. Some parsers treat that as garbage and drop the
/// whole post-terminator block. The fix:
///
///   - If a later `m=` section exists, insert immediately before it
///     (pushes that section down — the canonical multi-m-section case).
///   - If `m=video` is the last `m=` section (video-only SDP), back
///     up past any trailing empty strings and insert before them.
///     The rid lines land as the LAST attribute lines of the m=video
///     section; the SDP terminator(s) stay at the end.
///
/// ## Idempotency
///
/// Returns `sdp` unchanged if the m=video section already declares
/// `a=simulcast:`. The browser side can re-call without checking
/// (the reconnect / re-offer paths recreate the RTCPeerConnection
/// from a previous offer's SDP).
///
/// ## No-op cases
///
/// - `rids` empty → return sdp unchanged.
/// - No `m=video` section → return sdp unchanged.
/// - `m=video` already has `a=simulcast:` → return sdp unchanged.
#[allow(dead_code)]
pub fn inject_recv_simulcast_into_video_offer(sdp: &str, rids: &[&str]) -> String {
    if rids.is_empty() {
        return sdp.to_string();
    }
    let mut lines: Vec<String> = sdp.split("\r\n").map(|s| s.to_string()).collect();

    let mut video_start: Option<usize> = None;
    let mut next_section: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("m=video") {
            video_start = Some(i);
        } else if line.starts_with("m=") && video_start.is_some() {
            next_section = Some(i);
            break;
        }
    }

    let video_start = match video_start {
        Some(i) => i,
        None => return sdp.to_string(),
    };

    // Insertion point: before next m= section if found, otherwise
    // back up past trailing empty lines (the CRLF-terminator-induced
    // blank from `split("\r\n")`) so we don't insert AFTER the SDP
    // body terminator.
    let insert_at = match next_section {
        Some(i) => i,
        None => {
            let mut i = lines.len();
            while i > video_start + 1 && lines[i - 1].is_empty() {
                i -= 1;
            }
            i
        }
    };

    // Idempotent: skip if m=video section already declares simulcast.
    for line in &lines[video_start..insert_at] {
        if line.starts_with("a=simulcast:") {
            return sdp.to_string();
        }
    }

    let mut inject: Vec<String> = rids.iter().map(|rid| format!("a=rid:{rid} recv")).collect();
    inject.push(format!("a=simulcast:recv {}", rids.join(";")));

    let tail = lines.split_off(insert_at);
    lines.extend(inject);
    lines.extend(tail);
    lines.join("\r\n")
}

/// Map [`crate::IceServer`]s onto the shape an
/// `RTCPeerConnection` constructor expects in its `iceServers` array.
///
/// The transform is small but has one non-obvious rule: `username` and
/// `credential` are dropped when empty, not just when `None`. Some
/// gateway-config code paths produce `Some("")` for unset credentials
/// (TOML default for missing keys, env-var-source returning an empty
/// string, etc.); browsers don't treat empty-string credentials as
/// "no credential" — depending on the browser they either silently
/// fail auth, log a warning, or refuse to gather candidates from that
/// server at all. Filtering empty strings here matches the JS mirror's
/// `if (s.username)` truthy check exactly.
///
/// **Mirror in JS**: `buildIceServersFromGatewayConfig` in
/// `static/app.html`. Both display paths (local primary display, peer
/// federation display) MUST go through the JS mirror to construct
/// their `RTCPeerConnection({ iceServers: ... })` config — so the two
/// can't drift in what they advertise to the browser's ICE agent. This
/// Rust function exists for unit-test coverage of the corner cases the
/// JS version must also handle (empty username, empty credential,
/// multiple servers, default-empty config).
#[allow(dead_code)]
pub fn ice_servers_to_rtc_peer_connection_config(
    servers: &[crate::IceServer],
) -> Vec<crate::IceServer> {
    servers
        .iter()
        .map(|s| crate::IceServer {
            urls: s.urls.clone(),
            username: s.username.as_ref().filter(|u| !u.is_empty()).cloned(),
            credential: s.credential.as_ref().filter(|c| !c.is_empty()).cloned(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
