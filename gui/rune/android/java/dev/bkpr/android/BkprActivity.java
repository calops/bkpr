package dev.bkpr.android;

import android.content.Intent;
import android.content.res.Configuration;
import android.os.Bundle;
import dev.rune.RuneActivity;

/** Rune owns the view, input and Back; the shared bridge serves the app's Android features. */
public final class BkprActivity extends RuneActivity {
    private ActivityBridge bridge;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        if (bridge != null) {
            ActivityBridge.clearSystemBarScrims(getWindow());
        }
    }

    /** Attach shared services before Rune initializes, unless this is a duplicate launcher entry. */
    @Override protected boolean prepareRuneView(Bundle state) {
        // An installer-opened task can have a different base intent. With a picker on top,
        // singleTop cannot reuse its root. Finish only the added launcher entry, not the picker.
        Intent launch = getIntent();
        int launcherFlags = Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED;
        if (state == null && getLastNonConfigurationInstance() == null && !isTaskRoot()
                && Intent.ACTION_MAIN.equals(launch.getAction())
                && launch.hasCategory(Intent.CATEGORY_LAUNCHER)
                && (launch.getFlags() & (launcherFlags | Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY)) == launcherFlags) {
            return false;
        }
        bridge = new ActivityBridge(this);
        System.loadLibrary(nativeLibraryName());
        attach(bridge, hasHardwareKeyboard(getResources().getConfiguration()));
        openNotification(launch);
        return true;
    }

    @Override protected void onNewIntent(Intent intent) {
        if (bridge != null) openNotification(intent);
        super.onNewIntent(intent);
    }

    private static void openNotification(Intent intent) {
        String destination = PushBridge.takeTap(intent.getData());
        if (destination != null) notificationTapped(destination);
    }

    private static native void notificationTapped(String destination);

    /** Hand this Activity's services to the app, including one that outlived its last Activity. */
    private static native void attach(ActivityBridge bridge, boolean hardwareKeyboard);

    private static native void hardwareKeyboardChanged(ActivityBridge bridge, boolean present);

    private static boolean hasHardwareKeyboard(Configuration configuration) {
        return configuration.keyboard == Configuration.KEYBOARD_QWERTY
            && configuration.keyboardHidden == Configuration.KEYBOARDHIDDEN_NO;
    }

    @Override public void onConfigurationChanged(Configuration configuration) {
        super.onConfigurationChanged(configuration);
        if (bridge != null) {
            hardwareKeyboardChanged(bridge, hasHardwareKeyboard(configuration));
        }
    }

    @Override protected void onResume() {
        super.onResume();
        if (bridge != null) {
            bridge.setResumed(true);
        }
    }

    @Override protected void onPause() {
        if (bridge != null) {
            bridge.setResumed(false);
        }
        super.onPause();
    }

    @Override protected void onDestroy() {
        if (bridge != null) {
            bridge.close();
        }
        super.onDestroy();
    }

    @Override public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(code, permissions, results);
        if (bridge != null) {
            bridge.onRequestPermissionsResult(code);
        }
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        if (bridge == null || !bridge.onActivityResult(request, result, data)) {
            super.onActivityResult(request, result, data);
        }
    }
}
