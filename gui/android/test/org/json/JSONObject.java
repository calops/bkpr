package org.json;

import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.Map;

/** Minimal deterministic test-only JSONObject; production uses Android's platform org.json. */
public class JSONObject {
    public static final Object NULL = new Object() {
        @Override public String toString() { return "null"; }
    };

    private final Map<String, Object> values = new LinkedHashMap<>();

    public JSONObject() {}

    public JSONObject(String source) throws JSONException {
        Object parsed = new JSONTokener(source).nextValue();
        if (!(parsed instanceof JSONObject)) throw new JSONException("Not an object");
        JSONObject other = (JSONObject) parsed;
        Iterator<String> keys = other.keys();
        while (keys.hasNext()) {
            String key = keys.next();
            values.put(key, other.get(key));
        }
    }

    public JSONObject put(String key, Object value) throws JSONException {
        if (key == null) throw new JSONException("Null key");
        if (value == null) values.remove(key);
        else values.put(key, value);
        return this;
    }

    public boolean has(String key) { return values.containsKey(key); }

    public Object remove(String key) { return values.remove(key); }

    public boolean isNull(String key) {
        return !values.containsKey(key) || values.get(key) == NULL || values.get(key) == null;
    }

    public Object get(String key) throws JSONException {
        if (!values.containsKey(key)) throw new JSONException("Missing key: " + key);
        Object value = values.get(key);
        return value == null ? NULL : value;
    }

    public String getString(String key) throws JSONException {
        Object value = get(key);
        if (!(value instanceof String)) throw new JSONException("Not a string: " + key);
        return (String) value;
    }

    public String optString(String key) {
        Object value = values.get(key);
        return value == null || value == NULL ? "" : String.valueOf(value);
    }

    public long optLong(String key) { return optLong(key, 0); }

    public long optLong(String key, long fallback) {
        Object value = values.get(key);
        if (value instanceof Number) return ((Number) value).longValue();
        if (value instanceof String) {
            try { return Long.parseLong((String) value); } catch (NumberFormatException ignored) { return fallback; }
        }
        return fallback;
    }

    public JSONObject optJSONObject(String key) {
        Object value = values.get(key);
        return value instanceof JSONObject ? (JSONObject) value : null;
    }

    public Iterator<String> keys() { return values.keySet().iterator(); }

    public int length() { return values.size(); }

    @Override public String toString() {
        StringBuilder builder = new StringBuilder("{");
        boolean first = true;
        for (Map.Entry<String, Object> entry : values.entrySet()) {
            if (!first) builder.append(',');
            first = false;
            builder.append(quote(entry.getKey())).append(':').append(render(entry.getValue()));
        }
        return builder.append('}').toString();
    }

    private static String render(Object value) {
        if (value == null || value == NULL) return "null";
        if (value instanceof JSONObject) return value.toString();
        if (value instanceof Number || value instanceof Boolean) return value.toString();
        return quote(String.valueOf(value));
    }

    static String quote(String value) {
        StringBuilder out = new StringBuilder("\"");
        for (int index = 0; index < value.length(); index++) {
            char ch = value.charAt(index);
            switch (ch) {
                case '"': out.append("\\\""); break;
                case '\\': out.append("\\\\"); break;
                case '\n': out.append("\\n"); break;
                case '\r': out.append("\\r"); break;
                case '\t': out.append("\\t"); break;
                default:
                    if (ch < 0x20) out.append(String.format("\\u%04x", (int) ch));
                    else out.append(ch);
            }
        }
        return out.append('"').toString();
    }
}
