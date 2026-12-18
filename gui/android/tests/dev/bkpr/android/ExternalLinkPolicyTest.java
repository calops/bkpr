package dev.bkpr.android;

public final class ExternalLinkPolicyTest {
    private static void require(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    private static String repeat(char c, int count) {
        StringBuilder value = new StringBuilder(count);
        for (int i = 0; i < count; i++) value.append(c);
        return value.toString();
    }

    public static void main(String[] args) {
        require("https://example.test/checks/303?view=1#result".equals(
                ExternalLinkPolicy.externalLink("https://example.test/checks/303?view=1#result")),
                "https URL was not preserved");
        require("http://example.test:8080/path".equals(
                ExternalLinkPolicy.externalLink("http://example.test:8080/path")),
                "http URL was not preserved");
        require("HTTPS://Example.Test/Path".equals(
                ExternalLinkPolicy.externalLink("HTTPS://Example.Test/Path")),
                "uppercase scheme should be accepted");
        for (String target : new String[]{
                null, "", "javascript:alert(1)", "JAVASCRIPT:alert(1)",
                "file:///etc/passwd", "content://com.example/secret",
                "data:text/html,<script>alert(1)</script>", "mailto:someone@example.test",
                "intent://example.test/#Intent;scheme=https;end", "bkpr-inline:post:0",
                "https://user@example.test/path", "https://user:password@example.test/path",
                "http://", "https:///missing-host", "//example.test/path", "/relative/path",
                "example.test/path", "https://example.test/a b", "https://example.test/a\\b",
                "https://example.test/a\nb", "https://example.test/a\u0000b",
                "https://example.test/" + repeat('a', 4096)
        }) {
            require(ExternalLinkPolicy.externalLink(target) == null,
                    "unsafe target should be rejected: " + target);
        }
        System.out.println("ExternalLinkPolicyTest passed");
    }
}
