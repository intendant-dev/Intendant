//! The `post_session_note` tool: a display-only note (text + optional
//! images) an agent posts into its own session transcript.
//!
//! Presentation rail only — the note is broadcast as
//! [`AppEvent::SessionNote`], rendered live by the dashboard, and persisted
//! to the session log for replay; it is **never** injected into any model
//! conversation (that path is [`crate::event::ContextInjection`]).
//!
//! Images arrive as base64 in the tool arguments (a sandboxed supervised
//! agent must not be able to make the unsandboxed daemon read arbitrary
//! file paths, so there deliberately is no path form), are committed into
//! the calling session's upload store, and travel onward as *references*
//! (`/api/session/current/uploads/<id>/raw`) — never inline bytes on the
//! WebSocket or in the session log.

use super::*;

/// Maximum note text size. Notes are transcript annotations, not documents.
pub(crate) const SESSION_NOTE_MAX_TEXT_BYTES: usize = 16 * 1024;
/// Maximum number of images per note.
pub(crate) const SESSION_NOTE_MAX_IMAGES: usize = 6;
/// Maximum decoded size of a single image.
pub(crate) const SESSION_NOTE_MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum total decoded image bytes per call. Sized so the base64
/// encoding (4/3 overhead) plus text and JSON-RPC framing always fits
/// under the `POST /mcp` body cap — pinned by a test below.
pub(crate) const SESSION_NOTE_MAX_TOTAL_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of audio clips per note.
pub(crate) const SESSION_NOTE_MAX_AUDIO: usize = 4;
/// Maximum decoded size of a single audio clip.
pub(crate) const SESSION_NOTE_MAX_AUDIO_BYTES: usize = 8 * 1024 * 1024;
/// Maximum combined decoded media bytes (images + audio) per call. Sized so
/// the base64 encoding (4/3 overhead ≈ 13.3 MB) plus text and JSON-RPC
/// framing fits comfortably under the 16 MB `MCP_BODY_CAP_BYTES`.
pub(crate) const SESSION_NOTE_MAX_TOTAL_MEDIA_BYTES: usize = 10 * 1024 * 1024;

/// Raster image MIME types a note may attach. SVG remains deliberately
/// excluded as defense in depth for preview consumers. The `/raw` route
/// forces attachment disposition and disables MIME sniffing, so even a
/// stored active document cannot execute in the daemon origin.
const SESSION_NOTE_ALLOWED_MIME: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
];

/// Audio MIME types a note may attach.
const SESSION_NOTE_ALLOWED_AUDIO_MIME: [&str; 7] = [
    "audio/wav",
    "audio/mpeg",
    "audio/ogg",
    "audio/flac",
    "audio/mp4",
    "audio/aac",
    "audio/webm",
];

#[derive(Debug)]
pub(crate) struct DecodedSessionNoteImage {
    pub(crate) name: String,
    pub(crate) mime: String,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct DecodedSessionNoteAudio {
    pub(crate) name: String,
    pub(crate) mime: String,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) fn canonical_note_image_mime(media_type: &str) -> Result<&'static str, String> {
    let normalized = media_type.trim().to_ascii_lowercase();
    let normalized = match normalized.as_str() {
        "image/jpg" => "image/jpeg",
        other => other,
    };
    SESSION_NOTE_ALLOWED_MIME
        .iter()
        .find(|mime| **mime == normalized)
        .copied()
        .ok_or_else(|| {
            format!(
                "unsupported media_type '{media_type}'; supported: {}",
                SESSION_NOTE_ALLOWED_MIME.join(", ")
            )
        })
}

pub(crate) fn note_image_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        _ => "bin",
    }
}

pub(crate) fn canonical_note_audio_mime(media_type: &str) -> Result<&'static str, String> {
    let base = media_type
        .split(';')
        .next()
        .unwrap_or(media_type)
        .trim()
        .to_ascii_lowercase();
    let normalized = match base.as_str() {
        "audio/x-wav" | "audio/wave" => "audio/wav",
        "audio/mp3" => "audio/mpeg",
        "audio/m4a" | "audio/x-m4a" => "audio/mp4",
        other => other,
    };
    SESSION_NOTE_ALLOWED_AUDIO_MIME
        .iter()
        .find(|mime| **mime == normalized)
        .copied()
        .ok_or_else(|| {
            format!(
                "unsupported audio media_type '{media_type}'; supported: {}",
                SESSION_NOTE_ALLOWED_AUDIO_MIME.join(", ")
            )
        })
}

pub(crate) fn note_audio_extension(mime: &str) -> &'static str {
    match mime {
        "audio/wav" => "wav",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "audio/mp4" => "m4a",
        "audio/aac" => "aac",
        "audio/webm" => "webm",
        _ => "bin",
    }
}

/// Decode agent-supplied base64 tolerantly: an optional data-URL prefix
/// and embedded whitespace are stripped (both are common in
/// agent-produced base64), then the remainder must be valid standard
/// base64 decoding to non-empty bytes.
pub(crate) fn decode_flexible_base64(data: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    let raw = data.trim();
    let raw = match raw.split_once("base64,") {
        Some((prefix, rest)) if prefix.starts_with("data:") => rest,
        _ => raw,
    };
    let compact: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if compact.is_empty() {
        return Err("empty base64 data".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|e| format!("invalid base64: {e}"))?;
    if bytes.is_empty() {
        return Err("decoded data is empty".to_string());
    }
    Ok(bytes)
}

/// Decode and validate the base64 images of a `post_session_note` call.
/// Enforces the count / per-image / total caps and the raster-MIME
/// allowlist with actionable error messages.
pub(crate) fn decode_session_note_images(
    images: &[SessionNoteImageParams],
) -> Result<Vec<DecodedSessionNoteImage>, String> {
    if images.len() > SESSION_NOTE_MAX_IMAGES {
        return Err(format!(
            "too many images: {} (max {SESSION_NOTE_MAX_IMAGES} per note)",
            images.len()
        ));
    }
    let mut decoded = Vec::with_capacity(images.len());
    let mut total_bytes = 0usize;
    for (index, image) in images.iter().enumerate() {
        let mime = canonical_note_image_mime(&image.media_type)
            .map_err(|e| format!("images[{index}]: {e}"))?;
        let bytes =
            decode_flexible_base64(&image.data).map_err(|e| format!("images[{index}]: {e}"))?;
        if bytes.len() > SESSION_NOTE_MAX_IMAGE_BYTES {
            return Err(format!(
                "images[{index}]: {} bytes exceeds the {} MB per-image cap",
                bytes.len(),
                SESSION_NOTE_MAX_IMAGE_BYTES / (1024 * 1024)
            ));
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > SESSION_NOTE_MAX_TOTAL_IMAGE_BYTES {
            return Err(format!(
                "total decoded image size exceeds the {} MB per-note cap",
                SESSION_NOTE_MAX_TOTAL_IMAGE_BYTES / (1024 * 1024)
            ));
        }
        let name = image
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(crate::upload_store::sanitize_name)
            .unwrap_or_else(|| format!("note-image-{}.{}", index + 1, note_image_extension(mime)));
        decoded.push(DecodedSessionNoteImage {
            name,
            mime: mime.to_string(),
            bytes,
        });
    }
    Ok(decoded)
}

/// Decode and validate the base64 audio clips of a `post_session_note` call.
/// Enforces count, per-clip, and combined media (images + audio) caps and the
/// audio-MIME allowlist with actionable error messages.
pub(crate) fn decode_session_note_audio(
    audio: &[SessionNoteAudioParams],
    existing_image_bytes: usize,
) -> Result<Vec<DecodedSessionNoteAudio>, String> {
    if audio.len() > SESSION_NOTE_MAX_AUDIO {
        return Err(format!(
            "too many audio clips: {} (max {SESSION_NOTE_MAX_AUDIO} per note)",
            audio.len()
        ));
    }
    let mut decoded = Vec::with_capacity(audio.len());
    let mut total_media_bytes = existing_image_bytes;
    for (index, clip) in audio.iter().enumerate() {
        let mime = canonical_note_audio_mime(&clip.media_type)
            .map_err(|e| format!("audio[{index}]: {e}"))?;
        let bytes =
            decode_flexible_base64(&clip.data).map_err(|e| format!("audio[{index}]: {e}"))?;
        if bytes.len() > SESSION_NOTE_MAX_AUDIO_BYTES {
            return Err(format!(
                "audio[{index}]: {} bytes exceeds the {} MB per-clip cap",
                bytes.len(),
                SESSION_NOTE_MAX_AUDIO_BYTES / (1024 * 1024)
            ));
        }
        total_media_bytes = total_media_bytes.saturating_add(bytes.len());
        if total_media_bytes > SESSION_NOTE_MAX_TOTAL_MEDIA_BYTES {
            return Err(format!(
                "total decoded media size exceeds the {} MB per-note cap",
                SESSION_NOTE_MAX_TOTAL_MEDIA_BYTES / (1024 * 1024)
            ));
        }
        let name = clip
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(crate::upload_store::sanitize_name)
            .unwrap_or_else(|| format!("note-audio-{}.{}", index + 1, note_audio_extension(mime)));
        decoded.push(DecodedSessionNoteAudio {
            name,
            mime: mime.to_string(),
            bytes,
        });
    }
    Ok(decoded)
}

/// Current unix time in milliseconds (0 on a pre-epoch clock).
fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl IntendantServer {
    #[tool(
        description = "Post a display-only note into the session transcript, with optional base64 images and audio clips. The note renders live in the dashboard transcript and persists for replay; it never enters any model's context. Images are committed to the session upload store and rendered as clickable thumbnails; audio clips are committed to the session upload store and rendered as inline audio players. Caps: 16 KB text, 6 images (4 MB each, 8 MB images total), 4 audio clips (8 MB each), 10 MB combined media total."
    )]
    pub(crate) async fn post_session_note(
        &self,
        Parameters(params): Parameters<PostSessionNoteParams>,
    ) -> String {
        match self.post_session_note_inner(params).await {
            Ok(value) => value.to_string(),
            Err(message) => format!("post_session_note failed: {message}"),
        }
    }

    /// Core of `post_session_note`, shared by the stdio `#[tool]` method
    /// and the HTTP dispatch arm (which maps `Err` to an `isError` tool
    /// result so supervised callers see the refusal reason).
    pub(crate) async fn post_session_note_inner(
        &self,
        params: PostSessionNoteParams,
    ) -> Result<serde_json::Value, String> {
        let text = params.text.trim();
        if text.is_empty() {
            return Err("note text must not be empty".to_string());
        }
        if text.len() > SESSION_NOTE_MAX_TEXT_BYTES {
            return Err(format!(
                "note text is {} bytes; max {} KB",
                text.len(),
                SESSION_NOTE_MAX_TEXT_BYTES / 1024
            ));
        }
        let source = params
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| crate::types::truncate_str(s, 48).to_string());

        // The HTTP dispatch injects the URL-bound session id into
        // `params.session_id` (`with_default_mcp_session_id`), so an
        // explicit argument wins, then the caller's own session, then the
        // single-session state fallback.
        let (session_id, project_root, log_dir) = {
            let state = self.state.read().await;
            let session_id = params
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    let fallback = state.session_id.trim();
                    if fallback.is_empty() {
                        None
                    } else {
                        Some(fallback.to_string())
                    }
                });
            (
                session_id,
                state.project_root.clone(),
                state.log_dir.clone(),
            )
        };
        let Some(session_id) = session_id else {
            return Err(
                "no session to attach the note to; pass session_id (or call through the \
                 session-scoped MCP URL Intendant injected)"
                    .to_string(),
            );
        };

        let decoded_images = decode_session_note_images(&params.images)?;
        let image_bytes: usize = decoded_images.iter().map(|img| img.bytes.len()).sum();
        let decoded_audio = decode_session_note_audio(&params.audio, image_bytes)?;

        // Commit every image and audio clip into the session's upload-store
        // scope — the same scope the gateway's `/raw` route resolves, so the
        // URLs in the note render in every browser now and after replay.
        let scope = crate::global_store::StoreScope::resolve(project_root.as_deref());
        let mut attachments: Vec<crate::types::SessionNoteAttachment> =
            Vec::with_capacity(decoded_images.len() + decoded_audio.len());
        let media_items = decoded_images
            .iter()
            .map(|img| {
                (
                    "image",
                    img.name.as_str(),
                    img.mime.as_str(),
                    img.bytes.as_slice(),
                )
            })
            .chain(decoded_audio.iter().map(|clip| {
                (
                    "audio clip",
                    clip.name.as_str(),
                    clip.mime.as_str(),
                    clip.bytes.as_slice(),
                )
            }));
        for (kind, name, mime, bytes) in media_items {
            let committed = write_blob_tempfile(bytes).and_then(|tmp| {
                crate::upload_store::commit_upload(
                    tmp,
                    name,
                    mime,
                    bytes.len() as u64,
                    crate::upload_store::UploadDestination::Task,
                    &log_dir,
                    &session_id,
                    &scope,
                )
                .map_err(|e| format!("failed to store {kind} '{name}': {e}"))
            });
            match committed {
                Ok(descriptor) => attachments.push(crate::types::SessionNoteAttachment {
                    url: format!("/api/session/current/uploads/{}/raw", descriptor.id),
                    upload_id: descriptor.id,
                    name: descriptor.name,
                    mime: descriptor.mime,
                }),
                Err(message) => {
                    // Roll back blobs committed earlier in this call so a
                    // failed note doesn't strand half its attachments.
                    for attachment in &attachments {
                        let _ = crate::upload_store::delete_upload(
                            &attachment.upload_id,
                            &log_dir,
                            &scope,
                        );
                    }
                    return Err(message);
                }
            }
        }

        let note_id = format!("note-{}", Uuid::new_v4().simple());
        let ts = now_unix_ms();
        self.bus.send(AppEvent::SessionNote {
            session_id: Some(session_id.clone()),
            note_id: note_id.clone(),
            text: text.to_string(),
            attachments: attachments.clone(),
            source,
            ts,
        });

        Ok(serde_json::json!({
            "status": "posted",
            "note_id": note_id,
            "session_id": session_id,
            "attachments": attachments,
        }))
    }
}

pub(crate) fn write_blob_tempfile(bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    use std::io::Write as _;
    let mut tmp =
        tempfile::NamedTempFile::new().map_err(|e| format!("failed to create tempfile: {e}"))?;
    tmp.write_all(bytes)
        .and_then(|_| tmp.flush())
        .map_err(|e| format!("failed to write blob tempfile: {e}"))?;
    Ok(tmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_note_audio_mime_accepts_supported_and_aliases() {
        assert_eq!(canonical_note_audio_mime("audio/wav").unwrap(), "audio/wav");
        assert_eq!(
            canonical_note_audio_mime("audio/x-wav").unwrap(),
            "audio/wav"
        );
        assert_eq!(
            canonical_note_audio_mime("audio/wave").unwrap(),
            "audio/wav"
        );
        assert_eq!(
            canonical_note_audio_mime("audio/mp3").unwrap(),
            "audio/mpeg"
        );
        assert_eq!(canonical_note_audio_mime("audio/m4a").unwrap(), "audio/mp4");
        assert_eq!(
            canonical_note_audio_mime("audio/x-m4a").unwrap(),
            "audio/mp4"
        );
        assert_eq!(
            canonical_note_audio_mime("audio/webm;codecs=opus").unwrap(),
            "audio/webm"
        );
        assert!(canonical_note_audio_mime("application/octet-stream").is_err());
    }

    #[test]
    fn session_note_media_cap_fits_under_mcp_body_cap() {
        let worst_case_b64 = SESSION_NOTE_MAX_TOTAL_MEDIA_BYTES.div_ceil(3) * 4;
        let worst_case_payload = worst_case_b64 + SESSION_NOTE_MAX_TEXT_BYTES + 64 * 1024;
        assert!(
            worst_case_payload < crate::gateway_routes::MCP_BODY_CAP_BYTES,
            "media cap ({worst_case_payload} B encoded) must fit under MCP_BODY_CAP_BYTES"
        );
    }

    #[test]
    fn decode_session_note_audio_enforces_combined_media_cap() {
        let clip = SessionNoteAudioParams {
            media_type: "audio/x-wav".to_string(),
            data: "UklGRg==".to_string(),
            name: Some("idea.wav".to_string()),
        };
        let decoded = decode_session_note_audio(&[clip], 0).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].mime, "audio/wav");
        assert_eq!(decoded[0].name, "idea.wav");

        let clip_overflow = SessionNoteAudioParams {
            media_type: "audio/wav".to_string(),
            data: "UklGRg==".to_string(),
            name: None,
        };
        let err =
            decode_session_note_audio(&[clip_overflow], SESSION_NOTE_MAX_TOTAL_MEDIA_BYTES - 1)
                .unwrap_err();
        assert!(err.contains("total decoded media size"));
    }
}
