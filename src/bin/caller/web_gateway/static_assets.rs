//! Embedded dashboard assets and their HTTP serving: the include_str!/
//! include_bytes! payloads (app shell, wasm bundles, icons, vendored JS),
//! version/etag stamping, cache-control policy, and the static-asset
//! response builder used by the gateway dispatch chain.

use super::*;

pub(crate) const APP_HTML: &str = include_str!("../../../../static/app.html");

/// Build stamp of the embedded dashboard bundle — the value
/// app-html-assembler substituted for `__INTENDANT_APP_BUILD__` (first 16
/// hex chars of the sha256 over the raw manifest-ordered fragments).
/// Extracted once from [`APP_HTML`], so the daemon and the SPA it serves
/// cannot disagree by construction; `/config` reports it and a dashboard
/// tab whose own stamp differs knows it predates the served bundle. Empty
/// when the artifact carries no stamp (pre-stamp checkouts) — the SPA
/// treats an absent value as "no signal", never as a mismatch.
pub(crate) fn app_build() -> &'static str {
    static STAMP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    STAMP.get_or_init(|| {
        // The development override reads a mutable file on every request.
        // Advertising the embedded build would repeatedly reload hidden
        // tabs and tell visible tabs to reload into the same mismatch.
        if app_html_override_path().is_some() {
            String::new()
        } else {
            extract_app_build(APP_HTML).unwrap_or_default()
        }
    })
}

fn extract_app_build(html: &str) -> Option<String> {
    let marker = "const INTENDANT_APP_BUILD = '";
    let start = html.find(marker)? + marker.len();
    let rest = &html[start..];
    let value = &rest[..rest.find('\'')?];
    (value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit())).then(|| value.to_string())
}

// The vault crypto kernel: the small, separately served worker that owns
// the vault's key material. app.html pins its sha256 (VAULT_KERNEL_SHA256,
// minted by crates/app-html-assembler) and the page refuses to instantiate
// a kernel whose bytes hash differently — the embedded pair below is
// therefore always self-consistent, and the parity test in this module
// re-derives the hash to catch a kernel edit that skipped regeneration.
pub(crate) const VAULT_KERNEL_JS: &str = include_str!("../../../../static/vault-kernel.js");

pub(crate) const AUDIO_PROCESSOR_JS: &str = include_str!("../../../../static/audio-processor.js");

pub(crate) const ICON_128_PNG: &[u8] = include_bytes!("../../../../static/icon-128.png");

pub(crate) const ICON_512_PNG: &[u8] = include_bytes!("../../../../static/icon-512.png");

pub(crate) const ICON_512_MASKABLE_PNG: &[u8] =
    include_bytes!("../../../../static/icon-512-maskable.png");

pub(crate) const APPLE_TOUCH_ICON_PNG: &[u8] =
    include_bytes!("../../../../static/apple-touch-icon.png");

pub(crate) const MANIFEST_WEBMANIFEST: &str =
    include_str!("../../../../static/manifest.webmanifest");

pub(crate) const WASM_WEB_JS: &str = include_str!("../../../../static/wasm-web/presence_web.js");

pub(crate) const WASM_WEB_BIN: &[u8] =
    include_bytes!("../../../../static/wasm-web/presence_web_bg.wasm");

pub(crate) const WASM_STATION_JS: &str =
    include_str!("../../../../static/wasm-station/station_web.js");

pub(crate) const WASM_STATION_BIN: &[u8] =
    include_bytes!("../../../../static/wasm-station/station_web_bg.wasm");

pub(crate) const WASM_XR_JS: &str = include_str!("../../../../static/wasm-xr/xr_web.js");

pub(crate) const WASM_XR_BIN: &[u8] = include_bytes!("../../../../static/wasm-xr/xr_web_bg.wasm");

pub(crate) const THREE_MODULE_JS: &str = include_str!("../../../../static/three.module.min.js");

pub(crate) const CODEMIRROR_BUNDLE_JS: &str =
    include_str!("../../../../static/codemirror-bundle.js");

pub(crate) const CODEMIRROR_BUNDLE_CSS: &str =
    include_str!("../../../../static/codemirror-bundle.css");

// Vendored xterm.js (MIT). Previously loaded from jsdelivr with SRI
// pins — the one external fetch in the dashboard; embedding it keeps
// the daemon-served terminal working offline and over trusted LAN/mTLS
// dashboard routes. These bytes hash-match the exact SRI digests the CDN
// loader pinned.
pub(crate) const XTERM_JS: &str = include_str!("../../../../static/xterm.min.js");

// D-2 tile-test harness (parked seed): fetched by the dashboard only
// when ?tile-test=1 / localStorage.tileTest is set.
pub(crate) const TILE_TEST_HARNESS_JS: &str =
    include_str!("../../../../static/tile-test-harness.js");

pub(crate) const XTERM_ADDON_FIT_JS: &str =
    include_str!("../../../../static/xterm-addon-fit.min.js");

pub(crate) const XTERM_CSS: &str = include_str!("../../../../static/xterm.css");

// Self-hosted variable fonts (SIL OFL 1.1; license texts ship in
// static/fonts/). Referenced by the @font-face rules in
// static/app/09-styles-fonts.css — the dashboard must stay fully
// self-contained for offline and trusted LAN/mTLS use.
pub(crate) const FONT_HANKEN_LATIN: &[u8] =
    include_bytes!("../../../../static/fonts/hanken-grotesk-latin.woff2");

pub(crate) const FONT_HANKEN_LATIN_EXT: &[u8] =
    include_bytes!("../../../../static/fonts/hanken-grotesk-latin-ext.woff2");

pub(crate) const FONT_JBMONO_LATIN: &[u8] =
    include_bytes!("../../../../static/fonts/jetbrains-mono-latin.woff2");

pub(crate) const FONT_JBMONO_LATIN_EXT: &[u8] =
    include_bytes!("../../../../static/fonts/jetbrains-mono-latin-ext.woff2");

/// Compute a short content hash for cache-busting embedded static assets.
/// When the WASM, JS, or favicon changes (i.e. a new build), the hash changes,
/// the URL changes, and browsers fetch the new version.
pub(crate) fn asset_version_hash() -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    WASM_WEB_BIN.hash(&mut hasher);
    WASM_WEB_JS.hash(&mut hasher);
    WASM_STATION_BIN.hash(&mut hasher);
    WASM_STATION_JS.hash(&mut hasher);
    WASM_XR_BIN.hash(&mut hasher);
    WASM_XR_JS.hash(&mut hasher);
    ICON_128_PNG.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Process-wide cached [`asset_version_hash`] — the embedded assets are
/// compile-time constants, so the hash never changes at runtime and there
/// is no point re-hashing ~4 MB per request.
pub(crate) fn asset_version() -> &'static str {
    static ASSET_VERSION: OnceLock<String> = OnceLock::new();
    ASSET_VERSION.get_or_init(asset_version_hash)
}

/// Strong per-asset ETag token (16 hex chars of a content hash). Rendered
/// on the wire as a quoted strong ETag: `ETag: "<token>"`.
pub(crate) fn asset_etag(body: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// One embedded static asset with its lazily computed ETag and (where it
/// pays) a pre-gzipped body, served by the static-asset routing arms.
pub(crate) struct EmbeddedStaticAsset {
    content_type: &'static str,
    body: &'static [u8],
    etag: String,
    /// Pre-gzipped body; `None` when compression doesn't pay (tiny files,
    /// already-compressed PNG).
    gzip: Option<Vec<u8>>,
}

impl EmbeddedStaticAsset {
    pub(crate) fn view(&self) -> StaticAssetView<'_> {
        StaticAssetView {
            content_type: self.content_type,
            body: self.body,
            etag: &self.etag,
            gzip: self.gzip.as_deref(),
            cache_control: None,
        }
    }
}

/// Map from exact request path to embedded asset. Built once, on first
/// static-asset request; gzipping the ~4 MB of embedded assets is paid a
/// single time per process.
pub(crate) fn embedded_static_asset(path: &str) -> Option<&'static EmbeddedStaticAsset> {
    static EMBEDDED_STATIC_ASSETS: OnceLock<HashMap<&'static str, EmbeddedStaticAsset>> =
        OnceLock::new();
    let assets = EMBEDDED_STATIC_ASSETS.get_or_init(|| {
        let mut map = HashMap::new();
        let mut insert =
            |path: &'static str, content_type: &'static str, body: &'static [u8], compressible| {
                let gzip = (compressible && body.len() >= GZIP_MIN_BYTES)
                    .then(|| gzip_compress(body))
                    .filter(|gz| gz.len() < body.len());
                map.insert(
                    path,
                    EmbeddedStaticAsset {
                        content_type,
                        body,
                        etag: asset_etag(body),
                        gzip,
                    },
                );
            };
        insert(
            "/wasm-web/presence_web_bg.wasm",
            "application/wasm",
            WASM_WEB_BIN,
            true,
        );
        insert(
            "/wasm-station/station_web_bg.wasm",
            "application/wasm",
            WASM_STATION_BIN,
            true,
        );
        insert(
            "/wasm-web/presence_web.js",
            "application/javascript",
            WASM_WEB_JS.as_bytes(),
            true,
        );
        insert(
            "/wasm-station/station_web.js",
            "application/javascript",
            WASM_STATION_JS.as_bytes(),
            true,
        );
        insert(
            "/wasm-xr/xr_web_bg.wasm",
            "application/wasm",
            WASM_XR_BIN,
            true,
        );
        insert(
            "/wasm-xr/xr_web.js",
            "application/javascript",
            WASM_XR_JS.as_bytes(),
            true,
        );
        insert(
            "/three.module.min.js",
            "application/javascript",
            THREE_MODULE_JS.as_bytes(),
            true,
        );
        insert(
            "/codemirror-bundle.js",
            "application/javascript",
            CODEMIRROR_BUNDLE_JS.as_bytes(),
            true,
        );
        insert(
            "/codemirror-bundle.css",
            "text/css",
            CODEMIRROR_BUNDLE_CSS.as_bytes(),
            true,
        );
        insert(
            "/audio-processor.js",
            "application/javascript",
            AUDIO_PROCESSOR_JS.as_bytes(),
            true,
        );
        insert(
            "/vault-kernel.js",
            "application/javascript",
            VAULT_KERNEL_JS.as_bytes(),
            true,
        );
        insert(
            "/tile-test-harness.js",
            "application/javascript",
            TILE_TEST_HARNESS_JS.as_bytes(),
            true,
        );
        insert(
            "/xterm.min.js",
            "application/javascript",
            XTERM_JS.as_bytes(),
            true,
        );
        insert(
            "/xterm-addon-fit.min.js",
            "application/javascript",
            XTERM_ADDON_FIT_JS.as_bytes(),
            true,
        );
        insert("/xterm.css", "text/css", XTERM_CSS.as_bytes(), true);
        // woff2 is already Brotli-compressed; gzip would only add overhead.
        insert(
            "/fonts/hanken-grotesk-latin.woff2",
            "font/woff2",
            FONT_HANKEN_LATIN,
            false,
        );
        insert(
            "/fonts/hanken-grotesk-latin-ext.woff2",
            "font/woff2",
            FONT_HANKEN_LATIN_EXT,
            false,
        );
        insert(
            "/fonts/jetbrains-mono-latin.woff2",
            "font/woff2",
            FONT_JBMONO_LATIN,
            false,
        );
        insert(
            "/fonts/jetbrains-mono-latin-ext.woff2",
            "font/woff2",
            FONT_JBMONO_LATIN_EXT,
            false,
        );
        // PNG is already deflate-compressed; gzip would only add overhead.
        insert("/icon-128.png", "image/png", ICON_128_PNG, false);
        insert("/favicon.ico", "image/png", ICON_128_PNG, false);
        insert("/icon-512.png", "image/png", ICON_512_PNG, false);
        insert(
            "/icon-512-maskable.png",
            "image/png",
            ICON_512_MASKABLE_PNG,
            false,
        );
        insert(
            "/apple-touch-icon.png",
            "image/png",
            APPLE_TOUCH_ICON_PNG,
            false,
        );
        insert(
            "/manifest.webmanifest",
            "application/manifest+json",
            MANIFEST_WEBMANIFEST.as_bytes(),
            false,
        );
        map
    });
    assets.get(path)
}

/// GET/HEAD + exact-path gate for one static-asset routing arm.
///
/// Returns the embedded asset only when the method is GET or HEAD *and*
/// `path` (the request target with its query string already stripped) is
/// one of `paths`; `None` lets the request fall through to later routing
/// arms. Exact-path matching is what prevents the historical shadowing
/// bug where `request_line.contains(...)` swallowed API requests that
/// merely mentioned an asset path in a query parameter (e.g.
/// `GET /api/fs/stat?path=/wasm-station/station_web_bg.wasm`).
pub(crate) fn static_asset_arm(
    method: &str,
    path: &str,
    paths: &[&str],
) -> Option<&'static EmbeddedStaticAsset> {
    if method != "GET" && method != "HEAD" {
        return None;
    }
    if !paths.contains(&path) {
        return None;
    }
    embedded_static_asset(path)
}

/// Cache-Control policy for the versioned static assets: a request whose
/// query string carries the *current* cache-busting hash (`?v=<hash>`, as
/// rewritten into app.html) may cache forever — a new build changes the
/// hash and thus the URL. Anything else (stale buster, no buster) stays on
/// cheap ETag revalidation.
pub(crate) fn asset_cache_control(query: &str, current_version: &str) -> &'static str {
    let versioned = query
        .split('&')
        .any(|pair| pair.strip_prefix("v=") == Some(current_version));
    if versioned {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache, must-revalidate"
    }
}

/// Borrowed view of one static asset for [`build_static_asset_response`].
pub(crate) struct StaticAssetView<'a> {
    pub(crate) content_type: &'a str,
    pub(crate) body: &'a [u8],
    /// Bare ETag token (no quotes); rendered as a quoted strong ETag.
    pub(crate) etag: &'a str,
    /// Pre-gzipped body, when compression pays for this asset.
    pub(crate) gzip: Option<&'a [u8]>,
    /// `Some(...)` pins Cache-Control (app.html stays `no-cache` — it is
    /// the entry point carrying the rewritten `?v=` busters); `None`
    /// applies [`asset_cache_control`]'s `?v=` policy.
    pub(crate) cache_control: Option<&'static str>,
}

/// Build a complete HTTP/1.1 response (header bytes + body) for a static
/// asset: conditional requests (`If-None-Match` → `304 Not Modified` with
/// an empty body), gzip negotiation via `Accept-Encoding`, HEAD (same
/// headers as GET, no body), CORS, and the `?v=` Cache-Control policy.
///
/// `keep_alive` is the exchange's keep-alive verdict
/// (`DemuxStream::exchange_reusable` at the serving arm): every shape
/// this builder emits is self-framing (`Content-Length` on 200, no body
/// on 304/HEAD), so static assets are prime keep-alive citizens — the
/// whole point of the request loop is not paying a TCP+TLS handshake
/// per asset on a cold dashboard load.
pub(crate) fn build_static_asset_response(
    method: &str,
    header_text: &str,
    query: &str,
    current_version: &str,
    asset: StaticAssetView<'_>,
    keep_alive: bool,
) -> Vec<u8> {
    let cache_control = asset
        .cache_control
        .unwrap_or_else(|| asset_cache_control(query, current_version));
    // Encoding varies by Accept-Encoding for assets with a gzip variant,
    // so caches must key on it.
    let vary = if asset.gzip.is_some() {
        "Vary: Accept-Encoding\r\n"
    } else {
        ""
    };
    if if_none_match_matches(header_text, asset.etag) {
        let response = HttpResponse::new("304 Not Modified")
            .header("ETag", format!("\"{}\"", asset.etag))
            .header("Cache-Control", cache_control)
            .header_segment(vary)
            .header("Access-Control-Allow-Origin", "*");
        let response = if asset.content_type.starts_with("text/html") {
            response.deny_framing()
        } else {
            response
        };
        return response.connection_reuse(keep_alive).into_bytes();
    }
    let gzip_body = asset
        .gzip
        .filter(|_| accept_encoding_allows_gzip(header_text));
    let (payload, content_encoding) = match gzip_body {
        Some(gz) => (gz, "Content-Encoding: gzip\r\n"),
        None => (asset.body, ""),
    };
    let mut response = HttpResponse::new("200 OK")
        .header("Content-Type", asset.content_type)
        .header("Content-Length", payload.len().to_string())
        .header_segment(content_encoding)
        .header("ETag", format!("\"{}\"", asset.etag))
        .header("Cache-Control", cache_control)
        .header_segment(vary)
        .header("Access-Control-Allow-Origin", "*");
    if asset.content_type.starts_with("text/html") {
        response = response.deny_framing();
    }
    let mut response = response.connection_reuse(keep_alive).into_bytes();
    if method != "HEAD" {
        response.extend_from_slice(payload);
    }
    response
}

/// Rewrite every occurrence of `path` in `html` to `path?v={version}`,
/// normalizing any `?v=<token>` already following the path so the result
/// always carries exactly one buster (idempotent; never `?v=a?v=b`, even
/// if the source HTML hardcodes a stale buster like `?v=wgpu29`).
pub(crate) fn rewrite_asset_url_with_version(html: &str, path: &str, version: &str) -> String {
    let mut out = String::with_capacity(html.len() + 64);
    let mut rest = html;
    while let Some(idx) = rest.find(path) {
        out.push_str(&rest[..idx]);
        out.push_str(path);
        out.push_str("?v=");
        out.push_str(version);
        let mut tail = &rest[idx + path.len()..];
        if let Some(stripped) = tail.strip_prefix("?v=") {
            let token_len = stripped
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
                .unwrap_or(stripped.len());
            tail = &stripped[token_len..];
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// Asset URLs inside app.html that carry `?v=` cache busters. The
/// spawn-time rewrite of the embedded copy and the
/// `INTENDANT_APP_HTML_PATH` per-request override apply the same set.
const APP_HTML_VERSIONED_ASSETS: [&str; 15] = [
    "/xterm.css",
    "/wasm-web/presence_web.js",
    "/wasm-web/presence_web_bg.wasm",
    "/wasm-station/station_web.js",
    "/wasm-station/station_web_bg.wasm",
    "/wasm-xr/xr_web.js",
    "/wasm-xr/xr_web_bg.wasm",
    "/three.module.min.js",
    "/codemirror-bundle.js",
    "/codemirror-bundle.css",
    "/icon-128.png",
    "/fonts/hanken-grotesk-latin.woff2",
    "/fonts/hanken-grotesk-latin-ext.woff2",
    "/fonts/jetbrains-mono-latin.woff2",
    "/fonts/jetbrains-mono-latin-ext.woff2",
];

/// Rewrite every [`APP_HTML_VERSIONED_ASSETS`] URL in an app.html body to
/// carry the current `?v=` buster.
pub(crate) fn rewrite_app_html_asset_urls(html: String, version: &str) -> String {
    APP_HTML_VERSIONED_ASSETS.iter().fold(html, |html, path| {
        rewrite_asset_url_with_version(&html, path, version)
    })
}

/// The `INTENDANT_APP_HTML_PATH` dev override: serve the dashboard entry
/// point from this disk path instead of the embedded copy, re-reading it
/// on every request — a fragment edit shows up on browser refresh after
/// `cargo run -p app-html-assembler`, with no daemon rebuild or restart.
/// Read once at gateway spawn; a whitespace-only value counts as unset.
pub(crate) fn app_html_override_path() -> Option<std::path::PathBuf> {
    app_html_override_from(std::env::var("INTENDANT_APP_HTML_PATH").ok())
}

fn app_html_override_from(raw: Option<String>) -> Option<std::path::PathBuf> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(trimmed))
}

/// Serve one dashboard request under the `INTENDANT_APP_HTML_PATH`
/// override: fresh disk read, the same `?v=` rewrite as the embedded
/// copy, a fresh strong ETag (an unchanged file still revalidates to
/// 304), no gzip. A read failure is a loud 500 naming the override —
/// falling back to the embedded copy would silently mask the broken
/// path the developer is trying to iterate on.
pub(crate) fn app_html_override_response(
    method: &str,
    header_text: &str,
    query: &str,
    path: &std::path::Path,
    keep_alive: bool,
) -> Vec<u8> {
    match std::fs::read_to_string(path) {
        Ok(html) => {
            let html = rewrite_app_html_asset_urls(html, asset_version());
            let etag = asset_etag(html.as_bytes());
            build_static_asset_response(
                method,
                header_text,
                query,
                asset_version(),
                StaticAssetView {
                    content_type: "text/html; charset=utf-8",
                    body: html.as_bytes(),
                    etag: &etag,
                    gzip: None,
                    cache_control: Some("no-cache"),
                },
                keep_alive,
            )
        }
        Err(err) => {
            // The configured path and the OS error stay server-side:
            // this response is served certificate-free from the shell
            // lane, so a body echoing the absolute override path would
            // hand any reachable page a local username/project layout
            // whenever the dev override is broken.
            eprintln!(
                "[web_gateway] INTENDANT_APP_HTML_PATH read failed ({}): {err}",
                path.display()
            );
            let body = "INTENDANT_APP_HTML_PATH override is active but its \
                 configured app.html could not be read. Check the daemon log \
                 for the path and error, then fix the path (or unset \
                 INTENDANT_APP_HTML_PATH) and refresh.\n"
                .to_string();
            let mut response = HttpResponse::new("500 Internal Server Error")
                .header("Content-Type", "text/plain; charset=utf-8")
                .header("Content-Length", body.len().to_string())
                .header("Cache-Control", "no-store")
                .header("Access-Control-Allow-Origin", "*")
                .connection_reuse(keep_alive)
                .into_bytes();
            if method != "HEAD" {
                response.extend_from_slice(body.as_bytes());
            }
            response
        }
    }
}

/// Under the `INTENDANT_APP_HTML_PATH` dev override, serve /vault-kernel.js
/// from the override file's sibling `vault-kernel.js` when one exists (fresh
/// disk read per request, like the app.html override itself). The pin inside
/// the overridden app.html was minted from that sibling by the assembler, so
/// serving the embedded — possibly stale — kernel would trip the page's
/// integrity check mid-iteration. `None` (no override dir, no sibling, read
/// error) falls back to the embedded kernel: fail-open here is correct
/// because the page's hash check is the enforcement point either way.
pub(crate) fn vault_kernel_override_response(
    method: &str,
    header_text: &str,
    query: &str,
    app_html_path: &std::path::Path,
    keep_alive: bool,
) -> Option<Vec<u8>> {
    let sibling = app_html_path.parent()?.join("vault-kernel.js");
    let body = std::fs::read(&sibling).ok()?;
    let etag = asset_etag(&body);
    Some(build_static_asset_response(
        method,
        header_text,
        query,
        asset_version(),
        StaticAssetView {
            content_type: "application/javascript",
            body: &body,
            etag: &etag,
            gzip: None,
            cache_control: Some("no-cache"),
        },
        keep_alive,
    ))
}
