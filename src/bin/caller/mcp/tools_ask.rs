//! The agent→user interaction tools: `ask_user` (blocking structured
//! question) and `notify_user` (fire-and-forget notification).
//!
//! `ask_user` gives every supervised agent — native, Codex, Claude Code, or
//! any `intendant ctl` caller — the same question rail the native loop's
//! askHuman and supervised Claude Code's AskUserQuestion already use: it
//! emits [`AppEvent::UserQuestionRequired`] so the existing dashboard panel
//! renders it, then **blocks** until a frontend resolves it. A question is
//! a request for *input*, not permission: autonomy policy never
//! auto-resolves it, and a bare approve never widens command autonomy.
//!
//! Resolution rides the same wire as every other frontend intent: the
//! waiter subscribes to the event bus and reacts to the
//! `ControlMsg::AnswerQuestion` / approval-verb `ControlCommand`s that name
//! its id. Ask ids use the same process-wide allocator as every approval and
//! structured-question rail, so concurrent sessions cannot collide.
//!
//! `notify_user` is the opposite shape: it broadcasts
//! [`AppEvent::UserNotification`] and returns immediately. Urgency levels
//! escalate delivery (dashboard toast/transcript → attention center →
//! immediate Connect push nudge via `attention_nudge`); the nudge payload
//! stays content-free (kind + session label only — never the text).

use super::*;

/// Maximum question text size — the rail renders it as a panel, not a page.
pub(crate) const ASK_USER_MAX_QUESTION_BYTES: usize = 2048;
/// Maximum number of structured options per question.
pub(crate) const ASK_USER_MAX_OPTIONS: usize = 4;
/// Maximum questions per ask (multi-question form).
pub(crate) const ASK_USER_MAX_QUESTIONS: usize = 4;
/// Maximum option-label size (the label is also the returned answer value).
pub(crate) const ASK_USER_MAX_OPTION_LABEL_BYTES: usize = 120;
/// Default blocking wait for an answer.
pub(crate) const ASK_USER_DEFAULT_WAIT_SECS: u64 = 300;
/// Hard cap on the blocking wait.
pub(crate) const ASK_USER_MAX_WAIT_SECS: u64 = 900;
/// Maximum preview cards per ask.
pub(crate) const ASK_USER_MAX_PREVIEWS: usize = 4;
/// Maximum size of one self-contained HTML preview document.
pub(crate) const ASK_USER_MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
/// Maximum size of one inline text preview snippet.
pub(crate) const ASK_USER_MAX_TEXT_PREVIEW_BYTES: usize = 4096;
/// Maximum total preview payload (decoded) per ask.
pub(crate) const ASK_USER_MAX_TOTAL_PREVIEW_BYTES: usize = 8 * 1024 * 1024;
/// Maximum preview-card label size (truncated, not refused — the label is
/// a caption, unlike an option label it is never an answer value).
const ASK_USER_MAX_PREVIEW_LABEL_BYTES: usize = 80;
/// Maximum notification text size. Notifications are alerts, not documents.
pub(crate) const NOTIFY_USER_MAX_TEXT_BYTES: usize = 4096;

/// Ids of `ask_user` questions currently blocked on an answer. Advisory
/// registry: resolution happens in the waiter (via the bus), but other
/// resolution paths (the session supervisor's per-session approval
/// registries) consult this set so an MCP ask id is not misreported as an
/// unknown/expired approval.
fn pending_asks() -> &'static std::sync::Mutex<HashSet<u64>> {
    static PENDING: std::sync::OnceLock<std::sync::Mutex<HashSet<u64>>> =
        std::sync::OnceLock::new();
    PENDING.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// Whether `id` is an `ask_user` question still waiting for its answer.
/// Consulted by the session supervisor before warning about an approval id
/// it does not know (the ask's own waiter resolves it and emits
/// `ApprovalResolved`), and by the agenda handle to stamp `inline_waiter`
/// on ask outcomes — a live waiter returns the outcome inline, so the
/// supervisor must not also deliver it into the asking session.
pub(crate) fn ask_user_question_pending(id: u64) -> bool {
    pending_asks()
        .lock()
        .map(|set| set.contains(&id))
        .unwrap_or(false)
}

/// Register a blocking waiter for `id`. The agenda handle calls this from
/// `park_ask_for_waiter` UNDER the store lock, before the parked item is
/// broadcast — so every outcome recorded on the item sees the waiter and
/// stamps `inline_waiter: true` until the waiter deregisters.
pub(crate) fn register_pending_ask(id: u64) {
    if let Ok(mut set) = pending_asks().lock() {
        set.insert(id);
    }
}

/// Drop a blocking waiter's registration (idempotent).
pub(crate) fn unregister_pending_ask(id: u64) {
    if let Ok(mut set) = pending_asks().lock() {
        set.remove(&id);
    }
}

/// Waiter-side bookkeeping for one agenda-backed blocking ask
/// (blocking-as-sugar). Unlike [`PendingAskGuard`], resolution ordering is
/// owned by the AGENDA — the handle records outcomes and emits
/// `ApprovalResolved`/`AgendaAskOutcome`; this guard never clears the rail.
/// Its two jobs:
/// - drop the pending-registry entry exactly once, and
/// - when the waiter ABANDONS the wait (timeout, transport dropping the
///   future mid-wait), convert the rail card into its parked form (same
///   id, no expiry, not held) — the question is durable now and must not
///   evaporate with the waiter.
struct AgendaAskGuard {
    id: u64,
    session_id: Option<String>,
    questions: Vec<crate::types::UserQuestion>,
    bus: EventBus,
    resolved: bool,
}

impl AgendaAskGuard {
    /// Adopt the registration `park_ask_for_waiter` already made.
    fn adopt(
        id: u64,
        session_id: Option<String>,
        questions: Vec<crate::types::UserQuestion>,
        bus: EventBus,
    ) -> Self {
        Self {
            id,
            session_id,
            questions,
            bus,
            resolved: false,
        }
    }

    /// The item resolved (answer/dismissal observed): deregister only —
    /// the agenda handle already cleared the rails.
    fn resolve(&mut self) {
        if std::mem::replace(&mut self.resolved, true) {
            return;
        }
        unregister_pending_ask(self.id);
    }

    /// The waiter stops waiting on a still-open question: deregister and
    /// re-announce the card in parked form so every rail (and the
    /// reconnect state-line cache) shows a durable question instead of a
    /// dead countdown.
    fn abandon_to_parked(&mut self) {
        if std::mem::replace(&mut self.resolved, true) {
            return;
        }
        unregister_pending_ask(self.id);
        self.bus.send(AppEvent::UserQuestionRequired {
            session_id: self.session_id.clone(),
            id: self.id,
            questions: self.questions.clone(),
            expires_at_ms: None,
            held: false,
        });
    }
}

impl Drop for AgendaAskGuard {
    fn drop(&mut self) {
        self.abandon_to_parked();
    }
}

/// Registration + cleanup for one blocked ask. Whatever way the tool
/// returns — answered, timed out, or the transport dropping the future
/// mid-wait (ctl killed, HTTP connection gone) — the pending entry is
/// removed and the rail is cleared with an `ApprovalResolved`, so a dead
/// ask can never leave a zombie question pending on dashboards.
struct PendingAskGuard {
    id: u64,
    session_id: Option<String>,
    bus: EventBus,
    resolved: bool,
}

impl PendingAskGuard {
    fn register(id: u64, session_id: Option<String>, bus: EventBus) -> Self {
        if let Ok(mut set) = pending_asks().lock() {
            set.insert(id);
        }
        Self {
            id,
            session_id,
            bus,
            resolved: false,
        }
    }

    /// Mark the ask resolved as `action`: drop the pending entry and tell
    /// every frontend to clear the rail. Idempotent.
    fn resolve(&mut self, action: &str) {
        if self.resolved {
            return;
        }
        self.resolved = true;
        if let Ok(mut set) = pending_asks().lock() {
            set.remove(&self.id);
        }
        self.bus.send(AppEvent::ApprovalResolved {
            session_id: self.session_id.clone(),
            id: self.id,
            action: action.to_string(),
        });
    }
}

impl Drop for PendingAskGuard {
    fn drop(&mut self) {
        self.resolve("cancelled");
    }
}

/// The best-judgment text handed to the agent when nobody answers —
/// headless auto-answer and timeout share it (mirrors the supervised
/// Claude Code headless semantic in `external_events.rs`).
const NO_ANSWER_GUIDANCE: &str = "No user is connected to answer right now. Proceed using your \
     best judgment based on the context so far; you can re-ask later if it \
     is still relevant.";

const DISMISSED_GUIDANCE: &str = "The user dismissed the question without answering. Proceed \
     with your best judgment; you can re-ask later if it is still relevant.";

const PASS_GUIDANCE: &str = "The supervisor let this question through without selecting an \
     option. Proceed using your best judgment.";

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Deadline bookkeeping for one blocked ask: a countdown the user can
/// suspend (`hold_question`) and later resume with exactly the time that
/// remained. Pure math over injected instants so the hold semantics are
/// unit-testable without a waiter.
pub(crate) struct AskDeadline {
    /// Armed deadline while counting down; `None` while held.
    deadline: Option<tokio::time::Instant>,
    /// Time left, captured at the moment of the last hold; meaningful
    /// (and kept current) only while held.
    remaining: std::time::Duration,
}

impl AskDeadline {
    pub(crate) fn new(now: tokio::time::Instant, wait: std::time::Duration) -> Self {
        Self {
            deadline: Some(now + wait),
            remaining: wait,
        }
    }

    pub(crate) fn held(&self) -> bool {
        self.deadline.is_none()
    }

    /// Apply a hold flip. Returns `true` when the state actually changed
    /// (the waiter re-announces the question only then).
    pub(crate) fn set_held(&mut self, held: bool, now: tokio::time::Instant) -> bool {
        match (held, self.deadline) {
            (true, Some(deadline)) => {
                self.remaining = deadline.saturating_duration_since(now);
                self.deadline = None;
                true
            }
            (false, None) => {
                self.deadline = Some(now + self.remaining);
                true
            }
            _ => false,
        }
    }

    /// The instant the waiter's `timeout_at` should fire. While held there
    /// is no deadline — park far enough out that it never fires (re-armed
    /// every loop iteration anyway).
    pub(crate) fn wake_at(&self, now: tokio::time::Instant) -> tokio::time::Instant {
        self.deadline
            .unwrap_or_else(|| now + std::time::Duration::from_secs(365 * 86_400))
    }

    /// Wall-clock expiry for the wire (`expires_at_ms`); `None` while held.
    pub(crate) fn expires_at_unix_ms(&self, now: tokio::time::Instant, now_ms: u64) -> Option<u64> {
        self.deadline
            .map(|d| now_ms + d.saturating_duration_since(now).as_millis() as u64)
    }
}

/// One validated `ask_user` preview card, decoded but not yet committed —
/// blob kinds still carry their bytes; `ask_user_inner` commits them into
/// the calling session's upload store once the session is resolved.
#[derive(Debug)]
pub(crate) struct DecodedPreview {
    pub(crate) label: String,
    pub(crate) source: DecodedPreviewSource,
}

#[derive(Debug)]
pub(crate) enum DecodedPreviewSource {
    Html(String),
    Image { mime: &'static str, bytes: Vec<u8> },
    Text(String),
}

/// Decode and validate the preview cards of an `ask_user` call: exactly
/// one source per card, the session-note MIME allowlist for images, and
/// the per-kind plus total size caps.
/// `total_bytes` is the per-ASK running preview budget: the multi-question
/// form decodes each question's cards against one shared cap.
pub(crate) fn decode_ask_previews(
    previews: &[AskUserPreviewParams],
    total_bytes: &mut usize,
) -> Result<Vec<DecodedPreview>, String> {
    if previews.len() > ASK_USER_MAX_PREVIEWS {
        return Err(format!(
            "too many previews: {} (max {ASK_USER_MAX_PREVIEWS} per question)",
            previews.len()
        ));
    }
    let mut decoded = Vec::with_capacity(previews.len());
    let total_bytes = &mut *total_bytes;
    for (index, preview) in previews.iter().enumerate() {
        let label = preview.label.trim();
        if label.is_empty() {
            return Err(format!("previews[{index}]: label must not be empty"));
        }
        let label = crate::types::truncate_str(label, ASK_USER_MAX_PREVIEW_LABEL_BYTES).to_string();
        let sources = usize::from(preview.html.is_some())
            + usize::from(preview.image.is_some())
            + usize::from(preview.text.is_some());
        if sources != 1 {
            return Err(format!(
                "previews[{index}]: provide exactly one of html, image, or text"
            ));
        }
        let source = if let Some(html) = preview.html.as_deref() {
            if html.trim().is_empty() {
                return Err(format!("previews[{index}]: html must not be empty"));
            }
            if html.len() > ASK_USER_MAX_HTML_BYTES {
                return Err(format!(
                    "previews[{index}]: html is {} bytes; max {} MB (send a self-contained \
                     document with small inline assets)",
                    html.len(),
                    ASK_USER_MAX_HTML_BYTES / (1024 * 1024)
                ));
            }
            *total_bytes = total_bytes.saturating_add(html.len());
            DecodedPreviewSource::Html(html.to_string())
        } else if let Some(image) = preview.image.as_deref() {
            let media_type = preview
                .media_type
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .ok_or_else(|| format!("previews[{index}]: media_type is required with image"))?;
            let mime = super::tools_notes::canonical_note_image_mime(media_type)
                .map_err(|e| format!("previews[{index}]: {e}"))?;
            let bytes = super::tools_notes::decode_flexible_base64(image)
                .map_err(|e| format!("previews[{index}]: {e}"))?;
            if bytes.len() > super::tools_notes::SESSION_NOTE_MAX_IMAGE_BYTES {
                return Err(format!(
                    "previews[{index}]: {} bytes exceeds the {} MB per-image cap",
                    bytes.len(),
                    super::tools_notes::SESSION_NOTE_MAX_IMAGE_BYTES / (1024 * 1024)
                ));
            }
            *total_bytes = total_bytes.saturating_add(bytes.len());
            DecodedPreviewSource::Image { mime, bytes }
        } else {
            let text = preview.text.as_deref().unwrap_or_default().trim();
            if text.is_empty() {
                return Err(format!("previews[{index}]: text must not be empty"));
            }
            if text.len() > ASK_USER_MAX_TEXT_PREVIEW_BYTES {
                return Err(format!(
                    "previews[{index}]: text is {} bytes; max {} KB (use an html or image \
                     preview for larger content)",
                    text.len(),
                    ASK_USER_MAX_TEXT_PREVIEW_BYTES / 1024
                ));
            }
            *total_bytes = total_bytes.saturating_add(text.len());
            DecodedPreviewSource::Text(text.to_string())
        };
        if *total_bytes > ASK_USER_MAX_TOTAL_PREVIEW_BYTES {
            return Err(format!(
                "total preview payload exceeds the {} MB per-ask cap",
                ASK_USER_MAX_TOTAL_PREVIEW_BYTES / (1024 * 1024)
            ));
        }
        decoded.push(DecodedPreview { label, source });
    }
    Ok(decoded)
}

/// Commit one preview blob into the calling session's upload store and
/// return its descriptor. Mirrors the session-note attachment path: blobs
/// travel onward as references, never inline bytes on the bus, in the
/// state-line replay cache, or in the session log.
fn commit_preview_blob(
    bytes: &[u8],
    label: &str,
    extension: &str,
    mime: &str,
    log_dir: &std::path::Path,
    session_id: &str,
    scope: &crate::global_store::StoreScope,
) -> Result<crate::upload_store::UploadDescriptor, String> {
    let name = crate::upload_store::sanitize_name(&format!("{label}.{extension}"));
    super::tools_notes::write_blob_tempfile(bytes).and_then(|tmp| {
        crate::upload_store::commit_upload(
            tmp,
            &name,
            mime,
            bytes.len() as u64,
            crate::upload_store::UploadDestination::Task,
            log_dir,
            session_id,
            scope,
        )
        .map_err(|e| format!("failed to store preview '{label}': {e}"))
    })
}

/// The upload-store `/raw` URL every browser (live and replay) resolves
/// for a committed preview blob — same shape as session-note attachments.
fn preview_raw_url(upload_id: &str) -> String {
    format!("/api/session/current/uploads/{upload_id}/raw")
}

/// Validate `ask_user` parameters into the `UserQuestion` the rail renders.
/// Returns the question (previews still empty), the decoded-but-uncommitted
/// preview cards, and the effective wait.
/// One validated ask question paired with its decoded-but-uncommitted
/// preview cards.
pub(crate) type BuiltAskQuestion = (crate::types::UserQuestion, Vec<DecodedPreview>);

/// Validate one question of an ask — flat or multi form — into the
/// `UserQuestion` the rail renders plus its decoded-but-uncommitted preview
/// cards. `at` prefixes error messages ("" for the flat form,
/// "questions[N]: " for the multi form); `preview_budget` is the per-ask
/// running byte total shared across questions.
#[allow(clippy::too_many_arguments)] // mirrors the per-question wire vocabulary
fn build_one_ask_question(
    at: &str,
    question_text: &str,
    header: Option<&str>,
    option_params: &[AskUserOptionParams],
    preview_params: &[AskUserPreviewParams],
    multi_select: bool,
    pick_min: Option<u8>,
    pick_max: Option<u8>,
    free_text: Option<bool>,
    consequence: Option<&str>,
    preview_budget: &mut usize,
) -> Result<BuiltAskQuestion, String> {
    let question = question_text.trim();
    if question.is_empty() {
        return Err(format!("{at}question must not be empty"));
    }
    if question.len() > ASK_USER_MAX_QUESTION_BYTES {
        return Err(format!(
            "{at}question is {} bytes; max {} KB",
            question.len(),
            ASK_USER_MAX_QUESTION_BYTES / 1024
        ));
    }
    if option_params.len() > ASK_USER_MAX_OPTIONS {
        return Err(format!(
            "{at}too many options: {} (max {ASK_USER_MAX_OPTIONS}; zero options means free-text \
             only)",
            option_params.len()
        ));
    }
    let mut options = Vec::with_capacity(option_params.len());
    for (index, option) in option_params.iter().enumerate() {
        let label = option.label.trim();
        if label.is_empty() {
            return Err(format!("{at}options[{index}]: label must not be empty"));
        }
        if label.len() > ASK_USER_MAX_OPTION_LABEL_BYTES {
            return Err(format!(
                "{at}options[{index}]: label is {} bytes; max {ASK_USER_MAX_OPTION_LABEL_BYTES} \
                 (the label is the answer value — keep it short)",
                label.len()
            ));
        }
        let description = option
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| crate::types::truncate_str(d, 256).to_string())
            .unwrap_or_default();
        options.push(crate::types::UserQuestionOption {
            label: label.to_string(),
            description,
        });
    }
    // Pick-bound sanity: bounds describe selections of the offered
    // options, so they need options to select; a question that forbids
    // free text must leave something answerable.
    if options.is_empty() {
        if pick_max.is_some() {
            return Err(format!("{at}pick_max needs options to pick from"));
        }
        if pick_min.is_some_and(|m| m > 1) {
            return Err(format!("{at}pick_min above 1 needs options to pick from"));
        }
        if free_text == Some(false) {
            return Err(format!(
                "{at}free_text: false with no options leaves nothing to answer"
            ));
        }
    } else {
        let max = pick_max.unwrap_or(if multi_select { options.len() as u8 } else { 1 });
        if max == 0 {
            return Err(format!("{at}pick_max must be at least 1"));
        }
        if (max as usize) > options.len() {
            return Err(format!(
                "{at}pick_max {max} exceeds the {} offered options",
                options.len()
            ));
        }
        if pick_min.is_some_and(|min| min > max) {
            return Err(format!(
                "{at}pick_min {} exceeds pick_max {max}",
                pick_min.unwrap_or_default()
            ));
        }
    }
    let header = header
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| crate::types::truncate_str(h, 64).to_string())
        .unwrap_or_default();
    // Consequence-on-silence is one card line, not a body: cap it like a
    // long option description rather than a question.
    let consequence = consequence
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| crate::types::truncate_str(c, 500).to_string())
        .unwrap_or_default();
    let previews =
        decode_ask_previews(preview_params, preview_budget).map_err(|e| format!("{at}{e}"))?;
    Ok((
        crate::types::UserQuestion {
            question: question.to_string(),
            header,
            options,
            multi_select,
            pick_min,
            pick_max,
            free_text,
            previews: Vec::new(),
            consequence,
        },
        previews,
    ))
}

/// Validate `ask_user` parameters into the question list the rail renders:
/// the flat single-question form or the `questions` multi form (up to
/// [`ASK_USER_MAX_QUESTIONS`]), never both. Returns per-question
/// (question, decoded-uncommitted previews) pairs and the effective wait.
pub(crate) fn build_ask_user_questions(
    params: &AskUserParams,
) -> Result<(Vec<BuiltAskQuestion>, u64), String> {
    let wait_seconds = params
        .wait_seconds
        .unwrap_or(ASK_USER_DEFAULT_WAIT_SECS)
        .clamp(1, ASK_USER_MAX_WAIT_SECS);
    let flat = !params.question.trim().is_empty();
    if flat && !params.questions.is_empty() {
        return Err("provide either question or questions, not both".to_string());
    }
    let mut preview_budget = 0usize;
    if params.questions.is_empty() {
        let built = build_one_ask_question(
            "",
            &params.question,
            params.header.as_deref(),
            &params.options,
            &params.previews,
            params.multi_select.unwrap_or(false),
            params.pick_min,
            params.pick_max,
            params.free_text,
            params.consequence.as_deref(),
            &mut preview_budget,
        )?;
        return Ok((vec![built], wait_seconds));
    }
    if params.questions.len() > ASK_USER_MAX_QUESTIONS {
        return Err(format!(
            "too many questions: {} (max {ASK_USER_MAX_QUESTIONS})",
            params.questions.len()
        ));
    }
    let mut built = Vec::with_capacity(params.questions.len());
    for (index, q) in params.questions.iter().enumerate() {
        let at = format!("questions[{index}]: ");
        built.push(build_one_ask_question(
            &at,
            &q.question,
            q.header.as_deref(),
            &q.options,
            &q.previews,
            false,
            q.pick_min,
            q.pick_max,
            q.free_text,
            q.consequence.as_deref(),
            &mut preview_budget,
        )?);
    }
    Ok((built, wait_seconds))
}

/// The agenda actor recorded on an `ask_user`-created item: the caller's
/// gate-resolved binding, with the ASKING session stamped as the acting
/// session. `ask_user` acts as the session it asks for (explicit
/// parameter → URL-injected id → single-session fallback — the same
/// resolution that attributes the rail card), and that session is what
/// late-answer delivery targets; the binding's principal/kind ride along
/// as recorded by the gate.
fn park_actor(
    binding: &crate::access::actor::ActorBinding,
    session_id: &str,
) -> crate::agenda::AgendaActor {
    let mut actor = crate::agenda::AgendaActor::from_binding(binding).unwrap_or_default();
    actor.session_id = Some(session_id.to_string());
    if actor.kind.is_none() {
        actor.kind = Some("agent_session".to_string());
    }
    actor
}

/// The notify dial's hard ceiling (AD S1, M6): `quiet` clamps every
/// notification to Info — still delivered, only loudness changes; the
/// caller names the downgrade in its tool response so under-delivery is
/// never silent. `normal`/`eager` add no ceiling in S1 (eager's taught
/// milestone appetite is S2 vocabulary).
pub(crate) fn clamp_notify_urgency(
    appetite: crate::autonomy::NotifyAppetite,
    requested: crate::types::NotificationUrgency,
) -> crate::types::NotificationUrgency {
    match appetite {
        crate::autonomy::NotifyAppetite::Quiet => crate::types::NotificationUrgency::Info,
        crate::autonomy::NotifyAppetite::Normal | crate::autonomy::NotifyAppetite::Eager => {
            requested
        }
    }
}

/// Parse the ask-level `expiry` (decision-contract) into the parked
/// item's due instant — the same WHEN vocabulary agenda due dates speak
/// ([`crate::ctl::parse_due_ms`]; one parser, two lanes).
pub(crate) fn parse_ask_expiry(expiry: Option<&str>) -> Result<Option<u64>, String> {
    expiry
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(|raw| crate::ctl::parse_due_ms(raw).map_err(|e| format!("expiry: {e}")))
        .transpose()
}

/// Map `ask_user` parameters (flat or multi form) into the per-question
/// park vocabulary the agenda's `Ask` command speaks — the same mapping
/// `intendant ctl ask --park` performs client-side (`ask_park_command`):
/// call-level fields are dropped and the flat form's `multi_select` sugar
/// becomes explicit pick bounds, because the park wire speaks the precise
/// per-question vocabulary only.
pub(crate) fn park_questions(params: &AskUserParams) -> Result<Vec<AskUserQuestionParams>, String> {
    let flat = !params.question.trim().is_empty();
    if flat && !params.questions.is_empty() {
        return Err("provide either question or questions, not both".to_string());
    }
    if !params.questions.is_empty() {
        return Ok(params.questions.clone());
    }
    let mut pick_min = params.pick_min;
    let mut pick_max = params.pick_max;
    if params.multi_select.unwrap_or(false) && pick_max.is_none() && !params.options.is_empty() {
        pick_min = pick_min.or(Some(1));
        pick_max = Some(params.options.len().min(u8::MAX as usize) as u8);
    }
    Ok(vec![AskUserQuestionParams {
        question: params.question.clone(),
        header: params.header.clone(),
        options: params.options.clone(),
        previews: params.previews.clone(),
        pick_min,
        pick_max,
        free_text: params.free_text,
        consequence: params.consequence.clone(),
    }])
}

/// One `ask_user` outcome, shaped for both the returning tool result and
/// the guidance-filled answers map agents read. The legacy top-level
/// `question`/`answer` name the FIRST question; `questions` carries the
/// per-question breakdown (answer + structured `selected` labels when the
/// frontend reported them).
fn ask_result(
    status: &str,
    id: u64,
    session_id: &str,
    questions: &[crate::types::UserQuestion],
    answers: std::collections::HashMap<String, String>,
    selections: Option<&std::collections::HashMap<String, Vec<String>>>,
    guidance: Option<&str>,
) -> serde_json::Value {
    let first_question = questions.first().map(|q| q.question.as_str()).unwrap_or("");
    let answer = answers
        .get(first_question)
        .cloned()
        .or_else(|| answers.values().next().cloned())
        .unwrap_or_default();
    let per_question: Vec<serde_json::Value> = questions
        .iter()
        .map(|q| {
            let mut entry = serde_json::json!({
                "question": q.question,
                "header": q.header,
                "answer": answers.get(&q.question).cloned().unwrap_or_default(),
            });
            if let Some(selected) = selections.and_then(|s| s.get(&q.question)) {
                entry["selected"] = serde_json::json!(selected);
            }
            entry
        })
        .collect();
    let mut result = serde_json::json!({
        "status": status,
        "id": id,
        "session_id": session_id,
        "question": first_question,
        "answer": answer,
        "answers": answers,
        "questions": per_question,
    });
    if let Some(guidance) = guidance {
        result["guidance"] = serde_json::Value::String(guidance.to_string());
    }
    result
}

/// The answered-path result: `ask_result` plus per-question `followup`
/// and `annotations` — and a nudge in `guidance` when any follow-up
/// arrived, so agents reliably address them (in chat or with a narrowed
/// re-ask) instead of skimming past.
#[allow(clippy::too_many_arguments)]
fn ask_result_with_followups(
    status: &str,
    id: u64,
    session_id: &str,
    questions: &[crate::types::UserQuestion],
    answers: std::collections::HashMap<String, String>,
    selections: Option<&std::collections::HashMap<String, Vec<String>>>,
    followups: &std::collections::HashMap<String, String>,
    annotations: &std::collections::HashMap<String, Vec<crate::types::QuestionAnnotation>>,
) -> serde_json::Value {
    let mut result = ask_result(status, id, session_id, questions, answers, selections, None);
    if let Some(entries) = result["questions"].as_array_mut() {
        for entry in entries {
            let Some(question) = entry["question"].as_str().map(str::to_string) else {
                continue;
            };
            if let Some(followup) = followups.get(&question) {
                entry["followup"] = serde_json::Value::String(followup.clone());
            }
            if let Some(notes) = annotations.get(&question) {
                if !notes.is_empty() {
                    entry["annotations"] = serde_json::json!(notes);
                }
            }
        }
    }
    if !followups.is_empty() {
        result["guidance"] = serde_json::Value::String(
            "The user wrote follow-up question(s)/notes on specific questions (see              questions[].followup and questions[].annotations). Address them — reply in the              conversation or raise a narrowed re-ask — before treating the unanswered parts              as settled."
                .to_string(),
        );
    }
    result
}

fn guidance_answers(question: &str, guidance: &str) -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([(question.to_string(), guidance.to_string())])
}

/// The "answered" result of an agenda-backed ask, built from the ITEM's
/// recorded answer (the resolver is the single writer; the waiter observes
/// what was durably recorded). A structured resolution expands into the
/// full per-question breakdown; a plain text answer (typed on the Agenda
/// tab) rides as the first question's answer.
fn ask_result_from_item_answer(
    id: u64,
    session_id: &str,
    questions: &[crate::types::UserQuestion],
    answer: &crate::agenda::AgendaAnswer,
) -> serde_json::Value {
    match &answer.structured {
        Some(resolution) => {
            let answers: std::collections::HashMap<String, String> =
                resolution.answers.clone().into_iter().collect();
            let selections: std::collections::HashMap<String, Vec<String>> =
                resolution.selections.clone().into_iter().collect();
            let followups: std::collections::HashMap<String, String> =
                resolution.followups.clone().into_iter().collect();
            let annotations: std::collections::HashMap<
                String,
                Vec<crate::types::QuestionAnnotation>,
            > = resolution.annotations.clone().into_iter().collect();
            ask_result_with_followups(
                "answered",
                id,
                session_id,
                questions,
                answers,
                Some(&selections),
                &followups,
                &annotations,
            )
        }
        None => {
            let first = questions.first().map(|q| q.question.as_str()).unwrap_or("");
            ask_result(
                "answered",
                id,
                session_id,
                questions,
                guidance_answers(first, &answer.text),
                None,
                None,
            )
        }
    }
}

/// Stamp the agenda item id onto an agenda-backed ask result so agents can
/// reference the durable question (`agenda_list`, `ctl agenda`) from every
/// outcome shape.
fn with_item_id(mut result: serde_json::Value, item_id: &str) -> serde_json::Value {
    result["item_id"] = serde_json::Value::String(item_id.to_string());
    result
}

impl IntendantServer {
    #[tool(
        description = "Ask the user one structured question on the dashboard question rail and BLOCK until they answer (or the wait times out). A question requests input, never permission: it is never auto-approved and answering it never widens autonomy. Provide 0-4 options ({label, description?}); with zero options the user types a free-text answer (free text is always allowed on top of options). Optionally attach up to 4 preview cards (previews: [{label, html | image+media_type | text}]) rendered above the options — show, then ask: prototype variants to pick between, or before/after states to judge. html must be one self-contained document (rendered in a locked-down sandboxed frame — external fetches will not resolve; inline CSS/JS, use data: URLs for images); image is base64. Caps: 2 MB per html, 4 MB per image, 4 KB per text, 8 MB total per ask. Or ask up to 4 questions on ONE panel via questions: [{question, header?, options?, pick_min?, pick_max?, free_text?, previews?}] — pick_min/pick_max bound how many options may be selected (minimum 0 = optional question; default exactly one), free_text: false disables typed answers, and every answer returns together. The user can also attach a follow-up per question and anchored preview notes; a follow-up may STAND IN for an answer — address it (reply in conversation or raise a narrowed re-ask) before treating that part as settled. Returns {status, answer, answers, questions: [{question, header, answer, selected?, followup?, annotations?: [{preview, note}]}]}: status \"answered\" carries the user's choice(s); \"timeout\"/\"dismissed\"/\"pass\" carry best-judgment guidance instead — proceed on your own judgment then. Default wait 300s, max 900; the dashboard shows the expiry as a live countdown, and the user may hold the question open — a held ask blocks past the wait until answered or dismissed. On a daemon with the durable agenda (the default daemon shape), a timed-out or abandoned question does NOT evaporate: it stays open on the agenda — the result carries its item_id — and a later answer is delivered back into this session as a user message at a turn boundary. Set park: true to skip blocking entirely: the question files as a durable agenda item and {status:\"parked\", item_id, ask_id} returns immediately (don't combine with wait_seconds); the reply lands on the item and is delivered the same way. The decision contract for owner asks: mark your committed recommendation by appending \" (Recommended)\" to that option's label, set consequence (per question) to what you will do — or what happens — if it lapses unanswered, and set expiry (\"+2h\", \"+3d\", RFC3339) to when silence starts to mean the consequence; on a park the expiry becomes the item's due date. Expiry is advisory — the question stays OPEN past it. Use park before destructive or hard-to-reverse choices; prefer notify_user when you only need to inform."
    )]
    pub(crate) async fn ask_user(&self, Parameters(params): Parameters<AskUserParams>) -> String {
        match self.ask_user_inner(params).await {
            Ok(value) => value.to_string(),
            Err(message) => format!("ask_user failed: {message}"),
        }
    }

    /// Core of `ask_user`, shared by the stdio `#[tool]` method (which has
    /// no gate-resolved actor) and the HTTP dispatch arm (which passes the
    /// caller's binding via [`Self::ask_user_inner_as_actor`] and maps
    /// `Err` to an `isError` tool result).
    pub(crate) async fn ask_user_inner(
        &self,
        params: AskUserParams,
    ) -> Result<serde_json::Value, String> {
        self.ask_user_inner_as_actor(params, &crate::access::actor::ActorBinding::unattributed())
            .await
    }

    pub(crate) async fn ask_user_inner_as_actor(
        &self,
        params: AskUserParams,
        actor: &crate::access::actor::ActorBinding,
    ) -> Result<serde_json::Value, String> {
        if params.park && params.wait_seconds.is_some() {
            return Err(
                "park doesn't wait — drop wait_seconds (parked questions never expire)".to_string(),
            );
        }
        let wait_seconds = params
            .wait_seconds
            .unwrap_or(ASK_USER_DEFAULT_WAIT_SECS)
            .clamp(1, ASK_USER_MAX_WAIT_SECS);

        // Same session resolution as post_session_note: the HTTP dispatch
        // injects the URL-bound session id (`with_default_mcp_session_id`),
        // an explicit argument wins, then the single-session state fallback.
        let (session_id, interactive_frontends, project_root, log_dir, agenda) = {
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
                state.interactive_frontends,
                state.project_root.clone(),
                state.log_dir.clone(),
                state.agenda.clone(),
            )
        };
        let Some(session_id) = session_id else {
            return Err(
                "no session to ask from; pass session_id (or call through the session-scoped \
                 MCP URL Intendant injected)"
                    .to_string(),
            );
        };

        // park: file the question on the durable agenda INSTEAD of
        // blocking — the same item, blob custody, and rail pipeline as
        // `intendant ctl ask --park`. The reply lands on the item; while
        // the asking session lives it is also delivered back as ordinary
        // follow-up input at a turn boundary.
        if params.park {
            let Some(agenda) = agenda else {
                return Err(
                    "cannot park: agenda unavailable on this daemon (no durable agenda \
                     store in this server shape)"
                        .to_string(),
                );
            };
            let questions = park_questions(&params)?;
            let due_ms = parse_ask_expiry(params.expiry.as_deref())?;
            let item = agenda
                .apply(
                    crate::agenda::AgendaCommand::ask_with_due(questions, due_ms),
                    Some(park_actor(actor, &session_id)),
                )
                .map_err(|e| e.to_string())?;
            let ask_id = item.ask.as_ref().map(|ask| ask.ask_id).unwrap_or_default();
            return Ok(serde_json::json!({
                "status": "parked",
                "item_id": item.id,
                "ask_id": ask_id,
                "session_id": session_id,
            }));
        }

        // No frontend can ever answer in this shape (headless without a web
        // gateway): tell the model to proceed instead of blocking on nobody
        // — the same semantic supervised Claude Code gets headless.
        if !interactive_frontends {
            let (built, _) = build_ask_user_questions(&params)?;
            let question_text = built
                .first()
                .map(|(q, _)| q.question.clone())
                .unwrap_or_default();
            let id = crate::event::next_approval_id();
            let content = format!("No user available to answer: {question_text}");
            self.bus.send(AppEvent::LogEntry {
                session_id: Some(session_id.clone()),
                level: "warn".to_string(),
                source: "system".to_string(),
                content,
                turn: None,
            });
            let questions: Vec<crate::types::UserQuestion> =
                built.into_iter().map(|(q, _)| q).collect();
            return Ok(ask_result(
                "auto_answered",
                id,
                &session_id,
                &questions,
                guidance_answers(&question_text, NO_ANSWER_GUIDANCE),
                None,
                Some(NO_ANSWER_GUIDANCE),
            ));
        }

        // Blocking-as-sugar: with a durable agenda available, a blocking
        // ask IS a parked agenda item plus a live waiter on its outcome —
        // the question survives timeouts and dropped transports instead of
        // evaporating with the waiter.
        if let Some(agenda) = agenda {
            return self
                .ask_user_blocking_agenda(agenda, &params, session_id, wait_seconds, actor)
                .await;
        }

        // Legacy ephemeral blocking ask: no agenda store in this server
        // shape (stdio MCP), so the question lives and dies with this
        // waiter exactly as before.
        let (built, _) = build_ask_user_questions(&params)?;
        let question_text = built
            .first()
            .map(|(q, _)| q.question.clone())
            .unwrap_or_default();
        let id = crate::event::next_approval_id();

        // Commit blob previews into the calling session's upload store —
        // references only from here on (mirrors post_session_note): the
        // broadcast, the reconnect state-line cache, and the session log
        // stay small, and browsers fetch the bytes lazily via /raw. A
        // failure rolls back every blob committed for this ask — across
        // all its questions — so a refused ask strands nothing.
        let scope = crate::global_store::StoreScope::resolve(project_root.as_deref());
        let mut questions: Vec<crate::types::UserQuestion> = Vec::with_capacity(built.len());
        let mut committed_ids: Vec<String> = Vec::new();
        let mut commit_error: Option<String> = None;
        'questions: for (mut question, decoded_previews) in built {
            let mut committed: Vec<crate::types::QuestionPreview> = Vec::new();
            for preview in decoded_previews {
                let source =
                    match preview.source {
                        DecodedPreviewSource::Text(content) => {
                            Ok(crate::types::QuestionPreviewSource::Text { content })
                        }
                        DecodedPreviewSource::Html(html) => commit_preview_blob(
                            html.as_bytes(),
                            &preview.label,
                            "html",
                            "text/html",
                            &log_dir,
                            &session_id,
                            &scope,
                        )
                        .map(|descriptor| crate::types::QuestionPreviewSource::Html {
                            url: preview_raw_url(&descriptor.id),
                            upload_id: descriptor.id,
                        }),
                        DecodedPreviewSource::Image { mime, bytes } => commit_preview_blob(
                            &bytes,
                            &preview.label,
                            super::tools_notes::note_image_extension(mime),
                            mime,
                            &log_dir,
                            &session_id,
                            &scope,
                        )
                        .map(|descriptor| crate::types::QuestionPreviewSource::Image {
                            url: preview_raw_url(&descriptor.id),
                            upload_id: descriptor.id,
                            mime: mime.to_string(),
                        }),
                    };
                match source {
                    Ok(source) => {
                        if let crate::types::QuestionPreviewSource::Html { upload_id, .. }
                        | crate::types::QuestionPreviewSource::Image { upload_id, .. } = &source
                        {
                            committed_ids.push(upload_id.clone());
                        }
                        committed.push(crate::types::QuestionPreview {
                            label: preview.label,
                            source,
                        });
                    }
                    Err(message) => {
                        commit_error = Some(message);
                        break 'questions;
                    }
                }
            }
            question.previews = committed;
            questions.push(question);
        }
        if let Some(message) = commit_error {
            for upload_id in &committed_ids {
                let _ = crate::upload_store::delete_upload(upload_id, &log_dir, &scope);
            }
            return Err(message);
        }

        // Subscribe BEFORE announcing the question (same race as approvals:
        // an instant answer must find the waiter listening).
        let mut events = self.bus.subscribe();
        let mut guard = PendingAskGuard::register(id, Some(session_id.clone()), self.bus.clone());
        let mut ask_deadline = AskDeadline::new(
            tokio::time::Instant::now(),
            std::time::Duration::from_secs(wait_seconds),
        );
        self.bus.send(AppEvent::UserQuestionRequired {
            session_id: Some(session_id.clone()),
            id,
            questions: questions.clone(),
            expires_at_ms: ask_deadline
                .expires_at_unix_ms(tokio::time::Instant::now(), now_unix_ms()),
            held: false,
        });

        loop {
            let wake_at = ask_deadline.wake_at(tokio::time::Instant::now());
            let event = match tokio::time::timeout_at(wake_at, events.recv()).await {
                Err(_) => {
                    // Timed out: clear the rail and hand back guidance.
                    // Unreachable while held — `wake_at` parks a year out
                    // and is re-armed every iteration.
                    guard.resolve("timeout");
                    let guidance = format!(
                        "No answer arrived within {wait_seconds}s. Proceed using your best \
                         judgment based on the context so far; you can re-ask later if it is \
                         still relevant."
                    );
                    return Ok(ask_result(
                        "timeout",
                        id,
                        &session_id,
                        &questions,
                        guidance_answers(&question_text, &guidance),
                        None,
                        Some(&guidance),
                    ));
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    guard.resolve("cancelled");
                    return Ok(ask_result(
                        "dismissed",
                        id,
                        &session_id,
                        &questions,
                        guidance_answers(&question_text, DISMISSED_GUIDANCE),
                        None,
                        Some(DISMISSED_GUIDANCE),
                    ));
                }
                Ok(Ok(event)) => event,
            };
            // Every frontend intent rides the bus as a ControlCommand
            // (web /ws, dashboard tunnel, control socket, MCP twins), so
            // matching here resolves uniformly across daemon shapes. Ids
            // from the process-wide allocator are globally unique — match
            // on id alone.
            let AppEvent::ControlCommand(msg) = event else {
                continue;
            };
            match msg {
                // Hold flip: suspend or resume the countdown, then
                // re-announce the question with the same id so every
                // frontend (and the reconnect state-line cache) carries the
                // current hold state. A same-state repeat is a no-op.
                ControlMsg::HoldQuestion {
                    id: verb_id, held, ..
                } if verb_id == id => {
                    let now = tokio::time::Instant::now();
                    if ask_deadline.set_held(held, now) {
                        self.bus.send(AppEvent::UserQuestionRequired {
                            session_id: Some(session_id.clone()),
                            id,
                            questions: questions.clone(),
                            expires_at_ms: ask_deadline.expires_at_unix_ms(now, now_unix_ms()),
                            held: ask_deadline.held(),
                        });
                    }
                    continue;
                }
                ControlMsg::AnswerQuestion {
                    id: answer_id,
                    answers,
                    selections,
                    followups,
                    annotations,
                    ..
                } if answer_id == id => {
                    guard.resolve("answer");
                    return Ok(ask_result_with_followups(
                        "answered",
                        id,
                        &session_id,
                        &questions,
                        answers,
                        Some(&selections),
                        &followups,
                        &annotations,
                    ));
                }
                // A bare approve comes from callers that only speak the
                // approval verbs. It cannot carry a choice — let the model
                // proceed on its own judgment rather than fabricating one.
                // ApproveAll on a question deliberately does NOT widen
                // autonomy: this waiter only returns text.
                ControlMsg::Approve { id: verb_id, .. }
                | ControlMsg::ApproveAll { id: verb_id, .. }
                    if verb_id == id =>
                {
                    guard.resolve("approve");
                    return Ok(ask_result(
                        "pass",
                        id,
                        &session_id,
                        &questions,
                        guidance_answers(&question_text, PASS_GUIDANCE),
                        None,
                        Some(PASS_GUIDANCE),
                    ));
                }
                ControlMsg::Deny { id: verb_id, .. } if verb_id == id => {
                    guard.resolve("deny");
                    return Ok(ask_result(
                        "dismissed",
                        id,
                        &session_id,
                        &questions,
                        guidance_answers(&question_text, DISMISSED_GUIDANCE),
                        None,
                        Some(DISMISSED_GUIDANCE),
                    ));
                }
                ControlMsg::Skip { id: verb_id, .. } if verb_id == id => {
                    guard.resolve("skip");
                    return Ok(ask_result(
                        "dismissed",
                        id,
                        &session_id,
                        &questions,
                        guidance_answers(&question_text, DISMISSED_GUIDANCE),
                        None,
                        Some(DISMISSED_GUIDANCE),
                    ));
                }
                _ => continue,
            }
        }
    }

    /// Agenda-backed blocking ask (blocking-as-sugar over a parked item).
    ///
    /// The item is created exactly like a park — same validation, blob
    /// custody in the agenda store, minted item + rail ids — then this
    /// waiter announces the question WITH its deadline and waits for the
    /// ITEM's outcome. Resolution ordering has one owner: the daemon-side
    /// resolver (`agenda/ask.rs`) and the Agenda surfaces write outcomes
    /// onto the item; this waiter only OBSERVES the resulting
    /// `AgendaAskOutcome` — so a rail answer, an Agenda-tab answer, and a
    /// complete/retire all resolve the wait identically, and the waiter
    /// can never double-record. On timeout the question does not
    /// evaporate: the item stays open, the rail card converts to its
    /// parked (non-expiring) form, and a later answer flows back into the
    /// still-live session through the supervisor's follow-up delivery.
    async fn ask_user_blocking_agenda(
        &self,
        agenda: std::sync::Arc<crate::agenda::AgendaHandle>,
        params: &AskUserParams,
        session_id: String,
        wait_seconds: u64,
        actor: &crate::access::actor::ActorBinding,
    ) -> Result<serde_json::Value, String> {
        let park = park_questions(params)?;
        let due_ms = parse_ask_expiry(params.expiry.as_deref())?;
        let item = agenda
            .park_ask_for_waiter(park, due_ms, Some(park_actor(actor, &session_id)))
            .map_err(|e| e.to_string())?;
        let ask = item
            .ask
            .clone()
            .ok_or_else(|| "internal: parked item carries no ask payload".to_string())?;
        let id = ask.ask_id;
        let questions = ask.questions;
        let item_id = item.id.clone();
        let question_text = questions
            .first()
            .map(|q| q.question.clone())
            .unwrap_or_default();

        // Subscribe BEFORE announcing (same race discipline as approvals:
        // an instant outcome must find the waiter listening). The waiter
        // itself was registered by `park_ask_for_waiter` before the item
        // became visible.
        let mut events = self.bus.subscribe();
        let mut guard = AgendaAskGuard::adopt(
            id,
            Some(session_id.clone()),
            questions.clone(),
            self.bus.clone(),
        );
        let mut ask_deadline = AskDeadline::new(
            tokio::time::Instant::now(),
            std::time::Duration::from_secs(wait_seconds),
        );
        self.bus.send(AppEvent::UserQuestionRequired {
            session_id: Some(session_id.clone()),
            id,
            questions: questions.clone(),
            expires_at_ms: ask_deadline
                .expires_at_unix_ms(tokio::time::Instant::now(), now_unix_ms()),
            held: false,
        });

        let dismissed_result = |item_id: &str| {
            with_item_id(
                ask_result(
                    "dismissed",
                    id,
                    &session_id,
                    &questions,
                    guidance_answers(&question_text, DISMISSED_GUIDANCE),
                    None,
                    Some(DISMISSED_GUIDANCE),
                ),
                item_id,
            )
        };

        loop {
            let wake_at = ask_deadline.wake_at(tokio::time::Instant::now());
            let event = match tokio::time::timeout_at(wake_at, events.recv()).await {
                Err(_) => {
                    // The wait lapsed. Heal a lagged broadcast first: an
                    // outcome recorded moments ago is read back from the
                    // ledger instead of being reported as a timeout.
                    if let Some(current) = agenda.item_by_id(&item_id) {
                        if current.status != crate::agenda::AgendaStatus::Open {
                            guard.resolve();
                            if let Some(answer) = &current.answer {
                                return Ok(with_item_id(
                                    ask_result_from_item_answer(
                                        id,
                                        &session_id,
                                        &questions,
                                        answer,
                                    ),
                                    &item_id,
                                ));
                            }
                            return Ok(dismissed_result(&item_id));
                        }
                    }
                    // Genuine timeout: stop waiting, keep the question.
                    // The guard converts the rail card to its parked form.
                    guard.abandon_to_parked();
                    let guidance = format!(
                        "No answer arrived within {wait_seconds}s, so you stopped waiting — \
                         but the question did not expire: it stays OPEN on the agenda as \
                         item {item_id}, and the owner can still answer it from the question \
                         rail or the Agenda tab. A later answer will be delivered into this \
                         session as a user message while the session is running. If you \
                         proceed provisionally, say so in the conversation; you can note \
                         the provisional choice on the item with `intendant ctl agenda \
                         patch`."
                    );
                    return Ok(with_item_id(
                        ask_result(
                            "timeout",
                            id,
                            &session_id,
                            &questions,
                            guidance_answers(&question_text, &guidance),
                            None,
                            Some(&guidance),
                        ),
                        &item_id,
                    ));
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    // Bus gone (shutdown): nothing left to announce to.
                    guard.resolve();
                    return Ok(dismissed_result(&item_id));
                }
                Ok(Ok(event)) => event,
            };
            match event {
                // Hold flip: suspend or resume the countdown, then
                // re-announce with the same id so every frontend (and the
                // reconnect state-line cache) carries the current state.
                AppEvent::ControlCommand(ControlMsg::HoldQuestion {
                    id: verb_id, held, ..
                }) if verb_id == id => {
                    let now = tokio::time::Instant::now();
                    if ask_deadline.set_held(held, now) {
                        self.bus.send(AppEvent::UserQuestionRequired {
                            session_id: Some(session_id.clone()),
                            id,
                            questions: questions.clone(),
                            expires_at_ms: ask_deadline.expires_at_unix_ms(now, now_unix_ms()),
                            held: ask_deadline.held(),
                        });
                    }
                }
                // The item's recorded outcome — the single source of
                // resolution, whatever surface wrote it.
                AppEvent::AgendaAskOutcome {
                    item: outcome,
                    action,
                    ..
                } if outcome.id == item_id => {
                    guard.resolve();
                    return Ok(match action.as_str() {
                        "answer" => match &outcome.answer {
                            Some(answer) => with_item_id(
                                ask_result_from_item_answer(id, &session_id, &questions, answer),
                                &item_id,
                            ),
                            None => dismissed_result(&item_id),
                        },
                        // A bare approve carries no choice — proceed on
                        // best judgment (never widens autonomy).
                        "approve" | "approve_all" => with_item_id(
                            ask_result(
                                "pass",
                                id,
                                &session_id,
                                &questions,
                                guidance_answers(&question_text, PASS_GUIDANCE),
                                None,
                                Some(PASS_GUIDANCE),
                            ),
                            &item_id,
                        ),
                        // skip/deny (item stays open, dismissal marker
                        // recorded) and complete/retire (closed without an
                        // answer) all read as a dismissal to the agent.
                        _ => dismissed_result(&item_id),
                    });
                }
                _ => continue,
            }
        }
    }

    #[tool(
        description = "Send the user a fire-and-forget notification and return immediately (never blocks, never enters model context). urgency escalates delivery: \"info\" (default) renders a dashboard toast + transcript row; \"attention\" additionally badges the tab and raises a browser notification when the tab is hidden; \"urgent\" additionally pushes an immediate content-free nudge to the owner's opted-in browsers via the rendezvous — reserve urgent for being blocked or something requiring prompt human action. Caps: 4 KB text. Use ask_user instead when you need an answer."
    )]
    pub(crate) async fn notify_user(
        &self,
        Parameters(params): Parameters<NotifyUserParams>,
    ) -> String {
        match self.notify_user_inner(params).await {
            Ok(value) => value.to_string(),
            Err(message) => format!("notify_user failed: {message}"),
        }
    }

    /// Core of `notify_user`, shared by the stdio `#[tool]` method and the
    /// HTTP dispatch arm (which maps `Err` to an `isError` tool result).
    pub(crate) async fn notify_user_inner(
        &self,
        params: NotifyUserParams,
    ) -> Result<serde_json::Value, String> {
        let text = params.text.trim();
        if text.is_empty() {
            return Err("notification text must not be empty".to_string());
        }
        if text.len() > NOTIFY_USER_MAX_TEXT_BYTES {
            return Err(format!(
                "notification text is {} bytes; max {} KB",
                text.len(),
                NOTIFY_USER_MAX_TEXT_BYTES / 1024
            ));
        }
        let urgency = crate::types::NotificationUrgency::parse(params.urgency.as_deref())?;
        let title = params
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| crate::types::truncate_str(t, 120).to_string());

        let session_id = {
            let state = self.state.read().await;
            params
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
                })
        };
        let Some(session_id) = session_id else {
            return Err(
                "no session to notify from; pass session_id (or call through the \
                 session-scoped MCP URL Intendant injected)"
                    .to_string(),
            );
        };

        // The session's notify dial (Track AD S1): `quiet` is a hard
        // ceiling at info — the notification is still delivered and still
        // lands in the transcript, only its loudness changes, and the
        // downgrade is NAMED in the tool response so under-delivery is
        // never silent. `normal`/`eager` add no ceiling in S1.
        let requested_urgency = urgency;
        let urgency = {
            let autonomy = self.state.read().await.autonomy.clone();
            let appetite = autonomy.read().await.effective_notify(Some(&session_id));
            clamp_notify_urgency(appetite, requested_urgency)
        };

        let id = format!("notif-{}", Uuid::new_v4().simple());
        self.bus.send(AppEvent::UserNotification {
            session_id: Some(session_id.clone()),
            id: id.clone(),
            title,
            text: text.to_string(),
            urgency,
            ts: now_unix_ms(),
        });

        let mut result = serde_json::json!({
            "status": "sent",
            "id": id,
            "session_id": session_id,
            "urgency": urgency.as_str(),
        });
        if urgency != requested_urgency {
            result["requested_urgency"] =
                serde_json::Value::String(requested_urgency.as_str().to_string());
            result["note"] = serde_json::Value::String(format!(
                "urgency clamped to {} by this session's notify dial (quiet)",
                urgency.as_str()
            ));
        }
        Ok(result)
    }
}
