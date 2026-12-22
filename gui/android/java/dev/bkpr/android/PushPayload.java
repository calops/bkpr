package dev.bkpr.android;

import org.json.JSONException;
import org.json.JSONObject;
import org.json.JSONTokener;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.HashSet;
import java.util.Iterator;
import java.util.List;
import java.util.Set;
import java.util.regex.Pattern;

/** Only the host's encrypted wire forms are understood; display text is bounded and sanitized. */
final class PushPayload {
    private static final Pattern NONCE = Pattern.compile("[0-9a-f]{64}");
    private static final Set<String> NOTIFICATION_KEYS = new HashSet<>(Arrays.asList(
            "type", "notification_id", "store_id", "session_id", "session_name",
            "kind", "attention_kind", "destination", "workspace_id", "workspace_name",
            "window_name", "agent_name", "channel_name", "channel_id", "message_id",
            "message_sequence", "message_text"));
    private static final int MAX_TITLE_CODE_POINTS = 128;
    private static final int MAX_BODY_CODE_POINTS = 512;
    private static final int MAX_SUBTEXT_CODE_POINTS = 128;
    private static final int MAX_FIELD_CODE_POINTS = 4096;

    static JSONObject decode(byte[] bytes) throws JSONException, CharacterCodingException {
        if (bytes.length == 0 || bytes.length > 3000) throw new JSONException("Invalid push size");
        JSONTokener tokens = new JSONTokener(StandardCharsets.UTF_8.newDecoder()
                .decode(ByteBuffer.wrap(bytes)).toString());
        Object value = tokens.nextValue();
        if (!(value instanceof JSONObject) || tokens.nextClean() != 0) {
            throw new JSONException("Invalid push object");
        }
        return (JSONObject) value;
    }

    static String text(JSONObject value, String key) throws JSONException {
        Object field = value.get(key);
        if (!(field instanceof String) || ((String) field).isEmpty()) {
            throw new JSONException("Invalid push field");
        }
        return (String) field;
    }

    static String optionalText(JSONObject value, String key) throws JSONException {
        if (!value.has(key) || value.isNull(key)) return null;
        Object field = value.get(key);
        if (!(field instanceof String)) throw new JSONException("Invalid push field");
        String text = (String) field;
        if (text.codePointCount(0, text.length()) > MAX_FIELD_CODE_POINTS) {
            throw new JSONException("Push field too long");
        }
        return text;
    }

    static String identity(JSONObject value, String key) throws JSONException {
        String id = text(value, key);
        if (id.length() > 256 || id.codePoints().anyMatch(Character::isISOControl)) {
            throw new JSONException("Invalid push identity");
        }
        return id;
    }

    static String optionalIdentity(JSONObject value, String key) throws JSONException {
        String id = optionalText(value, key);
        if (id == null) return null;
        if (id.isEmpty() || id.length() > 256 || id.codePoints().anyMatch(Character::isISOControl)) {
            throw new JSONException("Invalid push identity");
        }
        return id;
    }

    static long positiveInteger(JSONObject value, String key) throws JSONException {
        Object field = value.get(key);
        if (!(field instanceof Integer || field instanceof Long) || ((Number) field).longValue() <= 0) {
            throw new JSONException("Invalid push integer");
        }
        return ((Number) field).longValue();
    }

    static String nonce(JSONObject value) throws JSONException {
        String nonce = text(value, "nonce");
        if (!NONCE.matcher(nonce).matches()) throw new JSONException("Invalid proof nonce");
        return nonce;
    }

    static String status(JSONObject value) throws JSONException {
        Object attention = value.get("attention_kind");
        if (attention != JSONObject.NULL && !(attention instanceof String)) {
            throw new JSONException("Invalid attention kind");
        }
        switch (text(value, "kind")) {
            case "attention":
                if ("question".equals(attention)) return "Question needs attention";
                if ("report".equals(attention)) return "Report needs attention";
                return "Needs attention";
            case "error": return "Task reported an error";
            case "idle": return "Task is idle";
            case "done": return "Task done";
            case "all_idle": return "All agents are idle";
            default: throw new JSONException("Unknown push status");
        }
    }

    /** Sanitized notification content and the structurally validated tap destination. */
    static final class NotificationData {
        final String destination;
        final String workspaceId;
        final String channelId;
        final String messageId;
        final long messageSequence;
        final String title;
        final String text;
        final String subText;
        final String bigText;
        /** Styles shared by {@link #text} and {@link #bigText}. */
        final List<NotificationMarkdown.Span> spans;
        final boolean chat;

        NotificationData(String destination, String workspaceId, String channelId,
                String messageId, long messageSequence, String title, String text,
                String subText, String bigText, List<NotificationMarkdown.Span> spans) {
            this.destination = destination;
            this.workspaceId = workspaceId;
            this.channelId = channelId;
            this.messageId = messageId;
            this.messageSequence = messageSequence;
            this.title = title;
            this.text = text;
            this.subText = subText;
            this.bigText = bigText;
            this.spans = spans;
            this.chat = "chat".equals(destination);
        }
    }

    static NotificationData notification(JSONObject payload) throws JSONException {
        if (!"notification".equals(optionalText(payload, "type"))) {
            throw new JSONException("Invalid notification type");
        }
        Iterator<String> keys = payload.keys();
        while (keys.hasNext()) {
            if (!NOTIFICATION_KEYS.contains(keys.next())) {
                throw new JSONException("Unexpected push field");
            }
        }
        identity(payload, "notification_id");
        identity(payload, "store_id");
        identity(payload, "session_id");
        String rawSession = text(payload, "session_name");
        String rawKind = text(payload, "kind");
        boolean aggregate = "all_idle".equals(rawKind);
        String rawStatus = status(payload);
        String destination = optionalText(payload, "destination");
        boolean chat = "chat".equals(destination);
        if (destination != null && !chat && !"workspace".equals(destination)) {
            throw new JSONException("Unknown push destination");
        }
        String workspaceId = optionalIdentity(payload, "workspace_id");
        String channelId = optionalIdentity(payload, "channel_id");
        String messageId = optionalIdentity(payload, "message_id");
        Long messageSequence = null;
        if (payload.has("message_sequence") && !payload.isNull("message_sequence")) {
            messageSequence = positiveInteger(payload, "message_sequence");
        }
        String messageText = optionalText(payload, "message_text");
        if (chat) {
            if (workspaceId == null || channelId == null || messageId == null) {
                throw new JSONException("Incomplete chat destination");
            }
        } else {
            if (channelId != null || messageId != null || messageSequence != null
                    || messageText != null) {
                throw new JSONException("Non-chat notification carries chat fields");
            }
            if (destination == null && payload.has("workspace_id")) {
                throw new JSONException("Legacy notification carries workspace metadata");
            }
        }
        String session = sanitize(rawSession, MAX_TITLE_CODE_POINTS);
        if (session.isEmpty()) session = "Bkpr";
        String agent = sanitize(optionalText(payload, "agent_name"), MAX_TITLE_CODE_POINTS);
        String workspace = sanitize(optionalText(payload, "workspace_name"), MAX_SUBTEXT_CODE_POINTS);
        if (workspace.isEmpty()) workspace = "Unknown workspace";
        String window = sanitize(optionalText(payload, "window_name"), MAX_SUBTEXT_CODE_POINTS);
        String channel = sanitize(optionalText(payload, "channel_name"), MAX_TITLE_CODE_POINTS);
        NotificationMarkdown.Preview message = NotificationMarkdown.project(
                messageText, MAX_BODY_CODE_POINTS);
        String who = agent.isEmpty() ? session : agent;
        String title = chat && !channel.isEmpty()
                ? truncateCodePoints(who + " · " + channel, MAX_TITLE_CODE_POINTS)
                : who;
        String text = message.text.isEmpty() ? rawStatus : message.text;
        String subText = aggregate
                ? truncateCodePoints(session, MAX_SUBTEXT_CODE_POINTS)
                : subText(session, workspace, chat ? null : window);
        return new NotificationData(destination, workspaceId, channelId, messageId,
                messageSequence == null ? 0 : messageSequence, title, text, subText, text,
                message.spans);
    }

    static void addAlertDestination(JSONObject alert, NotificationData data) throws JSONException {
        if (data.destination != null) alert.put("destination", data.destination);
        if (data.workspaceId != null) alert.put("workspace_id", data.workspaceId);
        if (data.chat) {
            alert.put("channel_id", data.channelId);
            alert.put("message_id", data.messageId);
            if (data.messageSequence > 0) alert.put("message_sequence", data.messageSequence);
        }
    }

    /** Reconstruct one tap reference from app-private alert metadata, rejecting malformed tags. */
    static JSONObject tap(JSONObject alert) throws JSONException {
        JSONObject result = new JSONObject();
        result.put("instance", text(alert, "instance"));
        result.put("store_id", identity(alert, "store_id"));
        result.put("session_id", identity(alert, "session_id"));
        result.put("notification_id", identity(alert, "notification_id"));
        String destination = optionalText(alert, "destination");
        if (destination == null
                && (alert.has("workspace_id") || alert.has("channel_id") || alert.has("message_id")
                    || (alert.has("message_sequence") && !alert.isNull("message_sequence")))) {
            throw new JSONException("Legacy tap carries destination fields");
        }
        if (destination != null) {
            if (!"chat".equals(destination) && !"workspace".equals(destination)) {
                throw new JSONException("Unknown push destination");
            }
            result.put("destination", destination);
            String workspace = optionalIdentity(alert, "workspace_id");
            if (workspace != null) result.put("workspace_id", workspace);
            String channel = optionalIdentity(alert, "channel_id");
            String message = optionalIdentity(alert, "message_id");
            if ("chat".equals(destination)) {
                if (workspace == null || channel == null || message == null) {
                    throw new JSONException("Incomplete chat tap");
                }
                result.put("channel_id", channel);
                result.put("message_id", message);
                if (alert.has("message_sequence") && !alert.isNull("message_sequence")) {
                    result.put("message_sequence", positiveInteger(alert, "message_sequence"));
                }
            } else if (channel != null || message != null
                    || (alert.has("message_sequence") && !alert.isNull("message_sequence"))) {
                throw new JSONException("Workspace tap carries chat fields");
            }
        }
        return result;
    }

    static String sanitize(String raw, int maxCodePoints) {
        if (raw == null || raw.isEmpty() || maxCodePoints <= 0) return "";
        DisplayText out = new DisplayText();
        out.append(raw);
        return truncateCodePoints(out.toString(), maxCodePoints);
    }

    /** Single-line display text without control or format characters, however it is assembled. */
    static final class DisplayText {
        private final StringBuilder out = new StringBuilder();
        private boolean pendingSpace;

        void append(String raw) {
            for (int index = 0; index < raw.length(); ) {
                int code = raw.codePointAt(index);
                index += Character.charCount(code);
                if (Character.isWhitespace(code) || Character.isSpaceChar(code)) {
                    if (out.length() > 0) pendingSpace = true;
                    continue;
                }
                if (Character.isISOControl(code) || Character.getType(code) == Character.FORMAT) {
                    continue;
                }
                if (pendingSpace) {
                    out.append(' ');
                    pendingSpace = false;
                }
                out.appendCodePoint(code);
            }
        }

        /** Visible UTF-16 length, excluding a trailing space not yet followed by text. */
        int length() { return out.length(); }

        char charAt(int index) { return out.charAt(index); }

        /** The last appended character, a space if one is pending, or an empty string. */
        String lastCharacter() {
            if (pendingSpace) return " ";
            return out.length() == 0 ? "" : out.substring(out.length() - 1);
        }

        @Override public String toString() { return out.toString(); }
    }

    static String truncateCodePoints(String value, int maxCodePoints) {
        if (value == null || value.isEmpty() || maxCodePoints <= 0) return "";
        if (value.codePointCount(0, value.length()) <= maxCodePoints) return value;
        if (maxCodePoints == 1) return "…";
        int end = value.offsetByCodePoints(0, maxCodePoints - 1);
        return value.substring(0, end) + "…";
    }

    private static String subText(String session, String workspace, String extra) {
        StringBuilder builder = new StringBuilder(session).append(" · ").append(workspace);
        if (extra != null && !extra.isEmpty() && !extra.equals(session) && !extra.equals(workspace)) {
            builder.append(" · ").append(extra);
        }
        return truncateCodePoints(builder.toString(), MAX_SUBTEXT_CODE_POINTS);
    }

    private PushPayload() {}
}
