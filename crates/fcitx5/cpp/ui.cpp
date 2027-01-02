// Sweet UI: custom animated fcitx5 UserInterface addon.
//
// Draws a Fluent-style candidate window with Cairo + Pango featuring:
// - Per-pixel ARGB rounded corners, drop shadow, and user-theme background opacity
// - 90 ms fade-in animation and 70 ms cubic ease-out selection highlight slide
// - Optional animated rainbow border (gaming_mode)
// - Wayland ext-background-effect-v1 compositor blur when translucent
// - Direct theme sync from Sweet IME's config.txt + user_theme.txt
// - Wayland (wlr-layer-shell-v1 + double-buffered wl_shm) and X11/XCB backends

#include <cairo/cairo.h>
#include <pango/pangocairo.h>

#include <limits>

#include <fcitx-utils/event.h>
#include <fcitx-utils/log.h>
#include <fcitx-utils/macros.h>
#include <fcitx/addonfactory.h>
#include <fcitx/addoninstance.h>
#include <fcitx/addonmanager.h>
#include <fcitx/candidatelist.h>
#include <fcitx/inputcontext.h>
#include <fcitx/inputpanel.h>
#include <fcitx/instance.h>
#include <fcitx/text.h>
#include <fcitx/userinterface.h>
#include <fcitx/userinterfacemanager.h>
#include "segments.h"

#ifdef SWEET_HAVE_WAYLAND
#include <fcitx-utils/misc.h>
#include <fcitx-utils/signals.h>
#include <linux/input-event-codes.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>
#include <wayland_public.h>
#include "ext-background-effect-v1-client-protocol.h"
#include "fractional-scale-v1-client-protocol.h"
#include "input-method-unstable-v1-client-protocol.h"
#include "input-method-unstable-v2-client-protocol.h"
#include "viewporter-client-protocol.h"
#define namespace wl_namespace
#include "wlr-layer-shell-unstable-v1-client-protocol.h"
#undef namespace

// Upstream fcitx5 does not install waylandim_public.h / Fcitx5ModuleWaylandIM
// in standard packages, so declare the header-only addon call signature directly
// (matching src/frontend/waylandim/waylandim_public.h).
namespace fcitx::wayland {
class ZwpInputMethodV2;
}
FCITX_ADDON_DECLARE_FUNCTION(
    WaylandIMModule, getInputMethodV2,
    fcitx::wayland::ZwpInputMethodV2 *(fcitx::InputContext *));
#endif

#ifdef SWEET_HAVE_XCB
#include <xcb/xcb.h>
#include <xcb_public.h>
#endif

#ifdef SWEET_HAVE_NOTIFICATIONITEM
#include <notificationitem_public.h>
#endif

#ifndef SWEET_HAVE_OVERLAY_MESSAGE
#include <dlfcn.h>
#endif

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <memory>
#include <string>
#include <sys/stat.h>
#include <unordered_map>
#include <vector>

#include "sweet_ime.h"

namespace {

FCITX_DEFINE_LOG_CATEGORY(sweet_ui_log, "sweetui");
#define SWEETUI_DEBUG() FCITX_LOGC(sweet_ui_log, Debug)
#define SWEETUI_WARN() FCITX_LOGC(sweet_ui_log, Warn)

using Clock = std::chrono::steady_clock;

// The input method information, such as the mode after a switch. fcitx5
// 5.1.22 shows it as the overlay message of the input panel instead of aux up.
std::string overlayMessage(const fcitx::InputPanel &panel) {
#ifdef SWEET_HAVE_OVERLAY_MESSAGE
    return panel.overlayMessage().toString();
#else
    // Built against older headers, as the release packages are: look the
    // accessor up in the running fcitx5, so a newer fcitx5 still shows the
    // message. A const member function takes `this` as its first argument.
    using Accessor = const fcitx::Text &(*)(const fcitx::InputPanel *);
    static const auto accessor = reinterpret_cast<Accessor>(
        dlsym(RTLD_DEFAULT, "_ZNK5fcitx10InputPanel14overlayMessageEv"));
    return accessor ? accessor(&panel).toString() : std::string();
#endif
}

constexpr double FADE_MS = 90.0;
constexpr double FADE_OUT_MS = 90.0;
constexpr double SLIDE_MS = 70.0;
constexpr double RESIZE_MS = 110.0;
constexpr double REFADE_AFTER_MS = 600.0;
constexpr double SHADOW_PAD = 6.0;
constexpr double MIN_PANEL_W = 148.0;
// A panel with only aux up, such as the input mode after a switch, is a small
// badge around the text, like the mode indicator on Windows.
constexpr double INDICATOR_PAD_V = 4.0;
constexpr double INDICATOR_PAD_H = 8.0;

struct RectF {
    double x = 0.0;
    double y = 0.0;
    double w = 0.0;
    double h = 0.0;

    bool contains(double px, double py) const {
        return px >= x && px <= x + w && py >= y && py <= y + h;
    }

    bool approxEqual(const RectF &o) const {
        return std::fabs(x - o.x) < 0.5 && std::fabs(y - o.y) < 0.5 &&
               std::fabs(w - o.w) < 0.5 && std::fabs(h - o.h) < 0.5;
    }
};

struct CandidateItem {
    std::string label;
    std::string text;
};

// One segment of the conversion, as the engine split the preedit.
struct PreeditRun {
    std::string text;
    bool focused = false;
};

struct PanelSnapshot {
    std::string preedit;
    // The conversion's segments while converting (one has the focus), from
    // the preedit or the client preedit. Clients often draw the client
    // preedit with one underline, so the window can show the boundaries.
    std::vector<PreeditRun> segments;
    std::string aux_up;
    std::string aux_down;
    std::vector<CandidateItem> items;
    int cursor = -1;
    bool visible = false;
    // Where the shown page sits in the whole candidate list, from the
    // engine addon's property (see segments.h). Without it the page
    // indicator falls back to the aux down text as provided.
    bool has_page_info = false;
    int page_start = 0;
    // Candidates per page as the engine cut this page (segments.h).
    int page_size = 0;
    int total = 0;
    bool suggestion = false;
};

struct ClassicUIPrefs {
    std::string font = "Sans 11";
    bool vertical = true;
};

ClassicUIPrefs readClassicUIPrefs() {
    ClassicUIPrefs prefs;
    const char *xdg = std::getenv("XDG_CONFIG_HOME");
    std::string path;
    if (xdg && xdg[0] == '/') {
        path = std::string(xdg) + "/fcitx5/conf/classicui.conf";
    } else if (const char *home = std::getenv("HOME")) {
        path = std::string(home) + "/.config/fcitx5/conf/classicui.conf";
    } else {
        return prefs;
    }
    std::ifstream in(path);
    std::string line;
    while (std::getline(in, line)) {
        auto trim = [](std::string s) {
            auto a = s.find_first_not_of(" \t\r\n");
            if (a == std::string::npos) return std::string();
            auto b = s.find_last_not_of(" \t\r\n");
            return s.substr(a, b - a + 1);
        };
        line = trim(line);
        if (line.empty() || line[0] == '#') continue;
        if (line.front() == '[' && line.back() == ']') break;
        auto eq = line.find('=');
        if (eq == std::string::npos) continue;
        std::string key = trim(line.substr(0, eq));
        std::string val = trim(line.substr(eq + 1));
        if (val.size() >= 2 && val.front() == '"' && val.back() == '"') {
            val = val.substr(1, val.size() - 2);
        }
        if (key == "Font" && !val.empty()) {
            prefs.font = val;
        } else if (key == "Vertical Candidate List") {
            prefs.vertical = (val == "True" || val == "true" || val == "1");
        }
    }
    return prefs;
}

// The display form of a candidate's number label, chosen by the
// candidate_number_label_style setting (SweetUiTheme::number_label_style).
// Style 0 keeps the label as provided ("1. "); an empty label (shown
// for predictions) stays empty in every style.
std::string displayLabel(const std::string &label, uint32_t style, bool vertical) {
    if (!vertical || label.empty() || style == 0) return label;
    if (style == 3) return std::string();
    // The number the provided label starts with ("1. " -> 1).
    int n = 0;
    size_t digits = 0;
    while (digits < label.size() && digits < 9 && label[digits] >= '0' && label[digits] <= '9') {
        n = n * 10 + (label[digits] - '0');
        ++digits;
    }
    if (digits == 0 || (digits < label.size() && label[digits] >= '0' && label[digits] <= '9')) {
        return label;
    }
    if (style == 1) return "[" + std::to_string(n) + "]";
    if (style == 2) {
        static constexpr const char *kCircled[] = {
            "\u2460", "\u2461", "\u2462", "\u2463", "\u2464",
            "\u2465", "\u2466", "\u2467", "\u2468",
        };
        if (n >= 1 && n <= 9) return kCircled[n - 1];
        return label;
    }
    return label;
}

void roundedRectPath(cairo_t *cr, double x, double y, double w, double h, double r) {
    if (w <= 0.0 || h <= 0.0) return;
    r = std::clamp(r, 0.0, std::min(w, h) * 0.5);
    constexpr double deg = M_PI / 180.0;
    cairo_new_sub_path(cr);
    cairo_arc(cr, x + w - r, y + r, r, -90.0 * deg, 0.0);
    cairo_arc(cr, x + w - r, y + h - r, r, 0.0, 90.0 * deg);
    cairo_arc(cr, x + r, y + h - r, r, 90.0 * deg, 180.0 * deg);
    cairo_arc(cr, x + r, y + r, r, 180.0 * deg, 270.0 * deg);
    cairo_close_path(cr);
}

void hsvToRgb(double h, double s, double v, double &r, double &g, double &b) {
    h = std::fmod(h, 1.0);
    if (h < 0.0) h += 1.0;
    const double c = v * s;
    const double x = c * (1.0 - std::fabs(std::fmod(h * 6.0, 2.0) - 1.0));
    const double m = v - c;
    double rp = 0, gp = 0, bp = 0;
    const int seg = static_cast<int>(h * 6.0) % 6;
    switch (seg) {
        case 0: rp = c; gp = x; bp = 0; break;
        case 1: rp = x; gp = c; bp = 0; break;
        case 2: rp = 0; gp = c; bp = x; break;
        case 3: rp = 0; gp = x; bp = c; break;
        case 4: rp = x; gp = 0; bp = c; break;
        default: rp = c; gp = 0; bp = x; break;
    }
    r = rp + m;
    g = gp + m;
    b = bp + m;
}

// The conversion's segments for the preedit `text`. The engine addon keeps
// them in an input context property: fcitx5 normalizes the client preedit,
// merging adjacent segments with the same format. Without the property, or
// when it is stale, the runs of `text` are used (the plain preedit is not
// normalized). Returns nothing while not converting (no focused segment) or
// with a single segment, whose boundaries the preedit already shows.
std::vector<PreeditRun> conversionSegments(fcitx::InputContext *ic, const fcitx::Text &text) {
    std::vector<PreeditRun> runs;
    const std::string whole = text.toString();
    if (auto *property = ic->property(sweetime::kSegmentsProperty)) {
        const auto &segments = static_cast<sweetime::SegmentsProperty *>(property)->segments;
        std::string joined;
        for (const auto &segment : segments) joined += segment.text;
        if (joined == whole) {
            for (const auto &segment : segments) {
                if (!segment.text.empty()) runs.push_back({segment.text, segment.focused});
            }
        }
    }
    if (runs.empty()) {
        for (int i = 0; i < static_cast<int>(text.size()); ++i) {
            if (text.stringAt(i).empty()) continue;
            runs.push_back(
                {text.stringAt(i), text.formatAt(i).test(fcitx::TextFormatFlag::HighLight)});
        }
    }
    const bool focus =
        std::any_of(runs.begin(), runs.end(), [](const PreeditRun &run) { return run.focused; });
    if (!focus || runs.size() < 2) runs.clear();
    return runs;
}

// Gradient direction codes (SweetUiTheme::*_direction): 0 vertical,
// 1 horizontal, 2 diagonal. Fills the endpoints of a linear gradient
// across the rect in that direction.
void gradientEndpoints(double x, double y, double w, double h, uint32_t direction,
                       double &x0, double &y0, double &x1, double &y1) {
    x0 = x;
    y0 = y;
    if (direction == 0) {
        x1 = x;
        y1 = y + h;
    } else if (direction == 1) {
        x1 = x + w;
        y1 = y;
    } else {
        x1 = x + w;
        y1 = y + h;
    }
}

// A two-stop linear gradient from one theme colour to another.
cairo_pattern_t *twoStopGradient(double x, double y, double w, double h, uint32_t direction,
                                 const uint8_t from[3], double fromAlpha,
                                 const uint8_t to[3], double toAlpha) {
    double x0, y0, x1, y1;
    gradientEndpoints(x, y, w, h, direction, x0, y0, x1, y1);
    cairo_pattern_t *pat = cairo_pattern_create_linear(x0, y0, x1, y1);
    cairo_pattern_add_color_stop_rgba(pat, 0.0, from[0] / 255.0, from[1] / 255.0,
                                      from[2] / 255.0, fromAlpha);
    cairo_pattern_add_color_stop_rgba(pat, 1.0, to[0] / 255.0, to[1] / 255.0, to[2] / 255.0,
                                      toAlpha);
    return pat;
}

double easeOutCubic(double t) {
    t = std::clamp(t, 0.0, 1.0);
    const double u = 1.0 - t;
    return 1.0 - u * u * u;
}

class SweetPanelRenderer {
public:
    SweetPanelRenderer() { reloadConfig(); }
    ~SweetPanelRenderer() {
        if (measureLayout_) g_object_unref(measureLayout_);
        if (measureCr_) cairo_destroy(measureCr_);
        if (measureSurf_) cairo_surface_destroy(measureSurf_);
        if (bgImage_) cairo_surface_destroy(bgImage_);
        if (supplementDesc_) pango_font_description_free(supplementDesc_);
        if (readingDesc_) pango_font_description_free(readingDesc_);
        if (smallDesc_) pango_font_description_free(smallDesc_);
        if (fontDesc_) pango_font_description_free(fontDesc_);
    }
    SweetPanelRenderer(const SweetPanelRenderer &) = delete;
    SweetPanelRenderer &operator=(const SweetPanelRenderer &) = delete;

    void reloadConfig() {
        sweet_ui_load_theme(&theme_);
        prefs_ = readClassicUIPrefs();
        lastConfigReload_ = Clock::now();
        if (snap_.visible) {
            measure();
            sizeFromW_ = static_cast<double>(width_);
            sizeFromH_ = static_cast<double>(height_);
            sizeToW_ = static_cast<double>(width_);
            sizeToH_ = static_cast<double>(height_);
            sizeStart_ = lastConfigReload_ -
                         std::chrono::milliseconds(static_cast<long long>(RESIZE_MS));
            if (snap_.cursor >= 0 && snap_.cursor < static_cast<int>(itemRects_.size())) {
                slideFrom_ = itemRects_[snap_.cursor];
                slideTo_ = itemRects_[snap_.cursor];
            }
        }
    }

    void maybeReloadConfig() {
        const auto elapsed = std::chrono::duration_cast<std::chrono::milliseconds>(
                                 Clock::now() - lastConfigReload_)
                                 .count();
        if (elapsed >= 500) {
            sweet_ui_load_theme(&theme_);
            prefs_ = readClassicUIPrefs();
            lastConfigReload_ = Clock::now();
        }
    }

    void updateData(const PanelSnapshot &next) {
        const auto now = Clock::now();
        maybeReloadConfig();

        if (!next.visible) {
            if (fadingOut_) {
                tickFadeOut(now);
                return;
            }
            if (snap_.visible && appearanceMode() != 1 && width_ > 0 && height_ > 0) {
                fadeOutFrom_ = currentFade(now);
                fadeOutStart_ = now;
                fadingOut_ = true;
                hoverIndex_ = -1;
                return;
            }
            if (snap_.visible) {
                hiddenAt_ = now;
            }
            snap_ = next;
            itemRects_.clear();
            hoverIndex_ = -1;
            return;
        }

        const bool wasFadingOut = fadingOut_;
        fadingOut_ = false;
        const bool wasVisible = snap_.visible && !wasFadingOut;
        const int prevCursor = snap_.cursor;
        const int prevWidth = width_;
        const auto oldSize = currentSize(now);
        const RectF oldHighlight = currentHighlightRect(now);

        snap_ = next;

        // Keep the width steady while a preedit changes, but never stretch the
        // compact mode badge to the previous candidate window's width (#155).
        const bool keepMinWidth =
            wasVisible && snap_.cursor < 0 && prevCursor < 0 && !indicatorOnly();
        measure();
        if (keepMinWidth && width_ < prevWidth) {
            width_ = prevWidth;
            if (theme_.max_width > 0) {
                width_ = std::min(width_, static_cast<int>(theme_.max_width));
            }
        }

        if (!wasVisible) {
            sizeFromW_ = static_cast<double>(width_);
            sizeFromH_ = static_cast<double>(height_);
            sizeToW_ = static_cast<double>(width_);
            sizeToH_ = static_cast<double>(height_);
            sizeStart_ = now - std::chrono::milliseconds(static_cast<long long>(RESIZE_MS));
            const auto sinceHidden =
                std::chrono::duration_cast<std::chrono::milliseconds>(now - hiddenAt_).count();
            const bool skipFade =
                appearanceMode() == 1 || wasFadingOut ||
                sinceHidden < static_cast<long long>(REFADE_AFTER_MS);
            fadeStart_ = skipFade
                             ? (now - std::chrono::milliseconds(static_cast<long long>(FADE_MS)))
                             : now;
            if (snap_.cursor >= 0 && snap_.cursor < static_cast<int>(itemRects_.size())) {
                slideFrom_ = itemRects_[snap_.cursor];
                slideTo_ = itemRects_[snap_.cursor];
            }
            slideStart_ = now - std::chrono::milliseconds(static_cast<long long>(SLIDE_MS));
        } else {
            const double targetW = static_cast<double>(width_);
            const double targetH = static_cast<double>(height_);
            if (std::fabs(targetW - sizeToW_) > 0.5 || std::fabs(targetH - sizeToH_) > 0.5) {
                sizeFromW_ = oldSize.first;
                sizeFromH_ = oldSize.second;
                sizeToW_ = targetW;
                sizeToH_ = targetH;
                sizeStart_ = now;
            }
            if (snap_.cursor >= 0 && snap_.cursor < static_cast<int>(itemRects_.size())) {
                const RectF target = itemRects_[snap_.cursor];
                // Keep an in-progress slide intact if the target geometry has not changed.
                if (!theme_.highlight_slide) {
                    slideFrom_ = target;
                    slideTo_ = target;
                    slideStart_ =
                        now - std::chrono::milliseconds(static_cast<long long>(SLIDE_MS));
                } else if (!target.approxEqual(slideTo_)) {
                    if (oldHighlight.w > 0.0 && oldHighlight.h > 0.0) {
                        slideFrom_ = oldHighlight;
                        slideTo_ = target;
                        slideStart_ = now;
                    } else {
                        slideFrom_ = target;
                        slideTo_ = target;
                    }
                }
            }
        }
    }

    void tickFadeOut(Clock::time_point now) {
        if (!fadingOut_) return;
        const double elapsed =
            std::chrono::duration<double, std::milli>(now - fadeOutStart_).count();
        if (elapsed >= FADE_OUT_MS) {
            fadingOut_ = false;
            snap_.visible = false;
            itemRects_.clear();
            hoverIndex_ = -1;
            hiddenAt_ = now;
        }
    }

    void hideImmediate() {
        if (snap_.visible || fadingOut_) {
            hiddenAt_ = Clock::now();
        }
        fadingOut_ = false;
        snap_.visible = false;
        itemRects_.clear();
        hoverIndex_ = -1;
    }

    bool setHover(double x, double y) {
        if (fadingOut_) return false;
        int found = -1;
        for (size_t i = 0; i < itemRects_.size(); ++i) {
            if (itemRects_[i].contains(x, y)) {
                found = static_cast<int>(i);
                break;
            }
        }
        if (found != hoverIndex_) {
            hoverIndex_ = found;
            return true;
        }
        return false;
    }

    int hitTest(double x, double y) const {
        if (fadingOut_) return -1;
        for (size_t i = 0; i < itemRects_.size(); ++i) {
            if (itemRects_[i].contains(x, y)) {
                return static_cast<int>(i);
            }
        }
        return -1;
    }

    bool needsAnimation() const {
        if (fadingOut_) return true;
        if (!snap_.visible) return false;
        // A rainbow speed of 0 is a static border: no constant animation.
        if (theme_.gaming_mode && theme_.rainbow_speed > 0.0f) return true;
        const auto now = Clock::now();
        const double fadeMs =
            std::chrono::duration<double, std::milli>(now - fadeStart_).count();
        const double slideMs =
            std::chrono::duration<double, std::milli>(now - slideStart_).count();
        const bool pendingTargetSize =
            width_ > 0 && height_ > 0 &&
            (lastPresentedW_ != width_ || lastPresentedH_ != height_);
        return (appearanceMode() != 1 && fadeMs < FADE_MS) ||
               (theme_.highlight_slide && slideMs < SLIDE_MS) || isResizing(now) ||
               pendingTargetSize;
    }

    int width() const {
        if (width_ <= 0) return 0;
        return std::max(1, static_cast<int>(std::lround(currentSize(Clock::now()).first)));
    }
    int height() const {
        if (height_ <= 0) return 0;
        return std::max(1, static_cast<int>(std::lround(currentSize(Clock::now()).second)));
    }
    bool visible() const { return snap_.visible || fadingOut_; }
    bool segmentPreview() const { return theme_.segment_preview; }
    float bgAlpha() const { return theme_.bg_alpha; }
    bool backgroundBlur() const { return theme_.background_blur; }

    double currentFade(Clock::time_point now) const {
        if (fadingOut_) {
            const double fadeRaw =
                std::chrono::duration<double, std::milli>(now - fadeOutStart_).count() /
                FADE_OUT_MS;
            return std::clamp(fadeOutFrom_ * (1.0 - easeOutCubic(fadeRaw)), 0.0, 1.0);
        }
        if (appearanceMode() == 1) return 1.0;
        const double fadeRaw =
            std::chrono::duration<double, std::milli>(now - fadeStart_).count() / FADE_MS;
        return easeOutCubic(fadeRaw);
    }

    void paint(cairo_t *cr, double logicalW = 0.0, double logicalH = 0.0) {
        if (!visible() || width_ <= 0 || height_ <= 0) return;
        const auto now = Clock::now();
        const double fade = currentFade(now);

        cairo_save(cr);
        cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
        cairo_set_source_rgba(cr, 0.0, 0.0, 0.0, 0.0);
        cairo_paint(cr);
        cairo_set_operator(cr, CAIRO_OPERATOR_OVER);

        cairo_surface_t *targetSurf = cairo_get_target(cr);
        const int surfW =
            targetSurf ? cairo_image_surface_get_width(targetSurf) : 0;
        const int surfH =
            targetSurf ? cairo_image_surface_get_height(targetSurf) : 0;
        const auto curSz = currentSize(now);
        const double drawW = logicalW > 0.0
                                 ? logicalW
                                 : (surfW > 0 ? static_cast<double>(surfW) : curSz.first);
        const double drawH = logicalH > 0.0
                                 ? logicalH
                                 : (surfH > 0 ? static_cast<double>(surfH) : curSz.second);
        lastPresentedW_ = static_cast<int>(std::lround(drawW));
        lastPresentedH_ = static_cast<int>(std::lround(drawH));

        const double cardX = SHADOW_PAD;
        const double cardY = SHADOW_PAD;
        const double cardW = std::max(1.0, drawW - 2.0 * SHADOW_PAD);
        const double cardH = std::max(1.0, drawH - 2.0 * SHADOW_PAD);

        // Grow appearance: scale up from 92% around the card centre while
        // fading in. Hit rects stay unscaled; it lasts one fade.
        if (appearanceMode() == 2 && !fadingOut_) {
            const double growRaw =
                std::chrono::duration<double, std::milli>(now - fadeStart_).count() / FADE_MS;
            if (growRaw < 1.0) {
                const double scale = 0.92 + 0.08 * easeOutCubic(growRaw);
                cairo_translate(cr, cardX + cardW * 0.5, cardY + cardH * 0.5);
                cairo_scale(cr, scale, scale);
                cairo_translate(cr, -(cardX + cardW * 0.5), -(cardY + cardH * 0.5));
            }
        }

        // Soft drop shadow.
        for (int i = 3; i >= 1; --i) {
            const double spread = static_cast<double>(i) * 1.5;
            roundedRectPath(cr, cardX - spread * 0.5, cardY + spread * 0.6,
                            cardW + spread, cardH + spread, theme_.corner_radius + spread * 0.4);
            cairo_set_source_rgba(cr, 0.0, 0.0, 0.0,
                                  (theme_.dark ? 0.14 : 0.07) * theme_.shadow * fade);
            cairo_fill(cr);
        }

        // Translucent rounded panel background, optionally a gradient
        // from the background colour to the gradient colour.
        roundedRectPath(cr, cardX, cardY, cardW, cardH, theme_.corner_radius);
        if (theme_.background_gradient) {
            cairo_pattern_t *pat = twoStopGradient(
                cardX, cardY, cardW, cardH, theme_.background_gradient_direction, theme_.bg,
                theme_.bg_alpha * fade, theme_.background_gradient_color,
                theme_.bg_alpha * fade);
            cairo_set_source(cr, pat);
            cairo_fill(cr);
            cairo_pattern_destroy(pat);
        } else {
            cairo_set_source_rgba(cr, theme_.bg[0] / 255.0, theme_.bg[1] / 255.0,
                                  theme_.bg[2] / 255.0, theme_.bg_alpha * fade);
            cairo_fill(cr);
        }

        // Background image over the background, clipped to the card.
        paintBackgroundImage(cr, cardX, cardY, cardW, cardH, fade, now);

        // Border (normal or animated rainbow in gaming mode).
        // Gaming mode uses its own border width; otherwise the normal border width.
        const double strokeWidth =
            theme_.gaming_mode ? theme_.gaming_border_width : theme_.border_width;
        // The line runs half its width inside the card's edge. Gaming mode
        // drew its 1.8px line on the 1px border's path, 0.5px in, so keep it
        // there at that width and move it in only for a wider line.
        const double inset = theme_.gaming_mode ? std::max(0.5, strokeWidth / 2.0 - 0.4)
                                                : strokeWidth / 2.0;
        roundedRectPath(cr, cardX + inset, cardY + inset, cardW - 2.0 * inset,
                        cardH - 2.0 * inset, theme_.corner_radius);
        if (theme_.gaming_mode) {
            const double sec =
                std::chrono::duration<double>(now.time_since_epoch()).count();
            // rainbow_speed scales the flow; 0 freezes it (and stops the
            // constant animation, see needsAnimation).
            const double phase = sec * 0.35 * std::max(0.0f, theme_.rainbow_speed);
            double gx0, gy0, gx1, gy1;
            gradientEndpoints(cardX, cardY, cardW, cardH, theme_.gaming_direction, gx0, gy0,
                              gx1, gy1);
            cairo_pattern_t *pat = cairo_pattern_create_linear(gx0, gy0, gx1, gy1);
            if (theme_.gaming_custom_colors) {
                // The four custom colours cycle along the direction; the
                // stops rotate with time so the gradient flows. Sampled
                // finely so the wrap stays smooth at the ends.
                constexpr int kSamples = 16;
                for (int s = 0; s <= kSamples; ++s) {
                    const double t = static_cast<double>(s) / kSamples;
                    double pos = std::fmod(t - phase, 1.0);
                    if (pos < 0.0) pos += 1.0;
                    const double scaled = pos * 4.0;
                    const int i0 = static_cast<int>(scaled) % 4;
                    const int i1 = (i0 + 1) % 4;
                    const double frac = scaled - std::floor(scaled);
                    double rgb[3];
                    for (int c = 0; c < 3; ++c) {
                        rgb[c] = (theme_.gaming_colors[i0][c] * (1.0 - frac) +
                                  theme_.gaming_colors[i1][c] * frac) /
                                 255.0;
                    }
                    cairo_pattern_add_color_stop_rgba(pat, t, rgb[0], rgb[1], rgb[2], fade);
                }
            } else {
                for (int s = 0; s <= 4; ++s) {
                    double r, g, b;
                    hsvToRgb(phase + s * 0.25, 0.85, 1.0, r, g, b);
                    cairo_pattern_add_color_stop_rgba(pat, s * 0.25, r, g, b, fade);
                }
            }
            cairo_set_source(cr, pat);
            cairo_set_line_width(cr, strokeWidth);
            cairo_stroke(cr);
            cairo_pattern_destroy(pat);
        } else {
            cairo_set_source_rgba(cr, theme_.border[0] / 255.0, theme_.border[1] / 255.0,
                                  theme_.border[2] / 255.0, fade);
            cairo_set_line_width(cr, strokeWidth);
            cairo_stroke(cr);
        }

        // Clip panel contents to the animated card bounds so shrinking never overflows.
        cairo_save(cr);
        roundedRectPath(cr, cardX, cardY, cardW, cardH, theme_.corner_radius);
        cairo_clip(cr);

        ensureFonts();
        PangoFontDescription *fontDesc = fontDesc_;

        PangoLayout *layout = pango_cairo_create_layout(cr);
        const double padV = static_cast<double>(theme_.panel_padding);
        const double padH = padV + 4.0;
        const double contentPad = std::max(4.0, padV - 1.0);
        const double innerWClip = std::max(0.0, cardW - 2.0 * contentPad);

        // The supplement / page indicator line, per its position and style.
        const std::string footer = footerText();
        const bool footerAtTop =
            theme_.page_indicator_position == 2 || theme_.page_indicator_position == 3;
        // Measure footer height up front so candidate rows can be clipped above it.
        int footerW = 0, footerH = 0;
        if (!footer.empty()) {
            pango_layout_set_font_description(layout, supplementDesc_);
            pango_layout_set_text(layout, footer.c_str(), -1);
            setEllipsize(layout, innerWClip - 2.0 * padH);
            pango_layout_get_pixel_size(layout, &footerW, &footerH);
            setEllipsize(layout, 0.0);
        }

        // Reserve the footer band at the bottom of the animated card while drawing
        // highlights and candidate rows so expanding/shrinking never overlaps it.
        cairo_save(cr);
        if (!footer.empty() && !footerAtTop) {
            const double footerTop =
                std::max(cardY, cardY + cardH - contentPad - footerH - 3.0);
            cairo_rectangle(cr, cardX, cardY, cardW, std::max(0.0, footerTop - cardY));
            cairo_clip(cr);
        }

        // In a vertical list the highlight spans the content width, less
        // the page progress bar's reserve; in a column grid it spans the
        // item's own column.
        const auto highlightW = [&](const RectF &r) {
            if (!prefs_.vertical) return r.w;
            if (columns() > 1) return r.w;
            return std::max(0.0, innerWClip - scrollbarReserve());
        };

        // Hover highlight (when hovering a non-selected item). It follows
        // the selection gradient at reduced strength.
        if (hoverIndex_ >= 0 && hoverIndex_ < static_cast<int>(itemRects_.size()) &&
            hoverIndex_ != snap_.cursor) {
            const auto &hr = itemRects_[hoverIndex_];
            const double hw = highlightW(hr);
            roundedRectPath(cr, hr.x, hr.y, hw, hr.h,
                            theme_.selection_corner_radius);
            fillSelection(cr, hr.x, hr.y, hw, hr.h, theme_.hover_alpha * 0.55 * fade);
        }

        // Animated selection highlight pill + accent bar.
        if (snap_.cursor >= 0 && snap_.cursor < static_cast<int>(itemRects_.size())) {
            RectF pill = currentHighlightRect(now);
            if (prefs_.vertical) {
                pill.w = highlightW(itemRects_[snap_.cursor]);
            }
            roundedRectPath(cr, pill.x, pill.y, pill.w, pill.h,
                            theme_.selection_corner_radius);
            fillSelection(cr, pill.x, pill.y, pill.w, pill.h, theme_.hover_alpha * fade);

            if (theme_.accent_bar) {
                // Clamp the bar thickness so it never slides under the label
                // (vertical, small panel_padding) or past the pill (horizontal).
                const double barW =
                    prefs_.vertical
                        ? std::min(static_cast<double>(theme_.accent_bar_width), padH - 1.0)
                        : std::min(static_cast<double>(theme_.accent_bar_width), pill.h);
                if (prefs_.vertical) {
                    const double barH = std::max(8.0, pill.h - 14.0);
                    roundedRectPath(cr, pill.x, pill.y + (pill.h - barH) * 0.5, barW, barH,
                                    barW / 2.0);
                } else {
                    const double barLen = std::max(10.0, pill.w - 14.0);
                    roundedRectPath(cr, pill.x + (pill.w - barLen) * 0.5,
                                    pill.y + pill.h - barW, barLen, barW, barW / 2.0);
                }
                cairo_set_source_rgba(cr, theme_.accent[0] / 255.0, theme_.accent[1] / 255.0,
                                      theme_.accent[2] / 255.0, fade);
                cairo_fill(cr);
            }
        }

        double headerY = cardY + contentPad + 2.0;
        if (!footer.empty() && footerAtTop) {
            headerY += footerH + 6.0;
        }

        // Optional auxUp line (e.g. input-method notification banner).
        if (!snap_.aux_up.empty()) {
            pango_layout_set_font_description(layout, fontDesc);
            pango_layout_set_text(layout, snap_.aux_up.c_str(), -1);
            if (!indicatorOnly()) setEllipsize(layout, innerWClip - 2.0 * padH);
            int w = 0, h = 0;
            pango_layout_get_pixel_size(layout, &w, &h);
            const double auxX = indicatorOnly() ? cardX + (cardW - w) * 0.5
                                                : cardX + contentPad + padH;
            const double auxY = indicatorOnly() ? cardY + (cardH - h) * 0.5 : headerY;
            showText(cr, layout, auxX, auxY, theme_.text, fade);
            setEllipsize(layout, 0.0);
            headerY += h + 6.0;
        }

        const uint8_t *readingRgb = colorFor(theme_.reading_color);
        if (showSegments()) {
            // The conversion split into its segments, each underlined; the
            // focused one in the accent colour.
            pango_layout_set_font_description(layout, readingDesc_);
            int lineH = 0;
            for (const auto &run : snap_.segments) {
                pango_layout_set_text(layout, run.text.c_str(), -1);
                int w = 0, h = 0;
                pango_layout_get_pixel_size(layout, &w, &h);
                lineH = std::max(lineH, h);
            }
            double x = cardX + contentPad + padH;
            for (const auto &run : snap_.segments) {
                pango_layout_set_text(layout, run.text.c_str(), -1);
                int w = 0, h = 0;
                pango_layout_get_pixel_size(layout, &w, &h);
                showText(cr, layout, x, headerY, readingRgb, fade);
                const double underlineScale = std::max(0.0f, theme_.preedit_underline_width);
                const double thickness = (run.focused ? 2.0 : 1.0) * underlineScale;
                if (run.focused) {
                    const uint8_t *rgb = colorFor(theme_.preedit_underline_color);
                    cairo_set_source_rgba(cr, rgb[0] / 255.0, rgb[1] / 255.0, rgb[2] / 255.0,
                                          fade);
                } else {
                    cairo_set_source_rgba(cr, theme_.sub[0] / 255.0, theme_.sub[1] / 255.0,
                                          theme_.sub[2] / 255.0, 0.6 * fade);
                }
                cairo_rectangle(cr, x, headerY + lineH + 1.0, static_cast<double>(w), thickness);
                cairo_fill(cr);
                x += w + SEGMENT_GAP;
            }
        } else if (!snap_.preedit.empty()) {
            // Optional preedit line (when client doesn't display inline preedit).
            pango_layout_set_font_description(layout, readingDesc_);
            pango_layout_set_text(layout, snap_.preedit.c_str(), -1);
            setEllipsize(layout, innerWClip - 2.0 * padH);
            showText(cr, layout, cardX + contentPad + padH, headerY, readingRgb, fade);
            setEllipsize(layout, 0.0);
        }

        // Optional separator lines between candidate rows, drawn with
        // the border colour at half strength in the middle of the gap.
        if (theme_.separator && prefs_.vertical && itemRects_.size() > 1) {
            cairo_set_source_rgba(cr, theme_.border[0] / 255.0, theme_.border[1] / 255.0,
                                  theme_.border[2] / 255.0, 0.5 * fade);
            cairo_set_line_width(cr, 1.0);
            const size_t cols = static_cast<size_t>(columns());
            for (size_t i = 0; i + cols < itemRects_.size(); ++i) {
                const auto &r = itemRects_[i];
                double y = r.y + r.h + theme_.row_gap / 2.0;
                cairo_move_to(cr, r.x + padH, y);
                cairo_line_to(cr, r.x + r.w - padH, y);
            }
            cairo_stroke(cr);
        }

        // Candidate items.
        for (size_t i = 0; i < snap_.items.size() && i < itemRects_.size(); ++i) {
            const auto &item = snap_.items[i];
            const auto &r = itemRects_[i];
            double tx = r.x + padH;
            const std::string label =
                displayLabel(item.label, theme_.number_label_style, prefs_.vertical);
            if (!label.empty()) {
                // The number label shares the supplement's font, so its
                // size and colour follow the supplement settings.
                pango_layout_set_font_description(layout, supplementDesc_);
                pango_layout_set_text(layout, label.c_str(), -1);
                int lw = 0, lh = 0;
                pango_layout_get_pixel_size(layout, &lw, &lh);
                showText(cr, layout, tx, r.y + (r.h - lh) * 0.5,
                         colorFor(theme_.supplement_color), fade);
                tx += lw + 4.0;
            }
            pango_layout_set_font_description(layout, fontDesc);
            pango_layout_set_text(layout, item.text.c_str(), -1);
            // Ellipsize to the item's column when max_width (or a narrow
            // column) leaves less room than the text needs.
            const double avail = (prefs_.vertical ? r.w : highlightW(r)) - (tx - r.x) - padH;
            // A non-positive width means "no room", not setEllipsize's
            // "restore natural width": keep at least a sliver so a narrow
            // max_width / column ellipsizes instead of overflowing.
            setEllipsize(layout, std::max(avail, 1.0));
            int tw = 0, th = 0;
            pango_layout_get_pixel_size(layout, &tw, &th);
            showText(cr, layout, tx, r.y + (r.h - th) * 0.5, theme_.text, fade);
            setEllipsize(layout, 0.0);
        }

        // Page progress bar in the reserved strip at the right of a
        // vertical list: the thumb is the shown page's share of the
        // whole candidate list.
        if (scrollbarReserve() > 0.0 && !itemRects_.empty()) {
            const double barW = std::max(1.0f, theme_.scrollbar_width);
            const double barX = cardX + cardW - contentPad - barW;
            const double trackY = itemRects_.front().y;
            const double trackH =
                itemRects_.back().y + itemRects_.back().h - trackY;
            roundedRectPath(cr, barX, trackY, barW, trackH, barW * 0.5);
            cairo_set_source_rgba(cr, theme_.border[0] / 255.0, theme_.border[1] / 255.0,
                                  theme_.border[2] / 255.0, 0.5 * fade);
            cairo_fill(cr);
            if (snap_.has_page_info && snap_.total > 0) {
                const double frac =
                    std::clamp(static_cast<double>(snap_.items.size()) / snap_.total, 0.0, 1.0);
                const double offset =
                    std::clamp(static_cast<double>(snap_.page_start) / snap_.total, 0.0, 1.0);
                const double thumbH = std::max(barW, trackH * frac);
                const double thumbY =
                    trackY + std::min(trackH - thumbH, trackH * offset);
                roundedRectPath(cr, barX, thumbY, barW, thumbH, barW * 0.5);
                cairo_set_source_rgba(cr, theme_.accent[0] / 255.0, theme_.accent[1] / 255.0,
                                      theme_.accent[2] / 255.0, fade);
                cairo_fill(cr);
            }
        }

        cairo_restore(cr); // pop candidate-area clip above footer

        // Supplement / page indicator, at its configured corner.
        if (!footer.empty()) {
            pango_layout_set_font_description(layout, supplementDesc_);
            pango_layout_set_text(layout, footer.c_str(), -1);
            setEllipsize(layout, innerWClip - 2.0 * padH);
            const bool atLeft = theme_.page_indicator_position == 1 ||
                                theme_.page_indicator_position == 3;
            const double fx = atLeft ? cardX + contentPad + padH
                                     : cardX + cardW - contentPad - padH - footerW;
            const double fy = footerAtTop
                                  ? cardY + contentPad + 2.0
                                  : cardY + cardH - contentPad - footerH - 1.0;
            showText(cr, layout, fx, fy, colorFor(theme_.supplement_color), fade);
            setEllipsize(layout, 0.0);
        }

        g_object_unref(layout);
        cairo_restore(cr); // pop card clip
        cairo_restore(cr);
    }

private:
    bool isResizing(Clock::time_point now) const {
        if (std::fabs(sizeToW_ - sizeFromW_) <= 0.5 && std::fabs(sizeToH_ - sizeFromH_) <= 0.5) {
            return false;
        }
        const double ms =
            std::chrono::duration<double, std::milli>(now - sizeStart_).count();
        return ms < RESIZE_MS;
    }

    std::pair<double, double> currentSize(Clock::time_point now) const {
        const double raw =
            std::chrono::duration<double, std::milli>(now - sizeStart_).count() / RESIZE_MS;
        const double e = easeOutCubic(raw);
        return {
            sizeFromW_ + (sizeToW_ - sizeFromW_) * e,
            sizeFromH_ + (sizeToH_ - sizeFromH_) * e,
        };
    }
    RectF currentHighlightRect(Clock::time_point now) const {
        if (snap_.cursor < 0 || snap_.cursor >= static_cast<int>(itemRects_.size())) {
            return {};
        }
        if (!theme_.highlight_slide) return itemRects_[snap_.cursor];
        const double raw =
            std::chrono::duration<double, std::milli>(now - slideStart_).count() / SLIDE_MS;
        const double t = easeOutCubic(raw);
        return {
            slideFrom_.x + (slideTo_.x - slideFrom_.x) * t,
            slideFrom_.y + (slideTo_.y - slideFrom_.y) * t,
            slideFrom_.w + (slideTo_.w - slideFrom_.w) * t,
            slideFrom_.h + (slideTo_.h - slideFrom_.h) * t,
        };
    }

    bool indicatorOnly() const {
        return snap_.items.empty() && snap_.preedit.empty() && snap_.aux_down.empty() &&
               !snap_.aux_up.empty() && !showSegments();
    }

    // The candidate_segment_preview setting: the segments line replaces
    // the preedit line.
    bool showSegments() const { return theme_.segment_preview && !snap_.segments.empty(); }

    // Appearance animation: 0 fade, 1 none, 2 grow. window_fade off (the
    // low-load drop) forces none, as before.
    uint32_t appearanceMode() const {
        return theme_.window_fade ? theme_.appearance_animation : 1;
    }

    // ReadingColor codes: 0 text, 1 sub, 2 accent.
    const uint8_t *colorFor(uint32_t code) const {
        return code == 1 ? theme_.sub : (code == 2 ? theme_.accent : theme_.text);
    }

    int columns() const {
        if (!prefs_.vertical) return 1;
        return std::clamp(static_cast<int>(theme_.columns), 1, 4);
    }

    // Width reserved at the right of a vertical list for the page
    // progress bar, gap included. Zero when the bar is off.
    double scrollbarReserve() const {
        if (!theme_.scrollbar_show || !prefs_.vertical || snap_.items.empty()) return 0.0;
        return std::max(1.0f, theme_.scrollbar_width) + 6.0;
    }

    // The supplement / page indicator text. Empty when the supplement is
    // off or the indicator is hidden. Style 0 is the aux down text as
    // provided (position / total for conversion, the Tab hint for
    // predictions); 1 is the page number, 2 the position in the whole
    // list, and those two apply to predictions as well, so `count` is not
    // just `current` under another name. With nothing selected yet
    // (cursor < 0, as in predictions) count shows 0 / total rather than
    // claiming the first candidate. Page numbers are derived from
    // the snapshot's page size -- the size the engine cut this page with
    // -- not from the theme config, whose re-read can land mid-edit and
    // disagree with page_start.
    std::string footerText() const {
        if (!theme_.supplement_show || theme_.page_indicator_position == 4) return std::string();
        if (theme_.page_indicator_style == 0 || !snap_.has_page_info || snap_.total <= 0) {
            return snap_.aux_down;
        }
        if (theme_.page_indicator_style == 1) {
            const int pageSize = std::clamp(snap_.page_size, 1, 9);
            const int pages = (snap_.total + pageSize - 1) / pageSize;
            const int page = std::min(pages, snap_.page_start / pageSize + 1);
            return std::to_string(page) + " / " + std::to_string(pages);
        }
        const int pos = snap_.cursor < 0
                            ? 0
                            : std::min(snap_.total, snap_.page_start + snap_.cursor + 1);
        return std::to_string(pos) + " / " + std::to_string(snap_.total);
    }

    // Ellipsize the layout to `width` logical pixels; 0 restores the
    // natural width. A pixel of slack keeps an exactly-fitting line
    // from ellipsizing on rounding.
    static void setEllipsize(PangoLayout *layout, double width) {
        if (width <= 0.0) {
            pango_layout_set_width(layout, -1);
            pango_layout_set_ellipsize(layout, PANGO_ELLIPSIZE_NONE);
        } else {
            pango_layout_set_width(layout, static_cast<int>((width + 1.0) * PANGO_SCALE));
            pango_layout_set_ellipsize(layout, PANGO_ELLIPSIZE_END);
        }
    }

    // Draw the layout at (x, y) in `rgb`, with the optional text shadow
    // and outline. Both default to 0, which is the plain draw.
    void showText(cairo_t *cr, PangoLayout *layout, double x, double y, const uint8_t *rgb,
                  double alpha) const {
        if (theme_.text_shadow > 0.0f) {
            const double offset = 1.5 * theme_.text_shadow;
            cairo_set_source_rgba(cr, 0.0, 0.0, 0.0,
                                  0.35 * std::min(1.0f, theme_.text_shadow) * alpha);
            cairo_move_to(cr, x + offset, y + offset);
            pango_cairo_show_layout(cr, layout);
        }
        if (theme_.text_outline_width > 0.0f) {
            cairo_save(cr);
            cairo_move_to(cr, x, y);
            pango_cairo_layout_path(cr, layout);
            cairo_set_line_width(cr, 2.0 * theme_.text_outline_width);
            cairo_set_line_join(cr, CAIRO_LINE_JOIN_ROUND);
            cairo_set_source_rgba(cr, theme_.bg[0] / 255.0, theme_.bg[1] / 255.0,
                                  theme_.bg[2] / 255.0, alpha);
            cairo_stroke(cr);
            cairo_restore(cr);
        }
        cairo_set_source_rgba(cr, rgb[0] / 255.0, rgb[1] / 255.0, rgb[2] / 255.0, alpha);
        cairo_move_to(cr, x, y);
        pango_cairo_show_layout(cr, layout);
    }

    // Fill the current path with the selection colour, or its gradient
    // when enabled. Used for both the pill and the hover highlight.
    void fillSelection(cairo_t *cr, double x, double y, double w, double h, double alpha) const {
        if (theme_.selection_gradient) {
            cairo_pattern_t *pat = twoStopGradient(x, y, w, h,
                                                   theme_.selection_gradient_direction,
                                                   theme_.hover, alpha,
                                                   theme_.selection_gradient_color, alpha);
            cairo_set_source(cr, pat);
            cairo_fill(cr);
            cairo_pattern_destroy(pat);
        } else {
            cairo_set_source_rgba(cr, theme_.hover[0] / 255.0, theme_.hover[1] / 255.0,
                                  theme_.hover[2] / 255.0, alpha);
            cairo_fill(cr);
        }
    }

    // The background image (PNG), cached by path, inode, size and
    // modification time. Checked at most twice a second so animation
    // frames stay cheap. Only regular files are loaded: a FIFO or device
    // named *.png would block or worse inside the PNG reader.
    void paintBackgroundImage(cairo_t *cr, double cardX, double cardY, double cardW,
                              double cardH, double fade, Clock::time_point now) {
        const double opacity = std::clamp(theme_.background_image_opacity, 0.0f, 1.0f);
        if (opacity <= 0.0) return;
        if (now - lastBgImageCheck_ >= std::chrono::milliseconds(500)) {
            lastBgImageCheck_ = now;
            const char *pathPtr = sweet_ui_background_image_path();
            const std::string path = pathPtr ? pathPtr : "";
            struct stat st {};
            const bool haveStat = !path.empty() && ::stat(path.c_str(), &st) == 0 &&
                                  S_ISREG(st.st_mode);
            const int64_t mtime = haveStat ? static_cast<int64_t>(st.st_mtime) : 0;
            const int64_t mtimeNs = haveStat ? static_cast<int64_t>(st.st_mtim.tv_nsec) : 0;
            const int64_t fileSize = haveStat ? static_cast<int64_t>(st.st_size) : 0;
            const uint64_t inode = haveStat ? static_cast<uint64_t>(st.st_ino) : 0;
            if (path != bgImagePath_ || mtime != bgImageMtime_ || mtimeNs != bgImageMtimeNs_ ||
                fileSize != bgImageSize_ || inode != bgImageInode_) {
                bgImagePath_ = path;
                bgImageMtime_ = mtime;
                bgImageMtimeNs_ = mtimeNs;
                bgImageSize_ = fileSize;
                bgImageInode_ = inode;
                if (bgImage_) {
                    cairo_surface_destroy(bgImage_);
                    bgImage_ = nullptr;
                }
                if (haveStat) {
                    cairo_surface_t *surf = cairo_image_surface_create_from_png(path.c_str());
                    if (cairo_surface_status(surf) == CAIRO_STATUS_SUCCESS &&
                        cairo_image_surface_get_width(surf) > 0 &&
                        cairo_image_surface_get_height(surf) > 0) {
                        bgImage_ = surf;
                    } else {
                        cairo_surface_destroy(surf);
                    }
                }
            }
        }
        if (!bgImage_) return;
        const double iw = cairo_image_surface_get_width(bgImage_);
        const double ih = cairo_image_surface_get_height(bgImage_);
        double destW = cardW, destH = cardH;
        if (theme_.background_image_fit != 2) { // cover / contain keep the aspect
            const double scale = theme_.background_image_fit == 1
                                     ? std::min(cardW / iw, cardH / ih)
                                     : std::max(cardW / iw, cardH / ih);
            destW = iw * scale;
            destH = ih * scale;
        }
        cairo_save(cr);
        roundedRectPath(cr, cardX, cardY, cardW, cardH, theme_.corner_radius);
        cairo_clip(cr);
        cairo_translate(cr, cardX + (cardW - destW) * 0.5, cardY + (cardH - destH) * 0.5);
        cairo_scale(cr, destW / iw, destH / ih);
        cairo_set_source_surface(cr, bgImage_, 0.0, 0.0);
        cairo_pattern_set_filter(cairo_get_source(cr), CAIRO_FILTER_BILINEAR);
        cairo_paint_with_alpha(cr, opacity * fade);
        cairo_restore(cr);
    }

    static constexpr double SEGMENT_GAP = 6.0;
    static constexpr double SEGMENT_UNDERLINE_SPACE = 3.0;

    void ensureFonts() {
        if (fontDesc_ && cachedFont_ == prefs_.font && cachedWeight_ == theme_.font_weight &&
            cachedReadingSize_ == theme_.reading_size &&
            cachedSupplementSize_ == theme_.supplement_size) {
            return;
        }
        if (supplementDesc_) pango_font_description_free(supplementDesc_);
        if (readingDesc_) pango_font_description_free(readingDesc_);
        if (smallDesc_) pango_font_description_free(smallDesc_);
        if (fontDesc_) pango_font_description_free(fontDesc_);
        cachedFont_ = prefs_.font;
        cachedWeight_ = theme_.font_weight;
        cachedReadingSize_ = theme_.reading_size;
        cachedSupplementSize_ = theme_.supplement_size;
        fontDesc_ = pango_font_description_from_string(prefs_.font.c_str());
        if (theme_.font_weight > 0) {
            pango_font_description_set_weight(
                fontDesc_, static_cast<PangoWeight>(theme_.font_weight));
        }
        readingDesc_ = pango_font_description_copy(fontDesc_);
        if (pango_font_description_get_size(readingDesc_) > 0) {
            const int sz = pango_font_description_get_size(readingDesc_);
            const int scaled =
                std::max(1, static_cast<int>(sz * static_cast<double>(theme_.reading_size)));
            if (pango_font_description_get_size_is_absolute(readingDesc_)) {
                pango_font_description_set_absolute_size(readingDesc_, scaled);
            } else {
                pango_font_description_set_size(readingDesc_, scaled);
            }
        }
        smallDesc_ = pango_font_description_copy(fontDesc_);
        if (pango_font_description_get_size(smallDesc_) > 0) {
            const int sz = pango_font_description_get_size(smallDesc_);
            const int smallSz = std::max(8 * PANGO_SCALE, static_cast<int>(sz * 0.78));
            if (pango_font_description_get_size_is_absolute(smallDesc_)) {
                pango_font_description_set_absolute_size(smallDesc_, smallSz);
            } else {
                pango_font_description_set_size(smallDesc_, smallSz);
            }
        }
        // The supplement (and number label) font: the small font scaled
        // by supplement_size. At the default 1.0 it is the small font.
        supplementDesc_ = pango_font_description_copy(fontDesc_);
        if (pango_font_description_get_size(supplementDesc_) > 0) {
            const int sz = pango_font_description_get_size(supplementDesc_);
            const double scale = std::max(0.1f, theme_.supplement_size);
            const int suppSz =
                scale == 1.0
                    ? std::max(8 * PANGO_SCALE, static_cast<int>(sz * 0.78))
                    : std::max(6 * PANGO_SCALE, static_cast<int>(sz * 0.78 * scale));
            if (pango_font_description_get_size_is_absolute(supplementDesc_)) {
                pango_font_description_set_absolute_size(supplementDesc_, suppSz);
            } else {
                pango_font_description_set_size(supplementDesc_, suppSz);
            }
        }
    }

    void ensureMeasureContext() {
        if (!measureSurf_) {
            measureSurf_ = cairo_image_surface_create(CAIRO_FORMAT_ARGB32, 1, 1);
            measureCr_ = cairo_create(measureSurf_);
            measureLayout_ = pango_cairo_create_layout(measureCr_);
        }
    }

    void measure() {
        itemRects_.clear();
        ensureFonts();
        ensureMeasureContext();
        PangoLayout *layout = measureLayout_;
        PangoFontDescription *fontDesc = fontDesc_;

        const double padV = static_cast<double>(theme_.panel_padding);
        const double padH = padV + 4.0;
        const double contentPad = std::max(4.0, padV - 1.0);

        double headW = 0.0, headH = 0.0;
        int auxUpW = 0, auxUpH = 0;
        if (!snap_.aux_up.empty()) {
            pango_layout_set_font_description(layout, fontDesc);
            pango_layout_set_text(layout, snap_.aux_up.c_str(), -1);
            pango_layout_get_pixel_size(layout, &auxUpW, &auxUpH);
            headW = std::max(headW, auxUpW + 2.0 * padH);
            headH += auxUpH + 6.0;
        }
        if (showSegments()) {
            pango_layout_set_font_description(layout, readingDesc_);
            double lineW = 0.0;
            int lineH = 0;
            for (const auto &run : snap_.segments) {
                pango_layout_set_text(layout, run.text.c_str(), -1);
                int w = 0, h = 0;
                pango_layout_get_pixel_size(layout, &w, &h);
                lineW += w;
                lineH = std::max(lineH, h);
            }
            lineW += SEGMENT_GAP * static_cast<double>(snap_.segments.size() - 1);
            headW = std::max(headW, lineW + 2.0 * padH);
            const double underlineSpace =
                std::max(SEGMENT_UNDERLINE_SPACE,
                         2.0 * std::max(0.0f, theme_.preedit_underline_width) + 1.0);
            headH += lineH + underlineSpace + 6.0;
        } else if (!snap_.preedit.empty()) {
            pango_layout_set_font_description(layout, readingDesc_);
            pango_layout_set_text(layout, snap_.preedit.c_str(), -1);
            int w = 0, h = 0;
            pango_layout_get_pixel_size(layout, &w, &h);
            headW = std::max(headW, w + 2.0 * padH);
            headH += h + 6.0;
        }

        double footW = 0.0, footH = 0.0;
        const std::string footer = footerText();
        if (!footer.empty()) {
            pango_layout_set_font_description(layout, supplementDesc_);
            pango_layout_set_text(layout, footer.c_str(), -1);
            int w = 0, h = 0;
            pango_layout_get_pixel_size(layout, &w, &h);
            footW = w + 2.0 * padH;
            footH = h + 6.0;
            // A top page indicator takes a band above the header instead
            // of the footer band below the candidates.
            if (theme_.page_indicator_position == 2 || theme_.page_indicator_position == 3) {
                headH += footH;
                footH = 0.0;
            }
        }

        std::vector<std::pair<double, double>> itemSizes;
        itemSizes.reserve(snap_.items.size());
        double maxItemH = 0.0;
        double sumItemW = 0.0;
        for (size_t itemIndex = 0; itemIndex < snap_.items.size(); ++itemIndex) {
            const auto &item = snap_.items[itemIndex];
            double w = 2.0 * padH;
            double h = 0.0;
            const std::string label =
                displayLabel(item.label, theme_.number_label_style, prefs_.vertical);
            if (!label.empty()) {
                pango_layout_set_font_description(layout, supplementDesc_);
                pango_layout_set_text(layout, label.c_str(), -1);
                int lw = 0, lh = 0;
                pango_layout_get_pixel_size(layout, &lw, &lh);
                w += lw + 4.0;
                h = std::max(h, static_cast<double>(lh));
            }
            pango_layout_set_font_description(layout, fontDesc);
            pango_layout_set_text(layout, item.text.c_str(), -1);
            int tw = 0, th = 0;
            pango_layout_get_pixel_size(layout, &tw, &th);
            w += tw;
            h = std::max(h, static_cast<double>(th)) + 2.0 * padV;
            itemSizes.emplace_back(w, h);
            maxItemH = std::max(maxItemH, h);
            sumItemW += w + 4.0;
        }
        if (!itemSizes.empty()) {
            sumItemW -= 4.0;
        }

        // max_width caps the whole window, shadow pad included; item
        // text ellipsizes into what is left (see paint).
        const double capInnerW = theme_.max_width > 0
                                     ? std::max(40.0, static_cast<double>(theme_.max_width) -
                                                          2.0 * SHADOW_PAD - 2.0 * contentPad)
                                     : std::numeric_limits<double>::infinity();

        double cardW = 0.0;
        double cardH = 0.0;
        if (indicatorOnly()) {
            cardH = auxUpH + 2.0 * INDICATOR_PAD_V;
            cardW = std::max(cardH, auxUpW + 2.0 * INDICATOR_PAD_H);
        } else if (prefs_.vertical) {
            // Column grid, filled row by row. One column is the classic
            // vertical list.
            const int cols = columns();
            constexpr double kColGap = 4.0;
            std::vector<double> colW(static_cast<size_t>(cols), 0.0);
            for (size_t i = 0; i < itemSizes.size(); ++i) {
                double &w = colW[i % static_cast<size_t>(cols)];
                w = std::max(w, itemSizes[i].first);
            }
            double gridW = kColGap * (cols - 1);
            for (double w : colW) gridW += w;
            const double reserve = scrollbarReserve();
            double innerW = std::max({MIN_PANEL_W, headW, footW, gridW + reserve});
            innerW = std::min(innerW, capInnerW);
            const double availGrid = std::max(0.0, innerW - reserve);
            if (!itemSizes.empty() && gridW > 0.0 && std::fabs(availGrid - gridW) > 0.5) {
                // Shrink (max_width) or stretch (header/footer wider)
                // the columns proportionally; gaps stay fixed.
                const double gaps = kColGap * (cols - 1);
                const double factor =
                    std::max(0.0, availGrid - gaps) / std::max(1.0, gridW - gaps);
                for (double &w : colW) w *= factor;
            }
            const size_t rows =
                itemSizes.empty() ? 0 : (itemSizes.size() + cols - 1) / cols;
            std::vector<double> rowY(rows, 0.0);
            double y = SHADOW_PAD + contentPad + headH;
            for (size_t row = 0; row < rows; ++row) {
                double rowH = 0.0;
                for (size_t i = row * cols; i < std::min(itemSizes.size(), (row + 1) * cols);
                     ++i) {
                    rowH = std::max(rowH, itemSizes[i].second);
                }
                rowY[row] = y;
                y += rowH + theme_.row_gap;
            }
            if (!itemSizes.empty()) y -= theme_.row_gap;
            for (size_t i = 0; i < itemSizes.size(); ++i) {
                const size_t col = i % static_cast<size_t>(cols);
                double x = SHADOW_PAD + contentPad;
                for (size_t c = 0; c < col; ++c) x += colW[c] + kColGap;
                itemRects_.push_back({x, rowY[i / cols], colW[col], itemSizes[i].second});
            }
            cardW = innerW + 2.0 * contentPad;
            cardH = (y - SHADOW_PAD) + footH + contentPad;
        } else {
            double innerW = std::max({MIN_PANEL_W, headW, footW, sumItemW});
            innerW = std::min(innerW, capInnerW);
            double widthFactor = 1.0;
            if (!itemSizes.empty() && sumItemW > innerW) {
                const double gaps = 4.0 * static_cast<double>(itemSizes.size() - 1);
                widthFactor =
                    std::max(0.0, innerW - gaps) / std::max(1.0, sumItemW - gaps);
            }
            double x = SHADOW_PAD + contentPad;
            const double y = SHADOW_PAD + contentPad + headH;
            for (const auto &sz : itemSizes) {
                itemRects_.push_back({x, y, sz.first * widthFactor, maxItemH});
                x += sz.first * widthFactor + 4.0;
            }
            cardW = innerW + 2.0 * contentPad;
            cardH = headH + maxItemH + footH + 2.0 * contentPad;
        }

        constexpr int MAX_PANEL_DIM = 4096;
        width_ = std::clamp(static_cast<int>(std::ceil(cardW + 2.0 * SHADOW_PAD)), 1, MAX_PANEL_DIM);
        if (theme_.max_width > 0) {
            width_ = std::min(width_, static_cast<int>(theme_.max_width));
        }
        height_ = std::clamp(static_cast<int>(std::ceil(cardH + 2.0 * SHADOW_PAD)), 1, MAX_PANEL_DIM);
    }

    SweetUiTheme theme_{};
    ClassicUIPrefs prefs_;
    std::string cachedFont_;
    uint32_t cachedWeight_ = 0;
    float cachedReadingSize_ = 1.0f;
    float cachedSupplementSize_ = 1.0f;
    PangoFontDescription *fontDesc_ = nullptr;
    PangoFontDescription *smallDesc_ = nullptr;
    PangoFontDescription *readingDesc_ = nullptr;
    PangoFontDescription *supplementDesc_ = nullptr;
    cairo_surface_t *bgImage_ = nullptr;
    std::string bgImagePath_;
    int64_t bgImageMtime_ = 0;
    int64_t bgImageMtimeNs_ = 0;
    int64_t bgImageSize_ = 0;
    uint64_t bgImageInode_ = 0;
    Clock::time_point lastBgImageCheck_{};
    cairo_surface_t *measureSurf_ = nullptr;
    cairo_t *measureCr_ = nullptr;
    PangoLayout *measureLayout_ = nullptr;
    PanelSnapshot snap_;
    std::vector<RectF> itemRects_;
    int width_ = 0;
    int height_ = 0;
    int lastPresentedW_ = 0;
    int lastPresentedH_ = 0;
    double sizeFromW_ = 0.0;
    double sizeFromH_ = 0.0;
    double sizeToW_ = 0.0;
    double sizeToH_ = 0.0;
    Clock::time_point sizeStart_{};
    int hoverIndex_ = -1;
    Clock::time_point lastConfigReload_{};
    Clock::time_point fadeStart_{};
    Clock::time_point slideStart_{};
    Clock::time_point hiddenAt_{};
    bool fadingOut_ = false;
    Clock::time_point fadeOutStart_{};
    double fadeOutFrom_ = 1.0;
    RectF slideFrom_{};
    RectF slideTo_{};
};

// ---------------------------------------------------------------------------
// X11 / XCB backend
// ---------------------------------------------------------------------------
#ifdef SWEET_HAVE_XCB
class XcbPopup {
public:
    XcbPopup(xcb_connection_t *conn, int screenNum) : conn_(conn) {
        const xcb_setup_t *setup = xcb_get_setup(conn_);
        if (!setup) return;
        xcb_screen_iterator_t it = xcb_setup_roots_iterator(setup);
        for (int i = 0; i < screenNum && it.rem; ++i) {
            xcb_screen_next(&it);
        }
        screen_ = it.data;
        if (!screen_) return;

        // Prefer 32-bit TrueColor ARGB visual for per-pixel transparency.
        depth_ = screen_->root_depth;
        visual_ = screen_->root_visual;
        xcb_depth_iterator_t dit = xcb_screen_allowed_depths_iterator(screen_);
        for (; dit.rem; xcb_depth_next(&dit)) {
            if (dit.data->depth == 32) {
                xcb_visualtype_iterator_t vit = xcb_depth_visuals_iterator(dit.data);
                for (; vit.rem; xcb_visualtype_next(&vit)) {
                    if (vit.data->_class == XCB_VISUAL_CLASS_TRUE_COLOR) {
                        depth_ = 32;
                        visual_ = vit.data->visual_id;
                        break;
                    }
                }
            }
            if (depth_ == 32) break;
        }
    }

    ~XcbPopup() { destroy(); }

    xcb_window_t window() const { return win_; }

    void hide() {
        if (win_ != XCB_NONE && mapped_) {
            xcb_unmap_window(conn_, win_);
            xcb_flush(conn_);
            mapped_ = false;
        }
    }

    bool present(SweetPanelRenderer &renderer, const fcitx::Rect &cursor) {
        if (!screen_) return false;
        const int w = std::min(renderer.width(), 4096);
        const int h = std::min(renderer.height(), 4096);
        if (w <= 0 || h <= 0) {
            hide();
            return false;
        }
        ensureWindow(w, h);

        int x = cursor.left() - static_cast<int>(SHADOW_PAD);
        int y = cursor.bottom() + 4 - static_cast<int>(SHADOW_PAD);
        if (y + h > screen_->height_in_pixels) {
            y = cursor.top() - h - 4 + static_cast<int>(SHADOW_PAD);
        }
        x = std::clamp(x, 0, std::max(0, static_cast<int>(screen_->width_in_pixels) - w));
        y = std::clamp(y, 0, std::max(0, static_cast<int>(screen_->height_in_pixels) - h));

        if (!mapped_ || x != lastX_ || y != lastY_ || w != lastW_ || h != lastH_) {
            const uint32_t cfg[] = {
                static_cast<uint32_t>(x),
                static_cast<uint32_t>(y),
                static_cast<uint32_t>(w),
                static_cast<uint32_t>(h),
                XCB_STACK_MODE_ABOVE,
            };
            xcb_configure_window(
                conn_, win_,
                XCB_CONFIG_WINDOW_X | XCB_CONFIG_WINDOW_Y | XCB_CONFIG_WINDOW_WIDTH |
                    XCB_CONFIG_WINDOW_HEIGHT | XCB_CONFIG_WINDOW_STACK_MODE,
                cfg);
            lastX_ = x;
            lastY_ = y;
            lastW_ = w;
            lastH_ = h;
        }

        if (!mapped_) {
            xcb_map_window(conn_, win_);
            mapped_ = true;
        }

        if (!surf_ || surfW_ != w || surfH_ != h) {
            if (cr_) {
                cairo_destroy(cr_);
                cr_ = nullptr;
            }
            if (surf_) {
                cairo_surface_destroy(surf_);
                surf_ = nullptr;
            }
            surf_ = cairo_image_surface_create(CAIRO_FORMAT_ARGB32, w, h);
            if (!surf_ || cairo_surface_status(surf_) != CAIRO_STATUS_SUCCESS) {
                if (surf_) {
                    cairo_surface_destroy(surf_);
                    surf_ = nullptr;
                }
                surfW_ = 0;
                surfH_ = 0;
                return false;
            }
            cr_ = cairo_create(surf_);
            if (!cr_ || cairo_status(cr_) != CAIRO_STATUS_SUCCESS) {
                if (cr_) {
                    cairo_destroy(cr_);
                    cr_ = nullptr;
                }
                cairo_surface_destroy(surf_);
                surf_ = nullptr;
                surfW_ = 0;
                surfH_ = 0;
                return false;
            }
            surfW_ = w;
            surfH_ = h;
        }
        renderer.paint(cr_);
        cairo_surface_flush(surf_);
        const unsigned char *data = cairo_image_surface_get_data(surf_);
        const int stride = cairo_image_surface_get_stride(surf_);
        if (!data || stride <= 0) {
            return false;
        }

        // Chunk uploads into <= 64 KiB strips so we never exceed libxcb's
        // 262 KiB non-BIG-REQUESTS request limit on the shared connection.
        const int maxRows = std::max(1, 65536 / stride);
        for (int row = 0; row < h; row += maxRows) {
            const int stripH = std::min(maxRows, h - row);
            const size_t stripBytes = static_cast<size_t>(stride) * static_cast<size_t>(stripH);
            const size_t offset = static_cast<size_t>(row) * static_cast<size_t>(stride);
            xcb_put_image(conn_, XCB_IMAGE_FORMAT_Z_PIXMAP, win_, gc_,
                          static_cast<uint16_t>(w), static_cast<uint16_t>(stripH), 0,
                          static_cast<int16_t>(row), 0, depth_,
                          static_cast<uint32_t>(stripBytes), data + offset);
        }
        xcb_flush(conn_);
        return true;
    }

private:
    void ensureWindow(int w, int h) {
        if (win_ != XCB_NONE) return;
        win_ = xcb_generate_id(conn_);
        gc_ = xcb_generate_id(conn_);
        uint32_t mask = XCB_CW_BACK_PIXEL | XCB_CW_BORDER_PIXEL | XCB_CW_OVERRIDE_REDIRECT |
                        XCB_CW_EVENT_MASK;
        std::vector<uint32_t> vals;
        if (depth_ == 32) {
            cmap_ = xcb_generate_id(conn_);
            xcb_create_colormap(conn_, XCB_COLORMAP_ALLOC_NONE, cmap_, screen_->root, visual_);
            mask |= XCB_CW_COLORMAP;
            vals = {0, 0, 1,
                    XCB_EVENT_MASK_POINTER_MOTION | XCB_EVENT_MASK_BUTTON_PRESS |
                        XCB_EVENT_MASK_LEAVE_WINDOW,
                    cmap_};
        } else {
            vals = {screen_->black_pixel, 0, 1,
                    XCB_EVENT_MASK_POINTER_MOTION | XCB_EVENT_MASK_BUTTON_PRESS |
                        XCB_EVENT_MASK_LEAVE_WINDOW};
        }
        xcb_create_window(conn_, depth_, win_, screen_->root, 0, 0, static_cast<uint16_t>(w),
                          static_cast<uint16_t>(h), 0, XCB_WINDOW_CLASS_INPUT_OUTPUT, visual_,
                          mask, vals.data());
        xcb_create_gc(conn_, gc_, win_, 0, nullptr);
    }

    void destroy() {
        if (cr_) {
            cairo_destroy(cr_);
            cr_ = nullptr;
        }
        if (surf_) {
            cairo_surface_destroy(surf_);
            surf_ = nullptr;
        }
        surfW_ = 0;
        surfH_ = 0;
        if (!conn_) return;
        if (gc_ != XCB_NONE) xcb_free_gc(conn_, gc_);
        if (win_ != XCB_NONE) xcb_destroy_window(conn_, win_);
        if (cmap_ != XCB_NONE) xcb_free_colormap(conn_, cmap_);
        xcb_flush(conn_);
        gc_ = XCB_NONE;
        win_ = XCB_NONE;
        cmap_ = XCB_NONE;
        mapped_ = false;
    }

    xcb_connection_t *conn_ = nullptr;
    xcb_screen_t *screen_ = nullptr;
    uint8_t depth_ = 24;
    xcb_visualid_t visual_ = 0;
    xcb_colormap_t cmap_ = XCB_NONE;
    xcb_window_t win_ = XCB_NONE;
    xcb_gcontext_t gc_ = XCB_NONE;
    bool mapped_ = false;
    int lastX_ = 0;
    int lastY_ = 0;
    int lastW_ = 0;
    int lastH_ = 0;
    cairo_surface_t *surf_ = nullptr;
    cairo_t *cr_ = nullptr;
    int surfW_ = 0;
    int surfH_ = 0;
};
#endif

// ---------------------------------------------------------------------------
// Wayland (wlr-layer-shell-v1 + double-buffered wl_shm + ext-background-effect-v1)
// ---------------------------------------------------------------------------
#ifdef SWEET_HAVE_WAYLAND
// Fcitx5's waylandim module exports getInputMethodV2(InputContext *) returning
// fcitx::wayland::ZwpInputMethodV2 *, whose header is internal to fcitx5.
// Mirror its layout and verify both version_ == 1 and wl_proxy_get_class() ==
// "zwp_input_method_v2" before ever using the raw Wayland proxy; if anything
// differs we safely fall back to wlr-layer-shell-v1.
struct ZwpInputMethodV2Mirror {
    fcitx::Signal<void()> activateSignal;
    fcitx::Signal<void()> deactivateSignal;
    fcitx::Signal<void(const char *, uint32_t, uint32_t)> surroundingTextSignal;
    fcitx::Signal<void(uint32_t)> textChangeCauseSignal;
    fcitx::Signal<void(uint32_t, uint32_t)> contentTypeSignal;
    fcitx::Signal<void()> doneSignal;
    fcitx::Signal<void()> unavailableSignal;
    uint32_t version;
    void *userData;
    zwp_input_method_v2 *data;
};

static zwp_input_method_v2 *extractRawInputMethodV2(fcitx::wayland::ZwpInputMethodV2 *im) {
    if (!im) return nullptr;
    const auto *m = reinterpret_cast<const ZwpInputMethodV2Mirror *>(im);
    if (m->version != 1 || !m->data) return nullptr;
    const char *cls = wl_proxy_get_class(reinterpret_cast<wl_proxy *>(m->data));
    if (!cls || std::strcmp(cls, zwp_input_method_v2_interface.name) != 0) {
        return nullptr;
    }
    return m->data;
}

class WaylandPopup {
public:
    enum class PresentResult { Ok, PendingConfigure, Busy, Failed };
    using HoverCb = std::function<void(double, double)>;
    using ClickCb = std::function<void(double, double)>;
    using NotifyCb = std::function<void()>;

    WaylandPopup(wl_display *display, HoverCb onHover, ClickCb onClick, NotifyCb onReady,
                 NotifyCb onConfigured, NotifyCb onInitialClosed, NotifyCb onBufferReleased)
        : display_(display),
          onHover_(std::move(onHover)),
          onClick_(std::move(onClick)),
          onReady_(std::move(onReady)),
          onConfigured_(std::move(onConfigured)),
          onInitialClosed_(std::move(onInitialClosed)),
          onBufferReleased_(std::move(onBufferReleased)) {
        for (auto &slot : slots_) {
            slot.owner = this;
        }
        registry_ = wl_display_get_registry(display_);
        if (registry_) {
            wl_registry_add_listener(registry_, &kRegistryListener, this);
            // Never call wl_display_roundtrip() on fcitx5's shared wl_display*:
            // fcitx5 drives the Wayland event loop itself, and synchronous roundtrips
            // inside callbacks or key dispatch can deadlock or corrupt waylandim.
            wl_display_flush(display_);
        }
    }

    ~WaylandPopup() {
        hide();
        for (auto &slot : slots_) {
            slot.destroy();
        }
        releaseSeat();
        for (auto &out : outputs_) {
            out->destroy();
        }
        outputs_.clear();
        if (bgEffectManager_) ext_background_effect_manager_v1_destroy(bgEffectManager_);
        if (fractionalScaleManager_) {
            wp_fractional_scale_manager_v1_destroy(fractionalScaleManager_);
        }
        if (viewporter_) wp_viewporter_destroy(viewporter_);
        if (layerShell_) {
            if (layerShellVersion_ >= 3) {
                zwlr_layer_shell_v1_destroy(layerShell_);
            } else {
                wl_proxy_destroy(reinterpret_cast<wl_proxy *>(layerShell_));
            }
        }
        if (inputPanel_) zwp_input_panel_v1_destroy(inputPanel_);
        if (shm_) wl_shm_destroy(shm_);
        if (compositor_) wl_compositor_destroy(compositor_);
        if (registry_) wl_registry_destroy(registry_);
    }

    bool ready() const {
        return compositor_ != nullptr && shm_ != nullptr && layerShell_ != nullptr;
    }

    bool configured() const { return configured_; }

    void hide() {
        if (bgEffectSurface_) {
            ext_background_effect_surface_v1_destroy(bgEffectSurface_);
            bgEffectSurface_ = nullptr;
        }
        if (fractionalScale_) {
            wp_fractional_scale_v1_destroy(fractionalScale_);
            fractionalScale_ = nullptr;
        }
        if (viewport_) {
            wp_viewport_destroy(viewport_);
            viewport_ = nullptr;
        }
        preferredScale120_ = 0;
        lastPresentedScale120_ = 0;
        lastBlurActive_ = false;
        lastBlurW_ = 0;
        lastBlurH_ = 0;
        if (imPopupSurface_) {
            zwp_input_popup_surface_v2_destroy(imPopupSurface_);
            imPopupSurface_ = nullptr;
            imPopupOwner_ = nullptr;
        }
        if (panelSurface_) {
            zwp_input_panel_surface_v1_destroy(panelSurface_);
            panelSurface_ = nullptr;
        }
        if (layerSurface_) {
            zwlr_layer_surface_v1_destroy(layerSurface_);
            layerSurface_ = nullptr;
        }
        if (surface_) {
            wl_surface_destroy(surface_);
            surface_ = nullptr;
        }
        for (auto &slot : slots_) {
            if (slot.busy) {
                slot.destroy();
            }
        }
        hostingOutput_ = nullptr;
        configured_ = false;
        pointerInside_ = false;
        if (display_) wl_display_flush(display_);
    }

    PresentResult present(SweetPanelRenderer &renderer, const fcitx::Rect &cursor,
                          zwp_input_method_v2 *rawIm = nullptr, bool inputMethodV1 = false) {
        if (!ready()) return PresentResult::Failed;
        const int w = renderer.width();
        const int h = renderer.height();
        if (w <= 0 || h <= 0) {
            hide();
            return PresentResult::Failed;
        }

        if (rawIm) {
            // Wayland native input-method-v2 popup: the compositor positions the
            // surface directly at the focused text caret (Niri, Hyprland, Sway, ...).
            if (layerSurface_ || panelSurface_ || (imPopupSurface_ && imPopupOwner_ != rawIm)) {
                hide();
            }
            if (!surface_) {
                surface_ = wl_compositor_create_surface(compositor_);
                if (!surface_) return PresentResult::Failed;
                wl_surface_add_listener(surface_, &kSurfaceListener, &surfaceTag_);
                attachSurfaceExtensions();
                imPopupSurface_ = zwp_input_method_v2_get_input_popup_surface(rawIm, surface_);
                if (!imPopupSurface_) {
                    hide();
                    return PresentResult::Failed;
                }
                imPopupOwner_ = rawIm;
                configured_ = true;
            }
        } else if (inputMethodV1 && inputPanel_) {
            // input-method-v1, as KWin uses for its virtual keyboard: an overlay
            // panel, which the compositor shows next to the text cursor. The
            // input method does not learn the cursor position in this protocol.
            if (layerSurface_ || imPopupSurface_) {
                hide();
            }
            if (!surface_) {
                surface_ = wl_compositor_create_surface(compositor_);
                if (!surface_) return PresentResult::Failed;
                wl_surface_add_listener(surface_, &kSurfaceListener, &surfaceTag_);
                attachSurfaceExtensions();
                panelSurface_ = zwp_input_panel_v1_get_input_panel_surface(inputPanel_, surface_);
                if (!panelSurface_) {
                    hide();
                    return PresentResult::Failed;
                }
                zwp_input_panel_surface_v1_set_overlay_panel(panelSurface_);
                configured_ = true;
            }
        } else {
            if (imPopupSurface_ || panelSurface_) {
                hide();
            }
            if (!surface_) {
                surface_ = wl_compositor_create_surface(compositor_);
                if (!surface_) return PresentResult::Failed;
                wl_surface_add_listener(surface_, &kSurfaceListener, &surfaceTag_);
                attachSurfaceExtensions();
                layerSurface_ = zwlr_layer_shell_v1_get_layer_surface(
                    layerShell_, surface_, nullptr, ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY, "sweet-ime");
                if (!layerSurface_) {
                    hide();
                    return PresentResult::Failed;
                }
                zwlr_layer_surface_v1_add_listener(layerSurface_, &kLayerSurfaceListener, this);
                zwlr_layer_surface_v1_set_keyboard_interactivity(
                    layerSurface_, ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_NONE);
                zwlr_layer_surface_v1_set_exclusive_zone(layerSurface_, -1);
                configured_ = false;
            }

            lastCursor_ = cursor;
            lastW_ = w;
            lastH_ = h;
            applyPlacement();
            zwlr_layer_surface_v1_set_size(layerSurface_, static_cast<uint32_t>(w),
                                           static_cast<uint32_t>(h));

            if (!configured_) {
                // Commit the initial role state and wait asynchronously for
                // zwlr_layer_surface_v1.configure via fcitx5's Wayland event loop.
                wl_surface_commit(surface_);
                wl_display_flush(display_);
                return PresentResult::PendingConfigure;
            }
        }

        // Apply Wayland ext-background-effect-v1 compositor blur when translucent.
        if (bgEffectManager_ && blurSupported_) {
            const bool wantBlur = renderer.bgAlpha() < 0.99f && renderer.backgroundBlur();
            if (wantBlur) {
                if (!bgEffectSurface_) {
                    bgEffectSurface_ = ext_background_effect_manager_v1_get_background_effect(
                        bgEffectManager_, surface_);
                    lastBlurActive_ = false;
                }
                if (bgEffectSurface_ && (!lastBlurActive_ || lastBlurW_ != w || lastBlurH_ != h)) {
                    wl_region *region = wl_compositor_create_region(compositor_);
                    if (region) {
                        const int rx = static_cast<int>(SHADOW_PAD);
                        const int ry = static_cast<int>(SHADOW_PAD);
                        const int rw = std::max(0, w - 2 * rx);
                        const int rh = std::max(0, h - 2 * ry);
                        wl_region_add(region, rx, ry, rw, rh);
                        ext_background_effect_surface_v1_set_blur_region(bgEffectSurface_, region);
                        wl_region_destroy(region);
                        lastBlurActive_ = true;
                        lastBlurW_ = w;
                        lastBlurH_ = h;
                    }
                }
            } else if (bgEffectSurface_ && lastBlurActive_) {
                ext_background_effect_surface_v1_set_blur_region(bgEffectSurface_, nullptr);
                lastBlurActive_ = false;
            }
        }

        attachSurfaceExtensions();

        const uint32_t scale120 = effectiveScale120();
        const bool useViewport = (viewport_ != nullptr);
        const int intScale =
            (!useViewport && compositorVersion_ >= 3) ? std::max(1, currentOutputScale()) : 1;
        // Per wp_fractional_scale_v1: round halfway away from zero when using
        // fractional scaling + wp_viewport; otherwise use exact integer multiples.
        constexpr int64_t MAX_BUF_DIM = 8192;
        const int64_t rawBufW = useViewport
                                    ? (static_cast<int64_t>(w) * scale120 + 60) / 120
                                    : static_cast<int64_t>(w) * intScale;
        const int64_t rawBufH = useViewport
                                    ? (static_cast<int64_t>(h) * scale120 + 60) / 120
                                    : static_cast<int64_t>(h) * intScale;
        const int bufW = static_cast<int>(std::clamp<int64_t>(rawBufW, 1, MAX_BUF_DIM));
        const int bufH = static_cast<int>(std::clamp<int64_t>(rawBufH, 1, MAX_BUF_DIM));

        bool allocFailed = false;
        ShmSlot *slot = acquireSlot(bufW, bufH, allocFailed);
        if (!slot) {
            return allocFailed ? PresentResult::Failed : PresentResult::Busy;
        }

        cairo_surface_t *surf = cairo_image_surface_create_for_data(
            static_cast<unsigned char *>(slot->data), CAIRO_FORMAT_ARGB32, bufW, bufH, bufW * 4);
        if (!surf || cairo_surface_status(surf) != CAIRO_STATUS_SUCCESS) {
            if (surf) cairo_surface_destroy(surf);
            return PresentResult::Failed;
        }
        cairo_t *cr = cairo_create(surf);
        if (!cr || cairo_status(cr) != CAIRO_STATUS_SUCCESS) {
            if (cr) cairo_destroy(cr);
            cairo_surface_destroy(surf);
            return PresentResult::Failed;
        }
        if (bufW != w || bufH != h) {
            cairo_scale(cr, static_cast<double>(bufW) / static_cast<double>(w),
                        static_cast<double>(bufH) / static_cast<double>(h));
        }
        renderer.paint(cr, static_cast<double>(w), static_cast<double>(h));
        cairo_surface_flush(surf);
        cairo_destroy(cr);
        cairo_surface_destroy(surf);

        slot->busy = true;
        lastPresentedScale120_ = useViewport ? scale120 : static_cast<uint32_t>(intScale * 120);
        wl_surface_attach(surface_, slot->buffer, 0, 0);
        if (useViewport) {
            // wp_fractional_scale_v1 requires wl_surface buffer_scale == 1 when
            // wp_viewport.set_destination maps the scaled buffer to logical size.
            if (compositorVersion_ >= 3) {
                wl_surface_set_buffer_scale(surface_, 1);
            }
            wp_viewport_set_destination(viewport_, w, h);
        } else if (compositorVersion_ >= 3) {
            wl_surface_set_buffer_scale(surface_, intScale);
        }
        if (compositorVersion_ >= 4) {
            wl_surface_damage_buffer(surface_, 0, 0, bufW, bufH);
        } else {
            wl_surface_damage(surface_, 0, 0, w, h);
        }
        wl_surface_commit(surface_);
        wl_display_flush(display_);
        return PresentResult::Ok;
    }

private:
    struct ShmSlot {
        WaylandPopup *owner = nullptr;
        wl_shm_pool *pool = nullptr;
        wl_buffer *buffer = nullptr;
        void *data = nullptr;
        size_t size = 0;
        int w = 0;
        int h = 0;
        bool busy = false;

        void destroy() {
            if (buffer) {
                wl_buffer_destroy(buffer);
                buffer = nullptr;
            }
            if (pool) {
                wl_shm_pool_destroy(pool);
                pool = nullptr;
            }
            if (data) {
                munmap(data, size);
                data = nullptr;
            }
            size = 0;
            w = 0;
            h = 0;
            busy = false;
        }

        bool ensure(wl_shm *shm, int nw, int nh) {
            if (nw <= 0 || nh <= 0 || nw > 8192 || nh > 8192) return false;
            if (buffer && w == nw && h == nh) return true;
            const size_t stride = static_cast<size_t>(nw) * 4;
            const size_t nsize = stride * static_cast<size_t>(nh);
            if (stride > static_cast<size_t>(std::numeric_limits<int32_t>::max()) ||
                nsize == 0 || nsize > static_cast<size_t>(std::numeric_limits<int32_t>::max())) {
                return false;
            }
            if (pool && nsize <= size) {
                if (buffer) {
                    wl_buffer_destroy(buffer);
                    buffer = nullptr;
                }
                buffer = wl_shm_pool_create_buffer(pool, 0, nw, nh, static_cast<int32_t>(stride),
                                                   WL_SHM_FORMAT_ARGB8888);
                if (!buffer) return false;
                wl_buffer_add_listener(buffer, &kBufferListener, this);
                w = nw;
                h = nh;
                busy = false;
                return true;
            }
            destroy();
            const int fd = memfd_create("sweetui-shm", MFD_CLOEXEC);
            if (fd < 0) return false;
            if (ftruncate(fd, static_cast<off_t>(nsize)) < 0) {
                close(fd);
                return false;
            }
            void *mem = mmap(nullptr, nsize, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
            if (mem == MAP_FAILED) {
                close(fd);
                return false;
            }
            pool = wl_shm_create_pool(shm, fd, static_cast<int32_t>(nsize));
            close(fd);
            if (!pool) {
                munmap(mem, nsize);
                return false;
            }
            buffer = wl_shm_pool_create_buffer(pool, 0, nw, nh, nw * 4, WL_SHM_FORMAT_ARGB8888);
            if (!buffer) {
                wl_shm_pool_destroy(pool);
                pool = nullptr;
                munmap(mem, nsize);
                return false;
            }
            wl_buffer_add_listener(buffer, &kBufferListener, this);
            data = mem;
            size = nsize;
            w = nw;
            h = nh;
            busy = false;
            return true;
        }

        static void onRelease(void *user, wl_buffer *) {
            auto *slot = static_cast<ShmSlot *>(user);
            slot->busy = false;
            if (slot->owner && slot->owner->onBufferReleased_) {
                slot->owner->onBufferReleased_();
            }
        }

        static constexpr wl_buffer_listener kBufferListener = {
            .release = onRelease,
        };
    };

    ShmSlot *acquireSlot(int w, int h, bool &allocFailed) {
        allocFailed = false;
        for (auto &slot : slots_) {
            if (!slot.busy) {
                if (slot.ensure(shm_, w, h)) {
                    return &slot;
                }
                allocFailed = true;
                return nullptr;
            }
        }
        return nullptr;
    }

    struct OutputInfo {
        WaylandPopup *owner = nullptr;
        uint32_t name = 0;
        uint32_t version = 1;
        wl_output *output = nullptr;
        int32_t modeW = 0;
        int32_t modeH = 0;
        int32_t scale = 1;
        int32_t transform = WL_OUTPUT_TRANSFORM_NORMAL;

        void destroy() {
            if (!output) return;
            if (version >= 3) {
                wl_output_release(output);
            } else {
                wl_output_destroy(output);
            }
            output = nullptr;
        }

        int logicalW() const {
            if (modeW <= 0 || modeH <= 0) return 0;
            const bool rotated = (transform == WL_OUTPUT_TRANSFORM_90 ||
                                  transform == WL_OUTPUT_TRANSFORM_270 ||
                                  transform == WL_OUTPUT_TRANSFORM_FLIPPED_90 ||
                                  transform == WL_OUTPUT_TRANSFORM_FLIPPED_270);
            const int rawW = rotated ? modeH : modeW;
            return std::max(1, rawW / std::max(1, scale));
        }

        int logicalH() const {
            if (modeW <= 0 || modeH <= 0) return 0;
            const bool rotated = (transform == WL_OUTPUT_TRANSFORM_90 ||
                                  transform == WL_OUTPUT_TRANSFORM_270 ||
                                  transform == WL_OUTPUT_TRANSFORM_FLIPPED_90 ||
                                  transform == WL_OUTPUT_TRANSFORM_FLIPPED_270);
            const int rawH = rotated ? modeW : modeH;
            return std::max(1, rawH / std::max(1, scale));
        }
    };

    std::pair<int, int> currentOutputBounds() const {
        if (hostingOutput_) {
            for (const auto &out : outputs_) {
                if (out->output == hostingOutput_) {
                    return {out->logicalW(), out->logicalH()};
                }
            }
        }
        // Before wl_surface.enter reports the hosting output, use the sole output on single-output
        // setups, or the conservative minimum across all outputs on multi-output setups so the
        // initial surface is guaranteed visible and receives wl_surface.enter.
        int minW = 0;
        int minH = 0;
        for (const auto &out : outputs_) {
            const int lw = out->logicalW();
            const int lh = out->logicalH();
            if (lw > 0 && (minW == 0 || lw < minW)) minW = lw;
            if (lh > 0 && (minH == 0 || lh < minH)) minH = lh;
        }
        return {minW, minH};
    }

    void applyPlacement() {
        if (!layerSurface_ || lastW_ <= 0 || lastH_ <= 0) return;
        const bool hasCursor = (lastCursor_.left() != 0 || lastCursor_.top() != 0 ||
                                lastCursor_.width() > 0 || lastCursor_.height() > 0);
        if (hasCursor) {
            const auto [outW, outH] = currentOutputBounds();
            zwlr_layer_surface_v1_set_anchor(
                layerSurface_,
                ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP | ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT);
            int mx = lastCursor_.left() - static_cast<int>(SHADOW_PAD);
            int my = lastCursor_.bottom() + 4 - static_cast<int>(SHADOW_PAD);
            if (outH > 0 && my + lastH_ > outH) {
                my = lastCursor_.top() - lastH_ - 4 + static_cast<int>(SHADOW_PAD);
            }
            if (outW > 0) {
                mx = std::clamp(mx, 0, std::max(0, outW - lastW_));
            } else {
                mx = std::max(0, mx);
            }
            if (outH > 0) {
                my = std::clamp(my, 0, std::max(0, outH - lastH_));
            } else {
                my = std::max(0, my);
            }
            zwlr_layer_surface_v1_set_margin(layerSurface_, my, 0, 0, mx);
        } else {
            zwlr_layer_surface_v1_set_anchor(layerSurface_, ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM);
            zwlr_layer_surface_v1_set_margin(layerSurface_, 0, 0, 36, 0);
        }
    }

    void attachSurfaceExtensions() {
        if (!surface_ || !viewporter_ || !fractionalScaleManager_ || viewport_ ||
            fractionalScale_) {
            return;
        }
        preferredScale120_ = 0;
        viewport_ = wp_viewporter_get_viewport(viewporter_, surface_);
        if (!viewport_) return;
        fractionalScale_ =
            wp_fractional_scale_manager_v1_get_fractional_scale(fractionalScaleManager_, surface_);
        if (fractionalScale_) {
            wp_fractional_scale_v1_add_listener(fractionalScale_, &kFractionalScaleListener, this);
        } else {
            wp_viewport_destroy(viewport_);
            viewport_ = nullptr;
        }
    }

    int currentOutputScale() const {
        if (hostingOutput_) {
            for (const auto &out : outputs_) {
                if (out->output == hostingOutput_) {
                    return std::clamp(out->scale, 1, 8);
                }
            }
        }
        if (outputs_.size() == 1) {
            return std::clamp(outputs_[0]->scale, 1, 8);
        }
        return 1;
    }

    uint32_t effectiveScale120() const {
        if (preferredScale120_ > 0) return preferredScale120_;
        if (lastPreferredScale120_ > 0) return lastPreferredScale120_;
        return static_cast<uint32_t>(currentOutputScale() * 120);
    }

    void notifyScaleIfChanged() {
        if (!surface_ || !configured_ || !onConfigured_) return;
        const uint32_t target =
            viewport_ ? effectiveScale120()
                      : static_cast<uint32_t>((compositorVersion_ >= 3 ? currentOutputScale() : 1) *
                                              120);
        if (lastPresentedScale120_ != 0 && target != lastPresentedScale120_) {
            onConfigured_();
        }
    }

    static void onSurfaceEnter(void *data, wl_surface *, wl_output *output) {
        auto *self = static_cast<SurfaceTag *>(data)->owner;
        if (self->hostingOutput_ != output) {
            self->hostingOutput_ = output;
            if (self->surface_ && self->layerSurface_ && self->configured_) {
                self->applyPlacement();
                wl_surface_commit(self->surface_);
                wl_display_flush(self->display_);
            }
            self->notifyScaleIfChanged();
        }
    }

    static void onSurfaceLeave(void *data, wl_surface *, wl_output *output) {
        auto *self = static_cast<SurfaceTag *>(data)->owner;
        if (self->hostingOutput_ == output) {
            self->hostingOutput_ = nullptr;
        }
    }

    static constexpr wl_surface_listener kSurfaceListener = {
        .enter = onSurfaceEnter,
        .leave = onSurfaceLeave,
    };

    static void onGlobal(void *data, wl_registry *reg, uint32_t name, const char *iface,
                         uint32_t version) {
        auto *self = static_cast<WaylandPopup *>(data);
        const bool wasReady = self->ready();
        if (std::strcmp(iface, wl_compositor_interface.name) == 0 && !self->compositor_) {
            self->compositorVersion_ = std::min(version, 4u);
            self->compositor_ = static_cast<wl_compositor *>(
                wl_registry_bind(reg, name, &wl_compositor_interface, self->compositorVersion_));
        } else if (std::strcmp(iface, wl_shm_interface.name) == 0 && !self->shm_) {
            self->shm_ = static_cast<wl_shm *>(
                wl_registry_bind(reg, name, &wl_shm_interface, 1));
        } else if (std::strcmp(iface, wp_viewporter_interface.name) == 0 && !self->viewporter_) {
            self->viewporter_ = static_cast<wp_viewporter *>(
                wl_registry_bind(reg, name, &wp_viewporter_interface, 1));
            if (self->surface_ && !self->viewport_ && self->fractionalScaleManager_) {
                self->attachSurfaceExtensions();
                if (self->display_) wl_display_flush(self->display_);
            }
        } else if (std::strcmp(iface, wp_fractional_scale_manager_v1_interface.name) == 0 &&
                   !self->fractionalScaleManager_) {
            self->fractionalScaleManager_ = static_cast<wp_fractional_scale_manager_v1 *>(
                wl_registry_bind(reg, name, &wp_fractional_scale_manager_v1_interface, 1));
            if (self->surface_ && !self->viewport_ && self->viewporter_) {
                self->attachSurfaceExtensions();
                if (self->display_) wl_display_flush(self->display_);
            }
        } else if (std::strcmp(iface, zwlr_layer_shell_v1_interface.name) == 0 && !self->layerShell_) {
            self->layerShellVersion_ = std::min(version, 3u);
            self->layerShell_ = static_cast<zwlr_layer_shell_v1 *>(wl_registry_bind(
                reg, name, &zwlr_layer_shell_v1_interface, self->layerShellVersion_));
        } else if (std::strcmp(iface, zwp_input_panel_v1_interface.name) == 0 && !self->inputPanel_) {
            self->inputPanel_ = static_cast<zwp_input_panel_v1 *>(
                wl_registry_bind(reg, name, &zwp_input_panel_v1_interface, 1));
        } else if (std::strcmp(iface, ext_background_effect_manager_v1_interface.name) == 0 &&
                   !self->bgEffectManager_) {
            self->bgEffectManager_ = static_cast<ext_background_effect_manager_v1 *>(
                wl_registry_bind(reg, name, &ext_background_effect_manager_v1_interface, 1));
            if (self->bgEffectManager_) {
                self->bgEffectName_ = name;
                ext_background_effect_manager_v1_add_listener(self->bgEffectManager_,
                                                              &kBgEffectListener, self);
            }
        } else if (std::strcmp(iface, wl_output_interface.name) == 0) {
            auto info = std::make_unique<OutputInfo>();
            info->owner = self;
            info->name = name;
            info->version = std::min(version, 3u);
            info->output = static_cast<wl_output *>(
                wl_registry_bind(reg, name, &wl_output_interface, info->version));
            if (info->output) {
                wl_output_add_listener(info->output, &kOutputListener, info.get());
                self->outputs_.push_back(std::move(info));
            }
        } else if (std::strcmp(iface, wl_seat_interface.name) == 0 && !self->seat_) {
            self->seatVersion_ = std::min(version, 5u);
            self->seat_ = static_cast<wl_seat *>(
                wl_registry_bind(reg, name, &wl_seat_interface, self->seatVersion_));
            if (self->seat_) {
                self->seatName_ = name;
                wl_seat_add_listener(self->seat_, &kSeatListener, self);
            } else {
                self->seatVersion_ = 0;
            }
        }
        if (!wasReady && self->ready() && self->onReady_) {
            self->onReady_();
        }
    }

    static void onGlobalRemove(void *data, wl_registry *, uint32_t name) {
        auto *self = static_cast<WaylandPopup *>(data);
        if (self->seat_ && self->seatName_ == name) {
            self->releaseSeat();
            return;
        }
        if (self->bgEffectManager_ && self->bgEffectName_ == name) {
            if (self->bgEffectSurface_) {
                ext_background_effect_surface_v1_destroy(self->bgEffectSurface_);
                self->bgEffectSurface_ = nullptr;
            }
            ext_background_effect_manager_v1_destroy(self->bgEffectManager_);
            self->bgEffectManager_ = nullptr;
            self->bgEffectName_ = 0;
            self->blurSupported_ = false;
            self->lastBlurActive_ = false;
            return;
        }
        for (auto it = self->outputs_.begin(); it != self->outputs_.end(); ++it) {
            if ((*it)->name == name) {
                if (self->hostingOutput_ == (*it)->output) {
                    self->hostingOutput_ = nullptr;
                }
                (*it)->destroy();
                self->outputs_.erase(it);
                break;
            }
        }
    }

    static constexpr wl_registry_listener kRegistryListener = {
        .global = onGlobal,
        .global_remove = onGlobalRemove,
    };

    static void onOutputGeometry(void *data, wl_output *, int32_t, int32_t, int32_t, int32_t,
                                 int32_t, const char *, const char *, int32_t transform) {
        static_cast<OutputInfo *>(data)->transform = transform;
    }
    static void onOutputMode(void *data, wl_output *, uint32_t flags, int32_t w, int32_t h,
                             int32_t) {
        if ((flags & WL_OUTPUT_MODE_CURRENT) != 0 && w > 0 && h > 0) {
            auto *info = static_cast<OutputInfo *>(data);
            info->modeW = w;
            info->modeH = h;
        }
    }
    static void onOutputDone(void *data, wl_output *) {
        auto *info = static_cast<OutputInfo *>(data);
        auto *self = info->owner;
        if (!self || !self->surface_ || !self->configured_) {
            return;
        }
        if (self->hostingOutput_ == info->output || self->hostingOutput_ == nullptr) {
            if (self->layerSurface_) {
                self->applyPlacement();
                wl_surface_commit(self->surface_);
                wl_display_flush(self->display_);
            }
            self->notifyScaleIfChanged();
        }
    }
    static void onOutputScale(void *data, wl_output *, int32_t factor) {
        if (factor > 0) {
            static_cast<OutputInfo *>(data)->scale = factor;
        }
    }

    static constexpr wl_output_listener kOutputListener = {
        .geometry = onOutputGeometry,
        .mode = onOutputMode,
        .done = onOutputDone,
        .scale = onOutputScale,
    };

    void releasePointer() {
        if (pointer_) {
            if (seatVersion_ >= 3) {
                wl_pointer_release(pointer_);
            } else {
                wl_pointer_destroy(pointer_);
            }
            pointer_ = nullptr;
        }
        pointerInside_ = false;
    }

    void releaseSeat() {
        releasePointer();
        if (seat_) {
            if (seatVersion_ >= 5) {
                wl_seat_release(seat_);
            } else {
                wl_seat_destroy(seat_);
            }
            seat_ = nullptr;
            seatVersion_ = 0;
            seatName_ = 0;
        }
    }

    static void onSeatCapabilities(void *data, wl_seat *seat, uint32_t caps) {
        auto *self = static_cast<WaylandPopup *>(data);
        const bool hasPtr = (caps & WL_SEAT_CAPABILITY_POINTER) != 0;
        if (hasPtr && !self->pointer_) {
            self->pointer_ = wl_seat_get_pointer(seat);
            if (self->pointer_) {
                wl_pointer_add_listener(self->pointer_, &kPointerListener, self);
            }
        } else if (!hasPtr && self->pointer_) {
            self->releasePointer();
        }
    }

    static void onSeatName(void *, wl_seat *, const char *) {}

    static constexpr wl_seat_listener kSeatListener = {
        .capabilities = onSeatCapabilities,
        .name = onSeatName,
    };

    static void onPointerEnter(void *data, wl_pointer *, uint32_t, wl_surface *surf,
                               wl_fixed_t sx, wl_fixed_t sy) {
        auto *self = static_cast<WaylandPopup *>(data);
        if (surf == self->surface_) {
            self->pointerInside_ = true;
            self->ptrX_ = wl_fixed_to_double(sx);
            self->ptrY_ = wl_fixed_to_double(sy);
            if (self->onHover_) self->onHover_(self->ptrX_, self->ptrY_);
        }
    }

    static void onPointerLeave(void *data, wl_pointer *, uint32_t, wl_surface *surf) {
        auto *self = static_cast<WaylandPopup *>(data);
        if (surf == self->surface_) {
            self->pointerInside_ = false;
            if (self->onHover_) self->onHover_(-1.0, -1.0);
        }
    }

    static void onPointerMotion(void *data, wl_pointer *, uint32_t, wl_fixed_t sx, wl_fixed_t sy) {
        auto *self = static_cast<WaylandPopup *>(data);
        if (!self->pointerInside_) return;
        self->ptrX_ = wl_fixed_to_double(sx);
        self->ptrY_ = wl_fixed_to_double(sy);
        if (self->onHover_) self->onHover_(self->ptrX_, self->ptrY_);
    }

    static void onPointerButton(void *data, wl_pointer *, uint32_t, uint32_t, uint32_t button,
                                uint32_t state) {
        auto *self = static_cast<WaylandPopup *>(data);
        if (self->pointerInside_ && button == BTN_LEFT &&
            state == WL_POINTER_BUTTON_STATE_PRESSED && self->onClick_) {
            self->onClick_(self->ptrX_, self->ptrY_);
        }
    }

    static void onPointerAxis(void *, wl_pointer *, uint32_t, uint32_t, wl_fixed_t) {}
    static void onPointerFrame(void *, wl_pointer *) {}
    static void onPointerAxisSource(void *, wl_pointer *, uint32_t) {}
    static void onPointerAxisStop(void *, wl_pointer *, uint32_t, uint32_t) {}
    static void onPointerAxisDiscrete(void *, wl_pointer *, uint32_t, int32_t) {}

    static constexpr wl_pointer_listener kPointerListener = {
        .enter = onPointerEnter,
        .leave = onPointerLeave,
        .motion = onPointerMotion,
        .button = onPointerButton,
        .axis = onPointerAxis,
        .frame = onPointerFrame,
        .axis_source = onPointerAxisSource,
        .axis_stop = onPointerAxisStop,
        .axis_discrete = onPointerAxisDiscrete,
    };

    static void onLayerConfigure(void *data, zwlr_layer_surface_v1 *ls, uint32_t serial,
                                 uint32_t, uint32_t) {
        auto *self = static_cast<WaylandPopup *>(data);
        zwlr_layer_surface_v1_ack_configure(ls, serial);
        const bool first = !self->configured_;
        self->configured_ = true;
        if (first && self->onConfigured_) {
            self->onConfigured_();
        }
    }

    static void onLayerClosed(void *data, zwlr_layer_surface_v1 *) {
        auto *self = static_cast<WaylandPopup *>(data);
        const bool wasConfigured = self->configured_;
        self->hide();
        if (!wasConfigured && self->onInitialClosed_) {
            self->onInitialClosed_();
        }
    }

    static void onPreferredScale(void *data, wp_fractional_scale_v1 *, uint32_t scale) {
        if (scale == 0) return;
        const uint32_t clamped = std::clamp(scale, 60u, 960u);
        auto *self = static_cast<WaylandPopup *>(data);
        self->preferredScale120_ = clamped;
        self->lastPreferredScale120_ = clamped;
        self->notifyScaleIfChanged();
    }

    static constexpr wp_fractional_scale_v1_listener kFractionalScaleListener = {
        .preferred_scale = onPreferredScale,
    };

    static void onBgEffectCapabilities(void *data, ext_background_effect_manager_v1 *,
                                       uint32_t flags) {
        auto *self = static_cast<WaylandPopup *>(data);
        self->blurSupported_ = (flags & EXT_BACKGROUND_EFFECT_MANAGER_V1_CAPABILITY_BLUR) != 0;
    }

    static constexpr ext_background_effect_manager_v1_listener kBgEffectListener = {
        .capabilities = onBgEffectCapabilities,
    };

    static constexpr zwlr_layer_surface_v1_listener kLayerSurfaceListener = {
        .configure = onLayerConfigure,
        .closed = onLayerClosed,
    };

    wl_display *display_ = nullptr;
    wl_registry *registry_ = nullptr;
    wl_compositor *compositor_ = nullptr;
    uint32_t compositorVersion_ = 1;
    wl_shm *shm_ = nullptr;
    wp_viewporter *viewporter_ = nullptr;
    wp_viewport *viewport_ = nullptr;
    wp_fractional_scale_manager_v1 *fractionalScaleManager_ = nullptr;
    wp_fractional_scale_v1 *fractionalScale_ = nullptr;
    uint32_t preferredScale120_ = 0;
    uint32_t lastPreferredScale120_ = 0;
    uint32_t lastPresentedScale120_ = 0;
    std::vector<std::unique_ptr<OutputInfo>> outputs_;
    wl_output *hostingOutput_ = nullptr;
    wl_seat *seat_ = nullptr;
    wl_pointer *pointer_ = nullptr;
    zwlr_layer_shell_v1 *layerShell_ = nullptr;
    uint32_t layerShellVersion_ = 1;
    ext_background_effect_manager_v1 *bgEffectManager_ = nullptr;
    ext_background_effect_surface_v1 *bgEffectSurface_ = nullptr;
    uint32_t bgEffectName_ = 0;
    uint32_t seatVersion_ = 0;
    uint32_t seatName_ = 0;
    bool blurSupported_ = false;
    bool lastBlurActive_ = false;
    int lastBlurW_ = 0;
    int lastBlurH_ = 0;
    wl_surface *surface_ = nullptr;
    zwlr_layer_surface_v1 *layerSurface_ = nullptr;
    zwp_input_popup_surface_v2 *imPopupSurface_ = nullptr;
    zwp_input_panel_v1 *inputPanel_ = nullptr;
    // The user data of surface_. Other addons on the same connection, such as
    // classicui, get pointer and touch events for this surface too, and read
    // its user data as their own surface wrapper, whose window pointer they
    // dereference without a check. Leading zeros make that pointer null
    // wherever the wrapper keeps it, so they ignore the surface.
    struct SurfaceTag {
        alignas(std::max_align_t) unsigned char zeros[512] = {};
        WaylandPopup *owner = nullptr;
    } surfaceTag_{{}, this};
    zwp_input_panel_surface_v1 *panelSurface_ = nullptr;
    zwp_input_method_v2 *imPopupOwner_ = nullptr;
    std::array<ShmSlot, 4> slots_{};
    fcitx::Rect lastCursor_{};
    int lastW_ = 0;
    int lastH_ = 0;
    bool configured_ = false;
    bool pointerInside_ = false;
    double ptrX_ = 0.0;
    double ptrY_ = 0.0;
    HoverCb onHover_;
    ClickCb onClick_;
    NotifyCb onReady_;
    NotifyCb onConfigured_;
    NotifyCb onInitialClosed_;
    NotifyCb onBufferReleased_;
};
#endif

// ---------------------------------------------------------------------------
// SweetUI fcitx5 UserInterface addon
// ---------------------------------------------------------------------------
class SweetUI : public fcitx::UserInterface {
public:
    explicit SweetUI(fcitx::Instance *instance) : instance_(instance) {
#ifdef SWEET_HAVE_WAYLAND
        if (auto *wayland = instance_->addonManager().addon("wayland", true)) {
            wlCreated_ = wayland->call<fcitx::IWaylandModule::addConnectionCreatedCallback>(
                [this](const std::string &name, wl_display *display, fcitx::FocusGroup *) {
                    auto popup = std::make_unique<WaylandPopup>(
                        display,
                        [this, name](double x, double y) { onHover(BackendKind::Wayland, name, x, y); },
                        [this, name](double x, double y) { onClick(BackendKind::Wayland, name, x, y); },
                        [this]() {
                            notifyAvailability();
                            if (!suspended_ && renderer_.visible()) {
                                renderNow();
                            }
                        },
                        [this, name]() {
                            if (!suspended_ && renderer_.visible() &&
                                presentedKind_ == BackendKind::Wayland && presentedName_ == name) {
                                retryCount_ = 0;
                                renderNow();
                            }
                        },
                        [this, name]() {
                            if (presentedKind_ == BackendKind::Wayland && presentedName_ == name) {
                                presentedKind_ = BackendKind::None;
                                presentedName_.clear();
                                if (!suspended_ && renderer_.visible() && retryCount_ < 3) {
                                    ++retryCount_;
                                    ensureTimer();
                                } else {
                                    stopTimer();
                                }
                            }
                        },
                        [this, name]() {
                            if (!suspended_ && pendingPresent_ && renderer_.visible() &&
                                presentedKind_ == BackendKind::Wayland && presentedName_ == name) {
                                busyTicks_ = 0;
                                ensureTimer();
                            }
                        });
                    wlPopups_[name] = std::move(popup);
                    // Notify even when the popup is not ready yet: availability
                    // already changed, and an existing XCB selection must be
                    // re-evaluated.
                    notifyAvailability();
                });
            wlClosed_ = wayland->call<fcitx::IWaylandModule::addConnectionClosedCallback>(
                [this](const std::string &name, wl_display *) {
                    if (presentedKind_ == BackendKind::Wayland && presentedName_ == name) {
                        presentedKind_ = BackendKind::None;
                        presentedName_.clear();
                    }
                    wlPopups_.erase(name);
                    notifyAvailability();
                });
        }
#endif
#ifdef SWEET_HAVE_XCB
        if (auto *xcb = instance_->addonManager().addon("xcb", true)) {
            xcb_ = xcb;
            xcbCreated_ = xcb->call<fcitx::IXCBModule::addConnectionCreatedCallback>(
                [this, xcb](const std::string &name, xcb_connection_t *conn, int screen,
                            fcitx::FocusGroup *) {
                    xcbPopups_[name] = std::make_unique<XcbPopup>(conn, screen);
                    xcbFilters_[name] = xcb->call<fcitx::IXCBModule::addEventFilter>(
                        name, [this, name](xcb_connection_t *, xcb_generic_event_t *ev) {
                            return handleXcbEvent(name, ev);
                        });
                    notifyAvailability();
                });
            xcbClosed_ = xcb->call<fcitx::IXCBModule::addConnectionClosedCallback>(
                [this](const std::string &name, xcb_connection_t *) {
                    if (presentedKind_ == BackendKind::Xcb && presentedName_ == name) {
                        presentedKind_ = BackendKind::None;
                        presentedName_.clear();
                    }
                    xcbFilters_.erase(name);
                    xcbPopups_.erase(name);
                    notifyAvailability();
                });
        }
#endif
        constructing_ = false;
    }

    ~SweetUI() override {
        setNotificationItemEnabled(false);
        stopTimer();
    }

    bool available() override {
#ifdef SWEET_HAVE_WAYLAND
        bool wayland = false;
        for (const auto &[_, p] : wlPopups_) {
            if (p->ready()) {
                return true;
            }
            wayland = true;
        }
        // A Wayland session without wlr-layer-shell, such as GNOME. An X11
        // popup through XWayland would show at the wrong place for Wayland
        // apps and under the GNOME Shell search, so let kimpanel (the
        // KIMPanel extension) or classicui draw instead. Sweet UI otherwise
        // wins the tie with kimpanel's UIPriority by its name.
        if (wayland) {
            return false;
        }
#endif
#ifdef SWEET_HAVE_XCB
        return !xcbPopups_.empty();
#else
        return false;
#endif
    }

    void suspend() override {
        suspended_ = true;
        hideAll();
        stopTimer();
        setNotificationItemEnabled(false);
    }

    void resume() override {
        suspended_ = false;
        renderer_.reloadConfig();
        setNotificationItemEnabled(true);
    }

    void reloadConfig() override {
        ++snapshotGen_;
        renderer_.reloadConfig();
        if (!suspended_ && renderer_.visible()) {
            renderNow();
        }
    }

    void update(fcitx::UserInterfaceComponent component, fcitx::InputContext *ic) override {
        if (suspended_ || component != fcitx::UserInterfaceComponent::InputPanel || !ic) {
            return;
        }
        PanelSnapshot snap;
        const auto &panel = ic->inputPanel();
        if (!panel.preedit().empty()) {
            snap.preedit = panel.preedit().toString();
        }
        snap.segments = conversionSegments(
            ic, !panel.preedit().empty() ? panel.preedit() : panel.clientPreedit());
        if (!panel.auxUp().empty()) {
            snap.aux_up = panel.auxUp().toString();
        }
        if (!panel.auxDown().empty()) {
            snap.aux_down = panel.auxDown().toString();
        }
        // Like classicui, show the overlay message in place of aux up when the
        // panel is otherwise empty.
        if (panel.empty()) {
            snap.aux_up = overlayMessage(panel);
        }
        if (auto cands = panel.candidateList()) {
            const int n = cands->size();
            for (int i = 0; i < n; ++i) {
                const auto &cand = cands->candidate(i);
                const std::string label = cands->label(i).toString();
                snap.items.push_back({label, cand.text().toString()});
            }
            snap.cursor = cands->cursorIndex();
        }
        if (auto *property = ic->property(sweetime::kSegmentsProperty)) {
            const auto *page = static_cast<sweetime::SegmentsProperty *>(property);
            snap.has_page_info = page->has_page_info;
            snap.page_start = page->page_start;
            snap.page_size = page->page_size;
            snap.total = page->total;
            snap.suggestion = page->suggestion;
        }
        snap.visible = !snap.items.empty() || !snap.preedit.empty() || !snap.aux_up.empty() ||
                       !snap.aux_down.empty() ||
                       (renderer_.segmentPreview() && !snap.segments.empty());

        const bool sameIC = (activeIC_.get() == ic);
        if (!snap.visible && !sameIC) {
            renderer_.hideImmediate();
            hideAll();
            stopTimer();
            activeIC_ = ic->watch();
            activeDisplay_ = ic->display();
            activeCursor_ = ic->cursorRect();
            return;
        }

        activeIC_ = ic->watch();
        activeDisplay_ = ic->display();
        activeCursor_ = ic->cursorRect();
        retryCount_ = 0;
        ++snapshotGen_;
        renderer_.updateData(snap);
        if (snap.visible && presentedKind_ != BackendKind::None) {
            const auto elapsedMs =
                std::chrono::duration<double, std::milli>(Clock::now() - lastPresentAt_).count();
            if (elapsedMs < 16.0) {
                // Coalesce rapid keystrokes to display refresh rate (~60fps) to avoid
                // mid-frame buffer churn and visible flickering while typing fast.
                pendingPresent_ = true;
                ensureTimer();
                return;
            }
        }
        renderNow();
    }

private:
    enum class BackendKind { None, Wayland, Xcb };

    void notifyAvailability() {
        if (!constructing_) {
            instance_->userInterfaceManager().updateAvailability();
        }
    }

    void setNotificationItemEnabled(bool enable) {
#ifdef SWEET_HAVE_NOTIFICATIONITEM
        if (sniEnabled_ == enable) {
            return;
        }
        if (auto *sni = instance_->addonManager().addon("notificationitem", true)) {
            if (enable) {
                sni->call<fcitx::INotificationItem::enable>();
            } else {
                sni->call<fcitx::INotificationItem::disable>();
            }
            sniEnabled_ = enable;
        }
#else
        (void)enable;
#endif
    }

    std::pair<BackendKind, std::string> resolveTarget() const {
        if (activeDisplay_.rfind("wayland:", 0) == 0) {
            const std::string name = activeDisplay_.substr(8);
#ifdef SWEET_HAVE_WAYLAND
            if (auto it = wlPopups_.find(name); it != wlPopups_.end() && it->second->ready()) {
                return {BackendKind::Wayland, name};
            }
#endif
#ifdef SWEET_HAVE_XCB
            if (name.empty() && xcb_) {
                const std::string mainDisp = xcb_->call<fcitx::IXCBModule::mainDisplay>();
                if (!mainDisp.empty() && xcbPopups_.find(mainDisp) != xcbPopups_.end()) {
                    return {BackendKind::Xcb, mainDisp};
                }
            }
#endif
            return {BackendKind::None, {}};
        }
#ifdef SWEET_HAVE_XCB
        if (activeDisplay_.rfind("x11:", 0) == 0) {
            const std::string name = activeDisplay_.substr(4);
            if (xcbPopups_.find(name) != xcbPopups_.end()) {
                return {BackendKind::Xcb, name};
            }
            return {BackendKind::None, {}};
        }
#endif
        // Only fall back to a default connection when no explicit display was named.
        if (activeDisplay_.empty()) {
#ifdef SWEET_HAVE_WAYLAND
            for (const auto &[name, popup] : wlPopups_) {
                if (popup->ready()) {
                    return {BackendKind::Wayland, name};
                }
            }
#endif
#ifdef SWEET_HAVE_XCB
            if (xcb_) {
                const std::string mainDisp = xcb_->call<fcitx::IXCBModule::mainDisplay>();
                if (!mainDisp.empty() && xcbPopups_.find(mainDisp) != xcbPopups_.end()) {
                    return {BackendKind::Xcb, mainDisp};
                }
            }
            if (!xcbPopups_.empty()) {
                return {BackendKind::Xcb, xcbPopups_.begin()->first};
            }
#endif
        }
        return {BackendKind::None, {}};
    }

    void hidePresented() {
#ifdef SWEET_HAVE_WAYLAND
        if (presentedKind_ == BackendKind::Wayland) {
            if (auto it = wlPopups_.find(presentedName_); it != wlPopups_.end()) {
                it->second->hide();
            }
        }
#endif
#ifdef SWEET_HAVE_XCB
        if (presentedKind_ == BackendKind::Xcb) {
            if (auto it = xcbPopups_.find(presentedName_); it != xcbPopups_.end()) {
                it->second->hide();
            }
        }
#endif
        presentedKind_ = BackendKind::None;
        presentedName_.clear();
    }

    // Renders the current panel state without modifying animTimer_.
    // Returns true if another animation or retry tick should be scheduled.
    bool renderFrame() {
        renderer_.tickFadeOut(Clock::now());
        if (!renderer_.visible()) {
            hideAll();
            return false;
        }
        auto [kind, name] = resolveTarget();
        if (kind != presentedKind_ || name != presentedName_) {
            hidePresented();
        }
        bool ok = false;
        bool completed = false;
        bool busy = false;
#ifdef SWEET_HAVE_WAYLAND
        if (kind == BackendKind::Wayland) {
            if (auto it = wlPopups_.find(name); it != wlPopups_.end()) {
                zwp_input_method_v2 *rawIm = nullptr;
                bool inputMethodV1 = false;
                if (auto *ic = activeIC_.get(); ic && ic->frontendName() == "wayland") {
                    inputMethodV1 = true;
                } else if (ic && ic->frontendName() == "wayland_v2") {
                    if (!waylandim_) {
                        waylandim_ = instance_->addonManager().addon("waylandim", true);
                    }
                    if (waylandim_) {
                        auto *im = waylandim_->call<fcitx::IWaylandIMModule::getInputMethodV2>(ic);
                        rawIm = extractRawInputMethodV2(im);
                    }
                }
                const auto res =
                    it->second->present(renderer_, activeCursor_, rawIm, inputMethodV1);
                ok = (res == WaylandPopup::PresentResult::Ok ||
                      res == WaylandPopup::PresentResult::PendingConfigure);
                completed = (res == WaylandPopup::PresentResult::Ok);
                busy = (res == WaylandPopup::PresentResult::Busy);
            }
        }
#endif
#ifdef SWEET_HAVE_XCB
        if (kind == BackendKind::Xcb) {
            if (auto it = xcbPopups_.find(name); it != xcbPopups_.end()) {
                ok = it->second->present(renderer_, activeCursor_);
                completed = ok;
            }
        }
#endif
        if (ok) {
            presentedKind_ = kind;
            presentedName_ = name;
            if (completed) {
                lastPresentAt_ = Clock::now();
                presentedGen_ = snapshotGen_;
                pendingPresent_ = false;
                retryCount_ = 0;
                busyTicks_ = 0;
            }
            return completed && renderer_.needsAnimation();
        }
        if (busy) {
            // Keep the currently visible frame intact while all SHM buffers are
            // still held by the compositor. Retry on a short timer, and if all
            // slots stay busy past the cap, keep pendingPresent_ set so
            // ShmSlot::onRelease resumes presentation as soon as a buffer frees.
            pendingPresent_ = true;
            if (busyTicks_ < 15) {
                ++busyTicks_;
                return true;
            }
            return false;
        }
        hidePresented();
        if (kind != BackendKind::None && retryCount_ < 3) {
            ++retryCount_;
            return true;
        }
        return false;
    }

    void renderNow() {
        if (renderFrame()) {
            ensureTimer();
        } else {
            stopTimer();
        }
    }

    void hideAll() {
#ifdef SWEET_HAVE_WAYLAND
        for (auto &[_, p] : wlPopups_) p->hide();
#endif
#ifdef SWEET_HAVE_XCB
        for (auto &[_, p] : xcbPopups_) p->hide();
#endif
        presentedKind_ = BackendKind::None;
        presentedName_.clear();
        pendingPresent_ = false;
        retryCount_ = 0;
        busyTicks_ = 0;
    }

    void ensureTimer() {
        if (animTimer_) return;
        animTimer_ = instance_->eventLoop().addTimeEvent(
            CLOCK_MONOTONIC, fcitx::now(CLOCK_MONOTONIC) + 16000, 1000,
            [this](fcitx::EventSourceTime *src, uint64_t) {
                if (renderFrame()) {
                    src->setNextInterval(16000);
                    src->setOneShot();
                } else {
                    animTimer_.reset();
                }
                return true;
            });
    }

    void stopTimer() { animTimer_.reset(); }

    void onHover(BackendKind kind, const std::string &name, double x, double y) {
        if (kind != presentedKind_ || name != presentedName_) return;
        if (renderer_.setHover(x, y)) {
            renderNow();
        }
    }

    void onClick(BackendKind kind, const std::string &name, double x, double y) {
        if (kind != presentedKind_ || name != presentedName_) return;
        if (presentedGen_ != snapshotGen_) return;
        const int idx = renderer_.hitTest(x, y);
        if (idx < 0) return;
        auto *ic = activeIC_.get();
        if (!ic) return;
        if (auto cands = ic->inputPanel().candidateList()) {
            if (idx < cands->size()) {
                cands->candidate(idx).select(ic);
            }
        }
    }

#ifdef SWEET_HAVE_XCB
    bool handleXcbEvent(const std::string &name, xcb_generic_event_t *ev) {
        auto it = xcbPopups_.find(name);
        if (it == xcbPopups_.end()) return false;
        const xcb_window_t win = it->second->window();
        if (win == XCB_NONE) return false;
        const uint8_t type = ev->response_type & ~0x80;
        if (type == XCB_MOTION_NOTIFY) {
            auto *m = reinterpret_cast<xcb_motion_notify_event_t *>(ev);
            if (m->event == win) {
                onHover(BackendKind::Xcb, name, m->event_x, m->event_y);
                return true;
            }
        } else if (type == XCB_LEAVE_NOTIFY) {
            auto *l = reinterpret_cast<xcb_leave_notify_event_t *>(ev);
            if (l->event == win) {
                onHover(BackendKind::Xcb, name, -1.0, -1.0);
                return true;
            }
        } else if (type == XCB_BUTTON_PRESS) {
            auto *b = reinterpret_cast<xcb_button_press_event_t *>(ev);
            if (b->event == win && b->detail == 1) {
                onClick(BackendKind::Xcb, name, b->event_x, b->event_y);
                return true;
            }
        }
        return false;
    }
#endif

    fcitx::Instance *instance_;
    SweetPanelRenderer renderer_;
    fcitx::TrackableObjectReference<fcitx::InputContext> activeIC_;
    std::string activeDisplay_;
    fcitx::Rect activeCursor_;
    BackendKind presentedKind_ = BackendKind::None;
    std::string presentedName_;
    int retryCount_ = 0;
    int busyTicks_ = 0;
    uint64_t snapshotGen_ = 0;
    uint64_t presentedGen_ = 0;
    bool pendingPresent_ = false;
    Clock::time_point lastPresentAt_{};
    std::unique_ptr<fcitx::EventSourceTime> animTimer_;
    bool constructing_ = true;
    bool suspended_ = false;
    bool sniEnabled_ = false;

#ifdef SWEET_HAVE_WAYLAND
    fcitx::AddonInstance *waylandim_ = nullptr;
    std::unique_ptr<fcitx::HandlerTableEntry<fcitx::WaylandConnectionCreated>> wlCreated_;
    std::unique_ptr<fcitx::HandlerTableEntry<fcitx::WaylandConnectionClosed>> wlClosed_;
    std::unordered_map<std::string, std::unique_ptr<WaylandPopup>> wlPopups_;
#endif
#ifdef SWEET_HAVE_XCB
    fcitx::AddonInstance *xcb_ = nullptr;
    std::unique_ptr<fcitx::HandlerTableEntry<fcitx::XCBConnectionCreated>> xcbCreated_;
    std::unique_ptr<fcitx::HandlerTableEntry<fcitx::XCBConnectionClosed>> xcbClosed_;
    std::unordered_map<std::string, std::unique_ptr<XcbPopup>> xcbPopups_;
    std::unordered_map<std::string, std::unique_ptr<fcitx::HandlerTableEntry<fcitx::XCBEventFilter>>>
        xcbFilters_;
#endif
};

class SweetUIFactory : public fcitx::AddonFactory {
public:
    fcitx::AddonInstance *create(fcitx::AddonManager *manager) override {
        return new SweetUI(manager->instance());
    }
};

} // namespace

FCITX_ADDON_FACTORY(SweetUIFactory);
