//! Offline answers for the demo backend.
//!
//! Discovery, catalogs, usage and chat history return fixtures; a pane watch delivers the
//! fixture frame through the real scene encoder and decoder. Everything that would change a
//! host — input, posts, uploads, saves, workspace creation, key management and Coordinator
//! decisions — is refused, never simulated as delivered.

use crate::chat::now_ms;
use crate::fixtures;
use crate::identity::{DeviceKey, KeyError};
use crate::model::{Command, Discovery, Event, Fault, Model};
use bkpr_foreground_transport::{
    ChannelPage, ChannelUpdate, CreationOutcome, HistoryPage, PaneInputSubmitError, PaneScene,
    PostOutcome, QuestionOutcome,
};
use bkpr_mobile_core::chat_images::LoadError;
use bkpr_protocol::{channels::ChannelCursor, scene_wire};
use tokio::sync::oneshot;

const OFFLINE: &str = "the offline demo never contacts a host";

/// Fixture host ID of the demo.
pub const HOST: &str = "demo";

/// Events the demo backend reports for one command, in order.
pub fn answer(command: Command) -> Vec<Event> {
    match command {
        Command::LoadSetup => vec![
            Event::KeyCreatable(false),
            Event::Key(Ok(Some(DeviceKey {
                fingerprint: "SHA256:JjpNvkFIj7hyFLADIznbufDI2hTBbfzxMIS/PCVS7KU".into(),
                public_line: Some(
                    "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBOfflineDemoKeyNotOnAnyHost= bkpr-demo".into(),
                ),
            }))),
            Event::Hosts {
                hosts: Ok(vec![fixtures::host()]),
                writable: false,
            },
        ],
        Command::CreateKey => vec![Event::Key(Err(KeyError::Unavailable(OFFLINE.into())))],
        Command::ForgetKey => vec![Event::KeyForgotten(Err(OFFLINE.into()))],
        Command::Store { generation, .. } => vec![Event::Stored {
            generation,
            result: Err(OFFLINE.into()),
        }],
        Command::Probe {
            remote, generation, ..
        } => vec![Event::Probed {
            remote,
            generation,
            result: Err(OFFLINE.into()),
        }],
        Command::Connect {
            generation, host, ..
        } => vec![Event::Discovery {
            remote: host.id,
            generation,
            status: Discovery::Connected(fixtures::sessions()),
        }],
        Command::ListSessions { remote, generation } => vec![Event::Sessions {
            remote,
            generation,
            result: Ok(fixtures::sessions()),
        }],
        Command::Summary {
            remote,
            generation,
            session,
        } => vec![Event::Summary {
            remote,
            generation,
            result: if session.running {
                Ok(fixtures::catalog())
            } else {
                Err(Fault::other("Session is stopped"))
            },
            session_id: session.session_id,
        }],
        Command::OpenSession { generation, .. } => vec![Event::Catalog {
            generation,
            result: Ok(fixtures::catalog()),
        }],
        Command::ListManagedHarnesses { generation, .. } => vec![Event::ManagedHarnesses {
            generation,
            result: Err(Fault::other("The offline demo cannot check a host for managed harnesses.")),
        }],
        Command::CreateAgent { generation, .. } => vec![Event::Created {
            generation,
            outcome: CreationOutcome::Rejected("The offline demo does not start agents.".into()),
        }],
        Command::Create { generation, .. } => vec![Event::Created {
            generation,
            outcome: CreationOutcome::Rejected(
                "The offline demo does not create workspaces or shells.".into(),
            ),
        }],
        Command::WatchUsage { generation, .. } => vec![Event::Usage {
            generation,
            result: Ok(fixtures::usage(now_ms())),
        }],
        Command::WatchPane { generation, .. } => match fixture_scene() {
            Ok(scene) => vec![Event::Scene(generation, scene), Event::Running(generation, true)],
            Err(error) => vec![Event::PaneEnded(
                generation,
                Err(Fault::other(format!("{error:#}"))),
            )],
        },
        Command::PaneInput {
            generation, submit, ..
        } => vec![Event::InputRefused(
            generation,
            PaneInputSubmitError::NotReady,
            submit,
        )],
        Command::ListChannels { generation, .. } => vec![Event::Channels(
            generation,
            Ok(ChannelPage {
                channels: fixtures::channels(),
                next_after: None,
            }),
        )],
        Command::FindChannel { generation, .. } => vec![Event::ChannelFound(generation, Ok(None))],
        Command::WatchChannel { at, generation, .. } => {
            let messages = fixtures::messages();
            let sequence = messages.last().map_or(0, |message| message.sequence);
            vec![
                Event::Channel(
                    generation,
                    ChannelUpdate::Snapshot(HistoryPage {
                        messages,
                        next_before: None,
                        next_after: None,
                        cursor: ChannelCursor {
                            channel_id: at.channel.id,
                            sequence,
                        },
                    }),
                ),
                Event::ChannelRoster(generation),
                Event::Channel(generation, ChannelUpdate::Current),
            ]
        }
        Command::History { generation, .. } => {
            vec![Event::History(generation, Err(Fault::other(OFFLINE)))]
        }
        Command::ChannelMembers { request, .. } => {
            vec![Event::ChannelMembers(request, Some(fixtures::members()))]
        }
        Command::PickAttachment { request, .. } => vec![Event::AttachmentPicked {
            request,
            file: Err(OFFLINE.into()),
        }],
        Command::Upload { at, request, .. } => vec![Event::Uploaded {
            at,
            request,
            result: Err(Fault::other(OFFLINE)),
        }],
        Command::Post { at, request, .. } => vec![Event::Posted {
            remote: at.remote,
            request,
            outcome: PostOutcome::Rejected("the offline demo does not post".into()),
        }],
        Command::ResolveQuestion { at, request, .. } => vec![Event::QuestionResolved {
            remote: at.remote,
            request,
            outcome: QuestionOutcome::Rejected("the offline demo does not answer.".into()),
        }],
        Command::CheckQuestion { at, request, .. } => vec![Event::QuestionChecked {
            remote: at.remote,
            request,
            result: Err(Fault::other(OFFLINE)),
        }],
        Command::Image { key, attempt, .. } => {
            let result = if key.attachment == fixtures::SCREENSHOT {
                let (width, height, rgba) = fixtures::preview();
                Ok(Some(crate::worker::raster(width, height, rgba)))
            } else {
                Err(LoadError::permanent(OFFLINE))
            };
            vec![Event::Image(key, attempt, result)]
        }
        Command::Script { request, .. } => {
            vec![Event::Script(request.run, Err(Fault::other(OFFLINE)))]
        }
        Command::Save { request, .. } => vec![Event::Saved(request, Err(Fault::other(OFFLINE)))],
        Command::WatchApprovals {
            remote,
            generation,
            session,
        } => vec![Event::Approvals {
            remote,
            session_id: session.session_id,
            generation,
            approvals: Vec::new(),
        }],
        Command::Decide { .. } => vec![Event::Decided(Err(OFFLINE.into()))],
        Command::Disconnect(_)
        | Command::Viewport { .. }
        | Command::StopUsage
        | Command::StopPane
        | Command::StopChat
        | Command::StopApprovals { .. }
        | Command::StopAll
        | Command::FindWidgetPrograms
        | Command::SaveAppearance(_)
        | Command::ConfigureDownloads { .. }
        | Command::Clipboard { .. }
        | Command::Push(_)
        | Command::StopPush
        | Command::VerifyAlert { .. }
        | Command::PollPairing { .. }
        | Command::OpenDistributorListing
        | Command::Adopt { .. } => Vec::new(),
    }
}

/// Answer every queued command, including those the answers cause.
pub fn settle(model: &mut Model) {
    loop {
        let commands = model.take_commands();
        if commands.is_empty() {
            return;
        }
        for command in commands {
            for event in answer(command) {
                model.apply(event);
            }
        }
    }
}

/// The demo's starting state: its fixture remote connected with the running session attached.
pub fn model() -> Model {
    let mut model = Model::new();
    model.load_setup();
    settle(&mut model);
    model.toggle_connection(HOST, true);
    settle(&mut model);
    let session = fixtures::sessions()[0].session_id.clone();
    model.toggle_session(HOST, &session, true);
    settle(&mut model);
    model
}

/// The fixture frame as a full scene, encoded and decoded by the canonical scene codec.
pub fn fixture_scene() -> anyhow::Result<PaneScene> {
    let bytes = scene_wire::encode(&fixtures::terminal_frame(), 1, None, 1, &[])?;
    let scene = scene_wire::decode(&bytes)?;
    let (projected, _) = oneshot::channel();
    Ok(PaneScene {
        revision: scene.revision,
        scene,
        projected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Conn, Page};

    #[test]
    fn demo_reaches_every_page_without_delivering_mutations() {
        let mut model = model();
        assert!(matches!(
            model.remote(HOST).expect("remote").conn,
            Conn::Connected
        ));
        let session = fixtures::sessions()[0].session_id.clone();
        model.open_session(HOST, &session, Some("workspace-rune"));
        settle(&mut model);
        assert_eq!(model.page, Page::Workspaces);
        assert!(model.visit().expect("visit").catalog.is_some());
        model.open_pane("pane-shell");
        settle(&mut model);
        assert!(
            model
                .pane
                .as_ref()
                .expect("pane")
                .terminal
                .frame()
                .is_some()
        );
        model.back();
        model.open_chat("workspace-rune");
        settle(&mut model);
        let chat = model.chat.as_ref().expect("chat");
        assert_eq!(chat.rows().count(), 3);
        assert!(chat.live());
    }
}
