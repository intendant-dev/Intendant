//! MCP binding for bounded macOS monitor lifecycle/capture and explicit window
//! placement. Ingress keeps
//! the original IAM operations (DisplayInput for lifecycle, DisplayView for
//! reads); shared WindowServer authority is an additional gate here, with
//! daemon-wide recovery inventory restricted further to owner surfaces.

use super::*;
use crate::macos_monitor::{Action, Authority, Inspection, Value, WindowAction, WindowValue};

impl IntendantServer {
    pub(super) async fn macos_window_as_caller(
        &self,
        action: WindowAction,
        caller: ToolCallerTrust,
    ) -> String {
        let scroll_action = matches!(
            &action,
            WindowAction::Scroll { .. }
                | WindowAction::PressArrow { .. }
                | WindowAction::PressArrowLeft { .. }
        );
        let element_action = matches!(
            &action,
            WindowAction::ActElement { .. }
                | WindowAction::Click { .. }
                | WindowAction::Scroll { .. }
                | WindowAction::PressArrow { .. }
                | WindowAction::PressArrowLeft { .. }
        );
        let authority = self.macos_monitor_authority(caller).await;
        let receipt = match self
            .bus
            .macos_monitors
            .request(Action::Window(action), authority)
            .await
        {
            Ok(receipt) => receipt,
            Err(error) => {
                if element_action {
                    let uncertain = error.starts_with(crate::macos_monitor::ELEMENT_UNCONFIRMED)
                        || error.starts_with(crate::macos_monitor::POINTER_UNCONFIRMED)
                        || error.starts_with(crate::macos_monitor::KEY_UNCONFIRMED);
                    let mut response = serde_json::json!({"ok":false, "error":error,
                        "action_attempted": if uncertain { None } else { Some(false) },
                        "effects_unconfirmed":uncertain, "focus_interference":null});
                    if scroll_action {
                        response["effect_verified"] = false.into();
                        response["posting_calls"] = if uncertain {
                            serde_json::Value::Null
                        } else {
                            0.into()
                        };
                    }
                    return response.to_string();
                }
                return window_error(error);
            }
        };
        window_response(receipt)
    }

    pub(super) async fn list_macos_monitors_as_caller(&self, caller: ToolCallerTrust) -> String {
        let authority = self.macos_monitor_authority(caller).await;
        match self
            .bus
            .macos_monitors
            .inspect(Inspection::Inventory, authority)
            .await
        {
            Ok(snapshot) => serde_json::json!(snapshot).to_string(),
            Err(error) => serde_json::json!({"ok": false, "error": error}).to_string(),
        }
    }

    pub(super) async fn macos_monitor_status(
        &self,
        selector: String,
        caller: ToolCallerTrust,
    ) -> Result<CallToolResult, McpError> {
        let authority = self.macos_monitor_authority(caller).await;
        Ok(
            match self
                .bus
                .macos_monitors
                .inspect(
                    Inspection::Status {
                        selector: selector.clone(),
                    },
                    authority,
                )
                .await
            {
                Ok(snapshot) => {
                    text_tool_result(readiness_metadata(&snapshot, &selector).to_string())
                }
                Err(error) => text_tool_error(error),
            },
        )
    }

    pub(super) async fn macos_monitor_authority(&self, caller: ToolCallerTrust) -> Authority {
        Authority {
            owner_surface: caller == ToolCallerTrust::OwnerSurface,
            task: None,
            autonomy: self.state.read().await.autonomy.clone(),
        }
    }

    pub(super) async fn create_macos_monitor(
        &self,
        params: CreateVirtualDisplayParams,
        caller: ToolCallerTrust,
    ) -> String {
        if params.minimum_display_id.is_some() || params.maximum_display_id.is_some() {
            return serde_json::json!({"ok": false, "error": "Xvfb display pool bounds are unsupported for macOS monitors"}).to_string();
        }
        let authority = self.macos_monitor_authority(caller).await;
        let result = self
            .bus
            .macos_monitors
            .request(
                Action::Create {
                    width: params.width.unwrap_or(1920),
                    height: params.height.unwrap_or(1080),
                },
                authority,
            )
            .await;
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => return serde_json::json!({"ok": false, "error": error}).to_string(),
        };
        let Value::Created(monitor) = &receipt.value else {
            return serde_json::json!({"ok": false, "error": "unexpected monitor result"})
                .to_string();
        };
        let mut response = serde_json::json!(monitor.description());
        response["ok"] = true.into();
        response["note"] = "Shares the user's login session; hotplug/removal may rearrange windows. Retain display_id and capture_generation for cleanup; owner surfaces can recover committed handles with list_macos_monitors. Local response construction does not acknowledge transport delivery.".into();
        let response = response.to_string();
        if !receipt.commit() {
            return serde_json::json!({"ok":false,"error":"monitor creation receipt expired; cleanup retained by broker"}).to_string();
        } // no await between commit and returning the response
        response
    }

    pub(super) async fn destroy_macos_monitor(
        &self,
        params: DestroyVirtualDisplayParams,
        caller: ToolCallerTrust,
    ) -> String {
        let server = self.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _lane = server
                .bus
                .macos_monitors
                .workspace_lane
                .clone()
                .lock_owned()
                .await;
            if send.is_closed() {
                return;
            }
            let result = server.destroy_macos_monitor_locked(params, caller).await;
            let _ = send.send(result);
        });
        receive.await.unwrap_or_else(|_| {
            serde_json::json!({"ok":false,
            "error":"monitor cleanup worker ended without a result; inspect before retry"})
            .to_string()
        })
    }

    async fn destroy_macos_monitor_locked(
        &self,
        params: DestroyVirtualDisplayParams,
        caller: ToolCallerTrust,
    ) -> String {
        let authority = self.macos_monitor_authority(caller).await;
        // Verify authority AND the exact ID/generation pair before closing any
        // browser. A stale or mismatched cleanup cannot affect a live workspace.
        let checked = self
            .bus
            .macos_monitors
            .inspect(
                Inspection::Status {
                    selector: params.capture_generation.clone(),
                },
                authority.clone(),
            )
            .await;
        let status = match checked {
            Ok(snapshot) => snapshot.status(),
            Err(error) => return serde_json::json!({"ok":false,"error":error}).to_string(),
        };
        if status["lifecycle_ready"] != true
            || status["monitor"]["display_id"] != params.display_id
            || status["monitor"]["display_target"] != params.capture_generation
        {
            return serde_json::json!({"ok":false,"error":"stale, foreign or mismatched macOS monitor generation"}).to_string();
        }
        let closed = match crate::browser_workspace::close_macos_workspaces_for_display(
            &params.capture_generation,
            "owned macOS monitor is being destroyed",
            &self.bus,
            &authority,
        )
        .await
        {
            Ok(closed) => closed,
            Err(error) => {
                return serde_json::json!({"ok":false,"error":error.to_string(),
                "monitor_destroyed":false})
                .to_string()
            }
        };
        let receipt = match self
            .bus
            .macos_monitors
            .request(
                Action::Destroy {
                    display_id: params.display_id,
                    selector: params.capture_generation.clone(),
                },
                authority,
            )
            .await
        {
            Ok(receipt) => receipt,
            Err(error) => {
                return serde_json::json!({"ok":false,"error":error,
                "closed_browser_workspace_ids":closed})
                .to_string()
            }
        };
        if !receipt.commit() {
            return serde_json::json!({"ok":false,"error":"monitor destruction response expired; destruction may already have applied",
                "closed_browser_workspace_ids":closed}).to_string();
        }
        serde_json::json!({"ok":true,"display_id":params.display_id,
            "display_target":params.capture_generation,"capture_generation":params.capture_generation,
            "closed_browser_workspace_ids":closed}).to_string()
    }

    pub(super) async fn screenshot_macos_monitor(
        &self,
        selector: String,
        compact: bool,
        ephemeral: bool,
        caller: ToolCallerTrust,
    ) -> Result<CallToolResult, McpError> {
        let authority = self.macos_monitor_authority(caller).await;
        let path = if ephemeral {
            None
        } else {
            let state = self.state.read().await;
            let directory = state
                .screenshot_dir
                .clone()
                .unwrap_or_else(|| state.log_dir.join("screenshots"));
            Some(directory.join(format!(
                "macos-monitor-{}.png",
                uuid::Uuid::new_v4().simple()
            )))
        };
        let receipt = match self
            .bus
            .macos_monitors
            .request(
                Action::Capture {
                    selector: selector.clone(),
                    path,
                },
                authority,
            )
            .await
        {
            Ok(receipt) => receipt,
            Err(error) => return Ok(text_tool_error(error)),
        };
        let Value::Captured(screenshot) = &receipt.value else {
            return Ok(text_tool_error("unexpected monitor result"));
        };
        let response = screenshot_response(screenshot, &selector, compact);
        // No await after receipt delivery: the broker just rechecked authority,
        // generation and child liveness and retains serialization until commit.
        if !receipt.commit() {
            return Ok(text_tool_error(
                "monitor screenshot receipt expired; artifact discarded",
            ));
        }
        Ok(response)
    }
}

/// Keep the common display_readiness envelope, without probing unrelated
/// native permissions or treating lifecycle metadata as capture/input readiness.
fn readiness_metadata(
    snapshot: &crate::macos_monitor::Snapshot,
    selector: &str,
) -> serde_json::Value {
    use crate::cu_readiness::{
        CuReadiness, LayerStatus, ReadinessLayer, LAYER_ACCESSIBILITY, LAYER_AUTHORITY,
        LAYER_CAPTURE, LAYER_DISPLAY, LAYER_INPUT,
    };
    let mut metadata = snapshot.status();
    let verified = metadata["lifecycle_ready"] == true;
    let broker = metadata["broker_state"].as_str().unwrap_or("unavailable");
    let readiness = CuReadiness {
        target: selector.to_string(),
        ready: false,
        summary: format!(
            "Read-only macOS monitor: lifecycle {}; broker {broker}; capture unverified; input and streaming unavailable",
            if verified { "verified" } else { "not verified" },
        ),
        layers: vec![
            ReadinessLayer {
                layer: LAYER_AUTHORITY, status: LayerStatus::Ready,
                detail: "Existing shared-session display authority was checked for this request".into(),
                fix: None,
            },
            ReadinessLayer {
                layer: LAYER_CAPTURE, status: LayerStatus::Unknown,
                detail: "Inspection does not probe Screen Recording permission or capture a frame".into(),
                fix: Some("Use take_screenshot with this exact generation to validate read-only capture".into()),
            },
            ReadinessLayer {
                layer: LAYER_ACCESSIBILITY, status: LayerStatus::Unknown,
                detail: "Accessibility permission was not probed; AX is unsupported for owned monitor selectors".into(),
                fix: None,
            },
            ReadinessLayer {
                layer: LAYER_DISPLAY,
                status: if verified { LayerStatus::Ready } else { LayerStatus::Unknown },
                detail: if verified {
                    "Exact generation resolved to its retained helper object; this is not capture readiness".into()
                } else {
                    format!("No verified owned generation in broker state {broker}; no display fallback was attempted")
                },
                fix: None,
            },
            ReadinessLayer {
                layer: LAYER_INPUT, status: LayerStatus::Blocked,
                detail: "Input is unsupported for this read-only monitor lane".into(),
                fix: Some("Do not substitute raw/native IDs or fall back to the user's primary display".into()),
            },
        ],
    };
    metadata.as_object_mut().expect("capability object").extend(
        serde_json::json!(readiness)
            .as_object()
            .expect("readiness object")
            .clone(),
    );
    metadata
}

fn screenshot_response(
    screenshot: &crate::macos_monitor::Screenshot,
    selector: &str,
    compact: bool,
) -> CallToolResult {
    let mut metadata = serde_json::json!(crate::macos_monitor::Capabilities::new(true, true));
    let fields = serde_json::json!({
        "status": "screenshot captured", "screenshot_path": screenshot.path,
        "width": screenshot.width, "height": screenshot.height,
        "captured_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "display_target": selector, "capture_generation": selector,
    });
    metadata
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    if screenshot.path.is_none() {
        metadata.as_object_mut().unwrap().remove("screenshot_path");
        metadata["artifact_retained"] = false.into();
    }
    if compact {
        compact_image_tool_result(metadata, "image/png")
    } else {
        use base64::Engine;
        image_tool_result(
            metadata.to_string(),
            base64::engine::general_purpose::STANDARD.encode(&screenshot.png),
        )
    }
}

fn window_error(error: String) -> String {
    let mut response = serde_json::json!({"ok":false,"error":error});
    if error.starts_with(crate::macos_monitor::PLACEMENT_UNCONFIRMED) {
        response["effects_unconfirmed"] = true.into();
    }
    response.to_string()
}

fn window_response(receipt: crate::macos_monitor::Receipt) -> String {
    let mut response = match &receipt.value {
        Value::Window(WindowValue::Candidates(candidates)) => {
            serde_json::json!({"ok":true,"candidates":candidates})
        }
        Value::Window(WindowValue::Bound(binding)) => {
            serde_json::json!({"ok":true,"bound_window":binding})
        }
        Value::Window(WindowValue::Placed(result)) => {
            serde_json::json!({"ok":result.verified(),"placement":result})
        }
        Value::Window(WindowValue::PlacementUnconfirmed { result, error }) => {
            serde_json::json!({"ok":false,"placement":result,"effects_unconfirmed":result.writes_attempted > 0,"error":error})
        }
        Value::Window(WindowValue::Elements(controls)) => {
            serde_json::json!({"ok":true,"controls":controls})
        }
        Value::Window(WindowValue::KeyboardTarget(target)) => {
            serde_json::json!({"ok":true,"keyboard_target":target})
        }
        Value::Window(WindowValue::Acted(result)) => {
            serde_json::json!({"ok":result.successful(),"action":result,
            "action_attempted":result.action_attempted,"effects_unconfirmed":result.effects_unconfirmed,"focus_interference":result.focus_interference})
        }
        Value::Window(WindowValue::ActionUnconfirmed { result, error }) => {
            serde_json::json!({"ok":false,"action":result,
            "action_attempted":result.action_attempted,"effects_unconfirmed":result.action_attempted,"focus_interference":result.focus_interference,"error":error})
        }
        Value::Window(WindowValue::PreparedPointer(prepared)) => {
            serde_json::json!({"ok":true,"prepared":prepared,"action_attempted":false})
        }
        Value::Window(WindowValue::Clicked(result)) => {
            serde_json::json!({"ok":result.successful(),"action":result,
                "action_attempted":result.action_attempted,"effects_unconfirmed":result.effects_unconfirmed,
                "focus_interference":result.focus_interference})
        }
        Value::Window(WindowValue::ClickUnconfirmed { result, error }) => {
            serde_json::json!({"ok":false,"action":result,"error":error,
                "action_attempted":result.action_attempted,"effects_unconfirmed":result.action_attempted,
                "focus_interference":result.focus_interference})
        }
        Value::Window(WindowValue::PreparedArrow(prepared)) => {
            serde_json::json!({"ok":true,"prepared":prepared,"action_attempted":false})
        }
        Value::Window(WindowValue::Arrowed(result)) => {
            serde_json::json!({"ok":result.successful(),"action":result,"action_attempted":result.action_attempted,"effects_unconfirmed":result.effects_unconfirmed,"focus_interference":result.focus_interference})
        }
        Value::Window(WindowValue::ArrowUnconfirmed { result, error }) => {
            serde_json::json!({"ok":false,"action":result,"error":error,"action_attempted":result.action_attempted,"effects_unconfirmed":result.action_attempted,"focus_interference":result.focus_interference})
        }
        Value::Window(WindowValue::PreparedScroll(prepared)) => {
            serde_json::json!({"ok":true,"prepared":prepared,"action_attempted":false})
        }
        Value::Window(WindowValue::Scrolled(result)) => {
            serde_json::json!({"ok":result.successful(),"action":result,
                "action_attempted":result.action_attempted,"effects_unconfirmed":result.effects_unconfirmed,
                "focus_interference":result.focus_interference})
        }
        Value::Window(WindowValue::ScrollUnconfirmed { result, error }) => {
            serde_json::json!({"ok":false,"action":result,"error":error,
                "action_attempted":result.action_attempted,"effects_unconfirmed":result.action_attempted,
                "focus_interference":result.focus_interference})
        }
        Value::Window(WindowValue::Unbound) => serde_json::json!({"ok":true,"unbound":true}),
        _ => return window_error("unexpected window result".into()),
    };
    let ready = response.to_string();
    if !receipt.commit() {
        // Keep the complete observation, including verified effects. Only the
        // delivery/commit is unconfirmed; never replace it with a generic error.
        if response.get("placement").is_some() || response.get("action").is_some() {
            response["ok"] = false.into();
            response["effects_unconfirmed"] = if let Some(action) = response.get("action") {
                (action["action_attempted"] == true).into()
            } else {
                (response["placement"]["writes_attempted"] != 0).into()
            };
            let expired = "window receipt expired; available observations retained; no retry or rollback attempted";
            response["error"] = match response["error"].as_str() {
                Some(error) => format!("{error}; {expired}"),
                None => expired.into(),
            }
            .into();
        } else {
            return window_error("window receipt expired; binding cleanup retained; unbind effects may already have applied".into());
        }
        return response.to_string();
    }
    ready
}
