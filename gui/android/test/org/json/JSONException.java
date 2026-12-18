package org.json;

/** Minimal deterministic test-only JSON exception matching Android's constructor. */
public class JSONException extends Exception {
    public JSONException(String message) { super(message); }
}
