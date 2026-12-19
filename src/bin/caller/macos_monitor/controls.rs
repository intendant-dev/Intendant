//! Bounded semantic controls on the exact retained window. This engine has no
//! native dependencies; AX objects and their ancestry stay on the helper thread.
use super::placement::{self, Bounds, Observation, WindowIdentity};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::Instant;

pub(crate) const MAX_NODES: usize = 128;
// Chromium 153 fixture reaches depth 13 with only 51 nodes. Keep all other
// budgets unchanged; depth remains finite and exact ancestry remains retained.
pub(crate) const MAX_DEPTH: usize = 16;
pub(crate) const MAX_CHILDREN: usize = 32;
pub(crate) const MAX_CONTROLS: usize = 16;
pub(crate) const MAX_LABEL: usize = 128;
pub(crate) const MAX_TEXT: usize = 1024;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ElementAction {
    // Struct variant makes deny_unknown_fields reject extra press arguments.
    Press {},
    SetValue { text: String },
}
impl ElementAction {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if matches!(self, Self::SetValue { text } if text.len() > MAX_TEXT) {
            return Err("text exceeds 1024 UTF-8 bytes".into());
        }
        Ok(())
    }
    fn operation(&self) -> SupportedOperation {
        match self {
            Self::Press {} => SupportedOperation::Press,
            Self::SetValue { .. } => SupportedOperation::SetValue,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SupportedOperation {
    Press,
    SetValue,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadMacosWindowElementsParams {
    pub binding: String,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActMacosWindowElementParams {
    pub binding: String,
    pub element: String,
    pub action: ElementAction,
}

pub(crate) fn validate_token(token: &str) -> Result<(), String> {
    if !token.strip_prefix("macos_element:").is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err("invalid opaque window element token".into());
    }
    Ok(())
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Control {
    pub element: String,
    pub role: String,
    pub label: String,
    pub bounds: Bounds,
    pub operations: Vec<SupportedOperation>,
}
impl Control {
    pub(super) fn valid_reply(&self) -> bool {
        validate_token(&self.element).is_ok()
            && self.label.len() <= MAX_LABEL
            && self.bounds.validate().is_ok()
            && match self.role.as_str() {
                "AXButton" | "AXCheckBox" | "AXRadioButton" => {
                    self.operations == [SupportedOperation::Press]
                }
                "AXTextField" | "AXTextArea" => self.operations == [SupportedOperation::SetValue],
                _ => false,
            }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActionStatus {
    Verified,
    Dispatched,
    Partial,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActionResult {
    pub status: ActionStatus,
    pub operation: SupportedOperation,
    pub action_attempted: bool,
    pub before: Bounds,
    pub after: Option<Bounds>,
    pub value_matches: Option<bool>,
    pub focus_interference: Option<bool>,
    pub effects_unconfirmed: bool,
    pub detail: Option<String>,
}
impl ActionResult {
    pub(crate) fn successful(&self) -> bool {
        matches!(
            self.status,
            ActionStatus::Verified | ActionStatus::Dispatched
        )
    }
    pub(super) fn valid_reply(&self) -> bool {
        self.before.validate().is_ok()
            && self.after.is_none_or(|b| b.validate().is_ok())
            && self.detail.as_ref().is_none_or(|s| s.len() <= 2048)
            && match self.status {
                ActionStatus::Verified => {
                    self.action_attempted
                        && self.operation == SupportedOperation::SetValue
                        && self.value_matches == Some(true)
                        && self.focus_interference == Some(false)
                        && !self.effects_unconfirmed
                        && self.detail.is_none()
                        && self.after == Some(self.before)
                }
                ActionStatus::Dispatched => {
                    self.action_attempted
                        && self.operation == SupportedOperation::Press
                        && self.value_matches.is_none()
                        && self.focus_interference == Some(false)
                        && self.effects_unconfirmed
                        && self.detail.is_none()
                        && self.after == Some(self.before)
                }
                ActionStatus::Partial => self.effects_unconfirmed == self.action_attempted,
            }
    }
}

/// Safety is read BEFORE labels, children or values, even on a later readback.
pub(crate) struct Safety {
    pub role: String,
    pub secure: bool,
}
#[derive(Clone)]
pub(crate) struct Metadata {
    pub label: String,
    pub bounds: Bounds,
    pub enabled: bool,
    pub press: bool,
    pub value_settable: bool,
}
/// The keyboard-target inspection reads only the receiver geometry and enabled
/// state. It deliberately has no label, value, operation or token field.
#[derive(Clone)]
pub(crate) struct KeyboardMetadata {
    pub bounds: Bounds,
    pub enabled: bool,
}
/// Implementations may not resolve replacements by title, identifier or path.
/// No Send/Sync bound: Elements can be !Send AX wrappers retained on main.
pub(crate) trait Native: placement::Native {
    type Element: Clone;
    fn root(&mut self, _window: &Self::Window) -> Result<Self::Element, String> {
        Err("semantic AX controls unavailable".into())
    }
    fn equal(&self, _a: &Self::Element, _b: &Self::Element) -> bool {
        false
    }
    fn safety(&mut self, _element: &Self::Element, _deadline: Instant) -> Result<Safety, String> {
        Err("semantic AX controls unavailable".into())
    }
    /// Request cap+1 children; overflow is an error, never silently truncate.
    fn children(
        &mut self,
        _element: &Self::Element,
        _deadline: Instant,
    ) -> Result<Vec<Self::Element>, String> {
        Err("semantic AX controls unavailable".into())
    }
    fn metadata(
        &mut self,
        _element: &Self::Element,
        _role: &str,
        _deadline: Instant,
    ) -> Result<Metadata, String> {
        Err("semantic AX controls unavailable".into())
    }
    /// Recheck AXWindow, each exact AXParent link and reciprocal bounded current
    /// AXChildren membership, including the window root. Never select replacements.
    fn member(
        &mut self,
        _window: &Self::Window,
        _path: &[Self::Element],
        _deadline: Instant,
    ) -> Result<(), String> {
        Err("semantic AX controls unavailable".into())
    }
    fn press(&mut self, _element: &Self::Element, _deadline: Instant) -> Result<(), String> {
        Err("semantic AX controls unavailable".into())
    }
    fn set_value(
        &mut self,
        _element: &Self::Element,
        _text: &str,
        _deadline: Instant,
    ) -> Result<(), String> {
        Err("semantic AX controls unavailable".into())
    }
    /// Exact bounded comparison only; the native value never leaves the adapter.
    fn value_matches(
        &mut self,
        _element: &Self::Element,
        _text: &str,
        _deadline: Instant,
    ) -> Result<bool, String> {
        Err("semantic AX controls unavailable".into())
    }
    /// Application-local focused receiver for the exact retained process and
    /// window. Implementations must use strict typed AX copies and never
    /// substitute system-wide focus or a replacement selected by metadata.
    fn keyboard_focused(
        &mut self,
        _window: &Self::Window,
        _identity: WindowIdentity,
        _deadline: Instant,
    ) -> Result<Self::Element, String> {
        Err("macOS keyboard receiver inspection unavailable".into())
    }
    /// Read only enabled state and geometry after the caller has checked the
    /// receiver's non-protected role. Labels, AXValue and action capabilities
    /// are intentionally outside this observation.
    fn keyboard_metadata(
        &mut self,
        _element: &Self::Element,
        _role: &str,
        _deadline: Instant,
    ) -> Result<KeyboardMetadata, String> {
        Err("macOS keyboard receiver inspection unavailable".into())
    }
    /// Human global focus is a stability witness only. The reported receiver
    /// comes from application-local focus, never from this observation.
    fn keyboard_human_focus(&mut self, deadline: Instant) -> Result<Self::Focus, String> {
        placement::Native::focus(self, deadline)
    }
}
struct Retained<E> {
    control: Control,
    path: Vec<E>,
}
struct Snapshot<E, F> {
    binding: u32,
    window: Observation,
    focus: F,
    controls: Vec<Retained<E>>,
}
pub(super) struct Inventory<E, F>(Option<Snapshot<E, F>>);
impl<E, F> Default for Inventory<E, F> {
    fn default() -> Self {
        Self(None)
    }
}
impl<E, F> Inventory<E, F> {
    pub(super) fn clear(&mut self) {
        self.0 = None;
    }
    pub(super) fn invalidate(&mut self, binding: u32) {
        if self.0.as_ref().is_some_and(|s| s.binding == binding) {
            self.clear();
        }
    }
}

fn operations(s: &Safety, m: &Metadata) -> Vec<SupportedOperation> {
    if s.secure || !m.enabled {
        return vec![];
    }
    match s.role.as_str() {
        "AXButton" | "AXCheckBox" | "AXRadioButton" if m.press => vec![SupportedOperation::Press],
        "AXTextField" | "AXTextArea" if m.value_settable => vec![SupportedOperation::SetValue],
        _ => vec![],
    }
}
pub(super) fn check_window<N: Native>(
    native: &mut N,
    window: &N::Window,
    identity: WindowIdentity,
    monitor: Bounds,
    geometry: &mut impl FnMut() -> Result<Bounds, String>,
    deadline: Instant,
) -> Result<Observation, String> {
    placement::time_left(deadline)?;
    if geometry()? != monitor {
        return Err("owned monitor geometry changed; rebind explicitly".into());
    }
    let o = native.observe(window, identity, deadline)?;
    if !o.ax.close(o.cg) || !monitor.contains(o.ax) || !monitor.contains(o.cg) {
        return Err("entire AX/CG window rectangle must lie inside retained owned monitor".into());
    }
    placement::time_left(deadline)?;
    Ok(o)
}
pub(super) fn same_window(a: Observation, b: Observation) -> Result<(), String> {
    if a.ax != b.ax || a.cg != b.cg {
        return Err("window moved since element snapshot".into());
    }
    Ok(())
}
/// DFS rooted ONLY at the retained window. Paths retain exact ancestors; this
/// also bounds retained references to 16 * (depth + 1), not a second inventory.
fn walk<N: Native>(
    native: &mut N,
    window: &N::Window,
    bounds: Observation,
    deadline: Instant,
) -> Result<Vec<Retained<N::Element>>, String> {
    let mut stack = vec![vec![native.root(window)?]];
    let mut visited = Vec::new();
    let mut controls = Vec::new();
    while let Some(path) = stack.pop() {
        placement::time_left(deadline)?;
        let element = path.last().expect("rooted path");
        if visited.len() == MAX_NODES || visited.iter().any(|e| native.equal(e, element)) {
            return Err("AX traversal node limit or cycle".into());
        }
        visited.push(element.clone());
        let safety = native.safety(element, deadline)?;
        if safety.secure {
            continue;
        } // Omit the whole secure subtree, including labels.
          // Only known actionable roles need metadata; do not read labels of
          // document/group/static-text nodes, nor any AXValue during discovery.
        if path.len() > 1
            && matches!(
                safety.role.as_str(),
                "AXButton" | "AXCheckBox" | "AXRadioButton" | "AXTextField" | "AXTextArea"
            )
        {
            let m = native.metadata(element, &safety.role, deadline)?;
            let ops = operations(&safety, &m);
            if !ops.is_empty() {
                if controls.len() == MAX_CONTROLS {
                    return Err("actionable control capacity exceeded".into());
                }
                if m.label.len() > MAX_LABEL
                    || !bounds.ax.contains(m.bounds)
                    || !bounds.cg.contains(m.bounds)
                {
                    return Err("control label or containment limit".into());
                }
                native.member(window, &path, deadline)?;
                controls.push(Retained {
                    control: Control {
                        element: format!("macos_element:{}", uuid::Uuid::new_v4().simple()),
                        role: safety.role,
                        label: m.label,
                        bounds: m.bounds,
                        operations: ops,
                    },
                    path: path.clone(),
                });
            }
        }
        let children = native
            .children(element, deadline)
            .map_err(|e| format!("AX traversal depth {}: {e}", path.len() - 1))?;
        if children.len() > MAX_CHILDREN
            || (path.len() > MAX_DEPTH && !children.is_empty())
            || visited.len() + stack.len() + children.len() > MAX_NODES
        {
            return Err("AX traversal children/depth/node limit exceeded".into());
        }
        for child in children.into_iter().rev() {
            let mut next = path.clone();
            next.push(child);
            stack.push(next);
        }
    }
    Ok(controls)
}

impl<E: Clone, F: PartialEq> Inventory<E, F> {
    #[allow(clippy::too_many_arguments)] // Explicit retained identity and geometry, no ambient context.
    pub(super) fn read<N: Native<Element = E, Focus = F>>(
        &mut self,
        native: &mut N,
        binding: u32,
        window: &N::Window,
        identity: WindowIdentity,
        monitor: Bounds,
        mut geometry: impl FnMut() -> Result<Bounds, String>,
    ) -> Result<Vec<Control>, String> {
        self.clear(); // Failure is a refresh too, across ALL bindings.
        let deadline = Instant::now() + placement::BUDGET;
        let before = check_window(native, window, identity, monitor, &mut geometry, deadline)?;
        let focus = native.focus(deadline)?;
        let controls = walk(native, window, before, deadline)?;
        same_window(
            before,
            check_window(native, window, identity, monitor, &mut geometry, deadline)?,
        )?;
        if native.focus(deadline)? != focus {
            return Err("focus changed during element snapshot".into());
        }
        placement::time_left(deadline)?;
        let public: Vec<_> = controls.iter().map(|c| c.control.clone()).collect();
        // Check the actual worst-sequence reply envelope BEFORE publishing any
        // tokens. The unchanged 16 KiB wire limit rejects, never truncates.
        super::protocol::encode(&super::protocol::Reply {
            seq: u64::MAX,
            result: super::protocol::Outcome::WindowElements {
                controls: public.clone(),
            },
        })?;
        placement::time_left(deadline)?;
        self.0 = Some(Snapshot {
            binding,
            window: before,
            focus,
            controls,
        });
        Ok(public)
    }
    #[allow(clippy::too_many_arguments)] // Both selectors plus explicit retained identity and geometry.
    pub(super) fn act<N: Native<Element = E, Focus = F>>(
        &mut self,
        native: &mut N,
        binding: u32,
        token: &str,
        action: &ElementAction,
        window: &N::Window,
        identity: WindowIdentity,
        monitor: Bounds,
        mut geometry: impl FnMut() -> Result<Bounds, String>,
    ) -> Result<ActionResult, String> {
        // Even a failed/foreign action refresh replaces the inventory. Take it
        // BEFORE any native attempt; no receipt/delivery path can restore it.
        let snapshot = self.0.take().ok_or("stale element inventory; read again")?;
        action.validate()?;
        validate_token(token)?;
        if snapshot.binding != binding {
            return Err("foreign element binding".into());
        }
        let retained = snapshot
            .controls
            .iter()
            .find(|c| c.control.element == token)
            .ok_or("stale or foreign element token")?;
        let deadline = Instant::now() + placement::BUDGET;
        let recheck = |native: &mut N,
                       geometry: &mut _,
                       focus_interference: &mut Option<bool>,
                       after: &mut Option<Bounds>|
         -> Result<Bounds, String> {
            *focus_interference = None;
            let current = check_window(native, window, identity, monitor, geometry, deadline)?;
            same_window(snapshot.window, current)?;
            // Validate the retained chain by exact parent/window identity and
            // reciprocal bounded children, without selecting a replacement.
            native.member(window, &retained.path, deadline)?;
            let element = retained.path.last().expect("retained element");
            let safety = native.safety(element, deadline)?;
            if safety.secure || safety.role != retained.control.role {
                return Err("element secure state or role changed".into());
            }
            let metadata = native.metadata(element, &safety.role, deadline)?;
            *after = Some(metadata.bounds);
            if metadata.label != retained.control.label {
                return Err("element label changed; read a fresh inventory".into());
            }
            if metadata.bounds != retained.control.bounds
                || !current.ax.contains(metadata.bounds)
                || !current.cg.contains(metadata.bounds)
                || !monitor.contains(metadata.bounds)
                || !operations(&safety, &metadata).contains(&action.operation())
                || !retained.control.operations.contains(&action.operation())
            {
                return Err("element state or bounds changed".into());
            }
            same_window(
                snapshot.window,
                check_window(native, window, identity, monitor, geometry, deadline)?,
            )?;
            let changed = native.focus(deadline)? != snapshot.focus;
            *focus_interference = Some(changed);
            if changed {
                return Err("focus changed; no restoration attempted".into());
            }
            placement::time_left(deadline)?;
            Ok(metadata.bounds)
        };
        let element = retained.path.last().expect("retained element");
        let mut result = ActionResult {
            status: ActionStatus::Partial,
            operation: action.operation(),
            action_attempted: false,
            before: retained.control.bounds,
            after: None,
            value_matches: None,
            focus_interference: None,
            effects_unconfirmed: false,
            detail: None,
        };
        if let Err(error) = recheck(
            native,
            &mut geometry,
            &mut result.focus_interference,
            &mut result.after,
        ) {
            result.detail = Some(error);
            return Ok(result);
        }
        result.action_attempted = true;
        result.effects_unconfirmed = true;
        result.focus_interference = None;
        result.after = None;
        // A native call may apply before returning an error. Attempt exactly once.
        let write = match action {
            ElementAction::Press {} => native.press(element, deadline),
            ElementAction::SetValue { text } => native.set_value(element, text, deadline),
        };
        let post = (|| {
            recheck(
                native,
                &mut geometry,
                &mut result.focus_interference,
                &mut result.after,
            )?;
            if let ElementAction::SetValue { text } = action {
                let readback = native.value_matches(element, text, deadline);
                if let Ok(matches) = &readback {
                    result.value_matches = Some(*matches);
                }
                // Recheck even after failed readback, preserving any available
                // focus/geometry evidence without reading or writing again.
                let rechecked = recheck(
                    native,
                    &mut geometry,
                    &mut result.focus_interference,
                    &mut result.after,
                );
                readback?;
                rechecked?;
                if result.value_matches != Some(true) {
                    return Err("exact bounded value readback mismatch".into());
                }
            }
            Ok(())
        })();
        result.detail = match (write, post) {
            (Err(write), Err(post)) => Some(format!("{write}; postcheck: {post}")),
            (Err(error), _) | (_, Err(error)) => Some(error),
            (Ok(()), Ok(())) => None,
        };
        if result.detail.is_some() {
            return Ok(result);
        }
        result.status = match action {
            ElementAction::Press {} => ActionStatus::Dispatched,
            ElementAction::SetValue { .. } => ActionStatus::Verified,
        };
        result.effects_unconfirmed = matches!(action, ElementAction::Press {});
        Ok(result)
    }
}

impl<N: Native> placement::Windows<N> {
    /// Internal validation for page-addressed CDP input, not native event routing.
    /// No semantic token is minted and no unrelated human AX focus is read.
    /// Native input operations retain their existing, stricter focus witnesses.
    pub(super) fn validate_page_window(
        &mut self,
        id: u32,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<Observation, String> {
        let b = self.bindings.get(&id).ok_or("stale window binding")?;
        let deadline = Instant::now() + placement::BUDGET;
        let before = check_window(
            &mut self.native,
            &b.window,
            b.identity,
            b.geometry,
            &mut || geometry(b.monitor),
            deadline,
        )?;
        let root = self.native.root(&b.window)?;
        let safety = self.native.safety(&root, deadline)?;
        if safety.secure || safety.role != "AXWindow" {
            return Err("managed page window root is protected or unknown".into());
        }
        let after = check_window(
            &mut self.native,
            &b.window,
            b.identity,
            b.geometry,
            &mut || geometry(b.monitor),
            deadline,
        )?;
        same_window(before, after)?;
        let last = self.native.safety(&root, deadline)?;
        if last.secure || last.role != "AXWindow" {
            return Err("managed page window protection changed".into());
        }
        placement::time_left(deadline)?;
        Ok(after)
    }

    pub(super) fn read_elements(
        &mut self,
        id: u32,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<Vec<Control>, String> {
        self.elements.clear();
        self.pointers.clear();
        self.arrows.clear();
        let b = self.bindings.get(&id).ok_or("stale window binding")?;
        self.elements.read(
            &mut self.native,
            id,
            &b.window,
            b.identity,
            b.geometry,
            || geometry(b.monitor),
        )
    }
    pub(super) fn act_element(
        &mut self,
        id: u32,
        token: &str,
        action: &ElementAction,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<ActionResult, String> {
        self.pointers.clear();
        self.arrows.clear();
        let Some(b) = self.bindings.get(&id) else {
            self.elements.clear();
            return Err("stale window binding".into());
        };
        self.elements.act(
            &mut self.native,
            id,
            token,
            action,
            &b.window,
            b.identity,
            b.geometry,
            || geometry(b.monitor),
        )
    }
}
