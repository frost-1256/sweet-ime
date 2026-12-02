// Sweet IME input method engine for fcitx5.
//
// A thin frontend: key events go to the Rust engine (sweet_ime.h), and the
// resulting commit text, preedit and candidate page are shown through
// fcitx5's input panel. Candidate windows are drawn by fcitx5 (classicui on
// Wayland compositors with input-method-v2, such as niri).

#include <fcitx-config/configuration.h>
#include <fcitx-config/iniparser.h>
#include <fcitx-config/rawconfig.h>
#include <fcitx-utils/eventdispatcher.h>
#include <fcitx-utils/key.h>
#include <fcitx-utils/log.h>
#include <fcitx-utils/misc.h>
#include <fcitx-utils/utf8.h>
#include <fcitx/action.h>
#include <fcitx/addonfactory.h>
#include <fcitx/addoninstance.h>
#include <fcitx/addonmanager.h>
#include <fcitx/candidatelist.h>
#include <fcitx/globalconfig.h>
#include <fcitx/inputcontext.h>
#include <fcitx/inputcontextmanager.h>
#include <fcitx/inputcontextproperty.h>
#include <fcitx/inputmethodengine.h>
#include <fcitx/inputmethodmanager.h>
#include <fcitx/inputpanel.h>
#include <fcitx/instance.h>
#include <fcitx/statusarea.h>
#include <fcitx/text.h>
#include <fcitx/userinterface.h>
#include <fcitx/userinterfacemanager.h>

#include <cstdlib>
#include <dlfcn.h>
#include <functional>
#include <memory>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include "sweet_ime.h"

#ifndef SWEET_SETTINGS_PATH
#define SWEET_SETTINGS_PATH "sweet-settings"
#endif

namespace {

FCITX_DEFINE_LOG_CATEGORY(sweet_log, "sweetime");
#define SWEET_DEBUG() FCITX_LOGC(sweet_log, Debug)
#define SWEET_WARN() FCITX_LOGC(sweet_log, Warn)

constexpr std::string_view SWEET_INPUT_METHOD = "sweetime";

// fcitx5-configtool runs a command given as an external option itself. It
// hands an fcitx://config/addon/ URI to a Qt config plugin instead, and
// Sweet IME has none.
FCITX_CONFIGURATION(
    SweetConfig,
    fcitx::ExternalOption settings{this, "Settings", "Sweet IME の設定", SWEET_SETTINGS_PATH};);

class SweetEngine;

/// An entry in the status area, which the tray icon's right-click menu
/// lists. The entries match the Windows taskbar menu without its separators,
/// which kimpanel would show as blank entries.
class SweetMenuAction : public fcitx::Action {
public:
    using Activate = std::function<void(fcitx::InputContext *)>;
    using Checked = std::function<bool(fcitx::InputContext *)>;

    SweetMenuAction(std::string text, Activate activate, Checked checked = {})
        : text_(std::move(text)), activate_(std::move(activate)), checked_(std::move(checked)) {
        setCheckable(static_cast<bool>(checked_));
    }

    std::string shortText(fcitx::InputContext *) const override { return text_; }
    std::string icon(fcitx::InputContext *) const override { return {}; }
    bool isChecked(fcitx::InputContext *ic) const override { return ic && checked_ && checked_(ic); }
    void activate(fcitx::InputContext *ic) override {
        if (ic) {
            activate_(ic);
        }
    }

private:
    std::string text_;
    Activate activate_;
    Checked checked_;
};

/// Identifies an input context for the live-conversion callback, which
/// runs on a worker thread and may outlive the context.
struct NotifyTarget {
    SweetEngine *engine;
    fcitx::ICUUID uuid;
};

class SweetState : public fcitx::InputContextProperty {
public:
    SweetState(SweetEngine *engine, fcitx::InputContext &ic);
    ~SweetState() override { sweet_context_free(ctx_); }
    SweetState(const SweetState &) = delete;
    SweetState &operator=(const SweetState &) = delete;

    SweetContext *ctx() const { return ctx_; }
    void resetKeys() {
        if (ctx_) {
            sweet_reset_modifier_tap(ctx_);
        }
        firstLetter_ = true;
    }
    bool takeFirstLetter() { return std::exchange(firstLetter_, false); }
    bool switchedToKeyboard = false;

private:
    SweetContext *ctx_;
    NotifyTarget target_;
    bool firstLetter_ = true;
};

class SweetEngine : public fcitx::InputMethodEngineV2 {
public:
    explicit SweetEngine(fcitx::Instance *instance)
        : instance_(instance),
          factory_([this](fcitx::InputContext &ic) { return new SweetState(this, ic); }) {
        if (!sweet_init()) {
            SWEET_WARN() << "system.dict not found; Sweet IME will pass keys through";
        }
        instance_->inputContextManager().registerProperty("sweetimeState", &factory_);
        switchWatcher_ = instance_->watchEvent(
            fcitx::EventType::InputContextSwitchInputMethod, fcitx::EventWatcherPhase::PostInputMethod,
            [this](fcitx::Event &base) {
                const auto &event = static_cast<const fcitx::InputContextSwitchInputMethodEvent &>(base);
                auto *ic = event.inputContext();
                const auto method = instance_->inputMethod(ic);
                if (event.oldInputMethod() == SWEET_INPUT_METHOD || method == SWEET_INPUT_METHOD) {
                    state(ic)->switchedToKeyboard = method.starts_with("keyboard-");
                }
            });
        // Older fcitx5 versions queue the same notification for display
        // after the update event but do not expose the flush event yet.
#ifdef SWEET_HAVE_FLUSH_UI_EVENT
        constexpr auto panelEventType = fcitx::EventType::InputContextFlushUI;
        using PanelEvent = fcitx::InputContextFlushUIEvent;
#else
        constexpr auto panelEventType = fcitx::EventType::InputContextUpdateUI;
        using PanelEvent = fcitx::InputContextUpdateUIEvent;
#endif
        panelWatcher_ = instance_->watchEvent(
            panelEventType, fcitx::EventWatcherPhase::PreInputMethod,
            [this](fcitx::Event &base) {
                const auto &event = static_cast<const PanelEvent &>(base);
                if (event.component() == fcitx::UserInterfaceComponent::InputPanel) {
                    suppressModeTip(event.inputContext());
                }
            });
        auto &ui = instance_->userInterfaceManager();
        ui.registerAction("sweetime-roman", &romanAction_);
        ui.registerAction("sweetime-direct", &directAction_);
        ui.registerAction("sweetime-private", &privateAction_);
        ui.registerAction("sweetime-settings", &settingsAction_);
        ui.registerAction("sweetime-about", &aboutAction_);
        dispatcher_.attach(&instance_->eventLoop());
        checkForUpdate();
    }

    ~SweetEngine() override {
        // fcitx5 is exiting or restarting: send what is pending.
        sweet_feedback_flush();
        dispatcher_.detach();
    }

    void keyEvent(const fcitx::InputMethodEntry &, fcitx::KeyEvent &event) override {
        auto *ic = event.inputContext();
        auto *input = state(ic);
        auto *ctx = input->ctx();
        if (!ctx) {
            return;
        }
        // Not normalized: normalize() drops Shift from Shift+letter, which
        // starts a temporary English word.
        const fcitx::Key key = event.rawKey();
        const auto states = key.states();
        uint32_t mods = event.isRelease() ? SWEET_MOD_RELEASE : 0;
        if (states.test(fcitx::KeyState::Super)) {
            mods |= SWEET_MOD_SUPER;
        }
        if (states.test(fcitx::KeyState::Shift)) {
            mods |= SWEET_MOD_SHIFT;
        }
        if (states.test(fcitx::KeyState::Ctrl)) {
            mods |= SWEET_MOD_CTRL;
        }
        if (states.test(fcitx::KeyState::Alt)) {
            mods |= SWEET_MOD_ALT;
        }
        const uint32_t sym = static_cast<uint32_t>(key.sym());
        const uint32_t unicode = fcitx::Key::keySymToUnicode(key.sym());
        if (!event.isRelease() && !key.isModifier() && sweet_is_open(ctx)) {
            if (!sweet_is_active(ctx)) {
                setLeftContext(ic, ctx);
            }
            sweet_set_feedback_field(ctx, feedbackField(ic));
            sweet_set_private(ctx, privateField(ic));
        }
        const uint32_t r = sweet_process_key(ctx, sym, unicode, mods, allowCloud(ic));
        if (!event.isRelease() &&
            ((unicode >= 'a' && unicode <= 'z') || (unicode >= 'A' && unicode <= 'Z')) &&
            input->takeFirstLetter()) {
            SWEET_DEBUG() << "First letter after input-context activation: open=" << sweet_is_open(ctx)
                          << " modifiers=" << mods << " consumed=" << !!(r & SWEET_RESULT_CONSUMED);
        }
        if (!(r & SWEET_RESULT_CONSUMED)) {
            return;
        }
        // Modifier presses go to the client, so send the matching release too.
        if (!event.isRelease()) {
            event.filterAndAccept();
        }
        updateUI(ic, ctx);
        if (r & SWEET_RESULT_MODE_CHANGED) {
            modeChanged(ic, ctx);
        }
    }

    void activate(const fcitx::InputMethodEntry &, fcitx::InputContextEvent &event) override {
        auto *ic = event.inputContext();
        auto *input = state(ic);
        input->resetKeys();
        if (auto *ctx = input->ctx()) {
            sweet_set_private(ctx, privateField(ic));
        }
        auto &status = ic->statusArea();
        status.clearGroup(fcitx::StatusGroup::InputMethod);
        for (auto *action : menuActions()) {
            status.addAction(fcitx::StatusGroup::InputMethod, action);
        }
        ic->updateUserInterface(fcitx::UserInterfaceComponent::StatusArea);
    }

    void deactivate(const fcitx::InputMethodEntry &, fcitx::InputContextEvent &event) override {
        // Focus moved away or another input method was chosen: keep the
        // text, as Windows does.
        auto *ic = event.inputContext();
        auto *input = state(ic);
        input->resetKeys();
        auto *ctx = input->ctx();
        if (ctx && sweet_is_active(ctx)) {
            sweet_commit_all(ctx);
            updateUI(ic, ctx);
        }
    }

    void reset(const fcitx::InputMethodEntry &, fcitx::InputContextEvent &event) override {
        auto *ic = event.inputContext();
        auto *input = state(ic);
        input->resetKeys();
        auto *ctx = input->ctx();
        if (ctx && sweet_is_active(ctx)) {
            sweet_commit_all(ctx);
            updateUI(ic, ctx);
        }
    }

    std::string subModeLabelImpl(const fcitx::InputMethodEntry &, fcitx::InputContext &ic) override {
        auto *ctx = state(&ic)->ctx();
        return ctx && sweet_is_open(ctx) ? "あ" : "A";
    }

    const fcitx::Configuration *getConfig() const override { return &config_; }

    /// A candidate was clicked (absolute index).
    void selectCandidate(fcitx::InputContext *ic, uint32_t index) {
        auto *ctx = state(ic)->ctx();
        if (ctx) {
            // The field may have become sensitive while the candidate window
            // was open; refresh both flags before the commit can be reported.
            sweet_set_private(ctx, privateField(ic));
            sweet_set_feedback_field(ctx, feedbackField(ic));
        }
        if (ctx && sweet_select_candidate(ctx, index)) {
            updateUI(ic, ctx);
        }
    }

    /// Worker thread: a refined live conversion is ready.
    static void onLiveReady(void *user) {
        auto target = *static_cast<NotifyTarget *>(user);
        target.engine->dispatcher_.schedule([target]() { target.engine->applyLive(target.uuid); });
    }

private:
    SweetState *state(fcitx::InputContext *ic) { return ic->propertyFor(&factory_); }

    std::vector<fcitx::Action *> menuActions() {
        return {&romanAction_, &directAction_, &privateAction_, &settingsAction_, &aboutAction_};
    }

    bool isOpen(fcitx::InputContext *ic) {
        auto *ctx = state(ic)->ctx();
        return ctx && sweet_is_open(ctx);
    }

    bool isPrivateMode(fcitx::InputContext *ic) {
        auto *ctx = state(ic)->ctx();
        return ctx && sweet_private_mode(ctx);
    }

    /// The status area menu chose ローマ字 (open) or 直接入力.
    void setMode(fcitx::InputContext *ic, bool open) {
        auto *ctx = state(ic)->ctx();
        if (!ctx || sweet_is_open(ctx) == open) {
            return;
        }
        // Turning the IME off commits the composition, as the toggle key does.
        sweet_set_open(ctx, open);
        updateUI(ic, ctx);
        modeChanged(ic, ctx);
    }

    void modeChanged(fcitx::InputContext *ic, SweetContext *ctx) {
        ic->updateUserInterface(fcitx::UserInterfaceComponent::StatusArea);
        updateMenu(ic);
        // The "show input mode" setting controls this popup badge, like
        // the caret badge on Windows. The panel label stays as it is.
        if (sweet_mode_indicator(ctx)) {
            instance_->showInputMethodInformation(ic);
        }
    }

    void togglePrivateMode(fcitx::InputContext *ic) {
        auto *ctx = state(ic)->ctx();
        if (!ctx) {
            return;
        }
        if (!sweet_set_private_mode(ctx, !sweet_private_mode(ctx))) {
            SWEET_WARN() << "Could not save the private mode setting; it applies to this window only";
        }
        updateMenu(ic);
    }

    void updateMenu(fcitx::InputContext *ic) {
        for (auto *action : menuActions()) {
            action->update(ic);
        }
    }

    void suppressModeTip(fcitx::InputContext *ic) {
        const auto *entry = instance_->inputMethodEntry(ic);
        if (!entry) {
            return;
        }
        const auto &method = entry->uniqueName();
        if (method != SWEET_INPUT_METHOD &&
            (!method.starts_with("keyboard-") || !std::exchange(state(ic)->switchedToKeyboard, false))) {
            return;
        }
        auto *ctx = state(ic)->ctx();
        if (!ctx || sweet_mode_indicator(ctx)) {
            return;
        }

        const bool compact = instance_->globalConfig().compactInputMethodInformation();
        const auto label = compact ? instance_->inputMethodLabel(ic) : std::string();
        const auto &name = label.empty() ? entry->name() : label;
        const auto isModeTip = [&](const fcitx::Text &text) {
            if (text.empty()) {
                return false;
            }
            const auto message = text.toString();
            // Group-qualified tips append the same input method name.
            return message == name ||
                   (!compact && instance_->inputMethodManager().groupCount() > 1 &&
                    message.ends_with(": " + name));
        };

        auto &panel = ic->inputPanel();
        // fcitx5 5.1.22 moved its tip from aux up to a separate overlay.
        // Resolve the newer API at runtime for builds with older headers.
        using GetOverlay = const fcitx::Text &(*)(const fcitx::InputPanel *);
        using SetOverlay = void (*)(fcitx::InputPanel *, fcitx::Text);
        static const auto getOverlay = reinterpret_cast<GetOverlay>(
            dlsym(RTLD_DEFAULT, "_ZNK5fcitx10InputPanel14overlayMessageEv"));
        static const auto setOverlay = reinterpret_cast<SetOverlay>(
            dlsym(RTLD_DEFAULT, "_ZN5fcitx10InputPanel17setOverlayMessageENS_4TextE"));
        if (getOverlay && setOverlay) {
            if (isModeTip(getOverlay(&panel))) {
                setOverlay(&panel, fcitx::Text());
            }
        } else if (isModeTip(panel.auxUp())) {
            panel.setAuxUp(fcitx::Text());
        }
    }

    static bool allowCloud(fcitx::InputContext *ic) {
        const auto flags = ic->capabilityFlags();
        return !flags.test(fcitx::CapabilityFlag::Password) &&
               !flags.test(fcitx::CapabilityFlag::Sensitive);
    }

    /// Password and sensitive fields must not have conversions learned.
    static bool privateField(fcitx::InputContext *ic) {
        const auto flags = ic->capabilityFlags();
        return flags.test(fcitx::CapabilityFlag::Password) ||
               flags.test(fcitx::CapabilityFlag::Sensitive);
    }

    /// Alpha feedback is collected only from plain text fields: not from
    /// passwords, sensitive or private fields, or fields for addresses,
    /// names, numbers or other special purposes.
    static bool feedbackField(fcitx::InputContext *ic) {
        const auto flags = ic->capabilityFlags();
        for (auto flag : {fcitx::CapabilityFlag::Password, fcitx::CapabilityFlag::Sensitive,
                          fcitx::CapabilityFlag::Email, fcitx::CapabilityFlag::Url,
                          fcitx::CapabilityFlag::Name, fcitx::CapabilityFlag::Dialable,
                          fcitx::CapabilityFlag::Number, fcitx::CapabilityFlag::Digit,
                          fcitx::CapabilityFlag::Date, fcitx::CapabilityFlag::Time,
                          fcitx::CapabilityFlag::Terminal}) {
            if (flags.test(flag)) {
                return false;
            }
        }
        return true;
    }

    void applyLive(const fcitx::ICUUID &uuid) {
        auto *ic = instance_->inputContextManager().findByUUID(uuid);
        if (!ic || instance_->inputMethodEngine(ic) != this) {
            return;
        }
        auto *ctx = state(ic)->ctx();
        if (ctx && sweet_apply_live(ctx, allowCloud(ic))) {
            updateUI(ic, ctx);
        }
    }

    void setLeftContext(fcitx::InputContext *ic, SweetContext *ctx) {
        std::string left;
        if (ic->capabilityFlags().test(fcitx::CapabilityFlag::SurroundingText) && ic->surroundingText().isValid()) {
            const auto &st = ic->surroundingText();
            const std::string &text = st.text();
            const auto len = fcitx::utf8::length(text);
            if (len != fcitx::utf8::INVALID_LENGTH && st.cursor() <= len) {
                auto end = fcitx::utf8::nextNChar(text.begin(), st.cursor());
                left.assign(text.begin(), end);
            }
        }
        // A client can send an arbitrarily long surrounding text; keep only
        // the tail so the shared IME process cannot be made to hold megabytes.
        constexpr size_t MAX_LEFT_CONTEXT = 4000;
        if (left.size() > MAX_LEFT_CONTEXT) {
            left.erase(0, left.size() - MAX_LEFT_CONTEXT);
            while (!left.empty() &&
                   (static_cast<unsigned char>(left.front()) & 0xC0) == 0x80) {
                left.erase(0, 1);
            }
        }
        sweet_set_left_context(ctx, left.c_str());
    }

    void updateUI(fcitx::InputContext *ic, SweetContext *ctx);

    // The settings app checks GitHub at most once a day, honors the
    // automatic check setting, and shows a desktop notification.
    static void checkForUpdate() {
        if (std::getenv("SWEET_NO_UPDATE_CHECK") == nullptr) {
            fcitx::startProcess({SWEET_SETTINGS_PATH, "--check-update"});
        }
    }

    fcitx::Instance *instance_;
    fcitx::FactoryFor<SweetState> factory_;
    fcitx::EventDispatcher dispatcher_;
    SweetConfig config_;
    std::unique_ptr<fcitx::HandlerTableEntry<fcitx::EventHandler>> switchWatcher_;
    std::unique_ptr<fcitx::HandlerTableEntry<fcitx::EventHandler>> panelWatcher_;
    SweetMenuAction romanAction_{
        "ローマ字", [this](fcitx::InputContext *ic) { setMode(ic, true); },
        [this](fcitx::InputContext *ic) { return isOpen(ic); }};
    SweetMenuAction directAction_{
        "直接入力", [this](fcitx::InputContext *ic) { setMode(ic, false); },
        [this](fcitx::InputContext *ic) { return !isOpen(ic); }};
    SweetMenuAction privateAction_{
        "プライベートモード", [this](fcitx::InputContext *ic) { togglePrivateMode(ic); },
        [this](fcitx::InputContext *ic) { return isPrivateMode(ic); }};
    SweetMenuAction settingsAction_{"設定", [](fcitx::InputContext *) {
                                        fcitx::startProcess({SWEET_SETTINGS_PATH});
                                    }};
    SweetMenuAction aboutAction_{"Sweet IME について", [](fcitx::InputContext *) {
                                     fcitx::startProcess({SWEET_SETTINGS_PATH, "--page", "about"});
                                 }};
};

SweetState::SweetState(SweetEngine *engine, fcitx::InputContext &ic)
    : ctx_(sweet_context_new()), target_{engine, ic.uuid()} {
    if (ctx_) {
        sweet_context_set_notify(ctx_, &SweetEngine::onLiveReady, &target_);
    }
}

class SweetCandidateWord : public fcitx::CandidateWord {
public:
    SweetCandidateWord(SweetEngine *engine, const char *text, uint32_t index)
        : fcitx::CandidateWord(fcitx::Text(text)), engine_(engine), index_(index) {}

    void select(fcitx::InputContext *ic) const override { engine_->selectCandidate(ic, index_); }

private:
    SweetEngine *engine_;
    uint32_t index_;
};

void SweetEngine::updateUI(fcitx::InputContext *ic, SweetContext *ctx) {
    const char *commit = sweet_commit_text(ctx);
    if (commit && commit[0] != '\0') {
        ic->commitString(commit);
    }
    auto &panel = ic->inputPanel();
    panel.reset();

    const char *prePtr = sweet_preedit_text(ctx);
    const std::string_view pre = prePtr ? std::string_view(prePtr) : std::string_view{};
    fcitx::Text text;
    const uint32_t spans = sweet_preedit_span_count(ctx);
    for (uint32_t i = 0; i < spans; ++i) {
        uint32_t start = 0, end = 0, attr = 0;
        sweet_preedit_span(ctx, i, &start, &end, &attr);
        if (start > end || end > pre.size()) {
            continue;
        }
        fcitx::TextFormatFlags fmt = fcitx::TextFormatFlag::Underline;
        if (attr == SWEET_SPAN_FOCUSED) {
            fmt |= fcitx::TextFormatFlag::HighLight;
        }
        text.append(std::string(pre.substr(start, end - start)), fmt);
    }
    text.setCursor(static_cast<int>(sweet_preedit_caret(ctx)));
    if (ic->capabilityFlags().test(fcitx::CapabilityFlag::Preedit)) {
        panel.setClientPreedit(text);
    } else {
        panel.setPreedit(text);
    }

    const uint32_t n = sweet_candidate_count(ctx);
    if (n > 0) {
        static constexpr const char *kNumberLabels[] = {
            "1. ", "2. ", "3. ", "4. ", "5. ", "6. ", "7. ", "8. ", "9. ",
        };
        const bool suggestion = sweet_candidate_kind(ctx) == 1;
        const uint32_t first = sweet_candidate_page_start(ctx);
        auto list = std::make_unique<fcitx::CommonCandidateList>();
        list->setLayoutHint(fcitx::CandidateLayoutHint::Vertical);
        list->setPageSize(static_cast<int>(n));
        std::vector<std::string> labels;
        labels.reserve(n);
        for (uint32_t i = 0; i < n; ++i) {
            list->append<SweetCandidateWord>(this, sweet_candidate(ctx, i), first + i);
            // Digits type text while predictions are shown, so no labels.
            if (suggestion) {
                labels.emplace_back();
            } else if (i < std::size(kNumberLabels)) {
                labels.emplace_back(kNumberLabels[i]);
            } else {
                labels.push_back(std::to_string(i + 1) + ". ");
            }
        }
        list->setLabels(labels);
        const int cursor = sweet_candidate_cursor(ctx);
        if (cursor >= 0 && cursor < static_cast<int>(n)) {
            list->setGlobalCursorIndex(cursor);
        }
        panel.setCandidateList(std::move(list));
        const std::string footer =
            suggestion ? "Tab で選択"
                       : std::to_string(first + static_cast<uint32_t>(cursor) + 1) + " / " +
                             std::to_string(sweet_candidate_total(ctx));
        panel.setAuxDown(fcitx::Text(footer));
    }
    ic->updatePreedit();
    ic->updateUserInterface(fcitx::UserInterfaceComponent::InputPanel);
}

class SweetEngineFactory : public fcitx::AddonFactory {
public:
    fcitx::AddonInstance *create(fcitx::AddonManager *manager) override {
        return new SweetEngine(manager->instance());
    }
};

} // namespace

FCITX_ADDON_FACTORY(SweetEngineFactory);
