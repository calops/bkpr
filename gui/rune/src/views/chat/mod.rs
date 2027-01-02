//! Workspace chat: the floating glass header over the transcript, with the back button and
//! breadcrumb above the current channel and the buttons of its [`lists`], and the footer with the
//! draft.

pub mod form;
pub mod lists;
pub mod post;
pub(crate) mod table;
pub mod viewer;
pub mod widget;

use super::identity::IdentityPill;
use super::{Bars, Insets};
use crate::app::{AppState, page_paper};
use crate::back::BackLayer;
use crate::chat::{Chat, Scroll, Status, form_key, post_key};
use crate::icons;
#[cfg(target_os = "android")]
use crate::model::Command;
use crate::model::{Occurrence, Page};
use crate::motion;
use crate::theme::{self, Palette};
use crate::ui::{
    Blur, CHIPS_GAP, COMPOSER_RADIUS, COMPOSER_RIM, ComposerText, GlassLayer, action_surface,
    announced, back_button, body, caps, composer_action, composer_chips, composer_editor,
    composer_face, draft_chip, glass, glass_circle, glass_control, in_view, sans, spinner,
    under_bars,
};
use bkpr_mobile_core::chat_images::{Cancellation, Key as ImageKey};
use lists::Side;
use rune::{
    Cx, El, FileDialogOptions, GridTrack, IntoPressHandler, Key, KeyEvent, Runtime, ScrollGlide,
    ScrollPos, ScrollSource, ScrollSpec, Span, Transition, Tx, col, icon, row, text,
};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

/// Distance from the back button to the channel bar below it.
const BAR_GAP: f32 = 8.0;
/// Distance from the channel bar to the status pill.
const DROP_GAP: f32 = 5.0;
/// Side margin of the footer.
const FOOTER_MARGIN: f32 = 12.0;
/// Room between the last post and the footer.
const FOOTER_GAP: f32 = 16.0;
/// How near the top older posts are read.
const OLDER_WITHIN: f32 = 64.0;
/// Travel of a page that fits, in points, so a drag can still ask for older posts.
const OLDER_TRAVEL: f32 = 2.0;
/// One arrow key press.
const LINE_SCROLL: f32 = 40.0;
/// Height of the pill that names the current channel.
const CHANNEL_PILL: f32 = 36.0;
/// Distance between it and the buttons beside it.
const PILL_GAP: f32 = 12.0;
/// Key of the transcript's scroll viewport.
pub(crate) const TRANSCRIPT: &str = "transcript";
const DRAFT: &str = "draft";
const POST_NOTE: &str = "post-note";

/// Bottom of the channel bar below the safe area.
const HEADER: f32 = theme::BACK_INSET + 2.0 * theme::BACK_SIZE + BAR_GAP;

/// Distance from the page's usable bottom to the footer, which short windows drop.
fn footer_margin(height: f32) -> f32 {
    if height >= 140.0 { FOOTER_MARGIN } else { 0.0 }
}

/// Distance from the page's bottom to the top of the chat footer.
pub fn footer_top(s: &AppState, insets: Insets) -> f32 {
    footer_margin(insets.height) + s.chat_footer
}

/// The chat page, with the system's text scale applied to transcript content.
pub fn page(s: &AppState, p: &Palette, insets: Insets, cx: &Cx<AppState>) -> El {
    let Some(chat) = &s.model.chat else {
        return col();
    };
    let text_scale = cx.system_text_scale();
    lists::lay_out(s, insets);
    let inset = theme::BACK_INSET;
    let bar_top = inset + theme::BACK_SIZE + BAR_GAP;
    let open = s.lists.open();
    let (back_label, back_layer) = match open {
        Some(Side::Channels) => ("Close channels", BackLayer::ChatList),
        Some(Side::Members) => ("Close members", BackLayer::ChatList),
        None if s.model.back_page() == Some(Page::Home) => ("Back to sessions", BackLayer::Page),
        None => ("Back to workspaces", BackLayer::Page),
    };
    // The floating header's surfaces sit a few points apart, so they blur as one layer.
    let mut header = GlassLayer::new(p);
    // In a short window the footer reaches the header, whose covered surfaces make way for it.
    let limit = insets.height - footer_top(s, insets);
    let above_footer = |surface: El, bottom: f32| {
        let covered = open.is_none() && limit < bottom;
        let surface = surface
            .opacity(if covered { 0.0 } else { 1.0 })
            .opacity_motion(theme::FEEDBACK);
        if covered {
            surface.inert().a11y_hidden()
        } else {
            surface
        }
    };
    let first_row = inset + theme::BACK_SIZE;
    header.surface(
        "back",
        theme::BACK_SIZE / 2.0,
        |e| {
            let e = e
                .size(theme::BACK_SIZE, theme::BACK_SIZE)
                .pin(Some(inset), Some(inset), None, None)
                // It moves between the page and the open list, and nothing of it may fade on the way.
                .transition(Transition::none())
                .mount_whole();
            above_footer(e, first_row)
        },
        back_button(back_label, p, Blur::Plate, s.closes(back_layer)),
    );
    IdentityPill::workspace(
        &chat.place.session_name,
        &chat.place.workspace_name,
        s.model.remote_offline(&chat.place.remote),
        p,
    )
    .place(
        &mut header,
        [inset + theme::BACK_SIZE + 8.0, inset, inset],
        |e| above_footer(e, first_row),
        p,
    );
    let (plates, faces) = header.into_parts();
    let mut faces = faces.into_iter();
    let back = faces.next();
    // The open list holds the back button, which closes it, so both stay live over the rest.
    let (back, close) = if open.is_some() {
        (None, back)
    } else {
        (back, None)
    };
    // Under a list that leaves the draft its focus, which a modal would take, the rest of the page
    // is out of reach here.
    let behind = |element: El| {
        if s.lists.beside_field() {
            element.inert().a11y_hidden()
        } else {
            element
        }
    };
    let bar = channel_bar(
        s,
        chat,
        insets.width - 2.0 * inset,
        |e| above_footer(e, HEADER),
        p,
    )
    .pin(Some(inset), Some(bar_top), Some(inset), None);
    let mut page = col()
        .w_full()
        .h_full()
        .child(behind(lists::swiped(under_bars(
            transcript(s, chat, p, insets, text_scale),
            insets.bars,
            page_paper(Page::Chat, p),
        ))))
        .children(plates)
        .child(behind(bar));
    // The status pill sizes itself, so it keeps its own blur. It paints over the bar's shadow,
    // so at light blurs it batches apart from the header while it shows.
    if let Some(status) = chat.status() {
        page = page.child(behind(motion::feedback(
            row()
                .key("chat-status-row")
                .justify_center()
                .child(status_pill(status, p))
                .pin(
                    Some(16.0),
                    Some(bar_top + theme::BACK_SIZE + DROP_GAP),
                    Some(16.0),
                    None,
                ),
            motion::fade(),
        )));
    }
    page = page.children(back).children(faces).child(footer(
        s,
        chat,
        p,
        insets,
        covers_form(s, chat, insets, cx),
    ));
    if let Some(side) = s.lists.shown() {
        let list = lists::surface(s, chat, side, close, insets, p);
        page = page.child(if open.is_some() {
            s.takes_back(list)
        } else {
            list
        });
    }
    page
}

/// The current channel's name between the buttons of the members and the channels, in a box
/// `width` wide. `place` gates each of them.
fn channel_bar(s: &AppState, chat: &Chat, width: f32, place: impl Fn(El) -> El, p: &Palette) -> El {
    const SIZE: f32 = theme::BACK_SIZE;
    let mut layer = GlassLayer::new(p);
    let mut circle = |side: Side, glyph, key: &str, label: &str, column| {
        if s.lists_side(side) {
            layer.surface(
                key,
                SIZE / 2.0,
                |e| place(e.size(SIZE, SIZE).grid_place(column, 1, 0, 1)),
                glass_circle(
                    glyph,
                    label,
                    s.lists.open() == Some(side),
                    p,
                    Blur::Plate,
                    lists::toggle(side),
                )
                .preserve_focus_on_press(true),
            );
        }
    };
    circle(Side::Members, &icons::PEOPLE, "members", "Members", 0);
    circle(Side::Channels, &icons::HASH, "channels", "Channels", 4);
    let name = chat.channel_name();
    if !name.is_empty() {
        let scale = s.type_scale.get().clamp(1.0, SIZE / CHANNEL_PILL);
        let height = CHANNEL_PILL * scale;
        layer.surface(
            "channel-pill",
            height / 2.0,
            // In a column as wide as the pill, which its blur can only take from there.
            |e| {
                place(
                    e.h(height)
                        .my((SIZE - height) / 2.0)
                        .max_w((width - 2.0 * (SIZE + PILL_GAP)).max(0.0))
                        .grid_place(2, 1, 0, 1),
                )
            },
            glass(height, p, Blur::Plate)
                .role("status")
                .label(format!("Current channel {name}"))
                .px(18.0)
                .center()
                .child(
                    text(name.to_owned())
                        .font(sans(15.0 * scale, 700.0))
                        .color(p.ink)
                        .truncate()
                        .min_w(0.0)
                        .a11y_hidden(),
                ),
        );
    }
    let side = GridTrack::fixed(SIZE);
    let space = GridTrack::fr(1.0);
    rune::el()
        .key("channel-bar")
        .h(SIZE)
        .grid_columns(&[side, space, GridTrack::auto(), space, side])
        .children(layer.into_children())
}

/// Size of the circle that jumps to the latest post, and its distance from the composer.
const JUMP: f32 = 44.0;
const JUMP_GAP: f32 = 8.0;
/// What the circle covers of the chat above the composer, and the button beside it that jumps to
/// the oldest question.
const JUMP_ROOM: f32 = JUMP + JUMP_GAP;

/// Largest text of the button for waiting questions, which is no higher than the circle.
const MAX_WAITING_SCALE: f32 = 1.6;

/// How many forms the button that jumps to the oldest one counts.
fn waiting_forms(s: &AppState) -> Option<u32> {
    let chat = s.model.chat.as_ref()?;
    chat.open_questions().map(|open| open.count)
}

/// The room that button takes from the end of the transcript, which it would cover there.
fn waiting_room(s: &AppState) -> f32 {
    if waiting_forms(s).is_some() {
        JUMP_ROOM
    } else {
        0.0
    }
}

/// Whether the buttons above the composer would cover what sends a form. They make way for it.
fn covers_form(s: &AppState, chat: &Chat, insets: Insets, cx: &Cx<AppState>) -> bool {
    let bottom = insets.top + insets.height - footer_top(s, insets);
    let covers = move |[_, y, _, h]: [f32; 4]| y < bottom && y + h > bottom - JUMP_ROOM;
    (chat.rows().filter(|row| row.form.is_some()))
        .flat_map(|row| form::deciding(&row.id))
        .any(|row| cx.window_layout_with(&row, covers) == Some(true))
}

/// The button that jumps to the oldest of `count` forms.
fn waiting(count: u32, enabled: bool, p: &Palette, scale: f32) -> El {
    let caption = if count == 1 {
        "1 question".to_owned()
    } else {
        format!("{count} questions")
    };
    let button = glass_control(JUMP, p, Blur::Plate)
        .role("button")
        .label(format!("{caption} waiting. Show the oldest"))
        .focusable(enabled)
        .px(16.0)
        .gap(6.0)
        .center()
        .preserve_focus_on_press(true)
        .on_press(|s: &mut AppState| s.chat(|chat, _| chat.find_open_question()))
        .child(
            rune::el()
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .radius(JUMP / 2.0)
                .border(1.0, p.amber.alpha(0.7))
                .a11y_hidden(),
        )
        .child(
            icon(&icons::ARROW_LEFT, 15.0 * scale)
                .color(p.amber)
                .rotate(std::f32::consts::FRAC_PI_2)
                .a11y_hidden(),
        )
        .child(
            text(caption)
                .font(sans(14.0 * scale, 700.0))
                .color(p.amber)
                .truncate()
                .min_w(0.0)
                .a11y_hidden(),
        );
    if enabled {
        button
    } else {
        button.opacity(0.6).aria_disabled(true)
    }
}

/// The identity and last sequence of a transcript eligible for live motion.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tail {
    visit: Occurrence,
    watch: u64,
    sequence: u64,
}

impl Tail {
    fn shown(s: &AppState) -> Option<Self> {
        let chat = s.model.chat.as_ref()?;
        (s.model.page == Page::Chat && s.model.alert_opening().is_none() && chat.takes_arrivals())
            .then(|| Self {
                visit: chat.occurrence,
                watch: chat.watching(),
                sequence: chat.reader.history.last(),
            })
    }

    fn same_watch(self, other: Self) -> bool {
        self.visit == other.visit && self.watch == other.watch
    }
}

/// The range of posts added by live events in one frame.
#[derive(Default)]
pub(crate) struct Arrivals {
    batch: Option<(u64, Tail, Tail)>,
}

impl Arrivals {
    fn add(&mut self, frame: u64, before: Tail, after: Tail) {
        let start = self
            .batch
            .filter(|(at, _, end)| *at == frame && *end == before)
            .map_or(before, |(_, start, _)| start);
        self.batch = Some((frame, start, after));
    }

    fn sequences(&self, chat: &Chat) -> Option<(u64, u64)> {
        let (_, start, end) = self.batch?;
        (chat.occurrence == end.visit && chat.watching() == end.watch)
            .then_some((start.sequence, end.sequence))
    }
}

/// Sample the tail only for live posts, not watch catch-up or reads for a notification.
pub(crate) fn before_arrival(s: &AppState, event: &crate::model::Event) -> Option<Tail> {
    use crate::model::Event;
    use bkpr_foreground_transport::{ChannelUpdate, PostOutcome};

    let tail = Tail::shown(s)?;
    match event {
        Event::Channel(watch, ChannelUpdate::Appended(_)) if *watch == tail.watch => Some(tail),
        Event::Posted {
            outcome: PostOutcome::Accepted(_),
            ..
        } => Some(tail),
        _ => None,
    }
}

/// Fade only the rows inserted by this event. A pinned viewport starts one glide; further
/// appends change its bottom target without restarting it, and wheel/touch can take over.
pub(crate) fn arrive(s: &mut AppState, before: Tail, tx: &mut Tx) {
    let Some(after) = Tail::shown(s)
        .filter(|after| before.same_watch(*after) && before.sequence < after.sequence)
    else {
        return;
    };
    let chat = s.model.chat.as_ref().expect("shown transcript");
    if !chat.position.follows || chat.scroll.is_some() || s.gesture.reduced_motion.get() {
        return;
    }

    s.chat_arrivals.add(tx.frame_id(), before, after);
    tx.animated();
    if chat.position.offset >= s.chat_end - 0.5 {
        // Detach before layout. A finite target beyond the content tracks the changing
        // bottom and re-pins there, without the pre-jump of scroll_to_bottom on large bursts.
        tx.release_stick_bottom(TRANSCRIPT);
        tx.scroll_to_glide(
            TRANSCRIPT,
            0.0,
            f32::MAX,
            ScrollGlide::new().pre_jump(false),
        );
    }
}

// ---- transcript -------------------------------------------------------------------------------

/// The posts, laid out for a viewport that reaches under the system bars.
fn transcript(s: &AppState, chat: &Chat, p: &Palette, insets: Insets, text_scale: f32) -> El {
    let bars = insets.bars;
    let bottom = insets.height - footer_top(s, insets) - waiting_room(s);
    s.chat_band
        .set([HEADER, bottom.max(HEADER)].map(|y| insets.top + y));
    let channel = chat
        .reader
        .selected
        .as_ref()
        .map_or("", |ch| ch.id.as_ref());
    let mut content = col()
        .key(format!("transcript-content-{}-{channel}", chat.occurrence))
        .mount_whole()
        .transition(Transition::none())
        .w_full()
        .px(post::GUTTER)
        .pt(bars.top + HEADER + post::GUTTER)
        .pb(bars.bottom + footer_top(s, insets) + waiting_room(s) + FOOTER_GAP)
        .children(post::transcript(s, chat, insets.width, p, text_scale));
    if chat.reader.history.older.is_some() {
        content = content.min_h(bars.top + insets.height + bars.bottom + OLDER_TRAVEL);
    }
    if let Some(empty) = chat.empty() {
        content = content.child(body(empty, 14.0 * text_scale, p.muted));
    }
    col()
        .key(TRANSCRIPT)
        .role("region")
        .label("Channel messages")
        .focusable(true)
        .keyboard_focus_only()
        .tab_index(-1)
        .no_focus_ring()
        .scroll(ScrollSpec::stick_bottom())
        .scroll_anchor()
        .scroll_margin(
            (bars.top + HEADER).max(bars.bottom + footer_top(s, insets) + waiting_room(s))
                + FOOTER_MARGIN,
        )
        .on_scroll_offset_state(move |s: &mut AppState, at: ScrollPos, tx: &mut Tx| {
            scrolled(s, at, bars, tx);
        })
        .on_any_press(|s: &mut AppState, _, _, tx: &mut Tx| {
            s.touched();
            tx.live_only();
        })
        .child(content)
}

/// On a prepend, hold the old first post's body, which can gain or lose an author header.
/// If the reader has passed it, Rune already anchors the visible content.
pub(crate) fn keep_reading(s: &AppState, chat: &Chat, first: u64, tx: &mut Tx) {
    let post = crate::chat::post_key(first);
    let body = post::body_path(&post);
    let at_top = chat.position.offset <= 0.5;
    let [top, bottom] = s.chat_band.get();
    let watch = chat.watching();
    tx.read_presented(body.clone(), move |s: &mut AppState, shown, tx| {
        if s.model.page != Page::Chat
            || s.model.chat.as_ref().is_none_or(|chat| {
                chat.watching() != watch || chat.position.follows || chat.scroll.is_some()
            })
        {
            return;
        }
        match shown {
            Some(([_, y, _, h], _)) if at_top || y < bottom && y + h > top => {
                tx.keep_on_screen(body);
            }
            None if at_top => tx.keep_on_screen(post),
            _ => {}
        }
    });
}

/// The transcript moved.
fn scrolled(s: &mut AppState, at: ScrollPos, bars: Bars, tx: &mut Tx) {
    s.chat_viewport = at.viewport[1] - bars.top - bars.bottom;
    let offered = offers_jump(s);
    let paged = follow(s, at);
    if offers_jump(s) != offered {
        // Rune does not count scrolling as input, and shows or drops the circle at once without
        // a cause.
        tx.animated();
    } else if !paged {
        tx.live_only();
    }
}

/// Whether the jump circle is offered, and over what.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct JumpOffer {
    visit: Occurrence,
    watch: u64,
    offered: bool,
}

impl JumpOffer {
    /// Both are about one channel in one visit of the chat, and only one of them offers it.
    fn turns(self, other: Self) -> bool {
        (self.visit, self.watch) == (other.visit, other.watch) && self.offered != other.offered
    }

    /// The key of its circle. Rune gives a press to whatever has its element's path by then, so
    /// no other channel or visit may share it.
    pub(crate) fn key(self) -> String {
        format!("jump-latest-{}-{}", self.visit, self.watch)
    }
}

/// The offer of the chat on screen.
pub(crate) fn jump_offer(s: &AppState) -> Option<JumpOffer> {
    let chat = (s.model.chat.as_ref()).filter(|_| s.model.page == Page::Chat)?;
    Some(JumpOffer {
        visit: chat.occurrence,
        watch: chat.watching(),
        offered: offers_jump(s),
    })
}

/// The offer a backend result changed, painted for one more view. The posts land in one commit,
/// and the next one fades the circle alone: an animated commit would also move the posts, and
/// landing them in it would cut short what still moves in them.
#[derive(Default)]
pub struct JumpHold {
    held: Option<JumpOffer>,
    presented: Cell<bool>,
}

impl JumpHold {
    /// A result took the offer from `was` to `is`.
    pub(crate) fn keep(&mut self, was: Option<JumpOffer>, is: Option<JumpOffer>) {
        // Results that change nothing here never put off the fade of an earlier one.
        if let Some((was, is)) = was.zip(is).filter(|(was, is)| was.turns(*is)) {
            // What is on screen, which an offer that came and went before a view never was.
            let painted = JumpOffer {
                offered: self.paints(was),
                ..was
            };
            self.held = painted.turns(is).then_some(painted);
            self.presented.set(false);
        }
    }

    /// Whether the circle is painted where `offer` holds.
    pub(crate) fn paints(&self, offer: JumpOffer) -> bool {
        offer.offered != self.held.is_some_and(|held| held.turns(offer))
    }

    /// Whether anything is held.
    #[cfg(test)]
    pub(crate) fn holds(&self) -> bool {
        self.held.is_some()
    }

    /// A view was built.
    pub(crate) fn present(&self) {
        self.presented.set(true);
    }
}

/// Let go of a held jump circle once its posts are in place. Returns whether it now fades.
pub(crate) fn settle_jump(s: &mut AppState, tx: &mut Tx) -> bool {
    if s.jump_hold.held.is_none() {
        return false;
    }
    if !s.jump_hold.presented.get() {
        tx.wake_after(Duration::ZERO);
        return false;
    }
    let held = s.jump_hold.held.take();
    let fades = held
        .zip(jump_offer(s))
        .is_some_and(|(held, is)| held.turns(is));
    if fades {
        tx.animated();
    }
    fades
}

/// Whether buttons may float above the composer. While an answer is typed, little is left above the
/// keyboard, and they would cover the end of its form.
fn clear_footer(s: &AppState) -> bool {
    s.lists.open().is_none() && s.answers.focused().is_none()
}

/// Whether the circle that jumps to the latest post shows.
pub(crate) fn offers_jump(s: &AppState) -> bool {
    let away = |chat: &Chat| {
        let left = !chat.position.follows && !chat.rests_at_end;
        chat.reader.history.newer || (s.chat_overflows && left)
    };
    clear_footer(s) && s.model.chat.as_ref().is_some_and(away)
}

/// Remember where the transcript is, and read the next page at either end. Returns whether it
/// asked for one.
fn follow(s: &mut AppState, at: ScrollPos) -> bool {
    s.chat_end = at.max[1].max(0.0);
    let opening = s.model.chat.as_ref().is_some_and(|chat| {
        let run = (chat.arriving.as_ref()).and_then(|arriving| chat.widgets.run(&arriving.key));
        run.is_some_and(|run| s.widgets.size(run).is_some())
    });
    let Some(chat) = &mut s.model.chat else {
        return false;
    };
    let travel = if chat.reader.history.older.is_some() {
        OLDER_TRAVEL
    } else {
        0.0
    };
    s.chat_overflows = at.max[1] > travel + 0.5;
    let before = chat.position;
    let offset = at.offset[1].clamp(0.0, at.max[1].max(0.0));
    chat.position.offset = offset;
    let by_hand = matches!(at.source, ScrollSource::Direct | ScrollSource::Momentum);
    let at_end = offset >= at.max[1] - 1.0;
    if by_hand {
        chat.arriving = None;
    }
    // The scroll that goes along with an opening card is a frame behind its height.
    if !at_end && (by_hand || !opening) {
        chat.rests_at_end = false;
    }
    if by_hand {
        chat.position.follows = at_end;
        if offset < before.offset && offset <= OLDER_WITHIN && chat.may_load_older() {
            chat.position.follows = false;
            s.chat(|chat, _| chat.load_older());
            return true;
        }
        if offset > before.offset && at_end && chat.may_load_newer() {
            s.chat(|chat, _| chat.load_latest());
            return true;
        }
    }
    false
}

/// Perform a transcript movement the chat asked for.
pub fn perform(scroll: Scroll, instant: bool, tx: &mut Tx) {
    match scroll {
        Scroll::Latest => tx.scroll_to_bottom_instant(TRANSCRIPT),
        Scroll::To(offset) => {
            tx.release_stick_bottom(TRANSCRIPT);
            tx.scroll_to_instant(TRANSCRIPT, 0.0, offset);
        }
        Scroll::Reveal(key) => reveal(key, instant, tx),
        Scroll::Form { post, sequence } => {
            let form = form_key(&post);
            reveal(form.clone(), instant, tx);
            // A read asked for by another sees the layout with this post in it.
            tx.read_layout(TRANSCRIPT, move |_: &mut AppState, _, tx| {
                show_asker(post_key(sequence), form, instant, tx);
            });
        }
    }
}

fn reveal(key: String, instant: bool, tx: &mut Tx) {
    tx.release_stick_bottom(TRANSCRIPT);
    if instant {
        tx.scroll_center_unless_visible_in_instant(TRANSCRIPT, key);
    } else {
        tx.scroll_into_view(key);
    }
}

/// What a form needs below its top to show its first question and a control, at normal text size.
const FORM_START: f32 = 110.0;

/// Also show who asked with `form`, unless that would push the start of the form out of view.
fn show_asker(post: String, form: String, instant: bool, tx: &mut Tx) {
    let author = post::author_path(&post);
    let asked = Rc::new(Cell::new(None));
    let found = Rc::clone(&asked);
    tx.read_layout(author.clone(), move |_: &mut AppState, at, _| found.set(at));
    tx.read_layout(form, move |s: &mut AppState, form, tx| {
        let (Some([_, asker, _, _]), Some([_, y, _, height])) = (asked.get(), form) else {
            return;
        };
        let [top, bottom] = s.chat_band.get();
        let start = height.min(FORM_START * s.type_scale.get().max(1.0));
        if y + start - asker <= bottom - top {
            reveal(author, instant, tx);
        }
    });
}

/// Keep the transcript where it is while the user opens or closes something in it.
fn hold(s: &mut AppState, tx: &mut Tx) {
    if let Some(chat) = &mut s.model.chat {
        chat.position.follows = false;
    }
    tx.release_stick_bottom(TRANSCRIPT);
}

/// Scroll the transcript with a hardware key no control took.
pub fn scroll_key(s: &mut AppState, key: &KeyEvent, tx: &mut Tx) -> bool {
    if s.lists.open().is_some() || s.composer.focused || s.answers.focused().is_some() {
        return false;
    }
    let Some(chat) = &mut s.model.chat else {
        return false;
    };
    if chat.viewer.is_some() || chat.widgets.maximized().is_some() {
        return false;
    }
    let height = s.chat_viewport;
    let delta = match key.key {
        Key::Home => -f32::MAX,
        Key::End => {
            s.chat(|chat, _| chat.load_latest());
            return true;
        }
        Key::PageUp => -height,
        Key::PageDown => height,
        Key::Up => -LINE_SCROLL,
        Key::Down => LINE_SCROLL,
        _ => return false,
    };
    let offset = (chat.position.offset + delta).max(0.0);
    let older = delta < 0.0 && offset <= OLDER_WITHIN && chat.may_load_older();
    if delta < 0.0 {
        chat.position.follows = false;
        tx.release_stick_bottom(TRANSCRIPT);
    }
    tx.scroll_to_instant(TRANSCRIPT, 0.0, offset);
    if older {
        s.chat(|chat, _| chat.load_older());
    }
    true
}

// ---- channels ---------------------------------------------------------------------------------

fn choose(s: &mut AppState, id: String) {
    s.show_list(None);
    s.connected_chat(|chat, generation| chat.choose(generation, &id));
}

/// A text button without a face of its own, `width` wide with
/// `padding` at its sides.
fn tab<M>(
    key: &str,
    label: &str,
    (width, padding): (f32, f32),
    selected: bool,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let caption = text(label.to_owned())
        .font(sans(
            if width < 58.0 { 12.0 } else { 14.0 },
            if selected { 700.0 } else { 500.0 },
        ))
        .color(if selected { p.ink } else { p.muted })
        .motion(theme::FEEDBACK_SPRING)
        .truncate()
        .min_w(0.0);
    action_surface(
        row()
            .w(width)
            .px(padding)
            .radius(theme::BACK_SIZE / 2.0)
            .center()
            .child(caption),
        key,
        label,
        enabled,
        p,
        action,
    )
}

fn status_pill(status: Status, p: &Palette) -> El {
    let (glyph, caption, retry) = match status {
        Status::Loading(caption) => (spinner(16.0, p), caption.to_owned(), false),
        Status::Warning(error, retry) => (icon(&icons::WARNING, 16.0).color(p.error), error, retry),
        Status::Offline(caption) => (
            icon(&icons::OFFLINE, 16.0).color(p.muted),
            caption.to_owned(),
            false,
        ),
        Status::ReadOnly => (
            icon(&icons::LOCK, 16.0).color(p.muted),
            "Read-only".to_owned(),
            false,
        ),
    };
    let mut pill = glass(32.0, p, Blur::Own)
        .key("chat-status")
        .role("status")
        .label(caption.clone())
        .max_w_full()
        .px(10.0)
        .gap(8.0)
        .center_y()
        .child(glyph)
        .child(announced(caps(caption, p).min_w(0.0)));
    if retry {
        pill = pill.child(
            tab(
                "chat-retry",
                "Retry",
                (68.0, 6.0),
                false,
                true,
                p,
                |s: &mut AppState| s.connected_chat(|chat, generation| chat.retry(generation)),
            )
            .h(32.0),
        );
    }
    pill
}

// ---- footer -----------------------------------------------------------------------------------

/// Rows of the footer grid: plates share each row with their face, so the blur of a surface sized
/// by its content follows it exactly.
#[derive(Default)]
struct FooterGrid {
    tracks: Vec<GridTrack>,
}

impl FooterGrid {
    /// The grid row for the next content-sized row, `gap` points below the previous one.
    fn next(&mut self, gap: f32) -> usize {
        if !self.tracks.is_empty() {
            self.tracks.push(GridTrack::fixed(gap));
        }
        self.tracks.push(GridTrack::auto());
        self.tracks.len() - 1
    }
}

/// The floating footer: the jump-to-latest circle, the draft's status, its files and the
/// composer. Every glass surface in it blurs in one batch with the header's.
///
/// The circle and the button for waiting questions make way where they would `cover` a form.
fn footer(s: &AppState, chat: &Chat, p: &Palette, insets: Insets, covers: bool) -> El {
    let clear = |surface: El| {
        let surface = surface
            .opacity(if covers { 0.0 } else { 1.0 })
            .opacity_motion(theme::FEEDBACK);
        if covers {
            surface.inert().a11y_hidden()
        } else {
            surface
        }
    };
    let width = insets.width - 2.0 * FOOTER_MARGIN;
    let margin = footer_margin(insets.height);
    let mut layer = GlassLayer::new(p);
    let mut grid = FooterGrid::default();
    if let Some(offer) = jump_offer(s).filter(|offer| s.jump_hold.paints(*offer)) {
        layer.surface(
            &offer.key(),
            22.0,
            |e| {
                motion::feedback(
                    clear(e.size(JUMP, JUMP)).pin(
                        None,
                        None,
                        Some(0.0),
                        Some(s.chat_footer + JUMP_GAP),
                    ),
                    motion::fade(),
                )
            },
            jump(offer, p),
        );
    }
    if let Some(count) = waiting_forms(s).filter(|_| clear_footer(s)) {
        let circle = jump_offer(s).is_some_and(|offer| s.jump_hold.paints(offer));
        let beside = if circle { JUMP + JUMP_GAP } else { 0.0 };
        let scale = s.type_scale.get().min(MAX_WAITING_SCALE);
        layer.surface(
            "waiting-questions",
            JUMP / 2.0,
            |e| {
                motion::feedback(
                    clear(e.h(JUMP).max_w((width - beside).max(0.0))).pin(
                        None,
                        None,
                        Some(beside),
                        Some(s.chat_footer + JUMP_GAP),
                    ),
                    motion::fade(),
                )
            },
            waiting(count, chat.may_find_open_question(), p, scale),
        );
    }
    let mut room = insets.height - margin;
    if let Some(note) = chat.post_status() {
        let at = grid.next(0.0);
        let note_height = if chat.can_discard() && insets.width < 345.0 {
            80.0
        } else {
            48.0
        };
        room -= note_height + 5.0;
        layer.surface(
            "post-status",
            note_height / 2.0,
            |e| e.w(width).h(note_height).grid_place(0, 1, at, 1),
            post_note(note, chat.can_discard(), note_height, p),
        );
    }
    if chat.reader.selected.is_some() {
        let editable = chat.editable() && s.lists.open().is_none();
        let files = chat.draft().into_iter().flat_map(|draft| draft.files());
        let chips = files.map(|file| {
            let key = file.key.clone();
            draft_chip(
                &file.key,
                &file.glyph,
                &file.name,
                editable,
                p,
                move |s: &mut AppState| {
                    s.chat(|chat, _| {
                        chat.remove_file(&key);
                        Vec::new()
                    })
                },
            )
        });
        let mut gap = 5.0;
        if let Some((chips, height)) = composer_chips(chips.collect(), room) {
            let at = grid.next(5.0);
            layer.plain(chips.key("draft-chips").grid_place(0, 1, at, 1));
            gap = CHIPS_GAP;
            room -= height + gap;
        }
        let at = grid.next(gap);
        // Keyed so a status line inserted above it never remounts the editor, which would drop
        // its focus and the soft keyboard.
        layer.surface(
            "composer",
            COMPOSER_RADIUS,
            |e| e.grid_place(0, 1, at, 1),
            composer(s, chat, room, p),
        );
    }
    col()
        .key("chat-footer")
        .grid_columns(&[GridTrack::fr(1.0)])
        .grid_rows(&grid.tracks)
        .children(layer.into_children())
        .on_layout_tx(
            |s: &mut AppState, [_, _, _, height]: [f32; 4], tx: &mut Tx| {
                if (s.chat_footer - height).abs() < 0.5 {
                    tx.live_only();
                }
                s.chat_footer = height;
            },
        )
        .pin(Some(FOOTER_MARGIN), None, Some(FOOTER_MARGIN), Some(margin))
}

/// The circle of `offer`. A press acts only while exactly that is still offered, and one that no
/// longer is only paints.
fn jump(offer: JumpOffer, p: &Palette) -> El {
    let circle = glass_control(44.0, p, Blur::Plate)
        .role("button")
        .label("Jump to latest message")
        .focusable(true)
        .keyboard_focus_only()
        .w(44.0)
        .center()
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            if jump_offer(s) == Some(offer) {
                // The circle goes, and Rune would hand its focus to the composer, which opens the
                // soft keyboard.
                tx.focus(TRANSCRIPT, false);
                s.chat(|chat, _| chat.load_latest());
            }
        })
        .child(
            icon(&icons::ARROW_LEFT, 18.0)
                .color(p.ink)
                .rotate(-std::f32::consts::FRAC_PI_2),
        );
    if offer.offered {
        circle
    } else {
        circle.inert().a11y_hidden()
    }
}

fn post_note(note: String, discard: bool, height: f32, p: &Palette) -> El {
    let mut bubble = glass(height, p, Blur::Plate)
        .pl(12.0)
        .pr(6.0)
        .py(4.0)
        .gap(6.0)
        .center_y()
        .child(announced(
            body(note, 13.0, p.secondary)
                .key(POST_NOTE)
                .role("status")
                .max_lines(if height > 48.0 { 4 } else { 2 })
                .grow(1.0)
                .min_w(0.0),
        ));
    if discard {
        bubble = bubble.child(
            tab(
                "discard-draft",
                "Discard draft",
                (106.0, 6.0),
                false,
                true,
                p,
                |s: &mut AppState| {
                    s.chat(|chat, _| {
                        chat.discard();
                        Vec::new()
                    })
                },
            )
            .h_full(),
        );
    }
    bubble
}

fn composer(s: &AppState, chat: &Chat, room: f32, p: &Palette) -> El {
    let enabled = s.lists.open().is_none();
    let label = format!("Message {}", chat.channel_name());
    let placeholder = if chat.writable() {
        label.clone()
    } else {
        format!("{label} (read-only)")
    };
    let editor = composer_editor(
        &s.composer,
        DRAFT,
        &label,
        ComposerText::Message,
        chat.editable(),
        p,
        |s: &mut AppState| &mut s.composer,
    )
    .placeholder(placeholder, p.muted)
    .spans(mention_spans(s, chat, p))
    .on_input_change(|s: &mut AppState, _: &mut Tx| s.draft_edited())
    .on_input_selection(|s: &mut AppState, _: &mut Tx| s.draft_selected())
    .on_submit(send);
    let attach = composer_action(
        "attach",
        &icons::PAPERCLIP,
        "Attach file",
        false,
        enabled && chat.can_attach(),
        p,
        attach,
    );
    let has_text = !s.composer.text.is_empty() || s.composer.is_composing();
    let send = composer_action(
        "post",
        &icons::SEND,
        "Send message",
        true,
        enabled && chat.can_send() && has_text,
        p,
        send,
    );
    composer_face(
        editor,
        room - COMPOSER_RIM,
        vec![attach, send],
        p,
        Blur::Plate,
    )
}

/// The members named in the draft, as their names look in the transcript. None while the editor is
/// ahead of the draft, whose ranges would mark other text.
fn mention_spans(s: &AppState, chat: &Chat, p: &Palette) -> Vec<Span> {
    let draft = chat.draft().filter(|draft| *draft.text == *s.composer.text);
    let mentions = draft.map(|draft| draft.mentions()).unwrap_or_default();
    let mut spans: Vec<_> = mentions
        .iter()
        .map(|mention| {
            Span::new(mention.range.start, mention.range.end)
                .weight(700.0)
                .color(p.chat_name(&mention.member.participant))
        })
        .collect();
    spans.sort_unstable_by_key(|span| span.start);
    spans
}

fn send(s: &mut AppState, tx: &mut Tx) {
    // The draft can be written beside an open list, but not sent from under it.
    if s.lists.open().is_some() {
        return;
    }
    let press = tx.press_point();
    let began = press.map_or_else(|| tx.input_time(), |press| press.started_at());
    if (s.model.chat.as_ref()).is_some_and(|chat| chat.precedes_refusal(began)) {
        return;
    }
    let mut sent = false;
    s.chat(|chat, _| {
        let commands = chat.send();
        sent = !commands.is_empty();
        commands
    });
    // The composer is disabled until the post is answered. Rune would hand its focus to the
    // nearest control left, which is Back.
    if sent && s.model.chat.as_ref().is_some_and(|chat| !chat.editable()) {
        tx.focus(TRANSCRIPT, false);
    }
}

/// Whether the last frame of `rt` had the draft as it is now in view, with `note` above it.
pub(crate) fn draft_shown(s: &AppState, rt: &Runtime<AppState>, note: &str) -> bool {
    if s.model.page != Page::Chat || s.back_layer() != Some(BackLayer::Page) {
        return false;
    }
    let elements = rt.elements();
    let shown = |key: &str, text: &str| {
        rt.core().find_shown(key).is_ok()
            && elements.iter().any(|e| {
                e.key.as_deref() == Some(key) && e.text.as_deref() == Some(text) && in_view(e)
            })
    };
    shown(DRAFT, &s.composer.display().0) && shown(POST_NOTE, note)
}

fn attach(s: &mut AppState, tx: &mut Tx) {
    let Some((request, cancel)) = s.model.chat.as_mut().and_then(Chat::begin_pick) else {
        return;
    };
    pick(s, request, cancel, tx);
}

/// Open Android's shared picker, which bounds its private copy and reports the file's type;
/// `Event::AttachmentPicked` brings its answer.
#[cfg(target_os = "android")]
fn pick(s: &mut AppState, request: i64, cancel: Cancellation, _: &mut Tx) {
    s.chat(|_, _| vec![Command::PickAttachment { request, cancel }]);
}

#[cfg(not(target_os = "android"))]
fn pick(_: &mut AppState, request: i64, _: Cancellation, tx: &mut Tx) {
    tx.pick_file(
        FileDialogOptions {
            title: "Attach file".into(),
            ..FileDialogOptions::default()
        },
        move |s: &mut AppState, result, _: &mut Tx| {
            let file = result
                .map(|file| file.map(crate::model::UploadSource::File))
                .map_err(|error| error.to_string());
            s.chat(|chat, _| chat.picked(request, file));
        },
    );
}

/// Let the user pick where to save an attachment, then download it.
fn save(s: &mut AppState, key: &ImageKey, tx: &mut Tx) {
    let Some(name) = s
        .model
        .chat
        .as_ref()
        .filter(|chat| chat.may_transfer())
        .and_then(|chat| chat.attachment(&key.post, &key.attachment))
        .map(|attachment| attachment.name.clone())
    else {
        return;
    };
    let key = key.clone();
    if s.model.downloads.is_some() {
        s.chat(|chat, _| chat.save(&key.post, &key.attachment, None));
        return;
    }
    tx.pick_save_file(
        FileDialogOptions {
            title: "Save attachment".into(),
            file_name: Some(name),
            ..FileDialogOptions::default()
        },
        move |s: &mut AppState, result, _: &mut Tx| {
            s.chat(|chat, _| match result {
                Ok(Some(file)) => chat.save(&key.post, &key.attachment, Some(file)),
                Ok(None) => Vec::new(),
                Err(error) => {
                    chat.save_failed(&key.post, &key.attachment, &error.to_string());
                    Vec::new()
                }
            });
        },
    );
}
