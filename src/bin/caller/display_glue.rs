//! Display glue for the controller: resolving frame hints and
//! attachments, user-display activation/deactivation, CU display
//! targeting, the CU task runner, and shared-view call handling.
//!
//! spawn_user_display_listener (the grant/revoke event listener that
//! drives activate/deactivate here) stays in main.rs: moving that one
//! fn into any module trips ~20 rustc 1.94.0 dead-code false positives
//! across `intendant-display`, event.rs, and `intendant-core::frames`
//! (bisected 2026-07-05; import style, glob re-export, and visibility
//! ruled out). Move it here when a newer toolchain stops misfiring.

// Same entangled class as the drain (external_events.rs): keeps the
// crate-root view it was written against. Narrowing to named imports
// is the deferred cosmetic pass (see the god-file split design).
use crate::*;

/// Adapt a display session's [`display::DisplayEvent`] stream onto the
/// EventBus. The display pipeline has no dependency on the event layer;
/// this forwarder is where its lifecycle/telemetry events become
/// `AppEvent`s.
pub(crate) fn display_event_forwarder(bus: EventBus) -> display::DisplayEventSender {
    display_event_forwarder_with_generation(bus, None)
}

fn display_event_forwarder_with_generation(
    bus: EventBus,
    capture_generation: Option<String>,
) -> display::DisplayEventSender {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            bus.send(match ev {
                display::DisplayEvent::CaptureLost { display_id, reason } => {
                    if let Some(capture_generation) = capture_generation.clone() {
                        AppEvent::VirtualDisplayCaptureLost {
                            display_id,
                            capture_generation,
                            reason,
                        }
                    } else {
                        AppEvent::DisplayCaptureLost {
                            display_id,
                            capture_generation: None,
                            reason,
                        }
                    }
                }
                display::DisplayEvent::Metrics { snapshot } => AppEvent::DisplayMetrics {
                    snapshot: *snapshot,
                },
                display::DisplayEvent::Resize {
                    display_id,
                    width,
                    height,
                } => AppEvent::DisplayResize {
                    display_id,
                    width,
                    height,
                },
            });
        }
    });
    tx
}

/// Resolve `frames:` context hints into HQ images from the frame registry.
pub(crate) async fn resolve_frame_hints(
    hints: &[String],
    registry: &Arc<tokio::sync::RwLock<frames::FrameRegistry>>,
) -> Vec<conversation::ImageData> {
    let mut images = Vec::new();
    for hint in hints {
        if let Some(frame_list) = hint.strip_prefix("frames:") {
            let reg = registry.read().await;
            for fid in frame_list
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                match reg.read_hq(fid) {
                    Ok(data) => {
                        use base64::Engine;
                        images.push(conversation::ImageData {
                            media_type: "image/jpeg".to_string(),
                            data: base64::engine::general_purpose::STANDARD.encode(&data),
                        });
                    }
                    Err(_) => {
                        // Frame not found — skip silently
                    }
                }
            }
        }
    }
    images
}

/// Resolve explicit frame IDs into HQ images from the frame registry.
pub(crate) async fn resolve_frame_ids(
    frame_ids: &[String],
    registry: &Arc<tokio::sync::RwLock<frames::FrameRegistry>>,
) -> Vec<conversation::ImageData> {
    if frame_ids.is_empty() {
        return Vec::new();
    }
    let mut images = Vec::new();
    let reg = registry.read().await;
    for fid in frame_ids {
        match reg.read_hq(fid) {
            Ok(data) => {
                use base64::Engine;
                images.push(conversation::ImageData {
                    media_type: "image/jpeg".to_string(),
                    data: base64::engine::general_purpose::STANDARD.encode(&data),
                });
            }
            Err(_) => {
                // Frame not found — skip silently
            }
        }
    }
    images
}

/// Resolve frame IDs into `AgentImageAttachment`s for an external agent.
///
/// Captures the on-disk path so backends like Codex can pass `LocalImage`
/// (file reference) instead of inline base64 in JSON-RPC.
#[allow(dead_code)]
pub(crate) async fn resolve_frame_attachments(
    frame_ids: &[String],
    registry: &Arc<tokio::sync::RwLock<frames::FrameRegistry>>,
) -> Vec<external_agent::AgentImageAttachment> {
    if frame_ids.is_empty() {
        return Vec::new();
    }
    let mut atts = Vec::new();
    let reg = registry.read().await;
    for fid in frame_ids {
        let Ok(data) = reg.read_hq(fid) else { continue };
        use base64::Engine;
        let base64 = base64::engine::general_purpose::STANDARD.encode(&data);
        let Ok(path) = reg.path_for(fid) else {
            continue;
        };
        atts.push(external_agent::AgentImageAttachment::from_frame_path(
            path,
            base64,
            "image/jpeg".to_string(),
        ));
    }
    atts
}

/// Resolve a mixed list of attachment identifiers (frames from the live
/// frame registry, uploads from the on-disk store) into the unified
/// `AgentAttachment` shape the backends consume.
///
/// Identifier convention:
/// - `"frame:<id>"` or plain `<id>` — a frame registry entry. Plain ids
///   remain supported for backward compatibility with the existing
///   dashboard path that submits frame ids directly.
/// - `"upload:<id>"` — an upload store descriptor. Images load base64
///   inline (for Gemini ACP); files pass through as `AgentAttachment::File`
///   and the backend's default handling prepends a prelude pointing at the
///   on-disk path.
///
/// Order is preserved from the input list so the prelude reads the files
/// in the order the user selected them.
///
/// The returned [`UserAttachments`] additionally carries renderable
/// upload refs (`refs`) for the upload-backed entries — the same
/// `{upload_id, name, mime, url}` shape session notes use, pointing at
/// the gateway's `/raw` route — so the canonical `UserMessageLog` row can
/// persist and replay what the user attached. Frame entries mint no ref
/// (no upload blob to serve).
/// Pack an audio file exceeding `max_bytes` into a high-bitrate MP3 for
/// inline multimodal delivery (called once at attachment resolution, never
/// re-run per turn; leaves the untouched original on disk for playback).
/// Tries 256 kbps first, then 160 kbps if still over budget. Enforces both a
/// wall-clock timeout and a strict stdout byte cap so a malformed file can
/// neither hang nor exhaust memory.
fn pack_large_audio_for_inline(src_path: &std::path::Path, max_bytes: usize) -> Option<(String, String)> {
    use base64::Engine as _;
    use std::io::Read as _;

    for bitrate in ["256k", "160k"] {
        let mut child = std::process::Command::new("ffmpeg")
            .arg("-y")
            .arg("-v")
            .arg("error")
            .arg("-i")
            .arg(src_path)
            .args(["-vn", "-codec:a", "libmp3lame", "-b:a", bitrate, "-f", "mp3", "pipe:1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;

        let stdout = child.stdout.take()?;
        let cap = max_bytes.saturating_add(1);
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.take(cap as u64).read_to_end(&mut buf);
            buf
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let bytes = reader.join().unwrap_or_default();
        if status.is_some_and(|s| s.success()) && !bytes.is_empty() && bytes.len() <= max_bytes {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            return Some((b64, "audio/mpeg".to_string()));
        }
    }
    None
}

pub(crate) async fn resolve_attachments(
    ids: &[String],
    registry: &Arc<tokio::sync::RwLock<frames::FrameRegistry>>,
    session_dir: &std::path::Path,
    project_root: &std::path::Path,
) -> UserAttachments {
    resolve_attachments_with_scopes(
        ids,
        registry,
        session_dir,
        &[crate::global_store::StoreScope::Project(
            project_root.to_path_buf(),
        )],
    )
    .await
}

pub(crate) async fn resolve_attachments_with_scopes(
    ids: &[String],
    registry: &Arc<tokio::sync::RwLock<frames::FrameRegistry>>,
    session_dir: &std::path::Path,
    scopes: &[crate::global_store::StoreScope],
) -> UserAttachments {
    if ids.is_empty() {
        return UserAttachments::default();
    }
    let mut out: Vec<external_agent::AgentAttachment> = Vec::with_capacity(ids.len());
    let mut refs: Vec<crate::types::SessionNoteAttachment> = Vec::new();
    for raw in ids {
        if let Some(upload_id) = raw.strip_prefix("upload:") {
            let Some(d) = scopes
                .iter()
                .find_map(|scope| upload_store::find_upload(upload_id, session_dir, scope))
            else {
                continue;
            };
            // Inline audio budget: 14 MiB raw (~18.7 MiB base64) stays safely
            // under Gemini's 20 MB total inline HTTP cap and OpenAI's 50 MiB
            // Responses API `audio_url` cap. Longer recordings (up to the
            // 100 MiB upload cap, e.g. 10 min of 44.1 kHz stereo LX708 WAV)
            // are packed ONCE here via `ffmpeg` to high-bitrate MP3 while
            // keeping the original lossless file untouched on disk.
            const AUDIO_INLINE_RAW_CAP_BYTES: u64 = 14 * 1024 * 1024;
            const AUDIO_PACK_MAX_INPUT_BYTES: u64 = 100 * 1024 * 1024;
            let display_name = d.original_name.clone().unwrap_or_else(|| d.name.clone());
            if d.is_image() {
                // Load the bytes eagerly so Gemini ACP can base64-encode
                // inline. Codex prefers the path.
                let (base64, mime) = match std::fs::read(&d.path) {
                    Ok(bytes) => {
                        use base64::Engine;
                        (
                            base64::engine::general_purpose::STANDARD.encode(&bytes),
                            d.mime.clone(),
                        )
                    }
                    Err(_) => continue,
                };
                out.push(external_agent::AgentAttachment::Image(
                    external_agent::AgentImageAttachment::from_frame_path(
                        d.path.clone(),
                        base64,
                        mime,
                    ),
                ));
            } else if d.is_audio() {
                let inlined: Option<(String, String)> = if d.size <= AUDIO_INLINE_RAW_CAP_BYTES {
                    std::fs::read(&d.path).ok().map(|bytes| {
                        use base64::Engine;
                        (
                            base64::engine::general_purpose::STANDARD.encode(&bytes),
                            d.mime.clone(),
                        )
                    })
                } else if d.size <= AUDIO_PACK_MAX_INPUT_BYTES {
                    let src_path = d.path.clone();
                    tokio::task::spawn_blocking(move || {
                        pack_large_audio_for_inline(&src_path, AUDIO_INLINE_RAW_CAP_BYTES as usize)
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                };
                if let Some((base64, mime_type)) = inlined {
                    out.push(external_agent::AgentAttachment::Audio(
                        external_agent::AgentAudioAttachment {
                            local_path: d.path.clone(),
                            base64,
                            mime_type,
                            name: display_name.clone(),
                            size: d.size,
                        },
                    ));
                } else {
                    out.push(external_agent::AgentAttachment::File(
                        external_agent::AgentFileAttachment {
                            local_path: d.path.clone(),
                            name: display_name.clone(),
                            mime_type: d.mime.clone(),
                            size: d.size,
                        },
                    ));
                }
            } else {
                out.push(external_agent::AgentAttachment::File(
                    external_agent::AgentFileAttachment {
                        local_path: d.path.clone(),
                        name: display_name.clone(),
                        mime_type: d.mime.clone(),
                        size: d.size,
                    },
                ));
            }
            // Same URL convention as session-note attachments
            // (`mcp/tools_notes.rs`): the gateway's raw route resolves the
            // id against the current-session upload scopes, in every
            // browser, now and after replay.
            refs.push(crate::types::SessionNoteAttachment {
                url: format!("/api/session/current/uploads/{}/raw", d.id),
                upload_id: d.id.clone(),
                name: display_name,
                mime: d.mime.clone(),
            });
            continue;
        }
        // Frame resolution: accept both "frame:<id>" and bare ids for
        // backward compatibility with dashboards that predate the upload
        // feature.
        let fid = raw.strip_prefix("frame:").unwrap_or(raw);
        let (data, path) = {
            let reg = registry.read().await;
            let Ok(data) = reg.read_hq(fid) else {
                continue;
            };
            let Ok(path) = reg.path_for(fid) else {
                continue;
            };
            (data, path)
        };
        use base64::Engine;
        let base64 = base64::engine::general_purpose::STANDARD.encode(&data);
        out.push(external_agent::AgentAttachment::Image(
            external_agent::AgentImageAttachment::from_frame_path(
                path,
                base64,
                "image/jpeg".to_string(),
            ),
        ));
    }
    UserAttachments::from_resolved(out, refs)
}

/// Auto-attach the latest display frame(s) from the frame registry.
pub(crate) async fn auto_attach_display_frames(
    registry: &Arc<tokio::sync::RwLock<frames::FrameRegistry>>,
) -> Vec<conversation::ImageData> {
    let reg = registry.read().await;
    let mut images = Vec::new();
    for stream in reg.active_streams() {
        if stream.starts_with("display_") {
            if let Some(frame_id) = reg.latest(Some(&stream)) {
                if let Ok(data) = reg.read_hq(frame_id) {
                    use base64::Engine;
                    images.push(conversation::ImageData {
                        media_type: "image/jpeg".to_string(),
                        data: base64::engine::general_purpose::STANDARD.encode(&data),
                    });
                }
            }
        }
    }
    images
}

/// Take a fresh screenshot of the user's display for CU-first routing.
/// Tries DisplaySession first (works on Wayland), falls back to platform tools.
pub(crate) async fn capture_display_screenshot(
    log_dir: &std::path::Path,
    session_registry: &display::SharedSessionRegistry,
) -> Option<conversation::ImageData> {
    // Try DisplaySession first — works on Wayland and any display with a session
    if let Some(session) = session_registry.read().await.get(0) {
        if let Ok(png_bytes) = session.screenshot().await {
            let screenshot_path = log_dir.join("cu_reference.png");
            std::fs::write(&screenshot_path, &png_bytes).ok()?;
            use base64::Engine;
            return Some(conversation::ImageData {
                media_type: "image/png".to_string(),
                data: base64::engine::general_purpose::STANDARD.encode(&png_bytes),
            });
        }
    }

    // Fallback: platform-native screenshot tools
    #[cfg(target_os = "linux")]
    crate::linux_display_env::ensure_gui_session_env("fresh display screenshot");

    let screenshot_path = log_dir.join("cu_reference.png");
    let ok = if cfg!(target_os = "macos") {
        tokio::process::Command::new("screencapture")
            .args(["-x", &screenshot_path.to_string_lossy()])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    } else {
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
        tokio::process::Command::new("import")
            .args([
                "-window",
                "root",
                "-display",
                &display,
                &screenshot_path.to_string_lossy(),
            ])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    if !ok {
        return None;
    }
    let data = std::fs::read(&screenshot_path).ok()?;
    use base64::Engine;
    Some(conversation::ImageData {
        media_type: "image/png".to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(&data),
    })
}

// Try the CU-first path: send task to the fast CU model.
/// Returns None if CU is not available (no display, no provider).
/// `user_display_granted` is the autonomy guard's grant state, read by the
/// caller at dispatch time.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_cu_first(
    project_root: &std::path::Path,
    reference_images: &[conversation::ImageData],
    frame_images: &[conversation::ImageData],
    task: &str,
    session_log: &SharedSessionLog,
    log_dir: &std::path::Path,
    bus: &event::EventBus,
    session_registry: &display::SharedSessionRegistry,
    user_display_granted: bool,
) -> Option<Result<CuTaskResult, CallerError>> {
    slog(session_log, |l| {
        l.info(&format!(
            "try_cu_first: ref_images={}, frame_images={}, task={}",
            reference_images.len(),
            frame_images.len(),
            types::truncate_str(task, 60)
        ))
    });

    let reference_images = if reference_images.is_empty() {
        // No frames from browser streaming — try a fresh screenshot if user display
        // is granted, so CU-first can work without the Stream button being active.
        if user_display_granted {
            slog(session_log, |l| {
                l.info("try_cu_first: no registry frames, taking fresh screenshot")
            });
            match capture_display_screenshot(log_dir, session_registry).await {
                Some(img) => vec![img],
                None => {
                    slog(session_log, |l| {
                        l.info("try_cu_first: fresh screenshot failed, returning None")
                    });
                    return None;
                }
            }
        } else {
            slog(session_log, |l| {
                l.info("try_cu_first: no display images and no display grant, returning None")
            });
            return None;
        }
    } else {
        reference_images.to_vec()
    };

    let proj = Project::from_root(project_root.to_path_buf()).ok()?;
    let mut cu_provider = match provider::select_cu_provider(&proj.config.computer_use) {
        Ok(p) => {
            if !p.cu_enabled() {
                slog(session_log, |l| {
                    l.warn("CU provider selected but cu_enabled=false, skipping CU-first")
                });
                return None;
            }
            p
        }
        Err(_) => return None,
    };

    // Override cu_display with the actual display dimensions. The default
    // from select_cu_provider is sized for virtual displays (e.g. 768x1024).
    // On macOS or when targeting the user's real display, the actual resolution
    // may differ (e.g. 1512x949), causing coordinate mismatches.
    if user_display_granted {
        let display_id = std::env::var("DISPLAY")
            .ok()
            .and_then(|d| d.trim_start_matches(':').parse::<u32>().ok())
            .unwrap_or(0);
        let (w, h) = query_display_resolution(display_id);
        if w > 0 && h > 0 {
            slog(session_log, |l| {
                l.info(&format!(
                    "CU display override: {}x{} (actual user display)",
                    w, h
                ))
            });
            cu_provider.set_cu_display((w, h));
        }
    }

    slog(session_log, |l| {
        l.info(&format!(
            "CU-first: {} (provider: {}, model: {})",
            types::truncate_str(task, 80),
            cu_provider.name(),
            cu_provider.model()
        ))
    });
    bus.send(event::AppEvent::PresenceLog {
        message: format!("Trying CU: {}", types::truncate_str(task, 80)),
        level: None,
        turn: None,
    });

    Some(
        run_cu_task(
            cu_provider.as_ref(),
            task,
            reference_images.to_vec(),
            frame_images.to_vec(),
            session_log,
            log_dir,
            bus,
            &proj.config.computer_use,
            None, // auto-resolve display target
            Some(session_registry),
            user_display_granted,
        )
        .await,
    )
}

/// Tear down a user display session on revoke.
///
/// Registry removal is the only part that has to complete before the
/// caller returns — once the session is out of the registry, no new
/// offer can find it. `session.stop()` then tears down the capture,
/// encoder, and clipboard tasks, which can take many seconds (each
/// awaits a thread join). We run that in the background so the
/// caller — `spawn_user_display_listener`'s `rx.recv()` loop — can
/// pick up the next event (e.g. a follow-up `UserDisplayGranted`
/// from a user who toggled off and back on) without waiting for the
/// old session's threads to exit. Before this, a toggle-off-then-on
/// cycle serialized behind `session.stop().await` — "turn on, wait
/// 20+s, turn on is instant" mapped exactly to "the old stop finally
/// finished and the listener got to the new grant".
pub(crate) async fn deactivate_user_display(
    session_registry: &display::SharedSessionRegistry,
    display_id: u32,
) {
    if let Some(session) = session_registry.write().await.remove(display_id) {
        eprintln!(
            "[user_display] Stopping display session for :{}",
            display_id
        );
        tokio::spawn(async move {
            session.stop().await;
        });
    }
}

pub(crate) fn report_user_display_capture_unavailable(
    bus: &EventBus,
    display_id: u32,
    reason: impl Into<String>,
) {
    report_user_display_capture_unavailable_with_generation(bus, display_id, None, reason);
}

fn report_user_display_capture_unavailable_with_generation(
    bus: &EventBus,
    display_id: u32,
    capture_generation: Option<String>,
    reason: impl Into<String>,
) {
    let reason = reason.into();
    eprintln!("[user_display] {reason}");
    if let Some(capture_generation) = capture_generation {
        bus.send(AppEvent::VirtualDisplayCaptureLost {
            display_id,
            capture_generation,
            reason,
        });
    } else {
        bus.send(AppEvent::DisplayCaptureLost {
            display_id,
            capture_generation: None,
            reason,
        });
    }
}

/// Arm the synthetic display backend when — and only when — the headless
/// test rig asked for it AND the scripted mock provider is the explicitly
/// selected provider.
///
/// `INTENDANT_MOCK_DISPLAY=synthetic` mirrors the mock provider's own
/// gating (`PROVIDER=mock` is never auto-selected — see
/// `provider::select_provider`): it is a test-rig knob, so it fails closed.
/// A stray or planted env var on a real-provider daemon must never be able
/// to swap real capture for a fake source, and an unrecognized value must
/// never half-arm anything — both cases log and change nothing. Called once
/// from the startup prologue, after `.env` loading and the `--provider`
/// flag override, before any display machinery exists (the Windows
/// user-display auto-activation at daemon startup included).
///
/// While armed, `display::enumerate_displays` serves the synthetic list and
/// [`activate_user_display`] constructs [`display::synthetic::SyntheticBackend`]
/// sessions — no native capture API (ScreenCaptureKit, GDI/DXGI, Media
/// Foundation, X11, Wayland/PipeWire) is touched anywhere in the process.
pub(crate) fn arm_synthetic_display_if_requested() {
    let Ok(value) = std::env::var("INTENDANT_MOCK_DISPLAY") else {
        return;
    };
    if !value.eq_ignore_ascii_case("synthetic") {
        eprintln!(
            "[display] INTENDANT_MOCK_DISPLAY={value:?} is not a recognized mode \
             (expected \"synthetic\"); ignoring"
        );
        return;
    }
    if std::env::var("PROVIDER").as_deref() != Ok("mock") {
        eprintln!(
            "[display] INTENDANT_MOCK_DISPLAY=synthetic ignored: PROVIDER=mock is not \
             active (the synthetic display backend is a mock-provider test rig and \
             fails closed without it)"
        );
        return;
    }
    eprintln!(
        "[display] synthetic display backend armed (PROVIDER=mock + \
         INTENDANT_MOCK_DISPLAY=synthetic): display enumeration and capture are \
         synthetic; no OS capture API will be touched"
    );
    display::synthetic::arm();
}

/// Handle user display grant: create a `DisplaySession` and emit
/// `DisplayReady` for the selected user display.
///
/// `target_display_id` is the intendant-stable display ID (0 = primary).
/// This wires the user's display into the same lifecycle as virtual displays —
/// the recording listener starts ffmpeg and the web dashboard shows a display slot.
///
/// `agent_visible` selects the session mode: `true` is the classic grant
/// (agents may enumerate/screenshot/drive it), `false` a private user view
/// streamed to the owner's dashboards only. When a session already exists,
/// a `true` grant **upgrades** a private view in place (the emitters of
/// agent-visible grant events are all explicit owner opt-ins — the
/// dashboard/ctl ControlMsg and the owner-surface-only MCP grant tool;
/// every implicit re-activation path first checks for an existing session
/// via `get_any` and never emits over one). A `false` request never
/// downgrades an existing shared session: taking the agent's access away
/// is an explicit revoke, not a side effect of opening a view.
pub(crate) async fn activate_user_display(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    frame_registry: Option<std::sync::Arc<tokio::sync::RwLock<frames::FrameRegistry>>>,
    target_display_id: u32,
    agent_visible: bool,
) {
    activate_user_display_inner(
        bus,
        session_registry,
        frame_registry,
        target_display_id,
        agent_visible,
        None,
    )
    .await;
}

pub(crate) async fn activate_user_display_with_capture_generation(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    frame_registry: Option<std::sync::Arc<tokio::sync::RwLock<frames::FrameRegistry>>>,
    target_display_id: u32,
    agent_visible: bool,
    capture_generation: String,
) {
    activate_user_display_inner(
        bus,
        session_registry,
        frame_registry,
        target_display_id,
        agent_visible,
        Some(capture_generation),
    )
    .await;
}

async fn activate_user_display_inner(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    frame_registry: Option<std::sync::Arc<tokio::sync::RwLock<frames::FrameRegistry>>>,
    target_display_id: u32,
    agent_visible: bool,
    capture_generation: Option<String>,
) {
    let display_id: u32 = target_display_id;
    if crate::macos_monitor::reserved_id(display_id) {
        report_user_display_capture_unavailable(bus, display_id, crate::macos_monitor::UNSUPPORTED);
        return;
    }

    // Dedupe against ANY live session — a private view is still a live
    // capture. The filtered `get` would miss it and stack a second
    // capture session onto the same display, with the visible insert
    // clobbering the private one (an accidental upgrade).
    if let Some(session) = session_registry.read().await.get_any(display_id) {
        if agent_visible && !session.agent_visible() {
            eprintln!(
                "[user_display] Display :{} upgraded from private view to agent-shared",
                display_id
            );
            session.set_agent_visible(true);
        }
        let (width, height) = session.resolution();
        eprintln!(
            "[user_display] Display :{} capture already active ({}x{}); skipping activation",
            display_id, width, height
        );
        bus.send(AppEvent::DisplayReady {
            display_id,
            width,
            height,
            agent_visible: session.agent_visible(),
        });
        return;
    }

    // Synthetic display mode (headless test rigs): serve every activation —
    // any display id, every platform — from the deterministic synthetic
    // backend and never reach a platform arm below. Armed only by
    // [`arm_synthetic_display_if_requested`]'s fail-closed gate.
    if display::synthetic::armed() {
        let backend = display::synthetic::SyntheticBackend::new();
        let session = display::DisplaySession::new(display_id, Arc::new(backend));
        session.set_agent_visible(agent_visible);
        if let Err(e) = session
            .start(
                30,
                frame_registry,
                Some(display_event_forwarder_with_generation(
                    bus.clone(),
                    capture_generation.clone(),
                )),
            )
            .await
        {
            report_user_display_capture_unavailable_with_generation(
                bus,
                display_id,
                capture_generation.clone(),
                format!("synthetic display session failed: {e}"),
            );
            return;
        }
        let (width, height) = session.resolution();
        let session = Arc::new(session);
        session.spawn_metrics_logger(Some(display_event_forwarder_with_generation(
            bus.clone(),
            capture_generation.clone(),
        )));
        session_registry.write().await.insert(display_id, session);
        bus.send(AppEvent::DisplayReady {
            display_id,
            width,
            height,
            agent_visible,
        });
        return;
    }

    #[cfg(target_os = "linux")]
    crate::linux_display_env::ensure_gui_session_env("user display activation");

    // Virtual (Xvfb) display targets connect directly to their own X server.
    // A display id in the agent virtual range with a live socket is an Xvfb
    // — agent-launched or dashboard-created — and must never fall through to
    // the user-session backends: the Wayland arm would raise a portal dialog
    // for the wrong display, and the X11 arm's xrandr lookup only knows
    // monitor ids of $DISPLAY, so it previously captured the right Xvfb only
    // when the process-wide DISPLAY happened to point at it.
    #[cfg(target_os = "linux")]
    if target_display_id != 0 && vision::virtual_display_socket_exists(target_display_id) {
        let display_str = format!(":{target_display_id}");
        let backend = match vision::virtual_display_x11_authorization(target_display_id) {
            Some(authorization) => display::x11::X11Backend::with_display_authorization(
                &display_str,
                authorization.protocol(),
                authorization.cookie(),
            ),
            None => display::x11::X11Backend::with_display(&display_str),
        };
        let backend = match backend {
            Ok(backend) => backend,
            Err(e) => {
                report_user_display_capture_unavailable_with_generation(
                    bus,
                    display_id,
                    capture_generation.clone(),
                    format!("virtual display {display_str} connect failed: {e}"),
                );
                return;
            }
        };
        let session = display::DisplaySession::new(display_id, Arc::new(backend));
        session.set_agent_visible(agent_visible);
        if let Err(e) = session
            .start(
                30,
                frame_registry.clone(),
                Some(display_event_forwarder_with_generation(
                    bus.clone(),
                    capture_generation.clone(),
                )),
            )
            .await
        {
            report_user_display_capture_unavailable_with_generation(
                bus,
                display_id,
                capture_generation.clone(),
                format!("virtual display {display_str} session failed: {e}"),
            );
            return;
        }
        let (width, height) = session.resolution();
        let session = Arc::new(session);
        session.spawn_metrics_logger(Some(display_event_forwarder_with_generation(
            bus.clone(),
            capture_generation.clone(),
        )));
        session_registry.write().await.insert(display_id, session);
        bus.send(AppEvent::DisplayReady {
            display_id,
            width,
            height,
            agent_visible,
        });
        return;
    }

    // On Wayland: create a DisplaySession with WaylandBackend.
    // Detect Wayland even when WAYLAND_DISPLAY isn't in our env (e.g. started
    // from a tty/ssh session while a graphical session is active).
    #[cfg(target_os = "linux")]
    let wayland_session_detected =
        std::env::var("WAYLAND_DISPLAY").is_ok() || detect_wayland_socket().is_some();

    #[cfg(target_os = "linux")]
    if wayland_session_detected {
        if let Some(socket) = detect_wayland_socket() {
            if std::env::var("WAYLAND_DISPLAY").is_err() {
                eprintln!(
                    "[user_display] WAYLAND_DISPLAY not set, detected socket: {}",
                    socket
                );
                std::env::set_var("WAYLAND_DISPLAY", &socket);
            }
            if std::env::var("XDG_RUNTIME_DIR").is_err() {
                let uid = crate::platform::current_uid();
                let runtime_dir = format!("/run/user/{}", uid);
                std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
            }
        }
        eprintln!("[user_display] Requesting Wayland screen capture via XDG portal...");
        eprintln!(
            "[user_display] A screen-sharing dialog should appear on the display — \
             enable Allow Remote Interaction, then approve it to enable video capture \
             and Computer Use input"
        );
        let backend = display::wayland::WaylandBackend::new();
        let session = display::DisplaySession::new(display_id, Arc::new(backend));
        session.set_agent_visible(agent_visible);
        // The portal dialog requires user interaction on the physical display.
        // If the user is accessing intendant remotely (web dashboard, SSH) they
        // may never see the dialog, so emit a status event for the dashboard to
        // surface a banner — and apply a generous timeout to avoid hanging
        // forever, falling through to X11 capture if the user never approves.
        bus.send(AppEvent::DisplayApprovalPending {
            display_id,
            backend: "wayland",
        });
        const WAYLAND_PORTAL_APPROVAL_TIMEOUT_SECS: u64 = 300;
        match tokio::time::timeout(
            std::time::Duration::from_secs(WAYLAND_PORTAL_APPROVAL_TIMEOUT_SECS),
            session.start(
                30,
                frame_registry.clone(),
                Some(display_event_forwarder(bus.clone())),
            ),
        )
        .await
        {
            Ok(Ok(())) => {
                // Use the backend's resolution (from portal), not xdpyinfo.
                let (width, height) = session.resolution();
                let session = Arc::new(session);
                session.spawn_metrics_logger(Some(display_event_forwarder(bus.clone())));
                session_registry.write().await.insert(display_id, session);
                bus.send(AppEvent::DisplayReady {
                    display_id,
                    width,
                    height,
                    agent_visible,
                });
                return;
            }
            Ok(Err(e)) => {
                report_user_display_capture_unavailable(
                    bus,
                    display_id,
                    format!(
                        "Wayland portal activation failed: {e}. Re-request user display access \
                         and approve the GNOME portal with Allow Remote Interaction enabled."
                    ),
                );
                return;
            }
            Err(_) => {
                report_user_display_capture_unavailable(
                    bus,
                    display_id,
                    format!(
                        "Wayland portal timed out after {WAYLAND_PORTAL_APPROVAL_TIMEOUT_SECS}s \
                         (screen-sharing dialog was not approved). Re-request user display access \
                         and approve the GNOME portal with Allow Remote Interaction enabled."
                    ),
                );
                return;
            }
        }
    }

    // X11: detect display and create a DisplaySession with X11Backend.
    #[cfg(target_os = "linux")]
    {
        let has_x11 = std::env::var("DISPLAY").is_ok() || vision::detect_x11_display().is_some();
        if has_x11 {
            // Ensure DISPLAY is set for downstream X11 capture/input paths.
            if std::env::var("DISPLAY").is_err() {
                if let Some(d) = vision::detect_x11_display() {
                    std::env::set_var("DISPLAY", &d);
                }
            }
            // If a specific display was requested, look it up from xrandr
            // enumeration and use X11Backend::with_display() for the
            // matching X display string (e.g. ":0", ":1").
            let backend = if target_display_id != 0 {
                let displays = display::enumerate_displays().await;
                if let Some(info) = displays.iter().find(|d| d.id == target_display_id) {
                    eprintln!(
                        "[user_display] X11: requested display_id={}, matched '{}'",
                        target_display_id, info.name,
                    );
                    // X11 monitors share the same DISPLAY string -- the
                    // root window spans all monitors.  The enumerated
                    // displays from xrandr are sub-regions of the same
                    // root.  We still create a standard backend capturing
                    // the root window; the per-monitor distinction is used
                    // for coordinate mapping in the CU layer.
                    display::x11::X11Backend::new()
                        .map_err(|e| eprintln!("[user_display] X11 backend failed: {}", e))
                } else {
                    eprintln!(
                        "[user_display] X11: display_id={} not found, falling back to default",
                        target_display_id,
                    );
                    display::x11::X11Backend::new()
                        .map_err(|e| eprintln!("[user_display] X11 backend failed: {}", e))
                }
            } else {
                display::x11::X11Backend::new()
                    .map_err(|e| eprintln!("[user_display] X11 backend failed: {}", e))
            };
            if let Ok(backend) = backend {
                let session = display::DisplaySession::new(display_id, Arc::new(backend));
                session.set_agent_visible(agent_visible);
                if let Err(e) = session
                    .start(
                        30,
                        frame_registry.clone(),
                        Some(display_event_forwarder(bus.clone())),
                    )
                    .await
                {
                    eprintln!("[user_display] X11 display session failed: {}", e);
                } else {
                    if wayland_session_detected && x11_fallback_session_is_all_black(&session).await
                    {
                        session.stop().await;
                        report_user_display_capture_unavailable(
                            bus,
                            display_id,
                            "Wayland portal was not approved and X11 fallback captured an \
                             all-black rootless Xwayland frame. Approve the screen-sharing \
                             portal for the user session, or target a virtual Xvfb display \
                             for headed harness work."
                                .to_string(),
                        );
                        return;
                    }
                    let (width, height) = session.resolution();
                    let session = Arc::new(session);
                    session.spawn_metrics_logger(Some(display_event_forwarder(bus.clone())));
                    session_registry.write().await.insert(display_id, session);
                    bus.send(AppEvent::DisplayReady {
                        display_id,
                        width,
                        height,
                        agent_visible,
                    });
                    return;
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        // If a specific display was requested, resolve its platform_id (CGDisplayID)
        // from the enumerated list; macOS window entries are synthetic display
        // IDs whose platform_id is the CGWindowID.
        let backend = if target_display_id != 0 {
            let displays = display::enumerate_displays().await;
            if let Some(info) = displays.iter().find(|d| d.id == target_display_id) {
                match info.kind {
                    display::DisplayInfoKind::Display => {
                        display::macos::MacOSBackend::with_display_id(info.platform_id as u32)
                    }
                    display::DisplayInfoKind::Window => {
                        display::macos::MacOSBackend::with_window_id(info.platform_id as u32)
                    }
                }
            } else if let Some(window_id) =
                display::macos::window_id_from_display_id(target_display_id)
            {
                display::macos::MacOSBackend::with_window_id(window_id)
            } else {
                report_user_display_capture_unavailable(
                    bus,
                    display_id,
                    format!("display {target_display_id} is not available on this Mac"),
                );
                return;
            }
        } else {
            display::macos::MacOSBackend::new()
        };
        let session = display::DisplaySession::new(display_id, Arc::new(backend));
        session.set_agent_visible(agent_visible);
        if let Err(e) = session
            .start(
                30,
                frame_registry,
                Some(display_event_forwarder(bus.clone())),
            )
            .await
        {
            report_user_display_capture_unavailable(
                bus,
                display_id,
                format!("macOS display session failed: {e}"),
            );
            return;
        } else {
            let (width, height) = session.resolution();
            let session = Arc::new(session);
            session.spawn_metrics_logger(Some(display_event_forwarder(bus.clone())));
            session_registry.write().await.insert(display_id, session);
            bus.send(AppEvent::DisplayReady {
                display_id,
                width,
                height,
                agent_visible,
            });
            return;
        }
    }

    #[cfg(target_os = "windows")]
    {
        // If a specific display was requested, resolve its platform_id (DXGI
        // output ordinal) from the enumerated list; otherwise capture the
        // primary output. Mirrors the macOS arm.
        let backend = if target_display_id != 0 {
            let displays = display::enumerate_displays().await;
            if let Some(info) = displays.iter().find(|d| d.id == target_display_id) {
                display::windows::WindowsBackend::with_output_index(info.platform_id as u32)
            } else {
                report_user_display_capture_unavailable(
                    bus,
                    display_id,
                    format!("display {target_display_id} is not available on this Windows host"),
                );
                return;
            }
        } else {
            display::windows::WindowsBackend::new()
        };
        let session = display::DisplaySession::new(display_id, Arc::new(backend));
        session.set_agent_visible(agent_visible);
        if let Err(e) = session
            .start(
                30,
                frame_registry,
                Some(display_event_forwarder(bus.clone())),
            )
            .await
        {
            report_user_display_capture_unavailable(
                bus,
                display_id,
                format!("Windows display session failed: {e}"),
            );
            return;
        } else {
            let (width, height) = session.resolution();
            let session = Arc::new(session);
            session.spawn_metrics_logger(Some(display_event_forwarder(bus.clone())));
            session_registry.write().await.insert(display_id, session);
            bus.send(AppEvent::DisplayReady {
                display_id,
                width,
                height,
                agent_visible,
            });
            return;
        }
    }

    #[allow(unreachable_code)]
    {
        report_user_display_capture_unavailable(
            bus,
            display_id,
            "no supported display backend detected",
        );
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn x11_fallback_session_is_all_black(session: &display::DisplaySession) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if let Some(frame) = session.latest_frame().await {
            return !frame_has_visible_rgb(&frame);
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn frame_has_visible_rgb(frame: &display::Frame) -> bool {
    if frame.width == 0 || frame.height == 0 || frame.stride == 0 {
        return false;
    }
    let row_bytes = frame.width as usize * 4;
    let stride = frame.stride as usize;
    if stride < row_bytes || frame.data.len() < stride.saturating_mul(frame.height as usize) {
        return false;
    }

    let total_pixels = frame.width as usize * frame.height as usize;
    let step = (total_pixels / 4096).max(1);
    let mut pixel_index = 0usize;
    for y in 0..frame.height as usize {
        let row = y * stride;
        for x in 0..frame.width as usize {
            if pixel_index.is_multiple_of(step) {
                let px = row + x * 4;
                if frame.data[px] > 3 || frame.data[px + 1] > 3 || frame.data[px + 2] > 3 {
                    return true;
                }
            }
            pixel_index += 1;
        }
    }
    false
}

/// Auto-register the Windows desktop as an active display at web-daemon
/// startup, so the dashboard's Video tab streams it on connect — no grant
/// click and no running agent required.
///
/// On macOS and Linux the screen is shared behind a consent gate (TCC, the
/// Wayland portal dialog) or a virtual display is launched on demand, so
/// those platforms keep activating the user display only on an explicit
/// grant. Windows has no such per-session consent step: in the headless /
/// RDP server scenario the existing desktop *is* the always-on stream, and
/// the OS-level capture permission is implicit. We therefore mirror the
/// macOS *end state* (a live `DisplaySession` already in the registry, so a
/// fresh browser connect replays `display_ready` and auto-streams) by
/// activating display 0 up front, reusing the same [`activate_user_display`]
/// machinery — which on Windows captures the existing desktop via
/// `WindowsBackend` (DXGI Desktop Duplication), NOT a virtual Xvfb display.
///
/// The autonomy grant flag is set to match a real grant, so the dashboard's
/// "your display" toggle, CU display targeting, and agent subprocesses
/// (which receive the grant on their env at the runtime spawn boundary) all
/// observe a consistent "granted" state. Activation degrades gracefully —
/// if the capture backend can't start (no interactive desktop, etc.)
/// `activate_user_display` logs and returns without registering, leaving
/// the dashboard at "No displays active" rather than failing startup.
#[cfg(target_os = "windows")]
pub(crate) async fn auto_activate_windows_user_display(
    bus: &EventBus,
    session_registry: &display::SharedSessionRegistry,
    frame_registry: Option<std::sync::Arc<tokio::sync::RwLock<frames::FrameRegistry>>>,
    autonomy: &SharedAutonomy,
) {
    eprintln!("[user_display] Windows: auto-registering desktop as active display (display 0)");
    {
        let mut guard = autonomy.write().await;
        guard.user_display_granted = true;
    }
    activate_user_display(bus, session_registry, frame_registry, 0, true).await;
}

/// Detect a Wayland compositor socket even when WAYLAND_DISPLAY is not set.
/// Checks /run/user/<uid>/ for wayland-* sockets.
#[cfg(target_os = "linux")]
pub(crate) fn detect_wayland_socket() -> Option<String> {
    let uid = crate::platform::current_uid();
    let runtime_dir = format!("/run/user/{}", uid);
    let entries = std::fs::read_dir(&runtime_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Match "wayland-0", "wayland-1", etc. but not ".lock" files
        if name.starts_with("wayland-")
            && !name.ends_with(".lock")
            && entry.file_type().ok().is_some_and(|ft| {
                use std::os::unix::fs::FileTypeExt;
                ft.is_socket() || ft.is_file()
            })
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Parse a display target string from the presence model into a `DisplayTarget`.
///
/// Accepts "user_session" for the user's display, or ":<N>" / "<N>" for virtual.
/// `user_display_granted` is the autonomy guard's grant state, used only by
/// the unrecognized-string fallback resolution.
pub(crate) fn parse_display_target_str(
    s: &str,
    user_display_granted: bool,
) -> Result<computer_use::DisplayTarget, String> {
    if crate::macos_monitor::reserved(s) {
        return Err(crate::macos_monitor::UNSUPPORTED.into());
    }
    Ok(match s.trim() {
        "user_session" | "user" | ":0" | "0" => computer_use::DisplayTarget::UserSession,
        other => {
            let num_str = other.trim_start_matches(':');
            if let Ok(id) = num_str.parse::<u32>() {
                if id == 0 {
                    computer_use::DisplayTarget::UserSession
                } else {
                    computer_use::DisplayTarget::Virtual { id }
                }
            } else {
                // Unrecognized — fall back to auto-resolve
                resolve_cu_display_target(user_display_granted)
            }
        }
    })
}

/// Resolve the display target for CU actions.
///
/// If user display access is granted (`user_display_granted`, read from the
/// autonomy guard by the caller) and the current DISPLAY is `:0` (or unset,
/// indicating no virtual display was launched), returns `UserSession`.
/// Otherwise returns `Virtual` with the current display ID. On macOS, always
/// returns `UserSession` when DISPLAY is unset (no Xvfb).
pub(crate) fn resolve_cu_display_target(user_display_granted: bool) -> computer_use::DisplayTarget {
    let display_id: Option<u32> = std::env::var("DISPLAY")
        .ok()
        .and_then(|d| d.trim_start_matches(':').parse().ok());

    let user_granted = user_display_granted;

    match display_id {
        // DISPLAY is :0 and user granted → target user session
        Some(0) if user_granted => computer_use::DisplayTarget::UserSession,
        // DISPLAY is set to a virtual display
        Some(id) => computer_use::DisplayTarget::Virtual { id },
        // No DISPLAY set — if user granted, target their session; else default virtual
        None if user_granted => computer_use::DisplayTarget::UserSession,
        // macOS has no Xvfb — native display is always the target
        None if cfg!(target_os = "macos") => computer_use::DisplayTarget::UserSession,
        None => computer_use::DisplayTarget::Virtual { id: 99 },
    }
}

/// Resolve native computer-use for one agent-loop session. A session-owned
/// Xvfb is authoritative even when the daemon process still carries an
/// ambient `DISPLAY` selected for a different session.
fn resolve_cu_display_target_for_session(
    user_display_granted: bool,
    session_virtual_display_id: Option<u32>,
) -> computer_use::DisplayTarget {
    match session_virtual_display_id {
        Some(id) => computer_use::DisplayTarget::Virtual { id },
        None => resolve_cu_display_target(user_display_granted),
    }
}

/// Maximum turns for an ephemeral CU task before giving up.
pub(crate) const CU_TASK_MAX_TURNS: usize = 20;

/// Result of an ephemeral CU task.
pub(crate) enum CuTaskResult {
    /// Task completed by the CU agent.
    Completed(Box<LoopStats>),
    /// CU agent determined this isn't a display task; escalate to the full agent.
    Escalate { task: String },
}

/// Run an ephemeral computer-use task with minimal context.
///
/// Creates a lightweight conversation (no project context, skills, or knowledge),
/// runs the CU model for a few turns until the task is done, and returns.
/// `user_display_granted` is the autonomy guard's grant state, read by the
/// caller when the task is dispatched.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_cu_task(
    provider: &dyn provider::ChatProvider,
    task: &str,
    reference_images: Vec<conversation::ImageData>,
    context_images: Vec<conversation::ImageData>,
    session_log: &SharedSessionLog,
    log_dir: &std::path::Path,
    bus: &event::EventBus,
    cu_config: &project::ComputerUseConfig,
    target_override: Option<computer_use::DisplayTarget>,
    session_registry: Option<&display::SharedSessionRegistry>,
    user_display_granted: bool,
) -> Result<CuTaskResult, CallerError> {
    // Owned form for execute_actions, which wants `&Option<_>`.
    let session_registry = session_registry.cloned();
    let mut stats = LoopStats::default();
    let mut cu_counter = 0u64;
    let backend = computer_use::DisplayBackend::from_config(&cu_config.backend);

    let display_target =
        target_override.unwrap_or_else(|| resolve_cu_display_target(user_display_granted));

    // Live action-visualization lane for the dashboard (ephemeral events;
    // the session log below stays the durable trace).
    let cu_observer = bus.cu_action_observer(session_log_id(session_log));

    // CU-first system prompt: handle display tasks or escalate
    let system_prompt =
        "You are a fast computer-use agent. You can see and interact with a desktop display.\n\n\
        ROUTING:\n\
        - If the task involves the display (clicking, typing, scrolling, pressing buttons, \
          opening apps, interacting with GUI elements), handle it with your computer use tools.\n\
        - If the task is NOT about the display (coding, file editing, research, shell commands, \
          git, debugging, questions), call escalate_to_agent with the task description.\n\
        - If no display screenshot is provided below, call escalate_to_agent immediately.\n\n\
        WHEN HANDLING DISPLAY TASKS:\n\
        1. Examine the screenshot to identify target elements\n\
        2. Perform the required actions\n\
        3. Take a verification screenshot\n\
        4. Respond with DONE and a one-sentence summary\n\n\
        RULES:\n\
        - Perform ONLY the requested task, nothing else.\n\
        - Once done, STOP. Do not take additional actions.\n\
        - Be precise with coordinates. Act efficiently."
            .to_string();

    // No display frames at all → escalate immediately without API call
    if reference_images.is_empty() && context_images.is_empty() {
        slog(session_log, |l| {
            l.info("CU: no display frames available, escalating")
        });
        return Ok(CuTaskResult::Escalate {
            task: task.to_string(),
        });
    }

    let ref_image_count = reference_images.len();
    let mut conv = Conversation::new(system_prompt, provider.context_window());

    // Inject reference frames
    if !reference_images.is_empty() {
        conv.add_user_with_images(
            MessageProvenance::SystemInjection,
            "The user was looking at this screen when they made their request:".to_string(),
            reference_images,
        );
        conv.add_assistant(
            "I can see the reference screen. I'll compare this with the current state.".to_string(),
        );
    }

    // Inject context images
    if !context_images.is_empty() {
        conv.add_user_with_images(
            MessageProvenance::SystemInjection,
            "Additional context:".to_string(),
            context_images,
        );
        conv.add_assistant("Noted.".to_string());
    }

    // Add the task
    conv.add_user(MessageProvenance::Task, task.to_string());

    slog(session_log, |l| {
        l.cu_task_start(
            task,
            provider.name(),
            provider.model(),
            provider.cu_enabled(),
            provider.cu_display(),
            ref_image_count,
        )
    });

    for turn in 1..=CU_TASK_MAX_TURNS {
        stats.turns = turn;

        slog(session_log, |l| {
            l.info(&format!("CU turn {} starting", turn))
        });

        let response = provider
            .chat_stream(conv.messages(), &|event| {
                if let provider::StreamEvent::Delta(ref delta) = event {
                    bus.send(AppEvent::PresenceLog {
                        message: format!("[CU] {}", delta),
                        level: None,
                        turn: Some(turn),
                    });
                }
            })
            .await?;

        conv.set_usage(response.usage.clone());

        // Log structured CU turn
        {
            let mut actions_desc: Vec<String> = response
                .cu_calls
                .iter()
                .flat_map(|cu| cu.actions.iter().map(|a| format!("{:?}", a)))
                .collect();
            for tc in &response.tool_calls {
                actions_desc.push(format!(
                    "{}({})",
                    tc.name,
                    types::truncate_str(&tc.arguments, 100)
                ));
            }
            slog(session_log, |l| {
                l.cu_turn(
                    turn,
                    response.content.len(),
                    response.cu_calls.len(),
                    response.tool_calls.len(),
                    response.usage.prompt_tokens,
                    response.usage.completion_tokens,
                    &actions_desc,
                )
            });
        }
        if !response.content.is_empty() {
            slog(session_log, |l| {
                l.info(&format!(
                    "CU turn {} text: {}",
                    turn,
                    types::truncate_str(&response.content, 500)
                ))
            });
        }
        // Check for escalation before processing anything else
        if let Some(esc_call) = response
            .tool_calls
            .iter()
            .find(|tc| tc.name == "escalate_to_agent")
        {
            let args: serde_json::Value =
                serde_json::from_str(&esc_call.arguments).unwrap_or_default();
            let escalated_task = args["task"].as_str().unwrap_or(task).to_string();
            slog(session_log, |l| {
                l.cu_task_error("escalated", Some(&escalated_task))
            });
            return Ok(CuTaskResult::Escalate {
                task: escalated_task,
            });
        }

        // Handle unrecognized function tool calls: return error results so the
        // model knows these tools are not available in CU mode.
        let non_escalate_tools: Vec<_> = response
            .tool_calls
            .iter()
            .filter(|tc| tc.name != "escalate_to_agent")
            .collect();
        if !non_escalate_tools.is_empty() {
            let refs: Vec<conversation::ToolCallRef> = non_escalate_tools
                .iter()
                .map(|tc| conversation::ToolCallRef {
                    id: tc.id.clone(),
                    call_id: tc.id.clone(),
                    name: tc.name.clone(),
                    arguments: tc.arguments.clone(),
                })
                .collect();
            conv.add_assistant_tool_calls(
                response.content.clone(),
                refs,
                response.raw_output.clone(),
            );
            for tc in &non_escalate_tools {
                slog(session_log, |l| {
                    l.warn(&format!(
                        "CU turn {}: unrecognized tool '{}' — returning error result",
                        turn, tc.name
                    ))
                });
                conv.add_tool_result(
                    &tc.id,
                    &tc.name,
                    &format!(
                        "Error: tool '{}' is not available in computer-use mode. \
                         Use your native computer use actions (click, type, scroll, screenshot) \
                         or call escalate_to_agent to hand off to the coding agent.",
                        tc.name
                    ),
                );
            }
            continue; // let model see the error results
        }

        // Check for task completion
        let content_lower = response.content.to_lowercase();
        let is_done = content_lower.contains("done")
            && response.cu_calls.is_empty()
            && response.tool_calls.is_empty();

        // Store assistant message
        if !response.cu_calls.is_empty() {
            // CU calls: store as assistant with tool call refs
            let refs: Vec<conversation::ToolCallRef> = response
                .cu_calls
                .iter()
                .map(|cu| conversation::ToolCallRef {
                    id: cu.call_id.clone(),
                    call_id: cu.call_id.clone(),
                    name: "computer".to_string(),
                    arguments: String::new(),
                })
                .collect();
            conv.add_assistant_tool_calls(
                response.content.clone(),
                refs,
                response.raw_output.clone(),
            );
        } else {
            conv.add_assistant(response.content.clone());
        }

        if is_done {
            let summary = types::truncate_str(&response.content, 200);
            slog(session_log, |l| l.cu_task_complete(turn, true, summary));
            break;
        }

        // Execute CU calls
        if !response.cu_calls.is_empty() {
            for cu_call in &response.cu_calls {
                slog(session_log, |l| {
                    l.info(&format!(
                        "CU turn {}: {} action(s)",
                        turn,
                        cu_call.actions.len()
                    ))
                });

                // Provider CU protocols expect a screenshot in every result:
                // the native loop always observes with pixels.
                let outcome = computer_use::execute_actions(
                    &cu_call.actions,
                    display_target,
                    backend,
                    log_dir,
                    &mut cu_counter,
                    &session_registry,
                    None,
                    user_display_granted,
                    Some(&cu_observer),
                    computer_use::CuExecOptions::default(),
                )
                .await;

                let last_screenshot = outcome.last_screenshot();
                let output =
                    computer_use::summarize_results_for_model(&cu_call.actions, &outcome.results);
                slog(session_log, |l| {
                    l.info(&format!("CU batch: {}", outcome.metrics_line()))
                });

                if let Some(screenshot) = last_screenshot {
                    let images = vec![conversation::ImageData {
                        media_type: "image/png".to_string(),
                        data: screenshot.base64_png.clone(),
                    }];
                    conv.add_cu_result(&cu_call.call_id, &output, images);
                } else {
                    conv.add_cu_result(&cu_call.call_id, &output, vec![]);
                }
            }
            continue; // next turn — let model see the results
        }

        // No CU calls and not done — model may be thinking or confused
        if response.cu_calls.is_empty() && response.tool_calls.is_empty() && !is_done {
            slog(session_log, |l| {
                l.cu_task_error(
                    &format!("CU turn {}: no actions returned (text-only response)", turn),
                    None,
                )
            });
        }
        if turn >= CU_TASK_MAX_TURNS {
            slog(session_log, |l| {
                l.cu_task_error("CU task hit max turns", None)
            });
        }
    }

    Ok(CuTaskResult::Completed(Box::new(stats)))
}

/// Execute native computer-use tool calls via the platform-native executor
/// and add results (with screenshots) to the conversation.
/// Handle native `shared_view` tool calls: dashboard visibility into
/// agent-owned displays (sandboxes, VMs, virtual displays). Sharing the
/// user's own screen is explicit opt-in — unlike the MCP path, this handler
/// refuses to flip the display grant itself and instead tells the model the
/// user must grant the display first; input authority is only ever granted
/// by the user from the dashboard.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_shared_view_calls(
    shared_view_calls: &[(String, serde_json::Value)],
    conversation: &mut conversation::Conversation,
    bus: &EventBus,
    autonomy: &SharedAutonomy,
    session_registry: Option<&display::SharedSessionRegistry>,
    session_id: Option<String>,
    log_dir: &std::path::Path,
    cu_counter: &mut u64,
    session_log: &SharedSessionLog,
) {
    for (call_id, args) in shared_view_calls {
        let action = args
            .get("action")
            .and_then(|a| a.as_str())
            .unwrap_or_default();
        let display_target = args
            .get("display_target")
            .and_then(|s| s.as_str())
            .map(str::to_string);
        let reason = args
            .get("reason")
            .and_then(|s| s.as_str())
            .map(str::to_string);
        let region = args.get("region").and_then(|r| {
            Some(mcp::normalize_shared_view_region_xywh(
                r.get("x")?.as_f64()?,
                r.get("y")?.as_f64()?,
                r.get("width")?.as_f64()?,
                r.get("height")?.as_f64()?,
            ))
        });

        // The user's own screen is an explicit opt-in path: require the
        // existing display grant instead of flipping it from a tool call.
        // Only display-exposing verbs gate — focus/input/hide operate on
        // whatever view is already shown. The cleanup verbs (hide,
        // focus_clear) never auto-resolve a display: they retract
        // presentation state wherever it is.
        let user_display_granted = autonomy.read().await.user_display_granted;
        let resolved = match mcp::resolve_concrete_shared_view_target(display_target, None) {
            Ok(target) => target,
            Err(error) => {
                conversation.add_tool_result(call_id, "shared_view", &error);
                continue;
            }
        }
        .or_else(|| {
            if matches!(action, "hide" | "focus_clear") {
                None
            } else {
                Some(mcp::concrete_shared_view_target(resolve_cu_display_target(
                    user_display_granted,
                )))
            }
        });
        let resolved_target = resolved.as_ref().map(|(target, _)| target.clone());
        let display_id = resolved.map(|(_, id)| id);
        let label = mcp::shared_view_target_label(display_id, resolved_target.as_deref());

        let effective_user_display = match display_id {
            Some(0) => true,
            Some(_) => false,
            None => false,
        };
        if matches!(action, "show" | "capture") && effective_user_display && !user_display_granted {
            conversation.add_tool_result(
                call_id,
                "shared_view",
                "Error: sharing the user's own screen (user_session) is an explicit opt-in — \
                 the user must grant their display first (dashboard grant or \
                 grant_user_display). Share an agent-owned display instead, e.g. \
                 display_target \"99\" for the virtual display you are working on.",
            );
            continue;
        }

        let emit = |action: &str, note: Option<String>| AppEvent::SharedView {
            session_id: session_id.clone(),
            action: action.to_string(),
            display_target: resolved_target.clone(),
            display_id,
            reason: reason.clone(),
            region: region.clone(),
            note,
        };

        let output = match action {
            "show" => {
                // (Re)activate a granted user display whose session is gone;
                // the grant listener owns the platform work. `get_any`: a
                // private user view is still a live session — re-emitting a
                // grant over it would upgrade it to agent-visible from an
                // agent tool call, which only explicit owner grants may do.
                if display_id == Some(0) {
                    let session_missing = match session_registry {
                        Some(registry) => registry.read().await.get_any(0).is_none(),
                        None => false,
                    };
                    if session_missing {
                        bus.send(AppEvent::UserDisplayGranted {
                            display_id: 0,
                            agent_visible: true,
                        });
                    }
                }
                bus.send(emit("show", None));
                format!("Shared view shown for {label} — the dashboard is now streaming it.")
            }
            "focus" => match region {
                Some(_) => {
                    bus.send(emit("focus", None));
                    format!("Focus highlighted on {label}.")
                }
                None => "Error: focus requires a region {x, y, width, height} with 0.0-1.0 \
                         fractions."
                    .to_string(),
            },
            "capture" => {
                bus.send(emit("capture", None));
                let target = match display_id {
                    Some(0) => computer_use::DisplayTarget::UserSession,
                    Some(id) => computer_use::DisplayTarget::Virtual { id },
                    None => resolve_cu_display_target(user_display_granted),
                };
                let screenshot_dir = log_dir.join("screenshots");
                let _ = std::fs::create_dir_all(&screenshot_dir);
                let registry = session_registry.cloned();
                let capture_observer = bus.cu_action_observer(session_id.clone());
                let outcome = computer_use::execute_actions(
                    &[computer_use::CuAction::Screenshot],
                    target,
                    computer_use::DisplayBackend::detect(),
                    &screenshot_dir,
                    cu_counter,
                    &registry,
                    None,
                    user_display_granted,
                    Some(&capture_observer),
                    computer_use::CuExecOptions::default(),
                )
                .await;
                let results = outcome.results;
                match results.first().and_then(|r| r.screenshot.as_ref()) {
                    Some(shot) => {
                        let images = vec![conversation::ImageData {
                            media_type: "image/png".to_string(),
                            data: shot.base64_png.clone(),
                        }];
                        conversation.add_tool_result_with_images(
                            call_id,
                            "shared_view",
                            &format!("Captured the current frame of {label}."),
                            images,
                        );
                        continue;
                    }
                    None => format!(
                        "Error: no frame available for {label}: {}",
                        results
                            .first()
                            .and_then(|r| r.error.as_deref())
                            .unwrap_or("unknown capture failure")
                    ),
                }
            }
            "input" => {
                // `input` is the tool-call vocabulary; the browser event
                // vocabulary is `input_request` (shared with the MCP path).
                // Keeping that boundary canonical makes the dashboard show
                // its user-clicked Take input affordance without granting
                // authority automatically.
                bus.send(emit("input_request", None));
                format!(
                    "Input authority requested for {label}. The user must accept from the \
                     dashboard control — continue only after they take over or respond."
                )
            }
            "focus_clear" => {
                // Cleanup verb like hide: no display gate — it only retracts
                // presentation state and must work after the annotated
                // content (or the display grant) is already gone.
                bus.send(emit("focus_clear", None));
                "Focus highlight cleared; the shared view stays open.".to_string()
            }
            "hide" => {
                bus.send(emit("hide", None));
                "Shared view dismissed.".to_string()
            }
            other => format!(
                "Error: unknown shared_view action '{other}' — use show, focus, focus_clear, \
                 capture, input, or hide."
            ),
        };
        slog(session_log, |l| {
            l.info(&format!("shared_view {action}: {label}"))
        });
        conversation.add_tool_result(call_id, "shared_view", &output);
    }
}

/// `session_virtual_display_id`, when present, is the Xvfb owned by this
/// agent-loop session and overrides daemon-wide display discovery.
/// `user_display_granted` is the autonomy guard's grant state, read by the
/// caller before dispatching the batch. `cu_observer` feeds the dashboard's
/// live action-visualization lane (`None` disables emission).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_cu_calls(
    cu_calls: &[computer_use::CuToolCall],
    conversation: &mut conversation::Conversation,
    cu_display: Option<(u32, u32)>,
    session_virtual_display_id: Option<u32>,
    log_dir: &std::path::Path,
    counter: &mut u64,
    session_log: &SharedSessionLog,
    session_registry: Option<&display::SharedSessionRegistry>,
    user_display_granted: bool,
    cu_observer: Option<&computer_use::CuActionObserver>,
) {
    // Owned form for execute_actions, which wants `&Option<_>`.
    let session_registry = session_registry.cloned();
    let display_target = if cu_display.is_some() || session_virtual_display_id.is_some() {
        resolve_cu_display_target_for_session(user_display_granted, session_virtual_display_id)
    } else {
        // No CU display configured — resolve availability-aware, but
        // never auto-target the user's desktop from the model-driven
        // loop without the user-display grant (the same gating as
        // resolve_cu_display_target above): ungranted, keep the
        // conventional virtual display, whose failure is actionable.
        match computer_use::default_display_target(&session_registry).await {
            computer_use::DisplayTarget::UserSession if !user_display_granted => {
                computer_use::DisplayTarget::Virtual { id: 99 }
            }
            target => target,
        }
    };

    for cu_call in cu_calls {
        // Build human-readable description of CU actions
        let action_descs: Vec<String> = cu_call
            .actions
            .iter()
            .map(|a| match a {
                computer_use::CuAction::Click { x, y, button } => {
                    format!("click({},{} {:?})", x, y, button)
                }
                computer_use::CuAction::DoubleClick { x, y, .. } => {
                    format!("double_click({},{})", x, y)
                }
                computer_use::CuAction::Type { text } => {
                    format!("type(\"{}\")", types::truncate_str(text, 50))
                }
                computer_use::CuAction::Key { key } => format!("key({})", key),
                computer_use::CuAction::Scroll {
                    x,
                    y,
                    direction,
                    amount,
                } => format!("scroll({},{} {:?} {})", x, y, direction, amount),
                computer_use::CuAction::MoveMouse { x, y } => format!("move({},{})", x, y),
                computer_use::CuAction::Drag {
                    start_x,
                    start_y,
                    end_x,
                    end_y,
                } => format!("drag({},{}->{},{})", start_x, start_y, end_x, end_y),
                computer_use::CuAction::TripleClick { x, y, .. } => {
                    format!("triple_click({},{})", x, y)
                }
                computer_use::CuAction::MouseDown { x, y, .. } => {
                    format!("mouse_down({},{})", x, y)
                }
                computer_use::CuAction::MouseUp { x, y, .. } => format!("mouse_up({},{})", x, y),
                computer_use::CuAction::Paste { text } => {
                    format!("paste(\"{}\")", types::truncate_str(text, 50))
                }
                computer_use::CuAction::HoldKey { key, ms } => {
                    format!("hold_key({},{}ms)", key, ms)
                }
                computer_use::CuAction::Zoom {
                    x,
                    y,
                    width,
                    height,
                } => format!("zoom({},{} {}x{})", x, y, width, height),
                computer_use::CuAction::Screenshot => "screenshot".to_string(),
                computer_use::CuAction::Wait { ms } => format!("wait({}ms)", ms),
            })
            .collect();
        let desc = action_descs.join(" → ");
        slog(session_log, |l| l.info(&format!("CU: {}", desc)));

        let backend = computer_use::DisplayBackend::detect();
        // Provider CU protocols expect a screenshot in every result: the
        // native loop always observes with pixels.
        let outcome = computer_use::execute_actions(
            &cu_call.actions,
            display_target,
            backend,
            log_dir,
            counter,
            &session_registry,
            None,
            user_display_granted,
            cu_observer,
            computer_use::CuExecOptions::default(),
        )
        .await;

        // Find the last screenshot from results
        let last_screenshot = outcome.last_screenshot();
        let output = computer_use::summarize_results_for_model(&cu_call.actions, &outcome.results);
        slog(session_log, |l| {
            l.info(&format!("CU batch: {}", outcome.metrics_line()))
        });

        if let Some(screenshot) = last_screenshot {
            let images = vec![conversation::ImageData {
                media_type: "image/png".to_string(),
                data: screenshot.base64_png.clone(),
            }];
            conversation.add_cu_result(&cu_call.call_id, &output, images);
        } else {
            conversation.add_cu_result(&cu_call.call_id, &output, vec![]);
        }
    }
}
