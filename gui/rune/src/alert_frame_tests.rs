use super::*;
use crate::fixtures;
use crate::notifications::tests::{alert, unknown_tap, verifying};
use bkpr_foreground_transport::{ChannelPage, NotificationDestination};

fn assert_frame(s: &mut Stepper, file: &str, page: Option<Page>) {
    let (frame, _) = s
        .reported(|app| app.step_and_read_rgba())
        .expect("draw frame");
    let shown = elements(s);
    let routes: Vec<_> = shown
        .iter()
        .filter_map(|e| {
            e.key
                .as_deref()
                .filter(|key| key.starts_with("page-") && *key != "page-header")
        })
        .collect();
    let loading: Vec<_> = shown
        .iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|key| key.starts_with("notification-opening-"))
        })
        .collect();
    if let Some(page) = page {
        let key = format!("page-{page:?}");
        assert_eq!(routes, [key.as_str()], "{file}");
        assert!(loading.is_empty(), "{file}");
        let route = keyed(&shown, &key);
        assert!(!route.moving, "{file}: route is still moving");
        assert_eq!(route.rect, [0.0, 0.0, PHONE.0, PHONE.1]);
    } else {
        assert!(routes.is_empty(), "{file}: {routes:?}");
        assert_eq!(loading.len(), 1, "{file}");
        assert!(!loading[0].exiting, "{file}");
        assert_eq!(loading[0].rect, [0.0, 0.0, PHONE.0, PHONE.1]);
        let [x, y, w, h] = keyed(&shown, "notification-progress").rect;
        assert!(
            (x + w / 2.0 - PHONE.0 / 2.0).abs() <= 1.0,
            "{file}: spinner x={x}"
        );
        assert!(
            (y + h / 2.0 - PHONE.1 / 2.0).abs() < 36.0,
            "{file}: spinner y={y}"
        );
    }
    if let Some(dir) = std::env::var_os("BKPR_NOTIFICATION_FRAMES") {
        let path = std::path::PathBuf::from(dir).join(format!("{file}.png"));
        rune::render::write_png(&path, frame.width, frame.height, &frame.bytes)
            .expect("save frame");
    }
}

fn workspace_clears_chrome(s: &Stepper, workspace: &str) {
    let shown = elements(s);
    let [_, y, _, height] = keyed(&shown, &format!("expand-{workspace}")).rect;
    let [_, bar_top, _, bar_height] = keyed(&shown, "page-header").rect;
    let [_, actions_top, _, _] = keyed(&shown, "floating").rect;
    assert!(
        y >= bar_top + bar_height && y + height <= actions_top,
        "{workspace} at {y} + {height} is covered by chrome ({bar_top} + {bar_height}, {actions_top})"
    );
}

#[test]
fn notification_cold_start_presents_loading_then_workspace() {
    let mut model = Model::new();
    model.load_setup();
    model.apply(Event::NotificationTapped(unknown_tap()));
    let app = app::demo_app().init(move || AppState::new(model, Backend::Recorded(Vec::new())));
    let mut s = stepper_for(app, PHONE, true);
    assert_frame(&mut s, "cold-01-opening", None);

    let (configured, mut visit) = alert("workspace-rune");
    let mut activation = None;
    s.update(|state, _| {
        state.model.remotes = configured.remotes;
        activation = Some(verifying(&mut state.model).0);
        state.flush();
    });
    let id = activation.expect("workspace activation");
    let other = visit.panes.workspaces.last().unwrap().clone();
    visit.panes.workspaces.splice(
        0..0,
        (0..15).map(|index| {
            let mut workspace = other.clone();
            workspace.workspace_id = format!("other-{index}");
            workspace.workspace_name = format!("Other workspace {index}");
            workspace
        }),
    );
    visit.destination = NotificationDestination::Workspace {
        workspace_id: Some("workspace-rune".into()),
    };
    s.update(move |state, tx| state.receive(Event::AlertVerified(id, Ok(visit)), tx));
    assert_frame(&mut s, "cold-02-target", Some(Page::Workspaces));
    workspace_clears_chrome(&s, "workspace-rune");
    assert!(offset(&s, "workspaces") > 300.0);
    assert!(
        s.state()
            .model
            .visit()
            .unwrap()
            .expanded
            .contains("workspace-rune")
    );
    let (_, mut top_visit) = alert("other-0");
    top_visit.destination = NotificationDestination::Workspace {
        workspace_id: Some("other-0".into()),
    };
    let mut activation = None;
    s.update(|state, _| {
        top_visit.panes = state.model.visit().unwrap().catalog.clone().unwrap();
        activation = Some(verifying(&mut state.model).0);
        state.flush();
    });
    let id = activation.expect("activation on the existing visit");
    s.update(move |state, tx| state.receive(Event::AlertVerified(id, Ok(top_visit)), tx));
    assert_frame(&mut s, "cold-03-first-row", Some(Page::Workspaces));
    workspace_clears_chrome(&s, "other-0");
    s.update(|state, _| assert!(state.back()));
    assert_frame(&mut s, "cold-04-back", Some(Page::Home));
}

#[test]
fn notification_replaces_an_old_tap_and_reveals_its_exact_message_in_the_first_chat_frame() {
    let mut s = scene("chat", PHONE, true, glass(true));
    record(&mut s);
    let old_channel = s
        .state()
        .model
        .chat
        .as_ref()
        .unwrap()
        .reader
        .selected
        .as_ref()
        .unwrap()
        .id
        .clone();
    let channel = fixtures::channels()
        .into_iter()
        .find(|channel| channel.id != old_channel)
        .unwrap();
    let mut activation = None;
    s.update(|state, _| {
        activation = Some(verifying(&mut state.model));
        state.flush();
    });
    let (first, old_cancel) = activation.take().expect("first activation");
    assert_frame(&mut s, "warm-01-opening", None);
    s.update(|state, _| {
        activation = Some(verifying(&mut state.model));
        state.flush();
    });
    let (second, _) = activation.expect("second activation");
    assert!(old_cancel.is_cancelled());
    let (_, mut retired) = alert("workspace-docs");
    retired.destination = NotificationDestination::Workspace {
        workspace_id: Some("workspace-docs".into()),
    };
    s.update(move |state, tx| state.receive(Event::AlertVerified(first, Ok(retired)), tx));
    assert_frame(&mut s, "warm-02-stale-result", None);

    let (_, mut visit) = alert("workspace-rune");
    visit.destination = NotificationDestination::Chat {
        workspace_id: "workspace-rune".into(),
        channel_id: channel.id.clone(),
        message_id: MessageId("message-7".into()),
        sequence: 7,
    };
    let mut catalog = None;
    s.update(|state, _| {
        state.model.apply(Event::AlertVerified(second, Ok(visit)));
        catalog = state
            .model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::ListChannels { generation, .. } => Some(generation),
                _ => None,
            });
        state.flush();
    });
    let catalog = catalog.expect("read target channels");
    assert_frame(&mut s, "warm-03-verifying-channel", None);
    let channels = fixtures::channels();
    s.update(move |state, tx| {
        state.receive(
            Event::Channels(
                catalog,
                Ok(ChannelPage {
                    channels,
                    next_after: None,
                }),
            ),
            tx,
        )
    });
    assert_frame(&mut s, "warm-04-verifying-message", None);

    let watch = s.state().model.chat.as_ref().unwrap().watching();
    let original = fixtures::messages().remove(0);
    let messages = (1..=35)
        .map(|sequence| {
            let mut message = original.clone();
            message.sequence = sequence;
            message.presentation.id = Some(MessageId(format!("message-{sequence}")));
            message.text = if sequence == 7 {
                "This is the notification target.".into()
            } else {
                format!("Message {sequence}")
            };
            message
        })
        .collect();
    let snapshot = HistoryPage {
        messages,
        next_before: None,
        next_after: None,
        cursor: ChannelCursor {
            channel_id: channel.id.clone(),
            sequence: 35,
        },
    };
    let append = |sequence| {
        let mut post = original.clone();
        post.author = "Fixture agent".into();
        post.sequence = sequence;
        post.presentation.author_identity = Some(bkpr_foreground_transport::AuthorIdentity {
            id: ParticipantId("fixture-agent".into()),
            kind: ParticipantKind::Agent,
            harness: None,
            model: None,
        });
        post.presentation.id = Some(MessageId(format!("message-{sequence}")));
        post.text = format!("Live message {sequence}");
        ChannelUpdate::Appended(HistoryPage {
            messages: vec![post],
            next_before: None,
            next_after: None,
            cursor: ChannelCursor {
                channel_id: channel.id.clone(),
                sequence,
            },
        })
    };
    let competing = append(36);
    s.update(move |state, tx| {
        state.receive(Event::Channel(watch, ChannelUpdate::Snapshot(snapshot)), tx)
    });
    assert_frame(&mut s, "warm-05-positioning-message", None);
    s.update(move |state, tx| {
        state.receive(Event::Channel(watch, ChannelUpdate::Current), tx);
        state.receive(Event::Channel(watch, competing), tx);
        state.receive(Event::HardwareKeyboard(true), tx);
        tx.animated();
    });
    assert_frame(&mut s, "warm-06-exact-message", Some(Page::Chat));
    let chat = s.state().model.chat.as_ref().unwrap();
    assert_eq!(&chat.reader.selected.as_ref().unwrap().id, &channel.id);
    let shown = elements(&s);
    let target = keyed(&shown, &crate::chat::post_key(7));
    let [top, bottom] = s.state().chat_band.get();
    assert!(
        target.rect[1] >= top - 1.0 && target.rect[1] + target.rect[3] <= bottom + 1.0,
        "target outside transcript in its first frame: {:?}, {top}..{bottom}",
        target.rect
    );
    assert_eq!(target.opacity, 1.0);
    assert_eq!(keyed(&shown, "message-36").opacity, 1.0);

    let reading = offset(&s, "transcript");
    let new = append(37);
    s.update(move |state, tx| state.receive(Event::Channel(watch, new), tx));
    assert_frame(&mut s, "warm-07-reading-target", Some(Page::Chat));
    assert!((offset(&s, "transcript") - reading).abs() < 1.0);
    assert!((keyed(&elements(&s), "message-7").rect[1] - target.rect[1]).abs() < 1.0);

    s.update(|state, _| state.chat(|chat, _| chat.load_latest()));
    s.step_frames(30).expect("reader returns to the end");
    let latest = offset(&s, "transcript");
    let live = append(38);
    s.update(move |state, tx| state.receive(Event::Channel(watch, live), tx));
    assert_frame(&mut s, "warm-08-live-arrival", Some(Page::Chat));
    let end = scroll_max(&s, "transcript");
    assert!(end > latest && offset(&s, "transcript") < end - 1.0);
    assert!(keyed(&elements(&s), "message-38").opacity < 0.9);
    s.step_frames(60).expect("live arrival settles");
    assert!((offset(&s, "transcript") - end).abs() < 1.0);

    s.update(|state, _| assert!(state.back()));
    assert_frame(&mut s, "warm-09-back", Some(Page::Workspaces));
}
