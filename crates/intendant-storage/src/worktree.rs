use crate::error::CallerError;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Bounds concurrent worktree git operations daemon-wide. The lifecycle
/// helpers here spawn git and materialize/delete full checkouts (seconds on
/// large projects); callers run them via `spawn_blocking`, and without a
/// bound a burst of session/fission/sub-agent launches could queue an
/// unbounded pile of multi-second blocking-pool jobs. Callers acquire an
/// owned permit BEFORE spawning and move it into the blocking closure, so
/// the permit is released when the git work actually finishes — even if the
/// awaiting future is dropped mid-operation.
pub fn git_ops_semaphore() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static GIT_OPS: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    GIT_OPS.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(4)))
}

#[derive(Debug, Clone)]
pub struct Worktree {
    pub branch_name: String,
    pub path: PathBuf,
    /// Base ref the worktree branched from. Only the merge/list flows read
    /// it; live callers (the fission spawn path) construct-and-drop it.
    #[allow(dead_code)]
    pub base_branch: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeResult {
    Clean,
    Conflict(String),
}

/// Ceiling for user-supplied worktree branch names. Git itself allows far
/// longer refs, but the branch doubles as the worktree directory name under
/// `.intendant/worktrees/`, so keep it filesystem-friendly.
const MAX_BRANCH_NAME_LEN: usize = 120;

/// Validate a user-supplied branch name for a session worktree.
///
/// A deliberately conservative subset of `git check-ref-format` that is
/// also path-safe: the branch becomes a directory under
/// `.intendant/worktrees/`, so `..`, absolute separators, and other
/// traversal shapes are rejected outright rather than left for git to
/// maybe-accept.
pub fn validate_branch_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("branch name is empty".to_string());
    }
    if name.len() > MAX_BRANCH_NAME_LEN {
        return Err(format!(
            "branch name is longer than {MAX_BRANCH_NAME_LEN} characters"
        ));
    }
    if name.starts_with('-') {
        return Err("branch name must not start with '-'".to_string());
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Err("branch name must not start or end with '/'".to_string());
    }
    if name.ends_with('.') {
        return Err("branch name must not end with '.'".to_string());
    }
    if name.contains("@{") {
        return Err("branch name must not contain '@{'".to_string());
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')))
    {
        return Err(format!(
            "branch name may only contain letters, digits, '.', '_', '-' and '/' (got {bad:?})"
        ));
    }
    for component in name.split('/') {
        if component.is_empty() {
            return Err("branch name must not contain empty path segments ('//')".to_string());
        }
        if component.starts_with('.') {
            return Err(format!(
                "branch name segment {component:?} must not start with '.'"
            ));
        }
        if component.ends_with(".lock") {
            return Err("branch name segments must not end with '.lock'".to_string());
        }
    }
    Ok(name.to_string())
}

/// Derive a worktree branch name when the user did not supply one: a slug
/// of the session name when present, otherwise `session-<short-id>`.
pub fn derive_branch_name(session_name: Option<&str>, session_id: &str) -> String {
    if let Some(name) = session_name.map(str::trim).filter(|name| !name.is_empty()) {
        let mut slug = String::new();
        let mut last_dash = true; // suppress a leading dash
        for c in name.chars() {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() {
                slug.push(c);
                last_dash = false;
            } else if !last_dash {
                slug.push('-');
                last_dash = true;
            }
            if slug.len() >= 40 {
                break;
            }
        }
        let slug = slug.trim_matches('-').to_string();
        if !slug.is_empty() {
            return slug;
        }
    }
    let short_id: String = session_id.chars().take(8).collect();
    format!("session-{short_id}")
}

/// First branch name in `base`, `base-2`, `base-3`, … that neither exists
/// as a local branch nor collides with an existing worktree directory.
/// After a bounded scan it falls back to a nanos suffix so the launch can
/// never loop forever on a pathological repo.
///
/// One `git for-each-ref` listing answers branch existence for every
/// candidate — the previous per-candidate `git show-ref` spawned up to 51
/// processes on a collision streak, inline on the session-launch path.
pub fn unique_branch_name(project_root: &Path, base: &str) -> String {
    let existing = branches_with_prefix(project_root, base);
    let taken = |candidate: &str| {
        existing.contains(candidate)
            || project_root
                .join(".intendant")
                .join("worktrees")
                .join(candidate)
                .exists()
    };
    if !taken(base) {
        return base.to_string();
    }
    for n in 2..=50 {
        let candidate = format!("{base}-{n}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{base}-{nanos}")
}

/// Local branch names starting with `prefix`, from one `git for-each-ref`.
/// `prefix` comes from `derive_branch_name`/`validate_branch_name` output,
/// which admits no glob metacharacters, so `refs/heads/{prefix}*` matches
/// exactly the name-prefixed refs. Failure (not a repo, no git) yields an
/// empty set — candidates then read as free, matching `branch_exists`'s
/// error behavior, and `git worktree add` stays the authority that fails.
fn branches_with_prefix(project_root: &Path, prefix: &str) -> std::collections::HashSet<String> {
    let output = Command::new("git")
        .args([
            "for-each-ref",
            // Full refname, stripped below: `:short` would disambiguate
            // against same-named tags (yielding "heads/x" instead of "x")
            // and silently miss the collision.
            "--format=%(refname)",
            &format!("refs/heads/{prefix}*"),
        ])
        .current_dir(project_root)
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().strip_prefix("refs/heads/"))
            .map(str::to_string)
            .collect(),
        _ => std::collections::HashSet::new(),
    }
}

/// Exact single-branch existence probe. Production collision scans go
/// through `branches_with_prefix` (one listing for all candidates); this
/// stays as the precise probe for tests and one-off checks.
#[allow(dead_code)]
pub fn branch_exists(project_root: &Path, branch: &str) -> bool {
    Command::new("git")
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(project_root)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// The commit `HEAD` resolves to in `project_root`.
///
/// Doubles as the "can this directory host a session worktree?" preflight:
/// a non-repo directory and a repo with no commits both fail here with an
/// actionable message, before `git worktree add` gets a chance to emit a
/// more cryptic one.
pub fn head_commit(project_root: &Path) -> Result<String, String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(project_root)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !output.status.success() {
        let inside_repo = Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(project_root)
            .output()
            .map(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true"
            })
            .unwrap_or(false);
        if !inside_repo {
            return Err(format!(
                "{} is not a git repository — worktree sessions need a git project \
                 (run `git init` there or launch without the worktree option)",
                project_root.display()
            ));
        }
        return Err(format!(
            "{} has no commits yet — a worktree branches from HEAD, so make an \
             initial commit first",
            project_root.display()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The branch currently checked out at `path`, `None` when detached (or
/// not a repo).
pub fn current_branch(path: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .current_dir(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty()).then_some(branch)
}

pub fn create(project_root: &Path, branch: &str, base: &str) -> Result<Worktree, CallerError> {
    let worktree_path = project_root
        .join(".intendant")
        .join("worktrees")
        .join(branch);

    let output = Command::new("git")
        .args([
            "worktree",
            "add",
            "-b",
            branch,
            &worktree_path.to_string_lossy(),
            base,
        ])
        .current_dir(project_root)
        .output()
        .map_err(|e| CallerError::SubAgent(format!("Failed to run git worktree add: {}", e)))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CallerError::SubAgent(format!(
            "git worktree add failed: {}",
            stderr.trim()
        )));
    }

    Ok(Worktree {
        branch_name: branch.to_string(),
        path: worktree_path,
        base_branch: base.to_string(),
    })
}

/// Remove a fission-created worktree checkout and force-delete its branch.
///
/// Dashboard cleanup uses `worktree_inventory::remove_worktree_if_safe`,
/// which removes only the checkout after merge/dirty-state checks and leaves
/// the branch ref intact.
pub fn remove_worktree_and_branch(project_root: &Path, wt: &Worktree) -> Result<(), CallerError> {
    let output = Command::new("git")
        .args(["worktree", "remove", &wt.path.to_string_lossy()])
        .current_dir(project_root)
        .output()
        .map_err(|e| CallerError::SubAgent(format!("Failed to run git worktree remove: {}", e)))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CallerError::SubAgent(format!(
            "git worktree remove failed: {}",
            stderr.trim()
        )));
    }

    // Clean up the branch
    let branch_delete = Command::new("git")
        .args(["branch", "-D", &wt.branch_name])
        .current_dir(project_root)
        .output();
    match branch_delete {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let branch_ref = format!("refs/heads/{}", wt.branch_name);
            let branch_exists = Command::new("git")
                .args(["show-ref", "--verify", "--quiet", &branch_ref])
                .current_dir(project_root)
                .status()
                .map(|status| status.success())
                .unwrap_or(true);
            if branch_exists {
                eprintln!(
                    "[worktree] git branch -D {} failed: {}",
                    wt.branch_name,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
        }
        Err(err) => {
            eprintln!(
                "[worktree] failed to run git branch -D {}: {}",
                wt.branch_name, err
            );
        }
    }

    Ok(())
}

/// Merge the worktree branch into the current checkout at `project_root`.
///
/// `current_checkout_label` is used only for diagnostics; this helper does
/// not check out or verify that label before running `git merge`.
pub fn merge(
    project_root: &Path,
    wt: &Worktree,
    current_checkout_label: &str,
) -> Result<MergeResult, CallerError> {
    let output = Command::new("git")
        .args(["merge", &wt.branch_name, "--no-edit"])
        .current_dir(project_root)
        .env("GIT_WORK_TREE", project_root)
        .output()
        .map_err(|e| CallerError::SubAgent(format!("Failed to run git merge: {}", e)))?;

    if output.status.success() {
        Ok(MergeResult::Clean)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();

        // Abort the failed merge to leave repo in clean state
        let _ = Command::new("git")
            .args(["merge", "--abort"])
            .current_dir(project_root)
            .output();

        Ok(MergeResult::Conflict(format!(
            "Merge conflict merging {} into {}: {} {}",
            wt.branch_name,
            current_checkout_label,
            stdout.trim(),
            stderr.trim()
        )))
    }
}

pub fn list(project_root: &Path) -> Result<Vec<Worktree>, CallerError> {
    let output = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(project_root)
        .output()
        .map_err(|e| CallerError::SubAgent(format!("Failed to run git worktree list: {}", e)))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CallerError::SubAgent(format!(
            "git worktree list failed: {}",
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut worktrees = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch: Option<String> = None;

    for line in stdout.lines() {
        if let Some(path_str) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(path_str));
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            // branch refs/heads/branch_name
            let branch_name = branch_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(branch_ref)
                .to_string();
            current_branch = Some(branch_name);
        } else if line.is_empty() {
            if let (Some(path), Some(branch)) = (current_path.take(), current_branch.take()) {
                worktrees.push(Worktree {
                    branch_name: branch,
                    path,
                    base_branch: String::new(), // not available from list output
                });
            }
        }
    }

    // Handle last entry (may not end with empty line)
    if let (Some(path), Some(branch)) = (current_path, current_branch) {
        worktrees.push(Worktree {
            branch_name: branch,
            path,
            base_branch: String::new(),
        });
    }

    Ok(worktrees)
}
