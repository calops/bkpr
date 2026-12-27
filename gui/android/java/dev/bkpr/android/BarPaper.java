package dev.bkpr.android;

import android.animation.ArgbEvaluator;
import android.animation.ValueAnimator;
import android.app.Activity;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.PorterDuff;
import android.graphics.PorterDuffColorFilter;
import android.graphics.Shader;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.view.animation.PathInterpolator;
import android.widget.FrameLayout;

/**
 * The page's colour over one system bar, so that the bar's icons stay readable over what scrolls
 * under them. It lies above the whole app, dialogs included, and takes no input.
 */
final class BarPaper extends View {
    /** As `NAVIGATION` in theme.rs, whose curve it also follows, at which pages change and dialogs dim them. */
    private static final int CHANGE_MILLIS = 300;

    private final Paint paint = new Paint();
    private final boolean up;
    /** What was last asked for. */
    private int bar;
    private int height;
    private int target;
    /** The bar the gradient was made for. */
    private int shadedBar;
    /** The colour drawn now. */
    private int color = Color.TRANSPARENT;
    private ValueAnimator change;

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
        if (change != null) {
            change.cancel();
        }
        boolean shown = getVisibility() == VISIBLE;
        if (bar == 0 && !shown) {
            return;
        }
        int from = shown ? color : clear(wanted);
        int to = bar > 0 ? wanted : clear(color);
        if (from == to) {
            settle(to);
            return;
        }
        paint(from);
        setVisibility(VISIBLE);
        change = ValueAnimator.ofObject(new ArgbEvaluator(), from, to);
        change.setDuration(CHANGE_MILLIS);
        change.setInterpolator(new PathInterpolator(0.22f, 0.80f, 0.18f, 1));
        change.addUpdateListener(at -> {
            paint((int) at.getAnimatedValue());
            if (at.getAnimatedFraction() == 1) {
                settle(to);
            }
        });
        change.start();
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
        paint.setColorFilter(new PorterDuffColorFilter(now, PorterDuff.Mode.SRC_IN));
        invalidate();
    }

    /** The stops of `under_bars` in ui.rs, which the colour filter then colours. */
    private void shade() {
        shadedBar = bar;
        float end = height;
        float[] stops = {0, 0.75f * bar / end, bar / end, (bar + end) / 2 / end, 1};
        float[] alphas = {0.97f, 0.92f, 0.74f, 0.26f, 0};
        int[] shades = new int[alphas.length];
        for (int at = 0; at < shades.length; at++) {
            shades[at] = Math.round(alphas[at] * 255) << 24;
        }
        paint.setShader(new LinearGradient(
            0, up ? end : 0, 0, up ? 0 : end, shades, stops, Shader.TileMode.CLAMP));
    }

    @Override protected void onDraw(Canvas canvas) {
        canvas.drawRect(0, 0, getWidth(), getHeight(), paint);
    }
}
