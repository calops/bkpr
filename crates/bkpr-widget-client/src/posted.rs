//! Which posted files are widgets, and whether fetched bytes are the posted ones.

use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{AttachmentDescriptor, AttachmentMediaType};

/// Media type of a PsychoScript widget source file.
pub const WIDGET_MIME: &str = "text/x-psychoscript";
/// Largest script fetched or run. The host refuses more.
pub const MAX_SOURCE_BYTES: u32 = 64 << 10;

/// Whether a reference to this attachment shows a widget slot instead of plain alt text.
pub fn is_widget(file: &AttachmentDescriptor) -> bool {
    file.media_type == AttachmentMediaType::File
        && file.file.as_ref().is_some_and(|file| {
            !file.download_only && file.mime_type.eq_ignore_ascii_case(WIDGET_MIME)
        })
}

/// Whether this attachment is a widget of a size that can run.
pub fn runnable(file: &AttachmentDescriptor) -> bool {
    is_widget(file) && (1..=MAX_SOURCE_BYTES).contains(&file.byte_len)
}

/// The script in `bytes`, if the file they were read from is still the `posted` one.
///
/// The caller must have checked `bytes` against the length and digest in `found`. This
/// compares that file with the post, as its ID alone could lead to another one by now.
pub fn source(
    posted: &AttachmentDescriptor,
    found: &AttachmentDescriptor,
    bytes: Vec<u8>,
) -> Result<String> {
    ensure!(
        found.id == posted.id
            && found.byte_len == posted.byte_len
            && runnable(posted)
            && runnable(found)
            && posted
                .file
                .as_ref()
                .zip(found.file.as_ref())
                .is_some_and(|(posted, found)| {
                    posted.session_id == found.session_id
                        && posted.sha256.eq_ignore_ascii_case(&found.sha256)
                }),
        "the script isn't the posted file"
    );
    String::from_utf8(bytes).context("the script isn't UTF-8 text")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_wire;
    use serde_json::{Value, json};

    fn posted() -> Value {
        json!({
            "id": "file", "media_type": "file", "byte_len": 1, "alt_text": null,
            "file": {"session_id": "session", "display_name": "card.psychoscript",
                "mime_type": WIDGET_MIME, "sha256": "a".repeat(64), "host_path": "/card",
                "download_only": false},
        })
    }

    fn file(value: Value) -> AttachmentDescriptor {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn only_the_posted_file_becomes_a_script() {
        let source = |found| super::source(&file(posted()), &file(found), b"x".to_vec());
        assert_eq!(source(posted()).unwrap(), "x");
        for (field, value) in [
            ("/id", json!("other")),
            ("/byte_len", json!(2)),
            ("/file/session_id", json!("other")),
            ("/file/sha256", json!("b".repeat(64))),
            ("/file/mime_type", json!("text/plain")),
            ("/file/download_only", json!(true)),
        ] {
            let mut found = posted();
            *found.pointer_mut(field).unwrap() = value;
            let error = source(found).unwrap_err().to_string();
            assert_eq!(error, "the script isn't the posted file", "{field}");
        }
        let binary = super::source(&file(posted()), &file(posted()), vec![0xff]);
        assert_eq!(
            binary.unwrap_err().to_string(),
            "the script isn't UTF-8 text"
        );
    }

    #[test]
    fn a_script_the_host_would_refuse_never_runs() {
        assert_eq!(MAX_SOURCE_BYTES as usize, host_wire::MAX_SOURCE);
        for (length, runs) in [
            (0, false),
            (1, true),
            (MAX_SOURCE_BYTES, true),
            (MAX_SOURCE_BYTES + 1, false),
        ] {
            let mut value = posted();
            value["byte_len"] = length.into();
            assert_eq!(runnable(&file(value)), runs, "{length}");
        }
    }
}
