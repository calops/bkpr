package dev.bkpr.android;

import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.os.IBinder;
import android.os.Parcel;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.CyclicBarrier;

/** JVM tests of a widget's launch, with Android's callbacks delivered in a chosen order. */
public final class WidgetProcessTest {
    /** Accepts binds and says nothing more by itself. */
    private static final class Android extends Context {
        final List<Intent> intents = new ArrayList<>();
        final Set<ServiceConnection> bound = new HashSet<>();
        boolean refuse;
        /** Runs on another thread while the next unbind hasn't returned yet. */
        Runnable duringUnbind;

        @Override public boolean bindService(Intent intent, ServiceConnection connection, int flags) {
            intents.add(intent);
            bound.add(connection);
            return !refuse;
        }

        @Override public void unbindService(ServiceConnection connection) {
            if (duringUnbind != null) {
                Thread other = new Thread(duringUnbind);
                duringUnbind = null;
                other.start();
                try {
                    other.join(10_000);
                } catch (InterruptedException impossible) {
                    throw new IllegalStateException(impossible);
                }
                expect(!other.isAlive(), "nothing waits for an unbind");
            }
            expect(bound.remove(connection), "only a live connection is unbound");
        }

        Intent last() {
            return intents.get(intents.size() - 1);
        }
    }

    /** A process of a slot, with the real service in it. */
    private static final class Remote {
        private final WidgetService service;
        private final List<IBinder.DeathRecipient> recipients = new ArrayList<>();
        private WidgetService.Launch running;
        boolean unreachable;
        boolean left;

        Remote(Intent intent) {
            try {
                service = (WidgetService) intent.target.newInstance();
            } catch (ReflectiveOperationException impossible) {
                throw new IllegalStateException(impossible);
            }
        }

        Link bind(Intent intent) {
            return new Link(this, service.onBind(intent));
        }

        /** Do something in this process, which has its own static fields. */
        void inside(Runnable action) {
            synchronized (WidgetService.class) {
                WidgetService.running = running;
                try {
                    action.run();
                } catch (WidgetNative.Left leaves) {
                    left = true;
                } finally {
                    running = WidgetService.running;
                    WidgetService.running = null;
                }
            }
        }

        void die() {
            left = true;
            unreachable = true;
            for (IBinder.DeathRecipient recipient : recipients) {
                recipient.binderDied();
            }
        }
    }

    /** What one bind got from a process. */
    private static final class Link implements IBinder {
        final Remote remote;
        final List<Integer> codes = new ArrayList<>();
        private final IBinder binder;

        Link(Remote remote, IBinder binder) {
            this.remote = remote;
            this.binder = binder;
        }

        @Override public boolean transact(int code, Parcel data, Parcel reply, int flags)
                throws RemoteException {
            if (remote.unreachable) {
                throw new RemoteException();
            }
            remote.inside(() -> {
                codes.add(code);
                try {
                    binder.transact(code, data, reply, flags);
                } catch (RemoteException impossible) {
                    throw new IllegalStateException(impossible);
                }
            });
            return true;
        }

        @Override public void linkToDeath(DeathRecipient recipient, int flags)
                throws RemoteException {
            if (remote.left) {
                throw new RemoteException();
            }
            remote.recipients.add(recipient);
        }
    }

    /** What Android would connect the newest bind to: a new process. */
    private static Link up(Android android) {
        return new Remote(android.last()).bind(android.last());
    }

    private static final List<Integer> START = Arrays.asList(WidgetService.START);
    private static final List<Integer> START_LEAVE =
            Arrays.asList(WidgetService.START, WidgetService.LEAVE);
    private static final int SLOTS = 8;
    /** The input of the newest widget; its output is the next number. */
    private static int pipe;

    private static void expect(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    private static WidgetProcess run(Android android) {
        pipe += 2;
        return WidgetProcess.start(android, pipe, pipe + 1);
    }

    private static boolean pipesClosed(int input) {
        return ParcelFileDescriptor.CLOSED.contains(input)
                && ParcelFileDescriptor.CLOSED.contains(input + 1);
    }

    private static void expectServed(int input) throws InterruptedException {
        for (int i = 0; i < 500 && !WidgetNative.SERVED.contains(input); i++) {
            Thread.sleep(10);
        }
        expect(WidgetNative.SERVED.contains(input), "a script runs");
    }

    /** How many more widgets could start now. */
    private static int free() {
        Android android = new Android();
        List<WidgetProcess> started = new ArrayList<>();
        for (WidgetProcess process = run(android); process != null; process = run(android)) {
            started.add(process);
        }
        for (WidgetProcess process : started) {
            expect(process.end(0) == WidgetProcess.ABANDONED, "a silent launch is abandoned");
        }
        return started.size();
    }

    private static void runsAndEnds() throws InterruptedException {
        Android android = new Android();
        WidgetProcess process = run(android);
        int input = pipe;
        Link link = up(android);
        process.onServiceConnected(null, link);
        expect(link.codes.equals(START) && !link.remote.left, "a widget starts");
        expectServed(input);
        expect(pipesClosed(input), "the app keeps no pipe ends");
        expect(process.end(0) == WidgetProcess.ALIVE, "a process that was asked to leave isn't dead");
        expect(link.codes.equals(START_LEAVE), "it is asked to leave once");
        expect(android.bound.isEmpty(), "nothing would start it again");
        expect(free() == SLOTS - 1, "a slot is taken while its process lives");
        link.remote.die();
        expect(process.end(0) == WidgetProcess.DEAD, "it is seen dead");
        expect(free() == SLOTS, "a slot is free after its process died");
    }

    private static void stopsBeforeItIsUp() throws InterruptedException {
        Android android = new Android();
        WidgetProcess process = run(android);
        int input = pipe;
        Link late = up(android);
        expect(process.end(10_000) == WidgetProcess.ABANDONED, "a launch is abandoned, not dead");
        expect(pipesClosed(input) && android.bound.isEmpty(), "it lets go of everything");
        WidgetProcess next = run(android);
        int running = pipe;
        expect(android.intents.get(0).target != android.last().target,
                "the next widget uses another slot if it can");
        Link other = up(android);
        next.onServiceConnected(null, other);
        process.onServiceConnected(null, late);
        process.onServiceConnected(null, other);
        process.onBindingDied(null);
        process.binderDied();
        expect(late.codes.isEmpty(), "a late process gets nothing");
        expect(other.codes.equals(START) && !other.remote.left,
                "late callbacks leave the next widget alone");
        expectServed(running);
        expect(!WidgetNative.SERVED.contains(input), "the stopped script never runs");
        expect(free() == SLOTS - 1, "late callbacks free no slot");
        other.remote.die();
        expect(free() == SLOTS, "every slot is free again");
    }

    private static void survivesSilence() {
        Android android = new Android();
        for (int i = 0; i < 3 * SLOTS; i++) {
            expect(run(android).end(10_000) == WidgetProcess.ABANDONED, "a silent launch ends");
        }
        WidgetProcess process = run(android);
        Link link = up(android);
        process.onServiceConnected(null, link);
        expect(link.codes.equals(START), "a widget starts after many silent launches");
        link.remote.die();
    }

    /** Android may hand the process of an abandoned launch to the next one. */
    private static void tellsLaunchesApart() throws Exception {
        Android android = new Android();
        WidgetProcess first = run(android);
        int abandoned = pipe;
        Link old = up(android);
        first.end(0);
        for (int i = 1; i < SLOTS; i++) {
            run(android).end(0);
        }
        WidgetProcess next = run(android);
        int input = pipe;
        expect(android.intents.get(0).target == android.last().target, "in the same slot");
        Link link = old.remote.bind(android.last());
        next.onServiceConnected(null, link);
        expect(link.codes.equals(START) && !link.remote.left, "an unused process can run the next");
        expectServed(input);
        first.onServiceConnected(null, old);
        first.onServiceConnected(null, link);
        first.onBindingDied(null);
        first.binderDied();
        expect(old.codes.isEmpty(), "the abandoned launch sends nothing");
        // Not even if it did.
        for (int code : START_LEAVE) {
            old.transact(code, command(android.intents.get(0), abandoned), null, 0);
            old.transact(code, command(android.last(), abandoned), null, 0);
            link.transact(code, command(android.intents.get(0), abandoned), null, 0);
        }
        expect(!link.remote.left, "another launch can't end it");
        expect(!WidgetNative.SERVED.contains(abandoned), "or run anything in it");
        next.end(0);
        expect(link.remote.left, "its own launch can");
        link.remote.die();
        expect(next.end(0) == WidgetProcess.DEAD && first.end(0) == WidgetProcess.ABANDONED,
                "only the started launch is dead");
        expect(free() == SLOTS, "every slot is free again");
    }

    private static Parcel command(Intent launch, int input) {
        Parcel data = Parcel.obtain();
        data.writeString(launch.getAction());
        ParcelFileDescriptor.adoptFd(input).writeToParcel(data, 0);
        ParcelFileDescriptor.adoptFd(input + 1).writeToParcel(data, 0);
        return data;
    }

    private static void runsOneScript() throws Exception {
        Android android = new Android();
        WidgetProcess process = run(android);
        Link link = up(android);
        process.onServiceConnected(null, link);
        link.transact(WidgetService.START, command(android.last(), -2), null, 0);
        WidgetProcess second = run(android);
        int input = pipe;
        Link shared = link.remote.bind(android.last());
        second.onServiceConnected(null, shared);
        expect(shared.codes.equals(START), "a second launch reaches the same process");
        second.end(0);
        expect(!link.remote.left, "neither its START nor its LEAVE disturbs the first");
        expect(!WidgetNative.SERVED.contains(-2) && !WidgetNative.SERVED.contains(input),
                "a process never runs a second script");
        expect(second.end(0) == WidgetProcess.ALIVE, "which has its slot until that process died");
        expect(free() == SLOTS - 2, "as has the first");
        link.remote.die();
        expect(process.end(0) == WidgetProcess.DEAD && second.end(0) == WidgetProcess.DEAD,
                "both see it dead");
        expect(free() == SLOTS, "every slot is free again");
    }

    private static void endsWithItsService() {
        Android android = new Android();
        run(android).end(0);
        Link silent = up(android);
        silent.remote.inside(silent.remote.service::onDestroy);
        expect(silent.remote.left, "an unused process ends with its service");
        WidgetProcess process = run(android);
        Link link = up(android);
        process.onServiceConnected(null, link);
        Remote other = new Remote(android.last());
        link.remote.inside(other.service::onDestroy);
        expect(!link.remote.left, "another service's end leaves a widget alone");
        link.remote.inside(link.remote.service::onDestroy);
        expect(link.remote.left, "a widget ends with its own");
        link.remote.die();
    }

    private static void refused() {
        Android android = new Android();
        android.refuse = true;
        for (int i = 0; i < 2 * SLOTS; i++) {
            expect(run(android) == null && pipesClosed(pipe), "a refused widget fails");
        }
        expect(android.bound.isEmpty(), "a refused bind is undone");
        expect(free() == SLOTS, "it takes no slot");
    }

    private static void losesItsBinding() {
        Android android = new Android();
        WidgetProcess silent = run(android);
        silent.onBindingDied(null);
        expect(pipesClosed(pipe), "a widget that can't start closes its pipes");
        expect(silent.end(0) == WidgetProcess.ABANDONED, "it is abandoned");
        WidgetProcess process = run(android);
        Link link = up(android);
        process.onServiceConnected(null, link);
        process.onBindingDied(null);
        expect(link.codes.equals(START_LEAVE), "a started process is asked to leave");
        expect(process.end(0) == WidgetProcess.ALIVE, "a lost binding isn't a death");
        expect(free() == SLOTS - 1, "and frees no slot");
        link.remote.die();
        expect(free() == SLOTS, "its death does");
    }

    private static void failsToReachIt() {
        Android android = new Android();
        WidgetProcess process = run(android);
        Link gone = up(android);
        gone.remote.left = true;
        process.onServiceConnected(null, gone);
        expect(pipesClosed(pipe) && process.end(0) == WidgetProcess.ABANDONED,
                "a process that died before it was reached was never started");
        process = run(android);
        Link link = up(android);
        link.remote.unreachable = true;
        process.onServiceConnected(null, link);
        expect(pipesClosed(pipe) && process.end(0) == WidgetProcess.ALIVE,
                "a failed START may have arrived");
        expect(free() == SLOTS - 1, "so its slot is taken");
        link.remote.die();
        expect(free() == SLOTS, "until it died");
    }

    /** A slot is only free when its process is over and Android dropped the binding too. */
    private static void waitsForItsUnbind() {
        Runnable taken = () -> expect(free() == SLOTS - 1, "a slot is taken while it is unbound");
        Android android = new Android();
        android.duringUnbind = taken;
        expect(run(android).end(0) == WidgetProcess.ABANDONED, "a launch is abandoned");
        expect(free() == SLOTS, "its slot is free after the unbind");

        WidgetProcess process = run(android);
        Link link = up(android);
        process.onServiceConnected(null, link);
        android.duringUnbind = taken;
        link.remote.die();
        expect(free() == SLOTS, "a slot is free after a death and its unbind");

        process = run(android);
        Link dying = up(android);
        process.onServiceConnected(null, dying);
        android.duringUnbind = () -> {
            dying.remote.die();
            taken.run();
        };
        expect(process.end(0) == WidgetProcess.DEAD, "a death during the unbind counts");
        expect(free() == SLOTS, "and the slot is free after both");

        process = run(android);
        Link stuck = up(android);
        process.onServiceConnected(null, stuck);
        android.duringUnbind = taken;
        expect(process.end(0) == WidgetProcess.ALIVE, "an unbind isn't a death");
        expect(free() == SLOTS - 1, "and frees nothing by itself");
        stuck.remote.die();
        expect(process.end(0) == WidgetProcess.DEAD && free() == SLOTS, "until it died");
    }

    /** Stop and the connection at the same time, whichever is first. */
    private static void races() throws Exception {
        for (int i = 0; i < 2000; i++) {
            Android android = new Android();
            WidgetProcess process = run(android);
            Link link = up(android);
            CyclicBarrier together = new CyclicBarrier(2);
            Thread main = new Thread(() -> {
                try {
                    together.await();
                } catch (Exception impossible) {
                    throw new IllegalStateException(impossible);
                }
                process.onServiceConnected(null, link);
            });
            main.start();
            together.await();
            int left = process.end(0);
            main.join();
            expect(link.codes.equals(left == WidgetProcess.ABANDONED
                    ? new ArrayList<Integer>() : START_LEAVE), "it never starts after it was stopped");
            link.remote.die();
        }
        expect(free() == SLOTS, "every slot is free again");
    }

    public static void main(String[] args) throws Exception {
        Thread.setDefaultUncaughtExceptionHandler((thread, error) -> {
            // A widget's thread leaves once its script is done.
            if (!(error instanceof WidgetNative.Left)) {
                error.printStackTrace();
                System.exit(1);
            }
        });
        runsAndEnds();
        stopsBeforeItIsUp();
        survivesSilence();
        tellsLaunchesApart();
        runsOneScript();
        endsWithItsService();
        refused();
        losesItsBinding();
        failsToReachIt();
        waitsForItsUnbind();
        races();
        System.out.println("WidgetProcessTest: OK");
    }
}
