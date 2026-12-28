//! Presence transitions of pages, dialogs, menus, toasts and chat content.
//!
//! Durations and the easing are [`theme::FEEDBACK`] / [`theme::NAVIGATION`] with
//! [`theme::CURVE`]. Rune applies the platform's Reduce Motion to every presence track (travel
//! lands at once and only a short crossfade remains), so callers never branch on it.

use crate::theme;
use rune::{Color, Curve, Easing, Edge, Effect, El, Spring, StepPosition, Transition, Vec2};

/// Fraction of a route reveal over which the incoming page becomes opaque, so the page underneath shows early.
const ROUTE_OPACITY: f32 = 0.42;
/// How far a receded route sits to the side.
const ROUTE_SHIFT: f32 = 14.0;
/// Scale of a receded route.
const ROUTE_SCALE: f32 = 0.9;
/// Corner radius of a receded route.
const ROUTE_RADIUS: f32 = 22.0;
/// How dark an open route's shade on its parent is.
const ROUTE_SHADE: f32 = 0.16;
/// The shade on the parent while a route recedes over it.
pub(crate) const ROUTE_SHADE_KEY: &str = "route-shade";

/// The colour of the route shade at its presented opacity.
pub(crate) fn route_shade(opacity: f32) -> Color {
    Color::BLACK.alpha(ROUTE_SHADE * opacity)
}

/// What a page looks like while it is not there: smaller, shifted towards the trailing edge and
/// transparent, becoming opaque over the first part of its travel.
fn receded() -> Effect {
    Effect {
        opacity: 0.0,
        scale: ROUTE_SCALE,
        offset: Vec2::new(ROUTE_SHIFT, 0.0),
        opacity_window: (0.0, ROUTE_OPACITY),
        ..Effect::IDENTITY
    }
}

/// A page entering by navigation, or leaving by Back: it grows from a receded card over the
/// page underneath.
pub fn route() -> Transition {
    Transition {
        insertion: receded(),
        removal: receded(),
        ..Transition::identity()
    }
}

/// Where a Back gesture has a surface.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Travel {
    /// No gesture moves it.
    #[default]
    Rest,
    /// Held this far towards closing, from 0 to 1.
    Held(f32),
    /// Let go this far, and on its way back.
    Returning(f32),
}

impl Travel {
    /// How far the finger holds the surface towards closing.
    pub fn held(self) -> Option<f32> {
        match self {
            Self::Held(progress) => Some(progress.clamp(0.0, 1.0)),
            Self::Rest | Self::Returning(_) => None,
        }
    }

    /// The curve the surface's own changes take: at once under a finger, and back from where it
    /// was let go.
    pub fn settling(self) -> Curve {
        match self {
            Self::Held(_) => Curve::Instant,
            Self::Returning(progress) => give_back(progress),
            Self::Rest => theme::NAVIGATION,
        }
    }

    /// The curve the surface leaves on, from where it is held.
    pub fn leaving(self) -> Curve {
        finish(self.held().unwrap_or(0.0))
    }
}

/// The rest of [`theme::NAVIGATION`] for a surface already `progress` of the way to closing, so a
/// committed gesture neither restarts the curve nor outlasts it.
pub fn finish(progress: f32) -> Curve {
    if progress <= 0.0 {
        return theme::NAVIGATION;
    }
    let [near, far] = theme::CURVE_POINTS;
    let end = [1.0, 1.0];
    let mix =
        |a: [f32; 2], b: [f32; 2], t: f32| [0, 1].map(|axis| a[axis] + (b[axis] - a[axis]) * t);
    // The last control point and curve point of the part after `t`, and the one between.
    let split = |t: f32| {
        let (first, middle, last) = (mix([0.0; 2], near, t), mix(near, far, t), mix(far, end, t));
        let after = mix(middle, last, t);
        (mix(mix(first, middle, t), after, t), after, last)
    };
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..24 {
        let middle = (low + high) / 2.0;
        if split(middle).0[1] < progress {
            low = middle;
        } else {
            high = middle;
        }
    }
    let (start, after, last) = split(low);
    let left = [1.0 - start[0], 1.0 - start[1]];
    if left[0] < 0.001 || left[1] < 0.001 {
        return Curve::tween(0.001, Easing::LINEAR);
    }
    let within = |point: [f32; 2]| [0, 1].map(|axis| (point[axis] - start[axis]) / left[axis]);
    let ([x1, y1], [x2, y2]) = (within(after), within(last));
    Curve::tween(
        theme::NAVIGATION_SECONDS * left[0],
        Easing::cubic(x1, y1, x2, y2),
    )
}

/// The way back for a surface let go at `progress`.
fn give_back(progress: f32) -> Curve {
    let seconds = theme::NAVIGATION_SECONDS * progress.clamp(0.0, 1.0);
    Curve::tween(seconds.max(0.08), theme::CURVE)
}

/// `surface` and what it holds, landing at once wherever a finger holds it. Each held surface says
/// so itself: `Tx::instant` would also land a release handled in the same frame, since Rune
/// applies one commit for all the events of a frame.
pub fn follows(surface: El, travel: Travel) -> El {
    if travel.held().is_some() {
        surface.instant_changes().motion(Spring::NONE)
    } else {
        surface
    }
}

/// How far a page held at `progress` has receded.
fn recession(progress: f32) -> f32 {
    progress * (1.0 + 0.75 * (1.0 - progress))
}

/// What is left of [`route`] for a page a Back gesture left at `progress`.
pub fn route_from(progress: f32) -> Transition {
    let progress = progress.clamp(0.0, 1.0);
    let recession = recession(progress);
    let openness = (1.0 - progress).max(ROUTE_OPACITY);
    Transition {
        removal: Effect {
            scale: ROUTE_SCALE / (1.0 - (1.0 - ROUTE_SCALE) * recession),
            offset: Vec2::new(ROUTE_SHIFT * (1.0 - recession), 0.0),
            opacity_window: (0.0, ROUTE_OPACITY / openness),
            ..receded()
        },
        ..route()
    }
}

/// A page that enters and leaves as [`route`] does. A Back gesture holds it as a rounded card
/// receding over its parent, which shows early.
pub fn route_page(page: El, travel: Travel) -> El {
    let settling = travel.settling();
    let page = page
        .opacity_motion(settling)
        .offset_motion(settling)
        .scale_motion(settling)
        .transition(route_from(travel.held().unwrap_or(0.0)))
        .transition_motion(theme::NAVIGATION, travel.leaving());
    let Some(progress) = travel.held() else {
        return page;
    };
    let recession = recession(progress);
    follows(page, travel)
        .opacity(((1.0 - progress) / ROUTE_OPACITY).min(1.0))
        .scale(1.0 - (1.0 - ROUTE_SCALE) * recession)
        .offset(ROUTE_SHIFT * recession, 0.0)
        .clip_rounded(ROUTE_RADIUS * recession)
        .radius(ROUTE_RADIUS * recession)
}

/// The shade a page held at `progress` casts on its parent, lifting as the page recedes.
pub fn shade(progress: f32) -> El {
    let progress = progress.clamp(0.0, 1.0);
    rune::el()
        .key(ROUTE_SHADE_KEY)
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(route_shade(1.0))
        .opacity(1.0 - progress)
        .opacity_motion(Curve::Instant)
        .transition(Transition::asymmetric(Transition::identity(), fade()))
        .transition_motion(theme::NAVIGATION, finish(progress))
}

/// The back of a page, for the page itself to hold behind what it shows: `paper` while a Back
/// gesture holds the page over its parent, and nothing at rest. Let go, the paper moves with the
/// page, and hides a parent leaving on `leaving` for as long as that takes.
pub fn route_back(paper: Option<Color>, leaving: Curve) -> El {
    // Whole to the end: any fade of its own would show the parent, which fades last too.
    let whole = Easing::Steps(1, StepPosition::End);
    let cover = || {
        rune::el()
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .inert()
    };
    cover()
        .key("route-back")
        .paint_order(-1)
        .child_exit(route_covered())
        .child_exit_motion(Curve::tween(leaving.logical_duration(), whole))
        .children(paper.map(|paper| {
            cover()
                .key("route-paper")
                .fill(paper)
                .transition(Transition::none())
        }))
}

/// A parent page reappearing under a page that recedes on Back: whole at once, as if it
/// had stayed there. The page needs `El::mount_whole` too, or its contents fade in by default.
pub fn route_underneath() -> Transition {
    Transition::none()
}

/// A page being covered by a deeper one: it stays whole until the new page is opaque over it,
/// then goes.
pub fn route_covered() -> Transition {
    Transition::identity().fade_last(0.001)
}

/// Rise `dy` points while fading in, and sink back while fading out (toasts and dialog
/// panels).
pub fn rise(dy: f32) -> Transition {
    Transition::offset(0.0, dy).combined(Transition::opacity())
}

/// A plain fade.
pub fn fade() -> Transition {
    Transition::opacity()
}

/// A menu dropping open from its top edge while fading in.
pub fn drop_down() -> Transition {
    Transition::reveal(Edge::Top).combined(Transition::opacity())
}

/// `element` enters and leaves on `transition` at [`theme::NAVIGATION`]'s pace.
pub fn navigation(element: El, transition: Transition) -> El {
    element
        .transition(transition)
        .transition_motion(theme::NAVIGATION, theme::NAVIGATION)
}

/// `element` enters and leaves on `transition` as [`navigation`] does, and a Back gesture carries
/// it that far towards leaving. A cancelled gesture eases back from the held pose; a committed
/// one leaves over what remains of the travel. Only the fade and offset are carried: an element
/// with a reveal gives up its height itself, and pages go through [`route_page`].
pub fn carried(element: El, transition: Transition, travel: Travel) -> El {
    let progress = travel.held().unwrap_or(0.0);
    let away = transition.removal;
    let rest = Effect {
        offset: Vec2::new(
            away.offset.x * (1.0 - progress),
            away.offset.y * (1.0 - progress),
        ),
        ..away
    };
    follows(element, travel)
        .opacity_motion(travel.settling())
        .offset_motion(travel.settling())
        .opacity(1.0 - (1.0 - away.opacity) * progress)
        .offset(away.offset.x * progress, away.offset.y * progress)
        .transition(Transition {
            removal: rest,
            ..transition
        })
        .transition_motion(theme::NAVIGATION, travel.leaving())
}

/// The surface around [`carried`] content that enters by itself: it is there at once, and leaves
/// with the content as [`carried`] says. Rune clips only a leaving element to its box, so what the
/// surface shows beside its box stays whole until then.
pub fn around_carried(surface: El, transition: Transition, travel: Travel) -> El {
    surface
        .transition(Transition::asymmetric(Transition::identity(), transition))
        .transition_motion(theme::NAVIGATION, travel.leaving())
}

/// Fade new chat ink in without displacing its layout or fading out retained history.
pub(crate) fn message(element: El) -> El {
    feedback(element, Transition::asymmetric(fade(), Transition::none()))
}

/// `element` enters and leaves on `transition` at [`theme::FEEDBACK`]'s pace.
pub fn feedback(element: El, transition: Transition) -> El {
    element
        .transition(transition)
        .transition_motion(theme::FEEDBACK, theme::FEEDBACK)
}
