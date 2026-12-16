//! Filetype glyphs for frontend presentation, independent of file access.

use devicons::{File, FileIcon, icon_for_file};
use std::{path::Path, sync::LazyLock};

/// A Nerd Font scalar and its optional catalog ink.
#[derive(Clone, Copy)]
pub struct Icon {
    /// A Unicode glyph, suitable for display only.
    pub glyph: char,
    /// The catalog's optional RGB recommendation, not a required UI color.
    pub color: Option<[u8; 3]>,
}

/// Use the named catalog icon when present, otherwise the MIME fallback.
/// Both inputs are display metadata; this never opens a path or inspects a file.
#[must_use]
pub fn resolve(name: &str, mime: &str) -> Icon {
    if let Some(icon) = catalog_icon(name) {
        let color = icon
            .color
            .strip_prefix('#')
            .filter(|hex| hex.len() == 6)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(|rgb| {
                let [_, r, g, b] = rgb.to_be_bytes();
                [r, g, b]
            });
        Icon {
            glyph: icon.icon,
            color,
        }
    } else {
        Icon {
            glyph: mime_icon(mime),
            color: None,
        }
    }
}

fn catalog_icon(name: &str) -> Option<FileIcon> {
    fn lookup(key: &str) -> Option<FileIcon> {
        static MISS: LazyLock<FileIcon> = LazyLock::new(|| icon_for_file(File::new("/"), &None));
        // devicons 0.6.13 resolves the public name first. On a miss the
        // fixed trailing slash skips its directory I/O.
        let mut file = File::new("/");
        file.name = key;
        let icon = icon_for_file(file, &None);
        (icon != *MISS).then_some(icon)
    }

    let basename = Path::new(name).file_name()?.to_str()?;
    lookup(basename).or_else(|| {
        let (_, ext) = basename.rsplit_once('.')?;
        if ext.is_empty() {
            return None;
        }
        lookup(ext).or_else(|| {
            if !ext.bytes().any(|byte| byte.is_ascii_uppercase()) {
                return None;
            }
            let mut lowercase = [0; 512];
            let lowercase = lowercase.get_mut(..ext.len())?;
            lowercase.copy_from_slice(ext.as_bytes());
            lowercase.make_ascii_lowercase();
            lookup(std::str::from_utf8(lowercase).ok()?)
        })
    })
}

fn mime_icon(mime: &str) -> char {
    let essence = mime.split(';').next().unwrap_or(mime).trim();
    let family = essence.split_once('/').map_or("", |(family, _)| family);
    match essence {
        "application/pdf" => '\u{f0226}',
        "application/zip"
        | "application/gzip"
        | "application/x-tar"
        | "application/x-bzip2"
        | "application/x-xz"
        | "application/x-7z-compressed"
        | "application/vnd.rar"
        | "application/x-rar-compressed"
        | "application/zstd" => '\u{f06eb}',
        "text/markdown" | "text/x-markdown" => '\u{f0354}',
        "application/json" | "application/xml" | "text/html" => '\u{f022e}',
        _ if family.eq_ignore_ascii_case("image") => '\u{f021f}',
        _ if family.eq_ignore_ascii_case("audio") => '\u{f0223}',
        _ if family.eq_ignore_ascii_case("video") => '\u{f022b}',
        _ if family.eq_ignore_ascii_case("text") => '\u{f0219}',
        _ => '\u{f0214}',
    }
}
