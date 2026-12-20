//! External-agent identity and user-attachment wire DTOs.

use crate::conversation::{AudioData, ImageData};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One image attachment passed alongside a user message.
///
/// Codex prefers file paths to keep base64 out of the JSON-RPC stream. We keep
/// base64 alongside the path for callers that construct attachments from
/// in-memory screenshots and for future backends that may need inline content.
#[derive(Debug, Clone)]
pub struct AgentImageAttachment {
    /// Path on disk where the image is stored (used by Codex `LocalImage`).
    pub local_path: Option<PathBuf>,
    /// Base64-encoded image data for in-memory screenshot attachments.
    pub base64: String,
    /// MIME type, e.g. `image/jpeg`.
    pub mime_type: String,
}

impl AgentImageAttachment {
    /// Build from a `conversation::ImageData` (base64 only — no on-disk path).
    pub fn from_image_data(img: &ImageData) -> Self {
        Self {
            local_path: None,
            base64: img.data.clone(),
            mime_type: img.media_type.clone(),
        }
    }

    /// Build from on-disk frame data, capturing both path and base64.
    pub fn from_frame_path(path: PathBuf, base64: String, mime_type: String) -> Self {
        Self {
            local_path: Some(path),
            base64,
            mime_type,
        }
    }
}

/// One audio attachment passed alongside a user message.
#[derive(Debug, Clone)]
pub struct AgentAudioAttachment {
    pub local_path: PathBuf,
    pub base64: String,
    pub mime_type: String,
    pub name: String,
    pub size: u64,
}

/// One non-image file attached to a user message.
///
/// Codex and Claude Code do not expose a native "document" content block, so
/// their default path stages the file inside (or near) the workspace and adds
/// a short message prelude. Kimi overrides the attachment sender and uploads
/// the file to its native file API.
#[derive(Debug, Clone)]
pub struct AgentFileAttachment {
    /// Path on disk where the file lives. Should be inside (or reachable
    /// from) the agent's workspace so its file-read tool can open it.
    pub local_path: PathBuf,
    /// Original filename for display in the message prelude.
    pub name: String,
    /// MIME type for reporting / potential native block use later.
    pub mime_type: String,
    /// Size in bytes (helpful for the prelude line and for the model to
    /// decide whether to read the full file or stream).
    pub size: u64,
}

/// One attachment of arbitrary kind. The dashboard produces these via the
/// Attach modal and the agent loop's `resolve_attachments` maps a mixed
/// list of `frame:<id>` / `upload:<id>` ids into this shape before
/// handing off to the backend's `send_message_with_attachments`.
#[derive(Debug, Clone)]
pub enum AgentAttachment {
    Image(AgentImageAttachment),
    Audio(AgentAudioAttachment),
    File(AgentFileAttachment),
}

/// Stable, greppable marker that opens every stored-attachment path line in
/// a delivered user message: `[attachment stored: <absolute path>]`.
///
/// This is the reference half of the attachment contract: the pixels/bytes
/// may or may not ride a given lane, but the stored path always does, so the
/// receiving agent can act on the file (read it, relay it to a sub-agent)
/// without hunting the store. Keep the marker identical across every
/// delivery lane — task, follow-up, steer, native — and treat its exact
/// spelling as an interface (tests pin it).
pub const ATTACHMENT_STORED_MARKER: &str = "[attachment stored: ";

/// Build the prelude that precedes a user's message when it carries
/// attachments. One line per attachment that exists on disk — non-image
/// files always, images when their store path is known (an in-memory
/// screenshot has no stored file and gets no line). Each line ends with the
/// stable `[attachment stored: <absolute path>]` marker so the model can
/// reference the stored file directly; for backends that also deliver the
/// image content block, the line ties the inline pixels to their disk path.
///
/// Retention note: dashboard uploads live in the project-local
/// `.intendant/uploads/` store (never pruned) or, for projectless daemons,
/// the daemon-global store (pruned after
/// [`crate::global_store::GLOBAL_STORE_RETENTION_DAYS`] days of
/// inactivity) — durable either way, not session-lifetime temp files.
///
/// Empty string when nothing has a stored path — callers can concatenate
/// unconditionally.
pub fn format_attachments_prelude(attachments: &[AgentAttachment]) -> String {
    let mut lines = String::new();
    for attachment in attachments {
        match attachment {
            AgentAttachment::File(f) => {
                // Humanised size: "123 B" / "1.2 KB" / "4.3 MB". Nothing
                // fancy — just avoids raw byte counts for multi-MB PDFs.
                lines.push_str(&format!(
                    "- `{}` ({}, {}) — {}{}]\n",
                    f.name,
                    f.mime_type,
                    human_bytes(f.size),
                    ATTACHMENT_STORED_MARKER,
                    f.local_path.display(),
                ));
            }
            AgentAttachment::Image(img) => {
                let Some(path) = img.local_path.as_ref() else {
                    continue;
                };
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
                lines.push_str(&format!(
                    "- `{}` ({}) — {}{}]\n",
                    name,
                    img.mime_type,
                    ATTACHMENT_STORED_MARKER,
                    path.display(),
                ));
            }
            AgentAttachment::Audio(a) => {
                lines.push_str(&format!(
                    "- `{}` ({}, {}, audio) — {}{}]\n",
                    a.name,
                    a.mime_type,
                    human_bytes(a.size),
                    ATTACHMENT_STORED_MARKER,
                    a.local_path.display(),
                ));
            }
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "The user attached the following file(s). Read them with your file \
         tools when relevant; paths are absolute.\n\n{lines}\n"
    )
}

/// The one concatenation convention for [`format_attachments_prelude`]:
/// prelude BEFORE the user's text (the model reads the attachment list
/// first, then the instruction), text unchanged when no line applies.
/// Every lane that composes a deliverable message from text + attachments
/// goes through here so the delivered shape stays identical across lanes.
pub fn text_with_attachments_prelude(text: &str, attachments: &[AgentAttachment]) -> String {
    let prelude = format_attachments_prelude(attachments);
    if prelude.is_empty() {
        text.to_string()
    } else {
        format!("{prelude}{text}")
    }
}

fn human_bytes(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if n >= GB {
        format!("{:.1} GB", n as f64 / GB as f64)
    } else if n >= MB {
        format!("{:.1} MB", n as f64 / MB as f64)
    } else if n >= KB {
        format!("{:.1} KB", n as f64 / KB as f64)
    } else {
        format!("{} B", n)
    }
}

/// Identifies which external agent backend is in use.
///
/// The serde wire form matches `as_short_str` — one canonical identifier
/// (`"claude-code"`) everywhere; the old serde-derived `"claude_code"`
/// stays accepted on deserialize so persisted state keeps parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentBackend {
    #[serde(rename = "codex")]
    Codex,
    #[serde(rename = "claude-code", alias = "claude_code")]
    ClaudeCode,
    #[serde(
        rename = "kimi",
        alias = "kimi-code",
        alias = "kimi_code",
        alias = "kimicode"
    )]
    Kimi,
    #[serde(rename = "pi", alias = "pi-coding-agent", alias = "pi_coding_agent")]
    Pi,
    #[serde(rename = "agy", alias = "antigravity", alias = "antigravity-cli")]
    Agy,
}

impl AgentBackend {
    /// Canonical picker order, also used for wrapper lookups and tool schemas.
    pub const ALL: [Self; 5] = [
        Self::Codex,
        Self::ClaudeCode,
        Self::Kimi,
        Self::Pi,
        Self::Agy,
    ];

    pub fn from_str_loose(s: &str) -> Option<Self> {
        // Accept the canonical short forms (what the dashboard and new
        // TOML writes use) plus the Display forms ("Claude Code" — with a
        // space) so existing intendant.toml files that were written by
        // earlier code still parse. Case-insensitive. Retired backends
        // (Gemini CLI) intentionally return None: persisted sessions and
        // TOML defaults referencing them degrade to "unknown backend"
        // instead of failing.
        match s.to_lowercase().as_str() {
            "codex" => Some(Self::Codex),
            "claude-code" | "claude_code" | "claudecode" | "cc" | "claude code" => {
                Some(Self::ClaudeCode)
            }
            "kimi" | "kimi-code" | "kimi_code" | "kimicode" | "kimi code" => Some(Self::Kimi),
            "pi" | "pi-coding-agent" | "pi_coding_agent" | "pi coding agent" => Some(Self::Pi),
            "agy" | "antigravity" | "antigravity-cli" | "antigravity cli" => Some(Self::Agy),
            _ => None,
        }
    }

    /// Canonical short-form identifier used in wire formats and the
    /// `[agent] default_backend` TOML field. Matches the `<option value>`
    /// attributes in the dashboard's external-agent dropdown, so a
    /// round-trip through /api/settings preserves identity.
    pub fn as_short_str(&self) -> &'static str {
        match self {
            AgentBackend::Codex => "codex",
            AgentBackend::ClaudeCode => "claude-code",
            AgentBackend::Kimi => "kimi",
            AgentBackend::Pi => "pi",
            AgentBackend::Agy => "agy",
        }
    }

    pub fn thread_id_is_canonical(&self, thread_id: &str) -> bool {
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return false;
        }
        match self {
            AgentBackend::Codex => true,
            // Claude Code does not expose a real session id during start_thread
            // today. Keep the Intendant log id as canonical until that backend
            // reports a usable native id.
            AgentBackend::ClaudeCode => thread_id != "claude-code-session",
            AgentBackend::Kimi => true,
            AgentBackend::Pi | AgentBackend::Agy => true,
        }
    }

    /// Whether the wrapper's INDEX-ADDRESSED edit protocol serves this
    /// backend: the edited turn is located by its supervision-run
    /// `user_turn_index` and rolled back by turn count
    /// (`rollback_turns`). Claude Code is deliberately NOT here even
    /// though it rewinds in place since CC ≥2.1.218: its wire rewind is
    /// transcript-addressed (`rewind_conversation` by message uuid), so
    /// claude-code edits route through the supervisor's in-place ladder
    /// (`claude_edit_in_place_ladder`) before this gate is consulted.
    pub fn supports_user_message_rewind(&self) -> bool {
        matches!(self, AgentBackend::Codex | AgentBackend::Kimi)
    }

    #[allow(dead_code)]
    pub fn supports_item_anchor_rewind(&self) -> bool {
        matches!(self, AgentBackend::Codex)
    }
}

pub fn source_session_id_is_canonical(source: &str, session_id: &str) -> bool {
    AgentBackend::from_str_loose(source)
        .map(|backend| backend.thread_id_is_canonical(session_id))
        .unwrap_or(false)
}

impl std::fmt::Display for AgentBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentBackend::Codex => write!(f, "Codex"),
            AgentBackend::ClaudeCode => write!(f, "Claude Code"),
            AgentBackend::Kimi => write!(f, "Kimi"),
            AgentBackend::Pi => write!(f, "Pi"),
            AgentBackend::Agy => write!(f, "Antigravity"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UserAttachments {
    pub items: Vec<AgentAttachment>,
    /// Renderable upload-store refs for the SAME user message, minted at
    /// attachment-resolution time (`resolve_attachments_with_scopes`) for
    /// the upload-backed entries. These ride the canonical
    /// `UserMessageLog` row (live wire + session-log persistence) so
    /// replayed transcripts can show the user's attachments; frame grabs
    /// have no upload blob and mint no ref. Never consumed by backends —
    /// display metadata only.
    pub refs: Vec<crate::types::SessionNoteAttachment>,
}

impl UserAttachments {
    pub fn from_items(items: Vec<AgentAttachment>) -> Self {
        Self {
            items,
            refs: Vec::new(),
        }
    }

    pub fn from_resolved(
        items: Vec<AgentAttachment>,
        refs: Vec<crate::types::SessionNoteAttachment>,
    ) -> Self {
        Self { items, refs }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn conversation_images(&self) -> Vec<ImageData> {
        self.items
            .iter()
            .filter_map(|att| match att {
                AgentAttachment::Image(img) => Some(ImageData {
                    media_type: img.mime_type.clone(),
                    data: img.base64.clone(),
                }),
                AgentAttachment::Audio(_) | AgentAttachment::File(_) => None,
            })
            .collect()
    }

    pub fn conversation_audio(&self) -> Vec<AudioData> {
        self.items
            .iter()
            .filter_map(|att| match att {
                AgentAttachment::Audio(aud) => Some(AudioData {
                    media_type: aud.mime_type.clone(),
                    data: aud.base64.clone(),
                    name: Some(aud.name.clone()),
                }),
                AgentAttachment::Image(_) | AgentAttachment::File(_) => None,
            })
            .collect()
    }

    /// The native-session spelling of the delivery contract: the same
    /// stored-path prelude every external lane uses
    /// ([`text_with_attachments_prelude`]), covering files AND images with
    /// on-disk paths. Pixels still ride separately via
    /// [`Self::conversation_images`]; the path lines make the stored files
    /// referenceable.
    pub fn text_with_attachments_prelude(&self, text: &str) -> String {
        text_with_attachments_prelude(text, &self.items)
    }
}
