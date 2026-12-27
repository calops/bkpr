package dev.bkpr.android;

/** Functions of the widget host library. Only a widget's own process may load it. */
final class WidgetNative {
    static {
        System.loadLibrary("bkpr_widget_host");
    }

    private WidgetNative() {}

    /**
     * Lock this process in for good, then answer requests until {@code input} ends. Takes both
     * descriptors. Call it once in a process.
     */
    static native int serve(int input, int output);

    /** End this process at once, from any thread, also when it is locked in or a script is stuck. */
    static native void leave();
}
