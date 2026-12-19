//! Pool-mode glue between the shared encoder pool and a peer's driver:
//! codec selection over live subscriptions, preference narrowing, codec
//! partitioning, and the `pool_frame_intake` forwarder task that fans
//! encoded frames into the driver.

use super::*;

// ---------------------------------------------------------------------------
// Pool-mode helpers (3c.3b.2)
// ---------------------------------------------------------------------------

/// Distinct codecs covered by `subscriptions`, deduplicated. Used by
/// tests to pin the actually-served codec set rather than the original
/// peer offer prefs.
///
/// Order is preserved as encountered (CodecKind isn't `Ord`, and
/// dedup avoids counting the same codec twice in a multi-layer
/// simulcast set.
#[cfg(test)]
pub(crate) fn codec_set_from_subscriptions(
    subscriptions: &[EncoderSubscription],
) -> Vec<CodecKind> {
    let mut seen: std::collections::HashSet<CodecKind> = std::collections::HashSet::new();
    let mut codecs: Vec<CodecKind> = Vec::new();
    for sub in subscriptions {
        if seen.insert(sub.id.codec) {
            codecs.push(sub.id.codec);
        }
    }
    codecs
}

pub(crate) fn active_codec_from_subscriptions(
    subscriptions: &[EncoderSubscription],
    prefs: &PeerCodecPreferences,
) -> Option<CodecKind> {
    prefs
        .supported
        .iter()
        .find(|&&codec| subscriptions.iter().any(|s| s.id.codec == codec))
        .copied()
}

/// Build the **negotiated** codec preferences the intake uses for
/// every `pool.subscribe` call (initial AND every resubscribe).
///
/// Filters `original_prefs` against the codec set actually returned
/// by the initial subscribe (`actual_codecs`). Preserves
/// `original_prefs` ordering — the intake's
/// [`active_codec_from_subscriptions`] uses prefs order as the
/// preference signal, and re-ordering would silently change the
/// peer's chosen codec.
///
/// **Why this matters (3c.3b.2b finding 1):** the peer's SDP answer is built
/// from the codec we can actually serve, not from `original_prefs`. If
/// `original_prefs = [VP8, H.264]` but initial subscribe returned only `[VP8]`
/// (because H.264 encoder construction failed at that moment — VAAPI
/// exhaustion, ffmpeg missing, etc.), the answer enables only VP8.
/// Resubscribing with `original_prefs` after a later resize could pick H.264 if
/// it became available, and the driver would reject every frame because the
/// sender was never negotiated for H.264. Locking the resubscribe prefs to
/// `actual_codecs` makes that reachability bug impossible.
///
/// Returns an empty `PeerCodecPreferences` only if the intersection
/// is empty, which the caller (`new`) prevents by erroring
/// upstream when `subscriptions` is empty (codec_set non-empty →
/// intersection non-empty when `original_prefs` is non-empty). The
/// upstream contract is asserted by the early-return at the top of
/// `new`.
pub(crate) fn filter_prefs_to_negotiated(
    original_prefs: &PeerCodecPreferences,
    actual_codecs: &[CodecKind],
) -> PeerCodecPreferences {
    let supported: Vec<CodecKind> = original_prefs
        .supported
        .iter()
        .copied()
        .filter(|c| actual_codecs.contains(c))
        .collect();
    // Preserve the federated flag so every resubscribe the intake makes
    // (resize / Closed-recovery) keeps spawning the federated-shaped
    // (quarter-res / capped-bitrate) on-demand H.264 layer rather than
    // silently reverting to the full-resolution `LayerSpec::single`.
    if original_prefs.federated {
        PeerCodecPreferences::new_federated(supported)
    } else {
        PeerCodecPreferences::new(supported)
    }
}

/// Partition pool subscriptions by active codec, dropping the inactive
/// subscriptions immediately and returning their ids so the caller can
/// release the lease's on-demand claims for codecs the active codec
/// doesn't use.
///
/// Active subscriptions are kept and returned for forwarder spawning
/// (one forwarder per `(codec, rid)` slot — that's how
/// browser-visible simulcast happens). Inactive subscriptions get
/// dropped here so their `broadcast::Receiver` clones release
/// immediately rather than lingering until end-of-scope; only the
/// ids escape so the caller can call
/// [`PoolLease::release_on_demand_subset`] on them.
///
/// Always-on slots have no `on_demand_refs` entry; passing their
/// ids to `release_on_demand_subset` is a silent no-op via the
/// skip-unknown-ids contract on that side. This helper doesn't
/// distinguish always-on from on-demand — it just emits every
/// inactive id and lets the lease side decide what to release. That
/// keeps the wasted-CPU regression caught in the 3c.3b.2a review
/// (multi-codec pool with a VP8-preferring peer keeping the H.264
/// encoder spinning into a no-receiver broadcast) closed.
///
/// Pure function for unit testability — no side effects on the
/// lease, no side effects on the pool. The release call lives at
/// the caller in `pool_frame_intake`.
pub(crate) fn partition_subscriptions_by_codec(
    subscriptions: Vec<EncoderSubscription>,
    active_codec: CodecKind,
) -> (Vec<EncoderSubscription>, Vec<EncoderId>) {
    let (active_subs, inactive_subs): (Vec<_>, Vec<_>) = subscriptions
        .into_iter()
        .partition(|s| s.id.codec == active_codec);
    let inactive_ids: Vec<EncoderId> = inactive_subs.iter().map(|s| s.id.clone()).collect();
    drop(inactive_subs);
    (active_subs, inactive_ids)
}

/// Why the intake exits a forwarder loop. The intake's outer select
/// branches on this to decide between resubscribe (encoder epoch
/// rolled over) and clean shutdown (driver gone, intake should exit).
#[derive(Debug)]
pub(crate) enum ForwarderExit {
    /// `broadcast::RecvError::Closed` — the encoder slot's `Sender`
    /// was dropped. Typically [`EncoderPool::on_resize`] or
    /// last-leaseholder exit. Resubscribe to recover.
    EncoderClosed,
    /// `mpsc::TrySendError::Closed` — the driver's encoded-frame
    /// receiver was dropped. The peer is gone (or going). Don't
    /// resubscribe; just exit.
    DriverClosed,
    /// Forwarder cancellation token fired. The intake cancels this
    /// when it's tearing down for `shutdown` propagation.
    Cancelled,
}

/// Per-peer task that bridges the [`EncoderPool`]'s per-subscription
/// `broadcast::Receiver<Arc<EncodedFrame>>` channels to the
/// [`WebRtcPeer`] driver's encoded-frame mpsc, and re-subscribes
/// transparently when an encoder slot is torn down (typically by
/// [`EncoderPool::on_resize`] or an on-demand slot's last-leaseholder
/// exit).
///
/// ## Multi-forwarder per active codec — the phase 4c contract
///
/// `pool.subscribe(prefs)` may return multiple subscriptions: one per
/// `(codec × layer)` the peer's prefs overlap with. For a peer that
/// supports both VP8 and H.264, that's two subscriptions; for a peer
/// supporting VP8 against a simulcast pool, that's one per layer.
///
/// **Codec selection stays single-codec.** Per epoch the intake picks
/// the active codec via [`active_codec_from_subscriptions`] from
/// `negotiated_prefs`'s ordering, then partitions the subscriptions
/// into:
///
/// 1. **Active partition** — every subscription whose codec matches
///    the active codec. For VP8 simulcast that's all three layer
///    subscriptions ([full, half, quarter]); for H.264 it's the single
///    layer. Each subscription in this partition gets its own
///    forwarder task; the per-peer mpsc receives [`OutboundEncodedFrame`]s
///    tagged with each forwarder's RID. **This is what makes
///    browser-visible simulcast possible** — the answer SDP advertises
///    N rids, and the multi-RID driver write path needs frames for
///    each rid to actually produce wire packets per encoding.
///
/// 2. **Inactive partition** — every subscription whose codec is
///    NOT the active codec (e.g. H.264 subscriptions when VP8 wins).
///    These IDs are passed to [`PoolLease::release_on_demand_subset`]
///    so on-demand encoders for the inactive codec(s) drop their
///    refcount immediately and (when refcount → 0) tear down rather
///    than spinning into a broadcast nobody reads. Always-on slots
///    are silently skipped (no refcount entry).
///
/// Codec mixing across the per-peer mpsc is forbidden — feeding two
/// codecs into one WebRTC sender produces codec-interleaved bytes the
/// browser cannot decode and renders the stream black. Per-RID
/// streams of the same codec ARE intentionally interleaved on the
/// mpsc; the driver's `state.video_specs[(spec, rid)]` keying keeps
/// keyframe gates independent per-rid so a P-frame on rid `h` doesn't
/// prematurely open the gate for rid `q`.
///
/// ## Multi-forwarder lifecycle
///
/// All forwarders for one epoch share a single
/// [`CancellationToken`] and report exit reasons via a bounded mpsc
/// sized to the forwarder count. **First exit wins**: whichever
/// forwarder reports first determines the epoch's exit reason
/// ([`ForwarderExit::EncoderClosed`] → resubscribe;
/// [`ForwarderExit::DriverClosed`] / [`ForwarderExit::Cancelled`] →
/// shut down). The intake then cancels the sibling forwarders and
/// reaps them via the exit channel, keeping the (codec, rid) set the
/// driver sees aligned with what the answer SDP advertised — a
/// straggler forwarder still trying to forward stale-epoch frames
/// would write packets the driver's video_specs map no longer
/// recognizes.
///
/// ## `negotiated_prefs` — the 3c.3b.2b finding-1 contract
///
/// `negotiated_prefs` is the **caller-filtered** subset of the peer's
/// original SDP-offer prefs that contains the active codec the pool's
/// initial subscribe can actually serve. This is the codec the peer's SDP
/// answer enabled (`new` derives both the answer and `negotiated_prefs` from
/// the same active subscription source).
///
/// The intake passes `negotiated_prefs` to every `pool.subscribe` —
/// resubscribe-after-Closed included. If we passed the original
/// unfiltered prefs, the resubscribe could return a codec the peer
/// never negotiated (e.g. H.264 construction failed initially but
/// succeeds after a later resize that respawns the on-demand slot).
/// `active_codec_from_subscriptions` would then pick that codec, the
/// driver would reject it as `Unsupported`, and every frame would
/// silently drop -> black stream. Locking the prefs to the negotiated
/// set at construction time and using that on every resubscribe is
/// the structural fix.
///
/// ## Lossy forwarding — the 3c.3b.2a contract (continued)
///
/// The forwarder uses [`mpsc::Sender::try_send`], not
/// `send().await`. When the driver's bounded encoded-frame mpsc is
/// full (slow peer, network stall, encoder burst), [`try_send`]
/// returns [`mpsc::error::TrySendError::Full`] and the forwarder
/// drops the frame and increments `drops_counter`.
///
/// Why lossy: `send().await` parks the forwarder inside the mpsc
/// when full. The forwarder's cancellation `select!` only fires
/// before `rx.recv()` — a parked send is uncancellable. That breaks
/// shutdown propagation: a peer whose driver is dying might never
/// signal exit because its forwarder is parked behind the dying
/// driver's full-and-then-closed mpsc. Lossy `try_send` keeps the
/// forwarder responsive to cancellation in milliseconds.
///
/// Codec keyframe machinery (the encoder's GOP cadence, plus
/// [`EncoderPool::request_keyframe_*`] when wired in 3c.4) recovers
/// the visual stream after a drop burst — exactly as the legacy
/// fan-out does today.
///
/// ## Closed handling
///
/// `on_resize` advances `source_state` BEFORE swapping/cancelling
/// encoder handles. A subscribe that hands us a brand-new
/// subscription can therefore deliver a `Receiver` whose underlying
/// `Sender` has already been dropped — the receiver returns
/// `RecvError::Closed` on the very first `recv()`. The forwarder
/// returns [`ForwarderExit::EncoderClosed`]; the intake treats that
/// as a normal "encoder epoch transitioned" signal, drops the lease
/// (which decrements refcounts under the generation gate, so stale
/// claims don't decrement replacement slots), calls
/// `pool.subscribe(&negotiated_prefs)` again, and continues with
/// fresh handles. The peer never sees the transition; no offer
/// rejection, no peer teardown.
///
/// The escalation path: if `pool.subscribe(&negotiated_prefs)` itself
/// returns `NoCompatibleCodec` (typically: a resize wiped every
/// negotiated codec and re-spawn failed) — or if
/// `active_codec_from_subscriptions` returns `None` against a
/// non-empty subscription set (a contract violation indicating
/// pool/peer divergence) — the intake signals `shutdown.cancel()` so
/// the driver tears the peer down cleanly rather than leaving a
/// never-decoding stream behind.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn pool_frame_intake(
    pool: Arc<EncoderPool>,
    negotiated_prefs: PeerCodecPreferences,
    initial_subs: Vec<EncoderSubscription>,
    initial_lease: PoolLease,
    encoded_frame_tx: mpsc::Sender<OutboundEncodedFrame>,
    drops_counter: Arc<AtomicU64>,
    mut keyframe_request_rx: mpsc::Receiver<SimulcastRid>,
    shutdown: CancellationToken,
) {
    let mut current_lease = Some(initial_lease);
    let mut current_subs = initial_subs;

    'epoch: loop {
        // Phase 4c: pick the active codec, then partition subscriptions
        // into "active codec" (forward all of them — this is what
        // makes simulcast work) and "everything else" (release any
        // on-demand claims so abandoned codecs' encoders shut down).
        //
        // Per the user's correction #3: keep codec selection
        // single-codec — if VP8 wins, forward all VP8 subscriptions
        // (the simulcast layers); if H.264 wins, forward the single
        // H.264 subscription. NEVER mix codecs into one peer's
        // sender.
        let subs_now = std::mem::take(&mut current_subs);
        let active_codec = match active_codec_from_subscriptions(&subs_now, &negotiated_prefs) {
            Some(c) => c,
            None => {
                // Strict-by-construction `codec_set_from_subscriptions`
                // upstream means this should be unreachable: the SDP
                // we negotiated enables exactly the codecs the pool
                // committed to. Reaching here indicates a contract
                // divergence (pool changed shape since the original
                // subscribe). Escalate to peer teardown — leaving a
                // never-decoding stream is the worst possible outcome.
                eprintln!(
                    "[display/webrtc/pool-intake] no subscription matched \
                     negotiated_prefs (supported={:?}) from {} returned subs; \
                     signalling peer shutdown",
                    negotiated_prefs.supported,
                    subs_now.len(),
                );
                shutdown.cancel();
                return;
            }
        };
        // Partition by codec, dropping inactive subs immediately and
        // collecting their ids for release. See
        // [`partition_subscriptions_by_codec`] for the contract.
        let (active_subs, inactive_ids) = partition_subscriptions_by_codec(subs_now, active_codec);
        // Release the inactive on-demand claims on the active lease.
        // For a peer with prefs [VP8, H264] against a pool that has
        // VP8 always-on + H264 on-demand, this is what tears down
        // the never-consumed H264 encoder when the active codec is
        // VP8 — without it, H264 keeps encoding into a broadcast
        // channel with no receivers until peer disconnect (the
        // wasted-CPU regression caught in the 3c.3b.2a review).
        // After `filter_prefs_to_negotiated` locks resubscribes to
        // a single codec, this releases on the FIRST iteration only
        // (when initial_subs may include other codecs); subsequent
        // resubscribes return only active-codec subs, so
        // inactive_ids is empty.
        if !inactive_ids.is_empty() {
            if let Some(lease) = current_lease.as_mut() {
                lease.release_on_demand_subset(&inactive_ids);
            }
        }

        let active_ids: Vec<EncoderId> = active_subs.iter().map(|s| s.id.clone()).collect();
        let active_rids_summary: Vec<String> = active_subs
            .iter()
            .map(|s| s.id.rid.as_str().to_string())
            .collect();
        if active_subs.is_empty() {
            // Defensive: `active_codec_from_subscriptions` returned
            // Some, so at least one subscription matched. If the
            // partition produced an empty active set, something went
            // very wrong (subscriptions changed under us between
            // the two reads, which shouldn't be possible). Escalate.
            eprintln!(
                "[display/webrtc/pool-intake] active_codec={active_codec:?} \
                 resolved but partition produced 0 active subs; \
                 signalling peer shutdown"
            );
            shutdown.cancel();
            return;
        }

        // Spawn one forwarder task per active subscription. Each
        // forwarder reads encoded frames off ITS subscription's
        // broadcast (one per `(codec, rid)` slot) and pushes them to
        // the peer's mpsc as `OutboundEncodedFrame { rid, frame }`.
        // The driver looks up each frame's rid in `state.rtp.by_rid`
        // to pick the matching SSRC + packetizer at write time.
        //
        // Forwarder lifecycle: cancellation token shared across all
        // forwarders so an exit on one (encoder Closed, driver
        // Closed) cancels the others uniformly. Exit channel
        // capacity = number of active subs so the first-to-exit
        // forwarder's reason is preserved even if others race to
        // exit before we can drain.
        let fwd_shutdown = CancellationToken::new();
        let (exit_tx, mut exit_rx) = mpsc::channel::<ForwarderExit>(active_subs.len().max(1));
        let mut forwarders = Vec::with_capacity(active_subs.len());
        for sub in active_subs {
            let rid = sub.id.rid.clone();
            let mut rx = sub.frames;
            let frame_tx = encoded_frame_tx.clone();
            let counter = Arc::clone(&drops_counter);
            let fwd_shutdown_inner = fwd_shutdown.clone();
            let exit_tx_inner = exit_tx.clone();
            forwarders.push(tokio::spawn(async move {
                let exit = loop {
                    tokio::select! {
                        _ = fwd_shutdown_inner.cancelled() => break ForwarderExit::Cancelled,
                        res = rx.recv() => match res {
                            Ok(frame) => {
                                let outbound = OutboundEncodedFrame {
                                    rid: rid.clone(),
                                    frame,
                                };
                                match frame_tx.try_send(outbound) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        // Driver's mpsc is full. Drop
                                        // the frame; the codec's
                                        // keyframe cadence will recover
                                        // the visual stream. Lossy
                                        // forwarding is the 3c.3b.2a
                                        // contract — `send().await`
                                        // would park inside the mpsc
                                        // and break shutdown
                                        // propagation. Per-RID
                                        // forwarders inherit this:
                                        // a slow consumer on one RID
                                        // doesn't backpressure the
                                        // others (each has its own
                                        // forwarder task and the
                                        // try_send is per-task).
                                        counter.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        // Driver receiver dropped.
                                        // Peer is gone; nothing to
                                        // forward to.
                                        break ForwarderExit::DriverClosed;
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                // Encoder for THIS rid torn down.
                                // Intake escalates to a unified
                                // resubscribe (cancels all sibling
                                // forwarders + drops lease). The
                                // sibling forwarders are still
                                // delivering to active encoders, but
                                // a Closed on any one rid likely
                                // means an `on_resize` epoch
                                // transition that affects ALL
                                // layers; resubscribe-as-a-unit
                                // keeps the multi-RID encodings
                                // coherent.
                                break ForwarderExit::EncoderClosed;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                // Slow consumer; broadcast skipped
                                // ahead. Codec keyframe machinery
                                // (GOP / request_keyframe) recovers.
                                continue;
                            }
                        }
                    }
                };
                // Send is best-effort: if the intake is already
                // tearing down (shutdown branch fired and the
                // receiver was dropped), we just exit.
                let _ = exit_tx_inner.send(exit).await;
            }));
        }
        // Drop our `exit_tx` so when ALL forwarders' clones go away,
        // `exit_rx.recv()` returns None — gives a "all forwarders
        // gone" signal even if some forwarders' send-on-exit raced
        // teardown.
        drop(exit_tx);

        // Inner loop: stay here as long as keyframe requests come in
        // (route them to the pool and keep listening). Break out only
        // when shutdown fires or a forwarder exits — those drive the
        // outer 'epoch loop's resubscribe-or-return decisions.
        //
        // **Why an inner loop**: the keyframe-request branch must NOT
        // re-enter the 'epoch loop body. Re-entering would tear down
        // every forwarder we just spawned and respawn them — a PLI
        // burst would interrupt streaming on every layer. The inner
        // loop keeps forwarders running and just routes the request
        // to the pool's coalescer.
        enum InnerExit {
            Shutdown,
            ForwarderExited(Option<ForwarderExit>),
        }
        let inner_exit = 'inner: loop {
            tokio::select! {
                _ = shutdown.cancelled() => break 'inner InnerExit::Shutdown,
                // Phase 4e: drain keyframe-request RIDs from the
                // driver (one per inbound PLI/FIR for one of our
                // SSRCs). Route to the pool with the active codec —
                // the pool's coalescer dedups bursts within
                // KEYFRAME_COALESCE_WINDOW.
                Some(rid) = keyframe_request_rx.recv() => {
                    pool.request_keyframe(active_codec, Some(rid));
                    // Stay in inner loop; forwarders keep running.
                }
                recv = exit_rx.recv() => break 'inner InnerExit::ForwarderExited(recv),
            }
        };
        match inner_exit {
            InnerExit::Shutdown => {
                // Peer is going away. Cancel all forwarders, await
                // them, drop the lease, exit.
                fwd_shutdown.cancel();
                for f in forwarders {
                    let _ = f.await;
                }
                drop(current_lease.take());
                return;
            }
            InnerExit::ForwarderExited(recv) => {
                // First forwarder to exit reports its reason. Cancel
                // all sibling forwarders so the (codec, rid) set
                // doesn't drift (e.g. one rid resubscribing while
                // another keeps streaming the old epoch).
                fwd_shutdown.cancel();
                for f in forwarders {
                    let _ = f.await;
                }
                let exit = recv.unwrap_or(ForwarderExit::DriverClosed);
                match exit {
                    ForwarderExit::EncoderClosed => {
                        // Drop the old lease BEFORE resubscribing so
                        // its generation-gated release runs before
                        // subscribe potentially observes the slot
                        // map. The generation gate makes the order
                        // strictly safe (stale leases can't decrement
                        // replacement slots), but dropping first
                        // keeps the refcount accounting easier to
                        // reason about.
                        drop(current_lease.take());

                        // Use `negotiated_prefs`, not the original
                        // peer prefs. Resubscribing with original
                        // prefs would let the pool return codecs the
                        // peer's SDP answer never enabled (e.g. if
                        // initial subscribe excluded H.264 because
                        // construction failed, but a later resize +
                        // resubscribe finds H.264 working). The
                        // intake would then select a codec the peer
                        // never negotiated and the driver's per-spec
                        // gate marks `Unsupported`, dropping every
                        // frame -> silent black stream.
                        // This is the high-priority finding from the
                        // 3c.3b.2a review. The narrowed prefs locks
                        // resubscribe to exactly the codecs the
                        // peer's answer enabled.
                        match pool.subscribe(&negotiated_prefs) {
                            Ok((subs, lease)) => {
                                current_subs = subs;
                                current_lease = Some(lease);
                                eprintln!(
                                    "[display/webrtc/pool-intake] resubscribed \
                                     after encoder Closed (was forwarding \
                                     codec={active_codec:?} rids={:?})",
                                    active_rids_summary,
                                );
                                continue 'epoch;
                            }
                            Err(e) => {
                                eprintln!(
                                    "[display/webrtc/pool-intake] resubscribe \
                                     after Closed failed ({e:?}): no compatible \
                                     codec; signalling peer shutdown (was \
                                     forwarding {active_ids:?})"
                                );
                                shutdown.cancel();
                                return;
                            }
                        }
                    }
                    ForwarderExit::DriverClosed | ForwarderExit::Cancelled => {
                        // Driver is gone or forwarder was externally
                        // cancelled. Either way, no resubscribe — the
                        // peer's path is closing. Drop the lease and
                        // exit.
                        drop(current_lease.take());
                        return;
                    }
                }
            }
        }
    }
}
