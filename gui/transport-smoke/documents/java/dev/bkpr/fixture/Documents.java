package dev.bkpr.fixture;

import android.database.Cursor;
import android.database.MatrixCursor;
import android.os.CancellationSignal;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;

import java.io.File;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

/** Two documents: one whose type contradicts its extension, and one that opens only when released. */
public final class Documents extends DocumentsProvider {
    static final CountDownLatch RELEASED = new CountDownLatch(1);
    static final AtomicInteger OPENED = new AtomicInteger();
    static final AtomicInteger SERVED = new AtomicInteger();
    private static final String ROOT = "root";
    private static final String ODD = "bkpr-odd.txt";
    private static final String LATE = "bkpr-late.txt";
    private static final String[] ROOT_COLUMNS = {Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE,
        Root.COLUMN_FLAGS, Root.COLUMN_ICON, Root.COLUMN_MIME_TYPES};
    private static final String[] COLUMNS = {Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME,
        Document.COLUMN_MIME_TYPE, Document.COLUMN_SIZE, Document.COLUMN_FLAGS, Document.COLUMN_LAST_MODIFIED};

    @Override public boolean onCreate() {
        return true;
    }

    private static byte[] contents(String id) {
        return (id + " served by the fixture\n").repeat(4096).getBytes(StandardCharsets.UTF_8);
    }

    private static void add(MatrixCursor rows, String id) {
        boolean root = ROOT.equals(id);
        String mime = root ? Document.MIME_TYPE_DIR : ODD.equals(id) ? "image/png" : "text/plain";
        rows.newRow().add(Document.COLUMN_DOCUMENT_ID, id).add(Document.COLUMN_DISPLAY_NAME, root ? "Bkpr fixture" : id)
                .add(Document.COLUMN_MIME_TYPE, mime).add(Document.COLUMN_SIZE, root ? null : contents(id).length)
                .add(Document.COLUMN_FLAGS, 0).add(Document.COLUMN_LAST_MODIFIED, null);
    }

    @Override public Cursor queryRoots(String[] projection) {
        MatrixCursor rows = new MatrixCursor(projection == null ? ROOT_COLUMNS : projection);
        rows.newRow().add(Root.COLUMN_ROOT_ID, ROOT).add(Root.COLUMN_DOCUMENT_ID, ROOT)
                .add(Root.COLUMN_TITLE, "Bkpr fixture").add(Root.COLUMN_FLAGS, Root.FLAG_LOCAL_ONLY)
                .add(Root.COLUMN_ICON, android.R.drawable.ic_menu_agenda).add(Root.COLUMN_MIME_TYPES, "*/*");
        return rows;
    }

    @Override public Cursor queryDocument(String id, String[] projection) {
        MatrixCursor rows = new MatrixCursor(projection == null ? COLUMNS : projection);
        add(rows, id);
        return rows;
    }

    @Override public Cursor queryChildDocuments(String parent, String[] projection, String order) {
        MatrixCursor rows = new MatrixCursor(projection == null ? COLUMNS : projection);
        add(rows, ODD);
        add(rows, LATE);
        return rows;
    }

    @Override public ParcelFileDescriptor openDocument(String id, String mode, CancellationSignal signal)
            throws FileNotFoundException {
        if (!"r".equals(mode) || !(ODD.equals(id) || LATE.equals(id))) throw new FileNotFoundException(id);
        try {
            if (LATE.equals(id)) {
                OPENED.incrementAndGet();
                if (!RELEASED.await(5, TimeUnit.MINUTES)) throw new IOException("never released");
            }
            File file = File.createTempFile("served", null, getContext().getCacheDir());
            try (FileOutputStream output = new FileOutputStream(file)) {
                output.write(contents(id));
            }
            ParcelFileDescriptor served = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY);
            file.delete();
            if (LATE.equals(id)) SERVED.incrementAndGet();
            return served;
        } catch (IOException | InterruptedException error) {
            throw new FileNotFoundException(error.toString());
        }
    }
}
