use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use image::{ImageFormat, ImageReader, Limits};
use serde::Serialize;
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENCODED_IMAGE_BYTES: usize = (MAX_IMAGE_BYTES as usize).div_ceil(3) * 4;
const MAX_DECODED_IMAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 32_768;
const MAX_CAPTURE_CLOCK_SKEW_SECONDS: i64 = 300;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SavedImageReceipt {
    ok: bool,
    artifact_path: String,
    sha256: String,
    media_type: String,
    byte_length: u64,
    width: u32,
    height: u32,
    captured_at: Option<String>,
    saved_at: String,
}

#[derive(Debug, Default)]
struct ScreenshotMetadata {
    source_path: Option<PathBuf>,
    media_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    captured_at: Option<String>,
}

pub(super) fn image_contents(result: &Value) -> impl Iterator<Item = (&str, Option<&str>)> {
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flat_map(|content| content.iter())
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("image"))
        .filter_map(|item| {
            let data = item.get("data").and_then(Value::as_str)?;
            let media_type = item
                .get("mimeType")
                .or_else(|| item.get("mime_type"))
                .and_then(Value::as_str);
            Some((data, media_type))
        })
}

pub(super) fn save_image_output(
    result: &Value,
    requested_path: &Path,
) -> Result<SavedImageReceipt, String> {
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err("refusing to save image from a failed tool result".to_string());
    }

    let metadata = screenshot_metadata(result)?;
    let (bytes, inline_media_type) = if let Some((data, media_type)) = image_contents(result).next()
    {
        if data.len() > MAX_ENCODED_IMAGE_BYTES {
            return Err(format!(
                "encoded image exceeds the {MAX_IMAGE_BYTES}-byte decoded limit"
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| format!("failed to decode image data: {e}"))?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(format!(
                "decoded image exceeds the {MAX_IMAGE_BYTES}-byte limit"
            ));
        }
        (bytes, media_type.map(str::to_owned))
    } else if let Some(source_path) = metadata.source_path.as_deref() {
        (read_regular_file_bounded(source_path)?, None)
    } else {
        return Err(
            "tool result did not include an image content block or readable screenshot_path"
                .to_string(),
        );
    };

    let (actual_media_type, width, height) = inspect_image(&bytes)?;
    for declared in [inline_media_type.as_deref(), metadata.media_type.as_deref()]
        .into_iter()
        .flatten()
    {
        if !declared.eq_ignore_ascii_case(actual_media_type) {
            return Err(format!(
                "declared image media type {declared:?} does not match decoded {actual_media_type:?}"
            ));
        }
    }
    match (metadata.width, metadata.height) {
        (Some(declared_width), Some(declared_height))
            if (declared_width, declared_height) != (width, height) =>
        {
            return Err(format!(
                "declared image dimensions {declared_width}x{declared_height} do not match decoded {width}x{height}"
            ));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(
                "screenshot metadata must declare both width and height or neither".to_string(),
            );
        }
        _ => {}
    }

    let captured_at_parsed = metadata
        .captured_at
        .as_deref()
        .map(|captured_at| {
            DateTime::parse_from_rfc3339(captured_at)
                .map_err(|e| format!("invalid captured_at timestamp {captured_at:?}: {e}"))
        })
        .transpose()?;
    let latest_permitted_capture =
        Utc::now().fixed_offset() + chrono::Duration::seconds(MAX_CAPTURE_CLOCK_SKEW_SECONDS);
    if captured_at_parsed
        .as_ref()
        .is_some_and(|captured_at| captured_at > &latest_permitted_capture)
    {
        return Err(format!(
            "captured_at is more than {MAX_CAPTURE_CLOCK_SKEW_SECONDS}s later than the local save clock"
        ));
    }

    let artifact_path = persist_private_noclobber(&bytes, requested_path)?;
    let saved_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);

    Ok(SavedImageReceipt {
        ok: true,
        artifact_path: artifact_path.to_string_lossy().into_owned(),
        sha256: crate::agenda::digest_bytes(&bytes),
        media_type: actual_media_type.to_string(),
        byte_length: bytes.len() as u64,
        width,
        height,
        captured_at: metadata.captured_at,
        saved_at,
    })
}

fn screenshot_metadata(result: &Value) -> Result<ScreenshotMetadata, String> {
    let value = super::text_contents(result)
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find(|value| {
            value.get("screenshot_path").is_some()
                || value.get("artifact_path").is_some()
                || value.get("width").is_some()
                || value.get("height").is_some()
                || value.get("captured_at").is_some()
                || value.get("capturedAt").is_some()
                || value.get("mime_type").is_some()
                || value.get("mimeType").is_some()
        });
    let Some(value) = value else {
        return Ok(ScreenshotMetadata::default());
    };

    let parse_u32 = |key: &str| -> Result<Option<u32>, String> {
        value
            .get(key)
            .map(|raw| {
                let integer = raw
                    .as_u64()
                    .ok_or_else(|| format!("screenshot metadata {key} must be an integer"))?;
                u32::try_from(integer).map_err(|_| format!("screenshot metadata {key} exceeds u32"))
            })
            .transpose()
    };
    let parse_aliased_string = |keys: &[&str], label: &str| -> Result<Option<String>, String> {
        let mut parsed: Option<String> = None;
        for key in keys {
            let Some(raw) = value.get(*key) else {
                continue;
            };
            let string = raw
                .as_str()
                .ok_or_else(|| format!("screenshot metadata {key} must be a string"))?;
            if let Some(existing) = parsed.as_deref() {
                if existing != string {
                    return Err(format!("conflicting screenshot metadata {label} values"));
                }
            } else {
                parsed = Some(string.to_owned());
            }
        }
        Ok(parsed)
    };

    Ok(ScreenshotMetadata {
        source_path: parse_aliased_string(&["screenshot_path", "artifact_path"], "source path")?
            .map(PathBuf::from),
        media_type: parse_aliased_string(&["mime_type", "mimeType"], "media type")?,
        width: parse_u32("width")?,
        height: parse_u32("height")?,
        captured_at: parse_aliased_string(&["captured_at", "capturedAt"], "capture time")?,
    })
}

fn read_regular_file_bounded(path: &Path) -> Result<Vec<u8>, String> {
    if intendant_platform::platform::path_leaf_is_symlink_or_reparse(path).map_err(|e| {
        format!(
            "failed to inspect screenshot source {}: {e}",
            path.display()
        )
    })? {
        return Err(format!(
            "screenshot source must not be a symlink or reparse point: {}",
            path.display()
        ));
    }

    let entry = std::fs::symlink_metadata(path).map_err(|e| {
        format!(
            "failed to inspect screenshot source {}: {e}",
            path.display()
        )
    })?;
    if !entry.is_file() {
        return Err(format!(
            "screenshot source is not a regular file: {}",
            path.display()
        ));
    }
    if entry.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "screenshot source exceeds the {MAX_IMAGE_BYTES}-byte limit: {}",
            path.display()
        ));
    }
    let before_stamp = intendant_platform::platform::file_change_stamp(path, &entry)
        .filter(|stamp| stamp.identity.is_reliable())
        .ok_or_else(|| "screenshot source has no reliable file change identity".to_string())?;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("failed to open screenshot source {}: {e}", path.display()))?;
    let opened = file
        .metadata()
        .map_err(|e| format!("failed to inspect opened screenshot source: {e}"))?;
    if !opened.is_file() || opened.len() > MAX_IMAGE_BYTES {
        return Err("opened screenshot source is not a bounded regular file".to_string());
    }
    let opened_identity = intendant_platform::platform::FileIdentity::from_file(&file)
        .map_err(|e| format!("failed to identify opened screenshot source: {e}"))?;
    if !opened_identity.is_reliable() || opened_identity != before_stamp.identity {
        return Err(
            "opened screenshot source identity does not match the inspected file".to_string(),
        );
    }

    let mut bytes = Vec::with_capacity(opened.len() as usize);
    Read::by_ref(&mut file)
        .take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read screenshot source {}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(format!(
            "screenshot source exceeds the {MAX_IMAGE_BYTES}-byte limit"
        ));
    }

    if intendant_platform::platform::path_leaf_is_symlink_or_reparse(path)
        .map_err(|e| format!("failed to re-inspect screenshot source: {e}"))?
    {
        return Err("screenshot source changed to a symlink while it was read".to_string());
    }
    let current_metadata = std::fs::symlink_metadata(path)
        .map_err(|e| format!("failed to re-inspect screenshot source metadata: {e}"))?;
    let after_stamp = intendant_platform::platform::file_change_stamp(path, &current_metadata)
        .filter(|stamp| stamp.identity.is_reliable())
        .ok_or_else(|| "screenshot source lost its reliable file change identity".to_string())?;
    if before_stamp != after_stamp || current_metadata.len() != entry.len() {
        return Err("screenshot source changed while it was read".to_string());
    }
    let current_identity = intendant_platform::platform::FileIdentity::from_path(path)
        .map_err(|e| format!("failed to re-identify screenshot source: {e}"))?;
    if !current_identity.is_reliable() || opened_identity != current_identity {
        return Err("screenshot source identity changed while it was read".to_string());
    }

    Ok(bytes)
}

fn inspect_image(bytes: &[u8]) -> Result<(&'static str, u32, u32), String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("failed to identify saved image format: {e}"))?;
    let format = reader
        .format()
        .ok_or_else(|| "saved image format could not be identified".to_string())?;
    let media_type = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        other => return Err(format!("unsupported screenshot image format: {other:?}")),
    };
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| format!("failed to read saved image dimensions: {e}"))?;
    if width == 0 || height == 0 {
        return Err("saved image dimensions must be non-zero".to_string());
    }
    let decoded_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(8))
        .ok_or_else(|| "saved image decoded-size estimate overflowed".to_string())?;
    if width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || decoded_bytes > MAX_DECODED_IMAGE_BYTES
    {
        return Err(format!(
            "saved image exceeds the {MAX_IMAGE_DIMENSION}px dimension or {MAX_DECODED_IMAGE_BYTES}-byte decoded limit"
        ));
    }

    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("failed to identify saved image format for decoding: {e}"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODED_IMAGE_BYTES);
    decoder.limits(limits);
    let decoded = decoder
        .decode()
        .map_err(|e| format!("failed to fully decode saved image pixels: {e}"))?;
    if decoded.width() != width || decoded.height() != height {
        return Err("saved image dimensions changed during full decoding".to_string());
    }
    Ok((media_type, width, height))
}

fn persist_private_noclobber(bytes: &[u8], requested_path: &Path) -> Result<PathBuf, String> {
    let file_name = requested_path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "--output must name a file".to_string())?;
    let requested_parent = normalized_output_parent(requested_path);
    if intendant_platform::platform::path_leaf_is_symlink_or_reparse(requested_parent).map_err(
        |e| {
            format!(
                "failed to inspect output directory {}: {e}",
                requested_parent.display()
            )
        },
    )? {
        return Err(format!(
            "output directory must not be a symlink or reparse point: {}",
            requested_parent.display()
        ));
    }
    let parent_metadata = std::fs::symlink_metadata(requested_parent).map_err(|e| {
        format!(
            "failed to inspect output directory {}: {e}",
            requested_parent.display()
        )
    })?;
    if !parent_metadata.is_dir() {
        return Err(format!(
            "output parent is not a directory: {}",
            requested_parent.display()
        ));
    }
    let parent = std::fs::canonicalize(requested_parent).map_err(|e| {
        format!(
            "failed to canonicalize output directory {}: {e}",
            requested_parent.display()
        )
    })?;
    let output_path = parent.join(file_name);
    match std::fs::symlink_metadata(&output_path) {
        Ok(_) => {
            return Err(format!(
                "refusing to overwrite existing output {}",
                output_path.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "failed to inspect output {}: {error}",
                output_path.display()
            ));
        }
    }

    let mut temporary = tempfile::Builder::new()
        .prefix(".intendant-image-")
        .tempfile_in(&parent)
        .map_err(|e| format!("failed to create private output staging file: {e}"))?;
    set_private_permissions(temporary.as_file())?;
    temporary
        .write_all(bytes)
        .map_err(|e| format!("failed to write private output staging file: {e}"))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|e| format!("failed to sync private output staging file: {e}"))?;

    let persisted = temporary.persist_noclobber(&output_path).map_err(|error| {
        format!(
            "failed to install private output {} without overwriting: {}",
            output_path.display(),
            error.error
        )
    })?;
    let finalize_result = (|| -> Result<(), String> {
        set_private_permissions(&persisted)?;
        persisted.sync_all().map_err(|e| {
            format!(
                "failed to sync private output {}: {e}",
                output_path.display()
            )
        })?;
        verify_private_regular_file(&persisted, bytes.len() as u64, &output_path)?;

        #[cfg(unix)]
        File::open(&parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| format!("failed to sync output directory {}: {e}", parent.display()))?;
        Ok(())
    })();
    if let Err(error) = finalize_result {
        drop(persisted);
        return match std::fs::remove_file(&output_path) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(format!(
                "{error}; also failed to remove incomplete output {}: {cleanup_error}",
                output_path.display()
            )),
        };
    }

    Ok(output_path)
}

fn normalized_output_parent(requested_path: &Path) -> &Path {
    requested_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn set_private_permissions(file: &File) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to set private output permissions: {e}"))?;
    }
    let _ = file;
    Ok(())
}

fn verify_private_regular_file(file: &File, expected_len: u64, path: &Path) -> Result<(), String> {
    let metadata = file
        .metadata()
        .map_err(|e| format!("failed to inspect saved output {}: {e}", path.display()))?;
    if !metadata.is_file() || metadata.len() != expected_len {
        return Err(format!(
            "saved output {} is not the expected regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            return Err(format!(
                "saved output {} does not have mode 0600",
                path.display()
            ));
        }
    }
    Ok(())
}
