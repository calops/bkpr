//! Diagnostics of Rune's backdrop-blur work per scene, for comparing glass layouts:
//! `BLUR=<points> cargo test --lib blur_diagnostics -- --ignored --nocapture`.
//!
//! They print the batch plan of each settled scene (`DETAIL=1` adds every record's sampled
//! region and the draws between records that touch it), and how many blur pyramid passes are
//! encoded while content scrolls under the glass or the composer is typed into.

use crate::app::{self, AppState};
use crate::appearance::RANGES;
use crate::views::scenes::SCENES;
use rune::Tx;
use rune::tooling::headless::{HeadlessStepper, HeadlessStepperConfig};
use rune_render_fx::RendererFxAccessExt as _;

/// A scene variant: its name, the scene it starts from and the state change applied on top.
type Variant = (&'static str, &'static str, fn(&mut AppState));

/// Chat states beyond the demo scenes, each showing more glass.
const VARIANTS: &[Variant] = &[
    ("chat+jump", "chat", offer_jump),
    ("chat+jump+note", "chat", |s| {
        offer_jump(s);
        if let Some(chat) = s.model.chat.as_mut() {
            chat.notify("Sending…");
        }
    }),
    ("chat-attachments+jump", "chat-attachments", offer_jump),
];

fn offer_jump(s: &mut AppState) {
    if let Some(chat) = s.model.chat.as_mut() {
        chat.reader.history.newer = true;
    }
}

/// The blur radius under test, from `BLUR` or the application's default.
fn blur() -> f32 {
    std::env::var("BLUR")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(RANGES.blur.default)
}

/// A phone-sized stepper at 3× settled on scene `name`, then on `variant`.
fn settled(name: &str, variant: Option<fn(&mut AppState)>) -> HeadlessStepper<AppState> {
    let setup = SCENES
        .iter()
        .find(|(scene, _)| *scene == name)
        .map(|(_, setup)| *setup)
        .unwrap_or_else(|| panic!("no scene {name}"));
    let mut stepper = app::demo_app()
        .headless_stepper(HeadlessStepperConfig {
            size: Some((390.0, 844.0)),
            scale: 3.0,
            dark: true,
            ..HeadlessStepperConfig::default()
        })
        .expect("stepper");
    stepper.step_frames(5).expect("first frames");
    let blur = blur();
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        setup(s);
        s.model.appearance.blur = blur;
    });
    stepper.step_frames(90).expect("settle");
    if let Some(variant) = variant {
        stepper.update(move |s: &mut AppState, _: &mut Tx| variant(s));
        stepper.step_frames(60).expect("settle variant");
    }
    stepper
}

fn print_plan(name: &str, stepper: &HeadlessStepper<AppState>) {
    let Some(blur) = stepper.renderer().backdrop_blur_fx() else {
        println!("{name}: no blur");
        return;
    };
    println!(
        "{name}: records={} batches={} passes={}",
        blur.inputs.len(),
        blur.batch_count(),
        blur.planned_pyramid_passes()
    );
    if std::env::var("DETAIL").is_err() {
        return;
    }
    let instances = stepper.runtime().instances();
    for (index, input) in blur.inputs.iter().enumerate() {
        let region = input.plan.region;
        println!("  record {index} at={} region={region:?}", input.at);
        let Some(previous) = index.checked_sub(1).map(|i| blur.inputs[i].at) else {
            continue;
        };
        for at in previous..input.at {
            let instance = &instances[at as usize];
            let Some((x0, y0, x1, y1)) = instance.damage_quad_bounds() else {
                continue;
            };
            let clip = instance.clip;
            let bounds = [
                x0.max(clip[0]),
                y0.max(clip[1]),
                x1.min(clip[2]),
                y1.min(clip[3]),
            ];
            if bounds[0] < region[2]
                && bounds[2] > region[0]
                && bounds[1] < region[3]
                && bounds[3] > region[1]
            {
                let kind = instance
                    .kind()
                    .map(|k| format!("{k:?}"))
                    .unwrap_or_default();
                println!("    touched by #{at} {kind} {bounds:?}");
            }
        }
    }
}

#[test]
#[ignore = "diagnostic"]
fn blur_diagnostics_batch_plans() {
    for (name, _) in SCENES {
        print_plan(name, &settled(name, None));
    }
    for (name, base, variant) in VARIANTS {
        print_plan(name, &settled(base, Some(*variant)));
    }
}

#[test]
#[ignore = "diagnostic"]
fn blur_diagnostics_encoded_passes() {
    for (name, scroller) in [("pane", "terminal-well"), ("chat", "transcript")] {
        let mut stepper = settled(name, None);
        let before = stepper.renderer().backdrop_blur_encoded_passes();
        for frame in 0..60 {
            let y = 200.0 * (1.0 - (frame as f32 / 60.0 * std::f32::consts::TAU).cos());
            stepper.update(move |_: &mut AppState, tx: &mut Tx| {
                tx.scroll_to_instant(scroller, 0.0, y)
            });
            stepper.step_frame().expect("scroll frame");
        }
        let passes = stepper.renderer().backdrop_blur_encoded_passes() - before;
        println!("{name}: {passes} blur passes over 60 scrolled frames");
    }
    let mut stepper = settled("chat", None);
    let before = stepper.renderer().backdrop_blur_encoded_passes();
    for length in 1..=30 {
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.type_draft(&"x".repeat(length));
        });
        stepper.step_frame().expect("keystroke frame");
    }
    let passes = stepper.renderer().backdrop_blur_encoded_passes() - before;
    println!("chat typing: {passes} blur passes over 30 keystrokes");
}
