//! Validation of links authored in chat posts.

const MAX_LINK_BYTES: usize = 4096;

/// Validate an authored chat link for external platform activation.
///
/// Only `http` and `https` URLs with a host and without credentials, whitespace,
/// control characters, backslashes or bidirectional overrides are accepted. The
/// canonical serialized URL is returned; this never fetches or executes the link.
pub fn external_link_url(key: &str) -> Option<String> {
    if key.is_empty() || key.len() > MAX_LINK_BYTES {
        return None;
    }
    if key.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || c == '\\'
            || matches!(
                c,
                '\u{061c}'
                    | '\u{200b}'
                    | '\u{200e}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            )
    }) {
        return None;
    }
    let url = url::Url::parse(key).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let scheme_end = key.find(':')?;
    let rest = key.get(scheme_end..)?.strip_prefix("://")?;
    if rest.split(['/', '?', '#']).next().is_none_or(str::is_empty) {
        return None;
    }
    Some(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_links_allow_only_http_and_https_urls() {
        assert_eq!(
            external_link_url("https://example.test/checks/303?view=1#result").as_deref(),
            Some("https://example.test/checks/303?view=1#result")
        );
        assert_eq!(
            external_link_url("http://example.test:8080/path").as_deref(),
            Some("http://example.test:8080/path")
        );
        assert_eq!(
            external_link_url("HTTPS://Example.Test/Path").as_deref(),
            Some("https://example.test/Path")
        );
        assert_eq!(
            external_link_url("https://[2606:4700:4700::1111]/status").as_deref(),
            Some("https://[2606:4700:4700::1111]/status")
        );
    }

    #[test]
    fn external_links_reject_unsafe_or_malformed_targets() {
        for target in [
            "",
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "file:///etc/passwd",
            "content://com.example/secret",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "mailto:someone@example.test",
            "intent://example.test/#Intent;scheme=https;end",
            "bkpr-inline:post:0",
            "https://user@example.test/path",
            "https://user:password@example.test/path",
            "http://",
            "http:example.test/path",
            "https:///missing-host",
            "//example.test/path",
            "/relative/path",
            "example.test/path",
            "https://example.test/a b",
            "https://example.test/a\nb",
            "https://example.test/a\u{0}b",
            "https://example.test/a\\b",
            "https://example.test/\u{202e}gnp.exe",
            "https://example.test:99999/path",
            &format!("https://example.test/{}", "a".repeat(MAX_LINK_BYTES)),
        ] {
            assert_eq!(external_link_url(target), None, "{target:?}");
        }
    }
}
