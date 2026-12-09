package dev.bkpr.android;

import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.database.Cursor;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract;
import android.provider.MediaStore;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.atomic.AtomicBoolean;

/** Publishes a verified private file without opening another activity. */
final class AttachmentDownloads {
    private static final int WRITE = Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
    private static final int READ = Intent.FLAG_GRANT_READ_URI_PERMISSION;
    private static final String TREE = "tree";
    private static final String LABEL = "label";
    private long owner;
    private final BkprActivity activity;
    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final AtomicBoolean saving = new AtomicBoolean();

    AttachmentDownloads(BkprActivity activity) {
        this.activity = activity;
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
            activity.notice("That folder did not grant write access.");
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
        activity.downloadFolderChanged(owner, preferences().getString(LABEL, ""));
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
            activity.notice("Could not change the download folder.");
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

    boolean save(int fd, String name, String mime) {
        if (!saving.compareAndSet(false, true)) {
            return false;
        }
        ParcelFileDescriptor source = null;
        try {
            source = ParcelFileDescriptor.fromFd(fd);
            ParcelFileDescriptor owned = source;
            worker.execute(() -> write(owned, name, mime));
            return true;
        } catch (IOException | RejectedExecutionException e) {
            if (source != null) {
                try {
                    source.close();
                } catch (IOException ignored) {
                }
            }
            saving.set(false);
            return false;
        }
    }

    private void write(ParcelFileDescriptor source, String name, String mime) {
        String result;
        try (InputStream input = new ParcelFileDescriptor.AutoCloseInputStream(source)) {
            SharedPreferences prefs = preferences();
            String tree = prefs.getString(TREE, null);
            if (tree != null || Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                publish(input, name, mime, tree == null ? null : Uri.parse(tree));
                result = "Saved to " + prefs.getString(LABEL, "Downloads") + ".";
            } else {
                result = "Choose a download folder in Settings first.";
            }
        } catch (IOException | RuntimeException e) {
            result = "Could not save the attachment. Check the download folder in Settings.";
        } finally {
            saving.set(false);
        }
        activity.notice(result);
    }

    private void publish(InputStream input, String name, String mime, Uri tree) throws IOException {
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
                while ((count = input.read(slab)) != -1) {
                    output.write(slab, 0, count);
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

    private static Uri createDownload(ContentResolver resolver, String name, String mime) {
        ContentValues values = new ContentValues(4);
        values.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
        values.put(MediaStore.MediaColumns.MIME_TYPE, mime);
        values.put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS);
        values.put(MediaStore.MediaColumns.IS_PENDING, 1);
        return resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values);
    }

    void close() {
        worker.shutdown();
    }
}
