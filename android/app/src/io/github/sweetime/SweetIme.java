package io.github.sweetime;

import android.content.pm.PackageInfo;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.inputmethodservice.InputMethodService;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;
import android.text.SpannableString;
import android.text.Spanned;
import android.text.style.BackgroundColorSpan;
import android.text.style.UnderlineSpan;
import android.util.Log;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.ExtractedText;
import android.view.inputmethod.ExtractedTextRequest;
import android.view.inputmethod.InputConnection;
import android.widget.FrameLayout;
import android.widget.HorizontalScrollView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;

/** The input method service and its candidate bar. */
public final class SweetIme extends InputMethodService implements KeyboardView.Listener {
    private static final String TAG = "SweetIME";

    private static volatile boolean ready;
    private static volatile boolean loading;

    private final Handler main = new Handler(Looper.getMainLooper());
    private long ctx;
    private Theme theme;
    private LinearLayout inputRoot;
    private KeyboardView keyboard;
    private LinearLayout candidateRow;
    private HorizontalScrollView candidateScroll;
    private LinearLayout hwCandidateRoot;
    private View hwCandidateDivider;
    private HorizontalScrollView hwCandidateScroll;
    private LinearLayout hwCandidateRow;
    private boolean hardwareCandidates;
    private final java.util.HashSet<Integer> consumedKeys = new java.util.HashSet<>();
    private ScrollView expandedScroll;
    private CandidateFlow expandedCandidates;
    private ClipboardPanel clipboardPanel;
    private final java.util.ArrayList<String> recentClips = new java.util.ArrayList<>();
    private View expandButton;
    private View clipboardButton;
    private View undoButton;
    private View cloudButton;
    private boolean cloudEnabled;
    private final ExecutorService cloudWorker = Executors.newSingleThreadExecutor();
    private Future<?> cloudLookup;
    private long cloudRequestId;
    private UndoTarget undoTarget;
    private TextView panelTitle;
    private View settingsGearButton;
    private boolean optionsReloadedInStartInput;
    private String[] candidateItems = new String[0];
    private Typeface displayFont = Typeface.DEFAULT;
    private boolean candidatesExpanded;
    /** The input view is finishing; candidate UI updates wait for the next start. */
    private boolean hidingInput;
    private boolean clipboardOpen;
    private EmojiPanel emojiPanel;
    private boolean emojiOpen;
    private boolean privateField;
    /** The field is plain text that may contribute Alpha feedback (see feedbackField). */
    private boolean feedbackField;
    /** The current field's input type, shown in the feedback debug menu. */
    private int fieldInputType;
    /** Direct English input (the あ/A key) or a field that wants no conversion. */
    private boolean english;
    /** The globe key's choice for ordinary text fields, kept across fields. */
    private boolean chosenEnglish;
    /** This field wants no conversion (passwords, URLs, numbers). */
    private boolean fieldEnglish;
    private boolean fieldUrl;
    private boolean fieldPassword;
    private boolean composing;
    private int selectedCandidate = -1;
    private int composingLength;
    /** When Space last typed a space (for the double-space period). */
    private long lastSpace;
    /** The editor reported the current composing text (see onUpdateSelection). */
    private boolean compositionSeen;
    /**
     * Recent composing states we showed, as length << 32 | caret: a caret
     * inside the composing text that matches none was moved by the user.
     */
    private final java.util.ArrayDeque<Long> shown = new java.util.ArrayDeque<>();

    @Override
    public void onCreate() {
        super.onCreate();
        theme = Theme.of(this);
        displayFont = ImeFont.selected(this);
        refineThread.start();
        refiner = new Handler(refineThread.getLooper());
        loadEngine();
    }

    private Theme currentTheme() {
        if (theme == null) theme = Theme.of(this);
        return theme;
    }

    /** Runs the zenz model for live conversion off the main thread. */
    private final android.os.HandlerThread refineThread = new android.os.HandlerThread("sweet-ime-zenz");
    private Handler refiner;
    private LiveJob liveJob;
    private LiveJob pendingEnter;
    private final Runnable enterTimeout = () -> finishEnter(pendingEnter, null);

    // Debounce previews to limit load during continuous typing. Enter starts
    // the matching job immediately but only waits briefly for its result.
    private static final long LIVE_DELAY_MS = 250;
    private static final long ENTER_WAIT_MS = 500;

    private final class LiveJob implements Runnable {
        final String request;
        final String reading;
        final String left;
        private final java.util.concurrent.atomic.AtomicBoolean started =
                new java.util.concurrent.atomic.AtomicBoolean();
        boolean finished;
        String surface;

        LiveJob(String request) {
            this.request = request;
            int sep = request.indexOf('\u001f');
            reading = request.substring(0, sep);
            left = request.substring(sep + 1);
        }

        @Override
        public void run() {
            if (!started.compareAndSet(false, true)) return;
            String surface = Native.refine(reading, left);
            main.post(() -> onRefined(this, surface));
        }
    }

    private void cancelLive() {
        if (liveJob != null && refiner != null) refiner.removeCallbacks(liveJob);
        // A newer reading replaces the running job: stop the model early.
        if (liveJob != null && liveJob.started.get() && !liveJob.finished) Native.cancelRefine();
        liveJob = null;
        pendingEnter = null;
        main.removeCallbacks(enterTimeout);
    }

    private LiveJob jobFor(String request) {
        if (liveJob == null || !liveJob.request.equals(request)) {
            cancelLive();
            liveJob = new LiveJob(request);
        }
        return liveJob;
    }

    private void requestLive() {
        String request = null;
        if (ctx != 0 && composing && refiner != null) {
            // A pending final n becomes ん on Enter. Warm that reading
            // without replacing the still-incomplete preview.
            request = Native.liveCommitRequest(ctx);
            if (request == null) request = Native.liveRequest(ctx);
        }
        if (request == null) {
            cancelLive();
        } else if (liveJob == null || !liveJob.request.equals(request)) {
            refiner.postDelayed(jobFor(request), LIVE_DELAY_MS);
        }
    }

    private void onRefined(LiveJob job, String surface) {
        if (job != liveJob || ctx == 0 || !composing) return;
        job.finished = true;
        job.surface = surface;
        if (job == pendingEnter) {
            finishEnter(job, surface);
        } else if (surface != null && job.request.equals(Native.liveRequest(ctx))) {
            String snapshot = Native.applyLive(ctx, job.reading, surface);
            if (snapshot != null) apply(snapshot);
        }
    }

    private boolean deferEnter() {
        if (!composing || refiner == null) return false;
        String request = Native.liveCommitRequest(ctx);
        if (request == null) return false;
        LiveJob job = jobFor(request);
        if (job.finished) {
            if (job.surface == null) return false;
            String snapshot = Native.commitRefinedLive(ctx, job.reading, job.left, job.surface);
            if (snapshot == null) return false;
            apply(snapshot);
            return true;
        }
        pendingEnter = job;
        refiner.removeCallbacks(job);
        refiner.post(job);
        main.postDelayed(enterTimeout, ENTER_WAIT_MS);
        return true;
    }

    private void finishEnter(LiveJob job, String surface) {
        if (job == null || job != pendingEnter) return;
        pendingEnter = null;
        main.removeCallbacks(enterTimeout);
        if (ctx == 0 || !composing) return;
        String current = Native.liveCommitRequest(ctx);
        if (current != null && !job.request.equals(current)) return;
        String snapshot = surface != null && current != null
                ? Native.commitRefinedLive(ctx, job.reading, job.left, surface) : null;
        if (snapshot == null) snapshot = Native.key(ctx, Native.KEY_ENTER);
        if (snapshot != null) apply(snapshot);
    }

    @Override
    public void onDestroy() {
        main.removeCallbacksAndMessages(null);
        cancelLive();
        cancelCloud();
        cloudWorker.shutdownNow();
        refineThread.quitSafely();
        if (clipboardPanel != null) clipboardPanel.setInputActive(false, privateField);
        if (ctx != 0) {
            Native.free(ctx);
            ctx = 0;
        }
        super.onDestroy();
    }

    /** Copies the dictionary out of the APK (once per version) and loads it. */
    private void loadEngine() {
        if (ready || loading) return;
        loading = true;
        new Thread(() -> {
            try {
                File dict = new File(getFilesDir(), "system.dict");
                File stamp = new File(getFilesDir(), "system.dict.version");
                PackageInfo pi = getPackageManager().getPackageInfo(getPackageName(), 0);
                String want = pi.versionName + "/" + pi.lastUpdateTime;
                String have = stamp.exists()
                        ? new String(Files.readAllBytes(stamp.toPath()), StandardCharsets.UTF_8) : "";
                if (!dict.exists() || !want.equals(have)) {
                    File tmp = new File(getFilesDir(), "system.dict.tmp");
                    try (InputStream in = getAssets().open("system.dict");
                         OutputStream out = new FileOutputStream(tmp)) {
                        byte[] buf = new byte[1 << 20];
                        int n;
                        while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
                    }
                    if (!tmp.renameTo(dict)) throw new java.io.IOException("rename failed");
                    Files.write(stamp.toPath(), want.getBytes(StandardCharsets.UTF_8));
                }
                boolean ok = Native.init(dict.getAbsolutePath(), getFilesDir().getAbsolutePath());
                Log.i(TAG, "dictionary loaded: " + ok);
                ready = ok;
            } catch (Exception e) {
                Log.e(TAG, "loading the dictionary failed", e);
            } finally {
                loading = false;
            }
        }, "sweet-ime-load").start();
    }

    private boolean engine() {
        if (!ready) return false;
        if (ctx == 0) {
            ctx = Native.create();
            if (ctx != 0) {
                Native.setPrivate(ctx, privateField);
                Native.setFeedbackField(ctx, feedbackField, fieldInputType);
                String before = textBeforeCursor();
                if (before != null) Native.setLeftContext(ctx, before);
            }
        }
        return ctx != 0;
    }

    @Override
    public View onCreateInputView() {
        theme = Theme.of(this);
        if (clipboardPanel != null) clipboardPanel.setInputActive(false, privateField);
        candidatesExpanded = false;
        clipboardOpen = false;
        emojiOpen = false;
        LinearLayout root = new LinearLayout(this);
        inputRoot = root;
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(theme.background);
        // The key preview draws over the candidate bar.
        root.setClipChildren(false);

        candidateScroll = new HorizontalScrollView(this);
        candidateScroll.setHorizontalScrollBarEnabled(false);
        candidateRow = new LinearLayout(this);
        candidateRow.setOrientation(LinearLayout.HORIZONTAL);
        candidateScroll.addView(candidateRow);
        LinearLayout toolbar = new LinearLayout(this);
        toolbar.addView(candidateScroll, new LinearLayout.LayoutParams(0, dp(48), 1));
        panelTitle = new TextView(this);
        panelTitle.setTextSize(16);
        panelTitle.setGravity(Gravity.CENTER_VERTICAL);
        panelTitle.setPadding(dp(14), 0, 0, 0);
        toolbar.addView(panelTitle, new LinearLayout.LayoutParams(0, dp(48), 1));
        undoButton = iconButton(() -> Icons.UNDO, "確定を取り消して読みに戻す", this::onUndo);
        toolbar.addView(undoButton, new LinearLayout.LayoutParams(dp(48), dp(48)));
        cloudButton = iconButton(() -> Icons.CLOUD, "Simejiで顔文字を検索", this::requestCloud);
        cloudButton.setVisibility(View.GONE);
        expandButton = iconButton(() -> candidatesExpanded ? Icons.COLLAPSE : Icons.EXPAND,
                "候補を展開", () -> {
                    candidatesExpanded = !candidatesExpanded;
                    if (candidatesExpanded) {
                        if (ctx != 0 && composing && pendingEnter == null) {
                            String snapshot = Native.key(ctx, Native.KEY_EXPAND);
                            if (snapshot != null) {
                                apply(snapshot);
                                return;
                            }
                        }
                        renderExpandedCandidates();
                        expandedScroll.scrollTo(0, 0);
                    }
                    updatePanelVisibility();
                });
        toolbar.addView(expandButton, new LinearLayout.LayoutParams(dp(48), dp(48)));
        toolbar.addView(cloudButton, new LinearLayout.LayoutParams(dp(48), dp(48)));
        clipboardButton = iconButton(() -> clipboardOpen || emojiOpen ? Icons.BACK : Icons.CLIPBOARD,
                "クリップボード", () -> {
                    if (emojiOpen) {
                        emojiOpen = false;
                        updatePanelVisibility();
                        return;
                    }
                    clipboardOpen = !clipboardOpen;
                    candidatesExpanded = false;
                    updatePanelVisibility();
                    if (clipboardOpen) clipboardPanel.open(theme);
                });
        toolbar.addView(clipboardButton, new LinearLayout.LayoutParams(dp(48), dp(48)));
        root.addView(toolbar, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(48)));

        keyboard = new KeyboardView(this, theme);
        keyboard.setListener(this);
        keyboard.setField(fieldUrl, fieldPassword);
        keyboard.setEnglish(english);
        configureKeyboard();
        KeyboardView keys = keyboard;
        FrameLayout board = new FrameLayout(this) {
            @Override protected void onMeasure(int widthSpec, int heightSpec) {
                keys.measure(widthSpec, heightSpec);
                super.onMeasure(widthSpec,
                        MeasureSpec.makeMeasureSpec(keys.getMeasuredHeight(), MeasureSpec.EXACTLY));
            }
        };
        board.setClipChildren(false);
        board.addView(keyboard, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        expandedScroll = new ScrollView(this);
        expandedCandidates = new CandidateFlow(this, dp(5));
        expandedScroll.addView(expandedCandidates);
        board.addView(expandedScroll, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        clipboardPanel = new ClipboardPanel(this, recentClips, new ClipboardPanel.Listener() {
            @Override public void pasteText(String value) {
                onText(value);
                closeClipboard();
            }
            @Override public void pasteCurrent() { pasteSystemClipboard(); }
            @Override public void pasteImage(Uri uri, String mime) { pasteSavedImage(uri, mime); }
        });
        board.addView(clipboardPanel, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        emojiPanel = new EmojiPanel(this, new EmojiPanel.Listener() {
            @Override public void onEmoji(String emoji) { onText(emoji); }
            @Override public void onSpace() { SweetIme.this.onKey(Native.KEY_SPACE); }
            @Override public void onBackspace() { SweetIme.this.onKey(Native.KEY_BACKSPACE); }
            @Override public void onClose() {
                emojiOpen = false;
                updatePanelVisibility();
            }
        });
        emojiPanel.setVisibility(View.GONE);
        board.addView(emojiPanel, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        root.addView(board, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        // Keep the keys above the navigation bar (edge to edge since Android 15).
        root.setOnApplyWindowInsetsListener((v, insets) -> {
            // The IME's own navigation bar (back, switch keyboard) is taller
            // than navigationBars() reports; systemBars() covers it.
            int bottom = android.os.Build.VERSION.SDK_INT >= 30
                    ? insets.getInsets(android.view.WindowInsets.Type.systemBars()
                            | android.view.WindowInsets.Type.tappableElement()).bottom
                    : insets.getSystemWindowInsetBottom();
            v.setPadding(0, 0, 0, bottom);
            return insets;
        });
        FrameLayout host = new FrameLayout(this);
        host.setClipChildren(false);
        host.addView(root, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        host.addView(createHardwareCandidates(), new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        setInputLayout();
        if (!hardwareCandidates) showCandidates(candidateItems, selectedCandidate, false);
        return host;
    }

    private View createHardwareCandidates() {
        Theme t = currentTheme();
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(t.background);

        View divider = new View(this);
        divider.setBackgroundColor(t.specialKey);
        root.addView(divider, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, Math.max(1, dp(1))));

        HorizontalScrollView scroll = new HorizontalScrollView(this);
        scroll.setHorizontalScrollBarEnabled(false);
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        scroll.addView(row);
        root.addView(scroll, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, dp(48)));

        root.setOnApplyWindowInsetsListener((v, insets) -> {
            int bottom = android.os.Build.VERSION.SDK_INT >= 30
                    ? insets.getInsets(android.view.WindowInsets.Type.systemBars()
                            | android.view.WindowInsets.Type.tappableElement()).bottom
                    : insets.getSystemWindowInsetBottom();
            v.setPadding(0, 0, 0, bottom);
            return insets;
        });

        hwCandidateRoot = root;
        hwCandidateDivider = divider;
        hwCandidateScroll = scroll;
        hwCandidateRow = row;
        if (candidateItems.length > 0) {
            populateCandidateRow(hwCandidateRow, hwCandidateScroll, candidateItems, selectedCandidate,
                    false, true, -1);
        }
        return root;
    }

    private void setInputLayout() {
        if (inputRoot != null) inputRoot.setVisibility(hardwareCandidates ? View.GONE : View.VISIBLE);
        if (hwCandidateRoot != null) {
            hwCandidateRoot.setVisibility(hardwareCandidates ? View.VISIBLE : View.GONE);
        }
    }

    @Override
    public boolean onEvaluateInputViewShown() {
        return super.onEvaluateInputViewShown() || hardwareCandidates;
    }

    @Override
    public boolean onEvaluateFullscreenMode() {
        // The candidate row for a hardware keyboard must not open the
        // landscape extract editor.
        return !hardwareCandidates && super.onEvaluateFullscreenMode();
    }

    @Override
    public void onWindowHidden() {
        super.onWindowHidden();
        // The candidate-only window stays across a change of editor and ends
        // only when the window closes.
        hardwareCandidates = false;
    }

    private void refreshTheme() {
        Theme t = Theme.of(this);
        theme = t;
        if (inputRoot != null) {
            inputRoot.setBackgroundColor(t.background);
            panelTitle.setTextColor(t.text);
            cloudButton.invalidate();
            undoButton.invalidate();
            clipboardButton.invalidate();
            expandButton.invalidate();
            refreshCandidateRowTheme(candidateRow);
        }
        if (hwCandidateRoot != null) {
            hwCandidateRoot.setBackgroundColor(t.background);
            if (hwCandidateDivider != null) hwCandidateDivider.setBackgroundColor(t.specialKey);
            refreshCandidateRowTheme(hwCandidateRow);
        }
    }

    private void refreshCandidateRowTheme(LinearLayout row) {
        if (row == null) return;
        Theme t = currentTheme();
        for (int i = 0; i < row.getChildCount(); i++) {
            View child = row.getChildAt(i);
            if (child instanceof TextView) {
                ((TextView) child).setTextColor(t.text);
                if (selectedCandidate >= 0 && i == selectedCandidate * 2) {
                    child.setBackgroundColor(t.focus);
                }
            } else if (i % 2 == 1) {
                child.setBackgroundColor(t.specialKey);
            } else {
                child.invalidate(); // Settings icon
            }
        }
    }

    private boolean configureKeyboard() {
        Typeface font = ImeFont.selected(this);
        boolean fontChanged = font != displayFont;
        displayFont = font;
        keyboard.setTypeface(font);
        keyboard.configure(theme,
                Prefs.flag(this, Prefs.HAPTIC, true),
                Prefs.flag(this, Prefs.SOUND, false),
                Prefs.flag(this, Prefs.KANA_FLICK, false),
                Prefs.flag(this, Prefs.ENGLISH_FLICK, false),
                Prefs.flag(this, Prefs.NUMBER_ROW, false),
                Prefs.flag(this, Prefs.KEY_PREVIEW, true),
                Prefs.number(this, Prefs.KEY_HEIGHT, 1),
                Prefs.number(this, Prefs.PUNCTUATION_WIDTH, 1));
        return fontChanged;
    }

    private int dp(int v) {
        return (int) (v * getResources().getDisplayMetrics().density);
    }

    /**
     * Alpha feedback is collected only from plain text fields: not from
     * passwords, addresses, names, URLs, filters or any other variation.
     * Web editors (WEB_EDIT_TEXT, used by browsers such as Firefox) and mail
     * subjects count as plain text.
     */
    private static boolean feedbackField(int inputType) {
        if ((inputType & EditorInfo.TYPE_MASK_CLASS) != EditorInfo.TYPE_CLASS_TEXT) return false;
        int variation = inputType & EditorInfo.TYPE_MASK_VARIATION;
        return variation == EditorInfo.TYPE_TEXT_VARIATION_NORMAL
                || variation == EditorInfo.TYPE_TEXT_VARIATION_SHORT_MESSAGE
                || variation == EditorInfo.TYPE_TEXT_VARIATION_LONG_MESSAGE
                || variation == EditorInfo.TYPE_TEXT_VARIATION_EMAIL_SUBJECT
                || variation == EditorInfo.TYPE_TEXT_VARIATION_WEB_EDIT_TEXT;
    }

    @Override
    public void onStartInput(EditorInfo attr, boolean restarting) {
        super.onStartInput(attr, restarting);
        hidingInput = false;
        consumedKeys.clear();
        cancelLive();
        cancelCloud();
        clearUndo();
        theme = Theme.of(this);
        displayFont = ImeFont.selected(this);
        cloudEnabled = Prefs.flag(this, Prefs.SIMEJI_CLOUD, false);
        if (hwCandidateRoot != null) {
            hwCandidateRoot.setBackgroundColor(theme.background);
            if (hwCandidateDivider != null) hwCandidateDivider.setBackgroundColor(theme.specialKey);
        }
        if (ctx != 0) {
            Native.reloadOptions(ctx);
            Native.reset(ctx);
            optionsReloadedInStartInput = true;
        }
        composing = false;
        composingLength = 0;
        int cls = attr.inputType & EditorInfo.TYPE_MASK_CLASS;
        int variation = attr.inputType & EditorInfo.TYPE_MASK_VARIATION;
        fieldPassword = (cls == EditorInfo.TYPE_CLASS_TEXT
                && (variation == EditorInfo.TYPE_TEXT_VARIATION_PASSWORD
                    || variation == EditorInfo.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                    || variation == EditorInfo.TYPE_TEXT_VARIATION_WEB_PASSWORD))
                || (cls == EditorInfo.TYPE_CLASS_NUMBER
                    && variation == EditorInfo.TYPE_NUMBER_VARIATION_PASSWORD);
        privateField = fieldPassword || (attr.imeOptions & EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING) != 0;
        fieldInputType = attr.inputType;
        feedbackField = !privateField && feedbackField(attr.inputType);
        if (ctx != 0) {
            Native.setPrivate(ctx, privateField);
            Native.setFeedbackField(ctx, feedbackField, fieldInputType);
        }
        if (clipboardPanel != null) clipboardPanel.setInputActive(false, privateField);
        clipboardOpen = false;
        emojiOpen = false;
        fieldUrl = cls == EditorInfo.TYPE_CLASS_TEXT && variation == EditorInfo.TYPE_TEXT_VARIATION_URI;
        boolean address = fieldUrl || variation == EditorInfo.TYPE_TEXT_VARIATION_EMAIL_ADDRESS
                || variation == EditorInfo.TYPE_TEXT_VARIATION_WEB_EMAIL_ADDRESS;
        fieldEnglish = cls != EditorInfo.TYPE_CLASS_TEXT || fieldPassword || address;
        english = fieldEnglish || chosenEnglish;
        if (keyboard != null) {
            keyboard.setField(fieldUrl, fieldPassword);
            keyboard.setEnglish(english);
        }
        if (ctx != 0) {
            String before = textBeforeCursor();
            if (before != null) Native.setLeftContext(ctx, before);
        }
        showCandidates(new String[0], -1, false);
    }

    @Override
    public void onStartInputView(EditorInfo attr, boolean restarting) {
        super.onStartInputView(attr, restarting);
        hidingInput = false;
        setInputLayout();
        if (hardwareCandidates) {
            populateCandidateRow(hwCandidateRow, hwCandidateScroll, candidateItems, selectedCandidate,
                    false, true, -1);
            // A new editor starts with no candidates: close the row without
            // showing the soft keys.
            if (candidateItems.length == 0) requestHideSelf(0);
            return;
        }
        cloudEnabled = Prefs.flag(this, Prefs.SIMEJI_CLOUD, false);
        // Keep the attached view and its navigation-bar insets when changing themes.
        if (keyboard != null) {
            refreshTheme();
            boolean fontChanged = configureKeyboard();
            clipboardPanel.setInputActive(true, privateField);
            if (fontChanged && candidateItems.length > 0) {
                if (candidatesExpanded) renderExpandedCandidates();
                populateCandidateRow(candidateRow, candidateScroll, candidateItems, selectedCandidate,
                        true, true, -1);
            } else if (candidatesExpanded) {
                renderExpandedCandidates();
            }
            if (clipboardOpen) clipboardPanel.open(theme);
        }
        if (ctx != 0) {
            if (optionsReloadedInStartInput) {
                optionsReloadedInStartInput = false;
            } else {
                Native.reloadOptions(ctx);
            }
        }
        if (keyboard != null) {
            keyboard.setEnglish(english);
            // A Shift tapped in the previous editor must not carry over.
            if (!restarting) keyboard.clearShift();
            keyboard.showLetters();
        }
        updateKeys();
    }

    @Override
    public void onFinishInputView(boolean finishingInput) {
        if (hardwareCandidates) {
            // The candidate row can close independently of the editor and
            // its composition. onFinishInput handles a change of editor, and
            // onWindowHidden ends the candidate-only mode.
            return;
        }
        hidingInput = true;
        cancelLive();
        cancelCloud();
        clearUndo();
        if (clipboardPanel != null) clipboardPanel.setInputActive(false, privateField);
        clipboardOpen = false;
        emojiOpen = false;
        candidatesExpanded = false;
        updatePanelVisibility();
        // Hiding the keyboard keeps the text being typed, as it is shown.
        if (composing && ctx != 0) apply(Native.commitAll(ctx));
        super.onFinishInputView(finishingInput);
        // Closing the soft keyboard leaves the editor available to hardware
        // keys. Those keys can open the candidates-only view.
        hidingInput = finishingInput;
    }

    @Override
    public void onFinishInput() {
        hidingInput = true;
        consumedKeys.clear();
        cancelLive();
        cancelCloud();
        clearUndo();
        if (composing && ctx != 0) apply(Native.commitAll(ctx));
        if (ready) Native.feedbackFlush();
        super.onFinishInput();
    }

    @Override
    public void onUpdateSelection(int oldSelStart, int oldSelEnd, int newSelStart, int newSelEnd,
                                  int candidatesStart, int candidatesEnd) {
        super.onUpdateSelection(oldSelStart, oldSelEnd, newSelStart, newSelEnd,
                candidatesStart, candidatesEnd);
        if (undoTarget != null && (newSelStart != undoTarget.end || newSelEnd != undoTarget.end)
                && commitEnd(getCurrentInputConnection(), undoTarget.text) != undoTarget.end) {
            clearUndo();
        }
        // The editor shows our composing text: from now on, losing it
        // means the app committed it (e.g. on a tap). Updates can be late,
        // so only one matching the current text counts.
        if (composing && candidatesStart >= 0 && candidatesEnd - candidatesStart == composingLength) {
            compositionSeen = true;
        }
        boolean lost = composing && compositionSeen && candidatesStart < 0;
        // A tap inside the composing text: the reading's caret cannot
        // follow it, so the text is kept as it is.
        boolean moved = composing && candidatesStart >= 0 && newSelStart == newSelEnd
                && newSelStart >= candidatesStart && newSelStart <= candidatesEnd
                && !shown.contains(((long) (candidatesEnd - candidatesStart) << 32)
                        | (newSelStart - candidatesStart));
        // The caret left the composing text (a tap elsewhere), or the app
        // finished it: keep the text and start over, or the next key
        // would type the old reading again.
        if (lost || moved || composing && candidatesStart >= 0
                && (newSelStart != newSelEnd || newSelStart < candidatesStart
                || newSelStart > candidatesEnd)) {
            cancelLive();
            cancelCloud();
            if (ctx != 0) Native.reset(ctx);
            composing = false;
            InputConnection ic = getCurrentInputConnection();
            if (ic != null) ic.finishComposingText();
            showCandidates(new String[0], -1, false);
        }
        updateKeys();
    }

    private String textBeforeCursor() {
        InputConnection ic = getCurrentInputConnection();
        if (ic == null) return null;
        CharSequence t = ic.getTextBeforeCursor(40, 0);
        return t == null ? null : t.toString();
    }

    @Override
    public void onToggleMode() {
        setJapaneseMode(english);
    }

    private void setJapaneseMode(boolean japanese) {
        if (fieldPassword) return;
        boolean wantEnglish = !japanese;
        if (english == wantEnglish) return;
        cancelCloud();
        clearUndo();
        if (composing && ctx != 0) apply(Native.commitAll(ctx));
        english = wantEnglish;
        if (!fieldEnglish) chosenEnglish = english;
        if (keyboard != null) keyboard.setEnglish(english);
        updateKeys();
    }

    @Override
    public boolean onKeyDown(int keyCode, KeyEvent event) {
        if (getCurrentInputConnection() == null || getCurrentInputEditorInfo() == null) {
            return super.onKeyDown(keyCode, event);
        }
        if (KeyEvent.isModifierKey(keyCode)
                || keyCode == KeyEvent.KEYCODE_CAPS_LOCK
                || keyCode == KeyEvent.KEYCODE_NUM_LOCK
                || keyCode == KeyEvent.KEYCODE_SCROLL_LOCK
                || keyCode == KeyEvent.KEYCODE_FUNCTION) {
            return super.onKeyDown(keyCode, event);
        }
        if (handleHardwareModeKey(keyCode, event)) {
            consumedKeys.add(keyCode);
            return true;
        }
        if (english) {
            return super.onKeyDown(keyCode, event);
        }
        if (keyCode == KeyEvent.KEYCODE_DEL
                && event.isCtrlPressed()
                && !event.isAltPressed()
                && !event.isMetaPressed()
                && !event.isShiftPressed()) {
            if (!composing && undoTarget != null) {
                onUndo();
                consumedKeys.add(keyCode);
                return true;
            }
            return super.onKeyDown(keyCode, event);
        }
        if (event.isCtrlPressed() || event.isAltPressed() || event.isMetaPressed()) {
            return super.onKeyDown(keyCode, event);
        }
        int code = hardwareKeyCode(keyCode, event);
        if (code != 0 && handleHardwareEngineKey(code)) {
            consumedKeys.add(keyCode);
            return true;
        }
        return super.onKeyDown(keyCode, event);
    }

    @Override
    public boolean onKeyUp(int keyCode, KeyEvent event) {
        if (consumedKeys.remove(keyCode)) return true;
        return super.onKeyUp(keyCode, event);
    }

    private boolean handleHardwareModeKey(int keyCode, KeyEvent event) {
        switch (keyCode) {
            case KeyEvent.KEYCODE_ZENKAKU_HANKAKU:
                if (event.getRepeatCount() == 0) onToggleMode();
                return true;
            case KeyEvent.KEYCODE_GRAVE:
                if (event.isAltPressed() && !event.isCtrlPressed() && !event.isMetaPressed()) {
                    if (event.getRepeatCount() == 0) onToggleMode();
                    return true;
                }
                return false;
            case KeyEvent.KEYCODE_KATAKANA_HIRAGANA:
            case KeyEvent.KEYCODE_KANA:
                setJapaneseMode(true);
                return true;
            case KeyEvent.KEYCODE_EISU:
                setJapaneseMode(false);
                return true;
            case KeyEvent.KEYCODE_HENKAN:
                if (!english && composing) {
                    return handleHardwareEngineKey(Native.KEY_SPACE);
                }
                setJapaneseMode(true);
                return true;
            case KeyEvent.KEYCODE_MUHENKAN:
                if (!english && composing) {
                    return handleHardwareEngineKey(Native.KEY_TO_HIRAGANA);
                }
                setJapaneseMode(false);
                return true;
            default:
                return false;
        }
    }

    private int hardwareKeyCode(int keyCode, KeyEvent event) {
        if (keyCode == KeyEvent.KEYCODE_SPACE) {
            return event.isShiftPressed() ? Native.KEY_HALF_SPACE : Native.KEY_SPACE;
        }
        if (composing) {
            switch (keyCode) {
                case KeyEvent.KEYCODE_ENTER:
                case KeyEvent.KEYCODE_NUMPAD_ENTER:
                    return Native.KEY_ENTER;
                case KeyEvent.KEYCODE_DEL:
                    return Native.KEY_BACKSPACE;
                case KeyEvent.KEYCODE_FORWARD_DEL:
                    return Native.KEY_DELETE;
                case KeyEvent.KEYCODE_ESCAPE:
                    return Native.KEY_ESCAPE;
                case KeyEvent.KEYCODE_TAB:
                    return Native.KEY_TAB;
                case KeyEvent.KEYCODE_DPAD_LEFT:
                    return event.isShiftPressed() ? Native.KEY_SHRINK_SEGMENT : Native.KEY_LEFT;
                case KeyEvent.KEYCODE_DPAD_RIGHT:
                    return event.isShiftPressed() ? Native.KEY_EXTEND_SEGMENT : Native.KEY_RIGHT;
                case KeyEvent.KEYCODE_DPAD_UP:
                    return Native.KEY_UP;
                case KeyEvent.KEYCODE_DPAD_DOWN:
                    return Native.KEY_DOWN;
                case KeyEvent.KEYCODE_MOVE_HOME:
                    return Native.KEY_HOME;
                case KeyEvent.KEYCODE_MOVE_END:
                    return Native.KEY_END;
                case KeyEvent.KEYCODE_PAGE_UP:
                    return Native.KEY_PAGE_UP;
                case KeyEvent.KEYCODE_PAGE_DOWN:
                    return Native.KEY_PAGE_DOWN;
                case KeyEvent.KEYCODE_F6:
                    return Native.KEY_TO_HIRAGANA;
                case KeyEvent.KEYCODE_F7:
                    return Native.KEY_TO_KATAKANA;
                case KeyEvent.KEYCODE_F8:
                    return Native.KEY_TO_HALF_KATAKANA;
                case KeyEvent.KEYCODE_F9:
                    return Native.KEY_TO_FULL_ASCII;
                case KeyEvent.KEYCODE_F10:
                    return Native.KEY_TO_HALF_ASCII;
                default:
                    break;
            }
        }
        int ch = event.getUnicodeChar();
        if (ch == 0) {
            if (keyCode == KeyEvent.KEYCODE_RO) {
                ch = event.isShiftPressed() ? '_' : '\\';
            } else if (keyCode == KeyEvent.KEYCODE_YEN) {
                ch = event.isShiftPressed() ? '|' : '¥';
            }
        }
        if (ch < 0x20 || ch == 0x7F
                || (ch & android.view.KeyCharacterMap.COMBINING_ACCENT) != 0) {
            return 0;
        }
        if (event.isShiftPressed() && ch >= 'A' && ch <= 'Z') {
            return ch | Native.SHIFTED;
        }
        return ch;
    }

    private boolean handleHardwareEngineKey(int code) {
        if (code != Native.KEY_SPACE) cancelCloud();
        finishEnter(pendingEnter, null);
        clearUndo();
        if (!engine()) return false;
        if (!composing) {
            String before = textBeforeCursor();
            Native.setLeftContext(ctx, before != null ? before : "");
        }
        if (code == Native.KEY_ENTER && deferEnter()) return true;
        String s = Native.key(ctx, code);
        if (s != null) {
            apply(s);
            return true;
        }
        return false;
    }

    @Override
    public void onSymbol(String text) {
        cancelCloud();
        finishEnter(pendingEnter, null);
        if (!english && composing && ctx != 0 && text.length() == 1) {
            String snapshot = Native.symbol(ctx, text.charAt(0));
            if (snapshot != null) {
                apply(snapshot);
                return;
            }
        }
        onText(text);
    }

    private void onText(String text) {
        cancelCloud();
        clearUndo();
        if (composing && ctx != 0) apply(Native.commitAll(ctx));
        InputConnection ic = getCurrentInputConnection();
        if (ic != null) ic.commitText(text, 1);
        updateKeys();
    }

    @Override
    public void onEmoji() {
        cancelCloud();
        clearUndo();
        // What is being typed goes in first, as when tapping an emoji.
        if (composing && ctx != 0) apply(Native.commitAll(ctx));
        clipboardOpen = false;
        candidatesExpanded = false;
        emojiOpen = true;
        updatePanelVisibility();
        emojiPanel.open(theme, english);
    }

    private void closeClipboard() {
        clipboardOpen = false;
        emojiOpen = false;
        updatePanelVisibility();
    }

    private void pasteSystemClipboard() {
        clearUndo();
        if (composing && ctx != 0) apply(Native.commitAll(ctx));
        InputConnection ic = getCurrentInputConnection();
        if (ic == null) return;
        if ((!privateField && ClipboardImages.pasteCurrent(this, ic, getCurrentInputEditorInfo()))
                || ic.performContextMenuAction(android.R.id.paste)) {
            closeClipboard();
            updateKeys();
        } else {
            android.widget.Toast.makeText(this, "貼り付けられませんでした", android.widget.Toast.LENGTH_SHORT).show();
        }
    }

    /**
     * Pastes an image from the clipboard history: straight into editors
     * that take images, otherwise through the system clipboard.
     */
    private void pasteSavedImage(Uri uri, String mime) {
        InputConnection ic = getCurrentInputConnection();
        EditorInfo editor = getCurrentInputEditorInfo();
        if (ic == null || privateField) return;
        clearUndo();
        if (composing && ctx != 0) apply(Native.commitAll(ctx));
        if (ClipboardImages.pasteSaved(this, ic, editor, uri, mime)) {
            closeClipboard();
            return;
        }
        android.widget.Toast.makeText(this, "この入力欄には画像を貼り付けられません",
                android.widget.Toast.LENGTH_SHORT).show();
    }

    /** The action Enter performs in this field, or IME_ACTION_NONE for a new line. */
    private int enterAction() {
        EditorInfo ei = getCurrentInputEditorInfo();
        if (ei == null) return EditorInfo.IME_ACTION_NONE;
        int action = ei.imeOptions & EditorInfo.IME_MASK_ACTION;
        // Multi-line text views set IME_FLAG_NO_ENTER_ACTION themselves; a
        // multi-line web field can still ask for an action (enterkeyhint).
        boolean noEnterAction = (ei.imeOptions & EditorInfo.IME_FLAG_NO_ENTER_ACTION) != 0;
        if (noEnterAction || action == EditorInfo.IME_ACTION_UNSPECIFIED) {
            return EditorInfo.IME_ACTION_NONE;
        }
        return action;
    }

    /** Space and Enter labels, and Shift at the start of an English sentence. */
    private void updateKeys() {
        if (keyboard == null) return;
        boolean converting = composing && ctx != 0 && Native.converting(ctx);
        keyboard.setState(composing, converting, enterAction());
        boolean caps = false;
        EditorInfo ei = getCurrentInputEditorInfo();
        InputConnection ic = getCurrentInputConnection();
        if (english && !composing && ei != null && ic != null
                && (ei.inputType & EditorInfo.TYPE_MASK_CLASS) == EditorInfo.TYPE_CLASS_TEXT
                && (ei.inputType & (EditorInfo.TYPE_TEXT_FLAG_CAP_SENTENCES
                        | EditorInfo.TYPE_TEXT_FLAG_CAP_WORDS
                        | EditorInfo.TYPE_TEXT_FLAG_CAP_CHARACTERS)) != 0) {
            caps = ic.getCursorCapsMode(ei.inputType) != 0;
        }
        keyboard.setAutoShift(caps);
    }

    @Override
    public void onKey(int code) {
        if (code != Native.KEY_SPACE) cancelCloud();
        finishEnter(pendingEnter, null);
        clearUndo();
        if (!english && engine()) {
            // A new reading: the text before it is the model's context
            // (it changes with every commit and caret move).
            if (!composing) {
                String before = textBeforeCursor();
                Native.setLeftContext(ctx, before != null ? before : "");
            }
            if (code == Native.KEY_ENTER && deferEnter()) return;
            String s = Native.key(ctx, code);
            if (s != null) {
                apply(s);
                return;
            }
        }
        direct(code);
        updateKeys();
    }

    private static final class UndoTarget {
        final String text;
        final int end;

        UndoTarget(String text, int end) {
            this.text = text;
            this.end = end;
        }
    }

    private void clearUndo() {
        undoTarget = null;
        if (keyboard != null) keyboard.setUndoAvailable(false);
        if (undoButton != null) undoButton.setVisibility(View.GONE);
    }

    /** Returns the absolute UTF-16 caret offset if this exact text precedes it. */
    private static int commitEnd(InputConnection ic, String text) {
        if (ic == null) return -1;
        ExtractedTextRequest request = new ExtractedTextRequest();
        request.hintMaxChars = Math.max(256, text.length());
        ExtractedText extracted = ic.getExtractedText(request, 0);
        if (extracted == null || extracted.text == null || extracted.startOffset < 0) return -1;
        int end = extracted.selectionEnd;
        if (extracted.selectionStart != end || end < text.length()
                || end > extracted.text.length()) return -1;
        return android.text.TextUtils.equals(
                extracted.text.subSequence(end - text.length(), end), text)
                ? extracted.startOffset + end : -1;
    }

    @Override
    public void onUndo() {
        UndoTarget target = undoTarget;
        clearUndo();
        InputConnection ic = getCurrentInputConnection();
        if (target == null || ctx == 0 || privateField || composing
                || commitEnd(ic, target.text) != target.end) return;
        String snapshot = Native.undoCommit(ctx, target.text);
        if (snapshot != null) apply(Native.State.parse(snapshot), ic, target);
    }

    /** What the key does without the IME. */
    private void direct(int code) {
        InputConnection ic = getCurrentInputConnection();
        if (ic == null) return;
        switch (code) {
            case Native.KEY_BACKSPACE:
                CharSequence sel = ic.getSelectedText(0);
                if (sel != null && sel.length() > 0) {
                    ic.commitText("", 1);
                } else {
                    sendDownUpKeyEvents(KeyEvent.KEYCODE_DEL);
                }
                break;
            case Native.KEY_ENTER:
                int action = enterAction();
                if (action != EditorInfo.IME_ACTION_NONE) {
                    ic.performEditorAction(action);
                } else {
                    sendDownUpKeyEvents(KeyEvent.KEYCODE_ENTER);
                }
                break;
            case Native.KEY_HALF_SPACE:
                ic.commitText(" ", 1);
                lastSpace = 0;
                break;
            case Native.KEY_SPACE: {
                // English: a second space right after a word ends the
                // sentence (". "), as on common keyboards.
                long now = android.os.SystemClock.uptimeMillis();
                CharSequence before = english && now - lastSpace < 700
                        ? ic.getTextBeforeCursor(2, 0) : null;
                if (before != null && before.length() == 2 && before.charAt(1) == ' '
                        && Character.isLetterOrDigit(before.charAt(0))) {
                    ic.beginBatchEdit();
                    ic.deleteSurroundingText(1, 0);
                    ic.commitText(". ", 1);
                    ic.endBatchEdit();
                    lastSpace = 0;
                } else {
                    ic.commitText(" ", 1);
                    lastSpace = now;
                }
                break;
            }
            case Native.KEY_LEFT:
            case Native.KEY_RIGHT:
                moveCaret(ic, code == Native.KEY_RIGHT);
                break;
            case Native.KEY_ESCAPE:
                break;
            default:
                if (code >= 0) ic.commitText(new String(Character.toChars(code & ~Native.SHIFTED)), 1);
        }
    }

    /**
     * Moves the caret one character. Arrow key events would move the focus
     * to another view at either end of the text, so the caret is set
     * directly when the editor reports its text.
     */
    private void moveCaret(InputConnection ic, boolean right) {
        ExtractedText et = ic.getExtractedText(new ExtractedTextRequest(), 0);
        if (et == null || et.text == null || et.selectionStart < 0) {
            sendDownUpKeyEvents(right ? KeyEvent.KEYCODE_DPAD_RIGHT : KeyEvent.KEYCODE_DPAD_LEFT);
            return;
        }
        CharSequence t = et.text;
        int start = Math.min(et.selectionStart, et.selectionEnd);
        int end = Math.max(et.selectionStart, et.selectionEnd);
        int pos;
        if (start != end) {
            // A selection collapses to the side of the arrow.
            pos = right ? end : start;
        } else if (right) {
            if (end >= t.length()) return;
            pos = end + Character.charCount(Character.codePointAt(t, end));
        } else {
            if (start <= 0) return;
            pos = start - Character.charCount(Character.codePointBefore(t, start));
        }
        pos += et.startOffset;
        ic.setSelection(pos, pos);
    }

    /** Shows a snapshot from the engine. */
    private void apply(String snapshot) {
        if (snapshot == null) return;
        InputConnection ic = getCurrentInputConnection();
        if (ic != null) apply(Native.State.parse(snapshot), ic, null);
    }

    private void apply(Native.State st, InputConnection ic, UndoTarget replace) {
        ic.beginBatchEdit();
        if (replace != null && !ic.setComposingRegion(replace.end - replace.text.length(), replace.end)) {
            Native.reset(ctx);
            ic.endBatchEdit();
            return;
        }
        boolean committed = !st.commit.isEmpty() && ic.commitText(st.commit, 1);
        if (st.preedit.isEmpty()) {
            if (composing && st.commit.isEmpty()) ic.commitText("", 1);
            composing = false;
        } else {
            if (!composing) compositionSeen = false;
            SpannableString text = new SpannableString(st.preedit);
            for (int[] span : st.spans) {
                int a = Math.max(0, Math.min(span[0], st.preedit.length()));
                int b = Math.max(a, Math.min(span[1], st.preedit.length()));
                if (a == b) continue;
                text.setSpan(new UnderlineSpan(), a, b, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
                if (span[2] == 2) {
                    text.setSpan(new BackgroundColorSpan(currentTheme().focus), a, b,
                            Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
                }
            }
            if (st.spans.length == 0) {
                text.setSpan(new UnderlineSpan(), 0, st.preedit.length(),
                        Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            }
            if (!ic.setComposingText(text, 1) && replace != null) {
                ic.finishComposingText();
                Native.reset(ctx);
                ic.endBatchEdit();
                return;
            }
            composing = true;
            // The caret inside the reading (moved with the arrow keys).
            int back = st.preedit.length() - Math.max(0, Math.min(st.caret, st.preedit.length()));
            if (back > 0) {
                ExtractedText et = ic.getExtractedText(new ExtractedTextRequest(), 0);
                if (et != null && et.selectionEnd >= 0) {
                    int pos = et.startOffset + et.selectionEnd - back;
                    ic.setSelection(pos, pos);
                }
            }
        }
        composingLength = st.preedit.length();
        if (composing) {
            long state = ((long) composingLength << 32)
                    | Math.max(0, Math.min(st.caret, composingLength));
            shown.addLast(state);
            // setComposingText leaves the caret at the end first.
            shown.addLast(((long) composingLength << 32) | composingLength);
            while (shown.size() > 32) shown.removeFirst();
        }
        ic.endBatchEdit();
        if (committed && st.undoable && !privateField) {
            int end = commitEnd(ic, st.commit);
            if (end >= 0) {
                undoTarget = new UndoTarget(st.commit, end);
                if (keyboard != null) keyboard.setUndoAvailable(true);
            }
        }
        showCandidates(st.candidates, st.selected, st.suggestions);
        updateKeys();
        requestLive();
    }

    private String cloudReading() {
        return cloudEnabled && !privateField && !english && composing && ctx != 0
                && pendingEnter == null && !clipboardOpen && !emojiOpen
                ? Native.cloudReading(ctx) : null;
    }

    private void updateCloudButton() {
        if (cloudButton == null) return;
        boolean visible = cloudReading() != null;
        int visibility = visible ? View.VISIBLE : View.GONE;
        if (cloudButton.getVisibility() != visibility) {
            cloudButton.setVisibility(visibility);
            int adjacentWidth = dp(visible ? 36 : 48);
            for (View neighbor : new View[]{expandButton, clipboardButton}) {
                ViewGroup.LayoutParams params = neighbor.getLayoutParams();
                params.width = adjacentWidth;
                neighbor.setLayoutParams(params);
            }
        }
        boolean searching = cloudLookup != null;
        cloudButton.setEnabled(!searching);
        cloudButton.setAlpha(searching ? 0.5f : 1f);
        cloudButton.setContentDescription(searching ? "Simejiで顔文字を検索中" : "Simejiで顔文字を検索");
    }

    private void cancelCloud() {
        cloudRequestId++;
        if (cloudLookup != null) {
            cloudLookup.cancel(true);
            cloudLookup = null;
            updateCloudButton();
        }
    }

    private void requestCloud() {
        String reading = cloudReading();
        if (reading == null || cloudLookup != null || getCurrentInputConnection() == null) return;
        long requestId = ++cloudRequestId;
        cloudLookup = cloudWorker.submit(() -> {
            String items;
            try {
                items = SimejiCloud.lookup(reading);
            } catch (java.io.IOException | org.json.JSONException error) {
                Log.d(TAG, "Simeji lookup failed: " + error.getClass().getSimpleName());
                items = null;
            }
            String result = items;
            main.post(() -> publishCloud(requestId, reading, result));
        });
        updateCloudButton();
    }

    private void publishCloud(long requestId, String reading, String result) {
        if (requestId != cloudRequestId) return;
        cloudLookup = null;
        updateCloudButton();
        if (!reading.equals(cloudReading())) return;
        if (result == null || result.isEmpty()) {
            Toast.makeText(this, result == null ? "クラウド候補を取得できませんでした"
                    : "クラウド候補が見つかりませんでした", Toast.LENGTH_SHORT).show();
            return;
        }
        String snapshot = Native.applyCloud(ctx, reading, result);
        if (snapshot != null) {
            Native.State state = Native.State.parse(snapshot);
            candidatesExpanded = true;
            showCandidates(state.candidates, state.selected, state.suggestions);
        }
    }

    private View iconButton(java.util.function.IntSupplier icon, String label, Runnable action) {
        Icons icons = new Icons();
        android.graphics.RectF bounds = new android.graphics.RectF();
        android.graphics.Paint paint = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        View button = new View(this) {
            @Override protected void onDraw(android.graphics.Canvas canvas) {
                bounds.set(0, 0, getWidth(), getHeight());
                int glyph = icon.getAsInt();
                if (glyph == Icons.CLOUD) {
                    paint.setColor(theme.specialKey);
                    canvas.drawRoundRect(bounds.centerX() - dp(14), bounds.centerY() - dp(18),
                            bounds.centerX() + dp(14), bounds.centerY() + dp(18), dp(12), dp(12), paint);
                }
                icons.draw(canvas, glyph, bounds, dp(22), glyph == Icons.CLOUD ? theme.text : theme.subText);
            }

            @Override public CharSequence getAccessibilityClassName() {
                return android.widget.Button.class.getName();
            }
        };
        button.setContentDescription(label);
        button.setTooltipText(label);
        button.setFocusable(true);
        button.setOnClickListener(v -> action.run());
        return button;
    }

    private void updatePanelVisibility() {
        if (keyboard == null) return;
        boolean panel = clipboardOpen || candidatesExpanded || emojiOpen;
        updateCloudButton();
        keyboard.setVisibility(panel ? View.INVISIBLE : View.VISIBLE);
        candidateScroll.setVisibility(panel ? View.GONE : View.VISIBLE);
        expandedScroll.setVisibility(candidatesExpanded ? View.VISIBLE : View.GONE);
        if (!clipboardOpen && clipboardPanel.getVisibility() == View.VISIBLE) clipboardPanel.close();
        clipboardPanel.setVisibility(clipboardOpen ? View.VISIBLE : View.GONE);
        if (!emojiOpen && emojiPanel.getVisibility() == View.VISIBLE) emojiPanel.close();
        emojiPanel.setVisibility(emojiOpen ? View.VISIBLE : View.GONE);
        panelTitle.setVisibility(panel ? View.VISIBLE : View.GONE);
        panelTitle.setText(emojiOpen ? "絵文字" : clipboardOpen ? "クリップボード" : "候補一覧");
        panelTitle.setTextColor(theme.text);
        undoButton.setVisibility(!panel && undoTarget != null ? View.VISIBLE : View.GONE);
        expandButton.setVisibility(!clipboardOpen && !emojiOpen && candidateItems.length > 1
                ? View.VISIBLE : View.GONE);
        String expandLabel = candidatesExpanded ? "候補を閉じる" : "候補を展開";
        expandButton.setContentDescription(expandLabel);
        expandButton.setTooltipText(expandLabel);
        expandButton.invalidate();
        String clipboardLabel = clipboardOpen || emojiOpen ? "キーボードに戻る" : "クリップボード";
        clipboardButton.setContentDescription(clipboardLabel);
        clipboardButton.setTooltipText(clipboardLabel);
        clipboardButton.invalidate();
    }

    private final View.OnClickListener candidateClickListener = v -> {
        Object tag = v.getTag();
        if (tag instanceof Integer) {
            cancelCloud();
            if (ctx != 0) apply(Native.select(ctx, (Integer) tag));
        }
    };

    private void renderExpandedCandidates() {
        expandedCandidates.removeAllViews();
        for (int i = 0; i < candidateItems.length; i++) {
            expandedCandidates.addView(candidateView(i, true));
        }
    }

    private void styleStripCandidate(TextView view, int index, boolean isSelected, Theme t) {
        view.setTag(index);
        view.setText(candidateItems[index]);
        view.setTextColor(t.text);
        if (isSelected) {
            view.setBackgroundColor(t.focus);
        } else {
            view.setBackground(null);
        }
        view.setTypeface(displayFont, isSelected ? Typeface.BOLD : Typeface.NORMAL);
    }

    private TextView candidateView(int index, boolean expanded) {
        Theme t = currentTheme();
        TextView view = new TextView(this);
        view.setTextSize(TypedValue.COMPLEX_UNIT_SP, 18);
        view.setGravity(Gravity.CENTER);
        view.setMinWidth(dp(44));
        view.setPadding(dp(12), 0, dp(12), 0);
        view.setOnClickListener(candidateClickListener);
        if (expanded) {
            view.setTag(index);
            view.setText(candidateItems[index]);
            view.setTextColor(t.text);
            view.setMinHeight(dp(44));
            view.setMaxLines(2);
            view.setEllipsize(android.text.TextUtils.TruncateAt.END);
            GradientDrawable background = new GradientDrawable();
            background.setCornerRadius(dp(8));
            background.setColor(index == selectedCandidate ? t.focus : t.key);
            view.setBackground(background);
            view.setTypeface(displayFont, index == selectedCandidate ? Typeface.BOLD : Typeface.NORMAL);
        } else {
            styleStripCandidate(view, index, index == selectedCandidate, t);
        }
        return view;
    }

    private void populateCandidateRow(LinearLayout row, HorizontalScrollView scroll,
                                      String[] items, int selected, boolean showSettingsWhenEmpty,
                                      boolean newItems, int prevSelected) {
        if (row == null || scroll == null) return;
        Theme t = currentTheme();
        if (items.length == 0) {
            if (showSettingsWhenEmpty) {
                if (settingsGearButton == null) {
                    settingsGearButton = iconButton(() -> Icons.SETTINGS, "設定", () -> {
                        android.content.Intent i = new android.content.Intent(this, SettingsActivity.class);
                        i.addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
                        startActivity(i);
                    });
                }
                if (row.getChildCount() != 1 || row.getChildAt(0) != settingsGearButton) {
                    row.removeAllViews();
                    if (settingsGearButton.getParent() instanceof ViewGroup) {
                        ((ViewGroup) settingsGearButton.getParent()).removeView(settingsGearButton);
                    }
                    row.addView(settingsGearButton, new LinearLayout.LayoutParams(
                            dp(52), ViewGroup.LayoutParams.MATCH_PARENT));
                }
            } else if (row.getChildCount() > 0) {
                row.removeAllViews();
            }
            scroll.scrollTo(0, 0);
            return;
        }
        int wantedChildren = items.length * 2 - 1;
        if (!newItems && row.getChildCount() == wantedChildren) {
            if (prevSelected >= 0 && prevSelected < items.length && prevSelected != selected) {
                View prevView = row.getChildAt(prevSelected * 2);
                if (prevView instanceof TextView) {
                    prevView.setBackground(null);
                    ((TextView) prevView).setTypeface(displayFont, Typeface.NORMAL);
                }
            }
            if (selected >= 0 && selected < items.length && selected != prevSelected) {
                View selView = row.getChildAt(selected * 2);
                if (selView instanceof TextView) {
                    selView.setBackgroundColor(t.focus);
                    ((TextView) selView).setTypeface(displayFont, Typeface.BOLD);
                }
            }
        } else {
            if (row.getChildCount() == 1 && row.getChildAt(0) == settingsGearButton) {
                row.removeViewAt(0);
            }
            int currentCount = row.getChildCount();
            if (currentCount > wantedChildren) {
                row.removeViews(wantedChildren, currentCount - wantedChildren);
            }
            for (int i = 0; i < items.length; i++) {
                int viewIdx = i * 2;
                if (viewIdx < row.getChildCount() && row.getChildAt(viewIdx) instanceof TextView) {
                    styleStripCandidate((TextView) row.getChildAt(viewIdx), i, i == selected, t);
                } else {
                    row.addView(candidateView(i, false), new LinearLayout.LayoutParams(
                            ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.MATCH_PARENT));
                }
                if (i + 1 < items.length) {
                    int sepIdx = viewIdx + 1;
                    if (sepIdx < row.getChildCount()) {
                        row.getChildAt(sepIdx).setBackgroundColor(t.specialKey);
                    } else {
                        View sep = new View(this);
                        sep.setBackgroundColor(t.specialKey);
                        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(dp(1), dp(20));
                        lp.gravity = Gravity.CENTER_VERTICAL;
                        row.addView(sep, lp);
                    }
                }
            }
        }
        if (selected >= 0) {
            final int target = selected * 2;
            main.post(() -> {
                if (target < row.getChildCount()) {
                    View v = row.getChildAt(target);
                    scroll.smoothScrollTo(Math.max(0, v.getLeft() - dp(40)), 0);
                }
            });
        } else {
            scroll.scrollTo(0, 0);
        }
    }

    private void showCandidates(String[] items, int selected, boolean suggestions) {
        boolean newItems = !java.util.Arrays.equals(candidateItems, items);
        int prevSelected = selectedCandidate;
        candidateItems = items;
        selectedCandidate = selected;
        if (hidingInput) return;
        if (items.length <= 1) candidatesExpanded = false;
        if (candidateRow != null) {
            updatePanelVisibility();
            if (candidatesExpanded) {
                renderExpandedCandidates();
                if (newItems) expandedScroll.scrollTo(0, 0);
            }
            populateCandidateRow(candidateRow, candidateScroll, items, selected, true, newItems, prevSelected);
        }
        if (hardwareCandidates) {
            if (hwCandidateRow != null) {
                populateCandidateRow(hwCandidateRow, hwCandidateScroll, items, selected,
                        false, newItems, prevSelected);
            }
            if (items.length == 0) requestHideSelf(0);
        } else if (!isShowInputRequested() && items.length > 0) {
            // Use the input window for this row so Android's IME insets
            // controller shows its surface even with no soft keys.
            hardwareCandidates = true;
            requestShowSelf(0);
        }
    }
}
