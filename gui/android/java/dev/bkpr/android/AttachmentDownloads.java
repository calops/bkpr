package dev.bkpr.android;

import android.app.Activity;
import android.Manifest;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.os.ParcelFileDescriptor;
import android.os.SystemClock;
import android.provider.DocumentsContract;
import android.provider.MediaStore;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.HashMap;
import java.util.Map;
import java.util.UUID;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;

/** Publishes a verified private file without opening another activity. */
final class AttachmentDownloads {
    static final String EXTRA_URI = "dev.bkpr.android.attachment.uri";
    static final String EXTRA_MIME = "dev.bkpr.android.attachment.mime";
    static final String EXTRA_NAME = "dev.bkpr.android.attachment.name";
    static final String EXTRA_TAG = "dev.bkpr.android.attachment.tag";
    private static final String PROGRESS_CHANNEL = "bkpr_download_progress";
    private static final String COMPLETE_CHANNEL = "bkpr_downloads";
    private static final int WRITE = Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
    private static final int READ = Intent.FLAG_GRANT_READ_URI_PERMISSION;
    private static final String TREE = "tree";
    private static final String LABEL = "label";
    private static final int MAX_ACTIVE = 8;
    private static final int MAX_TRANSFERS = 64;
    private long owner;
    private final Activity activity;
    private final ActivityBridge bridge;
    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final ExecutorService notifications = Executors.newSingleThreadExecutor(runnable -> {
        Thread thread = new Thread(runnable, "bkpr-download-notify");
        thread.setDaemon(true);
        return thread;
    });
    private final Map<Long, Transfer> transfers = new HashMap<>();
    private int active;
    private boolean permissionRequested;
    private boolean channelsReady;
    private boolean closed;
    private PendingCompletion pendingCompletion;

    private static final class Transfer {
        final long id;
        final String token = UUID.randomUUID().toString();
        final String progressTag;
        final String completeTag;
        String name = "";
        String phase = "Downloading…";
        long total;
        long received;
        long published;
        int lastPercent = -1;
        long lastNotifyMs;
        boolean copyStarted;
        boolean progressQueued;

        Transfer(long id) {
            this.id = id;
            this.progressTag = "bkpr-attachment-progress:" + token;
            this.completeTag = "bkpr-attachment-complete:" + token;
        }
    }

    private static final class PendingCompletion {
        final Transfer transfer;
        final Uri destination;
        final String mime;
        final String label;
        final String name;

        PendingCompletion(Transfer transfer, Uri destination, String mime, String label, String name) {
            this.transfer = transfer;
            this.destination = destination;
            this.mime = mime;
            this.label = label;
            this.name = name;
        }
    }

    AttachmentDownloads(Activity activity, ActivityBridge bridge) {
        this.activity = activity;
        this.bridge = bridge;
    }

    static Intent folderPicker() {
        return new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
                .addFlags(READ | WRITE | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
    }

    void initialize(long owner) {
        this.owner = owner;
        worker.execute(this::publishFolder);
    }

    void choose(Intent data) {
        Uri tree = data.getData();
        int flags = data.getFlags() & (READ | WRITE);
        if (tree == null || !"content".equals(tree.getScheme())
                || (flags & (READ | WRITE)) != (READ | WRITE) || !DocumentsContract.isTreeUri(tree)) {
            bridge.notice("That folder did not grant write access.");
            return;
        }
        worker.execute(() -> setFolder(tree, flags));
    }

    void reset() {
        worker.execute(() -> setFolder(null, 0));
    }

    private SharedPreferences preferences() {
        return activity.getSharedPreferences("attachment-downloads", Context.MODE_PRIVATE);
    }

    private void publishFolder() {
        bridge.downloadFolderChanged(owner, preferences().getString(LABEL, ""));
    }

    private void setFolder(Uri tree, int flags) {
        SharedPreferences prefs = preferences();
        String old = prefs.getString(TREE, null);
        String oldLabel = prefs.getString(LABEL, null);
        String next = tree == null ? null : tree.toString();
        ContentResolver resolver = activity.getContentResolver();
        boolean took = false;
        try {
            SharedPreferences.Editor edit = prefs.edit();
            if (tree == null) {
                edit.remove(TREE).remove(LABEL);
            } else {
                resolver.takePersistableUriPermission(tree, flags);
                took = true;
                edit.putString(TREE, next).putString(LABEL, folderName(resolver, tree));
            }
            if (!edit.commit()) {
                // SharedPreferences also updates its in-process map on a failed disk write.
                prefs.edit().putString(TREE, old).putString(LABEL, oldLabel).commit();
                throw new IOException("Download setting was not persisted");
            }
        } catch (IOException | RuntimeException e) {
            if (took && !next.equals(old)) {
                release(resolver, tree);
            }
            bridge.notice("Could not change the download folder.");
            return;
        }
        if (old != null && !old.equals(next)) {
            release(resolver, Uri.parse(old));
        }
        publishFolder();
    }

    private static String folderName(ContentResolver resolver, Uri tree) {
        String column = DocumentsContract.Document.COLUMN_DISPLAY_NAME;
        try (Cursor cursor = resolver.query(directory(tree), new String[]{column}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                String name = cursor.getString(0);
                if (name != null && !name.isEmpty()) {
                    return name;
                }
            }
        }
        return "Custom folder";
    }

    private static Uri directory(Uri tree) {
        return DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree));
    }

    private static void release(ContentResolver resolver, Uri tree) {
        try {
            resolver.releasePersistableUriPermission(tree, READ | WRITE);
        } catch (SecurityException ignored) {
            // Android or the provider already dropped the grant.
        }
    }

    void started(long transfer, String name) {
        synchronized (this) {
            if (closed) return;
            Transfer current = transfers.get(transfer);
            if (current == null) {
                if (transfers.size() >= MAX_TRANSFERS) return;
                current = new Transfer(transfer);
                transfers.put(transfer, current);
            }
            current.name = name == null ? "" : name;
            current.phase = "Downloading…";
            current.total = 0;
            current.received = 0;
            current.published = 0;
            current.copyStarted = false;
            current.lastPercent = -1;
            postProgressLocked(current, true);
        }
    }

    void progress(long transfer, long copied, long total) {
        synchronized (this) {
            if (closed) return;
            Transfer current = transfers.get(transfer);
            if (current == null || current.copyStarted) return;
            if (total > 0) current.total = total;
            if (copied > current.received) current.received = copied;
            postProgressLocked(current, false);
        }
    }

    void ended(long transfer) {
        synchronized (this) {
            Transfer current = transfers.get(transfer);
            if (current == null || current.copyStarted) return;
            transfers.remove(transfer);
            enqueueNotification(() -> cancelProgress(current));
        }
    }

    private boolean needsPermissionRequest() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return false;
        if (activity.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                == PackageManager.PERMISSION_GRANTED) {
            return false;
        }
        synchronized (this) {
            if (closed || permissionRequested) return false;
            permissionRequested = true;
            return true;
        }
    }

    private void completionPermissionChanged() {
        PendingCompletion pending;
        synchronized (this) {
            pending = pendingCompletion;
            pendingCompletion = null;
        }
        if (pending == null) return;
        if (!enqueueNotification(() -> {
            if (!deliverCompletion(pending)) {
                bridge.notice("Saved to " + pending.label + ".");
            }
        })) {
            bridge.notice("Saved to " + pending.label + ".");
        }
    }

    private boolean enqueueNotification(Runnable task) {
        try {
            notifications.execute(task);
            return true;
        } catch (RejectedExecutionException ignored) {
            return false;
        }
    }

    boolean save(int fd, String name, String mime, long transferId) {
        if (worker.isShutdown()) return false;
        ParcelFileDescriptor source = null;
        try {
            source = ParcelFileDescriptor.fromFd(fd);
            final ParcelFileDescriptor owned = source;
            final Transfer pending;
            synchronized (this) {
                if (closed || active >= MAX_ACTIVE || worker.isShutdown()) {
                    closeQuietly(owned);
                    return false;
                }
                Transfer transfer = transfers.get(transferId);
                if (transfer == null) {
                    if (transfers.size() >= MAX_TRANSFERS) {
                        closeQuietly(owned);
                        return false;
                    }
                    transfer = new Transfer(transferId);
                    transfer.name = name == null ? "" : name;
                    transfers.put(transferId, transfer);
                } else if (transfer.name.isEmpty() && name != null) {
                    transfer.name = name;
                }
                long size = owned.getStatSize();
                if (size > 0) {
                    // Handoff only occurs after transport verified the complete file.
                    transfer.total = size;
                    transfer.received = size;
                } else if (transfer.total <= 0 && transfer.received > 0) {
                    transfer.total = transfer.received;
                }
                transfer.phase = "Saving…";
                transfer.published = 0;
                transfer.copyStarted = true;
                transfer.lastPercent = -1;
                postProgressLocked(transfer, true);
                active++;
                pending = transfer;
                try {
                    worker.execute(() -> {
                        try {
                            write(owned, name, mime, pending);
                        } finally {
                            synchronized (AttachmentDownloads.this) {
                                active--;
                            }
                        }
                    });
                    return true;
                } catch (RejectedExecutionException error) {
                    active--;
                    transfers.remove(pending.id);
                    enqueueNotification(() -> cancelProgress(pending));
                    closeQuietly(owned);
                    return false;
                }
            }
        } catch (IOException | RuntimeException error) {
            if (source != null) closeQuietly(source);
            return false;
        }
    }

    private void write(ParcelFileDescriptor source, String name, String mime, Transfer transfer) {
        String failure = null;
        Uri destination = null;
        String label = "Downloads";
        try (InputStream input = new ParcelFileDescriptor.AutoCloseInputStream(source)) {
            SharedPreferences prefs = preferences();
            String selected = prefs.getString(LABEL, null);
            if (selected != null && !selected.isEmpty()) label = selected;
            String tree = prefs.getString(TREE, null);
            if (tree == null && Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                failure = "Choose a download folder in Settings first.";
            } else {
                destination = publish(input, name, mime, tree == null ? null : Uri.parse(tree), transfer);
            }
        } catch (IOException | RuntimeException e) {
            failure = "Could not save the attachment. Check the download folder in Settings.";
        }
        if (failure == null && destination != null) {
            try {
                finishSuccess(transfer, destination, mime, label);
            } catch (RuntimeException error) {
                // The completed file stays published even when notification delivery fails.
                bridge.notice("Saved to " + label + ".");
            }
        } else {
            cancelTransfer(transfer);
            bridge.notice(failure == null
                    ? "Could not save the attachment. Check the download folder in Settings."
                    : failure);
        }
    }

    private void cancelTransfer(Transfer transfer) {
        synchronized (this) {
            transfers.remove(transfer.id);
        }
        enqueueNotification(() -> cancelProgress(transfer));
    }

    private Uri publish(InputStream input, String name, String mime, Uri tree, Transfer transfer)
            throws IOException {
        ContentResolver resolver = activity.getContentResolver();
        boolean useDownloads = tree == null;
        Uri destination = useDownloads ? createDownload(resolver, name, mime)
                : DocumentsContract.createDocument(resolver, directory(tree), mime, name);
        if (destination == null) {
            throw new IOException("Android could not create the file");
        }
        boolean complete = false;
        try {
            try (OutputStream output = resolver.openOutputStream(destination, "w")) {
                if (output == null) {
                    throw new IOException("No document stream");
                }
                byte[] slab = new byte[65536];
                int count;
                long copied = 0;
                while ((count = input.read(slab)) != -1) {
                    if (count == 0) continue;
                    output.write(slab, 0, count);
                    copied += count;
                    reportCopy(transfer, copied);
                }
            }
            if (useDownloads) {
                ContentValues ready = new ContentValues(1);
                ready.put(MediaStore.MediaColumns.IS_PENDING, 0);
                if (resolver.update(destination, ready, null, null) != 1) {
                    throw new IOException("Android did not publish the download");
                }
            }
            complete = true;
            return destination;
        } finally {
            if (!complete) {
                try {
                    if (useDownloads) {
                        resolver.delete(destination, null, null);
                    } else {
                        DocumentsContract.deleteDocument(resolver, destination);
                    }
                } catch (IOException | RuntimeException ignored) {
                }
            }
        }
    }

    private void reportCopy(Transfer transfer, long copied) {
        synchronized (this) {
            if (transfers.get(transfer.id) != transfer || copied <= transfer.published) return;
            transfer.published = copied;
            postProgressLocked(transfer, false);
        }
    }

    private void finishSuccess(Transfer transfer, Uri destination, String mime, String label) {
        synchronized (this) {
            transfers.remove(transfer.id);
        }
        PendingCompletion pending =
                new PendingCompletion(transfer, destination, mime, label, title(transfer));
        if (needsPermissionRequest()) {
            enqueueNotification(() -> cancelProgress(transfer));
            synchronized (this) {
                pendingCompletion = pending;
            }
            bridge.requestNotificationPermission(this::completionPermissionChanged);
            return;
        }
        boolean notified;
        try {
            notified = notifications.submit(() -> deliverCompletion(pending)).get();
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            notified = false;
        } catch (ExecutionException | RejectedExecutionException error) {
            notified = false;
        }
        if (!notified) bridge.notice("Saved to " + label + ".");
    }

    private static int cumulativePercent(long total, long received, long published) {
        if (total <= 0) return 0;
        long done = Math.min(total, received) + Math.min(total, published);
        return (int) (50 * done / total);
    }

    private void postProgressLocked(Transfer transfer, boolean force) {
        int percent = cumulativePercent(transfer.total, transfer.received, transfer.published);
        long now = SystemClock.uptimeMillis();
        if (!force) {
            if (transfer.total <= 0 || percent == transfer.lastPercent) return;
            if (now - transfer.lastNotifyMs < 100 && percent < 100) return;
        }
        transfer.lastPercent = percent;
        transfer.lastNotifyMs = now;
        if (transfer.progressQueued) return;
        transfer.progressQueued = true;
        final long id = transfer.id;
        if (!enqueueNotification(() -> deliverProgress(id))) {
            transfer.progressQueued = false;
        }
    }

    private void deliverProgress(long id) {
        String title;
        String phase;
        long total;
        long received;
        long published;
        String tag;
        synchronized (this) {
            Transfer transfer = transfers.get(id);
            if (transfer == null) return;
            transfer.progressQueued = false;
            title = title(transfer);
            phase = transfer.phase;
            total = transfer.total;
            received = transfer.received;
            published = transfer.published;
            tag = transfer.progressTag;
        }
        ensureChannels();
        if (!notificationsAllowed(PROGRESS_CHANNEL)) return;
        NotificationManager manager = notificationManager();
        if (manager == null) return;
        int percent = cumulativePercent(total, received, published);
        Notification.Builder builder = new Notification.Builder(activity, PROGRESS_CHANNEL)
                .setSmallIcon(icon())
                .setContentTitle(title)
                .setContentText(phase)
                .setProgress(100, percent, total <= 0)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setCategory(Notification.CATEGORY_PROGRESS)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setShowWhen(false);
        try {
            manager.notify(tag, 0, builder.build());
        } catch (SecurityException ignored) {
            // System permission can be revoked between our check and posting.
        }
    }

    private boolean deliverCompletion(PendingCompletion pending) {
        try {
            cancelProgress(pending.transfer);
            ensureChannels();
            if (!notificationsAllowed(COMPLETE_CHANNEL)) return false;
            NotificationManager manager = notificationManager();
            if (manager == null) return false;
            Intent open = new Intent(activity, AttachmentOpenActivity.class)
                    .setAction(AttachmentOpenActivity.ACTION_OPEN)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_NO_ANIMATION)
                    .setData(Uri.fromParts("bkpr-download", pending.transfer.token, null))
                    .putExtra(EXTRA_URI, pending.destination.toString())
                    .putExtra(EXTRA_MIME, pending.mime == null || pending.mime.isEmpty()
                            ? "application/octet-stream" : pending.mime)
                    .putExtra(EXTRA_NAME, pending.name)
                    .putExtra(EXTRA_TAG, pending.transfer.completeTag);
            PendingIntent content = PendingIntent.getActivity(activity, (int) pending.transfer.id, open,
                    PendingIntent.FLAG_IMMUTABLE);
            Notification.Builder builder = new Notification.Builder(activity, COMPLETE_CHANNEL)
                    .setSmallIcon(icon())
                    .setContentTitle(pending.name)
                    .setContentText("Saved to " + pending.label)
                    .setContentIntent(content)
                    .setAutoCancel(false)
                    .setOngoing(false)
                    .setVisibility(Notification.VISIBILITY_PRIVATE)
                    .setCategory(Notification.CATEGORY_STATUS)
                    .setShowWhen(true);
            manager.notify(pending.transfer.completeTag, 0, builder.build());
            return true;
        } catch (RuntimeException error) {
            return false;
        }
    }

    private void ensureChannels() {
        if (channelsReady) return;
        NotificationManager manager = notificationManager();
        if (manager == null) return;
        NotificationChannel progress = new NotificationChannel(PROGRESS_CHANNEL,
                "Download progress", NotificationManager.IMPORTANCE_LOW);
        progress.setDescription("Attachment downloads in progress");
        progress.setShowBadge(false);
        manager.createNotificationChannel(progress);
        NotificationChannel complete = new NotificationChannel(COMPLETE_CHANNEL,
                "Downloads", NotificationManager.IMPORTANCE_DEFAULT);
        complete.setDescription("Completed attachment downloads");
        manager.createNotificationChannel(complete);
        channelsReady = true;
    }

    private boolean notificationsAllowed(String channel) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
                && activity.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                        != PackageManager.PERMISSION_GRANTED) {
            return false;
        }
        NotificationManager manager = notificationManager();
        if (manager == null || !manager.areNotificationsEnabled()) return false;
        NotificationChannel current = manager.getNotificationChannel(channel);
        return current == null || current.getImportance() != NotificationManager.IMPORTANCE_NONE;
    }

    private NotificationManager notificationManager() {
        return activity.getSystemService(NotificationManager.class);
    }

    private int icon() {
        int id = activity.getResources().getIdentifier("notification_bee", "drawable",
                activity.getPackageName());
        return id != 0 ? id : android.R.drawable.stat_sys_download;
    }

    private static String title(Transfer transfer) {
        return transfer.name.isEmpty() ? "Attachment" : transfer.name;
    }

    private void cancelProgress(Transfer transfer) {
        NotificationManager manager = notificationManager();
        if (manager != null) manager.cancel(transfer.progressTag, 0);
    }

    private static void closeQuietly(ParcelFileDescriptor descriptor) {
        try {
            descriptor.close();
        } catch (IOException ignored) {
        }
    }

    private static Uri createDownload(ContentResolver resolver, String name, String mime) {
        ContentValues values = new ContentValues(4);
        values.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
        values.put(MediaStore.MediaColumns.MIME_TYPE, mime);
        values.put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS);
        values.put(MediaStore.MediaColumns.IS_PENDING, 1);
        return resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values);
    }

    void close() {
        java.util.List<Transfer> retire;
        synchronized (this) {
            if (closed) return;
            closed = true;
            retire = new java.util.ArrayList<>(transfers.values());
            transfers.clear();
        }
        for (Transfer transfer : retire) {
            enqueueNotification(() -> cancelProgress(transfer));
        }
        // Retire the notification worker only after the accepted copies have published.
        worker.execute(notifications::shutdown);
        worker.shutdown();
    }
}
