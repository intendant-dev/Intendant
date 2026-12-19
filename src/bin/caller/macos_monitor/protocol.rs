//! Private, versioned pipe protocol. Window identities carry explicit PIDs; monitor selectors never adopt
//! native display IDs. Length limits apply before JSON allocation/deserialization.

use super::controls::{ActionResult, Control, ElementAction};
use super::keyboard::KeyboardTarget;
use super::placement::{Bounds, Candidate, PlacementResult, WindowIdentity};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};

pub(super) const HELPER_ARG: &str = "--private-macos-monitor-helper-v1";
pub(super) const MAX_LINE: usize = 16 * 1024;
pub(super) const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub seq: u64,
    pub op: Operation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Operation {
    Create {
        width: u32,
        height: u32,
    },
    Resolve {
        handle: u32,
    },
    Destroy {
        handle: u32,
    },
    ListWindows {
        pid: i32,
    },
    BindWindow {
        handle: u32,
        identity: WindowIdentity,
        candidate: String,
    },
    PlaceWindow {
        binding: u32,
        bounds: Bounds,
    },
    ValidatePageWindow {
        binding: u32,
    },
    ReadWindowElements {
        binding: u32,
    },
    ReadKeyboardTarget {
        binding: u32,
    },
    ActWindowElement {
        binding: u32,
        element: String,
        action: ElementAction,
    },
    PreparePointer {
        binding: u32,
        point: super::pointer::Point,
    },
    ClickPointer {
        binding: u32,
        token: String,
    },
    PrepareScroll {
        binding: u32,
        point: super::pointer::Point,
        delta_y: i32,
    },
    ScrollPointer {
        binding: u32,
        token: String,
    },
    PrepareArrowLeft {
        binding: u32,
    },
    PressArrowLeft {
        binding: u32,
        token: String,
    },
    PrepareArrow {
        binding: u32,
    },
    PressArrow {
        binding: u32,
        token: String,
    },
    UnbindWindow {
        binding: u32,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reply {
    pub seq: u64,
    pub result: Outcome,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Outcome {
    Ready {
        version: u32,
    },
    Monitor {
        handle: u32,
        native_id: u32,
        width: u32,
        height: u32,
    },
    Destroyed {
        handle: u32,
    },
    Windows {
        candidates: Vec<Candidate>,
    },
    BoundWindow {
        binding: u32,
    },
    PlacedWindow {
        result: PlacementResult,
    },
    ValidatedPageWindow {
        observation: super::placement::Observation,
    },
    WindowElements {
        controls: Vec<Control>,
    },
    KeyboardTarget {
        target: KeyboardTarget,
    },
    ActedWindowElement {
        result: ActionResult,
    },
    PreparedPointer {
        prepared: super::pointer::Prepared,
    },
    ClickedPointer {
        result: super::pointer::ClickResult,
    },
    PreparedScroll {
        prepared: super::scroll::PreparedScroll,
    },
    ScrolledPointer {
        result: super::scroll::ScrollResult,
    },
    PreparedArrow {
        prepared: super::arrow::Prepared,
    },
    PressedArrow {
        result: super::arrow::ArrowResult,
    },
    UnboundWindow {
        binding: u32,
    },
    Error {
        message: String,
        fatal: bool,
    },
}

pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>, String> {
    let mut line = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if line.len() >= MAX_LINE {
        return Err("monitor protocol line too long".into());
    }
    line.push(b'\n');
    Ok(line)
}

pub(super) fn read_line(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    loop {
        let bytes = reader.fill_buf().map_err(|e| e.to_string())?;
        if bytes.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err("truncated monitor protocol line".into())
            };
        }
        let n = bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |n| n + 1);
        if line.len() + n > MAX_LINE {
            return Err("monitor protocol line too long".into());
        }
        line.extend_from_slice(&bytes[..n]);
        reader.consume(n);
        if line.last() == Some(&b'\n') {
            return Ok(Some(line));
        }
    }
}

pub(super) fn write_reply(
    writer: &mut impl Write,
    seq: u64,
    result: Outcome,
) -> Result<(), String> {
    writer
        .write_all(&encode(&Reply { seq, result })?)
        .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())
}
