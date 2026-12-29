//! How the app's own screens divide between the page and Android's sharp foreground, and what the
//! app shows where Android can't blur.

use crate::app::{self, AppState};
use crate::appearance::GlassBlur;
use crate::glass_plan::{Plan, plan};
use crate::views::scenes::SCENES;
use crate::worker::{BarFrame, Device};
use rune::render::{Instance, Kind};
use rune::tooling::headless::{HeadlessStepper, HeadlessStepperConfig};
use rune::{BackGestureEvent, BackSwipeEdge, Tx};
use std::sync::{Arc, Mutex};

type Stepper = HeadlessStepper<AppState>;

const SCALE: f32 = 3.0;

/// A phone with this kind of blur, which logs when the app turns system glass on or off.
struct Phone(GlassBlur, Mutex<Vec<bool>>);

impl Device for Phone {
    fn configure_downloads(&self, _: bool) {}
    fn open_distributor_listing(&self) {}
    fn pick_attachment(&self, _: i64) -> anyhow::Result<()> {
        Ok(())
    }
    fn cancel_attachment_pick(&self, _: i64) {}
    fn paper_bars(&self, _: BarFrame, _: bool) {}
    fn glass_blur(&self) -> GlassBlur {
        self.0
    }
    fn system_glass(&self, on: bool) {
        self.1.lock().unwrap().push(on);
    }
}

fn open(stepper: &mut Stepper, name: &str) {
    let setup = SCENES
        .iter()
        .find(|(scene, _)| *scene == name)
        .map(|(_, setup)| *setup)
        .unwrap_or_else(|| panic!("no scene {name}"));
    stepper.update(move |s: &mut AppState, _: &mut Tx| setup(s));
}

/// The settled scene `name` on a phone of `height` points with this blur.
fn settled(name: &str, height: f32, blur: GlassBlur) -> (Stepper, Arc<Phone>) {
    opened(name, height, blur, 90)
}

/// The scene `name` after `frames` frames.
fn opened(name: &str, height: f32, blur: GlassBlur, frames: usize) -> (Stepper, Arc<Phone>) {
    let mut stepper = app::demo_app()
        .headless_stepper(HeadlessStepperConfig {
            size: Some((390.0, height)),
            scale: SCALE,
            dark: true,
            ..HeadlessStepperConfig::default()
        })
        .expect("stepper");
    let phone = Arc::new(Phone(blur, Mutex::default()));
    let device = phone.clone();
    stepper.update(move |s: &mut AppState, _: &mut Tx| s.device = Some(device));
    stepper.step_frames(5).expect("first frames");
    open(&mut stepper, name);
    stepper.step_frames(frames).expect("settle");
    (stepper, phone)
}

fn bytes(record: &Instance) -> [u32; 32] {
    let words = [
        record.rect.map(f32::to_bits),
        record.radii.map(f32::to_bits),
        record.fill.map(f32::to_bits),
        record.border.map(f32::to_bits),
        record.params.map(f32::to_bits),
        record.uv.map(f32::to_bits),
        record.clip.map(f32::to_bits),
        record.fade,
    ];
    std::array::from_fn(|at| words[at / 4][at % 4])
}

fn is_marker(record: &Instance) -> bool {
    matches!(record.kind(), Some(Kind::Layer | Kind::LayerEnd))
}

/// The page's and the foreground's records of this frame, after checking that every record is
/// drawn on exactly one of them, in order, and that each closes the groups it opens.
fn divided(records: &[Instance]) -> Option<(Plan, Vec<Instance>, Vec<Instance>)> {
    let plan = plan(records)?;
    let (split, own) = plan.divide(records);
    let drawn = own.as_deref().unwrap_or(records);
    let paint = |records: &[Instance]| -> Vec<_> {
        let paint = records.iter().filter(|record| !is_marker(record));
        paint.map(bytes).collect()
    };
    assert_eq!(paint(records), paint(drawn));
    let (page, foreground) = drawn.split_at(split);
    for side in [page, foreground] {
        let mut depth = 0;
        for record in side {
            match record.kind() {
                Some(Kind::Layer) => depth += 1,
                Some(Kind::LayerEnd) => depth -= 1,
                _ => {}
            }
            assert!(depth >= 0, "a group closes before it opens");
        }
        assert_eq!(depth, 0, "a group stays open");
    }
    for &group in &plan.groups {
        // Only a plain fade looks the same in two parts.
        assert_eq!(records[group].params[3], 0.0, "{:?}", records[group]);
    }
    Some((plan, page.to_vec(), foreground.to_vec()))
}

/// Whether `records` draw text whose middle is inside `rect`, in points.
fn text_inside(records: &[Instance], rect: [f32; 4]) -> bool {
    let [left, top, width, height] = rect.map(|side| side * SCALE);
    records.iter().any(|record| {
        let [x, y, w, h] = record.rect;
        let (x, y) = (x + w / 2.0, y + h / 2.0);
        record.kind() == Some(Kind::Glyph)
            && (left..left + width).contains(&x)
            && (top..top + height).contains(&y)
    })
}

fn rect_of(stepper: &Stepper, key: &str) -> [f32; 4] {
    let elements = stepper.runtime().elements();
    let element = elements.iter().find(|e| e.key.as_deref() == Some(key));
    element.unwrap_or_else(|| panic!("no element {key}")).rect
}

#[test]
fn every_screen_draws_each_record_once() {
    for (name, _) in SCENES {
        let (stepper, _) = opened(name, 844.0, GlassBlur::System, 12);
        divided(stepper.runtime().instances());
    }
}

/// Checks each frame that `poses` shows, and returns whether one divides a fading group.
fn check_poses(
    mut stepper: Stepper,
    poses: impl IntoIterator<Item = impl FnOnce(&mut Stepper)>,
) -> bool {
    let mut faded = false;
    for pose in poses {
        pose(&mut stepper);
        if let Some((plan, ..)) = divided(stepper.runtime().instances()) {
            assert!(!plan.regions.is_empty());
            faded |= !plan.groups.is_empty();
        }
    }
    faded
}

#[test]
fn opening_usage_draws_each_record_once() {
    let (mut stepper, _) = settled("workspaces", 844.0, GlassBlur::System);
    open(&mut stepper, "usage-details");
    let step = |stepper: &mut Stepper| {
        stepper.step_frame().expect("frame");
    };
    check_poses(stepper, [step; 30]);
}

#[test]
fn a_page_held_by_back_draws_each_record_once() {
    let (mut stepper, _) = settled("chat", 844.0, GlassBlur::System);
    let (touch_y, edge) = (400.0, BackSwipeEdge::Right);
    let runtime = stepper.runtime_mut();
    assert!(runtime.back_gesture(BackGestureEvent::Started { touch_y, edge }));
    let poses = [0.05, 0.5, 0.8, 0.9, 0.97].map(|progress| {
        move |stepper: &mut Stepper| {
            let event = BackGestureEvent::Progressed {
                progress,
                touch_y,
                edge,
            };
            assert!(stepper.runtime_mut().back_gesture(event));
            stepper.step_frames(2).expect("held");
        }
    });
    assert!(
        check_poses(stepper, poses),
        "no pose divides a fading group"
    );
}

#[test]
fn a_scrolled_page_leaves_the_foreground_as_it_was() {
    let (mut stepper, _) = settled("chat", 844.0, GlassBlur::System);
    let frame = |stepper: &Stepper| {
        let (plan, page, foreground) = divided(stepper.runtime().instances()).expect("glass");
        let of = |records: Vec<Instance>| records.iter().map(bytes).collect::<Vec<_>>();
        (plan.regions, of(page), of(foreground))
    };
    // The first movement may show or hide floating controls; from then on only the page moves.
    let scroll = |stepper: &mut Stepper, dy: f32| {
        let runtime = stepper.runtime_mut();
        runtime.wheel(200.0, 420.0, dy);
        stepper.step_frames(60).expect("scroll");
    };
    scroll(&mut stepper, 200.0);
    let (regions, page, foreground) = frame(&stepper);
    scroll(&mut stepper, 40.0);
    let now = frame(&stepper);
    assert_ne!(now.1, page, "the transcript did not move");
    assert_eq!(now.0, regions);
    assert_eq!(now.2, foreground);
}

#[test]
fn the_terminal_stays_on_the_page() {
    let (stepper, _) = settled("pane", 844.0, GlassBlur::System);
    let well = rect_of(&stepper, crate::views::pane::WELL);
    let (_, page, foreground) = divided(stepper.runtime().instances()).expect("glass");
    assert!(text_inside(&page, well));
    assert!(!text_inside(&foreground, well));
}

#[test]
fn glass_is_solid_and_has_no_controls_where_android_cannot_blur() {
    for name in ["workspaces", "chat", "pane", "usage-details", "consent"] {
        let (stepper, _) = opened(name, 844.0, GlassBlur::Unavailable, 12);
        assert!(plan(stepper.runtime().instances()).is_none(), "{name}");
    }
    let (stepper, phone) = settled("settings", 1600.0, GlassBlur::Unavailable);
    let elements = stepper.runtime().elements();
    for key in ["glass-effects", "glass-blur", "glass-tint", "reset-glass"] {
        let shown = elements.iter().any(|e| e.key.as_deref() == Some(key));
        assert!(!shown, "{key} does nothing here");
    }
    let says = |words: &str| {
        let mut text = elements.iter().filter_map(|e| e.text.as_deref());
        text.any(|text| text.contains(words))
    };
    assert!(says("Glass effects need Android 17"));
    // What the user chose stays, for the day the phone is updated.
    assert!(stepper.state().model.appearance.glass);
    assert!(phone.1.lock().unwrap().iter().all(|on| !on));
}

#[test]
fn glass_pauses_while_android_turns_blur_off() {
    let (mut stepper, phone) = settled("settings", 1600.0, GlassBlur::System);
    let glass = |stepper: &Stepper| plan(stepper.runtime().instances()).is_some();
    let last = || *phone.1.lock().unwrap().last().unwrap();
    assert!(glass(&stepper) && last());
    stepper.runtime_mut().set_system_reduced_transparency(true);
    stepper.step_frames(30).expect("blur off");
    assert!(!glass(&stepper) && !last());
    let _ = rect_of(&stepper, "glass-effects");
    assert!(stepper.state().model.appearance.glass);
    stepper.runtime_mut().set_system_reduced_transparency(false);
    stepper.step_frames(30).expect("blur on");
    assert!(glass(&stepper) && last());
}
