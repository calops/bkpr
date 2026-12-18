package dev.bkpr.android;

import java.net.URI;
import java.net.URISyntaxException;

/** Validates an authored chat link before handing it to an external Android intent. */
final class ExternalLinkPolicy {
    private static final int MAX_LINK_BYTES = 4096;

    private ExternalLinkPolicy() {}

    /** Returns one validated ASCII-serialized http/https URL, or null when the target is rejected. */
    static String externalLink(String raw) {
        if (raw == null || raw.isEmpty() || raw.length() > MAX_LINK_BYTES) return null;
        for (int i = 0; i < raw.length(); i++) {
            char c = raw.charAt(i);
            if (c <= 0x20 || c == 0x7f || c == '\\') return null;
        }
        try {
            URI uri = new URI(raw);
            String scheme = uri.getScheme();
            if (scheme == null
                    || !(scheme.equalsIgnoreCase("http") || scheme.equalsIgnoreCase("https"))) {
                return null;
            }
            if (uri.isOpaque() || uri.getHost() == null || uri.getHost().isEmpty()
                    || uri.getRawUserInfo() != null) {
                return null;
            }
            int port = uri.getPort();
            if (port < -1 || port > 65535) return null;
            return uri.toASCIIString();
        } catch (URISyntaxException | IllegalArgumentException invalid) {
            return null;
        }
    }
}
