package io.github.sweetime;

import android.content.Context;
import android.graphics.Rect;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.TextView;

/**
 * The candidate window for a hardware keyboard: a vertical list that floats
 * next to the text being typed, as on the desktop. The view fills the input
 * method window, which covers the screen without resizing the app; only the
 * list takes touches (see {@link SweetIme#onComputeInsets}).
 */
final class FloatingCandidates extends FrameLayout {
    /** Candidates shown at once; the page holding the selection is shown. */
    static final int PAGE = 9;

    private final LinearLayout panel;
    private final int[] location = new int[2];
    private boolean anchored;
    private float anchorX;
    private float anchorTop;
    private float anchorBottom;
    private int bottomInset;

    FloatingCandidates(Context context) {
        super(context);
        setClipChildren(false);
        panel = new LinearLayout(context);
        panel.setOrientation(LinearLayout.VERTICAL);
        panel.setPadding(dp(4), dp(4), dp(4), dp(4));
        panel.setElevation(dp(6));
        panel.setVisibility(GONE);
        addView(panel, new LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP | Gravity.START));
    }

    private int dp(int v) {
        return (int) (v * getResources().getDisplayMetrics().density);
    }

    /** Space to keep clear at the bottom (the navigation bar). */
    void setBottomInset(int inset) {
        if (inset == bottomInset) return;
        bottomInset = inset;
        requestLayout();
    }

    /**
     * Places the list below (or, near the bottom, above) the text at these
     * screen coordinates.
     */
    void setAnchor(float x, float top, float bottom) {
        anchored = true;
        anchorX = x;
        anchorTop = top;
        anchorBottom = bottom;
        requestLayout();
    }

    /** The app does not report where its text is: show the list at the bottom. */
    void clearAnchor() {
        if (!anchored) return;
        anchored = false;
        requestLayout();
    }

    boolean showing() {
        return panel.getVisibility() == VISIBLE;
    }

    void hidePanel() {
        if (panel.getVisibility() == GONE) return;
        panel.setVisibility(GONE);
        panel.removeAllViews();
    }

    /** Shows the page of `items` that holds `selected`. */
    void show(String[] items, int selected, Theme t, Typeface font, View.OnClickListener click) {
        if (items.length == 0) {
            hidePanel();
            return;
        }
        GradientDrawable background = new GradientDrawable();
        background.setCornerRadius(dp(10));
        background.setColor(t.background);
        background.setStroke(Math.max(1, dp(1)), t.specialKey);
        panel.setBackground(background);
        int start = selected < 0 ? 0 : selected / PAGE * PAGE;
        int end = Math.min(items.length, start + PAGE);
        panel.removeAllViews();
        for (int i = start; i < end; i++) {
            TextView view = new TextView(getContext());
            view.setText(items[i]);
            view.setTag(i);
            view.setOnClickListener(click);
            view.setTextSize(TypedValue.COMPLEX_UNIT_SP, 17);
            view.setTextColor(t.text);
            view.setSingleLine(true);
            view.setEllipsize(android.text.TextUtils.TruncateAt.END);
            view.setMaxWidth(dp(360));
            view.setMinWidth(dp(96));
            view.setMinHeight(dp(36));
            view.setGravity(Gravity.CENTER_VERTICAL);
            view.setPadding(dp(12), 0, dp(12), 0);
            boolean on = i == selected;
            view.setTypeface(font, on ? Typeface.BOLD : Typeface.NORMAL);
            if (on) {
                GradientDrawable focus = new GradientDrawable();
                focus.setCornerRadius(dp(6));
                focus.setColor(t.focus);
                view.setBackground(focus);
            }
            panel.addView(view, new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        }
        if (items.length > PAGE) {
            TextView page = new TextView(getContext());
            page.setText((selected < 0 ? 1 : selected + 1) + " / " + items.length);
            page.setTextSize(TypedValue.COMPLEX_UNIT_SP, 12);
            page.setTextColor(t.subText);
            page.setGravity(Gravity.END);
            page.setPadding(dp(12), dp(2), dp(12), dp(2));
            panel.addView(page, new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        }
        panel.setVisibility(VISIBLE);
        requestLayout();
    }

    /** The list's state on screen, for dumpsys: its bounds and the center of its first row. */
    String describe() {
        if (!showing() || panel.getChildCount() == 0) return "hidden";
        int[] at = new int[2];
        panel.getLocationOnScreen(at);
        View first = panel.getChildAt(0);
        int[] row = new int[2];
        first.getLocationOnScreen(row);
        return "shown rect=[" + at[0] + "," + at[1] + "][" + (at[0] + panel.getWidth()) + ","
                + (at[1] + panel.getHeight()) + "] first=" + (row[0] + first.getWidth() / 2) + ","
                + (row[1] + first.getHeight() / 2);
    }

    /** The list's bounds in this view, or an empty rect when it is hidden. */
    void panelRect(Rect out) {
        if (!showing()) {
            out.setEmpty();
            return;
        }
        out.set(panel.getLeft(), panel.getTop(), panel.getRight(), panel.getBottom());
    }

    @Override
    protected void onMeasure(int widthSpec, int heightSpec) {
        // Fill the window, which covers the screen.
        int height = MeasureSpec.getMode(heightSpec) == MeasureSpec.UNSPECIFIED
                ? getResources().getDisplayMetrics().heightPixels
                : MeasureSpec.getSize(heightSpec);
        super.onMeasure(widthSpec, MeasureSpec.makeMeasureSpec(height, MeasureSpec.EXACTLY));
    }

    @Override
    protected void onLayout(boolean changed, int left, int top, int right, int bottom) {
        int w = panel.getMeasuredWidth();
        int h = panel.getMeasuredHeight();
        int width = right - left;
        int height = bottom - top;
        int gap = dp(6);
        int x;
        int y;
        if (anchored) {
            getLocationOnScreen(location);
            x = Math.round(anchorX) - location[0] - dp(12);
            y = Math.round(anchorBottom) - location[1] + gap;
            if (y + h > height - bottomInset - gap) {
                y = Math.round(anchorTop) - location[1] - gap - h;
            }
        } else {
            x = dp(16);
            y = height - bottomInset - gap - h;
        }
        x = Math.max(gap, Math.min(x, width - w - gap));
        y = Math.max(gap, Math.min(y, height - bottomInset - gap - h));
        panel.layout(x, y, x + w, y + h);
    }
}
