//! `whoami` — the caller's own gate-resolved identity, for provenance when
//! writing memory and agenda entries (origin session ids, project root).
//!
//! Reports only what the authenticating gate bound (the `access::actor`
//! seam): a supervised session is claimed exclusively by session-token
//! possession — never from request fields or lane defaults — so the answer
//! is attribution-grade. Unsupervised callers (bare ctl loopback, dashboard,
//! peers, external MCP clients) get `supervised: false` plus the principal
//! the gate named, which is the id they should cite instead.

use super::*;

impl IntendantServer {
    /// Resolve the identity report for the gate-resolved `actor`. Persisted
    /// lookups (wrapper index, session log dirs) go through `self.home` so
    /// tests inject a temp home and never touch the live `~/.intendant`.
    pub(crate) async fn whoami_for_caller(
        &self,
        actor: &crate::access::actor::ActorBinding,
    ) -> String {
        let mut out = serde_json::Map::new();
        out.insert("actor_kind".into(), actor.kind.as_str().into());
        if let Some(principal) = actor.principal_id.as_deref() {
            out.insert("principal_id".into(), principal.into());
        }
        match actor.session_id.as_deref() {
            Some(session_id) => {
                out.insert("supervised".into(), true.into());
                out.insert("daemon_session_id".into(), session_id.into());
                self.fill_session_facts(&mut out, session_id).await;
            }
            None => {
                out.insert("supervised".into(), false.into());
                out.insert(
                    "note".into(),
                    "no supervised session is bound to this caller; cite the principal id for provenance"
                        .into(),
                );
            }
        }
        serde_json::to_string_pretty(&serde_json::Value::Object(out))
            .unwrap_or_else(|_| "{}".to_string())
    }

    /// Backend, harness session id, aliases, and paths for a gate-bound
    /// supervised session id, best-effort from live state and the persisted
    /// stores. Fields are added only when known — never guessed.
    async fn fill_session_facts(
        &self,
        out: &mut serde_json::Map<String, serde_json::Value>,
        session_id: &str,
    ) {
        // The daemon's own native head session lives in server state, not
        // the external wrapper index.
        {
            let state = self.state.read().await;
            if state.session_id == session_id {
                out.insert("backend".into(), "native".into());
                if let Some(root) = state.project_root.as_ref() {
                    out.insert("project_root".into(), root.display().to_string().into());
                }
                out.insert("log_dir".into(), state.log_dir.display().to_string().into());
                return;
            }
        }
        if let Some((source, backend_session_id)) =
            crate::external_wrapper_index::conversation_for_wrapper(&self.home, session_id)
        {
            out.insert("backend".into(), source.as_str().into());
            out.insert(
                "backend_session_id".into(),
                backend_session_id.as_str().into(),
            );
            let records = crate::external_wrapper_index::wrappers_for(
                &self.home,
                &source,
                &backend_session_id,
            );
            if let Some(own) = records
                .iter()
                .find(|record| record.intendant_session_id == session_id)
            {
                out.insert("log_dir".into(), own.log_path.as_str().into());
                if let Some(root) = own
                    .project_root
                    .as_deref()
                    .map(str::trim)
                    .filter(|root| !root.is_empty())
                {
                    out.insert("project_root".into(), root.into());
                }
            }
            if !out.contains_key("project_root") {
                if let Some(root) = crate::external_wrapper_index::recorded_project_root_for_wrapper(
                    &self.home, session_id,
                ) {
                    out.insert("project_root".into(), root.into());
                }
            }
            // Other wrapper ids of the same backend conversation (restart /
            // resume rotations): agenda items or memory written under an
            // earlier incarnation cite these, so surface them.
            let aliases: Vec<serde_json::Value> = records
                .iter()
                .map(|record| record.intendant_session_id.as_str())
                .filter(|id| *id != session_id)
                .map(Into::into)
                .collect();
            if !aliases.is_empty() {
                out.insert("wrapper_aliases".into(), aliases.into());
            }
            return;
        }
        // A supervised session the index doesn't know — a native sub-agent
        // or a pruned wrapper. Its persisted log dir still anchors
        // provenance when it exists.
        let log_dir = crate::platform::intendant_home_in(&self.home)
            .join("logs")
            .join(session_id);
        if log_dir.is_dir() {
            out.insert("backend".into(), "native".into());
            out.insert("log_dir".into(), log_dir.display().to_string().into());
            if let Some(root) = std::fs::read(log_dir.join("session_meta.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|meta| {
                    meta.get("project_root")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
            {
                out.insert("project_root".into(), root.into());
            }
        }
    }
}
