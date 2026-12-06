package dev.bkpr.android;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.net.Uri;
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
import java.util.Map;
import java.util.UUID;
import java.util.regex.Pattern;

/** App-private state, shared across the Activity and a receiver-only process launch. */
final class PushBridge {
    private static final String CHANNEL = "bkpr_push";
    private static final String REGISTRATION = "registration:";
    private static final String PROOF = "proof:";
    private static final String ALERT = "alert:";
    private static final String TAP = "tap";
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
        SharedPreferences store = store(context);
        int count = 0;
        String key = REGISTRATION + instance;
        for (Map.Entry<String, ?> entry : store.getAll().entrySet()) {
            if (!entry.getKey().startsWith(REGISTRATION) || entry.getKey().equals(key)) continue;
            count++;
            JSONObject row = object(entry.getValue());
            if (row != null && !"removed".equals(row.optString("status"))
                    && !distributor.equals(row.optString("distributor"))) {
                return "Unregister other remotes before switching the UnifiedPush distributor";
            }
        }
        if (count >= MAX_REGISTRATIONS) return "Android push registration limit reached";
        String failure = unregister(context, instance);
        if (failure != null) return failure;
        // A fresh connector instance fences late callbacks and rotates its Web Push keys.
        String connector = UUID.randomUUID().toString();
        JSONObject row = object("instance", instance, "connector", connector, "distributor", distributor,
                "status", "registering");
        if (!store.edit().putString(key, row.toString()).commit()) return "Could not save push registration";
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
        SharedPreferences store = store(context);
        String key = REGISTRATION + instance;
        JSONObject row = object(store.getString(key, null));
        if (row == null) return null;
        String connector = row.optString("connector");
        SharedPreferences.Editor edit = store.edit().remove(key);
        clearRecords(context, store, edit, connector);
        if (!edit.commit()) return "Could not clear local push registration";
        changed();
        try {
            UnifiedPush.unregister(context, connector);
        } catch (RuntimeException error) {
            return "Could not notify the distributor; local push is disabled";
        }
        return null;
    }

    static synchronized String registrationStatus(Context context, String instance) {
        JSONObject row = object(store(context).getString(REGISTRATION + instance, null));
        return row == null ? null : availableStatus(context, row);
    }

    static synchronized String endpoint(Context context, String instance) {
        JSONObject row = object(store(context).getString(REGISTRATION + instance, null));
        JSONObject endpoint = row != null && "ready".equals(availableStatus(context, row))
                ? row.optJSONObject("endpoint") : null;
        return endpoint == null ? null : endpoint.toString();
    }

    static synchronized String challenge(Context context, String instance, String destination, long generation) {
        SharedPreferences store = store(context);
        JSONObject row = object(store.getString(REGISTRATION + instance, null));
        if (row == null || !"ready".equals(availableStatus(context, row))) return null;
        String key = proofPrefix(row.optString("connector")) + destination + ":" + generation;
        JSONObject proof = object(store.getString(key, null));
        if (proof == null) return null;
        if (proof.optLong("valid_until") <= System.currentTimeMillis()) {
            store.edit().remove(key).commit();
            return null;
        }
        return object("nonce", proof.optString("nonce"), "expires_at_ms", proof.optLong("expires_at_ms")).toString();
    }

    static synchronized String confirmedDestination(Context context, String instance) {
        JSONObject row = object(store(context).getString(REGISTRATION + instance, null));
        JSONObject revision = row == null ? null : row.optJSONObject("confirmed");
        return revision == null ? null : revision.toString();
    }

    static synchronized String markConfirmed(Context context, String instance, String destination, long generation) {
        SharedPreferences store = store(context);
        String key = REGISTRATION + instance;
        JSONObject row = object(store.getString(key, null));
        if (row == null || !"ready".equals(availableStatus(context, row))) return "Push subscription changed";
        JSONObject revision = row.optJSONObject("confirmed");
        if (revision != null && destination.equals(revision.optString("destination_id"))
                && generation == revision.optLong("generation")) return null;
        String proofKey = proofPrefix(row.optString("connector")) + destination + ":" + generation;
        JSONObject proof = object(store.getString(proofKey, null));
        if (proof == null || proof.optLong("valid_until") <= System.currentTimeMillis()) {
            return "Push challenge no longer available for this subscription";
        }
        try {
            row.put("confirmed", object("destination_id", destination, "generation", generation));
        } catch (JSONException impossible) {
            throw new IllegalStateException("Invalid confirmed push revision");
        }
        if (!store.edit().putString(key, row.toString()).remove(proofKey).commit()) {
            return "Could not save confirmed push subscription";
        }
        changed();
        return null;
    }

    static synchronized String takeTap(Context context) {
        SharedPreferences store = store(context);
        JSONObject tap = object(store.getString(TAP, null));
        if (tap == null) return null;
        if (!store.edit().remove(TAP).commit()) throw new IllegalStateException("Could not consume push tap");
        if (tap.optLong("valid_until") <= System.currentTimeMillis()) return null;
        return object("instance", tap.optString("instance"), "store_id", tap.optString("store_id"),
                "session_id", tap.optString("session_id"),
                "notification_id", tap.optString("notification_id")).toString();
    }

    static synchronized void newEndpoint(Context context, String connector, PushEndpoint endpoint) {
        // The connector supports automatic fallback. Only the distributor the user
        // selected may replace our enrollment capability.
        JSONObject row = registration(store(context), connector);
        if (row == null) return;
        if (endpoint.getTemporary() || !row.optString("distributor").equals(UnifiedPush.getAckDistributor(context))) {
            updateState(context, connector, "unavailable", null);
            return;
        }
        PublicKeySet keys = endpoint.getPubKeySet();
        if (keys == null || !validEndpoint(endpoint.getUrl()) || !PUBLIC_KEY.matcher(keys.getPubKey()).matches()
                || !AUTH.matcher(keys.getAuth()).matches()) {
            updateState(context, connector, "failed", null);
            return;
        }
        updateState(context, connector, "ready", object("endpoint", endpoint.getUrl(),
                "p256dh", keys.getPubKey(), "auth", keys.getAuth()));
    }

    static synchronized void updateState(Context context, String connector, String status, JSONObject endpoint) {
        SharedPreferences store = store(context);
        JSONObject row = registration(store, connector);
        if (row == null || "removed".equals(row.optString("status"))) return;
        String key = REGISTRATION + row.optString("instance");
        JSONObject previous = row.optJSONObject("endpoint");
        SharedPreferences.Editor edit = store.edit();
        if ("unavailable".equals(status)) endpoint = previous;
        boolean rotated = previous != null && !previous.toString().equals(String.valueOf(endpoint));
        if (rotated) clearRecords(context, store, edit, connector);
        JSONObject replacement = object("instance", row.optString("instance"), "connector", connector,
                "distributor", row.optString("distributor"), "status", status, "endpoint", endpoint,
                "confirmed", rotated ? null : row.optJSONObject("confirmed"));
        if (!row.toString().equals(replacement.toString())
                && edit.putString(key, replacement.toString()).commit()) changed();
    }

    static synchronized void receive(Context context, String connector, PushMessage message) {
        // The official library intentionally falls back to plaintext on decrypt failure. Bkpr never does.
        if (!message.getDecrypted()) return;
        SharedPreferences store = store(context);
        JSONObject row = registration(store, connector);
        if (row == null || !"ready".equals(availableStatus(context, row))) return;
        long now = System.currentTimeMillis();
        try {
            JSONObject payload = PushPayload.decode(message.getContent());
            switch (PushPayload.text(payload, "type")) {
                case "enrollment_challenge":
                    if (payload.length() == 5) saveChallenge(store, connector, payload, now);
                    break;
                case "notification":
                    if (payload.length() == 7 && row.has("confirmed")) {
                        showNotification(context, store, row, payload, now);
                    }
                    break;
                case "test":
                    if (payload.length() == 2 && row.has("confirmed")) showTest(context, store, row, payload, now);
                    break;
                default: break;
            }
        } catch (JSONException | CharacterCodingException ignored) {
            // No payload, nonce, subscription or provider exception enters logs or UI.
        }
    }

    private static void saveChallenge(SharedPreferences store, String connector, JSONObject payload, long now)
            throws JSONException {
        String prefix = proofPrefix(connector);
        String key = prefix + PushPayload.identity(payload, "destination_id") + ":"
                + PushPayload.positiveInteger(payload, "generation");
        long expires = PushPayload.positiveInteger(payload, "expires_at_ms");
        if (expires <= now) return;
        JSONObject proof = object("nonce", PushPayload.nonce(payload), "expires_at_ms", expires,
                "valid_until", Math.min(expires, now + PROOF_LIFETIME));
        if (store.contains(key)) return;
        SharedPreferences.Editor edit = store.edit();
        String evicted = trim(store, edit, prefix, now, MAX_PROOFS);
        if (evicted != null) edit.remove(evicted);
        if (edit.putString(key, proof.toString()).commit()) changed();
    }

    private static void showNotification(Context context, SharedPreferences store, JSONObject row,
            JSONObject payload, long now) throws JSONException {
        JSONObject alert = object("connector", row.optString("connector"), "instance", row.optString("instance"),
                "store_id", PushPayload.identity(payload, "store_id"),
                "notification_id", PushPayload.identity(payload, "notification_id"),
                "session_id", PushPayload.identity(payload, "session_id"), "valid_until", now + ALERT_LIFETIME);
        show(context, store, alert, PushPayload.sessionTitle(payload), PushPayload.status(payload), now);
    }

    private static void showTest(Context context, SharedPreferences store, JSONObject row, JSONObject payload,
            long now) throws JSONException {
        JSONObject alert = object("connector", row.optString("connector"), "request_id",
                PushPayload.identity(payload, "request_id"), "valid_until", now + ALERT_LIFETIME);
        show(context, store, alert, "Bkpr notifications", "Test notification", now);
    }

    private static void show(Context context, SharedPreferences store, JSONObject alert, String title,
            String status, long now) {
        if (!notificationsAllowed(context)) return;
        for (Map.Entry<String, ?> entry : store.getAll().entrySet()) {
            if (!entry.getKey().startsWith(ALERT)) continue;
            JSONObject old = object(entry.getValue());
            if (old != null && old.optLong("valid_until") > now
                    && old.optString("connector").equals(alert.optString("connector"))
                    && old.optString("store_id").equals(alert.optString("store_id"))
                    && old.optString("notification_id").equals(alert.optString("notification_id"))
                    && old.optString("request_id").equals(alert.optString("request_id"))) return;
        }
        String token = UUID.randomUUID().toString();
        String key = ALERT + token;
        SharedPreferences.Editor edit = store.edit();
        String evicted = trim(store, edit, ALERT, now, MAX_ALERTS);
        if (evicted != null) edit.remove(evicted);
        if (!edit.putString(key, alert.toString()).commit()) return;
        if (evicted != null) cancel(context, evicted);

        NotificationManager manager = context.getSystemService(NotificationManager.class);
        manager.createNotificationChannel(new NotificationChannel(CHANNEL, "Bkpr notifications",
                NotificationManager.IMPORTANCE_DEFAULT));
        Notification.Builder builder = new Notification.Builder(context, CHANNEL)
                .setSmallIcon(dev.bkpr.foreground.R.drawable.notification_bee)
                .setContentTitle(title).setContentText(status).setAutoCancel(true)
                .setVisibility(Notification.VISIBILITY_PRIVATE).setTimeoutAfter(ALERT_LIFETIME);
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
        SharedPreferences store = store(context);
        JSONObject alert = object(store.getString(ALERT + token, null));
        if (alert == null || alert.optLong("valid_until") <= System.currentTimeMillis()) return false;
        JSONObject row = registration(store, alert.optString("connector"));
        if (row == null || !row.has("confirmed")) return false;
        if (!store.edit().putString(TAP, alert.toString()).commit()) return false;
        changed();
        return true;
    }

    private static void clearRecords(Context context, SharedPreferences store, SharedPreferences.Editor edit,
            String connector) {
        String proofs = proofPrefix(connector);
        for (Map.Entry<String, ?> entry : store.getAll().entrySet()) {
            String name = entry.getKey();
            if (name.startsWith(proofs)) {
                edit.remove(name);
            } else if (name.equals(TAP) || name.startsWith(ALERT)) {
                JSONObject record = object(entry.getValue());
                if (record != null && connector.equals(record.optString("connector"))) {
                    edit.remove(name);
                    if (name.startsWith(ALERT)) cancel(context, name);
                }
            }
        }
    }

    private static SharedPreferences store(Context context) {
        return context.getSharedPreferences("unifiedpush", Context.MODE_PRIVATE);
    }

    private static JSONObject registration(SharedPreferences store, String connector) {
        for (Map.Entry<String, ?> entry : store.getAll().entrySet()) {
            if (!entry.getKey().startsWith(REGISTRATION)) continue;
            JSONObject row = object(entry.getValue());
            if (row != null && connector.equals(row.optString("connector"))) return row;
        }
        return null;
    }

    private static String availableStatus(Context context, JSONObject row) {
        return UnifiedPush.getDistributors(context).contains(row.optString("distributor"))
                ? row.optString("status") : "removed";
    }

    private static String proofPrefix(String connector) { return PROOF + connector + ":"; }

    private static void cancel(Context context, String key) {
        context.getSystemService(NotificationManager.class).cancel(key, 0);
    }

    /** Prune expired records and find one live record to evict for a new admission. */
    private static String trim(SharedPreferences store, SharedPreferences.Editor edit, String prefix,
            long now, int limit) {
        int live = 0;
        String oldest = null;
        long deadline = Long.MAX_VALUE;
        for (Map.Entry<String, ?> entry : store.getAll().entrySet()) {
            String key = entry.getKey();
            if (!key.startsWith(prefix)) continue;
            JSONObject row = object(entry.getValue());
            long expires = row == null ? 0 : row.optLong("valid_until");
            if (expires <= now) {
                edit.remove(key);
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

    private PushBridge() {}
}
