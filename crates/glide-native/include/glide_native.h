/* glide_native.dll: what Glide Connect (the Windows app) calls besides
 * glide-client's C API (glide.h), which the DLL exports as it is.
 *
 * A session opened with gn_open runs its picture, sound, clipboard and
 * cursor here; the app uses gn_session's GlideSession for everything else
 * (glide_password, glide_wheel, glide_command…). Strings are UTF-8; those
 * returned are freed with glide_string_free. */

#pragma once
#include "glide.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct GlideConn GlideConn;

/* glide.h's GLIDE_EV_* (without GLIDE_EV_CLIPBOARD, handled here), plus: */
/* {"width","height"}: the PC's picture is on screen at this size (the first
 * frame and every change of size). */
#define GN_EV_PICTURE 100
/* {"cursor":HCURSOR}: the cursor to show over the picture; a blank one
 * while the PC hides its pointer. Valid until gn_close. */
#define GN_EV_CURSOR 101

typedef void (*GnEventFn)(void *ctx, uint32_t kind, const char *json);

/* Starts a session. config_json is glide_connect's; its "sound" and
 * "clipboard" also decide what plays and syncs here. on_event runs on
 * Glide's threads. Never NULL. */
GlideConn *gn_open(const char *config_json, GnEventFn on_event, void *ctx);

/* The session for glide_* calls. Valid until gn_close. */
GlideSession *gn_session(GlideConn *c);

/* UI thread: draws into a SwapChainPanel (its IUnknown). An HRESULT. */
int32_t gn_attach(GlideConn *c, void *panel);

/* The panel's size in pixels and its composition scale. */
void gn_resize(GlideConn *c, uint32_t width, uint32_t height, float scale_x, float scale_y);

/* Nothing is drawn while the window can't be seen. */
void gn_visible(GlideConn *c, bool visible);

/* Pointer at (x, y) pixels in the panel. kind: 0 move, 1 press, 2 release;
 * button as for glide_mouse_button. */
void gn_pointer(GlideConn *c, uint32_t kind, uint8_t button, float x, float y);

/* The keyboard goes to the PC while hwnd is the foreground window
 * (capture), or no longer. */
void gn_keyboard(GlideConn *c, intptr_t hwnd, bool capture);

/* Ends and frees the session. Not from inside on_event. */
void gn_close(GlideConn *c);

/* {"frames","skipped","decode_ms","present_ms","decoder"}: frames drawn,
 * frames replaced by a newer one before they could be, the average time
 * from arrival to decoded and from decoded to on screen, and the decoder
 * ("… (Direct3D 11)", "… (software)" or "OpenH264"). */
char *gn_stats(GlideConn *c);

/* Test runs: n times, on a still picture, taps the key (a set-1 scancode)
 * and times the first frame presented after it, then taps undo. Blocks.
 * {"presses","min_ms","median_ms","max_ms"}. */
char *gn_probe(GlideConn *c, uint32_t n, uint16_t key, uint16_t undo);

/* "Windows 11 Pro 24H2": the os sent to PCs. */
char *gn_os_name(void);

/* This computer decodes HEVC, 8- and 10-bit, on its GPU. */
bool gn_hevc_supported(void);

/* Encrypts for this Windows user (DPAPI), as base64; and back. NULL when
 * it can't. */
char *gn_protect(const char *text);
char *gn_unprotect(const char *b64);

/* Daily log files in dir, the last five kept; a line of the app's own. */
void gn_log_to(const char *dir);
void gn_log(const char *message);

/* The refresh rate of the screen hwnd is on, in Hz. */
uint32_t gn_refresh_rate(intptr_t hwnd);

/* Test runs: a PNG of the window as it is on screen; leaving a window out
 * of screen captures (a PC on the same desktop would film itself). */
bool gn_screenshot(intptr_t hwnd, const char *path);
void gn_exclude_from_capture(intptr_t hwnd, bool exclude);

/* The signed manifest (JSON) of a newer Glide Connect on the relay, "{}"
 * when this one is the latest, or NULL when the check failed. Blocks. */
char *gn_update_check(const char *relay);

/* Downloads and checks the setup a manifest names. Blocks. */
bool gn_update_download(const char *manifest_json, const char *path);

#ifdef __cplusplus
}
#endif
