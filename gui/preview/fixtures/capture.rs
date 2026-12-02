use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bkpr_protocol::{
    CursorShape, Frame, ImageLayer, ImageSourceEncoding, PixelFormat, Size, scene_wire,
};
use bkpr_terminal_engine::Terminal;
use std::io::{self, Write as _};

const PNG: &[u8] = include_bytes!("kitty-sample.png");
const SIZE: Size = Size {
    cols: 36,
    rows: 12,
    cell_width: 8,
    cell_height: 16,
};
const TRANSCRIPT: &str = concat!(
    "\x1b]10;#d5e0e9\x1b\\\x1b]11;#171e28\x1b\\\x1b]12;#87e6bf\x1b\\",
    "\x1b[1;38;2;122;203;232m\u{f120}  bkpr / demo\x1b[0m\r\n\r\n",
    "\x1b[1;30;46m \u{f07c} ~/projects/demo \x1b[36;49m\u{e0b0}\x1b[0m \x1b[33m\u{e0a0} main\x1b[0m\r\n",
    "\x1b[32m\u{f054}\x1b[0m ls --color\r\n",
    "\x1b[34m\u{f15b}\x1b[0m Cargo.toml  \x1b[34m\u{f15b}\x1b[0m README.md\r\n\r\n",
    "\x1b[1mbold\x1b[0m  \x1b[3mitalic\x1b[0m  \x1b[4munder\x1b[0m  \x1b[9mstrike\x1b[0m\r\n",
    "wide: ｛  marks: cafe\u{0301}\r\n",
    "\x1b[36mKitty graphics\x1b[0m\r\n  PNG · RGBA",
);

fn capture() -> Result<Frame> {
    let mut terminal = Terminal::new(SIZE)?;
    terminal.feed(TRANSCRIPT.as_bytes())?;
    let image = STANDARD.encode(PNG);
    // One cropped PNG placement, under text, with sub-cell pixel offsets.
    terminal.feed(
        format!(
            "\x1b[9;21H\x1b_Ga=T,f=100,i=7,p=1,C=1,q=2,c=7,r=2,x=2,y=2,w=28,h=20,X=3,Y=2,z=-1;{image}\x1b\\"
        )
        .as_bytes(),
    )?;
    terminal.feed("\x1b[12;1H\x1b[32m\u{f054}\x1b[0m \x1b[6 q\x1b[?25h".as_bytes())?;
    Ok(terminal.snapshot()?)
}

fn verify(frame: &Frame) -> Result<()> {
    let cells = |row: usize| &frame.rows[row].cells;
    ensure!(
        [
            (0, 0, "\u{f120}"),
            (2, 1, "\u{f07c}"),
            (2, 19, "\u{e0b0}"),
            (2, 21, "\u{e0a0}"),
            (4, 0, "\u{f15b}"),
        ]
        .into_iter()
        .all(|(row, col, icon)| cells(row)[col].text == icon && cells(row)[col].width == 1),
        "missing or non-single-cell Nerd Font glyph"
    );
    ensure!(
        cells(0)[0].style.foreground == [122, 203, 232]
            && cells(2)[1].style.background == frame.palette[6]
            && cells(6)[0].style.bold
            && cells(6)[6].style.italic
            && cells(6)[14].style.underline == 1
            && cells(6)[21].style.strikethrough,
        "styled cells did not survive native capture"
    );
    ensure!(
        cells(7)[6].text == "｛"
            && cells(7)[6].width == 2
            && cells(7)[7].text.is_empty()
            && cells(7)[7].width == 0
            && cells(7)[20].text == "e\u{0301}"
            && cells(7)[20].width == 1,
        "wide/spacer or combining cells did not survive native capture"
    );
    let cursor = &frame.cursor;
    ensure!(
        cursor.visible
            && !cursor.blinking
            && cursor.shape == CursorShape::Bar
            && (cursor.x, cursor.y) == (2, 11)
            && cursor.color == Some([135, 230, 191]),
        "unexpected cursor: {cursor:?}"
    );
    let [image] = frame.images.as_slice() else {
        anyhow::bail!("expected one decoded Kitty image");
    };
    let [placement] = frame.placements.as_slice() else {
        anyhow::bail!("expected one Kitty placement");
    };
    let source = image.source.as_ref().context("missing original Kitty PNG")?;
    ensure!(
        (image.width, image.height, image.format) == (32, 24, PixelFormat::Rgba)
            && source.encoding == ImageSourceEncoding::Png
            && source.bytes.as_ref() == PNG,
        "unexpected Kitty image resource"
    );
    ensure!(
        placement.image_id == image.id
            && placement.generation == image.generation
            && placement.placement_id == 1
            && (placement.col, placement.row) == (20, 8)
            && (placement.offset_x, placement.offset_y) == (3, 2)
            && (placement.width, placement.height)
                == (7 * SIZE.cell_width - 3, 2 * SIZE.cell_height - 2)
            && (placement.source_x, placement.source_y) == (2, 2)
            && (placement.source_width, placement.source_height) == (28, 20)
            && placement.layer == ImageLayer::BelowText
            && placement.z == -1,
        "unexpected Kitty placement: {placement:?}"
    );
    Ok(())
}

fn main() -> Result<()> {
    let frame = capture()?;
    verify(&frame)?;
    let bytes = scene_wire::encode_with_sources(&frame, 1, None, 0, &[])?;
    let (mut revision, mut decoded) = (0, None);
    scene_wire::decode(&bytes)?.apply(&mut revision, &mut decoded)?;
    ensure!(
        revision == 1 && decoded.as_ref() == Some(&frame),
        "wire round trip changed the captured scene"
    );
    io::stdout().lock().write_all(&bytes)?;
    Ok(())
}
