// C ABI of the sweet-fcitx5 static library (see ../src/lib.rs).
#pragma once

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct SweetContext SweetContext;
typedef void (*SweetNotifyFn)(void *user);

enum {
    SWEET_MOD_SHIFT = 1,
    SWEET_MOD_CTRL = 2,
    SWEET_MOD_ALT = 4,
    SWEET_MOD_RELEASE = 8,
    SWEET_MOD_SUPER = 16,
};

enum {
    SWEET_RESULT_CONSUMED = 1,
    SWEET_RESULT_MODE_CHANGED = 2,
};

enum {
    SWEET_SPAN_INPUT = 0,
    SWEET_SPAN_CONVERTED = 1,
    SWEET_SPAN_FOCUSED = 2,
};

bool sweet_init(void);
SweetContext *sweet_context_new(void);
void sweet_context_free(SweetContext *ctx);
void sweet_context_set_notify(SweetContext *ctx, SweetNotifyFn fn, void *user);

uint32_t sweet_process_key(SweetContext *ctx, uint32_t sym, uint32_t unicode, uint32_t mods, bool allow_cloud);
void sweet_reset_modifier_tap(SweetContext *ctx);
bool sweet_apply_live(SweetContext *ctx, bool allow_cloud);
bool sweet_select_candidate(SweetContext *ctx, uint32_t index);
void sweet_commit_all(SweetContext *ctx);
void sweet_reset(SweetContext *ctx);
bool sweet_is_active(SweetContext *ctx);
bool sweet_is_open(SweetContext *ctx);
bool sweet_mode_indicator(SweetContext *ctx);
void sweet_set_open(SweetContext *ctx, bool open);
/* The private mode setting, shown and changed from the status area menu. */
bool sweet_private_mode(SweetContext *ctx);
/* Saves the private mode setting; returns false if only this context uses it. */
bool sweet_set_private_mode(SweetContext *ctx, bool on);
void sweet_set_left_context(SweetContext *ctx, const char *text);
/* Whether the focused field may contribute Alpha feedback; call before each key press. */
void sweet_set_feedback_field(SweetContext *ctx, bool eligible);
/* Marks a password or otherwise private field: conversions are not learned. */
void sweet_set_private(SweetContext *ctx, bool private_field);
/* Sends pending Alpha feedback without waiting for the batch window. */
void sweet_feedback_flush(void);

const char *sweet_commit_text(SweetContext *ctx);
const char *sweet_preedit_text(SweetContext *ctx);
uint32_t sweet_preedit_caret(SweetContext *ctx);
uint32_t sweet_preedit_span_count(SweetContext *ctx);
void sweet_preedit_span(SweetContext *ctx, uint32_t i, uint32_t *start, uint32_t *end, uint32_t *attr);

uint32_t sweet_candidate_count(SweetContext *ctx);
const char *sweet_candidate(SweetContext *ctx, uint32_t i);
int32_t sweet_candidate_cursor(SweetContext *ctx);
uint32_t sweet_candidate_page_start(SweetContext *ctx);
uint32_t sweet_candidate_total(SweetContext *ctx);
uint32_t sweet_candidate_kind(SweetContext *ctx);

typedef struct SweetUiTheme {
    uint8_t bg[3];
    uint8_t text[3];
    uint8_t sub[3];
    uint8_t hover[3];
    uint8_t accent[3];
    uint8_t border[3];
    float bg_alpha;
    float hover_alpha;
    uint8_t panel_padding;
    bool dark;
    bool gaming_mode;
    bool window_fade;
} SweetUiTheme;

void sweet_ui_load_theme(SweetUiTheme *out);

#ifdef __cplusplus
}
#endif
