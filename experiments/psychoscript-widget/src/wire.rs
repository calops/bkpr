//! Limits and palette fields on the client/host pipe.

/// Largest accepted surface side, in pixels.
pub const MAX_SIDE: u32 = 4096;
/// Most changed rectangles in one frame. Together they cover at most one surface.
pub const MAX_RECTS: usize = 64;
/// Largest accepted script, in bytes.
pub const MAX_SOURCE: usize = 64 << 10;
/// Largest scene that a host may send through the client to the GPU process.
pub const MAX_SCENE: usize = 20 << 20;
/// Longest failure text sent by the script host, in bytes.
pub const MAX_ERROR: usize = 1024;
/// Accepted scale in pixels per point, including tolerance at the client's endpoints.
pub const SCALES: std::ops::RangeInclusive<f32> = 0.019..=8.01;

/// Palette names in wire order, each encoded as six hexadecimal digits.
pub const NAMES: [&str; 13] = [
    "bg",
    "card",
    "text",
    "text-secondary",
    "separator",
    "hover",
    "press",
    "accent",
    "success",
    "warning",
    "error",
    "accent-2",
    "info",
];

/// Split an exact palette packet into the host's named RGB values.
pub fn palette(text: &str) -> Option<impl ExactSizeIterator<Item = (&'static str, &str)>> {
    if text.len() != NAMES.len() * 6 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(
        NAMES
            .into_iter()
            .enumerate()
            .map(move |(index, name)| (name, &text[index * 6..][..6])),
    )
}
