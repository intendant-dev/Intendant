//! Standalone shell sessions for the web dashboard's Terminal tab.
//!
//! The existing Terminal tab shows the intendant TUI over xterm.js; this
//! module adds a parallel path for real shell PTYs so users can run ad-hoc
//! commands on the daemon host without leaving the dashboard.
//!
//! Architecture:
//!
//! - A global [`TerminalRegistry`] (held by the web gateway) maps session
//!   keys to live [`PtySession`]s. Sessions survive WebSocket reconnects —
//!   when a client drops and reopens the page, it reattaches to the same
//!   session key and replays the scrollback ring.
//!
//! - Each [`PtySession`] owns a master PTY, a writer into the shell's
//!   stdin, a reader task that copies stdout to every attached listener,
//!   and a small ring buffer for scrollback replay.
//!
//! - Session keys are `(HostId, TerminalId)`. `HostId` is always `"local"`
//!   for now but is threaded through everywhere so multi-host phase 1 can
//!   add sibling daemons without a refactor.

mod continuity;
pub use continuity::{TerminalHoldout, TerminalReference};

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use portable_pty::{native_pty_system, CommandBuilder as PtyCommandBuilder, MasterPty, PtySize};
use tokio::sync::{watch, RwLock};

/// Max scrollback retained per session, in bytes. 256 KB replays several
/// screens of recent output (full-screen TUI redraws included) on
/// reconnect without holding a whole terminal history in memory.
const SCROLLBACK_LIMIT: usize = 256 * 1024;

/// Bounded backlog of pending PTY input writes per session. Interactive input
/// is tiny, so the writer thread normally keeps this near-empty; it only fills
/// when a child stops reading its stdin, and the bound then caps memory and
/// turns that stall into dropped input rather than a blocked caller.
const PTY_WRITE_QUEUE: usize = 1024;

/// Upper bound on bytes queued for one attached listener. A listener that
/// stops draining (frozen tab, wedged forwarder) gets its OLDEST output
/// dropped — spliced in-stream as [`OUTPUT_DROPPED_MARKER`] — instead of
/// growing daemon memory without bound the way the old unbounded
/// per-listener channels did.
const LISTENER_QUEUE_MAX_BYTES: usize = 1024 * 1024;

/// Cap on one merged `Output` entry, and therefore on one drained event
/// (one WS text message before base64 framing).
const LISTENER_MERGE_ENTRY_CAP: usize = 64 * 1024;

/// Visible splice where dropped output would have been.
const OUTPUT_DROPPED_MARKER: &[u8] = b"\r\n[...output dropped...]\r\n";

/// How long [`TerminalListener::recv`] lingers after output first becomes
/// available so a burst coalesces into one event: the PTY reader emits
/// <=4 KB fragments and one shell paint is many fragments, which used to
/// become one WS message EACH. Small enough to be imperceptible on
/// interactive echo.
const OUTPUT_COALESCE_WINDOW: Duration = Duration::from_millis(6);

/// Skip the coalescing linger once this much is already queued — the
/// burst is already batched.
const OUTPUT_COALESCE_SKIP_BYTES: usize = 4096;

/// Device Status Report (cursor position) query / reply.
///
/// Windows ConPTY emits `ESC[6n` when a console app starts and blocks until
/// the terminal replies before processing stdin, so a shell would hang at
/// startup if nobody answers. In production the browser's xterm.js answers,
/// but we also answer server-side: the reply is consumed by conhost (the
/// component that issued the query) rather than delivered to the shell as
/// input, so it's safe even alongside the client's reply, and it keeps the
/// shell usable before any client has attached. On Unix the query doesn't fire
/// at startup, so the scan is a no-op.
#[cfg(windows)]
const DSR_CPR_QUERY: &[u8] = b"\x1b[6n";
#[cfg(windows)]
const DSR_CPR_REPLY: &[u8] = b"\x1b[1;1R";

/// Composite session identifier. `host_id` is always `"local"` today but
/// keys the map so that multi-host phase 1 can add sibling daemons
/// without retrofitting the single-host assumption.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TerminalKey {
    pub host_id: String,
    pub terminal_id: String,
}

impl TerminalKey {
    #[allow(dead_code)]
    pub fn local(terminal_id: impl Into<String>) -> Self {
        Self {
            host_id: "local".to_string(),
            terminal_id: terminal_id.into(),
        }
    }
}

/// Event broadcast to every listener attached to a session. Encoded as
/// base64 on the wire to survive JSON transport.
#[derive(Debug, Clone)]
pub enum TerminalEvent {
    Output(Vec<u8>),
    Exited { status: i32 },
}

/// Who is acting on a terminal session, resolved from the connection's
/// access grant. `Root` is the owner lane (trusted local dashboards,
/// explicitly enrolled direct-mTLS root principals) and sees every session;
/// everyone else
/// acts as their IAM principal id and sees only sessions they own or
/// sessions marked shared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalActor {
    Root,
    Principal(String),
    /// Dashboard peers can reconnect with a narrower grant. Their
    /// principal stays the same, but an existing shell's sandbox does not.
    Peer {
        id: String,
        scope: Option<crate::access::access_policy::FilesystemAccessPolicy>,
    },
}

impl TerminalActor {
    fn owner_tag(&self) -> Option<String> {
        match self {
            Self::Root => None,
            Self::Principal(id) | Self::Peer { id, .. } => Some(id.clone()),
        }
    }
}

/// How a shell may be created when `open_or_attach` has to spawn one:
/// whether the caller holds shell.spawn, whether the new session starts
/// shared, and the grant's filesystem scope. A scope turns the shell into
/// a sandboxed one — the PTY child is confined to the scope's roots (plus
/// read-only system paths) at the OS level: Landlock on Linux, a Seatbelt
/// profile on macOS, a restricted token + temporary RESTRICTED ACEs on
/// Windows (see win_sandbox.rs). `None` scope = a filesystem-unrestricted
/// shell; environment secrecy is a separate axis the spawn derives from
/// the ACTOR, not from the scope — every principal-owned shell gets a
/// cleared, secret-free environment (see [`PtySession::spawn_with_log`]).
#[derive(Debug, Clone, Default)]
pub struct ShellSpawnPolicy {
    pub may_spawn: bool,
    pub shared: bool,
    pub scope: Option<crate::access::access_policy::FilesystemAccessPolicy>,
}

/// Why a scoped `open_or_attach` was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalOpenError {
    /// The session exists but belongs to another principal and is not
    /// shared. Worded identically to the missing-session spawn refusal so
    /// the existence of foreign private sessions is not observable.
    NotVisible,
    /// The session would have to be created and the caller lacks
    /// shell.spawn.
    SpawnNotAllowed,
    /// New shells are not admitted once graceful handover begins.
    Draining,
    /// PTY/shell spawn failure.
    Spawn(String),
}

impl std::fmt::Display for TerminalOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotVisible | Self::SpawnNotAllowed => write!(
                f,
                "not allowed: opening this terminal requires shell.spawn \
                 (or a shared session you can view)"
            ),
            Self::Draining => write!(f, "daemon_draining: existing terminals continue here; open new shells on the successor daemon"),
            Self::Spawn(e) => write!(f, "{e}"),
        }
    }
}

/// Environment variable carrying the sandbox policy from the daemon to the
/// `--scoped-shell-exec` wrapper (JSON `{"read":[...],"write":[...]}`).
pub const SCOPED_SHELL_POLICY_ENV: &str = "INTENDANT_SCOPED_SHELL_POLICY";

/// Wire form of [`SCOPED_SHELL_POLICY_ENV`], consumed by the Linux
/// `--scoped-shell-exec` wrapper (baseline + scope roots merged). The
/// Windows wrapper needs no policy — grants are stamped daemon-side — and
/// macOS passes Seatbelt profiles inline; both carry the definition unused.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ScopedShellPolicy {
    pub read: Vec<std::path::PathBuf>,
    pub write: Vec<std::path::PathBuf>,
}

/// Working directory for a scoped shell: the project root when the scope
/// can read it, else the first writable root, else the first readable
/// root, else `/`. (An unscoped shell always starts in the project root.)
fn scoped_shell_cwd(
    scope: &crate::access::access_policy::FilesystemAccessPolicy,
    project_root: &std::path::Path,
) -> std::path::PathBuf {
    if crate::access::access_policy::filesystem_access_allowed(
        scope,
        crate::access::access_policy::FilesystemAccessKind::Read,
        project_root,
    )
    .is_ok()
    {
        return project_root.to_path_buf();
    }
    scope
        .write_roots
        .first()
        .or_else(|| scope.read_roots.first())
        .cloned()
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
}

/// Startup args for a secret-free shell: skip rc/profile files. A scoped
/// shell's `$HOME` is outside the sandbox, so a login shell would spray
/// permission errors reading dotfiles it must not see; a scope-less
/// principal shell CAN read its dotfiles, but letting profiles run would
/// repopulate the cleared environment the moment they execute (API keys
/// exported in `~/.zshrc` are routine) — the profile skip is what makes
/// the env clearing in [`PtySession::spawn_with_log`] stick.
///
/// The empty fallback for unrecognized shells is safe only under a
/// filesystem sandbox (the rc files are unreadable there); an
/// UNSANDBOXED principal spawn must never trust it — it goes through
/// [`principal_shell_program`], which substitutes a shell with a known
/// suppression mode instead.
#[cfg(unix)]
fn secret_free_shell_args(shell: &str) -> Vec<String> {
    let name = std::path::Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell);
    match name {
        "zsh" => vec!["-f".to_string()],
        "bash" => vec!["--noprofile".to_string(), "--norc".to_string()],
        "fish" => vec!["--no-config".to_string()],
        _ => Vec::new(),
    }
}

/// Windows twin of [`secret_free_shell_args`]: `-NoProfile` keeps
/// PowerShell from running profile scripts that would repopulate the
/// cleared environment; `/d` skips cmd.exe's AutoRun registry commands.
/// Returns the complete startup argv for the shell, replacing the
/// profile-enabled interactive defaults.
#[cfg(windows)]
fn secret_free_shell_args(shell: &str) -> Vec<String> {
    let name = std::path::Path::new(shell)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    match name.as_str() {
        "powershell" | "pwsh" => vec!["-NoLogo".to_string(), "-NoProfile".to_string()],
        "cmd" => vec!["/d".to_string()],
        _ => Vec::new(),
    }
}

/// The (program, argv) actually spawned for an UNSANDBOXED
/// principal-owned shell. Suppressing profile startup is what makes the
/// cleared environment stick, so only shells with a KNOWN suppression
/// mode run as themselves; anything else — tcsh reads `~/.tcshrc` on
/// every start, and an unrecognized shell can't be audited here — is
/// replaced by bash in `--noprofile --norc` mode. Fail closed on
/// secrecy, not open on shell preference.
#[cfg(unix)]
fn principal_shell_program(shell: &str) -> (String, Vec<String>) {
    let name = std::path::Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell);
    match name {
        "zsh" | "bash" | "fish" => (shell.to_string(), secret_free_shell_args(shell)),
        _ => (
            "/bin/bash".to_string(),
            vec!["--noprofile".to_string(), "--norc".to_string()],
        ),
    }
}

/// Windows twin of [`principal_shell_program`].
/// [`crate::platform::interactive_pty_shell`] only ever supplies
/// powershell or cmd here — both with known suppression — but an
/// unexpected program still falls back to profile-less PowerShell
/// rather than running with profiles enabled.
#[cfg(windows)]
fn principal_shell_program(shell: &str) -> (String, Vec<String>) {
    let args = secret_free_shell_args(shell);
    if args.is_empty() {
        (
            "powershell.exe".to_string(),
            vec!["-NoLogo".to_string(), "-NoProfile".to_string()],
        )
    } else {
        (shell.to_string(), args)
    }
}

/// Minimal, secret-free environment for a shell whose spawning actor
/// must not see the daemon's process env (API keys, infrastructure
/// detail): the child env is cleared and rebuilt from this allowlist.
/// `home` is where shell history, tool caches, and dotfile writes land —
/// a sandboxed shell passes its first writable scope root (the real
/// `$HOME` is outside the sandbox), an unsandboxed principal shell
/// passes the real home.
#[cfg(unix)]
fn secret_free_shell_env(home: String, shell: &str) -> Vec<(String, String)> {
    let path = if cfg!(target_os = "macos") {
        "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    } else {
        "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    };
    let mut env = vec![
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("PATH".to_string(), path.to_string()),
        ("SHELL".to_string(), shell.to_string()),
        ("HOME".to_string(), home),
        (
            "LANG".to_string(),
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_string()),
        ),
    ];
    for key in ["USER", "LOGNAME"] {
        if let Ok(value) = std::env::var(key) {
            env.push((key.to_string(), value));
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(tmpdir) = std::env::var("TMPDIR") {
        // Unsandboxed principal shells keep the daemon's per-user temp
        // dir; a SCOPED shell's TMPDIR is overridden to its private
        // scratch in `scoped_shell_env` (the profile no longer allows
        // the shared temp trees).
        env.push(("TMPDIR".to_string(), tmpdir));
    }
    env
}

/// [`secret_free_shell_env`] for a scoped shell: `HOME` points at the
/// first writable root so shell history, tool caches, and dotfile writes
/// land inside the scope instead of erroring, and `TMPDIR` points at the
/// session-private `scratch` — the shell's whole temp world, since the
/// shared same-account `/tmp` trees are no longer granted.
#[cfg(unix)]
fn scoped_shell_env(
    scope: &crate::access::access_policy::FilesystemAccessPolicy,
    shell: &str,
    scratch: &std::path::Path,
) -> Vec<(String, String)> {
    let home = scope
        .write_roots
        .first()
        .or_else(|| scope.read_roots.first())
        .map(|root| root.display().to_string())
        .unwrap_or_else(|| "/tmp".to_string());
    let mut env = secret_free_shell_env(home, shell);
    env.retain(|(key, _)| key != "TMPDIR");
    env.push(("TMPDIR".to_string(), scratch.display().to_string()));
    env
}

/// Windows twin of [`secret_free_shell_env`]: minimal, secret-free
/// environment for a shell whose spawning actor must not see the daemon's
/// process env. `SystemRoot` and `PATHEXT` are load-bearing (process
/// startup and DLL/command resolution break without them); the profile
/// family (`USERPROFILE`, `APPDATA`, …) and temp point into `profile` so
/// PSReadLine history, tool caches, and temp files have somewhere to land.
#[cfg(windows)]
fn windows_secret_free_shell_env(profile: String) -> Vec<(String, String)> {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let mut env = vec![
        ("SystemRoot".to_string(), system_root.clone()),
        (
            "SystemDrive".to_string(),
            std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string()),
        ),
        (
            "PATH".to_string(),
            format!(
                "{sr}\\System32;{sr};{sr}\\System32\\WindowsPowerShell\\v1.0",
                sr = system_root
            ),
        ),
        (
            "PATHEXT".to_string(),
            std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.PS1".to_string()),
        ),
        ("USERPROFILE".to_string(), profile.clone()),
        (
            "APPDATA".to_string(),
            format!("{profile}\\AppData\\Roaming"),
        ),
        (
            "LOCALAPPDATA".to_string(),
            format!("{profile}\\AppData\\Local"),
        ),
        ("TEMP".to_string(), format!("{profile}\\Temp")),
        ("TMP".to_string(), format!("{profile}\\Temp")),
        ("TERM".to_string(), "xterm-256color".to_string()),
    ];
    for key in ["USERNAME", "COMPUTERNAME", "NUMBER_OF_PROCESSORS", "OS"] {
        if let Ok(value) = std::env::var(key) {
            env.push((key.to_string(), value));
        }
    }
    env
}

/// [`windows_secret_free_shell_env`] for a scoped shell: the profile
/// family points into the first writable root so writes land inside the
/// scope — the real profile is invisible to the restricted token anyway.
#[cfg(windows)]
fn windows_scoped_shell_env(
    scope: &crate::access::access_policy::FilesystemAccessPolicy,
) -> Vec<(String, String)> {
    let profile = scope
        .write_roots
        .first()
        .or_else(|| scope.read_roots.first())
        .map(|root| root.display().to_string())
        .unwrap_or_else(|| std::env::temp_dir().display().to_string());
    windows_secret_free_shell_env(profile)
}

/// Read-only system baseline a scoped shell needs to be a usable shell
/// (binaries, libraries, config) without exposing user data. `/home`,
/// `/root`, `/Users`, and `/proc` are deliberately absent — and so are
/// the same-account trees a whole-directory grant would expose:
///
/// - bare `/dev` would let the shell open OTHER same-account sessions'
///   PTYs under `/dev/pts` (reading one steals that session's
///   keystrokes), so only ownerless device nodes are listed; the
///   shell's own terminal rides its inherited descriptors plus
///   `/dev/tty`, which the kernel resolves to the caller's controlling
///   terminal and can never reach another session;
/// - bare `/run` would expose `/run/secrets` mounts and plain files
///   under `/run/user/<uid>`, so only the resolver backends
///   `/etc/resolv.conf` can point at are listed (the Landlock applier
///   skips paths that don't exist on this distro).
///
/// Landlock rules are additive-only — there is no way to allow a tree
/// minus a subtree, so the safe entries are enumerated. Nested PTY
/// allocation inside a scoped shell is deliberately unavailable.
#[cfg(target_os = "linux")]
fn scoped_shell_read_baseline() -> Vec<std::path::PathBuf> {
    [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib32",
        "/lib64",
        "/libx32",
        "/etc",
        "/opt",
        "/nix",
        "/run/systemd/resolve",
        "/run/resolvconf",
        "/run/NetworkManager",
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
    ]
    .iter()
    .map(std::path::PathBuf::from)
    .collect()
}

/// Writable (read-write) baseline for a scoped shell: the shell's own
/// terminal lane only. The shared same-account trees that used to be
/// here — `/dev/pts` (open other sessions' PTYs: inject output, consume
/// keystrokes), `/dev/shm` and `/tmp`/`/var/tmp` (read other
/// same-account processes' shared memory and temp files, the daemon's
/// own included) — are deliberately absent; temp space is a
/// session-private scratch directory the spawn creates and points
/// `TMPDIR` at (see [`PtySession::scoped_shell_command`]).
#[cfg(target_os = "linux")]
fn scoped_shell_write_baseline() -> Vec<std::path::PathBuf> {
    ["/dev/null", "/dev/tty"]
        .iter()
        .map(std::path::PathBuf::from)
        .collect()
}

/// Generate the Seatbelt (sandbox-exec) profile for a scoped shell on
/// macOS: deny-default, Apple's own dyld bootstrap rules, read-only system
/// paths, read access on the scope's roots, write access on the write
/// roots and the session-private `scratch` directory (which replaces the
/// shared `/tmp` trees and the daemon's `TMPDIR` — same-account temp
/// files, the daemon's own included, are not the scope's to read).
/// Network is allowed — the scope is a *filesystem* boundary, matching
/// Landlock semantics on Linux. Mach lookups stay open too (uid-guarded;
/// shells need libc services); the boundary this profile enforces is
/// file access. `/dev` stays broadly allowed for process bootstrap, but
/// PTY devices are denied last-match-wins: scoped shells run as the
/// daemon's Unix account, and an open on another session's
/// `/dev/ttysNNN` injects into or steals from that terminal — the
/// shell's own terminal rides its inherited descriptors plus
/// `/dev/tty`, which resolves to the controlling terminal only.
#[cfg(target_os = "macos")]
fn seatbelt_profile(
    scope: &crate::access::access_policy::FilesystemAccessPolicy,
    scratch: &std::path::Path,
) -> Result<String, String> {
    let mut read_paths: Vec<String> = Vec::new();
    for path in [
        "/usr",
        "/bin",
        "/sbin",
        "/opt",
        "/Library",
        "/System",
        "/private/etc",
        "/private/var/db/dyld",
        "/private/var/run",
        "/private/var/select",
        "/dev",
    ] {
        read_paths.push(crate::sandbox::seatbelt_path_literal(
            std::path::Path::new(path),
        )?);
    }
    let mut exec_paths = read_paths.clone();
    let mut write_paths: Vec<String> = vec![crate::sandbox::seatbelt_path_literal(
        std::path::Path::new("/dev"),
    )?];
    let scratch_canonical =
        std::fs::canonicalize(scratch).unwrap_or_else(|_| scratch.to_path_buf());
    let scratch_literal = crate::sandbox::seatbelt_path_literal(&scratch_canonical)?;
    read_paths.push(scratch_literal.clone());
    write_paths.push(scratch_literal);
    // Seatbelt matches the REAL path of a file: a rule on a symlinked root
    // (`/tmp/...`, `/var/...`, `/etc/...` on macOS) would never match, so
    // roots are canonicalized first. A root that doesn't resolve is kept
    // verbatim — it allows nothing until it exists, which is the honest
    // reading of a scope entry for a missing directory.
    let canonical = |root: &std::path::Path| -> std::path::PathBuf {
        std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
    };
    for root in scope.read_roots.iter().chain(scope.write_roots.iter()) {
        let literal = crate::sandbox::seatbelt_path_literal(&canonical(root))?;
        read_paths.push(literal.clone());
        // Repos carry their own executables (build outputs, scripts).
        exec_paths.push(literal);
    }
    for root in &scope.write_roots {
        write_paths.push(crate::sandbox::seatbelt_path_literal(&canonical(root))?);
    }

    let subpaths = |paths: &[String]| -> String {
        paths
            .iter()
            .map(|literal| format!("(subpath {literal})"))
            .collect::<Vec<_>>()
            .join(" ")
    };

    // dyld-support.sb ships with modern macOS and grants exactly the
    // cryptex/dyld-cache reads a process needs to start; without it every
    // exec dies in dyld. On systems that predate it the import line is
    // omitted and the /private/var/db/dyld baseline above suffices.
    let dyld_import =
        if std::path::Path::new("/System/Library/Sandbox/Profiles/dyld-support.sb").exists() {
            "(import \"dyld-support.sb\")\n"
        } else {
            ""
        };

    Ok(format!(
        "(version 1)\n\
         (deny default)\n\
         {dyld_import}\
         (allow process-fork)\n\
         (allow process-exec)\n\
         (allow signal (target same-sandbox))\n\
         (allow sysctl-read)\n\
         (allow network*)\n\
         (allow system-socket)\n\
         (allow mach-lookup)\n\
         (allow file-ioctl (subpath \"/dev\"))\n\
         (allow file-read-metadata)\n\
         (allow file-map-executable {exec})\n\
         (allow file-read* {read})\n\
         (allow file-write* {write})\n\
         (deny file-read* file-write* (regex #\"^/dev/ttys\"))\n\
         {sensitive}{credential}",
        exec = subpaths(&exec_paths),
        read = subpaths(&read_paths),
        write = subpaths(&write_paths),
        // Deny-default already excludes user secrets, but a scope rooted
        // at $HOME would cover ~/.ssh — this keeps secret directories
        // denied even then (appended last = wins over the root's allow).
        // Scoped principals also never read the daemon's credential files.
        sensitive = crate::sandbox::seatbelt_sensitive_deny_clause()?,
        credential = crate::sandbox::seatbelt_credential_deny_clause()?,
    ))
}

/// Fixed-capacity byte ring used for reconnect scrollback replay.
/// `VecDeque` so trimming the front is a pointer bump, not a memmove of
/// the whole retained window on every 4 KB read during bulk output.
struct Scrollback {
    buf: VecDeque<u8>,
    capacity: usize,
    /// Total bytes ever pushed — the monotonic cursor space for
    /// [`Scrollback::read_since`]. The oldest retained byte sits at
    /// `written - buf.len()`.
    written: u64,
}

impl Scrollback {
    fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(4096)),
            capacity,
            written: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.buf.extend(data.iter().copied());
        self.written += data.len() as u64;
        if self.buf.len() > self.capacity {
            let drop = self.buf.len() - self.capacity;
            self.buf.drain(..drop);
        }
    }

    /// Cursor-paged read for request/response consumers (the MCP terminal
    /// verbs): `cursor` is an offset in total-bytes-written space (`0` =
    /// from the oldest retained byte). Returns the bytes from the cursor —
    /// or from the ring start when the cursor has fallen off the 256 KiB
    /// window — the next cursor, and whether a gap was skipped (the
    /// polling analogue of [`OUTPUT_DROPPED_MARKER`]).
    fn read_since(&self, cursor: u64, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        let oldest = self.written - self.buf.len() as u64;
        let gap = cursor < oldest && cursor != 0;
        let start = cursor.clamp(oldest, self.written);
        let skip = (start - oldest) as usize;
        let take = self.buf.len().saturating_sub(skip).min(max_bytes);
        let bytes: Vec<u8> = self.buf.iter().skip(skip).take(take).copied().collect();
        (bytes, start + take as u64, gap)
    }

    fn snapshot(&self) -> Vec<u8> {
        let (front, back) = self.buf.as_slices();
        let mut out = Vec::with_capacity(self.buf.len());
        out.extend_from_slice(front);
        out.extend_from_slice(back);
        out
    }
}

/// Per-listener event queue state. Bounded by bytes; overflowing drops the
/// OLDEST output (never `Exited`) and owes the stream one
/// [`OUTPUT_DROPPED_MARKER`] at the gap position.
struct ListenerQueue {
    entries: VecDeque<TerminalEvent>,
    queued_bytes: usize,
    /// Oldest entries were dropped since the consumer last drained past
    /// this point; the next pop delivers the marker before post-gap data.
    gap_pending: bool,
    /// The owning session is gone; `recv` returns `None` once drained.
    detached: bool,
    /// Byte bound for `entries` (tests shrink it; production uses
    /// [`LISTENER_QUEUE_MAX_BYTES`]).
    max_queued_bytes: usize,
}

/// Shared half of one attached listener: the session side pushes under the
/// output-hub lock, the [`TerminalListener`] handle drains.
struct ListenerShared {
    queue: StdMutex<ListenerQueue>,
    notify: tokio::sync::Notify,
    /// Set when the `TerminalListener` handle drops; the fan-out prunes.
    closed: AtomicBool,
}

impl ListenerShared {
    fn new(max_queued_bytes: usize) -> Self {
        Self {
            queue: StdMutex::new(ListenerQueue {
                entries: VecDeque::new(),
                queued_bytes: 0,
                gap_pending: false,
                detached: false,
                max_queued_bytes,
            }),
            notify: tokio::sync::Notify::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn push_event(&self, event: TerminalEvent) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            match event {
                TerminalEvent::Output(bytes) => {
                    if bytes.is_empty() {
                        return;
                    }
                    q.queued_bytes += bytes.len();
                    // Entry merge cap: never more than half the queue
                    // bound, so overflow always has an oldest entry
                    // distinct from the newest one to drop.
                    let merge_cap = LISTENER_MERGE_ENTRY_CAP.min(q.max_queued_bytes / 2);
                    let merged = match q.entries.back_mut() {
                        Some(TerminalEvent::Output(tail))
                            if tail.len() + bytes.len() <= merge_cap =>
                        {
                            tail.extend_from_slice(&bytes);
                            true
                        }
                        _ => false,
                    };
                    if !merged {
                        q.entries.push_back(TerminalEvent::Output(bytes));
                    }
                    // Enforce the byte bound by dropping the oldest output.
                    // Never drop the entry just pushed (`len() > 1`) and
                    // never drop an `Exited`.
                    while q.queued_bytes > q.max_queued_bytes && q.entries.len() > 1 {
                        let drop_len = match q.entries.front() {
                            Some(TerminalEvent::Output(front)) => front.len(),
                            _ => break,
                        };
                        q.entries.pop_front();
                        q.queued_bytes -= drop_len;
                        q.gap_pending = true;
                    }
                }
                TerminalEvent::Exited { .. } => {
                    q.entries.push_back(event);
                }
            }
        }
        self.notify.notify_one();
    }

    fn mark_detached(&self) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.detached = true;
        }
        self.notify.notify_one();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

/// What `recv` should do next, decided under the queue lock.
enum RecvStep {
    Deliver(TerminalEvent),
    /// Output is queued but small and fresh — linger one coalescing
    /// window so trailing fragments merge into the same event.
    Linger,
    /// Nothing queued — park on the notify.
    Wait,
    Done,
}

/// Receiving half of one attachment, returned by [`PtySession::attach`].
/// Dropping it detaches: the session's fan-out prunes the queue on its
/// next event.
pub struct TerminalListener {
    shared: Arc<ListenerShared>,
}

impl Drop for TerminalListener {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
    }
}

impl TerminalListener {
    /// Next event for this listener, coalesced: bursts of PTY fragments
    /// merge into one `Output` (bounded by [`LISTENER_MERGE_ENTRY_CAP`]),
    /// waiting at most [`OUTPUT_COALESCE_WINDOW`] beyond first
    /// availability. Returns `None` once the session is gone and the
    /// queue is drained.
    pub async fn recv(&mut self) -> Option<TerminalEvent> {
        self.recv_with_window(OUTPUT_COALESCE_WINDOW).await
    }

    async fn recv_with_window(&mut self, window: Duration) -> Option<TerminalEvent> {
        let mut lingered = false;
        loop {
            let notified = self.shared.notify.notified();
            let step = {
                let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.gap_pending && !q.entries.is_empty() {
                    // The marker is delivered at the gap position — before
                    // the oldest retained post-gap entry. Not coalesced
                    // with real output so it always stands alone.
                    q.gap_pending = false;
                    RecvStep::Deliver(TerminalEvent::Output(OUTPUT_DROPPED_MARKER.to_vec()))
                } else if q.entries.is_empty() {
                    if q.detached {
                        RecvStep::Done
                    } else {
                        RecvStep::Wait
                    }
                } else {
                    let deliver_now = lingered
                        || window.is_zero()
                        || q.queued_bytes >= OUTPUT_COALESCE_SKIP_BYTES
                        || matches!(q.entries.front(), Some(TerminalEvent::Exited { .. }));
                    if deliver_now {
                        match q.entries.pop_front() {
                            Some(TerminalEvent::Output(bytes)) => {
                                q.queued_bytes -= bytes.len();
                                RecvStep::Deliver(TerminalEvent::Output(bytes))
                            }
                            Some(event @ TerminalEvent::Exited { .. }) => RecvStep::Deliver(event),
                            None => RecvStep::Wait,
                        }
                    } else {
                        RecvStep::Linger
                    }
                }
            };
            match step {
                RecvStep::Deliver(event) => return Some(event),
                RecvStep::Done => return None,
                RecvStep::Linger => {
                    tokio::time::sleep(window).await;
                    lingered = true;
                }
                RecvStep::Wait => notified.await,
            }
        }
    }
}

/// Scrollback and the attached listeners under ONE lock: the reader's
/// push+fan-out and attach's snapshot+register are each atomic with
/// respect to the other, so an attaching client can neither lose a chunk
/// (pushed after its snapshot, broadcast before it registered) nor see
/// one twice (pushed before its snapshot, broadcast after it registered).
struct OutputHub {
    scrollback: Scrollback,
    listeners: Vec<Arc<ListenerShared>>,
}

impl OutputHub {
    fn new(scrollback_capacity: usize) -> Self {
        Self {
            scrollback: Scrollback::new(scrollback_capacity),
            listeners: Vec::new(),
        }
    }

    fn fan_out(&mut self, chunk: &[u8]) {
        self.scrollback.push(chunk);
        self.listeners.retain(|listener| !listener.is_closed());
        for listener in &self.listeners {
            listener.push_event(TerminalEvent::Output(chunk.to_vec()));
        }
    }

    fn fan_out_exit(&mut self, status: i32) {
        self.listeners.retain(|listener| !listener.is_closed());
        for listener in &self.listeners {
            listener.push_event(TerminalEvent::Exited { status });
        }
    }

    /// Cursor-paged passthrough for polling readers — same lock as
    /// `attach`, so a read is atomic with respect to the reader thread's
    /// push+fan-out.
    fn read_since(&self, cursor: u64, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        self.scrollback.read_since(cursor, max_bytes)
    }

    fn attach(&mut self, max_queued_bytes: usize) -> TerminalListener {
        let shared = Arc::new(ListenerShared::new(max_queued_bytes));
        let snapshot = self.scrollback.snapshot();
        if !snapshot.is_empty() {
            shared.push_event(TerminalEvent::Output(snapshot));
        }
        self.listeners.push(shared.clone());
        TerminalListener { shared }
    }

    fn detach_all(&self) {
        for listener in &self.listeners {
            listener.mark_detached();
        }
    }
}

/// A single live PTY-backed shell session. Callers share it via `Arc`;
/// the blocking reader and child-exit waiter keep only `Weak` references so
/// neither can pin a killed ConPTY whose output pipe remains open until the
/// master drops.
pub struct PtySession {
    /// Identity of this exact PTY incarnation, never reused on replacement.
    pub instance_id: String,
    master: StdMutex<Box<dyn MasterPty + Send>>,
    /// Sends PTY input (stdin) bytes to this session's dedicated writer
    /// thread. portable_pty's writer fd is blocking: a child that stops
    /// draining its stdin (a large paste, a canonical-mode line past the tty
    /// limit, a raw-mode TUI) makes `write_all` block indefinitely. Doing that
    /// write inline on the async runtime once stalled a tokio worker mid-write
    /// and orphaned the runtime's IO/time driver, freezing the whole daemon.
    /// So the blocking write lives on a dedicated thread (symmetric with
    /// `reader_loop`); callers only enqueue, and a stalled child applies
    /// backpressure against this bounded channel instead of the runtime.
    writer_tx: mpsc::SyncSender<Vec<u8>>,
    child_killer: StdMutex<Box<dyn portable_pty::ChildKiller + Send + Sync>>,
    output: StdMutex<OutputHub>,
    alive: StdMutex<bool>,
    /// The exit status, retained after death so polling readers (which
    /// were not attached when the `Exited` event fanned out) can still
    /// learn why the shell died.
    exit_status: StdMutex<Option<i32>>,
    /// Windows: the refcounted RESTRICTED ACE grants for this session's
    /// scope roots. Held for the session's lifetime so overlapping scoped
    /// shells never lose a shared grant early; dropped (and the ACEs
    /// removed at refcount zero) when the session goes away.
    #[cfg(windows)]
    #[allow(dead_code)]
    scope_grants: Option<crate::win_sandbox::AceGuard>,
    /// The IAM principal id this session belongs to; `None` is the
    /// owner/root lane. Fixed at spawn.
    owner: Option<String>,
    /// Shared sessions are visible to (and, with terminal.write, usable
    /// by) principals other than the owner. Toggled by the owner or root.
    shared: std::sync::atomic::AtomicBool,
    /// The filesystem scope this shell was spawned under (`None` =
    /// unscoped). The OS sandbox is fixed at spawn and cannot be
    /// retrofitted, so accessors compare this against the owning
    /// principal's CURRENT scope to refuse sessions whose sandbox no
    /// longer expresses the grant.
    spawn_scope: Option<crate::access::access_policy::FilesystemAccessPolicy>,
    /// Session-private temp directory of a scoped Unix shell (its
    /// `TMPDIR`, replacing the shared same-account `/tmp` trees).
    /// Removed on Drop.
    scoped_scratch: Option<std::path::PathBuf>,
    /// The command-log transcript of this incarnation (`None` when the
    /// registry has no command-log root or the file could not be made).
    transcript: Option<crate::command_log::TerminalTranscript>,
}

impl PtySession {
    /// Spawn a new shell under a fresh PTY. The shell defaults to
    /// `$SHELL`, falling back to `/bin/bash`. When `scope` is set the
    /// child is wrapped in an OS sandbox confined to the scope's roots —
    /// see [`ShellSpawnPolicy`]. Independently of the scope, a
    /// principal-owned spawn (`owner` set — every non-root actor) never
    /// inherits the daemon's process environment: the daemon env holds
    /// provider API keys, so the child env is cleared and rebuilt
    /// secret-free and the shell starts profile-less (a login shell's rc
    /// files would repopulate the environment before the principal ever
    /// types — and a shell with no known suppression mode is substituted
    /// by profile-less bash, see [`principal_shell_program`]); only
    /// root-lane shells (the owner's own surfaces) inherit and get the
    /// login-style startup.
    #[cfg(test)]
    fn spawn(
        cols: u16,
        rows: u16,
        cwd: Option<std::path::PathBuf>,
        owner: Option<String>,
        shared: bool,
        scope: Option<&crate::access::access_policy::FilesystemAccessPolicy>,
    ) -> Result<Arc<Self>, String> {
        Self::spawn_with_log(cols, rows, cwd, owner, shared, scope, None)
    }

    /// [`Self::spawn`], recording a command-log transcript when `log`
    /// names a command-log root and the terminal id. The transcript is
    /// created before the reader thread starts, so it sees all output.
    fn spawn_with_log(
        cols: u16,
        rows: u16,
        cwd: Option<std::path::PathBuf>,
        owner: Option<String>,
        shared: bool,
        scope: Option<&crate::access::access_policy::FilesystemAccessPolicy>,
        log: Option<(&std::path::Path, &str)>,
    ) -> Result<Arc<Self>, String> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty: {e}"))?;

        // Platform shell: `$SHELL -l` (login env) on Unix — unchanged;
        // `powershell.exe -NoLogo` on Windows with a `cmd.exe` fallback. The
        // builder is consumed by `spawn_command`, so build a fresh one per
        // spawn attempt.
        let (shell, shell_args) = crate::platform::interactive_pty_shell();
        // Windows scoped shells: acquire the scope-root grants BEFORE the
        // shell starts (its first directory access must already pass) and
        // keep them alive with the session.
        #[cfg(windows)]
        let scope_grants = match scope {
            Some(scope) => Some(
                crate::win_sandbox::AceGuard::stamp(&scope.read_roots, &scope.write_roots)
                    .map_err(|e| format!("stamp scope grants: {e}"))?,
            ),
            None => None,
        };
        let mut scoped_scratch: Option<std::path::PathBuf> = None;
        // Any failure between scratch creation and session construction
        // must remove the scratch dir — after construction, Drop owns it.
        let cleanup_scratch = |scratch: &Option<std::path::PathBuf>| {
            if let Some(scratch) = scratch {
                let _ = std::fs::remove_dir_all(scratch);
            }
        };
        let child = if let Some(scope) = scope {
            let (cmd, scratch) = Self::scoped_shell_command(scope, cwd.as_deref())?;
            scoped_scratch = scratch;
            match pair.slave.spawn_command(cmd) {
                Ok(child) => child,
                Err(e) => {
                    cleanup_scratch(&scoped_scratch);
                    return Err(format!("spawn scoped shell: {e}"));
                }
            }
        } else {
            let build_cmd = |program: &str, args: &[String]| {
                // For a principal-owned spawn the PROGRAM is part of the
                // secrecy decision, not just the argv: profile-less
                // startup is what makes the env clearing below stick (a
                // login shell's rc files run before the principal ever
                // types and would repopulate the environment), and a
                // shell without a known suppression mode is substituted
                // rather than trusted — see `principal_shell_program`.
                let (program, args) = if owner.is_some() {
                    principal_shell_program(program)
                } else {
                    (program.to_string(), args.to_vec())
                };
                let mut cmd = PtyCommandBuilder::new(&program);
                cmd.args(&args);
                if let Some(ref dir) = cwd {
                    cmd.cwd(dir);
                }
                if owner.is_some() {
                    // A principal-owned shell never inherits the daemon's
                    // process environment, even without a filesystem
                    // scope (scope-less grants, supervised sessions): the
                    // daemon env holds provider API keys, and a scoped
                    // principal reading them through `env` would cross
                    // the runtime/controller key boundary. Secrecy and
                    // filesystem confinement are separate axes — this
                    // shell keeps the real home, it is only secret-free.
                    // Root-lane shells (the owner's own terminal tabs)
                    // inherit as before.
                    cmd.env_clear();
                    #[cfg(unix)]
                    let curated = secret_free_shell_env(
                        std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()),
                        &program,
                    );
                    #[cfg(windows)]
                    let curated = windows_secret_free_shell_env(
                        std::env::var("USERPROFILE")
                            .unwrap_or_else(|_| std::env::temp_dir().display().to_string()),
                    );
                    for (key, value) in curated {
                        cmd.env(key, value);
                    }
                } else {
                    // Seed TERM so xterm.js gets colors and cursor sequences.
                    cmd.env("TERM", "xterm-256color");
                }
                // Unit-test builds point the spawned shell's HOME at a
                // per-process scratch: interactive shells write history
                // (~/.zsh_history, ~/.bash_history) on exit, and terminal
                // tests must never mutate the account's real home
                // (tests-are-hermetic; the listener.rs cfg-gate shape).
                // Production spawns keep the user's real HOME — terminal
                // tabs are the user's own shells, history included.
                if cfg!(test) {
                    let scratch = std::env::temp_dir()
                        .join(format!("intendant-test-shell-home-{}", std::process::id()));
                    let _ = std::fs::create_dir_all(&scratch);
                    cmd.env("HOME", &scratch);
                }
                cmd
            };
            match pair.slave.spawn_command(build_cmd(&shell, &shell_args)) {
                Ok(child) => child,
                Err(primary_err) => match crate::platform::interactive_pty_shell_fallback() {
                    Some((fb_shell, fb_args)) => pair
                        .slave
                        .spawn_command(build_cmd(&fb_shell, &fb_args))
                        .map_err(|fb_err| {
                            format!(
                                "spawn {shell} ({primary_err}) and fallback {fb_shell} ({fb_err})"
                            )
                        })?,
                    None => return Err(format!("spawn {shell}: {primary_err}")),
                },
            }
        };

        let child_killer = child.clone_killer();
        let reader = pair.master.try_clone_reader().map_err(|e| {
            cleanup_scratch(&scoped_scratch);
            format!("clone reader: {e}")
        })?;
        let mut writer = pair.master.take_writer().map_err(|e| {
            cleanup_scratch(&scoped_scratch);
            format!("take writer: {e}")
        })?;
        // portable_pty's writer is blocking, exactly like its reader. Drain it
        // on a dedicated thread (mirroring `reader_loop` / `wait_for_child`
        // below) so a child that stalls its stdin can never block the async
        // caller or a tokio runtime worker. The thread ends when the last
        // sender (the session's `writer_tx`) drops or the child goes away.
        let (writer_tx, writer_rx) = mpsc::sync_channel::<Vec<u8>>(PTY_WRITE_QUEUE);
        std::thread::spawn(move || {
            while let Ok(chunk) = writer_rx.recv() {
                if writer.write_all(&chunk).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        });

        let instance_id = uuid::Uuid::new_v4().simple().to_string();
        let transcript = log.and_then(|(root, terminal_id)| {
            crate::command_log::TerminalTranscript::create(
                root,
                &crate::command_log::TranscriptOpen {
                    terminal_id,
                    instance_id: &instance_id,
                    owner: owner.as_deref(),
                    shared,
                    scoped: scope.is_some(),
                    cwd: cwd.as_deref(),
                    cols,
                    rows,
                },
            )
        });
        let session = Arc::new(Self {
            instance_id,
            master: StdMutex::new(pair.master),
            writer_tx,
            child_killer: StdMutex::new(child_killer),
            output: StdMutex::new(OutputHub::new(SCROLLBACK_LIMIT)),
            alive: StdMutex::new(true),
            exit_status: StdMutex::new(None),
            #[cfg(windows)]
            scope_grants,
            owner,
            shared: std::sync::atomic::AtomicBool::new(shared),
            spawn_scope: scope.cloned(),
            scoped_scratch,
            transcript,
        });

        // portable_pty's reader and child wait are both blocking. On Windows,
        // ConPTY can retain the output pipe after an orderly shell exit while
        // this session still owns the master handle, so waiting for EOF before
        // waiting for the child loses the exit forever. Monitor the child on a
        // separate thread there; both threads are weak owners, so Drop can
        // still kill the child and release the master. Unix keeps the original
        // drain-before-exit ordering, where PTY EOF is reliable and guarantees
        // all final output precedes Exited.
        #[cfg(windows)]
        {
            let reader_session = Arc::downgrade(&session);
            std::thread::spawn(move || {
                Self::reader_loop(&reader_session, reader);
            });
            let exit_session = Arc::downgrade(&session);
            std::thread::spawn(move || {
                Self::wait_for_child(exit_session, child);
            });
        }
        #[cfg(not(windows))]
        {
            let session_clone = Arc::downgrade(&session);
            std::thread::spawn(move || {
                Self::reader_loop(&session_clone, reader);
                Self::wait_for_child(session_clone, child);
            });
        }

        Ok(session)
    }

    /// Build the PTY command for a filesystem-scoped shell. The child env
    /// is cleared and rebuilt (`scoped_shell_env`) — the daemon's env
    /// holds API keys a scoped principal must never see — and the shell
    /// runs rc-less inside an OS sandbox:
    ///
    /// - **Linux**: re-exec this binary as `--scoped-shell-exec <shell>
    ///   <args…>`; the wrapper applies a Landlock ruleset from
    ///   [`SCOPED_SHELL_POLICY_ENV`] (fail-closed when the kernel lacks
    ///   Landlock) and then execs the shell.
    /// - **macOS**: `sandbox-exec -p <generated Seatbelt profile>`.
    /// - **Windows**: re-exec as `--scoped-shell-exec` under a fully
    ///   restricted token, with scope-root ACEs stamped daemon-side
    ///   (win_sandbox.rs).
    ///
    /// The returned tuple's second element is the session-private
    /// scratch directory (the shell's whole temp world on Unix — see
    /// the baselines above); the caller owns its lifetime and removes
    /// it when the session drops.
    fn scoped_shell_command(
        scope: &crate::access::access_policy::FilesystemAccessPolicy,
        project_root: Option<&std::path::Path>,
    ) -> Result<(PtyCommandBuilder, Option<std::path::PathBuf>), String> {
        #[cfg(windows)]
        {
            // Windows twin of the Linux wrapper: re-exec this binary as
            // `--scoped-shell-exec`, which runs the shell under a fully
            // restricted token (win_sandbox.rs). The scope-root ACEs are
            // stamped daemon-side and held by the PtySession; system
            // access comes from the Users restricting SID, not a path
            // baseline like Linux.
            let exe =
                std::env::current_exe().map_err(|e| format!("resolve current executable: {e}"))?;
            let (shell, _) = crate::platform::interactive_pty_shell();
            // -NoProfile: the real profile is invisible to the restricted
            // token; loading it would only spray errors.
            let shell_args = vec!["-NoLogo".to_string(), "-NoProfile".to_string()];
            let cwd = scoped_shell_cwd(
                scope,
                project_root.unwrap_or_else(|| std::path::Path::new("C:\\")),
            );
            // Pre-create the in-scope profile skeleton (Temp, AppData)
            // while we are still unrestricted, so the shell's history and
            // temp writes have somewhere to land.
            if let Some(root) = scope.write_roots.first() {
                for sub in ["Temp", "AppData\\Roaming", "AppData\\Local"] {
                    let _ = std::fs::create_dir_all(root.join(sub));
                }
            }
            let mut cmd = PtyCommandBuilder::new(exe);
            let mut args = vec!["--scoped-shell-exec".to_string(), shell.clone()];
            args.extend(shell_args);
            cmd.args(&args);
            cmd.env_clear();
            for (key, value) in windows_scoped_shell_env(scope) {
                cmd.env(key, value);
            }
            cmd.cwd(cwd);
            // Windows temp already lands inside the scope (the profile
            // family points there) — no shared-tree scratch to manage.
            return Ok((cmd, None));
        }
        #[cfg(unix)]
        {
            let (shell, _) = crate::platform::interactive_pty_shell();
            let shell_args = secret_free_shell_args(&shell);
            let cwd = scoped_shell_cwd(
                scope,
                project_root.unwrap_or_else(|| std::path::Path::new("/")),
            );

            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let scratch = {
                // Session-private temp: the shared `/tmp` trees hold
                // same-account files (other sessions', the daemon's own)
                // that are not the scope's to read, so each scoped shell
                // gets a fresh 0700 directory as its whole temp world —
                // granted below, pointed at by `TMPDIR`, and removed when
                // the session drops.
                let scratch = std::env::temp_dir().join(format!(
                    "intendant-scoped-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                std::fs::create_dir_all(&scratch)
                    .map_err(|e| format!("create scoped scratch dir: {e}"))?;
                let mut perms = std::fs::metadata(&scratch)
                    .map_err(|e| format!("stat scoped scratch dir: {e}"))?
                    .permissions();
                std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o700);
                std::fs::set_permissions(&scratch, perms)
                    .map_err(|e| format!("restrict scoped scratch dir: {e}"))?;
                scratch
            };

            #[cfg(target_os = "macos")]
            let (program, args, policy_env) = {
                let profile = seatbelt_profile(scope, &scratch)?;
                let mut args = vec!["-p".to_string(), profile, shell.clone()];
                args.extend(shell_args);
                ("/usr/bin/sandbox-exec".to_string(), args, None::<String>)
            };

            #[cfg(target_os = "linux")]
            let (program, args, policy_env) = {
                let exe = std::env::current_exe()
                    .map_err(|e| format!("resolve current executable: {e}"))?;
                let mut read = scoped_shell_read_baseline();
                read.extend(scope.read_roots.iter().cloned());
                read.extend(scope.write_roots.iter().cloned());
                read.push(scratch.clone());
                let mut write = scoped_shell_write_baseline();
                write.extend(scope.write_roots.iter().cloned());
                write.push(scratch.clone());
                let policy = serde_json::to_string(&ScopedShellPolicy { read, write })
                    .map_err(|e| format!("encode scoped shell policy: {e}"))?;
                let mut args = vec!["--scoped-shell-exec".to_string(), shell.clone()];
                args.extend(shell_args);
                (exe.to_string_lossy().into_owned(), args, Some(policy))
            };

            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                return Err(format!(
                    "scoped shells are not supported on this platform ({}) yet",
                    std::env::consts::OS
                ));
            }

            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                let mut cmd = PtyCommandBuilder::new(program);
                cmd.args(&args);
                cmd.env_clear();
                for (key, value) in scoped_shell_env(scope, &shell, &scratch) {
                    cmd.env(key, value);
                }
                if let Some(policy) = policy_env {
                    cmd.env(SCOPED_SHELL_POLICY_ENV, policy);
                }
                cmd.cwd(cwd);
                Ok((cmd, Some(scratch)))
            }
        }
    }

    fn reader_loop(session: &Weak<Self>, mut reader: Box<dyn Read + Send>) {
        // 64 KiB reads: bulk shell output at 4 KiB paid 16× the syscalls,
        // and the per-read Vec was pure overhead — `fan_out` copies into
        // each listener's queue itself.
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let Some(session) = session.upgrade() else {
                        break;
                    };
                    let chunk = &buf[..n];
                    // Answer ConPTY's startup cursor-position query so the shell
                    // doesn't block waiting for it (Windows only; no-op on Unix
                    // where the slice is never present).
                    #[cfg(windows)]
                    if chunk
                        .windows(DSR_CPR_QUERY.len())
                        .any(|w| w == DSR_CPR_QUERY)
                    {
                        let _ = session.writer_tx.try_send(DSR_CPR_REPLY.to_vec());
                    }
                    // Scrollback push + listener fan-out under the ONE
                    // output-hub lock, atomic against `attach`'s
                    // snapshot+register (see [`OutputHub`]).
                    let mut hub = session.output.lock().unwrap_or_else(|e| e.into_inner());
                    hub.fan_out(chunk);
                    drop(hub);
                    if let Some(transcript) = &session.transcript {
                        transcript.output(chunk);
                    }
                }
                Err(_) => break,
            }
        }
    }

    /// Wait for the shell process independently of ConPTY output EOF and
    /// notify listeners exactly once when it exits.
    fn wait_for_child(session: Weak<Self>, mut child: Box<dyn portable_pty::Child + Send + Sync>) {
        let status = match child.wait() {
            Ok(s) => s.exit_code() as i32,
            Err(_) => -1,
        };
        if let Some(session) = session.upgrade() {
            session.mark_exited(status);
        }
    }

    /// Write bytes to the PTY stdin on the daemon's own behalf (the
    /// close-time EOF). Silently drops if the writer has been closed
    /// (shell already exited). Caller input goes through
    /// [`Self::write_input_as`], which attributes it in the command log.
    pub fn write_input(&self, data: &[u8]) {
        self.write_input_by(data, "daemon", "daemon");
    }

    /// Write a caller's bytes to the PTY stdin, recording them in the
    /// command log as `actor`'s input through the `via` surface.
    pub fn write_input_as(&self, data: &[u8], actor: &TerminalActor, via: &str) {
        let by = actor.owner_tag();
        self.write_input_by(data, by.as_deref().unwrap_or("root"), via);
    }

    fn write_input_by(&self, data: &[u8], by: &str, via: &str) {
        if let Some(transcript) = &self.transcript {
            transcript.input(data, by, via, self.reading_secret_input());
        }
        // Hand the bytes to the writer thread; never block the caller on the
        // PTY. A full queue means the child has stopped draining its stdin —
        // the one case where the write could not land anyway — so dropping is
        // the safe outcome. A disconnected channel means the shell already
        // exited; drop silently.
        match self.writer_tx.try_send(data.to_vec()) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                eprintln!(
                    "[terminal] dropped {} bytes of PTY input: shell is not draining its stdin",
                    data.len()
                );
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {}
        }
    }

    /// Whether the shell is reading input with echo off in canonical mode
    /// — a password prompt (sudo, ssh/gpg passphrases, `read -s`). Raw-mode
    /// programs (editors, pagers) also turn echo off but leave canonical
    /// mode, so their keystrokes stay recorded.
    #[cfg(unix)]
    fn reading_secret_input(&self) -> bool {
        use nix::sys::termios::LocalFlags;
        let Ok(master) = self.master.lock() else {
            return false;
        };
        master.get_termios().is_some_and(|termios| {
            !termios.local_flags.contains(LocalFlags::ECHO)
                && termios.local_flags.contains(LocalFlags::ICANON)
        })
    }

    /// ConPTY exposes no echo state: Windows input is recorded verbatim.
    #[cfg(not(unix))]
    fn reading_secret_input(&self) -> bool {
        false
    }

    /// Record that `actor` closed this shell (the registry's close paths).
    pub fn record_close(&self, actor: &TerminalActor) {
        if let Some(transcript) = &self.transcript {
            transcript.closed(actor.owner_tag().as_deref().unwrap_or("root"));
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Ok(master) = self.master.lock() {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }

    /// Attach a new listener. The scrollback snapshot is seeded into the
    /// listener's queue and the listener registered in ONE critical
    /// section on the output hub, so a chunk racing in from the reader
    /// thread is either in the snapshot or delivered live — never both,
    /// never neither. The snapshot replays before any live bytes.
    pub fn attach(&self) -> TerminalListener {
        let mut hub = self.output.lock().unwrap_or_else(|e| e.into_inner());
        hub.attach(LISTENER_QUEUE_MAX_BYTES)
    }

    pub fn is_alive(&self) -> bool {
        self.alive.lock().map(|g| *g).unwrap_or(false)
    }

    fn terminate(&self) {
        let mut killer = self
            .child_killer
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _ = killer.kill();
        drop(killer);
        // ConPTY may retain its output pipe until the master handle is
        // dropped, so its reader is not a reliable exit notifier after a
        // forced kill. Publish the forced exit here; the reader's later
        // observation is deduplicated by `mark_exited`.
        self.mark_exited(-1);
    }

    fn mark_exited(&self, status: i32) {
        let transitioned = if let Ok(mut alive) = self.alive.lock() {
            let transitioned = *alive;
            *alive = false;
            transitioned
        } else {
            false
        };
        if transitioned {
            if let Ok(mut retained) = self.exit_status.lock() {
                *retained = Some(status);
            }
            if let Some(transcript) = &self.transcript {
                transcript.exit(status);
            }
            let mut hub = self.output.lock().unwrap_or_else(|e| e.into_inner());
            hub.fan_out_exit(status);
        }
    }

    /// The retained exit status (`None` while alive or if never observed).
    pub fn exit_status(&self) -> Option<i32> {
        self.exit_status.lock().ok().and_then(|guard| *guard)
    }

    /// Cursor-paged scrollback read for request/response consumers; see
    /// [`Scrollback::read_since`] for cursor semantics. Shares `attach`'s
    /// critical section, so it can neither lose nor duplicate a chunk
    /// racing in from the reader thread.
    pub fn read_since(&self, cursor: u64, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        let hub = self.output.lock().unwrap_or_else(|e| e.into_inner());
        hub.read_since(cursor, max_bytes)
    }

    /// Current PTY geometry, when the master can report it.
    pub fn size(&self) -> Option<(u16, u16)> {
        self.master
            .lock()
            .ok()
            .and_then(|master| master.get_size().ok())
            .map(|size| (size.cols, size.rows))
    }

    pub fn shared(&self) -> bool {
        self.shared.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The owning principal id (`None` = owner/root lane), for acks and
    /// UI badges.
    #[allow(dead_code)]
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// The filesystem scope this shell was spawned under (`None` =
    /// unscoped). The OS sandbox is fixed at spawn: when the owning
    /// principal's grant scope has since changed, accessors refuse the
    /// session as stale — close and reopen gets a shell under the
    /// current scope.
    pub fn spawn_scope(&self) -> Option<&crate::access::access_policy::FilesystemAccessPolicy> {
        self.spawn_scope.as_ref()
    }

    /// Whether `actor` may see (attach to / act on) this session: root
    /// sees everything, owners see their own, everyone sees shared
    /// sessions.
    pub fn visible_to(&self, actor: &TerminalActor) -> bool {
        match actor {
            TerminalActor::Root => true,
            TerminalActor::Principal(id) => {
                self.shared() || self.owner.as_deref() == Some(id.as_str())
            }
            TerminalActor::Peer { id, scope } => {
                if self.owner.as_ref() == Some(id) {
                    self.spawn_scope() == scope.as_ref()
                } else {
                    self.shared()
                }
            }
        }
    }

    /// Whether `actor` may change this session's sharing: root or the
    /// owner. (Root-lane sessions have no owner id, so only root
    /// qualifies.)
    pub fn managed_by(&self, actor: &TerminalActor) -> bool {
        match actor {
            TerminalActor::Root => true,
            TerminalActor::Principal(id) => self.owner.as_deref() == Some(id.as_str()),
            TerminalActor::Peer { id, scope } => {
                self.owner.as_ref() == Some(id) && self.spawn_scope() == scope.as_ref()
            }
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // The reader is deliberately weak: the last registry/listener
        // owner dropping must stop the child and close the master PTY,
        // which in turn releases a blocked ConPTY read.
        self.terminate();
        // Wake every parked listener so `recv` drains what's queued and
        // returns `None` — the same end-of-stream the old dropped-sender
        // channels signalled.
        if let Ok(hub) = self.output.lock() {
            hub.detach_all();
        }
        // The scoped shell's session-private temp world dies with the
        // session (best-effort — a leftover is inert 0700 scratch).
        if let Some(scratch) = self.scoped_scratch.take() {
            let _ = std::fs::remove_dir_all(scratch);
        }
    }
}

/// One registry slot: a live session, or a reservation for a spawn in
/// flight. The `Opening` placeholder is inserted under the write lock and
/// the PTY spawn then runs with NO lock held, so one slow shell spawn no
/// longer serializes every other terminal open/attach/close across all
/// sessions. Concurrent opens of the same key wait on the reservation
/// instead of double-spawning; reads (`get_visible`, `close_visible`,
/// `set_shared`) treat a reservation as absent — the session does not
/// exist yet, so a read racing the open is simply ordered before it.
enum SessionSlot {
    Live(Arc<PtySession>),
    Opening(Arc<OpeningSlot>),
}

/// A spawn reservation. Waiters subscribe to `done` and re-inspect the
/// registry once it settles; the opener flips it to `true` only AFTER
/// publishing the spawn's outcome to the map. If the opener's task is
/// cancelled between reserving and publishing, the `watch::Sender` drops
/// with the flag still `false` — waiters observe the closed channel,
/// heal the registry (restore `prev` / remove the reservation), and
/// retry, so a reservation can never wedge its key. The wait is bounded
/// by the spawn attempt itself, exactly as callers previously blocked on
/// the write lock for the spawn's duration.
struct OpeningSlot {
    done: watch::Receiver<bool>,
    /// The dead session being replaced, restored if the spawn fails or
    /// is abandoned — a failed replacement must leave the registry as
    /// the spawn-under-lock code did (dead session still present).
    prev: Option<Arc<PtySession>>,
}

/// Owns a newly spawned shell until the registry publishes it. Dropping an
/// opener task while it waits to re-acquire the registry lock must terminate
/// the shell rather than leave the reader thread as its only owner.
struct UnpublishedPtyGuard {
    session: Option<Arc<PtySession>>,
}

impl UnpublishedPtyGuard {
    fn new(session: Arc<PtySession>) -> Self {
        Self {
            session: Some(session),
        }
    }

    fn disarm(&mut self) {
        self.session = None;
    }
}

impl Drop for UnpublishedPtyGuard {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.terminate();
        }
    }
}

/// Whether `entry` is this exact reservation (and not a later slot that
/// replaced it while the opener was unlocked).
fn slot_is_current(entry: Option<&SessionSlot>, slot: &Arc<OpeningSlot>) -> bool {
    matches!(entry, Some(SessionSlot::Opening(current)) if Arc::ptr_eq(current, slot))
}

/// One row of [`TerminalRegistry::list_visible`] — the fields a polling
/// consumer needs to pick a session and start a cursor read.
#[derive(Debug, Clone)]
pub struct TerminalSummary {
    pub key: TerminalKey,
    pub instance_id: String,
    pub alive: bool,
    pub shared: bool,
    pub can_manage: bool,
    pub exit_status: Option<i32>,
    pub size: Option<(u16, u16)>,
}

/// Process-wide registry of live shell sessions, keyed by
/// `(host_id, terminal_id)`. Held by the web gateway inside an `Arc` so
/// every WS connection can reach the same pool.
pub struct TerminalRegistry {
    fallback_boot_id: String,
    handover: std::sync::OnceLock<Weak<crate::handover::HandoverRuntime>>,
    spawn_closed: AtomicBool,
    sessions: RwLock<HashMap<TerminalKey, SessionSlot>>,
    project_root: std::path::PathBuf,
    /// Where new shells write their command-log transcripts (see
    /// `command_log.rs`); `None` records nothing.
    command_log_root: Option<std::path::PathBuf>,
}

impl TerminalRegistry {
    pub fn new(project_root: std::path::PathBuf) -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            fallback_boot_id: uuid::Uuid::new_v4().simple().to_string(),
            handover: std::sync::OnceLock::new(),
            spawn_closed: AtomicBool::new(false),
            project_root,
            command_log_root: None,
        }
    }

    /// Record every shell this registry spawns from now on under `root`
    /// (`None` keeps the registry unlogged).
    pub fn with_command_log(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.command_log_root = root;
        self
    }

    /// Returns the session for `key` — attaching when it exists and is
    /// visible to `actor`, spawning a new shell (owned by `actor`, shared
    /// per `shared`) when it doesn't. Dead sessions (child has exited) are
    /// replaced on the next open so the user can type `exit` and get a
    /// fresh shell — replacement is a spawn and follows spawn rules.
    ///
    /// `policy.may_spawn` is the caller's shell.spawn decision; the
    /// registry enforces it on exactly the paths that create a PTY so a
    /// check-then-open race can never spawn for a caller that was only
    /// allowed to attach. `policy.scope` sandboxes the new shell (see
    /// [`ShellSpawnPolicy`]). The `bool` in the Ok tuple is `true` when a
    /// new shell was spawned.
    ///
    /// The spawn itself runs with NO registry lock held: the opener
    /// reserves the key with an [`SessionSlot::Opening`] placeholder
    /// under the write lock, releases, spawns, then re-takes the lock to
    /// publish the result. Concurrent opens of the same key wait on the
    /// reservation and then attach through the same `visible_to` check;
    /// opens of different keys proceed fully in parallel.
    pub async fn open_or_attach(
        &self,
        key: TerminalKey,
        cols: u16,
        rows: u16,
        actor: &TerminalActor,
        policy: ShellSpawnPolicy,
    ) -> Result<(Arc<PtySession>, bool), TerminalOpenError> {
        let project_root = self.project_root.clone();
        let owner = actor.owner_tag();
        let shared = policy.shared;
        let scope = policy.scope.clone();
        let log_root = self.command_log_root.clone();
        let terminal_id = key.terminal_id.clone();
        self.open_or_attach_with(key, actor, policy.may_spawn, move || {
            PtySession::spawn_with_log(
                cols,
                rows,
                Some(project_root),
                owner,
                shared,
                scope.as_ref(),
                log_root.as_deref().map(|root| (root, terminal_id.as_str())),
            )
        })
        .await
    }

    /// [`Self::open_or_attach`] behind an injectable spawner, the seam
    /// the lock-discipline tests use to count, slow down, or fail the
    /// spawn. The spawner is invoked at most once per call and always
    /// with no registry lock held.
    async fn open_or_attach_with<F>(
        &self,
        key: TerminalKey,
        actor: &TerminalActor,
        may_spawn: bool,
        spawn: F,
    ) -> Result<(Arc<PtySession>, bool), TerminalOpenError>
    where
        F: FnOnce() -> Result<Arc<PtySession>, String>,
    {
        let attach = |existing: &Arc<PtySession>| {
            if existing.visible_to(actor) {
                Ok((existing.clone(), false))
            } else {
                Err(TerminalOpenError::NotVisible)
            }
        };
        // At most one spawn per call: the claiming iteration returns on
        // both of its branches, so the loop can only re-run as a waiter.
        let mut spawn = Some(spawn);
        loop {
            // Fast path under the read lock.
            enum Plan {
                Attach(Arc<PtySession>),
                Wait(Arc<OpeningSlot>),
                Claim,
            }
            let plan = {
                let guard = self.sessions.read().await;
                match guard.get(&key) {
                    Some(SessionSlot::Live(existing)) if existing.is_alive() => {
                        Plan::Attach(existing.clone())
                    }
                    Some(SessionSlot::Opening(slot)) => Plan::Wait(slot.clone()),
                    _ => Plan::Claim,
                }
            };
            match plan {
                Plan::Attach(existing) => return attach(&existing),
                Plan::Wait(slot) => {
                    self.await_opening(&key, slot).await;
                    continue;
                }
                Plan::Claim => {}
            }

            // Claim: re-check under the write lock (another task may have
            // spawned or reserved while we were unlocked), then reserve
            // the key and release before spawning.
            enum Claimed {
                Attach(Arc<PtySession>),
                Wait(Arc<OpeningSlot>),
                Reserved(Arc<OpeningSlot>, watch::Sender<bool>),
            }
            let claimed = {
                let mut guard = self.sessions.write().await;
                match guard.get(&key) {
                    Some(SessionSlot::Live(existing)) if existing.is_alive() => {
                        Claimed::Attach(existing.clone())
                    }
                    Some(SessionSlot::Opening(slot)) => Claimed::Wait(slot.clone()),
                    other => {
                        // Absent or dead: creating (or replacing — a
                        // replacement is a spawn and follows spawn rules)
                        // requires shell.spawn. Refusal leaves the dead
                        // session in place, exactly as before.
                        if !may_spawn {
                            return Err(TerminalOpenError::SpawnNotAllowed);
                        }
                        if self.spawn_is_closed() {
                            return Err(TerminalOpenError::Draining);
                        }
                        let prev = match other {
                            Some(SessionSlot::Live(dead)) => Some(dead.clone()),
                            _ => None,
                        };
                        let (done_tx, done_rx) = watch::channel(false);
                        let slot = Arc::new(OpeningSlot {
                            done: done_rx,
                            prev,
                        });
                        guard.insert(key.clone(), SessionSlot::Opening(slot.clone()));
                        Claimed::Reserved(slot, done_tx)
                    }
                }
            };
            let (slot, done) = match claimed {
                Claimed::Attach(existing) => return attach(&existing),
                Claimed::Wait(slot) => {
                    self.await_opening(&key, slot).await;
                    continue;
                }
                Claimed::Reserved(slot, done) => (slot, done),
            };

            // Spawn the PTY with no lock held: other keys (and every
            // other registry operation) proceed while the shell starts.
            let spawn = spawn.take().expect("spawner consumed twice");
            let spawned = spawn();

            return match spawned {
                Ok(session) => {
                    let mut unpublished = UnpublishedPtyGuard::new(session.clone());
                    let published = {
                        let mut guard = self.sessions.write().await;
                        if slot_is_current(guard.get(&key), &slot) {
                            guard.insert(key.clone(), SessionSlot::Live(session.clone()));
                            unpublished.disarm();
                            true
                        } else {
                            false
                        }
                    };
                    // Wake waiters only after the map shows the result.
                    let _ = done.send(true);
                    if published {
                        Ok((session, true))
                    } else {
                        Err(TerminalOpenError::Spawn(
                            "terminal spawn reservation was replaced".to_string(),
                        ))
                    }
                }
                Err(err) => {
                    {
                        let mut guard = self.sessions.write().await;
                        if slot_is_current(guard.get(&key), &slot) {
                            match &slot.prev {
                                Some(dead) => {
                                    guard.insert(key.clone(), SessionSlot::Live(dead.clone()));
                                }
                                None => {
                                    guard.remove(&key);
                                }
                            }
                        }
                    }
                    let _ = done.send(true);
                    // Waiters re-check the map and retry — matching the
                    // spawn-under-lock era, where each blocked caller
                    // proceeded to its own attempt once the failed
                    // spawner released the write lock.
                    Err(TerminalOpenError::Spawn(err))
                }
            };
        }
    }

    /// Park until an in-flight open on `key` settles. If the opener
    /// abandoned the attempt (task cancelled between reserving and
    /// publishing — the sender dropped with the flag still `false`),
    /// heal the registry so the key cannot stay wedged: restore the
    /// replaced dead session, or remove the stale reservation.
    async fn await_opening(&self, key: &TerminalKey, slot: Arc<OpeningSlot>) {
        let mut done = slot.done.clone();
        if done.wait_for(|done| *done).await.is_ok() {
            return;
        }
        let mut guard = self.sessions.write().await;
        if slot_is_current(guard.get(key), &slot) {
            match &slot.prev {
                Some(dead) => {
                    guard.insert(key.clone(), SessionSlot::Live(dead.clone()));
                }
                None => {
                    guard.remove(key);
                }
            }
        }
    }

    /// The live session for `key`, only when `actor` may see it. Invisible
    /// sessions read as absent so foreign private sessions are not
    /// observable. An `Opening` reservation reads as absent too — the
    /// session does not exist until its spawn publishes.
    pub async fn get_visible(
        &self,
        key: &TerminalKey,
        actor: &TerminalActor,
    ) -> Option<Arc<PtySession>> {
        match self.sessions.read().await.get(key) {
            Some(SessionSlot::Live(session)) if session.visible_to(actor) => Some(session.clone()),
            _ => None,
        }
    }

    /// Enumerate the sessions `actor` may see, for request/response
    /// consumers (the MCP terminal verbs — the push lanes never needed
    /// enumeration). Reservations in flight are skipped, matching every
    /// other read's ordering: a spawn that has not published does not
    /// exist yet.
    pub async fn list_visible(&self, actor: &TerminalActor) -> Vec<TerminalSummary> {
        let sessions = self.sessions.read().await;
        let mut out: Vec<TerminalSummary> = sessions
            .iter()
            .filter_map(|(key, slot)| match slot {
                SessionSlot::Live(session) if session.visible_to(actor) => Some(TerminalSummary {
                    key: key.clone(),
                    instance_id: session.instance_id.clone(),
                    alive: session.is_alive(),
                    shared: session.shared(),
                    can_manage: session.managed_by(actor),
                    exit_status: session.exit_status(),
                    size: session.size(),
                }),
                _ => None,
            })
            .collect();
        out.sort_by(|a, b| a.key.terminal_id.cmp(&b.key.terminal_id));
        out
    }

    /// Close `key` if `actor` may see it. Returns whether a session was
    /// closed. A close racing an in-flight open reads the key as absent
    /// (ordered before the open).
    pub async fn close_visible(&self, key: &TerminalKey, actor: &TerminalActor) -> bool {
        let mut guard = self.sessions.write().await;
        let visible = matches!(
            guard.get(key),
            Some(SessionSlot::Live(session)) if session.visible_to(actor)
        );
        if !visible {
            return false;
        }
        if let Some(SessionSlot::Live(session)) = guard.remove(key) {
            session.record_close(actor);
            // Writing EOF (Ctrl-D) to the shell's stdin tells it to exit
            // cleanly; if it ignores, dropping the final owner invokes
            // the forced-termination fallback and releases the master PTY.
            session.write_input(&[0x04]);
        }
        true
    }

    /// Toggle sharing on `key`. Only root or the owning principal may;
    /// returns the new shared state, or `None` when the session is absent
    /// (or still opening) or `actor` may not manage it.
    pub async fn set_shared(
        &self,
        key: &TerminalKey,
        actor: &TerminalActor,
        shared: bool,
    ) -> Option<bool> {
        let guard = self.sessions.read().await;
        let Some(SessionSlot::Live(session)) = guard.get(key) else {
            return None;
        };
        if !session.managed_by(actor) {
            return None;
        }
        session
            .shared
            .store(shared, std::sync::atomic::Ordering::Relaxed);
        Some(shared)
    }

    #[cfg(test)]
    pub async fn len(&self) -> usize {
        self.sessions.read().await.len()
    }
}
