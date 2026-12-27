package dev.bkpr.android;

import android.app.Service;
import android.content.Intent;
import android.os.Binder;
import android.os.IBinder;
import android.os.Parcel;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;

/**
 * Runs one chat widget in an isolated process of its own, which ends with it.
 *
 * <p>Android gives each declared slot a process and a user ID without any of the app's rights. This
 * works on every version the app supports; {@code bindIsolatedService} would need Android 10.
 */
public abstract class WidgetService extends Service {
    /**
     * Run a widget. Followed by the launch it is for, and the descriptors of its input and its
     * output. Refused, which closes both, unless it is the first in this process.
     */
    static final int START = IBinder.FIRST_CALL_TRANSACTION;
    /** End the process, if it runs the launch that follows. */
    static final int LEAVE = START + 1;

    /** Layout and script code need more than a thread usually gets. */
    private static final long STACK_BYTES = 8 << 20;

    public static final class Slot0 extends WidgetService {}

    public static final class Slot1 extends WidgetService {}

    public static final class Slot2 extends WidgetService {}

    public static final class Slot3 extends WidgetService {}

    public static final class Slot4 extends WidgetService {}

    public static final class Slot5 extends WidgetService {}

    public static final class Slot6 extends WidgetService {}

    public static final class Slot7 extends WidgetService {}

    /** What this process runs. Set once, as it never runs a second script. */
    static Launch running;

    /** What one bind can reach. Its Intent's action names the launch. */
    static final class Launch extends Binder {
        private final WidgetService service;
        private final String name;

        private Launch(WidgetService service, String name) {
            this.service = service;
            this.name = name;
        }

        @Override protected boolean onTransact(int code, Parcel data, Parcel reply, int flags)
                throws RemoteException {
            if (code != START && code != LEAVE) {
                return super.onTransact(code, data, reply, flags);
            }
            boolean mine = name != null && name.equals(data.readString());
            synchronized (WidgetService.class) {
                if (code == LEAVE) {
                    if (mine && running == this) {
                        WidgetNative.leave();
                    }
                    return true;
                }
                if (!mine || running != null) {
                    // Leave another launch alone. Android closes descriptors that nobody takes.
                    return true;
                }
                running = this;
            }
            int input = ParcelFileDescriptor.CREATOR.createFromParcel(data).detachFd();
            int output = ParcelFileDescriptor.CREATOR.createFromParcel(data).detachFd();
            new Thread(null, () -> {
                WidgetNative.serve(input, output);
                WidgetNative.leave();
            }, "widget", STACK_BYTES).start();
            return true;
        }
    }

    @Override public IBinder onBind(Intent intent) {
        return new Launch(this, intent.getAction());
    }

    /** Also comes when the app dies, as that drops its binding. */
    @Override public void onDestroy() {
        synchronized (WidgetService.class) {
            if (running == null || running.service == this) {
                WidgetNative.leave();
            }
        }
    }
}
