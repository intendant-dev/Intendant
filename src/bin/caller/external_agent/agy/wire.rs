//! ACP v1, one newline-delimited JSON-RPC connection per wrapper. During
//! startup we make a few sequential calls. During a turn we must continue
//! reading while the user is deciding on permissions or cancelling.

use super::{error, updates, AgentEvent, ApprovalDecision, CallerError, LOGIN_HINT};
use crate::external_agent::protocol_watch;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

pub(super) enum Control {
    Prompt(Vec<Value>),
    Resolve(String, ApprovalDecision),
    Cancel,
}
pub(super) type Request = (Control, oneshot::Sender<Result<(), CallerError>>);

struct Permission {
    id: Value,
    allow: Option<String>,
    deny: Option<String>,
}

impl Permission {
    fn new(id: Value, params: &Value) -> Self {
        let option = |kind: &str| {
            let options = params["options"].as_array()?;
            let id = options.iter().find(|opt| opt["kind"] == kind)?["optionId"].as_str()?;
            // The option ID is opaque. A duplicate could also identify a
            // persistent grant, so never send an ambiguous selection.
            (!id.is_empty() && options.iter().filter(|opt| opt["optionId"] == id).count() == 1)
                .then(|| id.to_owned())
        };
        Self {
            id,
            allow: option("allow_once"),
            deny: option("reject_once"),
        }
    }

    fn reply(self, decision: ApprovalDecision) -> Value {
        // Intendant remembers session approval. ACP's *_always can instead
        // modify persistent CLI policy and must never be selected here.
        let selected = match decision {
            ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => self.allow,
            ApprovalDecision::Decline => self.deny,
            ApprovalDecision::Cancel => None,
        };
        let outcome = match selected {
            Some(id) => json!({"outcome":"selected","optionId":id}),
            None => json!({"outcome":"cancelled"}),
        };
        json!({"jsonrpc":"2.0", "id":self.id, "result":{"outcome":outcome}})
    }
}

fn rpc_error(value: &Value) -> String {
    match value["code"].as_i64() {
        Some(-32000) => LOGIN_HINT.to_owned(),
        Some(-32002) => {
            "Antigravity CLI session not found. Check the session ID and CLI account.".to_owned()
        }
        _ => value["message"]
            .as_str()
            .unwrap_or("invalid ACP error")
            .chars()
            .take(1024)
            .collect(),
    }
}

pub(super) struct Connection<R, W> {
    reader: BufReader<R>,
    writer: W,
    // read_until is cancellation safe if the partially filled buffer is
    // retained across select! iterations (e.g. a concurrent interrupt).
    line: Vec<u8>,
    events: mpsc::UnboundedSender<AgentEvent>,
    watch: Option<protocol_watch::ProtocolWatchHandle>,
    session: String,
    next_id: u64,
    pending: Option<u64>,
    cancelling: bool,
    permissions: HashMap<String, Permission>,
    updates: updates::Updates,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Connection<R, W> {
    pub(super) fn new(
        input: R,
        writer: W,
        events: mpsc::UnboundedSender<AgentEvent>,
        watch: Option<protocol_watch::ProtocolWatchHandle>,
    ) -> Self {
        Self {
            reader: BufReader::new(input),
            writer,
            line: Vec::new(),
            events,
            watch,
            session: String::new(),
            next_id: 1,
            pending: None,
            cancelling: false,
            permissions: HashMap::new(),
            updates: Default::default(),
        }
    }

    async fn write(&mut self, value: Value) -> Result<(), CallerError> {
        let mut bytes = serde_json::to_vec(&value).map_err(error)?;
        bytes.push(b'\n');
        timeout(Duration::from_secs(10), async {
            self.writer.write_all(&bytes).await?;
            self.writer.flush().await
        })
        .await
        .map_err(|_| error("write timed out"))?
        .map_err(|e| error(format!("write failed: {e}")))
    }

    async fn read(&mut self) -> Result<Value, CallerError> {
        const MAX_FRAME: usize = 16 * 1024 * 1024;
        let n = (&mut self.reader)
            .take((MAX_FRAME + 1 - self.line.len()) as u64)
            .read_until(b'\n', &mut self.line)
            .await
            .map_err(error)?;
        if n == 0 {
            return Err(error("server closed stdout"));
        }
        if self.line.len() > MAX_FRAME {
            return Err(error("frame exceeds 16 MiB"));
        }
        let value: Value =
            serde_json::from_slice(&self.line).map_err(|e| error(format!("invalid JSON: {e}")))?;
        self.line.clear();
        if let Some(watch) = &self.watch {
            for message in watch.observe_all(protocol_watch::agy_findings(&value)) {
                let _ = self.events.send(AgentEvent::Log {
                    level: "warn".into(),
                    message,
                });
            }
        }
        if value["jsonrpc"] != "2.0" {
            return Err(error("expected JSON-RPC 2.0"));
        }
        Ok(value)
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u64, CallerError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, CallerError> {
        let id = self.send(method, params).await?;
        loop {
            let mut value = self.read().await?;
            if value.get("method").is_some() {
                self.incoming(&value).await?;
                continue;
            }
            if value["id"] != id {
                return Err(error(format!("unexpected reply to {method}")));
            }
            if let Some(err) = value.get("error") {
                return Err(error(format!("{method}: {}", rpc_error(err))));
            }
            if !value["result"].is_object() {
                return Err(error(format!("missing {method} result")));
            }
            return Ok(value["result"].take());
        }
    }

    pub(super) async fn open(
        &mut self,
        cwd: &str,
        servers: Vec<Value>,
        resume: Option<&str>,
        model: Option<&str>,
    ) -> Result<(String, bool), CallerError> {
        let init = self
            .call(
                "initialize",
                json!({
                    "protocolVersion":1, "clientCapabilities":{},
                    "clientInfo":{"name":"Intendant", "version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if init["protocolVersion"] != 1 {
            return Err(error("this adapter requires ACP protocol version 1"));
        }
        let caps = &init["agentCapabilities"];
        if let Some(watch) = &self.watch {
            watch.mark_observed(init["agentInfo"]["version"].as_str().map(str::to_owned));
        }
        if !servers.is_empty() && caps["mcpCapabilities"]["http"] != true {
            return Err(error("this version of agy lacks HTTP MCP support"));
        }
        let mut params = json!({"cwd":cwd,"mcpServers":servers});
        let opened = if let Some(id) = resume {
            if id.trim().is_empty() || !caps["sessionCapabilities"]["resume"].is_object() {
                return Err(error(
                    "cannot resume this session with the installed agy version",
                ));
            }
            // session/resume keeps the same ID without replaying old turns.
            // Never fall back to session/new when the user asked to resume.
            params["sessionId"] = json!(id);
            let result = self.call("session/resume", params).await?;
            self.session = id.to_owned();
            result
        } else {
            let result = self.call("session/new", params).await?;
            self.session = result["sessionId"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| error("session/new omitted sessionId"))?
                .to_owned();
            result
        };
        for event in self.updates.config(&opened) {
            let _ = self.events.send(event);
        }
        if let Some(model) = model {
            let changed = self
                .call(
                    "session/set_config_option",
                    json!({
                        "sessionId": self.session, "configId":"model","value":model
                    }),
                )
                .await?;
            for event in self.updates.config(&changed) {
                let _ = self.events.send(event);
            }
        }
        Ok((
            self.session.clone(),
            caps["promptCapabilities"]["image"] == true,
        ))
    }

    async fn incoming(&mut self, value: &Value) -> Result<(), CallerError> {
        let method = value["method"].as_str();
        let params = &value["params"];
        let same_session = !self.session.is_empty() && params["sessionId"] == self.session;
        if let Some(id) = value.get("id") {
            if method != Some("session/request_permission") {
                return self
                    .write(json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32601,"message":"Method not supported"}}))
                    .await;
            }
            let permission = Permission::new(id.clone(), params);
            if !same_session
                || self.pending.is_none()
                || self.cancelling
                || permission.allow.is_none()
                || !(id.is_string() || id.is_i64())
            {
                return self.write(permission.reply(ApprovalDecision::Cancel)).await;
            }
            let key = uuid::Uuid::new_v4().to_string();
            let Some(event) = self
                .updates
                .permission_event(key.clone(), &params["toolCall"])
            else {
                return self.write(permission.reply(ApprovalDecision::Cancel)).await;
            };
            // Never let a reused RPC ID resolve a previous or parallel gate.
            if self.permissions.values().any(|p| p.id == *id) {
                return Err(error("duplicate permission request ID"));
            }
            self.permissions.insert(key, permission);
            let _ = self.events.send(event);
        } else if same_session && method == Some("session/update") {
            // A late transcript chunk must not open a new drain that
            // will wait forever for a second prompt response.
            if self.pending.is_none()
                && !matches!(
                    params["update"]["sessionUpdate"].as_str(),
                    Some("config_option_update" | "current_mode_update" | "usage_update")
                )
            {
                return Ok(());
            }
            for event in self.updates.translate(&params["update"]) {
                let _ = self.events.send(event);
            }
        }
        Ok(())
    }

    async fn cancel(&mut self) -> Result<(), CallerError> {
        if self.pending.is_some() && !self.cancelling {
            self.cancelling = true;
            self.write(json!({"jsonrpc":"2.0","method":"session/cancel",
                "params":{"sessionId":self.session}}))
                .await?;
            for (_, permission) in std::mem::take(&mut self.permissions) {
                self.write(permission.reply(ApprovalDecision::Cancel))
                    .await?;
            }
        }
        Ok(())
    }

    async fn handle(&mut self, (control, ack): Request) -> Result<(), CallerError> {
        match control {
            Control::Prompt(prompt) => {
                if self.pending.is_some() {
                    let _ = ack.send(Err(error("a turn is already running")));
                    return Ok(());
                }
                let id = self
                    .send(
                        "session/prompt",
                        json!({"sessionId":self.session,"prompt":prompt}),
                    )
                    .await?;
                self.pending = Some(id);
                for event in self.updates.dispatched() {
                    let _ = self.events.send(event);
                }
            }
            Control::Cancel => self.cancel().await?,
            Control::Resolve(key, decision) => {
                let Some(permission) = self.permissions.remove(&key) else {
                    let _ = ack.send(Err(error("permission is no longer pending")));
                    return Ok(());
                };
                // Skip dismisses one prompt. Only a turn interrupt should
                // cancel other concurrent tools and the entire session/prompt.
                self.write(permission.reply(decision)).await?;
            }
        }
        let _ = ack.send(Ok(()));
        Ok(())
    }

    fn complete(&mut self, response: &Value) -> Result<(), CallerError> {
        if self.pending.is_none() || response["id"].as_u64() != self.pending {
            return Err(error("unexpected prompt response ID"));
        }
        self.pending = None;
        self.permissions.clear();
        let interrupted = std::mem::take(&mut self.cancelling);
        for event in self.updates.finish() {
            let _ = self.events.send(event);
        }
        let failure = if let Some(err) = response.get("error") {
            Some(rpc_error(err))
        } else {
            match response["result"]["stopReason"].as_str() {
                Some("end_turn") => None,
                Some("cancelled") if interrupted => None,
                Some(reason) => Some(format!("Antigravity stopped early ({reason})")),
                None => Some("session/prompt omitted stopReason".to_owned()),
            }
        };
        if let Some(message) = failure {
            let _ = self.events.send(AgentEvent::BackendError {
                message,
                code: response["error"]["code"].as_i64().map(|n| n.to_string()),
                details: None,
                will_retry: false,
                likely_generation_starvation: false,
                recovery_hint: None,
            });
            // BackendError is terminal. A synthetic completion after tool
            // activity would make the drain treat this failure as success.
            return Ok(());
        }
        let _ = self
            .events
            .send(AgentEvent::TurnCompleted { message: None });
        Ok(())
    }

    pub(super) async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        loop {
            let result = tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => self.handle(request).await,
                    None => return,
                },
                response = self.read() => match response {
                    Ok(value) if value.get("method").is_some() => self.incoming(&value).await,
                    Ok(value) => self.complete(&value),
                    Err(err) => Err(err),
                },
            };
            if let Err(err) = result {
                let _ = self.events.send(AgentEvent::Terminated {
                    reason: err.to_string(),
                    exit_code: None,
                });
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_agent::ApprovalCategory;

    type TestConnection = Connection<std::io::Cursor<Vec<u8>>, Vec<u8>>;

    fn connection(replies: &[Value]) -> (TestConnection, mpsc::UnboundedReceiver<AgentEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut bytes = Vec::new();
        for reply in replies {
            serde_json::to_writer(&mut bytes, reply).unwrap();
            bytes.push(b'\n');
        }
        (
            Connection::new(std::io::Cursor::new(bytes), vec![], tx, None),
            rx,
        )
    }

    fn written(c: &TestConnection) -> Vec<Value> {
        serde_json::Deserializer::from_slice(&c.writer)
            .into_iter()
            .map(Result::unwrap)
            .collect()
    }

    fn init() -> Value {
        json!({"jsonrpc":"2.0","id":1,"result":{
            "protocolVersion":1,"agentInfo":{"name":"Antigravity ACP Server","version":"1.6.1"},
            "agentCapabilities":{"sessionCapabilities":{"resume":{}},
                "promptCapabilities":{"image":true},"mcpCapabilities":{"http":true}}
        }})
    }

    fn permission(id: Value, tool: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{
            "sessionId":"thread","toolCall":tool,"options":[
                {"kind":"allow_always","optionId":"persistent"},
                {"kind":"reject_once","optionId":"no-3"},
                {"kind":"allow_once","optionId":"yes-8"}
            ]
        }})
    }

    async fn control(c: &mut TestConnection, op: Control) -> Result<(), CallerError> {
        let (tx, rx) = oneshot::channel();
        c.handle((op, tx)).await?;
        rx.await.unwrap()
    }

    #[tokio::test]
    async fn new_session_configures_model_and_resume_keeps_the_requested_id() {
        let (mut c, _) = connection(&[
            init(),
            json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":"thread"}}),
            json!({"jsonrpc":"2.0","id":3,"result":{"configOptions":[]}}),
        ]);
        let servers = vec![
            json!({"name":"intendant","type":"http","url":"http://localhost/mcp","headers":[]}),
        ];
        let (id, images) = c
            .open("/project", servers.clone(), None, Some("model-x"))
            .await
            .unwrap();
        assert_eq!(id, "thread");
        assert!(images);
        let sent = written(&c);
        assert_eq!(sent[0]["method"], "initialize");
        assert_eq!(sent[1]["method"], "session/new");
        assert_eq!(
            sent[1]["params"],
            json!({"cwd":"/project","mcpServers":servers})
        );
        assert_eq!(sent[2]["method"], "session/set_config_option");
        assert_eq!(
            sent[2]["params"],
            json!({"sessionId":"thread","configId":"model","value":"model-x"})
        );

        let (mut c, _) = connection(&[init(), json!({"jsonrpc":"2.0","id":2,"result":{}})]);
        assert_eq!(
            c.open("/project", servers, Some(&id), None)
                .await
                .unwrap()
                .0,
            id
        );
        let sent = written(&c);
        assert_eq!(sent[1]["method"], "session/resume");
        assert_eq!(sent[1]["params"]["sessionId"], id);
        assert_eq!(sent.len(), 2);
    }

    #[tokio::test]
    async fn auth_and_missing_session_errors_never_fall_back_to_new() {
        for (code, reason) in [(-32000, "Run `agy`"), (-32002, "session not found")] {
            let (mut c, _) = connection(&[
                init(),
                json!({"jsonrpc":"2.0","id":2,"error":{"code":code,"message":"denied"}}),
            ]);
            let err = c
                .open("/project", vec![], Some("old"), None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
            assert_eq!(written(&c).len(), 2);
        }
    }

    #[tokio::test]
    async fn interactive_permissions_keep_opaque_ids_and_do_not_persist_grants() {
        let (mut c, mut rx) = connection(&[]);
        c.session = "thread".to_owned();
        control(
            &mut c,
            Control::Prompt(vec![json!({"type":"text","text":"hello"})]),
        )
        .await
        .unwrap();
        assert!(control(&mut c, Control::Prompt(vec![])).await.is_err());
        c.incoming(
            &json!({"method":"session/update","params":{"sessionId":"thread","update":{
                "sessionUpdate":"tool_call","toolCallId":"file","title":"Edit main","kind":"edit"
            }}}),
        )
        .await
        .unwrap();
        // Agent and client request numbers may overlap.
        c.incoming(&permission(json!(1), json!({"toolCallId":"file"})))
            .await
            .unwrap();
        let key = loop {
            if let AgentEvent::ApprovalRequest {
                request_id,
                command,
                category,
            } = rx.try_recv().unwrap()
            {
                assert_eq!(category, ApprovalCategory::FileChange);
                assert_eq!(command, "Edit main");
                break request_id;
            }
        };
        control(
            &mut c,
            Control::Resolve(key.clone(), ApprovalDecision::AcceptForSession),
        )
        .await
        .unwrap();
        assert!(
            control(&mut c, Control::Resolve(key, ApprovalDecision::Accept))
                .await
                .is_err()
        );
        let sent = written(&c);
        assert_eq!(sent[0]["method"], "session/prompt");
        assert_eq!(
            sent[1],
            json!({"jsonrpc":"2.0","id":1,"result":{"outcome":{"outcome":"selected","optionId":"yes-8"}}})
        );
        c.complete(&json!({"id":1,"error":{"code":500,"message":"failed after tool use"}}))
            .unwrap();
        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(matches!(
            events.last(),
            Some(AgentEvent::BackendError {
                will_retry: false,
                ..
            })
        ));
        assert!(!events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnCompleted { .. })));
    }

    #[tokio::test]
    async fn skipping_one_approval_does_not_interrupt_the_turn() {
        let (mut c, mut rx) = connection(&[]);
        c.session = "thread".to_owned();
        control(&mut c, Control::Prompt(vec![])).await.unwrap();
        c.incoming(&permission(
            json!(10),
            json!({"toolCallId":"a","kind":"execute","title":"ls"}),
        ))
        .await
        .unwrap();
        let key = c.permissions.keys().next().unwrap().clone();
        control(&mut c, Control::Resolve(key, ApprovalDecision::Cancel))
            .await
            .unwrap();
        let sent = written(&c);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1]["result"]["outcome"]["outcome"], "cancelled");
        c.complete(&json!({"id":1,"result":{"stopReason":"cancelled"}}))
            .unwrap();
        assert!(matches!(
            std::iter::from_fn(|| rx.try_recv().ok()).last(),
            Some(AgentEvent::BackendError { .. })
        ));
    }

    #[tokio::test]
    async fn interrupt_cancels_all_open_permissions_and_ignores_late_content() {
        let (mut c, mut rx) = connection(&[]);
        c.session = "thread".to_owned();
        control(&mut c, Control::Prompt(vec![])).await.unwrap();
        for id in [json!("request-3"), json!(4)] {
            c.incoming(&permission(
                id,
                json!({"toolCallId":"tool","kind":"execute","title":"run tests"}),
            ))
            .await
            .unwrap();
        }
        control(&mut c, Control::Cancel).await.unwrap();
        let sent = written(&c);
        assert_eq!(
            sent[1],
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"thread"}})
        );
        assert_eq!(sent.len(), 4);
        for id in [json!("request-3"), json!(4)] {
            assert!(sent[2..]
                .iter()
                .any(|v| v["id"] == id && v["result"]["outcome"]["outcome"] == "cancelled"));
        }
        c.complete(&json!({"id":1,"result":{"stopReason":"cancelled"}}))
            .unwrap();
        assert!(std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, AgentEvent::TurnCompleted { .. })));
        c.incoming(
            &json!({"method":"session/update","params":{"sessionId":"thread","update":{
                "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"stale"}
            }}}),
        )
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
        control(&mut c, Control::Prompt(vec![])).await.unwrap();
        assert_eq!(written(&c)[4]["id"], 2);
    }

    #[tokio::test]
    async fn reject_unknown_cross_session_and_ambiguous_requests() {
        let (mut c, mut rx) = connection(&[]);
        c.session = "thread".to_owned();
        c.pending = Some(1);
        let request = permission(
            json!("a"),
            json!({"toolCallId":"tool","kind":"execute","title":"ls"}),
        );
        let mut foreign = request.clone();
        foreign["params"]["sessionId"] = json!("other");
        let mut ambiguous = request.clone();
        ambiguous["params"]["options"][2]["optionId"] = json!("persistent");
        for v in [foreign, ambiguous, permission(json!(22), json!({}))] {
            c.incoming(&v).await.unwrap();
        }
        assert!(rx.try_recv().is_err());
        assert!(written(&c)
            .iter()
            .all(|v| v["result"]["outcome"]["outcome"] == "cancelled"));
        c.incoming(&json!({"id":"x","method":"fs/write_text_file"}))
            .await
            .unwrap();
        assert_eq!(written(&c)[3]["error"]["code"], -32601);
        let deny = Permission::new(json!("x"), &request["params"]).reply(ApprovalDecision::Decline);
        assert_eq!(deny["result"]["outcome"]["optionId"], "no-3");
    }
}
