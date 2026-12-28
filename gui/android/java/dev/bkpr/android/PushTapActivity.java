package dev.bkpr.android;

import android.app.Activity;
import android.content.Intent;
import android.database.sqlite.SQLiteException;
import android.os.Bundle;

/** Only an immutable app-created PendingIntent can reach this non-exported Activity. */
public final class PushTapActivity extends Activity {
    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        boolean recorded;
        try {
            recorded = PushBridge.recordTap(this, getIntent().getData());
        } catch (SQLiteException failure) {
            recorded = false;
        }
        if (recorded) {
            Intent open = new Intent(this, BkprActivity.class)
                    .setAction(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
                    .setData(getIntent().getData())
                    .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP | Intent.FLAG_ACTIVITY_SINGLE_TOP);
            startActivity(open);
        }
        finish();
    }
}
