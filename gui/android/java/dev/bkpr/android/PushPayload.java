package dev.bkpr.android;

import org.json.JSONException;
import org.json.JSONObject;
import org.json.JSONTokener;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.StandardCharsets;
import java.util.regex.Pattern;

/** Only the host's three encrypted wire forms are understood; no arbitrary display text. */
final class PushPayload {
    private static final Pattern NONCE = Pattern.compile("[0-9a-f]{64}");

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

    static String identity(JSONObject value, String key) throws JSONException {
        String id = text(value, key);
        if (id.length() > 256 || id.codePoints().anyMatch(Character::isISOControl)) {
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

    static String sessionTitle(JSONObject value) throws JSONException {
        String text = text(value, "session_name");
        StringBuilder safe = new StringBuilder();
        text.codePoints().filter(code -> !Character.isISOControl(code)
                && Character.getType(code) != Character.FORMAT
                && Character.getType(code) != Character.LINE_SEPARATOR
                && Character.getType(code) != Character.PARAGRAPH_SEPARATOR)
                .limit(96).forEach(safe::appendCodePoint);
        String title = safe.toString().trim();
        return title.isEmpty() ? "Bkpr" : title;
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

    private PushPayload() {}
}
