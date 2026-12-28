//! One widget that every client draws and presses in its own way, to compare the frames.
//!
//! Each client has an ignored test for it, since it needs the real host program. The tests
//! save what the client would show, and equal files mean equal frames.

use crate::{Programs, encode_colors};
use std::{path::PathBuf, sync::Arc, time::Duration};

/// The widget's script.
pub const SCRIPT: &str = include_str!("matched.psychoscript");
/// Size of the compared frame, in pixels and in layout points.
pub const SIZE: (u32, u32) = (576, 432);
/// Longest wait for the widget to draw something.
pub const PATIENCE: Duration = Duration::from_secs(20);

const BUTTONS: usize = 8;
const LIT: [u8; 3] = [0x22, 0xc5, 0x5e];
const UNLIT: [u8; 3] = [0x33, 0x41, 0x55];

/// The host program that `BKPR_WIDGET_HOST` names, drawing on the CPU.
///
/// # Panics
///
/// Without that variable.
pub fn programs() -> Arc<Programs> {
    let host = std::env::var_os("BKPR_WIDGET_HOST").expect("BKPR_WIDGET_HOST names the host");
    Arc::new(Programs::new(host.into(), None, None))
}

/// The theme of the compared frames.
pub fn colors() -> Arc<str> {
    encode_colors(std::array::from_fn(|role| {
        let role = role as u8;
        [16 + role * 18, 235 - role * 16, 40 + role * 9]
    }))
}

/// Left, top, right and bottom of a button in a layout `width` points wide.
fn button(index: usize, width: f32) -> [f32; 4] {
    let cell = width / 4.0;
    let left = (index % 4) as f32 * cell;
    let top = 216.0 + (index / 4) as f32 * 108.0;
    [left + 18.0, top + 18.0, left + cell - 18.0, top + 90.0]
}

/// Presses in layout points, and the buttons lit after them. They are half a `step` inside and
/// outside a corner of each button. With the size of a cell as `step`, each is the center of
/// a cell in the compared frame.
pub fn presses(step: [f32; 2], width: f32) -> Vec<(Vec<[f32; 2]>, Vec<usize>)> {
    let corner = |index: usize, inside: bool| {
        let [left, top, right, bottom] = button(index, width);
        let along = |low: f32, high: f32, step: f32, far: bool| {
            let inward = if inside { step / 2.0 } else { -step / 2.0 };
            if far { high - inward } else { low + inward }
        };
        [
            along(left, right, step[0], index % 2 == 1),
            along(top, bottom, step[1], index % 4 >= 2),
        ]
    };
    let last = BUTTONS - 1;
    // The misses come first, so a wrong hit shows among the buttons that aren't lit yet.
    let mut misses: Vec<_> = (0..last).map(|index| corner(index, false)).collect();
    misses.push(corner(last, true));
    let mut presses = vec![(misses, vec![last])];
    for index in 0..last {
        let lit = (0..=index).chain([last]).collect();
        presses.push((vec![corner(index, true)], lit));
    }
    presses
}

/// The lit buttons in RGBA `pixels` of a surface that shows the whole layout, `width` points
/// wide. `None` until it shows every button.
pub fn lit(pixels: &[u8], surface: (u32, u32), width: f32) -> Option<Vec<usize>> {
    let color = |index: usize| {
        let [left, top, right, bottom] = button(index, width);
        let x = (left + right) / 2.0 / width * surface.0 as f32;
        let y = (top + bottom) / 2.0 / SIZE.1 as f32 * surface.1 as f32;
        let at = (y as usize * surface.0 as usize + x as usize) * 4;
        &pixels[at..at + 3]
    };
    let shown = (0..BUTTONS).all(|index| color(index) == LIT || color(index) == UNLIT);
    shown.then(|| (0..BUTTONS).filter(|&index| color(index) == LIT).collect())
}

/// Save a compared frame as `CLIENT-NAME.rgba` in the directory `BKPR_MATCHED_FRAMES` names.
///
/// # Panics
///
/// When the frame has another size, or can't be written as a new file.
pub fn save(client: &str, name: &str, surface: (u32, u32), pixels: &[u8]) {
    use std::io::Write as _;

    assert_eq!(surface, SIZE);
    assert_eq!(pixels.len(), (SIZE.0 * SIZE.1 * 4) as usize);
    let directory = std::env::var_os("BKPR_MATCHED_FRAMES").expect("BKPR_MATCHED_FRAMES");
    let path = PathBuf::from(directory).join(format!("{client}-{name}.rgba"));
    let mut file = std::fs::File::create_new(path).expect("a new file");
    file.write_all(pixels).expect("saved");
}
