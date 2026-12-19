//! One exact SCK frame. The broker drives this future to completion even when
//! its frontend is gone; it never drops start/stop futures on a deadline.

use super::{Failure, Monitor, Receipt, Screenshot};
use std::path::Path;
#[cfg(any(target_os = "macos", test))]
use std::time::Duration;
use tokio::sync::oneshot;

#[cfg(target_os = "macos")]
pub(super) async fn capture(
    monitor: &Monitor,
    path: Option<&Path>,
    reply: &mut oneshot::Sender<Result<Receipt, String>>,
) -> Result<Screenshot, Failure> {
    let backend = crate::display::macos::MacOSBackend::read_only_display(monitor.native_id)
        .map_err(|e| Failure::Request(e.to_string()))?;
    // The budget includes native start. Synchronous SCK calls cannot be
    // interrupted safely. If one stalls, the frontend deadline cancels its
    // receipt; this sole worker retains all ownership and admits no new work.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let frame = capture_frame(&backend, deadline, reply).await?;
    if reply.is_closed() {
        return Err(Failure::Request("capture cancelled".into()));
    }
    encode_and_store(frame, monitor, path)
}

#[cfg(any(target_os = "macos", test))]
#[async_trait::async_trait]
trait Capture: Sync {
    type Frame: Send;
    async fn start(&self) -> Result<tokio::sync::mpsc::Receiver<Self::Frame>, String>;
    async fn stop(&self) -> Result<(), String>;
}

#[cfg(target_os = "macos")]
#[async_trait::async_trait]
impl Capture for crate::display::macos::MacOSBackend {
    type Frame = crate::display::Frame;
    async fn start(&self) -> Result<tokio::sync::mpsc::Receiver<Self::Frame>, String> {
        use crate::display::DisplayBackend;
        self.start_capture(1).await.map_err(|e| e.to_string())
    }
    async fn stop(&self) -> Result<(), String> {
        self.stop_capture_checked().await.map_err(|e| e.to_string())
    }
}

#[cfg(any(target_os = "macos", test))]
async fn capture_frame<C: Capture>(
    backend: &C,
    deadline: tokio::time::Instant,
    reply: &mut oneshot::Sender<Result<Receipt, String>>,
) -> Result<C::Frame, Failure> {
    let started = backend.start().await;
    let frame = first_frame(started, deadline, reply).await;
    // Unconditional, including start error, closed channel, deadline and
    // request cancellation. A failed stop retires the broker, never respawns.
    backend.stop().await.map_err(Failure::Retire)?;
    frame.map_err(Failure::Request)
}

#[cfg(not(target_os = "macos"))]
pub(super) async fn capture(
    _: &Monitor,
    _: Option<&Path>,
    _: &mut oneshot::Sender<Result<Receipt, String>>,
) -> Result<Screenshot, Failure> {
    Err(Failure::Request(
        "macOS owned monitor capture requires macOS".into(),
    ))
}

#[cfg(any(target_os = "macos", test))]
async fn first_frame<T>(
    started: Result<tokio::sync::mpsc::Receiver<T>, String>,
    deadline: tokio::time::Instant,
    reply: &mut oneshot::Sender<Result<Receipt, String>>,
) -> Result<T, String> {
    let mut frames = started?;
    if reply.is_closed() {
        return Err("capture cancelled".into());
    }
    if tokio::time::Instant::now() >= deadline {
        return Err("no exact monitor frame within 5 seconds".into());
    }
    // Biased cancellation/deadline wins even if a late frame is also ready.
    let result = tokio::select! {
        biased;
        _ = reply.closed() => Err("capture cancelled".into()),
        _ = tokio::time::sleep_until(deadline) => Err("no exact monitor frame within 5 seconds".into()),
        frame = frames.recv() => frame.ok_or_else(|| "exact monitor capture closed before its first frame".into()),
    };
    // A timer may not be marked ready until the runtime's next timer tick.
    // Check the actual clock too, including after synchronous native startup.
    if tokio::time::Instant::now() >= deadline {
        return Err("no exact monitor frame within 5 seconds".into());
    }
    result
}

#[cfg(any(target_os = "macos", test))]
fn encode_and_store(
    frame: crate::display::Frame,
    monitor: &Monitor,
    path: Option<&Path>,
) -> Result<Screenshot, Failure> {
    super::validate_dimensions(frame.width, frame.height).map_err(Failure::Request)?;
    if (frame.width, frame.height) != (monitor.width, monitor.height) {
        return Err(Failure::Request(
            "owned monitor frame geometry does not match its exact generation".into(),
        ));
    }
    let image =
        crate::display::frame_to_rgba_image(&frame).map_err(|e| Failure::Request(e.to_string()))?;
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| Failure::Request(e.to_string()))?;
    let png = png.into_inner();
    if let Some(path) = path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Failure::Request(e.to_string()))?;
        }
        // tempfile creates owner-private files (0600 on Unix), independently of
        // umask. Publish only complete PNGs, without overwriting existing paths.
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
            .map_err(|e| Failure::Request(e.to_string()))?;
        file.write_all(&png)
            .map_err(|e| Failure::Request(e.to_string()))?;
        file.persist_noclobber(path)
            .map_err(|e| Failure::Request(e.to_string()))?;
    }
    Ok(Screenshot {
        path: path.map(Path::to_path_buf),
        png,
        width: frame.width,
        height: frame.height,
    })
}
