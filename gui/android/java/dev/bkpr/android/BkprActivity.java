package dev.bkpr.android;

import android.app.NativeActivity;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract;
import android.view.View;
import android.view.WindowInsets;
import android.widget.FrameLayout;
import android.window.BackEvent;
import android.window.OnBackAnimationCallback;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;
import android.widget.Toast;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;

/** Android owns gesture recognition, IME Back and Back at the root. */
public final class BkprActivity extends NativeActivity {
    private static final int STARTED = 0;
    private static final int PROGRESSED = 1;
    private static final int CANCELLED = 2;
    private static final int INVOKED = 3;
    private static final int NOTIFICATION_PERMISSION = 31;
    private static final int EXPORT_ATTACHMENT = 32;

    private BackRegistration back;
    private boolean resumed;
    private Runnable notificationPermissionChanged;
    private ParcelFileDescriptor pendingExport;
    private boolean writingExport;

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
                if (notificationPermissionChanged == null) {
                    notificationPermissionChanged = changed;
                    requestPermissions(new String[]{android.Manifest.permission.POST_NOTIFICATIONS},
                            NOTIFICATION_PERMISSION);
                }
            } else {
                changed.run();
            }
        });
    }

    @Override public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(code, permissions, results);
        if (code == NOTIFICATION_PERMISSION && notificationPermissionChanged != null) {
            Runnable changed = notificationPermissionChanged;
            notificationPermissionChanged = null;
            changed.run();
        }
    }

    private boolean exportAttachment(int fd, String name, String mime) {
        final ParcelFileDescriptor source;
        try {
            source = ParcelFileDescriptor.fromFd(fd);
        } catch (IOException e) {
            return false;
        }
        runOnUiThread(() -> {
            if (!resumed || !hasWindowFocus() || isDestroyed() || pendingExport != null || writingExport) {
                closeExport(source);
                notice("The attachment could not be saved.");
                return;
            }
            Intent picker = new Intent(Intent.ACTION_CREATE_DOCUMENT)
                    .addCategory(Intent.CATEGORY_OPENABLE)
                    .setType(mime)
                    .putExtra(Intent.EXTRA_TITLE, name);
            pendingExport = source;
            try {
                startActivityForResult(picker, EXPORT_ATTACHMENT);
            } catch (RuntimeException e) {
                pendingExport = null;
                closeExport(source);
                notice("No file picker is available.");
            }
        });
        return true;
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request != EXPORT_ATTACHMENT || pendingExport == null) {
            return;
        }
        ParcelFileDescriptor source = pendingExport;
        pendingExport = null;
        Uri destination = result == RESULT_OK && data != null ? data.getData() : null;
        if (destination == null) {
            closeExport(source);
            return;
        }
        if (!"content".equals(destination.getScheme())) {
            closeExport(source);
            notice("The file picker returned an unsupported location.");
            return;
        }
        writingExport = true;
        new Thread(() -> writeExport(source, destination), "bkpr-attachment-export").start();
    }

    private void writeExport(ParcelFileDescriptor source, Uri destination) {
        boolean saved = true;
        try (InputStream input = new ParcelFileDescriptor.AutoCloseInputStream(source);
                OutputStream output = getContentResolver().openOutputStream(destination, "w")) {
            if (output == null) {
                throw new IOException("No document stream");
            }
            byte[] slab = new byte[65536];
            int count;
            while ((count = input.read(slab)) != -1) {
                output.write(slab, 0, count);
            }
        } catch (IOException | RuntimeException e) {
            saved = false;
            // ACTION_CREATE_DOCUMENT creates a new entry rather than replacing an old one.
            try {
                DocumentsContract.deleteDocument(getContentResolver(), destination);
            } catch (IOException | RuntimeException ignored) {
            }
        } finally {
            String result = saved ? "Attachment saved." : "Could not save the attachment.";
            runOnUiThread(() -> {
                writingExport = false;
                notice(result);
            });
        }
    }

    private static void closeExport(ParcelFileDescriptor source) {
        try {
            source.close();
        } catch (IOException ignored) {
        }
    }

    private void notice(String text) {
        runOnUiThread(() -> Toast.makeText(this, text, Toast.LENGTH_SHORT).show());
    }

    @Override protected void onDestroy() {
        if (pendingExport != null) {
            closeExport(pendingExport);
            pendingExport = null;
        }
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
}
