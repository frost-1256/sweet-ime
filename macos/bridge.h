#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct Context SweetContext;

bool sweet_macos_load(const char *dictionary);
SweetContext *sweet_macos_new(void);
void sweet_macos_free(SweetContext *context);
void sweet_macos_activate(SweetContext *context);
bool sweet_macos_key(SweetContext *context, uint16_t vk, uint32_t character, uint8_t modifiers);
bool sweet_macos_modifier(SweetContext *context, uint16_t vk, bool pressed, bool alone);
bool sweet_macos_enabled(const SweetContext *context);
void sweet_macos_set_enabled(SweetContext *context, bool enabled);
bool sweet_macos_private_mode(SweetContext *context);
bool sweet_macos_set_private_mode(SweetContext *context, bool on);
bool sweet_macos_request_settings_page(const char *page);
bool sweet_macos_select(SweetContext *context, size_t row);
void sweet_macos_finish(SweetContext *context, bool commit);
const char *sweet_macos_snapshot(SweetContext *context);
bool sweet_macos_live_pending(const SweetContext *context);
bool sweet_macos_apply_live(SweetContext *context);
void sweet_macos_set_notify(SweetContext *context, void (*callback)(void *), void *user);

/* Settings window of the OS X 10.9 build (crates/macos/src/mavericks.rs). */
bool sweet_macos_get_flag(const char *key, bool *value);
bool sweet_macos_set_flag(const char *key, bool on);
int64_t sweet_macos_learned_count(void);
bool sweet_macos_forget_learning(void);
const char *sweet_macos_version(void);
