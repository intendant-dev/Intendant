//! Linux GUI session environment discovery for daemon and managed-agent runs.
//!
//! Intendant is often launched from a tty, SSH session, or a systemd user
//! service while the graphical session is already active. In that shape the
//! process may have no GUI environment even though systemd's user manager does.
//! Adopt only the small set of display/session variables needed for portals,
//! X11 auth, screenshots, and input tools.

#[cfg(target_os = "linux")]
use std::collections::BTreeMap;

#[cfg(target_os = "linux")]
const GUI_ENV_KEYS: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "DESKTOP_SESSION",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct GuiEnvAdoption {
    pub adopted: Vec<String>,
    pub skipped: Vec<String>,
    pub source: Option<String>,
}

/// How often the probe may re-fork `systemctl --user show-environment`
/// while the env is not settled — i.e. until a successful probe has seen
/// the complete managed set. This cadence-gates EVERY unsettled call: a
/// daemon started before graphical login upgrades within one interval of
/// the user logging in, and a host whose env can never complete (a pure
/// X11 desktop has no `WAYLAND_DISPLAY` to adopt, however healthy its
/// display) keeps probing at this rate forever — one fork per interval is
/// the accepted cost of staying able to adopt late-appearing session vars.
#[cfg(target_os = "linux")]
const PROBE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(target_os = "linux")]
mod probe_gate {
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;
    use std::time::Instant;

    /// Set once a probe has run **successfully** while the post-adoption
    /// env was complete (every managed key present). Only then is there
    /// provably nothing left for a future probe to do. A partial env —
    /// e.g. a daemon that inherited `DISPLAY=:0` before the user bus was
    /// ready — must NOT settle: later probes can still adopt XAUTHORITY /
    /// WAYLAND_DISPLAY / DBUS vars, so it stays on the retry cadence.
    pub(super) static SETTLED: AtomicBool = AtomicBool::new(false);
    /// When the probe last forked, for rate-limiting unsettled retries.
    pub(super) static LAST_ATTEMPT: Mutex<Option<Instant>> = Mutex::new(None);
}

#[cfg(target_os = "linux")]
pub fn ensure_gui_session_env(context: &str) -> GuiEnvAdoption {
    use std::sync::atomic::Ordering;

    // `adopt_from_map` never overwrites a variable that is already set, so
    // re-running the probe helps only while adoptable keys are missing AND
    // the systemd user environment could still gain them. This used to fork
    // `systemctl --user show-environment` unconditionally — on every runtime
    // spawn, CU action batch, and screenshot. Three tiers keep the fork off
    // the steady-state path:
    //
    // 1. Complete env: every managed key is set — nothing to adopt, free.
    // 2. Settled: a successful probe already saw the complete env — never
    //    fork again (see `probe_gate::SETTLED`).
    // 3. Otherwise: probe at most once per `PROBE_RETRY_INTERVAL` instead
    //    of per call. Environments that can never complete (a pure-X11
    //    desktop has no WAYLAND_DISPLAY to adopt) keep this cadence
    //    forever — one fork per interval is the accepted cost of staying
    //    able to adopt late-appearing session vars.
    if probe_gate::SETTLED.load(Ordering::Relaxed) || gui_env_complete() {
        return GuiEnvAdoption::default();
    }
    {
        let mut last = probe_gate::LAST_ATTEMPT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if let Some(prev) = *last {
            if now.duration_since(prev) < PROBE_RETRY_INTERVAL {
                return GuiEnvAdoption::default();
            }
        }
        *last = Some(now);
    }

    let systemd_env = read_systemd_user_environment();
    let probe_succeeded = systemd_env.is_some();
    let report = match systemd_env {
        Some(env) => adopt_from_map(&env),
        None => GuiEnvAdoption::default(),
    };
    if !report.adopted.is_empty() {
        eprintln!(
            "[linux_display_env] {context}: adopted GUI env from {}: {}",
            report.source.as_deref().unwrap_or("systemd --user"),
            report.adopted.join(", ")
        );
    }
    if !report.skipped.is_empty() {
        eprintln!(
            "[linux_display_env] {context}: skipped untrusted GUI env from {}: {}",
            report.source.as_deref().unwrap_or("systemd --user"),
            report.skipped.join(", ")
        );
    }
    if probe_succeeded && gui_env_complete() {
        probe_gate::SETTLED.store(true, Ordering::Relaxed);
    }
    report
}

/// Whether every variable the probe manages is already set — including
/// `INTENDANT_USER_DISPLAY`, which `adopt_from_map` derives from the
/// systemd `DISPLAY`. When true the probe cannot adopt anything, by
/// construction (`adopt_from_map` skips keys that are set).
#[cfg(target_os = "linux")]
fn gui_env_complete() -> bool {
    gui_env_complete_with(|key| std::env::var_os(key).is_some())
}

/// Pure core of [`gui_env_complete`]: `is_set` reports whether an env key
/// is present. Split out so the completeness predicate is testable without
/// touching the real process environment.
#[cfg(target_os = "linux")]
fn gui_env_complete_with(is_set: impl Fn(&str) -> bool) -> bool {
    GUI_ENV_KEYS.iter().all(|key| is_set(key)) && is_set("INTENDANT_USER_DISPLAY")
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub fn ensure_gui_session_env(_context: &str) -> GuiEnvAdoption {
    GuiEnvAdoption::default()
}

/// The GUI env keys propagated onto child processes: the managed set minus
/// any key the ambient-credential classifier holds back — the session bus,
/// over which an unlocked desktop keyring answers. Adoption
/// (`ensure_gui_session_env`) still manages the full set on the
/// controller's own env; only child propagation is filtered, and the spawn
/// boundaries' scrubs enforce the same line. `INTENDANT_ENV_PASSTHROUGH`
/// can exempt the bus at the controller→runtime boundary, but the runtime's
/// exec/PTY shell layer independently removes it today.
#[cfg(target_os = "linux")]
fn propagated_gui_env_keys() -> impl Iterator<Item = &'static str> {
    GUI_ENV_KEYS
        .iter()
        .copied()
        .filter(|key| !intendant_core::env_scrub::is_ambient_credential_env(key))
}

#[cfg(target_os = "linux")]
pub fn apply_to_tokio_command(command: &mut tokio::process::Command) {
    ensure_gui_session_env("child process spawn");
    for key in propagated_gui_env_keys() {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    if let Ok(value) = std::env::var("INTENDANT_USER_DISPLAY") {
        command.env("INTENDANT_USER_DISPLAY", value);
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub fn apply_to_tokio_command(_command: &mut tokio::process::Command) {}

#[allow(dead_code)]
pub fn diagnostic_summary() -> String {
    #[cfg(target_os = "linux")]
    {
        let keys = [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_SESSION_TYPE",
        ];
        let mut parts = Vec::new();
        for key in keys {
            match std::env::var(key) {
                Ok(value) if !value.is_empty() => {
                    if key == "DBUS_SESSION_BUS_ADDRESS" {
                        parts.push(format!("{key}=set"));
                    } else {
                        parts.push(format!("{key}={value}"));
                    }
                }
                _ => parts.push(format!("{key}=missing")),
            }
        }
        format!(
            "{}. To refresh a GNOME/Wayland shell, run: systemctl --user import-environment DISPLAY WAYLAND_DISPLAY XAUTHORITY XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS XDG_SESSION_TYPE",
            parts.join(", ")
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        "GUI environment adoption is Linux-only".to_string()
    }
}

#[cfg(target_os = "linux")]
fn read_systemd_user_environment() -> Option<BTreeMap<String, String>> {
    let uid = crate::platform::current_uid();
    let runtime_dir = format!("/run/user/{uid}");
    let bus_path = format!("{runtime_dir}/bus");
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "show-environment"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());

    if std::path::Path::new(&runtime_dir).is_dir() {
        cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
    }
    if std::path::Path::new(&bus_path).exists() {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={bus_path}"));
    }

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let parsed = parse_systemd_environment(&text);
    if parsed.is_empty() {
        None
    } else {
        Some(parsed)
    }
}

#[cfg(target_os = "linux")]
fn adopt_from_map(values: &BTreeMap<String, String>) -> GuiEnvAdoption {
    let mut report = GuiEnvAdoption {
        source: Some("systemd --user show-environment".to_string()),
        ..GuiEnvAdoption::default()
    };

    for key in GUI_ENV_KEYS {
        let Some(value) = values.get(*key) else {
            continue;
        };
        if std::env::var_os(key).is_some() {
            continue;
        }
        if trusted_env_value(key, value) {
            std::env::set_var(key, value);
            report.adopted.push((*key).to_string());
        } else {
            report.skipped.push((*key).to_string());
        }
    }

    if std::env::var_os("INTENDANT_USER_DISPLAY").is_none() {
        if let Some(display) = values
            .get("DISPLAY")
            .filter(|v| trusted_env_value("DISPLAY", v))
        {
            std::env::set_var("INTENDANT_USER_DISPLAY", display);
            report.adopted.push("INTENDANT_USER_DISPLAY".to_string());
        }
    }

    report
}

#[cfg(target_os = "linux")]
fn parse_systemd_environment(text: &str) -> BTreeMap<String, String> {
    let mut parsed = BTreeMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if GUI_ENV_KEYS.contains(&key) && !value.contains('\0') {
            parsed.insert(key.to_string(), value.to_string());
        }
    }
    parsed
}

#[cfg(target_os = "linux")]
fn trusted_env_value(key: &str, value: &str) -> bool {
    if value.is_empty() || value.contains('\0') || value.contains('\n') {
        return false;
    }

    let uid = crate::platform::current_uid();
    trusted_env_value_for_uid(key, value, uid, std::path::Path::exists)
}

#[cfg(target_os = "linux")]
fn trusted_env_value_for_uid<F>(key: &str, value: &str, uid: u32, exists: F) -> bool
where
    F: Fn(&std::path::Path) -> bool,
{
    let runtime_dir = format!("/run/user/{uid}");
    match key {
        "XDG_RUNTIME_DIR" => value == runtime_dir && exists(std::path::Path::new(value)),
        "DBUS_SESSION_BUS_ADDRESS" => {
            let expected = format!("unix:path={runtime_dir}/bus");
            value == expected && exists(std::path::Path::new(&format!("{runtime_dir}/bus")))
        }
        "DISPLAY" => {
            let Some(display_num) = parse_local_display_number(value) else {
                return false;
            };
            exists(std::path::Path::new(&format!(
                "/tmp/.X11-unix/X{display_num}"
            )))
        }
        "WAYLAND_DISPLAY" => {
            if value.contains('/') || value == "." || value == ".." {
                return false;
            }
            exists(std::path::Path::new(&runtime_dir).join(value).as_path())
        }
        "XAUTHORITY" => {
            let path = std::path::Path::new(value);
            path.is_absolute() && exists(path)
        }
        "XDG_SESSION_TYPE" => matches!(value, "wayland" | "x11"),
        "XDG_CURRENT_DESKTOP" | "DESKTOP_SESSION" => value.len() <= 128,
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn parse_local_display_number(display: &str) -> Option<u32> {
    let rest = display.strip_prefix(':')?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}
