package dev.bkpr.android;

import android.animation.TimeInterpolator;
import android.animation.ValueAnimator;
import android.app.Activity;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.Rect;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.view.animation.AnimationUtils;
import android.view.animation.PathInterpolator;
import android.widget.FrameLayout;

/**
 * The page's colour over one system bar, so that the bar's icons stay readable over what scrolls
 * under them. It lies above the whole app, dialogs included, and takes no input.
 */
final class BarPaper extends View {
    /** As `NAVIGATION` in theme.rs, at which pages change and dialogs dim them. */
    private static final int CHANGE_MILLIS = 300;
    private static final TimeInterpolator CHANGE = new PathInterpolator(0.22f, 0.80f, 0.18f, 1);
    /** As Rune's `REDUCED_FADE`, which it still fades with while Android's animations are off. */
    private static final int REDUCED_MILLIS = 180;
    private static final TimeInterpolator REDUCED = new PathInterpolator(0.42f, 0, 0.58f, 1);

    private final Paint paint = new Paint();
    private final Rect area = new Rect();
    private final boolean up;
    /** What was last asked for. */
    private int bar;
    private int height;
    private int target;
    /** How opaque each row of pixels is, and the bar that is for. */
    private Bitmap rows;
    private int shadedBar;
    /** The colour drawn now. */
    private int color = Color.TRANSPARENT;
    /** The change under way: its colours, when it began, and whether animations are off. */
    private int from;
    private int to;
    private long began;
    private boolean reduced;
    // Not an animator: that would jump to its end while animations are off.
    private final Runnable step = this::step;

    private BarPaper(Activity activity, boolean up) {
        super(activity);
        this.up = up;
        setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_NO);
        setVisibility(GONE);
    }

    /** No paper yet, over the navigation bar if `up`, else over the status bar. */
    static BarPaper over(Activity activity, boolean up) {
        BarPaper paper = new BarPaper(activity, up);
        activity.addContentView(paper, new FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, 0, up ? Gravity.BOTTOM : Gravity.TOP));
        return paper;
    }

    /**
     * Fade to opaque `wanted` over a bar `newBar` pixels tall, clearing `newHeight` pixels from the
     * screen's edge, or to nothing if the bar is 0.
     */
    void show(int newBar, int newHeight, int wanted) {
        if (newBar == bar && newHeight == height && wanted == target) {
            return;
        }
        boolean moved = newBar > 0 && (newBar != shadedBar || newHeight != getLayoutParams().height);
        bar = newBar;
        height = newHeight;
        target = wanted;
        if (moved) {
            shade();
            getLayoutParams().height = height;
            requestLayout();
        }
        removeCallbacks(step);
        boolean shown = getVisibility() == VISIBLE;
        if (bar == 0 && !shown) {
            return;
        }
        from = shown ? color : clear(wanted);
        to = bar > 0 ? wanted : clear(color);
        if (from == to) {
            settle(to);
            return;
        }
        paint(from);
        setVisibility(VISIBLE);
        reduced = !ValueAnimator.areAnimatorsEnabled();
        began = AnimationUtils.currentAnimationTimeMillis();
        postOnAnimation(step);
    }

    private void step() {
        float time = AnimationUtils.currentAnimationTimeMillis() - began;
        float part = Math.max(time, 0) / (reduced ? REDUCED_MILLIS : CHANGE_MILLIS);
        if (part >= 1) {
            settle(to);
            return;
        }
        paint(mix((reduced ? REDUCED : CHANGE).getInterpolation(part)));
        postOnAnimation(step);
    }

    /** The colour `part` of the way, mixed as Rune blends a fading scrim. */
    private int mix(float part) {
        int mixed = 0;
        for (int shift = 0; shift < 32; shift += 8) {
            int start = from >>> shift & 0xff;
            int end = to >>> shift & 0xff;
            mixed |= Math.round(start + part * (end - start)) << shift;
        }
        return mixed;
    }

    private static int clear(int color) {
        return color & 0xffffff;
    }

    /** Draw in `now`; a view with nothing to draw goes, so that it costs no blending. */
    private void settle(int now) {
        paint(now);
        setVisibility(Color.alpha(now) == 0 ? GONE : VISIBLE);
    }

    private void paint(int now) {
        color = now;
        paint.setColor(now);
        invalidate();
    }

    /**
     * Work out each row from the stops of `under_bars` in ui.rs. A gradient shader would do, but the
     * emulator's draws the last row almost opaque, as a line across the page.
     */
    private void shade() {
        shadedBar = bar;
        float[] stops = {0, 0.75f * bar, bar, (bar + height) / 2f, height};
        float[] alphas = {0.97f, 0.92f, 0.74f, 0.26f, 0};
        int[] shades = new int[height];
        int next = 1;
        for (int row = 0; row < height; row++) {
            float middle = row + 0.5f;
            while (middle > stops[next]) {
                next++;
            }
            float part = (middle - stops[next - 1]) / (stops[next] - stops[next - 1]);
            float alpha = alphas[next - 1] + part * (alphas[next] - alphas[next - 1]);
            shades[up ? height - 1 - row : row] = Math.round(alpha * 255) << 24;
        }
        rows = Bitmap.createBitmap(shades, 1, height, Bitmap.Config.ALPHA_8);
    }

    @Override protected void onDraw(Canvas canvas) {
        area.set(0, 0, getWidth(), getHeight());
        canvas.drawBitmap(rows, null, area, paint);
    }
}
