package org.json;

/** Minimal deterministic test-only JSONTokener; production uses Android's platform org.json. */
public final class JSONTokener {
    private final String input;
    private int index;

    public JSONTokener(String input) { this.input = input; }

    public Object nextValue() throws JSONException {
        skipSpace();
        if (index >= input.length()) throw new JSONException("Unexpected end");
        char ch = input.charAt(index);
        if (ch == '{') return object();
        if (ch == '"') return string();
        if (input.startsWith("true", index)) { index += 4; return Boolean.TRUE; }
        if (input.startsWith("false", index)) { index += 5; return Boolean.FALSE; }
        if (input.startsWith("null", index)) { index += 4; return JSONObject.NULL; }
        return number();
    }

    public char nextClean() {
        skipSpace();
        return index >= input.length() ? 0 : input.charAt(index);
    }

    private JSONObject object() throws JSONException {
        JSONObject result = new JSONObject();
        index++;
        skipSpace();
        if (index < input.length() && input.charAt(index) == '}') { index++; return result; }
        while (true) {
            skipSpace();
            if (index >= input.length() || input.charAt(index) != '"') throw new JSONException("Expected key");
            String key = string();
            skipSpace();
            if (index >= input.length() || input.charAt(index) != ':') throw new JSONException("Expected colon");
            index++;
            result.put(key, nextValue());
            skipSpace();
            if (index >= input.length()) throw new JSONException("Unterminated object");
            char ch = input.charAt(index++);
            if (ch == '}') return result;
            if (ch != ',') throw new JSONException("Expected comma");
        }
    }

    private String string() throws JSONException {
        index++;
        StringBuilder out = new StringBuilder();
        while (index < input.length()) {
            char ch = input.charAt(index++);
            if (ch == '"') return out.toString();
            if (ch != '\\') { out.append(ch); continue; }
            if (index >= input.length()) throw new JSONException("Bad escape");
            char escaped = input.charAt(index++);
            switch (escaped) {
                case '"': out.append('"'); break;
                case '\\': out.append('\\'); break;
                case '/': out.append('/'); break;
                case 'b': out.append('\b'); break;
                case 'f': out.append('\f'); break;
                case 'n': out.append('\n'); break;
                case 'r': out.append('\r'); break;
                case 't': out.append('\t'); break;
                case 'u':
                    if (index + 4 > input.length()) throw new JSONException("Bad unicode escape");
                    out.append((char) Integer.parseInt(input.substring(index, index + 4), 16));
                    index += 4;
                    break;
                default: throw new JSONException("Bad escape");
            }
        }
        throw new JSONException("Unterminated string");
    }

    private Object number() throws JSONException {
        int start = index;
        while (index < input.length() && "-+0123456789.eE".indexOf(input.charAt(index)) >= 0) index++;
        String value = input.substring(start, index);
        try {
            if (value.indexOf('.') >= 0 || value.indexOf('e') >= 0 || value.indexOf('E') >= 0) {
                return Double.valueOf(value);
            }
            long parsed = Long.parseLong(value);
            return parsed == (int) parsed ? Integer.valueOf((int) parsed) : Long.valueOf(parsed);
        } catch (NumberFormatException error) {
            throw new JSONException("Bad number");
        }
    }

    private void skipSpace() {
        while (index < input.length() && Character.isWhitespace(input.charAt(index))) index++;
    }
}
