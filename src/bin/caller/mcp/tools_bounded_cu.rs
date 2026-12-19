//! Exact-resource-bound computer use for model-backed tasks and external sessions.
//! This is intentionally separate from general task dispatch.

use super::*;

mod external;
use async_trait::async_trait;
pub use external::CuSessionParams;

use crate::bounded_cu_task::{
    remember_issued_stage_receipt, run_bounded_cu_task_until as execute_bounded_cu_task_until,
    validate_bounded_cu_task_request, BoundedCuActionExecutor, BoundedCuActionOutcome,
    BoundedCuTaskError, BoundedCuTaskRequest,
};
use crate::browser_workspace::{
    BrowserWorkspace, BrowserWorkspaceProvider, BrowserWorkspaceStatus,
};
use crate::computer_use::{
    bounded_action_safety_releases, execute_actions_with_exclusive_access,
    summarize_results_for_model, CuAction, CuActionResult, CuActionStatus, CuExecOptions,
    DisplayBackend, DisplayTarget, ScreenshotData, VirtualDisplayExclusiveAccess,
};
use crate::conversation::ImageData;

const BOUNDED_CU_LEASE_KIND: &str = "bounded_cu";

type NativeActionJoinHandle = tokio::task::JoinHandle<(crate::computer_use::CuBatchOutcome, u64)>;

/// Run a cancellation-sensitive display operation in an owned task that retains
/// the exclusive display fence. Dropping the caller's await detaches the owned
/// task, so the fence is not released until the already-started operation has
/// actually completed.
async fn run_with_display_fence<T, F>(
    display_access: VirtualDisplayExclusiveAccess,
    operation: F,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: std::future::Future<Output = T> + Send + 'static,
{
    tokio::spawn(async move {
        let _display_access = display_access;
        operation.await
    })
    .await
}

struct NativeBoundedCuExecutor {
    target: DisplayTarget,
    backend: DisplayBackend,
    scratch_dir: std::path::PathBuf,
    action_counter: u64,
    session_registry: Option<crate::display::SharedSessionRegistry>,
    params: RunBoundedCuTaskParams,
    bus: crate::event::EventBus,
    display_access: Option<VirtualDisplayExclusiveAccess>,
    capture_session: std::sync::Arc<crate::display::DisplaySession>,
    scratch_guard: std::sync::Arc<tempfile::TempDir>,
    initial_frame_not_before: Option<std::time::Instant>,
    pending_safety_releases: Vec<crate::display::InputEvent>,
    in_flight_action: Option<NativeActionJoinHandle>,
}

impl NativeBoundedCuExecutor {
    async fn validate_capture_liveness(&self) -> Result<(), BoundedCuTaskError> {
        if self.capture_session.capture_bridge_running().await {
            Ok(())
        } else {
            Err(BoundedCuTaskError::new(
                "bounded-cu-capture-session-unavailable",
                "bound display capture stopped during bounded CU execution",
                false,
            ))
        }
    }

    /// Wait for a detached native operation before issuing any fallback input
    /// releases. The handle remains stored on `self` while it is awaited, so
    /// cancellation of this cleanup future leaves Drop able to resume the same
    /// ordering boundary.
    async fn release_pending_input_edges(&mut self) -> Result<(), BoundedCuTaskError> {
        let in_flight_error = self.await_in_flight_native_action().await.err();
        // Keep the authoritative list on `self` until every release returns.
        // If this cleanup future is itself cancelled, Drop can retry the full
        // idempotent release set while retaining exclusive display access.
        let releases = self.pending_safety_releases.clone();
        let mut errors = Vec::new();
        if let Some(error) = in_flight_error.as_ref() {
            errors.push(error.message.clone());
        }
        for release in releases {
            if let Err(error) = self.capture_session.inject_input(release).await {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            self.pending_safety_releases.clear();
            Ok(())
        } else if errors.len() == 1 && in_flight_error.is_some() {
            self.pending_safety_releases.clear();
            Err(in_flight_error.expect("checked above"))
        } else {
            Err(BoundedCuTaskError::new(
                "bounded-cu-input-safety-release-failed",
                format!(
                    "could not complete the in-flight action and release every possibly-held direct input edge: {}",
                    errors.join("; ")
                ),
                false,
            ))
        }
    }

    async fn await_in_flight_native_action(
        &mut self,
    ) -> Result<Option<crate::computer_use::CuBatchOutcome>, BoundedCuTaskError> {
        if self.in_flight_action.is_none() {
            return Ok(None);
        }
        let joined = {
            let execution = self
                .in_flight_action
                .as_mut()
                .expect("checked in-flight native action above");
            execution.await
        };
        self.in_flight_action.take();
        let (outcome, action_counter) = joined.map_err(|error| {
            BoundedCuTaskError::new(
                "bounded-cu-native-action-task-failed",
                format!("native computer-use action task failed: {error}"),
                false,
            )
        })?;
        self.action_counter = action_counter;
        Ok(Some(outcome))
    }

    async fn require_post_seal_initial_frame(&mut self) -> Result<(), BoundedCuTaskError> {
        let Some(not_before) = self.initial_frame_not_before else {
            return Ok(());
        };
        let frame = self
            .capture_session
            .fresh_frame(not_before, std::time::Duration::from_secs(1))
            .await
            .map_err(|error| {
                BoundedCuTaskError::new(
                    "bounded-cu-post-seal-frame-unavailable",
                    format!("could not capture a frame after browser input sealing: {error}"),
                    false,
                )
            })?;
        if frame.timestamp < not_before {
            return Err(BoundedCuTaskError::new(
                "bounded-cu-post-seal-frame-stale",
                "capture did not produce a frame after browser input sealing",
                false,
            ));
        }
        self.initial_frame_not_before = None;
        Ok(())
    }

    /// Execute through an owned task that retains both the exclusive display
    /// token and scratch lifetime. Tokio cannot abort an already-started X11
    /// `spawn_blocking` operation; if the request deadline cancels this await,
    /// the detached task therefore keeps other input excluded until the
    /// bounded OS operation and its observation have actually completed.
    async fn execute_native_action(
        &mut self,
        action: &CuAction,
    ) -> Result<crate::computer_use::CuBatchOutcome, BoundedCuTaskError> {
        let display_access = self.display_access.as_ref().cloned().ok_or_else(|| {
            BoundedCuTaskError::new(
                "bounded-cu-exclusive-display-access-missing",
                "bounded executor lost exclusive virtual-display access",
                false,
            )
        })?;
        if self.in_flight_action.is_some() {
            return Err(BoundedCuTaskError::new(
                "bounded-cu-native-action-overlap",
                "a prior native computer-use action was still in flight",
                false,
            ));
        }
        let action = action.clone();
        let target = self.target;
        let backend = self.backend;
        let scratch_dir = self.scratch_dir.clone();
        let scratch_guard = std::sync::Arc::clone(&self.scratch_guard);
        let session_registry = self.session_registry.clone();
        let mut action_counter = self.action_counter;
        self.in_flight_action = Some(tokio::spawn(async move {
            let _scratch_guard = scratch_guard;
            let outcome = execute_actions_with_exclusive_access(
                &display_access,
                std::slice::from_ref(&action),
                target,
                backend,
                &scratch_dir,
                &mut action_counter,
                &session_registry,
                None,
                false,
                None,
                CuExecOptions::default(),
            )
            .await;
            (outcome, action_counter)
        }));
        self.await_in_flight_native_action().await?.ok_or_else(|| {
            BoundedCuTaskError::new(
                "bounded-cu-native-action-result-missing",
                "native computer-use action completed without an outcome",
                false,
            )
        })
    }
}

impl Drop for NativeBoundedCuExecutor {
    fn drop(&mut self) {
        let in_flight_action = self.in_flight_action.take();
        let releases = std::mem::take(&mut self.pending_safety_releases);
        if in_flight_action.is_none() && releases.is_empty() {
            return;
        }
        let Some(display_access) = self.display_access.take() else {
            return;
        };
        let session = std::sync::Arc::clone(&self.capture_session);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            eprintln!("[bounded-cu] no Tokio runtime was available for cancellation cleanup");
            // Fail closed during runtime teardown: do not make the display
            // available while an in-flight native operation or possibly-held input edge cannot be completed safely.
            std::mem::forget(display_access);
            return;
        };
        runtime.spawn(async move {
            if let Some(execution) = in_flight_action {
                if let Err(error) = execution.await {
                    eprintln!("[bounded-cu] cancelled native action task failed: {error}");
                }
            }
            for release in releases {
                if let Err(error) = session.inject_input(release).await {
                    eprintln!("[bounded-cu] cancellation safety release failed: {error}");
                }
            }
            drop(display_access);
        });
    }
}

#[async_trait]
impl BoundedCuActionExecutor for NativeBoundedCuExecutor {
    async fn execute(
        &mut self,
        actions: &[CuAction],
    ) -> Result<BoundedCuActionOutcome, BoundedCuTaskError> {
        let mut results = Vec::with_capacity(actions.len());
        let mut screenshot = None;
        for action in actions {
            if self.initial_frame_not_before.is_some() {
                if !matches!(action, CuAction::Screenshot) {
                    return Err(BoundedCuTaskError::new(
                        "bounded-cu-initial-frame-order-invalid",
                        "bounded proof task attempted input before its post-seal initial frame",
                        false,
                    ));
                }
                self.require_post_seal_initial_frame().await?;
            }
            self.validate_capture_liveness().await?;
            validate_resource_binding(&self.params, &self.bus).await?;
            self.pending_safety_releases = bounded_action_safety_releases(
                action,
                self.capture_session.resolution(),
            )
            .map_err(|error| {
                BoundedCuTaskError::new("bounded-cu-input-safety-plan-invalid", error, false)
            })?;
            let mut outcome = self.execute_native_action(action).await?;
            let (action_result, action_screenshot) =
                split_action_and_observation(action, std::mem::take(&mut outcome.results))?;
            if action_result.status == CuActionStatus::Failed {
                return Err(BoundedCuTaskError::new(
                    "bounded-cu-action-failed",
                    "native computer-use action failed; later actions were not executed",
                    false,
                ));
            }
            screenshot = Some(action_screenshot);
            results.push(action_result);
            validate_resource_binding(&self.params, &self.bus).await?;
            self.validate_capture_liveness().await?;
            self.pending_safety_releases.clear();
        }
        let screenshot = screenshot.ok_or_else(|| {
            BoundedCuTaskError::new(
                "bounded-cu-observation-missing",
                "native computer-use batch returned no trailing screenshot",
                false,
            )
        })?;
        Ok(BoundedCuActionOutcome {
            model_summary: summarize_results_for_model(actions, &results),
            screenshot: ImageData {
                media_type: "image/png".to_string(),
                data: screenshot.base64_png,
            },
            statuses: results
                .iter()
                .map(|result| result.status)
                .collect::<Vec<CuActionStatus>>(),
        })
    }
}

fn split_action_and_observation(
    action: &CuAction,
    mut results: Vec<CuActionResult>,
) -> Result<(CuActionResult, ScreenshotData), BoundedCuTaskError> {
    let captures_itself = matches!(action, CuAction::Screenshot | CuAction::Zoom { .. });
    let expected_results = if captures_itself { 1 } else { 2 };
    if results.len() != expected_results {
        return Err(BoundedCuTaskError::new(
            "bounded-cu-action-cardinality-mismatch",
            format!(
                "native computer use returned {} results; expected {expected_results} for one action plus its policy-driven observation",
                results.len()
            ),
            false,
        ));
    }
    let mut action_result = results.remove(0);
    let observation_result = if captures_itself { None } else { results.pop() };
    let screenshot = match observation_result {
        Some(result) if result.status == CuActionStatus::Failed => {
            return Err(BoundedCuTaskError::new(
                "bounded-cu-observation-failed",
                "native computer-use trailing observation failed",
                false,
            ));
        }
        Some(mut result) => result.screenshot.take(),
        None => action_result.screenshot.take(),
    }
    .ok_or_else(|| {
        BoundedCuTaskError::new(
            "bounded-cu-observation-missing",
            "native computer-use action returned no trailing screenshot",
            false,
        )
    })?;
    action_result.screenshot = None;
    Ok((action_result, screenshot))
}

impl IntendantServer {
    #[tool(
        description = "Run one owner-only synchronous computer-use task on an exact daemon-owned virtual-display generation and exact attempt-leased local CDP workspace. stage permits bounded native CU actions; attest is observation-only. No shell, filesystem, browser API, delegation, function tools, or escalation is exposed. Returns a compact lineage-bound JSON receipt."
    )]
    pub(crate) async fn run_bounded_cu_task(
        &self,
        Parameters(params): Parameters<RunBoundedCuTaskParams>,
    ) -> String {
        self.run_bounded_cu_task_as_caller(params, ToolCallerTrust::OwnerSurface)
            .await
    }

    pub(crate) async fn run_bounded_cu_task_as_caller(
        &self,
        params: RunBoundedCuTaskParams,
        caller: ToolCallerTrust,
    ) -> String {
        let mode = params.mode;
        let deadline = tokio::time::Instant::now() + mode.timeout();
        if let Err(error) = require_owner_surface(caller) {
            return bounded_error_json(error);
        }
        match tokio::time::timeout_at(deadline, self.run_bounded_cu_task_inner(params, deadline))
            .await
        {
            Ok(Ok(receipt)) => serde_json::json!({ "ok": true, "receipt": receipt }).to_string(),
            Ok(Err(error)) => bounded_error_json(error),
            Err(_) => bounded_error_json(mode.deadline_error()),
        }
    }

    async fn prepare_proof_executor(
        &self,
        params: &RunBoundedCuTaskParams,
    ) -> Result<
        (
            NativeBoundedCuExecutor,
            crate::project::ComputerUseConfig,
            std::sync::Arc<tempfile::TempDir>,
        ),
        BoundedCuTaskError,
    > {
        crate::macos_monitor::reject_unsupported(
            Some(&params.display_target),
            Some(params.display_id),
        )
        .and_then(|()| {
            crate::macos_monitor::reject_unsupported(Some(&params.capture_generation), None)
        })
        .map_err(|error| BoundedCuTaskError::new("bounded-cu-display-unsupported", error, false))?;
        let display_access =
            crate::computer_use::acquire_virtual_display_exclusive(params.display_id).await;
        validate_resource_binding(params, &self.bus).await?;
        let (cu_config, session_registry, action_counter) = {
            let state = self.state.read().await;
            (
                state.computer_use_config.clone(),
                state.session_registry.clone(),
                state
                    .screenshot_counter
                    .fetch_add(1_000, std::sync::atomic::Ordering::Relaxed),
            )
        };
        let target = DisplayTarget::Virtual {
            id: params.display_id,
        };
        let capture_session = match session_registry.as_ref() {
            Some(registry) => registry.read().await.get(params.display_id),
            None => None,
        }
        .ok_or_else(|| {
            BoundedCuTaskError::new(
                "bounded-cu-display-session-missing",
                "bound virtual display had no agent-visible capture/input session",
                false,
            )
        })?;
        if !capture_session.capture_bridge_running().await {
            return Err(BoundedCuTaskError::new(
                "bounded-cu-capture-session-unavailable",
                "bound display capture was not live before proof automation",
                false,
            ));
        }
        // Sealing waits for the browser input pump and every admitted clipboard
        // mutation. The outer task deadline may cancel this await after those
        // operations have started, so run it in an owned task that keeps a clone
        // of the exclusive display fence until the seal has actually completed.
        // This mirrors the detached native-action boundary below and prevents a
        // timed-out proof request from overlapping lingering browser input.
        let sealing_session = std::sync::Arc::clone(&capture_session);
        run_with_display_fence(display_access.clone(), async move {
            sealing_session
                .seal_browser_interactive_for_automation(
                    "bounded proof automation acquired exclusive display control",
                )
                .await
        })
        .await
        .map_err(|error| {
            BoundedCuTaskError::new(
                "bounded-cu-browser-interactive-seal-task-failed",
                format!("browser interactive sealing task failed: {error}"),
                false,
            )
        })?
        .map_err(|error| {
            BoundedCuTaskError::new(
                "bounded-cu-browser-interactive-seal-failed",
                error.to_string(),
                false,
            )
        })?;
        let initial_frame_not_before = std::time::Instant::now();
        let dimensions = crate::computer_use::target_pixel_size(target, &session_registry).await;
        if dimensions.0 == 0 || dimensions.1 == 0 {
            return Err(BoundedCuTaskError::new(
                "bounded-cu-display-size-unavailable",
                "bound virtual display returned an invalid pixel size",
                false,
            ));
        }
        let scratch = std::sync::Arc::new(create_private_scratch()?);
        validate_private_scratch(scratch.path())?;
        let executor = NativeBoundedCuExecutor {
            target,
            backend: DisplayBackend::from_config(&cu_config.backend),
            scratch_dir: scratch.path().to_path_buf(),
            action_counter,
            session_registry,
            params: params.clone(),
            bus: self.bus.clone(),
            display_access: Some(display_access),
            capture_session,
            scratch_guard: std::sync::Arc::clone(&scratch),
            initial_frame_not_before: Some(initial_frame_not_before),
            pending_safety_releases: Vec::new(),
            in_flight_action: None,
        };
        Ok((executor, cu_config, scratch))
    }

    async fn run_bounded_cu_task_inner(
        &self,
        params: RunBoundedCuTaskParams,
        deadline: tokio::time::Instant,
    ) -> Result<crate::bounded_cu_task::BoundedCuTaskReceipt, BoundedCuTaskError> {
        let request = BoundedCuTaskRequest {
            mode: params.mode,
            attempt_id: params.attempt_id.clone(),
            workspace_id: params.workspace_id.clone(),
            display_id: params.display_id,
            display_target: params.display_target.clone(),
            capture_generation: params.capture_generation.clone(),
            task: params.task.clone(),
            prior_receipt_id: params.prior_receipt_id.clone(),
            prior_transcript_event_count: None,
            prior_transcript_sha256: None,
            observation_sha256: None,
            prior_completed_at: None,
        };
        validate_bounded_cu_task_request(&request)?;
        let (mut executor, cu_config, scratch) = self.prepare_proof_executor(&params).await?;
        let mut provider =
            crate::provider::select_bounded_cu_provider(&cu_config).map_err(|error| {
                BoundedCuTaskError::new("bounded-cu-provider-unavailable", error.to_string(), true)
            })?;
        provider.set_cu_display(executor.capture_session.resolution());
        let task_result =
            execute_bounded_cu_task_until(provider.as_ref(), &mut executor, request, deadline)
                .await;
        let safety_release = executor.release_pending_input_edges().await;
        let final_binding = validate_resource_binding(&params, &self.bus).await;
        let final_session_liveness = executor.validate_capture_liveness().await;
        drop(executor);
        let cleanup = match std::sync::Arc::try_unwrap(scratch) {
            Ok(scratch) => scratch.close().map_err(|error| {
                BoundedCuTaskError::new(
                    "bounded-cu-private-scratch-cleanup-failed",
                    format!("cannot remove private CU scratch directory: {error}"),
                    false,
                )
            }),
            // A request deadline can detach one already-started platform
            // operation. Its owned Arc removes the scratch directory when it
            // finishes; the same task retains exclusive display access.
            Err(scratch) => {
                drop(scratch);
                Ok(())
            }
        };
        let result = finish_bounded_task(
            task_result,
            safety_release,
            final_binding,
            final_session_liveness,
            cleanup,
        );
        if params.mode == crate::bounded_cu_task::BoundedCuTaskMode::Stage {
            if let Ok(receipt) = result.as_ref() {
                remember_issued_stage_receipt(receipt)?;
            }
        }
        result
    }
}

fn finish_bounded_task(
    task: Result<crate::bounded_cu_task::BoundedCuTaskReceipt, BoundedCuTaskError>,
    safety_release: Result<(), BoundedCuTaskError>,
    final_binding: Result<(), BoundedCuTaskError>,
    final_session_liveness: Result<(), BoundedCuTaskError>,
    cleanup: Result<(), BoundedCuTaskError>,
) -> Result<crate::bounded_cu_task::BoundedCuTaskReceipt, BoundedCuTaskError> {
    let mut receipt = None;
    let mut errors = Vec::new();
    match task {
        Ok(value) => receipt = Some(value),
        Err(error) => errors.push(error),
    }
    for result in [
        safety_release,
        final_binding,
        final_session_liveness,
        cleanup,
    ] {
        if let Err(error) = result {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        return receipt.ok_or_else(|| {
            BoundedCuTaskError::new(
                "bounded-cu-receipt-missing",
                "bounded task completed without a receipt",
                false,
            )
        });
    }
    if errors.len() == 1 {
        return Err(errors.remove(0));
    }
    Err(BoundedCuTaskError::new(
        "bounded-cu-task-finalization-failed",
        errors
            .into_iter()
            .map(|error| error.message)
            .collect::<Vec<_>>()
            .join("; additionally: "),
        false,
    ))
}

fn require_owner_surface(caller: ToolCallerTrust) -> Result<(), BoundedCuTaskError> {
    if caller == ToolCallerTrust::OwnerSurface {
        Ok(())
    } else {
        Err(BoundedCuTaskError::new(
            "bounded-cu-owner-surface-required",
            "bounded CU tasks are restricted to an authenticated owner surface",
            false,
        ))
    }
}

async fn validate_resource_binding(
    params: &RunBoundedCuTaskParams,
    bus: &crate::event::EventBus,
) -> Result<(), BoundedCuTaskError> {
    if params.display_target != format!("display_{}", params.display_id)
        || !crate::virtual_display::process_owns_browser_bindable_display_generation(
            params.display_id,
            &params.capture_generation,
        )
    {
        return Err(BoundedCuTaskError::new(
            "bounded-cu-display-generation-mismatch",
            "display ID, target, and live daemon-owned generation did not match",
            false,
        ));
    }
    let workspaces = crate::browser_workspace::list_workspaces(bus).await;
    let workspace = exclusive_workspace_on_display(&workspaces, params)?;
    validate_workspace(workspace, params)?;
    crate::browser_workspace::verify_live_workspace(workspace)
        .await
        .map_err(|error| {
            BoundedCuTaskError::new("bounded-cu-workspace-runtime-unavailable", error, false)
        })
}

fn exclusive_workspace_on_display<'a>(
    workspaces: &'a [BrowserWorkspace],
    params: &RunBoundedCuTaskParams,
) -> Result<&'a BrowserWorkspace, BoundedCuTaskError> {
    let mut active_on_display = workspaces.iter().filter(|workspace| {
        matches!(
            workspace.status,
            BrowserWorkspaceStatus::Starting | BrowserWorkspaceStatus::Ready
        ) && workspace.display_target.as_deref() == Some(params.display_target.as_str())
    });
    let workspace = active_on_display.next().ok_or_else(|| {
        BoundedCuTaskError::new(
            "bounded-cu-workspace-missing",
            "no eligible browser workspace was bound to the exact display",
            false,
        )
    })?;
    if active_on_display.next().is_some() || workspace.id != params.workspace_id {
        return Err(BoundedCuTaskError::new(
            "bounded-cu-display-workspace-not-exclusive",
            "the bound display was not exclusively bound to the selected browser workspace",
            false,
        ));
    }
    Ok(workspace)
}

fn validate_workspace(
    workspace: &BrowserWorkspace,
    params: &RunBoundedCuTaskParams,
) -> Result<(), BoundedCuTaskError> {
    let exact_lease = workspace.lease.as_ref().is_some_and(|lease| {
        lease.holder_id == params.attempt_id && lease.holder_kind == BOUNDED_CU_LEASE_KIND
    });
    if workspace.status != BrowserWorkspaceStatus::Ready
        || !workspace.placement.is_local()
        || workspace.provider != BrowserWorkspaceProvider::Cdp
        || workspace.display_target.as_deref() != Some(params.display_target.as_str())
        || workspace.owner_session_id.as_deref() != Some(params.attempt_id.as_str())
        || workspace.process_id.is_none()
        || workspace.debugging_port.is_none()
        || workspace.cdp_http_url.is_none()
        || workspace.cdp_ws_url.is_none()
        || workspace.active_target_id.is_none()
        || !exact_lease
    {
        return Err(BoundedCuTaskError::new(
            "bounded-cu-workspace-binding-mismatch",
            "workspace was not the exact ready, local, display-bound, attempt-owned CDP lease",
            false,
        ));
    }
    Ok(())
}

fn validate_private_scratch(path: &std::path::Path) -> Result<(), BoundedCuTaskError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        BoundedCuTaskError::new(
            "bounded-cu-private-scratch-failed",
            format!("cannot inspect private CU scratch directory: {error}"),
            false,
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(BoundedCuTaskError::new(
            "bounded-cu-private-scratch-unsafe",
            "CU scratch path was not a non-symlink directory",
            false,
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let effective_uid = intendant_platform::platform::unix_effective_uid();
        if metadata.mode() & 0o7777 != 0o700 || metadata.uid() != effective_uid {
            return Err(BoundedCuTaskError::new(
                "bounded-cu-private-scratch-unsafe",
                "CU scratch directory was not current-user-owned mode 0700",
                false,
            ));
        }
    }
    Ok(())
}

fn create_private_scratch() -> Result<tempfile::TempDir, BoundedCuTaskError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("intendant-bounded-cu-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().map_err(|error| {
        BoundedCuTaskError::new(
            "bounded-cu-private-scratch-failed",
            format!("cannot create private CU scratch directory: {error}"),
            false,
        )
    })
}

fn bounded_error_json(error: BoundedCuTaskError) -> String {
    serde_json::json!({
        "ok": false,
        "error": {
            "code": error.code,
            "message": error.message,
            "retryable": error.retryable,
        }
    })
    .to_string()
}
