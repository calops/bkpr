package dev.bkpr.android;

import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.Context;
import android.content.Intent;
import android.graphics.RectF;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.Gravity;
import android.view.View;
import android.view.Window;
import android.widget.FrameLayout;
import android.widget.TextView;
import android.widget.Toast;

/**
 * Android services the native client reaches through its Activity: notification permission,
 * attachments, download folder and clipboard. The owning Activity forwards its lifecycle and
 * results.
 */
final class ActivityBridge {
    private static final int NOTIFICATION_PERMISSION = 31;
    private static final int CHOOSE_DOWNLOAD_FOLDER = 32;

    private final Activity activity;
    private volatile boolean resumed;
    private final java.util.List<Runnable> notificationPermissionCallbacks = new java.util.ArrayList<>();
    private final AttachmentDownloads downloads;
    private final AttachmentPicker attachments;
    /** Over the status bar and the navigation bar, once the app has a page to match. */
    private BarPaper[] bars;
    private TextView fps;
    private Runnable idle;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Object paperLock = new Object();
    private Papers pendingPapers = new Papers();
    private Papers drawingPapers = new Papers();
    private boolean paperPosted;
    private final Runnable drawPaperFrame = this::drawPapers;

    private static final class Papers {
        int status, statusHeight, statusColor, statusInside;
        int navigation, navigationHeight, navigationColor, navigationInside;
        final RectF route = new RectF();
        float radius;
        boolean exact;
    }

    ActivityBridge(Activity activity) {
        this.activity = activity;
        downloads = new AttachmentDownloads(activity, this);
        attachments = new AttachmentPicker(activity, this);
    }

    /** Let the app's own background show behind transparent system bars. */
    static void clearSystemBarScrims(Window window) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.setStatusBarContrastEnforced(false);
            window.setNavigationBarContrastEnforced(false);
        }
    }

    /** Paper over the status bar and the navigation bar, each as {@link BarPaper#show} takes it. */
    private void paperBars(int status, int statusHeight, int statusColor, int statusInside,
            int navigation, int navigationHeight, int navigationColor, int navigationInside,
            float left, float top, float right, float bottom, float radius, boolean exact) {
        // Rune draws in Choreographer's animation callback. Invalidate attached papers before
        // the same traversal; posting would let the SurfaceView visibly get a frame ahead.
        boolean immediate = exact && Looper.myLooper() == main.getLooper() && bars != null;
        boolean queued;
        synchronized (paperLock) {
            pendingPapers.status = status;
            pendingPapers.statusHeight = statusHeight;
            pendingPapers.statusColor = statusColor;
            pendingPapers.statusInside = statusInside;
            pendingPapers.navigation = navigation;
            pendingPapers.navigationHeight = navigationHeight;
            pendingPapers.navigationColor = navigationColor;
            pendingPapers.navigationInside = navigationInside;
            pendingPapers.route.set(left, top, right, bottom);
            pendingPapers.radius = radius;
            pendingPapers.exact = exact;
            queued = paperPosted;
            if (queued && !immediate) {
                return;
            }
            paperPosted = true;
        }
        if (immediate) {
            if (queued) {
                main.removeCallbacks(drawPaperFrame);
            }
            drawPapers();
        } else {
            // The first update can arrive before the Activity has installed its content.
            main.post(drawPaperFrame);
        }
    }

    private void drawPapers() {
        synchronized (paperLock) {
            if (!paperPosted) {
                return;
            }
            Papers spare = drawingPapers;
            drawingPapers = pendingPapers;
            pendingPapers = spare;
            paperPosted = false;
        }
        if (activity.isDestroyed()) {
            return;
        }
        if (bars == null) {
            bars = new BarPaper[] {BarPaper.over(activity, false), BarPaper.over(activity, true)};
        }
        Papers papers = drawingPapers;
        bars[0].show(papers.status, papers.statusHeight, papers.statusColor, papers.statusInside,
                papers.route, papers.radius, papers.exact);
        bars[1].show(papers.navigation, papers.navigationHeight, papers.navigationColor,
                papers.navigationInside, papers.route, papers.radius, papers.exact);
    }

    private boolean previewFpsEnabled() {
        return activity.getSharedPreferences("preview", Context.MODE_PRIVATE).getBoolean("fps", true);
    }

    // Only the experiment's native library calls this. Keep the readout outside Rune's
    // surfaces so changing the number cannot count another frame or keep the app drawing.
    private void previewFps(int rate, boolean save) {
        if (save) {
            activity.getSharedPreferences("preview", Context.MODE_PRIVATE)
                    .edit().putBoolean("fps", rate >= 0).apply();
        }
        if (idle != null) main.removeCallbacks(idle);
        if (rate < 0) {
            if (fps != null) fps.setVisibility(View.GONE);
            return;
        }
        if (fps == null) {
            float density = activity.getResources().getDisplayMetrics().density;
            TextView label = new TextView(activity);
            label.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
            label.setGravity(Gravity.CENTER);
            label.setTextColor(0xffffffff);
            label.setTypeface(Typeface.MONOSPACE, Typeface.BOLD);
            label.setTextSize(android.util.TypedValue.COMPLEX_UNIT_DIP, 11);
            GradientDrawable background = new GradientDrawable();
            background.setColor(0xcc162529);
            background.setCornerRadius(9 * density);
            label.setBackground(background);
            FrameLayout.LayoutParams placement = new FrameLayout.LayoutParams(
                    Math.round(60 * density), Math.round(18 * density), Gravity.TOP | Gravity.RIGHT);
            int gap = Math.round(3 * density);
            label.setOnApplyWindowInsetsListener((view, insets) -> {
                view.setTranslationY(insets.getSystemWindowInsetTop() + gap);
                view.setTranslationX(-insets.getSystemWindowInsetRight() - gap);
                return insets;
            });
            activity.addContentView(label, placement);
            fps = label;
            idle = () -> label.setText("idle");
        }
        fps.setVisibility(View.VISIBLE);
        fps.setText(rate == 0 ? "idle" : rate + " FPS");
        if (rate > 0) main.postDelayed(idle, 650);
    }

    void setResumed(boolean value) {
        resumed = value;
        if (!value && fps != null) {
            main.removeCallbacks(idle);
            idle.run();
        }
    }

    void close() {
        if (idle != null) main.removeCallbacks(idle);
        attachments.close();
        downloads.close();
    }

    private Context context() {
        return activity.getApplicationContext();
    }

    private boolean interactive() {
        return resumed && activity.hasWindowFocus() && !activity.isDestroyed();
    }

    /**
     * Let Android choose what opens a validated web link: an app that handles it, or the browser.
     * The extra asks for a Custom Tab; a browser without them ignores it and opens normally.
     */
    private void openChatWebLink(String url) {
        activity.runOnUiThread(() -> {
            if (!interactive()) return;
            Bundle extras = new Bundle();
            // The key must be present, but a tab needs no session.
            extras.putBinder("android.support.customtabs.extra.SESSION", null);
            // No package and no new task, so that the user's defaults apply and Back returns here.
            Intent view = new Intent(Intent.ACTION_VIEW, Uri.parse(url))
                    .addCategory(Intent.CATEGORY_BROWSABLE).putExtras(extras);
            try {
                activity.startActivity(view);
            } catch (ActivityNotFoundException | SecurityException unavailable) {
                Toast.makeText(activity, "No app can open this link", Toast.LENGTH_SHORT).show();
            }
        });
    }

    void openDistributorListing() {
        activity.runOnUiThread(() -> {
            Uri listing = Uri.parse("https://play.google.com/store/apps/details?id=io.heckel.ntfy");
            try {
                activity.startActivity(new Intent(Intent.ACTION_VIEW, listing));
            } catch (ActivityNotFoundException unavailable) {
                new android.app.AlertDialog.Builder(activity).setTitle("ntfy on Google Play")
                        .setMessage(listing.toString()).setPositiveButton(android.R.string.ok, null).show();
            }
        });
    }

    void requestNotificationPermission(Runnable changed) {
        activity.runOnUiThread(() -> {
            if (!interactive()) {
                changed.run();
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
                    && activity.checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)
                        != android.content.pm.PackageManager.PERMISSION_GRANTED) {
                boolean prompt = notificationPermissionCallbacks.isEmpty();
                notificationPermissionCallbacks.add(changed);
                if (prompt) {
                    try {
                        activity.requestPermissions(new String[]{android.Manifest.permission.POST_NOTIFICATIONS},
                                NOTIFICATION_PERMISSION);
                    } catch (RuntimeException unavailable) {
                        Runnable[] pending = notificationPermissionCallbacks.toArray(new Runnable[0]);
                        notificationPermissionCallbacks.clear();
                        for (Runnable callback : pending) {
                            callback.run();
                        }
                    }
                }
            } else {
                changed.run();
            }
        });
    }

    /** Forward the owning Activity's permission result. */
    void onRequestPermissionsResult(int code) {
        if (code == NOTIFICATION_PERMISSION && !notificationPermissionCallbacks.isEmpty()) {
            Runnable[] pending = notificationPermissionCallbacks.toArray(new Runnable[0]);
            notificationPermissionCallbacks.clear();
            for (Runnable changed : pending) {
                changed.run();
            }
        }
    }

    private boolean exportAttachment(int fd, String name, String mime, long transfer) {
        return downloads.save(fd, name, mime, transfer);
    }

    private void attachmentTransferStarted(long transfer, String name) {
        downloads.started(transfer, name);
    }

    private void attachmentTransferProgress(long transfer, long copied, long total) {
        downloads.progress(transfer, copied, total);
    }

    private void attachmentTransferEnded(long transfer) {
        downloads.ended(transfer);
    }

    private void initializeDownloads(long owner) {
        downloads.initialize(owner);
    }

    private void launchAttachmentPicker(long owner, long request) {
        activity.runOnUiThread(() -> {
            if (!attachmentPickerActive(owner, request)) return;
            if (!interactive()) {
                attachmentPicked(owner, request, "", "", "", "Document picker is not available while backgrounded.");
                return;
            }
            attachments.launch(owner, request);
        });
    }

    private void cancelAttachmentPicker(long owner, long request) {
        activity.runOnUiThread(() -> attachments.retire(owner, request));
    }

    native boolean attachmentPickerActive(long owner, long request);

    /** Deliver one picker result; an empty path without an error is a cancellation. */
    native void attachmentPicked(long owner, long request, String path, String name, String mime, String error);

    private void configureDownloads(boolean useDefault) {
        activity.runOnUiThread(() -> {
            if (!interactive()) {
                return;
            }
            if (useDefault) {
                downloads.reset();
            } else {
                try {
                    activity.startActivityForResult(AttachmentDownloads.folderPicker(), CHOOSE_DOWNLOAD_FOLDER);
                } catch (RuntimeException e) {
                    notice("No folder picker is available.");
                }
            }
        });
    }

    native void downloadFolderChanged(long owner, String label);

    /** Forward the owning Activity's results. Returns whether the request was this bridge's own. */
    boolean onActivityResult(int request, int result, Intent data) {
        if (attachments.onActivityResult(request, result, data)) return true;
        if (request == CHOOSE_DOWNLOAD_FOLDER) {
            if (result == Activity.RESULT_OK && data != null) {
                downloads.choose(data);
            }
            return true;
        }
        return false;
    }

    void notice(String text) {
        activity.runOnUiThread(() -> {
            if (!activity.isDestroyed()) {
                Toast.makeText(activity, text, Toast.LENGTH_SHORT).show();
            }
        });
    }

    private android.content.ClipData clipboardSnapshot() {
        return interactive() ? ClipboardBridge.snapshot(activity) : null;
    }

    private String[] clipboardFormats(android.content.ClipData clip) throws java.nio.charset.CharacterCodingException {
        return ClipboardBridge.formats(clip);
    }

    private byte[] clipboardRepresentation(android.content.ClipData clip, boolean html, int maximum)
            throws java.nio.charset.CharacterCodingException {
        return ClipboardBridge.representation(clip, html, maximum);
    }

    private void clipboardReplace(String plain, String html, String[] formats) {
        if (!interactive()) {
            throw new IllegalStateException("Clipboard is not available while backgrounded.");
        }
        ClipboardBridge.replace(activity, plain, html, formats);
    }
}
