//! Recovery of a chat's reads, notification targets, posts and transfers, driven by the results
//! its commands would get.

use crate::chat::{CardContent, Chat, Place, Scroll, Status, card_key, post_key};
use crate::fixtures;
use crate::model::{Command, Event, Fault, FaultKind, UploadSource};
use bkpr_foreground_transport::{
    AttachmentDescriptor, AuthorityChanged, ChannelEntry, ChannelId, ChannelPage, ChannelUpdate,
    HistoryBound, HistoryPage, MessageRecipient, PostOutcome,
};
use bkpr_mobile_core::chat_draft::{Composer, Phase, Selection, Target};
use bkpr_mobile_core::chat_images::{Key, LoadError};
use bkpr_mobile_core::chat_reader::{ChatTarget, LookupState};
use bkpr_mobile_core::chat_widgets::{self, ScriptRequest};
use bkpr_protocol::channels::{
    AttachmentFile, AttachmentId, AttachmentMediaType, ChannelCursor, MessageId, ParticipantId,
    ParticipantKind,
};
use bkpr_widget_client::{Programs, Support, WIDGET_MIME};
use rune::FileHandle;
use std::ops::RangeInclusive;
use std::sync::Arc;

const GONE: &str = "Channel is no longer available.";

#[test]
fn recipient_names_are_scoped_to_the_current_membership_and_watch() {
    let addressed = |sequence| {
        let mut page = history(sequence..=sequence, None);
        page.messages[0].presentation.recipients = vec![MessageRecipient {
            id: ParticipantId("target-id".into()),
            name_at_commit: None,
            coordinator: false,
        }];
        page
    };
    let lookup = |commands: Vec<Command>| {
        commands.into_iter().find_map(|command| match command {
            Command::ChannelMembers {
                request,
                cancel,
                at,
            } if at.channel.id.as_ref() == "desk" => Some((request, cancel)),
            _ => None,
        })
    };
    let result = |request, name: &str| {
        Event::ChannelMembers(
            request,
            Some(vec![crate::fixtures::member(
                "target-id",
                name,
                ParticipantKind::Agent,
                None,
            )]),
        )
    };
    let id = ParticipantId("target-id".into());
    let mut reading = Reading::opening();
    assert!(lookup(reading.update(ChannelUpdate::Snapshot(addressed(1)))).is_none());
    let (initial, cancel_initial) = lookup(reading.update(ChannelUpdate::Current)).unwrap();
    assert!(
        reading.chat.live(),
        "the transcript doesn't wait on members"
    );
    let watch = reading.chat.watching();
    assert!(lookup(reading.apply(Event::ChannelRoster(watch + 1))).is_none());
    let (first, retired) = lookup(reading.apply(Event::ChannelRoster(watch))).unwrap();
    assert!(cancel_initial.is_cancelled());
    reading.apply(result(initial, "Before observer"));
    assert_eq!(reading.chat.member_name(&id), None);
    let follow_up = reading.update(ChannelUpdate::Appended(addressed(2)));
    assert!(lookup(follow_up).is_none());
    let (current, _) = lookup(reading.apply(Event::ChannelRoster(watch))).unwrap();
    assert!(retired.is_cancelled());
    reading.apply(result(first, "Stale"));
    assert_eq!(reading.chat.member_name(&id), None);
    reading.apply(result(current, "Current"));
    assert_eq!(reading.chat.member_name(&id), Some("Current"));
    assert!(lookup(reading.update(ChannelUpdate::Appended(addressed(3)))).is_none());

    let (closing, cancelled) = lookup(reading.apply(Event::ChannelRoster(watch))).unwrap();
    reading.chat.pause();
    assert!(cancelled.is_cancelled());
    reading.act(Chat::resume);
    reading.update(ChannelUpdate::Snapshot(addressed(3)));
    let new_watch = reading.chat.watching();
    assert!(lookup(reading.apply(Event::ChannelRoster(watch))).is_none());
    let (returning, _) = lookup(reading.apply(Event::ChannelRoster(new_watch))).unwrap();
    assert!(lookup(reading.update(ChannelUpdate::Current)).is_none());
    reading.apply(result(closing, "Old visit"));
    assert_eq!(reading.chat.member_name(&id), None);
    reading.apply(result(returning, "Returning"));
    assert_eq!(reading.chat.member_name(&id), Some("Returning"));
}

#[test]
fn an_open_member_picker_replaces_and_clears_a_model_without_relabelling_the_transcript() {
    use crate::chat::MemberList;
    let lookup = |commands: Vec<Command>| {
        commands.into_iter().find_map(|command| match command {
            Command::ChannelMembers { request, .. } => Some(request),
            _ => None,
        })
    };
    let messages = fixtures::editorial_messages();
    let author = messages[1].presentation.author_identity.as_ref().unwrap();
    let original = author.model.as_ref().unwrap();
    let mut member = fixtures::member(author.id.as_ref(), "Mira", ParticipantKind::Agent, None);
    member.model = Some(Arc::clone(original));

    let mut reading = Reading::opening();
    let watch = reading.chat.watching();
    let initial = lookup(reading.apply(Event::ChannelRoster(watch))).unwrap();
    let mut page = history(1..=1, None);
    let mut message = messages[1].clone();
    message.sequence = 1;
    page.messages = vec![message];
    reading.update(ChannelUpdate::Snapshot(page));
    reading.update(ChannelUpdate::Current);
    reading.apply(Event::ChannelMembers(initial, Some(vec![member.clone()])));
    assert!(lookup(reading.act(|chat, _| chat.want_members(true))).is_none());

    let replacement = Arc::new(bkpr_protocol::HarnessModel {
        id: "new-model".into(),
        label: None,
        ..(**original).clone()
    });
    for model in [Some(replacement), None] {
        let request =
            lookup(reading.apply(Event::ChannelRoster(watch))).expect("refreshes in place");
        member.model.clone_from(&model);
        reading.apply(Event::ChannelMembers(request, Some(vec![member.clone()])));
        let MemberList::Listed {
            members,
            models_current: true,
        } = reading.chat.member_list()
        else {
            panic!("picker lost its current roster");
        };
        assert_eq!(members[0].model, model);
        assert_eq!(members[0].binding, member.binding);
        let post = reading.chat.rows().next().unwrap();
        assert_eq!(
            post.author_identity.as_ref().unwrap().model.as_deref(),
            Some(original.as_ref())
        );
    }
}

#[test]
fn members_load_with_the_transcript_and_follow_reported_changes_while_open() {
    use crate::chat::MemberList;
    let lookup = |commands: Vec<Command>| {
        commands.into_iter().find_map(|command| match command {
            Command::ChannelMembers { request, .. } => Some(request),
            _ => None,
        })
    };
    let answer = |request, names: &[&str]| {
        let member = |name: &&str| fixtures::member(name, name, ParticipantKind::Agent, None);
        Event::ChannelMembers(request, Some(names.iter().map(member).collect()))
    };
    let shown = |chat: &Chat| -> Option<Vec<String>> {
        match chat.member_list() {
            MemberList::Listed { members, .. } => {
                let names = members.iter().map(|m| m.participant.display_name.clone());
                Some(names.collect())
            }
            _ => None,
        }
    };
    let open = |reading: &mut Reading| lookup(reading.act(|chat, _| chat.want_members(true)));
    let close = |reading: &mut Reading| lookup(reading.act(|chat, _| chat.want_members(false)));

    // An observed roster can already be ready by the time the first messages arrive.
    let mut reading = Reading::opening();
    let watch = reading.chat.watching();
    let first = lookup(reading.apply(Event::ChannelRoster(watch))).unwrap();
    reading.apply(answer(first, &["ren", "Mira"]));
    assert!(lookup(reading.update(ChannelUpdate::Snapshot(history(1..=1, None)))).is_none());
    assert!(lookup(reading.update(ChannelUpdate::Current)).is_none());
    assert_eq!(shown(&reading.chat).unwrap(), ["Mira", "ren"]);
    assert_eq!(open(&mut reading), None, "already populated");
    assert_eq!(shown(&reading.chat).unwrap(), ["Mira", "ren"]);

    // Without an observer, catch-up reads once and opening refreshes the visible rows.
    let mut reading = Reading::opening();
    reading.update(ChannelUpdate::Snapshot(history(1..=1, None)));
    let first = lookup(reading.update(ChannelUpdate::Current)).unwrap();
    assert!(matches!(reading.chat.member_list(), MemberList::Loading));
    assert_eq!(open(&mut reading), None, "one read at a time");
    reading.apply(answer(first, &["ren", "Mira"]));
    assert_eq!(shown(&reading.chat).unwrap(), ["Mira", "ren"]);
    assert_eq!(
        reading.chat.member_name(&ParticipantId("ren".into())),
        None,
        "it may have changed since"
    );
    assert_eq!(close(&mut reading), None);
    let again = open(&mut reading).expect("read again");
    // What was read stays in sight until then.
    assert_eq!(shown(&reading.chat).unwrap().len(), 2);
    reading.apply(Event::ChannelMembers(again, None));
    assert_eq!(shown(&reading.chat).unwrap().len(), 2);

    // One that does is asked after each change, only while the list is open.
    let watch = reading.chat.watching();
    let changed = lookup(reading.apply(Event::ChannelRoster(watch))).expect("follows a change");
    reading.apply(answer(changed, &["Sam"]));
    assert_eq!(shown(&reading.chat).unwrap(), ["Sam"]);
    assert_eq!(close(&mut reading), None);
    assert_eq!(open(&mut reading), None, "nothing changed");
    assert_eq!(close(&mut reading), None);
    assert_eq!(lookup(reading.apply(Event::ChannelRoster(watch))), None);
    assert!(open(&mut reading).is_some());

    // The first read failing says so and can be tried again.
    let mut reading = Reading::opening();
    reading.update(ChannelUpdate::Snapshot(history(1..=1, None)));
    let first = lookup(reading.update(ChannelUpdate::Current)).unwrap();
    reading.apply(Event::ChannelMembers(first, None));
    assert!(matches!(reading.chat.member_list(), MemberList::Failed));
    assert!(open(&mut reading).is_some());
}

#[test]
fn direct_transcripts_never_request_a_member_list() {
    let mut reading = Reading::new();
    let list = listed(&reading.act(Chat::enter), None);
    let mut page = channels(&["direct"], None);
    page.channels[0].direct = true;
    let watch = watched(&reading.apply(Event::Channels(list, Ok(page))), "direct");
    assert!(reading.apply(Event::ChannelRoster(watch)).is_empty());
    assert!(
        reading
            .update(ChannelUpdate::Snapshot(history(1..=1, None)))
            .is_empty()
    );
    assert!(reading.update(ChannelUpdate::Current).is_empty());
    assert!(reading.chat.live() && !reading.chat.lists_members());
}

fn channel(name: &str) -> ChannelEntry {
    ChannelEntry {
        workspace_id: "workspace-rune".into(),
        id: ChannelId(name.into()),
        name: format!("#{name}"),
        direct: false,
        can_post: true,
        open_questions: None,
    }
}

fn channels(names: &[&str], next_after: Option<&str>) -> ChannelPage {
    ChannelPage {
        channels: names.iter().map(|name| channel(name)).collect(),
        next_after: next_after.map(|name| ChannelId(name.into())),
    }
}

fn history(sequences: RangeInclusive<u64>, next_before: Option<u64>) -> HistoryPage {
    let sequence = *sequences.end();
    let messages = sequences
        .map(|sequence| {
            let mut message = fixtures::messages().remove(0);
            message.sequence = sequence;
            message.text = sequence.to_string();
            message.presentation.id = Some(MessageId(format!("message-{sequence}")));
            message
        })
        .collect();
    HistoryPage {
        messages,
        next_before,
        next_after: None,
        cursor: ChannelCursor {
            channel_id: ChannelId("desk".into()),
            sequence,
        },
    }
}

fn target(channel: &str, message: &str, sequence: u64) -> ChatTarget {
    ChatTarget {
        channel_id: channel.into(),
        message_id: message.into(),
        sequence,
    }
}

fn authority() -> Fault {
    Fault {
        message: "session changed".into(),
        kind: FaultKind::Authority,
    }
}

fn end_of(text: &str) -> Selection {
    let end = text.len() as i32;
    Selection {
        anchor: end,
        caret: end,
    }
}

fn warning(message: &str, retry: bool) -> Option<Status> {
    Some(Status::Warning(message.into(), retry))
}

/// The generation of the only command, which must read the channels after `after`.
fn listed(commands: &[Command], after: Option<&str>) -> u64 {
    match commands {
        [
            Command::ListChannels {
                generation,
                after: from,
                ..
            },
        ] if from.as_ref().map(AsRef::as_ref) == after => *generation,
        _ => panic!("expected to list the channels after {after:?}"),
    }
}

/// The generation of the only command, which must look for channel `id`.
fn sought(commands: &[Command], id: &str) -> u64 {
    match commands {
        [
            Command::FindChannel {
                generation,
                channel,
                ..
            },
        ] if channel.as_ref() == id => *generation,
        _ => panic!("expected to look for {id}"),
    }
}

/// The generation of the only command, which must watch channel `id`.
fn watched(commands: &[Command], id: &str) -> u64 {
    match commands {
        [Command::WatchChannel { at, generation, .. }] if at.channel.id.as_ref() == id => {
            *generation
        }
        _ => panic!("expected to watch {id}"),
    }
}

/// The generation of the only command, which must read history at `bound`.
fn read(commands: &[Command], bound: HistoryBound) -> u64 {
    match commands {
        [
            Command::History {
                generation,
                bound: at,
                ..
            },
        ] if *at == bound => *generation,
        _ => panic!("expected to read {bound:?}"),
    }
}

/// A chat whose reads each get a generation of their own.
struct Reading {
    chat: Chat,
    generation: u64,
}

impl Reading {
    fn new() -> Self {
        let place = Place {
            remote: "remote".into(),
            session: fixtures::catalog().session,
            session_name: "session".into(),
            workspace_id: "workspace-rune".into(),
            workspace_name: "rune".into(),
        };
        Self {
            chat: Chat::new(place, Composer::default()),
            generation: 0,
        }
    }

    /// A chat catching up with #desk, the only channel of a page others follow.
    fn opening() -> Self {
        let mut reading = Self::new();
        let list = listed(&reading.act(Chat::enter), None);
        let page = channels(&["desk"], Some("desk"));
        watched(&reading.apply(Event::Channels(list, Ok(page))), "desk");
        reading
    }

    /// A chat caught up with #desk, showing `page`.
    fn live(page: HistoryPage) -> Self {
        let mut reading = Self::opening();
        reading.update(ChannelUpdate::Snapshot(page));
        reading.update(ChannelUpdate::Current);
        assert!(reading.chat.live());
        reading
    }

    /// A chat entered from a notification, its channels still being read.
    fn pointed(target: ChatTarget) -> (Self, u64) {
        let mut reading = Self::new();
        let list = reading.act(|chat, generation| chat.enter_at(generation, target));
        let list = listed(&list, None);
        (reading, list)
    }

    /// A chat entered from a notification of a post in #desk, before any history arrived.
    fn pointed_at_post(message: &str, sequence: u64) -> Self {
        let (mut reading, list) = Self::pointed(target("desk", message, sequence));
        let page = channels(&["desk"], None);
        watched(&reading.apply(Event::Channels(list, Ok(page))), "desk");
        reading
    }

    fn act(&mut self, intent: impl FnOnce(&mut Chat, u64) -> Vec<Command>) -> Vec<Command> {
        self.generation += 1;
        intent(&mut self.chat, self.generation)
    }

    fn apply(&mut self, event: Event) -> Vec<Command> {
        self.act(|chat, generation| chat.apply(generation, event))
    }

    fn update(&mut self, update: ChannelUpdate) -> Vec<Command> {
        let watch = self.chat.watching();
        self.apply(Event::Channel(watch, update))
    }

    fn end_watch(&mut self, fault: Fault) {
        let watch = self.chat.watching();
        assert!(
            self.apply(Event::ChannelEnded(watch, Err(fault)))
                .is_empty()
        );
    }

    /// Start reading the page after the one of [`Self::opening`].
    fn list_more(&mut self) -> u64 {
        listed(&self.act(Chat::page_channels), Some("desk"))
    }

    fn fail_list(&mut self, list: u64, error: &str) {
        assert!(
            self.apply(Event::Channels(list, Err(Fault::other(error))))
                .is_empty()
        );
    }

    fn fail_history(&mut self, request: u64, error: &str) {
        assert!(
            self.apply(Event::History(request, Err(Fault::other(error))))
                .is_empty()
        );
    }

    fn shown(&self) -> Vec<u64> {
        self.chat.rows().map(|row| row.sequence).collect()
    }

    fn choices(&self) -> Vec<&str> {
        let channels = self.chat.reader.channels.as_ref().expect("channels");
        channels
            .choices()
            .map(|channel| channel.id.as_ref())
            .collect()
    }

    fn write(&mut self, text: &str) {
        self.chat.edit(text.into(), end_of(text));
    }
}

#[test]
fn a_paused_chat_keeps_edits_but_sends_nothing() {
    let mut reading = Reading::live(history(1..=1, None));
    reading.chat.pause();
    reading.write("新 candidate");
    assert_eq!(reading.chat.draft().unwrap().text, "新 candidate");
    assert!(reading.chat.send().is_empty());
    reading.write("new text");
    assert_eq!(reading.chat.draft().unwrap().text, "new text");
}

#[test]
fn a_refused_watch_keeps_the_transcript_and_retries_the_same_channel() {
    let mut reading = Reading::opening();
    reading.write("draft");
    reading.update(ChannelUpdate::Retrying);
    reading.update(ChannelUpdate::Snapshot(history(1..=3, None)));
    let resyncing = Status::Loading("Resyncing cached messages…");
    assert_eq!(reading.chat.status(), Some(resyncing));
    assert!(!reading.chat.live() && !reading.chat.can_send());

    reading.update(ChannelUpdate::Current);
    assert_eq!(reading.chat.status(), None);
    assert!(reading.chat.can_send());

    reading.end_watch(Fault::other("channel store busy"));
    assert_eq!(
        reading.chat.status(),
        warning("Live updates stopped: channel store busy", true)
    );
    assert!(!reading.chat.live() && !reading.chat.can_send());
    assert!(!reading.chat.authority_lost);
    assert_eq!(reading.shown(), [1, 2, 3]);
    watched(&reading.act(Chat::retry), "desk");
    assert_eq!(reading.shown(), [1, 2, 3]);
}

#[test]
fn coming_back_watches_again_after_listing_channels_failed() {
    let mut reading = Reading::live(history(1..=3, None));
    let list = reading.list_more();
    reading.fail_list(list, "catalog unavailable");
    let failed = warning("Channels unavailable: catalog unavailable", true);
    assert_eq!(reading.chat.status(), failed);

    reading.chat.pause();
    assert!(!reading.chat.live() && !reading.chat.can_send());
    watched(&reading.act(Chat::resume), "desk");
    assert_eq!(reading.shown(), [1, 2, 3]);
    assert_eq!(reading.chat.status(), failed);
    listed(&reading.act(Chat::retry), Some("desk"));
}

#[test]
fn followed_history_crosses_a_gap_and_pages_while_channels_are_listed() {
    let mut reading = Reading::live(history(1..=3, None));
    reading.list_more();
    reading.update(ChannelUpdate::Retrying);
    reading.update(ChannelUpdate::Snapshot(history(10..=12, Some(10))));
    reading.update(ChannelUpdate::Current);
    assert_eq!(reading.shown(), [10, 11, 12]);
    assert!(!reading.chat.may_load_newer());
    read(&reading.chat.load_older(), HistoryBound::Before(10));
    assert!(reading.chat.reader.catalog_lookup.pending());
}

#[test]
fn a_failed_jump_to_the_latest_post_is_forgotten_once_updates_catch_up() {
    let mut reading = Reading::live(history(1..=3, None));
    reading.update(ChannelUpdate::Appended(history(5..=5, None)));
    assert!(reading.chat.may_load_newer());
    let request = read(&reading.chat.load_latest(), HistoryBound::Latest);
    reading.fail_history(request, "latest page refused");
    assert_eq!(
        reading.chat.status(),
        warning("History unavailable: latest page refused", true)
    );

    reading.update(ChannelUpdate::Appended(history(4..=5, None)));
    assert!(!reading.chat.may_load_newer());
    assert_eq!(reading.chat.status(), None);
    assert_eq!(reading.shown(), [1, 2, 3, 4, 5]);
}

#[test]
fn replacing_the_history_keeps_an_unrelated_channel_failure() {
    let mut reading = Reading::live(history(3..=4, Some(3)));
    let list = reading.list_more();
    reading.fail_list(list, "catalog refused");
    let request = read(&reading.chat.load_older(), HistoryBound::Before(3));
    reading.fail_history(request, "older page refused");
    assert_eq!(
        reading.chat.status(),
        warning("History unavailable: older page refused", true)
    );

    reading.update(ChannelUpdate::Snapshot(history(10..=11, Some(10))));
    assert_eq!(
        reading.chat.status(),
        warning("Channels unavailable: catalog refused", true)
    );
    read(&reading.chat.load_older(), HistoryBound::Before(10));
}

#[test]
fn channels_can_still_be_listed_after_the_open_one_closed() {
    let mut reading = Reading::live(history(1..=3, None));
    let list = reading.list_more();
    reading.update(ChannelUpdate::Closed);
    assert_eq!(reading.chat.status(), warning(GONE, false));
    assert!(reading.chat.reader.catalog_lookup.pending());

    reading.fail_list(list, "catalog refused");
    assert_eq!(
        reading.chat.status(),
        warning("Channels unavailable: catalog refused", true)
    );
    assert!(reading.choices().is_empty());

    // The host may still list the closed channel for a moment.
    let list = listed(&reading.act(Chat::retry), Some("desk"));
    let page = channels(&["desk", "other"], None);
    assert!(reading.apply(Event::Channels(list, Ok(page))).is_empty());
    assert_eq!(reading.choices(), ["other"]);
    assert_eq!(reading.chat.channel_name(), "");
}

#[test]
fn a_closed_channel_takes_its_history_and_reads_with_it() {
    let mut reading = Reading::live(history(2..=3, Some(2)));
    reading.write("draft");
    let request = read(&reading.chat.load_older(), HistoryBound::Before(2));
    reading.update(ChannelUpdate::Retrying);
    reading.update(ChannelUpdate::Closed);
    let ended = |reading: &Reading| {
        assert_eq!(reading.chat.status(), warning(GONE, false));
        assert!(!reading.chat.live() && !reading.chat.can_send());
        assert!(reading.shown().is_empty() && reading.choices().is_empty());
        assert_eq!(reading.chat.channel_name(), "");
    };
    ended(&reading);
    let late = Event::History(request, Ok(history(1..=1, None)));
    assert!(reading.apply(late).is_empty());
    ended(&reading);
}

#[test]
fn only_the_current_watch_can_report_lost_authority() {
    // Also once its channel closed, or while it recovers with a read under way.
    for closed in [true, false] {
        let mut reading = Reading::live(history(2..=3, Some(2)));
        if closed {
            reading.update(ChannelUpdate::Closed);
            reading.end_watch(Fault::other("end of stream"));
            assert_eq!(reading.chat.status(), warning(GONE, false));
        } else {
            read(&reading.chat.load_older(), HistoryBound::Before(2));
            reading.update(ChannelUpdate::Retrying);
        }
        let other = reading.chat.watching() + 100;
        reading.apply(Event::ChannelEnded(other, Err(authority())));
        assert!(!reading.chat.authority_lost, "closed {closed}");
        reading.end_watch(authority());
        assert!(reading.chat.authority_lost, "closed {closed}");
    }
}

#[test]
fn a_history_retry_keeps_its_direction_while_the_watch_recovers() {
    let mut reading = Reading::live(history(3..=4, Some(3)));
    let request = read(&reading.chat.load_older(), HistoryBound::Before(3));
    reading.update(ChannelUpdate::Retrying);
    reading.fail_history(request, "older page refused");
    assert!(!reading.chat.live());
    let request = read(&reading.act(Chat::retry), HistoryBound::Before(3));
    reading.fail_history(request, "refused again");
    let failed = warning("History unavailable: refused again", true);
    assert_eq!(reading.chat.status(), failed);
    reading.update(ChannelUpdate::Current);
    assert!(reading.chat.live());
    assert_eq!(reading.chat.status(), failed);
}

#[test]
fn a_history_read_and_a_recovering_watch_finish_independently() {
    for current_first in [true, false] {
        let mut reading = Reading::live(history(3..=4, Some(3)));
        reading.write("unsent draft");
        assert!(reading.chat.can_send());
        let request = read(&reading.chat.load_older(), HistoryBound::Before(3));
        reading.update(ChannelUpdate::Retrying);
        reading.update(ChannelUpdate::Appended(history(5..=5, None)));
        let loading = Some(Status::Loading("Loading older messages…"));
        assert_eq!(reading.chat.status(), loading);
        assert!(!reading.chat.can_send());

        let older = Event::History(request, Ok(history(1..=2, None)));
        if current_first {
            reading.update(ChannelUpdate::Appended(history(6..=6, None)));
            assert!(!reading.chat.can_send());
            reading.update(ChannelUpdate::Current);
            assert!(reading.chat.live());
            assert_eq!(reading.chat.status(), loading);
            reading.apply(older);
        } else {
            reading.apply(older);
            let paused = Status::Offline("Cached · Updates paused");
            assert_eq!(reading.chat.status(), Some(paused));
            reading.update(ChannelUpdate::Appended(history(6..=6, None)));
            assert!(!reading.chat.can_send());
            reading.update(ChannelUpdate::Current);
        }
        assert_eq!(reading.chat.status(), None);
        assert!(reading.chat.can_send());
        assert_eq!(reading.shown(), [1, 2, 3, 4, 5, 6]);
    }
}

#[test]
fn a_notification_opens_its_channel_instead_of_the_first() {
    let (mut reading, list) = Reading::pointed(target("zebra", "message-9", 9));
    let page = channels(&["other", "zebra"], None);
    watched(&reading.apply(Event::Channels(list, Ok(page))), "zebra");
    assert!(reading.chat.reader.target.is_none());
    let message = reading.chat.reader.message_target.as_ref();
    assert_eq!(message, Some(&target("zebra", "message-9", 9)));
}

#[test]
fn a_notification_reveals_its_message_or_says_it_is_gone() {
    let mut reading = Reading::pointed_at_post("message-2", 2);
    let snapshot = ChannelUpdate::Snapshot(history(1..=3, None));
    assert!(reading.update(snapshot).is_empty());
    assert_eq!(reading.chat.scroll, Some(Scroll::Reveal(post_key(2))));
    assert!(!reading.chat.position.follows);
    assert!(reading.chat.reader.message_target.is_none());

    // Another message took its place in the channel.
    let mut reading = Reading::pointed_at_post("message-missing", 2);
    let snapshot = ChannelUpdate::Snapshot(history(1..=3, None));
    assert!(reading.update(snapshot).is_empty());
    reading.update(ChannelUpdate::Current);
    assert_eq!(
        reading.chat.status(),
        warning("That message is no longer available.", false)
    );
    assert_eq!(reading.chat.scroll, Some(Scroll::Latest));
    assert!(reading.chat.reader.message_target.is_none());
}

#[test]
fn a_notification_missing_from_an_empty_or_earlier_snapshot_checks_exact_history() {
    let mut empty = history(1..=1, None);
    empty.messages.clear();
    for messages in [empty.clone(), history(1..=3, None)] {
        let mut reading = Reading::pointed_at_post("message-7", 7);
        let commands = reading.update(ChannelUpdate::Snapshot(messages));
        let request = read(&commands, HistoryBound::After(6));
        assert!(
            reading
                .apply(Event::History(request, Ok(empty.clone())))
                .is_empty()
        );
        assert_eq!(
            reading.chat.status(),
            warning("That message is no longer available.", false)
        );
        assert!(reading.chat.reader.message_target.is_none());
    }
}

#[test]
fn a_notification_of_an_old_message_reads_straight_to_it() {
    let mut reading = Reading::pointed_at_post("message-2", 2);
    let commands = reading.update(ChannelUpdate::Snapshot(history(5..=6, Some(5))));
    let request = read(&commands, HistoryBound::After(1));
    let page = history(2..=4, Some(2));
    assert!(reading.apply(Event::History(request, Ok(page))).is_empty());
    assert_eq!(reading.chat.scroll, Some(Scroll::Reveal(post_key(2))));
    assert!(reading.chat.reader.message_target.is_none());
    assert_eq!(reading.shown(), [2, 3, 4]);
    assert_eq!(reading.chat.reader.history.older, Some(2));
    reading.update(ChannelUpdate::Current);
    assert!(reading.chat.may_load_newer());
}

#[test]
fn leaving_a_chat_forgets_what_a_notification_pointed_at() {
    // Its message could not be read.
    let mut reading = Reading::pointed_at_post("message-2", 2);
    let commands = reading.update(ChannelUpdate::Snapshot(history(5..=6, Some(5))));
    let request = read(&commands, HistoryBound::After(1));
    reading.fail_history(request, "history refused");
    let failed = warning("History unavailable: history refused", true);
    assert_eq!(reading.chat.status(), failed);
    reading.chat.leave();
    assert!(reading.chat.reader.message_target.is_none());
    assert!(matches!(
        reading.chat.reader.history_lookup,
        LookupState::Idle
    ));
    watched(&reading.act(Chat::enter), "desk");
    let snapshot = ChannelUpdate::Snapshot(history(5..=6, Some(5)));
    assert!(reading.update(snapshot).is_empty(), "still looks for it");

    // Its channel could not be read.
    let (mut reading, list) = Reading::pointed(target("target", "message-9", 9));
    let page = channels(&["other"], Some("other"));
    let find = sought(&reading.apply(Event::Channels(list, Ok(page))), "target");
    reading.apply(Event::ChannelFound(find, Err(Fault::other("refused"))));
    let failed = warning("Channel lookup failed: refused", true);
    assert_eq!(reading.chat.status(), failed);
    reading.chat.leave();
    assert!(reading.chat.reader.target.is_none());
    assert_eq!(reading.chat.status(), None);
    listed(&reading.act(Chat::enter), None);
}

#[test]
fn a_notification_finds_its_channel_beyond_the_listed_ones() {
    let find = || {
        let (mut reading, list) = Reading::pointed(target("target", "message-9", 9));
        let page = channels(&["other"], Some("other"));
        let find = sought(&reading.apply(Event::Channels(list, Ok(page))), "target");
        (reading, find)
    };
    let (mut reading, request) = find();
    let found = Event::ChannelFound(request, Ok(Some(channel("target"))));
    watched(&reading.apply(found), "target");
    assert!(reading.chat.reader.target.is_none());
    assert!(reading.chat.reader.message_target.is_some());
    let choose = |chat: &mut Chat, generation| chat.choose(generation, "other");
    watched(&reading.act(choose), "other");

    // A channel the user chooses meanwhile wins over a late answer.
    let (mut reading, request) = find();
    watched(&reading.act(choose), "other");
    assert!(reading.chat.reader.target.is_none());
    let late = Event::ChannelFound(request, Ok(Some(channel("target"))));
    assert!(reading.apply(late).is_empty());
    assert_eq!(reading.chat.channel_name(), "#other");

    let (mut reading, request) = find();
    assert!(
        reading
            .apply(Event::ChannelFound(request, Ok(None)))
            .is_empty()
    );
    assert!(reading.chat.reader.target.is_none());
    assert_eq!(
        reading.chat.status(),
        warning("Notification channel is no longer available.", false)
    );

    let (mut reading, request) = find();
    reading.apply(Event::ChannelFound(request, Err(authority())));
    assert!(reading.chat.authority_lost);
}

#[test]
fn a_notification_goes_on_after_the_app_was_away() {
    // While its channels were read, even if the app is paused twice.
    let (mut reading, stale) = Reading::pointed(target("target", "message-9", 9));
    reading.chat.pause();
    reading.chat.pause();
    let list = listed(&reading.act(Chat::resume), None);
    let page = || Ok(channels(&["other"], Some("other")));
    assert!(reading.apply(Event::Channels(stale, page())).is_empty());
    let stale = sought(&reading.apply(Event::Channels(list, page())), "target");

    // And while its own channel was sought.
    reading.chat.pause();
    assert!(reading.chat.reader.target.is_some());
    let find = sought(&reading.act(Chat::resume), "target");
    let found = |request| Event::ChannelFound(request, Ok(Some(channel("target"))));
    assert!(reading.apply(found(stale)).is_empty());
    watched(&reading.apply(found(find)), "target");
    let message = reading.chat.reader.message_target.as_ref();
    assert_eq!(message, Some(&target("target", "message-9", 9)));
}

#[test]
fn a_post_accepted_after_leaving_or_pausing_clears_its_draft() {
    let ends: [fn(&mut Chat); 2] = [Chat::leave, Chat::pause];
    for end in ends {
        let mut reading = Reading::live(history(1..=1, None));
        reading.write("one post");
        let commands = reading.chat.send();
        let [Command::Post { at, request, .. }] = commands.as_slice() else {
            panic!("expected one post");
        };
        end(&mut reading.chat);
        let accepted = PostOutcome::Accepted(Box::new(fixtures::messages().remove(0)));
        reading.chat.posted(*request, accepted);
        let target = Target::new(&at.session, &at.channel);
        let draft = reading.chat.composer.draft(target).expect("draft");
        assert!(matches!(draft.phase, Phase::Accepted));
        assert!(draft.text.is_empty());
    }
}

#[test]
fn an_accepted_post_clears_the_draft_without_bridging_a_history_gap() {
    let mut reading = Reading::live(history(1..=1, None));
    reading.write("one post");
    let commands = reading.chat.send();
    let [Command::Post { at, request, .. }] = commands.as_slice() else {
        panic!("expected one post");
    };
    let accepted = history(3..=3, None).messages.remove(0);
    reading
        .chat
        .posted(*request, PostOutcome::Accepted(Box::new(accepted)));
    let draft = reading
        .chat
        .composer
        .draft(Target::new(&at.session, &at.channel))
        .expect("draft");
    assert!(matches!(draft.phase, Phase::Accepted) && draft.text.is_empty());
    assert_eq!(
        reading
            .chat
            .rows()
            .map(|row| row.sequence)
            .collect::<Vec<_>>(),
        [1]
    );
    reading.update(ChannelUpdate::Appended(history(2..=3, None)));
    assert_eq!(
        reading
            .chat
            .rows()
            .map(|row| row.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
}

#[test]
fn an_accepted_post_retires_an_evicted_older_retry_before_the_watch_echo() {
    use bkpr_mobile_core::chat_history::{HISTORY_PAGES, LIVE_PAGE_ROWS};

    let first = 21;
    let size = LIVE_PAGE_ROWS as u64;
    let full = first + size * HISTORY_PAGES as u64 - 1;
    let mut reading = Reading::live(history(first..=first + size - 1, Some(first)));
    for page in 1..HISTORY_PAGES {
        let start = first + page as u64 * size;
        reading.update(ChannelUpdate::Appended(history(
            start..=(start + size - 1).min(full - 1),
            None,
        )));
    }

    reading.chat.position.follows = false;
    let request = read(&reading.chat.load_older(), HistoryBound::Before(first));
    reading.fail_history(request, "older page refused");
    let retry = warning("History unavailable: older page refused", true);
    assert_eq!(reading.chat.status(), retry);
    assert!(reading.chat.load_latest().is_empty());

    for (sequence, expected) in [(full, retry), (full + 1, None)] {
        reading.write("one post");
        let commands = reading.chat.send();
        let [Command::Post { request, .. }] = commands.as_slice() else {
            panic!("expected one post");
        };
        let accepted = history(sequence..=sequence, None).messages.remove(0);
        reading
            .chat
            .posted(*request, PostOutcome::Accepted(Box::new(accepted)));
        assert_eq!(
            reading.chat.rows().last().map(|row| row.sequence),
            Some(sequence)
        );
        assert_eq!(reading.chat.status(), expected);
    }
    reading.chat.position.follows = false;
    read(
        &reading.chat.load_older(),
        HistoryBound::Before(first + size),
    );
}

fn pick_text_file(reading: &mut Reading, request: i64) -> Vec<Command> {
    let file = FileHandle::from_bytes("notes.txt", b"notes".to_vec()).with_mime("text/plain");
    let file = Ok(Some(UploadSource::File(file)));
    reading.apply(Event::AttachmentPicked { request, file })
}

#[test]
fn a_picked_file_is_refused_once_the_draft_changed() {
    let mut reading = Reading::live(history(1..=1, None));
    let (request, _) = reading.chat.begin_pick().expect("a picker");
    assert!(!reading.chat.can_attach() && !reading.chat.can_send());
    // The same text again is still another draft than the one it was picked for.
    reading.write("temporary edit");
    reading.write("");
    assert!(pick_text_file(&mut reading, request).is_empty());
    assert_eq!(
        reading.chat.post_status().as_deref(),
        Some("Draft changed while choosing the attachment; choose it again.")
    );
    let text = reading.chat.draft().map(|draft| draft.text.as_str());
    assert_eq!(text.unwrap_or_default(), "");
    assert!(reading.chat.can_attach() && reading.chat.can_send());
}

#[test]
fn an_upload_finished_after_pausing_can_still_be_sent() {
    let mut reading = Reading::live(history(1..=1, None));
    let (request, _) = reading.chat.begin_pick().expect("a picker");
    let commands = pick_text_file(&mut reading, request);
    let [Command::Upload { at, request, .. }] = commands.as_slice() else {
        panic!("expected one upload");
    };
    let status = reading.chat.post_status();
    assert_eq!(status.as_deref(), Some("Uploading notes.txt…"));
    assert_eq!(reading.chat.selection, end_of("[File 1]"));
    assert!(!reading.chat.can_attach() && !reading.chat.can_send());

    reading.chat.pause();
    let uploaded = AttachmentDescriptor {
        id: AttachmentId("attachment-notes".into()),
        media_type: AttachmentMediaType::File,
        alt_text: None,
        byte_len: 5,
        file: Some(AttachmentFile {
            session_id: at.session.session_id.clone(),
            host_path: "/tmp/notes.txt".into(),
            display_name: "notes.txt".into(),
            mime_type: "text/plain".into(),
            sha256: "0".repeat(64),
            download_only: false,
        }),
    };
    reading.chat.uploaded(at, *request, Ok(uploaded.clone()));
    watched(&reading.act(Chat::resume), "desk");
    reading.update(ChannelUpdate::Current);
    let commands = reading.chat.send();
    let [Command::Post { post, .. }] = commands.as_slice() else {
        panic!("expected one post");
    };
    assert_eq!(post.text.as_str(), "[File 1]");
    assert_eq!(post.attachments, [uploaded]);
}

#[test]
fn a_password_visit_explains_why_it_attaches_nothing() {
    let mut reading = Reading::live(history(1..=1, None));
    reading.chat.password_visit = true;
    assert!(!reading.chat.can_attach());
    assert!(reading.chat.begin_pick().is_none());
    assert_eq!(
        reading.chat.post_status().as_deref(),
        Some("File attachments require a saved SSH key.")
    );
    assert!(reading.chat.can_send());
}

/// A live chat of the fixture posts, whose second one has the screenshot.
fn illustrated() -> Reading {
    let mut page = history(1..=3, None);
    page.messages = fixtures::messages();
    Reading::live(page)
}

#[test]
fn a_caption_keeps_an_open_preview_but_its_button_closes_it() {
    let mut reading = illustrated();
    let (post, image) = ("message-2", fixtures::SCREENSHOT);
    let commands = reading.chat.toggle_preview(post, image);
    assert!(matches!(commands[..], [Command::Image { .. }]));
    assert!(reading.chat.expanded.is_empty());

    assert!(reading.chat.reveal_preview(post, image).is_empty());
    let card = reading.chat.card_of(post, image).expect("card");
    assert_eq!(card.shows, CardContent::Preview);
    assert!(reading.chat.expanded.contains(&2));
    let reveal = Scroll::Reveal(card_key(post, image));
    assert_eq!(reading.chat.scroll, Some(reveal));

    reading.chat.toggle_preview(post, image);
    assert!(reading.chat.card.is_none());
}

#[test]
fn only_the_current_load_of_an_image_can_report_lost_authority() {
    let mut reading = illustrated();
    let key = Key::full("message-2", fixtures::SCREENSHOT);
    let load = |reading: &mut Reading| {
        let visit = reading.chat.reader.images.visit();
        let commands = reading.chat.image_seen(&key, 0, true, visit);
        let [Command::Image { attempt, .. }] = commands.as_slice() else {
            panic!("expected one image load");
        };
        *attempt
    };
    let lost = |attempt| {
        let error = AuthorityChanged("SSH host key pin mismatch").into();
        let error = LoadError::from_transport("image", error);
        Event::Image(key.clone(), attempt, Err(error))
    };
    let retired = load(&mut reading);
    reading.update(ChannelUpdate::Retrying);
    reading.update(ChannelUpdate::Current);
    let current = load(&mut reading);
    assert_ne!(retired, current);
    reading.apply(lost(retired));
    assert!(!reading.chat.authority_lost);
    assert!(reading.chat.image(&key).busy);
    reading.apply(lost(current));
    assert!(reading.chat.authority_lost);
}

/// A live chat whose only post shows the widget `card`, and where.
fn with_widget() -> (Reading, chat_widgets::Key) {
    let mut page = history(1..=1, None);
    page.messages[0].text = "![Pick one](attachment:card)".into();
    page.messages[0].attachments = vec![fixtures::attachment(
        "card",
        "card.psychoscript",
        WIDGET_MIME,
        9,
    )];
    page.messages[0].attachment_spans.clear();
    let key = chat_widgets::Key {
        post: "message-1".into(),
        slot: 0,
    };
    (Reading::live(page), key)
}

fn programs() -> Support {
    Support::Ready(Arc::new(Programs::new("/host".into(), None, None)))
}

/// Press Run at `key`, and return the read it asks for.
fn run_widget(reading: &mut Reading, key: &chat_widgets::Key) -> ScriptRequest {
    let commands = reading.act(|chat, _| chat.run_widget(key.clone(), &programs()));
    match commands.as_slice() {
        [Command::Script { at, request }] => {
            assert_eq!(at.channel.id.as_ref(), "desk");
            request.clone()
        }
        _ => panic!("expected to read one script"),
    }
}

#[test]
fn only_run_reads_a_widget_and_only_the_posted_file() {
    let (mut reading, key) = with_widget();
    let missing = reading.act(|chat, _| chat.run_widget(key.clone(), &Support::Missing));
    assert!(missing.is_empty());
    let elsewhere = chat_widgets::Key {
        slot: 1,
        ..key.clone()
    };
    let elsewhere = reading.act(|chat, _| chat.run_widget(elsewhere, &programs()));
    assert!(elsewhere.is_empty());

    let posted = (reading.chat.rows().next().unwrap().attachments[0].posted).clone();
    let request = run_widget(&mut reading, &key);
    assert_eq!(request.posted, posted);
    assert!(
        reading
            .apply(Event::Script(request.run, Ok("x".into())))
            .is_empty()
    );
    let loaded = reading.chat.widgets.take_loaded();
    assert_eq!(loaded, Some((request.run, "x".into())));
}

#[test]
fn a_widget_ends_with_what_the_reader_leaves() {
    type End = fn(&mut Reading);
    let ends: [(&str, End); 5] = [
        ("leave", |reading| reading.chat.leave()),
        ("background", |reading| reading.chat.pause()),
        ("closed", |reading| {
            reading.update(ChannelUpdate::Closed);
        }),
        ("notification", |reading| {
            let target = target("desk", "message-9", 9);
            reading.act(|chat, generation| chat.enter_at(generation, target));
        }),
        ("gone", |reading| {
            reading.update(ChannelUpdate::Snapshot(history(8..=9, None)));
        }),
    ];
    for (name, end) in ends {
        let (mut reading, key) = with_widget();
        let request = run_widget(&mut reading, &key);
        end(&mut reading);
        assert!(!reading.chat.widgets.has(request.run), "{name}");
        assert!(request.cancel.is_cancelled(), "{name}");
        reading.apply(Event::Script(request.run, Err(authority())));
        assert!(!reading.chat.authority_lost, "{name}");
    }
}

#[test]
fn a_running_widget_outlives_a_reconnect_and_reports_lost_authority() {
    let (mut reading, key) = with_widget();
    let request = run_widget(&mut reading, &key);
    reading.update(ChannelUpdate::Retrying);
    assert!(reading.chat.widgets.has(request.run));
    reading.apply(Event::Script(request.run, Err(authority())));
    assert!(reading.chat.authority_lost);
    assert!(!reading.chat.widgets.has(request.run));
}

#[path = "question_tests.rs"]
mod question_tests;
