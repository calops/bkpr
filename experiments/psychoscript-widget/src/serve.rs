//! Request/reply loop for one widget. No frames are generated without a request.
//!
//! The first request is `w LENGTH` and that many bytes of UTF-8 script. Later requests
//! are `s W H SCALE LAYOUT_WIDTH` (pixels, then pixels per point and points in millionths),
//! `m X Y`, `d X Y`, `u X Y`, `l`, `p DT_MICROS`, `t DT_MICROS`, `f DT_MICROS`,
//! and `c COLORS` (one `RRGGBB` per [`crate::theme::NAMES`] entry, joined).
//! `t` advances time without a frame; `p` pauses out of sight until the next timer.
//! `v DT_MICROS` requests a GPU scene instead of pixels, where supported.
//!
//! Only `f` and `v` reply: status 0 for pixels, 1 for failure, 2 for a scene, or 3
//! if the frame can't be shown this way. Pixels and scenes start with the next delay
//! in microseconds (`u32::MAX` at rest) and content height in thousandths of a point.
//! Pixels then have a rectangle count and each rectangle (4 × u32) and its RGBA bytes.
//! A scene or failure body has a byte count and data (UTF-8 for failures). All fields
//! other than the status byte are little-endian u32s.
use crate::{MAX_SOURCE, Painted, Widget, theme::Theme, wire::MAX_ERROR};
use std::{
    io::{BufRead, Read, Write},
    time::Duration,
};

fn head(status: u8, painted: &Painted, reply: &mut Vec<u8>) {
    let next = painted.next.map_or(u32::MAX, |next| {
        // Rounded up: a frame that comes too early finds nothing due.
        next.as_nanos().div_ceil(1000).min(u128::from(u32::MAX - 1)) as u32
    });
    reply.push(status);
    reply.extend(next.to_le_bytes());
    reply.extend(((painted.height * 1000.0) as u32).to_le_bytes());
}

fn fail(mut error: String, reply: &mut Vec<u8>) {
    error.truncate(error.floor_char_boundary(MAX_ERROR));
    reply.push(1);
    reply.extend((error.len() as u32).to_le_bytes());
    reply.extend(error.as_bytes());
}

/// Run one widget over a request stream and a reply stream until the request stream ends.
/// The caller must enforce the host sandbox before calling. Invalid requests and I/O
/// failures terminate the loop; a frame error is sent in the reply.
pub fn serve(mut input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    let mut line = String::new();
    input.by_ref().take(64).read_line(&mut line)?;
    let length = line
        .strip_prefix("w ")
        .and_then(|length| length.trim_end().parse().ok())
        .filter(|&length| length <= MAX_SOURCE)
        .ok_or_else(|| std::io::Error::other("malformed request"))?;
    let mut source = vec![0; length];
    input.read_exact(&mut source)?;
    let source = String::from_utf8(source).map_err(std::io::Error::other)?;
    let mut widget = Widget::new(&source);
    let mut reply = Vec::new();
    #[cfg(not(target_os = "android"))]
    let mut scene = Vec::new();
    loop {
        line.clear();
        if input.by_ref().take(128).read_line(&mut line)? == 0 {
            return Ok(());
        }
        if let Some(colors) = line.strip_prefix("c ") {
            let theme = Theme::parse(colors.trim_end());
            widget.set_theme(theme.ok_or_else(|| std::io::Error::other("malformed theme"))?);
            continue;
        }
        let mut words = line.split_whitespace();
        let command = words.next().unwrap_or_default();
        let args: Vec<i64> = words.filter_map(|word| word.parse().ok()).collect();
        match (command, args.as_slice()) {
            ("s", &[width, height, scale, layout]) => widget.resize(
                (width as u32, height as u32),
                (scale as f64 / 1e6) as f32,
                (layout as f64 / 1e6) as f32,
            ),
            ("m", &[x, y]) => widget.pointer_move(x as i32, y as i32),
            ("d", &[x, y]) => widget.pointer_down(x as i32, y as i32),
            ("u", &[x, y]) => widget.pointer_up(x as i32, y as i32),
            ("l", []) => widget.pointer_leave(),
            ("t", &[dt]) => widget.pass(Duration::from_micros(dt.max(0) as u64)),
            ("p", &[dt]) => widget.pause(Duration::from_micros(dt.max(0) as u64)),
            ("f", &[dt]) => {
                reply.clear();
                match widget.frame(Duration::from_micros(dt.max(0) as u64)) {
                    Ok(None) => reply.push(3),
                    Ok(Some(painted)) => {
                        head(0, &painted, &mut reply);
                        reply.extend((painted.dirty.len() as u32).to_le_bytes());
                        for rect in painted.dirty {
                            rect.iter()
                                .for_each(|side| reply.extend(side.to_le_bytes()));
                            widget.copy_rgba(rect, &mut reply);
                        }
                    }
                    Err(error) => fail(error, &mut reply),
                }
                output.write_all(&reply)?;
                output.flush()?;
            }
            #[cfg(not(target_os = "android"))]
            ("v", &[dt]) => {
                reply.clear();
                scene.clear();
                match widget.scene(Duration::from_micros(dt.max(0) as u64), &mut scene) {
                    Ok(None) => reply.push(3),
                    Ok(Some(painted)) => {
                        head(2, &painted, &mut reply);
                        reply.extend((scene.len() as u32).to_le_bytes());
                        reply.append(&mut scene);
                    }
                    Err(error) => fail(error, &mut reply),
                }
                output.write_all(&reply)?;
                output.flush()?;
            }
            #[cfg(target_os = "android")]
            ("v", &[_]) => {
                output.write_all(&[3])?;
                output.flush()?;
            }
            _ => return Err(std::io::Error::other("malformed request")),
        }
    }
}
