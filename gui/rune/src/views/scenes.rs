//! Named demo states for headless `--scene` captures, one per page or dialog.

use crate::app::AppState;
use crate::chat::Scroll;
use crate::demo;
use crate::fixtures;
use crate::model::{Downloads, Event, HostKey, Modal, Occurrence};
use crate::notifications::Distributor;
use crate::views::chat::lists::Side;
use bkpr_foreground_transport::{
    ChannelId, ChannelUpdate, HistoryPage, MessageEntry, OpenQuestions, WorkspaceChannels,
};
use bkpr_mobile_core::chat_questions::Choice;
use bkpr_mobile_core::chat_widgets::Key;
use bkpr_mobile_core::push::{PushDestinationRow, PushHostRow, PushView};
use bkpr_protocol::channels::{ChannelCursor, MessageId, ParticipantId};
use bkpr_widget_client::{Programs, Support, WIDGET_MIME};
use rune::TextEdit;
use std::sync::Arc;

type Setup = fn(&mut AppState);

fn profile(s: &mut AppState) {
    s.act(|model| model.open_manage());
    s.model.can_save = true;
    s.model.edit_remote(None);
    s.address = TextEdit::new("tower.example.org:22");
    s.username = TextEdit::new("me");
    s.model.toggle_advanced();
}

fn session(s: &mut AppState) {
    let session = fixtures::sessions()[0].session_id.clone();
    s.act(|model| model.open_session(demo::HOST, &session, Some("workspace-rune")));
}

fn chat(s: &mut AppState) {
    session(s);
    s.act(|model| model.open_chat("workspace-rune"));
}

/// A list settled in place.
fn list(s: &mut AppState, side: Side) {
    s.show_list(Some(side));
    s.lists.land();
}

/// The short transcript with its members, in a workspace of many channels.
fn editorial(s: &mut AppState) {
    transcript(s, fixtures::editorial_messages());
    let chat = s.model.chat.as_mut().expect("demo chat");
    chat.show_members(fixtures::editorial_members());
    let channels = chat.reader.channels.as_mut().expect("demo channels");
    for name in fixtures::MORE_CHANNELS {
        let mut channel = channels.first.channels[0].clone();
        channel.id = ChannelId(format!("channel-{name}"));
        channel.name = format!("#{name}");
        channels.first.channels.push(channel);
    }
}

/// One post whose widgets can run, take a long label, start, or have failed. None has a process.
fn widgets(s: &mut AppState) {
    chat(s);
    let support = Support::Ready(Arc::new(Programs::new("/host".into(), None, None)));
    s.model.widget_support = support.clone();
    let labels = [
        "Pick a plan",
        "Weekly inverter availability by block, with outages and curtailment",
        "Starting",
        "Failed",
    ];
    let mut post = fixtures::messages().remove(0);
    post.sequence = 4;
    post.presentation.id = Some(MessageId("message-4".into()));
    post.text = labels
        .map(|label| format!("![{label}](attachment:card)"))
        .join("\n\n");
    let file = fixtures::attachment("card", "card.psychoscript", WIDGET_MIME, 9);
    post.attachments = vec![file.clone()];
    let Some(chat) = &s.model.chat else {
        return;
    };
    let Some(channel) = &chat.reader.selected else {
        return;
    };
    let page = HistoryPage {
        cursor: ChannelCursor {
            channel_id: channel.id.clone(),
            sequence: post.sequence,
        },
        messages: vec![post],
        next_before: None,
        next_after: None,
    };
    let watch = chat.watching();
    s.handle(Event::Channel(watch, ChannelUpdate::Appended(page)));
    let Some(chat) = &mut s.model.chat else {
        return;
    };
    for (slot, fails) in [(2, false), (3, true)] {
        let key = Key {
            post: "message-4".into(),
            slot,
        };
        let request = chat.widgets.start(key, &file.posted, &support);
        if let Some(request) = request.filter(|_| fails) {
            chat.widgets.failed(request.run, "it ran out of time");
        }
    }
}

fn transcript(s: &mut AppState, messages: Vec<MessageEntry>) {
    chat(s);
    let chat = s.model.chat.as_mut().expect("demo chat");
    chat.reader.history = Default::default();
    let channel_id = chat
        .reader
        .selected
        .as_ref()
        .expect("demo channel")
        .id
        .clone();
    let watch = chat.watching();
    let sequence = messages.last().expect("demo messages").sequence;
    s.handle(Event::Channel(
        watch,
        ChannelUpdate::Snapshot(HistoryPage {
            messages,
            next_before: None,
            next_after: None,
            cursor: ChannelCursor {
                channel_id,
                sequence,
            },
        }),
    ));
    s.handle(Event::Channel(watch, ChannelUpdate::Current));
}

/// A transcript with `count` forms waiting, the oldest of them `oldest`.
fn questions(s: &mut AppState, messages: Vec<MessageEntry>, count: u32, oldest: u64) {
    transcript(s, messages);
    let chat = s.model.chat.as_ref().expect("demo chat");
    let open = |count, oldest_sequence, needs_attention| OpenQuestions {
        count,
        oldest: MessageId(format!("message-{oldest_sequence}")),
        oldest_sequence,
        needs_attention,
    };
    let selected = chat.reader.selected.as_ref().expect("demo channel");
    let listed = chat.reader.channels.iter();
    let forms = listed
        .flat_map(|channels| channels.choices())
        .map(|channel| {
            let shown = channel.id == selected.id;
            let open = if shown {
                open(count, oldest, true)
            } else {
                open(1, 1, false)
            };
            (channel.id.clone(), open)
        })
        .collect();
    let watch = chat.watching();
    s.handle(Event::WorkspaceChannels(
        watch,
        Some(WorkspaceChannels {
            open_forms: forms,
            ..Default::default()
        }),
    ));
}

/// The first form filled in, with words of its own for one question.
fn filled(s: &mut AppState) {
    questions(s, fixtures::open_questions(), 3, 1);
    s.chat(|chat, _| {
        let mut choose = |question, choice| chat.choose_answer("message-1", question, &choice);
        let option = |label: &str| Choice::Option(label.into());
        choose("place", option("Above the composer"));
        choose("when", option("Link dropped"));
        choose("when", option("Delivery unknown"));
        choose("when", Choice::Other);
        chat.write_answer("message-1", "when", "Host restarting");
        chat.position.follows = false;
        chat.scroll = Some(Scroll::To(0.0));
        Vec::new()
    });
}

/// Scenes registered with Rune's snapshot runner.
pub const SCENES: &[(&str, Setup)] = &[
    ("home", |_| {}),
    ("manage", |s| s.act(|model| model.open_manage())),
    ("profile", profile),
    ("replace-profile", |s| {
        profile(s);
        s.act(|model| {
            model.modal = Some(Modal::ReplaceProfile {
                form: Occurrence::fresh(),
            });
        });
    }),
    ("settings", |s| s.act(|model| model.open_settings())),
    ("notifications", |s| {
        s.act(|model| model.open_settings());
        s.model.downloads = Some(Downloads {
            folder: "Work files".into(),
            system: true,
        });
        s.model.push.distributors = vec![Distributor {
            id: "io.heckel.ntfy".into(),
            label: "ntfy".into(),
            icon: None,
        }];
        s.model.push.pairing = Some(demo::HOST.into());
        s.model.push.view = PushView {
            supported: true,
            hosts_ready: true,
            hosts: vec![PushHostRow {
                id: demo::HOST.into(),
                label: "demo@demo.invalid:2222".into(),
                status: "Not paired on this device.".into(),
                show_devices: true,
                pairing: false,
                pair_label: "Pair",
                can_pair: true,
                destinations: vec![PushDestinationRow {
                    id: "destination".into(),
                    generation: 1,
                    label: "Tablet".into(),
                    state: "active".into(),
                    revocable: true,
                }],
            }],
            ..PushView::default()
        };
    }),
    ("consent", |s| {
        s.model.decision_notice = Some(
            "Coordinator decision unconfirmed: connection closed. Reconnect to check the current role before retrying.".into(),
        );
    }),
    ("verify", |s| {
        s.act(|model| model.open_manage());
        s.model.modal = Some(Modal::Verify {
            remote: demo::HOST.into(),
            key: HostKey {
                pin_line: fixtures::host().profile.pin_line().to_owned(),
                fingerprint: "SHA256:JjpNvkFIj7hyFLADIznbufDI2hTBbfzxMIS/PCVS7KU".into(),
            },
            form: Occurrence::fresh(),
        });
    }),
    ("password", |s| {
        s.act(|model| model.open_manage());
        s.model.modal = Some(Modal::Password {
            remote: demo::HOST.into(),
            install: false,
            form: Occurrence::fresh(),
        });
    }),
    ("workspaces", session),
    ("usage-details", |s| {
        session(s);
        s.act(|model| {
            model.open_usage(Some(0));
        });
    }),
    ("new-workspace", |s| {
        session(s);
        s.act(|model| model.open_new_workspace());
        s.workspace_name = TextEdit::new("release");
    }),
    ("pane", |s| {
        session(s);
        s.act(|model| model.open_pane("pane-shell"));
    }),
    ("chat", chat),
    ("chat-editorial", |s| {
        transcript(s, fixtures::editorial_messages())
    }),
    ("chat-recipients", |s| {
        transcript(s, fixtures::recipient_messages())
    }),
    ("chat-questions", |s| {
        questions(s, fixtures::open_questions(), 3, 1)
    }),
    ("chat-question-filled", filled),
    ("chat-questions-settled", |s| {
        questions(s, fixtures::settled_questions(), 1, 5)
    }),
    ("chat-question-lost", |s| {
        let form = fixtures::banner_form(1);
        let mut answer = fixtures::answering(2, &form, fixtures::banner_answers());
        answer.sequence = 9;
        transcript(s, vec![answer]);
        s.chat(|chat, _| chat.find_question("message-2"));
    }),
    ("chat-questions-channels", |s| {
        questions(s, fixtures::open_questions(), 3, 1);
        list(s, Side::Channels);
    }),
    ("chat-attachments", |s| {
        chat(s);
        s.chat(|chat, _| chat.toggle_attachments(2));
        s.type_draft("Looks good — shipping the glass pills.");
    }),
    ("chat-channels", |s| {
        chat(s);
        list(s, Side::Channels);
    }),
    ("chat-many-channels", |s| {
        editorial(s);
        list(s, Side::Channels);
    }),
    ("chat-members", |s| {
        editorial(s);
        list(s, Side::Members);
    }),
    ("chat-mention", |s| {
        editorial(s);
        s.type_draft("can you check this on a smaller phone?");
        s.composer.set_selection(0, 0);
        s.draft_selected();
        s.chat(|chat, _| {
            chat.mention(&ParticipantId("agent-3".into()));
            Vec::new()
        });
    }),
    ("chat-swipe", |s| {
        editorial(s);
        s.lists.hold(Side::Channels, 1.0);
    }),
    ("chat-widgets", widgets),
    ("settings-solid", |s| {
        s.model.appearance.glass = false;
        s.act(|model| model.open_settings());
    }),
    ("chat-solid", |s| {
        s.model.appearance.glass = false;
        chat(s);
        list(s, Side::Channels);
        s.model.show_toast("Message sent");
    }),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Backend;
    use crate::model::Page;

    #[test]
    fn every_scene_reaches_its_page() {
        let expected = [
            ("home", Page::Home),
            ("manage", Page::Manage),
            ("profile", Page::Profile),
            ("settings", Page::Settings),
            ("workspaces", Page::Workspaces),
            ("pane", Page::Pane),
            ("chat", Page::Chat),
            ("chat-widgets", Page::Chat),
        ];
        for (name, page) in expected {
            let (_, setup) = SCENES
                .iter()
                .find(|(scene, _)| *scene == name)
                .expect("scene");
            let mut state = AppState::new(demo::model(), Backend::Demo);
            setup(&mut state);
            assert_eq!(state.model.page, page, "{name}");
        }
    }
}
