//! Headless checks of the presented view tree: the glass preference, motion and
//! scrolling, measured on the elements Rune actually lays out and paints.

use crate::app::{self, AppState, Backend};
use crate::appearance::{self, GlassPreference, RANGES};
use crate::back::BackLayer;
use crate::chat::{CardContent, Scroll, Viewer};
use crate::consent::PromptId;
use crate::demo;
use crate::hosts;
use crate::model::{
    Approval, Command, Event, Fault, Modal, Model, Occurrence, Page, UploadSource, Visit,
};
use crate::ui::{BAR_FADE_REACH as REACH, BAR_FADES};
use crate::views::chat::jump_offer;
use crate::views::chat::lists::Side;
use crate::views::modals;
use crate::views::scenes::SCENES;
use crate::worker::{BarFrame, BarPaper, Device};
use crate::{motion, theme};
use bkpr_foreground_transport::{
    ChannelUpdate, ClipboardLocation, ClipboardOperation, ClipboardPending, ClipboardRequest,
    HistoryPage, HostProfile, MessageEntry, RoleRequestId, SavedProfile,
};
use bkpr_mobile_core::chat_images::{Cancellation, Key};
use bkpr_mobile_core::chat_markdown::ChatBlockKind;
use bkpr_mobile_core::chat_reader::{ChatTarget, WatchState};
use bkpr_protocol::channels::{
    ChannelCursor, ChannelId, ChannelMentionBinding, MessageId, Participant, ParticipantId,
    ParticipantKind,
};
use bkpr_protocol::roles::{RoleApproval, WorkspaceRole};
use rune::runtime::input::app_ime::KeyboardEdit;
use rune::tooling::headless::{HeadlessStepper, HeadlessStepperConfig};
use rune::{
    BackGestureEvent, BackSwipeEdge, ElementInfo, FileHandle, FrameOutcome, TextEdit, TouchPhase,
    Tx,
};
use rune_core::input_scope::time as input_time;
use std::cell::Cell;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[path = "alert_frame_tests.rs"]
mod alert_frame_tests;
#[path = "catalog_page_tests.rs"]
mod catalog_page_tests;
#[path = "channel_list_tests.rs"]
mod channel_list_tests;
#[path = "chat_page_tests.rs"]
mod chat_page_tests;
#[path = "composer_tests.rs"]
mod composer_tests;
#[path = "long_word_tests.rs"]
mod long_word_tests;
#[path = "pane_line_tests.rs"]
mod pane_line_tests;

const PHONE: (f32, f32) = (390.0, 844.0);
/// A window short enough that every catalog page overflows.
const SHORT: (f32, f32) = (390.0, 230.0);

/// A headless app that hears of its drawn frames as one in a window does.
struct Stepper {
    app: HeadlessStepper<AppState>,
    drew: Rc<Cell<bool>>,
}

impl Stepper {
    fn reported<T>(
        &mut self,
        step: impl FnOnce(&mut HeadlessStepper<AppState>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.drew.set(false);
        let stepped = step(&mut self.app)?;
        if self.drew.get() {
            self.app.state().frame_drawn(self.app.runtime());
        }
        Ok(stepped)
    }

    fn step_by(&mut self, seconds: f64) -> Result<(), String> {
        self.reported(|app| app.step_by(seconds).map(drop))
    }

    fn step_frames(&mut self, count: usize) -> Result<(), String> {
        (0..count).try_for_each(|_| self.reported(|app| app.step_frame().map(drop)))
    }
}

impl Deref for Stepper {
    type Target = HeadlessStepper<AppState>;

    fn deref(&self) -> &Self::Target {
        &self.app
    }
}

impl DerefMut for Stepper {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.app
    }
}

fn stepper(size: (f32, f32), dark: bool) -> Stepper {
    let mut stepper = stepper_for(app::demo_app(), size, dark);
    stepper.step_frames(5).expect("first frames");
    stepper
}

fn stepper_for(app: rune::App<AppState>, size: (f32, f32), dark: bool) -> Stepper {
    let drew = Rc::new(Cell::new(false));
    let drawn = drew.clone();
    let app = app
        .on_frame_encoded(move |frame| {
            if frame.outcome() == FrameOutcome::Drawn {
                drawn.set(true);
            }
        })
        .headless_stepper(HeadlessStepperConfig {
            size: Some(size),
            scale: 1.0,
            dark,
            ..HeadlessStepperConfig::default()
        })
        .expect("headless stepper");
    Stepper { app, drew }
}

fn setup(name: &str) -> fn(&mut AppState) {
    SCENES
        .iter()
        .find(|(scene, _)| *scene == name)
        .map(|(_, setup)| *setup)
        .unwrap_or_else(|| panic!("no scene {name}"))
}

/// A stepper settled on scene `name` with `appearance`.
fn scene(name: &str, size: (f32, f32), dark: bool, appearance: GlassPreference) -> Stepper {
    let mut stepper = stepper(size, dark);
    let setup = setup(name);
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.model.appearance = appearance;
        setup(s);
    });
    stepper.step_frames(90).expect("settle");
    stepper
}

fn capture_frame(stepper: &mut Stepper, directory_var: &str, name: &str) {
    if let Some(directory) = std::env::var_os(directory_var) {
        let directory = std::path::PathBuf::from(directory);
        std::fs::create_dir_all(&directory).expect("proof directory");
        let (frame, _) = stepper.step_and_read_rgba().expect("proof frame");
        rune::render::write_png(
            &directory.join(format!("{name}.png")),
            frame.width,
            frame.height,
            &frame.bytes,
        )
        .expect("proof capture");
    }
}

fn elements(stepper: &Stepper) -> Vec<ElementInfo> {
    stepper.runtime().elements()
}

/// Key of the open dialog's or New workspace page's surface, or a key nothing has.
fn modal_key(stepper: &Stepper) -> String {
    (stepper.state().model.modal.as_ref()).map_or_else(String::new, modals::form_key)
}

fn keyed<'a>(elements: &'a [ElementInfo], key: &str) -> &'a ElementInfo {
    elements
        .iter()
        .find(|element| element.key.as_deref() == Some(key) && !element.exiting)
        .unwrap_or_else(|| panic!("no element {key}"))
}

/// Vertical scroll offset of the scroller `key`.
fn offset(stepper: &Stepper, key: &str) -> f64 {
    stepper
        .runtime()
        .scroll_offset_f64(key)
        .map_or(0.0, |(_, y)| y)
}

/// The top and height of the composer's field, which has the caret of its `editor` in view.
fn field_around_caret(stepper: &Stepper, editor: &str) -> [f32; 2] {
    let shown = elements(stepper);
    let [left, top, width, height] = keyed(&shown, "composer-text").rect;
    let [x, y, _, line] = keyed(&shown, editor).caret.expect("caret");
    assert!(
        y >= top - 0.5 && y + line <= top + height + 0.5,
        "caret at {y} outside {top} + {height}"
    );
    assert!(
        x >= left - 0.5 && x <= left + width + 0.5,
        "caret at {x} outside {left} + {width}"
    );
    [top, height]
}

/// Vertical scroll extent of the scroller `key`.
fn scroll_max(stepper: &Stepper, key: &str) -> f64 {
    stepper
        .runtime()
        .scroll_max_f64(key)
        .map_or(0.0, |(_, y)| y)
}

fn glass(on: bool) -> GlassPreference {
    GlassPreference {
        glass: on,
        ..appearance::defaults()
    }
}

fn opaque(color: rune::Color) -> bool {
    color.a >= 0.999
}

/// The tinted, rimmed face of the glass `surface`.
fn tint_of<'a>(elements: &'a [ElementInfo], surface: &ElementInfo) -> &'a ElementInfo {
    let path = format!("{}/glass-face", surface.path);
    elements
        .iter()
        .find(|element| element.path == path)
        .unwrap_or_else(|| panic!("no {path}"))
}

/// The surface a blur belongs to: the element itself, or the face a `{key}-plate` blurs for.
fn face_of<'a>(elements: &'a [ElementInfo], blurred: &'a ElementInfo) -> &'a ElementInfo {
    match blurred
        .key
        .as_deref()
        .and_then(|key| key.strip_suffix("-plate"))
    {
        Some(face) => keyed(elements, face),
        None => blurred,
    }
}

/// Open the toast and the image viewer on top of `name`, so their surfaces are audited too.
fn with_overlays(stepper: &mut Stepper) {
    stepper.update(|s: &mut AppState, _: &mut Tx| s.model.show_toast("Message sent"));
    stepper.step_frames(30).expect("settle");
}

#[test]
fn glass_off_draws_every_glass_surface_solid() {
    let scenes = [
        "home",
        "manage",
        "settings",
        "verify",
        "workspaces",
        "new-workspace",
        "pane",
        "chat",
        "chat-channels",
    ];
    for dark in [true, false] {
        for name in scenes {
            // One presentation throughout: another would have dialogs and paths of its own.
            let mut stepper = scene(name, PHONE, dark, glass(true));
            with_overlays(&mut stepper);
            let on = elements(&stepper);
            let blurred: Vec<&ElementInfo> = on
                .iter()
                .filter(|element| element.backdrop_blur > 0.0)
                .collect();
            let faces: Vec<&ElementInfo> = blurred
                .iter()
                .map(|element| tint_of(&on, face_of(&on, element)))
                .collect();
            assert!(!blurred.is_empty(), "{name}: glass draws no blur at all");
            for element in &blurred {
                assert_eq!(element.backdrop_blur, RANGES.blur.default, "{name}");
            }
            stepper.update(|s: &mut AppState, _: &mut Tx| s.model.appearance = glass(false));
            stepper.step_frames(60).expect("glass off");
            let off = elements(&stepper);
            for element in &off {
                let key = element.key.as_deref().unwrap_or_default();
                assert!(!key.ends_with("-plate"), "{name}: {key} with glass off");
                assert_eq!(
                    element.backdrop_blur, 0.0,
                    "{name}: {} still blurs with glass off",
                    element.path
                );
            }
            keyed(&off, "toast-capsule");
            for glassy in faces {
                let solid = off
                    .iter()
                    .find(|element| element.path == glassy.path)
                    .unwrap_or_else(|| panic!("{name}: {} missing with glass off", glassy.path));
                assert!(
                    opaque(solid.fill),
                    "{name}: {} fill {:?} is translucent",
                    solid.path,
                    solid.fill
                );
                if let Some(border) = solid.border_color {
                    assert!(
                        opaque(border),
                        "{name}: {} rim {border:?} is translucent",
                        solid.path
                    );
                }
            }
            for key in ["toast-capsule".to_owned(), modal_key(&stepper)] {
                if let Some(element) = off
                    .iter()
                    .find(|element| element.key.as_ref() == Some(&key))
                {
                    assert!(opaque(element.fill), "{name}: {key} {:?}", element.fill);
                }
            }
        }
    }
}

/// Grey level at `y` points down the middle of the element `key`.
fn level(stepper: &mut Stepper, key: &str, y: f32) -> u8 {
    let rect = keyed(&elements(stepper), key).rect;
    grey(stepper, rect[0] + rect[2] / 2.0, rect[1] + y)
}

/// Grey level of the pixel at `x`, `y`.
fn grey(stepper: &mut Stepper, x: f32, y: f32) -> u8 {
    let (frame, _) = stepper.step_and_read_rgba().expect("frame");
    frame.bytes[(y as usize * frame.width as usize + x as usize) * 4 + 1]
}

#[test]
fn solid_surfaces_keep_the_shadow_of_the_default_glass() {
    for dark in [true, false] {
        // Beside a surface, only its shadow lies on the page, which is flat under this one.
        let below = 2.0 + theme::GLASS_HEIGHT;
        let mut home = scene("home", PHONE, dark, glass(false));
        assert_eq!(blur_batches(&home), 0);
        let shaded = level(&mut home, "manage-sessions", below);
        let page = level(&mut home, "manage-sessions", -60.0);
        assert!(shaded < page, "no shadow, dark {dark}: {shaded} on {page}");

        // As with glass on, for a surface that blurs by itself and one with a plate.
        for (name, key) in [("home", "manage-sessions"), ("chat", "channel-pill")] {
            let mut on = scene(name, PHONE, dark, glass(true));
            let mut off = scene(name, PHONE, dark, glass(false));
            let height = keyed(&elements(&on), key).rect[3];
            for y in [1.0, 3.0, 6.0] {
                let (on, off) = (
                    level(&mut on, key, height + y),
                    level(&mut off, key, height + y),
                );
                assert!(on.abs_diff(off) <= 1, "{name}, dark {dark}: {on}, {off}");
            }
        }

        // The sliders are out of use with glass off.
        for tint_percent in [RANGES.tint_percent.minimum, RANGES.tint_percent.maximum] {
            let slid = GlassPreference {
                tint_percent,
                ..glass(false)
            };
            let mut slid = scene("home", PHONE, dark, slid);
            assert_eq!(level(&mut slid, "manage-sessions", below), shaded);
        }

        let mut toast = scene("home", PHONE, dark, glass(false));
        with_overlays(&mut toast);
        let [x, y, width, height] = keyed(&elements(&toast), "toast-capsule").rect;
        let below = (x + width / 2.0, y + height + 2.0);
        let shaded = grey(&mut toast, below.0, below.1);
        tap(&mut toast, "dismiss-toast");
        toast.step_frames(30).expect("dismissed");
        let page = grey(&mut toast, below.0, below.1);
        assert!(shaded < page, "toast, dark {dark}: {shaded} on {page}");
    }
}

/// A surface casts its shadow from its translucent face and blurs it with the backdrop, so
/// glass is lightest along its top edge. The levels were measured on the emulator.
#[test]
fn glass_is_shaded_by_its_own_shadow() {
    let light = [
        (2.0, 0xF3),
        (4.0, 0xF2),
        (10.0, 0xF0),
        (40.0, 0xEF),
        (45.0, 0xF0),
    ];
    let dark = [(2.0, 18), (4.0, 18), (15.0, 17), (40.0, 17), (45.0, 18)];
    for (night, levels) in [(false, light), (true, dark)] {
        let mut on = scene("home", PHONE, night, glass(true));
        let mut off = scene("home", PHONE, night, glass(false));
        let solid = level(&mut off, "manage-sessions", 40.0);
        for (y, expected) in levels {
            let level = level(&mut on, "manage-sessions", y);
            assert!(
                level.abs_diff(expected) <= 1,
                "{y}: {level:#x}, not {expected:#x}"
            );
            assert_eq!(self::level(&mut off, "manage-sessions", y), solid);
        }
    }
}

/// The face shows the press of the control it covers, and a release off the control undoes it.
#[test]
fn glass_face_follows_a_press_on_its_control() {
    let mut stepper = scene("home", PHONE, false, glass(true));
    let face = |stepper: &Stepper| {
        let elements = elements(stepper);
        tint_of(&elements, keyed(&elements, "manage-sessions")).effective_fill
    };
    let resting = face(&stepper);
    let (x, y) = stepper.runtime_mut().find("manage-sessions").expect("pill");
    stepper.runtime_mut().pointer_down(x, y);
    stepper.step_frames(30).expect("press");
    assert_ne!(face(&stepper), resting);
    stepper.runtime_mut().pointer_move(x, 10.0);
    stepper.runtime_mut().pointer_up(x, 10.0);
    stepper.step_frames(30).expect("release");
    assert_eq!(face(&stepper), resting);
}

/// The public key fills each line instead of breaking after the
/// algorithm name.
#[test]
fn device_key_fills_its_lines() {
    let stepper = scene("manage", PHONE, false, glass(true));
    let elements = elements(&stepper);
    let key = keyed(&elements, "device-public-key");
    let line = crate::fonts::mono(14.0, 400.0).line_height;
    let lines = (key.rect[3] / line).round();
    let characters = key.text.as_deref().expect("text").chars().count() as f32;
    let advance = 14.0 * 0.602;
    let fitting = (key.rect[2] / advance).floor();
    assert_eq!(lines, (characters / fitting).ceil());
}

#[test]
fn quota_details_leave_even_rails_and_show_whole_bars() {
    let stepper = scene("usage-details", (320.0, 640.0), false, glass(true));
    let elements = elements(&stepper);
    let shown = |prefix: &str| -> Vec<[f32; 4]> {
        elements
            .iter()
            .filter(|element| {
                let key = element.key.as_deref();
                !element.exiting && key.is_some_and(|key| key.starts_with(prefix))
            })
            .map(|element| element.rect)
            .collect()
    };
    let [left, _, width, _] = keyed(&elements, "usage-rows").rect;
    let quotas = shown("window-");
    let bars = shown("quota-bar");
    assert!(!quotas.is_empty(), "no quotas");
    assert_eq!(quotas.len(), bars.len());
    for (quota, bar) in quotas.iter().zip(&bars) {
        let rail = quota[0] - left;
        assert!(rail > 0.0, "{quota:?} touches the edge");
        let other = left + width - quota[0] - quota[2];
        assert!((rail - other).abs() < 0.01, "rails {rail} and {other}");
        assert!((bar[0] - quota[0]).abs() < 0.01, "{bar:?} in {quota:?}");
        assert!((bar[2] - quota[2]).abs() < 0.01, "{bar:?} in {quota:?}");
    }
}

#[test]
fn profile_form_opens_with_its_first_field_focused() {
    let mut stepper = scene("manage", PHONE, false, glass(true));
    stepper.update(|s: &mut AppState, _: &mut Tx| s.model.can_save = true);
    stepper.step_frames(2).expect("saving");
    tap(&mut stepper, "add-remote");
    stepper.step_by(0.06).expect("opening");
    assert_eq!(
        keyed(&elements(&stepper), "page-Profile").fill.a,
        1.0,
        "Manage must not show through the moving profile"
    );
    stepper.step_by(1.0).expect("open");
    assert!(keyed(&elements(&stepper), "address").focused);
    stepper.update(|s: &mut AppState, tx: &mut Tx| {
        assert!(s.back());
        tx.animated();
    });
    stepper.step_by(0.1).expect("closing");
    let mid = elements(&stepper);
    let leaving = mid
        .iter()
        .find(|element| element.key.as_deref() == Some("page-Profile"))
        .expect("profile recedes");
    assert!(leaving.exiting && leaving.opacity < 1.0);
    assert_eq!(keyed(&mid, "page-Manage").scale, 1.0);
}

#[test]
fn glass_tunables_reach_every_glass_surface() {
    let tuned = GlassPreference {
        glass: true,
        blur: 14.5,
        tint_percent: 60.0,
    };
    let stepper = scene("chat", PHONE, true, tuned);
    let elements = elements(&stepper);
    let blurred: Vec<&ElementInfo> = elements
        .iter()
        .filter(|element| element.backdrop_blur > 0.0)
        .collect();
    assert!(blurred.len() >= 4, "chat glass surfaces: {}", blurred.len());
    let tinted = 0.68 * 0.6;
    for element in blurred {
        assert_eq!(element.backdrop_blur, 14.5, "{}", element.path);
        let surface = face_of(&elements, element);
        let face = tint_of(&elements, surface);
        assert!(
            (face.fill.a - tinted).abs() < 0.01,
            "{} tint {}",
            face.path,
            face.fill.a
        );
    }
}

#[test]
fn settings_switch_and_sliders_change_the_glass_live() {
    let mut stepper = scene("settings", PHONE, true, glass(true));
    // Dragging the blur slider to its far end sets the maximum and stores it on release.
    let track = keyed(&elements(&stepper), "glass-blur").rect;
    let runtime = stepper.runtime_mut();
    let y = track[1] + track[3] / 2.0;
    runtime.pointer_down(track[0] + 20.0, y);
    runtime.pointer_move(track[0] + track[2] / 2.0, y);
    runtime.pointer_move(track[0] + track[2] + 30.0, y);
    runtime.pointer_up(track[0] + track[2] + 30.0, y);
    stepper.step_frames(30).expect("drag");
    assert_eq!(stepper.state().model.appearance.blur, RANGES.blur.maximum);
    let now = elements(&stepper);
    assert_eq!(
        keyed(&now, "glass-blur-value").text.as_deref(),
        Some("24 px")
    );

    // The switch turns glass off at once and disables, but keeps, the tunables.
    let (x, y) = stepper.runtime_mut().find("glass-effects").expect("switch");
    stepper.runtime_mut().pointer_down(x, y);
    stepper.runtime_mut().pointer_up(x, y);
    stepper.step_frames(40).expect("toggle");
    let state = stepper.state();
    assert!(!state.model.appearance.glass);
    assert_eq!(state.model.appearance.blur, RANGES.blur.maximum);
    let now = elements(&stepper);
    assert!(keyed(&now, "glass-blur").disabled);
    assert!(now.iter().all(|element| element.backdrop_blur == 0.0));
}

#[test]
fn stored_appearance_changes_queue_one_save() {
    let mut model = crate::model::Model::new();
    model.set_appearance(glass(false), true);
    assert!(model.take_commands().is_empty(), "nowhere to store");
    model.appearance_stored = true;
    let tuned = GlassPreference {
        blur: 99.0,
        ..glass(true)
    };
    model.set_appearance(tuned, false);
    assert!(
        model.take_commands().is_empty(),
        "a slider move does not write"
    );
    model.set_appearance(tuned, true);
    let commands = model.take_commands();
    assert!(
        matches!(commands.as_slice(), [Command::SaveAppearance(saved)] if saved.blur == RANGES.blur.maximum),
        "expected one save, got {} commands",
        commands.len()
    );
}

fn tap(stepper: &mut Stepper, key: &str) {
    click_from(stepper, key, Some(Instant::now()));
}

/// Click `key` with a button that went down at `pressed`; `None` as from a host that does not say.
fn click_from(stepper: &mut Stepper, key: &str, pressed: Option<Instant>) {
    let runtime = stepper.runtime_mut();
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("no {key}"));
    {
        let _input = input_time::scope(pressed);
        runtime.pointer_down(x, y);
    }
    let _input = input_time::scope(Some(Instant::now()));
    runtime.pointer_up(x, y);
}

#[test]
fn a_paused_pane_exposes_explicit_retry_after_a_session_list_refusal() {
    let mut stepper = scene("home", PHONE, true, glass(true));
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.act(|model| {
            model.open_manage();
            let generation = model
                .take_commands()
                .into_iter()
                .find_map(|command| match command {
                    Command::ListSessions { generation, remote } if remote == demo::HOST => {
                        Some(generation)
                    }
                    _ => None,
                })
                .expect("read sessions");
            model.apply(Event::Sessions {
                remote: demo::HOST.into(),
                generation,
                result: Err(Fault {
                    message: "Session registry unavailable".into(),
                    kind: crate::model::FaultKind::SessionList,
                }),
            });
            assert!(model.back());
        });
        setup("pane")(s);
    });
    stepper.step_by(0.5).expect("pane");
    assert_eq!(stepper.state().model.page, Page::Pane);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.act(|model| model.set_foreground(false));
        s.act(|model| model.set_foreground(true));
    });
    stepper.step_by(0.5).expect("Manage after resume");
    assert_eq!(stepper.state().model.page, Page::Manage);
    assert!(stepper.state().model.remote_offline(demo::HOST));
    let retry = format!("retry-{}", demo::HOST);
    assert!(!keyed(&elements(&stepper), &retry).disabled);
    tap(&mut stepper, &retry);
    stepper.step_by(0.5).expect("retry");
    assert!(
        stepper
            .state()
            .model
            .remote(demo::HOST)
            .unwrap()
            .connected()
    );
    assert_eq!(stepper.state().model.page, Page::Manage);
}

#[test]
fn navigation_grows_a_page_in_and_recedes_it_on_back() {
    let mut stepper = stepper(PHONE, true);
    tap(&mut stepper, "manage-sessions");
    stepper.step_by(0.06).expect("mid");
    let mid = elements(&stepper);
    let manage = keyed(&mid, "page-Manage");
    assert!(
        manage.scale > 0.9 && manage.scale < 0.999,
        "entering scale {}",
        manage.scale
    );
    assert!(manage.rect[0] > 0.0, "entering page sits to the side");
    assert_eq!(manage.fill.a, 1.0, "a moving page is opaque");
    let row = format!("attach-{}", crate::fixtures::sessions()[0].session_id);
    assert_eq!(
        keyed(&mid, &row).opacity,
        manage.opacity,
        "retained rows appear with the page, not after it"
    );
    let home = mid
        .iter()
        .find(|element| element.key.as_deref() == Some("page-Home"))
        .expect("home stays underneath");
    assert!(
        home.exiting && home.opacity > 0.99,
        "home is covered, not faded"
    );
    stepper.step_by(0.5).expect("settled");
    let settled = elements(&stepper);
    let manage = keyed(&settled, "page-Manage");
    assert_eq!((manage.scale, manage.opacity), (1.0, 1.0));
    // Opaque only while moving: a settled full-page fill would repaint the whole page under the
    // glass for every caret or cursor blink.
    assert_eq!(manage.fill.a, 0.0, "settled page drops its transition fill");
    assert!(
        !settled
            .iter()
            .any(|e| e.key.as_deref() == Some("page-Home"))
    );

    stepper.update(|s: &mut AppState, tx: &mut Tx| {
        s.back();
        tx.animated();
    });
    stepper.step_by(0.1).expect("mid back");
    let mid = elements(&stepper);
    let home = keyed(&mid, "page-Home");
    assert_eq!(
        (home.scale, home.opacity),
        (1.0, 1.0),
        "parent is whole underneath"
    );
    let leaving = mid
        .iter()
        .find(|element| element.key.as_deref() == Some("page-Manage"))
        .expect("manage recedes");
    assert!(leaving.exiting && leaving.scale < 0.999 && leaving.opacity < 1.0);
    stepper.step_by(0.5).expect("settled back");
    assert!(
        !elements(&stepper)
            .iter()
            .any(|e| e.key.as_deref() == Some("page-Manage"))
    );
}

#[test]
fn repeating_a_toast_renews_its_time_and_expiry_fades_it() {
    let mut stepper = scene("home", PHONE, false, glass(false));
    for _ in 0..2 {
        stepper.update(|s: &mut AppState, tx: &mut Tx| {
            s.model.show_toast("Copied");
            tx.animated();
        });
        stepper.step_by(0.03).expect("present toast");
        stepper.step_by(1.9).expect("toast still up");
        assert_eq!(
            stepper.state().model.toast().map(|(_, text)| text),
            Some("Copied")
        );
        keyed(&elements(&stepper), "toast-capsule");
    }
    let (occurrence, _) = stepper.state().model.toast().expect("replacement");
    let toast = format!("toast-{occurrence}");
    stepper.step_by(0.45).expect("about to expire");
    assert!(stepper.state().model.toast().is_some());
    // The step in which it expires also advances its exit, so a coarse one would skip the fade.
    for _ in 0..6 {
        stepper.step_frames(1).expect("expire replacement");
    }
    assert!(stepper.state().model.toast().is_none());
    let exiting = elements(&stepper)
        .into_iter()
        .find(|element| element.key.as_deref() == Some(toast.as_str()))
        .expect("expired toast still fading");
    assert!(exiting.exiting && exiting.opacity > 0.0 && exiting.opacity < 1.0);
    stepper.step_by(0.5).expect("exit complete");
    assert!(
        !elements(&stepper)
            .iter()
            .any(|element| element.key.as_deref() == Some(toast.as_str()))
    );
}

#[test]
fn dialogs_toasts_and_reveals_animate_to_rest() {
    let mut stepper = scene("manage", PHONE, true, glass(true));
    let verify = setup("verify");
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        verify(s);
        s.model.show_toast("Copied");
        tx.animated();
    });
    stepper.step_by(0.08).expect("mid");
    let mid = elements(&stepper);
    let key = modal_key(&stepper);
    let scrim = keyed(&mid, &key);
    assert!(
        scrim.opacity > 0.0 && scrim.opacity < 1.0,
        "scrim {}",
        scrim.opacity
    );
    let panel_mid = keyed(&mid, "remote-modal-scroll").rect[1];
    let (occurrence, _) = stepper.state().model.toast().expect("toast");
    let toast = format!("toast-{occurrence}");
    let toast_mid = keyed(&mid, &toast).rect[1];
    stepper.step_by(0.6).expect("settled");
    let settled = elements(&stepper);
    assert_eq!(keyed(&settled, &key).opacity, 1.0);
    let panel_rest = keyed(&settled, "remote-modal-scroll").rect[1];
    assert!(
        panel_mid > panel_rest + 1.0,
        "panel rises {panel_mid} → {panel_rest}"
    );
    assert!(keyed(&mid, &toast).opacity < 1.0);
    assert!(
        toast_mid > keyed(&settled, &toast).rect[1] + 0.5,
        "toast rises"
    );

    let mut stepper = scene("workspaces", PHONE, true, glass(true));
    let expand = elements(&stepper)
        .iter()
        .find_map(|element| element.key.clone().filter(|key| key.starts_with("expand-")))
        .expect("a workspace");
    let reveal = expand.replacen("expand-", "reveal-", 1);
    let height = |stepper: &Stepper| keyed(&elements(stepper), &reveal).rect[3];
    let before = height(&stepper);
    tap(&mut stepper, &expand);
    stepper.step_by(0.05).expect("mid reveal");
    let mid = height(&stepper);
    stepper.step_by(0.5).expect("settled reveal");
    let after = height(&stepper);
    assert!(
        (before == 0.0) != (after == 0.0),
        "the card toggles: {before} → {after}"
    );
    assert!(
        mid > before.min(after) && mid < before.max(after),
        "the card moves by height: {before} → {mid} → {after}"
    );
}

fn drag_up(stepper: &mut Stepper, x: f32, from: f32, by: f32) {
    let runtime = stepper.runtime_mut();
    runtime.touch(1, TouchPhase::Started, x, from, 1.0);
    for step in 1..=10 {
        let y = from - by * step as f32 / 10.0;
        runtime.touch(1, TouchPhase::Moved, x, y, 1.0 + 0.016 * f64::from(step));
    }
    runtime.touch(1, TouchPhase::Ended, x, from - by, 1.2);
    stepper.step_frames(90).expect("fling settles");
}

#[test]
fn every_overflowing_page_scrolls_by_touch_and_wheel() {
    for (name, key) in [
        ("home", "home"),
        ("manage", "manage"),
        ("settings", "settings"),
        ("profile", "profile"),
        ("workspaces", "workspaces"),
        ("new-workspace", "new-workspace-form"),
    ] {
        let mut stepper = scene(name, SHORT, true, glass(true));
        let max = scroll_max(&stepper, key);
        assert!(max > 20.0, "{name} overflows by {max}");
        // Between the floating back button and the floating pill.
        drag_up(&mut stepper, 200.0, 140.0, 120.0);
        let touched = offset(&stepper, key);
        assert!(
            touched >= (max - 1.0).min(50.0),
            "{name}: touch drag moved {touched} of {max}"
        );
        let mut stepper = scene(name, SHORT, true, glass(true));
        stepper.runtime_mut().wheel(200.0, 150.0, -120.0);
        stepper.step_frames(60).expect("wheel");
        let wheeled = offset(&stepper, key);
        assert!(
            wheeled >= (max - 1.0).min(20.0),
            "{name}: wheel moved {wheeled} of {max}"
        );
    }
}

/// Scroll the page `key` part of the way down and return where it rests.
fn scroll_part_way(stepper: &mut Stepper, key: &str) -> f64 {
    let max = scroll_max(stepper, key);
    assert!(max > 80.0, "{key} overflows by {max}");
    // Over the content: beside the back button and above the floating pill, with bars or without.
    stepper.runtime_mut().wheel(200.0, 120.0, -60.0);
    stepper.step_frames(60).expect("wheel");
    let rested = offset(stepper, key);
    assert!(
        rested > 20.0 && rested < max,
        "{key} rests at {rested} of {max}"
    );
    rested
}

fn assert_offset(stepper: &Stepper, key: &str, wanted: f64, when: &str) {
    let found = offset(stepper, key);
    assert!(
        (found - wanted).abs() < 1.0,
        "{when}: {key} at {found}, not {wanted}"
    );
}

#[test]
fn a_page_returns_to_where_it_was_scrolled() {
    let mut stepper = scene("workspaces", SHORT, true, glass(true));
    let rested = scroll_part_way(&mut stepper, "workspaces");
    for deeper in [Page::Pane, Page::Chat] {
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            tx.animated();
            s.act(|model| match deeper {
                Page::Pane => model.open_pane("pane-shell"),
                _ => model.open_chat("workspace-rune"),
            });
        });
        stepper.step_frames(90).expect("open");
        assert_eq!(stepper.state().model.page, deeper);
        stepper.update(|s: &mut AppState, tx: &mut Tx| {
            tx.animated();
            assert!(s.back());
        });
        stepper.step_frames(2).expect("first frames of the page");
        assert_offset(&stepper, "workspaces", rested, "as Back begins");
        stepper.step_frames(90).expect("settle");
        assert_eq!(stepper.state().model.page, Page::Workspaces);
        assert_offset(&stepper, "workspaces", rested, "after Back");
    }
    // Opening the session again continues its visit.
    let session = stepper.state().model.visits[0].session.session_id.clone();
    let remote = stepper.state().model.visits[0].remote.clone();
    stepper.update(|s: &mut AppState, _: &mut Tx| assert!(s.back()));
    stepper.step_frames(90).expect("home");
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.act(|model| model.open_session(&remote, &session, None));
    });
    stepper.step_frames(90).expect("reopen");
    assert_offset(&stepper, "workspaces", rested, "reopened");
}

#[test]
fn a_new_visit_starts_at_its_top() {
    let mut stepper = scene("workspaces", SHORT, true, glass(true));
    let rested = scroll_part_way(&mut stepper, "workspaces");
    // Another visit takes over the page while it is shown, as a tapped notification does.
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let old = &s.model.visits[0];
        let mut visit = Visit::new(&old.remote, old.session.clone());
        visit.catalog = old.catalog.clone();
        visit.expanded = old.expanded.clone();
        s.model.show_visit(visit);
    });
    stepper.step_frames(90).expect("another visit");
    assert_offset(&stepper, "workspaces", 0.0, "another visit");
    let visits = &stepper.state().model.visits;
    assert_eq!(visits[0].scroll, 0.0);
    assert!((f64::from(visits[1].scroll) - rested).abs() < 1.0);
}

#[test]
fn sessions_and_manage_return_to_where_they_were_scrolled() {
    for (name, key, deeper) in [
        ("home", "home", Page::Settings),
        ("manage", "manage", Page::Profile),
    ] {
        let mut stepper = scene(name, SHORT, true, glass(true));
        let page = stepper.state().model.page;
        stepper.runtime_mut().wheel(200.0, 150.0, -20.0);
        stepper.step_frames(60).expect("wheel");
        let rested = offset(&stepper, key);
        assert!(rested > 5.0, "{name} rests at {rested}");
        for next in [deeper, page] {
            stepper.update(move |s: &mut AppState, _: &mut Tx| s.act(|model| model.page = next));
            stepper.step_frames(90).expect("navigate");
        }
        assert_offset(&stepper, key, rested, name);
    }
}

#[test]
fn a_page_whose_content_shrinks_stays_at_its_new_end() {
    let mut stepper = scene("workspaces", SHORT, true, glass(true));
    scroll_part_way(&mut stepper, "workspaces");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.visits[0].expanded.clear();
        s.model.visits[0]
            .catalog
            .as_mut()
            .unwrap()
            .workspaces
            .truncate(1);
    });
    stepper.step_frames(90).expect("shrink");
    let (end, rested) = (
        scroll_max(&stepper, "workspaces"),
        offset(&stepper, "workspaces"),
    );
    assert!(rested <= end + 0.5, "past the end: {rested} of {end}");
    assert!(f64::from(stepper.state().model.visits[0].scroll) <= end + 0.5);
}

#[test]
fn chat_transcript_and_dialogs_scroll() {
    let mut stepper = scene("chat-attachments", SHORT, true, glass(true));
    let max = scroll_max(&stepper, "transcript");
    let start = offset(&stepper, "transcript");
    assert!(max > 50.0, "transcript overflows by {max}");
    assert!(
        (start - max).abs() < 1.0,
        "the transcript opens at the latest post"
    );
    // Dragging down, from between the rail and the composer, reads older posts.
    let runtime = stepper.runtime_mut();
    runtime.touch(1, TouchPhase::Started, 200.0, 120.0, 1.0);
    for step in 1..=10 {
        runtime.touch(
            1,
            TouchPhase::Moved,
            200.0,
            120.0 + 15.0 * step as f32,
            1.0 + 0.016 * f64::from(step),
        );
    }
    runtime.touch(1, TouchPhase::Ended, 200.0, 270.0, 1.2);
    stepper.step_frames(90).expect("settle");
    let after = offset(&stepper, "transcript");
    assert!(
        after < start - 50.0,
        "transcript scrolled from {start} to {after}"
    );

    let mut stepper = scene("verify", (390.0, 200.0), true, glass(true));
    let max = scroll_max(&stepper, "remote-modal-scroll");
    assert!(max > 20.0, "dialog overflows by {max}");
    stepper.runtime_mut().wheel(195.0, 100.0, -120.0);
    stepper.step_frames(60).expect("wheel");
    let wheeled = offset(&stepper, "remote-modal-scroll");
    assert!(wheeled > 20.0, "dialog wheel moved {wheeled}");
}

#[test]
fn table_scroll_belongs_to_the_active_channel_and_retained_post() {
    let mut stepper = scene("chat", PHONE, true, glass(false));
    // Show exactly `messages`, even where the channel retains newer posts.
    let snapshot = |s: &mut AppState, messages: Vec<MessageEntry>| {
        let shown = messages.len();
        let chat = s.model.chat.as_mut().expect("chat");
        chat.reader.history = Default::default();
        let watch = chat.watching();
        let cursor = ChannelCursor {
            channel_id: chat.reader.selected.as_ref().expect("channel").id.clone(),
            sequence: messages.last().map_or(0, |message| message.sequence),
        };
        s.handle(Event::Channel(
            watch,
            ChannelUpdate::Snapshot(HistoryPage {
                messages,
                next_before: None,
                next_after: None,
                cursor,
            }),
        ));
        let chat = s.model.chat.as_ref().expect("chat");
        assert_eq!(chat.rows().count(), shown, "snapshot not shown");
    };
    let wide_post = move |s: &mut AppState| {
        let mut post = crate::fixtures::messages().remove(0);
        post.text = "| Source | Destination | Deployment | Verification | Revision | Outcome |\n\
                     | --- | --- | --- | --- | --- | --- |\n\
                     | east-staging | west-production | release-2026 | all-checks-passed | \
                     feature-scroll | successful |"
            .into();
        snapshot(s, vec![post]);
    };
    let viewport = |stepper: &Stepper| {
        elements(stepper)
            .into_iter()
            .filter(|element| !element.exiting)
            .filter_map(|element| element.key)
            .find(|key| key.starts_with("table-viewport-"))
            .expect("table viewport")
    };
    let scroll_right = |stepper: &mut Stepper| {
        let key = viewport(stepper);
        let (max, _) = stepper.runtime().scroll_max_f64(&key).expect("extent");
        assert!(max > 10.0, "table should extend past its viewport");
        stepper.update(move |_, tx| tx.scroll_to_instant(key, max as f32, 0.0));
        stepper.step_frames(10).expect("horizontal scroll");
        let (x, _) = stepper
            .runtime()
            .scroll_offset_f64(&viewport(stepper))
            .expect("position");
        assert!(x > 10.0, "table should scroll");
    };

    stepper.update(move |s, _| {
        s.backend = Backend::Recorded(Vec::new());
        s.chat(|chat, generation| chat.choose(generation, "channel-team"));
        wide_post(s);
    });
    stepper.step_frames(30).expect("team table");
    scroll_right(&mut stepper);

    stepper.update(|s, _| s.chat(|chat, generation| chat.resume(generation)));
    stepper.step_frames(10).expect("watch restarted");
    let (x, _) = stepper
        .runtime()
        .scroll_offset_f64(&viewport(&stepper))
        .expect("position of the table in the same channel");
    assert!(x > 10.0, "a new watch reset scroll in the same channel");

    stepper.update(move |s, _| {
        s.chat(|chat, generation| chat.choose(generation, "channel-desk"));
        // The second channel reports the same message sequence and table block index.
        wide_post(s);
    });
    stepper.step_frames(30).expect("desk table");
    let (x, _) = stepper
        .runtime()
        .scroll_offset_f64(&viewport(&stepper))
        .expect("position of the table in the other channel");
    assert!(
        x.abs() < 0.5,
        "inherited the first table's scroll offset: {x}"
    );
    scroll_right(&mut stepper);

    let state = stepper.state();
    let post = state
        .model
        .chat
        .as_ref()
        .expect("chat")
        .rows()
        .next()
        .expect("post")
        .clone();
    let index = post
        .body
        .iter()
        .position(|block| block.kind == ChatBlockKind::Table)
        .expect("table");
    assert!(state.tables.geometry(&post, index).is_some());

    stepper.update(move |s, _| snapshot(s, Vec::new()));
    stepper.step_frames(30).expect("post left the window");
    assert!(
        stepper.state().tables.geometry(&post, index).is_none(),
        "the retired post still has a scroll indicator measurement"
    );
    stepper.update(move |s, _| wide_post(s));
    stepper.step_frames(30).expect("post loaded again");
    let (x, _) = stepper
        .runtime()
        .scroll_offset_f64(&viewport(&stepper))
        .expect("position of the reloaded table");
    assert!(
        x.abs() < 0.5,
        "reloaded table scrolled to an old offset: {x}"
    );
}

#[test]
fn a_status_line_does_not_remount_the_composer() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    tap(&mut stepper, "draft");
    stepper.update(|s: &mut AppState, _: &mut Tx| s.type_draft("hello"));
    stepper.step_frames(10).expect("typed");
    // A finger tap, as on the phone.
    let runtime = stepper.runtime_mut();
    let (x, y) = runtime.find("post").expect("send");
    runtime.touch(1, TouchPhase::Started, x, y, 2.0);
    runtime.touch(1, TouchPhase::Ended, x, y, 2.05);
    stepper.step_frames(30).expect("posted");
    let focused: Vec<String> = elements(&stepper)
        .into_iter()
        .filter(|element| element.focused)
        .filter_map(|element| element.key)
        .collect();
    // Focus stays in the composer (the editor or the Send button that was pressed); a remount
    // would have dropped it to the page's first control.
    assert!(
        matches!(focused.as_slice(), [key] if key == "draft" || key == "post"),
        "the status line of a refused post remounted the composer: focus {focused:?}"
    );
}

#[test]
fn reduce_motion_lands_pages_without_travel() {
    let mut stepper = stepper(PHONE, true);
    stepper.runtime_mut().set_system_reduced_motion(true);
    tap(&mut stepper, "manage-sessions");
    stepper.step_by(0.06).expect("mid");
    let mid = elements(&stepper);
    let manage = keyed(&mid, "page-Manage");
    assert_eq!(manage.scale, 1.0, "no growth under Reduce Motion");
    assert_eq!(
        manage.rect[0], 0.0,
        "no sideways travel under Reduce Motion"
    );
}

/// Leave the latest post, as scrolling up does.
fn read_back(s: &mut AppState) {
    s.model.chat.as_mut().expect("chat").position.follows = false;
}

/// Chat with its post status and channel menu showing.
fn busy_chat(stepper: &mut Stepper) {
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        read_back(s);
        s.show_list(Some(Side::Channels));
        s.model.chat.as_mut().expect("chat").notify("Sending…");
    });
    stepper.step_frames(60).expect("settle");
}

#[test]
fn the_jump_circle_shows_away_from_the_latest_post_until_the_menu_opens() {
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    let offered = |stepper: &Stepper| {
        let plate = format!("{}-plate", jump_key(stepper).expect("chat"));
        elements(stepper)
            .iter()
            .any(|e| !e.exiting && e.key.as_ref() == Some(&plate))
    };
    assert!(!offered(&stepper));
    stepper.update(|s: &mut AppState, _: &mut Tx| read_back(s));
    stepper.step_frames(60).expect("settle");
    assert!(offered(&stepper));
    busy_chat(&mut stepper);
    assert!(!offered(&stepper));
}

fn wheel(stepper: &mut Stepper, dy: f32) {
    stepper.runtime_mut().wheel(200.0, 400.0, dy);
}

/// The key of the jump circle of the chat on screen.
fn jump_key(stepper: &Stepper) -> Option<String> {
    jump_offer(stepper.state()).map(|offer| offer.key())
}

fn tap_jump(stepper: &mut Stepper) {
    let key = jump_key(stepper).expect("chat");
    tap(stepper, &key);
}

/// How opaque the jump circle is, while there is one.
fn shown(stepper: &Stepper) -> Option<f32> {
    let key = jump_key(stepper)?;
    let face = pose(stepper, &key, |e| e.opacity);
    // Without glass it has no plate.
    if stepper.state().model.appearance.glass {
        let plate = pose(stepper, &format!("{key}-plate"), |e| e.opacity);
        assert_eq!(face, plate);
    }
    face
}

/// How opaque the jump circle is in each of the next frames.
fn frames(stepper: &mut Stepper, count: usize) -> Vec<f32> {
    let next = |_| {
        stepper.step_frames(1).expect("frame");
        shown(stepper).unwrap_or(0.0)
    };
    (0..count).map(next).collect()
}

/// In how many of its frames the jump circle was part way.
fn partial(shown: &[f32]) -> usize {
    let partial = shown.iter().filter(|shown| (0.02..0.98).contains(*shown));
    partial.count()
}

/// Every post on the page: its key, rectangle and opacity.
fn posts(stepper: &Stepper) -> Vec<(String, [f32; 4], f32)> {
    let posts = elements(stepper).into_iter().filter_map(|element| {
        let key = element.key.filter(|key| key.starts_with("message-"))?;
        Some((key, element.rect, element.opacity))
    });
    posts.collect()
}

/// The chat scrolled to the end of its loaded posts, waiting for its first read: the latest page.
fn awaiting_the_latest_page() -> Stepper {
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.chat.as_mut().expect("chat").reader.history.newer = true;
    });
    wheel(&mut stepper, 120.0);
    stepper.step_frames(60).expect("away");
    wheel(&mut stepper, -400.0);
    stepper
        .step_frames(60)
        .expect("at the end of what is loaded");
    assert_eq!(recorded(&stepper).len(), 1, "{:?}", recorded(&stepper));
    assert_eq!(shown(&stepper), Some(1.0), "it hid before the page came");
    stepper
}

/// The answer to the chat's history read `read`, with a post it does not show yet if `late`.
fn latest_page(read: u64, late: bool) -> Event {
    let mut messages = crate::fixtures::messages();
    if late {
        let mut post = messages[0].clone();
        post.sequence = messages.last().expect("post").sequence + 1;
        post.presentation.id = Some(MessageId("message-late".into()));
        messages.push(post);
    }
    let cursor = ChannelCursor {
        channel_id: ChannelId("channel-desk".into()),
        sequence: messages.last().expect("post").sequence,
    };
    let page = HistoryPage {
        messages,
        next_before: None,
        next_after: None,
        cursor,
    };
    Event::History(read, Ok(page))
}

/// The answer to the read the chat waits for.
fn awaited_page(s: &AppState, late: bool) -> Event {
    let read = s.model.chat.as_ref().expect("chat").history_reading();
    assert_ne!(read, 0, "the chat reads nothing");
    latest_page(read, late)
}

/// Have the shown chat read its latest page; returns the read.
fn read_latest(s: &mut AppState) -> u64 {
    s.model.chat.as_mut().expect("chat").reader.history.newer = true;
    s.chat(|chat, _| chat.load_latest());
    s.model.chat.as_ref().expect("chat").history_reading()
}

#[test]
fn a_late_history_page_never_enters_another_channel_or_visit() {
    let next: [fn(&mut AppState); 2] = [
        |s| s.chat(|chat, generation| chat.choose(generation, "channel-team")),
        |s| {
            s.act(|model| {
                model.back();
                model.open_chat("workspace-rune");
            });
        },
    ];
    for (way, next) in next.into_iter().enumerate() {
        for reversed in [false, true] {
            let case = format!("way {way}, reversed {reversed}");
            let mut stepper = scene("chat", PHONE, true, glass(true));
            stepper.update(move |s: &mut AppState, _: &mut Tx| {
                s.backend = Backend::Recorded(Vec::new());
                let late = |s: &AppState| {
                    let chat = s.model.chat.as_ref().expect("chat");
                    chat.rows().any(|row| row.id == "message-late")
                };
                let first = read_latest(s);
                s.backend = Backend::Demo;
                next(s);
                s.backend = Backend::Recorded(Vec::new());
                let second = read_latest(s);
                assert!(first != 0 && second != 0, "{case}: nothing was read");
                assert_ne!(first, second, "{case}");
                if !reversed {
                    s.handle(latest_page(first, true));
                    assert!(!late(s), "{case}: the earlier page came in");
                    let chat = s.model.chat.as_ref().expect("chat");
                    assert_eq!(chat.history_reading(), second, "{case}: the read ended");
                }
                s.handle(latest_page(second, true));
                assert!(late(s), "{case}: its own page is missing");
                if reversed {
                    let shown = |s: &AppState| {
                        let chat = s.model.chat.as_ref().expect("chat");
                        chat.rows().map(|row| row.id.clone()).collect::<Vec<_>>()
                    };
                    let before = shown(s);
                    s.handle(latest_page(first, false));
                    assert_eq!(shown(s), before, "{case}");
                }
            });
        }
    }
}

/// Start saving the chat's first attachment; returns the save and what cancels it.
fn start_save(s: &mut AppState) -> (Occurrence, Cancellation) {
    let chat = s.model.chat.as_mut().expect("chat");
    let (post, attachment) = (chat.rows())
        .find_map(|row| Some((row.id.clone(), row.attachments.first()?.id.clone())))
        .expect("an attachment");
    let mut commands = chat.save(&post, &attachment, None);
    assert_eq!(commands.len(), 1);
    match commands.remove(0) {
        Command::Save {
            request, cancel, ..
        } => (request, cancel),
        other => panic!("{}", other.summary()),
    }
}

#[test]
fn a_download_ends_with_its_card() {
    let retire: [fn(&mut AppState); 6] = [
        |s| s.act(|model| model.set_foreground(false)),
        |s| {
            s.act(|model| {
                model.back();
            });
        },
        |s| s.chat(|chat, generation| chat.choose(generation, "channel-team")),
        |s| {
            let watch = s.model.chat.as_ref().expect("chat").watching();
            s.handle(Event::Channel(watch, ChannelUpdate::Closed));
        },
        |s| s.act(|model| model.disconnect(demo::HOST)),
        |s| {
            let target = ChatTarget {
                channel_id: "channel-team".into(),
                message_id: "message-1".into(),
                sequence: 1,
            };
            s.chat(|chat, generation| chat.enter_at(generation, target));
        },
    ];
    for (way, retire) in retire.into_iter().enumerate() {
        let mut stepper = scene("chat", PHONE, true, glass(true));
        record(&mut stepper);
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            let (_, cancel) = start_save(s);
            assert!(!cancel.is_cancelled(), "way {way}");
            retire(s);
            assert!(cancel.is_cancelled(), "way {way}: it goes on");
        });
    }
}

#[test]
fn a_download_outlasts_its_post_in_the_window() {
    for (result, notice) in [
        (Ok(()), None),
        (
            Err(Fault::other("disk full")),
            Some("Could not save file: disk full"),
        ),
    ] {
        let mut stepper = scene("chat", PHONE, true, glass(true));
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.backend = Backend::Recorded(Vec::new());
            let (request, cancel) = start_save(s);
            let card = |s: &AppState| s.model.chat.as_ref().expect("chat").card.clone();
            let saved = card(s).expect("a card").post;
            let Event::History(read, Ok(mut page)) = latest_page(read_latest(s), true) else {
                panic!("a history page");
            };
            // A gap before the latest post replaces the window instead of extending it.
            page.messages.drain(..page.messages.len() - 1);
            page.messages[0].sequence += 1;
            s.handle(Event::History(read, Ok(page)));
            let chat = s.model.chat.as_ref().expect("chat");
            assert!(chat.rows().all(|row| row.id != saved), "the post stayed");
            assert!(!cancel.is_cancelled(), "the download was given up");
            s.handle(Event::Saved(request, result));
            assert!(card(s).is_none());
            let chat = s.model.chat.as_ref().expect("chat");
            assert_eq!(chat.post_status().as_deref(), notice);
        });
    }
}

#[test]
fn a_finished_export_closes_only_its_own_card() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let (first, _) = start_save(s);
        s.act(|model| model.set_foreground(false));
        let (second, cancel) = start_save(s);
        let saving = |s: &AppState| {
            let card = s.model.chat.as_ref().expect("chat").card.clone();
            card.is_some_and(|card| card.shows == CardContent::Saving)
        };
        s.handle(Event::Saved(first, Ok(())));
        assert!(
            saving(s) && !cancel.is_cancelled(),
            "an earlier save ended it"
        );
        s.handle(Event::Saved(second, Ok(())));
        assert!(!saving(s));
    });
}

#[test]
fn a_picker_ends_with_the_draft_it_was_opened_for() {
    let retire: [fn(&mut AppState); 3] = [
        |s| {
            s.act(|model| {
                model.back();
            });
        },
        |s| s.chat(|chat, generation| chat.choose(generation, "channel-team")),
        |s| s.act(|model| model.disconnect(demo::HOST)),
    ];
    for (way, retire) in retire.into_iter().enumerate() {
        let mut stepper = scene("chat", PHONE, true, glass(true));
        record(&mut stepper);
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            let chat = s.model.chat.as_mut().expect("chat");
            let (_, cancel) = chat.begin_pick().expect("a picker");
            retire(s);
            assert!(cancel.is_cancelled(), "way {way}");
        });
    }
}

#[test]
fn a_picked_file_answers_only_its_own_request() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let file = || {
            let file = FileHandle::from_bytes("shot.png", b"png".to_vec()).with_mime("image/png");
            Ok(Some(UploadSource::File(file)))
        };
        let chat = s.model.chat.as_mut().expect("chat");
        let (earlier, _) = chat.begin_pick().expect("a picker");
        assert!(chat.picked(earlier, Ok(None)).is_empty());
        let (request, cancel) = chat.begin_pick().expect("another picker");
        assert_ne!(earlier, request);
        assert!(chat.picked(earlier, file()).is_empty(), "a stale answer");
        assert!(!chat.can_attach(), "the open picker was forgotten");
        // Android pauses the app while its picker is open.
        chat.pause();
        assert!(!cancel.is_cancelled(), "the picker was closed by opening");
        chat.reader.watch = WatchState::Current;
        let commands = chat.picked(request, file());
        assert!(matches!(&commands[..], [Command::Upload { name, mime, .. }]
                if name == "shot.png" && mime == "image/png"));
    });
}

#[test]
fn the_jump_circle_fades_over_posts_a_late_page_puts_in_place() {
    let mut stepper = awaiting_the_latest_page();
    let before = posts(&stepper);
    stepper.update(|s: &mut AppState, tx: &mut Tx| s.receive(latest_page(0, true), tx));
    stepper.step_frames(30).expect("a page nobody waits for");
    assert_eq!(shown(&stepper), Some(1.0));
    assert_eq!(posts(&stepper), before);

    stepper.update(|s: &mut AppState, tx: &mut Tx| s.receive(awaited_page(s, true), tx));
    let mut leaves = frames(&mut stepper, 1);
    let placed = posts(&stepper);
    assert_eq!(placed.len(), before.len() + 1);
    for _ in 0..60 {
        leaves.extend(frames(&mut stepper, 1));
        assert_eq!(posts(&stepper), placed, "the posts moved");
    }
    assert!(partial(&leaves) > 2, "popped out over a page: {leaves:?}");
    assert_eq!(shown(&stepper), None, "{leaves:?}");
}

#[test]
fn a_late_page_leaves_closing_attachments_moving() {
    // The same close with the page, whose posts are all shown already, and with only the scroll to
    // the latest post it asks for.
    let close = |answered: bool| {
        let mut stepper = awaiting_the_latest_page();
        tap(&mut stepper, "attachments-2");
        stepper.step_frames(4).expect("closing");
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            if answered {
                s.receive(awaited_page(s, false), tx);
            } else {
                let chat = s.model.chat.as_mut().expect("chat");
                chat.position.follows = true;
                chat.scroll = Some(Scroll::Latest);
            }
        });
        let steps: Vec<_> = (0..40)
            .map(|_| {
                let (frame, _) = stepper.step_and_read_rgba().expect("frame");
                let height = pose(&stepper, "message-2", |e| e.rect[3]).expect("post");
                let [x, y, w, h] = pose_rect(&stepper, "attachments-2-chevron");
                let scale = frame.width as f32 / PHONE.0;
                let at = |value: f32| (value * scale).round() as usize;
                let row = 4 * frame.width as usize;
                let start = 4 * at(x);
                let chevron: Vec<u8> = (at(y)..at(y + h))
                    .flat_map(|line| &frame.bytes[line * row + start..][..4 * at(w)])
                    .copied()
                    .collect();
                (height, chevron)
            })
            .collect();
        (steps, shown(&stepper))
    };
    let (alone, offered) = close(false);
    let (answered, gone) = close(true);
    assert_eq!((offered, gone), (Some(1.0), None));
    let (start, end) = (alone[0].0, alone[39].0);
    let between = alone.iter().filter(|(h, _)| *h > end + 1.0 && *h < start);
    assert!(between.count() > 2, "the close was over: {start} to {end}");
    assert_ne!(alone[0].1, alone[39].1, "the chevron was at rest");
    for (step, (alone, answered)) in alone.iter().zip(&answered).enumerate() {
        assert!(
            (alone.0 - answered.0).abs() < 0.5,
            "height at {step}: {} without the page, {} with it",
            alone.0,
            answered.0
        );
        let apart = difference(&alone.1, &answered.1);
        assert!(apart < 0.5, "the chevron at {step} is {apart} apart");
    }
}

#[test]
fn opening_attachments_offers_a_jump_only_from_posts_that_do_not_fit() {
    // The same posts in a window they fit and in one they do not.
    for (height, overflows) in [(2400.0, false), (PHONE.1, true)] {
        let mut stepper = scene("chat", (PHONE.0, height), true, glass(true));
        for toggle in ["opened", "closed", "opened again"] {
            tap(&mut stepper, "attachments-2");
            stepper.step_frames(60).expect("toggled");
            let state = stepper.state();
            let chat = state.model.chat.as_ref().expect("chat");
            assert!(!chat.position.follows, "{toggle}: the posts moved");
            let offer = state.chat_overflows.then_some(1.0);
            assert_eq!(shown(&stepper), offer, "{toggle} at {height}");
        }
        assert_eq!(stepper.state().chat_overflows, overflows, "{height}");
    }
}

#[test]
fn posts_that_fit_offer_a_jump_only_to_newer_ones() {
    let mut stepper = scene("chat", (PHONE.0, 2400.0), true, glass(true));
    let mut show = |older: Option<u64>, newer: bool| {
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            read_back(s);
            let history = &mut s.model.chat.as_mut().expect("chat").reader.history;
            (history.older, history.newer) = (older, newer);
        });
        stepper.step_frames(60).expect("settled");
        shown(&stepper)
    };
    assert_eq!(show(None, false), None);
    // Older posts leave the page a little travel, which leads nowhere.
    assert_eq!(show(Some(1), false), None);
    assert_eq!(show(Some(1), true), Some(1.0));
    assert_eq!(show(None, false), None);
}

#[test]
fn an_attachment_count_stays_beside_its_label() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    for state in ["collapsed", "expanded"] {
        let tree = stepper.runtime().accessibility_json().to_string();
        assert!(tree.contains(&format!("Attachments, 2, {state}")));
        let [x, _, w, _] = pose_rect(&stepper, "attachments-2");
        let [chevron, _, size, _] = pose_rect(&stepper, "attachments-2-chevron");
        let end = chevron + size - x;
        // Padding, paperclip, badge, chevron and gaps take 83 of it, and the whole label about 75.
        assert!(
            (150.0..w - 15.0).contains(&end),
            "{state}: ends at {end} of {w}"
        );
        tap(&mut stepper, "attachments-2");
        stepper.step_frames(60).expect("toggled");
    }
}

#[test]
fn a_busy_backend_never_puts_off_the_fade() {
    let mut stepper = awaiting_the_latest_page();
    stepper.update(|s: &mut AppState, tx: &mut Tx| s.receive(awaited_page(s, true), tx));
    let mut leaves = Vec::new();
    for _ in 0..20 {
        leaves.extend(frames(&mut stepper, 1));
        // A read nobody waits for any more answers in every frame.
        stepper.update(|s: &mut AppState, tx: &mut Tx| s.receive(latest_page(0, true), tx));
    }
    assert!(partial(&leaves) > 2, "it popped out: {leaves:?}");
    assert_eq!(shown(&stepper), None, "{leaves:?}");
}

/// Newer posts than the loaded ones exist or not, as a backend result says it.
fn turn_offer(s: &mut AppState, newer: bool) {
    let was = jump_offer(s);
    s.model.chat.as_mut().expect("chat").reader.history.newer = newer;
    let is = jump_offer(s);
    s.jump_hold.keep(was, is);
}

#[test]
fn an_offer_that_turns_twice_within_a_frame_changes_nothing() {
    for offered in [false, true] {
        let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
        let mut turn = |to: &'static [bool]| {
            stepper.update(move |s: &mut AppState, _: &mut Tx| {
                for &newer in to {
                    turn_offer(s, newer);
                }
            });
            frames(&mut stepper, 30)
        };
        let (start, twice): (&[bool], &[bool]) = if offered {
            (&[true], &[false, true])
        } else {
            (&[], &[true, false])
        };
        let rest = if offered { 1.0 } else { 0.0 };
        assert_eq!(turn(start).last(), Some(&rest));
        let after = turn(twice);
        assert!(
            after.iter().all(|shown| *shown == rest),
            "it moved: {after:?}"
        );
    }
}

#[test]
fn only_an_offered_jump_circle_can_be_pressed() {
    let follows = |stepper: &Stepper| {
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        chat.position.follows
    };

    let named = |stepper: &Stepper| {
        let tree = stepper.runtime().accessibility_json().to_string();
        tree.contains("Jump to latest message")
    };

    // For the frame before it fades, a withdrawn circle only paints.
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    stepper.update(|s: &mut AppState, _: &mut Tx| turn_offer(s, true));
    stepper.step_frames(60).expect("offered");
    assert!(named(&stepper));
    stepper.update(|s: &mut AppState, _: &mut Tx| turn_offer(s, false));
    stepper.step_frames(1).expect("withdrawn");
    let all = elements(&stepper);
    let circle = keyed(&all, &jump_key(&stepper).expect("chat"));
    assert_eq!(
        (circle.opacity, circle.inert, named(&stepper)),
        (1.0, true, false),
        "a withdrawn circle took input"
    );

    // The page arrives between the tap and its frame.
    let mut stepper = awaiting_the_latest_page();
    tap_jump(&mut stepper);
    stepper.update(|s: &mut AppState, tx: &mut Tx| s.receive(awaited_page(s, true), tx));
    stepper.step_frames(2).expect("the page is in place");
    assert!(!named(&stepper));
    assert_eq!(recorded(&stepper).len(), 1, "{:?}", recorded(&stepper));

    // One that is still offered works.
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    record(&mut stepper);
    wheel(&mut stepper, 120.0);
    stepper.step_frames(60).expect("away");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.chat.as_mut().expect("chat").reader.history.newer = true;
    });
    stepper.step_frames(1).expect("newer posts");
    assert!(!follows(&stepper) && recorded(&stepper).is_empty());
    tap_jump(&mut stepper);
    stepper.step_frames(2).expect("tapped");
    assert!(follows(&stepper));
    assert_eq!(recorded(&stepper), ["read history of channel-desk"]);
}

/// Tap `key` with a finger, as on the phone.
fn touch(stepper: &mut Stepper, key: &str) {
    let runtime = stepper.runtime_mut();
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("no {key}"));
    runtime.touch(1, TouchPhase::Started, x, y, 2.0);
    runtime.touch(1, TouchPhase::Ended, x, y, 2.05);
}

/// The chat, scrolled off its latest post.
fn away_from_the_latest_post() -> Stepper {
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    record(&mut stepper);
    wheel(&mut stepper, 120.0);
    stepper.step_frames(60).expect("away");
    assert_eq!(shown(&stepper), Some(1.0));
    assert_ne!(focused(&stepper).as_deref(), Some("draft"));
    stepper
}

#[test]
fn a_tap_on_the_jump_circle_never_opens_the_keyboard() {
    let mut stepper = away_from_the_latest_post();
    let key = jump_key(&stepper).expect("chat");
    touch(&mut stepper, &key);
    stepper.step_frames(60).expect("tapped");
    assert_eq!(shown(&stepper), None);
    assert_eq!(
        focused(&stepper).as_deref(),
        Some("transcript"),
        "the keys went elsewhere"
    );
}

#[test]
fn a_tap_on_a_withdrawn_jump_circle_never_opens_the_keyboard() {
    let mut stepper = awaiting_the_latest_page();
    let key = jump_key(&stepper).expect("chat");
    touch(&mut stepper, &key);
    stepper.update(|s: &mut AppState, tx: &mut Tx| s.receive(awaited_page(s, true), tx));
    stepper.step_frames(60).expect("the page is in place");
    assert_eq!(shown(&stepper), None);
    assert_eq!(focused(&stepper), None);
}

#[test]
fn the_jump_circle_hands_its_keys_to_the_transcript() {
    // From the circle itself, pressed with a hardware key.
    let mut stepper = away_from_the_latest_post();
    let key = jump_key(&stepper).expect("chat");
    stepper.update(move |_: &mut AppState, tx: &mut Tx| tx.focus(key, true));
    stepper.step_frames(2).expect("focused");
    assert_eq!(focused(&stepper), jump_key(&stepper));
    press_key(&mut stepper, rune::Key::Text(" ".into()));
    stepper.step_frames(60).expect("pressed");
    assert_eq!(
        focused(&stepper).as_deref(),
        Some("transcript"),
        "the circle kept its keys from it"
    );
    let end = offset(&stepper, "transcript");
    assert_eq!(end, scroll_max(&stepper, "transcript"));

    // The transcript scrolls with these keys.
    press_key(&mut stepper, rune::Key::Up);
    stepper.step_frames(60).expect("up");
    assert!((end - offset(&stepper, "transcript") - 40.0).abs() < 1.0);
    press_key(&mut stepper, rune::Key::PageUp);
    stepper.step_frames(60).expect("page up");
    assert!(offset(&stepper, "transcript") < end - 100.0);
    assert_eq!(shown(&stepper), Some(1.0));

    // The composer still takes a tap, and a tap on the circle takes the keys from it.
    touch(&mut stepper, "draft");
    stepper.step_frames(30).expect("composing");
    assert_eq!(focused(&stepper).as_deref(), Some("draft"));
    let key = jump_key(&stepper).expect("chat");
    touch(&mut stepper, &key);
    stepper.step_frames(60).expect("jumped");
    assert_eq!(focused(&stepper).as_deref(), Some("transcript"));
    assert_eq!(shown(&stepper), None);
}

#[test]
fn a_tap_on_one_channels_jump_circle_never_moves_another() {
    let switch = |stepper: &mut Stepper| {
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.chat(|chat, generation| chat.choose(generation, "channel-team"));
            let chat = s.model.chat.as_mut().expect("chat");
            chat.position.follows = false;
            chat.reader.history.newer = true;
        });
    };
    // The channel changes before the frame of the tap, or is drawn while the finger is down.
    let moved = [false, true].map(|drawn| {
        let mut stepper = awaiting_the_latest_page();
        let key = jump_key(&stepper).expect("chat");
        let (x, y) = stepper.runtime().find(&key).expect("circle");
        stepper.runtime_mut().pointer_down(x, y);
        if drawn {
            stepper.step_frames(1).expect("pressed");
            switch(&mut stepper);
            stepper.step_frames(1).expect("switched");
            stepper.runtime_mut().pointer_up(x, y);
        } else {
            stepper.runtime_mut().pointer_up(x, y);
            switch(&mut stepper);
        }
        stepper.step_frames(60).expect("settled");
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        assert_eq!(
            shown(&stepper),
            Some(1.0),
            "the other channel lost its offer"
        );
        chat.position.follows
    });
    assert_eq!(moved, [false, false], "a tap moved another channel");
}

#[test]
fn a_held_jump_circle_ends_with_its_chat() {
    let leave: [fn(&mut AppState); 3] = [
        |s| {
            s.act(|model| {
                model.back();
            });
        },
        |s| {
            s.act(|model| {
                model.back();
                model.open_chat("workspace-rune");
            });
        },
        |s| s.chat(|chat, generation| chat.choose(generation, "channel-team")),
    ];
    for (way, leave) in leave.into_iter().enumerate() {
        let mut stepper = awaiting_the_latest_page();
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            s.receive(awaited_page(s, true), tx);
            let withdrawn = jump_offer(s).expect("chat");
            assert!(s.jump_hold.paints(withdrawn), "way {way}: not held");
            leave(s);
            if let Some(offer) = jump_offer(s) {
                assert!(!s.jump_hold.paints(offer), "way {way}: leaked");
            }
        });
        stepper.step_frames(2).expect("left");
        assert!(!stepper.state().jump_hold.holds(), "way {way}: kept");
    }
}

#[test]
fn the_jump_circle_fades_as_scrolling_leaves_and_reaches_the_latest_post() {
    fn drag(stepper: &mut Stepper, dy: f32) {
        let runtime = stepper.runtime_mut();
        runtime.touch(1, TouchPhase::Started, 200.0, 400.0, 1.0);
        for step in 1..=5 {
            let (moved, at) = (dy * step as f32 / 5.0, 1.0 + 0.016 * f64::from(step));
            runtime.touch(1, TouchPhase::Moved, 200.0, 400.0 + moved, at);
        }
        runtime.touch(1, TouchPhase::Ended, 200.0, 400.0 + dy, 1.3);
    }
    for scroll in [drag, wheel] {
        let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
        assert_eq!(shown(&stepper), None);
        scroll(&mut stepper, 120.0);
        let appears = frames(&mut stepper, 60);
        assert!(partial(&appears) > 2, "popped in: {appears:?}");
        assert!(appears.windows(2).all(|two| two[0] <= two[1] + 0.001));
        assert_eq!(appears[59], 1.0, "{appears:?}");

        scroll(&mut stepper, -400.0);
        let leaves = frames(&mut stepper, 90);
        assert!(partial(&leaves) > 2, "popped out: {leaves:?}");
        assert_eq!(shown(&stepper), None, "{leaves:?}");

        // Turned round while it still fades in, it leaves from there.
        scroll(&mut stepper, 120.0);
        let rising = frames(&mut stepper, 1)[0];
        let waits = (0..30).find(|_| frames(&mut stepper, 1)[0] > 0.3);
        assert!(rising < 0.9 && waits.is_some(), "never showed");
        scroll(&mut stepper, -400.0);
        let turned = frames(&mut stepper, 90);
        assert!(turned[0] > 0.02 && turned[89] == 0.0, "{turned:?}");
        assert_eq!(shown(&stepper), None);

        scroll(&mut stepper, 120.0);
        stepper.step_frames(60).expect("away");
        tap_jump(&mut stepper);
        let tapped = frames(&mut stepper, 60);
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        assert!(chat.position.follows && partial(&tapped) > 2, "{tapped:?}");
        assert_eq!(shown(&stepper), None);
    }
}

#[test]
fn glass_plates_sit_exactly_under_their_faces() {
    for name in ["chat", "chat-attachments"] {
        let mut stepper = scene(name, PHONE, true, glass(true));
        busy_chat(&mut stepper);
        let all = elements(&stepper);
        let plates: Vec<&ElementInfo> = all
            .iter()
            .filter(|element| !element.exiting)
            .filter(|element| {
                element
                    .key
                    .as_deref()
                    .is_some_and(|k| k.ends_with("-plate"))
            })
            .collect();
        let keys: Vec<&str> = plates.iter().filter_map(|e| e.key.as_deref()).collect();
        for expected in [
            "channel-pill-plate",
            "channels-plate",
            "members-plate",
            "back-plate",
            "breadcrumb-plate",
            "post-status-plate",
            "composer-plate",
        ] {
            assert!(
                keys.contains(&expected),
                "{name}: no {expected} in {keys:?}"
            );
        }
        assert!(
            !keys.iter().any(|k| k.starts_with("menu-")),
            "{name}: the solid list blurs: {keys:?}"
        );
        for plate in plates {
            let face = face_of(&all, plate);
            assert_ne!(face.path, plate.path);
            for i in 0..4 {
                assert!(
                    (plate.rect[i] - face.rect[i]).abs() < 0.01,
                    "{name}: {} at {:?}, face at {:?}",
                    plate.path,
                    plate.rect,
                    face.rect
                );
            }
            assert_eq!(plate.radius, face.radius, "{name}: {}", plate.path);
            // Plates only blur: no tint, rim, role, label or focus, so the face stays the
            // control the user and assistive technology meet.
            assert_eq!(plate.fill.a, 0.0, "{}", plate.path);
            assert!(
                plate.border_color.is_none_or(|c| c.a == 0.0),
                "{}",
                plate.path
            );
            assert!(plate.label.is_none() && !plate.focusable, "{}", plate.path);
            assert_eq!(face.backdrop_blur, 0.0, "{} blurs twice", face.path);
        }
        // Assistive technology meets each control once, through its face, and only the menu and
        // the button that closes it while that is open.
        let tree = stepper.runtime().accessibility_json().to_string();
        assert_eq!(tree.matches("Close channels").count(), 1, "{name}");
        assert!(!tree.contains("Attach file"), "{name}");
        let click = rune::a11y::Action::Click;
        assert!(
            stepper
                .runtime_mut()
                .accessibility_action("back", click, None)
        );
        stepper.step_frames(60).expect("closed");
        assert!(stepper.state().lists.open().is_none(), "{name}");
        let all = elements(&stepper);
        let tree = stepper.runtime().accessibility_json().to_string();
        let back = keyed(&all, "back").label.clone().expect("back label");
        assert_eq!(tree.matches(back.as_str()).count(), 1, "{name}: {back}");
    }
}

/// What the last frame shows of the round back button, its rim included, by row and column.
fn back_button_pixels(stepper: &mut Stepper) -> Vec<((usize, usize), u8)> {
    let [x, y, w, h] = keyed(&elements(stepper), "back").rect;
    let frame = stepper.read_rgba_buffer().expect("frame");
    let across = |from: f32, size: f32| from as usize..(from + size) as usize;
    let from_middle = |at: usize, from: f32, size: f32| at as f32 + 0.5 - from - size / 2.0;
    across(y, h)
        .flat_map(|row| across(x, w).map(move |column| (row, column)))
        .filter(|&(row, column)| from_middle(row, y, h).hypot(from_middle(column, x, w)) < w / 2.0)
        .map(|(row, column)| {
            let at = (row * frame.width as usize + column) * 4 + 1;
            ((row, column), frame.bytes[at])
        })
        .collect()
}

/// Real taps open and close the menu: Rune mounts what an unprompted state change adds at once,
/// without its entrance, so [`HeadlessStepper::update`] would hide a button that fades in.
#[test]
fn the_back_button_stays_drawn_as_taps_open_and_close_the_channel_menu() {
    for (reduced, seconds, frames) in [
        (false, 1.0 / 60.0, 24),
        (false, 0.25, 4),
        (true, 1.0 / 60.0, 24),
        (true, 0.25, 4),
    ] {
        let mut stepper = scene("chat", PHONE, true, glass(true));
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            let chat = s.model.chat.as_mut().expect("chat");
            let channels = chat.reader.channels.as_mut().expect("channels");
            let known = channels.current().channels[0].clone();
            for name in ["birch", "cedar"] {
                let mut channel = known.clone();
                channel.id.0 = format!("channel-{name}");
                channel.name = format!("#{name}");
                channels.insert(channel);
            }
        });
        stepper
            .step_frames(60)
            .expect("motion setting and channels");
        let place = keyed(&elements(&stepper), "back").rect;
        let before = back_button_pixels(&mut stepper);
        let light = before.iter().map(|(_, level)| *level).max().expect("light");
        let dark = before.iter().map(|(_, level)| *level).min().expect("dark");
        assert!(light - dark > 60, "no arrow");
        for open in [true, false, true, false] {
            if open {
                tap(&mut stepper, "channels");
            } else {
                let runtime = stepper.runtime_mut();
                runtime.pointer_down(40.0, 500.0);
                runtime.pointer_up(40.0, 500.0);
            }
            for frame in 0..frames {
                stepper.step_by(seconds).expect("frame");
                assert_eq!(stepper.state().lists.open().is_some(), open);
                let case =
                    format!("reduced: {reduced}, open: {open}, frame {frame} of {seconds:.3} s");
                let all = elements(&stepper);
                let mut live = all
                    .iter()
                    .filter(|e| e.key.as_deref() == Some("back") && !e.exiting);
                let button = live.next().expect("button");
                assert!(live.next().is_none(), "{case}: a second live button");
                for (now, before) in button.rect.iter().zip(place) {
                    assert!((now - before).abs() < 0.01, "{case}: moved");
                }
                let shown = back_button_pixels(&mut stepper);
                let changed: Vec<_> = (shown.iter().zip(&before))
                    .filter(|((_, now), (_, before))| now.abs_diff(*before) > 6)
                    .map(|((at, now), (_, before))| (at, before, now))
                    .collect();
                let parts: Vec<_> = (all.iter())
                    .filter(|e| e.path.contains("back") || e.path.contains("channel-menu"))
                    .map(|e| (&e.path, e.opacity, e.exiting))
                    .collect();
                assert!(
                    changed.is_empty(),
                    "{case}: {} of {} pixels, ((row, column), before, now): {changed:?}\n\
                     (path, opacity, exiting): {parts:#?}",
                    changed.len(),
                    before.len()
                );
            }
            stepper.step_frames(60).expect("settled");
        }
    }
}

#[test]
fn a_page_shown_under_a_receding_one_is_whole_at_once() {
    for held in [true, false] {
        let mut stepper = scene("chat", PHONE, true, glass(true));
        if held {
            hold_back(&mut stepper, 0.5);
        } else {
            tap(&mut stepper, "back");
            stepper.step_frames(2).expect("receding");
        }
        let page = |stepper: &Stepper| -> std::collections::BTreeMap<_, _> {
            let shown = elements(stepper).into_iter();
            shown
                .filter(|e| e.path.contains("page-Workspaces") && !e.exiting)
                .map(|e| (e.path, e.opacity))
                .collect()
        };
        let early = page(&stepper);
        stepper.step_frames(60).expect("settled");
        let settled = page(&stepper);
        assert!(early.len() > 5, "held: {held}: {early:?}");
        let fading: Vec<_> = (early.iter())
            .filter(|(path, opacity)| {
                settled
                    .get(*path)
                    .is_some_and(|settled| settled - **opacity > 0.01)
            })
            .collect();
        assert!(fading.is_empty(), "held: {held}: {fading:#?}");
    }
}

#[test]
fn an_edge_touch_android_takes_for_back_closes_nothing() {
    for name in [
        "consent",
        "verify",
        "replace-profile",
        "usage-details",
        "new-workspace",
        "chat-channels",
    ] {
        for (edge, x) in [
            (BackSwipeEdge::Left, 1.0),
            (BackSwipeEdge::Right, PHONE.0 - 2.0),
        ] {
            for touch_first in [true, false] {
                let case = format!("{name} at {x}, touch cancelled first: {touch_first}");
                let mut stepper = scene(name, PHONE, true, glass(true));
                let open = stepper.state().back_layer();
                assert!(open.is_some(), "{case}");
                let touch = |stepper: &mut Stepper, phase, x, at| {
                    stepper.runtime_mut().touch(1, phase, x, 280.0, at);
                    stepper.step_frames(2).expect("touched");
                };
                touch(&mut stepper, TouchPhase::Started, x, 1.0);
                assert_eq!(stepper.state().back_layer(), open, "{case}: pressed");
                if touch_first {
                    touch(&mut stepper, TouchPhase::Cancelled, x, 1.05);
                    hold_back_from(&mut stepper, edge, 280.0, 0.4);
                } else {
                    hold_back_from(&mut stepper, edge, 280.0, 0.4);
                    touch(&mut stepper, TouchPhase::Cancelled, x, 1.05);
                }
                back(&mut stepper, BackGestureEvent::Cancelled);
                stepper.step_frames(60).expect("cancelled");
                assert_eq!(stepper.state().back_layer(), open, "{case}: cancelled");
            }
        }
    }
}

#[test]
fn a_whole_touch_beside_the_channel_menu_closes_it() {
    let mut stepper = scene("chat-channels", PHONE, true, glass(true));
    let touch = |stepper: &mut Stepper, x, y| {
        let runtime = stepper.runtime_mut();
        runtime.touch(1, TouchPhase::Started, x, y, 1.0);
        runtime.touch(1, TouchPhase::Ended, x, y, 1.05);
        stepper.step_frames(60).expect("touched");
    };
    let [x, y, ..] = keyed(&elements(&stepper), "channel-menu-items").rect;
    touch(&mut stepper, x - 40.0, y + 120.0);
    assert!(stepper.state().lists.open().is_none());
}

/// Green levels at `points` of the last frame.
fn levels<const N: usize>(stepper: &mut Stepper, points: [(f32, f32); N]) -> [f32; N] {
    let frame = stepper.read_rgba_buffer().expect("frame");
    points.map(|(x, y)| {
        let at = (y as usize * frame.width as usize + x as usize) * 4 + 1;
        f32::from(frame.bytes[at])
    })
}

/// Most dialogs fade over their dimmed page, but the SSH ones together with their scrim.
/// The page beside the card tells how open the dialog is; the card must agree.
#[test]
fn a_moving_dialog_blends_with_its_page() {
    let mut wrong = Vec::new();
    for (name, button, together) in [
        ("consent", "consent-affirm", false),
        ("replace-profile", "keep-editing", false),
        ("verify", "cancel-trust", true),
        ("password", "cancel-password", true),
    ] {
        for glassy in [true, false] {
            let mut stepper = scene(name, PHONE, false, glass(glassy));
            let model = &stepper.state().model;
            let dialog = (model.modal.clone(), model.decision_notice.clone());
            let show = |stepper: &mut Stepper, shown: bool| {
                let (modal, notice) = if shown { dialog.clone() } else { (None, None) };
                stepper.update(|s: &mut AppState, tx: &mut Tx| {
                    s.act(|model| {
                        model.modal = modal;
                        model.decision_notice = notice;
                    });
                    tx.animated();
                });
            };
            let settled = elements(&stepper);
            let [x, y, _, h] = settled
                .iter()
                .find(|e| e.key.as_deref().is_some_and(|key| key.ends_with("-panel")))
                .expect("panel")
                .rect;
            // Beside the card, and in the empty margin it keeps while it sinks.
            let points = [(4.0, y + h / 2.0), (x + 6.0, y + h / 2.0)];
            let [dimmed, card] = levels(&mut stepper, points);
            show(&mut stepper, false);
            stepper.step_frames(60).expect("closed");
            let bare = levels(&mut stepper, points);
            let [page, behind] = bare;
            assert!((page - dimmed).abs() > 40.0, "{name}: {page} {dimmed}");
            let check = |stepper: &mut Stepper, wrong: &mut Vec<String>, pose: &str| {
                let [now, blended] = levels(stepper, points);
                let open = (page - now) / (page - dimmed);
                let covered = if glassy {
                    behind * dimmed / page
                } else {
                    dimmed
                };
                let under = if together {
                    behind
                } else {
                    behind + (covered - behind) * open
                };
                let expected = under + (card - under) * open;
                if (blended - expected).abs() > 3.0 {
                    wrong.push(format!(
                        "{name}, glass {glassy}, {pose}, {open:.2} open: {blended}, not {expected:.0}"
                    ));
                }
                open
            };

            show(&mut stepper, true);
            for _ in 0..2 {
                stepper.step_by(0.03).expect("opening");
                let open = check(&mut stepper, &mut wrong, "opening");
                assert!((0.02..0.98).contains(&open), "{name}: opening at {open}");
                let mid = elements(&stepper);
                let ink = keyed(&mid, button).opacity / keyed(&settled, button).opacity;
                if (ink - open).abs() > 0.03 {
                    wrong.push(format!(
                        "{name}, glass {glassy}: {ink:.2} ink, {open:.2} open"
                    ));
                }
            }
            stepper.step_frames(60).expect("open");
            for progress in [0.25, 0.6] {
                hold_back(&mut stepper, progress);
                let open = check(&mut stepper, &mut wrong, "held");
                assert!((open - 1.0 + progress).abs() < 0.03, "{name}: held {open}");
                back(&mut stepper, BackGestureEvent::Cancelled);
                stepper.step_frames(60).expect("given back");
            }
            show(&mut stepper, false);
            for _ in 0..2 {
                stepper.step_by(0.03).expect("closing");
                let open = check(&mut stepper, &mut wrong, "closing");
                assert!((0.02..0.98).contains(&open), "{name}: closing at {open}");
            }
            stepper.step_frames(60).expect("closed again");
            assert_eq!(levels(&mut stepper, points), bare, "{name}: left behind");

            show(&mut stepper, true);
            stepper.step_frames(60).expect("open again");
            hold_back(&mut stepper, 0.4);
            back(&mut stepper, BackGestureEvent::Committed);
            stepper.step_by(0.03).expect("leaving");
            let open = check(&mut stepper, &mut wrong, "leaving a swipe");
            assert!((0.02..0.6).contains(&open), "{name}: leaving at {open}");
            stepper.step_frames(60).expect("left");
            let [left, _] = levels(&mut stepper, points);
            assert_eq!(left, page, "{name}: scrim left behind");
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn only_the_profile_replacement_is_cancelled_by_a_touch_beside_it() {
    for (name, cancels) in [
        ("replace-profile", true),
        ("consent", false),
        ("verify", false),
        ("password", false),
    ] {
        let mut stepper = scene(name, PHONE, true, glass(true));
        let shown = elements(&stepper);
        let panel = (shown.iter())
            .find(|e| e.key.as_deref().is_some_and(|key| key.ends_with("-panel")))
            .expect("panel");
        let [x, y, w, h] = panel.rect;
        let (page, editor) = {
            let model = &stepper.state().model;
            (model.page, model.editor.clone())
        };
        let open = stepper.state().back_layer();
        let touch = |stepper: &mut Stepper, x, y| {
            let runtime = stepper.runtime_mut();
            runtime.touch(1, TouchPhase::Started, x, y, 1.0);
            runtime.touch(1, TouchPhase::Ended, x, y, 1.05);
            stepper.step_frames(60).expect("touched");
        };
        touch(&mut stepper, x + 6.0, y + h / 2.0);
        assert_eq!(stepper.state().back_layer(), open, "{name}: on the card");
        touch(&mut stepper, x + w / 2.0, y - 20.0);
        let model = &stepper.state().model;
        let left = model.modal.is_none() && model.prompt().is_none();
        assert_eq!(left, cancels, "{name}: beside the card");
        assert_eq!((model.page, &model.editor), (page, &editor), "{name}");
    }
}

/// When something takes the place of what a press started on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    BeforeUp,
    BeforeUpAndDrawn,
    AfterUp,
}

type Setup = fn(&mut AppState);
type Arrivals = &'static [Setup];
/// The exact commands, or `None` where only the effect on screen is checked.
type Commands<'a> = Option<&'a [&'a str]>;

/// Record commands instead of answering them.
fn record(stepper: &mut Stepper) {
    stepper.update(|s: &mut AppState, _: &mut Tx| s.backend = Backend::Recorded(Vec::new()));
}

fn recorded(stepper: &Stepper) -> &[String] {
    match &stepper.state().backend {
        Backend::Recorded(log) => log,
        _ => panic!("commands are not recorded"),
    }
}

/// Where a press lands: on the control `key`, or above the card of the profile replacement.
fn target(stepper: &mut Stepper, key: Option<&str>) -> (f32, f32) {
    key.map_or((PHONE.0 / 2.0, 200.0), |key| {
        (stepper.runtime_mut().find(key)).unwrap_or_else(|| panic!("no control {key}"))
    })
}

/// Deliver a contact sample with the host's monotonic input timestamp, independently of when
/// Rune handles its frame or of the clock its gesture recognizer advances on.
fn touch_at(
    stepper: &mut Stepper,
    id: u64,
    phase: TouchPhase,
    (x, y): (f32, f32),
    time: f64,
    arrived: Option<Instant>,
) {
    let _input = input_time::scope(arrived);
    stepper.runtime_mut().touch(id, phase, x, y, time);
}

/// Everything a press could close, answer or leave.
fn presented(s: &AppState) -> (Page, Option<PromptId>, Option<Modal>, bool) {
    let viewing = (s.model.chat.as_ref()).is_some_and(|chat| chat.viewer.is_some());
    (
        s.model.page,
        s.model.prompt_id(),
        s.model.modal.clone(),
        viewing,
    )
}

fn notice(s: &mut AppState) {
    s.act(|model| model.decision_notice = Some("Unconfirmed.".into()));
}

fn clipboard(s: &mut AppState, id: &str) {
    let pending = ClipboardPending {
        request_id: id.into(),
        view_id: "view".into(),
        request: ClipboardRequest {
            operation: ClipboardOperation::Read {
                mimes: vec!["text/plain".into()],
                list: false,
            },
            location: ClipboardLocation::Standard,
            name: String::new(),
            granted: false,
            can_remember: false,
            paste_offer_id: None,
        },
    };
    let generation = s.model.pane.as_ref().expect("pane").generation;
    s.handle(Event::ClipboardRequested(
        generation,
        Some(Arc::new(pending)),
    ));
}

fn role(s: &mut AppState, session: &str, generation: u64) {
    let id = ParticipantId("requester".into());
    let approval = RoleApproval {
        id: RoleRequestId("role".into()),
        decision_generation: generation,
        workspace_id: "workspace".into(),
        role: WorkspaceRole::Coordinator,
        requester: ChannelMentionBinding {
            participant_id: id.clone(),
            launch_id: "requester".into(),
            binding_generation: 1,
        },
        participant: Participant {
            id,
            kind: ParticipantKind::Agent,
            display_name: "Requester".into(),
        },
        prior_holder: None,
        workspace_name: "Workspace".into(),
        expires_at_ms: 2,
    };
    s.act(|model| {
        model.approvals = vec![Approval {
            remote: "cli".into(),
            session_id: session.into(),
            context: String::new(),
            approval: bkpr_foreground_transport::Approval::Role(approval),
            dismissed: false,
        }];
    });
}

/// Each verification asks about a key of its own.
fn verification(s: &mut AppState) {
    setup("verify")(s);
    s.act(|model| {
        if let Some(Modal::Verify { key, form, .. }) = &mut model.modal {
            key.pin_line = format!("ssh-ed25519 {form}");
        }
    });
}

/// The same request again, under a new watch of the same pane.
fn rewatched(s: &mut AppState) {
    s.act(|model| {
        let pane = model.pane.as_mut().expect("pane");
        pane.paused = true;
        model.resume_pane();
    });
    clipboard(s, "old");
}

fn new_workspace(s: &mut AppState) {
    s.act(Model::open_new_workspace);
}

fn named_workspace(s: &mut AppState) {
    new_workspace(s);
    s.workspace_name = TextEdit::new("late");
}

/// Confirming a change to the saved demo remote.
fn saved_replacement(s: &mut AppState) {
    s.model.can_save = true;
    s.model.edit_remote(Some(demo::HOST));
    s.address = TextEdit::new("new.example.org:2222");
    s.username = TextEdit::new("me");
    s.binary = TextEdit::new("");
    s.pin = TextEdit::new("");
    replacement(s);
}

fn password(s: &mut AppState) {
    setup("password")(s);
    s.act(|_| {});
    s.password.text = "synthetic".into();
}

fn image(s: &mut AppState) {
    s.act(|model| {
        model.chat.as_mut().expect("chat").viewer = Some(Viewer {
            key: Key {
                post: "post".into(),
                attachment: "image".into(),
                full: true,
            },
            title: "image".into(),
            fallback: "image".into(),
        });
    });
}

fn replacement(s: &mut AppState) {
    s.act(|model| {
        model.modal = Some(Modal::ReplaceProfile {
            form: Occurrence::fresh(),
        });
    });
}

/// A press is handled at the next frame, so what it was meant for may be gone by then.
#[test]
fn a_press_acts_only_on_exactly_what_it_was_made_on() {
    let replaced: &[(&str, Setup, Option<&str>, Arrivals)] = &[
        // A request is replaced by another kind, another session's, or a new decision on it.
        (
            "pane",
            |s| role(s, "one", 1),
            Some("consent-affirm"),
            &[
                |s| clipboard(s, "new"),
                |s| role(s, "two", 1),
                |s| role(s, "one", 2),
                notice,
            ],
        ),
        (
            "pane",
            |s| role(s, "one", 1),
            Some("consent-deny"),
            &[|s| clipboard(s, "new"), |s| role(s, "one", 2)],
        ),
        (
            "pane",
            |s| clipboard(s, "old"),
            Some("consent-affirm"),
            &[|s| clipboard(s, "new"), rewatched, notice],
        ),
        (
            "pane",
            |s| clipboard(s, "old"),
            Some("consent-deny"),
            &[|s| clipboard(s, "new"), rewatched],
        ),
        ("pane", notice, Some("consent-affirm"), &[notice]),
        // A form is covered by a request, or replaced by its like.
        (
            "manage",
            verification,
            Some("trust"),
            &[notice, verification],
        ),
        (
            "manage",
            verification,
            Some("cancel-trust"),
            &[notice, verification],
        ),
        (
            "manage",
            password,
            Some("connect-password"),
            &[notice, password],
        ),
        (
            "manage",
            password,
            Some("cancel-password"),
            &[notice, password],
        ),
        ("manage", password, Some("install-key"), &[notice, password]),
        (
            "profile",
            replacement,
            Some("replace-profile"),
            &[notice, replacement],
        ),
        (
            "profile",
            replacement,
            Some("keep-editing"),
            &[notice, verification],
        ),
        ("profile", replacement, None, &[notice, verification]),
        // A page's own controls never answer what covers them.
        (
            "pane",
            |_| {},
            Some("back"),
            &[notice, |s| role(s, "one", 1)],
        ),
        ("settings", |_| {}, Some("back"), &[notice]),
        (
            "profile",
            |s| s.model.editor.advanced = false,
            Some("cancel-profile"),
            &[notice],
        ),
        ("chat", |_| {}, Some("back"), &[notice]),
        ("chat", image, Some("close-image"), &[notice]),
        (
            "new-workspace",
            |_| {},
            Some("back"),
            &[notice, new_workspace],
        ),
        (
            "new-workspace",
            |_| {},
            Some("create-workspace"),
            &[notice, new_workspace],
        ),
    ];
    let mut wrong = Vec::new();
    for (name, open, control, arrivals) in replaced {
        for (arrival, arrive) in arrivals.iter().enumerate() {
            for change in [Change::BeforeUp, Change::BeforeUpAndDrawn, Change::AfterUp] {
                let mut stepper = scene(name, PHONE, true, glass(true));
                record(&mut stepper);
                stepper.update(|s: &mut AppState, _: &mut Tx| open(s));
                stepper.step_frames(60).expect("open");
                let point = target(&mut stepper, *control);
                let mut expected = None;
                let mut arrive = |stepper: &mut Stepper| {
                    stepper.update(|s: &mut AppState, _: &mut Tx| {
                        arrive(s);
                        s.backend = Backend::Recorded(Vec::new());
                        expected = Some((presented(s), s.password.text.clone()));
                    });
                };
                touch_at(
                    &mut stepper,
                    1,
                    TouchPhase::Started,
                    point,
                    1.0,
                    Some(Instant::now()),
                );
                stepper.step_frames(2).expect("down");
                if change != Change::AfterUp {
                    arrive(&mut stepper);
                }
                if change == Change::BeforeUpAndDrawn {
                    stepper.step_frames(2).expect("drawn");
                }
                touch_at(
                    &mut stepper,
                    1,
                    TouchPhase::Ended,
                    point,
                    1.05,
                    Some(Instant::now()),
                );
                if change == Change::AfterUp {
                    arrive(&mut stepper);
                }
                stepper.step_frames(60).expect("settled");
                let now = (
                    presented(stepper.state()),
                    stepper.state().password.text.clone(),
                );
                // A new watch reports the pane's size by itself.
                let sent = recorded(&stepper).iter().any(|sent| sent != "viewport");
                if expected.as_ref() != Some(&now) || sent {
                    wrong.push(format!(
                        "{name}, {control:?}, arrival {arrival}, {change:?}: {:?}",
                        recorded(&stepper)
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A saved, unpinned profile.
fn saved_profile() -> SavedProfile {
    let dir = std::env::temp_dir().join(format!("bkpr-rune-press-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("private directory");
    let path = dir.join("hosts.json");
    let profile = HostProfile::new("tower.example.org:22", "me", "", "").expect("profile");
    hosts::apply(&path, hosts::Change::Add(profile)).expect("saved");
    let saved = hosts::load(Some(&path), &[])
        .expect("loaded")
        .remove(0)
        .saved;
    std::fs::remove_dir_all(&dir).expect("removed");
    saved.expect("saved profile")
}

/// The same controls still do exactly their own work on what they show.
#[test]
fn a_fresh_press_sends_exactly_its_own_answer() {
    let stop_pairing = Command::StopPush.summary();
    let cases: &[(&str, Setup, &str, Commands<'_>)] = &[
        (
            "pane",
            |s| role(s, "one", 1),
            "consent-affirm",
            Some(&["decide approval role true"]),
        ),
        (
            "pane",
            |s| role(s, "one", 1),
            "consent-deny",
            Some(&["decide approval role false"]),
        ),
        (
            "pane",
            |s| clipboard(s, "new"),
            "consent-affirm",
            Some(&["answer clipboard request new true"]),
        ),
        (
            "pane",
            |s| clipboard(s, "new"),
            "consent-deny",
            Some(&["answer clipboard request new false"]),
        ),
        ("pane", notice, "consent-affirm", Some(&[])),
        (
            "manage",
            verification,
            "trust",
            Some(&["store trust remote SAVED as PIN"]),
        ),
        ("manage", verification, "cancel-trust", Some(&[])),
        (
            "manage",
            password,
            "connect-password",
            Some(&["connect demo@demo.invalid:2222"]),
        ),
        ("manage", password, "cancel-password", Some(&[])),
        ("manage", password, "install-key", Some(&[])),
        (
            "manage",
            saved_replacement,
            "replace-profile",
            Some(&[
                stop_pairing.as_str(),
                "disconnect demo",
                "stop approvals of SESSION",
                "store replace remote SAVED with new.example.org:2222",
            ]),
        ),
        ("profile", replacement, "keep-editing", Some(&[])),
        ("pane", |_| {}, "back", None),
        ("settings", |_| {}, "back", None),
        (
            "profile",
            |s| s.model.editor.advanced = false,
            "cancel-profile",
            None,
        ),
        ("chat", |_| {}, "back", None),
        ("chat", image, "close-image", None),
        (
            "new-workspace",
            |_| {},
            "create-workspace",
            Some(&["create workspace"]),
        ),
    ];
    let saved = saved_profile();
    let session = crate::fixtures::sessions()[0].session_id.clone();
    enum Input {
        Click,
        Key,
        Touch,
    }
    let presses = cases.iter().map(|case| (case, Input::Click));
    let answers = ["consent-affirm", "consent-deny", "trust", "cancel-trust"];
    let answers = cases.iter().filter(|case| answers.contains(&case.2));
    let inputs = presses.chain(answers.flat_map(|case| [(case, Input::Key), (case, Input::Touch)]));
    for ((name, open, control, commands), input) in inputs {
        let mut stepper = scene(name, PHONE, true, glass(true));
        record(&mut stepper);
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            let host = &mut s.model.remote_mut(demo::HOST).expect("host").host;
            host.saved = Some(saved.clone());
        });
        let before = Instant::now();
        // What it replaces must not hold back the control drawn for the new one.
        for _ in 0..2 {
            stepper.update(|s: &mut AppState, _: &mut Tx| open(s));
            stepper.step_frames(60).expect("open");
        }
        record(&mut stepper);
        let shown = presented(stepper.state());
        let pin = match &shown.2 {
            Some(Modal::Verify { key, .. }) => key.pin_line.clone(),
            _ => String::new(),
        };
        let approves = *control == "trust"
            || (*control == "consent-affirm"
                && stepper.state().model.prompt().is_some_and(|p| !p.notice));
        let unanswered = |stepper: &Stepper| {
            assert_eq!(presented(stepper.state()), shown, "{name}, {control}");
            assert!(recorded(stepper).is_empty(), "{name}, {control}");
        };
        match input {
            Input::Click if approves => {
                for pressed in [Some(before), None] {
                    click_from(&mut stepper, control, pressed);
                    stepper.step_frames(2).expect("click");
                    unanswered(&stepper);
                }
                tap(&mut stepper, control);
            }
            Input::Click => click_from(&mut stepper, control, Some(before)),
            Input::Key => {
                for _ in 0..12 {
                    if focused(&stepper).as_deref() == Some(*control) {
                        break;
                    }
                    press_key(&mut stepper, rune::Key::Tab);
                }
                assert_eq!(focused(&stepper).as_deref(), Some(*control), "{name}");
                press_key(&mut stepper, rune::Key::Enter);
            }
            Input::Touch => {
                let touch = |stepper: &mut Stepper, id: u64, arrived| {
                    let point = target(stepper, Some(control));
                    let time = id as f64;
                    touch_at(stepper, id, TouchPhase::Started, point, time, arrived);
                    touch_at(
                        stepper,
                        id,
                        TouchPhase::Ended,
                        point,
                        time + 0.05,
                        Some(Instant::now()),
                    );
                    stepper.step_frames(2).expect("touch");
                };
                if approves {
                    // Android may dispatch an earlier down only once the decision is showing.
                    // An up after presentation cannot authorize that contact.
                    for (id, arrived) in [(1, Some(before)), (2, None)] {
                        touch(&mut stepper, id, arrived);
                        unanswered(&stepper);
                    }
                    touch(&mut stepper, 3, Some(Instant::now()));
                } else {
                    // Deny, Cancel and notice dismissal can act on an early tap.
                    touch(&mut stepper, 1, Some(before));
                }
            }
        }
        stepper.step_frames(60).expect("settled");
        if let Some(commands) = commands {
            let commands: Vec<String> = commands
                .iter()
                .map(|command| {
                    command
                        .replace("SAVED", saved.id())
                        .replace("SESSION", &session)
                        .replace("PIN", &pin)
                })
                .collect();
            assert_eq!(recorded(&stepper), commands, "{name}, {control}");
        }
        // Creating keeps the page up, busy, until the answer arrives; a sent answer stays too.
        let busy = stepper.state().model.creating() || stepper.state().model.answering_prompt();
        assert_eq!(
            presented(stepper.state()) != shown,
            !busy,
            "{name}, {control}"
        );
    }
}

#[test]
fn a_consent_request_over_the_channel_menu_isolates_it() {
    let mut stepper = scene("chat-channels", PHONE, true, glass(true));
    let click = rune::a11y::Action::Click;
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.decision_notice = Some("Coordinator decision unconfirmed.".into());
    });
    stepper.step_frames(60).expect("request");
    let tree = stepper.runtime().accessibility_json().to_string();
    assert!(!tree.contains("Close channels"));
    let runtime = stepper.runtime_mut();
    assert!(!runtime.accessibility_action("back", click, None));
    // On the button, then beside both the menu and the dialog.
    tap(&mut stepper, "back");
    stepper.step_frames(2).expect("tapped");
    let runtime = stepper.runtime_mut();
    runtime.pointer_down(8.0, 120.0);
    runtime.pointer_up(8.0, 120.0);
    stepper.step_frames(60).expect("tapped beside");
    assert!(stepper.state().model.prompt().is_some());
    assert!(stepper.state().lists.open().is_some());

    stepper.update(|s: &mut AppState, _: &mut Tx| s.act(|model| model.answer_prompt(false)));
    stepper.step_frames(60).expect("answered");
    assert!(stepper.state().lists.open().is_some());
    let runtime = stepper.runtime_mut();
    assert!(runtime.accessibility_action("back", click, None));
    stepper.step_frames(60).expect("closed");
    assert!(stepper.state().lists.open().is_none());
}

#[test]
fn plated_controls_still_take_taps() {
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    stepper.update(|s: &mut AppState, _: &mut Tx| read_back(s));
    stepper.step_frames(30).expect("jump shows");
    // The jump circle floats above the footer it belongs to, outside its box.
    tap_jump(&mut stepper);
    stepper.step_frames(30).expect("jumped");
    assert!(
        stepper
            .state()
            .model
            .chat
            .as_ref()
            .is_some_and(|chat| chat.position.follows),
        "jump circle missed the tap"
    );
    stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(Some(Side::Channels)));
    stepper.step_frames(60).expect("menu");
    let item = elements(&stepper)
        .into_iter()
        .filter_map(|element| element.key)
        .find(|key| key.starts_with("menu-"))
        .expect("menu item");
    tap(&mut stepper, &item);
    stepper.step_frames(30).expect("chosen");
    assert!(
        stepper.state().lists.open().is_none(),
        "menu item missed the tap"
    );
    tap(&mut stepper, "back");
    stepper.step_frames(60).expect("back");
    assert_eq!(stepper.state().model.page, crate::model::Page::Workspaces);
}

#[test]
fn a_back_gesture_recedes_the_page_over_its_parent() {
    let mut stepper = scene("pane", PHONE, true, glass(true));
    let progress = |progress| BackGestureEvent::Progressed {
        progress,
        touch_y: 400.0,
        edge: BackSwipeEdge::Left,
    };
    let start = BackGestureEvent::Started {
        touch_y: 400.0,
        edge: BackSwipeEdge::Left,
    };
    assert!(stepper.runtime_mut().back_gesture(start));
    assert!(stepper.runtime_mut().back_gesture(progress(0.5)));
    stepper.step_frames(2).expect("held");
    let held = elements(&stepper);
    assert!((keyed(&held, "page-Pane").scale - 0.931).abs() < 0.001);
    assert!(keyed(&held, "page-Workspaces").inert);
    assert!(
        stepper
            .runtime_mut()
            .back_gesture(BackGestureEvent::Cancelled)
    );
    stepper.step_frames(60).expect("cancelled");
    let settled = elements(&stepper);
    assert_eq!(keyed(&settled, "page-Pane").scale, 1.0);
    assert!(
        !settled
            .iter()
            .any(|element| element.key.as_deref() == Some("page-Workspaces"))
    );
    assert!(
        stepper
            .runtime_mut()
            .back_gesture(BackGestureEvent::Committed)
    );
    assert_eq!(stepper.state().model.page, crate::model::Page::Workspaces);
}

fn plain_key(key: rune::Key) -> rune::KeyEvent {
    rune::KeyEvent {
        key,
        mods: rune::Mods::default(),
    }
}

/// Press `key` as if it had `arrived` then; `None` as from a host that does not say.
fn key_from(stepper: &mut Stepper, key: rune::Key, arrived: Option<Instant>) {
    let _input = input_time::scope(arrived);
    let runtime = stepper.runtime_mut();
    runtime.key(plain_key(key.clone()));
    runtime.key_up(plain_key(key));
}

/// Only the first frame that shows what a dialog or form asks lets keys press in it, and only
/// later ones.
#[test]
fn a_dialog_takes_presses_only_from_after_it_was_first_shown() {
    let cases: [(&str, Setup); 6] = [
        ("pane", |s| role(s, "one", 1)),
        ("pane", notice),
        ("manage", verification),
        ("manage", password),
        ("profile", replacement),
        ("workspaces", new_workspace),
    ];
    let (enter, space) = (rune::Key::Enter, rune::Key::Text(" ".into()));
    for (case, (name, open)) in cases.into_iter().enumerate() {
        let mut stepper = scene(name, PHONE, true, glass(true));
        let allowed = |stepper: &Stepper, key: &rune::Key, arrived| {
            !(stepper.state()).precedes_decision(&plain_key(key.clone()), false, arrived)
        };
        let before = Instant::now();
        assert!(allowed(&stepper, &enter, Some(before)), "{case}: no dialog");
        stepper.update(|s: &mut AppState, tx: &mut Tx| {
            open(s);
            tx.animated();
        });
        let undrawn = Instant::now();
        assert!(!allowed(&stepper, &enter, Some(undrawn)), "{case}");
        // What an earlier screen drew, or a frame that is not on screen, shows nothing of it.
        stepper.state().drew(stepper.runtime());
        assert!(!allowed(&stepper, &enter, Some(Instant::now())), "{case}");
        stepper.step_frames(3).expect("fading in");
        let fading = Instant::now();
        assert!(!allowed(&stepper, &enter, Some(fading)), "{case}: faint");
        stepper.step_frames(60).expect("shown");
        let shown = Instant::now();
        stepper.step_frames(60).expect("drawn again");
        for key in [&enter, &space] {
            for early in [Some(before), Some(undrawn), Some(fading), None] {
                assert!(!allowed(&stepper, key, early), "{case}");
            }
            assert!(allowed(&stepper, key, Some(shown)), "{case}: renewed");
        }
        // Moving about and system Back are free at any time, as is a space typed into a field.
        for key in [rune::Key::Tab, rune::Key::PageDown, rune::Key::Escape] {
            assert!(allowed(&stepper, &key, Some(before)), "{case}: {key:?}");
        }
        assert!(!(stepper.state()).precedes_decision(&plain_key(space.clone()), true, None));
    }
}

/// How much of what the dialog on top asks is inside its viewport, in points.
fn decision_seen(stepper: &Stepper) -> f32 {
    let elements = elements(stepper);
    let mut decisions = (elements.iter())
        .filter(|e| !e.exiting && (e.key.as_ref()).is_some_and(|key| key.ends_with("-decision")));
    decisions.next().expect("a decision").visible[3]
}

/// A window too short for what a dialog asks still scrolls and moves focus. Its agreeing control
/// has focus and is in view here, but takes no key until the question was, too.
#[test]
fn a_short_window_takes_presses_once_its_question_scrolled_into_view() {
    let open = || {
        let mut stepper = scene("manage", (PHONE.0, 110.0), true, glass(true));
        record(&mut stepper);
        stepper.update(|s: &mut AppState, _: &mut Tx| verification(s));
        stepper.step_frames(60).expect("shown");
        tab_to(&mut stepper, "trust");
        stepper.step_frames(60).expect("scrolled to focus");
        assert_eq!(decision_seen(&stepper), 0.0, "not a short window");
        stepper
    };
    let verifying =
        |stepper: &Stepper| matches!(stepper.state().model.modal, Some(Modal::Verify { .. }));

    let mut stepper = open();
    press_key(&mut stepper, rune::Key::Enter);
    assert!(verifying(&stepper), "unseen");
    press_key(&mut stepper, rune::Key::Home);
    stepper.step_frames(60).expect("at the top");
    let unseen = Instant::now();
    for _ in 0..40 {
        if decision_seen(&stepper) >= 13.0 {
            break;
        }
        let runtime = stepper.runtime_mut();
        runtime.wheel(PHONE.0 / 2.0, 55.0, -8.0);
        stepper.step_frames(60).expect("scrolled");
    }
    assert!(decision_seen(&stepper) >= 13.0, "never scrolled into view");
    assert_eq!(focused(&stepper).as_deref(), Some("trust"));
    key_from(&mut stepper, rune::Key::Enter, Some(unseen));
    stepper.step_frames(2).expect("early");
    assert!(verifying(&stepper), "pressed before it was seen");
    press_key(&mut stepper, rune::Key::Enter);
    assert!(!verifying(&stepper), "pressed after");

    // Assistive technology reads the dialog without scrolling it.
    let mut stepper = open();
    let click = rune::a11y::Action::Click;
    let runtime = stepper.runtime_mut();
    assert!(runtime.accessibility_action("trust", click, None));
    stepper.step_frames(2).expect("clicked");
    assert!(!verifying(&stepper));
}

/// The paper over a system bar hides what a form asks as well as the end of its viewport does.
#[test]
fn a_question_under_a_system_bar_is_not_shown() {
    let mut stepper = scene("new-workspace", SHORT, true, glass(true));
    (stepper.runtime_mut()).set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
    stepper.step_frames(60).expect("settled");
    let clear = [STATUS_BAR + REACH, SHORT.1 - NAVIGATION_BAR - REACH];
    let end = scroll_max(&stepper, "new-workspace-form");
    let (mut shown, mut covered) = (0, 0);
    for step in 0..=40 {
        let y = (end * f64::from(step) / 40.0) as f32;
        stepper.update(move |_: &mut AppState, tx: &mut Tx| {
            tx.scroll_to_instant("new-workspace-form", 0.0, y);
        });
        stepper.step_frames(30).expect("scrolled");
        let elements = elements(&stepper);
        let question = (elements.iter())
            .find(|e| (e.key.as_deref()).is_some_and(|key| key.ends_with("-decision")))
            .expect("a question");
        let [_, y, _, tall] = question.visible;
        let readable = (y + tall).min(clear[1]) - y.max(clear[0]);
        let is_shown = modals::decision_shown(stepper.state(), stepper.runtime());
        assert_eq!(is_shown, readable >= 13.0, "at {y}, {tall} tall");
        shown += usize::from(is_shown);
        covered += usize::from(!is_shown && tall >= 13.0);
    }
    assert!(shown > 0 && covered > 0, "{shown} shown, {covered} covered");
}

/// A dialog keeps clear of the system bars, whatever scrolls under them on the page below it or on
/// one that is leaving.
#[test]
fn the_bars_of_other_pages_hide_no_question() {
    let mut stepper = framed_scene("home", true);
    record(&mut stepper);
    stepper.update(|s: &mut AppState, tx: &mut Tx| {
        // Opens Manage with the dialog over it, so Home leaves.
        verification(s);
        tx.animated();
    });
    let clear = |stepper: &Stepper| {
        let elements = elements(stepper);
        let question = (elements.iter())
            .find(|e| (e.key.as_deref()).is_some_and(|key| key.ends_with("-decision")))
            .expect("a question");
        modals::clear_of_bars(&elements, question)
    };
    let fades = |stepper: &Stepper, leaving: bool| {
        (elements(stepper).iter())
            .filter(|e| e.key.as_deref() == Some(BAR_FADES[0]) && e.exiting == leaving)
            .count()
    };
    stepper.step_frames(2).expect("leaving");
    assert_eq!((fades(&stepper, true), fades(&stepper, false)), (1, 1));
    assert_eq!(clear(&stepper), [f32::MIN, f32::MAX]);
    stepper.step_frames(60).expect("shown");
    assert_eq!((fades(&stepper, true), fades(&stepper, false)), (0, 1));
    assert_eq!(clear(&stepper), [f32::MIN, f32::MAX]);
    assert!(modals::decision_shown(stepper.state(), stepper.runtime()));
}

#[test]
fn a_form_still_fading_in_takes_typing_but_not_return() {
    let mut stepper = scene("workspaces", PHONE, true, glass(true));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, tx: &mut Tx| {
        new_workspace(s);
        tx.focus("workspace-name", true);
        tx.animated();
    });
    stepper.step_frames(2).expect("fading in");
    assert_eq!(focused(&stepper).as_deref(), Some("workspace-name"));
    for key in ["a", " ", "b"].map(|text| rune::Key::Text(text.into())) {
        key_from(&mut stepper, key, Some(Instant::now()));
    }
    key_from(&mut stepper, rune::Key::Enter, Some(Instant::now()));
    stepper.step_frames(60).expect("shown");
    assert_eq!(stepper.state().workspace_name.text, "a b");
    let creates = |stepper: &Stepper| {
        let sent = recorded(stepper);
        sent.iter().any(|sent| sent == "create workspace")
    };
    assert!(!creates(&stepper));
    press_key(&mut stepper, rune::Key::Enter);
    assert!(creates(&stepper));
}

/// Covered and uncovered, or away and back, a dialog is as new to its keys.
#[test]
fn a_dialog_that_was_covered_or_hidden_takes_no_earlier_key() {
    let cases: [(&str, Setup, Setup, Setup); 2] = [
        (
            "pane",
            |s| role(s, "one", 1),
            notice,
            |s| {
                s.act(|model| model.decision_notice = None);
            },
        ),
        (
            "profile",
            replacement,
            |s| s.act(|model| model.set_foreground(false)),
            |s| s.act(|model| model.set_foreground(true)),
        ),
    ];
    for (name, open, leave, back) in cases {
        let mut stepper = scene(name, PHONE, true, glass(true));
        let allowed = |stepper: &Stepper, arrived| {
            !(stepper.state()).precedes_decision(&plain_key(rune::Key::Enter), false, Some(arrived))
        };
        stepper.update(|s: &mut AppState, _: &mut Tx| open(s));
        stepper.step_frames(60).expect("shown");
        let earlier = Instant::now();
        assert!(allowed(&stepper, earlier), "{name}");
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            leave(s);
            back(s);
        });
        assert!(!allowed(&stepper, Instant::now()), "{name}: undrawn");
        stepper.step_frames(2).expect("drawn anew");
        assert!(!allowed(&stepper, earlier), "{name}");
        assert!(allowed(&stepper, Instant::now()), "{name}");
    }
}

/// Keys pressed before a dialog was drawn go to its focus all the same.
#[test]
fn keys_never_answer_a_dialog_that_was_not_shown_yet() {
    let cases: &[(&str, Setup, Setup)] = &[
        ("pane", |_| {}, |s| clipboard(s, "new")),
        ("pane", |s| clipboard(s, "old"), rewatched),
        ("pane", |s| role(s, "one", 1), |s| role(s, "one", 2)),
        ("manage", |_| {}, verification),
        ("manage", verification, verification),
        ("workspaces", |_| {}, named_workspace),
        ("new-workspace", |_| {}, named_workspace),
    ];
    let mut wrong = Vec::new();
    for (case, (name, open, arrive)) in cases.iter().enumerate() {
        for tabs in 0..4 {
            for press in [rune::Key::Enter, rune::Key::Text(" ".into())] {
                // Pressed before the dialog came, before it was drawn, or at an unknown time; and
                // handled in the frame that first has it, or later.
                for (when, late) in [(0, false), (1, false), (2, false), (0, true), (2, true)] {
                    let mut stepper = scene(name, PHONE, true, glass(true));
                    record(&mut stepper);
                    stepper.update(|s: &mut AppState, _: &mut Tx| open(s));
                    stepper.step_frames(60).expect("open");
                    let before = Instant::now();
                    let mut expected = None;
                    stepper.update(|s: &mut AppState, _: &mut Tx| {
                        arrive(s);
                        s.backend = Backend::Recorded(Vec::new());
                        expected = Some(presented(s));
                    });
                    let arrived = [Some(before), Some(Instant::now()), None][when];
                    if late {
                        stepper.step_frames(60).expect("drawn");
                    }
                    for _ in 0..tabs {
                        key_from(&mut stepper, rune::Key::Tab, arrived);
                    }
                    key_from(&mut stepper, press.clone(), arrived);
                    stepper.step_frames(60).expect("settled");
                    let sent = recorded(&stepper).iter().any(|sent| sent != "viewport");
                    if expected != Some(presented(stepper.state())) || sent {
                        wrong.push(format!(
                            "case {case}, {tabs} tabs, {press:?}, {when}, {late}: {:?}",
                            recorded(&stepper)
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Rune holds keys back behind a paste it still waits for. With focus unmoved they come through
/// late, and still count from when they arrived.
#[test]
fn a_key_held_back_by_a_paste_answers_only_a_dialog_it_came_after() {
    for came_after in [false, true] {
        let mut stepper = scene("pane", PHONE, true, glass(true));
        record(&mut stepper);
        let before = Instant::now();
        stepper.update(|s: &mut AppState, _: &mut Tx| role(s, "one", 1));
        stepper.step_frames(60).expect("shown");
        tab_to(&mut stepper, "consent-deny");
        let arrived = if came_after { Instant::now() } else { before };
        let expected = presented(stepper.state());
        let runtime = stepper.runtime_mut();
        runtime.core_mut().queue_paste_request(None);
        assert_eq!(runtime.take_paste_requests().len(), 1); // Unanswered.
        key_from(&mut stepper, rune::Key::Enter, Some(arrived));
        stepper.step_frames(2).expect("held back");
        assert!(expected == presented(stepper.state()), "not held back");
        assert!(recorded(&stepper).iter().all(|sent| sent == "viewport"));
        assert_eq!(focused(&stepper).as_deref(), Some("consent-deny"));
        stepper.step_frames(120).expect("released");
        let answers = recorded(&stepper)
            .iter()
            .filter(|sent| *sent != "viewport")
            .cloned();
        let expected: &[&str] = if came_after {
            &["decide approval role false"]
        } else {
            &[]
        };
        assert_eq!(answers.collect::<Vec<_>>(), expected);
    }
}

fn tab_to(stepper: &mut Stepper, key: &str) {
    for _ in 0..8 {
        if focused(stepper).as_deref() == Some(key) {
            return;
        }
        press_key(stepper, rune::Key::Tab);
        stepper.step_frames(2).expect("focus");
    }
    panic!("never reached {key}");
}

/// Press the soft keyboard's Done `times` in the focused field, as Android's host does.
fn done(stepper: &mut Stepper, arrived: Instant, times: usize) {
    let core = stepper.runtime_mut().core_mut();
    let target = core.keyboard_target().expect("a field with a keyboard");
    let _input = input_time::scope(Some(arrived));
    for _ in 0..times {
        let key = KeyboardEdit::Key(plain_key(rune::Key::Enter));
        core.queue_keyboard_edit(target.clone(), key);
    }
}

#[test]
fn done_on_the_keyboard_moves_on_or_submits_as_its_field_says() {
    let mut stepper = scene("manage", PHONE, true, glass(true));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| password(s));
    stepper.step_frames(60).expect("dialog");
    tap(&mut stepper, "password");
    stepper.step_frames(2).expect("focus");
    record(&mut stepper);
    done(&mut stepper, Instant::now(), 2);
    stepper.step_frames(60).expect("moved on");
    assert_eq!(focused(&stepper).as_deref(), Some("connect-password"));
    assert_eq!(recorded(&stepper), [] as [String; 0]);
    press_key(&mut stepper, rune::Key::Enter);
    stepper.step_frames(2).expect("connected");
    assert_eq!(recorded(&stepper), ["connect demo@demo.invalid:2222"]);
}

#[test]
fn done_creates_the_workspace_of_the_form_it_was_pressed_in() {
    for fresh in [false, true] {
        let mut stepper = scene("workspaces", PHONE, true, glass(true));
        record(&mut stepper);
        let before = Instant::now();
        stepper.update(|s: &mut AppState, _: &mut Tx| named_workspace(s));
        stepper.step_frames(60).expect("form");
        tap(&mut stepper, "workspace-name");
        stepper.step_frames(2).expect("focus");
        record(&mut stepper);
        let arrived = if fresh { Instant::now() } else { before };
        done(&mut stepper, arrived, 1);
        stepper.step_frames(2).expect("submitted");
        let expected: &[&str] = if fresh { &["create workspace"] } else { &[] };
        assert_eq!(recorded(&stepper), expected);
    }
}

/// The end of a gesture whose target was replaced moves nothing: the replacement stays where the
/// backend put it.
#[test]
fn a_gesture_that_lost_its_target_leaves_the_replacement_at_rest() {
    for end in [BackGestureEvent::Committed, BackGestureEvent::Cancelled] {
        let mut stepper = scene("pane", PHONE, true, glass(true));
        stepper.update(|s: &mut AppState, _: &mut Tx| role(s, "one", 1));
        stepper.step_frames(60).expect("shown");
        hold_back(&mut stepper, 0.5);
        stepper.update(|s: &mut AppState, _: &mut Tx| role(s, "one", 2));
        let replacement = stepper.state().model.prompt_id();
        back(&mut stepper, end);
        stepper.step_frames(1).expect("released");
        assert_eq!(stepper.state().model.prompt_id(), replacement);
        let elements = elements(&stepper);
        let card = keyed(
            &elements,
            &format!("consent-{:?}-panel", replacement.unwrap()),
        );
        assert_eq!((card.opacity, card.scale), (1.0, 1.0), "{end:?}");
    }
}

fn press_key(stepper: &mut Stepper, key: rune::Key) {
    key_from(stepper, key, Some(Instant::now()));
    stepper.step_frames(2).expect("key");
}

#[test]
fn return_walks_through_the_host_form() {
    let mut stepper = stepper(PHONE, true);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.open_manage();
        s.model.can_save = true;
        s.model.edit_remote(None);
        s.flush();
    });
    stepper.step_frames(60).expect("form");
    tap(&mut stepper, "address");
    stepper.step_frames(2).expect("focus");
    press_key(&mut stepper, rune::Key::Text("host".into()));
    press_key(&mut stepper, rune::Key::Enter);
    press_key(&mut stepper, rune::Key::Text("me".into()));
    press_key(&mut stepper, rune::Key::Enter);
    let state = stepper.state();
    assert_eq!(
        (&*state.address.text, &*state.username.text),
        ("host", "me")
    );
    // The closed options take focus next, and Return opens them.
    assert!(!state.model.editor.advanced);
    press_key(&mut stepper, rune::Key::Enter);
    assert!(stepper.state().model.editor.advanced);
}

#[test]
fn a_consent_dialog_takes_focus_and_keys_from_the_page() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    tap(&mut stepper, "draft");
    stepper.step_frames(2).expect("focus");
    press_key(&mut stepper, rune::Key::Text("x".into()));
    assert_eq!(stepper.state().composer.text, "x");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.decision_notice = Some("Coordinator decision unconfirmed.".into());
    });
    stepper.step_frames(30).expect("dialog");
    press_key(&mut stepper, rune::Key::Text("x".into()));
    assert_eq!(stepper.state().composer.text, "x");
    assert!(stepper.state().model.prompt().is_some());
}

/// Backdrop-blur batches Rune plans for the settled frame.
fn blur_batches(stepper: &Stepper) -> usize {
    use rune_render_fx::RendererFxAccessExt as _;
    stepper
        .renderer()
        .backdrop_blur_fx()
        .map_or(0, |blur| blur.batch_count())
}

#[test]
fn neighbouring_glass_blurs_in_one_batch() {
    // At a light blur no surface samples another's, so every glass surface on screen shares one
    // backdrop copy and pyramid (each face's rim, shadow and glyphs used to split them).
    let light = GlassPreference {
        blur: 1.0,
        ..glass(true)
    };
    let mut chat = scene("chat-attachments", PHONE, true, light);
    assert_eq!(blur_batches(&chat), 1, "idle chat");
    chat.update(|s: &mut AppState, _: &mut Tx| read_back(s));
    chat.step_frames(60).expect("jump");
    assert_eq!(blur_batches(&chat), 1, "chat with the jump circle");
    // The terminal paints after the composer, so the pane's two surfaces batch at any blur.
    let pane = scene("pane", PHONE, true, glass(true));
    assert_eq!(blur_batches(&pane), 1, "pane");
}

#[test]
fn a_long_draft_scrolls_to_its_caret_beside_a_thumb() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    tap(&mut stepper, "draft");
    press_key(&mut stepper, rune::Key::Text("words ".repeat(200)));
    stepper.step_frames(30).expect("settle");
    let rect = |key: &str| {
        let found = elements(&stepper);
        let element = found.iter().find(|e| e.key.as_deref() == Some(key));
        element.unwrap_or_else(|| panic!("no {key}")).rect
    };
    let (text, thumb) = (rect("composer-text"), rect("composer-thumb"));
    assert!(offset(&stepper, "composer-text") > 100.0);
    assert!(thumb[1] + thumb[3] > text[1] + 0.8 * text[3]);
    assert!(thumb[0] >= text[0] + text[2] && thumb[3] < text[3] / 2.0);
}

fn back(stepper: &mut Stepper, event: BackGestureEvent) {
    assert!(stepper.runtime_mut().back_gesture(event));
}

/// Holds the open layer at `progress` of a Back gesture and returns what is painted.
fn hold_back(stepper: &mut Stepper, progress: f32) -> Vec<ElementInfo> {
    hold_back_from(stepper, BackSwipeEdge::Right, 400.0, progress)
}

/// [`hold_back`] for a swipe from `edge` at height `touch_y`.
fn hold_back_from(
    stepper: &mut Stepper,
    edge: BackSwipeEdge,
    touch_y: f32,
    progress: f32,
) -> Vec<ElementInfo> {
    back(stepper, BackGestureEvent::Started { touch_y, edge });
    back(
        stepper,
        BackGestureEvent::Progressed {
            progress,
            touch_y,
            edge,
        },
    );
    stepper.step_frames(2).expect("held");
    elements(stepper)
}

fn focused(stepper: &Stepper) -> Option<String> {
    let mut focused = elements(stepper).into_iter().filter(|e| e.focused);
    focused.next().and_then(|element| element.key)
}

fn painted(stepper: &Stepper, key: &str) -> bool {
    elements(stepper)
        .iter()
        .any(|element| element.key.as_deref() == Some(key))
}

#[test]
fn quota_details_follow_back_between_their_tile_and_their_place() {
    let mut stepper = scene("usage-details", PHONE, false, glass(false));
    stepper.step_frames(60).expect("open");
    let open = elements(&stepper);
    let tile = keyed(&open, "usage-tile-0").rect;
    let full = keyed(&open, "usage-details").rect;
    let content = keyed(&open, "usage-content").rect;
    assert!(full[3] > tile[3] && (full[3] - content[3]).abs() < 0.5);

    let held = hold_back(&mut stepper, 0.5);
    let card = keyed(&held, "usage-details").rect;
    for side in 0..4 {
        let halfway = (tile[side] + full[side]) / 2.0;
        assert!(
            (card[side] - halfway).abs() < 1.0,
            "{card:?} at side {side}"
        );
    }
    // The details keep their size inside the shrinking card.
    let shrunk = keyed(&held, "usage-content").rect;
    assert!((shrunk[2] - content[2]).abs() < 0.5 && (shrunk[3] - content[3]).abs() < 0.5);

    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(60).expect("cancelled");
    let settled = keyed(&elements(&stepper), "usage-details").rect;
    for side in 0..4 {
        assert!((settled[side] - full[side]).abs() < 0.5, "{settled:?}");
    }

    hold_back(&mut stepper, 0.5);
    back(&mut stepper, BackGestureEvent::Committed);
    stepper.step_frames(6).expect("closing");
    let closing = keyed(&elements(&stepper), "usage-details").rect;
    assert!(closing[3] < card[3], "{closing:?} restarted from its place");
    stepper.step_frames(60).expect("closed");
    assert!(!painted(&stepper, "usage-details"));
    assert_eq!(stepper.state().model.page, crate::model::Page::Workspaces);
}

#[test]
fn what_lies_under_the_channel_menu_takes_no_input() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    stepper.update(|s: &mut AppState, _: &mut Tx| s.type_draft("hello"));
    stepper.step_frames(10).expect("typed");
    stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(Some(Side::Channels)));
    stepper.step_frames(60).expect("open");
    let untouched = |stepper: &Stepper| {
        let state = stepper.state();
        let chat = state.model.chat.as_ref().expect("chat");
        assert_eq!(state.composer.text, "hello");
        assert_eq!(chat.post_status(), None);
    };
    hold_back(&mut stepper, 0.5);
    let mut reached = std::collections::BTreeSet::new();
    for _ in 0..12 {
        press_key(&mut stepper, rune::Key::Text("x".into()));
        reached.insert(focused(&stepper).expect("focus in the menu"));
        press_key(&mut stepper, rune::Key::Tab);
    }
    assert!(reached.remove("back"), "{reached:?}");
    assert!(
        !reached.is_empty()
            && reached
                .iter()
                .all(|key| key.starts_with("menu-") || key == "page-channels"),
        "{reached:?}"
    );
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(60).expect("cancelled");
    assert!(stepper.state().lists.open().is_some());
    untouched(&stepper);

    // No way to close it sends the draft, or starts writing there: that would open the keyboard.
    let close: [fn(&mut Stepper); 5] = [
        |stepper| {
            for _ in 0..12 {
                if focused(stepper).as_deref() == Some("back") {
                    break;
                }
                press_key(stepper, rune::Key::Tab);
            }
            assert_eq!(focused(stepper).as_deref(), Some("back"));
            press_key(stepper, rune::Key::Enter);
        },
        |stepper| press_key(stepper, rune::Key::Escape),
        |stepper| {
            let click = rune::a11y::Action::Click;
            let runtime = stepper.runtime_mut();
            assert!(runtime.accessibility_action("back", click, None));
        },
        |stepper| back(stepper, BackGestureEvent::Committed),
        |stepper| tap(stepper, "back"),
    ];
    for (way, close) in close.into_iter().enumerate() {
        close(&mut stepper);
        stepper.step_frames(60).expect("closed");
        assert!(stepper.state().lists.open().is_none(), "way {way}");
        untouched(&stepper);
        assert_ne!(focused(&stepper).as_deref(), Some("draft"), "way {way}");
        stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(Some(Side::Channels)));
        stepper.step_frames(60).expect("open again");
        assert_ne!(focused(&stepper).as_deref(), Some("draft"), "way {way}");
    }

    // A tap beside the menu closes it and does nothing else.
    tap(&mut stepper, "post");
    stepper.step_frames(60).expect("tapped beside");
    assert!(stepper.state().lists.open().is_none());
    untouched(&stepper);
    assert_ne!(focused(&stepper).as_deref(), Some("draft"));
}

#[test]
fn what_shows_beside_a_carried_new_workspace_page_takes_no_input() {
    let mut stepper = scene("new-workspace", PHONE, true, glass(true));
    let held = hold_back(&mut stepper, 0.9);
    let page = modal_key(&stepper);
    // At nine tenths of its size, moved right: more than 20 points are uncovered on the left.
    assert!(keyed(&held, &page).scale < 0.91);
    // Down the whole revealed strip, over whatever the session's page has there.
    for y in (20..840).step_by(20) {
        let runtime = stepper.runtime_mut();
        runtime.pointer_down(8.0, y as f32);
        runtime.pointer_up(8.0, y as f32);
    }
    stepper.step_frames(2).expect("pressed");
    let state = stepper.state();
    assert_eq!(state.model.page, crate::model::Page::Workspaces);
    assert!(matches!(
        state.model.modal,
        Some(Modal::NewWorkspace { error: None, .. })
    ));
    assert_eq!(state.workspace_name.text, "release");
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(60).expect("cancelled");
    let settled = elements(&stepper);
    assert_eq!(keyed(&settled, &page).scale, 1.0);
}

#[test]
fn a_committed_gesture_takes_only_the_rest_of_the_navigation_curve() {
    let whole = theme::CURVE;
    let mut last = theme::NAVIGATION_SECONDS;
    for held in [0.05_f32, 0.3, 0.7, 0.95] {
        let rune::Curve::Tween { duration, easing } = motion::finish(held) else {
            panic!("not a tween");
        };
        assert!(duration < last, "{held} takes {duration}");
        last = duration;
        let start = 1.0 - duration / theme::NAVIGATION_SECONDS;
        for step in 0..=10 {
            let step = step as f32 / 10.0;
            let expected = whole.eval(start + step * (1.0 - start));
            let travelled = held + (1.0 - held) * easing.eval(step);
            assert!(
                (travelled - expected).abs() < 0.005,
                "{held} at {step}: {travelled}, not {expected}"
            );
        }
    }
}

/// Every surface Back carries: its scene, its layer, the element that moves and what that shows
/// of the travel.
type Carried = (
    &'static str,
    BackLayer,
    &'static str,
    fn(&ElementInfo) -> f32,
);

const CARRIED: [Carried; 6] = [
    ("pane", BackLayer::Page, "page-Pane", |e| e.scale),
    ("new-workspace", BackLayer::NewWorkspace, "", |e| e.scale),
    ("verify", BackLayer::Modal, "", |e| e.opacity),
    ("consent", BackLayer::Consent, "", |e| e.opacity),
    ("usage-details", BackLayer::Usage, "usage-details", |e| {
        e.rect[3]
    }),
    (
        "chat-channels",
        BackLayer::ChatList,
        "menu-channel-team",
        |e| -e.rect[0],
    ),
];

/// The key of the carried element, which a request or form names itself.
fn carried_key(stepper: &Stepper, layer: BackLayer, key: &str) -> String {
    match layer {
        BackLayer::Consent => {
            modals::consent_key(&stepper.state().model.prompt_id().expect("request"))
        }
        BackLayer::Modal | BackLayer::NewWorkspace => modal_key(stepper),
        _ => key.to_owned(),
    }
}

/// What `shows` reads off the element `key`, leaving or not, unless it is gone.
fn pose(stepper: &Stepper, key: &str, shows: fn(&ElementInfo) -> f32) -> Option<f32> {
    let elements = elements(stepper);
    let found = elements.iter().find(|e| e.key.as_deref() == Some(key));
    found.map(shows)
}

fn pose_rect(stepper: &Stepper, key: &str) -> [f32; 4] {
    keyed(&elements(stepper), key).rect
}

fn progressed(progress: f32) -> BackGestureEvent {
    BackGestureEvent::Progressed {
        progress,
        touch_y: 400.0,
        edge: BackSwipeEdge::Right,
    }
}

/// Every pose from the first frame after a release until the element is gone or at rest.
fn poses(stepper: &mut Stepper, key: &str, shows: fn(&ElementInfo) -> f32) -> Vec<f32> {
    let mut poses = Vec::new();
    for _ in 0..60 {
        stepper.step_frames(1).expect("after the release");
        let Some(pose) = pose(stepper, key, shows) else {
            break;
        };
        poses.push(pose);
    }
    poses
}

#[test]
fn a_committed_gesture_goes_on_from_the_pose_it_was_let_go_in() {
    for (name, layer, own, shows) in CARRIED {
        // Android can deliver the last step and the release before the same frame.
        for steps in [&[][..], &[0.7], &[0.5, 0.41]] {
            let case = format!("{name} after {steps:?}");
            let mut stepper = scene(name, PHONE, true, glass(true));
            let key = carried_key(&stepper, layer, own);
            let rest = pose(&stepper, &key, shows).expect("open");
            hold_back(&mut stepper, 0.4);
            let held = pose(&stepper, &key, shows).expect("held");
            for step in steps {
                back(&mut stepper, progressed(*step));
            }
            back(&mut stepper, BackGestureEvent::Committed);
            let state = stepper.state();
            // Under a pane lies a page Back can leave too.
            let closed = match layer {
                BackLayer::Page => state.model.page == Page::Workspaces,
                _ => state.back_layer() != Some(layer),
            };
            assert!(closed, "{case} waited");
            let poses = poses(&mut stepper, &key, shows);
            // A row let go of near its end, at speed, has only a few frames left to go.
            let few = if layer == BackLayer::ChatList { 2 } else { 5 };
            assert!(poses.len() > few, "{case} vanished: {held}, then {poses:?}");
            assert!(poses.len() < 40, "{case} stayed: {poses:?}");
            let near = 0.5 * (rest - held);
            assert!(near > 0.0, "{case} was not held: {held} of {rest}");
            // A surface may first show the last step, which no frame had shown.
            let mut shown = scene(name, PHONE, true, glass(true));
            let same = carried_key(&shown, layer, own);
            hold_back(&mut shown, *steps.last().unwrap_or(&0.4));
            let last = pose(&shown, &same, shows).expect("last step");
            let jump = (poses[0] - last).abs();
            assert!(jump < near, "{case}: {held}, {last}, {poses:?}");
            assert!(poses[0] <= held + 0.001, "{case} went back: {poses:?}");
            assert!(
                poses.windows(2).all(|two| two[1] <= two[0] + 0.001),
                "{case} turned round: {poses:?}"
            );
            assert!(poses[poses.len() - 1] < poses[0], "{case}: {poses:?}");
        }
    }
}

/// Mean difference between two frames, per channel.
fn difference(one: &[u8], other: &[u8]) -> f64 {
    assert_eq!(one.len(), other.len());
    let sum: u64 = (one.iter().zip(other))
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    sum as f64 / one.len() as f64
}

#[test]
fn a_released_page_stays_in_the_picture_until_it_has_receded() {
    let picture = |stepper: &mut Stepper| {
        let (frame, _) = stepper.step_and_read_rgba().expect("frame");
        frame.bytes
    };
    let mut stepper = scene("pane", PHONE, true, glass(true));
    hold_back(&mut stepper, 0.4);
    let held = picture(&mut stepper);
    back(&mut stepper, progressed(0.7));
    back(&mut stepper, BackGestureEvent::Committed);
    let released: Vec<_> = (0..12).map(|_| picture(&mut stepper)).collect();
    stepper.step_frames(60).expect("receded");
    let parent = picture(&mut stepper);
    assert!(difference(&held, &parent) > 1.0, "the pages look alike");
    let left: Vec<_> = (released.iter())
        .map(|frame| difference(frame, &parent))
        .collect();
    assert!(
        difference(&released[0], &held) < left[0],
        "the page was gone at once: {left:?}"
    );
    assert!(
        left[4] > 0.05 && left[4] < left[0],
        "it did not fade: {left:?}"
    );
}

#[test]
fn a_cancelled_gesture_returns_from_the_pose_it_was_let_go_in() {
    for (name, layer, key, shows) in CARRIED {
        for steps in [&[][..], &[0.7]] {
            let case = format!("{name} after {steps:?}");
            let mut stepper = scene(name, PHONE, true, glass(true));
            let key = carried_key(&stepper, layer, key);
            let rest = pose(&stepper, &key, shows).expect("open");
            hold_back(&mut stepper, 0.4);
            let held = pose(&stepper, &key, shows).expect("held");
            assert!(held < rest, "{case} was not held: {held} of {rest}");
            for step in steps {
                back(&mut stepper, progressed(*step));
            }
            back(&mut stepper, BackGestureEvent::Cancelled);
            let poses = poses(&mut stepper, &key, shows);
            assert_eq!(stepper.state().back_layer(), Some(layer), "{case}");
            let travel = rest - held;
            assert!(
                poses[0] < rest - 0.2 * travel,
                "{case} jumped to rest: {held} to {rest}, {poses:?}"
            );
            assert!(
                poses.windows(2).all(|two| two[1] >= two[0] - 0.01 * travel),
                "{case} turned round: {poses:?}"
            );
            let last = poses[poses.len() - 1];
            assert!(
                (last - rest).abs() < 0.01 * travel,
                "{case} never returned: {rest}, {poses:?}"
            );
        }
    }
}

#[test]
fn a_held_surface_follows_every_step_exactly() {
    for (name, layer, key, shows) in CARRIED {
        let at = |steps: &[f32]| {
            let mut stepper = scene(name, PHONE, true, glass(true));
            let key = carried_key(&stepper, layer, key);
            let (touch_y, edge) = (400.0, BackSwipeEdge::Right);
            back(&mut stepper, BackGestureEvent::Started { touch_y, edge });
            for step in steps {
                back(&mut stepper, progressed(*step));
                stepper.step_frames(1).expect("held");
            }
            pose(&stepper, &key, shows).expect("held")
        };
        let (walked, direct) = (at(&[0.1, 0.6, 0.3]), at(&[0.3]));
        assert!(
            (walked - direct).abs() < 0.001,
            "{name}: {walked}, {direct}"
        );
    }
}

#[test]
fn a_whole_gesture_within_one_frame_leaves_as_a_plain_back() {
    let leave = |gesture: bool| {
        let mut stepper = scene("pane", PHONE, true, glass(true));
        if gesture {
            let (touch_y, edge) = (400.0, BackSwipeEdge::Right);
            back(&mut stepper, BackGestureEvent::Started { touch_y, edge });
            back(&mut stepper, progressed(0.6));
        }
        back(&mut stepper, BackGestureEvent::Committed);
        poses(&mut stepper, "page-Pane", |e| e.scale)
    };
    let (gesture, plain) = (leave(true), leave(false));
    assert!(plain.len() > 5, "{plain:?}");
    assert_eq!(gesture, plain, "the gesture left otherwise");
}

#[test]
fn a_page_let_go_over_its_parent_covers_it_again_after_an_earlier_back() {
    let mut stepper = scene("pane", PHONE, true, glass(true));
    back(&mut stepper, BackGestureEvent::Committed);
    stepper.step_frames(60).expect("workspaces");
    hold_back(&mut stepper, 0.5);
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(3).expect("returning");
    let parent = pose(&stepper, "page-Home", |e| e.scale * e.opacity);
    assert_eq!(parent, Some(1.0), "the parent went before it was covered");
    stepper.step_frames(60).expect("returned");
    assert_eq!(pose(&stepper, "page-Home", |e| e.scale), None);
    assert_eq!(stepper.state().model.page, Page::Workspaces);
}

#[test]
fn reduce_motion_releases_a_gesture_without_travel() {
    let mut stepper = scene("pane", PHONE, true, glass(true));
    stepper.runtime_mut().set_system_reduced_motion(true);
    stepper.step_frames(2).expect("reduced");
    hold_back(&mut stepper, 0.4);
    assert_eq!(pose(&stepper, "page-Pane", |e| e.scale), Some(1.0));
    back(&mut stepper, progressed(0.5));
    back(&mut stepper, BackGestureEvent::Committed);
    assert_eq!(stepper.state().model.page, Page::Workspaces);
    let poses = poses(&mut stepper, "page-Pane", |e| e.scale);
    assert!(poses.iter().all(|scale| *scale == 1.0), "{poses:?}");
}

#[test]
fn a_nearly_finished_gesture_puts_the_quota_details_away_sooner() {
    let height_after_release = |progress| {
        let mut stepper = scene("usage-details", PHONE, false, glass(false));
        stepper.step_frames(60).expect("open");
        let tile = keyed(&elements(&stepper), "usage-tile-0").rect[3];
        hold_back(&mut stepper, progress);
        back(&mut stepper, BackGestureEvent::Committed);
        assert!(
            stepper
                .state()
                .model
                .visit()
                .is_some_and(|visit| visit.usage.open.is_none()),
            "the model waits for the animation"
        );
        stepper.step_by(0.06).expect("closing");
        keyed(&elements(&stepper), "usage-details").rect[3] - tile
    };
    let (early, late) = (height_after_release(0.1), height_after_release(0.9));
    assert!(late < early && late < 10.0, "{early} early, {late} late");
}

/// The chat's picture open and zoomed in.
fn zoomed_picture() -> Stepper {
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let chat = s.model.chat.as_ref().expect("chat");
        let (post, picture) = chat
            .rows()
            .flat_map(|row| row.attachments.iter().map(move |file| (row, file)))
            .find(|(_, file)| file.previewable)
            .map(|(row, file)| (row.id.clone(), file.id.clone()))
            .expect("a picture");
        s.chat(|chat, _| chat.open_image(&post, &picture));
    });
    stepper.step_frames(60).expect("open");
    tap(&mut stepper, "zoom-image");
    stepper.step_frames(60).expect("zoomed");
    stepper
}

fn picture_left(stepper: &Stepper) -> f32 {
    keyed(&elements(stepper), "viewer-image").rect[0]
}

#[test]
fn a_second_finger_pinches_on_from_where_the_first_panned() {
    let mut stepper = zoomed_picture();
    let touch = |stepper: &mut Stepper, finger, phase, x, time| {
        stepper.runtime_mut().touch(finger, phase, x, 400.0, time);
        stepper.step_frames(1).expect("touch");
    };
    let centred = picture_left(&stepper);
    touch(&mut stepper, 1, TouchPhase::Started, 200.0, 1.0);
    touch(&mut stepper, 1, TouchPhase::Moved, 170.0, 1.1);
    touch(&mut stepper, 1, TouchPhase::Moved, 150.0, 1.2);
    let panned = picture_left(&stepper);
    assert!(panned < centred - 30.0, "{centred} panned to {panned}");
    touch(&mut stepper, 2, TouchPhase::Started, 250.0, 1.3);
    stepper.step_frames(30).expect("second finger");
    assert!((picture_left(&stepper) - panned).abs() < 0.5);
    touch(&mut stepper, 2, TouchPhase::Moved, 290.0, 1.4);
    touch(&mut stepper, 2, TouchPhase::Moved, 300.0, 1.5);
    touch(&mut stepper, 2, TouchPhase::Ended, 300.0, 1.6);
    touch(&mut stepper, 1, TouchPhase::Ended, 150.0, 1.7);
    stepper.step_frames(60).expect("pinched");
    // The pan is part of the framing now, so Back has nothing to undo.
    let pinched = picture_left(&stepper);
    hold_back(&mut stepper, 0.3);
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(60).expect("cancelled");
    assert!((picture_left(&stepper) - pinched).abs() < 0.5);
}

#[test]
fn a_back_swipe_over_a_zoomed_image_undoes_only_its_own_pan() {
    let mut stepper = zoomed_picture();
    let touch = |stepper: &mut Stepper, phase, x, time| {
        stepper.runtime_mut().touch(1, phase, x, 400.0, time);
        stepper.step_frames(1).expect("touch");
    };

    let centred = picture_left(&stepper);
    touch(&mut stepper, TouchPhase::Started, 200.0, 1.0);
    touch(&mut stepper, TouchPhase::Moved, 170.0, 1.1);
    touch(&mut stepper, TouchPhase::Moved, 150.0, 1.2);
    touch(&mut stepper, TouchPhase::Ended, 150.0, 1.3);
    stepper.step_frames(60).expect("panned");
    let framed = picture_left(&stepper);
    assert!(framed < centred - 30.0, "{centred} panned to {framed}");

    let mut time = 2.0;
    for (edge, from, to) in [
        (BackSwipeEdge::Left, 2.0, 40.0),
        (BackSwipeEdge::Right, 388.0, 350.0),
    ] {
        // Android may end the app's touch before or after it announces the gesture.
        for touch_ends_first in [true, false] {
            touch(&mut stepper, TouchPhase::Started, from, time);
            touch(
                &mut stepper,
                TouchPhase::Moved,
                (from + to) / 2.0,
                time + 0.1,
            );
            touch(&mut stepper, TouchPhase::Moved, to, time + 0.2);
            assert!(
                (picture_left(&stepper) - framed).abs() > 8.0,
                "the finger panned"
            );
            if touch_ends_first {
                touch(&mut stepper, TouchPhase::Cancelled, to, time + 0.3);
            }
            let touch_y = 400.0;
            back(&mut stepper, BackGestureEvent::Started { touch_y, edge });
            if !touch_ends_first {
                touch(&mut stepper, TouchPhase::Cancelled, to, time + 0.3);
            }
            back(&mut stepper, BackGestureEvent::Cancelled);
            stepper.step_frames(60).expect("cancelled");
            assert!(
                (picture_left(&stepper) - framed).abs() < 0.5,
                "{edge:?}, touch ends first: {touch_ends_first}"
            );
            time += 1.0;
        }
    }
}

/// The ways out of a page that is not held away from its place.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Out {
    Header,
    System,
    /// A gesture let go under Reduce Motion, where it holds nothing.
    Gesture,
}

/// Leave the page on screen by `out`, with nothing drawn since.
fn leave(stepper: &mut Stepper, out: Out) {
    match out {
        Out::Header => tap(stepper, "back"),
        Out::System => back(stepper, BackGestureEvent::Committed),
        Out::Gesture => {
            hold_back(stepper, 0.4);
            back(stepper, BackGestureEvent::Committed);
        }
    }
}

/// The page `key` while it leaves.
fn leaving(stepper: &Stepper, key: &str) -> Option<ElementInfo> {
    let mut elements = elements(stepper).into_iter();
    elements.find(|element| element.exiting && element.key.as_deref() == Some(key))
}

/// Green levels of what the last frame drew.
fn picture(stepper: &mut Stepper) -> Vec<u8> {
    let frame = stepper.read_rgba_buffer().expect("frame");
    frame.bytes.iter().skip(1).step_by(4).copied().collect()
}

/// The pixels of a `width` wide picture with nothing but `level` within `reach` of them, and no
/// edge of the picture.
fn blank(picture: &[u8], width: usize, level: u8, reach: usize) -> Vec<usize> {
    let height = picture.len() / width;
    // Drawn pixels above and to the left of each corner.
    let mut drawn = vec![0_usize; (width + 1) * (height + 1)];
    for y in 0..height {
        let mut row = 0;
        for x in 0..width {
            row += usize::from(picture[y * width + x] != level);
            drawn[(y + 1) * (width + 1) + x + 1] = drawn[y * (width + 1) + x + 1] + row;
        }
    }
    let mut blank = Vec::new();
    for y in reach..height.saturating_sub(reach) {
        for x in reach..width.saturating_sub(reach) {
            let [top, bottom] = [y - reach, y + reach + 1].map(|y| y * (width + 1));
            let (left, right) = (x - reach, x + reach + 1);
            if drawn[bottom + right] + drawn[top + left]
                == drawn[bottom + left] + drawn[top + right]
            {
                blank.push(y * width + x);
            }
        }
    }
    blank
}

#[test]
fn a_settled_page_leaves_on_its_own_paper() {
    for (out, reduced) in [
        (Out::Header, false),
        (Out::System, false),
        (Out::Header, true),
        (Out::System, true),
        (Out::Gesture, true),
    ] {
        let case = format!("{out:?}, reduced {reduced}");
        let mut stepper = scene("chat", PHONE, false, glass(true));
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        stepper.step_frames(2).expect("settled");
        let settled = keyed(&elements(&stepper), "page-Chat").clone();
        assert_eq!(settled.fill.a, 0.0, "{case}: a settled page is filled");
        let chat = picture(&mut stepper);

        leave(&mut stepper, out);
        let mut drawn = Vec::new();
        for _ in 0..90 {
            stepper.step_frames(1).expect("leaving");
            assert_eq!(stepper.state().model.page, Page::Workspaces, "{case}");
            let Some(page) = leaving(&stepper, "page-Chat") else {
                break;
            };
            if reduced {
                assert_eq!((page.scale, page.rect), (1.0, settled.rect), "{case}");
            }
            // Where it has all but gone there is too little of it left to tell.
            if page.opacity > 0.1 {
                drawn.push((page.opacity, page.scale, picture(&mut stepper)));
            }
        }
        assert!(drawn.len() > 5, "{case}: gone after {}", drawn.len());
        stepper.step_frames(60).expect("left");
        let parent = picture(&mut stepper);

        let mut counts = [0_usize; 256];
        chat.iter()
            .for_each(|level| counts[usize::from(*level)] += 1);
        let level = (0..=255_u8).max_by_key(|level| counts[usize::from(*level)]);
        let level = level.expect("pixels");
        assert!(level > 200, "{case}: a light page of {level}");
        for (frame, (opacity, scale, levels)) in drawn.iter().enumerate() {
            // Where the page is blank however far it has shrunk, and shifted 14 for each tenth.
            let reach = ((1.0 - scale) * (PHONE.1 / 2.0 + 140.0)).ceil() as usize;
            let mut covered = blank(&chat, PHONE.0 as usize, level, reach);
            covered.retain(|&at| parent[at] < level - 100);
            assert!(covered.len() > 100, "{case}: only {}", covered.len());
            let shows = covered.iter().filter(|&&at| {
                let mixed = opacity * f32::from(level) + (1.0 - opacity) * f32::from(parent[at]);
                f32::from(levels[at]) <= mixed - 4.0
            });
            let shows = shows.count();
            assert_eq!(
                shows,
                0,
                "{case}, frame {frame}: the page underneath shows through, of {}",
                covered.len()
            );
        }

        // Where both write alike, a page that fades as one keeps showing just that.
        if reduced {
            let both: Vec<usize> = (0..chat.len())
                .filter(|&at| chat[at] < 90 && parent[at] < 90)
                .collect();
            assert!(both.len() > 20, "{case}: only {} alike", both.len());
            for (frame, (_, _, levels)) in drawn.iter().enumerate() {
                let apart = both.iter();
                let apart = apart.filter(|&&at| levels[at] >= chat[at].max(parent[at]) + 6);
                let apart = apart.count();
                assert_eq!(
                    apart, 0,
                    "{case}, frame {frame}: its paper fades apart from it"
                );
            }
        }
    }
}

#[test]
fn a_covered_page_keeps_its_own_paper() {
    let mut stepper = scene("workspaces", PHONE, false, glass(true));
    let paper = theme::Palette::with(false, glass(true)).backdrop;
    stepper.update(|s: &mut AppState, tx: &mut Tx| {
        setup("chat")(s);
        tx.animated();
    });
    stepper.step_frames(1).expect("covering");
    let page = leaving(&stepper, "page-Workspaces").expect("still underneath");
    assert_eq!(page.fill, paper);
}

#[test]
fn a_leaving_page_takes_no_touch_and_a_page_back_from_leaving_settles_unfilled() {
    let mut stepper = scene("chat", PHONE, false, glass(true));
    tap(&mut stepper, "draft");
    stepper.step_frames(10).expect("focused");
    assert_eq!(focused(&stepper).as_deref(), Some("draft"));
    let (x, y) = stepper.runtime_mut().find("draft").expect("composer");
    leave(&mut stepper, Out::Header);
    stepper.step_frames(1).expect("leaving");
    assert!(leaving(&stepper, "page-Chat").is_some());
    let written = |stepper: &Stepper| {
        let draft = elements(stepper).into_iter();
        draft
            .filter(|e| e.focused && e.key.as_deref() == Some("draft"))
            .count()
    };
    assert_eq!(written(&stepper), 0, "it kept the keyboard");
    stepper.runtime_mut().pointer_down(x, y);
    stepper.runtime_mut().pointer_up(x, y);
    stepper.step_frames(1).expect("touched");
    assert_eq!(written(&stepper), 0, "it took a touch");

    let mut stepper = scene("chat", PHONE, false, glass(true));
    leave(&mut stepper, Out::Header);
    stepper.step_frames(3).expect("leaving");
    assert!(leaving(&stepper, "page-Chat").is_some());
    stepper.update(|s: &mut AppState, tx: &mut Tx| {
        setup("chat")(s);
        tx.animated();
    });
    stepper.step_frames(90).expect("back");
    let page = keyed(&elements(&stepper), "page-Chat").clone();
    assert_eq!((page.fill.a, page.opacity, page.scale), (0.0, 1.0, 1.0));
}

/// Pages with another one underneath.
const COVERING: [(&str, &str); 3] = [
    ("chat", "page-Chat"),
    ("pane", "page-Pane"),
    ("workspaces", "page-Workspaces"),
];

/// How far each frame holds a page before it is let go. The first is at rest by then, as when the
/// system eases a gesture back before it cancels.
const HOLDS: [&[f32]; 4] = [&[0.4, 0.2, 0.05, 0.0], &[0.4], &[0.75], &[0.0]];

/// Light scene `name` with glass and system bars, or with neither.
fn framed_scene(name: &str, on: bool) -> Stepper {
    let mut stepper = scene(name, PHONE, false, glass(on));
    if on {
        stepper
            .runtime_mut()
            .set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
    }
    stepper.step_frames(30).expect("settled");
    stepper
}

/// What each page scrolls, and whether it reaches the status bar.
const PAGE_SCROLLS: [(&str, &str, bool); 7] = [
    ("home", "home", true),
    ("manage", "manage", true),
    ("settings", "settings", true),
    ("workspaces", "workspaces", true),
    ("new-workspace", "new-workspace-form", true),
    ("profile", "profile", false),
    ("chat", "transcript", true),
];
/// The system bars of [`framed_scene`].
const STATUS_BAR: f32 = 40.0;
const NAVIGATION_BAR: f32 = 24.0;

/// Top and bottom of the element `key`.
fn span(stepper: &Stepper, key: &str) -> [f32; 2] {
    let [_, y, _, height] = keyed(&elements(stepper), key).rect;
    [y, y + height]
}

#[test]
fn pages_scroll_under_the_system_bars() {
    for (name, scroller, tops) in PAGE_SCROLLS {
        let mut stepper = framed_scene(name, true);
        let [top, bottom] = span(&stepper, scroller);
        assert_eq!(top == 0.0, tops, "{name}: from {top}");
        assert!((bottom - PHONE.1).abs() < 0.01, "{name}: to {bottom}");
        let bars = [
            (BAR_FADES[0], [0.0, STATUS_BAR + REACH], tops),
            (
                BAR_FADES[1],
                [PHONE.1 - NAVIGATION_BAR - REACH, PHONE.1],
                true,
            ),
        ];
        for (fade, at, there) in bars {
            let elements = elements(&stepper);
            let fades: Vec<_> = (elements.iter())
                .filter(|e| e.key.as_deref() == Some(fade) && e.path.contains(scroller_page(name)))
                .collect();
            assert_eq!(fades.len(), usize::from(there), "{name}: {fade}");
            for fade in fades {
                assert!(fade.inert, "{name}: takes input");
                let [_, y, _, height] = fade.rect;
                assert!((y - at[0]).abs() < 0.01 && (y + height - at[1]).abs() < 0.01);
            }
        }

        // The keyboard covers the navigation bar, and nothing scrolls under it.
        stepper.runtime_mut().set_keyboard_inset(300.0);
        stepper.step_frames(60).expect("keyboard");
        let [_, bottom] = span(&stepper, scroller);
        assert!(
            (bottom - (PHONE.1 - 300.0)).abs() < 0.01,
            "{name}: to {bottom}"
        );
        assert!(
            !(elements(&stepper).iter())
                .any(|e| e.key.as_deref() == Some(BAR_FADES[1]) && !e.exiting),
            "{name}: a fade over the keyboard"
        );
    }
}

/// The red, green and blue of a colour for the device.
fn device_rgb(color: u32) -> [u8; 3] {
    let [_, r, g, b] = color.to_be_bytes();
    [r, g, b]
}

/// The device's paper lies over exactly the bars that a page scrolls under, in the page's colour,
/// and goes with the keyboard.
#[test]
fn the_device_papers_the_bars_a_page_scrolls_under() {
    for (name, dark) in [
        ("home", false),
        ("manage", false),
        ("settings", true),
        ("workspaces", false),
        ("new-workspace", true),
        ("profile", false),
        ("chat", false),
        ("chat", true),
        ("pane", false),
    ] {
        let mut stepper = scene(name, PHONE, dark, glass(true));
        (stepper.runtime_mut()).set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
        for keyboard in [0.0, 300.0] {
            stepper.runtime_mut().set_keyboard_inset(keyboard);
            stepper.step_frames(60).expect("keyboard");
            let elements = elements(&stepper);
            let page = keyed(&elements, "root").fill.premul_srgb(1.0);
            let page = [0, 1, 2].map(|part| (page[part] * 255.0).round() as u8);
            let papers = stepper.state().settled_bar_papers();
            for (edge, bar) in [STATUS_BAR, NAVIGATION_BAR].into_iter().enumerate() {
                let fade = (elements.iter())
                    .find(|e| e.key.as_deref() == Some(BAR_FADES[edge]) && !e.exiting);
                let expected = match fade {
                    Some(e) => (bar as u32, e.rect[3].round() as u32, page),
                    None => (0, 0, [0; 3]),
                };
                let paper = papers[edge];
                assert_eq!(
                    (paper.bar, paper.height, device_rgb(paper.color)),
                    expected,
                    "{name}: {}",
                    BAR_FADES[edge]
                );
            }
        }
    }
}

#[test]
fn the_system_bars_leave_a_tall_chat_composer_clear() {
    let keyboard = 230.0;
    let size = (PHONE.0, STATUS_BAR + 192.0 + keyboard);
    let mut chat = scene("chat", size, false, glass(true));
    chat.runtime_mut()
        .set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
    chat.step_frames(30).expect("bars");
    let [_, bottom] = span(&chat, "composer");
    let [_, nav] = chat.state().settled_bar_papers();
    assert!(nav.height > 0 && bottom <= size.1 - nav.height as f32);

    tap(&mut chat, "draft");
    chat.runtime_mut().set_keyboard_inset(keyboard);
    press_key(&mut chat, rune::Key::Text("words ".repeat(200)));
    chat.step_frames(30).expect("expanded draft");
    let [top, _] = span(&chat, "composer");
    let [status, nav] = chat.state().settled_bar_papers();
    assert!(offset(&chat, "composer-text") > 0.0);
    assert!(status.height > 0 && top >= status.height as f32);
    assert_eq!(nav.height, 0);
}

/// Paper over a scrolling edge matches the dimmed page, and over the image viewer there is none.
#[test]
fn the_device_papers_the_bars_as_a_dialog_dims_them() {
    for (name, on) in [("verify", true), ("verify", false), ("consent", true)] {
        let mut stepper = scene(name, PHONE, false, glass(on));
        (stepper.runtime_mut()).set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
        stepper.step_frames(60).expect("shown");
        let frame = stepper.read_rgba_buffer().expect("frame");
        // In the page's margin, half way down.
        let at = 4 * (PHONE.0 as usize * (PHONE.1 as usize / 2) + 4);
        for paper in stepper.state().settled_bar_papers() {
            for (paper, page) in device_rgb(paper.color).into_iter().zip(&frame.bytes[at..]) {
                assert!(
                    paper.abs_diff(*page) <= 1,
                    "{name}, glass {on}: {paper}, not {page}"
                );
            }
        }
    }
    let mut stepper = zoomed_picture();
    (stepper.runtime_mut()).set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
    stepper.step_frames(2).expect("bars");
    let papers = stepper.state().settled_bar_papers();
    assert_eq!(papers, [BarPaper::default(); 2], "over the image");
}

/// A device that notes the paper it is given.
#[derive(Default)]
struct Papered(Mutex<Vec<(BarFrame, bool)>>);

impl Papered {
    fn attach(stepper: &mut Stepper) -> Arc<Self> {
        let device = Arc::new(Self::default());
        let given = device.clone();
        stepper.update(move |s: &mut AppState, _: &mut Tx| s.device = Some(given));
        stepper
            .runtime_mut()
            .set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
        stepper.step_frames(30).expect("bars");
        device
    }

    fn frame(&self) -> BarFrame {
        self.0.lock().unwrap().last().expect("a native update").0
    }

    fn papers(&self) -> [BarPaper; 2] {
        self.frame().edges
    }

    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl Device for Papered {
    fn configure_downloads(&self, _: bool) {}
    fn open_distributor_listing(&self) {}
    fn pick_attachment(&self, _: i64) -> anyhow::Result<()> {
        Ok(())
    }
    fn cancel_attachment_pick(&self, _: i64) {}
    fn paper_bars(&self, papers: BarFrame, exact: bool) {
        self.0.lock().unwrap().push((papers, exact));
    }
}

/// The device hears of the first paper, even if there is none to lay, and then of changes only.
#[test]
fn the_device_gets_paper_only_when_it_changes() {
    let mut stepper = framed_scene("workspaces", true);
    let device = Arc::new(Papered::default());
    let given = device.clone();
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.device = Some(given);
        s.act(|model| model.open_pane("pane-shell"));
    });
    stepper.step_frames(60).expect("pane");
    assert_eq!(*device.0.lock().unwrap(), [(BarFrame::default(), false)]);
    stepper.update(|s: &mut AppState, _: &mut Tx| setup("chat")(s));
    stepper.step_frames(60).expect("chat");
    let given = device.0.lock().unwrap().clone();
    assert_eq!(given.len(), 2, "{given:?}");
    assert_eq!(
        given[1],
        (BarFrame::plain(stepper.state().settled_bar_papers()), false)
    );
    assert!(given[1].0.edges.iter().all(|paper| paper.bar > 0));
    let end = offset(&stepper, "transcript");
    press_key(&mut stepper, rune::Key::Up);
    stepper.step_frames(60).expect("scrolled");
    assert!(offset(&stepper, "transcript") < end);
    assert_eq!(device.count(), 2, "scrolling changed it");
    // A page step is as long as what shows between the bars.
    let step = stepper.state().chat_viewport;
    assert!(
        (step - (PHONE.1 - STATUS_BAR - NAVIGATION_BAR)).abs() < 0.01,
        "{step}"
    );
}

fn paper_alpha(paper: BarPaper) -> u8 {
    paper.color.to_be_bytes()[0]
}

fn paper_at_drawn_scrim(stepper: &mut Stepper, device: &Papered, name: &str) -> u8 {
    let frame = stepper.read_rgba_buffer().expect("frame");
    let at = (frame.width as usize * (frame.height as usize / 2) + 4) * 4;
    let papers = device.papers();
    for paper in papers {
        assert_eq!(paper_alpha(paper), 255);
        for (paper, pixel) in device_rgb(paper.color).into_iter().zip(&frame.bytes[at..]) {
            assert!(paper.abs_diff(*pixel) <= 1, "{name}: {paper} vs {pixel}");
        }
    }
    device_rgb(papers[1].color)[0]
}

#[test]
fn predictive_bar_paper_matches_the_drawn_scrim() {
    for (name, dark, glassy) in [
        ("verify", false, true),
        ("verify", true, false),
        ("consent", true, true),
        ("consent", false, false),
    ] {
        let mut stepper = scene(name, PHONE, dark, glass(glassy));
        let device = Papered::attach(&mut stepper);
        let sample = |stepper: &mut Stepper| paper_at_drawn_scrim(stepper, &device, name);
        let open = sample(&mut stepper);
        hold_back(&mut stepper, 0.65);
        let forward = sample(&mut stepper);
        back(&mut stepper, progressed(0.3));
        stepper.step_frames(2).expect("reversed");
        let reverse = sample(&mut stepper);
        assert!(open < reverse && reverse < forward, "{name}");
        let held = device.count();
        stepper.step_frames(4).expect("held still");
        assert_eq!(device.count(), held, "{name}: a stationary bar redrew");
        back(&mut stepper, BackGestureEvent::Cancelled);
        let mut returning = false;
        for _ in 0..15 {
            stepper.step_frames(1).expect("returning");
            let tint = sample(&mut stepper);
            returning |= open < tint && tint < reverse;
        }
        assert!(returning, "{name}: cancel skipped the intervening tints");
        assert_eq!(sample(&mut stepper), open, "{name}: cancelled");
        hold_back(&mut stepper, 0.3);
        back(&mut stepper, BackGestureEvent::Committed);
        let mut finishing = Vec::new();
        for _ in 0..25 {
            stepper.step_frames(1).expect("finishing");
            finishing.push(sample(&mut stepper));
        }
        let end = *finishing.last().unwrap();
        assert!(
            finishing
                .into_iter()
                .any(|tint| reverse < tint && tint < end)
        );
        assert_eq!(device.papers(), stepper.state().settled_bar_papers());
    }
}

#[test]
fn predictive_bar_paper_keeps_the_scrim_until_a_refusal_fades() {
    for reduced in [false, true] {
        let mut stepper = scene("chat", PHONE, false, glass(true));
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        let device = Papered::attach(&mut stepper);
        record(&mut stepper);
        stepper.update(|s: &mut AppState, _: &mut Tx| role(s, "one", 1));
        stepper.step_frames(30).expect("consent");
        hold_back(&mut stepper, 0.4);
        back(&mut stepper, BackGestureEvent::Committed);
        stepper.step_frames(20).expect("waiting for daemon");
        assert!(stepper.state().model.answering_prompt());
        let before = paper_at_drawn_scrim(&mut stepper, &device, "waiting");
        stepper.update(|s: &mut AppState, tx: &mut Tx| s.receive(Event::Decided(Ok(())), tx));
        let mut in_between = false;
        for _ in 0..25 {
            stepper.step_frames(1).expect("refusal scrim leaving");
            let now = paper_at_drawn_scrim(&mut stepper, &device, "received");
            in_between |=
                before < now && now < device_rgb(stepper.state().settled_bar_papers()[1].color)[0];
        }
        assert!(
            in_between,
            "the native tint skipped the exit (reduced {reduced})"
        );
        assert_eq!(stepper.state().back_layer(), Some(BackLayer::Page));
    }
}

#[test]
fn predictive_bar_paper_changes_with_the_receding_page() {
    for reduced in [false, true] {
        let mut stepper = scene("chat", PHONE, false, glass(true));
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        let device = Papered::attach(&mut stepper);
        let chat = device.frame();
        let tint = |frame: BarFrame| device_rgb(frame.edges[1].color)[0];
        hold_back(&mut stepper, 0.3);
        let held = device.frame();
        if reduced {
            assert_eq!(held, chat, "Reduce Motion previews nothing");
        } else {
            assert!(tint(held) < tint(chat), "{held:?}");
            let split = held.split.expect("the page intersects the bar paper");
            let [x, y, w, h] = pose_rect(&stepper, "page-Chat");
            assert_eq!(split.bounds, [x, y, x + w, y + h]);
            assert!(split.radius > 0.0);
            assert_eq!(split.inside, chat.edges.map(|paper| paper.color));
            let frame = stepper.read_rgba_buffer().expect("held frame");
            let at = (frame.width as usize * (frame.height as usize / 2) + 3) * 4;
            for (paper, pixel) in device_rgb(held.edges[1].color)
                .into_iter()
                .zip(&frame.bytes[at..])
            {
                assert!(
                    paper.abs_diff(*pixel) <= 1,
                    "paper over parent: {paper} vs {pixel}"
                );
            }
            back(&mut stepper, progressed(0.15));
            stepper.step_frames(2).expect("reversed");
            let reversed = device.frame().split.expect("part of the parent is visible");
            assert!(reversed.bounds[1] < split.bounds[1]);
            back(&mut stepper, BackGestureEvent::Cancelled);
            stepper.step_frames(30).expect("cancelled");
            assert_eq!(device.frame(), chat);
            hold_back(&mut stepper, 0.3);
            assert_eq!(device.frame(), held);
        }
        back(&mut stepper, BackGestureEvent::Committed);
        let mut tints = Vec::new();
        for _ in 0..25 {
            stepper.step_frames(1).expect("leaving chat");
            tints.push(tint(device.frame()));
        }
        assert_eq!(stepper.state().model.page, Page::Workspaces);
        let parent = tint(BarFrame::plain(stepper.state().settled_bar_papers()));
        let (lo, hi) = (tint(held).min(parent), tint(held).max(parent));
        assert!(
            tints.into_iter().any(|tint| lo < tint && tint < hi),
            "paper snapped to its parent (reduced {reduced})"
        );
        assert_eq!(device.papers(), stepper.state().settled_bar_papers());
    }
}

#[test]
fn predictive_bar_paper_appears_from_behind_a_terminal() {
    let mut stepper = scene("pane", PHONE, true, glass(true));
    let device = Papered::attach(&mut stepper);
    assert_eq!(device.papers(), [BarPaper::default(); 2]);
    hold_back(&mut stepper, 0.35);
    let held = device.frame();
    let split = held.split.expect("only the revealed parent has paper");
    assert_eq!(split.inside, [0; 2]);
    assert!(
        held.edges
            .into_iter()
            .all(|paper| paper_alpha(paper) == 255)
    );
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(30).expect("terminal is back");
    assert_eq!(device.papers(), [BarPaper::default(); 2]);
    hold_back(&mut stepper, 0.35);
    back(&mut stepper, BackGestureEvent::Committed);
    stepper.step_frames(30).expect("terminal closed");
    assert_eq!(device.papers(), stepper.state().settled_bar_papers());
    assert!(
        device
            .papers()
            .into_iter()
            .all(|paper| paper_alpha(paper) == 255)
    );
}

#[test]
fn predictive_bar_paper_respects_missing_insets_and_the_image_viewer() {
    let mut stepper = zoomed_picture();
    let device = Papered::attach(&mut stepper);
    let no_paper = BarPaper::default();
    assert_eq!(device.papers(), [no_paper; 2]);
    hold_back(&mut stepper, 0.4);
    let exposed = device.papers();
    assert!(
        exposed
            .into_iter()
            .all(|paper| (1..255).contains(&paper_alpha(paper)))
    );
    stepper.runtime_mut().set_safe_area([0.0; 4]);
    stepper.step_frames(2).expect("no insets");
    assert_eq!(device.papers(), [no_paper; 2]);
    stepper
        .runtime_mut()
        .set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
    stepper.step_frames(2).expect("insets restored");
    assert_eq!(device.papers(), exposed);
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(30).expect("viewer restored");
    assert_eq!(device.papers(), [no_paper; 2]);
    hold_back(&mut stepper, 0.4);
    back(&mut stepper, BackGestureEvent::Committed);
    stepper.step_frames(30).expect("viewer dismissed");
    assert!(
        device
            .papers()
            .into_iter()
            .all(|paper| paper_alpha(paper) == 255)
    );
}

#[test]
fn predictive_bar_paper_does_not_follow_a_replaced_prompt() {
    let mut stepper = scene("chat", PHONE, false, glass(true));
    let device = Papered::attach(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| role(s, "one", 1));
    stepper.step_frames(30).expect("prompt");
    assert_eq!(stepper.state().back_layer(), Some(BackLayer::Consent));
    let settled = device.papers();
    hold_back(&mut stepper, 0.5);
    assert_ne!(device.papers(), settled);
    stepper.update(|s: &mut AppState, _: &mut Tx| role(s, "one", 2));
    stepper.step_frames(1).expect("replacement");
    let prompt = stepper.state().model.prompt_id();
    assert_eq!(device.papers(), settled);
    let before = device.count();
    back(&mut stepper, progressed(0.8));
    back(&mut stepper, BackGestureEvent::Committed);
    stepper.step_frames(30).expect("stale commit");
    assert_eq!(stepper.state().model.prompt_id(), prompt);
    assert_eq!(device.count(), before);
}

/// Beside a navigation bar at the side, a page keeps to the rest of the window.
#[test]
fn a_page_keeps_beside_a_navigation_bar_at_the_side() {
    for (left, right) in [(0.0, 48.0), (48.0, 0.0)] {
        let mut stepper = scene("home", PHONE, false, glass(true));
        (stepper.runtime_mut()).set_safe_area([STATUS_BAR, right, 0.0, left]);
        stepper.step_frames(30).expect("bars");
        let [x, _, width, _] = keyed(&elements(&stepper), "home").rect;
        assert!((x - left).abs() < 0.01 && (x + width - (PHONE.0 - right)).abs() < 0.01);
    }
}

/// On a page without a form too, Tab brings each control clear of both bars and their paper.
#[test]
fn focus_rests_between_the_system_bars() {
    const HALF_LINE: f32 = 8.0;
    let window = (PHONE.0, STATUS_BAR + 300.0 + NAVIGATION_BAR);
    let mut stepper = scene("settings", window, true, glass(true));
    (stepper.runtime_mut()).set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
    stepper.step_frames(30).expect("bars");
    let mut inside = 0;
    for _ in 0..12 {
        press_key(&mut stepper, rune::Key::Tab);
        stepper.step_frames(60).expect("focus");
        let elements = elements(&stepper);
        let Some(at) = (elements.iter()).find(|e| e.focused && e.path.contains("/settings/"))
        else {
            continue;
        };
        let [_, y, _, height] = at.rect;
        let middle = y + height / 2.0;
        assert!(
            middle - HALF_LINE >= STATUS_BAR + REACH
                && middle + HALF_LINE <= window.1 - NAVIGATION_BAR - REACH,
            "{:?} at {:?}",
            at.key,
            at.rect
        );
        inside += 1;
    }
    assert!(inside > 2, "only {inside} controls");
}

/// The bars and the keyboard take their room once, and a visit keeps its place through both.
#[test]
fn system_bars_and_keyboard_keep_where_a_visit_is_scrolled() {
    const KEYBOARD: f32 = 60.0;
    let mut stepper = scene("workspaces", SHORT, true, glass(true));
    let plain = scroll_max(&stepper, "workspaces");
    let visit = stepper.state().model.visits[0].occurrence;
    let frame = [STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0];
    stepper.runtime_mut().set_safe_area(frame);
    stepper.step_frames(30).expect("bars");
    let rested = scroll_part_way(&mut stepper, "workspaces");
    for (keyboard, below) in [
        (0.0, NAVIGATION_BAR),
        (KEYBOARD, KEYBOARD),
        (0.0, NAVIGATION_BAR),
    ] {
        stepper.runtime_mut().set_keyboard_inset(keyboard);
        stepper.step_frames(60).expect("keyboard");
        let taken = scroll_max(&stepper, "workspaces") - plain;
        let wanted = f64::from(STATUS_BAR + below);
        assert!(
            (taken - wanted).abs() < 1.0,
            "keyboard {keyboard}: {taken}, not {wanted}"
        );
        assert_offset(&stepper, "workspaces", rested, "under the bars");
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.act(|model| model.open_pane("pane-shell"));
        });
        stepper.step_frames(90).expect("open");
        stepper.update(|s: &mut AppState, _: &mut Tx| assert!(s.back()));
        stepper.step_frames(90).expect("back");
        assert_offset(&stepper, "workspaces", rested, "after Back");
        let shown = &stepper.state().model.visits[0];
        assert_eq!(shown.occurrence, visit);
        assert!((f64::from(shown.scroll) - rested).abs() < 1.0);
    }
}

/// Whatever Tab reaches, forwards and round to the start again, comes to rest clear of the bars,
/// however little room the keyboard leaves.
#[test]
fn focus_rests_clear_of_the_system_bars_above_the_keyboard() {
    const KEYBOARD: f32 = 230.0;
    const HALF_LINE: f32 = 8.0;
    for (name, scroller) in [
        ("new-workspace", "new-workspace-form"),
        ("profile", "profile"),
    ] {
        // The page passes under the bars from 160 points.
        for (room, reach) in [(70.0, 0.0), (159.0, 0.0), (160.0, REACH)] {
            let window = (PHONE.0, STATUS_BAR + room + KEYBOARD);
            let mut stepper = scene(name, window, true, glass(true));
            let runtime = stepper.runtime_mut();
            runtime.set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
            runtime.set_keyboard_inset(KEYBOARD);
            stepper.step_frames(30).expect("keyboard");
            let mut inside = 0;
            for _ in 0..24 {
                press_key(&mut stepper, rune::Key::Tab);
                stepper.step_frames(60).expect("focus");
                let elements = elements(&stepper);
                let part = format!("/{scroller}/");
                let Some(at) = (elements.iter()).find(|e| e.focused && e.path.contains(&part))
                else {
                    continue;
                };
                // Profile's fixed heading can leave its form less room than a field needs. Then a
                // line of it shows, or as much as there is room for.
                let [start, end] = span(&stepper, scroller);
                let (start, end) = (start.max(STATUS_BAR + reach), end.min(STATUS_BAR + room));
                let [_, y, _, height] = at.rect;
                let middle = y + height / 2.0;
                let clear = if end - start >= height {
                    middle - HALF_LINE >= start && middle + HALF_LINE <= end
                } else {
                    let seen = (y + height).min(end) - y.max(start);
                    seen.min(at.visible[3]) >= (end - start).min(2.0 * HALF_LINE) - 0.5
                };
                assert!(
                    clear,
                    "{name}, {room} points: {:?} at {:?}, not in {start} to {end}",
                    at.key, at.rect
                );
                inside += 1;
            }
            assert!(inside > 2, "{name}, {room} points: only {inside} controls");
        }
    }
}

/// A field that has the focus before the keyboard opens is whole above it, each time it opens: in
/// a phone's landscape window, with too little room for the page to pass under the bars and with
/// enough.
#[test]
fn a_focused_field_stays_whole_as_the_keyboard_opens() {
    const WINDOW: (f32, f32) = (822.9, 411.4);
    const STATUS: f32 = 24.0;
    let mut cut = Vec::new();
    for keyboard in [270.5, 200.0] {
        for (name, scroller, field) in [
            ("new-workspace", "new-workspace-form", "workspace-name"),
            ("profile", "profile", "address"),
            ("profile", "profile", "username"),
        ] {
            let mut stepper = scene(name, WINDOW, false, glass(true));
            (stepper.runtime_mut()).set_safe_area([STATUS, 0.0, NAVIGATION_BAR, 0.0]);
            stepper.step_frames(30).expect("landscape");
            tab_to(&mut stepper, field);
            stepper.step_frames(60).expect("focus");
            for time in ["first", "second"] {
                // It slides in over several frames.
                for part in 1..=5 {
                    let inset = keyboard * part as f32 / 5.0;
                    stepper.runtime_mut().set_keyboard_inset(inset);
                    stepper.step_frames(3).expect("keyboard");
                }
                stepper.step_frames(60).expect("rest");
                assert_eq!(focused(&stepper).as_deref(), Some(field));
                let shown = elements(&stepper);
                let input = keyed(&shown, field);
                let [_, y, _, height] = input.rect;
                let whole = input.visible[3] >= height - 0.5;
                let start = span(&stepper, scroller)[0].max(STATUS);
                let end = WINDOW.1 - keyboard;
                if !whole || y < start - 0.5 || y + height > end + 0.5 {
                    cut.push(format!(
                        "{field}, {time} keyboard of {keyboard}: {y} to {}, {} of it seen, not in {start} to {end}",
                        y + height,
                        input.visible[3]
                    ));
                }
                stepper.runtime_mut().set_keyboard_inset(0.0);
                stepper.step_frames(60).expect("closed");
            }
        }
    }
    assert!(cut.is_empty(), "{cut:#?}");
}

/// Part of the path of everything on the page or form of scene `name`.
fn scroller_page(name: &str) -> &'static str {
    match name {
        "home" => "page-Home",
        "manage" => "page-Manage",
        "settings" => "page-Settings",
        "workspaces" => "page-Workspaces",
        "new-workspace" => "new-workspace-",
        "profile" => "page-Profile",
        "chat" => "page-Chat",
        _ => panic!("no page for {name}"),
    }
}

#[test]
fn system_bars_leave_fixed_controls_in_place() {
    // As far from the bars as from the window's edges without them.
    let controls = [
        ("home", "manage-sessions", false),
        ("home", "settings", true),
        ("chat", "channel-pill", true),
        ("chat", "composer", false),
        ("new-workspace", "create-workspace", true),
    ];
    for (name, key, above) in controls {
        let plain = scene(name, PHONE, false, glass(true));
        let framed = framed_scene(name, true);
        let there = |stepper: &Stepper| {
            (elements(stepper).iter()).any(|e| e.key.as_deref() == Some(key) && !e.exiting)
        };
        assert!(there(&plain) && there(&framed), "{name}: no {key}");
        let ([before, _], [after, _]) = (span(&plain, key), span(&framed, key));
        let moved = if above { STATUS_BAR } else { -NAVIGATION_BAR };
        assert!(
            (after - before - moved).abs() < 0.51,
            "{name}: {key} from {before} to {after}"
        );
    }
}

/// At either end of its travel, a page's first and last text are whole and clear of the bars.
#[test]
fn the_first_and_last_rows_rest_clear_of_the_system_bars() {
    let mut faults = Vec::new();
    for (name, scroller, _) in PAGE_SCROLLS {
        let mut stepper = framed_scene(name, true);
        let part = format!("/{scroller}/");
        let end = scroll_max(&stepper, scroller) as f32;
        for (last, y) in [(false, 0.0), (true, end)] {
            stepper.update(move |_: &mut AppState, tx: &mut Tx| {
                tx.scroll_to_instant(scroller, 0.0, y);
            });
            stepper.step_frames(30).expect("scrolled");
            let elements = elements(&stepper);
            // What a closed card keeps mounted at no height is nobody's last row.
            let closed: Vec<_> = (elements.iter())
                .filter(|e| e.path.contains(&part) && e.rect[3] < 0.5)
                .map(|e| format!("{}/", e.path))
                .collect();
            let folded = |e: &ElementInfo| {
                e.visible[3] < 0.5 && closed.iter().any(|path| e.path.starts_with(path))
            };
            let rows = (elements.iter())
                .filter(|e| !e.exiting && e.path.contains(&part) && e.rect[3] > 0.0)
                .filter(|e| !folded(e))
                .filter(|e| e.text.as_ref().is_some_and(|text| !text.trim().is_empty()));
            let bottom = |e: &&ElementInfo| e.rect[1] + e.rect[3];
            let row = if last {
                rows.max_by(|a, b| bottom(a).total_cmp(&bottom(b)))
            } else {
                rows.min_by(|a, b| a.rect[1].total_cmp(&b.rect[1]))
            };
            let row = row.unwrap_or_else(|| panic!("{name}: no text"));
            // The elements around it that show less than all of themselves, or are too short for it.
            let around: Vec<_> = (elements.iter())
                .filter(|e| row.path.starts_with(&format!("{}/", e.path)))
                .filter(|e| e.visible[3] < e.rect[3] || e.rect[3] < row.rect[3])
                .map(|e| (&e.path, e.rect, e.visible))
                .collect();
            let there = format!(
                "{name}, last {last}: {:?} at {:?}, seen {:?}, in {around:?}",
                row.text, row.rect, row.visible
            );
            if (row.visible[3] - row.rect[3]).abs() >= 0.51 {
                faults.push(format!("{there}: cut off"));
            }
            if row.rect[1] < STATUS_BAR || bottom(&row) > PHONE.1 - NAVIGATION_BAR {
                faults.push(format!("{there}: under a bar"));
            }
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
}

#[test]
fn what_scrolls_under_a_bar_fades_into_the_paper() {
    for dark in [false, true] {
        let mut stepper = scene("chat", PHONE, dark, glass(true));
        let frame = [STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0];
        stepper.runtime_mut().set_safe_area(frame);
        stepper.step_frames(30).expect("settled");
        let end = scroll_max(&stepper, "transcript");
        assert!(end > 120.0, "nothing to scroll: {end}");
        // How far from the paper anything gets, over many positions: in the rows that hold the
        // system's icons, down to near the end of the bar, and in one just before the fade ends.
        let mut contrast = [[0_u8; 4]; 2];
        for step in 0..24 {
            let y = (end * f64::from(step) / 24.0) as f32;
            stepper.update(move |_: &mut AppState, tx: &mut Tx| {
                tx.scroll_to_instant("transcript", 0.0, y);
            });
            stepper.step_frames(3).expect("scrolled");
            let levels = picture(&mut stepper);
            let width = PHONE.0 as usize;
            let mut counts = [0_usize; 256];
            levels
                .iter()
                .for_each(|level| counts[usize::from(*level)] += 1);
            let paper = (0..=255_u8).max_by_key(|level| counts[usize::from(*level)]);
            let paper = paper.expect("pixels");
            let apart = |row: f32| {
                let row = row as usize * width;
                let row = &levels[row..row + width];
                (row.iter().map(|level| level.abs_diff(paper)).max()).expect("a row")
            };
            for (at, bar) in [STATUS_BAR, NAVIGATION_BAR].into_iter().enumerate() {
                let rows = [1.0, 0.75 * bar, bar, bar + REACH - 2.0];
                for (peak, row) in contrast[at].iter_mut().zip(rows) {
                    let y = if at == 0 { row } else { PHONE.1 - 1.0 - row };
                    *peak = (*peak).max(apart(y));
                }
            }
        }
        for [edge, icons, boundary, page] in contrast {
            // Some text shows through at the edge, then gains contrast across the inset.
            assert!(page > 40, "dark {dark}: only {page} shows");
            assert!(
                edge > page / 10
                    && edge.max(icons) < page / 2
                    && icons < boundary
                    && boundary < page,
                "dark {dark}: edge {edge}, icons {icons}, boundary {boundary}, page {page}"
            );
        }
    }
}

/// Holds the page as far as each of `steps`, a frame each.
fn hold_through(stepper: &mut Stepper, steps: &[f32]) {
    let (touch_y, edge) = (400.0, BackSwipeEdge::Right);
    back(stepper, BackGestureEvent::Started { touch_y, edge });
    for step in steps {
        back(stepper, progressed(*step));
        stepper.step_frames(1).expect("held");
    }
}

#[test]
fn a_cancelled_page_never_shows_its_parent_through() {
    let mut leaks = Vec::new();
    for (name, key) in COVERING {
        for on in [true, false] {
            let mut parent = framed_scene(name, on);
            back(&mut parent, BackGestureEvent::Committed);
            parent.step_frames(90).expect("closed");
            let parent = picture(&mut parent);
            for steps in HOLDS {
                let case = format!("{name}, glass {on}, {steps:?}");
                let mut stepper = framed_scene(name, on);
                let page = picture(&mut stepper);
                let mut counts = [0_usize; 256];
                page.iter()
                    .for_each(|level| counts[usize::from(*level)] += 1);
                let paper = (0..=255_u8).max_by_key(|level| counts[usize::from(*level)]);
                let paper = paper.expect("pixels");
                // Blank paper of the page over ink of its parent.
                let mut covered = blank(&page, PHONE.0 as usize, paper, 4);
                covered.retain(|&at| parent[at].abs_diff(paper) > 60);
                assert!(covered.len() > 100, "{case}: only {}", covered.len());

                hold_through(&mut stepper, steps);
                back(&mut stepper, BackGestureEvent::Cancelled);
                let mut judged = 0;
                for frame in 0..60 {
                    stepper.step_frames(1).expect("returning");
                    let shown = keyed(&elements(&stepper), key).clone();
                    // Before that it has moved further than the blank margin around each pixel,
                    // or is still fading in.
                    if shown.scale > 0.9985 && shown.opacity > 0.9995 {
                        let levels = picture(&mut stepper);
                        let apart = covered.iter().map(|&at| levels[at].abs_diff(paper));
                        let apart = apart.max().expect("covered");
                        if apart > 2 {
                            leaks.push(format!("{case}, frame {frame}: {apart} through"));
                        }
                        judged += 1;
                    }
                }
                assert!(judged > 30, "{case}: only {judged} frames judged");
            }
        }
    }
    assert!(leaks.is_empty(), "\n{}", leaks.join("\n"));
}

/// Whether the page underneath and the paper hiding it are there.
fn beneath(stepper: &Stepper) -> (bool, bool) {
    let elements = elements(stepper);
    let there = |found: fn(&ElementInfo) -> bool| elements.iter().any(found);
    (
        there(|e| e.exiting && e.key.as_deref().is_some_and(|key| key.starts_with("page-"))),
        there(|e| e.key.as_deref() == Some("route-paper")),
    )
}

#[test]
fn a_cancelled_page_keeps_its_paper_until_its_parent_is_gone() {
    for (name, key) in COVERING {
        for steps in HOLDS {
            let case = format!("{name}, {steps:?}");
            let mut stepper = framed_scene(name, true);
            let waits = stepper.runtime().next_wake().is_some();
            let rest = stepper.read_rgba_buffer().expect("frame").bytes.to_vec();
            // Each round but the last takes the page again while it still returns.
            for frames in [1, 3, 60] {
                hold_through(&mut stepper, steps);
                let held = elements(&stepper);
                let (page, paper) = (keyed(&held, key), keyed(&held, "route-paper"));
                let apart = page.rect.iter().zip(paper.rect);
                let apart = apart.map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
                assert!(apart < 0.01, "{case}: {:?} on {:?}", page.rect, paper.rect);

                back(&mut stepper, BackGestureEvent::Cancelled);
                let mut bare = 0;
                for frame in 0..frames {
                    stepper.step_frames(1).expect("returning");
                    let (parent, paper) = beneath(&stepper);
                    assert!(paper || !parent, "{case}, frame {frame}: no paper");
                    assert!(parent || frame > 0, "{case}: gone at once");
                    bare += usize::from(paper && !parent);
                }
                assert!(bare <= 1, "{case}: paper for {bare} frames too long");
            }
            let fill = keyed(&elements(&stepper), key).fill;
            assert_eq!(fill.a, 0.0, "{case}: filled at rest");
            assert_eq!(beneath(&stepper), (false, false), "{case}");
            let end = stepper.read_rgba_buffer().expect("frame").bytes.to_vec();
            assert!(end == rest, "{case}: it rests otherwise");
            assert!(!stepper.runtime().animating(), "{case}: still moving");
            assert_eq!(stepper.runtime().next_wake().is_some(), waits, "{case}");
        }
    }
}

#[test]
fn a_page_without_its_parent_underneath_gets_no_paper() {
    // Reduce Motion holds nothing, and neither does a gesture that no frame ever showed.
    for reduced in [true, false] {
        let mut stepper = scene("chat", PHONE, false, glass(true));
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        stepper.step_frames(2).expect("settled");
        if reduced {
            hold_back(&mut stepper, 0.4);
        } else {
            let (touch_y, edge) = (400.0, BackSwipeEdge::Right);
            back(&mut stepper, BackGestureEvent::Started { touch_y, edge });
            back(&mut stepper, progressed(0.4));
        }
        assert_eq!(beneath(&stepper), (false, false), "reduced {reduced}");
        back(&mut stepper, BackGestureEvent::Cancelled);
        for _ in 0..30 {
            stepper.step_frames(1).expect("cancelled");
            assert_eq!(beneath(&stepper), (false, false), "reduced {reduced}");
            assert_eq!(keyed(&elements(&stepper), "page-Chat").fill.a, 0.0);
        }
    }
}

#[test]
fn a_page_left_while_it_returns_leaves_no_paper() {
    let mut stepper = scene("chat", PHONE, false, glass(true));
    hold_back(&mut stepper, 0.4);
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(2).expect("returning");
    assert_eq!(beneath(&stepper), (true, true));
    back(&mut stepper, BackGestureEvent::Committed);
    stepper.step_frames(90).expect("left");
    assert_eq!(stepper.state().model.page, Page::Workspaces);
    assert_eq!(beneath(&stepper), (false, false));
    let page = keyed(&elements(&stepper), "page-Workspaces").clone();
    assert_eq!((page.fill.a, page.opacity, page.scale), (0.0, 1.0, 1.0));
}

/// A request that covers the page ends the gesture, or what is left of it.
#[test]
fn a_request_over_a_moving_page_leaves_its_parent_hidden() {
    for returning in [false, true] {
        let mut stepper = scene("chat", PHONE, false, glass(true));
        hold_back(&mut stepper, 0.4);
        if returning {
            back(&mut stepper, BackGestureEvent::Cancelled);
            stepper.step_frames(2).expect("returning");
        }
        assert!(beneath(&stepper).1, "returning {returning}");
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.act(|model| model.decision_notice = Some("Unconfirmed.".into()));
        });
        let mut bare = 0;
        for frame in 0..60 {
            stepper.step_frames(1).expect("covered");
            let (parent, paper) = beneath(&stepper);
            assert!(paper || !parent, "returning {returning}, frame {frame}");
            bare += usize::from(paper && !parent);
        }
        assert!(
            bare <= 1,
            "returning {returning}: paper for {bare} frames too long"
        );
        assert_eq!(stepper.state().back_layer(), Some(BackLayer::Consent));
        assert_eq!(beneath(&stepper), (false, false), "returning {returning}");
        assert_eq!(keyed(&elements(&stepper), "page-Chat").fill.a, 0.0);
    }
}
