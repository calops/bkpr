package dev.bkpr.android;

import android.app.Activity;
import android.content.ContentResolver;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.net.Uri;
import android.os.Process;
import android.provider.OpenableColumns;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

/** Copies one OS-picked document into a bounded private temporary file for upload. */
final class AttachmentPicker {
    private static final long MAX_BYTES = 1L << 30;
    private static final String DIRECTORY = "bkpr-uploads";
    // Android may redeliver a picker result after Activity recreation. Never reuse its code
    // within this process; the unrelated Bkpr and Rune Activity requests use lower codes.
    private static int nextRequestCode = 0x10000;

    private final Activity activity;
    private final ActivityBridge bridge;
    private final ThreadPoolExecutor worker;
    private Pick chooser;
    private Pick copying;

    private static final class Pick {
        final long owner;
        final long request;
        final int requestCode;
        volatile boolean retired;
        volatile Thread reader;
        volatile InputStream input;
        volatile boolean done;
        volatile boolean closing;

        Pick(long owner, long request, int requestCode) {
            this.owner = owner;
            this.request = request;
            this.requestCode = requestCode;
        }

        boolean matches(long owner, long request) {
            return this.owner == owner && this.request == request;
        }
    }

    AttachmentPicker(Activity activity, ActivityBridge bridge) {
        this.activity = activity;
        this.bridge = bridge;
        // A provider read and its interrupting close may each block. Admit only one copy.
        this.worker = new ThreadPoolExecutor(2, 2, 0L, TimeUnit.MILLISECONDS,
                new ArrayBlockingQueue<>(1), runnable -> {
                    Thread thread = new Thread(runnable, "bkpr-attachment-copy");
                    thread.setDaemon(true);
                    return thread;
                });
    }

    static Intent picker() {
        return new Intent(Intent.ACTION_OPEN_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("*/*")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
    }

    void launch(long owner, long request) {
        if (chooser != null || (copying != null && (!copying.done || copying.closing))) {
            bridge.attachmentPicked(owner, request, "", "", "", "Another document picker is still open.");
            return;
        }
        if (nextRequestCode == Integer.MAX_VALUE) {
            bridge.attachmentPicked(owner, request, "", "", "", "Document picker is unavailable.");
            return;
        }
        copying = null;
        chooser = new Pick(owner, request, nextRequestCode++);
        try {
            activity.startActivityForResult(picker(), chooser.requestCode);
        } catch (RuntimeException error) {
            chooser = null;
            bridge.attachmentPicked(owner, request, "", "", "", "No document picker is available.");
        }
    }

    boolean onActivityResult(int requestCode, int resultCode, Intent data) {
        Pick selected = chooser;
        if (selected == null || selected.requestCode != requestCode) return false;
        chooser = null;
        if (!selected.retired && bridge.attachmentPickerActive(selected.owner, selected.request)) {
            choose(selected, resultCode == Activity.RESULT_OK && data != null ? data.getData() : null);
        }
        return true;
    }

    private void choose(Pick selected, Uri uri) {
        if (uri == null) {
            report(selected, "", "", "", "");
            return;
        }
        if (!"content".equals(uri.getScheme())
                || uri.getAuthority() == null
                || uri.getAuthority().isEmpty()
                || !hasReadGrant(uri)) {
            report(selected, "", "", "", "Selected file is not accessible.");
            return;
        }
        copying = selected;
        try {
            worker.execute(() -> copy(selected, uri));
        } catch (RejectedExecutionException error) {
            copying = null;
            report(selected, "", "", "", "Document picker is unavailable.");
        }
    }

    void retire(long owner, long request) {
        // Keep the OS slot until its result arrives; no overlapping chooser.
        if (chooser != null && chooser.matches(owner, request)) chooser.retired = true;
        if (copying != null && copying.matches(owner, request)) cancelCopy(copying);
    }

    void close() {
        if (chooser != null) chooser.retired = true;
        if (copying != null) cancelCopy(copying);
        worker.shutdown();
    }

    private boolean hasReadGrant(Uri uri) {
        try {
            return activity.checkUriPermission(uri, Process.myPid(), Process.myUid(),
                    Intent.FLAG_GRANT_READ_URI_PERMISSION) == PackageManager.PERMISSION_GRANTED;
        } catch (SecurityException error) {
            return false;
        }
    }

    private void cancelCopy(Pick selected) {
        if (selected.retired || selected.done) return;
        selected.retired = true;
        Thread reader = selected.reader;
        if (reader != null) reader.interrupt();
        InputStream input = selected.input;
        if (input != null) {
            selected.closing = true;
            worker.execute(() -> {
                try {
                    input.close();
                } catch (IOException ignored) {
                    // The reader also owns and closes the stream.
                } finally {
                    selected.closing = false;
                }
            });
        }
    }

    private boolean report(Pick selected, String path, String name, String mime, String error) {
        selected.input = null;
        selected.reader = null;
        selected.done = true;
        if (selected.retired) return false;
        bridge.attachmentPicked(selected.owner, selected.request, path, name, mime, error);
        return true;
    }

    private void copy(Pick selected, Uri uri) {
        selected.reader = Thread.currentThread();
        File temporary = null;
        boolean oversized = false;
        try {
            if (selected.retired) return;
            ContentResolver resolver = activity.getContentResolver();
            String name = displayName(resolver, uri);
            String mime = mimeType(resolver, uri);
            File directory = new File(activity.getCacheDir(), DIRECTORY);
            if (!directory.isDirectory() && !directory.mkdirs()) {
                throw new IOException("Attachment cache unavailable");
            }
            prune(directory);
            temporary = File.createTempFile("upload-", ".tmp", directory);
            long total = 0;
            InputStream input = resolver.openInputStream(uri);
            if (input == null) throw new IOException("Document resolver returned no input stream");
            selected.input = input;
            try (InputStream read = input;
                 FileOutputStream output = new FileOutputStream(temporary)) {
                byte[] buffer = new byte[64 * 1024];
                for (;;) {
                    if (selected.retired || Thread.currentThread().isInterrupted()) {
                        throw new IOException("Interrupted");
                    }
                    int count = read.read(buffer);
                    if (count < 0) break;
                    if (count == 0) continue;
                    total += count;
                    if (total > MAX_BYTES) {
                        oversized = true;
                        throw new IllegalArgumentException("Attachment exceeds 1 GiB");
                    }
                    output.write(buffer, 0, count);
                }
            }
            if (report(selected, temporary.getAbsolutePath(), name, mime, "")) temporary = null;
        } catch (IllegalArgumentException error) {
            String message = oversized
                    ? "Selected file exceeds the 1 GiB attachment limit."
                    : "Could not read the selected file.";
            report(selected, "", "", "", message);
        } catch (IOException | RuntimeException error) {
            report(selected, "", "", "", "Could not read the selected file.");
        } finally {
            selected.input = null;
            selected.reader = null;
            selected.done = true;
            if (temporary != null) temporary.delete();
        }
    }

    private static void prune(File directory) {
        File[] files = directory.listFiles();
        if (files == null) return;
        long cutoff = System.currentTimeMillis() - 24L * 60L * 60L * 1000L;
        for (File file : files) {
            if (file.isFile() && file.lastModified() < cutoff) file.delete();
        }
    }

    private static String displayName(ContentResolver resolver, Uri uri) {
        String name = null;
        try (Cursor cursor = resolver.query(uri, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) name = cursor.getString(0);
        } catch (RuntimeException ignored) {
            // Fall through to the URI label and finally the generic name.
        }
        if (name == null) name = uri.getLastPathSegment();
        if (name == null) return "attachment";
        int separator = Math.max(name.lastIndexOf('/'), name.lastIndexOf('\\'));
        if (separator >= 0) name = name.substring(separator + 1);
        StringBuilder filtered = new StringBuilder();
        for (int offset = 0; offset < name.length(); ) {
            int codePoint = name.codePointAt(offset);
            if (!Character.isISOControl(codePoint)) filtered.appendCodePoint(codePoint);
            offset += Character.charCount(codePoint);
        }
        String trimmed = filtered.toString().trim();
        if (trimmed.isEmpty() || ".".equals(trimmed) || "..".equals(trimmed)) return "attachment";
        StringBuilder safe = new StringBuilder();
        int bytes = 0;
        for (int offset = 0; offset < trimmed.length(); ) {
            int codePoint = trimmed.codePointAt(offset);
            int length = utf8Length(codePoint);
            if (bytes + length > 255) break;
            safe.appendCodePoint(codePoint);
            bytes += length;
            offset += Character.charCount(codePoint);
        }
        return safe.toString();
    }

    private static int utf8Length(int codePoint) {
        if (codePoint <= 0x7f) return 1;
        if (codePoint <= 0x7ff) return 2;
        if (codePoint <= 0xffff) return 3;
        return 4;
    }

    private static String mimeType(ContentResolver resolver, Uri uri) {
        String mime = null;
        try {
            mime = resolver.getType(uri);
        } catch (RuntimeException ignored) {
            // Use the neutral fallback below.
        }
        if (mime == null) return "application/octet-stream";
        int separator = mime.indexOf(';');
        if (separator >= 0) mime = mime.substring(0, separator);
        mime = mime.trim();
        int slash = mime.indexOf('/');
        if (slash <= 0 || slash != mime.lastIndexOf('/')) return "application/octet-stream";
        return validToken(mime.substring(0, slash)) && validToken(mime.substring(slash + 1))
                ? mime : "application/octet-stream";
    }

    private static boolean validToken(String value) {
        if (value.isEmpty() || value.length() > 127) return false;
        if (!isAsciiLetterOrDigit(value.charAt(0))) return false;
        for (int index = 0; index < value.length(); index++) {
            char character = value.charAt(index);
            if (isAsciiLetterOrDigit(character)) continue;
            switch (character) {
                case '!': case '#': case '$': case '&': case '^':
                case '_': case '.': case '+': case '-':
                    break;
                default:
                    return false;
            }
        }
        return true;
    }

    private static boolean isAsciiLetterOrDigit(char character) {
        return (character >= 'a' && character <= 'z')
                || (character >= 'A' && character <= 'Z')
                || (character >= '0' && character <= '9');
    }
}
