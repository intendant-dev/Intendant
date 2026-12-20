//! Build script for `intendant-assets`.
//!
//! Isolated from the main `intendant` crate so editing `static/app/*` or
//! rebuilding WASM only recompiles this tiny asset crate instead of the
//! controller monolith. Also pre-gzips compressible assets at build time
//! so the binary embeds only the compressed bytes (saving ~7 MB) and
//! serves gzipped responses with zero startup compression work.

use flate2::write::GzEncoder;
use flate2::Compression;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const PINNED_WASM_PACK_VERSION: &str = include_str!("../../.wasm-pack-version");

struct WasmCrate {
    crate_dir: &'static str,
    artifact_dir: &'static str,
    out_name: &'static str,
    extra_src_dirs: &'static [&'static str],
}

const WASM_CRATES: &[WasmCrate] = &[
    WasmCrate {
        crate_dir: "crates/presence-web",
        artifact_dir: "static/wasm-web",
        out_name: "presence_web",
        extra_src_dirs: &["crates/presence-core/src"],
    },
    WasmCrate {
        crate_dir: "crates/station-web",
        artifact_dir: "static/wasm-station",
        out_name: "station_web",
        extra_src_dirs: &[],
    },
    WasmCrate {
        crate_dir: "crates/xr-web",
        artifact_dir: "static/wasm-xr",
        out_name: "xr_web",
        extra_src_dirs: &[],
    },
];

struct AssetSpec {
    const_name: &'static str,
    rel_path: &'static str,
    compress: bool,
}

const ASSETS: &[AssetSpec] = &[
    AssetSpec {
        const_name: "APP_HTML",
        rel_path: "static/app.html",
        compress: true,
    },
    AssetSpec {
        const_name: "VAULT_KERNEL_JS",
        rel_path: "static/vault-kernel.js",
        compress: true,
    },
    AssetSpec {
        const_name: "AUDIO_PROCESSOR_JS",
        rel_path: "static/audio-processor.js",
        compress: true,
    },
    AssetSpec {
        const_name: "WASM_WEB_JS",
        rel_path: "static/wasm-web/presence_web.js",
        compress: true,
    },
    AssetSpec {
        const_name: "WASM_WEB_BIN",
        rel_path: "static/wasm-web/presence_web_bg.wasm",
        compress: true,
    },
    AssetSpec {
        const_name: "WASM_STATION_JS",
        rel_path: "static/wasm-station/station_web.js",
        compress: true,
    },
    AssetSpec {
        const_name: "WASM_STATION_BIN",
        rel_path: "static/wasm-station/station_web_bg.wasm",
        compress: true,
    },
    AssetSpec {
        const_name: "WASM_XR_JS",
        rel_path: "static/wasm-xr/xr_web.js",
        compress: true,
    },
    AssetSpec {
        const_name: "WASM_XR_BIN",
        rel_path: "static/wasm-xr/xr_web_bg.wasm",
        compress: true,
    },
    AssetSpec {
        const_name: "THREE_MODULE_JS",
        rel_path: "static/three.module.min.js",
        compress: true,
    },
    AssetSpec {
        const_name: "CODEMIRROR_BUNDLE_JS",
        rel_path: "static/codemirror-bundle.js",
        compress: true,
    },
    AssetSpec {
        const_name: "CODEMIRROR_BUNDLE_CSS",
        rel_path: "static/codemirror-bundle.css",
        compress: true,
    },
    AssetSpec {
        const_name: "XTERM_JS",
        rel_path: "static/xterm.min.js",
        compress: true,
    },
    AssetSpec {
        const_name: "TILE_TEST_HARNESS_JS",
        rel_path: "static/tile-test-harness.js",
        compress: true,
    },
    AssetSpec {
        const_name: "XTERM_ADDON_FIT_JS",
        rel_path: "static/xterm-addon-fit.min.js",
        compress: true,
    },
    AssetSpec {
        const_name: "XTERM_CSS",
        rel_path: "static/xterm.css",
        compress: true,
    },
    AssetSpec {
        const_name: "FONT_HANKEN_LATIN",
        rel_path: "static/fonts/hanken-grotesk-latin.woff2",
        compress: false,
    },
    AssetSpec {
        const_name: "FONT_HANKEN_LATIN_EXT",
        rel_path: "static/fonts/hanken-grotesk-latin-ext.woff2",
        compress: false,
    },
    AssetSpec {
        const_name: "FONT_JBMONO_LATIN",
        rel_path: "static/fonts/jetbrains-mono-latin.woff2",
        compress: false,
    },
    AssetSpec {
        const_name: "FONT_JBMONO_LATIN_EXT",
        rel_path: "static/fonts/jetbrains-mono-latin-ext.woff2",
        compress: false,
    },
    AssetSpec {
        const_name: "ICON_128_PNG",
        rel_path: "static/icon-128.png",
        compress: false,
    },
    AssetSpec {
        const_name: "ICON_512_PNG",
        rel_path: "static/icon-512.png",
        compress: false,
    },
    AssetSpec {
        const_name: "ICON_512_MASKABLE_PNG",
        rel_path: "static/icon-512-maskable.png",
        compress: false,
    },
    AssetSpec {
        const_name: "APPLE_TOUCH_ICON_PNG",
        rel_path: "static/apple-touch-icon.png",
        compress: false,
    },
    AssetSpec {
        const_name: "MANIFEST_WEBMANIFEST",
        rel_path: "static/manifest.webmanifest",
        compress: false,
    },
];

fn installed_wasm_pack_version() -> Option<String> {
    let out = Command::new("wasm-pack").arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()?
        .split_whitespace()
        .nth(1)
        .map(str::to_string)
}

fn newest_in_dir(dir: &Path) -> Option<std::time::SystemTime> {
    let mut newest = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(t) = newest_in_dir(&path) {
                    newest = Some(newest.map_or(t, |n: std::time::SystemTime| n.max(t)));
                }
            } else if let Ok(meta) = path.metadata() {
                if let Ok(modified) = meta.modified() {
                    newest =
                        Some(newest.map_or(modified, |n: std::time::SystemTime| n.max(modified)));
                }
            }
        }
    }
    newest
}

impl WasmCrate {
    fn src_dir(&self, root: &Path) -> PathBuf {
        root.join(self.crate_dir).join("src")
    }

    fn wasm_bin(&self, root: &Path) -> PathBuf {
        root.join(self.artifact_dir)
            .join(format!("{}_bg.wasm", self.out_name))
    }

    fn js_glue(&self, root: &Path) -> PathBuf {
        root.join(self.artifact_dir)
            .join(format!("{}.js", self.out_name))
    }

    fn manual_build_command(&self) -> String {
        format!(
            "cd {} && wasm-pack build --target web --out-dir ../../{} --out-name {}",
            self.crate_dir, self.artifact_dir, self.out_name
        )
    }

    fn emit_rerun_directives(&self, root: &Path) {
        println!("cargo:rerun-if-changed={}", self.src_dir(root).display());
        for dir in self.extra_src_dirs {
            println!("cargo:rerun-if-changed={}", root.join(dir).display());
        }
        println!("cargo:rerun-if-changed={}", self.wasm_bin(root).display());
        println!("cargo:rerun-if-changed={}", self.js_glue(root).display());
    }

    fn rebuild_if_stale(&self, root: &Path) {
        let wasm_bin = self.wasm_bin(root);
        let src_dir = self.src_dir(root);
        if !wasm_bin.exists() || !src_dir.exists() {
            return;
        }
        let wasm_modified = wasm_bin.metadata().and_then(|m| m.modified()).ok();
        let src_modified = std::iter::once(src_dir)
            .chain(self.extra_src_dirs.iter().map(|d| root.join(d)))
            .filter_map(|d| newest_in_dir(&d))
            .max();
        let stale = match (wasm_modified, src_modified) {
            (Some(w), Some(s)) => s > w,
            _ => false,
        };
        if !stale {
            return;
        }

        let pinned = PINNED_WASM_PACK_VERSION.trim();
        match installed_wasm_pack_version() {
            Some(v) if v == pinned => {}
            got => {
                println!(
                    "cargo:warning={} WASM is stale but wasm-pack {} doesn't match the pin {} — SKIPPING the rebuild so the committed artifacts don't churn. Fix: cargo install wasm-pack --version {} --locked",
                    self.crate_dir,
                    got.as_deref().unwrap_or("(not installed)"),
                    pinned,
                    pinned
                );
                return;
            }
        }

        println!(
            "cargo:warning={} WASM is stale — auto-rebuilding via wasm-pack...",
            self.crate_dir
        );

        let wasm_target = root.join("target/wasm-build");
        if let Err(err) = std::fs::create_dir_all(&wasm_target) {
            println!(
                "cargo:warning=failed to create WASM target dir {}: {}",
                wasm_target.display(),
                err
            );
        }
        let wasm_target_abs = std::fs::canonicalize(&wasm_target).unwrap_or(wasm_target);

        let result = Command::new("wasm-pack")
            .args([
                "build",
                "--target",
                "web",
                "--out-dir",
                &format!("../../{}", self.artifact_dir),
                "--out-name",
                self.out_name,
            ])
            .current_dir(root.join(self.crate_dir))
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env("RUSTFLAGS", {
                let cargo_home = std::env::var_os("CARGO_HOME")
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .or_else(|| std::env::var_os("USERPROFILE"))
                            .map(|h| PathBuf::from(h).join(".cargo"))
                    })
                    .unwrap_or_else(|| PathBuf::from(".cargo"));
                format!(
                    "--remap-path-prefix {}=/cargo/registry/src",
                    cargo_home.join("registry").join("src").display()
                )
            })
            .env("CARGO_TARGET_DIR", &wasm_target_abs)
            .status();

        match result {
            Ok(status) if status.success() => {
                println!("cargo:warning={} WASM rebuilt successfully", self.crate_dir);
            }
            Ok(status) => {
                println!(
                    "cargo:warning=wasm-pack failed (exit {}) for {}. Run manually: {}",
                    status,
                    self.crate_dir,
                    self.manual_build_command()
                );
            }
            Err(_) => {
                println!(
                    "cargo:warning=wasm-pack not found; {} WASM stays stale. Install: cargo install wasm-pack, or run manually: {}",
                    self.crate_dir,
                    self.manual_build_command()
                );
            }
        }
    }
}

fn write_if_different(path: &Path, bytes: &[u8]) {
    if let Ok(existing) = std::fs::read(path) {
        if existing == bytes {
            return;
        }
    }
    std::fs::write(path, bytes)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", path.display()));
}

fn hash_bytes_hex(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/intendant-assets lives two levels below workspace root")
        .to_path_buf();
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    println!(
        "cargo:rerun-if-changed={}",
        repo_root.join(app_html_assembler::FRAGMENT_DIR).display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        repo_root.join(app_html_assembler::OUTPUT).display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        repo_root
            .join(app_html_assembler::VAULT_KERNEL_PATH)
            .display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        repo_root.join(".wasm-pack-version").display()
    );

    if let Err(err) = app_html_assembler::assemble(&repo_root) {
        panic!("app.html assembly failed: {err}");
    }

    for krate in WASM_CRATES {
        krate.emit_rerun_directives(&repo_root);
        krate.rebuild_if_stale(&repo_root);
    }

    // Track every static asset file and pre-gzip compressible assets into OUT_DIR.
    let mut generated = String::new();
    let mut version_hasher = DefaultHasher::new();
    let version_inputs = [
        "WASM_WEB_BIN",
        "WASM_WEB_JS",
        "WASM_STATION_BIN",
        "WASM_STATION_JS",
        "WASM_XR_BIN",
        "WASM_XR_JS",
        "ICON_128_PNG",
    ];
    let mut version_parts: Vec<(&str, Vec<u8>)> = Vec::new();

    for spec in ASSETS {
        let abs = repo_root.join(spec.rel_path);
        println!("cargo:rerun-if-changed={}", abs.display());
        let raw = std::fs::read(&abs)
            .unwrap_or_else(|e| panic!("failed to read static asset {}: {e}", abs.display()));

        if version_inputs.contains(&spec.const_name) {
            version_parts.push((spec.const_name, raw.clone()));
        }

        let etag = hash_bytes_hex(&raw);
        let out_file_name = format!(
            "{}.{}",
            spec.const_name.to_lowercase(),
            if spec.compress { "gz" } else { "raw" }
        );
        let out_path = out_dir.join(&out_file_name);

        let (payload_bytes, is_gzip) = if spec.compress {
            let mut enc = GzEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&raw).expect("gzip write");
            let gz = enc.finish().expect("gzip finish");
            if gz.len() < raw.len() {
                (gz, true)
            } else {
                (raw, false)
            }
        } else {
            (raw, false)
        };

        write_if_different(&out_path, &payload_bytes);
        generated.push_str(&format!(
            "pub const {name}_BYTES: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\"));\n\
             pub const {name}_IS_GZIP: bool = {is_gzip};\n\
             pub const {name}_ETAG: &str = \"{etag}\";\n",
            name = spec.const_name,
            file = out_file_name,
            is_gzip = is_gzip,
            etag = etag,
        ));
    }

    // Preserve exact asset_version_hash input ordering.
    for name in version_inputs {
        if let Some((_, bytes)) = version_parts.iter().find(|(n, _)| *n == name) {
            bytes.as_slice().hash(&mut version_hasher);
        }
    }
    let asset_version = format!("{:016x}", version_hasher.finish());
    generated.push_str(&format!(
        "pub const ASSET_VERSION: &str = \"{asset_version}\";\n"
    ));

    write_if_different(&out_dir.join("generated_assets.rs"), generated.as_bytes());
}
