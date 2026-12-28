//! Project the paper from Rune's drawn Back pose, not from Android's gesture events.

use super::AppState;
use crate::back::PaperTravel;
use crate::motion;
use crate::ui::{BAR_FADE_REACH, bar_paper, blended, washed};
use crate::worker::{BarFrame, BarPaper, BarSplit, Device};
use rune::el::ElKey;
use rune::{Color, El, Runtime};
use std::cell::{Cell, RefCell};

type Papers = [Option<Color>; 2];

#[derive(Clone, Copy, Default)]
pub(super) struct BarLayout {
    pub window: (f32, f32),
    pub bars: [f32; 2],
    pub scale: f32,
}

impl BarLayout {
    fn pixels(self, papers: Papers) -> [BarPaper; 2] {
        std::array::from_fn(|edge| {
            bar_paper(
                self.bars[edge],
                BAR_FADE_REACH[edge],
                papers[edge],
                self.scale,
            )
        })
    }

    fn split(self, parent: Papers, route: Papers, rect: [f32; 4], radius: f32) -> BarFrame {
        let mut frame = BarFrame::plain(self.pixels(parent));
        let route = self.pixels(route);
        let [left, top, w, h] = rect.map(|points| points * self.scale);
        let (right, bottom) = (left + w, top + h);
        let (width, height) = (self.window.0 * self.scale, self.window.1 * self.scale);
        let radius = radius * self.scale;
        let mut inside = [0; 2];
        let mut split = false;
        for (edge, (outside, route)) in frame.edges.iter_mut().zip(route).enumerate() {
            let reach = outside.height.max(route.height);
            let (start, end) = if edge == 0 {
                (0.0, reach as f32)
            } else {
                (height - reach as f32, height)
            };
            inside[edge] = outside.color;
            if reach == 0
                || outside.color == route.color
                || w <= 0.0
                || h <= 0.0
                || right <= 0.0
                || left >= width
                || bottom <= start
                || top >= end
            {
                continue;
            }
            if left + radius <= 0.0 && right - radius >= width && top <= start && bottom >= end {
                *outside = route;
                inside[edge] = outside.color;
            } else {
                split = true;
                outside.bar = outside.bar.max(route.bar);
                outside.height = reach;
                inside[edge] = route.color;
            }
        }
        if split {
            frame.split = Some(BarSplit {
                bounds: [left, top, right, bottom],
                radius,
                inside,
            });
        }
        frame
    }
}

pub(super) enum PaperEffect {
    Route {
        front: Papers,
        parent: Papers,
        shade_key: &'static str,
    },
    Scrim {
        under: Papers,
        wash: Color,
    },
    Cover {
        under: Papers,
    },
}

pub(super) struct BackPaper {
    key: ElKey,
    effect: PaperEffect,
}

impl BackPaper {
    pub fn from(layer: &El, effect: PaperEffect) -> Self {
        Self {
            key: layer.key.clone(),
            effect,
        }
    }

    fn sample(&self, rt: &Runtime<AppState>, layout: BarLayout) -> (BarFrame, bool, bool) {
        let key = self.key.as_deref().expect("a Back layer has a key");
        let shown = || rt.presented(key).map_or(0.0, |(_, opacity)| opacity);
        let (papers, opacity) = match self.effect {
            PaperEffect::Route {
                front,
                parent,
                shade_key,
            } => {
                let (rect @ [x, y, w, h], opacity, radius) =
                    route_pose(rt, key).unwrap_or(([0.0; 4], 0.0, 0.0));
                let shade = rt.presented(shade_key).map_or(0.0, |(_, o)| o);
                let wash = motion::route_shade(shade);
                let outside = parent.map(|paper| paper.map(|paper| washed(paper, wash)));
                let inside = std::array::from_fn(|edge| mix(outside[edge], front[edge], opacity));
                let open = opacity >= 1.0
                    && radius <= 0.0
                    && x <= 0.0
                    && y <= 0.0
                    && x + w >= layout.window.0
                    && y + h >= layout.window.1;
                return (
                    layout.split(outside, inside, rect, radius),
                    open,
                    opacity <= 0.0 && shade <= 0.0,
                );
            }
            PaperEffect::Scrim { under, wash } => {
                let opacity = shown();
                let wash = wash.alpha(wash.a * opacity);
                (
                    under.map(|paper| paper.map(|paper| washed(paper, wash))),
                    opacity,
                )
            }
            PaperEffect::Cover { under } => {
                let opacity = shown();
                (
                    under.map(|paper| paper.map(|paper| paper.alpha(1.0 - opacity))),
                    opacity,
                )
            }
        };
        (
            BarFrame::plain(layout.pixels(papers)),
            opacity >= 1.0,
            opacity <= 0.0,
        )
    }
}

/// The same transformed rectangle and opacity as `Runtime::presented`, plus the route's actual
/// rounded clip. Rune's keyed pose API does not expose its presented corner radius.
fn route_pose(rt: &Runtime<AppState>, key: &str) -> Option<([f32; 4], f32, f32)> {
    let core = rt.core();
    let index = core.presented_index(key)?;
    let rect = core.offset_xywh_for_presented(index, *core.paint.drawn.get(index)?);
    let inherited = core.paint.inh_scratch.get(index)?;
    let node = core.tree.node(index);
    let radius = if node.vis.clip_radius.is_some() {
        core.scene.presented(node.id)?.radius.0[0] * core.paint.inh_mod_of(inherited).scale
    } else {
        0.0
    };
    Some((rect, inherited.opacity, radius))
}

fn mix(back: Option<Color>, front: Option<Color>, front_part: f32) -> Option<Color> {
    if front_part <= 0.0 {
        return back;
    }
    if front_part >= 1.0 {
        return front;
    }
    match (back, front) {
        (Some(back), Some(front)) => Some(blended(back, front, front_part)),
        (None, Some(front)) => Some(front.alpha(front_part)),
        (Some(back), None) => Some(back.alpha(1.0 - front_part)),
        (None, None) => None,
    }
}

#[derive(Default)]
pub(super) struct BarPresentation {
    layout: Cell<BarLayout>,
    settled: Cell<[BarPaper; 2]>,
    back: RefCell<Option<(u64, BackPaper)>>,
    interrupted: Cell<bool>,
    sent: Cell<Option<(BarFrame, bool)>>,
}

impl BarPresentation {
    #[cfg(test)]
    pub fn settled(&self) -> [BarPaper; 2] {
        self.settled.get()
    }

    pub fn prepare(
        &self,
        layout: BarLayout,
        settled: Papers,
        travel: PaperTravel,
        back: Option<BackPaper>,
    ) {
        self.layout.set(layout);
        self.settled.set(layout.pixels(settled));
        let mut last = self.back.borrow_mut();
        match travel {
            PaperTravel::Open(_, sequence) if back.is_some() => {
                *last = back.map(|plan| (sequence, plan));
            }
            PaperTravel::Returning(sequence) | PaperTravel::Finished(sequence)
                if last.as_ref().is_some_and(|(own, _)| *own == sequence) => {}
            _ => {
                if last.take().is_some() {
                    self.interrupted.set(true);
                }
            }
        }
    }

    pub fn drawn(&self, rt: &Runtime<AppState>, travel: PaperTravel, device: &dyn Device) {
        let settled = BarFrame::plain(self.settled.get());
        let mut back = self.back.borrow_mut();
        let mut exact = self.interrupted.replace(false);
        let papers = if let Some((_, track)) = back.as_ref()
            && !(matches!(travel, PaperTravel::Open(..)) && rt.state.gesture.reduced_motion.get())
        {
            exact = true;
            let layout = self.layout.get();
            let (papers, open, closed) = track.sample(rt, layout);
            let end = match travel {
                PaperTravel::Returning(_) => open,
                PaperTravel::Finished(_) => closed,
                _ => false,
            };
            if end {
                *back = None;
                settled
            } else {
                papers
            }
        } else {
            settled
        };
        if self
            .sent
            .replace(Some((papers, exact)))
            .is_none_or(|(last, was_exact)| last != papers || (exact && !was_exact))
        {
            device.paper_bars(papers, exact);
        }
    }
}
