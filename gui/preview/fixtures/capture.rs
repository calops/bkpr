use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bkpr_protocol::{
    CursorShape, Frame, Image, ImageKey, ImageLayer, ImageSourceEncoding, PixelFormat, Placement,
    Size, scene_wire,
};
use bkpr_terminal_engine::Terminal;
use std::{
    collections::HashMap,
    env,
    fs::{self, File},
    io::Write as _,
    path::PathBuf,
    sync::Arc,
};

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

const IMAGE_PLACEMENT: &str = "i=7,p=1,C=1,q=2,c=7,r=2,x=2,y=2,w=28,h=20,X=3,Y=2,z=-1";
const EDITOR: [&str; SIZE.rows as usize] = [
    "\x1b[1;38;2;122;203;232;48;2;37;49;65m \u{f121}  src/main.rs         [Rust] ",
    "\x1b[90m 1 \x1b[35muse\x1b[0m std::io;",
    "\x1b[90m 2 \x1b[3;32m// Render the scene.",
    "\x1b[90m 3 \x1b[35mfn\x1b[0m \x1b[36mmain\x1b[0m() -> io::Result<()> {",
    "\x1b[90m 4     \x1b[35mlet\x1b[0m pane = \x1b[33mTerminal\x1b[0m::new();",
    "\x1b[90m 5     \x1b[35mlet\x1b[0m scene = pane.snapshot()?;",
    "\x1b[90m 6     \x1b[36mrender\x1b[0m(scene, \x1b[32m\"warm view\"\x1b[0m);",
    "\x1b[90m 7     \x1b[36mprintln!\x1b[0m(\x1b[32m\"ready: {}\"\x1b[0m, \x1b[33m42\x1b[0m);",
    "\x1b[90m 8     \x1b[33mOk\x1b[0m(())",
    "\x1b[90m 9 \x1b[0m}",
    "\x1b[90m10 \x1b[3;32m// UTF-8: cafe\u{0301} Ｂ",
    "\x1b[1;30;46m NORMAL \x1b[22;97;48;2;37;49;65m src/main.rs         5:19 ",
];

fn capture() -> Result<Terminal> {
    let mut terminal = Terminal::new(SIZE)?;
    terminal.feed(TRANSCRIPT.as_bytes())?;
    let image = STANDARD.encode(PNG);
    // One cropped PNG placement, under text, with sub-cell pixel offsets.
    terminal
        .feed(format!("\x1b[9;21H\x1b_Ga=T,f=100,{IMAGE_PLACEMENT};{image}\x1b\\").as_bytes())?;
    terminal.feed("\x1b[12;1H\x1b[32m\u{f054}\x1b[0m \x1b[6 q\x1b[?25h".as_bytes())?;
    Ok(terminal)
}

fn only_graphic(frame: &Frame) -> Result<(&Image, &Placement)> {
    let ([image], [placement]) = (frame.images.as_slice(), frame.placements.as_slice()) else {
        anyhow::bail!("expected exactly one Kitty image and placement");
    };
    ensure!(
        image.id == placement.image_id && image.generation == placement.generation,
        "Kitty placement references a different resource"
    );
    Ok((image, placement))
}

fn verify_initial(frame: &Frame) -> Result<()> {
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
    let (image, placement) = only_graphic(frame)?;
    let source = image
        .source
        .as_ref()
        .context("missing original Kitty PNG")?;
    ensure!(
        (image.width, image.height, image.format) == (32, 24, PixelFormat::Rgba)
            && source.encoding == ImageSourceEncoding::Png
            && source.bytes.as_ref() == PNG,
        "unexpected Kitty image resource"
    );
    ensure!(
        placement.placement_id == 1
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

#[derive(Clone, Copy, Debug)]
enum Step {
    Sparse,
    Scroll,
    Editor,
    Move,
    Replace,
    Remove,
}

const STEPS: [Step; 6] = [
    Step::Sparse,
    Step::Scroll,
    Step::Editor,
    Step::Move,
    Step::Replace,
    Step::Remove,
];

impl Step {
    fn feed(self, terminal: &mut Terminal) -> Result<()> {
        match self {
            Self::Sparse => terminal.feed(b"cargo run --quiet")?,
            Self::Scroll => terminal.feed(b"\r\n   Compiling scene-demo v0.1.0")?,
            Self::Editor => {
                for (row, line) in (1..).zip(EDITOR) {
                    terminal.feed(format!("\x1b[{row};1H\x1b[2K{line}\x1b[0m").as_bytes())?;
                }
                terminal.feed(b"\x1b[5;19H\x1b[2 q")?
            }
            Self::Move => {
                terminal.feed(b"\x1b_Ga=d,d=i,i=7,p=1,q=2\x1b\\")?;
                terminal.feed(
                    format!("\x1b7\x1b[4;8H\x1b_Ga=p,{IMAGE_PLACEMENT}\x1b\\\x1b8").as_bytes(),
                )?
            }
            Self::Replace => {
                let pixels: Vec<u8> = (0..24)
                    .flat_map(|y| (0..32).flat_map(move |x| replacement_pixel(x, y)))
                    .collect();
                let payload = STANDARD.encode(pixels);
                let (first, last) = payload.split_at(payload.len() / 2);
                // Retransmission removes old placements; transmit-and-display reinstalls p=1.
                terminal.feed(
                    format!(
                        "\x1b7\x1b[4;8H\x1b_Ga=T,f=32,s=32,v=24,m=1,{IMAGE_PLACEMENT};{first}\x1b\\\
                         \x1b_Gm=0,q=2;{last}\x1b\\\x1b8"
                    )
                    .as_bytes(),
                )?
            }
            Self::Remove => terminal.feed(b"\x1b_Ga=d,d=I,i=7,q=2\x1b\\")?,
        };
        Ok(())
    }

    fn verify(self, before: &Frame, after: &Frame) -> Result<()> {
        let last = usize::from(SIZE.rows) - 1;
        if matches!(self, Self::Move | Self::Replace | Self::Remove) {
            ensure!(
                before.rows == after.rows && before.cursor == after.cursor,
                "graphics operation changed terminal text or cursor"
            );
        }
        match self {
            Self::Sparse => ensure!(
                before.rows[..last] == after.rows[..last]
                    && after.rows[last].cells[2].text == "c"
                    && (after.cursor.x, usize::from(after.cursor.y)) == (19, last)
                    && before.placements == after.placements,
                "typing did not produce the expected sparse edit"
            ),
            Self::Scroll => ensure!(
                after.rows[..last] == before.rows[1..]
                    && after.rows[last].cells[3].text == "C"
                    && after.scrollback_total == before.scrollback_total + 1
                    && only_graphic(after)?.1.row == only_graphic(before)?.1.row - 1,
                "output did not scroll the grid and its Kitty placement together"
            ),
            Self::Editor => ensure!(
                before
                    .rows
                    .iter()
                    .zip(&after.rows)
                    .all(|(old, new)| old != new)
                    && after.rows[0].cells[1].text == "\u{f121}"
                    && after.rows[2].cells[3].style.italic
                    && after.rows[7].cells[20].text == "d"
                    && (after.cursor.x, after.cursor.y, after.cursor.shape)
                        == (18, 4, CursorShape::Block)
                    && before.placements == after.placements,
                "editor did not redraw the styled grid across the existing image"
            ),
            Self::Move => {
                let (old_image, old_placement) = only_graphic(before)?;
                let (image, placement) = only_graphic(after)?;
                let expected = Placement {
                    col: 7,
                    row: 3,
                    ..old_placement.clone()
                };
                ensure!(
                    image == old_image
                        && *placement == expected
                        && after.rows[3].cells[7].text == "a",
                    "move did not reuse the existing cropped image under editor text"
                );
            }
            Self::Replace => {
                let (old_image, old_placement) = only_graphic(before)?;
                let (image, placement) = only_graphic(after)?;
                let expected = Placement {
                    generation: image.generation,
                    ..old_placement.clone()
                };
                ensure!(
                    image.id == old_image.id
                        && image.generation > old_image.generation
                        && (image.width, image.height, image.format) == (32, 24, PixelFormat::Rgba)
                        && image.source.is_none()
                        && image.pixels != old_image.pixels
                        && image
                            .pixels
                            .chunks_exact(4)
                            .enumerate()
                            .all(|(offset, pixel)| {
                                pixel == replacement_pixel((offset % 32) as u8, (offset / 32) as u8)
                            })
                        && *placement == expected,
                    "replacement changed more than the generation and pixels"
                );
            }
            Self::Remove => ensure!(
                after.placements.is_empty() && after.images.is_empty(),
                "Kitty deletion left a visible placement or resource"
            ),
        }
        Ok(())
    }
}

fn replacement_pixel(x: u8, y: u8) -> [u8; 4] {
    if (x / 8 + y / 6).is_multiple_of(2) {
        [246, 165, 49, 224]
    } else {
        [118, 45, 196, 160]
    }
}

fn decode_snapshot(bytes: &[u8], expected_revision: u64) -> Result<Frame> {
    let update = scene_wire::decode(bytes)?;
    ensure!(
        update.base_revision.is_none(),
        "snapshot depends on a baseline"
    );
    let (mut revision, mut decoded) = (0, None);
    update.apply(&mut revision, &mut decoded)?;
    ensure!(
        revision == expected_revision,
        "unexpected standalone revision {revision}"
    );
    decoded.context("snapshot did not install a frame")
}

fn write_record(output: &mut File, bytes: &[u8]) -> Result<()> {
    output.write_all(&u32::try_from(bytes.len())?.to_le_bytes())?;
    output.write_all(bytes)?;
    Ok(())
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let usage = "usage: bkpr-preview-capture OUTPUT_DIRECTORY";
    let output = PathBuf::from(args.next().context(usage)?);
    ensure!(args.next().is_none(), "{usage}");

    let mut terminal = capture()?;
    let initial = terminal.snapshot()?;
    verify_initial(&initial)?;
    let bytes = scene_wire::encode_with_sources(&initial, 1, None, 0, &[])?;
    let initial_reference = decode_snapshot(&bytes, 1)?;
    ensure!(
        initial_reference == initial,
        "initial snapshot changed on the wire"
    );
    fs::write(output.join("terminal-frame.bin"), bytes)?;

    let mut held: HashMap<ImageKey, Arc<Image>> = initial_reference
        .images
        .iter()
        .map(|image| (image.key(), Arc::clone(image)))
        .collect();
    let mut baseline = (1, Arc::new(initial));
    let mut applied = Some(initial_reference);
    let mut revision = 1;
    let mut held_keys = Vec::new();
    let mut replay = File::create(output.join("replay.steps"))?;
    for step in STEPS {
        let target_revision = baseline.0 + 1;
        step.feed(&mut terminal)
            .with_context(|| format!("feeding {step:?}"))?;
        let frame = terminal.snapshot()?;
        step.verify(&baseline.1, &frame)
            .with_context(|| format!("verifying {step:?}"))?;
        let standalone = scene_wire::encode_with_sources(&frame, target_revision, None, 0, &[])?;
        let reference = decode_snapshot(&standalone, target_revision)?;
        ensure!(
            reference == frame,
            "standalone snapshot changed at revision {target_revision}"
        );

        held_keys.clear();
        held_keys.extend(held.keys().copied());
        let delta = scene_wire::encode_with_sources(
            &frame,
            target_revision,
            Some(&baseline),
            baseline.0,
            &held_keys,
        )?;
        let update = scene_wire::decode(&delta)?;
        ensure!(
            update.base_revision == Some(baseline.0) && update.revision == target_revision,
            "expected a consecutive delta at revision {target_revision}"
        );
        ensure!(
            update.images().len() == usize::from(matches!(step, Step::Replace)),
            "unexpected image resource transfer at revision {target_revision}"
        );
        let (mut missing_revision, mut missing_frame) = (baseline.0, None);
        let error = scene_wire::decode(&delta)?
            .apply(&mut missing_revision, &mut missing_frame)
            .err()
            .context("delta accepted without a baseline")?;
        ensure!(
            error.to_string() == "scene missing baseline"
                && missing_revision == baseline.0
                && missing_frame.is_none(),
            "delta did not reject a missing baseline without mutation"
        );
        let mut stale_revision = baseline.0 - 1;
        let error = scene_wire::decode(&delta)?
            .apply(&mut stale_revision, &mut applied)
            .err()
            .context("delta accepted with a stale revision")?;
        ensure!(
            error.to_string() == "scene baseline revision mismatch"
                && stale_revision == baseline.0 - 1
                && applied.as_ref() == Some(baseline.1.as_ref()),
            "delta did not reject a stale revision without mutation"
        );

        update.apply(&mut revision, &mut applied)?;
        // Applying a delta replaces placements, not the consumer's generation cache.
        let target = applied.as_mut().context("delta did not install a frame")?;
        for image in target.images.drain(..) {
            ensure!(
                held.insert(image.key(), image).is_none(),
                "delta resent a held image"
            );
        }
        for placement in &target.placements {
            let key = ImageKey {
                id: placement.image_id,
                generation: placement.generation,
            };
            if !target.images.iter().any(|image| image.key() == key) {
                target.images.push(Arc::clone(
                    held.get(&key).context("unresolved Kitty resource")?,
                ));
            }
        }
        ensure!(
            revision == target_revision && *target == reference,
            "delta reconstruction differs from standalone revision {target_revision}"
        );
        // Each replay pair is a length-prefixed delta followed by its independent reference.
        write_record(&mut replay, &delta)?;
        write_record(&mut replay, &standalone)?;
        baseline = (revision, Arc::new(frame));
    }
    Ok(())
}
