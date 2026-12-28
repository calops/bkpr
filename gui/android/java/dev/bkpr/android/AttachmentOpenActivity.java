package dev.bkpr.android;

import android.app.Activity;
import android.app.NotificationManager;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.os.ParcelFileDescriptor;
import android.widget.Toast;

import java.io.IOException;

/** Opens one exact saved attachment from an immutable app-created PendingIntent. */
public final class AttachmentOpenActivity extends Activity {
    static final String ACTION_OPEN = "dev.bkpr.android.action.OPEN_ATTACHMENT";

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        Intent launch = getIntent();
        Uri tokenUri = launch.getData();
        String token = tokenUri == null ? null : tokenUri.getSchemeSpecificPart();
        String uri = launch.getStringExtra(AttachmentDownloads.EXTRA_URI);
        String tag = launch.getStringExtra(AttachmentDownloads.EXTRA_TAG);
        String mime = launch.getStringExtra(AttachmentDownloads.EXTRA_MIME);
        String name = launch.getStringExtra(AttachmentDownloads.EXTRA_NAME);
        if (!ACTION_OPEN.equals(launch.getAction()) || tokenUri == null
                || !"bkpr-download".equals(tokenUri.getScheme())
                || token == null || token.length() != 36
                || uri == null || tag == null) {
            finish();
            return;
        }
        Uri destination;
        try {
            destination = Uri.parse(uri);
        } catch (RuntimeException invalid) {
            finish();
            return;
        }
        if (!"content".equals(destination.getScheme()) || destination.getAuthority() == null) {
            finish();
            return;
        }
        if (mime == null || mime.isEmpty()) mime = "application/octet-stream";
        try (ParcelFileDescriptor probe = getContentResolver().openFileDescriptor(destination, "r")) {
            if (probe == null) throw new IOException("No document stream");
        } catch (IOException | SecurityException | IllegalArgumentException unavailable) {
            cancel(tag);
            Toast.makeText(this, "The saved file is no longer available.", Toast.LENGTH_SHORT).show();
            finish();
            return;
        }
        // The dispatcher has no task affinity. The viewer must not join its hidden task.
        Intent open = new Intent(Intent.ACTION_VIEW)
                .setDataAndType(destination, mime)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_GRANT_READ_URI_PERMISSION);
        open.setClipData(ClipData.newRawUri(name == null || name.isEmpty() ? "attachment" : name,
                destination));
        try {
            startActivity(open);
            cancel(tag);
        } catch (ActivityNotFoundException unavailable) {
            Toast.makeText(this, "No app can open this file.", Toast.LENGTH_SHORT).show();
        } catch (SecurityException unavailable) {
            Toast.makeText(this, "Android couldn't open the saved file.", Toast.LENGTH_SHORT).show();
        } finally {
            finish();
        }
    }

    private void cancel(String tag) {
        NotificationManager manager = getSystemService(NotificationManager.class);
        if (manager != null) manager.cancel(tag, 0);
    }
}
