package dev.bkpr.android;

import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.os.IBinder;
import android.os.Parcel;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import android.util.Log;
import java.io.IOException;
import java.util.UUID;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/**
 * The app's side of one launch of a widget: its isolated process, and the slot it takes.
 *
 * <p>Until {@code START} may have been sent, the process has no script and no pipes. Such a launch
 * can be abandoned at any time, though its process may still come up: that process never hears from
 * this launch, and tells launches apart. After that, it takes its binder's death to free
 * the slot, as nothing else proves that the process is gone. Either way Android must have dropped
 * the binding too, or the next launch could meet it.
 */
final class WidgetProcess implements ServiceConnection, IBinder.DeathRecipient {
    /** How {@link #end} left it: seen dead, never started, or not seen dead yet. */
    static final int DEAD = 0;
    static final int ABANDONED = 1;
    static final int ALIVE = 2;

    private static final String TAG = "BkprWidget";

    /** As many as may run at once; the manifest declares each of them. */
    private static final Class<?>[] SLOTS = {
        WidgetService.Slot0.class, WidgetService.Slot1.class,
        WidgetService.Slot2.class, WidgetService.Slot3.class,
        WidgetService.Slot4.class, WidgetService.Slot5.class,
        WidgetService.Slot6.class, WidgetService.Slot7.class,
    };
    /** Who has each slot. */
    private static final WidgetProcess[] TAKEN = new WidgetProcess[SLOTS.length];
    /** Where to look for a free slot first, so that one is left alone for as long as possible. */
    private static int next;

    private enum State { STARTING, STARTED, ABANDONED, DEAD }

    private final Context context;
    private final String launch = UUID.randomUUID().toString();
    private final CountDownLatch dead = new CountDownLatch(1);
    private int slot = -1;
    private State state = State.STARTING;
    /** The ends of its pipes, until its process has them. */
    private ParcelFileDescriptor input;
    private ParcelFileDescriptor output;
    private IBinder service;
    private boolean bound = true;
    /** Android has dropped the binding. */
    private boolean detached;
    private boolean released;

    private WidgetProcess(Context context, ParcelFileDescriptor input, ParcelFileDescriptor output) {
        this.context = context;
        this.input = input;
        this.output = output;
    }

    /**
     * Start a process that gets these pipe ends once it is up, without waiting for it. Takes both.
     * Null when it can't be started. If it fails later, its ends of the pipes close.
     */
    static WidgetProcess start(Context context, int input, int output) {
        WidgetProcess process = new WidgetProcess(context,
                ParcelFileDescriptor.adoptFd(input), ParcelFileDescriptor.adoptFd(output));
        if (!process.takeSlot()) {
            Log.w(TAG, "no slot is free");
            process.closePipes();
            return null;
        }
        Log.i(TAG, "slot " + process.slot + " starting");
        boolean starting = false;
        try {
            // The launch is the action, as Android would share one binder between binds that only
            // differ in their extras.
            starting = context.bindService(new Intent(context, SLOTS[process.slot])
                    .setAction(process.launch), process, Context.BIND_AUTO_CREATE);
        } catch (SecurityException refused) {
            Log.w(TAG, "slot " + process.slot + " refused", refused);
        }
        if (!starting) {
            process.abandon();
            return null;
        }
        return process;
    }

    private boolean takeSlot() {
        synchronized (TAKEN) {
            for (int i = 0; i < TAKEN.length; i++) {
                int candidate = (next + i) % TAKEN.length;
                if (TAKEN[candidate] == null) {
                    TAKEN[candidate] = this;
                    slot = candidate;
                    next = (candidate + 1) % TAKEN.length;
                    return true;
                }
            }
            return false;
        }
    }

    /** Free the slot, once there is nothing left of this launch that the next one could meet. */
    private void release() {
        State last;
        synchronized (this) {
            last = state;
            boolean over = last == State.ABANDONED || last == State.DEAD;
            if (released || !detached || !over) {
                return;
            }
            released = true;
        }
        Log.i(TAG, "slot " + slot
                + (last == State.DEAD ? " ended" : " abandoned before start"));
        synchronized (TAKEN) {
            TAKEN[slot] = null;
        }
        dead.countDown();
    }

    /**
     * End the process, whatever it does, and wait this long to see it dead. One that wasn't started
     * is abandoned instead, without waiting. Not for the main thread.
     */
    int end(long millis) {
        if (stop()) {
            return ABANDONED;
        }
        try {
            return dead.await(millis, TimeUnit.MILLISECONDS) ? DEAD : ALIVE;
        } catch (InterruptedException interrupted) {
            Thread.currentThread().interrupt();
            return ALIVE;
        }
    }

    /** Abandon it, or ask it to leave if it may have been started. Returns whether it is abandoned. */
    private boolean stop() {
        if (abandon()) {
            return true;
        }
        IBinder running;
        synchronized (this) {
            if (state != State.STARTED) {
                return state == State.ABANDONED;
            }
            running = service;
        }
        // First, or Android would start the service again.
        unbind();
        Parcel data = Parcel.obtain();
        try {
            data.writeString(launch);
            running.transact(WidgetService.LEAVE, data, null, IBinder.FLAG_ONEWAY);
        } catch (RemoteException failed) {
            // It is dead, or unbinding ends it. Its death is reported either way.
        } finally {
            data.recycle();
        }
        return false;
    }

    /**
     * Give up a launch that wasn't started, if this one wasn't. Says nothing about its process.
     * Whatever Android still reports about it is ignored, as its slot may have a new owner.
     */
    private boolean abandon() {
        synchronized (this) {
            if (state != State.STARTING) {
                return false;
            }
            state = State.ABANDONED;
            closePipes();
        }
        unbind();
        return true;
    }

    @Override public void onServiceConnected(ComponentName name, IBinder binder) {
        synchronized (this) {
            if (state != State.STARTING) {
                return;
            }
            try {
                binder.linkToDeath(this, 0);
                service = binder;
                // From here on it may have been started, even if sending that fails.
                state = State.STARTED;
            } catch (RemoteException already) {
                // It died without a script. Abandoned below, outside of the lock.
            }
            if (state == State.STARTED && serve()) {
                return;
            }
        }
        stop();
    }

    /** Hand over the pipes. Called with the lock held. False if it may not have got them. */
    private boolean serve() {
        Parcel data = Parcel.obtain();
        try {
            data.writeString(launch);
            input.writeToParcel(data, 0);
            output.writeToParcel(data, 0);
            // This is the main thread, so don't wait for the library to load.
            service.transact(WidgetService.START, data, null, IBinder.FLAG_ONEWAY);
            Log.i(TAG, "slot " + slot + " connected");
            return true;
        } catch (RemoteException failed) {
            return false;
        } finally {
            data.recycle();
            closePipes();
        }
    }

    /** The process that may have been started is gone. */
    @Override public void binderDied() {
        synchronized (this) {
            if (state != State.STARTED) {
                return;
            }
            state = State.DEAD;
        }
        unbind();
        // Unless another thread is still unbinding, and releases it after that.
        release();
    }

    @Override public void onServiceDisconnected(ComponentName name) {}

    @Override public void onNullBinding(ComponentName name) {
        stop();
    }

    /** Android dropped the binding, which doesn't prove that the process is gone. */
    @Override public void onBindingDied(ComponentName name) {
        stop();
    }

    /** Only the first call does it, and later ones don't wait for that. */
    private void unbind() {
        synchronized (this) {
            if (!bound) {
                return;
            }
            bound = false;
        }
        context.unbindService(this);
        synchronized (this) {
            detached = true;
        }
        release();
    }

    /** What the process already has stays open there. */
    private synchronized void closePipes() {
        for (ParcelFileDescriptor end : new ParcelFileDescriptor[] {input, output}) {
            if (end != null) {
                try {
                    end.close();
                } catch (IOException ignored) {
                    // Nothing was written through this copy.
                }
            }
        }
        input = null;
        output = null;
    }
}
