//! Request/reply loop over stdin and stdout. The client asks for every frame, so an
//! unasked host blocks in `read` and uses no CPU.
//!
//! The process gives up all access to the system before it reads any input. The first
//! request is `w LENGTH`, followed by that many bytes of UTF-8 script.
//!
//! Later requests are lines: `s W H SCALE LAYOUT_WIDTH` (pixels, then pixels per point and points, both in millionths), `m X Y`, `d X Y`, `u X Y`, `l`, `p DT_MICROS`, `t DT_MICROS`, `f DT_MICROS`.
//! `t` lets time pass before the inputs that follow it, without a frame. `p` is time spent
//! out of sight, which ends at the script's next timer.
//! `c COLORS` sets the theme: `RRGGBB` for each of `theme::NAMES`, joined. Without one, a dark
//! theme of the host's own applies.
//! `v DT_MICROS` asks for a frame as a scene for the GPU process instead of pixels.
//! Only `f` and `v` reply, with a status byte: 0 a frame, 1 failed, 2 a scene, 3 the frame
//! can't be shown this way. A frame then has `next_us` (u32, `u32::MAX` at rest; a longer wait is cut to
//! just under that), the
//! content's height in 1/1000 layout points (u32), a u32 count of changed rectangles, and
//! each rectangle (4 x u32) followed by its RGBA pixels. A scene has the same two numbers,
//! a u32 length and its bytes, a failure a u32 length and UTF-8 text. Integers are
//! little-endian.
use bkpr_widget_host::{MAX_SOURCE, Painted, Widget, sandbox, theme::Theme};
use std::{
    io::{BufRead, Read, Write},
    time::Duration,
};

/// Longest failure text sent, in bytes.
const MAX_ERROR: usize = 1024;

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

fn main() -> std::io::Result<()> {
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    sandbox::enter()?;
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
    let (mut reply, mut scene) = (Vec::new(), Vec::new());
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
            _ => return Err(std::io::Error::other("malformed request")),
        }
    }
}
