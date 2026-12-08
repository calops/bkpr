package dev.bkpr.android;

import org.unifiedpush.android.connector.FailedReason;
import org.unifiedpush.android.connector.PushService;
import org.unifiedpush.android.connector.data.PushEndpoint;
import org.unifiedpush.android.connector.data.PushMessage;

/** Internal callbacks from the official UnifiedPush Android receiver. */
public final class BkprPushService extends PushService {
    @Override public void onNewEndpoint(PushEndpoint endpoint, String instance) {
        PushBridge.newEndpoint(this, instance, endpoint);
    }

    @Override public void onMessage(PushMessage message, String instance) {
        PushBridge.receive(this, instance, message);
    }

    @Override public void onRegistrationFailed(FailedReason reason, String instance) {
        PushBridge.updateState(this, instance, "failed", null);
    }

    @Override public void onUnregistered(String instance) {
        PushBridge.updateState(this, instance, "removed", null);
    }

    @Override public void onTempUnavailable(String instance) {
        PushBridge.updateState(this, instance, "unavailable", null);
    }
}
