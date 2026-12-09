package dev.bkpr.android;

import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Context;
import java.nio.ByteBuffer;
import java.nio.CharBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;

final class ClipboardBridge {
    private ClipboardBridge() {}

    static ClipData snapshot(Context context) {
        return manager(context).getPrimaryClip();
    }

    static String[] formats(ClipData clip) throws CharacterCodingException {
        ClipDescription description = clip.getDescription();
        int count = description.getMimeTypeCount();
        if (count > 128) throw new IllegalArgumentException("Too many clipboard formats");
        String[] result = new String[count];
        for (int i = 0; i < count; i++) {
            String mime = description.getMimeType(i);
            validate(mime);
            result[i] = mime;
        }
        return result;
    }

    static byte[] representation(ClipData clip, boolean html, int maximum) throws CharacterCodingException {
        if (clip.getItemCount() != 1) return null;
        ClipData.Item item = clip.getItemAt(0);
        CharSequence text = html ? item.getHtmlText() : item.getText();
        if (text == null) return null;
        if (text.length() > maximum) throw new IllegalArgumentException("Clipboard representation exceeds transfer limit");
        ByteBuffer encoded = encoder().encode(CharBuffer.wrap(text));
        if (encoded.remaining() > maximum) throw new IllegalArgumentException("Clipboard representation exceeds transfer limit");
        byte[] result = new byte[encoded.remaining()];
        encoded.get(result);
        return result;
    }

    static void replace(Context context, String plain, String html, String[] formats) {
        ClipDescription description = new ClipDescription("bkpr", formats);
        ClipData.Item item = html == null ? new ClipData.Item(plain) : new ClipData.Item(plain, html);
        manager(context).setPrimaryClip(new ClipData(description, item));
    }

    private static ClipboardManager manager(Context context) {
        ClipboardManager manager = context.getSystemService(ClipboardManager.class);
        if (manager == null) throw new IllegalStateException("Android clipboard service unavailable");
        return manager;
    }

    private static java.nio.charset.CharsetEncoder encoder() {
        return StandardCharsets.UTF_8.newEncoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT);
    }

    private static void validate(String text) throws CharacterCodingException {
        for (int i = 0; i < text.length(); i++) {
            char current = text.charAt(i);
            if (Character.isHighSurrogate(current)) {
                if (++i >= text.length() || !Character.isLowSurrogate(text.charAt(i))) {
                    throw new CharacterCodingException();
                }
            } else if (Character.isLowSurrogate(current)) {
                throw new CharacterCodingException();
            }
        }
    }
}
