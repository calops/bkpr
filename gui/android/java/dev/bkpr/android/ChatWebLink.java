package dev.bkpr.android;

import android.app.Activity;
import android.app.Dialog;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.graphics.Bitmap;
import android.net.Uri;
import android.net.http.SslError;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.Message;
import android.os.SystemClock;
import android.os.Trace;
import android.text.TextUtils;
import android.util.AndroidRuntimeException;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewConfiguration;
import android.view.WindowManager;
import android.webkit.RenderProcessGoneDetail;
import android.webkit.SslErrorHandler;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.TextView;
import android.widget.Toast;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.function.BooleanSupplier;
import java.util.function.Consumer;

/** An Activity-owned web surface, separate from Rune's navigation and its attachment flows. */
final class ChatWebLink {
    // Match the external activation budget in gui/mobile-core/src/links.rs.
    private static final int MAX_LINK_BYTES = 4096;
    private final Activity activity;
    private final BooleanSupplier currentActivity;
    private final Consumer<Boolean> visibility;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Object pending = new Object();
    private long openEpoch;
    private boolean resumed;
    private ThreadPoolExecutor legacy;
    private LinkDialog dialog;

    ChatWebLink(Activity activity, BooleanSupplier currentActivity, Consumer<Boolean> visibility) {
        this.activity = activity;
        this.currentActivity = currentActivity;
        this.visibility = visibility;
    }

    void open(String url) {
        Trace.beginSection("Bkpr chat link enqueue");
        try {
            synchronized (pending) {
                long epoch = ++openEpoch;
                main.removeCallbacksAndMessages(pending);
                main.postAtTime(() -> deliver(url, epoch), pending, SystemClock.uptimeMillis());
            }
        } finally {
            Trace.endSection();
        }
    }

    private boolean mayDeliver(long epoch) {
        synchronized (pending) {
            if (epoch != openEpoch) return false;
        }
        return dialog == null && resumed && activity.hasWindowFocus()
                && !activity.isDestroyed() && currentActivity.getAsBoolean();
    }

    private void deliver(String url, long epoch) {
        if (!mayDeliver(epoch)) return;
        Uri target = Uri.parse(url);
        if (!isWeb(target)) {
            unavailable();
            return;
        }
        if (!fitsIntent(url)) {
            showWeb(target, epoch);
        } else if (needsLegacyResolution()) {
            if (!resolveLegacy(target, intent -> {
                if (mayDeliver(epoch) && !launch(intent)) showWeb(target, epoch);
            })) showWeb(target, epoch);
        } else if (!launch(nonBrowserIntent(target))) {
            showWeb(target, epoch);
        }
    }

    private void showWeb(Uri target, long epoch) {
        LinkDialog next;
        Trace.beginSection("Bkpr WebView create");
        try {
            next = new LinkDialog(target);
        } catch (AndroidRuntimeException providerUnavailable) {
            unavailable();
            return;
        } finally {
            Trace.endSection();
        }
        // Authority may have changed while the provider held the main thread.
        main.post(() -> {
            if (!mayDeliver(epoch)) {
                next.release();
                return;
            }
            dialog = next;
            next.setOnDismissListener(ignored -> {
                dialog = null;
                next.release();
                visibility.accept(false);
            });
            next.show();
            visibility.accept(true);
            next.page.loadUrl(target.toString());
        });
    }

    private void cancelOpen() {
        synchronized (pending) {
            ++openEpoch;
            main.removeCallbacksAndMessages(pending);
        }
    }

    void close() {
        cancelOpen();
        activity.runOnUiThread(() -> {
            if (dialog != null) dialog.dismiss();
        });
    }

    void destroy() {
        close();
        if (legacy != null) legacy.shutdownNow();
    }

    void setResumed(boolean resumed) {
        this.resumed = resumed;
        if (!resumed) cancelOpen();
        if (dialog == null || !dialog.isShowing()) return;
        if (resumed) {
            dialog.page.onResume();
        } else {
            dialog.cancelPress();
            dialog.page.onPause();
        }
    }

    private void unavailable() {
        Toast.makeText(activity, "Could not open link", Toast.LENGTH_SHORT).show();
    }

    private static boolean isWeb(Uri uri) {
        String scheme = uri.getScheme();
        return ("http".equals(scheme) || "https".equals(scheme))
                && !TextUtils.isEmpty(uri.getHost()) && uri.getEncodedUserInfo() == null;
    }

    private static Intent view(Uri uri) {
        return new Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE);
    }

    private static boolean fitsIntent(String url) {
        if (url.length() > MAX_LINK_BYTES) return false;
        for (int i = 0; i < url.length(); i++) {
            if (url.charAt(i) > 0x7f) return url.getBytes(StandardCharsets.UTF_8).length <= MAX_LINK_BYTES;
        }
        return true;
    }

    private static boolean needsLegacyResolution() {
        return Build.VERSION.SDK_INT < Build.VERSION_CODES.R;
    }

    private static Intent nonBrowserIntent(Uri uri) {
        // Do not turn an ambiguous match into a chooser that also offers browsers.
        return view(uri).addFlags(Intent.FLAG_ACTIVITY_REQUIRE_NON_BROWSER | Intent.FLAG_ACTIVITY_REQUIRE_DEFAULT);
    }

    private boolean resolveLegacy(Uri uri, Consumer<Intent> result) {
        if (legacy == null) {
            legacy = new ThreadPoolExecutor(1, 1, 0, TimeUnit.SECONDS, new ArrayBlockingQueue<>(1));
        }
        try {
            legacy.execute(() -> {
                Intent intent = legacyIntent(uri);
                main.post(() -> result.accept(intent));
            });
            return true;
        } catch (RejectedExecutionException busy) {
            return false;
        }
    }

    private Intent legacyIntent(Uri uri) {
        Intent intent = view(uri);
        PackageManager packages = activity.getPackageManager();
        int flags = PackageManager.MATCH_DEFAULT_ONLY;
        ResolveInfo resolved = packages.resolveActivity(intent, flags);
        if (resolved == null || resolved.activityInfo == null || !resolved.activityInfo.exported) return null;
        String owner = resolved.activityInfo.packageName;
        if (owner.equals(activity.getPackageName())) return null;
        // Accept only Android's concrete default, never its resolver or a general web handler.
        boolean concrete = false;
        for (ResolveInfo candidate : packages.queryIntentActivities(intent, flags)) {
            if (candidate.activityInfo.packageName.equals(owner)
                    && candidate.activityInfo.name.equals(resolved.activityInfo.name)) {
                concrete = true;
                break;
            }
        }
        if (!concrete) return null;
        Intent generic = view(Uri.parse(uri.getScheme() + "://bkpr-browser-probe.invalid/"));
        for (ResolveInfo handler : packages.queryIntentActivities(generic, flags)) {
            if (handler.activityInfo.packageName.equals(owner)) return null;
        }
        return intent.setClassName(owner, resolved.activityInfo.name);
    }

    private boolean launch(Intent intent) {
        if (intent == null) return false;
        try {
            activity.startActivity(intent);
            return true;
        } catch (ActivityNotFoundException | SecurityException unavailable) {
            return false;
        }
    }

    private static final class Press {
        final long down;
        final float x, y;
        final Uri before;
        long released;
        Uri href, resolving;
        Intent prepared;

        Press(MotionEvent event, Uri before) {
            down = event.getDownTime();
            x = event.getX();
            y = event.getY();
            this.before = before;
        }

        boolean near(float x, float y, int slop) {
            return Math.abs(x - this.x) <= slop && Math.abs(y - this.y) <= slop;
        }
    }

    private final class LinkDialog extends Dialog {
        private final LinearLayout content;
        private final WebView page;
        private final TextView origin;
        private final TextView failure;
        private final int touchSlop;
        private final Runnable probeLegacyPress = this::prepareLegacyPress;
        private Press press, lastHandoff;
        private String mainFrameUrl;
        private Runnable unregisterBack;

        LinkDialog(Uri target) {
            super(ChatWebLink.this.activity, android.R.style.Theme_DeviceDefault_NoActionBar);
            content = new LinearLayout(getContext());
            content.setOrientation(LinearLayout.VERTICAL);
            LinearLayout toolbar = new LinearLayout(getContext());
            toolbar.setGravity(Gravity.CENTER_VERTICAL);
            origin = new TextView(getContext());
            origin.setTextAppearance(android.R.style.TextAppearance_Material_Medium);
            origin.setTextDirection(View.TEXT_DIRECTION_LTR);
            origin.setSingleLine(true);
            origin.setEllipsize(TextUtils.TruncateAt.MIDDLE);
            int padding = Math.round(16 * getContext().getResources().getDisplayMetrics().density);
            origin.setPaddingRelative(padding, padding / 2, padding, padding / 2);
            origin.setTooltipText("Show full site origin");
            origin.setOnClickListener(ignored -> setOriginExpanded(origin.getMaxLines() == 1));
            showOrigin(target);
            Button close = new Button(getContext());
            close.setText("Close link");
            close.setOnClickListener(ignored -> dismiss());
            toolbar.addView(origin, new LinearLayout.LayoutParams(0, -2, 1));
            origin.setGravity(Gravity.CENTER_VERTICAL);
            toolbar.addView(close, new LinearLayout.LayoutParams(-2, -2));
            content.addView(toolbar, new LinearLayout.LayoutParams(-1, -2));

            page = new WebView(getContext());
            touchSlop = ViewConfiguration.get(getContext()).getScaledTouchSlop();
            page.setOnTouchListener((view, event) -> {
                observeTouch(event);
                return false;
            });
            failure = new TextView(getContext());
            failure.setTextAppearance(android.R.style.TextAppearance_Material_Medium);
            failure.setGravity(Gravity.CENTER);
            failure.setPadding(padding, padding, padding, padding);
            failure.setVisibility(View.GONE);
            mainFrameUrl = target.toString();

            configure(page.getSettings());
            page.setWebViewClient(new WebViewClient() {
                @Override public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                    Uri next = request.getUrl();
                    if (!request.isForMainFrame()) return !isWeb(next);
                    Press tap = press;
                    cancelPress();
                    if (!isWeb(next)) return true;
                    if (tap != null && tap.released != 0
                            && SystemClock.uptimeMillis() - tap.released <= ViewConfiguration.getDoubleTapTimeout()
                            && request.hasGesture() && !request.isRedirect() && "GET".equals(request.getMethod())
                            && interactive() && fitsIntent(next.toString()) && next.equals(tappedHref(tap))) {
                        Intent intent = needsLegacyResolution() ? tap.prepared : nonBrowserIntent(next);
                        if (intent != null && next.equals(intent.getData()) && launch(intent)) {
                            tap.href = next;
                            tap.prepared = null;
                            lastHandoff = tap;
                            return true;
                        }
                    }
                    mainFrameUrl = next.toString();
                    return false;
                }

                @Override public void onPageStarted(WebView view, String url, Bitmap favicon) {
                    cancelPress();
                    lastHandoff = null;
                    mainFrameUrl = url;
                    failure.setVisibility(View.GONE);
                    page.setVisibility(View.VISIBLE);
                }

                @Override public void onReceivedSslError(WebView view, SslErrorHandler handler, SslError error) {
                    handler.cancel();
                    if (error.getUrl().equals(mainFrameUrl)) {
                        showError(Uri.parse(mainFrameUrl), "Could not verify this site's certificate.");
                    }
                }

                @Override public void onReceivedError(WebView view, WebResourceRequest request, WebResourceError error) {
                    if (request.isForMainFrame() && failure.getVisibility() != View.VISIBLE) {
                        showError(request.getUrl(), "Could not load this page.");
                    }
                }

                @Override public void onPageCommitVisible(WebView view, String url) {
                    if (failure.getVisibility() == View.VISIBLE) return;
                    Uri committed = Uri.parse(url);
                    if (isWeb(committed)) {
                        showOrigin(committed);
                    } else {
                        dismiss();
                    }
                }

                @Override public boolean onRenderProcessGone(WebView view, RenderProcessGoneDetail detail) {
                    dismiss();
                    unavailable();
                    return true;
                }
            });
            content.addView(page, new LinearLayout.LayoutParams(-1, 0, 1));
            content.addView(failure, new LinearLayout.LayoutParams(-1, 0, 1));
            setContentView(content);
        }

        private void showError(Uri url, String message) {
            if (isWeb(url)) showOrigin(url);
            page.setVisibility(View.GONE);
            failure.setText(message);
            failure.setVisibility(View.VISIBLE);
        }

        private void showOrigin(Uri url) {
            setOriginExpanded(false);
            origin.setText(url.getScheme() + "://" + url.getEncodedAuthority());
        }

        private void setOriginExpanded(boolean expanded) {
            origin.setSingleLine(!expanded);
            origin.setMaxLines(expanded ? Integer.MAX_VALUE : 1);
            origin.setEllipsize(expanded ? null : TextUtils.TruncateAt.MIDDLE);
        }

        private boolean interactive() {
            return dialog == this && resumed && isShowing() && content.hasWindowFocus()
                    && currentActivity.getAsBoolean();
        }

        private Uri hitHref() {
            WebView.HitTestResult hit = page.getHitTestResult();
            if (hit == null || hit.getExtra() == null) return null;
            String href;
            if (hit.getType() == WebView.HitTestResult.SRC_ANCHOR_TYPE) {
                href = hit.getExtra();
            } else if (hit.getType() == WebView.HitTestResult.SRC_IMAGE_ANCHOR_TYPE) {
                String src = hit.getExtra();
                Message reply = main.obtainMessage();
                page.requestFocusNodeHref(reply);
                // Chromium fills these inline. An async-only provider cannot authorize handoff.
                // The posted message has no callback and cannot start another navigation.
                if (!src.equals(reply.getData().getString("src"))) return null;
                href = reply.getData().getString("url");
            } else {
                return null;
            }
            if (href == null || !fitsIntent(href)) return null;
            Uri uri = Uri.parse(href);
            return isWeb(uri) ? uri : null;
        }

        private Uri tappedHref(Press tap) {
            Uri href = hitHref();
            if (href == null || !href.equals(tap.before)) return href;
            // The provider exposes a cache with no freshness token. Don't use an unchanged hit
            // from a different touch location. A new press at the last confirmed anchor may repeat.
            return lastHandoff != null && href.equals(lastHandoff.href)
                    && lastHandoff.near(tap.x, tap.y, touchSlop) ? href : null;
        }

        private void observeTouch(MotionEvent event) {
            switch (event.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    cancelPress();
                    press = new Press(event, hitHref());
                    // Chromium requests its new hit after it receives DOWN. Give that request a
                    // turn, but never make WebView wait for the lookup or for PackageManager.
                    if (needsLegacyResolution()) page.postOnAnimation(probeLegacyPress);
                    break;
                case MotionEvent.ACTION_MOVE:
                    if (press != null && !press.near(event.getX(), event.getY(), touchSlop)) cancelPress();
                    break;
                case MotionEvent.ACTION_CANCEL:
                case MotionEvent.ACTION_POINTER_DOWN:
                    cancelPress();
                    break;
                case MotionEvent.ACTION_UP:
                    Press tap = press;
                    if (tap == null || tap.down != event.getDownTime() || !tap.near(event.getX(), event.getY(), touchSlop)
                            || event.getEventTime() - tap.down >= ViewConfiguration.getLongPressTimeout()
                            || !interactive()) {
                        cancelPress();
                        break;
                    }
                    tap.released = event.getEventTime();
                    if (needsLegacyResolution()) prepareLegacyPress();
                    break;
                default:
                    break;
            }
        }

        private void prepareLegacyPress() {
            Press tap = press;
            if (tap == null || !interactive()) return;
            Uri href = tappedHref(tap);
            if (href != null && !href.equals(tap.resolving) && resolveLegacy(href, intent -> {
                if (press == tap && href.equals(tap.resolving) && interactive()) tap.prepared = intent;
            })) {
                tap.resolving = href;
                tap.prepared = null;
            }
        }

        void cancelPress() {
            press = null;
            if (needsLegacyResolution()) page.removeCallbacks(probeLegacyPress);
        }

        @Override public void onWindowFocusChanged(boolean focused) {
            super.onWindowFocusChanged(focused);
            if (!focused) cancelPress();
        }

        @Override protected void onStart() {
            super.onStart();
            getWindow().setLayout(WindowManager.LayoutParams.MATCH_PARENT, WindowManager.LayoutParams.MATCH_PARENT);
            getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE);
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                unregisterBack = Api33.intercept(this);
            }
        }

        @Override protected void onStop() {
            cancelPress();
            if (unregisterBack != null) unregisterBack.run();
            super.onStop();
        }

        @Override @SuppressWarnings("deprecation") public void onBackPressed() {
            if (page.canGoBack()) page.goBack();
            else dismiss();
        }

        void release() {
            content.removeView(page);
            page.destroy();
        }
    }

    private static final class Api33 {
        static Runnable intercept(LinkDialog dialog) {
            OnBackInvokedDispatcher dispatcher = dialog.getOnBackInvokedDispatcher();
            OnBackInvokedCallback back = dialog::onBackPressed;
            dispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, back);
            return () -> dispatcher.unregisterOnBackInvokedCallback(back);
        }
    }

    @SuppressWarnings("deprecation") // The file-origin flags default to false for apps targeting API 16+.
    private static void configure(WebSettings settings) {
        settings.setAllowFileAccess(false);
        settings.setAllowContentAccess(false);
        settings.setAllowFileAccessFromFileURLs(false);
        settings.setAllowUniversalAccessFromFileURLs(false);
        settings.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setGeolocationEnabled(false);
        // Request separate windows but supply no WebChromeClient to create any.
        settings.setSupportMultipleWindows(true);
    }
}
