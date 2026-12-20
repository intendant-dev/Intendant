//! Build provenance isolated in a leaf crate so git commits only
//! recompile this tiny unit and re-link binaries without invalidating
//! downstream crates.
//!
//! Functions are intentionally non-`const` and `#[inline(never)]` so
//! downstream crates see a stable ABI regardless of commit SHA changes.

/// Workspace package version.
#[inline(never)]
pub fn pkg_version() -> &'static str {
    option_env!("CARGO_PKG_VERSION").unwrap_or("unknown")
}

/// Git commit short SHA, with `-dirty` suffix when built from a dirty tree.
#[inline(never)]
pub fn git_sha() -> &'static str {
    option_env!("INTENDANT_GIT_SHA").unwrap_or("unknown")
}

/// Build timestamp stamped when this commit was built.
#[inline(never)]
pub fn build_timestamp() -> &'static str {
    option_env!("INTENDANT_BUILD_TIMESTAMP").unwrap_or("unknown")
}

/// Target triple the binary was compiled for.
#[inline(never)]
pub fn target_triple() -> &'static str {
    option_env!("INTENDANT_TARGET_TRIPLE").unwrap_or("unknown")
}

/// One-line version + provenance string safe to print on any surface.
#[inline(never)]
pub fn version_line(binary: &str) -> String {
    format!(
        "{} {} (commit {}, built {}, {})",
        binary,
        pkg_version(),
        git_sha(),
        build_timestamp(),
        target_triple(),
    )
}
