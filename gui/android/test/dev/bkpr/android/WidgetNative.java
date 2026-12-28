package dev.bkpr.android;

import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/** Stands in for the host library: records what is served, and leaves by throwing. */
final class WidgetNative {
    static final class Left extends Error {}

    /** The inputs of the widgets that ran. */
    static final Set<Integer> SERVED = ConcurrentHashMap.newKeySet();

    static int serve(int input, int output) {
        SERVED.add(input);
        return 0;
    }

    static void leave() {
        throw new Left();
    }
}
