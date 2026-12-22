/// Accept a provider URL that is safe to open and to display as a link target.
///
/// Requires `https`, a plain host with an optional port, at most 4096 bytes and no
/// credentials, whitespace, control or text-direction characters. Returns the URL unchanged.
pub fn safe_link(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = if let Some((host, port)) = authority.split_once(':') {
        port.parse::<u16>().ok().filter(|port| *port != 0)?;
        host
    } else {
        authority
    };
    if host.trim_end_matches('.').split('.').any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-') || !label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        || url.len() > 4096 || url.chars().any(|c| c == '\\' || c.is_control() || c.is_whitespace() || matches!(c, '\u{061c}' | '\u{200b}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{feff}')) {
        return None;
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_reject_credentials_and_deceptive_characters() {
        for url in [
            "http://github.com/repo",
            "https://user@github.com/repo",
            "https://github.com/repo\u{1b}]8;;",
            "https://github.com/repo\nnext",
            "https://github.com/repo\u{202e}",
            "https://github.com\\evil/repo",
            "https://user@github.com?check=1",
            "https://?check=1",
        ] {
            assert!(safe_link(url).is_none(), "{url:?}");
        }
        for url in [
            "https://github.com/owner/repo/actions/runs/7?check=1",
            "https://ci.example.test?build=7",
            "https://ci.example.test:8443#build",
        ] {
            assert_eq!(safe_link(url), Some(url));
        }
    }
}
