package dev.bkpr.fixture;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;

/** Lets the test's shell release the late document and see how far it got: `state` or `release`. */
public final class Control extends ContentProvider {
    @Override public Bundle call(String method, String argument, Bundle extras) {
        if ("release".equals(method)) Documents.RELEASED.countDown();
        Bundle state = new Bundle();
        state.putString("late", "opened-" + Documents.OPENED.get() + "-served-" + Documents.SERVED.get());
        return state;
    }

    @Override public boolean onCreate() {
        return true;
    }

    @Override public Cursor query(Uri uri, String[] projection, String selection, String[] arguments, String order) {
        return null;
    }

    @Override public String getType(Uri uri) {
        return null;
    }

    @Override public Uri insert(Uri uri, ContentValues values) {
        return null;
    }

    @Override public int delete(Uri uri, String selection, String[] arguments) {
        return 0;
    }

    @Override public int update(Uri uri, ContentValues values, String selection, String[] arguments) {
        return 0;
    }
}
