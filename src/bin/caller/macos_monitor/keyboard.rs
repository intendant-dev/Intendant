//! Bounded read-only observation of an exact bound window's application-local
//! AX keyboard receiver. This is neither a keyboard capability nor a retained
//! authority: the helper retains no receiver object after producing the report.

use super::controls::{self, KeyboardMetadata, Native, Safety};
#[cfg(test)]
use super::placement::WindowIdentity;
use super::placement::{self, Bounds, Observation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadMacosWindowKeyboardTargetParams {
    /// Exact retained owned-monitor window binding, never a PID, window ID or
    /// receiver token.
    pub binding: String,
}

/// Deliberately small public observation. In particular it never contains an
/// AX label, AXValue, native pointer, document/app metadata or a reusable
/// receiver/authority token.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyboardTarget {
    pub role: String,
    pub bounds: Bounds,
    pub enabled: bool,
    pub keyboard_dispatch_supported: bool,
}

impl KeyboardTarget {
    pub(super) fn valid_reply(&self) -> bool {
        !self.role.is_empty()
            && self.role != "AXWindow"
            && self.role.len() <= 64
            && self.bounds.validate().is_ok()
            && !self.keyboard_dispatch_supported
    }
}

fn locate<N: Native>(
    native: &mut N,
    window: &N::Window,
    receiver: &N::Element,
    deadline: Instant,
) -> Result<Vec<N::Element>, String> {
    let mut stack = vec![vec![native.root(window)?]];
    let mut visited = Vec::new();
    while let Some(path) = stack.pop() {
        placement::time_left(deadline)?;
        let depth = path.len() - 1;
        if depth > controls::MAX_DEPTH {
            return Err("AX keyboard receiver traversal depth limit exceeded".into());
        }
        let element = path.last().expect("rooted AX path");
        if visited.len() == controls::MAX_NODES
            || visited.iter().any(|seen| native.equal(seen, element))
        {
            return Err("AX keyboard receiver traversal node limit or cycle".into());
        }
        visited.push(element.clone());
        let safety = native.safety(element, deadline)?;
        if safety.secure {
            if native.equal(element, receiver) {
                return Err("focused keyboard receiver is protected".into());
            }
            continue;
        }
        if native.equal(element, receiver) {
            native.member(window, &path, deadline)?;
            return Ok(path);
        }
        let children = native.children(element, deadline).map_err(|e| {
            format!(
                "AX keyboard receiver traversal depth {}: {e}",
                path.len() - 1
            )
        })?;
        if children.len() > controls::MAX_CHILDREN
            || (depth >= controls::MAX_DEPTH && !children.is_empty())
            || visited.len() + stack.len() + children.len() > controls::MAX_NODES
        {
            return Err("AX keyboard receiver traversal children/depth/node limit exceeded".into());
        }
        for child in children.into_iter().rev() {
            let mut next = path.clone();
            next.push(child);
            stack.push(next);
        }
    }
    Err("application-local focused receiver is absent from retained window".into())
}

fn current_target<N: Native>(
    native: &mut N,
    window: &N::Window,
    path: &[N::Element],
    receiver: &N::Element,
    deadline: Instant,
) -> Result<(Safety, KeyboardMetadata), String> {
    if path.len() <= 1 {
        return Err("application-local focus is the retained window, not a receiver".into());
    }
    let element = path.last().ok_or("empty retained keyboard receiver path")?;
    if !native.equal(element, receiver) {
        return Err("focused keyboard receiver identity changed during traversal".into());
    }
    native.member(window, path, deadline)?;
    let safety = native.safety(element, deadline)?;
    if safety.secure {
        return Err("focused keyboard receiver is protected".into());
    }
    let metadata = native.keyboard_metadata(element, &safety.role, deadline)?;
    placement::time_left(deadline)?;
    Ok((safety, metadata))
}

fn same_metadata(before: &KeyboardMetadata, after: &KeyboardMetadata) -> Result<(), String> {
    if before.bounds != after.bounds || before.enabled != after.enabled {
        return Err(
            "keyboard receiver geometry or enabled state changed during observation".into(),
        );
    }
    Ok(())
}

fn target_bounds(
    metadata: &KeyboardMetadata,
    window: Observation,
    monitor: Bounds,
) -> Result<(), String> {
    if !window.ax.contains(metadata.bounds)
        || !window.cg.contains(metadata.bounds)
        || !monitor.contains(metadata.bounds)
    {
        return Err("keyboard receiver geometry is outside retained window or monitor".into());
    }
    Ok(())
}

pub(super) struct ReceiverSnapshot<E, F> {
    pub target: KeyboardTarget,
    pub receiver: E,
    pub path: Vec<E>,
    pub focus: F,
    pub window: Observation,
}

impl<N: Native> placement::Windows<N> {
    /// Reads current state without clearing semantic or pointer inventories and
    /// without retaining a receiver after return.
    pub(super) fn read_keyboard_target(
        &mut self,
        id: u32,
        geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<KeyboardTarget, String> {
        self.keyboard_snapshot(id, geometry, Instant::now() + placement::BUDGET, None)
            .map(|snapshot| snapshot.target)
    }

    pub(super) fn keyboard_snapshot(
        &mut self,
        id: u32,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
        deadline: Instant,
        retained: Option<&ReceiverSnapshot<N::Element, N::Focus>>,
    ) -> Result<ReceiverSnapshot<N::Element, N::Focus>, String> {
        let binding = self.bindings.get(&id).ok_or("stale window binding")?;

        let before = controls::check_window(
            &mut self.native,
            &binding.window,
            binding.identity,
            binding.geometry,
            &mut || geometry(binding.monitor),
            deadline,
        )?;
        // This records the human global focused object only as an unchanged
        // before/after witness. It is never used to choose the receiver.
        let human_before = self.native.keyboard_human_focus(deadline)?;
        let receiver = self
            .native
            .keyboard_focused(&binding.window, binding.identity, deadline)?;
        let path = if let Some(retained) = retained {
            if !self.native.equal(&receiver, &retained.receiver) {
                return Err("prepared keyboard receiver changed; no replacement selected".into());
            }
            retained.path.clone()
        } else {
            locate(&mut self.native, &binding.window, &receiver, deadline)?
        };
        let (safety, metadata) = current_target(
            &mut self.native,
            &binding.window,
            &path,
            &receiver,
            deadline,
        )?;
        target_bounds(&metadata, before, binding.geometry)?;

        // Required rechecks after native metadata reads. A stale retained AX
        // object, bridge edge, monitor/window geometry or protected transition
        // never turns into a nearby replacement receiver.
        self.native.member(&binding.window, &path, deadline)?;
        let after_metadata = self
            .native
            .safety(path.last().expect("receiver path"), deadline)?;
        if after_metadata.secure || after_metadata.role != safety.role {
            return Err(
                "keyboard receiver protected state or role changed during observation".into(),
            );
        }
        let metadata_after = self.native.keyboard_metadata(
            path.last().expect("receiver path"),
            &safety.role,
            deadline,
        )?;
        same_metadata(&metadata, &metadata_after)?;
        target_bounds(&metadata_after, before, binding.geometry)?;
        controls::same_window(
            before,
            controls::check_window(
                &mut self.native,
                &binding.window,
                binding.identity,
                binding.geometry,
                &mut || geometry(binding.monitor),
                deadline,
            )?,
        )?;

        let receiver_after =
            self.native
                .keyboard_focused(&binding.window, binding.identity, deadline)?;
        if !self.native.equal(&receiver, &receiver_after) {
            return Err("application-local focused receiver changed during observation".into());
        }
        self.native.member(&binding.window, &path, deadline)?;
        let final_safety = self
            .native
            .safety(path.last().expect("receiver path"), deadline)?;
        if final_safety.secure || final_safety.role != safety.role {
            return Err(
                "keyboard receiver protected state or role changed during observation".into(),
            );
        }
        let metadata_final = self.native.keyboard_metadata(
            path.last().expect("receiver path"),
            &safety.role,
            deadline,
        )?;
        same_metadata(&metadata, &metadata_final)?;
        target_bounds(&metadata_final, before, binding.geometry)?;
        // Close protected-membership checks after the last metadata read.
        self.native.member(&binding.window, &path, deadline)?;
        let checked = self
            .native
            .safety(path.last().expect("receiver path"), deadline)?;
        if checked.secure || checked.role != safety.role {
            return Err("keyboard receiver safety changed after final metadata".into());
        }
        controls::same_window(
            before,
            controls::check_window(
                &mut self.native,
                &binding.window,
                binding.identity,
                binding.geometry,
                &mut || geometry(binding.monitor),
                deadline,
            )?,
        )?;
        if self.native.keyboard_human_focus(deadline)? != human_before {
            return Err(
                "human global focused object changed during keyboard receiver observation".into(),
            );
        }
        // The global-focus witness itself is a native read. Close the window
        // witness after it, so neither observation can race a geometry change
        // into a successful report.
        controls::same_window(
            before,
            controls::check_window(
                &mut self.native,
                &binding.window,
                binding.identity,
                binding.geometry,
                &mut || geometry(binding.monitor),
                deadline,
            )?,
        )?;
        // Validate receiver metadata again after the final focus/window reads.
        // These are bounded observations, never an atomic or lasting focus lock.
        let (latest_safety, latest_metadata) = current_target(
            &mut self.native,
            &binding.window,
            &path,
            &receiver,
            deadline,
        )?;
        if latest_safety.role != safety.role {
            return Err("keyboard receiver role changed at final checkpoint".into());
        }
        same_metadata(&metadata, &latest_metadata)?;
        target_bounds(&latest_metadata, before, binding.geometry)?;
        self.native.member(&binding.window, &path, deadline)?;
        let result = KeyboardTarget {
            role: safety.role,
            bounds: metadata.bounds,
            enabled: metadata.enabled,
            keyboard_dispatch_supported: false,
        };
        if !result.valid_reply() {
            return Err("invalid keyboard receiver observation".into());
        }
        // The private protocol must reject rather than truncate a malformed or
        // oversized report before anything reaches its stdout transport.
        super::protocol::encode(&super::protocol::Reply {
            seq: u64::MAX,
            result: super::protocol::Outcome::KeyboardTarget {
                target: result.clone(),
            },
        })?;
        placement::time_left(deadline)?;
        if let Some(retained) = retained {
            controls::same_window(retained.window, before)?;
            if result != retained.target || human_before != retained.focus {
                return Err("prepared keyboard receiver metadata or human focus changed".into());
            }
        }
        Ok(ReceiverSnapshot {
            target: result,
            receiver,
            path,
            focus: human_before,
            window: before,
        })
    }
}
