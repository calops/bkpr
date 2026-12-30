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
import android.text.TextUtils;
import android.util.AndroidRuntimeException;
import android.view.Gravity;
import android.view.View;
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
import java.util.function.Consumer;

/** An Activity-owned web surface, separate from Rune's navigation and its attachment flows. */
final class ChatWebLink {
    private final Activity activity;
    private final Consumer<Boolean> visibility;
    private LinkDialog dialog;

    ChatWebLink(Activity activity, Consumer<Boolean> visibility) {
        this.activity = activity;
        this.visibility = visibility;
    }

    void open(String url) {
        if (dialog != null) return;
        Uri target = Uri.parse(url);
        if (!isWeb(target)) {
            unavailable();
            return;
        }
        if (handOff(target)) return;

        LinkDialog next;
        try {
            next = new LinkDialog(target);
        } catch (AndroidRuntimeException providerUnavailable) {
            unavailable();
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
        next.page.loadUrl(url);
    }

    void close() {
        if (dialog != null) dialog.dismiss();
    }

    void setResumed(boolean resumed) {
        if (dialog == null || !dialog.isShowing()) return;
        if (resumed) dialog.page.onResume();
        else dialog.page.onPause();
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

    private boolean handOff(Uri uri) {
        Intent intent = view(uri);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            // Do not turn an ambiguous match into a chooser that also offers browsers.
            intent.addFlags(Intent.FLAG_ACTIVITY_REQUIRE_NON_BROWSER | Intent.FLAG_ACTIVITY_REQUIRE_DEFAULT);
        } else {
            PackageManager packages = activity.getPackageManager();
            int flags = PackageManager.MATCH_DEFAULT_ONLY;
            ResolveInfo resolved = packages.resolveActivity(intent, flags);
            if (resolved == null || resolved.activityInfo == null || !resolved.activityInfo.exported) return false;
            String owner = resolved.activityInfo.packageName;
            if (owner.equals(activity.getPackageName())) return false;
            // Accept only Android's concrete default, never its resolver or a general web handler.
            boolean concrete = false;
            for (ResolveInfo candidate : packages.queryIntentActivities(intent, flags)) {
                if (candidate.activityInfo.packageName.equals(owner)
                        && candidate.activityInfo.name.equals(resolved.activityInfo.name)) {
                    concrete = true;
                    break;
                }
            }
            if (!concrete) return false;
            Intent generic = view(Uri.parse(uri.getScheme() + "://bkpr-browser-probe.invalid/"));
            for (ResolveInfo handler : packages.queryIntentActivities(generic, flags)) {
                if (handler.activityInfo.packageName.equals(owner)) return false;
            }
            intent.setClassName(owner, resolved.activityInfo.name);
        }
        try {
            activity.startActivity(intent);
            return true;
        } catch (ActivityNotFoundException | SecurityException unavailable) {
            return false;
        }
    }

    private final class LinkDialog extends Dialog {
        private final LinearLayout content;
        private final WebView page;
        private final TextView origin;
        private final TextView failure;
        private String mainFrameUrl;
        private Runnable unregisterBack;

        LinkDialog(Uri target) {
            super(ChatWebLink.this.activity, android.R.style.Theme_DeviceDefault_NoActionBar);
            content = new LinearLayout(getContext());
            content.setOrientation(LinearLayout.VERTICAL);
            LinearLayout toolbar = new LinearLayout(getContext());
            origin = new TextView(getContext());
            origin.setTextAppearance(android.R.style.TextAppearance_Material_Medium);
            origin.setTextDirection(View.TEXT_DIRECTION_LTR);
            origin.setSingleLine(true);
            origin.setEllipsize(TextUtils.TruncateAt.MIDDLE);
            int padding = Math.round(16 * getContext().getResources().getDisplayMetrics().density);
            origin.setPaddingRelative(padding, 0, padding, 0);
            showOrigin(target);
            Button close = new Button(getContext());
            close.setText("Close link");
            close.setOnClickListener(ignored -> dismiss());
            toolbar.addView(origin, new LinearLayout.LayoutParams(0, -1, 1));
            origin.setGravity(Gravity.CENTER_VERTICAL);
            toolbar.addView(close, new LinearLayout.LayoutParams(-2, -2));
            content.addView(toolbar, new LinearLayout.LayoutParams(-1, -2));

            page = new WebView(getContext());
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
                    if (!isWeb(next)) return true;
                    if (!request.isForMainFrame()) return false;
                    if (request.hasGesture() && !request.isRedirect()
                            && "GET".equals(request.getMethod()) && isShowing() && content.hasWindowFocus()
                            && tappedLink(view, next) && handOff(next)) return true;
                    mainFrameUrl = next.toString();
                    return false;
                }

                @Override public void onPageStarted(WebView view, String url, Bitmap favicon) {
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
            origin.setText(url.getScheme() + "://" + url.getEncodedAuthority());
        }

        private boolean tappedLink(WebView web, Uri destination) {
            // A script may navigate during a click. Only let the actual anchor escape the view.
            WebView.HitTestResult hit = web.getHitTestResult();
            if (hit == null || hit.getExtra() == null) return false;
            return (hit.getType() == WebView.HitTestResult.SRC_ANCHOR_TYPE
                    || hit.getType() == WebView.HitTestResult.SRC_IMAGE_ANCHOR_TYPE)
                    && Uri.parse(hit.getExtra()).equals(destination);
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

    @SuppressWarnings("deprecation") // The API 26 floor predates secure defaults for these flags.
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
