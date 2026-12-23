package dev.bkpr.android;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.database.Cursor;
import android.database.sqlite.SQLiteDatabase;
import android.database.sqlite.SQLiteException;
import android.database.sqlite.SQLiteOpenHelper;
import android.graphics.Typeface;
import android.net.Uri;
import android.text.SpannableString;
import android.text.Spanned;
import android.text.style.StyleSpan;
import android.text.style.TypefaceSpan;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;
import org.unifiedpush.android.connector.UnifiedPush;
import org.unifiedpush.android.connector.data.PublicKeySet;
import org.unifiedpush.android.connector.data.PushEndpoint;
import org.unifiedpush.android.connector.data.PushMessage;
import java.net.URI;
import java.net.URISyntaxException;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import java.util.regex.Pattern;

/** App-private state, shared across the Activity and a receiver-only process launch. */
final class PushBridge {
    private static final String CHANNEL = "bkpr_push";
    private static final String REGISTRATION = "registration:";
    private static final String PROOF = "proof:";
    private static final String ALERT = "alert:";
    private static final String TAP = "tap";
    private static final String LEGACY_STORE = "unifiedpush";
    private static Store database;
    private static final Set<String> invalidEndpoints = new HashSet<>();
    private static boolean endpointStateUnavailable;
    private static final int MAX_REGISTRATIONS = 32;
    private static final int MAX_PROOFS = 4;
    private static final int MAX_ALERTS = 64;
    private static final long PROOF_LIFETIME = 600_000;
    private static final long ALERT_LIFETIME = 300_000;
    private static final Pattern INSTANCE = Pattern.compile("[A-Za-z0-9._:-]{1,128}");
    private static final Pattern PUBLIC_KEY = Pattern.compile("[A-Za-z0-9_-]{87}");
    private static final Pattern AUTH = Pattern.compile("[A-Za-z0-9_-]{22}");
    private static volatile boolean changesBound;

    static void enableChanges() { changesBound = true; }
    private static native void dispatchChange();
    private static void changed() { if (changesBound) dispatchChange(); }

    static void requestPermission(BkprActivity activity) {
        activity.requestNotificationPermission(PushBridge::changed);
    }

    static void openDistributorListing(BkprActivity activity) {
        activity.runOnUiThread(() -> {
            Uri listing = Uri.parse("https://play.google.com/store/apps/details?id=io.heckel.ntfy");
            try {
                activity.startActivity(new Intent(Intent.ACTION_VIEW, listing));
            } catch (android.content.ActivityNotFoundException unavailable) {
                new android.app.AlertDialog.Builder(activity).setTitle("ntfy on Google Play")
                        .setMessage(listing.toString()).setPositiveButton(android.R.string.ok, null).show();
            }
        });
    }

    static boolean notificationsAllowed(Context context) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        NotificationChannel channel = manager.getNotificationChannel(CHANNEL);
        return manager.areNotificationsEnabled()
                && (channel == null || channel.getImportance() != NotificationManager.IMPORTANCE_NONE);
    }

    static String distributors(Context context) {
        JSONArray devices = new JSONArray();
        for (String id : UnifiedPush.getDistributors(context)) {
            if (id.equals(context.getPackageName())) continue;
            try {
                android.content.pm.PackageManager pm = context.getPackageManager();
                String label = pm.getApplicationLabel(pm.getApplicationInfo(id, 0)).toString();
                devices.put(object("id", id, "label", label));
            } catch (android.content.pm.PackageManager.NameNotFoundException ignored) {
                // The selected distributor must still be installed at registration time.
            }
        }
        return devices.toString();
    }

    static byte[] distributorIcon(Context context, String id) {
        try {
            android.graphics.drawable.Drawable icon = context.getPackageManager().getApplicationIcon(id);
            android.graphics.Bitmap image = android.graphics.Bitmap.createBitmap(64, 64, android.graphics.Bitmap.Config.ARGB_8888);
            icon.setBounds(0, 0, image.getWidth(), image.getHeight());
            icon.draw(new android.graphics.Canvas(image));
            java.nio.ByteBuffer pixels = java.nio.ByteBuffer.allocate(image.getByteCount());
            image.copyPixelsToBuffer(pixels);
            return pixels.array();
        } catch (android.content.pm.PackageManager.NameNotFoundException gone) {
            return new byte[0];
        }
    }

    static synchronized String register(Context context, String instance, String distributor, String vapid) {
        if (!INSTANCE.matcher(instance).matches() || !PUBLIC_KEY.matcher(vapid).matches()) {
            return "Invalid push registration";
        }
        if (distributor.equals(context.getPackageName()) || !UnifiedPush.getDistributors(context).contains(distributor)) {
            return "Selected UnifiedPush distributor is not available";
        }
        Store store = store(context);
        int count = 0;
        String key = REGISTRATION + instance;
        for (Map.Entry<String, JSONObject> entry : store.records(REGISTRATION).entrySet()) {
            if (entry.getKey().equals(key)) continue;
            count++;
            JSONObject row = entry.getValue();
            if (!"removed".equals(row.optString("status"))
                    && !distributor.equals(row.optString("distributor"))) {
                return "Unregister other remotes before switching the UnifiedPush distributor";
            }
        }
        if (count >= MAX_REGISTRATIONS) return "Android push registration limit reached";
        JSONObject previous = store.get(key);
        if (previous != null && previous.has("revoke")) return "View paired devices before registering again";
        String failure = unregister(context, instance);
        if (failure != null) return failure;
        // A fresh connector instance fences late callbacks and rotates its Web Push keys.
        String connector = UUID.randomUUID().toString();
        JSONObject row = object("instance", instance, "connector", connector, "distributor", distributor,
                "status", "registering");
        store.put(key, row);
        try {
            UnifiedPush.saveDistributor(context, distributor);
            UnifiedPush.register(context, connector, "Bkpr notifications", vapid);
        } catch (RuntimeException error) {
            updateState(context, connector, "failed", null);
            return "Could not register with the UnifiedPush distributor";
        }
        changed();
        return null;
    }

    static synchronized String unregister(Context context, String instance) {
        Store store = store(context);
        String key = REGISTRATION + instance;
        JSONObject row = store.get(key);
        if (row == null) return null;
        String connector = row.optString("connector");
        if (!"unregistering".equals(row.optString("status"))) {
            Map<String, JSONObject> edit = new HashMap<>();
            clearRecords(store, edit, connector);
            row.remove("confirmed");
            put(row, "status", "unregistering");
            edit.put(key, row);
            store.apply(edit);
            cancelRemoved(context, edit);
        }
        changed();
        try {
            UnifiedPush.unregister(context, connector);
        } catch (RuntimeException error) {
            return "Could not notify the distributor; local push is disabled";
        }
        store.put(key, null);
        invalidEndpoints.remove(connector);
        return null;
    }

    static synchronized String pendingRevoke(Context context, String instance) {
        JSONObject row = store(context).get(REGISTRATION + instance);
        JSONObject pending = row == null ? null : row.optJSONObject("revoke");
        return pending == null ? null : pending.toString();
    }

    static synchronized String prepareRevoke(Context context, String instance, String destination, long generation) {
        Store store = store(context);
        String key = REGISTRATION + instance;
        JSONObject row = store.get(key);
        if (row == null) return null;
        if (row.has("revoke") || "unregistering".equals(row.optString("status"))) {
            return "View paired devices before revoking again";
        }
        // The journal belongs to this connector UUID, not just to this saved profile slot.
        put(row, "revoke", object("destination_id", destination, "generation", generation));
        store.put(key, row);
        return null;
    }

    static synchronized String finishRevoke(Context context, String instance, String destination, long generation) {
        JSONObject row = store(context).get(REGISTRATION + instance);
        if (!hasRevision(row, "revoke", destination, generation)) return "Local revoke intent changed";
        return unregister(context, instance);
    }

    static synchronized String cancelRevoke(Context context, String instance, String destination, long generation) {
        Store store = store(context);
        String key = REGISTRATION + instance;
        JSONObject row = store.get(key);
        if (!hasRevision(row, "revoke", destination, generation)
                || "unregistering".equals(row.optString("status"))) return "Local revoke intent changed";
        row.remove("revoke");
        store.put(key, row);
        return null;
    }

    static synchronized String registrationStatus(Context context, String instance) {
        JSONObject row = store(context).get(REGISTRATION + instance);
        return row == null ? null : availableStatus(context, row);
    }

    static synchronized String endpoint(Context context, String instance) {
        JSONObject row = store(context).get(REGISTRATION + instance);
        JSONObject endpoint = row != null && "ready".equals(availableStatus(context, row))
                ? row.optJSONObject("endpoint") : null;
        return endpoint == null ? null : endpoint.toString();
    }

    static synchronized String challenge(Context context, String instance, String destination, long generation) {
        Store store = store(context);
        JSONObject row = store.get(REGISTRATION + instance);
        if (row == null || !"ready".equals(availableStatus(context, row))) return null;
        String key = proofPrefix(row.optString("connector")) + destination + ":" + generation;
        JSONObject proof = store.get(key);
        if (proof == null) return null;
        if (proof.optLong("valid_until") <= System.currentTimeMillis()) {
            store.put(key, null);
            return null;
        }
        return object("nonce", proof.optString("nonce"), "expires_at_ms", proof.optLong("expires_at_ms")).toString();
    }

    static synchronized String confirmedDestination(Context context, String instance) {
        JSONObject row = store(context).get(REGISTRATION + instance);
        JSONObject revision = row != null && "ready".equals(availableStatus(context, row))
                ? row.optJSONObject("confirmed") : null;
        return revision == null ? null : revision.toString();
    }

    static synchronized String markConfirmed(Context context, String instance, String destination,
            String nonce, long generation) {
        Store store = store(context);
        String key = REGISTRATION + instance;
        JSONObject row = store.get(key);
        if (row == null || row.has("revoke") || !"ready".equals(availableStatus(context, row))) {
            return "Push subscription changed";
        }
        if (hasRevision(row, "confirmed", destination, generation)) return null;
        String proofKey = proofPrefix(row.optString("connector")) + destination + ":" + generation;
        JSONObject proof = store.get(proofKey);
        if (proof == null || !nonce.equals(proof.optString("nonce"))
                || proof.optLong("valid_until") <= System.currentTimeMillis()) {
            return "Push challenge no longer available for this subscription";
        }
        put(row, "confirmed", object("destination_id", destination, "generation", generation));
        Map<String, JSONObject> edit = new HashMap<>();
        edit.put(key, row);
        edit.put(proofKey, null);
        // The marker and challenge consumption become visible only at the durable SQLite commit.
        try {
            store.apply(edit);
        } catch (SQLiteException failure) {
            return "Could not save confirmed push subscription";
        }
        changed();
        return null;
    }

    private static boolean hasRevision(JSONObject row, String field, String destination, long generation) {
        JSONObject revision = row == null ? null : row.optJSONObject(field);
        return revision != null && destination.equals(revision.optString("destination_id"))
                && generation == revision.optLong("generation");
    }

    static synchronized String takeTap(Context context) {
        Store store = store(context);
        JSONObject tap = store.get(TAP);
        if (tap == null) return null;
        store.put(TAP, null);
        if (tap.optLong("valid_until") <= System.currentTimeMillis()) return null;
        try {
            return PushPayload.tap(tap).toString();
        } catch (JSONException malformed) {
            return null;
        }
    }

    static synchronized void newEndpoint(Context context, String connector, PushEndpoint endpoint) {
        try {
            verifyEndpoint(context, connector, endpoint);
        } catch (SQLiteException failure) {
            rejectEndpointAfterStorageFailure(connector);
        }
    }

    private static void verifyEndpoint(Context context, String connector, PushEndpoint endpoint) {
        // The connector supports automatic fallback. Only the distributor the user
        // selected may replace our enrollment capability.
        JSONObject row = registration(store(context), connector);
        if (row == null) return;
        if (endpoint.getTemporary() || !row.optString("distributor").equals(UnifiedPush.getAckDistributor(context))) {
            writeEndpoint(context, connector, "unavailable", null);
            return;
        }
        PublicKeySet keys = endpoint.getPubKeySet();
        if (keys == null || !validEndpoint(endpoint.getUrl()) || !PUBLIC_KEY.matcher(keys.getPubKey()).matches()
                || !AUTH.matcher(keys.getAuth()).matches()) {
            writeEndpoint(context, connector, "failed", null);
            return;
        }
        writeEndpoint(context, connector, "ready", object("endpoint", endpoint.getUrl(),
                "p256dh", keys.getPubKey(), "auth", keys.getAuth()));
    }

    static synchronized void updateState(Context context, String connector, String status, JSONObject endpoint) {
        try {
            writeEndpoint(context, connector, status, endpoint);
        } catch (SQLiteException failure) {
            rejectEndpointAfterStorageFailure(connector);
        }
    }

    private static void writeEndpoint(Context context, String connector, String status, JSONObject endpoint) {
        Store store = store(context);
        JSONObject row = registration(store, connector);
        if (row == null || row.optBoolean("re_pair") || "unregistering".equals(row.optString("status"))) return;
        String key = REGISTRATION + row.optString("instance");
        JSONObject previous = row.optJSONObject("endpoint");
        Map<String, JSONObject> edit = new HashMap<>();
        if ("unavailable".equals(status)) endpoint = previous;
        boolean rotated = invalidEndpoints.contains(connector)
                || previous != null && !previous.toString().equals(String.valueOf(endpoint));
        if (rotated) {
            clearRecords(store, edit, connector);
            // A distributor can reuse Web Push keys across URLs. Only a fresh connector
            // can distinguish its challenge from delayed messages for the old subscription.
            if ("ready".equals(status)) status = "unavailable";
            endpoint = null;
        }
        JSONObject replacement = object("instance", row.optString("instance"), "connector", connector,
                "distributor", row.optString("distributor"), "status", status, "endpoint", endpoint,
                "confirmed", rotated ? null : row.optJSONObject("confirmed"), "revoke", row.optJSONObject("revoke"),
                "re_pair", rotated ? Boolean.TRUE : null);
        if (rotated || !row.toString().equals(replacement.toString())) {
            edit.put(key, replacement);
            store.apply(edit);
            invalidEndpoints.remove(connector);
            cancelRemoved(context, edit);
            changed();
        }
    }

    private static void rejectEndpointAfterStorageFailure(String connector) {
        // A failed endpoint change must not leave the previous durable proof usable in this process.
        if (invalidEndpoints.size() < MAX_REGISTRATIONS) invalidEndpoints.add(connector);
        else if (!invalidEndpoints.contains(connector)) endpointStateUnavailable = true;
        changed();
    }

    static synchronized void receive(Context context, String connector, PushMessage message) {
        // The official library intentionally falls back to plaintext on decrypt failure. Bkpr never does.
        if (!message.getDecrypted()) return;
        try {
            Store store = store(context);
            JSONObject row = registration(store, connector);
            if (row == null || !"ready".equals(availableStatus(context, row))) return;
            long now = System.currentTimeMillis();
            JSONObject payload = PushPayload.decode(message.getContent());
            switch (PushPayload.text(payload, "type")) {
                case "enrollment_challenge":
                    if (payload.length() == 5) saveChallenge(store, row, payload, now);
                    break;
                case "notification":
                    if (row.has("confirmed")) {
                        showNotification(context, store, row, payload, now);
                    }
                    break;
                case "test":
                    if (payload.length() == 2 && row.has("confirmed")) showTest(context, store, row, payload, now);
                    break;
                default: break;
            }
        } catch (JSONException | CharacterCodingException | SQLiteException ignored) {
            // No payload, nonce, subscription or provider exception enters logs or UI.
        }
    }

    private static void saveChallenge(Store store, JSONObject row, JSONObject payload, long now)
            throws JSONException {
        String prefix = proofPrefix(row.optString("connector"));
        String destination = PushPayload.identity(payload, "destination_id");
        long generation = PushPayload.positiveInteger(payload, "generation");
        if (hasRevision(row, "confirmed", destination, generation)) return;
        String key = prefix + destination + ":" + generation;
        long expires = PushPayload.positiveInteger(payload, "expires_at_ms");
        if (expires <= now) return;
        JSONObject proof = object("nonce", PushPayload.nonce(payload), "expires_at_ms", expires,
                "valid_until", Math.min(expires, now + PROOF_LIFETIME));
        if (store.get(key) != null) return;
        Map<String, JSONObject> edit = new HashMap<>();
        String evicted = trim(store.records(prefix), edit, now, MAX_PROOFS);
        if (evicted != null) edit.put(evicted, null);
        edit.put(key, proof);
        store.apply(edit);
        changed();
    }

    private static void showNotification(Context context, Store store, JSONObject row,
            JSONObject payload, long now) throws JSONException {
        PushPayload.NotificationData data = PushPayload.notification(payload);
        JSONObject alert = object("connector", row.optString("connector"), "instance", row.optString("instance"),
                "store_id", PushPayload.identity(payload, "store_id"),
                "notification_id", PushPayload.identity(payload, "notification_id"),
                "session_id", PushPayload.identity(payload, "session_id"), "valid_until", now + ALERT_LIFETIME);
        PushPayload.addAlertDestination(alert, data);
        show(context, store, alert, data.title, styled(data.text, data.spans), data.subText,
                styled(data.bigText, data.spans), data.chat, now);
    }

    private static void showTest(Context context, Store store, JSONObject row, JSONObject payload,
            long now) throws JSONException {
        JSONObject alert = object("connector", row.optString("connector"), "request_id",
                PushPayload.identity(payload, "request_id"), "valid_until", now + ALERT_LIFETIME);
        show(context, store, alert, "Bkpr notifications", "Test notification", "", "Test notification",
                false, now);
    }

    /** Typeface spans only: colors stay with the shade theme, and no span can act on a tap. */
    private static CharSequence styled(String text, List<NotificationMarkdown.Span> spans) {
        if (spans.isEmpty()) return text;
        SpannableString result = new SpannableString(text);
        for (NotificationMarkdown.Span span : spans) {
            result.setSpan(platformSpan(span.style), span.start, span.end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
        }
        return result;
    }

    private static Object platformSpan(NotificationMarkdown.Style style) {
        switch (style) {
            case BOLD: return new StyleSpan(Typeface.BOLD);
            case ITALIC: return new StyleSpan(Typeface.ITALIC);
            case MONOSPACE: return new TypefaceSpan("monospace");
            default: throw new AssertionError(style);
        }
    }

    private static void show(Context context, Store store, JSONObject alert, String title,
            CharSequence status, String subText, CharSequence bigText, boolean chat, long now) {
        if (!notificationsAllowed(context)) return;
        Map<String, JSONObject> alerts = store.records(ALERT);
        for (JSONObject old : alerts.values()) {
            if (old.optLong("valid_until") > now
                    && old.optString("connector").equals(alert.optString("connector"))
                    && old.optString("store_id").equals(alert.optString("store_id"))
                    && old.optString("notification_id").equals(alert.optString("notification_id"))
                    && old.optString("request_id").equals(alert.optString("request_id"))) return;
        }
        String token = UUID.randomUUID().toString();
        String key = ALERT + token;
        Map<String, JSONObject> edit = new HashMap<>();
        String evicted = trim(alerts, edit, now, MAX_ALERTS);
        if (evicted != null) edit.put(evicted, null);
        edit.put(key, alert);
        store.apply(edit);
        cancelRemoved(context, edit);

        NotificationManager manager = context.getSystemService(NotificationManager.class);
        manager.createNotificationChannel(new NotificationChannel(CHANNEL, "Bkpr notifications",
                NotificationManager.IMPORTANCE_DEFAULT));
        Notification.Builder builder = new Notification.Builder(context, CHANNEL)
                .setSmallIcon(dev.bkpr.R.drawable.notification_bee)
                .setContentTitle(title).setContentText(status).setAutoCancel(true)
                .setVisibility(Notification.VISIBILITY_PRIVATE).setTimeoutAfter(ALERT_LIFETIME)
                .setCategory(chat ? Notification.CATEGORY_MESSAGE : Notification.CATEGORY_STATUS)
                .setGroup(alert.has("instance")
                        ? "bkpr-notification:" + alert.optString("instance")
                        : "bkpr-notifications")
                .setShowWhen(true).setWhen(now);
        if (subText != null && !subText.isEmpty()) builder.setSubText(subText);
        if (bigText != null && bigText.length() > 0) {
            builder.setStyle(new Notification.BigTextStyle().bigText(bigText));
        }
        if (alert.has("session_id")) {
            Intent tap = new Intent(context, PushTapActivity.class)
                    .setData(Uri.fromParts("bkpr-notification", token, null));
            builder.setContentIntent(PendingIntent.getActivity(context, 0, tap,
                    PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_ONE_SHOT));
        }
        try {
            manager.notify(key, 0, builder.build());
        } catch (SecurityException ignored) {
            // System permission can be revoked between our check and posting.
        }
    }

    static synchronized boolean recordTap(Context context, Uri data) {
        if (data == null || !"bkpr-notification".equals(data.getScheme())) return false;
        String token = data.getSchemeSpecificPart();
        if (token == null || token.length() != 36) return false;
        Store store = store(context);
        JSONObject alert = store.get(ALERT + token);
        if (alert == null || alert.optLong("valid_until") <= System.currentTimeMillis()) return false;
        JSONObject row = registration(store, alert.optString("connector"));
        if (row == null || !row.has("confirmed") || !"ready".equals(availableStatus(context, row))) return false;
        store.put(TAP, alert);
        changed();
        return true;
    }

    private static void clearRecords(Store store, Map<String, JSONObject> edit, String connector) {
        for (String name : store.records(proofPrefix(connector)).keySet()) edit.put(name, null);
        for (Map.Entry<String, JSONObject> entry : store.records(ALERT).entrySet()) {
            if (connector.equals(entry.getValue().optString("connector"))) edit.put(entry.getKey(), null);
        }
        JSONObject tap = store.get(TAP);
        if (tap != null && connector.equals(tap.optString("connector"))) edit.put(TAP, null);
    }

    private static Store store(Context context) {
        if (database == null) {
            Context app = context.getApplicationContext();
            Store opened = new Store(app);
            opened.getWritableDatabase();
            // Only retire the legacy file and alerts after the migration transaction committed.
            SharedPreferences legacy = app.getSharedPreferences(LEGACY_STORE, Context.MODE_PRIVATE);
            NotificationManager manager = app.getSystemService(NotificationManager.class);
            for (String name : legacy.getAll().keySet()) {
                if (name.startsWith(ALERT)) manager.cancel(name, 0);
            }
            app.deleteSharedPreferences(LEGACY_STORE);
            database = opened;
        }
        return database;
    }

    private static JSONObject registration(Store store, String connector) {
        for (JSONObject row : store.records(REGISTRATION).values()) {
            if (connector.equals(row.optString("connector"))) return row;
        }
        return null;
    }

    private static String availableStatus(Context context, JSONObject row) {
        if (endpointStateUnavailable || invalidEndpoints.contains(row.optString("connector"))) return "unavailable";
        return UnifiedPush.getDistributors(context).contains(row.optString("distributor"))
                ? row.optString("status") : "removed";
    }

    private static String proofPrefix(String connector) { return PROOF + connector + ":"; }

    private static void cancelRemoved(Context context, Map<String, JSONObject> edit) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        for (Map.Entry<String, JSONObject> entry : edit.entrySet()) {
            if (entry.getValue() == null && entry.getKey().startsWith(ALERT)) manager.cancel(entry.getKey(), 0);
        }
    }

    /** Prune expired records and find one live record to evict for a new admission. */
    private static String trim(Map<String, JSONObject> records, Map<String, JSONObject> edit, long now, int limit) {
        int live = 0;
        String oldest = null;
        long deadline = Long.MAX_VALUE;
        for (Map.Entry<String, JSONObject> entry : records.entrySet()) {
            String key = entry.getKey();
            long expires = entry.getValue().optLong("valid_until");
            if (expires <= now) {
                edit.put(key, null);
            } else {
                live++;
                if (expires < deadline) {
                    oldest = key;
                    deadline = expires;
                }
            }
        }
        return live >= limit ? oldest : null;
    }

    private static boolean validEndpoint(String url) {
        if (url.getBytes(StandardCharsets.UTF_8).length > 4096) return false;
        try {
            URI uri = new URI(url);
            return "https".equalsIgnoreCase(uri.getScheme()) && uri.getHost() != null
                    && uri.getRawUserInfo() == null && uri.getRawFragment() == null;
        } catch (URISyntaxException ignored) {
            return false;
        }
    }

    private static JSONObject object(Object raw) {
        if (!(raw instanceof String)) return null;
        try { return new JSONObject((String) raw); }
        catch (JSONException ignored) { return null; }
    }

    private static JSONObject object(String key, Object value, Object... fields) {
        try {
            JSONObject result = new JSONObject().put(key, value);
            for (int i = 0; i < fields.length; i += 2) result.put((String) fields[i], fields[i + 1]);
            return result;
        } catch (JSONException impossible) {
            throw new IllegalStateException("Invalid internal push record");
        }
    }

    private static void put(JSONObject record, String field, Object value) {
        try {
            record.put(field, value);
        } catch (JSONException impossible) {
            throw new IllegalStateException("Invalid internal push record");
        }
    }

    private static final class Store extends SQLiteOpenHelper {
        Store(Context context) {
            // Corruption must fail closed instead of rebuilding from obsolete legacy state.
            super(context, "push-state.db", null, 1, db -> {});
            this.context = context;
        }

        private final Context context;

        @Override public void onConfigure(SQLiteDatabase db) {
            db.execSQL("PRAGMA synchronous=EXTRA");
        }

        @Override public void onCreate(SQLiteDatabase db) {
            db.execSQL("CREATE TABLE records (name TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL)");
            // Keep the distributor UUIDs so old registrations can be unregistered or re-paired.
            // Never promote a SharedPreferences confirmation (or challenge, alert or tap) to proof.
            SharedPreferences legacy = context.getSharedPreferences(LEGACY_STORE, Context.MODE_PRIVATE);
            int migrated = 0;
            for (Map.Entry<String, ?> entry : legacy.getAll().entrySet()) {
                String name = entry.getKey();
                if (!name.startsWith(REGISTRATION) || migrated == MAX_REGISTRATIONS) continue;
                JSONObject row = object(entry.getValue());
                if (row == null || !(REGISTRATION + row.optString("instance")).equals(name)) continue;
                row.remove("confirmed");
                write(db, name, row);
                migrated++;
            }
        }

        @Override public void onUpgrade(SQLiteDatabase db, int oldVersion, int newVersion) {
            throw new SQLiteException("Unsupported push state version");
        }

        JSONObject get(String name) {
            try (Cursor cursor = getReadableDatabase().rawQuery(
                    "SELECT value FROM records WHERE name = ?", new String[] { name })) {
                return cursor.moveToFirst() ? decodeRecord(cursor.getString(0)) : null;
            }
        }

        Map<String, JSONObject> records(String prefix) {
            Map<String, JSONObject> result = new HashMap<>();
            try (Cursor cursor = getReadableDatabase().rawQuery(
                    "SELECT name, value FROM records WHERE name GLOB ?", new String[] { prefix + "*" })) {
                while (cursor.moveToNext()) {
                    result.put(cursor.getString(0), decodeRecord(cursor.getString(1)));
                }
            }
            return result;
        }

        private static JSONObject decodeRecord(String value) {
            JSONObject row = object(value);
            if (row == null) throw new SQLiteException("Invalid push state record");
            return row;
        }

        void put(String name, JSONObject row) {
            apply(Collections.singletonMap(name, row));
        }

        void apply(Map<String, JSONObject> edit) {
            SQLiteDatabase db = getWritableDatabase();
            db.beginTransaction();
            try {
                for (Map.Entry<String, JSONObject> entry : edit.entrySet()) write(db, entry.getKey(), entry.getValue());
                db.setTransactionSuccessful();
            } finally {
                db.endTransaction();
            }
        }

        private static void write(SQLiteDatabase db, String name, JSONObject row) {
            if (row == null) {
                db.delete("records", "name = ?", new String[] { name });
            } else {
                ContentValues values = new ContentValues(2);
                values.put("name", name);
                values.put("value", row.toString());
                if (db.insertWithOnConflict("records", null, values, SQLiteDatabase.CONFLICT_REPLACE) == -1) {
                    throw new SQLiteException("Could not save push state");
                }
            }
        }
    }

    private PushBridge() {}
}
