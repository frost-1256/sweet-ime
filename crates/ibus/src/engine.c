// Sweet IME input method engine for IBus.
//
// A thin frontend over the same Rust C ABI as the fcitx5 addon
// (../fcitx5/cpp/sweet_ime.h): key events go to the Rust engine, and the
// commit text, preedit and candidate page it returns are sent to IBus. IBus
// (or GNOME Shell) draws the candidate window, so Sweet IME's own candidate
// window look does not apply here.

#include <ibus.h>
#include <string.h>

#include "sweet_ime.h"

#ifndef SWEET_SETTINGS_PATH
#define SWEET_SETTINGS_PATH "sweet-settings"
#endif

#define SWEET_BUS_NAME "io.github.sweetime.IBus"
#define SWEET_ENGINE_NAME "sweetime"

// IBUS_INPUT_HINT_PRIVATE, which IBus headers before 1.5.26 do not have.
#define SWEET_HINT_PRIVATE (1u << 11)

// A client can send an arbitrarily long surrounding text. Keep only the tail
// so the engine process cannot be made to hold megabytes.
#define MAX_LEFT_CONTEXT 4000

typedef struct {
    IBusEngine parent;
    SweetContext *ctx;
    // Key of this engine in `live_engines`, passed to the live-conversion
    // callback instead of a pointer the engine may outlive.
    guint id;
    IBusPropList *props;
    IBusProperty *mode_prop;
    IBusProperty *roman_prop;
    IBusProperty *direct_prop;
    IBusProperty *private_prop;
    guint purpose;
    guint hints;
} SweetEngine;

typedef struct {
    IBusEngineClass parent;
} SweetEngineClass;

GType sweet_engine_get_type(void);
G_DEFINE_TYPE(SweetEngine, sweet_engine, IBUS_TYPE_ENGINE)
#define SWEET_ENGINE(o) (G_TYPE_CHECK_INSTANCE_CAST((o), sweet_engine_get_type(), SweetEngine))

// Engines by id, used only on the main thread.
static GHashTable *live_engines;
static guint next_engine_id = 1;

static void update_ui(SweetEngine *e);

static gboolean password_field(SweetEngine *e) {
    return e->purpose == IBUS_INPUT_PURPOSE_PASSWORD || e->purpose == IBUS_INPUT_PURPOSE_PIN;
}

// Password, PIN and private fields: nothing typed there is learned, and it
// never goes to a cloud service.
static gboolean private_field(SweetEngine *e) {
    return password_field(e) || (e->hints & SWEET_HINT_PRIVATE) != 0;
}

static gboolean allow_cloud(SweetEngine *e) { return !private_field(e); }

static gboolean is_modifier(guint keyval) {
    return (keyval >= IBUS_KEY_Shift_L && keyval <= IBUS_KEY_Hyper_R) ||
           keyval == IBUS_KEY_ISO_Level3_Shift || keyval == IBUS_KEY_ISO_Level5_Shift ||
           keyval == IBUS_KEY_Mode_switch || keyval == IBUS_KEY_Num_Lock;
}

static void spawn_settings(const char *page) {
    const char *argv[] = {SWEET_SETTINGS_PATH, page ? "--page" : NULL, page, NULL};
    GError *error = NULL;
    if (!g_spawn_async(NULL, (gchar **)argv, NULL, G_SPAWN_SEARCH_PATH, NULL, NULL, NULL, &error)) {
        g_warning("Could not start %s: %s", SWEET_SETTINGS_PATH, error->message);
        g_error_free(error);
    }
}

/// The document text around the caret (free with g_free), when the client
/// reports it. Cursor and anchor are character offsets.
static gchar *surrounding(SweetEngine *e, guint *cursor, guint *anchor) {
    IBusEngine *engine = IBUS_ENGINE(e);
    if (!(engine->client_capabilities & IBUS_CAP_SURROUNDING_TEXT)) {
        return NULL;
    }
    IBusText *t = NULL;
    ibus_engine_get_surrounding_text(engine, &t, cursor, anchor);
    gchar *text = NULL;
    if (t && t->text && g_utf8_validate(t->text, -1, NULL)) {
        text = g_strdup(t->text);
    }
    if (t) {
        g_object_unref(t);
    }
    return text;
}

static void set_left_context(SweetEngine *e) {
    guint cursor = 0, anchor = 0;
    gchar *text = surrounding(e, &cursor, &anchor);
    gchar *left = NULL;
    if (text && cursor <= (guint)g_utf8_strlen(text, -1)) {
        const gchar *end = g_utf8_offset_to_pointer(text, cursor);
        const gchar *start = text;
        if (end - start > MAX_LEFT_CONTEXT) {
            start = end - MAX_LEFT_CONTEXT;
            while (start < end && (*start & 0xC0) == 0x80) {
                start++;
            }
        }
        left = g_strndup(start, end - start);
    }
    sweet_set_left_context(e->ctx, left ? left : "");
    g_free(left);
    g_free(text);
}

/// What process_key_event sets before the engine sees a key.
static void prepare_key(SweetEngine *e) {
    if (!sweet_is_open(e->ctx)) {
        return;
    }
    const gboolean priv = private_field(e);
    // Conversion data is collected only from fcitx5 until the privacy
    // policy covers IBus.
    sweet_set_feedback_field(e->ctx, false);
    sweet_set_private(e->ctx, priv);
    if (priv) {
        sweet_set_left_context(e->ctx, "");
    } else if (!sweet_is_active(e->ctx)) {
        set_left_context(e);
    }
}

/// Deletes the last commit before the caret, once the document shows it is
/// still there, and edits its reading again: as it was (`reopen` FALSE) or
/// without its last key (Backspace on とーkん).
static gboolean take_back_commit(SweetEngine *e, gboolean reopen) {
    guint cursor = 0, anchor = 0;
    g_autofree gchar *document = surrounding(e, &cursor, &anchor);
    if (!document) {
        return FALSE;
    }
    sweet_set_private(e->ctx, private_field(e));
    const char *commit = sweet_undoable_commit(e->ctx);
    if (!commit || !*commit || !g_utf8_validate(commit, -1, NULL)) {
        return FALSE;
    }
    const glong commit_length = g_utf8_strlen(commit, -1);
    const glong document_length = g_utf8_strlen(document, -1);
    if (anchor != cursor || (glong)cursor > document_length || (glong)cursor < commit_length) {
        return FALSE;
    }
    const gchar *begin = g_utf8_offset_to_pointer(document, cursor - commit_length);
    const gchar *end = g_utf8_offset_to_pointer(document, cursor);
    if ((size_t)(end - begin) != strlen(commit) || memcmp(begin, commit, end - begin) != 0) {
        return FALSE;
    }
    if (!(reopen ? sweet_reopen_commit(e->ctx) : sweet_undo_commit(e->ctx))) {
        return FALSE;
    }
    ibus_engine_delete_surrounding_text(IBUS_ENGINE(e), -(gint)commit_length, (guint)commit_length);
    update_ui(e);
    return TRUE;
}

static void update_properties(SweetEngine *e) {
    IBusEngine *engine = IBUS_ENGINE(e);
    const gboolean open = e->ctx && sweet_is_open(e->ctx);
    ibus_property_set_symbol(e->mode_prop, ibus_text_new_from_static_string(open ? "あ" : "A"));
    ibus_property_set_label(e->mode_prop, ibus_text_new_from_static_string(
                                              open ? "入力モード（ローマ字）" : "入力モード（直接入力）"));
    ibus_property_set_state(e->roman_prop, open ? PROP_STATE_CHECKED : PROP_STATE_UNCHECKED);
    ibus_property_set_state(e->direct_prop, open ? PROP_STATE_UNCHECKED : PROP_STATE_CHECKED);
    const gboolean private_mode = e->ctx && sweet_private_mode(e->ctx);
    ibus_property_set_state(e->private_prop, private_mode ? PROP_STATE_CHECKED : PROP_STATE_UNCHECKED);
    ibus_engine_update_property(engine, e->mode_prop);
    ibus_engine_update_property(engine, e->roman_prop);
    ibus_engine_update_property(engine, e->direct_prop);
    ibus_engine_update_property(engine, e->private_prop);
}

/// The mode menu chose ローマ字 (open) or 直接入力.
static void set_mode(SweetEngine *e, gboolean open) {
    if (!e->ctx || sweet_is_open(e->ctx) == open) {
        return;
    }
    // Turning the IME off commits the composition, as the toggle key does.
    sweet_set_open(e->ctx, open);
    update_ui(e);
    update_properties(e);
}

static void update_ui(SweetEngine *e) {
    IBusEngine *engine = IBUS_ENGINE(e);
    SweetContext *ctx = e->ctx;

    const char *commit = sweet_commit_text(ctx);
    if (commit && *commit) {
        ibus_engine_commit_text(engine, ibus_text_new_from_string(commit));
    }

    const char *pre = sweet_preedit_text(ctx);
    if (!pre || !g_utf8_validate(pre, -1, NULL)) {
        pre = "";
    }
    const size_t pre_len = strlen(pre);
    IBusText *preedit = ibus_text_new_from_string(pre);
    const uint32_t spans = sweet_preedit_span_count(ctx);
    for (uint32_t i = 0; i < spans; ++i) {
        uint32_t start = 0, end = 0, attr = 0;
        sweet_preedit_span(ctx, i, &start, &end, &attr);
        if (start > end || end > pre_len) {
            continue;
        }
        const guint from = (guint)g_utf8_pointer_to_offset(pre, pre + start);
        const guint to = (guint)g_utf8_pointer_to_offset(pre, pre + end);
        ibus_text_append_attribute(preedit, IBUS_ATTR_TYPE_UNDERLINE,
                                   attr == SWEET_SPAN_FOCUSED ? IBUS_ATTR_UNDERLINE_DOUBLE
                                                               : IBUS_ATTR_UNDERLINE_SINGLE,
                                   from, to);
    }
    const uint32_t caret = MIN(sweet_preedit_caret(ctx), (uint32_t)pre_len);
    // When focus moves away or the client resets, ibus-daemon or the client
    // commits the shown text, as Windows and the fcitx5 frontend keep it. The
    // engine cannot: ibus-daemon drops a commit sent after focus out, and on
    // reset it has already committed the shown text for most clients.
    ibus_engine_update_preedit_text_with_mode(engine, preedit,
                                              (guint)g_utf8_pointer_to_offset(pre, pre + caret),
                                              pre_len > 0, IBUS_ENGINE_PREEDIT_COMMIT);

    const uint32_t n = sweet_candidate_count(ctx);
    const gboolean suggestion = sweet_candidate_kind(ctx) == 1;
    const int cursor = sweet_candidate_cursor(ctx);
    if (n > 0) {
        IBusLookupTable *table = ibus_lookup_table_new(MIN(n, 16u), 0, !suggestion, FALSE);
        ibus_lookup_table_set_orientation(table, IBUS_ORIENTATION_VERTICAL);
        for (uint32_t i = 0; i < n; ++i) {
            const char *text = sweet_candidate(ctx, i);
            ibus_lookup_table_append_candidate(table, ibus_text_new_from_string(text ? text : ""));
            // Digits type text while predictions are shown, so no labels.
            gchar *label = suggestion ? g_strdup("") : g_strdup_printf("%u", i + 1);
            ibus_lookup_table_set_label(table, i, ibus_text_new_from_string(label));
            g_free(label);
        }
        if (cursor >= 0 && (uint32_t)cursor < n) {
            ibus_lookup_table_set_cursor_pos(table, (guint)cursor);
        }
        ibus_engine_update_lookup_table(engine, table, TRUE);
    } else {
        ibus_engine_hide_lookup_table(engine);
    }

    // The typed keys (konnnitiha) when show_typed_input is on, or else the
    // same footer as the Windows and fcitx5 windows.
    gchar *aux = NULL;
    const char *typed = sweet_typed_input(ctx);
    if (typed && *typed) {
        aux = g_strdup(typed);
    } else if (n > 0) {
        aux = suggestion ? g_strdup("Tab で選択")
                         : g_strdup_printf("%u / %u", sweet_candidate_page_start(ctx) + (guint)MAX(cursor, 0) + 1,
                                           sweet_candidate_total(ctx));
    }
    if (aux) {
        ibus_engine_update_auxiliary_text(engine, ibus_text_new_from_string(aux), TRUE);
        g_free(aux);
    } else {
        ibus_engine_hide_auxiliary_text(engine);
    }
}

/// Main thread: a refined live conversion is ready.
static gboolean apply_live(gpointer id) {
    SweetEngine *e = g_hash_table_lookup(live_engines, id);
    if (e && e->ctx && sweet_apply_live(e->ctx, allow_cloud(e))) {
        update_ui(e);
    }
    return G_SOURCE_REMOVE;
}

/// Worker thread: hands the result to the main loop.
static void on_live_ready(void *id) { g_idle_add(apply_live, id); }

static gboolean sweet_engine_process_key_event(IBusEngine *engine, guint keyval, guint keycode, guint state) {
    (void)keycode;
    SweetEngine *e = SWEET_ENGINE(engine);
    if (!e->ctx || password_field(e)) {
        return FALSE;
    }
    const gboolean release = (state & IBUS_RELEASE_MASK) != 0;
    uint32_t mods = release ? SWEET_MOD_RELEASE : 0;
    if (state & IBUS_SHIFT_MASK) {
        mods |= SWEET_MOD_SHIFT;
    }
    if (state & IBUS_CONTROL_MASK) {
        mods |= SWEET_MOD_CTRL;
    }
    if (state & IBUS_MOD1_MASK) {
        mods |= SWEET_MOD_ALT;
    }
    if (state & (IBUS_SUPER_MASK | IBUS_MOD4_MASK)) {
        mods |= SWEET_MOD_SUPER;
    }
    const uint32_t unicode = ibus_keyval_to_unicode(keyval);
    if (!release && !is_modifier(keyval)) {
        prepare_key(e);
    }
    // Backspace right after committing a reading with letters left in it
    // (とーkん): edit the reading again instead of deleting ん.
    if (!release && keyval == IBUS_KEY_BackSpace && mods == 0 && sweet_backspace_reopens(e->ctx) &&
        take_back_commit(e, TRUE)) {
        return TRUE;
    }
    const uint32_t r = sweet_process_key(e->ctx, keyval, unicode, mods, allow_cloud(e));
    if (!(r & SWEET_RESULT_CONSUMED)) {
        // A key the engine leaves to the app while composing (Ctrl+Left)
        // moves the caret, and GTK3 then resets without committing the shown
        // text. Commit it now, while the client still has focus.
        if (!release && !is_modifier(keyval) && sweet_is_active(e->ctx)) {
            sweet_commit_all(e->ctx);
            update_ui(e);
        }
        return FALSE;
    }
    update_ui(e);
    if (r & SWEET_RESULT_MODE_CHANGED) {
        update_properties(e);
    }
    // Modifier presses go to the client, so send the matching release too.
    return !release;
}

/// Keys the candidate window sends (page and cursor buttons).
static void forward_key(SweetEngine *e, guint keyval) {
    if (e->ctx && (sweet_process_key(e->ctx, keyval, 0, 0, allow_cloud(e)) & SWEET_RESULT_CONSUMED)) {
        update_ui(e);
    }
}

static void sweet_engine_page_up(IBusEngine *engine) { forward_key(SWEET_ENGINE(engine), IBUS_KEY_Page_Up); }
static void sweet_engine_page_down(IBusEngine *engine) { forward_key(SWEET_ENGINE(engine), IBUS_KEY_Page_Down); }
static void sweet_engine_cursor_up(IBusEngine *engine) { forward_key(SWEET_ENGINE(engine), IBUS_KEY_Up); }
static void sweet_engine_cursor_down(IBusEngine *engine) { forward_key(SWEET_ENGINE(engine), IBUS_KEY_Down); }

static void sweet_engine_candidate_clicked(IBusEngine *engine, guint index, guint button, guint state) {
    (void)state;
    SweetEngine *e = SWEET_ENGINE(engine);
    if (!e->ctx || button != 1) {
        return;
    }
    if (index >= sweet_candidate_count(e->ctx)) {
        return;
    }
    // The field may have become private while the candidate window was open.
    sweet_set_private(e->ctx, private_field(e));
    if (sweet_select_candidate(e->ctx, sweet_candidate_page_start(e->ctx) + index)) {
        update_ui(e);
    }
}

/// Focus moved away, the client reset, or the engine was switched: IBus
/// has committed the shown text (IBUS_ENGINE_PREEDIT_COMMIT). Finish the
/// composition so a chosen candidate is learned, without sending the text
/// again.
static void finish_composition(SweetEngine *e) {
    if (!e->ctx) {
        return;
    }
    sweet_reset_modifier_tap(e->ctx);
    if (sweet_is_active(e->ctx)) {
        sweet_commit_all(e->ctx);
        IBusEngine *engine = IBUS_ENGINE(e);
        ibus_engine_hide_preedit_text(engine);
        ibus_engine_hide_lookup_table(engine);
        ibus_engine_hide_auxiliary_text(engine);
    }
}

static void sweet_engine_focus_in(IBusEngine *engine) {
    SweetEngine *e = SWEET_ENGINE(engine);
    if (e->ctx) {
        sweet_reset_modifier_tap(e->ctx);
        sweet_set_private(e->ctx, private_field(e));
    }
    ibus_engine_register_properties(engine, e->props);
    update_properties(e);
    // Ask the client for the text around the caret, which IBus then keeps
    // up to date.
    guint cursor = 0, anchor = 0;
    g_free(surrounding(e, &cursor, &anchor));
}

static void sweet_engine_focus_out(IBusEngine *engine) {
    finish_composition(SWEET_ENGINE(engine));
    // After a minute without typing, keep only the shared, memory-mapped
    // model weights, as an application in the background does on Windows.
    sweet_release_memory_when_idle();
}

static void sweet_engine_reset(IBusEngine *engine) { finish_composition(SWEET_ENGINE(engine)); }

static void sweet_engine_disable(IBusEngine *engine) {
    finish_composition(SWEET_ENGINE(engine));
    sweet_release_memory_when_idle();
}

static void sweet_engine_set_content_type(IBusEngine *engine, guint purpose, guint hints) {
    SweetEngine *e = SWEET_ENGINE(engine);
    e->purpose = purpose;
    e->hints = hints;
    if (e->ctx) {
        const gboolean priv = private_field(e);
        sweet_set_private(e->ctx, priv);
        if (priv) {
            sweet_set_left_context(e->ctx, "");
        }
        if (password_field(e) && sweet_is_active(e->ctx)) {
            sweet_reset(e->ctx);
            ibus_engine_hide_preedit_text(engine);
            ibus_engine_hide_lookup_table(engine);
            ibus_engine_hide_auxiliary_text(engine);
        }
    }
}

static void sweet_engine_property_activate(IBusEngine *engine, const gchar *name, guint state) {
    SweetEngine *e = SWEET_ENGINE(engine);
    if (g_strcmp0(name, "InputMode.Roman") == 0 && state == PROP_STATE_CHECKED) {
        set_mode(e, TRUE);
    } else if (g_strcmp0(name, "InputMode.Direct") == 0 && state == PROP_STATE_CHECKED) {
        set_mode(e, FALSE);
    } else if (g_strcmp0(name, "Private") == 0 && e->ctx) {
        if (!sweet_set_private_mode(e->ctx, !sweet_private_mode(e->ctx))) {
            g_warning("Could not save the private mode setting; it applies to this window only");
        }
        update_properties(e);
    } else if (g_strcmp0(name, "Settings") == 0) {
        spawn_settings(NULL);
    } else if (g_strcmp0(name, "About") == 0) {
        spawn_settings("about");
    }
}

static IBusProperty *property(const char *key, IBusPropType type, const char *label, IBusPropList *sub) {
    return ibus_property_new(key, type, ibus_text_new_from_string(label), NULL, NULL, TRUE, TRUE,
                             PROP_STATE_UNCHECKED, sub);
}

static void sweet_engine_init(SweetEngine *e) {
    e->ctx = sweet_context_new();
    e->id = next_engine_id++;
    if (next_engine_id == 0) {
        next_engine_id = 1;
    }
    g_hash_table_insert(live_engines, GUINT_TO_POINTER(e->id), e);
    if (e->ctx) {
        sweet_context_set_notify(e->ctx, on_live_ready, GUINT_TO_POINTER(e->id));
    }
    e->purpose = IBUS_INPUT_PURPOSE_FREE_FORM;

    // The same entries as the Windows taskbar menu and the fcitx5 status area.
    IBusPropList *modes = ibus_prop_list_new();
    e->roman_prop = property("InputMode.Roman", PROP_TYPE_RADIO, "ローマ字", NULL);
    e->direct_prop = property("InputMode.Direct", PROP_TYPE_RADIO, "直接入力", NULL);
    ibus_prop_list_append(modes, e->roman_prop);
    ibus_prop_list_append(modes, e->direct_prop);
    e->mode_prop = property("InputMode", PROP_TYPE_MENU, "入力モード", modes);
    e->private_prop = property("Private", PROP_TYPE_TOGGLE, "プライベートモード", NULL);
    e->props = g_object_ref_sink(ibus_prop_list_new());
    ibus_prop_list_append(e->props, e->mode_prop);
    ibus_prop_list_append(e->props, e->private_prop);
    ibus_prop_list_append(e->props, property("Settings", PROP_TYPE_NORMAL, "設定", NULL));
    ibus_prop_list_append(e->props, property("About", PROP_TYPE_NORMAL, "Sweet IME について", NULL));
}

static void sweet_engine_destroy(IBusObject *object) {
    SweetEngine *e = SWEET_ENGINE(object);
    if (e->id) {
        g_hash_table_remove(live_engines, GUINT_TO_POINTER(e->id));
        e->id = 0;
    }
    // Waits for a running live-conversion callback, after which none runs.
    g_clear_pointer(&e->ctx, sweet_context_free);
    g_clear_object(&e->props);
    e->mode_prop = NULL;
    e->roman_prop = NULL;
    e->direct_prop = NULL;
    e->private_prop = NULL;
    IBUS_OBJECT_CLASS(sweet_engine_parent_class)->destroy(object);
}

static void sweet_engine_class_init(SweetEngineClass *klass) {
    IBUS_OBJECT_CLASS(klass)->destroy = sweet_engine_destroy;
    IBusEngineClass *engine = IBUS_ENGINE_CLASS(klass);
    engine->process_key_event = sweet_engine_process_key_event;
    engine->focus_in = sweet_engine_focus_in;
    engine->focus_out = sweet_engine_focus_out;
    engine->reset = sweet_engine_reset;
    engine->disable = sweet_engine_disable;
    engine->set_content_type = sweet_engine_set_content_type;
    engine->property_activate = sweet_engine_property_activate;
    engine->candidate_clicked = sweet_engine_candidate_clicked;
    engine->page_up = sweet_engine_page_up;
    engine->page_down = sweet_engine_page_down;
    engine->cursor_up = sweet_engine_cursor_up;
    engine->cursor_down = sweet_engine_cursor_down;
}

static void on_disconnected(IBusBus *bus, gpointer data) {
    (void)bus;
    (void)data;
    ibus_quit();
}

int main(int argc, char **argv) {
    gboolean from_ibus = FALSE;
    const GOptionEntry entries[] = {
        {"ibus", 'i', 0, G_OPTION_ARG_NONE, &from_ibus, "Started by ibus-daemon", NULL},
        {NULL, 0, 0, 0, NULL, NULL, NULL},
    };
    GOptionContext *options = g_option_context_new("- Sweet IME engine for IBus");
    g_option_context_add_main_entries(options, entries, NULL);
    GError *error = NULL;
    if (!g_option_context_parse(options, &argc, &argv, &error)) {
        g_printerr("%s\n", error->message);
        g_error_free(error);
        g_option_context_free(options);
        return 1;
    }
    g_option_context_free(options);

    ibus_init();
    IBusBus *bus = ibus_bus_new();
    if (!ibus_bus_is_connected(bus)) {
        g_printerr("Cannot connect to ibus-daemon\n");
        return 1;
    }
    g_signal_connect(bus, "disconnected", G_CALLBACK(on_disconnected), NULL);

    if (!sweet_init()) {
        g_warning("system.dict not found; Sweet IME will pass keys through");
    }
    live_engines = g_hash_table_new(NULL, NULL);
    IBusFactory *factory = ibus_factory_new(ibus_bus_get_connection(bus));
    ibus_factory_add_engine(factory, SWEET_ENGINE_NAME, sweet_engine_get_type());
    if (from_ibus) {
        ibus_bus_request_name(bus, SWEET_BUS_NAME, 0);
    } else {
        // Run by hand: register the engine without the component file.
        IBusComponent *component = ibus_component_new(SWEET_BUS_NAME, "Sweet IME", "", "MIT", "Sweet IME",
                                                      "https://github.com/frost-1256/sweet-ime", "", "");
        ibus_component_add_engine(component,
                                  ibus_engine_desc_new(SWEET_ENGINE_NAME, "Sweet IME", "Japanese input method",
                                                       "ja", "MIT", "Sweet IME", "", "default"));
        ibus_bus_register_component(bus, component);
        g_object_unref(component);
    }

    // The settings app checks GitHub at most once a day, honors the
    // automatic check setting, and shows a desktop notification.
    if (!g_getenv("SWEET_NO_UPDATE_CHECK")) {
        const char *check[] = {SWEET_SETTINGS_PATH, "--check-update", NULL};
        g_spawn_async(NULL, (gchar **)check, NULL, G_SPAWN_SEARCH_PATH, NULL, NULL, NULL, NULL);
    }

    ibus_main();
    sweet_feedback_flush();
    g_object_unref(factory);
    g_object_unref(bus);
    g_clear_pointer(&live_engines, g_hash_table_unref);
    return 0;
}
