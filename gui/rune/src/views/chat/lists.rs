//! The lists floating at either side of the chat: its members on the left, the workspace's
//! channels on the right.
//!
//! One progress from 0 (away) to 1 (in place) carries a list, whether a button, a swipe or the
//! Back gesture moves it. Every row turns it into its own sideways offset, later the further down
//! it is, so a list comes in and leaves as a wave. The offsets are live values: moving a list
//! neither rebuilds the page nor lays it out.

use super::{choose, footer_top};
use crate::app::AppState;
use crate::back::BackLayer;
use crate::chat::{Chat, MemberList, mentionable};
use crate::fonts::block_line;
use crate::icons;
use crate::motion::Travel;
use crate::theme::{self, Palette};
use crate::ui::{ListItem, lit_glass, mono, sans};
use crate::views::Insets;
use bkpr_foreground_transport::{ChannelEntry, ChannelRosterEntry, OpenQuestions};
use bkpr_protocol::channels::{ParticipantId, ParticipantKind};
use bkpr_protocol::roles::WorkspaceRole;
use rune::{Drag, El, Live, Phase, ScrollPos, ScrollSpec, Transition, Tx, col, icon, row, text};
use std::cell::{Cell, RefCell};
use std::time::Duration;

/// The touch target includes half the gap on either side of the visible pill.
const PILL: f32 = 34.0;
const ITEM_GAP: f32 = 5.0;
/// Width of the rows on either side.
const CHANNELS: f32 = 200.0;
const MEMBERS: f32 = 224.0;
/// Room beside the rows for their shadow.
const SHADOW: f32 = 16.0;
/// Distance from the header's circles to the first item, which adds half an [`ITEM_GAP`].
const TOP_GAP: f32 = 2.0;
/// Least distance from the last item to the footer.
const BOTTOM_GAP: f32 = 12.0;

/// Full travel of one pill and the interval between consecutive starts, in seconds.
const SECONDS: f32 = 0.5;
const STAGGER: f32 = 0.04;
/// Blend a release velocity into the steady wave without re-easing the whole list.
const HANDOVER: f32 = 0.12;
/// Without news for this long, whatever moved a list by hand has stopped.
const STILL: f64 = 0.1;
/// The part of a row's way that a swipe has to bring the row in front for a list to stay, or to
/// take it away again.
const COMMIT: f32 = 1.0 / 3.0;
/// Points per second at which a swipe is let go to finish on its own.
const FLICK: f32 = 500.0;
/// Travel before Rune hands a touch to the swipe, which the rows don't jump over.
const SLOP: f32 = 8.0;

/// Which list, by the side it floats at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The channel's members, at the left edge.
    Members,
    /// The workspace's channels, at the right edge.
    Channels,
}

impl Side {
    /// The direction in which its rows leave.
    fn outward(self) -> f32 {
        match self {
            Self::Members => -1.0,
            Self::Channels => 1.0,
        }
    }

    /// Width of its rows on a page `width` wide, for text at `scale`.
    fn row_width(self, width: f32, scale: f32) -> f32 {
        let own = match self {
            Self::Members => MEMBERS,
            Self::Channels => CHANNELS,
        };
        let room = width - theme::BACK_INSET - SHADOW;
        (own * scale.max(1.0)).min(room).max(0.0)
    }

    /// How far rows `width` wide move, until even their shadow is past the edge.
    fn travel(width: f32) -> f32 {
        width + theme::BACK_INSET + SHADOW
    }
}

/// A drag advances the clock by the finger's displacement, independent of how
/// far any individual pill has eased.
#[derive(Clone, Copy)]
enum Curve {
    Automatic,
    Drag,
    Released { at: f32, returning: bool },
}

impl Curve {
    fn distance(self, phase: f32, lag: f32) -> f32 {
        let part = (phase - lag).clamp(0.0, 1.0);
        match self {
            Self::Automatic => ease(part),
            Self::Drag => dragged(part, lag),
            Self::Released { at, returning } => {
                let start = (at - lag).clamp(0.0, 1.0);
                if returning {
                    1.0 - finish(1.0 - start, 1.0 - part, lag)
                } else {
                    finish(start, part, lag)
                }
            }
        }
    }
}

/// Start and land with zero velocity and acceleration.
fn ease(t: f32) -> f32 {
    t * t * t * (10.0 + t * (6.0 * t - 15.0))
}

/// The leading pill stays under the finger. Round just the ends of each follower's
/// travel, with a constant slope between them.
fn dragged(t: f32, lag: f32) -> f32 {
    if lag == 0.0 {
        return t;
    }
    const RAMP: f32 = 0.03;
    let edge = t.min(1.0 - t);
    let distance = if edge < RAMP {
        edge * edge / (2.0 * RAMP)
    } else {
        edge - RAMP * 0.5
    } / (1.0 - RAMP);
    if t < 0.5 { distance } else { 1.0 - distance }
}

/// Keep each moving row's speed at release and land at zero speed.
fn finish(start: f32, part: f32, lag: f32) -> f32 {
    if start == 0.0 {
        return ease(part);
    }
    if part <= start {
        return dragged(part, lag);
    }
    let t = (part - start) / (1.0 - start);
    dragged(part + (1.0 - part) * t * t, lag)
}

/// A free-running wave or a continuation from the speed at which it was interrupted.
#[derive(Clone, Copy)]
struct Run {
    from: f32,
    to: f32,
    since: f64,
    speed: f32,
}

impl Run {
    /// The progress and speed at `clock`, and whether the last visible pill has landed.
    fn at(&self, clock: f64, ways: f32) -> (f32, f32, bool) {
        let elapsed = (clock - self.since) as f32;
        let direction = (self.to - self.from).signum();
        let steady = 1.0 / (SECONDS * ways);
        let start = if (self.to - self.from).abs() == 1.0 && self.speed == 0.0 {
            steady
        } else {
            (direction * self.speed).clamp(-steady, 3.0 * steady)
        };
        // Integrate the eased change in speed so release and steady motion meet
        // without a step in either velocity or acceleration.
        let blend = elapsed.min(HANDOVER);
        let t = blend / HANDOVER;
        let extra = (start - steady) * blend * (1.0 - t.powi(3) * (2.5 - t * (3.0 - t)));
        let speed = steady + (start - steady) * (1.0 - ease(t));
        let position = self.from + direction * (elapsed * steady + extra);
        let progress = position.clamp(0.0, 1.0);
        (progress, speed * direction, progress == self.to)
    }
}

struct List {
    side: Side,
    /// It takes input over the page. A list that is not open is being pulled in or leaves.
    open: bool,
    /// It opened while the draft was being written. The field keeps its focus, and with it the
    /// soft keyboard, so the list must not be a modal, which would take that.
    beside_field: bool,
    progress: Cell<f32>,
    /// Both directions start at the top. Keep the same path on interruption.
    leaving: bool,
    curve: Curve,
    /// Progress a second, by hand or by itself.
    speed: f32,
    /// When and where it last was.
    seen: Option<(f64, f32)>,
    /// Where it goes by itself.
    to: Option<f32>,
    /// The motion there, from the first frame of it on.
    run: Option<Run>,
}

impl List {
    fn orient(&mut self, curve: Curve) {
        if self.progress.get() == 0.0 || self.progress.get() == 1.0 {
            self.leaving = self.progress.get() == 1.0;
            self.curve = curve;
        }
    }

    fn phase(&self) -> f32 {
        let progress = self.progress.get();
        if self.leaving {
            1.0 - progress
        } else {
            progress
        }
    }

    /// It goes nowhere by itself any more.
    fn stop(&mut self) {
        (self.to, self.run) = (None, None);
    }

    /// Learn how fast it is moved by hand.
    fn watch(&mut self, clock: f64) {
        let now = self.progress.get();
        if let Some((at, before)) = self.seen
            && clock > at
        {
            if now == before && clock - at < STILL {
                return;
            }
            self.speed = (now - before) / (clock - at) as f32;
        }
        self.seen = Some((clock, now));
    }
}

/// What the finger on the page does to the lists.
#[derive(Clone, Copy, Default, PartialEq)]
enum Grab {
    /// Nothing: there is none, or what it held is gone.
    #[default]
    None,
    /// It is down and has not moved yet.
    Down,
    /// It moves the shown list, which was this far when it took it.
    Holds(f32),
}

/// Both lists, of which at most one shows.
#[derive(Default)]
pub struct Lists {
    list: Option<List>,
    grab: Grab,
    /// The offsets of the shown list's rows.
    rows: RefCell<Vec<Live<[f32; 2]>>>,
    /// Rows scrolled past the top of the shown list.
    scrolled: Cell<f32>,
    /// The last row in sight, counted from the first one there.
    last: Cell<f32>,
    /// Width of the page and the text scale it was last built with.
    page: Cell<(f32, f32)>,
    /// When [`Self::poll`] last ran, and the frame before that, of a 60th of a second at most. It
    /// can run more than once in a frame.
    polled: f64,
    frame: f64,
    /// The rows move as one, by hand only.
    reduced: Cell<bool>,
}

impl Lists {
    /// The list that takes input over the page.
    pub fn open(&self) -> Option<Side> {
        self.list
            .as_ref()
            .filter(|list| list.open)
            .map(|list| list.side)
    }

    /// The list that shows, if only in part.
    pub fn shown(&self) -> Option<Side> {
        self.list.as_ref().map(|list| list.side)
    }

    /// Whether the open list leaves the draft its focus.
    pub(crate) fn beside_field(&self) -> bool {
        self.list
            .as_ref()
            .is_some_and(|list| list.open && list.beside_field)
    }

    /// The list that is open or being pulled in.
    pub(crate) fn wanted(&self) -> Option<Side> {
        if matches!(self.grab, Grab::Holds(_)) {
            self.shown()
        } else {
            self.open()
        }
    }

    /// How far the shown list is in place.
    #[cfg(test)]
    pub(crate) fn progress(&self) -> f32 {
        self.list.as_ref().map_or(0.0, |list| list.progress.get())
    }

    /// Drop whatever shows at once, and what a finger holds with it.
    pub(crate) fn drop_all(&mut self) {
        self.list = None;
        self.grab = Grab::None;
    }

    /// Open the list at `side` instead of any other, or let the shown one leave. `writing` is
    /// whether the draft has the focus.
    pub(crate) fn show(&mut self, side: Option<Side>, writing: bool, reduced: bool) {
        self.reduced.set(reduced);
        self.grab = Grab::None;
        let open = side.is_some();
        let beside_field = if self.open().is_some() {
            self.beside_field()
        } else {
            writing
        };
        if let Some(side) = side {
            self.present(side);
        }
        let Some(list) = &mut self.list else {
            return;
        };
        list.open = open;
        list.beside_field = beside_field;
        self.run_to(if open { 1.0 } else { 0.0 });
    }

    /// Have the list at `side` there, from where it is or from outside.
    fn present(&mut self, side: Side) {
        if self.shown() == Some(side) {
            return;
        }
        self.list = Some(List {
            side,
            open: false,
            beside_field: false,
            progress: Cell::new(0.0),
            leaving: false,
            curve: Curve::Automatic,
            speed: 0.0,
            seen: None,
            to: None,
            run: None,
        });
        self.rows.borrow_mut().clear();
        self.scrolled.set(0.0);
        self.last.set(0.0);
    }

    fn run_to(&mut self, to: f32) {
        let ways = self.ways();
        let Some(list) = &mut self.list else {
            return;
        };
        let left = (to - list.progress.get()).abs();
        if left <= 0.0 || self.reduced.get() {
            list.progress.set(to);
            list.stop();
            if to <= 0.0 {
                self.list = None;
            }
            self.place();
            return;
        }
        list.orient(Curve::Automatic);
        if matches!(list.curve, Curve::Drag) {
            list.curve = Curve::Released {
                at: list.phase() * ways,
                returning: list.leaving == (to == 1.0),
            };
        }
        (list.to, list.run) = (Some(to), None);
    }

    /// Put the shown list where the Back gesture has it, or back in place once that let go.
    pub(crate) fn follow(&mut self, travel: Travel) {
        let Some(list) = self.list.as_mut().filter(|list| list.open) else {
            return;
        };
        if let Some(held) = travel.held() {
            list.orient(Curve::Drag);
            list.stop();
            list.progress.set(1.0 - held);
            self.grab = Grab::None;
            self.place();
        } else if list.to.is_none() && list.progress.get() < 1.0 && self.grab == Grab::None {
            list.speed = 0.0;
            self.run_to(1.0);
        }
    }

    /// Move the shown list on to `clock`. Returns whether it is gone now, and when to be called
    /// again.
    pub(crate) fn poll(&mut self, clock: f64) -> (bool, Option<Duration>) {
        if clock > self.polled {
            self.frame = (clock - self.polled).min(1.0 / 60.0);
            self.polled = clock;
        }
        let frame = self.frame;
        let ways = self.ways();
        let Some(list) = &mut self.list else {
            return (false, None);
        };
        let Some(to) = list.to else {
            list.watch(clock);
            return (false, None);
        };
        if list.seen.is_some_and(|(at, _)| clock - at > STILL) && list.run.is_none() {
            list.speed = 0.0;
        }
        let (from, speed) = (list.progress.get(), list.speed);
        // What already moves doesn't rest for the frame that hands it over.
        let since = if speed == 0.0 { clock } else { clock - frame };
        let run = list.run.get_or_insert(Run {
            from,
            to,
            since,
            speed,
        });
        let (progress, speed, arrived) = run.at(clock, ways);
        list.progress.set(progress);
        list.speed = speed;
        list.seen = Some((clock, progress));
        if !arrived {
            self.place();
            return (false, Some(Duration::ZERO));
        }
        list.stop();
        let gone = list.progress.get() <= 0.0;
        if gone {
            self.list = None;
        }
        self.place();
        (gone, None)
    }

    /// The finger that is down moved `dx` points sideways since. `available` are the lists it may
    /// pull in. Returns whether it moves one.
    fn pull(&mut self, dx: f32, available: impl Fn(Side) -> bool) -> bool {
        let moved = dx - dx.clamp(-SLOP, SLOP);
        if self.grab == Grab::Down {
            let side = self.open().unwrap_or(if dx > 0.0 {
                Side::Members
            } else {
                Side::Channels
            });
            if !available(side) {
                self.grab = Grab::None;
                return false;
            }
            self.present(side);
            let list = self.list.as_mut().expect("present");
            list.orient(Curve::Drag);
            self.grab = Grab::Holds(list.progress.get());
        }
        let (ways, page) = (self.ways(), self.page.get());
        let (Grab::Holds(from), Some(list)) = (self.grab, &mut self.list) else {
            return false;
        };
        // The row in front keeps up with the finger.
        let reach = Side::travel(list.side.row_width(page.0, page.1)) * ways;
        list.stop();
        list.progress
            .set((from - list.side.outward() * moved / reach).clamp(0.0, 1.0));
        self.place();
        true
    }

    /// Where the finger lets the list go, at `velocity` points per second sideways, or `None` if
    /// it held none.
    fn release(&mut self, velocity: f32, cancelled: bool) -> Option<Option<Side>> {
        let Grab::Holds(_) = std::mem::take(&mut self.grab) else {
            return None;
        };
        let (ways, page) = (self.ways(), self.page.get());
        let list = self.list.as_mut()?;
        let inward = -list.side.outward() * velocity;
        let reach = Side::travel(list.side.row_width(page.0, page.1)) * ways;
        list.speed = if cancelled { 0.0 } else { inward / reach };
        list.seen = None;
        let stays = if cancelled {
            list.open
        } else if inward.abs() > FLICK {
            inward > 0.0
        } else if list.open {
            (1.0 - list.progress.get()) * ways < COMMIT
        } else {
            list.progress.get() * ways >= COMMIT
        };
        Some(stays.then_some(list.side))
    }

    /// How many ways of one row the row `below` the first lags behind it.
    fn lag(&self, below: f32) -> f32 {
        if self.reduced.get() {
            return 0.0;
        }
        below.clamp(0.0, self.last.get()) * (STAGGER / SECONDS)
    }

    /// The whole motion in ways of one row, from the first row's start until the last one in
    /// sight lands.
    fn ways(&self) -> f32 {
        1.0 + self.lag(self.last.get())
    }

    /// Where row `index` is, beside its place.
    fn offset(&self, index: usize) -> [f32; 2] {
        let Some(list) = &self.list else {
            return [0.0; 2];
        };
        let lag = self.lag(index as f32 - self.scrolled.get().floor());
        let distance = list.curve.distance(list.phase() * self.ways(), lag);
        let part = if list.leaving {
            1.0 - distance
        } else {
            distance
        };
        let (width, scale) = self.page.get();
        let travel = Side::travel(list.side.row_width(width, scale));
        [(1.0 - part) * travel * list.side.outward(), 0.0]
    }

    fn place(&self) {
        for (index, row) in self.rows.borrow().iter().enumerate() {
            row.snap(self.offset(index));
        }
    }

    /// The live offset of row `index`.
    fn row(&self, index: usize) -> Live<[f32; 2]> {
        let mut rows = self.rows.borrow_mut();
        while rows.len() <= index {
            let offset = self.offset(rows.len());
            rows.push(Live::new(offset));
        }
        rows[index].clone()
    }

    /// The page is built `page.0` wide for text at the scale `page.1`.
    fn lay_out(&self, page: (f32, f32), reduced: bool) {
        if self.page.replace(page) != page || self.reduced.replace(reduced) != reduced {
            self.place();
        }
    }

    /// The rows in sight end with the one `last` below the first.
    fn reach(&self, last: f32) {
        let before = self.ways();
        if self.last.replace(last) == last {
            return;
        }
        // The first row stays where the finger that pulls it in has it.
        if let (Grab::Holds(_), Some(list)) = (self.grab, &self.list)
            && !list.open
        {
            (list.progress).set((list.progress.get() * before / self.ways()).min(1.0));
        }
        self.place();
    }

    /// Hold the list at `side` as a swipe does that has brought its first row `part` of its way.
    pub(crate) fn hold(&mut self, side: Side, part: f32) {
        self.present(side);
        self.grab = Grab::Holds(0.0);
        if let Some(list) = &mut self.list {
            list.progress.set(part);
        }
        self.place();
    }

    /// End the motion under way at once.
    pub(crate) fn land(&mut self) {
        if let Some(list) = &mut self.list
            && let Some(to) = list.to
        {
            list.stop();
            list.progress.set(to);
            self.place();
        }
    }
}

/// `element` takes sideways swipes that pull a list in, or push the open one out. Anything in it
/// that scrolls sideways keeps its own, and so does whatever scrolls up and down.
pub(super) fn swiped(element: El) -> El {
    element
        .on_drag(swipe)
        .claims_drag_axis(true)
        .touch_drag_axis(true)
}

fn swipe(s: &mut AppState, drag: &mut Drag, tx: &mut Tx) {
    match drag.phase {
        Phase::Down => {
            s.lists.grab = Grab::Down;
            tx.live_only();
        }
        Phase::Move => {
            let reachable = matches!(s.back_layer(), Some(BackLayer::Page | BackLayer::ChatList));
            let sides =
                [Side::Members, Side::Channels].map(|side| (side, reachable && s.lists_side(side)));
            let before = s.lists.shown();
            s.lists.pull(drag.dx, |side| sides.contains(&(side, true)));
            if s.lists.shown() == before {
                tx.live_only();
            } else {
                s.touched();
                s.flush();
            }
        }
        Phase::Up => match s.lists.release(drag.velocity[0], drag.cancelled()) {
            Some(side) => s.show_list(side),
            None => tx.live_only(),
        },
    }
}

fn close(s: &mut AppState) {
    s.show_list(None);
}

/// The button of the header that opens the list at `side`, or closes it.
pub(super) fn toggle(side: Side) -> impl Fn(&mut AppState) + Clone + 'static {
    move |s| {
        let open = s.lists.open() == Some(side);
        s.show_list((!open).then_some(side));
    }
}

/// Note how the page is built, whether a list shows or not.
pub(super) fn lay_out(s: &AppState, insets: Insets) {
    s.lists.lay_out(
        (insets.width, s.type_scale.get()),
        s.gesture.reduced_motion.get(),
    );
}

struct Rows<'a> {
    s: &'a AppState,
    p: &'a Palette,
    items: Vec<El>,
    width: f32,
    pill: f32,
}

impl Rows<'_> {
    fn slot(&self) -> f32 {
        self.pill + ITEM_GAP
    }

    fn push(
        &mut self,
        [key, label]: [&str; 2],
        lit: bool,
        enabled: bool,
        content: El,
        action: impl Fn(&mut AppState, &mut Tx) + 'static,
    ) {
        let offset = self.s.lists.row(self.items.len());
        let item = ListItem {
            key,
            label,
            size: [self.width, self.slot(), self.pill],
            lit,
            enabled,
        };
        self.items.push(
            item.build(content, self.p, action)
                .preserve_focus_on_press(true)
                .a11y_selected(lit)
                .live_offset(&offset),
        );
    }
}

/// The shown list over the whole page, with `back` to close it while it is open. It lies between
/// the header and the footer, and scrolls there.
pub(super) fn surface(
    s: &AppState,
    chat: &Chat,
    side: Side,
    back: Option<El>,
    insets: Insets,
    p: &Palette,
) -> El {
    let scale = s.type_scale.get();
    let width = side.row_width(insets.width, scale);
    // Android drops blur for the whole layer above ten regions. Keep the gaps sharp
    // and reserve the regions for the fixed controls, regardless of list length.
    let mut solid = *p;
    solid.appearance.glass = false;
    let mut rows = Rows {
        s,
        p: &solid,
        items: Vec::new(),
        width,
        pill: (PILL * scale.max(1.0)).round(),
    };
    match side {
        Side::Channels => channels(chat, scale, &mut rows),
        Side::Members => members(chat, scale, &mut rows),
    }
    let slot = rows.slot();
    let whole = rows.items.len() as f32 * slot;
    let bottom = insets.height - footer_top(s, insets) - BOTTOM_GAP + ITEM_GAP / 2.0;
    let below = super::HEADER + TOP_GAP;
    // Without room for two items below the header, the list lies over it, clear of Back.
    let (top, inset) = if bottom - below >= whole.min(2.0 * slot) {
        (below, 0.0)
    } else {
        let clear = match side {
            Side::Members => theme::BACK_SIZE + SHADOW,
            Side::Channels => 0.0,
        };
        (theme::BACK_INSET, clear)
    };
    let edge = theme::BACK_INSET + inset;
    let (name, label, left, right) = match side {
        Side::Members => ("member-menu", "Members", edge, SHADOW),
        Side::Channels => ("channel-menu", "Channels", SHADOW, edge),
    };
    let height = whole.min((bottom - top).max(0.0));
    s.lists.reach(((height / slot).ceil() - 1.0).max(0.0));
    let viewport = col()
        .key(format!("{name}-drop"))
        .w(width + left + right)
        .h(height)
        .scroll(ScrollSpec::default())
        .on_scroll_offset_state(move |s: &mut AppState, at: ScrollPos, tx: &mut Tx| {
            s.lists.scrolled.set(at.offset[1].max(0.0) / slot);
            tx.live_only();
        })
        .child(
            col()
                .key(format!("{name}-items"))
                .pl(left)
                .pr(right)
                .children(rows.items),
        );
    let viewport = match side {
        Side::Members => viewport.pin(Some(0.0), Some(top), None, None),
        Side::Channels => viewport.pin(None, Some(top), Some(0.0), None),
    };
    let surface = col()
        .key(name)
        .mount_whole()
        .transition(Transition::none())
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0));
    if s.lists.open() != Some(side) {
        return surface.child(viewport).inert().a11y_hidden();
    }
    let surface = if s.lists.beside_field() {
        surface.on_escape(|s: &mut AppState, _: &mut Tx| close(s))
    } else {
        surface.modal(false, close)
    };
    swiped(surface)
        // No press in it, or beside it, moves the focus, which would open or close the keyboard.
        .preserve_focus_on_press(true)
        .role("dialog")
        .label(label)
        .child(
            rune::el()
                // A whole press closes it: Android starts its Back swipe as a touch there.
                .key(format!("{name}-beside"))
                .a11y_hidden()
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .on_background_press(close),
        )
        .children(back.map(|back| back.preserve_focus_on_press(true)))
        .child(viewport)
}

fn caption(label: &str, scale: f32, lit: bool, p: &Palette) -> El {
    text(label.to_owned())
        .font(sans(14.0 * scale, if lit { 700.0 } else { 500.0 }))
        .color(if lit { lit_glass(p).1 } else { p.ink })
        .truncate()
        .min_w(0.0)
}

/// The count of the forms waiting in a channel, which stands out where its policy asks for it.
fn waiting(open: &OpenQuestions, height: f32, scale: f32, p: &Palette) -> El {
    let tint = if open.needs_attention {
        p.amber
    } else {
        p.secondary
    };
    let size = 20.0 * scale.max(1.0);
    row()
        .h(size)
        .min_w(size)
        .px(6.0)
        .radius(size / 2.0)
        .center()
        .fill(tint.alpha(0.16))
        .border(1.0, tint.alpha(0.6))
        .pin(None, Some((height - size) / 2.0), Some(9.0), None)
        .child(
            text(open.count.to_string())
                .font(sans(12.0 * scale, 700.0))
                .color(tint),
        )
        .a11y_hidden()
}

fn channels(chat: &Chat, scale: f32, rows: &mut Rows<'_>) {
    let p = rows.p;
    let selected = chat.reader.selected.as_ref().map(|channel| &channel.id);
    let listed = chat.reader.channels.iter();
    let choices: Vec<&ChannelEntry> = listed.flat_map(|channels| channels.choices()).collect();
    for channel in choices {
        let id = channel.id.0.clone();
        let lit = selected == Some(&channel.id);
        let check = lit.then(|| {
            icon(&icons::CHECK, 16.0)
                .color(lit_glass(p).1)
                .pin(Some(14.0), Some((rows.pill - 16.0) / 2.0), None, None)
                .a11y_hidden()
        });
        let open = chat.reader.open_questions(channel);
        let label = match open.map(|open| open.count) {
            None => channel.name.clone(),
            Some(1) => format!("{}, 1 question waiting", channel.name),
            Some(count) => format!("{}, {count} questions waiting", channel.name),
        };
        let content = row()
            .px(34.0)
            .center()
            .children(check)
            .child(caption(&channel.name, scale, lit, p))
            .children(open.map(|open| waiting(open, rows.pill, scale, p)));
        rows.push(
            [&format!("menu-{id}"), &label],
            lit,
            true,
            content,
            move |s, _| choose(s, id.clone()),
        );
    }
    let action = (chat.reader.channels.as_ref()).and_then(|channels| channels.page_action());
    if let Some(action) = action {
        rows.push(
            ["page-channels", action],
            false,
            !chat.reader.catalog_lookup.pending(),
            row()
                .px(14.0)
                .center()
                .child(caption(action, scale, false, p)),
            |s, _| s.connected_chat(|chat, generation| chat.page_channels(generation)),
        );
    }
}

fn members(chat: &Chat, scale: f32, rows: &mut Rows<'_>) {
    let p = rows.p;
    let note = match chat.member_list() {
        MemberList::Listed {
            members,
            models_current,
        } => {
            let editable = chat.editable();
            for member in members {
                push_member(member, editable, models_current, scale, rows);
            }
            return;
        }
        MemberList::Loading => "Loading members…",
        MemberList::Failed => "Members unavailable. Retry",
    };
    rows.push(
        ["members-note", note],
        false,
        matches!(chat.member_list(), MemberList::Failed),
        row()
            .px(14.0)
            .center()
            .child(caption(note, scale, false, p)),
        |s, _| s.chat(|chat, _| chat.want_members(true)),
    );
}

fn push_member(
    member: &ChannelRosterEntry,
    editable: bool,
    models_current: bool,
    scale: f32,
    rows: &mut Rows<'_>,
) {
    let p = rows.p;
    let person = &member.participant;
    let reachable = mentionable(member);
    let role = member.role.as_ref().map(|held| match held.role {
        WorkspaceRole::Coordinator => "Coordinator",
    });
    let font = mono(13.5 * scale, 700.0);
    let name = text(person.display_name.clone())
        .min_h(block_line(&font))
        .font(font)
        .color(p.chat_name(person))
        .truncate()
        .grow(1.0)
        .min_w(0.0);
    let note = role.or(
        (person.kind == ParticipantKind::User && person.display_name != "You").then_some("You"),
    );
    let identity = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(name)
        .children(note.map(|note| text(note).font(sans(12.0 * scale, 400.0)).color(p.muted)));
    let id = person.id.as_ref();
    let mut label = if reachable {
        format!("Mention {}", person.display_name)
    } else {
        format!("{} can't be mentioned right now", person.display_name)
    };
    let model = member
        .model
        .as_deref()
        .filter(|_| models_current)
        .map(|model| {
            let caption = model.display_name();
            label.push_str(", ");
            label.push_str(caption);
            text(caption.to_owned())
                .key("member-model")
                .transition(Transition::none())
                .w_full()
                .font(sans(11.0 * scale, 400.0))
                .color(p.muted)
                .truncate()
                .a11y_hidden()
        });
    let content = col()
        .px(14.0)
        .justify_center()
        .opacity(if reachable { 1.0 } else { 0.55 })
        .child(identity)
        .children(model);
    let picked: ParticipantId = person.id.clone();
    rows.push(
        [&format!("member-{id}"), &label],
        false,
        reachable && editable,
        content,
        move |s, _| s.mention(&picked),
    );
}
