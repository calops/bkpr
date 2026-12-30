//! A widget in its post, and the one that fills the screen.

use super::{JUMP_ROOM, TRANSCRIPT, hold, post::POST_INSET};
use crate::app::AppState;
use crate::back::BackLayer;
use crate::chat::{Arriving, Fit};
use crate::icons;
use crate::motion;
use crate::theme::{self, Palette};
use crate::ui::{
    PILL_HEIGHT, action_surface, announced, body, glyph_tile, pill_height, raised_disc,
    raised_pill, sans,
};
use crate::views::Insets;
use crate::widgets::element_key;
use bkpr_mobile_core::chat_history::PostAttachment;
use bkpr_mobile_core::chat_widgets::Key;
use bkpr_widget_client::Support;
use rune::{
    Drag, El, IntersectionEntry, IntersectionSpec, PointerEvent, ScrollPos, SurfaceFit, Tx, col,
    row, text,
};
use std::hash::{DefaultHasher, Hash, Hasher};

/// Height of the bar holding the title and Close.
pub const BAR: f32 = 56.0;
const TITLE: &str = "Widget";
/// Least width of a card's mark and text, in points at the usual text size. A narrower card has
/// its buttons below them.
const CARD_TEXT: f32 = 158.0;
const CARD_GAP: f32 = 5.0;
/// More than the width of Run at the usual text size.
const RUN_ROOM: f32 = 70.0;
const CARD_PADDING: f32 = 10.0;
const CARD_BORDER: f32 = 1.0;
/// Corner radius of a widget in its card.
const CORNERS: f32 = 8.0;
/// Layout rounds by less than this.
const ROUNDING: f32 = 0.5;

/// Width a widget has in a card that is `width` wide.
pub fn inside(width: f32) -> f32 {
    (width - 2.0 * (CARD_PADDING + CARD_BORDER)).max(0.0)
}

/// The widget `attachment` shown at `key` in the full transcript column `width`.
/// On a device that can't run widgets its plain text stays inset with the post.
pub fn inline(
    s: &AppState,
    key: Key,
    label: &str,
    attachment: &PostAttachment,
    width: f32,
    p: &Palette,
) -> El {
    let Some(chat) = &s.model.chat else {
        return col();
    };
    let support = &s.model.widget_support;
    let label = if label.is_empty() {
        attachment.name.as_str()
    } else {
        label
    };
    let run = chat.widgets.run(&key);
    let id = element_key(&key);
    let size = run.and_then(|run| s.widgets.size(run));
    let note = (chat.widgets).note(&key, &attachment.posted, support, size.is_some());
    if !matches!(support, Support::Ready(_)) {
        return col()
            .key(id)
            .w_full()
            .gap(6.0)
            .child(body(label.to_owned(), 14.0, p.ink).key("label"))
            .child(announced(body(note, 13.0, p.secondary)).key("note"));
    }
    let type_scale = s.type_scale.get();
    let offers = chat.widgets.offers(&key, &attachment.posted, support);
    let mut buttons = Vec::new();
    if let Some(run) = run {
        // A held press goes to what has its key once it is released, so each run has its own.
        buttons.push(raised_disc(
            &format!("stop-{id}-{run}"),
            &icons::STOP,
            "Stop",
            p,
            stop(key.clone(), run),
        ));
        if size.is_some() {
            buttons.push(raised_disc(
                &format!("maximize-{id}-{run}"),
                &icons::MAXIMIZE,
                "Full screen",
                p,
                maximize(run),
            ));
        }
    } else if offers {
        buttons.push(raised_pill(
            &format!("run-{id}"),
            &icons::PLAY,
            "Run",
            chat.live(),
            type_scale,
            p,
            start(key.clone()),
        ));
    }
    let active = run.is_some();
    let space = (inside(width), type_scale);
    let waited = chat.awaits(&key);
    let settled = (size.is_some() && waited).then(|| {
        // Mounted afresh, it has the height at once that the shown one still shrinks to.
        let room = vec![rune::el().key("room")];
        header(label, note.clone(), true, active, room, space, p)
    });
    let mut header = header(label, note, offers || active, active, buttons, space, p);
    if settled.is_some() {
        header = header.on_layout_tx(|s: &mut AppState, rect: [f32; 4], tx: &mut Tx| {
            tx.live_only();
            if let Some(arriving) = arriving(s) {
                arriving.header = Some(rect[3]);
            }
        });
    }
    let mut card = col()
        .key(id)
        .w(width.max(0.0))
        .mx(-POST_INSET)
        .radius(theme::CARD_RADIUS)
        .border(CARD_BORDER, p.rule)
        .border_layout()
        .fill(p.pill_tint);
    if let Some(run) = run {
        // Another run reports afresh whether it is in sight.
        let whole = rune::el().key(format!("run-{run}"));
        card = card.child(sighted(
            whole.pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)),
            run,
        ));
    }
    let room = inside(width);
    let open = size.is_some();
    let content = match (run, size) {
        (Some(run), Some(size)) => {
            let size = fitted(size, room);
            Some((live(s, run, label, size), size))
        }
        _ => (s.widgets.last(&key)).map(|(run, pixels, size)| {
            let picture = rune::el().pixels_fit(pixels, SurfaceFit::Fit);
            let size = fitted(size, room);
            // Under another key, the running one would fade out beside it at its whole height.
            let last = col().key(content_key(run)).a11y_hidden();
            (last.child(sized(picture, size)), size)
        }),
    };
    let closes = !open && content.is_some();
    let (body, height) = opening(content, open, room, p);
    card = card.child(header);
    // Both headers are laid out before the body, which needs them.
    if let Some(settled) = settled {
        let hidden = col().key("settled").opacity(0.0).a11y_hidden().inert();
        card = card.child(
            hidden
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .on_layout_tx(|s: &mut AppState, rect: [f32; 4], tx: &mut Tx| {
                    tx.live_only();
                    if let Some(arriving) = arriving(s) {
                        arriving.settled = Some(rect[3]);
                    }
                })
                .child(settled),
        );
    }
    // Scrolling the chat moves every body, so one that neither opens nor closes isn't watched.
    card.child(if waited || closes {
        body.on_layout_tx(move |s: &mut AppState, rect: [f32; 4], tx: &mut Tx| {
            laid_out(s, &key, height, rect, tx);
        })
    } else {
        body
    })
}

fn arriving(s: &mut AppState) -> Option<&mut Arriving> {
    s.model.chat.as_mut()?.arriving.as_mut()
}

/// `size` made to fit a card with `room` for its width: the column can have narrowed since the
/// widget was drawn.
fn fitted([width, height]: [f32; 2], room: f32) -> [f32; 2] {
    let fit = (room / width).min(1.0);
    [width * fit, height * fit]
}

/// `picture` at its whole size, however much of it shows.
fn sized(picture: El, [width, height]: [f32; 2]) -> El {
    picture.key("picture").w(width).h(height).shrink_by(0.0)
}

/// The part of a card that opens over `content`, which has this size, and the height it goes to.
/// Only while it is `open` does it take room.
fn opening(content: Option<(El, [f32; 2])>, open: bool, room: f32, p: &Palette) -> (El, f32) {
    let height = (content.as_ref())
        .filter(|_| open)
        .map_or(0.0, |(_, [_, height])| height + CARD_PADDING);
    let mut part = col()
        .key("body")
        .w_full()
        .shrink_by(0.0)
        .animated_height(height, theme::NAVIGATION)
        .opacity(if open { 1.0 } else { 0.0 })
        .opacity_motion(theme::NAVIGATION)
        // What another run replaces fades out at the size it had.
        .clip_y();
    if let Some((content, [width, height])) = content {
        let left = CARD_PADDING + (room - width) / 2.0;
        part = part.child(
            content
                .pin(Some(left), Some(0.0), None, Some(CARD_PADDING))
                .w(width)
                .max_h(height)
                .clip_rounded(CORNERS)
                .fill(p.inset),
        );
    }
    (part, height)
}

fn content_key(run: u64) -> String {
    format!("content-{run}")
}

/// What shows of the running widget `run`, whose picture has this `size`. It takes the input, as
/// only its own corners are the ones on screen while a card opens.
fn live(s: &AppState, run: u64, label: &str, size: [f32; 2]) -> El {
    let chat = s.model.chat.as_ref();
    let filling = chat
        .and_then(|chat| chat.widgets.maximized())
        .is_some_and(|(own, _)| own == run);
    let content = col().key(content_key(run));
    match s.widgets.picture(run) {
        Some((pixels, _)) if !filling => hovers(content, run, CORNERS, Some(size))
            .role("img")
            .label(label.to_owned())
            .child(sized(rune::el().pixels_fit(pixels, SurfaceFit::Fit), size))
            .on_press(move |s: &mut AppState, tx: &mut Tx| {
                // A keyboard or screen reader points nowhere.
                if let Some(at) = tx.press_point()
                    && rounded([at.x, at.y], [at.w, at.h], CORNERS)
                {
                    s.widgets.tap(run, [at.x, at.y], size);
                }
                tx.live_only();
            }),
        // Its place stays empty meanwhile, so nothing else moves.
        _ => content.child(sized(rune::el(), size)),
    }
}

/// Whether `at` is in a box of `size` with corners of `radius`, or less if it is too small.
fn rounded(at: [f32; 2], size: [f32; 2], radius: f32) -> bool {
    let radius = radius.min(size[0] / 2.0).min(size[1] / 2.0).max(0.0);
    let [x, y] = [0, 1].map(|axis| {
        let past = (radius - at[axis]).max(at[axis] - (size[axis] - radius));
        past.max(0.0)
    });
    x.hypot(y) <= radius
}

/// The top of a card: what the widget is, what `note` says about it, and `buttons`. Nothing else
/// on it takes a press. `lit` while it runs or can be run, and `active` while it runs. Its content
/// is `inner` wide and its text `type_scale` times the usual size. Whichever buttons there are,
/// they have the same place: beside the text, or below it in a narrow card.
fn header(
    label: &str,
    note: String,
    lit: bool,
    active: bool,
    buttons: Vec<El>,
    (inner, type_scale): (f32, f32),
    p: &Palette,
) -> El {
    let label = body(label.to_owned(), 14.0 * type_scale, p.ink)
        .font(sans(14.0 * type_scale, 700.0))
        .max_lines(2)
        .key("label");
    let mut text = DefaultHasher::new();
    note.hash(&mut text);
    // Each text is an element of its own, so that one fades into the next.
    let line = body(note, 13.0 * type_scale, p.secondary).key(format!("{:x}", text.finish()));
    let line = motion::feedback(line, motion::fade());
    // One opens as the other closes, so the card goes smoothly from the height of one text to that
    // of the next.
    let (before, during) = if active {
        (None, Some(line))
    } else {
        (Some(line), None)
    };
    let part = |key: &str, line: Option<El>| {
        col()
            .key(key.to_owned())
            .w_full()
            .animated_height_auto(line.is_some(), theme::NAVIGATION)
            .children(line)
    };
    let words = col()
        .key("words")
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(label)
        .child(
            announced(col().w_full())
                .key("note")
                .child(part("before", before))
                .child(part("during", during)),
        );
    let header = row()
        .key("header")
        .w_full()
        .min_h(64.0 - 2.0 * CARD_BORDER)
        .shrink_by(0.0)
        .px(CARD_PADDING)
        .py(CARD_PADDING - CARD_BORDER)
        .gap(10.0)
        .center_y()
        .justify_end()
        .flex_wrap()
        .child(
            row()
                .key("summary")
                .grow(1.0)
                .flex_basis((CARD_TEXT * type_scale).min(inner))
                .min_w(0.0)
                .gap(10.0)
                .center_y()
                .child(glyph_tile(&icons::WIDGET, lit, p).key("mark"))
                .child(words),
        );
    if buttons.is_empty() {
        return header;
    }
    let buttons = (buttons.into_iter()).map(|button| motion::feedback(button, motion::fade()));
    header.child(
        row()
            .key("actions")
            .shrink_by(0.0)
            .min_w((2.0 * PILL_HEIGHT + CARD_GAP).max(RUN_ROOM * type_scale))
            .min_h(pill_height(type_scale))
            .gap(CARD_GAP)
            .center_y()
            .justify_end()
            .children(buttons),
    )
}

/// The reader's own press of Run at `key`, the only thing that starts a widget.
fn start(key: Key) -> impl Fn(&mut AppState, &mut Tx) + 'static {
    move |s, tx| {
        if !uncovered(s) {
            return;
        }
        rest(s, tx);
        let support = s.model.widget_support.clone();
        s.chat(|chat, _| chat.run_widget(key.clone(), &support));
    }
}

/// Stay here while a card opens or closes, which offers no jump to the end from the end itself.
fn rest(s: &mut AppState, tx: &mut Tx) {
    let end = s.chat_end;
    if let Some(chat) = &mut s.model.chat {
        chat.rests_at_end |= chat.position.follows || chat.position.offset >= end - 1.0;
    }
    hold(s, tx);
}

/// Let `run` fill the screen.
fn maximize(run: u64) -> impl Fn(&mut AppState) + 'static {
    move |s| {
        if uncovered(s) {
            s.chat(|chat, _| {
                chat.widgets.maximize(run);
                Vec::new()
            });
        }
    }
}

/// End `run` of the widget at `key`, and no later one.
fn stop(key: Key, run: u64) -> impl Fn(&mut AppState, &mut Tx) + 'static {
    move |s, tx| {
        let running = (s.model.chat.as_ref()).and_then(|chat| chat.widgets.run(&key));
        if running != Some(run) {
            return;
        }
        rest(s, tx);
        s.chat(|chat, _| {
            chat.widgets.stop(&key);
            Vec::new()
        });
    }
}

/// `element` tells whether the transcript shows any of `run`.
fn sighted(element: El, run: u64) -> El {
    element.on_intersection(
        IntersectionSpec::new(),
        move |s: &mut AppState, seen: IntersectionEntry, _: &mut Tx| {
            s.chat(|chat, _| {
                chat.widgets.seen(run, seen.is_intersecting);
                Vec::new()
            });
        },
    )
}

/// The body of the card at `key`, which opens to `target` points, was laid out at this place and
/// `height`. If the reader waits for it, scroll once along with it, until the whole card shows.
fn laid_out(s: &mut AppState, key: &Key, target: f32, [_, y, _, height]: [f32; 4], tx: &mut Tx) {
    if target == 0.0 && height <= ROUNDING && s.widgets.closed(key) {
        return;
    }
    let Some(chat) = (s.model.chat.as_mut()).filter(|chat| chat.awaits(key)) else {
        tx.live_only();
        return;
    };
    if target == 0.0 {
        if chat.widgets.run(key).is_none() {
            // Built again, the card is no longer watched.
            chat.arriving = None;
        } else {
            tx.live_only();
        }
        return;
    }
    tx.live_only();
    let key = key.clone();
    // Where this layout has the transcript, which the app may not have heard of yet.
    tx.read_scroll_offset(
        TRANSCRIPT,
        move |s: &mut AppState, at: Option<ScrollPos>, tx: &mut Tx| {
            if let Some(at) = at {
                accompany(s, &key, [y, height, target], &at, tx);
            }
            // Built again once it is there, the card is no longer watched.
            if s.model.chat.as_ref().is_some_and(|chat| chat.awaits(&key)) {
                tx.live_only();
            }
        },
    );
}

/// Scroll the transcript, which is `at` this place, along with the body of the card at `key`: it
/// is at `y`, and `height` of `target` points tall.
fn accompany(
    s: &mut AppState,
    key: &Key,
    [y, height, target]: [f32; 3],
    at: &ScrollPos,
    tx: &mut Tx,
) {
    let band = s.chat_band.get();
    // What the jump circle leaves of it.
    let clear = [band[0], band[1] - JUMP_ROOM];
    let Some(chat) = (s.model.chat.as_mut()).filter(|chat| chat.awaits(key)) else {
        return;
    };
    let newer = chat.reader.history.newer;
    let Some(arriving) = &mut chat.arriving else {
        return;
    };
    let (Some(header), Some(settled)) = (arriving.header, arriving.settled) else {
        return;
    };
    let offset = at.offset[1];
    let card = y - header - CARD_BORDER;
    let whole = settled + target + 2.0 * CARD_BORDER;
    let mut fit = match arriving.fit {
        Some(fit) if (fit.heights[1] - target).abs() <= ROUNDING => fit,
        // Another size before it was open.
        Some(fit) => {
            let band = if newer || !chat.rests_at_end {
                clear
            } else {
                band
            };
            let needed = missing(band, card, whole);
            fit.resized(needed, [height, target], card, [offset, at.max[1]])
        }
        None => {
            // How far the end of the chat will be.
            let end = at.max[1] + target - height - (header - settled) - offset;
            let mut distance = missing(band, card, whole);
            // From the end of the chat to its end, if that shows the whole card too.
            if chat.rests_at_end && distance > 0.0 && end <= card - band[0] {
                distance = distance.max(end);
            }
            // Anywhere else the jump circle stays, and the card goes above it.
            if newer || distance < end - 1.0 {
                distance = missing(clear, card, whole);
            }
            chat.rests_at_end |= distance >= end - 1.0;
            Fit::new(distance, [height, target], card)
        }
    };
    let [from, to] = fit.heights;
    let progress = if (height - to).abs() <= ROUNDING {
        1.0
    } else {
        ((height - from) / (to - from)).clamp(fit.progress, 1.0)
    };
    let put = fit.go(progress, card, [offset, at.max[1]]);
    arriving.fit = Some(fit);
    if progress >= 1.0 {
        chat.arriving = None;
        chat.rests_at_end = put >= at.max[1] - 1.0;
    }
    if (put - offset).abs() < 0.01 {
        return;
    }
    tx.scroll_to_instant(TRANSCRIPT, 0.0, put);
    // Rune follows the end again once a scroll lands there, but later posts must not move this.
    tx.read_scroll_offset(
        TRANSCRIPT,
        |_: &mut AppState, _: Option<ScrollPos>, tx: &mut Tx| {
            tx.release_stick_bottom(TRANSCRIPT);
            tx.live_only();
        },
    );
}

/// How far to scroll until `[top, bottom]` shows what is `height` tall at `y`: not at all if it
/// already does, and to its top if it is too tall.
fn missing([top, bottom]: [f32; 2], y: f32, height: f32) -> f32 {
    let above = y - top;
    let below = y + height - bottom;
    if above < -ROUNDING || height > bottom - top {
        above
    } else if below > ROUNDING {
        below
    } else {
        0.0
    }
}

/// Whether the transcript is on top. A press is handled at the next frame, when a request may
/// cover it, and posts are kept built while something does.
pub fn uncovered(s: &AppState) -> bool {
    s.model.foreground && !s.model.chat_web_visible && s.back_layer() == Some(BackLayer::Page)
}

/// `element`, whose corners have this `radius`, tells `run` where a mouse is on it. It shows the
/// top of a picture that has this `size`, or without one the whole picture.
fn hovers(element: El, run: u64, radius: f32, size: Option<[f32; 2]>) -> El {
    element
        .on_pointer_move_local(move |s: &mut AppState, at: PointerEvent, tx: &mut Tx| {
            if !at.touch() {
                let (point, shown) = ([at.x, at.y], [at.w, at.h]);
                let on = rounded(point, shown, radius);
                let place = on.then_some((point, size.unwrap_or(shown)));
                s.widgets.pointer(run, place);
            }
            tx.live_only();
        })
        .on_hover_change(move |s: &mut AppState, inside: bool, tx: &mut Tx| {
            if !inside {
                s.widgets.pointer(run, None);
            }
            tx.live_only();
        })
}

/// The room of a maximized widget.
pub fn screen(insets: Insets) -> [f32; 2] {
    [insets.width, (insets.height - BAR).max(0.0)]
}

/// The widget that fills the screen, if one does.
pub fn maximized(s: &AppState, p: &Palette, insets: Insets) -> Option<El> {
    let (run, _) = s.model.chat.as_ref()?.widgets.maximized()?;
    let [width, height] = screen(insets);
    let mut area = col()
        .key("widget-area")
        .w(width)
        .h(height)
        .center()
        .clip_x()
        .clip_y();
    // Until it is drawn for this place, its picture from the post fills it.
    if let Some((pixels, (w, h))) = s.widgets.picture(run) {
        let (w, h) = (w as f32, h as f32);
        let fit = (width / w).min(height / h);
        area = area.child(
            hovers(rune::el().key("widget-picture"), run, 0.0, None)
                .role("img")
                .label(TITLE)
                .w(w * fit)
                .h(h * fit)
                .pixels_fit(pixels, SurfaceFit::Fit)
                .on_drag(move |s: &mut AppState, drag: &mut Drag, tx: &mut Tx| {
                    s.widgets.drag(run, drag);
                    tx.live_only();
                })
                .touch_drags_at_once(),
        );
    }
    let close = action_surface(
        row()
            .h(44.0)
            .w(44.0)
            .radius(22.0)
            .center()
            .fill(p.pill_tint)
            .child(text("×").font(sans(26.0, 400.0)).color(p.ink)),
        "close-widget",
        "Leave full screen",
        true,
        p,
        s.closes(BackLayer::Widget),
    );
    let bar = row()
        .w_full()
        .h(BAR)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .child(close)
        .child(text(TITLE).font(sans(14.0, 600.0)).color(p.secondary));
    let travel = s.travel(BackLayer::Widget);
    Some(
        motion::carried(col().key("widget-screen"), motion::fade(), travel)
            .transition_motion(theme::NAVIGATION, travel.leaving())
            .role("dialog")
            .label(TITLE)
            .modal(false, s.closes(BackLayer::Widget))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.card_face)
            .pt(insets.top)
            .pb(insets.bottom)
            .pl(insets.left)
            .pr(insets.right)
            .child(bar)
            .child(area),
    )
}
