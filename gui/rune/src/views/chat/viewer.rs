//! The full-screen image viewer (`image-viewer.slint`): pinch or double-tap to zoom, drag to pan.

use crate::app::AppState;
use crate::back::BackLayer;
use crate::theme::{self, Palette};
use crate::ui::{announced, body, sans, spinner_ink};
use crate::views::Insets;
use bkpr_mobile_core::chat_images::Key;
use rune::{
    Align, Anim, Color, Drag, El, GesturePhase, MagnifyEvent, Phase, SurfaceFit, Tx, col, row, text,
};
use std::time::{Duration, Instant};

/// Height of the bar holding the title and actions.
const BAR: f32 = 56.0;
/// Farthest zoom of a pinch.
const MAX_ZOOM: f32 = 4.0;
/// Movement that turns a touch into a pan.
const SLOP: f32 = 8.0;
/// How far apart and how late a second tap may be.
const DOUBLE_TAP: (f32, Duration) = (16.0, Duration::from_millis(500));
/// How long after a touch was taken away the system may still say that Back took it.
const CLAIM: Duration = Duration::from_millis(500);

/// How the open image is framed.
#[derive(Clone, Debug, Default)]
pub struct ViewerPose {
    shown: Option<Key>,
    zoom: Zoom,
    pan: [f32; 2],
    gesture: Gesture,
    /// When something took the latest touch away, and the pan before that touch.
    interrupted: Option<(Instant, [f32; 2])>,
    last_tap: Option<(Instant, [f32; 2])>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Zoom(f32);

impl Default for Zoom {
    fn default() -> Self {
        Self(1.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Gesture {
    #[default]
    None,
    /// A finger is down; the pan it started from and whether it moved.
    Touch { pan: [f32; 2], moved: bool },
    /// Two fingers; where in the image their centre holds.
    Pinch,
}

/// The viewer's viewport and the image fitted into it, in points.
#[derive(Clone, Copy, Debug)]
struct Frame {
    viewport: [f32; 2],
    fit: [f32; 2],
}

impl Frame {
    fn new(viewport: [f32; 2], aspect: f32) -> Self {
        let width = viewport[0].min(viewport[1] / aspect.max(f32::EPSILON));
        Self {
            viewport,
            fit: [width, width * aspect],
        }
    }
}

impl ViewerPose {
    /// Present `key`, resetting the frame when it is another image or closed.
    pub fn show(&mut self, key: Option<&Key>) {
        if self.shown.as_ref() != key {
            *self = Self {
                shown: key.cloned(),
                ..Self::default()
            };
        }
    }

    /// The system claimed the finger on the image for its Back gesture, before or after ending the
    /// touch: undo what that finger had panned.
    pub fn yield_to_back(&mut self, now: Instant) {
        if let Gesture::Touch { pan, .. } = self.gesture {
            self.interrupted = Some((now, pan));
            self.gesture = Gesture::None;
        }
        if let Some((at, pan)) = self.interrupted.take()
            && now.duration_since(at) <= CLAIM
        {
            self.pan = pan;
        }
        self.last_tap = None;
    }

    /// The app left the foreground: the touch is over, even if its end never arrives, and no Back
    /// gesture claims it any more. The framing stays as it is.
    pub fn retire_touch(&mut self) {
        self.gesture = Gesture::None;
        self.interrupted = None;
        self.last_tap = None;
    }

    fn zoomed(&self) -> bool {
        self.zoom.0 > 1.5
    }

    fn toggle(&mut self) {
        self.zoom = Zoom(if self.zoomed() { 1.0 } else { 2.0 });
        self.pan = [0.0; 2];
        self.interrupted = None;
        self.last_tap = None;
    }

    /// Whether the frame follows fingers rather than easing to its place.
    fn direct(&self) -> bool {
        match self.gesture {
            Gesture::None => false,
            Gesture::Touch { moved, .. } => moved,
            Gesture::Pinch => true,
        }
    }

    fn clamped(&self, pan: [f32; 2], frame: Frame) -> [f32; 2] {
        [0, 1].map(|axis| {
            let limit = ((frame.fit[axis] * self.zoom.0 - frame.viewport[axis]) / 2.0).max(0.0);
            pan[axis].clamp(-limit, limit)
        })
    }

    /// The image's position and size in the viewport.
    fn rect(&self, frame: Frame) -> [f32; 4] {
        let pan = self.clamped(self.pan, frame);
        let [w, h] = frame.fit.map(|side| side * self.zoom.0);
        [
            (frame.viewport[0] - w) / 2.0 + pan[0],
            (frame.viewport[1] - h) / 2.0 + pan[1],
            w,
            h,
        ]
    }

    /// Scale by `1 + delta` around `at`, which keeps showing the same part of the image.
    fn pinch(&mut self, delta: f32, at: [f32; 2], frame: Frame) {
        let before = self.zoom.0;
        self.zoom = Zoom((before * (1.0 + delta)).clamp(1.0, MAX_ZOOM));
        let ratio = self.zoom.0 / before;
        let pan = [0, 1].map(|axis| {
            let centre = at[axis] - frame.viewport[axis] / 2.0;
            centre - (centre - self.pan[axis]) * ratio
        });
        self.pan = self.clamped(pan, frame);
        self.gesture = Gesture::Pinch;
        self.interrupted = None;
        self.last_tap = None;
    }

    fn drag(&mut self, drag: &Drag, frame: Frame, now: Instant) {
        let (from, to) = ([drag.start_x, drag.start_y], [drag.x, drag.y]);
        self.finger(drag.phase, from, to, drag.cancelled(), frame, now);
    }

    fn finger(
        &mut self,
        phase: Phase,
        from: [f32; 2],
        to: [f32; 2],
        cancelled: bool,
        frame: Frame,
        now: Instant,
    ) {
        match (phase, self.gesture) {
            (_, Gesture::Pinch) => {}
            (Phase::Down, _) => {
                self.interrupted = None;
                self.pan = self.clamped(self.pan, frame);
                self.gesture = Gesture::Touch {
                    pan: self.pan,
                    moved: false,
                };
            }
            (Phase::Move, Gesture::Touch { pan, moved }) => {
                let by = [to[0] - from[0], to[1] - from[1]];
                if !moved && by.iter().all(|by| by.abs() <= SLOP) {
                    return;
                }
                self.gesture = Gesture::Touch { pan, moved: true };
                self.last_tap = None;
                if self.zoom.0 > 1.0 {
                    self.pan = self.clamped([pan[0] + by[0], pan[1] + by[1]], frame);
                }
            }
            (Phase::Up, Gesture::Touch { pan, moved }) => {
                self.gesture = Gesture::None;
                if cancelled {
                    // A second finger does this too, and its pinch goes on from here.
                    self.interrupted = Some((now, pan));
                } else if !moved {
                    self.tap(to, now);
                }
            }
            (Phase::Move | Phase::Up, Gesture::None) => {}
        }
    }

    fn tap(&mut self, at: [f32; 2], now: Instant) {
        let (reach, within) = DOUBLE_TAP;
        let double = self.last_tap.is_some_and(|(when, first)| {
            now.duration_since(when) <= within
                && [0, 1]
                    .iter()
                    .all(|&axis| (at[axis] - first[axis]).abs() <= reach)
        });
        if double {
            self.toggle();
        } else {
            self.last_tap = Some((now, at));
        }
    }
}

/// The viewer over the chat, while an image is open.
pub fn view(s: &AppState, p: &Palette, insets: Insets) -> Option<El> {
    let chat = s.model.chat.as_ref()?;
    let viewer = chat.viewer.as_ref()?;
    let state = chat.image(&viewer.key);
    let viewport = [insets.width, (insets.height - BAR).max(0.0)];
    let area = rune::el()
        .key("viewer-area")
        .w(viewport[0])
        .h(viewport[1])
        .clip_x()
        .clip_y();
    let area = match &state.image {
        Some(image) => {
            let frame = Frame::new(viewport, state.aspect);
            let [x, y, w, h] = s.viewer.rect(frame);
            area.on_drag(move |s: &mut AppState, drag: &mut Drag, _: &mut Tx| {
                s.viewer.drag(drag, frame, Instant::now());
            })
            .on_magnify(move |s: &mut AppState, pinch: MagnifyEvent, _: &mut Tx| {
                if pinch.phase == GesturePhase::Ended {
                    s.viewer.gesture = Gesture::None;
                } else {
                    s.viewer.pinch(pinch.delta, [pinch.x, pinch.y], frame);
                }
                true
            })
            .child(
                rune::el()
                    .key("viewer-image")
                    .role("img")
                    .label(viewer.title.clone())
                    .pin(Some(x), Some(y), None, None)
                    .w(w)
                    .h(h)
                    .frame_motion(if s.viewer.direct() {
                        Anim::INSTANT
                    } else {
                        theme::FEEDBACK.into()
                    })
                    .pixels_fit(image, SurfaceFit::Fill),
            )
        }
        None => {
            let message = if state.busy {
                "Loading image…".to_owned()
            } else if !state.failed || state.status.is_empty() {
                viewer.fallback.clone()
            } else if viewer.fallback == state.status {
                state.status
            } else {
                format!("{}\n{}", viewer.fallback, state.status)
            };
            let mut waiting = col().w_full().h_full().center().gap(12.0).px(24.0);
            if state.busy {
                waiting = waiting.child(spinner_ink(24.0, Color::WHITE.alpha(0.86)));
            }
            area.child(waiting.child(announced(
                body(message, 14.0, Color::WHITE.alpha(0.86)).align(Align::Center),
            )))
        }
    };
    let bar = row()
        .w_full()
        .h(BAR)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .child(
            control(
                "close-image",
                "Close image",
                text("×").font(sans(26.0, 400.0)),
                true,
                p,
                s.closes(BackLayer::Viewer),
            )
            .w(44.0),
        )
        .child(
            text(viewer.title.clone())
                .font(sans(14.0, 600.0))
                .color(Color::WHITE.alpha(0.88))
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child({
            let label = if s.viewer.zoomed() {
                "Reset zoom"
            } else {
                "Zoom in"
            };
            control(
                "zoom-image",
                label,
                text(label).font(sans(14.0, 600.0)),
                state.image.is_some(),
                p,
                |s: &mut AppState| s.viewer.toggle(),
            )
            .w(108.0)
        });
    let travel = s.travel(BackLayer::Viewer);
    // Slint fades the viewer in over 300 ms and closes it at once, unless a Back gesture is
    // already carrying it away.
    let leave = if travel.held().is_some() {
        travel.leaving().into()
    } else {
        Anim::INSTANT
    };
    Some(
        crate::motion::carried(col().key("image-viewer"), crate::motion::fade(), travel)
            .transition_motion(theme::NAVIGATION, leave)
            .role("dialog")
            .label(viewer.title.clone())
            .modal(false, s.closes(BackLayer::Viewer))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(Color::BLACK)
            .pt(insets.top)
            .pb(insets.bottom)
            .pl(insets.left)
            .pr(insets.right)
            .child(bar)
            .child(area),
    )
}

/// A white-on-black capsule button.
fn control(
    key: &str,
    label: &str,
    caption: El,
    enabled: bool,
    p: &Palette,
    action: impl Fn(&mut AppState) + 'static,
) -> El {
    let face = |alpha| Color::WHITE.alpha(alpha);
    crate::ui::action_surface(
        row()
            .h(44.0)
            .radius(22.0)
            .center()
            .fill(face(0.10))
            .child(caption.color(Color::WHITE)),
        key,
        label,
        enabled,
        p,
        action,
    )
    .hover(face(0.11))
    .press(face(0.20))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Frame = Frame {
        viewport: [400.0, 800.0],
        fit: [400.0, 300.0],
    };

    #[test]
    fn an_image_is_fitted_and_centred() {
        assert_eq!(Frame::new([400.0, 800.0], 0.75).fit, [400.0, 300.0]);
        assert_eq!(Frame::new([400.0, 800.0], 4.0).fit, [200.0, 800.0]);
        assert_eq!(
            ViewerPose::default().rect(FRAME),
            [0.0, 250.0, 400.0, 300.0]
        );
    }

    #[test]
    fn a_pinch_keeps_its_centre_and_never_leaves_the_image() {
        let mut pose = ViewerPose::default();
        pose.pinch(1.0, [300.0, 400.0], FRAME);
        let [x, _, w, _] = pose.rect(FRAME);
        assert_eq!(w, 800.0);
        // The point under the fingers was at 300 of 400: three quarters across.
        assert_eq!(x + w * 0.75, 300.0);
        pose.pinch(9.0, [0.0, 0.0], FRAME);
        assert_eq!(pose.zoom.0, MAX_ZOOM);
        let [x, _, w, _] = pose.rect(FRAME);
        assert!(x <= 0.0 && x + w >= 400.0);
        pose.pinch(-0.99, [0.0, 0.0], FRAME);
        assert_eq!(pose.rect(FRAME), [0.0, 250.0, 400.0, 300.0]);
    }

    #[test]
    fn two_close_taps_toggle_the_zoom() {
        let mut pose = ViewerPose::default();
        let now = Instant::now();
        pose.tap([10.0, 10.0], now);
        assert!(!pose.zoomed());
        pose.tap([20.0, 12.0], now + Duration::from_millis(300));
        assert!(pose.zoomed());
        pose.tap([20.0, 12.0], now + Duration::from_millis(400));
        pose.tap([90.0, 12.0], now + Duration::from_millis(500));
        assert!(pose.zoomed(), "taps far apart are separate");
        pose.tap([90.0, 12.0], now + Duration::from_millis(1200));
        assert!(pose.zoomed(), "late taps are separate");
    }

    /// A zoomed image a finger is dragging since `now`, and its framing before and since.
    fn dragged(now: Instant) -> (ViewerPose, [f32; 4], [f32; 4]) {
        let mut pose = ViewerPose::default();
        pose.toggle();
        let before = pose.rect(FRAME);
        finger(&mut pose, Phase::Down, false, now);
        finger(&mut pose, Phase::Move, false, now);
        let since = pose.rect(FRAME);
        assert_ne!(before, since);
        (pose, before, since)
    }

    fn finger(pose: &mut ViewerPose, phase: Phase, cancelled: bool, now: Instant) {
        pose.finger(phase, [4.0, 400.0], [60.0, 400.0], cancelled, FRAME, now);
    }

    #[test]
    fn dragging_after_rotation_starts_at_the_visible_edge() {
        let now = Instant::now();
        let portrait = Frame::new([400.0, 800.0], 1.0);
        let landscape = Frame::new([800.0, 400.0], 1.0);
        let mut pose = ViewerPose::default();
        pose.pinch(3.0, [200.0, 400.0], portrait);
        pose.gesture = Gesture::None;
        let start = [20.0, 200.0];
        let across = [720.0, 200.0];
        for phase in [Phase::Down, Phase::Move, Phase::Up] {
            pose.finger(phase, start, across, false, portrait, now);
        }
        let edge = pose.rect(landscape);
        assert_eq!(edge[0], 0.0);

        pose.finger(Phase::Down, across, across, false, landscape, now);
        pose.finger(Phase::Move, across, [700.0, 200.0], false, landscape, now);
        assert_eq!(pose.rect(landscape)[0], edge[0] - 20.0);
    }

    #[test]
    fn back_undoes_the_pan_of_the_touch_it_takes() {
        let now = Instant::now();
        // Back is announced after the touch is cancelled, up to the limit.
        for wait in [Duration::ZERO, CLAIM] {
            let (mut pose, before, _) = dragged(now);
            finger(&mut pose, Phase::Up, true, now);
            pose.yield_to_back(now + wait);
            assert_eq!(pose.rect(FRAME), before);
        }
        // Back is announced first, however long the finger has been down.
        let (mut pose, before, _) = dragged(now);
        pose.yield_to_back(now + 9 * CLAIM);
        finger(&mut pose, Phase::Up, true, now + 9 * CLAIM);
        assert_eq!(pose.rect(FRAME), before);
    }

    #[test]
    fn an_unrelated_back_leaves_the_framing_alone() {
        let now = Instant::now();
        let late = now + CLAIM + Duration::from_millis(1);
        let (mut pose, _, since) = dragged(now);
        finger(&mut pose, Phase::Up, true, now);
        pose.yield_to_back(late);
        assert_eq!(pose.rect(FRAME), since, "the cancelled touch is long over");

        let (mut pose, _, since) = dragged(now);
        finger(&mut pose, Phase::Up, false, now);
        pose.yield_to_back(now);
        assert_eq!(pose.rect(FRAME), since, "the finger lifted");

        let (mut pose, _, _) = dragged(now);
        finger(&mut pose, Phase::Up, true, now);
        pose.pinch(0.2, [200.0, 400.0], FRAME);
        let pinched = pose.rect(FRAME);
        pose.yield_to_back(now);
        assert_eq!(pose.rect(FRAME), pinched, "a pinch went on from the pan");
    }

    #[test]
    fn leaving_the_foreground_ends_the_touch_where_it_is() {
        let now = Instant::now();
        // The end of the touch may arrive after the loss, or never.
        for ends in [true, false] {
            let (mut pose, _, since) = dragged(now);
            pose.retire_touch();
            if ends {
                finger(&mut pose, Phase::Up, true, now);
            }
            pose.yield_to_back(now);
            assert_eq!(pose.rect(FRAME), since);
        }
        let mut pose = ViewerPose::default();
        pose.pinch(1.0, [200.0, 400.0], FRAME);
        let pinched = pose.rect(FRAME);
        pose.retire_touch();
        assert!(!pose.direct());
        assert_eq!(pose.rect(FRAME), pinched);
    }

    #[test]
    fn an_image_opened_again_after_its_chat_went_starts_unzoomed() {
        let (_, chat) = (crate::views::scenes::SCENES.iter())
            .find(|(name, _)| *name == "chat")
            .expect("scene");
        let mut state = AppState::new(crate::demo::model(), crate::app::Backend::Demo);
        chat(&mut state);
        let key = Key::full("post", "a");
        state.viewer.show(Some(&key));
        state.viewer.toggle();
        let remote = state
            .model
            .chat
            .as_ref()
            .expect("chat")
            .place
            .remote
            .clone();
        state.act(|model| model.disconnect(&remote));
        assert!(state.model.chat.is_none());
        state.viewer.show(Some(&key));
        assert!(!state.viewer.zoomed());
    }

    #[test]
    fn another_image_starts_unzoomed() {
        let mut pose = ViewerPose::default();
        pose.show(Some(&Key::full("post", "a")));
        pose.toggle();
        pose.show(Some(&Key::full("post", "a")));
        assert!(pose.zoomed());
        pose.show(Some(&Key::full("post", "b")));
        assert!(!pose.zoomed());
    }
}
