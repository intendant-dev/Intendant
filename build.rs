//! Minimal build script for the `intendant` controller binary.
//!
//! Git provenance lives in `crates/intendant-build-info` and static asset
//! assembly / WASM checks / pre-gzipping live in `crates/intendant-assets`,
//! so neither commits nor static-asset edits invalidate the controller crate.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // MSVC's default executable stack reserve is 1 MiB, while Unix runs the
    // `#[tokio::main]` future on an 8 MiB main thread. Reserve 8 MiB virtual
    // stack for the controller binary on MSVC (committed on demand).
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=intendant=/STACK:8388608");
    }
}
