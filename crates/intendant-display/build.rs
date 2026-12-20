use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=src/encode/vp8_shim.c");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    // The VP8/libvpx encoder has no Windows backend (Tier-0 Windows port
    // uses Media Foundation H.264 instead).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        return;
    }

    // Probe without emitting cargo link metadata first so we can compile the
    // static C shim *before* emitting `-lvpx`. GNU ld on Linux resolves static
    // archive references left-to-right, so `intendant_vp8_shim` must precede
    // `vpx` on the linker command line.
    match pkg_config::Config::new().cargo_metadata(false).probe("vpx") {
        Ok(lib) => {
            let mut build = cc::Build::new();
            build.file("src/encode/vp8_shim.c");
            build.includes(&lib.include_paths);
            build.compile("intendant_vp8_shim");

            pkg_config::Config::new()
                .cargo_metadata(true)
                .probe("vpx")
                .expect("pkg-config failed while emitting link flags for libvpx");
        }
        Err(pkg_err) => {
            // Fallback for hosts where libvpx headers live in a standard
            // prefix without pkg-config configured.
            let prefix = ["/opt/homebrew", "/usr/local", "/usr"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.join("include/vpx/vpx_encoder.h").is_file());

            let Some(prefix) = prefix else {
                panic!(
                    "failed to locate libvpx via pkg-config ({pkg_err}) or standard prefixes; \
                     install libvpx (macOS: `brew install pkg-config libvpx`, \
                     Debian/Ubuntu: `apt-get install pkg-config libvpx-dev`)"
                );
            };

            cc::Build::new()
                .file("src/encode/vp8_shim.c")
                .include(prefix.join("include"))
                .compile("intendant_vp8_shim");

            let lib_dir = prefix.join("lib");
            if lib_dir.is_dir() {
                println!("cargo:rustc-link-search=native={}", lib_dir.display());
            }
            println!("cargo:rustc-link-lib=vpx");
        }
    }
}
