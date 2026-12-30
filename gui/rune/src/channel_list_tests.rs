//! The chat's floating lists of channels and members, and the mentions picked there.

use super::*;
use crate::theme::Palette;
use crate::views::chat::lists::Side;
use bkpr_foreground_transport::MessageEntry;

const LISTS: [(Side, &str, &str); 2] = [
    (Side::Members, "member-menu", "member-demo-user"),
    (Side::Channels, "channel-menu", "menu-channel-desk"),
];

/// The chat with short posts, many channels and five members.
fn chat(size: (f32, f32)) -> Stepper {
    let mut stepper = scene("chat-swipe", size, true, glass(true));
    stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(None));
    stepper.step_frames(90).expect("rest");
    assert_eq!(stepper.state().lists.shown(), None);
    stepper
}

/// Where a pull that opens the list at `side` goes.
fn inward(side: Side) -> f32 {
    match side {
        Side::Members => 1.0,
        Side::Channels => -1.0,
    }
}

/// One finger on the transcript, moved a step a frame.
struct Finger {
    at: (f32, f32),
    clock: f64,
}

impl Finger {
    fn down(stepper: &mut Stepper, at: (f32, f32)) -> Self {
        stepper
            .runtime_mut()
            .touch(1, TouchPhase::Started, at.0, at.1, 1.0);
        Self { at, clock: 1.0 }
    }

    fn by(&mut self, stepper: &mut Stepper, dx: f32, dy: f32) {
        self.at = (self.at.0 + dx, self.at.1 + dy);
        self.clock += 0.1;
        let (x, y) = self.at;
        stepper
            .runtime_mut()
            .touch(1, TouchPhase::Moved, x, y, self.clock);
        stepper.step_frames(1).expect("moved");
    }

    /// Lift it after resting, so that it has no speed left.
    fn up(mut self, stepper: &mut Stepper) {
        for _ in 0..3 {
            self.by(stepper, 0.0, 0.0);
        }
        self.end(stepper, TouchPhase::Ended);
    }

    fn end(self, stepper: &mut Stepper, phase: TouchPhase) {
        let (x, y) = self.at;
        stepper
            .runtime_mut()
            .touch(1, phase, x, y, self.clock + 0.01);
        stepper.step_frames(1).expect("lifted");
    }
}

fn progress(stepper: &Stepper) -> f32 {
    stepper.state().lists.progress()
}

fn left(stepper: &Stepper, key: &str) -> f32 {
    keyed(&elements(stepper), key).rect[0]
}

/// The key of the last row of the open `menu` that shows, whole or in part.
fn last_in_sight(stepper: &Stepper, menu: &str) -> String {
    let shown = elements(stepper);
    let [_, top, _, height] = keyed(&shown, &format!("{menu}-drop")).rect;
    let rows = shown.iter().filter(|e| {
        let row = |key: &str| key.starts_with("menu-channel-") || key.starts_with("member-agent-");
        e.key.as_deref().is_some_and(row) && e.rect[1] < top + height
    });
    let last = rows.max_by(|a, b| a.rect[1].total_cmp(&b.rect[1]));
    last.and_then(|e| e.key.clone()).expect("a row")
}

#[test]
fn a_sideways_swipe_pulls_a_list_in_and_out_under_the_finger() {
    for (side, menu, first) in LISTS {
        let mut stepper = chat(PHONE);
        let mut finger = Finger::down(&mut stepper, (195.0, 500.0));
        finger.by(&mut stepper, 20.0 * inward(side), 0.0);
        assert_eq!(stepper.state().lists.shown(), Some(side), "{menu}");
        assert_eq!(stepper.state().lists.open(), None, "{menu} is not open yet");
        // The first row keeps up with the finger, both ways, and those below lag behind.
        let mut before = left(&stepper, first);
        for step in [50.0, 30.0, -40.0] {
            let step = step * inward(side);
            finger.by(&mut stepper, step, 0.0);
            let now = left(&stepper, first);
            assert!((now - before - step).abs() < 1.0, "{menu}: {before} {now}");
            before = now;
        }
        finger.by(&mut stepper, 80.0 * inward(side), 0.0);
        let shown = elements(&stepper);
        assert!(keyed(&shown, menu).inert, "{menu} takes no input yet");
        let rows: Vec<_> = shown
            .iter()
            .filter(|e| {
                (e.key.as_deref()).is_some_and(|key| {
                    key.starts_with("menu-channel-") || key.starts_with("member-agent-")
                })
            })
            .map(|e| e.rect)
            .collect();
        assert!(rows.len() >= 4, "{menu}: {}", rows.len());
        for two in rows.windows(2).take(3) {
            let lag = (two[0][0] - two[1][0]) * inward(side);
            assert!(lag > 0.0, "{menu} is no wave: {two:?}");
        }
        // Let go past the first third, it goes on to its place.
        finger.by(&mut stepper, -40.0 * inward(side), 0.0);
        finger.up(&mut stepper);
        assert_eq!(stepper.state().lists.open(), Some(side), "{menu}");
        stepper.step_frames(90).expect("open");
        assert_eq!(progress(&stepper), 1.0, "{menu}");
        let rest = left(&stepper, first);

        // The top row also leads on the way out.
        let last = last_in_sight(&stepper, menu);
        let mut finger = Finger::down(&mut stepper, (195.0, 600.0));
        finger.by(&mut stepper, -48.0 * inward(side), 0.0);
        assert!((left(&stepper, first) - rest + 40.0 * inward(side)).abs() < 1.0);
        assert!((left(&stepper, &last) - rest).abs() < 40.0, "{menu}");
        finger.up(&mut stepper);
        stepper.step_frames(60).expect("back in place");
        assert_eq!(stepper.state().lists.open(), Some(side), "{menu}");
        assert_eq!(left(&stepper, first), rest, "{menu}");
        let mut finger = Finger::down(&mut stepper, (195.0, 600.0));
        finger.by(&mut stepper, -120.0 * inward(side), 0.0);
        finger.up(&mut stepper);
        assert_eq!(stepper.state().lists.open(), None, "{menu}");
        stepper.step_frames(90).expect("closed");
        assert_eq!(stepper.state().lists.shown(), None, "{menu}");
        assert!(!painted(&stepper, menu));
    }
}

#[test]
fn a_swipe_that_stops_short_or_is_cancelled_leaves_everything_as_it_was() {
    for (side, menu, _) in LISTS {
        let mut stepper = chat(PHONE);
        let mut finger = Finger::down(&mut stepper, (195.0, 500.0));
        finger.by(&mut stepper, 40.0 * inward(side), 0.0);
        finger.up(&mut stepper);
        stepper.step_frames(60).expect("let go");
        assert_eq!(stepper.state().lists.shown(), None, "{menu} let go early");

        let mut finger = Finger::down(&mut stepper, (195.0, 500.0));
        finger.by(&mut stepper, 160.0 * inward(side), 0.0);
        finger.end(&mut stepper, TouchPhase::Cancelled);
        stepper.step_frames(60).expect("cancelled");
        assert_eq!(stepper.state().lists.shown(), None, "{menu} cancelled");

        stepper.update(move |s: &mut AppState, _: &mut Tx| s.show_list(Some(side)));
        stepper.step_frames(90).expect("open");
        let mut finger = Finger::down(&mut stepper, (195.0, 600.0));
        finger.by(&mut stepper, -160.0 * inward(side), 0.0);
        finger.end(&mut stepper, TouchPhase::Cancelled);
        stepper.step_frames(60).expect("cancelled");
        assert_eq!(stepper.state().lists.open(), Some(side), "{menu} stays");
        assert_eq!(progress(&stepper), 1.0, "{menu}");
    }
}

#[test]
fn a_quick_flick_is_enough_to_open_a_list() {
    for (side, menu, _) in LISTS {
        let mut stepper = chat(PHONE);
        let runtime = stepper.runtime_mut();
        runtime.touch(1, TouchPhase::Started, 195.0, 500.0, 1.0);
        for step in 1..=5 {
            let x = 195.0 + 12.0 * step as f32 * inward(side);
            runtime.touch(1, TouchPhase::Moved, x, 500.0, 1.0 + 0.01 * f64::from(step));
        }
        let x = 195.0 + 60.0 * inward(side);
        runtime.touch(1, TouchPhase::Ended, x, 500.0, 1.055);
        stepper.step_frames(60).expect("flicked");
        assert_eq!(stepper.state().lists.open(), Some(side), "{menu}");
    }
}

#[test]
fn scrolling_up_and_down_or_a_wide_table_pulls_no_list() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    let before = offset(&stepper, "transcript");
    let mut finger = Finger::down(&mut stepper, (195.0, 400.0));
    for _ in 0..5 {
        finger.by(&mut stepper, 4.0, 30.0);
    }
    // Once it scrolls, even a sideways turn goes on scrolling.
    finger.by(&mut stepper, 150.0, 0.0);
    finger.up(&mut stepper);
    assert_eq!(stepper.state().lists.shown(), None);
    assert!(offset(&stepper, "transcript") < before - 60.0);

    let mut stepper = chat(PHONE);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let chat = s.model.chat.as_mut().expect("chat");
        let mut post: MessageEntry = crate::fixtures::messages().remove(0);
        post.sequence = 900;
        post.presentation.id = Some(MessageId("message-wide".into()));
        post.text = "| Source | Destination | Deployment | Verification | Revision |\n\
                     | --- | --- | --- | --- | --- |\n\
                     | east-staging | west-production | release-2026 | all-checks-passed | \
                     feature-scroll |"
            .into();
        let cursor = ChannelCursor {
            channel_id: ChannelId("channel-desk".into()),
            sequence: 900,
        };
        let watch = chat.watching();
        chat.reader.history = Default::default();
        s.handle(Event::Channel(
            watch,
            ChannelUpdate::Snapshot(HistoryPage {
                messages: vec![post],
                next_before: None,
                next_after: None,
                cursor,
            }),
        ));
    });
    stepper.step_frames(60).expect("table");
    let shown = elements(&stepper);
    let cell = (shown.iter())
        .find(|e| e.text.as_deref() == Some("Destination"))
        .expect("table cell")
        .rect;
    let mut finger = Finger::down(&mut stepper, (195.0, cell[1] + 5.0));
    finger.by(&mut stepper, -60.0, 0.0);
    finger.by(&mut stepper, -30.0, 0.0);
    finger.up(&mut stepper);
    stepper.step_frames(30).expect("scrolled");
    assert_eq!(stepper.state().lists.shown(), None, "the table was pulled");
    let shown = elements(&stepper);
    let moved = (shown.iter())
        .find(|e| e.text.as_deref() == Some("Destination"))
        .expect("table cell")
        .rect;
    assert!(moved[0] < cell[0] - 40.0, "the table did not scroll");
}

#[test]
fn a_button_opens_its_list_as_a_wave_and_reduced_motion_at_once() {
    for (side, menu, first) in LISTS {
        let button = match side {
            Side::Members => "members",
            Side::Channels => "channels",
        };
        let mut stepper = chat(PHONE);
        tap(&mut stepper, button);
        stepper.step_frames(8).expect("opening");
        let part = progress(&stepper);
        assert!(part > 0.0 && part < 1.0, "{menu}: {part}");
        stepper.step_frames(90).expect("open");
        assert_eq!(progress(&stepper), 1.0);
        let rest = left(&stepper, first);
        press_key(&mut stepper, rune::Key::Escape);
        stepper.step_frames(8).expect("closing");
        assert!(
            (left(&stepper, first) - rest) * inward(side) < -1.0,
            "{menu}"
        );
        assert!(keyed(&elements(&stepper), menu).inert, "{menu} is leaving");
        stepper.step_frames(90).expect("closed");
        assert_eq!(stepper.state().lists.shown(), None);

        stepper.runtime_mut().set_system_reduced_motion(true);
        stepper.step_frames(2).expect("reduced");
        tap(&mut stepper, button);
        stepper.step_frames(1).expect("opened");
        assert_eq!(progress(&stepper), 1.0, "{menu}");
        assert_eq!(left(&stepper, first), rest, "{menu}");
        press_key(&mut stepper, rune::Key::Escape);
        stepper.step_frames(1).expect("closed");
        assert_eq!(stepper.state().lists.shown(), None, "{menu}");
        // By hand its rows move together.
        let mut finger = Finger::down(&mut stepper, (195.0, 500.0));
        finger.by(&mut stepper, 60.0 * inward(side), 0.0);
        let shown = elements(&stepper);
        let rows: Vec<f32> = shown
            .iter()
            .filter(|e| {
                (e.key.as_deref()).is_some_and(|key| {
                    key.starts_with("menu-channel-") || key.starts_with("member-agent-")
                })
            })
            .map(|e| e.rect[0])
            .collect();
        assert!(rows.iter().all(|x| (x - rows[0]).abs() < 0.01), "{rows:?}");
        finger.up(&mut stepper);
        assert_eq!(stepper.state().lists.shown(), None, "{menu}");
    }
}

#[test]
fn only_one_list_shows_and_back_closes_it_before_the_chat() {
    let mut stepper = chat(PHONE);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.show_list(Some(Side::Channels));
        s.show_list(Some(Side::Members));
    });
    stepper.step_frames(60).expect("replaced");
    assert_eq!(stepper.state().lists.open(), Some(Side::Members));
    assert!(painted(&stepper, "member-menu") && !painted(&stepper, "channel-menu"));
    let label = |stepper: &Stepper| keyed(&elements(stepper), "back").label.clone();
    assert_eq!(label(&stepper).as_deref(), Some("Close members"));
    let shown = hold_back(&mut stepper, 0.5);
    assert!(keyed(&shown, "member-demo-user").rect[0] < 14.0);
    back(&mut stepper, BackGestureEvent::Committed);
    stepper.step_frames(90).expect("closed");
    assert_eq!(stepper.state().lists.shown(), None);
    assert_eq!(stepper.state().model.page, Page::Chat);

    // A direct conversation has no members to list.
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.show_list(Some(Side::Members));
        s.act(|model| {
            let chat = model.chat.as_mut().expect("chat");
            chat.reader.selected.as_mut().expect("channel").direct = true;
        });
    });
    stepper.step_frames(2).expect("direct");
    assert_eq!(stepper.state().lists.shown(), None);
    assert!(!painted(&stepper, "members"));
    stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(Some(Side::Members)));
    assert_eq!(stepper.state().lists.shown(), None);
}

#[test]
fn a_list_ends_above_the_composer_and_scrolls_to_its_last_row() {
    let sideways = (844.0, 390.0);
    for (size, keyboard, scale, long) in [
        (PHONE, 0.0, 1.0, false),
        (PHONE, 0.0, 1.0, true),
        (PHONE, 300.0, 1.0, true),
        (PHONE, 300.0, 2.0, true),
        ((320.0, 568.0), 0.0, 2.0, false),
        (sideways, 0.0, 1.0, false),
        (sideways, 200.0, 1.0, false),
    ] {
        for (side, menu, _) in LISTS {
            let case = format!("{menu} on {size:?}, {keyboard}, {scale}, long {long}");
            let mut stepper = chat(size);
            stepper.runtime_mut().set_system_text_scale(scale);
            stepper.update(move |s: &mut AppState, _: &mut Tx| {
                if long {
                    s.type_draft(&"many words of a long draft ".repeat(12));
                }
            });
            stepper.runtime_mut().set_keyboard_inset(keyboard);
            stepper.step_frames(60).expect("laid out");
            stepper.update(move |s: &mut AppState, _: &mut Tx| s.show_list(Some(side)));
            stepper.step_frames(90).expect("open");
            let shown = elements(&stepper);
            let viewport = keyed(&shown, &format!("{menu}-drop")).rect;
            let composer = keyed(&shown, "chat-footer").rect;
            let end = viewport[1] + viewport[3];
            assert!(end <= composer[1] + 0.5, "{case}: {end} {composer:?}");
            assert!(viewport[1] >= 0.0 && viewport[3] >= 0.0, "{case}");
            assert!(
                viewport[0] >= 0.0 && viewport[0] + viewport[2] <= size.0 + 0.5,
                "{case}: {viewport:?}"
            );
            let bottom = scroll_max(&stepper, &format!("{menu}-drop"));
            if bottom > 0.0 {
                let y = viewport[1] + viewport[3] / 2.0;
                let x = viewport[0] + viewport[2] / 2.0;
                stepper.runtime_mut().wheel(x, y, -5000.0);
                stepper.step_frames(60).expect("scrolled");
                let at = offset(&stepper, &format!("{menu}-drop"));
                assert!((at - bottom).abs() < 1.0, "{case}: {at} of {bottom}");
                assert_eq!(stepper.state().lists.open(), Some(side), "{case}");
            }
        }
    }
}

#[test]
fn channels_are_listed_from_the_last_visited_one() {
    let mut stepper = chat(PHONE);
    let order = |stepper: &Stepper| -> Vec<String> {
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        let channels = chat.reader.channels.as_ref().expect("channels");
        let names = channels.choices().map(|channel| channel.name.clone());
        names.take(3).collect()
    };
    assert_eq!(order(&stepper), ["#desk", "#team", "#android"]);
    for name in ["builds", "android"] {
        tap(&mut stepper, "channels");
        stepper.step_frames(90).expect("open");
        tap(&mut stepper, &format!("menu-channel-{name}"));
        stepper.step_frames(90).expect("chosen");
        assert_eq!(stepper.state().lists.shown(), None);
    }
    assert_eq!(order(&stepper), ["#android", "#builds", "#desk"]);
    let label = keyed(&elements(&stepper), "channel-pill").label.clone();
    assert_eq!(label.as_deref(), Some("Current channel #android"));
}

/// Pixels of the draft drawn in about the color of `id`'s name.
fn drawn_in(stepper: &mut Stepper, id: &str) -> usize {
    let color = {
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        let crate::chat::MemberList::Listed { members, .. } = chat.member_list() else {
            panic!("no members");
        };
        let member = members.iter().find(|m| m.participant.id.as_ref() == id);
        let name = Palette::new(true).chat_name(&member.expect("member").participant);
        [name.r, name.g, name.b].map(|part| {
            // The sRGB transfer curve, which every name's color is past the linear foot of.
            ((1.055 * part.powf(1.0 / 2.4) - 0.055) * 255.0).round() as u8
        })
    };
    let [x, y, w, h] = keyed(&elements(stepper), "draft").visible;
    let frame = stepper.read_rgba_buffer().expect("frame");
    let scale = frame.width as f32 / PHONE.0;
    let (rows, columns) = (
        (y * scale) as usize..((y + h) * scale) as usize,
        (x * scale) as usize..((x + w) * scale) as usize,
    );
    rows.flat_map(|row| columns.clone().map(move |column| (row, column)))
        .filter(|(row, column)| {
            let at = (row * frame.width as usize + column) * 4;
            (frame.bytes[at..at + 3].iter().zip(color)).all(|(a, b)| a.abs_diff(b) < 12)
        })
        .count()
}

#[test]
fn a_member_model_stays_hidden_until_a_successful_roster_refresh() {
    let mut stepper = scene("chat-members", (300.0, 720.0), true, glass(false));
    record(&mut stepper);
    let shown = |stepper: &Stepper, model: Option<&str>| {
        let elements = elements(stepper);
        let row = keyed(&elements, "member-agent-5");
        assert!(!row.disabled);
        let label = model.map_or_else(|| "Mention Mira".into(), |m| format!("Mention Mira, {m}"));
        assert_eq!(row.label.as_deref(), Some(label.as_str()));
        let path = format!("{}/", row.path);
        let caption = elements
            .iter()
            .find(|e| e.path.starts_with(&path) && e.key.as_deref() == Some("member-model"));
        assert_eq!(caption.and_then(|e| e.text.as_deref()), model);
    };
    shown(&stepper, Some("Opus 4.6"));

    let invalidate = |stepper: &mut Stepper| {
        let mut request = None;
        stepper.update(|s, _| {
            let watch = s.model.chat.as_ref().unwrap().watching();
            s.model.apply(Event::ChannelRoster(watch));
            request = s.model.take_commands().into_iter().find_map(|command| {
                if let Command::ChannelMembers { request, .. } = command {
                    Some(request)
                } else {
                    None
                }
            });
            s.flush();
        });
        stepper.step_frame().expect("invalidation frame");
        request.expect("open picker requests a fresh roster")
    };
    let failed = invalidate(&mut stepper);
    shown(&stepper, None);
    stepper.update(|s, tx| s.receive(Event::ChannelMembers(failed, None), tx));
    stepper.step_frame().expect("failed roster frame");
    shown(&stepper, None);
    capture_frame(&mut stepper, "BKPR_RUNE_MODEL_PROOF", "roster-failed");

    let recovered = invalidate(&mut stepper);
    shown(&stepper, None);
    let mut members = crate::fixtures::editorial_members();
    let mira = members
        .iter_mut()
        .find(|m| m.participant.id.as_ref() == "agent-5")
        .unwrap();
    Arc::make_mut(mira.model.as_mut().unwrap()).label = Some("Sonnet 4.6".into());
    stepper.update(|s, tx| s.receive(Event::ChannelMembers(recovered, Some(members)), tx));
    stepper.step_frame().expect("recovered roster frame");
    shown(&stepper, Some("Sonnet 4.6"));
    capture_frame(&mut stepper, "BKPR_RUNE_MODEL_PROOF", "roster-recovered");
}

#[test]
fn picking_a_member_names_them_at_the_caret_in_their_color() {
    let mut stepper = chat(PHONE);
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.type_draft("@Sam ask  today");
        s.composer.set_selection(9, 9);
        s.draft_selected();
    });
    stepper.step_frames(30).expect("typed");
    assert_eq!(
        drawn_in(&mut stepper, "agent-3"),
        0,
        "typed names stay text"
    );
    tap(&mut stepper, "members");
    stepper.step_frames(90).expect("open");

    // The user, who holds a role, the others by name; one that can't be reached takes no press.
    let mut rows: Vec<_> = elements(&stepper)
        .into_iter()
        .filter(|e| {
            (e.key.as_deref()).is_some_and(|key| key.starts_with("member-") && e.role == "button")
        })
        .collect();
    rows.sort_by(|a, b| a.rect[1].total_cmp(&b.rect[1]));
    let labels: Vec<_> = rows.iter().filter_map(|e| e.label.as_deref()).collect();
    assert_eq!(
        labels,
        [
            "Mention You",
            "Mention Sam, gpt-5.4",
            "Mention Mira, Opus 4.6",
            "Mention Ren, gpt-5.4",
            "Theo can't be mentioned right now"
        ]
    );
    let shut: Vec<bool> = rows.iter().map(|e| e.disabled).collect();
    assert_eq!(shut, [false, false, false, false, true]);

    tap(&mut stepper, "member-agent-3");
    stepper.step_frames(60).expect("picked");
    let state = stepper.state();
    assert_eq!(state.composer.text, "@Sam ask @Sam today");
    let chat = state.model.chat.as_ref().expect("chat");
    assert_eq!(chat.selection.caret, 14);
    assert_eq!(state.lists.shown(), None);
    assert_ne!(
        focused(&stepper).as_deref(),
        Some("draft"),
        "opens no keyboard"
    );
    let drawn = drawn_in(&mut stepper, "agent-3");
    assert!(drawn > 20, "{drawn} pixels in the member's color");

    // Another channel's draft has neither the name nor who it is.
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.chat(|chat, generation| chat.choose(generation, "channel-team"));
    });
    stepper.step_frames(5).expect("other channel");
    assert_eq!(stepper.state().composer.text, "");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.chat(|chat, generation| chat.choose(generation, "channel-desk"));
    });
    stepper.step_frames(5).expect("back");
    let chat = stepper.state().model.chat.as_ref().expect("chat");
    let mentions = chat.draft().expect("draft").mentions();
    assert_eq!(mentions.len(), 1);
    assert_eq!(mentions[0].range, 9..13);
    assert_eq!(mentions[0].member.participant.id.as_ref(), "agent-3");
}

/// Whether the draft has the focus, which is when Android is asked for the soft keyboard.
fn writing(stepper: &mut Stepper) -> bool {
    let core = stepper.runtime_mut().core_mut();
    core.focused_editable_input().is_some()
}

/// Every way to bring a list in, to leave it again or both, and whether one is open after it.
type Way = (&'static str, fn(&mut Stepper, Side), bool);

fn button(side: Side) -> &'static str {
    match side {
        Side::Members => "members",
        Side::Channels => "channels",
    }
}

fn touch_at(stepper: &mut Stepper, at: (f32, f32)) {
    Finger::down(stepper, at).end(stepper, TouchPhase::Ended);
}

fn drag_by(stepper: &mut Stepper, dx: f32, end: TouchPhase) {
    let mut finger = Finger::down(stepper, (195.0, 330.0));
    for _ in 0..5 {
        finger.by(stepper, dx / 5.0, 0.0);
    }
    for _ in 0..3 {
        finger.by(stepper, 0.0, 0.0);
    }
    finger.end(stepper, end);
}

const WAYS: [Way; 13] = [
    (
        "swipe in",
        |s, side| drag_by(s, 160.0 * inward(side), TouchPhase::Ended),
        true,
    ),
    (
        "swipe out",
        |s, side| drag_by(s, -160.0 * inward(side), TouchPhase::Ended),
        false,
    ),
    (
        "short swipe",
        |s, side| drag_by(s, 40.0 * inward(side), TouchPhase::Ended),
        false,
    ),
    (
        "cancelled",
        |s, side| drag_by(s, 160.0 * inward(side), TouchPhase::Cancelled),
        false,
    ),
    ("button", |s, side| touch(s, button(side)), true),
    ("Back held", |s, _| drop(hold_back(s, 0.5)), true),
    (
        "Back cancelled",
        |s, _| back(s, BackGestureEvent::Cancelled),
        true,
    ),
    (
        "tap beside",
        |s, side| touch_at(s, (195.0 + 150.0 * inward(side), 300.0)),
        false,
    ),
    ("button again", |s, side| touch(s, button(side)), true),
    ("Back", |s, _| back(s, BackGestureEvent::Committed), false),
    ("button once more", |s, side| touch(s, button(side)), true),
    ("Close", |s, _| touch(s, "back"), false),
    ("last", |s, side| touch(s, button(side)), true),
];

#[test]
fn lists_leave_the_soft_keyboard_as_it_was() {
    for with_keyboard in [true, false] {
        for (side, menu, _) in LISTS {
            let mut stepper = chat(PHONE);
            stepper.update(|s: &mut AppState, _: &mut Tx| s.type_draft("ask"));
            if with_keyboard {
                touch(&mut stepper, "draft");
                stepper.runtime_mut().set_keyboard_inset(300.0);
            }
            stepper.step_frames(30).expect("ready");
            let mut ways = WAYS.to_vec();
            ways.push(match side {
                Side::Members => ("pick", |s, _| touch(s, "member-agent-3"), false),
                Side::Channels => ("pick", |s, _| touch(s, "menu-channel-team"), false),
            });
            for (way, act, open) in ways {
                let case = format!("{menu}, {way}, keyboard {with_keyboard}");
                act(&mut stepper, side);
                for frame in 0..45 {
                    let now = writing(&mut stepper);
                    assert_eq!(now, with_keyboard, "{case}, frame {frame}");
                    stepper.step_frames(1).expect("frame");
                }
                let shown = stepper.state().lists.open();
                assert_eq!(shown, open.then_some(side), "{case}");
                assert_eq!(stepper.state().model.page, Page::Chat, "{case}");
            }
        }
    }
}

#[test]
fn the_draft_can_be_written_beside_a_list_but_not_sent() {
    let mut stepper = chat(PHONE);
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| s.type_draft("ask"));
    touch(&mut stepper, "draft");
    stepper.step_frames(10).expect("writing");
    touch(&mut stepper, "channels");
    stepper.step_frames(90).expect("open");
    press_key(&mut stepper, rune::Key::Text("x".into()));
    press_key(&mut stepper, rune::Key::Enter);
    stepper.step_frames(2).expect("typed");
    assert!(stepper.state().composer.text.contains('x'));
    let posts = |stepper: &Stepper| {
        let commands = recorded(stepper).iter();
        commands.filter(|line| line.starts_with("post to ")).count()
    };
    assert_eq!(posts(&stepper), 0);
    // Only the list and the draft are left to a screen reader and to Tab.
    let tree = stepper.runtime().accessibility_json().to_string();
    assert!(tree.contains("Close channels") && !tree.contains("Current channel"));
    for _ in 0..8 {
        press_key(&mut stepper, rune::Key::Tab);
        assert_ne!(focused(&stepper).as_deref(), Some("members"));
    }
    press_key(&mut stepper, rune::Key::Escape);
    stepper.step_frames(90).expect("closed");
    assert_eq!(stepper.state().lists.shown(), None);
}

#[test]
fn a_consent_request_still_takes_the_focus_from_a_draft_beside_a_list() {
    let mut stepper = chat(PHONE);
    touch(&mut stepper, "draft");
    stepper.step_frames(10).expect("writing");
    touch(&mut stepper, "members");
    stepper.step_frames(90).expect("open");
    assert!(writing(&mut stepper));
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.decision_notice = Some("Coordinator decision unconfirmed.".into());
    });
    stepper.step_frames(30).expect("request");
    assert!(!writing(&mut stepper));
}

#[test]
fn dragging_past_the_first_pill_never_speeds_up_the_following_pills() {
    for (side, menu, first) in LISTS {
        let mut stepper = chat(PHONE);
        let start = if side == Side::Members { 48.0 } else { 342.0 };
        let mut finger = Finger::down(&mut stepper, (start, 500.0));
        finger.by(&mut stepper, 172.0 * inward(side), 0.0);
        let shown = elements(&stepper);
        let next = shown
            .iter()
            .filter_map(|row| row.key.as_deref())
            .filter(|key| key.starts_with("member-agent-") || key.starts_with("menu-channel-"))
            .find(|key| *key != first)
            .unwrap();
        let mut crossed = false;
        for _ in 0..30 {
            let (front, follower) = (left(&stepper, first), left(&stepper, next));
            finger.by(&mut stepper, 4.0 * inward(side), 0.0);
            let step = (left(&stepper, next) - follower) * inward(side);
            assert!((-0.1..4.2).contains(&step), "{menu}: follower moved {step}");
            if left(&stepper, first) == front && step > 3.8 {
                crossed = true;
            }
        }
        assert!(
            crossed,
            "{menu}: second pill must still follow after the first lands"
        );
    }
}

#[test]
fn every_visible_pill_takes_the_same_trip_forty_ms_apart_from_the_top() {
    for (side, menu, _) in LISTS {
        for size in [PHONE, (844.0, 390.0)] {
            let mut stepper = chat(size);
            for opening in [true, false] {
                touch(&mut stepper, button(side));
                stepper.step_frame().expect("start");
                let viewport_key = format!("{menu}-drop");
                let mut tracks: Vec<Vec<f32>> = Vec::new();
                for _ in 0..65 {
                    let shown = elements(&stepper);
                    let Some(viewport) = shown
                        .iter()
                        .find(|e| e.key.as_deref() == Some(viewport_key.as_str()))
                    else {
                        break;
                    };
                    let [_, top, _, height] = viewport.rect;
                    let rows = shown.iter().filter(|e| {
                        e.key.as_deref().is_some_and(|k| {
                            k.starts_with("menu-channel-")
                                || k.starts_with("member-agent-")
                                || k == "member-demo-user"
                        }) && e.rect[1] < top + height
                    });
                    for (i, row) in rows.enumerate() {
                        if tracks.len() == i {
                            tracks.push(Vec::new());
                        }
                        tracks[i].push(row.rect[0]);
                    }
                    stepper.step_by(0.02).expect("wave");
                }
                assert!(tracks.len() >= 2, "{menu}: {size:?}");
                let lead = &tracks[0];
                // At 20 ms per sample one full trip takes 25 steps. It must not be squeezed
                // into a fixed whole-list deadline on a taller screen.
                let start = lead[0];
                let end = *lead.last().unwrap();
                assert!((start - end).abs() > 180.0, "{menu} did not travel");
                let distance = |frame: usize| (lead[frame] - start) / (end - start);
                assert!(
                    distance(5) < 0.15 && distance(20) > 0.85,
                    "{menu}: hard edges"
                );
                assert!(
                    distance(12) < 0.5 && distance(13) > 0.5,
                    "{menu}: uneven pace"
                );
                for (i, track) in tracks.iter().enumerate() {
                    let delay = 2 * i;
                    for (frame, &x) in track.iter().enumerate() {
                        let expected = lead[frame.saturating_sub(delay)];
                        assert!(
                            (x - expected).abs() < 1.0,
                            "{menu} {size:?} opening={opening} row {i} frame {frame}: {x} != {expected}"
                        );
                    }
                    assert!((track.last().unwrap() - end).abs() < 1.0);
                }
            }
        }
    }
}

#[test]
fn a_list_goes_on_at_the_speed_it_is_let_go_with_and_lands_softly() {
    for (side, menu, first) in LISTS {
        let mut stepper = chat(PHONE);
        // Under a steady finger, at 480 points a second.
        let runtime = stepper.runtime_mut();
        runtime.touch(1, TouchPhase::Started, 195.0, 500.0, 1.0);
        let mut x = 195.0;
        for step in 1..=15 {
            x += 8.0 * inward(side);
            let time = 1.0 + f64::from(step) / 60.0;
            let runtime = stepper.runtime_mut();
            runtime.touch(1, TouchPhase::Moved, x, 500.0, time);
            stepper.step_frames(1).expect("pulled");
        }
        let held = left(&stepper, first);
        let runtime = stepper.runtime_mut();
        runtime.touch(1, TouchPhase::Ended, x, 500.0, 1.0 + 15.5 / 60.0);
        stepper.step_frames(1).expect("let go");
        let one = left(&stepper, first);
        stepper.step_frames(1).expect("goes on");
        let two = left(&stepper, first);
        for step in [one - held, two - one] {
            let step = step * inward(side);
            assert!((5.0..12.0).contains(&step), "{menu}: {held} {one} {two}");
        }
    }
}
