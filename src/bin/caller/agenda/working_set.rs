//! The served WORKING SET (agenda ontology P3): the territory an item
//! and its placed subtree point at — file/dir refs only, deduped to the
//! newest attach per `(type, locator)`, recency-ordered, capped. A
//! serving-seam derivation exactly like placed-children counts: computed
//! on demand from the fold, never stored. This lane aggregates what
//! agents DECLARED at park time; observed-territory mining is a
//! separate, provenance-labeled concern and never writes here.

use super::types::{AgendaItem, AgendaRefType, AgendaStatus};
use std::collections::{BTreeMap, BTreeSet};

/// Served row cap: a hub's aggregate is a working set, not an index —
/// `total` carries the distinct-locator count so truncation stays
/// honest.
pub(crate) const WORKING_SET_MAX_ROWS: usize = 48;

/// One territory row: a file/dir ref somewhere in the requested item's
/// subtree, with the carrying item named so "via which child" stays
/// visible to whoever picks the item up.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct WorkingSetRow {
    pub(crate) ref_type: AgendaRefType,
    pub(crate) locator: String,
    pub(crate) item_id: String,
    pub(crate) item_title: String,
    pub(crate) added_ms: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) must_read: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
}

/// The served block: capped rows plus the honest distinct total.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct WorkingSet {
    pub(crate) rows: Vec<WorkingSetRow>,
    pub(crate) total: usize,
}

/// Compute `root_id`'s working set over a fold snapshot. The subtree is
/// the `part_of` descendant closure (BFS, cycle-guarded so a foreign
/// log's cycle stays total). Retired items are hidden items and
/// contribute no refs — but their children are still walked, since
/// retiring a hub never hides its children; done items DO contribute
/// (finished work's territory is exactly the affinity signal an
/// adopting session wants). `None` only when `root_id` names no item.
pub(crate) fn working_set(items: &[AgendaItem], root_id: &str) -> Option<WorkingSet> {
    let by_id: BTreeMap<&str, &AgendaItem> =
        items.iter().map(|item| (item.id.as_str(), item)).collect();
    by_id.get(root_id)?;
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for item in items {
        if let Some(placement) = &item.part_of {
            children
                .entry(placement.parent_id.as_str())
                .or_default()
                .push(item.id.as_str());
        }
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut queue: Vec<&str> = vec![root_id];
    let mut best: BTreeMap<(&'static str, String), (&AgendaItem, usize)> = BTreeMap::new();
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(item) = by_id.get(id) else { continue };
        if item.status != AgendaStatus::Retired || item.id == root_id {
            for (index, r) in item.refs.iter().enumerate() {
                if !matches!(r.ref_type, AgendaRefType::File | AgendaRefType::Dir) {
                    continue;
                }
                let key = (r.ref_type.as_str(), r.locator.clone());
                let newer = best
                    .get(&key)
                    .is_none_or(|(cur, cur_index)| r.added_ms > cur.refs[*cur_index].added_ms);
                if newer {
                    best.insert(key, (item, index));
                }
            }
        }
        if let Some(kids) = children.get(id) {
            queue.extend(kids);
        }
    }
    let total = best.len();
    let mut rows: Vec<WorkingSetRow> = best
        .into_values()
        .map(|(item, index)| {
            let r = &item.refs[index];
            WorkingSetRow {
                ref_type: r.ref_type,
                locator: r.locator.clone(),
                item_id: item.id.clone(),
                item_title: item.title.clone(),
                added_ms: r.added_ms,
                must_read: r.must_read,
                label: r.label.clone(),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.added_ms
            .cmp(&a.added_ms)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    rows.truncate(WORKING_SET_MAX_ROWS);
    Some(WorkingSet { rows, total })
}
