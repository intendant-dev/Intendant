use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    emit_git_rerun_paths();

    let git_sha = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| o.status.success().then_some(o.stdout))
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    let sha_with_dirty = if dirty {
        format!("{git_sha}-dirty")
    } else {
        git_sha
    };
    println!("cargo:rustc-env=INTENDANT_GIT_SHA={sha_with_dirty}");
    println!(
        "cargo:rustc-env=INTENDANT_BUILD_TIMESTAMP={}",
        provenance_build_timestamp(&sha_with_dirty)
    );
    if let Ok(target) = std::env::var("TARGET") {
        println!("cargo:rustc-env=INTENDANT_TARGET_TRIPLE={target}");
    }
}

fn emit_git_rerun_paths() {
    let Some(git_dir) = git_rev_parse_path("--git-dir") else {
        return;
    };
    let common_dir = git_rev_parse_path("--git-common-dir").unwrap_or_else(|| git_dir.clone());

    let head = git_dir.join("HEAD");
    if head.exists() {
        println!("cargo:rerun-if-changed={}", head.display());
    }
    if let Ok(contents) = std::fs::read_to_string(&head) {
        if let Some(ref_path) = contents.strip_prefix("ref: ").map(str::trim) {
            let loose_ref = common_dir.join(ref_path);
            if loose_ref.exists() {
                println!("cargo:rerun-if-changed={}", loose_ref.display());
            }
        }
    }
    let packed_refs = common_dir.join("packed-refs");
    if packed_refs.exists() {
        println!("cargo:rerun-if-changed={}", packed_refs.display());
    }
}

fn git_rev_parse_path(flag: &str) -> Option<PathBuf> {
    let run = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let raw = run(&["rev-parse", "--path-format=absolute", flag])
        .or_else(|| run(&["rev-parse", flag]))?;
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Some(path)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(path))
    }
}

fn provenance_build_timestamp(sha_with_dirty: &str) -> String {
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| rfc3339_utc(d.as_secs()))
            .unwrap_or_else(|_| "unknown".to_string())
    };
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return now();
    };
    let stamp_path = Path::new(&out_dir).join("provenance_stamp.txt");
    if let Ok(existing) = std::fs::read_to_string(&stamp_path) {
        let mut lines = existing.lines();
        if let (Some(sha), Some(ts)) = (lines.next(), lines.next()) {
            if sha == sha_with_dirty && !ts.trim().is_empty() {
                return ts.trim().to_string();
            }
        }
    }
    let ts = now();
    if let Err(err) = std::fs::write(&stamp_path, format!("{sha_with_dirty}\n{ts}\n")) {
        println!(
            "cargo:warning=failed to cache build timestamp {}: {}",
            stamp_path.display(),
            err
        );
    }
    ts
}

fn rfc3339_utc(secs_since_epoch: u64) -> String {
    let days = (secs_since_epoch / 86_400) as i64;
    let secs_of_day = secs_since_epoch % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        secs_of_day / 3_600,
        (secs_of_day / 60) % 60,
        secs_of_day % 60
    )
}
