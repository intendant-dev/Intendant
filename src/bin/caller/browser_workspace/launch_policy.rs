//! Native launch boundaries: seal owner authority before dotenv, carry it on
//! daemon succession, and keep navigation out of Chromium's switch parser.
//! Source labels are resolver provenance, not executable attestation.
use std::ffi::OsStr;
use std::process::Command;
use std::sync::OnceLock;

const HIDE_TESTING_NOTICE_ENV: &str = "INTENDANT_BROWSER_WORKSPACE_HIDE_TESTING_NOTICE";
static HIDE_TESTING_NOTICE: OnceLock<bool> = OnceLock::new();

pub(crate) fn initialize() -> Result<(), &'static str> {
    let enabled = parse(std::env::var_os(HIDE_TESTING_NOTICE_ENV).as_deref())?;
    HIDE_TESTING_NOTICE
        .set(enabled)
        .map_err(|_| "browser testing notice policy already initialized")
}

fn parse(raw: Option<&OsStr>) -> Result<bool, &'static str> {
    match raw {
        None => Ok(false),
        Some(value) if value == "0" => Ok(false),
        Some(value) if value == "1" => Ok(true),
        _ => Err("INTENDANT_BROWSER_WORKSPACE_HIDE_TESTING_NOTICE must be unset, 0, or 1"),
    }
}

pub(crate) fn current() -> bool {
    HIDE_TESTING_NOTICE.get().copied().unwrap_or(false)
}

pub(crate) fn preserve_for_successor(command: &mut Command) {
    // Always override inheritance, including the originally-unset false case.
    command.env(HIDE_TESTING_NOTICE_ENV, if current() { "1" } else { "0" });
}

pub(crate) fn apply_testing_notice_policy(command: &mut Command, source: &str, enabled: bool) {
    if enabled && source == "intendant-managed-cache" {
        // Real test mode, with other Chromium side effects; see configuration.md.
        command.arg("--test-type=gpu");
    }
}

pub(crate) fn navigation(raw: Option<&str>) -> Result<Option<&str>, &'static str> {
    let Some(raw) = raw else { return Ok(None) };
    // URL parsers discard some control characters: reject instead of forwarding
    // different bytes to Chromium. Preserve ordinary surrounding-space trimming.
    if raw.chars().any(char::is_control) {
        return Err("browser launch URL contains control characters");
    }
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.starts_with('-') || url::Url::parse(raw).is_err() {
        return Err("browser launch URL must be an absolute URL, not a switch");
    }
    Ok(Some(raw))
}

pub(crate) fn append_navigation(
    command: &mut Command,
    raw: Option<&str>,
) -> Result<(), &'static str> {
    let url = navigation(raw)?.unwrap_or("about:blank");
    command.arg("--").arg(url);
    Ok(())
}
