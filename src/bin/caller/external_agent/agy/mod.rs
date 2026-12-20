//! Google Antigravity CLI. Each wrapper owns one ACP server and one native
//! session. All transport state lives in a single task (see `wire`).

mod updates;
mod wire;

use super::{
    add_intendant_bootstrap_env, apply_external_child_env_policy, intendant_bootstrap_mcp_url,
    intendant_mcp_bearer_token, register_child_process, spawn_backend_command,
    spawn_stderr_forwarder, unregister_child_process, AgentAudioAttachment, AgentBackend,
    AgentConfig, AgentEvent, AgentImageAttachment, AgentThread, ApprovalDecision, ExternalAgent,
};
use crate::error::CallerError;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use wire::{Connection, Control, Request};

pub(crate) const LOGIN_HINT: &str =
    "Antigravity is not signed in. Run `agy` interactively or `agy login --no-browser` as the daemon user, then retry.";

fn error(message: impl std::fmt::Display) -> CallerError {
    CallerError::ExternalAgent(format!("Antigravity ACP: {message}"))
}

/// Keep the token out of argv, the ACP URL and any shared settings files.
/// Never fall back to a daemon-wide bearer when the session ID is missing.
fn configure_mcp(
    command: &mut Command,
    web_port: Option<u16>,
    session: Option<&str>,
    token: Option<&str>,
    project: &std::path::Path,
) -> Result<Vec<Value>, CallerError> {
    let Some(port) = web_port else {
        return Ok(Vec::new());
    };
    let session = session
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| error("missing Intendant session ID for MCP"))?;
    let bearer = intendant_mcp_bearer_token(token, Some(session))
        .ok_or_else(|| error("missing Intendant MCP credentials"))?;
    add_intendant_bootstrap_env(
        command,
        &intendant_bootstrap_mcp_url(port, Some(session), None, token),
        Some(session),
        token,
        Some(project),
    );
    Ok(vec![json!({
        "type": "http", "name": "intendant",
        "url": intendant_bootstrap_mcp_url(port, Some(session), None, None),
        "headers": [{"name": "Authorization", "value": format!("Bearer {bearer}")}]
    })])
}

pub struct AgyAgent {
    command: String,
    sandbox: bool,
    child: Option<Child>,
    task: Option<tokio::task::JoinHandle<()>>,
    control: Option<mpsc::Sender<Request>>,
    session: Option<String>,
    images: bool,
    audio: bool,
}

impl AgyAgent {
    pub fn new(command: String, sandbox: bool) -> Self {
        Self {
            command,
            sandbox,
            child: None,
            task: None,
            control: None,
            session: None,
            images: false,
            audio: false,
        }
    }

    async fn dispatch(&self, control: Control) -> Result<(), CallerError> {
        let (tx, rx) = oneshot::channel();
        self.control
            .as_ref()
            .ok_or_else(|| error("session not initialized"))?
            .send((control, tx))
            .await
            .map_err(|_| error("server disconnected"))?;
        rx.await
            .map_err(|_| error("server disconnected before acknowledging request"))?
    }

    fn detach(&mut self) -> Option<Child> {
        self.control = None;
        self.session = None;
        self.images = false;
        self.audio = false;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let child = self.child.take()?;
        if let Some(pid) = child.id() {
            unregister_child_process(pid);
        }
        Some(child)
    }
}

impl Drop for AgyAgent {
    fn drop(&mut self) {
        // Also covers a cancelled initialization future. The child is
        // kill_on_drop; Tokio reaps it if async shutdown could not run.
        self.detach();
    }
}

#[async_trait]
impl ExternalAgent for AgyAgent {
    fn name(&self) -> &str {
        "Antigravity"
    }

    async fn initialize(
        &mut self,
        config: AgentConfig,
    ) -> Result<mpsc::UnboundedReceiver<AgentEvent>, CallerError> {
        if self.child.is_some() {
            return Err(error("already initialized"));
        }
        if config.fork_resume {
            return Err(error("forking is unsupported"));
        }
        let cwd = std::path::absolute(&config.working_dir)
            .map_err(|e| error(format!("resolve working directory: {e}")))?;
        let cwd = cwd
            .to_str()
            .ok_or_else(|| error("working directory must be UTF-8"))?;
        let mut command = spawn_backend_command(&AgentBackend::Agy, &self.command);
        command
            .args(["acp", "--disable-telemetry"])
            .current_dir(cwd)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.sandbox {
            command.arg("--sandbox");
        }
        apply_external_child_env_policy(&mut command);
        let servers = configure_mcp(
            &mut command,
            config.web_port,
            config.mcp_session_id.as_deref(),
            config.mcp_auth_token.as_deref(),
            &config.working_dir,
        )?;
        crate::platform::die_with_parent(&mut command);
        #[cfg(target_os = "linux")]
        crate::linux_display_env::apply_to_tokio_command(&mut command);
        let mut child = crate::credential_leases::spawn_with_dns_credential_scrub(
            &mut command,
            config.dns_credential_env.as_deref(),
            config.dns_credential_store.as_deref(),
        )
        .map_err(|e| {
            error(format!(
                "failed to spawn '{}' in '{cwd}': {e}",
                self.command
            ))
        })?;
        let input = child.stdout.take().ok_or_else(|| error("missing stdout"))?;
        let output = child.stdin.take().ok_or_else(|| error("missing stdin"))?;
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_forwarder("Antigravity", stderr, tx.clone());
        }
        if let Some(pid) = child.id() {
            register_child_process(pid);
        }
        self.child = Some(child);
        let mut connection = Connection::new(input, output, tx);
        let started = timeout(
            Duration::from_secs(60),
            connection.open(
                cwd,
                servers,
                config.resume_session.as_deref(),
                config.model.as_deref(),
            ),
        )
        .await
        .unwrap_or_else(|_| Err(error("session startup timed out")));
        let (session, images, audio) = match started {
            Ok(result) => result,
            Err(err) => {
                drop(connection);
                self.shutdown().await?;
                return Err(err);
            }
        };
        let (control, requests) = mpsc::channel(8);
        self.control = Some(control);
        self.session = Some(session);
        self.images = images;
        self.audio = audio;
        self.task = Some(tokio::spawn(connection.run(requests)));
        Ok(rx)
    }

    async fn start_thread(&mut self) -> Result<AgentThread, CallerError> {
        let thread_id = self
            .session
            .clone()
            .ok_or_else(|| error("session not initialized"))?;
        Ok(AgentThread { thread_id })
    }

    fn supports_image_input(&self) -> bool {
        self.images
    }

    fn supports_audio_input(&self) -> bool {
        self.audio
    }

    async fn send_message(
        &mut self,
        thread: &AgentThread,
        message: &str,
    ) -> Result<(), CallerError> {
        self.send_message_with_media(thread, message, &[], &[])
            .await
    }

    async fn send_message_with_images(
        &mut self,
        thread: &AgentThread,
        message: &str,
        images: &[AgentImageAttachment],
    ) -> Result<(), CallerError> {
        self.send_message_with_media(thread, message, images, &[])
            .await
    }

    async fn send_message_with_media(
        &mut self,
        thread: &AgentThread,
        message: &str,
        images: &[AgentImageAttachment],
        audio: &[AgentAudioAttachment],
    ) -> Result<(), CallerError> {
        if self.session.as_deref() != Some(&thread.thread_id) {
            return Err(error("prompt addressed to another session"));
        }
        let mut prompt = vec![json!({"type":"text", "text":message})];
        if self.images {
            prompt.extend(images.iter().map(|image| {
                json!({
                    "type":"image", "mimeType":image.mime_type, "data": image.base64,
                })
            }));
        }
        if self.audio {
            prompt.extend(audio.iter().map(|aud| {
                json!({
                    "type":"audio", "mimeType":aud.mime_type, "data": aud.base64,
                })
            }));
        }
        self.dispatch(Control::Prompt(prompt)).await
    }

    async fn resolve_approval(
        &mut self,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), CallerError> {
        self.dispatch(Control::Resolve(request_id.to_string(), decision))
            .await
    }

    async fn interrupt_turn(&mut self) -> Result<(), CallerError> {
        self.dispatch(Control::Cancel).await
    }

    async fn shutdown(&mut self) -> Result<(), CallerError> {
        if let Some(mut child) = self.detach() {
            // Closing stdin normally lets agy stop its own workers first.
            if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_uses_a_session_bearer_only_on_private_channels() {
        let dir = tempfile::tempdir().unwrap();
        // A non-directory avoids binding real coordination state.
        let root = dir.path().join("unused");
        let mut cmd = Command::new("agy");
        cmd.arg("acp");
        let token = Some("daemon-secret");
        let id = Some("session & test");
        assert!(configure_mcp(&mut cmd, None, None, None, &root)
            .unwrap()
            .is_empty());
        assert!(configure_mcp(&mut cmd, Some(9000), None, token, &root).is_err());
        assert!(configure_mcp(&mut cmd, Some(9000), id, None, &root).is_err());
        let servers = configure_mcp(&mut cmd, Some(9000), id, token, &root).unwrap();
        let scoped = intendant_mcp_bearer_token(token, id).unwrap();
        assert_eq!(
            servers[0]["url"],
            "http://localhost:9000/mcp?session_id=session%20%26%20test&tool_profile=core"
        );
        assert_eq!(
            servers[0]["headers"][0]["value"],
            format!("Bearer {scoped}")
        );
        assert!(!serde_json::to_string(&servers)
            .unwrap()
            .contains("daemon-secret"));
        assert_eq!(cmd.as_std().get_args().collect::<Vec<_>>(), ["acp"]);
        let env: std::collections::HashMap<_, _> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(name, value)| Some((name.to_str()?, value?.to_str()?)))
            .collect();
        assert_eq!(env["INTENDANT_MCP_BEARER_TOKEN"], scoped);
        assert!(env["INTENDANT_MCP_URL"].contains(&scoped));
    }
}
