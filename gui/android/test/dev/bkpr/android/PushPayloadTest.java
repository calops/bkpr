package dev.bkpr.android;

import org.json.JSONException;
import org.json.JSONObject;

/** Deterministic JVM tests for Android push payload formatting and tap alert metadata. */
public final class PushPayloadTest {
    private static void expect(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    private interface Throwing {
        void run() throws Exception;
    }

    private static void rejects(String label, Throwing action) {
        try {
            action.run();
        } catch (JSONException expected) {
            return;
        } catch (Exception other) {
            throw new AssertionError("Expected rejection: " + label, other);
        }
        throw new AssertionError("Expected rejection: " + label);
    }

    private static JSONObject base() {
        try {
            return new JSONObject()
                    .put("type", "notification")
                    .put("notification_id", "notification-id")
                    .put("store_id", "store-id")
                    .put("session_id", "session-id")
                    .put("session_name", "Main Session")
                    .put("kind", "attention")
                    .put("attention_kind", JSONObject.NULL);
        } catch (JSONException impossible) {
            throw new IllegalStateException(impossible);
        }
    }

    private static JSONObject without(JSONObject value, String key) {
        value.remove(key);
        return value;
    }

    private static JSONObject chat() {
        try {
            return base()
                    .put("destination", "chat")
                    .put("workspace_id", "workspace-id")
                    .put("workspace_name", "Work Space")
                    .put("agent_name", "Agent Name")
                    .put("channel_name", "#desk")
                    .put("channel_id", "channel-id")
                    .put("message_id", "message-id")
                    .put("message_sequence", 7)
                    .put("message_text", "Please review the report");
        } catch (JSONException impossible) {
            throw new IllegalStateException(impossible);
        }
    }

    private static String spaces(int count) {
        StringBuilder value = new StringBuilder();
        for (int i = 0; i < count; i++) value.append(' ');
        return value.toString();
    }

    private static void chatPresentation() throws Exception {
        PushPayload.NotificationData data = PushPayload.notification(chat());
        expect(data.chat, "chat destination");
        expect(data.destination.equals("chat"), "destination");
        expect(data.workspaceId.equals("workspace-id"), "workspace id");
        expect(data.channelId.equals("channel-id"), "channel id");
        expect(data.messageId.equals("message-id"), "message id");
        expect(data.messageSequence == 7, "message sequence");
        expect(data.title.equals("Agent Name · #desk"), "title: " + data.title);
        expect(data.text.equals("Please review the report"), "text: " + data.text);
        expect(data.subText.equals("Main Session · Work Space"), "subText: " + data.subText);
        expect(data.bigText.equals(data.text), "bigText");

        JSONObject plain = chat()
                .put("workspace_name", " Work\n\t\u202eSpace ")
                .put("agent_name", "Ag\u001bent")
                .put("channel_name", "#de\u200esk")
                .put("message_text", "  Hello\u001b[31m\n\t world  ");
        PushPayload.NotificationData sanitized = PushPayload.notification(plain);
        expect(sanitized.title.equals("Agent · #desk"), "sanitized title: " + sanitized.title);
        expect(sanitized.text.equals("Hello[31m world"), "sanitized text: " + sanitized.text);
        expect(sanitized.subText.equals("Main Session · Work Space"), "sanitized subText: " + sanitized.subText);

        StringBuilder longAgent = new StringBuilder();
        StringBuilder longMessage = new StringBuilder();
        for (int i = 0; i < 600; i++) {
            longAgent.append("界");
            longMessage.append("é");
        }
        JSONObject truncated = chat()
                .put("agent_name", longAgent.toString())
                .put("message_text", longMessage.toString());
        PushPayload.NotificationData limited = PushPayload.notification(truncated);
        expect(limited.title.endsWith("…"), "truncated title ellipsis");
        expect(limited.title.codePointCount(0, limited.title.length()) <= 128, "title bound");
        expect(limited.text.endsWith("…"), "truncated body ellipsis");
        expect(limited.text.codePointCount(0, limited.text.length()) <= 512, "body bound");
        expect(limited.subText.codePointCount(0, limited.subText.length()) <= 128, "subtext bound");

        JSONObject fallback = base()
                .put("destination", "chat")
                .put("workspace_id", "workspace-id")
                .put("channel_id", "channel-id")
                .put("message_id", "message-id");
        PushPayload.NotificationData minimal = PushPayload.notification(fallback);
        expect(minimal.title.equals("Main Session"), "fallback title: " + minimal.title);
        expect(minimal.subText.equals("Main Session · Unknown workspace"), "fallback subtext: " + minimal.subText);
        expect(minimal.text.equals("Needs attention"), "fallback status: " + minimal.text);

        JSONObject aggregate = base()
                .put("destination", "workspace")
                .put("kind", "all_idle");
        PushPayload.NotificationData idle = PushPayload.notification(aggregate);
        expect(!idle.chat, "aggregate is not chat");
        expect(idle.title.equals("Main Session"), "aggregate title: " + idle.title);
        expect(idle.text.equals("All agents are idle"), "aggregate text: " + idle.text);
        expect(idle.subText.equals("Main Session"), "aggregate subText: " + idle.subText);
        expect("workspace".equals(idle.destination), "aggregate destination");

        JSONObject workspace = base()
                .put("destination", "workspace")
                .put("workspace_id", "workspace-id")
                .put("workspace_name", "Work Space")
                .put("window_name", "Window")
                .put("agent_name", "Agent Name")
                .put("kind", "done")
                .put("attention_kind", JSONObject.NULL);
        PushPayload.NotificationData pane = PushPayload.notification(workspace);
        expect(!pane.chat, "pane destination");
        expect(pane.title.equals("Agent Name"), "pane title: " + pane.title);
        expect(pane.text.equals("Task done"), "pane text: " + pane.text);
        expect(pane.subText.equals("Main Session · Work Space · Window"), "pane subText: " + pane.subText);

        JSONObject decoded = PushPayload.decode(
                chat().toString().getBytes(java.nio.charset.StandardCharsets.UTF_8));
        PushPayload.NotificationData roundTrip = PushPayload.notification(decoded);
        expect(roundTrip.destination.equals("chat"), "decoded destination");
        expect(roundTrip.text.equals("Please review the report"), "decoded text");

        StringBuilder unicodeAgent = new StringBuilder();
        StringBuilder unicodeMessage = new StringBuilder();
        for (int i = 0; i < 135; i++) unicodeAgent.append("😀");
        for (int i = 0; i < 513; i++) unicodeMessage.append("😀");
        JSONObject unicode = chat()
                .put("agent_name", unicodeAgent.toString())
                .put("message_text", unicodeMessage.toString());
        byte[] encoded = unicode.toString().getBytes(java.nio.charset.StandardCharsets.UTF_8);
        expect(encoded.length <= 3000, "bounded unicode payload fits: " + encoded.length);
        PushPayload.NotificationData unicodeData = PushPayload.notification(PushPayload.decode(encoded));
        expect(unicodeData.title.endsWith("…"), "unicode title ellipsis");
        expect(unicodeData.title.codePointCount(0, unicodeData.title.length()) <= 128,
                "unicode title bound");
        expect(unicodeData.text.endsWith("…"), "unicode body ellipsis");
        expect(unicodeData.text.codePointCount(0, unicodeData.text.length()) <= 512,
                "unicode body bound");
        String json = new String(encoded, java.nio.charset.StandardCharsets.UTF_8);
        byte[] exact = (json + spaces(3000 - encoded.length))
                .getBytes(java.nio.charset.StandardCharsets.UTF_8);
        expect(exact.length == 3000, "exact payload size");
        expect(PushPayload.notification(PushPayload.decode(exact)).chat, "3000-byte decode");
        byte[] oversized = (json + spaces(3001 - encoded.length))
                .getBytes(java.nio.charset.StandardCharsets.UTF_8);
        expect(oversized.length == 3001, "oversized payload size");
        rejects("3001-byte payload", () -> PushPayload.decode(oversized));

        JSONObject legacy = base();
        PushPayload.NotificationData old = PushPayload.notification(legacy);
        expect(old.destination == null, "legacy destination stays absent");
        expect(old.title.equals("Main Session"), "legacy title");
        expect(old.subText.equals("Main Session · Unknown workspace"), "legacy subtext");
    }

    private static void markdownPresentation() throws Exception {
        PushPayload.NotificationData data = PushPayload.notification(chat()
                .put("agent_name", "**Agent**")
                .put("message_text", "**Ready**:\n`make` [docs](https://example.org)"));
        expect(data.title.equals("**Agent** · #desk"), "labels are not Markdown: " + data.title);
        expect(data.text.equals("Ready: make docs"), "readable body: " + data.text);
        expect(data.bigText.equals(data.text), "expanded body");
        expect(data.spans.size() == 2, "body styles");
        expect(PushPayload.notification(without(chat(), "message_text")).spans.isEmpty(), "status has no styles");
        String longBody = "**" + String.join("", java.util.Collections.nCopies(600, "é")) + "**";
        PushPayload.NotificationData limited = PushPayload.notification(chat().put("message_text", longBody));
        expect(limited.text.startsWith("é") && limited.text.codePointCount(0, limited.text.length()) == 512
                && limited.spans.size() == 1, "Markdown is projected before truncation");
    }

    private static void rejections() {
        rejects("unknown key", () -> PushPayload.notification(chat().put("attachments", "secret")));
        rejects("unknown destination", () -> PushPayload.notification(chat().put("destination", "pane")));
        rejects("chat empty channel", () -> PushPayload.notification(chat().put("channel_id", "")));
        rejects("chat missing channel identity", () -> PushPayload.notification(without(chat(), "channel_id")));
        rejects("chat missing message identity", () -> PushPayload.notification(without(chat(), "message_id")));
        rejects("chat missing workspace identity", () -> PushPayload.notification(without(chat(), "workspace_id")));
        rejects("legacy null workspace", () -> PushPayload.notification(base()
                .put("workspace_id", JSONObject.NULL)));
        rejects("workspace with message text", () -> PushPayload.notification(base()
                .put("destination", "workspace").put("message_text", "not allowed")));
        rejects("legacy with workspace metadata", () -> PushPayload.notification(base()
                .put("workspace_id", "workspace-id")));
        rejects("legacy with chat metadata", () -> PushPayload.notification(base()
                .put("channel_id", "channel-id")));
        rejects("unknown kind", () -> PushPayload.notification(chat().put("kind", "working")));
        rejects("non-string name", () -> PushPayload.notification(chat().put("agent_name", 7)));
        rejects("oversized field", () -> {
            StringBuilder huge = new StringBuilder();
            for (int i = 0; i < 5000; i++) huge.append('a');
            PushPayload.notification(chat().put("agent_name", huge.toString()));
        });
    }

    private static void alertAndTapRouting() throws JSONException {
        PushPayload.NotificationData data = PushPayload.notification(chat());
        JSONObject alert = new JSONObject()
                .put("connector", "connector-id")
                .put("instance", "instance-id")
                .put("store_id", "store-id")
                .put("session_id", "session-id")
                .put("notification_id", "notification-id")
                .put("valid_until", 999L);
        PushPayload.addAlertDestination(alert, data);
        expect("chat".equals(alert.optString("destination")), "alert chat destination");
        expect("workspace-id".equals(alert.optString("workspace_id")), "alert workspace");
        expect("channel-id".equals(alert.optString("channel_id")), "alert channel");
        expect("message-id".equals(alert.optString("message_id")), "alert message");
        expect(alert.optLong("message_sequence") == 7L, "alert sequence");
        expect(!alert.has("message_text"), "alert must not retain message body");

        JSONObject tap = PushPayload.tap(alert);
        expect("instance-id".equals(tap.optString("instance")), "tap instance");
        expect("store-id".equals(tap.optString("store_id")), "tap store");
        expect("session-id".equals(tap.optString("session_id")), "tap session");
        expect("notification-id".equals(tap.optString("notification_id")), "tap notification");
        expect("chat".equals(tap.optString("destination")), "tap chat destination");
        expect("workspace-id".equals(tap.optString("workspace_id")), "tap workspace");
        expect("channel-id".equals(tap.optString("channel_id")), "tap channel");
        expect("message-id".equals(tap.optString("message_id")), "tap message");
        expect(tap.optLong("message_sequence") == 7L, "tap sequence");

        JSONObject pane = base()
                .put("destination", "workspace")
                .put("workspace_id", "workspace-id")
                .put("workspace_name", "Work Space")
                .put("agent_name", "Agent Name")
                .put("kind", "done");
        PushPayload.NotificationData paneData = PushPayload.notification(pane);
        JSONObject paneAlert = new JSONObject()
                .put("instance", "instance-id")
                .put("store_id", "store-id")
                .put("session_id", "session-id")
                .put("notification_id", "notification-id");
        PushPayload.addAlertDestination(paneAlert, paneData);
        JSONObject paneTap = PushPayload.tap(paneAlert);
        expect("workspace".equals(paneTap.optString("destination")), "pane tap destination");
        expect("workspace-id".equals(paneTap.optString("workspace_id")), "pane tap workspace");
        expect(!paneTap.has("channel_id") && !paneTap.has("message_id"), "pane tap carries no chat fields");

        JSONObject legacy = base();
        JSONObject legacyAlert = new JSONObject()
                .put("instance", "instance-id")
                .put("store_id", "store-id")
                .put("session_id", "session-id")
                .put("notification_id", "notification-id");
        PushPayload.addAlertDestination(legacyAlert, PushPayload.notification(legacy));
        expect(!legacyAlert.has("destination"), "legacy alert keeps absent destination");
        expect(!legacyAlert.has("workspace_id") && !legacyAlert.has("channel_id")
                && !legacyAlert.has("message_id"), "legacy alert stores no invented destination fields");
        JSONObject legacyTap = PushPayload.tap(legacyAlert);
        expect(!legacyTap.has("destination"), "legacy tap omits destination");

        rejects("chat alert empty channel", () -> PushPayload.tap(
                new JSONObject(alert.toString()).put("channel_id", "")));
        rejects("chat alert missing channel", () -> PushPayload.tap(
                without(new JSONObject(alert.toString()), "channel_id")));
        rejects("chat alert missing message", () -> PushPayload.tap(
                without(new JSONObject(alert.toString()), "message_id")));
        rejects("chat alert missing workspace", () -> PushPayload.tap(
                without(new JSONObject(alert.toString()), "workspace_id")));
        rejects("workspace alert with message id", () -> PushPayload.tap(
                paneAlert.put("message_id", "message-id")));
        rejects("legacy alert with workspace metadata", () -> PushPayload.tap(
                new JSONObject(legacyAlert.toString()).put("workspace_id", "workspace-id")));
    }

    public static void main(String[] args) throws Exception {
        chatPresentation();
        markdownPresentation();
        rejections();
        alertAndTapRouting();
        System.out.println("PushPayloadTest: ok");
    }
}
