//! Embedded dashboard assets and their HTTP serving: backed by the
//! `intendant-assets` leaf crate (which assembles `static/app.html`,
//! checks WASM freshness, and pre-gzips compressible assets at build time
//! so editing static files never invalidates the controller monolith and
//! the binary only stores compressed bytes), plus version/etag stamping,
//! cache-control policy, and the static-asset response builder.

use super::*;

/// The embedded `static/app.html`, lazily inflated once from its
/// build-time pre-gzipped bytes inside `intendant-assets`.
pub(crate) fn app_html() -> &'static str {
    intendant_assets::app_html()
}

/// Build stamp of the embedded dashboard bundle — the value
/// app-html-assembler substituted for `__INTENDANT_APP_BUILD__` (first 16
/// hex chars of the sha256 over the raw manifest-ordered fragments).
pub(crate) fn app_build() -> &'static str {
    static STAMP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    STAMP.get_or_init(|| {
        if app_html_override_path().is_some() {
            String::new()
        } else {
            extract_app_build(app_html()).unwrap_or_default()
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

/// Content hash for cache-busting embedded static assets (precomputed at
/// build time by `intendant-assets`).
pub(crate) fn asset_version() -> &'static str {
    intendant_assets::asset_version()
}

/// Strong per-asset ETag token (16 hex chars of a content hash). Rendered
/// on the wire as a quoted strong ETag: `ETag: "<token>"`.
pub(crate) fn asset_etag(body: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Handle to one build-time-embedded static asset from `intendant-assets`.
#[derive(Clone, Copy)]
pub(crate) struct EmbeddedStaticAsset(&'static intendant_assets::EmbeddedAsset);

impl EmbeddedStaticAsset {
    pub(crate) fn view(self) -> StaticAssetView<'static> {
        StaticAssetView {
            content_type: self.0.content_type,
            payload: StaticAssetPayload::Embedded(self.0),
            etag: self.0.etag,
            cache_control: None,
        }
    }
}

/// Look up an embedded static asset by exact HTTP path.
pub(crate) fn embedded_static_asset(path: &str) -> Option<EmbeddedStaticAsset> {
    intendant_assets::lookup(path).map(EmbeddedStaticAsset)
}

/// GET/HEAD + exact-path gate for one static-asset routing arm.
pub(crate) fn static_asset_arm(
    method: &str,
    path: &str,
    paths: &[&str],
) -> Option<EmbeddedStaticAsset> {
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

/// Payload backing a [`StaticAssetView`].
pub(crate) enum StaticAssetPayload<'a> {
    /// Dynamic / rewritten / dev-override bytes already in memory.
    Inline {
        body: &'a [u8],
        gzip: Option<&'a [u8]>,
    },
    /// Compile-time embedded asset from `intendant-assets`: serves the
    /// pre-gzipped bytes straight from `.rodata` when the client accepts
    /// gzip, inflating lazily only when a client omits gzip support.
    Embedded(&'static intendant_assets::EmbeddedAsset),
}

impl<'a> StaticAssetPayload<'a> {
    fn has_gzip(&self) -> bool {
        match self {
            Self::Inline { gzip, .. } => gzip.is_some(),
            Self::Embedded(asset) => asset.gzip_bytes().is_some(),
        }
    }

    fn select(&'a self, allow_gzip: bool) -> (&'a [u8], &'static str) {
        match self {
            Self::Inline { body, gzip } => match gzip.filter(|_| allow_gzip) {
                Some(gz) => (gz, "Content-Encoding: gzip\r\n"),
                None => (body, ""),
            },
            Self::Embedded(asset) => match asset.gzip_bytes().filter(|_| allow_gzip) {
                Some(gz) => (gz, "Content-Encoding: gzip\r\n"),
                None => (asset.raw_bytes(), ""),
            },
        }
    }
}

/// Borrowed view of one static asset for [`build_static_asset_response`].
pub(crate) struct StaticAssetView<'a> {
    pub(crate) content_type: &'a str,
    pub(crate) payload: StaticAssetPayload<'a>,
    /// Bare ETag token (no quotes); rendered as a quoted strong ETag.
    pub(crate) etag: &'a str,
    /// `Some(...)` pins Cache-Control (app.html stays `no-cache` — it is
    /// the entry point carrying the rewritten `?v=` busters); `None`
    /// applies [`asset_cache_control`]'s `?v=` policy.
    pub(crate) cache_control: Option<&'static str>,
}

/// Build a complete HTTP/1.1 response (header bytes + body) for a static
/// asset: conditional requests (`If-None-Match` → `304 Not Modified` with
/// an empty body), gzip negotiation via `Accept-Encoding`, HEAD (same
/// headers as GET, no body), CORS, and the `?v=` Cache-Control policy.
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
    let vary = if asset.payload.has_gzip() {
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
    let (payload, content_encoding) = asset
        .payload
        .select(accept_encoding_allows_gzip(header_text));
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
/// always carries exactly one buster.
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

/// Asset URLs inside app.html that carry `?v=` cache busters.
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
/// point from this disk path instead of the embedded copy.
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

/// Serve one dashboard request under the `INTENDANT_APP_HTML_PATH` override.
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
                    payload: StaticAssetPayload::Inline {
                        body: html.as_bytes(),
                        gzip: None,
                    },
                    etag: &etag,
                    cache_control: Some("no-cache"),
                },
                keep_alive,
            )
        }
        Err(err) => {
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
/// from the override file's sibling `vault-kernel.js` when one exists.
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
            payload: StaticAssetPayload::Inline {
                body: &body,
                gzip: None,
            },
            etag: &etag,
            cache_control: Some("no-cache"),
        },
        keep_alive,
    ))
}
