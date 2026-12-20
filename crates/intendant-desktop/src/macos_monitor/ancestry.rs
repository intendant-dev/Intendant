//! Exact-object projection for one documented native shape observed in the
//! disposable Chromium fixture: Group exposes WebArea, whose actual parent is
//! an omitted ScrollArea under that same Group. Never repair arbitrary ancestry.
use super::{controls, placement};
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::Instant;

#[derive(Clone, PartialEq)]
pub(crate) struct Node<E> {
    pub(crate) element: E,
    // A bridge is equal only when BOTH the intermediate and the originally
    // exposed child are equal. Comparing the intermediate alone allows a stale
    // child to survive a change to the outer group's exposed child list.
    pub(crate) forwarded_child: Option<E>,
    _thread: PhantomData<Rc<()>>,
}
impl<E> Node<E> {
    pub(crate) fn plain(element: E) -> Self {
        Self {
            element,
            forwarded_child: None,
            _thread: PhantomData,
        }
    }
    fn bridge(element: E, child: E) -> Self {
        Self {
            element,
            forwarded_child: Some(child),
            _thread: PhantomData,
        }
    }
}

pub(crate) trait Graph {
    type Element: Clone + PartialEq;
    fn safety(&mut self, e: &Self::Element) -> Result<controls::Safety, String>;
    fn parent(&mut self, e: &Self::Element) -> Result<Self::Element, String>;
    fn window(&mut self, e: &Self::Element) -> Result<Self::Element, String>;
    fn pid(&mut self, e: &Self::Element) -> Result<i32, String>;
    fn children(&mut self, e: &Self::Element) -> Result<Vec<Self::Element>, String>;
}

fn bounded_children<G: Graph>(g: &mut G, e: &G::Element) -> Result<Vec<G::Element>, String> {
    let children = g.children(e)?;
    if children.len() > controls::MAX_CHILDREN {
        return Err("AX projected children limit exceeded".into());
    }
    Ok(children)
}

/// Project only an exact, fully checked bridge. The caller walks the returned
/// ScrollArea as a normal node, so its security state is checked before any
/// descendant's label or value. The original downward edge remains a witness.
pub(crate) fn children<G: Graph>(
    g: &mut G,
    node: &Node<G::Element>,
    deadline: Instant,
) -> Result<Vec<Node<G::Element>>, String> {
    placement::time_left(deadline)?;
    let safety = g
        .safety(&node.element)
        .map_err(|e| format!("AX child-list parent safety: {e}"))?;
    if safety.secure {
        return Ok(vec![]);
    }
    if let Some(child) = &node.forwarded_child {
        // Restrict traversal to the exact originally exposed child. Never
        // discover additional content through an omitted intermediate node.
        if safety.role != "AXScrollArea" {
            return Err("AX bridge role changed".into());
        }
        let child_safety = g
            .safety(child)
            .map_err(|e| format!("AX retained forwarded-child safety: {e}"))?;
        if child_safety.secure {
            return Ok(vec![]);
        }
        if child_safety.role != "AXWebArea"
            || g.parent(child)? != node.element
            || g.pid(child)? != g.pid(&node.element)?
            || g.window(child)? != g.window(&node.element)?
            || !bounded_children(g, &node.element)?.contains(child)
        {
            return Err("retained AX bridge child changed".into());
        }
        placement::time_left(deadline)?;
        return Ok(vec![Node::plain(child.clone())]);
    }
    let raw = bounded_children(g, &node.element)?;
    let mut projected = Vec::with_capacity(raw.len());
    for child in raw {
        placement::time_left(deadline)?;
        let child_safety = g
            .safety(&child)
            .map_err(|e| format!("AX exposed child safety under {}: {e}", safety.role))?;
        if child_safety.secure || child_safety.role != "AXWebArea" {
            projected.push(Node::plain(child));
            continue;
        }
        let parent = g.parent(&child)?;
        if parent == node.element {
            projected.push(Node::plain(child));
            continue;
        }
        let parent_safety = g
            .safety(&parent)
            .map_err(|e| format!("AX WebArea intermediate safety: {e}"))?;
        // No role-only substitution: every relationship and PID/window must
        // agree with the exact child returned by this exact group's AXChildren.
        if safety.role != "AXGroup"
            || parent_safety.role != "AXScrollArea"
            || parent == child
            || g.parent(&parent)? != node.element
            || g.pid(&parent)? != g.pid(&node.element)?
            || g.pid(&child)? != g.pid(&node.element)?
            || g.window(&parent)? != g.window(&node.element)?
            || g.window(&child)? != g.window(&node.element)?
        {
            return Err("unsupported or foreign AX parent bridge".into());
        }
        // Protected bridges remain visible only as an omitted subtree; do not
        // read their children to validate a relationship which cannot be used.
        if !parent_safety.secure && !bounded_children(g, &parent)?.contains(&child) {
            return Err("AX parent bridge no longer exposes its exact child".into());
        }
        projected.push(Node::bridge(parent, child));
    }
    placement::time_left(deadline)?;
    Ok(projected)
}

/// Validate only the retained edge during membership rechecks. The native caller
/// separately revalidates every path node's safety/PID/window and exact AXParent.
/// Never rescan unrelated siblings' metadata for each ancestor of each control.
pub(crate) fn membership_children<G: Graph>(
    g: &mut G,
    parent: &Node<G::Element>,
    expected: &Node<G::Element>,
    deadline: Instant,
) -> Result<Vec<Node<G::Element>>, String> {
    placement::time_left(deadline)?;
    if parent.forwarded_child.is_some() {
        // A retained bridge has exactly one permitted child; this also checks
        // its current role, PID/window, security and exact-parent relationships.
        return children(g, parent, deadline);
    }
    let raw = bounded_children(g, &parent.element)?;
    let Some(exposed) = &expected.forwarded_child else {
        placement::time_left(deadline)?;
        return Ok(raw.into_iter().map(Node::plain).collect());
    };
    if !raw.contains(exposed) {
        return Ok(vec![]);
    }
    let outer = g.safety(&parent.element)?;
    let inner = g.safety(&expected.element)?;
    let child = g.safety(exposed)?;
    if outer.secure
        || inner.secure
        || child.secure
        || outer.role != "AXGroup"
        || inner.role != "AXScrollArea"
        || child.role != "AXWebArea"
        || g.parent(exposed)? != expected.element
        || g.parent(&expected.element)? != parent.element
        || g.pid(exposed)? != g.pid(&parent.element)?
        || g.pid(&expected.element)? != g.pid(&parent.element)?
        || g.window(exposed)? != g.window(&parent.element)?
        || g.window(&expected.element)? != g.window(&parent.element)?
        || !bounded_children(g, &expected.element)?.contains(exposed)
    {
        return Err("retained AX projected edge changed".into());
    }
    placement::time_left(deadline)?;
    Ok(vec![expected.clone()])
}
