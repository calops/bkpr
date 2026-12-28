//! Runs the chat's widgets and keeps what they draw.
//!
//! `bkpr_mobile_core::chat_widgets` decides which widgets run and which may draw. This module
//! follows it: a widget it drops loses its [`Worker`], and with that its processes. Frames go
//! from the widget's own thread straight into its [`Pixels`]; the app only hears of a new
//! surface or a failure.

use crate::theme::Palette;
use bkpr_mobile_core::chat_widgets::{self as started, Key};
use bkpr_mobile_core::chat_widgets::{LAYOUT_WIDTH, MAX_HEIGHT, MAX_RUNNING, MAX_WIDTH, Sight};
use bkpr_widget_client::{
    Area, Encoded, Encoder, Input, Limits, OUTSIDE, PixelBudget, Presentation, SCALES, Support,
    Surface, Update, Worker, encode_colors,
};
use rune::{Drag, Phase, Pixels};
use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// Pixel bytes a second for all widgets together: the terminal client's, as nothing slower was
/// measured here yet.
const PIXELS: PixelBudget = PixelBudget {
    cpu: 400 << 20,
    gpu: 1200 << 20,
};
static LIMITS: Limits = Limits::new(MAX_RUNNING, 2, PIXELS);

/// A new surface and the image its frames go into.
struct Canvas {
    surface: Surface,
    pixels: Pixels,
}

/// Copies what changed into the image on screen. Each surface gets an image of its own, so the
/// app shows a new size only together with its first picture.
#[derive(Default)]
struct Frames {
    pixels: Pixels,
    size: (u32, u32),
    /// The surface the app doesn't know yet.
    fresh: Option<Surface>,
    /// Changed left, top, width and height.
    rects: Vec<[u32; 4]>,
}

impl Encoder for Frames {
    type Output = Canvas;

    fn resize(&mut self, _: Area, surface: Surface) -> anyhow::Result<()> {
        *self = Self {
            pixels: Pixels::new(),
            size: surface.pixels,
            fresh: Some(surface),
            rects: Vec::new(),
        };
        Ok(())
    }

    fn changed(&mut self, [left, top, right, bottom]: [u32; 4]) {
        self.rects.push([left, top, right - left, bottom - top]);
    }

    fn encode(&mut self, pixels: &[u8]) -> anyhow::Result<Option<Encoded<Canvas>>> {
        let (width, height) = self.size;
        self.pixels.update_rects(width, height, pixels, &self.rects);
        self.rects.clear();
        Ok(self.fresh.take().map(|surface| Encoded {
            output: Canvas {
                surface,
                pixels: self.pixels.clone(),
            },
            bytes: pixels.len(),
        }))
    }
}

/// The latest surface of a widget.
struct Shown {
    canvas: Canvas,
    /// Number of the area it was drawn for.
    revision: u64,
}

/// The last picture of a widget that ended, while its card closes over it.
struct Last {
    key: Key,
    run: u64,
    pixels: Pixels,
    size: [f32; 2],
}

struct Runner {
    id: u64,
    key: Key,
    worker: Worker<Canvas>,
    /// Where it may draw, numbered anew on each change.
    area: Cell<Option<(u64, Area)>>,
    shown: Option<Shown>,
    /// Size in the post in points, which it keeps while it fills the screen.
    inline: Option<[f32; 2]>,
    /// Counts what `canvas` returned something else for.
    stamp: u64,
    visible: Cell<bool>,
    /// A press was sent and its release wasn't.
    pressed: Cell<bool>,
    hovered: Cell<bool>,
}

impl Runner {
    fn new(id: u64, key: Key, worker: Worker<Canvas>) -> Self {
        Self {
            id,
            key,
            worker,
            area: Cell::new(None),
            shown: None,
            inline: None,
            stamp: 0,
            visible: Cell::new(false),
            pressed: Cell::new(false),
            hovered: Cell::new(false),
        }
    }

    /// What its card shows once it ended, if it drew.
    fn last(&self) -> Option<Last> {
        Some(Last {
            key: self.key.clone(),
            run: self.id,
            pixels: self.shown.as_ref()?.canvas.pixels.clone(),
            size: self.inline?,
        })
    }

    /// Tell the widget how it is shown now.
    fn present(&self, area: Option<Area>, visible: bool, sharing: u32, colors: Option<&Arc<str>>) {
        let own = self.area.get();
        if let Some(area) = area
            && own.is_none_or(|(_, own)| own != area)
        {
            let revision = own.map_or(1, |(revision, _)| revision + 1);
            self.area.set(Some((revision, area)));
        }
        if self.visible.replace(visible) && !visible {
            // A press can't finish out of sight.
            self.leave();
        }
        self.worker.present(Presentation {
            area: self.area.get(),
            visible,
            sharing,
            colors,
        });
    }

    fn send(&self, input: Input) -> bool {
        self.shown.as_ref().is_some_and(|shown| {
            let target = (shown.revision, shown.canvas.surface.pixels);
            self.worker.send(target, input)
        })
    }

    /// The surface pixel at `at` in an element of `size` points that shows the whole surface.
    fn pixel(&self, at: [f32; 2], size: [f32; 2]) -> Option<(i32, i32)> {
        let (width, height) = self.shown.as_ref()?.canvas.surface.pixels;
        let along = |at: f32, size: f32, pixels: u32| {
            (size > 0.0).then(|| (at / size * pixels as f32).floor() as i32)
        };
        Some((
            along(at[0], size[0], width)?,
            along(at[1], size[1], height)?,
        ))
    }

    fn hover(&self, (x, y): (i32, i32)) {
        if self.send(Input::Move(x, y)) {
            self.hovered.set(true);
        }
    }

    fn press(&self, at: (i32, i32)) {
        self.hover(at);
        if self.send(Input::Down(at.0, at.1)) {
            self.pressed.set(true);
        }
    }

    fn release(&self, (x, y): (i32, i32)) {
        if self.pressed.replace(false) {
            self.send(Input::Up(x, y));
        }
    }

    /// The pointer is gone: cancel its press.
    fn leave(&self) {
        self.release(OUTSIDE);
        if self.hovered.replace(false) {
            self.send(Input::Leave);
        }
    }
}

/// What the presented view offers widgets, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Room {
    /// Device pixels per point.
    pub(crate) scale: f32,
    /// Width a widget has in its post.
    pub(crate) column: f32,
    /// Size of the place a maximized widget fills.
    pub(crate) screen: [f32; 2],
}

/// Where a widget may draw in `room`.
fn area(room: Room, maximized: bool) -> Option<Area> {
    let scale = f64::from(room.scale).clamp(0.25, SCALES.1);
    let pixels = |points: f32| (f64::from(points.max(0.0)) * scale).floor() as u32;
    let column = room.column.min(MAX_WIDTH);
    let limit = if maximized {
        room.screen.map(pixels)
    } else {
        [pixels(column), pixels(MAX_HEIGHT)]
    };
    (limit[0] > 0 && limit[1] > 0).then(|| Area {
        width: (f64::from(column.max(LAYOUT_WIDTH)) * scale).round() as u32,
        limit: (limit[0], limit[1]),
        cell: (1, 1),
        base: scale,
        measure: MAX_HEIGHT.into(),
        enlarge: maximized,
    })
}

/// What `Widgets::ready` took from the widgets.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct News {
    /// The view shows something else now.
    pub(crate) changed: bool,
    /// A card opens, closes or changes its height, or the widget that filled the screen ended.
    pub(crate) moves: bool,
}

/// The running widgets of the presented chat.
pub struct Widgets {
    runners: Vec<Runner>,
    /// Pictures only, whose widgets ended.
    last: Vec<Last>,
    /// The watch of the channel that `last` is from.
    watch: u64,
    /// Asks the app to call `ready` soon, from any thread.
    wake: Arc<dyn Fn() + Send + Sync>,
    room: Cell<Option<Room>>,
    /// Theme colours, and whether they are the dark ones.
    colors: RefCell<Option<(bool, Arc<str>)>>,
}

impl Default for Widgets {
    fn default() -> Self {
        Self {
            runners: Vec::new(),
            last: Vec::new(),
            watch: 0,
            wake: Arc::new(|| {}),
            room: Cell::new(None),
            colors: RefCell::new(None),
        }
    }
}

impl Widgets {
    /// Call `wake` whenever [`Self::ready`] may have something.
    pub(crate) fn wake_with(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        self.wake = Arc::new(wake);
    }

    /// Run exactly what `started` has.
    pub(crate) fn follow(&mut self, started: &mut started::Widgets, support: &Support) {
        let last = &mut self.last;
        self.runners.retain(|runner| {
            let runs = started.has(runner.id);
            if !runs {
                last.extend(runner.last());
            }
            runs
        });
        while let Some((id, script)) = started.take_loaded() {
            let Some(key) = started.key(id).cloned() else {
                continue;
            };
            match self.start(script, support) {
                Ok(worker) => self.runners.push(Runner::new(id, key, worker)),
                Err(error) => started.failed(id, &format!("{error:#}")),
            }
        }
    }

    fn start(&self, script: String, support: &Support) -> anyhow::Result<Worker<Canvas>> {
        let Support::Ready(programs) = support else {
            anyhow::bail!("widgets can't run on this device");
        };
        let (programs, wake) = (programs.clone(), self.wake.clone());
        Worker::start_waking(
            &LIMITS,
            Frames::default(),
            move |_| programs.script(|| Ok(script)),
            move || wake(),
        )
    }

    /// End every widget.
    pub(crate) fn clear(&mut self) {
        self.runners.clear();
        self.last.clear();
    }

    /// The run that ended at `key`, its last picture and the size of that in points, until
    /// [`Self::closed`].
    pub(crate) fn last(&self, key: &Key) -> Option<(u64, &Pixels, [f32; 2])> {
        let last = self.last.iter().find(|last| last.key == *key)?;
        Some((last.run, &last.pixels, last.size))
    }

    /// The card at `key` closed: forget its picture. Returns whether there was one.
    pub(crate) fn closed(&mut self, key: &Key) -> bool {
        let before = self.last.len();
        self.last.retain(|last| last.key != *key);
        self.last.len() < before
    }

    /// Forget the pictures that nobody may see any more: those of posts that `shows` doesn't have,
    /// and all of them once the app reads its channel by another `watch`, or by none, which is 0.
    /// Leaving, the background, another channel or role and lost access all end the watch.
    pub(crate) fn keep_last(&mut self, watch: u64, shows: impl Fn(&str) -> bool) {
        if watch == 0 || watch != self.watch {
            self.last.clear();
        }
        self.watch = watch;
        self.last.retain(|last| shows(&last.key.post));
    }

    /// The view being built has this room and palette.
    pub(crate) fn frame(&self, room: Room, p: &Palette) {
        self.room.set(Some(room));
        let mut colors = self.colors.borrow_mut();
        if colors.as_ref().is_none_or(|(dark, _)| *dark != p.dark) {
            *colors = Some((p.dark, encode_colors(p.widget_colors())));
        }
    }

    /// Tell every widget where it is and whether it may draw. Repeating the same changes nothing.
    pub(crate) fn present(&self, started: &started::Widgets, sight: Sight) {
        let draws = |runner: &&Runner| started.draws(runner.id, sight);
        let sharing = self.runners.iter().filter(draws).count() as u32;
        let maximized = started.maximized().map(|(run, _)| run);
        let colors = self.colors.borrow();
        for runner in &self.runners {
            let area = (self.room.get()).and_then(|room| area(room, maximized == Some(runner.id)));
            runner.present(
                area,
                area.is_some() && started.draws(runner.id, sight),
                sharing,
                colors.as_ref().map(|(_, colors)| colors),
            );
        }
    }

    /// Take the new surfaces and failures.
    pub(crate) fn ready(&mut self, started: &mut started::Widgets) -> News {
        let mut news = News::default();
        let scale = self.room.get().map_or(1.0, |room| room.scale);
        let maximized = started.maximized().map(|(run, _)| run);
        let last = &mut self.last;
        self.runners.retain_mut(|runner| {
            let Update { revision, output } = match runner.worker.take(|_| false) {
                None => return true,
                Some(Ok(update)) => update,
                Some(Err(error)) => {
                    started.failed(runner.id, &format!("{error:#}"));
                    news.changed = true;
                    news.moves |= maximized == Some(runner.id) || runner.inline.is_some();
                    last.extend(runner.last());
                    return false;
                }
            };
            let Some((_, area)) = (runner.area.get()).filter(|(own, _)| *own == revision) else {
                return true;
            };
            if !area.enlarge {
                let (width, height) = output.surface.pixels;
                let size = Some([width as f32 / scale, height as f32 / scale]);
                news.moves |= runner.inline != size;
                runner.inline = size;
                last.retain(|last| last.key != runner.key);
            }
            runner.shown = Some(Shown {
                canvas: output,
                revision,
            });
            runner.stamp += 1;
            news.changed = true;
            true
        });
        news
    }

    fn runner(&self, run: u64) -> Option<&Runner> {
        self.runners.iter().find(|runner| runner.id == run)
    }

    /// A covered widget hears nothing, and was told that the pointer left.
    fn in_sight(&self, run: u64) -> Option<&Runner> {
        self.runner(run).filter(|runner| runner.visible.get())
    }

    /// Size of the widget in its post in points, once it drew.
    pub(crate) fn size(&self, run: u64) -> Option<[f32; 2]> {
        self.runner(run)?.inline
    }

    /// What the widget shows, and its size in pixels.
    pub(crate) fn picture(&self, run: u64) -> Option<(&Pixels, (u32, u32))> {
        let canvas = &self.runner(run)?.shown.as_ref()?.canvas;
        Some((&canvas.pixels, canvas.surface.pixels))
    }

    /// Changes whenever the view of the widget has to be built again.
    pub(crate) fn stamp(&self, run: u64) -> u64 {
        self.runner(run).map_or(0, |runner| runner.stamp)
    }

    /// A tap at `at` in its element of `size`.
    pub(crate) fn tap(&self, run: u64, at: [f32; 2], size: [f32; 2]) {
        if let Some(runner) = self.in_sight(run)
            && let Some(at) = runner.pixel(at, size)
        {
            runner.press(at);
            runner.release(at);
            runner.leave();
        }
    }

    /// One step of a press on the maximized widget.
    pub(crate) fn drag(&self, run: u64, drag: &Drag) {
        let Some(runner) = self.in_sight(run) else {
            return;
        };
        let at = runner.pixel([drag.x, drag.y], [drag.w, drag.h]);
        match (drag.phase, at) {
            (Phase::Down, Some(at)) => runner.press(at),
            (Phase::Move, Some(at)) => runner.hover(at),
            (Phase::Up, Some(at)) if !drag.cancelled() => {
                runner.release(at);
                if drag.touch() {
                    runner.leave();
                }
            }
            _ => runner.leave(),
        }
    }

    /// A mouse is at this place of its element, or left it.
    pub(crate) fn pointer(&self, run: u64, at: Option<([f32; 2], [f32; 2])>) {
        let Some(runner) = self.in_sight(run) else {
            return;
        };
        match at.map(|(at, size)| runner.pixel(at, size)) {
            Some(Some(at)) => runner.hover(at),
            Some(None) => {}
            None => runner.leave(),
        }
    }
}

/// Key of the element of the widget at `key` in its post.
pub(crate) fn element_key(key: &Key) -> String {
    format!("widget-{}-{}", key.post, key.slot)
}

#[cfg(test)]
impl Widgets {
    /// Run `run` of the widget at `key` without a process.
    pub(crate) fn run_unanswered(&mut self, run: u64, key: Key) {
        self.runners
            .push(Runner::new(run, key, Worker::unanswered()));
    }

    /// `run` ended with `error`.
    pub(crate) fn fail(&self, run: u64, error: &str) {
        let runner = self.runner(run).expect("a runner");
        runner.worker.answer(Err(anyhow::anyhow!("{error}")));
    }

    /// What `run` was told by a mouse or finger since the last call.
    pub(crate) fn heard(&self, run: u64) -> Vec<Input> {
        let runner = self.runner(run).expect("a runner");
        let inputs = runner.worker.take_inputs();
        inputs.into_iter().map(|(_, input)| input).collect()
    }

    /// The theme colours `run` was told last.
    pub(crate) fn colors_of(&self, run: u64) -> Option<Arc<str>> {
        self.runner(run).expect("a runner").worker.state().colors
    }

    /// How many pictures of ended widgets are kept.
    pub(crate) fn kept(&self) -> usize {
        self.last.len()
    }

    /// `run` drew `pixels` for the place it has now.
    pub(crate) fn draw(&self, run: u64, pixels: (u32, u32)) {
        let runner = self.runner(run).expect("a runner");
        let (revision, _) = runner.area.get().expect("a place");
        let surface = Surface {
            pixels,
            scale: 1.0,
            width: 400.0,
        };
        let output = Canvas {
            surface,
            pixels: Pixels::from_rgba(
                pixels.0,
                pixels.1,
                [255, 0, 0, 255].repeat((pixels.0 * pixels.1) as usize),
            ),
        };
        runner.worker.answer(Ok(Update { revision, output }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;
    use bkpr_foreground_transport::MessageAttachment;
    use bkpr_widget_client::{Programs, WIDGET_MIME};

    const ROOM: Room = Room {
        scale: 2.0,
        column: 354.0,
        screen: [390.0, 700.0],
    };

    fn posted() -> MessageAttachment {
        fixtures::attachment("card", "card.psychoscript", WIDGET_MIME, 9)
    }

    /// One running widget per name of `posts`, none with a process, all in sight.
    fn running<const N: usize>(posts: [&str; N]) -> (Widgets, started::Widgets, [u64; N]) {
        let support = Support::Ready(Arc::new(Programs::new("/host".into(), None, None)));
        let (mut widgets, mut started) = (Widgets::default(), started::Widgets::default());
        let runs = posts.map(|post| {
            let key = Key {
                post: post.into(),
                slot: 0,
            };
            let run = started.start(key, &posted().posted, &support).unwrap().run;
            started.loaded(run, Ok("x".into()));
            assert_eq!(started.take_loaded(), Some((run, "x".into())));
            started.seen(run, true);
            widgets.run_unanswered(run, started.key(run).unwrap().clone());
            run
        });
        widgets.room.set(Some(ROOM));
        widgets.present(&started, Sight::Transcript);
        (widgets, started, runs)
    }

    /// `run` drew a surface of `pixels` for the area numbered `revision`.
    fn draw(widgets: &Widgets, run: u64, revision: u64, pixels: (u32, u32)) {
        let surface = Surface {
            pixels,
            scale: 2.0,
            width: 400.0,
        };
        let output = Canvas {
            surface,
            pixels: Pixels::new(),
        };
        let runner = widgets.runner(run).unwrap();
        runner.worker.answer(Ok(Update { revision, output }));
    }

    #[test]
    fn the_app_hears_of_a_surface_once_and_frames_go_straight_to_its_image() {
        let mut frames = Frames::default();
        let surface = Surface {
            pixels: (2, 1),
            scale: 1.0,
            width: 2.0,
        };
        let area = area(ROOM, false).unwrap();
        frames.resize(area, surface).unwrap();
        frames.changed([0, 0, 2, 1]);
        let shown = frames.encode(&[1, 1, 1, 255, 2, 2, 2, 255]).unwrap();
        let shown = shown.expect("a new surface").output;
        assert_eq!(shown.pixels.rgba(), [1, 1, 1, 255, 2, 2, 2, 255]);

        // Only what changed is copied.
        frames.changed([1, 0, 2, 1]);
        assert!(
            frames
                .encode(&[9, 9, 9, 255, 3, 3, 3, 255])
                .unwrap()
                .is_none()
        );
        assert_eq!(shown.pixels.rgba(), [1, 1, 1, 255, 3, 3, 3, 255]);

        // The old picture stays until the app takes the new size.
        frames.resize(area, surface).unwrap();
        frames.changed([0, 0, 2, 1]);
        assert!(frames.encode(&[4; 8]).unwrap().is_some());
        assert_eq!(shown.pixels.rgba(), [1, 1, 1, 255, 3, 3, 3, 255]);
    }

    #[test]
    fn a_narrow_column_shrinks_the_layout_and_a_full_screen_fills_its_place() {
        let inline = area(ROOM, false).unwrap();
        assert_eq!((inline.width, inline.limit), (800, (708, 864)));
        assert!(!inline.enlarge);
        let full = area(ROOM, true).unwrap();
        assert_eq!((full.width, full.limit), (800, (780, 1400)));
        assert!(full.enlarge);
        let wide = Room {
            column: 1000.0,
            ..ROOM
        };
        assert_eq!(area(wide, false).unwrap().width, 1280);
        let hidden = Room {
            screen: [390.0, 0.0],
            ..ROOM
        };
        assert_eq!(area(hidden, true), None);
    }

    #[test]
    fn a_picture_for_an_outdated_place_is_not_shown() {
        let (mut widgets, mut started, [run]) = running(["a"]);
        draw(&widgets, run, 1, (708, 300));
        assert!(widgets.ready(&mut started).changed);
        assert_eq!(widgets.size(run), Some([354.0, 150.0]));

        started.maximize(run);
        widgets.present(&started, Sight::Maximized);
        draw(&widgets, run, 1, (708, 200));
        assert_eq!(widgets.ready(&mut started), News::default());
        draw(&widgets, run, 2, (780, 330));
        assert!(widgets.ready(&mut started).changed);
        assert_eq!(widgets.picture(run).unwrap().1, (780, 330));
        // Its post keeps the room it had.
        assert_eq!(widgets.size(run), Some([354.0, 150.0]));
    }

    /// Draws and presses the widget that every client is compared with, then does the same in a
    /// phone's column.
    #[test]
    #[ignore = "needs BKPR_WIDGET_HOST and BKPR_MATCHED_FRAMES"]
    fn matched_frames() {
        use bkpr_widget_client::matched;

        type Frame = (Vec<u8>, (u32, u32));

        /// Take frames like the app until exactly these buttons are lit, in a layout `width`
        /// points wide.
        fn until(
            widgets: &mut Widgets,
            started: &mut started::Widgets,
            run: u64,
            width: f32,
            lit: &[usize],
        ) -> Frame {
            let deadline = std::time::Instant::now() + matched::PATIENCE;
            loop {
                widgets.present(started, Sight::Transcript);
                widgets.ready(started);
                assert!(started.has(run), "the widget ended");
                let frame = (widgets.picture(run)).map(|(pixels, size)| (pixels.rgba(), size));
                let now =
                    (frame.as_ref()).and_then(|(pixels, size)| matched::lit(pixels, *size, width));
                if now.as_deref() == Some(lit) {
                    return frame.unwrap();
                }
                let waits = std::time::Instant::now() < deadline;
                assert!(waits, "{now:?} instead of {lit:?}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        /// The first frame and the one after every press, of a new widget in `room`.
        fn drawn(room: Room, width: f32, step: [f32; 2]) -> [Frame; 2] {
            let support = Support::Ready(matched::programs());
            let (mut widgets, mut started) = (Widgets::default(), started::Widgets::default());
            let key = Key {
                post: "matched".into(),
                slot: 0,
            };
            let run = started.start(key, &posted().posted, &support).unwrap().run;
            started.loaded(run, Ok(matched::SCRIPT.into()));
            started.seen(run, true);
            widgets.follow(&mut started, &support);
            widgets.room.set(Some(room));
            *widgets.colors.get_mut() = Some((true, matched::colors()));
            let start = until(&mut widgets, &mut started, run, width, &[]);
            let size = widgets.size(run).unwrap();
            let shrink = [size[0] / width, size[1] / matched::SIZE.1 as f32];
            let mut last = start.clone();
            for (presses, lit) in matched::presses(step, width) {
                for [x, y] in presses {
                    widgets.tap(run, [x * shrink[0], y * shrink[1]], size);
                }
                last = until(&mut widgets, &mut started, run, width, &lit);
            }
            [start, last]
        }

        let room = Room {
            scale: 1.0,
            column: matched::SIZE.0 as f32,
            ..ROOM
        };
        let frames = drawn(room, matched::SIZE.0 as f32, [9.0, 18.0]);
        for (name, (pixels, size)) in ["start", "pressed"].into_iter().zip(&frames) {
            matched::save("rune", name, *size, pixels);
        }
        let [(_, size), _] = drawn(ROOM, LAYOUT_WIDTH, [4.0, 4.0]);
        assert_eq!(size.0, 708);
    }

    /// What a script leaves to the theme follows it, from the first frame on, in the post and on
    /// the whole screen. The script's own colours and its state stay.
    #[test]
    #[ignore = "needs BKPR_WIDGET_HOST"]
    fn drawn_content_follows_the_theme_without_starting_again() {
        use bkpr_widget_client::matched;

        const SCRIPT: &str = r##"
const ui = require("@rune/ui");
let pressed = false;
module.exports = { render() { return ui.col({ w: "full" }, [
  ui.box({ w: 40, h: 40, fill: "card", onPress() { pressed = true; } }),
  ui.box({ w: 40, h: 40, fill: ui.hex("#ff0000") }),
  ui.box({ w: 40, h: 40, fill: pressed ? "accent" : "error" }),
  ui.box({ w: 40, h: 40, fill: "text" }),
]); } };
"##;
        let room = Room {
            scale: 1.0,
            column: 300.0,
            screen: [390.0, 700.0],
        };
        let support = Support::Ready(matched::programs());
        let (mut widgets, mut started) = (Widgets::default(), started::Widgets::default());
        let key = Key {
            post: "theme".into(),
            slot: 0,
        };
        let run = started.start(key, &posted().posted, &support).unwrap().run;
        started.loaded(run, Ok(SCRIPT.into()));
        started.seen(run, true);
        widgets.follow(&mut started, &support);

        let look = |widgets: &Widgets| {
            let (pixels, (width, height)) = widgets.picture(run)?;
            let rgba = pixels.rgba();
            Some([0.5, 1.5, 2.5, 3.5].map(|row| {
                let x = (width as f32 / 20.0) as usize;
                let y = (height as f32 * row / 4.0) as usize;
                let at = (y * width as usize + x) * 4;
                [rgba[at], rgba[at + 1], rgba[at + 2]]
            }))
        };
        let wanted = |dark: bool, pressed: bool| {
            let colors = Palette::new(dark).widget_colors();
            let state = if pressed { colors[7] } else { colors[10] };
            [colors[1], [255, 0, 0], state, colors[2]]
        };
        // Shows it like the app until it looks like this, on the whole screen in a larger surface
        // of its own. Returns how it looked at first.
        let until = |widgets: &mut Widgets,
                     started: &mut started::Widgets,
                     sight: Sight,
                     dark: bool,
                     pressed: bool| {
            let deadline = std::time::Instant::now() + matched::PATIENCE;
            let mut first = None;
            loop {
                widgets.frame(room, &Palette::new(dark));
                widgets.present(started, sight);
                widgets.ready(started);
                assert!(started.has(run), "the widget ended");
                let now = look(widgets);
                first = first.or(now);
                let enlarged = (widgets.picture(run))
                    .is_some_and(|(_, (width, _))| width as f32 > room.column);
                let maximized = matches!(sight, Sight::Maximized);
                if enlarged == maximized && now == Some(wanted(dark, pressed)) {
                    return first;
                }
                let waits = std::time::Instant::now() < deadline;
                assert!(waits, "{now:?} instead of {:?}", wanted(dark, pressed));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        let post = Sight::Transcript;
        let first = until(&mut widgets, &mut started, post, false, false);
        assert_eq!(first, Some(wanted(false, false)), "another theme at first");
        widgets.tap(run, [20.0, 20.0], widgets.size(run).unwrap());
        until(&mut widgets, &mut started, post, false, true);
        until(&mut widgets, &mut started, post, true, true);
        started.maximize(run);
        until(&mut widgets, &mut started, Sight::Maximized, true, true);
        until(&mut widgets, &mut started, Sight::Maximized, false, true);
        started.restore();
        until(&mut widgets, &mut started, post, true, true);
    }

    /// Prints what widgets that change all the time cost here: how large and how many their
    /// frames are, and whether the pixel budget holds them back. It judges nothing.
    #[test]
    #[ignore = "measures for 15 seconds, and needs BKPR_WIDGET_HOST"]
    fn frame_baseline() {
        use bkpr_widget_client::matched;
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        const SCRIPT: &str = r##"
const ui = require("@rune/ui");
module.exports = { render() { return ui.col({ w: "full", h: 432, fill: ui.hex("#0f172a") }, [
  ui.box({ key: "busy", w: "full", h: 432, fill: ui.hex("#60a5fa"), loop: "blink:1.2:0.25" }),
]); } };
"##;
        const SAMPLE: Duration = Duration::from_secs(5);

        struct Drawn {
            at: Instant,
            size: (u32, u32),
            changed: u64,
            copying: Duration,
        }

        /// The app's own encoder, and a note of each frame.
        #[derive(Default)]
        struct Counted {
            frames: Frames,
            changed: u64,
            drawn: Arc<Mutex<Vec<Drawn>>>,
        }

        impl Encoder for Counted {
            type Output = Canvas;

            fn resize(&mut self, area: Area, surface: Surface) -> anyhow::Result<()> {
                self.frames.resize(area, surface)
            }

            fn changed(&mut self, rect: [u32; 4]) {
                let [left, top, right, bottom] = rect.map(u64::from);
                self.changed += (right - left) * (bottom - top) * 4;
                self.frames.changed(rect);
            }

            fn encode(&mut self, pixels: &[u8]) -> anyhow::Result<Option<Encoded<Canvas>>> {
                let at = Instant::now();
                let encoded = self.frames.encode(pixels);
                self.drawn.lock().unwrap().push(Drawn {
                    at,
                    size: self.frames.size,
                    changed: std::mem::take(&mut self.changed),
                    copying: at.elapsed(),
                });
                encoded
            }
        }

        for (name, count, maximized) in [
            ("one in its post", 1, false),
            ("two in their posts", 2, false),
            ("one on the full screen", 1, true),
        ] {
            let support = Support::Ready(matched::programs());
            let (mut widgets, mut started) = (Widgets::default(), started::Widgets::default());
            widgets.room.set(Some(ROOM));
            let mut logs = Vec::new();
            for slot in 0..count {
                let key = Key {
                    post: "busy".into(),
                    slot,
                };
                let run = (started.start(key.clone(), &posted().posted, &support))
                    .unwrap()
                    .run;
                started.loaded(run, Ok(SCRIPT.into()));
                let (_, script) = started.take_loaded().unwrap();
                started.seen(run, true);
                if maximized {
                    started.maximize(run);
                }
                let encoder = Counted::default();
                logs.push(encoder.drawn.clone());
                let programs = matched::programs();
                let prepare = move |_: &_| programs.script(|| Ok(script));
                let worker = Worker::start(&LIMITS, encoder, prepare).unwrap();
                widgets.runners.push(Runner::new(run, key, worker));
            }
            let sight = if maximized {
                Sight::Maximized
            } else {
                Sight::Transcript
            };
            let mut until = |done: &dyn Fn(&Widgets) -> bool, limit: Duration| {
                let deadline = Instant::now() + limit;
                while !done(&widgets) && Instant::now() < deadline {
                    widgets.present(&started, sight);
                    widgets.ready(&mut started);
                    std::thread::sleep(Duration::from_millis(2));
                }
                done(&widgets)
            };
            let drawn = |widgets: &Widgets| widgets.runners.iter().all(|own| own.shown.is_some());
            assert!(until(&drawn, matched::PATIENCE), "{name}: nothing drawn");
            for log in &logs {
                log.lock().unwrap().clear();
            }
            until(&|_| false, SAMPLE);
            for log in &logs {
                let log = log.lock().unwrap();
                assert!(log.len() > 1, "{name}: nothing moved");
                let sorted = |times: Vec<Duration>| {
                    let mut times = times;
                    times.sort_unstable();
                    times
                };
                let intervals = log.windows(2).map(|pair| pair[1].at - pair[0].at);
                let intervals = sorted(intervals.collect());
                let copying = sorted(log.iter().map(|drawn| drawn.copying).collect());
                let changed: Vec<_> = log.iter().map(|drawn| drawn.changed).collect();
                let largest = changed.iter().max().unwrap();
                let share = largest * logs.len() as u64 * 1_000_000 / PIXELS.cpu;
                println!(
                    "{name}: {:?} px, {} frames, {} changed bytes in all, {largest} at most; \
                     interval median {:?}, longest {:?}, the budget asks for {:?}; \
                     copying median {:?}",
                    log[0].size,
                    log.len(),
                    changed.iter().sum::<u64>(),
                    intervals[intervals.len() / 2],
                    intervals[intervals.len() - 1],
                    Duration::from_micros(share),
                    copying[copying.len() / 2],
                );
            }
        }
    }

    #[test]
    fn a_covered_widget_pauses_and_loses_its_press() {
        let (mut widgets, mut started, [a, b]) = running(["a", "b"]);
        for run in [a, b] {
            draw(&widgets, run, 1, (708, 300));
        }
        widgets.ready(&mut started);
        let state = |run: u64| widgets.runner(run).unwrap().worker.state();
        assert!(state(a).visible && state(b).visible);
        assert_eq!(state(a).sharing, 2);

        widgets.runner(a).unwrap().press((3, 4));
        widgets.present(&started, Sight::None);
        assert!(!state(a).visible && !state(b).visible);
        let (x, y) = OUTSIDE;
        assert_eq!(
            widgets.heard(a),
            [
                Input::Move(3, 4),
                Input::Down(3, 4),
                Input::Up(x, y),
                Input::Leave
            ]
        );
        widgets.tap(a, [1.0, 1.0], [354.0, 150.0]);
        assert_eq!(widgets.heard(a), []);
        assert_eq!(widgets.heard(b), []);
    }

    #[test]
    fn a_tap_lands_on_the_pixel_under_it() {
        let (mut widgets, mut started, [run]) = running(["a"]);
        // Nothing is drawn yet.
        widgets.tap(run, [1.0, 1.0], [10.0, 10.0]);
        assert_eq!(widgets.heard(run), []);
        draw(&widgets, run, 1, (708, 300));
        widgets.ready(&mut started);
        widgets.tap(run, [177.0, 50.0], [354.0, 150.0]);
        assert_eq!(
            widgets.heard(run),
            [
                Input::Move(354, 100),
                Input::Down(354, 100),
                Input::Up(354, 100),
                Input::Leave
            ]
        );
    }

    #[test]
    fn a_failure_or_a_stop_ends_only_its_own_widget() {
        let (mut widgets, mut started, [a, b, c]) = running(["a", "b", "c"]);
        started.maximize(a);
        widgets.keep_last(1, |_| true);
        for run in [a, b] {
            draw(&widgets, run, 1, (708, 300));
        }
        assert!(widgets.ready(&mut started).moves);
        let runner = widgets.runner(a).unwrap();
        runner.worker.answer(Err(anyhow::anyhow!("broken")));
        let news = widgets.ready(&mut started);
        assert!(news.changed && news.moves);
        assert!(!started.has(a) && widgets.runner(a).is_none());

        let key = |post: &str| Key {
            post: post.into(),
            slot: 0,
        };
        started.stop(&key("b"));
        widgets.follow(&mut started, &Support::Unknown);
        assert!(widgets.runner(b).is_none() && widgets.runner(c).is_some());

        // Their pictures stay until their cards closed, or their posts are gone.
        for post in ["a", "b"] {
            let (_, _, size) = widgets.last(&key(post)).expect("a picture");
            assert_eq!(size, [354.0, 150.0], "{post}");
        }
        assert!(widgets.closed(&key("a")) && !widgets.closed(&key("a")));
        widgets.keep_last(1, |post| post != "b");
        assert_eq!(widgets.kept(), 0);

        // Or the app stopped reading their channel, or reads it anew.
        for watch in [0, 2] {
            let (mut widgets, mut started, [a]) = running(["a"]);
            widgets.keep_last(1, |_| true);
            draw(&widgets, a, 1, (708, 300));
            widgets.ready(&mut started);
            started.stop(&key("a"));
            widgets.follow(&mut started, &Support::Unknown);
            assert_eq!(widgets.kept(), 1);
            widgets.keep_last(1, |_| true);
            assert_eq!(widgets.kept(), 1);
            widgets.keep_last(watch, |_| true);
            assert_eq!(widgets.kept(), 0, "{watch}");
        }
        widgets.clear();
        assert!(widgets.runner(c).is_none());
    }

    #[test]
    fn a_script_is_never_run_without_programs() {
        let (mut widgets, mut started, []) = running([]);
        let support = Support::Ready(Arc::new(Programs::new("/host".into(), None, None)));
        let key = Key {
            post: "a".into(),
            slot: 0,
        };
        let request = (started.start(key.clone(), &posted().posted, &support)).unwrap();
        started.loaded(request.run, Ok("x".into()));
        widgets.follow(&mut started, &Support::Missing);
        assert!(widgets.runners.is_empty() && !started.has(request.run));
        assert_eq!(started.run(&key), None);
    }
}
