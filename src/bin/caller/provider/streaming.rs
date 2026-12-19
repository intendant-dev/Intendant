//! The shared SSE streaming core: byte-accurate chunk→event framing and
//! the provider-agnostic stream driver. The three providers carried
//! near-identical hand-rolled SSE loops that had already drifted on
//! protocol details; the mechanics live here exactly once, and each
//! provider keeps only its event vocabulary as an [`SseFold`]
//! implementation (the same seam discipline as the request-build helpers:
//! behavior differences stay per-provider, never `if provider == …` in
//! shared code).

use super::{ProviderHttpResponse, StreamEvent};
use crate::error::CallerError;
use futures_util::StreamExt;

/// Byte-accurate SSE event framing. Network chunks accumulate as raw
/// bytes and are drained by offset (`pos`), compacting only when the
/// consumed prefix outgrows the live tail — no per-line reallocation.
/// Text conversion happens per complete line, so a chunk boundary that
/// splits a multibyte UTF-8 codepoint (common with CJK/emoji streaming)
/// never manufactures U+FFFD replacement characters; a genuinely invalid
/// byte still degrades to U+FFFD.
///
/// Framing follows the SSE wire format: `\n` line endings with trailing
/// `\r`s stripped (CRLF parity with the old `trim_end_matches('\r')`),
/// blank-line event boundaries, multi-line `data:` fields joined with
/// `\n` (the behavior `parse_sse_line` documented but none of the three
/// loops implemented), and an optional `event:` type. Comment (`:`),
/// `id:`, `retry:`, and unknown lines are ignored, as the per-line loops
/// ignored them. Only `data: `/`event: ` with the space are recognized —
/// the exact acceptance set of the loops this replaces.
pub(crate) struct SseFramer {
    /// Raw unconsumed bytes; `pos` is the consumed prefix.
    buf: Vec<u8>,
    pos: usize,
    /// Accumulators for the in-progress event.
    event_type: Option<String>,
    data: String,
    have_data: bool,
    /// Storage for the event handed out by the last `next_event`/`finish`
    /// call — [`SseEvent`] borrows from here instead of allocating.
    out_event: Option<String>,
    out_data: String,
}

/// One framed SSE event, borrowed from the framer.
pub(crate) struct SseEvent<'a> {
    /// The `event:` field, when the provider sent one (Anthropic does).
    /// None of the current folds dispatch on it — the payload's own JSON
    /// `type` field is the vocabulary — but the framer surfaces it so
    /// they could (framing tests pin it).
    #[allow(dead_code)]
    pub(crate) event: Option<&'a str>,
    /// The joined `data:` payload. Never empty: events without data lines
    /// dispatch nothing (SSE spec, and the old loops skipped blank and
    /// non-`data:` lines the same way).
    pub(crate) data: &'a str,
}

impl SseFramer {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
            event_type: None,
            data: String::new(),
            have_data: false,
            out_event: None,
            out_data: String::new(),
        }
    }

    /// Append a raw network chunk.
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        // Compact when the dead prefix outgrows the live tail: amortized
        // O(bytes) total, instead of a per-line memmove of the remainder.
        if self.pos > 0 && self.pos > self.buf.len() / 2 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Pop the next complete event, if a blank-line boundary has arrived.
    /// The partial tail (unterminated line or unterminated event) stays
    /// buffered for the next chunk.
    pub(crate) fn next_event(&mut self) -> Option<SseEvent<'_>> {
        loop {
            let rel_newline = self.buf[self.pos..].iter().position(|&b| b == b'\n')?;
            let line_start = self.pos;
            let mut line_end = line_start + rel_newline;
            self.pos = line_end + 1;
            while line_end > line_start && self.buf[line_end - 1] == b'\r' {
                line_end -= 1;
            }
            if line_end == line_start {
                // Blank line: event boundary. Dispatch only when data
                // accumulated — an event with an empty data buffer
                // dispatches nothing (SSE spec; heartbeat blank lines and
                // bare `event:` lines fell through the old loops too).
                if self.have_data {
                    self.out_event = self.event_type.take();
                    self.out_data = std::mem::take(&mut self.data);
                    self.have_data = false;
                    return Some(SseEvent {
                        event: self.out_event.as_deref(),
                        data: &self.out_data,
                    });
                }
                self.event_type = None;
                continue;
            }
            let line = String::from_utf8_lossy(&self.buf[line_start..line_end]);
            if let Some(value) = line.strip_prefix("data: ") {
                if self.have_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.have_data = true;
            } else if let Some(value) = line.strip_prefix("event: ") {
                self.event_type = Some(value.to_string());
            }
        }
    }

    /// Flush the in-progress event at end-of-stream. The per-line loops
    /// processed every complete `data:` line immediately, so a stream
    /// whose final event is not blank-line-terminated must still
    /// dispatch — spec-pedantic discard here would be silent data loss
    /// relative to the loops this replaces. A trailing *partial line*
    /// (no `\n`) stays undelivered, exactly as before.
    pub(crate) fn finish(&mut self) -> Option<SseEvent<'_>> {
        if !self.have_data {
            return None;
        }
        self.out_event = self.event_type.take();
        self.out_data = std::mem::take(&mut self.data);
        self.have_data = false;
        Some(SseEvent {
            event: self.out_event.as_deref(),
            data: &self.out_data,
        })
    }
}

/// Why a stream died after a successful open. Typed so the agent loop can
/// classify mid-stream failures structurally; the legacy
/// `"Stream error"` string match stays as a compatibility fallback, not
/// the contract.
pub(crate) enum StreamFailure {
    /// The chunk stream failed mid-body. Open-side failures never reach
    /// the driver: request-open status and transport retries live in
    /// `send_with_retry`, and the callers accept the status before
    /// handing the response over.
    Chunk { source: String },
    /// A fold rejected an event. None of the current folds produce one —
    /// unparseable payloads degrade to a logged drop (see [`EventJson`])
    /// exactly as the old loops silently dropped them — but the lane
    /// exists so a fold can fail typed.
    Fold(CallerError),
}

impl StreamFailure {
    /// Collapse into the caller-facing error, preserving the exact legacy
    /// message shape (`Provider error: Stream error: …`) that session
    /// logs carry and the agent loop's fallback string match accepts.
    pub(crate) fn into_caller_error(self) -> CallerError {
        match self {
            StreamFailure::Chunk { source } => CallerError::StreamChunk(source),
            StreamFailure::Fold(e) => e,
        }
    }
}

/// A provider's arm of the stream driver: folds one SSE `data:` payload
/// into its in-progress response state. `[DONE]` never reaches a fold —
/// the driver consumes it.
pub(crate) trait SseFold {
    fn on_data(
        &mut self,
        data: &str,
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<(), CallerError>;
}

/// Run one SSE response through a provider fold: bytes → [`SseFramer`] →
/// `[DONE]` filtering → `fold.on_data` per event, with the end-of-stream
/// flush. The single implementation of the shell the three provider
/// loops used to mirror.
pub(crate) async fn run_sse_stream<F: SseFold>(
    response: ProviderHttpResponse,
    fold: &mut F,
    on_event: &(dyn Fn(StreamEvent) + Send + Sync),
) -> Result<(), StreamFailure> {
    drive_sse_stream(response.bytes_stream(), fold, on_event).await
}

/// [`run_sse_stream`]'s transport-generic core, split out so tests can
/// drive the full framer+fold path from scripted chunk sequences without
/// an HTTP response.
pub(crate) async fn drive_sse_stream<F, S>(
    mut stream: S,
    fold: &mut F,
    on_event: &(dyn Fn(StreamEvent) + Send + Sync),
) -> Result<(), StreamFailure>
where
    F: SseFold,
    S: futures_util::Stream<Item = Result<bytes::Bytes, String>> + Unpin,
{
    let mut framer = SseFramer::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|source| StreamFailure::Chunk { source })?;
        framer.push(&chunk);
        while let Some(event) = framer.next_event() {
            if event.data == "[DONE]" {
                continue;
            }
            fold.on_data(event.data, on_event)
                .map_err(StreamFailure::Fold)?;
        }
    }
    if let Some(event) = framer.finish() {
        if event.data != "[DONE]" {
            fold.on_data(event.data, on_event)
                .map_err(StreamFailure::Fold)?;
        }
    }
    Ok(())
}

/// The shared `data:` → JSON parse with first-failure observability. The
/// old loops dropped unparseable payloads silently (`if let Ok(...)`);
/// the first one per stream now leaves a masked, truncated stderr note so
/// a protocol break is diagnosable. Each fold owns one — the flag is
/// per-stream state.
pub(crate) struct EventJson {
    logged_unparseable: bool,
}

impl EventJson {
    pub(crate) fn new() -> Self {
        Self {
            logged_unparseable: false,
        }
    }

    pub(crate) fn parse(&mut self, data: &str) -> Option<serde_json::Value> {
        match serde_json::from_str(data) {
            Ok(value) => Some(value),
            Err(e) => {
                if !self.logged_unparseable {
                    self.logged_unparseable = true;
                    let head: String = data.chars().take(120).collect();
                    eprintln!(
                        "[provider] dropping unparseable SSE data payload (first this stream): {e}: {}",
                        super::mask_api_keys(&head)
                    );
                }
                None
            }
        }
    }
}
