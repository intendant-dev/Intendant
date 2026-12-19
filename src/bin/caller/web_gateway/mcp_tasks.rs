//! Negotiated MCP-over-HTTP Tasks sessions.
//!
//! The daemon's historical `/mcp` endpoint is stateless. Tasks need exactly one
//! piece of connection state: the client capabilities negotiated at initialize
//! plus a task store that must not bleed across principals. We therefore mint a
//! standard `Mcp-Session-Id` only for clients that declare SEP-2663 Tasks.
//! Legacy clients remain stateless and never enter this registry.

use super::HttpAccessContext;
use crate::mcp::RemoteTasks;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const HTTP_TASK_SESSION_CAP: usize = 128;
const HTTP_TASK_SESSION_IDLE_TTL: Duration = Duration::from_secs(3 * 60 * 60);
pub(super) const HTTP_TASK_SESSION_ID_MAX_BYTES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
struct HttpTaskOwner {
    principal_id: String,
    principal_kind: String,
    source: String,
    transport: String,
    grant_id: Option<String>,
    authn_kind: Option<String>,
    authn_binding: Option<String>,
    authn_origin: Option<String>,
    authn: Vec<serde_json::Value>,
    hosted_connect: bool,
    gate_session: Option<String>,
}

impl HttpTaskOwner {
    fn from_access(access: &HttpAccessContext, gate_session: Option<&str>) -> Self {
        let principal = &access.principal;
        Self {
            principal_id: principal.id.clone(),
            principal_kind: principal.kind.clone(),
            source: principal.source.clone(),
            transport: principal.transport.clone(),
            grant_id: principal.grant_id.clone(),
            authn_kind: principal.authn_kind.clone(),
            authn_binding: principal.authn_binding.clone(),
            authn_origin: principal.authn_origin.clone(),
            // Default transport principals still express their binding only
            // in these statements. Neither these nor hosted provenance may
            // be shed by replaying a session id through another authn lane.
            authn: principal.authn.clone(),
            hosted_connect: principal.hosted_connect,
            gate_session: gate_session.map(str::to_string),
        }
    }
}

struct HttpTaskSessionEntry {
    owner: HttpTaskOwner,
    tasks: Arc<RemoteTasks>,
    last_seen: Instant,
}

#[derive(Clone)]
pub(crate) struct HttpTaskSession {
    id: String,
    tasks: Arc<RemoteTasks>,
}

impl HttpTaskSession {
    #[cfg(test)]
    pub(crate) fn with_test_tasks(tasks: Arc<RemoteTasks>) -> Self {
        Self {
            id: "hermetic-task-session".into(),
            tasks,
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn tasks(&self) -> &RemoteTasks {
        &self.tasks
    }
}

struct HttpTaskRegistry {
    sessions: HashMap<String, HttpTaskSessionEntry>,
    retired: Vec<Arc<RemoteTasks>>,
    cap: usize,
    idle_ttl: Duration,
}

impl HttpTaskRegistry {
    fn new(cap: usize, idle_ttl: Duration) -> Self {
        Self {
            sessions: HashMap::new(),
            retired: Vec::new(),
            cap,
            idle_ttl,
        }
    }

    fn sweep(&mut self, now: Instant) {
        self.sessions.retain(|_, session| {
            let keep = now.saturating_duration_since(session.last_seen) <= self.idle_ttl;
            if !keep {
                session.tasks.request_shutdown();
                self.retired.push(session.tasks.clone());
            }
            keep
        });
        self.retired.retain(|tasks| !tasks.shutdown_complete());
    }

    fn create(&mut self, owner: HttpTaskOwner, now: Instant) -> Result<HttpTaskSession, String> {
        self.sweep(now);
        // Retired stores still own real cleanup. Bound the combined set so
        // repeated DELETE/initialize or idle eviction cannot bypass admission
        // or grow an unbounded retirement queue.
        if self.sessions.len() + self.retired.len() >= self.cap {
            return Err(format!(
                "HTTP MCP Tasks session capacity reached ({})",
                self.cap
            ));
        }
        let id = loop {
            let id = uuid::Uuid::new_v4().simple().to_string();
            if !self.sessions.contains_key(&id) {
                break id;
            }
        };
        let tasks = Arc::new(RemoteTasks::new());
        self.sessions.insert(
            id.clone(),
            HttpTaskSessionEntry {
                owner,
                tasks: tasks.clone(),
                last_seen: now,
            },
        );
        Ok(HttpTaskSession { id, tasks })
    }

    fn resolve(
        &mut self,
        id: &str,
        owner: &HttpTaskOwner,
        now: Instant,
    ) -> Option<HttpTaskSession> {
        if id.is_empty() || id.len() > HTTP_TASK_SESSION_ID_MAX_BYTES {
            return None;
        }
        self.sweep(now);
        let session = self.sessions.get_mut(id)?;
        if &session.owner != owner {
            return None;
        }
        session.last_seen = now;
        Some(HttpTaskSession {
            id: id.to_string(),
            tasks: session.tasks.clone(),
        })
    }

    fn remove(&mut self, id: &str, owner: &HttpTaskOwner) -> Option<Arc<RemoteTasks>> {
        if id.is_empty() || id.len() > HTTP_TASK_SESSION_ID_MAX_BYTES {
            return None;
        }
        if self
            .sessions
            .get(id)
            .is_none_or(|session| &session.owner != owner)
        {
            return None;
        }
        let session = self.sessions.remove(id)?;
        session.tasks.request_shutdown();
        self.retired.push(session.tasks.clone());
        Some(session.tasks)
    }
}

static HTTP_TASK_SESSIONS: OnceLock<Mutex<HttpTaskRegistry>> = OnceLock::new();

fn http_task_sessions() -> &'static Mutex<HttpTaskRegistry> {
    HTTP_TASK_SESSIONS.get_or_init(|| {
        Mutex::new(HttpTaskRegistry::new(
            HTTP_TASK_SESSION_CAP,
            HTTP_TASK_SESSION_IDLE_TTL,
        ))
    })
}

/// The current request's IAM snapshot governs protocol allocation, activity
/// refresh and session deletion: each consumes/controls remote-task resources.
pub(crate) fn authorize_http_tasks(access: &HttpAccessContext) -> Result<(), String> {
    let decision = access.decision(crate::mcp::mcp_tool_operation("remote_command"));
    if decision.allowed {
        Ok(())
    } else {
        Err(format!(
            "Permission denied for remote Tasks: {} (permission {})",
            decision.reason, decision.permission
        ))
    }
}

pub(crate) fn create_http_task_session(
    access: &HttpAccessContext,
    gate_session: Option<&str>,
) -> Result<HttpTaskSession, String> {
    authorize_http_tasks(access)?;
    let owner = HttpTaskOwner::from_access(access, gate_session);
    http_task_sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .create(owner, Instant::now())
}

pub(crate) fn resolve_http_task_session(
    id: &str,
    access: &HttpAccessContext,
    gate_session: Option<&str>,
) -> Result<Option<HttpTaskSession>, String> {
    // Ownership deliberately excludes the live role/status. Check authority
    // before touching the registry: even a notification would otherwise renew
    // last_seen and let a revoked owner retain globally bounded capacity.
    authorize_http_tasks(access)?;
    let owner = HttpTaskOwner::from_access(access, gate_session);
    Ok(http_task_sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .resolve(id, &owner, Instant::now()))
}

pub(crate) async fn close_http_task_session(
    id: &str,
    access: &HttpAccessContext,
    gate_session: Option<&str>,
) -> Result<bool, String> {
    authorize_http_tasks(access)?;
    let owner = HttpTaskOwner::from_access(access, gate_session);
    let tasks = http_task_sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(id, &owner);
    let Some(tasks) = tasks else {
        return Ok(false);
    };
    tasks.shutdown().await;
    Ok(true)
}
