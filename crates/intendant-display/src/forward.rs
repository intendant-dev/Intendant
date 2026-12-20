//! Codec-preference helper for display forwarding.
//!
//! Runtime forwarding lives in [`crate::webrtc::WebRtcPeer`]: each peer
//! driver subscribes to the shared encoder pool, requests keyframes from that
//! pool on PLI/FIR, checks each frame's payload spec against the negotiated
//! sender codec, and writes RTP through its own `RTCPeerConnection`.
//!
//! This module retains [`codec_preferences_from_offer`] for exact offer-to-pool
//! codec gating before `pool.subscribe`.

use crate::encode::pool::{CodecKind, PeerCodecPreferences};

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
