//! Shared leaf utilities: atomic staged writes, SHA-256 hex helpers,
//! UTF-8 truncation, URL path joining, and provider API key env list.

use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use url::Url;

/// Canonical env var names for direct provider API keys.
pub const PROVIDER_KEY_ENV_VARS: &[&str] =
    &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY"];

/// Default hosted rendezvous origin when `[connect] rendezvous_url` is unset.
pub const DEFAULT_CONNECT_RENDEZVOUS_URL: &str = "https://connect.intendant.dev";

/// Case-insensitive HTTP header lookup on a raw request head (`\r\n` or `\n` delimited).
pub fn http_header_value<'a>(header_text: &'a str, header_name: &str) -> Option<&'a str> {
    header_text.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case(header_name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

/// Minimal `application/x-www-form-urlencoded` decoder (`%HH` → byte, `+` → space).
pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = &bytes[i + 1..i + 3];
                match std::str::from_utf8(h)
                    .ok()
                    .and_then(|hs| u8::from_str_radix(hs, 16).ok())
                {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract and URL-decode a single query parameter from an HTTP request line.
pub fn query_param(request_line: &str, key: &str) -> Option<String> {
    let path_and_q = request_line.split_whitespace().nth(1)?;
    let query = path_and_q.split_once('?')?.1;
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        let k = it.next()?;
        let v = it.next().unwrap_or("");
        if url_decode(k) == key {
            return Some(url_decode(v));
        }
    }
    None
}

/// Truncate a string to a maximum byte length, respecting UTF-8 char boundaries.
pub fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }
}

/// SHA-256 digest of `data`.
pub fn sha256_hash(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Lowercase hex encoding of a 32-byte digest.
pub fn hex_encode(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Lowercase hex SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256_hash(data))
}

/// Create a uniquely named 0600 staging file inside `dest_dir`, std-only
/// (safe past `MAX_PATH` on Windows).
pub fn stage_in(dest_dir: &Path) -> io::Result<(std::fs::File, PathBuf)> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = dest_dir.join(format!(".iw-{}-{n:x}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

fn path_parent_or_cwd(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Atomically move a staged file onto `dest_path`, handling cross-device renames.
pub fn persist_staged(temp_path: &Path, dest_path: &Path) -> io::Result<()> {
    match std::fs::rename(temp_path, dest_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            let result = (|| {
                let dest_dir = path_parent_or_cwd(dest_path);
                let mut source = std::fs::File::open(temp_path)?;
                let (mut dest_file, dest_temp_path) = stage_in(dest_dir)?;
                let copied =
                    io::copy(&mut source, &mut dest_file).and_then(|_| dest_file.sync_all());
                drop(dest_file);
                match copied {
                    Ok(()) => std::fs::rename(&dest_temp_path, dest_path).inspect_err(|_| {
                        let _ = std::fs::remove_file(&dest_temp_path);
                    }),
                    Err(err) => {
                        let _ = std::fs::remove_file(&dest_temp_path);
                        Err(err)
                    }
                }
            })();
            let _ = std::fs::remove_file(temp_path);
            result
        }
        Err(err) => {
            let _ = std::fs::remove_file(temp_path);
            Err(err)
        }
    }
}

/// Write `content` to `path` via a unique staged tempfile, sync it, and
/// atomically rename into place.
pub fn atomic_write(path: &Path, content: &[u8]) -> io::Result<()> {
    let stage = |name: &'static str| {
        let path = path.to_path_buf();
        move |e: io::Error| io::Error::new(e.kind(), format!("{name} for {}: {e}", path.display()))
    };
    let parent = path_parent_or_cwd(path);
    std::fs::create_dir_all(parent).map_err(stage("create parent dir"))?;
    let (mut file, temp_path) = stage_in(parent).map_err(stage("create temp file"))?;
    let written = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&temp_path);
        return Err(stage("write temp file")(err));
    }
    persist_staged(&temp_path, path).map_err(stage("persist temp file"))?;
    Ok(())
}

/// Join slash-separated path segments onto a base URL, clearing query/fragment.
pub fn join_url(base_url: &Url, path: &str) -> Result<Url, String> {
    let mut url = base_url.clone();
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| "rendezvous_url cannot be a base URL".to_string())?;
        let base_segments: Vec<String> = base_url
            .path_segments()
            .map(|segments| {
                segments
                    .filter(|segment| !segment.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        segments.clear();
        for segment in base_segments {
            segments.push(&segment);
        }
        for segment in path.split('/').filter(|segment| !segment.is_empty()) {
            segments.push(segment);
        }
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}
