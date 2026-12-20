/* Minimal ABI-safe libvpx VP8 encoder shim for intendant-display.
 *
 * Compiled against the host's installed <vpx/vpx_encoder.h> and <vpx/vp8cx.h>
 * so `VPX_ENCODER_ABI_VERSION` and struct layouts always match the linked
 * libvpx (1.12 on Debian, 1.14 on Ubuntu, 1.16 on macOS Homebrew, etc.)
 * without requiring bindgen/libclang at build time.
 */

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <vpx/vp8cx.h>
#include <vpx/vpx_encoder.h>

typedef struct IntendantVpxEnc {
    vpx_codec_ctx_t ctx;
    unsigned int width;
    unsigned int height;
} IntendantVpxEnc;

typedef void (*IntendantVpxPacketCb)(
    void *user_data,
    const uint8_t *data,
    size_t len,
    int64_t pts,
    int is_keyframe
);

int intendant_vpx_enc_new(
    unsigned int width,
    unsigned int height,
    unsigned int bitrate_kbps,
    IntendantVpxEnc **out_enc,
    int *out_stage,
    int *out_cpuused_err
) {
    *out_enc = NULL;
    if (out_stage != NULL) {
        *out_stage = 0;
    }
    if (out_cpuused_err != NULL) {
        *out_cpuused_err = 0;
    }

    vpx_codec_iface_t *iface = vpx_codec_vp8_cx();
    if (iface == NULL) {
        return -1;
    }

    vpx_codec_enc_cfg_t cfg;
    memset(&cfg, 0, sizeof(cfg));
    vpx_codec_err_t err = vpx_codec_enc_config_default(iface, &cfg, 0);
    if (err != VPX_CODEC_OK) {
        if (out_stage != NULL) {
            *out_stage = 1;
        }
        return (int)err;
    }

    cfg.g_w = width;
    cfg.g_h = height;
    cfg.g_timebase.num = 1;
    cfg.g_timebase.den = 1000;
    cfg.rc_target_bitrate = bitrate_kbps;
    cfg.g_threads = 4;
    cfg.g_error_resilient = VPX_ERROR_RESILIENT_DEFAULT;
    cfg.kf_min_dist = 0;
    cfg.kf_max_dist = 30;

    IntendantVpxEnc *enc = (IntendantVpxEnc *)calloc(1, sizeof(IntendantVpxEnc));
    if (enc == NULL) {
        return -2;
    }

    err = vpx_codec_enc_init(&enc->ctx, iface, &cfg, 0);
    if (err != VPX_CODEC_OK) {
        free(enc);
        if (out_stage != NULL) {
            *out_stage = 2;
        }
        return (int)err;
    }

    enc->width = width;
    enc->height = height;

    /* Real-time CPU usage tradeoff: higher = faster encode, lower quality.
     * 6 is the libvpx maximum for VP8. */
    vpx_codec_err_t cpu_err = vpx_codec_control(&enc->ctx, VP8E_SET_CPUUSED, 6);
    if (out_cpuused_err != NULL) {
        *out_cpuused_err = (int)cpu_err;
    }

    *out_enc = enc;
    return 0;
}

int intendant_vpx_enc_encode(
    IntendantVpxEnc *enc,
    const uint8_t *i420,
    int64_t pts,
    uint64_t duration_ms,
    int force_keyframe,
    IntendantVpxPacketCb cb,
    void *user_data
) {
    if (enc == NULL || i420 == NULL || cb == NULL) {
        return -1;
    }

    vpx_image_t image;
    memset(&image, 0, sizeof(image));
    /* vpx_img_wrap takes a non-const pointer for decoder API compatibility,
     * but vpx_codec_encode only reads the plane buffers. */
    if (vpx_img_wrap(
            &image,
            VPX_IMG_FMT_I420,
            enc->width,
            enc->height,
            1,
            (unsigned char *)(uintptr_t)i420) == NULL) {
        return -3;
    }

    vpx_enc_frame_flags_t flags = force_keyframe ? VPX_EFLAG_FORCE_KF : 0;
    vpx_codec_err_t err = vpx_codec_encode(
        &enc->ctx,
        &image,
        (vpx_codec_pts_t)pts,
        (unsigned long)duration_ms,
        flags,
        VPX_DL_REALTIME);
    if (err != VPX_CODEC_OK) {
        return (int)err;
    }

    vpx_codec_iter_t iter = NULL;
    const vpx_codec_cx_pkt_t *pkt = NULL;
    while ((pkt = vpx_codec_get_cx_data(&enc->ctx, &iter)) != NULL) {
        if (pkt->kind != VPX_CODEC_CX_FRAME_PKT) {
            continue;
        }
        int is_key = (pkt->data.frame.flags & VPX_FRAME_IS_KEY) != 0 ? 1 : 0;
        cb(
            user_data,
            (const uint8_t *)pkt->data.frame.buf,
            pkt->data.frame.sz,
            (int64_t)pkt->data.frame.pts,
            is_key);
    }

    return 0;
}

int intendant_vpx_enc_free(IntendantVpxEnc *enc) {
    if (enc == NULL) {
        return 0;
    }
    vpx_codec_err_t err = vpx_codec_destroy(&enc->ctx);
    free(enc);
    return (int)err;
}

const char *intendant_vpx_err_to_string(int err) {
    return vpx_codec_err_to_string((vpx_codec_err_t)err);
}
