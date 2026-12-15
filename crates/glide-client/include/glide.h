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
    /* {"mic":{"state":"unavailable|ready|in_use","reason":"..."},"camera":{...},
        "camera_format":{"width","height","fps"}|null} */
    GLIDE_EV_DEVICES = 8,
    GLIDE_EV_CAMERA_KEYFRAME = 9, /* {} */
    /* {"adapters":[{"mac":"AA:BB:…","ipv4":"192.168.1.2/24"|null,"wired":bool,"armed":bool}]} */
    GLIDE_EV_WAKE_INFO = 10,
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
    /* "Use all monitors": a frame of extra display `display` (1, 2…). */
    void (*on_display_video)(void *ctx, uint32_t display, const GlideVideoInfo *info, const uint8_t *data, size_t len);
} GlideCallbacks;

/* Callbacks run on Glide's threads. Never returns NULL. */
GlideSession *glide_connect(const char *config_json, GlideCallbacks callbacks);
void glide_password(GlideSession *s, const char *password);
/* Coordinates are normalized to 0...65535 across the remote display. */
void glide_mouse_move(GlideSession *s, uint16_t x, uint16_t y, uint16_t seq);
/* button: 0 left, 1 right, 2 middle, 3 back, 4 forward */
void glide_mouse_button(GlideSession *s, uint8_t button, bool down, uint16_t x, uint16_t y);
/* Pointer input on extra display `display` (1, 2…); 0 is the main display. */
void glide_mouse_move_on(GlideSession *s, uint32_t display, uint16_t x, uint16_t y, uint16_t seq);
void glide_mouse_button_on(GlideSession *s, uint32_t display, uint8_t button, bool down, uint16_t x, uint16_t y);
/* Wheel deltas in Windows units (120 per notch); positive dy scrolls up. */
void glide_wheel(GlideSession *s, int16_t dx, int16_t dy);
/* PC set-1 scancode; 0x100 marks extended (E0) keys. */
void glide_key(GlideSession *s, uint16_t scancode, bool down);
void glide_text(GlideSession *s, const char *text);
void glide_release_all(GlideSession *s);
void glide_lock_keys(GlideSession *s, bool caps, bool num);
/* Also {"extra_displays":[{"width","height","scale_percent","x","y","hz"}]}: one more
   virtual monitor per entry, placed relative to the main display's top-left;
   {"display_keyframe":N} asks for a keyframe of extra display N. */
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

/* The Mac's microphone: interleaved float samples at 48 kHz (1 or 2 channels). */
void glide_mic_push(const GlideSession *s, const float *samples, uint32_t frames, uint32_t channels);
void glide_mic_reset(const GlideSession *s);
/* The Mac's camera: one H.264 frame, Annex B, SPS and PPS before keyframes. */
void glide_camera_frame(const GlideSession *s, const uint8_t *data, size_t len, bool keyframe, uint32_t width, uint32_t height);
/* Must not be called from inside a callback. No callback runs after it returns. */
void glide_free(GlideSession *s);

/* The "files" tunnel: files dropped or pasted on the PC, files copied on the
   PC, and Mac folders shown on the PC as a drive. Events are JSON:
   {"event":"open"}, {"event":"progress","xfer","sent","total"},
   {"event":"done","xfer","place"}, {"event":"fetched","xfer","paths":[...]},
   {"event":"failed","xfer","reason"},
   {"event":"clipboard","token","entries":[{"path","dir","size"}]},
   {"event":"shared","drive","error"}, {"event":"closed","reason"}. */
typedef struct GlideFiles GlideFiles;
typedef void (*GlideFilesEvent)(void *ctx, const char *json);
GlideFiles *glide_files_open(const char *config_json, void *ctx, GlideFilesEvent on_event);
/* paths_json: ["/path", ...]; purpose 0 = drop where the PC's pointer is, 1 = PC clipboard. */
uint32_t glide_files_send(const GlideFiles *f, const char *paths_json, uint32_t purpose);
uint32_t glide_files_fetch(const GlideFiles *f, uint64_t token, const char *dest);
/* folders_json: [{"name","path","read_only"}]; [] stops sharing. */
void glide_files_share(const GlideFiles *f, const char *label, const char *folders_json);
void glide_files_cancel(const GlideFiles *f, uint32_t xfer);
/* Must not be called from inside a callback. No callback runs after it returns. */
void glide_files_free(GlideFiles *f);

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
