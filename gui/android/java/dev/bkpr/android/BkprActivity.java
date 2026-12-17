package dev.bkpr.android;

import android.app.NativeActivity;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.view.View;
import android.view.WindowInsets;
import android.widget.FrameLayout;
import android.window.BackEvent;
import android.window.OnBackAnimationCallback;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;
import android.widget.Toast;

/** Android owns gesture recognition, IME Back and Back at the root. */
public final class BkprActivity extends NativeActivity {
    private static final int STARTED = 0;
    private static final int PROGRESSED = 1;
    private static final int CANCELLED = 2;
    private static final int INVOKED = 3;
    private static final int NOTIFICATION_PERMISSION = 31;
    private static final int CHOOSE_DOWNLOAD_FOLDER = 32;

    private BackRegistration back;
    private boolean resumed;
    private final java.util.List<Runnable> notificationPermissionCallbacks = new java.util.ArrayList<>();
    private final AttachmentDownloads downloads = new AttachmentDownloads(this);
    private final AttachmentPicker attachments = new AttachmentPicker(this);

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        android.view.Window window = getWindow();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false);
        } else {
            window.getDecorView().setSystemUiVisibility(window.getDecorView().getSystemUiVisibility()
                    | View.SYSTEM_UI_FLAG_LAYOUT_STABLE | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION);
        }
        window.setStatusBarColor(android.graphics.Color.TRANSPARENT);
        window.setNavigationBarColor(android.graphics.Color.TRANSPARENT);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.setStatusBarContrastEnforced(false);
            window.setNavigationBarContrastEnforced(false);
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            back = new BackRegistration(this);
        }
    }

    @Override protected void onResume() {
        super.onResume();
        resumed = true;
        refreshBack();
    }

    @Override protected void onPause() {
        resumed = false;
        refreshBack();
        super.onPause();
    }

    @Override public void onWindowFocusChanged(boolean focused) {
        super.onWindowFocusChanged(focused);
        refreshBack();
    }

    private void refreshBack() {
        if (back != null) {
            back.update();
        }
    }

    // Called on the Slint thread; only the Android UI thread may change registration.
    private void setBackRoute(long owner, boolean enabled) {
        runOnUiThread(() -> {
            if (back != null && !isDestroyed()) {
                back.owner = owner;
                back.enabled = enabled;
                back.update();
            }
        });
    }

    void requestNotificationPermission(Runnable changed) {
        runOnUiThread(() -> {
            if (!resumed || !hasWindowFocus() || isDestroyed()) {
                changed.run();
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
                    && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)
                        != android.content.pm.PackageManager.PERMISSION_GRANTED) {
                boolean prompt = notificationPermissionCallbacks.isEmpty();
                notificationPermissionCallbacks.add(changed);
                if (prompt) {
                    try {
                        requestPermissions(new String[]{android.Manifest.permission.POST_NOTIFICATIONS},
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

    @Override public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(code, permissions, results);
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
        runOnUiThread(() -> {
            if (!resumed || !hasWindowFocus() || isDestroyed()) {
                attachmentPicked(owner, request, "", "", "", "Document picker is not available while backgrounded.");
                return;
            }
            attachments.launch(owner, request);
        });
    }

    native void attachmentPicked(long owner, long request, String path, String name, String mime, String error);

    private void openExternalLink(String url) {
        runOnUiThread(() -> {
            String target = ExternalLinkPolicy.externalLink(url);
            if (target == null) {
                notice("Unsupported link.");
                return;
            }
            if (!resumed || !hasWindowFocus() || isDestroyed()) {
                notice("Links can only be opened while Bkpr is active.");
                return;
            }
            Intent open = new Intent(Intent.ACTION_VIEW, Uri.parse(target))
                    .addCategory(Intent.CATEGORY_BROWSABLE);
            try {
                startActivity(open);
            } catch (android.content.ActivityNotFoundException unavailable) {
                notice("No browser can open this link.");
            } catch (RuntimeException unavailable) {
                notice("Could not open this link.");
            }
        });
    }

    private void configureDownloads(boolean useDefault) {
        runOnUiThread(() -> {
            if (!resumed || !hasWindowFocus() || isDestroyed()) {
                return;
            }
            if (useDefault) {
                downloads.reset();
            } else {
                try {
                    startActivityForResult(AttachmentDownloads.folderPicker(), CHOOSE_DOWNLOAD_FOLDER);
                } catch (RuntimeException e) {
                    notice("No folder picker is available.");
                }
            }
        });
    }

    native void downloadFolderChanged(long owner, String label);

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request == AttachmentPicker.REQUEST_CODE) {
            if (result == RESULT_OK && data != null) {
                attachments.choose(data);
            } else {
                attachments.cancel();
            }
        } else if (request == CHOOSE_DOWNLOAD_FOLDER && result == RESULT_OK && data != null) {
            downloads.choose(data);
        }
    }

    void notice(String text) {
        runOnUiThread(() -> {
            if (!isDestroyed()) {
                Toast.makeText(this, text, Toast.LENGTH_SHORT).show();
            }
        });
    }

    @Override protected void onDestroy() {
        attachments.close();
        downloads.close();
        super.onDestroy();
    }

    private static native void dispatchBack(long owner, int phase, int edge, float progress,
            boolean fromTouch);

    // Keep references to post-32 Android APIs out of the NativeActivity's legacy path.
    private static final class BackRegistration {
        private final BkprActivity activity;
        private final OnBackInvokedDispatcher dispatcher;
        private long owner;
        private boolean enabled;
        private boolean imeVisible;
        private Entry current;

        BackRegistration(BkprActivity activity) {
            this.activity = activity;
            dispatcher = activity.getOnBackInvokedDispatcher();
            View insetsObserver = new View(activity);
            // Slint already observes the decor insets. Observe on a child without replacing
            // its listener or consuming the IME's insets.
            insetsObserver.setOnApplyWindowInsetsListener((view, insets) -> {
                imeVisible = insets.isVisible(WindowInsets.Type.ime());
                update();
                return insets;
            });
            activity.addContentView(insetsObserver, new FrameLayout.LayoutParams(0, 0));
        }

        void update() {
            boolean shouldRegister = enabled && activity.resumed && activity.hasWindowFocus()
                    && !imeVisible;
            if (current != null && (!shouldRegister || current.owner != owner)) {
                Entry retiring = current;
                current = null;
                dispatcher.unregisterOnBackInvokedCallback(retiring);
                retiring.cancel();
            }
            if (shouldRegister && current == null) {
                current = Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE
                        ? new AnimatedEntry(this) : new Entry(this);
                dispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                        current);
            }
        }
    }

    private static class Entry implements OnBackInvokedCallback {
        final BackRegistration registration;
        final long owner;
        boolean started;

        Entry(BackRegistration registration) {
            this.registration = registration;
            owner = registration.owner;
        }

        @Override public void onBackInvoked() {
            if (registration.current == this) {
                started = false;
                dispatchBack(owner, INVOKED, 0, 0, false);
            }
        }

        void cancel() {
            if (started) {
                started = false;
                dispatchBack(owner, CANCELLED, 0, 0, false);
            }
        }
    }

    private static final class AnimatedEntry extends Entry implements OnBackAnimationCallback {
        AnimatedEntry(BackRegistration registration) {
            super(registration);
        }

        @Override public void onBackStarted(BackEvent event) {
            if (registration.current == this) {
                started = true;
                float x = event.getTouchX();
                float y = event.getTouchY();
                // Button dispatch can report the origin rather than NaN on Android 15.
                boolean fromTouch = Float.isFinite(x) && Float.isFinite(y) && (x != 0 || y != 0);
                dispatchBack(owner, STARTED, event.getSwipeEdge() == BackEvent.EDGE_RIGHT ? 1 : 0,
                        0, fromTouch);
            }
        }

        @Override public void onBackProgressed(BackEvent event) {
            if (started && registration.current == this) {
                dispatchBack(owner, PROGRESSED, 0, event.getProgress(), false);
            }
        }

        @Override public void onBackCancelled() {
            cancel();
        }
    }

    public android.content.ClipData clipboardSnapshot() {
        return ClipboardBridge.snapshot(this);
    }

    public String[] clipboardFormats(android.content.ClipData clip) throws java.nio.charset.CharacterCodingException {
        return ClipboardBridge.formats(clip);
    }

    public byte[] clipboardRepresentation(android.content.ClipData clip, boolean html, int maximum)
            throws java.nio.charset.CharacterCodingException {
        return ClipboardBridge.representation(clip, html, maximum);
    }

    public void clipboardReplace(String plain, String html, String[] formats) {
        ClipboardBridge.replace(this, plain, html, formats);
    }
}
