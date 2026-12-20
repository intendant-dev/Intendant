//! Embedded dashboard static assets, pre-gzipped at build time to keep
//! binary size small and startup latency at zero.

use flate2::read::GzDecoder;
use std::io::Read;
use std::sync::OnceLock;

#[allow(dead_code)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/generated_assets.rs"));
}

/// Content hash over the WASM bundles + icon for `?v=` cache busting.
pub fn asset_version() -> &'static str {
    generated::ASSET_VERSION
}

/// Inflate a pre-gzipped static asset payload.
pub fn gunzip(gz: &[u8]) -> Vec<u8> {
    let mut decoder = GzDecoder::new(gz);
    let mut out = Vec::with_capacity(gz.len().saturating_mul(3));
    decoder
        .read_to_end(&mut out)
        .expect("embedded pre-gzipped asset must be valid gzip");
    out
}

/// The assembled `static/app.html`, inflated lazily once from its embedded
/// pre-gzipped bytes.
pub fn app_html() -> &'static str {
    static APP_HTML: OnceLock<String> = OnceLock::new();
    APP_HTML.get_or_init(|| {
        let bytes = if generated::APP_HTML_IS_GZIP {
            gunzip(generated::APP_HTML_BYTES)
        } else {
            generated::APP_HTML_BYTES.to_vec()
        };
        String::from_utf8(bytes).expect("embedded app.html must be valid UTF-8")
    })
}

/// Storage for one embedded static asset.
pub struct EmbeddedAsset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub etag: &'static str,
    bytes: &'static [u8],
    is_gzip: bool,
    inflated: OnceLock<Vec<u8>>,
}

impl EmbeddedAsset {
    const fn new(
        path: &'static str,
        content_type: &'static str,
        etag: &'static str,
        bytes: &'static [u8],
        is_gzip: bool,
    ) -> Self {
        Self {
            path,
            content_type,
            etag,
            bytes,
            is_gzip,
            inflated: OnceLock::new(),
        }
    }

    /// Pre-gzipped bytes, if this asset is stored compressed.
    pub fn gzip_bytes(&self) -> Option<&'static [u8]> {
        self.is_gzip.then_some(self.bytes)
    }

    /// Uncompressed bytes (returns the static slice directly for raw assets,
    /// or lazily inflates once on demand for pre-gzipped assets when a client
    /// does not advertise `Accept-Encoding: gzip`).
    pub fn raw_bytes(&self) -> &[u8] {
        if self.is_gzip {
            self.inflated.get_or_init(|| gunzip(self.bytes)).as_slice()
        } else {
            self.bytes
        }
    }
}

macro_rules! asset_entry {
    ($path:expr, $ct:expr, $bytes:ident, $is_gz:ident, $etag:ident) => {
        EmbeddedAsset::new(
            $path,
            $ct,
            generated::$etag,
            generated::$bytes,
            generated::$is_gz,
        )
    };
}

static STATIC_ASSETS: [EmbeddedAsset; 25] = [
    asset_entry!(
        "/wasm-web/presence_web_bg.wasm",
        "application/wasm",
        WASM_WEB_BIN_BYTES,
        WASM_WEB_BIN_IS_GZIP,
        WASM_WEB_BIN_ETAG
    ),
    asset_entry!(
        "/wasm-station/station_web_bg.wasm",
        "application/wasm",
        WASM_STATION_BIN_BYTES,
        WASM_STATION_BIN_IS_GZIP,
        WASM_STATION_BIN_ETAG
    ),
    asset_entry!(
        "/wasm-web/presence_web.js",
        "application/javascript",
        WASM_WEB_JS_BYTES,
        WASM_WEB_JS_IS_GZIP,
        WASM_WEB_JS_ETAG
    ),
    asset_entry!(
        "/wasm-station/station_web.js",
        "application/javascript",
        WASM_STATION_JS_BYTES,
        WASM_STATION_JS_IS_GZIP,
        WASM_STATION_JS_ETAG
    ),
    asset_entry!(
        "/wasm-xr/xr_web_bg.wasm",
        "application/wasm",
        WASM_XR_BIN_BYTES,
        WASM_XR_BIN_IS_GZIP,
        WASM_XR_BIN_ETAG
    ),
    asset_entry!(
        "/wasm-xr/xr_web.js",
        "application/javascript",
        WASM_XR_JS_BYTES,
        WASM_XR_JS_IS_GZIP,
        WASM_XR_JS_ETAG
    ),
    asset_entry!(
        "/three.module.min.js",
        "application/javascript",
        THREE_MODULE_JS_BYTES,
        THREE_MODULE_JS_IS_GZIP,
        THREE_MODULE_JS_ETAG
    ),
    asset_entry!(
        "/codemirror-bundle.js",
        "application/javascript",
        CODEMIRROR_BUNDLE_JS_BYTES,
        CODEMIRROR_BUNDLE_JS_IS_GZIP,
        CODEMIRROR_BUNDLE_JS_ETAG
    ),
    asset_entry!(
        "/codemirror-bundle.css",
        "text/css",
        CODEMIRROR_BUNDLE_CSS_BYTES,
        CODEMIRROR_BUNDLE_CSS_IS_GZIP,
        CODEMIRROR_BUNDLE_CSS_ETAG
    ),
    asset_entry!(
        "/audio-processor.js",
        "application/javascript",
        AUDIO_PROCESSOR_JS_BYTES,
        AUDIO_PROCESSOR_JS_IS_GZIP,
        AUDIO_PROCESSOR_JS_ETAG
    ),
    asset_entry!(
        "/vault-kernel.js",
        "application/javascript",
        VAULT_KERNEL_JS_BYTES,
        VAULT_KERNEL_JS_IS_GZIP,
        VAULT_KERNEL_JS_ETAG
    ),
    asset_entry!(
        "/tile-test-harness.js",
        "application/javascript",
        TILE_TEST_HARNESS_JS_BYTES,
        TILE_TEST_HARNESS_JS_IS_GZIP,
        TILE_TEST_HARNESS_JS_ETAG
    ),
    asset_entry!(
        "/xterm.min.js",
        "application/javascript",
        XTERM_JS_BYTES,
        XTERM_JS_IS_GZIP,
        XTERM_JS_ETAG
    ),
    asset_entry!(
        "/xterm-addon-fit.min.js",
        "application/javascript",
        XTERM_ADDON_FIT_JS_BYTES,
        XTERM_ADDON_FIT_JS_IS_GZIP,
        XTERM_ADDON_FIT_JS_ETAG
    ),
    asset_entry!(
        "/xterm.css",
        "text/css",
        XTERM_CSS_BYTES,
        XTERM_CSS_IS_GZIP,
        XTERM_CSS_ETAG
    ),
    asset_entry!(
        "/fonts/hanken-grotesk-latin.woff2",
        "font/woff2",
        FONT_HANKEN_LATIN_BYTES,
        FONT_HANKEN_LATIN_IS_GZIP,
        FONT_HANKEN_LATIN_ETAG
    ),
    asset_entry!(
        "/fonts/hanken-grotesk-latin-ext.woff2",
        "font/woff2",
        FONT_HANKEN_LATIN_EXT_BYTES,
        FONT_HANKEN_LATIN_EXT_IS_GZIP,
        FONT_HANKEN_LATIN_EXT_ETAG
    ),
    asset_entry!(
        "/fonts/jetbrains-mono-latin.woff2",
        "font/woff2",
        FONT_JBMONO_LATIN_BYTES,
        FONT_JBMONO_LATIN_IS_GZIP,
        FONT_JBMONO_LATIN_ETAG
    ),
    asset_entry!(
        "/fonts/jetbrains-mono-latin-ext.woff2",
        "font/woff2",
        FONT_JBMONO_LATIN_EXT_BYTES,
        FONT_JBMONO_LATIN_EXT_IS_GZIP,
        FONT_JBMONO_LATIN_EXT_ETAG
    ),
    asset_entry!(
        "/icon-128.png",
        "image/png",
        ICON_128_PNG_BYTES,
        ICON_128_PNG_IS_GZIP,
        ICON_128_PNG_ETAG
    ),
    asset_entry!(
        "/favicon.ico",
        "image/png",
        ICON_128_PNG_BYTES,
        ICON_128_PNG_IS_GZIP,
        ICON_128_PNG_ETAG
    ),
    asset_entry!(
        "/icon-512.png",
        "image/png",
        ICON_512_PNG_BYTES,
        ICON_512_PNG_IS_GZIP,
        ICON_512_PNG_ETAG
    ),
    asset_entry!(
        "/icon-512-maskable.png",
        "image/png",
        ICON_512_MASKABLE_PNG_BYTES,
        ICON_512_MASKABLE_PNG_IS_GZIP,
        ICON_512_MASKABLE_PNG_ETAG
    ),
    asset_entry!(
        "/apple-touch-icon.png",
        "image/png",
        APPLE_TOUCH_ICON_PNG_BYTES,
        APPLE_TOUCH_ICON_PNG_IS_GZIP,
        APPLE_TOUCH_ICON_PNG_ETAG
    ),
    asset_entry!(
        "/manifest.webmanifest",
        "application/manifest+json",
        MANIFEST_WEBMANIFEST_BYTES,
        MANIFEST_WEBMANIFEST_IS_GZIP,
        MANIFEST_WEBMANIFEST_ETAG
    ),
];

/// Look up an embedded static asset by exact HTTP path.
pub fn lookup(path: &str) -> Option<&'static EmbeddedAsset> {
    STATIC_ASSETS.iter().find(|asset| asset.path == path)
}
