//! VP8 encoder backed by libvpx via a minimal ABI-safe C shim (`vp8_shim.c`).
//!
//! Wraps `vpx_codec_*` directly because the upstream `vpx-encode` crate
//! exposes neither `kf_max_dist` (so its keyframes are essentially scene-
//! change driven) nor `VPX_EFLAG_FORCE_KF` (so callers cannot trigger an
//! immediate keyframe when a new peer joins).  Both are required for the
//! display pipeline: the first to bound how long a fresh peer waits during
//! light desktop activity, the second to short-circuit the wait entirely
//! when the bridge knows a peer just attached.
//!
//! Compiling the small C shim against the host's `<vpx/*.h>` headers keeps
//! `VPX_ENCODER_ABI_VERSION` and struct layouts exact across libvpx versions
//! (Debian 1.12, Ubuntu 1.14, macOS Homebrew 1.16) without needing bindgen or
//! libclang at build time.

// The real backend is libvpx via `vp8_shim.c`, which has no Windows build in
// Tier-0 (skipped in `build.rs` on Windows). Everything below is therefore
// compiled only on non-Windows; Windows gets the `Vp8Encoder` stub at the
// bottom of this file whose `new()` returns `Err`. The `mod vp8;` decl and
// `pub use vp8::Vp8Encoder` in `mod.rs` stay unconditional so call sites
// don't need their own cfgs.
#[cfg(not(target_os = "windows"))]
use super::{EncodedPacket, Encoder, PayloadSpec};
#[cfg(not(target_os = "windows"))]
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
#[cfg(not(target_os = "windows"))]
use std::ptr::{self, NonNull};

#[cfg(not(target_os = "windows"))]
#[repr(C)]
struct IntendantVpxEnc {
    _private: [u8; 0],
}

#[cfg(not(target_os = "windows"))]
type PacketCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    data: *const u8,
    len: usize,
    pts: i64,
    is_keyframe: c_int,
);

#[cfg(not(target_os = "windows"))]
extern "C" {
    fn intendant_vpx_enc_new(
        width: c_uint,
        height: c_uint,
        bitrate_kbps: c_uint,
        out_enc: *mut *mut IntendantVpxEnc,
        out_stage: *mut c_int,
        out_cpuused_err: *mut c_int,
    ) -> c_int;

    fn intendant_vpx_enc_encode(
        enc: *mut IntendantVpxEnc,
        i420: *const u8,
        pts: i64,
        duration_ms: u64,
        force_keyframe: c_int,
        cb: PacketCallback,
        user_data: *mut c_void,
    ) -> c_int;

    fn intendant_vpx_enc_free(enc: *mut IntendantVpxEnc) -> c_int;

    fn intendant_vpx_err_to_string(err: c_int) -> *const c_char;
}

#[cfg(not(target_os = "windows"))]
fn vpx_err_string(code: c_int) -> String {
    let ptr = unsafe { intendant_vpx_err_to_string(code) };
    if ptr.is_null() {
        format!("code {code}")
    } else {
        let msg = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
        format!("{msg} (code {code})")
    }
}

/// VP8 encoder configured for low-latency screen capture.
#[cfg(not(target_os = "windows"))]
pub struct Vp8Encoder {
    handle: NonNull<IntendantVpxEnc>,
    width: usize,
    height: usize,
    pts_ms: i64,
    /// Cached canonical payload spec — VP8 has no fmtp variants, so this
    /// is the same for every packet and every VP8 encoder instance.
    /// Stored here so `payload_spec()` can return a reference without
    /// constructing on each call.
    payload_spec: PayloadSpec,
}

// `handle` owns a libvpx codec context that isn't `Send`. The encoder runs on
// a dedicated `std::thread` and is never shared, so transferring ownership
// across threads at construction time is safe.
#[cfg(not(target_os = "windows"))]
unsafe impl Send for Vp8Encoder {}

#[cfg(not(target_os = "windows"))]
impl Vp8Encoder {
    /// Build a VP8 encoder targeting `bitrate_kbps` at `width`×`height`.
    ///
    /// Configuration choices:
    /// * `kf_max_dist = 30` — caps the gap between keyframes at ~1s of
    ///   wall-clock encode at 30fps, so a peer that joins between forced
    ///   keyframes never waits longer than that for a decodable reference.
    /// * `g_threads = 4` — libvpx parallelises tile encode across threads;
    ///   4 is enough to keep up with 1080p30 on a typical multi-core box
    ///   without saturating the host.
    pub fn new(width: u32, height: u32, bitrate_kbps: u32) -> Result<Self, String> {
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err("width and height must be even".to_string());
        }

        let mut raw_handle: *mut IntendantVpxEnc = ptr::null_mut();
        let mut failed_stage: c_int = 0;
        let mut cpuused_err: c_int = 0;

        let err = unsafe {
            intendant_vpx_enc_new(
                width,
                height,
                bitrate_kbps,
                &mut raw_handle,
                &mut failed_stage,
                &mut cpuused_err,
            )
        };
        if err != 0 {
            return Err(match (err, failed_stage) {
                (-1, _) => "vpx_codec_vp8_cx returned null".to_string(),
                (-2, _) => "failed to allocate VP8 encoder context".to_string(),
                (code, 1) => format!("vpx_codec_enc_config_default: {}", vpx_err_string(code)),
                (code, 2) => format!("vpx_codec_enc_init_ver: {}", vpx_err_string(code)),
                (code, _) => format!("intendant_vpx_enc_new: {}", vpx_err_string(code)),
            });
        }
        let handle = NonNull::new(raw_handle)
            .ok_or_else(|| "intendant_vpx_enc_new returned null handle".to_string())?;

        if cpuused_err != 0 {
            eprintln!(
                "[display/encode/vp8] WARN: VP8 realtime CPU tuning failed: {}",
                vpx_err_string(cpuused_err)
            );
        }

        Ok(Self {
            handle,
            width: width as usize,
            height: height as usize,
            pts_ms: 0,
            payload_spec: PayloadSpec::vp8(),
        })
    }
}

#[cfg(not(target_os = "windows"))]
struct EncodeCallbackCtx<'a> {
    out: &'a mut Vec<EncodedPacket>,
    duration_ms: u64,
    payload_spec: &'a PayloadSpec,
}

#[cfg(not(target_os = "windows"))]
unsafe extern "C" fn collect_encoded_packet(
    user_data: *mut c_void,
    data: *const u8,
    len: usize,
    pts: i64,
    is_keyframe: c_int,
) {
    let ctx = &mut *(user_data as *mut EncodeCallbackCtx<'_>);
    let bytes = if len == 0 || data.is_null() {
        Vec::new()
    } else {
        std::slice::from_raw_parts(data, len).to_vec()
    };
    ctx.out.push(EncodedPacket {
        data: bytes,
        pts_ms: pts as u64,
        duration_ms: ctx.duration_ms,
        is_keyframe: is_keyframe != 0,
        payload_spec: ctx.payload_spec.clone(),
    });
}

#[cfg(not(target_os = "windows"))]
impl Encoder for Vp8Encoder {
    fn encode(
        &mut self,
        i420: &[u8],
        duration_ms: u64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>, String> {
        let y_size = self.width * self.height;
        let uv_size = self.width.div_ceil(2) * self.height.div_ceil(2);
        let expected = y_size + 2 * uv_size;
        if i420.len() < expected {
            return Err(format!(
                "I420 buffer too small: {} < {}",
                i420.len(),
                expected,
            ));
        }

        let pts = self.pts_ms;
        self.pts_ms += duration_ms as i64;

        let mut out = Vec::new();
        let mut cb_ctx = EncodeCallbackCtx {
            out: &mut out,
            duration_ms,
            payload_spec: &self.payload_spec,
        };

        let err = unsafe {
            intendant_vpx_enc_encode(
                self.handle.as_ptr(),
                i420.as_ptr(),
                pts,
                duration_ms,
                c_int::from(force_keyframe),
                collect_encoded_packet,
                (&mut cb_ctx as *mut EncodeCallbackCtx<'_>).cast::<c_void>(),
            )
        };
        if err != 0 {
            return Err(match err {
                -3 => "vpx_img_wrap returned null".to_string(),
                code if code < 0 => format!("intendant_vpx_enc_encode failed (code {code})"),
                code => format!("vpx_codec_encode: {}", vpx_err_string(code)),
            });
        }
        Ok(out)
    }

    fn codec_mime(&self) -> &'static str {
        "video/VP8"
    }

    fn payload_spec(&self) -> &PayloadSpec {
        &self.payload_spec
    }
}

#[cfg(not(target_os = "windows"))]
impl Drop for Vp8Encoder {
    fn drop(&mut self) {
        let err = unsafe { intendant_vpx_enc_free(self.handle.as_ptr()) };
        if err != 0 {
            eprintln!(
                "[display/encode/vp8] vpx_codec_destroy: {}",
                vpx_err_string(err)
            );
        }
    }
}

#[cfg(all(test, not(target_os = "windows")))]
mod tests {
    use super::*;

    #[test]
    fn vp8_shim_encodes_keyframes_and_rejects_invalid_inputs() {
        assert!(Vp8Encoder::new(63, 64, 200).is_err());

        let mut enc = Vp8Encoder::new(64, 64, 200).expect("VP8 encoder init must succeed");
        assert_eq!(enc.codec_mime(), "video/VP8");

        let y_size = 64 * 64;
        let uv_size = 32 * 32;
        let i420 = vec![128u8; y_size + 2 * uv_size];

        // Short buffer must be rejected before crossing FFI.
        assert!(enc.encode(&i420[..10], 33, false).is_err());

        let pkts0 = enc
            .encode(&i420, 33, false)
            .expect("first frame encode must succeed");
        assert!(!pkts0.is_empty());
        assert!(pkts0[0].is_keyframe);
        assert!(!pkts0[0].data.is_empty());
        assert_eq!(pkts0[0].pts_ms, 0);

        let pkts1 = enc
            .encode(&i420, 33, true)
            .expect("forced keyframe encode must succeed");
        assert!(!pkts1.is_empty());
        assert!(pkts1[0].is_keyframe);
        assert_eq!(pkts1[0].pts_ms, 33);
    }
}

// ---------------------------------------------------------------------------
// Windows stub
// ---------------------------------------------------------------------------

/// Windows placeholder for the libvpx-backed VP8 encoder.
///
/// libvpx (`vp8_shim.c`) is deferred on Windows (Tier-0), so there is
/// no software VP8 backend yet. The struct is uninhabitable in practice:
/// [`Vp8Encoder::new`] always returns `Err`, so the `Encoder` impl below
/// is never actually invoked. It exists only so `Box<dyn Encoder>` call
/// sites and `pub use vp8::Vp8Encoder` keep type-checking on Windows.
#[cfg(target_os = "windows")]
pub struct Vp8Encoder {
    payload_spec: super::PayloadSpec,
}

#[cfg(target_os = "windows")]
impl Vp8Encoder {
    /// Always fails on Windows — no libvpx backend in Tier-0.
    pub fn new(_width: u32, _height: u32, _bitrate_kbps: u32) -> Result<Self, String> {
        Err("VP8 (libvpx) encoding is not yet implemented on Windows".to_string())
    }
}

#[cfg(target_os = "windows")]
impl super::Encoder for Vp8Encoder {
    fn encode(
        &mut self,
        _i420: &[u8],
        _duration_ms: u64,
        _force_keyframe: bool,
    ) -> Result<Vec<super::EncodedPacket>, String> {
        // Unreachable: no instance can be constructed (see `new`). Return
        // an error rather than panicking to honor the no-panic contract.
        Err("VP8 encoding is not available on Windows".to_string())
    }

    fn codec_mime(&self) -> &'static str {
        super::MIME_TYPE_VP8
    }

    fn payload_spec(&self) -> &super::PayloadSpec {
        &self.payload_spec
    }
}
