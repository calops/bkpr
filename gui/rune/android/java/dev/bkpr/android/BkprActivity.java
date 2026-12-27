package dev.bkpr.android;

import android.content.Intent;
import android.content.res.Configuration;
import android.os.Bundle;
import dev.rune.RuneActivity;

/** Rune owns the view, input and Back; the shared bridge serves the app's Android features. */
public final class BkprActivity extends RuneActivity {
    private final ActivityBridge bridge = new ActivityBridge(this);

    @Override protected void onCreate(Bundle state) {
        // The app starts with its view, so the services it uses must be attached before.
        System.loadLibrary(nativeLibraryName());
        attach(bridge, hasHardwareKeyboard(getResources().getConfiguration()));
        super.onCreate(state);
        ActivityBridge.clearSystemBarScrims(getWindow());
    }

    /** Hand this Activity's services to the app, including one that outlived its last Activity. */
    private static native void attach(ActivityBridge bridge, boolean hardwareKeyboard);

    private static native void hardwareKeyboardChanged(ActivityBridge bridge, boolean present);

    private static boolean hasHardwareKeyboard(Configuration configuration) {
        return configuration.keyboard == Configuration.KEYBOARD_QWERTY
            && configuration.keyboardHidden == Configuration.KEYBOARDHIDDEN_NO;
    }

    @Override public void onConfigurationChanged(Configuration configuration) {
        super.onConfigurationChanged(configuration);
        hardwareKeyboardChanged(bridge, hasHardwareKeyboard(configuration));
    }

    @Override protected void onResume() {
        super.onResume();
        bridge.setResumed(true);
    }

    @Override protected void onPause() {
        bridge.setResumed(false);
        super.onPause();
    }

    @Override protected void onDestroy() {
        bridge.close();
        super.onDestroy();
    }

    @Override public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(code, permissions, results);
        bridge.onRequestPermissionsResult(code);
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        if (!bridge.onActivityResult(request, result, data)) {
            super.onActivityResult(request, result, data);
        }
    }
}
