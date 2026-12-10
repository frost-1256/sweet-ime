package io.github.sweetime;

import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Context;
import android.graphics.Canvas;
import android.graphics.RectF;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.InsetDrawable;
import android.os.Handler;
import android.os.Looper;
import android.text.TextUtils;
import android.view.Gravity;
import android.view.View;
import android.widget.LinearLayout;
import android.widget.TextView;

/**
 * The text copied in the last few minutes, offered beside the settings button
 * while nothing is being typed. A tap pastes it, as Gboard's clipboard chip.
 */
final class ClipChip {
    interface Listener {
        /** Pastes the text shown by the chip. */
        void paste(String text);
        /** The chip appeared, changed or went away. */
        void changed();
    }

    /** How long after a copy the chip is offered. */
    static final long SHOW_MS = 5 * 60_000L;

    private final Context context;
    private final Listener listener;
    private final ClipboardManager clipboard;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final ClipboardManager.OnPrimaryClipChangedListener clipChanged = this::changed;
    private final Runnable expire = this::changed;
    private final Icons icons = new Icons();
    private boolean active;
    /** The copy last pasted from the chip, which is then no longer offered. */
    private long pastedStamp = -1;
    private LinearLayout view;
    private TextView label;
    private int iconColor;

    ClipChip(Context context, Listener listener) {
        this.context = context;
        this.listener = listener;
        clipboard = context.getSystemService(ClipboardManager.class);
    }

    /** Follows the clipboard while an editor shows the keys. */
    void setActive(boolean active, boolean privateField) {
        boolean watch = active && !privateField && clipboard != null;
        if (watch != this.active) {
            this.active = watch;
            if (watch) clipboard.addPrimaryClipChangedListener(clipChanged);
            else clipboard.removePrimaryClipChangedListener(clipChanged);
        }
        main.removeCallbacks(expire);
    }

    private void changed() {
        main.removeCallbacks(expire);
        if (active) listener.changed();
    }

    /** The recent copy's text and when it was copied, or null. */
    private ClipData recent() {
        if (!active) return null;
        try {
            ClipData clip = clipboard.getPrimaryClip();
            if (clip == null || clip.getItemCount() == 0) return null;
            ClipDescription description = clip.getDescription();
            if (description.getExtras() != null
                    && description.getExtras().getBoolean(ClipDescription.EXTRA_IS_SENSITIVE)) {
                return null;
            }
            // The clipboard stamps a copy with the wall clock.
            long stamp = description.getTimestamp();
            long age = System.currentTimeMillis() - stamp;
            if (stamp <= 0 || stamp == pastedStamp || age < 0 || age >= SHOW_MS) return null;
            CharSequence text = clip.getItemAt(0).getText();
            if (text == null || text.toString().trim().isEmpty()) return null;
            return clip;
        } catch (SecurityException e) {
            return null;
        }
    }

    /** The chip for the recent copy, styled with `theme`, or null. */
    View view(Theme theme) {
        main.removeCallbacks(expire);
        ClipData clip = recent();
        if (clip == null) return null;
        if (view == null) create();
        long stamp = clip.getDescription().getTimestamp();
        CharSequence raw = clip.getItemAt(0).getText();
        String text = raw == null ? "" : raw.toString();
        String slice = text.length() > 256 ? text.substring(0, 256) : text;
        String preview = slice.trim().replaceAll("\\s+", " ");
        if (preview.isEmpty()) return null;
        main.postDelayed(expire, Math.max(0, SHOW_MS - (System.currentTimeMillis() - stamp)));
        label.setText(preview);
        label.setTextColor(theme.text);
        iconColor = theme.subText;
        GradientDrawable shape = new GradientDrawable();
        shape.setCornerRadius(dp(18));
        shape.setColor(theme.key);
        view.setBackground(new InsetDrawable(shape, 0, dp(6), 0, dp(6)));
        view.setPadding(dp(10), 0, dp(14), 0);
        view.setContentDescription("クリップボードから貼り付け: " + preview);
        view.setOnClickListener(v -> {
            ClipData current = recent();
            if (current != null && current.getDescription().getTimestamp() == stamp
                    && TextUtils.equals(current.getItemAt(0).getText(), text)) {
                pastedStamp = stamp;
                listener.paste(text);
            }
            changed();
        });
        view.invalidate();
        return view;
    }

    private void create() {
        view = new LinearLayout(context);
        view.setGravity(Gravity.CENTER_VERTICAL);
        view.setFocusable(true);
        View icon = new View(context) {
            private final RectF bounds = new RectF();

            @Override protected void onDraw(Canvas canvas) {
                bounds.set(0, 0, getWidth(), getHeight());
                icons.draw(canvas, Icons.CLIPBOARD, bounds, getWidth(), iconColor);
            }
        };
        view.addView(icon, new LinearLayout.LayoutParams(dp(18), dp(18)));
        label = new TextView(context);
        label.setTextSize(15);
        label.setSingleLine(true);
        label.setEllipsize(TextUtils.TruncateAt.END);
        label.setMaxWidth(dp(220));
        label.setPadding(dp(8), 0, 0, 0);
        label.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        view.addView(label);
    }

    private int dp(int value) {
        return Math.round(value * context.getResources().getDisplayMetrics().density);
    }
}
