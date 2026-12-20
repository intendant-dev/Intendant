//! The daemon-wide Memory service: provenance-labeled claims and
//! owner-curated judgments backed by an append-only local JSONL store.
//!
//! Storage is selected at daemon bootstrap: durable mode writes
//! `claims.jsonl` + `plane.meta.json` under `<state_root>/memory-plane/`
//! guarded by an exclusive `plane.lock` (matching the handover lease),
//! while `INTENDANT_MEMORY_EPHEMERAL=1` or a failed durable open falls
//! back to an in-memory store. Every view reports its effective
//! `durability` label (`"durable"` or `"ephemeral"`).

pub(crate) mod handle;
pub(crate) mod service;
pub(crate) mod store;
pub(crate) mod types;

pub(crate) use handle::{durable_plane_dir, spawn_plane_role_watch, MemoryHandle, MemoryStorage};
pub(crate) use types::{ClaimView, JudgeArgs, MemoryError, ProposeArgs, SearchArgs};
