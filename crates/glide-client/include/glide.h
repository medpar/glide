/* Glide client C API (implemented in Rust, crates/glide-client/src/ffi.rs). */
#ifndef GLIDE_H
#define GLIDE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct GlideSession GlideSession;

enum {
    GLIDE_EV_STATUS = 1,       /* {"stage":"reaching|securing|need_password|pairing","wrong":bool} */
    GLIDE_EV_CONNECTED = 2,    /* {"host":HostInfo,"host_key":b64,"paired_now":bool} */
    GLIDE_EV_HOST_INFO = 3,    /* HostInfo */
    GLIDE_EV_CLIPBOARD = 4,    /* {"items":[{"kind":"text|html|rtf|png","data":b64}]} */
    GLIDE_EV_STATS = 5,        /* {"path","rtt_ms","latency_ms","fps","kbps","host":{...}} */
    GLIDE_EV_PATH = 6,         /* {"path":"relay|lan|internet"} */
    GLIDE_EV_DISCONNECTED = 7, /* {"code":"...","message":"..."} */
};

enum {
    GLIDE_FRAME_KEYFRAME = 1,
    GLIDE_FRAME_REFINE = 2,
    GLIDE_FRAME_FULL_RANGE = 4,
    GLIDE_FRAME_TEN_BIT = 8,
};

enum {
    GLIDE_CLIP_TEXT = 0,
    GLIDE_CLIP_HTML = 1,
    GLIDE_CLIP_RTF = 2,
    GLIDE_CLIP_PNG = 3,
};

typedef struct GlideClipItem {
    uint32_t kind;
    const uint8_t *data;
    size_t len;
} GlideClipItem;

enum {
    GLIDE_CODEC_H264 = 0,
    GLIDE_CODEC_HEVC = 1,
};

typedef struct GlideVideoInfo {
    uint32_t frame_id;
    uint32_t flags;
    uint32_t codec;
    uint32_t width;
    uint32_t height;
    uint64_t capture_us;
    uint32_t encode_us;
    int64_t latency_us; /* capture-to-arrival estimate, -1 while unknown */
} GlideVideoInfo;

typedef struct GlideCallbacks {
    void *ctx;
    void (*on_event)(void *ctx, uint32_t kind, const char *json);
    /* Annex-B access unit. Data is only valid during the call. */
    void (*on_video)(void *ctx, const GlideVideoInfo *info, const uint8_t *data, size_t len);
    /* rgba is NULL when only position/visibility changed for a known shape id. */
    void (*on_cursor)(void *ctx, uint64_t id, bool visible, const uint8_t *rgba, uint32_t w, uint32_t h,
                      uint32_t hot_x, uint32_t hot_y);
} GlideCallbacks;

/* Callbacks run on Glide's threads. Never returns NULL. */
GlideSession *glide_connect(const char *config_json, GlideCallbacks callbacks);
void glide_password(GlideSession *s, const char *password);
/* Coordinates are normalized to 0...65535 across the remote display. */
void glide_mouse_move(GlideSession *s, uint16_t x, uint16_t y, uint16_t seq);
/* button: 0 left, 1 right, 2 middle, 3 back, 4 forward */
void glide_mouse_button(GlideSession *s, uint8_t button, bool down, uint16_t x, uint16_t y);
/* Wheel deltas in Windows units (120 per notch); positive dy scrolls up. */
void glide_wheel(GlideSession *s, int16_t dx, int16_t dy);
/* PC set-1 scancode; 0x100 marks extended (E0) keys. */
void glide_key(GlideSession *s, uint16_t scancode, bool down);
void glide_text(GlideSession *s, const char *text);
void glide_release_all(GlideSession *s);
void glide_lock_keys(GlideSession *s, bool caps, bool num);
void glide_command(GlideSession *s, const char *command_json);
/* Send clipboard items directly in binary (no JSON/base64 overhead). */
void glide_send_clipboard(GlideSession *s, const GlideClipItem *items, size_t count);
void glide_disconnect(GlideSession *s);

/* PC audio, decoded and buffered: fill `frames` samples per channel at 48 kHz.
   Real-time safe (never blocks); writes silence when nothing is ready.
   Returns the number of frames that held real audio. */
uint32_t glide_audio_pull(const GlideSession *s, float *left, float *right, uint32_t frames);
typedef struct {
    uint64_t packets;
    uint64_t played_frames;
    uint64_t underruns;
    float buffered_ms;
} GlideAudioStats;
GlideAudioStats glide_audio_stats(const GlideSession *s);
/* Must not be called from inside a callback. No callback runs after it returns. */
void glide_free(GlideSession *s);

/* Run as ssh's ProxyCommand: the SSH connection on stdin/stdout, to the PC in
   `config_json` (as for glide_connect). Blocks until it ends; messages go to
   stderr. Returns the exit status for the process. */
int32_t glide_ssh_proxy(const char *config_json);

char *glide_generate_identity(void);
char *glide_fingerprint(const char *key_b64);
void glide_string_free(char *s);
const char *glide_version(void);
const char *glide_default_relay(void);

#ifdef __cplusplus
}
#endif

#endif
