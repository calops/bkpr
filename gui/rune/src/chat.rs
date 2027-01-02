//! One workspace's chat: the shared reader, drafts and image store of `bkpr_mobile_core`, and
//! the transport commands their transitions need.
//!
//! What to read, retain, retry or refuse is decided by the shared state in `bkpr-mobile-core`;
//! this module only turns it into [`Command`]s and takes their [`Event`]s back.

use crate::markdown::Rich;
use crate::model::{ChannelRef, Command, Event, Fault, FaultKind, Occurrence, UploadSource};
use bkpr_foreground_transport::{
    AttachmentDescriptor, ChannelEntry, ChannelId, ChannelRosterEntry, ChannelUpdate, HistoryBound,
    MessageEntry, MessageId, OpenQuestions, PostOutcome, Question, QuestionDecision, QuestionForm,
    QuestionOutcome, QuestionStatus, SessionInfo, new_post_key,
};
use bkpr_mobile_core::chat_draft::{Composer, Draft, Phase, Selection, Target, UploadCompletion};
use bkpr_mobile_core::chat_history::{LiveBatch, LiveChange, Post, PostAttachment};
use bkpr_mobile_core::chat_images::{
    Cancellation, ImageState, Key, LoadError, StartRequest, Store, source_limit_status,
};
use bkpr_mobile_core::chat_markdown::ChatBlockKind;
use bkpr_mobile_core::chat_questions::{self, Blocked, Choice, FormDraft, FormPhase};
use bkpr_mobile_core::chat_reader::{
    self, CatalogLookup, CatalogNext, ChatTarget, LookupState, Retry, TargetStep, Visits,
    WatchState,
};
use bkpr_mobile_core::chat_widgets::{self, Widgets};
use bkpr_protocol::channels::{ParticipantId, ParticipantKind};
use bkpr_widget_client::Support;
use rune::{FileHandle, Pixels, TextEdit};
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

/// One projected post.
pub type Row = Post<Rich>;
/// Channels, history, live delivery and images of one workspace.
pub type Reader = chat_reader::Reader<Vec<Row>, Position, Store<Pixels>>;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Where the reader is in the transcript.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    /// Points scrolled from the first post.
    pub offset: f32,
    /// At the latest post, and staying there as posts arrive.
    pub follows: bool,
}

/// A widget to bring into view.
#[derive(Clone, Debug, PartialEq)]
pub struct Arriving {
    /// The widget.
    pub key: chat_widgets::Key,
    /// Height of its card's header as laid out, once it drew.
    pub header: Option<f32>,
    /// The height that header goes to: it can still be shrinking since Run.
    pub settled: Option<f32>,
    /// The scroll that began with the opening of its card.
    pub fit: Option<Fit>,
}

impl Arriving {
    fn new(key: chat_widgets::Key) -> Self {
        Self {
            key,
            header: None,
            settled: None,
            fit: None,
        }
    }
}

/// One scroll of a fixed distance that goes along with a card's height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    /// Points to scroll in all.
    pub distance: f32,
    /// How much of it is done, from 0 to 1.
    pub progress: f32,
    /// Heights of the card's body where it begins and ends.
    pub heights: [f32; 2],
    /// Where the top of the card was on screen as it began.
    pub top: f32,
    /// Where the last scroll put it.
    pub card: f32,
}

impl Fit {
    /// Scroll `distance` points, with the top of the card at `card` on screen, while the body goes
    /// from the first of `heights` to the second.
    pub fn new(distance: f32, heights: [f32; 2], card: f32) -> Self {
        Self {
            distance,
            progress: 0.0,
            heights,
            top: card,
            card,
        }
    }

    /// The body's opening is `progress` done, the top of the card at `card`, and the transcript at
    /// `offset` of `end`. Returns where to put it, which `end` can hold back for a while.
    pub fn go(&mut self, progress: f32, card: f32, [offset, end]: [f32; 2]) -> f32 {
        let missing = card - (self.top - self.distance * progress);
        let put = (offset + missing).min(end).max(0.0);
        self.progress = progress;
        self.card = card - (put - offset);
        put
    }

    /// The body now goes to another size, for which `needed` points are missing from where the
    /// card is. Go on from there, never back and never further than planned, which includes what
    /// the end held back so far.
    pub fn resized(
        &self,
        needed: f32,
        heights: [f32; 2],
        card: f32,
        [offset, end]: [f32; 2],
    ) -> Self {
        // Only the end of the transcript takes back what was scrolled.
        let from = if offset >= end - 0.5 { card } else { self.card };
        let needed = needed - (card - from);
        let left = from - (self.top - self.distance);
        let distance = if self.distance < 0.0 {
            needed.clamp(left.min(0.0), 0.0)
        } else {
            needed.clamp(0.0, left.max(0.0))
        };
        Self::new(distance, heights, from)
    }
}

impl Default for Position {
    fn default() -> Self {
        Self {
            offset: 0.0,
            follows: true,
        }
    }
}

/// A transcript movement the view performs once.
#[derive(Clone, Debug, PartialEq)]
pub enum Scroll {
    /// Show the latest post.
    Latest,
    /// Show this position again.
    To(f32),
    /// Bring the element with this key into view.
    Reveal(String),
    /// Bring the form of a post into view, and who asked with it where both fit.
    Form {
        /// Message ID.
        post: String,
        /// The post's place in the channel.
        sequence: u64,
    },
}

/// The attachment card whose lower part is open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Card {
    /// Message ID.
    pub post: String,
    /// Attachment ID.
    pub attachment: String,
    /// What it shows.
    pub shows: CardContent,
}

/// What an open attachment card shows below its details.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CardContent {
    /// The image itself, from the image store.
    Preview,
    /// A download in progress.
    Saving,
    /// Why the download failed.
    SaveFailed(String),
}

/// The image open in the full-screen viewer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Viewer {
    /// Which image.
    pub key: Key,
    /// File name.
    pub title: String,
    /// The sender's description, or the file name without one.
    pub fallback: String,
}

/// What the status pill under the channel bar reports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    /// Reading.
    Loading(&'static str),
    /// A failure, and whether it can be retried.
    Warning(String, bool),
    /// Not receiving updates.
    Offline(&'static str),
    /// The channel accepts no posts from here.
    ReadOnly,
}

/// The draft state an attachment pick started from.
struct Pick {
    request: i64,
    /// Closes the picker, or stops it copying, once nothing waits for its answer.
    _cancel: CancelOnDrop,
    channel: ChannelId,
    caret: i32,
    revision: u64,
}

struct Upload {
    request: Occurrence,
    marker: u64,
    cancel: CancelOnDrop,
}

struct PostAttempt {
    request: Occurrence,
    cancel: CancelOnDrop,
}

/// One attempt to answer or dismiss a form, or the read that finds out what became of it.
struct FormAttempt {
    request: Occurrence,
    at: ChannelRef,
    post: MessageId,
    /// Dispatch can still be stopped by this, while nothing reads the form yet.
    cancel: Option<CancelOnDrop>,
}

/// Cancels work when what waits for it goes, whichever way that happens.
struct CancelOnDrop(Cancellation);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The download behind a [`CardContent::Saving`] card.
struct Download {
    request: Occurrence,
    /// Stops what has not been handed to the platform yet.
    _cancel: CancelOnDrop,
}

/// A history request unlike any other of this process, so a late answer names no read of another
/// channel or visit.
fn history_request() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The workspace a chat belongs to.
#[derive(Clone, Debug)]
pub struct Place {
    /// Remote ID.
    pub remote: String,
    /// Exact session runtime.
    pub session: SessionInfo,
    /// Session name.
    pub session_name: String,
    /// Workspace ID.
    pub workspace_id: String,
    /// Workspace name.
    pub workspace_name: String,
}

/// An edit that a draft refused. What was sent for before a frame showed what it left was meant for
/// other text.
struct Refusal {
    /// Why, until something else takes its place after it was shown.
    message: Option<String>,
    /// When a frame first showed the message with the draft.
    shown: Cell<Option<Instant>>,
}

/// How current the channel's members are.
#[derive(Default)]
enum Roster {
    /// Nothing reports when they change.
    #[default]
    NoObserver,
    /// They changed, or were never read.
    Unread,
    Reading {
        request: Occurrence,
        /// A later change will be reported.
        observed: bool,
        _cancel: CancelOnDrop,
    },
    Read {
        observed: bool,
    },
    Failed {
        observed: bool,
    },
}

/// The members of the watched channel.
#[derive(Default)]
struct Members {
    roster: Roster,
    /// What the last read found, in display order. It stays while they are read again.
    listed: Option<Vec<ChannelRosterEntry>>,
    /// The reader is looking at the list.
    wanted: bool,
}

/// What the list of members shows.
pub enum MemberList<'a> {
    /// They are still to be read.
    Loading,
    /// They could not be read.
    Failed,
    /// The current or last successful roster, in display order.
    Listed {
        /// The user, those with a role, then the others, each group by name.
        members: &'a [ChannelRosterEntry],
        /// Whether the listed models may be displayed. Names and mention bindings stay
        /// available during a refresh, but a model is hidden once its read is invalidated.
        models_current: bool,
    },
}

/// Whether a post can mention `member` now.
pub fn mentionable(member: &ChannelRosterEntry) -> bool {
    member.participant.kind == ParticipantKind::User || member.binding.is_some()
}

fn sort_members(members: &mut [ChannelRosterEntry]) {
    members.sort_by_cached_key(|member| {
        let rank = match (member.participant.kind, &member.role) {
            (ParticipantKind::User, _) => 0,
            (_, Some(_)) => 1,
            _ => 2,
        };
        let person = &member.participant;
        (rank, person.display_name.to_lowercase(), person.id.clone())
    });
}

fn needs_member_names(post: &MessageEntry) -> bool {
    post.presentation
        .recipients
        .iter()
        .any(|recipient| recipient.name_at_commit.is_none())
}

/// One workspace's chat, with the drafts of every channel of its remote.
pub struct Chat {
    /// Its workspace.
    pub place: Place,
    /// This visit to it, from opening its page to leaving it.
    pub occurrence: Occurrence,
    /// Connected with a visit-only password: attachments are refused.
    pub password_visit: bool,
    /// Channels, history and images.
    pub reader: Reader,
    /// Unsent drafts.
    pub composer: Composer,
    /// Where the reader is.
    pub position: Position,
    /// Movement the view has not performed yet.
    pub scroll: Option<Scroll>,
    /// Sequences of the posts whose attachments are listed.
    pub expanded: BTreeSet<u64>,
    /// The open attachment card.
    pub card: Option<Card>,
    /// The image viewer.
    pub viewer: Option<Viewer>,
    /// The widgets the reader started. The app runs exactly these.
    pub widgets: Widgets,
    /// The widget the reader just ran, to be brought into view as its card opens. The app forgets
    /// it as soon as the reader does anything else.
    pub arriving: Option<Arriving>,
    /// The chat was at its end when a widget was run or stopped there, and hasn't left it since:
    /// it doesn't follow later posts, but there is nothing to jump to either.
    pub rests_at_end: bool,
    /// A notice for the app toast.
    pub toast: Option<String>,
    /// Draft text and selection the editor must take over.
    pub restore: Option<(String, Selection)>,
    /// The editor's current selection.
    pub selection: Selection,
    /// The editor of the selected draft, lent only while a change runs and only if it has focus
    /// or an unfinished word.
    pub editor: Option<TextEdit>,
    /// Authority changed; the model retires the remote.
    pub authority_lost: bool,
    notice: Option<String>,
    /// The last edit the open draft refused.
    refusal: Option<Refusal>,
    pick: Option<Pick>,
    upload: Option<Upload>,
    /// An upload staged while disconnected, for when the channel is live again.
    waiting: Option<Command>,
    post: Option<PostAttempt>,
    /// Attempts at forms whose outcome is awaited. Like `post` they outlive the visit.
    attempts: Vec<FormAttempt>,
    /// The answer, by message ID, whose form the chat looks for.
    seeking: Option<String>,
    /// Answers whose form could not be reached, by message ID. They show their own details.
    unreachable: HashSet<String>,
    download: Option<Download>,
    /// Bound and last shown post of the history read in flight, `history_request`.
    reading: Option<(HistoryBound, u64)>,
    /// Purpose of the catalog read in flight, and whether it reads the first page.
    listing: Option<(CatalogLookup, bool)>,
    catalog_generation: u64,
    watch_generation: u64,
    history_request: u64,
    members: Members,
    /// Channels visited in the remote's other workspaces.
    visits: Visits,
}

impl Chat {
    /// A chat continuing the remote's `composer`; nothing is read until [`Chat::enter`].
    pub fn new(place: Place, composer: Composer) -> Self {
        Self {
            place,
            occurrence: Occurrence::fresh(),
            password_visit: false,
            reader: Reader::default(),
            composer,
            position: Position::default(),
            scroll: None,
            expanded: BTreeSet::new(),
            card: None,
            viewer: None,
            widgets: Widgets::default(),
            arriving: None,
            rests_at_end: false,
            toast: None,
            restore: None,
            selection: Selection::default(),
            editor: None,
            authority_lost: false,
            notice: None,
            refusal: None,
            pick: None,
            upload: None,
            waiting: None,
            post: None,
            attempts: Vec::new(),
            seeking: None,
            unreachable: HashSet::new(),
            download: None,
            reading: None,
            listing: None,
            catalog_generation: 0,
            watch_generation: 0,
            history_request: 0,
            members: Members::default(),
            visits: Visits::default(),
        }
    }

    // ---- what the view shows ----------------------------------------------------------------

    /// Shown posts, oldest first.
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.reader.history.pages.iter().flat_map(|page| &page.rows)
    }

    /// Whether the widget at `key` is still to come into view.
    pub fn awaits(&self, key: &chat_widgets::Key) -> bool {
        (self.arriving.as_ref()).is_some_and(|arriving| arriving.key == *key)
    }

    /// The current channel member name for this exact ID, if observed.
    pub(crate) fn member_name(&self, id: &ParticipantId) -> Option<&str> {
        let listed = (self.members.listed.as_ref())
            .filter(|_| matches!(self.members.roster, Roster::Read { observed: true }))?;
        let member = listed.iter().find(|entry| entry.participant.id == *id)?;
        Some(&member.participant.display_name)
    }

    /// Whether the selected channel has a list of members to show.
    pub fn lists_members(&self) -> bool {
        (self.reader.selected.as_ref()).is_some_and(|channel| !channel.direct)
    }

    /// What the list of members shows.
    pub fn member_list(&self) -> MemberList<'_> {
        match (&self.members.listed, &self.members.roster) {
            (Some(members), roster) => MemberList::Listed {
                members,
                models_current: matches!(roster, Roster::Read { .. }),
            },
            (None, Roster::Failed { .. }) => MemberList::Failed,
            (None, _) => MemberList::Loading,
        }
    }

    /// Take `members` as if they had just been read.
    pub(crate) fn show_members(&mut self, mut members: Vec<ChannelRosterEntry>) {
        sort_members(&mut members);
        self.members.listed = Some(members);
        self.members.roster = Roster::Read { observed: true };
    }

    /// Whether the list of members is open.
    pub(crate) fn wants_members(&self) -> bool {
        self.members.wanted
    }

    /// The reader opened the list of members or closed it. While it is open it follows every
    /// reported change; opening it reads again what nothing reports on, or what failed.
    pub fn want_members(&mut self, wanted: bool) -> Vec<Command> {
        self.members.wanted = wanted;
        if !wanted {
            return Vec::new();
        }
        match self.members.roster {
            Roster::Read { observed: false } | Roster::Failed { observed: false } => {
                self.members.roster = Roster::NoObserver;
            }
            Roster::Failed { observed: true } => self.members.roster = Roster::Unread,
            _ => {}
        }
        self.read_members(false).into_iter().collect()
    }

    /// Populate the picker with the transcript. Once populated, refresh invalidated names
    /// when a recipient or the open list needs them.
    fn read_members(&mut self, named: bool) -> Option<Command> {
        let observed = match self.members.roster {
            Roster::Unread if self.members.listed.is_none() || named || self.members.wanted => true,
            Roster::NoObserver => false,
            _ => return None,
        };
        // The roster subscription may be ready before history. Without its signal use
        // the transcript's first Current instead; neither lane waits for the other.
        let opening = observed && matches!(self.reader.watch, WatchState::Opening);
        if !(opening || self.live()) || !self.lists_members() {
            return None;
        }
        let at = self.channel_ref()?;
        let request = Occurrence::fresh();
        let cancel = Cancellation::new();
        self.members.roster = Roster::Reading {
            request,
            observed,
            _cancel: CancelOnDrop(cancel.clone()),
        };
        Some(Command::ChannelMembers {
            at,
            request,
            cancel,
        })
    }

    fn retained_need_member_names(&self) -> bool {
        matches!(self.members.roster, Roster::Unread)
            && self.members.listed.is_some()
            && self.rows().any(|post| {
                post.recipients
                    .iter()
                    .any(|recipient| recipient.name_at_commit.is_none())
            })
    }

    /// The selected channel's name, or empty.
    pub fn channel_name(&self) -> &str {
        self.reader
            .selected
            .as_ref()
            .map_or("", |channel| channel.name.as_str())
    }

    /// Whether the watch is caught up; actions on the channel need it.
    pub fn live(&self) -> bool {
        matches!(self.reader.watch, WatchState::Current)
    }

    /// A caught-up transcript can receive new tail posts, not a notification's history lookup.
    pub(crate) fn takes_arrivals(&self) -> bool {
        self.live() && self.reader.target.is_none() && self.reader.message_target.is_none()
    }

    /// Whether the selected channel accepts posts.
    pub fn writable(&self) -> bool {
        self.target().is_some()
    }

    fn target(&self) -> Option<Target<'_>> {
        writable_target(&self.place.session, self.reader.selected.as_ref())
    }

    /// The selected channel's draft.
    pub fn draft(&self) -> Option<&Draft> {
        self.composer.draft(self.target()?)
    }

    /// Whether the draft text may change.
    pub fn editable(&self) -> bool {
        self.writable() && self.draft().is_none_or(Draft::editable)
    }

    /// Whether a draft with content can be sent now.
    pub fn can_send(&self) -> bool {
        self.live()
            && self.editable()
            && self.composer.sending().is_none()
            && self.pick.is_none()
            && !self.draft().is_some_and(Draft::is_uploading)
    }

    /// Whether a file can be attached now.
    pub fn can_attach(&self) -> bool {
        self.live()
            && !self.password_visit
            && self.pick.is_none()
            && self
                .target()
                .is_some_and(|target| self.composer.can_upload(target))
    }

    /// Whether only discarding the draft is left, after an unconfirmed delivery.
    pub fn can_discard(&self) -> bool {
        self.draft()
            .is_some_and(|draft| matches!(draft.phase, Phase::Unknown))
    }

    /// The line above the composer.
    pub fn post_status(&self) -> Option<String> {
        const PASSWORD: &str = "File attachments require a saved SSH key.";
        let refusal = (self.refusal.as_ref()).and_then(|refusal| refusal.message.as_ref());
        if let Some(notice) = refusal.or(self.notice.as_ref()) {
            return Some(notice.clone());
        }
        let status = self.draft().map(Draft::status).unwrap_or_default();
        match (status.is_empty(), self.password_visit) {
            (true, false) => None,
            (true, true) => Some(PASSWORD.into()),
            (false, false) => Some(status),
            (false, true) => Some(format!("{status} · {PASSWORD}")),
        }
    }

    /// What the status pill reports, if anything.
    pub fn status(&self) -> Option<Status> {
        let cached = !self.live() && self.reader.history.loaded;
        if let Some((error, retry)) = self.reader.failure() {
            Some(Status::Warning(error.to_owned(), retry))
        } else if self.reader.history_busy() || self.reader.catalog_lookup.pending() {
            Some(Status::Loading(match self.reading {
                Some((HistoryBound::Before(_), _)) => "Loading older messages…",
                Some((HistoryBound::Latest, _)) => "Loading newer messages…",
                _ if cached => "Resyncing cached messages…",
                _ => "Loading messages…",
            }))
        } else if self.reader.selected.is_none() {
            None
        } else if !self.live() {
            Some(Status::Offline(if cached {
                "Cached · Updates paused"
            } else {
                "Updates paused"
            }))
        } else if !self.writable() {
            Some(Status::ReadOnly)
        } else {
            None
        }
    }

    /// The sentence shown instead of posts, once it is known that there are none.
    pub fn empty(&self) -> Option<String> {
        let reader = &self.reader;
        let busy = reader.history_busy() || reader.catalog_lookup.pending();
        if !reader.history.pages.is_empty()
            || reader.failure().is_some()
            || (busy && !reader.history.loaded && !self.live())
        {
            return None;
        }
        Some(match &reader.selected {
            Some(channel) => format!("No messages in {} yet.", channel.name),
            None => "No accessible channels in this workspace.".into(),
        })
    }

    /// State of an attachment's image.
    pub fn image(&self, key: &Key) -> ImageState<Pixels> {
        self.reader.images.state(key)
    }

    /// An attachment of a shown post.
    pub fn attachment(&self, post: &str, id: &str) -> Option<&PostAttachment> {
        self.rows()
            .find(|row| row.id == post)?
            .attachments
            .iter()
            .find(|attachment| attachment.id == id)
    }

    pub(crate) fn channel_ref(&self) -> Option<ChannelRef> {
        Some(ChannelRef {
            remote: self.place.remote.clone(),
            session: self.place.session.clone(),
            channel: self.reader.selected.clone()?,
        })
    }

    // ---- entering and leaving ---------------------------------------------------------------

    /// Show the chat: read its channels, or watch the selected one again.
    pub fn enter(&mut self, generation: u64) -> Vec<Command> {
        self.restore_text(None);
        if self.reader.channels.is_none() {
            return self.list(generation, CatalogLookup::Initial);
        }
        if self.reader.selected.is_some() {
            self.scroll = Some(self.saved_scroll());
            return self.watch(generation);
        }
        if self.reader.target.is_some() {
            return self.find_target(generation);
        }
        self.list(generation, CatalogLookup::Initial)
    }

    /// Replace the reader, preserving the remote's drafts and their exact pending post receipt.
    pub(crate) fn reset(&mut self, place: Place) {
        self.cancel_post();
        self.composer.cancel_uploading(None);
        let composer = std::mem::take(&mut self.composer);
        let post = self.post.take();
        let attempts = std::mem::take(&mut self.attempts);
        let mut visits = std::mem::take(&mut self.visits);
        let visited = self.reader.take_visited();
        visits.keep(
            &self.place.session.session_id,
            &self.place.workspace_id,
            visited,
        );
        let visited = visits.take(&place.session.session_id, &place.workspace_id);
        *self = Self {
            password_visit: self.password_visit,
            post,
            attempts,
            visits,
            reader: Reader::returning(visited),
            ..Self::new(place, composer)
        };
    }

    /// Show the message a notification points at.
    pub fn enter_at(&mut self, generation: u64, target: ChatTarget) -> Vec<Command> {
        self.reset(self.place.clone());
        self.reader.target = Some(target);
        self.enter(generation)
    }

    /// Leave the chat, keeping channels, posts and drafts for the next visit.
    pub fn leave(&mut self) {
        self.finish_word();
        self.cancel_post();
        self.cancel_uploads();
        self.pick = None;
        self.stop_reading();
        self.reader.images.retain();
        self.viewer = None;
        self.expanded.clear();
        self.end_refusal_message();
        self.notice = None;
        self.forget_seek();
        if self.reader.channels.is_some() {
            self.reader.retain();
        } else {
            self.reader = Reader::returning(self.reader.take_visited());
        }
    }

    /// The app went to the background: stop transfers and updates. A picker may stay open.
    pub fn pause(&mut self) {
        self.cancel_post();
        if let Some(upload) = &self.upload {
            upload.cancel.0.cancel();
        }
        self.stop_reading();
        self.reader.images.pause_loading();
        if self.reader.watch.active() {
            self.reader.watch = WatchState::Stopped;
        }
        self.reader.cancel_pending_lookups();
    }

    /// The app came back.
    pub fn resume(&mut self, generation: u64) -> Vec<Command> {
        if self.reader.channels.is_none() {
            self.list(generation, CatalogLookup::Initial)
        } else if self.reader.selected.is_some() {
            self.watch(generation)
        } else if self.reader.target.is_some() {
            self.find_target(generation)
        } else {
            Vec::new()
        }
    }

    fn stop_reading(&mut self) {
        self.reading = None;
        self.listing = None;
        self.watch_generation = 0;
        self.history_request = 0;
        self.forget_members();
        self.catalog_generation = 0;
        self.close_card();
        self.widgets.clear();
    }

    /// The watch that reported on the members is over.
    fn forget_members(&mut self) {
        self.members = Members {
            wanted: self.members.wanted,
            ..Members::default()
        };
    }

    fn saved_scroll(&self) -> Scroll {
        if self.position.follows {
            Scroll::Latest
        } else {
            Scroll::To(self.position.offset)
        }
    }

    // ---- channels ---------------------------------------------------------------------------

    fn list(&mut self, generation: u64, lookup: CatalogLookup) -> Vec<Command> {
        if self.reader.catalog_lookup.pending() {
            return Vec::new();
        }
        let after = match (lookup, &self.reader.channels) {
            (CatalogLookup::Initial, _) => None,
            (_, Some(channels)) => channels.current().next_after.clone(),
            (_, None) => return Vec::new(),
        };
        self.reader.catalog_lookup = LookupState::Pending;
        self.catalog_generation = generation;
        self.listing = Some((lookup, after.is_none()));
        vec![Command::ListChannels {
            remote: self.place.remote.clone(),
            generation,
            session: self.place.session.clone(),
            workspace: self.place.workspace_id.clone(),
            after,
        }]
    }

    /// Show the next catalog page, or return to the first.
    pub fn page_channels(&mut self, generation: u64) -> Vec<Command> {
        self.list(generation, CatalogLookup::Page)
    }

    fn find_target(&mut self, generation: u64) -> Vec<Command> {
        if self.reader.catalog_lookup.pending() {
            return Vec::new();
        }
        let Some(target) = &self.reader.target else {
            return Vec::new();
        };
        let Some(channels) = &self.reader.channels else {
            return self.list(generation, CatalogLookup::Initial);
        };
        let Some(after) = channels.current().next_after.clone() else {
            self.reader.target_channel_gone();
            return Vec::new();
        };
        let command = Command::FindChannel {
            remote: self.place.remote.clone(),
            generation,
            session: self.place.session.clone(),
            workspace: self.place.workspace_id.clone(),
            channel: ChannelId(target.channel_id.clone()),
            after,
        };
        self.reader.catalog_lookup = LookupState::Pending;
        self.catalog_generation = generation;
        vec![command]
    }

    /// Switch to a listed channel the user chose.
    pub fn choose(&mut self, generation: u64, id: &str) -> Vec<Command> {
        if self
            .reader
            .target
            .as_ref()
            .is_some_and(|target| target.channel_id != id)
        {
            self.reader.target = None;
            self.reader.catalog_lookup = LookupState::Idle;
        }
        self.open(generation, id)
    }

    /// Whether opening `id` selects another channel: it is listed and not the selected one.
    fn switches_to(&self, id: &str) -> bool {
        let (selected, channels) = (&self.reader.selected, &self.reader.channels);
        (selected.as_ref()).is_none_or(|channel| channel.id.as_ref() != id)
            && (channels.as_ref()).is_some_and(|channels| channels.find(id).is_some())
    }

    fn open(&mut self, generation: u64, id: &str) -> Vec<Command> {
        if self.switches_to(id) {
            self.finish_word();
            self.refusal = None;
        }
        let Some(restored) = self.reader.open(id, self.position) else {
            return self.advance_target();
        };
        self.cancel_uploads();
        self.pick = None;
        self.stop_reading();
        self.viewer = None;
        self.expanded.clear();
        self.dismiss();
        self.forget_seek();
        self.reader.images.clear();
        self.position = restored.unwrap_or_default();
        self.scroll = Some(self.saved_scroll());
        self.restore_text(None);
        self.watch(generation)
    }

    fn watch(&mut self, generation: u64) -> Vec<Command> {
        let Some(at) = self.channel_ref() else {
            return Vec::new();
        };
        self.reader.watch = WatchState::Opening;
        self.watch_generation = generation;
        self.forget_members();
        // Nothing was delivered about these since they were read.
        let retained = (self.rows())
            .filter(|row| {
                (row.form.as_ref()).is_some_and(|form| chat_questions::answerable(&form.state))
            })
            .map(|row| MessageId(row.id.clone()))
            .collect();
        vec![Command::WatchChannel {
            at,
            generation,
            retained,
        }]
    }

    /// The watch of the open channel, or zero while there is none. Every watch has its own.
    pub fn watching(&self) -> u64 {
        self.watch_generation
    }

    /// The oldest shown post.
    pub(crate) fn oldest(&self) -> Option<u64> {
        self.rows().next().map(|row| row.sequence)
    }

    /// The oldest shown post before the reader's exact pending older page arrives.
    pub(crate) fn oldest_before(&self, read: u64) -> Option<u64> {
        let older = matches!(self.reading, Some((HistoryBound::Before(_), _)));
        (older && read == self.history_request && !self.position.follows).then(|| self.oldest())?
    }

    /// The history read in flight, or zero while there is none.
    #[cfg(test)]
    pub(crate) fn history_reading(&self) -> u64 {
        if self.reading.is_some() {
            self.history_request
        } else {
            0
        }
    }

    /// The post whose receipt is awaited.
    #[cfg(test)]
    pub(crate) fn posting(&self) -> Option<Occurrence> {
        self.post.as_ref().map(|post| post.request)
    }

    /// Repeat what failed first: the watch, then history, then the catalog.
    pub fn retry(&mut self, generation: u64) -> Vec<Command> {
        match self.reader.retry().map(|(retry, _)| retry) {
            Some(Retry::Watch) => self.watch(generation),
            Some(Retry::Catalog(CatalogLookup::Target)) => self.find_target(generation),
            Some(Retry::Catalog(lookup)) => self.list(generation, lookup),
            Some(Retry::History(bound)) => self.read(bound),
            None => Vec::new(),
        }
    }

    // ---- history ----------------------------------------------------------------------------

    fn may_page(&self) -> bool {
        self.live() && matches!(self.reader.history_lookup, LookupState::Idle)
    }

    /// Whether older posts can be read now.
    pub fn may_load_older(&self) -> bool {
        self.may_page() && self.reader.history.older.is_some()
    }

    /// Whether the latest posts can be read now, past a gap after the shown ones.
    pub fn may_load_newer(&self) -> bool {
        self.may_page() && self.reader.history.newer
    }

    /// Read the page before the oldest shown post.
    pub fn load_older(&mut self) -> Vec<Command> {
        self.page(-1)
    }

    /// Follow the latest post, reading it first when the shown posts end before it.
    pub fn load_latest(&mut self) -> Vec<Command> {
        self.position.follows = true;
        self.scroll = Some(Scroll::Latest);
        self.page(1)
    }

    fn page(&mut self, direction: i32) -> Vec<Command> {
        if !self.may_page() {
            return Vec::new();
        }
        self.reader
            .history
            .bound(direction)
            .map(|bound| self.read(bound))
            .unwrap_or_default()
    }

    fn read(&mut self, bound: HistoryBound) -> Vec<Command> {
        if !self.reader.may_read(bound) {
            return Vec::new();
        }
        let Some(at) = self.channel_ref() else {
            return Vec::new();
        };
        self.reading = Some((bound, self.reader.history.last()));
        self.reader.history_lookup = LookupState::Pending;
        self.history_request = history_request();
        vec![Command::History {
            at,
            generation: self.history_request,
            bound,
        }]
    }

    /// The set of shown pages changed; `keeps` holds the reader where they are.
    fn window_changed(&mut self, keeps: bool) {
        if !keeps {
            self.position.follows = true;
            self.scroll = Some(Scroll::Latest);
        }
        let present: HashSet<String> = self.rows().map(|row| row.id.clone()).collect();
        let (preview, viewer) = self.reader.images.retain_posts(&present);
        self.widgets.retain_posts(&present);
        let gone = (self.card.as_ref()).is_some_and(|card| !present.contains(&card.post));
        // Scrolling a post out of the window is no reason to give up the file it is saving.
        if (preview || gone) && !self.saving() {
            self.close_card();
        }
        if viewer {
            self.viewer = None;
        }
    }

    fn advance_target(&mut self) -> Vec<Command> {
        let commands = self.approach_target();
        self.settle_seek();
        commands
    }

    fn approach_target(&mut self) -> Vec<Command> {
        match self
            .reader
            .advance_target(|rows, id| rows.iter().any(|row| row.id == id))
        {
            TargetStep::Found(target) => {
                let found = (self.rows().find(|row| row.id == target.message_id)).map(|row| {
                    let sequence = row.sequence;
                    if row.form.is_some() {
                        let post = row.id.clone();
                        Scroll::Form { post, sequence }
                    } else {
                        Scroll::Reveal(post_key(sequence))
                    }
                });
                if let Some(found) = found {
                    self.position.follows = false;
                    self.scroll = Some(found);
                }
                Vec::new()
            }
            TargetStep::Read(bound) => self.read(bound),
            TargetStep::Wait | TargetStep::Gone => Vec::new(),
        }
    }

    // ---- drafts -----------------------------------------------------------------------------

    /// Give the editor the selected draft, with the caret at its end or at `selection`.
    fn restore_text(&mut self, selection: Option<Selection>) {
        let text = self
            .target()
            .and_then(|target| self.composer.text(target))
            .unwrap_or_default()
            .to_owned();
        let end = i32::try_from(text.len()).unwrap_or(i32::MAX);
        let end = Selection {
            anchor: end,
            caret: end,
        };
        self.selection = selection.unwrap_or(end);
        self.restore = Some((text, self.selection));
    }

    /// Save an unfinished word in the draft it was typed into, and end what the input method had
    /// marked there. Call it while that draft is still selected and holds its uploads. Returns
    /// whether the draft has all that was written.
    pub(crate) fn finish_word(&mut self) -> bool {
        let Some(editor) = &mut self.editor else {
            return true;
        };
        let finished = editor.finish_composition();
        editor.clear_composing_region();
        if finished {
            let (text, selection) = (editor.text.clone(), editor_selection(editor));
            return self.edit(text, selection);
        }
        true
    }

    /// Take the editor's text after it changed, leaving the selection at `after`. Returns whether
    /// the draft accepted it.
    pub fn edit(&mut self, text: String, after: Selection) -> bool {
        let before = std::mem::replace(&mut self.selection, after);
        let Some(target) = writable_target(&self.place.session, self.reader.selected.as_ref())
        else {
            self.restore_text(Some(before));
            return false;
        };
        let edited = self.composer.edit_at(target, text.clone(), before, after);
        let kept = self.composer.text(target).unwrap_or_default() == text;
        match edited {
            Ok(removed) => {
                self.dismiss();
                if !kept {
                    self.restore_text(Some(before));
                }
                if let Some(id) = removed {
                    self.cancel_upload(id);
                }
                true
            }
            Err(message) => {
                self.notice = None;
                self.refusal = Some(Refusal {
                    message: Some(message),
                    shown: Cell::default(),
                });
                self.restore_text(Some(before));
                false
            }
        }
    }

    /// Name a listed member in the draft at the caret, in place of what is selected. Only this
    /// makes a post address them: a name that is typed stays text.
    pub fn mention(&mut self, id: &ParticipantId) {
        if !self.editable() || !self.finish_word() {
            return;
        }
        let listed = self.members.listed.iter().flatten();
        let Some(member) = listed.into_iter().find(|entry| entry.participant.id == *id) else {
            return;
        };
        let Some(target) = writable_target(&self.place.session, self.reader.selected.as_ref())
        else {
            return;
        };
        match self.composer.mention(target, member, self.selection) {
            Ok((caret, removed)) => {
                self.dismiss();
                self.restore_text(Some(Selection {
                    anchor: caret,
                    caret,
                }));
                if let Some(upload) = removed {
                    self.cancel_upload(upload);
                }
            }
            Err(error) => self.notify(error),
        }
    }

    /// Remove a staged file and its marker, keeping the caret in place.
    pub fn remove_file(&mut self, key: &str) {
        let mut selection = self.selection;
        let Some(target) = writable_target(&self.place.session, self.reader.selected.as_ref())
        else {
            return;
        };
        if let Some(cancel) = self.composer.remove(target, key, &mut selection) {
            self.dismiss();
            self.restore_text(Some(selection));
            if let Some(id) = cancel {
                self.cancel_upload(id);
            }
        }
    }

    /// Discard a draft whose delivery stayed unconfirmed.
    pub fn discard(&mut self) {
        if let Some(target) = writable_target(&self.place.session, self.reader.selected.as_ref()) {
            self.composer.discard_unknown(target);
            self.refusal = None;
            self.restore_text(None);
        }
    }

    /// Send the draft once, with the word still unfinished in its editor.
    pub fn send(&mut self) -> Vec<Command> {
        if !self.can_send() {
            return Vec::new();
        }
        if !self.finish_word() {
            return Vec::new();
        }
        let Some(at) = self.channel_ref() else {
            return Vec::new();
        };
        let Some(post) = self.composer.begin(Target::new(&at.session, &at.channel)) else {
            return Vec::new();
        };
        self.refusal = None;
        self.dismiss();
        let request = Occurrence::fresh();
        let cancel = Cancellation::new();
        self.post = Some(PostAttempt {
            request,
            cancel: CancelOnDrop(cancel.clone()),
        });
        vec![Command::Post {
            at,
            request,
            post,
            cancel,
        }]
    }

    /// Whether a send asked for by input that `began` then was meant for text the draft refused.
    /// Input of no known time is only held until the text it left is on the screen.
    pub(crate) fn precedes_refusal(&self, began: Option<Instant>) -> bool {
        self.refusal.as_ref().is_some_and(|refusal| {
            (refusal.shown.get()).is_none_or(|shown| began.is_some_and(|began| began <= shown))
        })
    }

    /// Why the draft refused its last edit, while no frame has shown that with what the edit left.
    pub(crate) fn unseen_refusal(&self) -> Option<&str> {
        (self.refusal.as_ref())
            .filter(|refusal| refusal.shown.get().is_none())
            .and_then(|refusal| refusal.message.as_deref())
    }

    /// A frame has just shown the refusal and what the edit left.
    pub(crate) fn showed_refusal(&self) {
        if let Some(refusal) = &self.refusal {
            refusal.shown.set(Some(Instant::now()));
        }
    }

    fn cancel_post(&self) {
        // Only the transport knows if cancellation happened before or after dispatch.
        if let Some(post) = &self.post {
            post.cancel.0.cancel();
        }
        for cancel in self.attempts.iter().flat_map(|attempt| &attempt.cancel) {
            cancel.0.cancel();
        }
    }

    /// Settle the draft only with the receipt of its own submission.
    pub fn posted(&mut self, request: Occurrence, outcome: PostOutcome) {
        if self.post.take_if(|post| post.request == request).is_none() {
            return;
        }
        let Some(sent) = self.composer.sending() else {
            return;
        };
        let selected = self.target() == Some(sent.target());
        let phase = match outcome {
            PostOutcome::Accepted(message) => {
                if selected {
                    self.append_receipt(*message);
                }
                Phase::Accepted
            }
            PostOutcome::Rejected(error) => Phase::Rejected(error),
            PostOutcome::Unknown(_) => Phase::Unknown,
            PostOutcome::AuthorityChanged(error) => {
                self.authority_lost = true;
                Phase::Rejected(error)
            }
            PostOutcome::CannotPost(error) => {
                self.refuse_posts(selected, &error);
                return;
            }
        };
        let accepted = matches!(phase, Phase::Accepted);
        self.composer.finish(phase);
        if selected && accepted {
            self.dismiss();
            self.restore_text(None);
            self.toast = Some("Message sent".into());
        }
    }

    // ---- questions --------------------------------------------------------------------------

    /// The selected channel, where a form's answers are kept even if it accepts no posts.
    fn form_target(&self) -> Option<Target<'_>> {
        (self.reader.selected.as_ref()).map(|channel| Target::new(&self.place.session, channel))
    }

    fn form(&self, post: &str) -> Option<&QuestionForm> {
        self.rows().find(|row| row.id == post)?.form.as_deref()
    }

    /// What is filled into the form of a shown post.
    pub fn form_draft(&self, post: &str) -> Option<&FormDraft> {
        self.composer.forms.draft(self.form_target()?, post)
    }

    /// Whether what is filled into the form of a shown post may change.
    pub fn may_fill(&self, post: &str) -> bool {
        self.writable() && self.form_draft(post).is_none_or(FormDraft::editable)
    }

    /// Whether that form can be answered or dismissed now.
    pub fn may_resolve(&self, post: &str) -> bool {
        self.live() && self.may_fill(post)
    }

    /// Whether the form of this answer could not be reached.
    pub fn is_unreachable(&self, answer: &str) -> bool {
        self.unreachable.contains(answer)
    }

    /// The forms waiting in the selected channel, if it still takes answers.
    pub fn open_questions(&self) -> Option<&OpenQuestions> {
        self.reader.open_questions(self.reader.selected.as_ref()?)
    }

    /// Select or deselect a choice in the form of a shown post.
    pub fn choose_answer(&mut self, post: &str, question: &str, choice: &Choice) {
        self.edit_form(post, question, |forms, target, question| {
            forms.choose(target, post, question, choice);
        });
    }

    fn edit_form(
        &mut self,
        post: &str,
        question: &str,
        edit: impl FnOnce(&mut chat_questions::Forms, Target<'_>, &Question),
    ) {
        if !self.may_fill(post) {
            return;
        }
        let Some(target) = (self.reader.selected.as_ref())
            .map(|channel| Target::new(&self.place.session, channel))
        else {
            return;
        };
        let mut posts = self.reader.history.pages.iter().flat_map(|page| &page.rows);
        let asked = posts.find(|row| row.id == post).and_then(|row| {
            let mut questions = row.form.as_ref()?.questions.iter();
            questions.find(|asked| asked.id == question)
        });
        if let Some(asked) = asked {
            edit(&mut self.composer.forms, target, asked);
        }
    }

    /// Take the text typed for a question of a shown post.
    pub fn write_answer(&mut self, post: &str, question: &str, text: &str) {
        self.edit_form(post, question, |forms, target, question| {
            forms.write(target, post, &question.id, text);
        });
    }

    /// Show the controls of a dismissed form, or put them away.
    pub fn reopen_form(&mut self, post: &str, open: bool) {
        if let Some(target) =
            (self.reader.selected.as_ref()).map(|channel| Target::new(&self.place.session, channel))
        {
            self.composer.forms.reopen(target, post, open);
        }
    }

    /// Send what is filled into the form of a shown post, if it is complete.
    pub fn answer_form(&mut self, post: &str) -> Vec<Command> {
        let Some(form) = self.form(post) else {
            return Vec::new();
        };
        match chat_questions::answers(form, self.form_draft(post)) {
            Ok(answers) => self.resolve_form(post, QuestionDecision::Answer(answers)),
            Err(Blocked::Incomplete | Blocked::Refused(_)) => Vec::new(),
        }
    }

    /// Answer a form that only asks for yes or no.
    pub fn answer_now(&mut self, post: &str, label: &str) -> Vec<Command> {
        if !self.may_resolve(post) {
            return Vec::new();
        }
        let Some(question) = (self.form(post))
            .and_then(chat_questions::sole_yes_no)
            .map(|question| question.id.clone())
        else {
            return Vec::new();
        };
        let choice = Choice::Option(label.to_owned());
        let chosen = (self.form_draft(post))
            .and_then(|draft| draft.field(&question))
            .is_some_and(|field| field.has(&choice));
        if !chosen {
            self.choose_answer(post, &question, &choice);
        }
        self.answer_form(post)
    }

    /// Dismiss the form of a shown post.
    pub fn dismiss_form(&mut self, post: &str) -> Vec<Command> {
        self.resolve_form(post, QuestionDecision::Dismiss)
    }

    fn resolve_form(&mut self, post: &str, decision: QuestionDecision) -> Vec<Command> {
        if !self.may_resolve(post)
            || !(self.form(post)).is_some_and(|form| chat_questions::answerable(&form.state))
        {
            return Vec::new();
        }
        let Some(at) = self.channel_ref() else {
            return Vec::new();
        };
        let target = Target::new(&at.session, &at.channel);
        let key = match new_post_key() {
            Ok(key) => key,
            Err(error) => {
                self.notify(format!("Not sent: {error:#}"));
                return Vec::new();
            }
        };
        let Some(key) = (self.composer.forms).begin(target, post, &decision, key) else {
            return Vec::new();
        };
        let (request, cancel) = (Occurrence::fresh(), Cancellation::new());
        let post = MessageId(post.to_owned());
        self.attempts.push(FormAttempt {
            request,
            at: at.clone(),
            post: post.clone(),
            cancel: Some(CancelOnDrop(cancel.clone())),
        });
        vec![Command::ResolveQuestion {
            at,
            request,
            post,
            decision,
            key,
            cancel,
        }]
    }

    /// Find out what became of an attempt at the form of a shown post.
    pub fn check_form(&mut self, post: &str) -> Vec<Command> {
        let unknown = (self.form_draft(post)).is_some_and(|it| it.phase == FormPhase::Unknown);
        match self.channel_ref().filter(|_| unknown && self.live()) {
            Some(at) => self.check(at, MessageId(post.to_owned())),
            None => Vec::new(),
        }
    }

    fn check(&mut self, at: ChannelRef, post: MessageId) -> Vec<Command> {
        let request = Occurrence::fresh();
        self.set_phase(&at, &post, FormPhase::Checking);
        self.attempts.push(FormAttempt {
            request,
            at: at.clone(),
            post: post.clone(),
            cancel: None,
        });
        vec![Command::CheckQuestion { at, request, post }]
    }

    fn set_phase(&mut self, at: &ChannelRef, post: &MessageId, phase: FormPhase) {
        let target = Target::new(&at.session, &at.channel);
        if let Some(draft) = self.composer.forms.draft_mut(target, post.as_ref()) {
            draft.phase = phase;
        }
    }

    /// The post whose form `event` may change.
    pub(crate) fn form_of(&self, event: &Event) -> Option<MessageId> {
        let tried = |request: &Occurrence| {
            let mut attempts = self.attempts.iter();
            let attempt = attempts.find(|attempt| attempt.request == *request)?;
            Some(attempt.post.clone())
        };
        match event {
            Event::Channel(_, ChannelUpdate::Form(post, _)) => Some(post.clone()),
            Event::QuestionResolved { request, .. } | Event::QuestionChecked { request, .. } => {
                tried(request)
            }
            _ => None,
        }
    }

    fn take_attempt(&mut self, request: Occurrence) -> Option<(ChannelRef, MessageId)> {
        let index = (self.attempts.iter()).position(|attempt| attempt.request == request)?;
        let attempt = self.attempts.swap_remove(index);
        Some((attempt.at, attempt.post))
    }

    /// Take which channels of the workspace accept posts now. What is written for one that stopped
    /// is kept.
    fn follow_posting(&mut self, can_post: &HashMap<ChannelId, bool>) {
        let stops = (self.reader.selected.as_ref())
            .is_some_and(|channel| channel.can_post && can_post.get(&channel.id) == Some(&false));
        if stops {
            self.finish_word();
        }
        for channel in self.reader.entries_mut() {
            if let Some(can_post) = can_post.get(&channel.id) {
                channel.can_post = *can_post;
            }
        }
    }

    /// Settle a form only with the receipt of its own attempt. Without one, read the form before
    /// anything else may be sent.
    pub fn resolved(&mut self, request: Occurrence, outcome: QuestionOutcome) -> Vec<Command> {
        let Some((at, post)) = self.take_attempt(request) else {
            return Vec::new();
        };
        let phase = match outcome {
            QuestionOutcome::Resolved {
                accepted,
                woken,
                status,
            } => {
                let unnoticed = chat_questions::unnoticed(accepted, woken, &status);
                self.observe_form(&at, post, status, true);
                if let Some(unnoticed) = unnoticed {
                    self.toast = Some(unnoticed.into());
                }
                return Vec::new();
            }
            QuestionOutcome::Rejected(error) => FormPhase::Failed(error),
            QuestionOutcome::CannotPost(_) => {
                self.follow_posting(&HashMap::from([(at.channel.id.clone(), false)]));
                FormPhase::Failed("this channel is now read-only.".into())
            }
            QuestionOutcome::AuthorityChanged(error) => {
                self.authority_lost = true;
                FormPhase::Failed(error)
            }
            QuestionOutcome::Unknown(_) if self.live() => return self.check(at, post),
            QuestionOutcome::Unknown(_) => FormPhase::Unknown,
        };
        self.set_phase(&at, &post, phase);
        Vec::new()
    }

    /// Take the state read after an attempt with an unknown outcome.
    pub fn checked(&mut self, request: Occurrence, result: Result<Option<QuestionStatus>, Fault>) {
        let Some((at, post)) = self.take_attempt(request) else {
            return;
        };
        match result {
            Ok(Some(status)) => self.observe_form(&at, post, status, true),
            Ok(None) => self.set_phase(&at, &post, FormPhase::Unknown),
            Err(fault) => {
                self.retires(&fault);
                self.set_phase(&at, &post, FormPhase::Unknown);
            }
        }
    }

    fn observe_form(
        &mut self,
        at: &ChannelRef,
        post: MessageId,
        status: QuestionStatus,
        conclusive: bool,
    ) {
        let target = Target::new(&at.session, &at.channel);
        let told = (self.composer.forms).observe(target, post.as_ref(), &status, conclusive);
        if let Some(told) = told {
            self.toast = Some(told.into());
        }
        if self.form_target() == Some(target) {
            self.reader.history.observe_form(post.as_ref(), status);
        }
    }

    /// Bring drafts up to the states that came with posts.
    fn follow_forms(&mut self) {
        let Some(at) = self.channel_ref() else {
            return;
        };
        let target = Target::new(&at.session, &at.channel);
        for post in self.composer.forms.drafted(target) {
            if let Some(status) = self.form(&post).map(|form| form.clone().into()) {
                self.observe_form(&at, MessageId(post), status, false);
            }
        }
    }

    /// Show the form that a shown answer belongs to, reading the history around it if needed.
    pub fn find_question(&mut self, answer: &str) -> Vec<Command> {
        let Some((post, sequence)) = (self.rows().find(|row| row.id == answer))
            .and_then(|row| row.answer.as_ref())
            .map(|answer| (answer.question.clone(), answer.question_sequence))
        else {
            return Vec::new();
        };
        self.seek(post, sequence, Some(answer.to_owned()))
    }

    /// Whether the oldest waiting form can be shown now.
    pub fn may_find_open_question(&self) -> bool {
        (self.open_questions())
            .is_some_and(|open| self.live() || self.form(open.oldest.as_ref()).is_some())
    }

    /// Show the oldest form waiting in the selected channel.
    pub fn find_open_question(&mut self) -> Vec<Command> {
        if !self.may_find_open_question() {
            return Vec::new();
        }
        let oldest = self.open_questions();
        match oldest.map(|open| (open.oldest.clone(), open.oldest_sequence)) {
            Some((post, sequence)) => self.seek(post, sequence, None),
            None => Vec::new(),
        }
    }

    fn seek(&mut self, post: MessageId, sequence: u64, answer: Option<String>) -> Vec<Command> {
        let Some(channel) = &self.reader.selected else {
            return Vec::new();
        };
        let target = ChatTarget {
            channel_id: channel.id.0.clone(),
            message_id: post.0,
            sequence,
        };
        self.seeking = None;
        if !self.live() && !self.rows().any(|row| row.id == target.message_id) {
            self.unreachable.extend(answer);
            return Vec::new();
        }
        self.reader.seek(target);
        self.seeking = answer;
        self.advance_target()
    }

    /// Record what became of looking for the form of an answer. The answer itself reports a
    /// failure, and the chat nothing more.
    fn settle_seek(&mut self) {
        if self.seeking.is_none() {
            return;
        }
        if self.reader.target_failed() {
            self.reader.abandon_target();
            self.unreachable.extend(self.seeking.take());
        } else if self.reader.message_target.is_none()
            && let Some(answer) = self.seeking.take()
        {
            self.unreachable.remove(&answer);
        }
    }

    fn forget_seek(&mut self) {
        self.seeking = None;
        self.unreachable.clear();
    }

    fn append_receipt(&mut self, message: MessageEntry) {
        let history = &self.reader.history;
        if !history.loaded
            || history.newer
            || message.sequence.checked_sub(1) != Some(history.last())
            || !self.takes_arrivals()
        {
            // The watch owns backfill. Never bridge a gap or move a notification target
            // just to show a confirmed send sooner.
            return;
        }
        let follows = self.position.follows && !self.reader.history_lookup.pending();
        let change = self.reader.history.apply_live(
            vec![message],
            LiveBatch::Delta { more: false },
            follows,
        );
        if change == LiveChange::Replace {
            self.window_changed(true);
            self.reader.clear_obsolete_history_failure();
        }
    }

    /// The channel stopped accepting posts: drop its draft and mark it read-only everywhere.
    fn refuse_posts(&mut self, selected: bool, error: &str) {
        let Some(denied) = self.composer.take_sending() else {
            return;
        };
        let session = &self.place.session;
        for channel in self.reader.entries_mut() {
            if Target::new(session, channel) == denied.target() {
                channel.can_post = false;
            }
        }
        if selected {
            self.restore_text(None);
            self.refusal = None;
            self.notify(format!("Not sent: {error}"));
        }
    }

    // ---- attaching --------------------------------------------------------------------------

    /// Remember the draft a picked file goes into. Returns the request to open a picker with and
    /// what ends it early, or `None` if none may open.
    pub fn begin_pick(&mut self) -> Option<(i64, Cancellation)> {
        static NEXT: AtomicI64 = AtomicI64::new(1);
        if !self.can_attach() {
            return None;
        }
        let channel = self.reader.selected.as_ref()?;
        let request = NEXT.fetch_add(1, Ordering::Relaxed);
        let cancel = Cancellation::new();
        self.pick = Some(Pick {
            request,
            _cancel: CancelOnDrop(cancel.clone()),
            channel: channel.id.clone(),
            caret: self.selection.caret,
            revision: self.composer.draft_revision(),
        });
        Some((request, cancel))
    }

    /// Take the result of the picker opened for `request`: upload the file into the draft it was
    /// picked for. The answer to an earlier request is dropped, and its private copy with it.
    pub fn picked(
        &mut self,
        request: i64,
        picked: Result<Option<UploadSource>, String>,
    ) -> Vec<Command> {
        let Some(pick) = self.pick.take_if(|pick| pick.request == request) else {
            return Vec::new();
        };
        let Some(at) = self
            .channel_ref()
            .filter(|at| at.channel.id == pick.channel && at.channel.can_post)
        else {
            return Vec::new();
        };
        let file = match picked {
            Ok(Some(file)) => file,
            Ok(None) => return Vec::new(),
            Err(error) => {
                self.notify(format!("Attachment picker failed: {error}"));
                return Vec::new();
            }
        };
        if self.composer.draft_revision() != pick.revision {
            self.notify("Draft changed while choosing the attachment; choose it again.");
            return Vec::new();
        }
        let name = match file.name() {
            "" => "attachment".to_owned(),
            name => name.to_owned(),
        };
        let mime = file.mime().unwrap_or("application/octet-stream").to_owned();
        let target = Target::new(&at.session, &at.channel);
        match self
            .composer
            .begin_upload(target, name.clone(), pick.caret, &mime)
        {
            Ok((marker, caret)) => {
                let request = Occurrence::fresh();
                let cancel = Cancellation::new();
                self.upload = Some(Upload {
                    request,
                    marker,
                    cancel: CancelOnDrop(cancel.clone()),
                });
                self.dismiss();
                self.restore_text(Some(Selection {
                    anchor: caret,
                    caret,
                }));
                self.waiting = Some(Command::Upload {
                    at,
                    request,
                    file,
                    name,
                    mime,
                    cancel,
                });
                self.start_waiting()
            }
            Err(error) => {
                self.notify(error);
                Vec::new()
            }
        }
    }

    /// Start an upload staged while the app was behind the picker, once the channel is live.
    fn start_waiting(&mut self) -> Vec<Command> {
        if self.live() {
            self.waiting.take().into_iter().collect()
        } else {
            Vec::new()
        }
    }

    /// Apply an upload receipt only to the marker reserved by that request.
    pub fn uploaded(
        &mut self,
        at: &ChannelRef,
        request: Occurrence,
        result: Result<AttachmentDescriptor, Fault>,
    ) {
        let Some(upload) = self.upload.take_if(|upload| upload.request == request) else {
            return;
        };
        let failure = result.as_ref().err().cloned();
        let target = Target::new(&at.session, &at.channel);
        let selected = self.target() == Some(target);
        let completion = self.composer.finish_upload(
            target,
            upload.marker,
            result.map_err(|fault| fault.message),
        );
        if matches!(completion, UploadCompletion::Stale) {
            return;
        }
        if selected && let UploadCompletion::Removed(range) = completion {
            let mut selection = self.selection;
            selection.remove(&range);
            self.restore_text(Some(selection));
        }
        if let Some(fault) = failure {
            if fault.kind == FaultKind::Authority {
                self.authority_lost = true;
            } else if selected {
                self.notify(format!("Attachment upload failed: {}", fault.message));
            }
        }
    }

    fn cancel_upload(&mut self, marker: u64) {
        if self
            .upload
            .take_if(|upload| upload.marker == marker)
            .is_some()
        {
            self.waiting = None;
        }
    }

    fn cancel_uploads(&mut self) {
        self.waiting = None;
        self.upload = None;
        let selected = writable_target(&self.place.session, self.reader.selected.as_ref());
        if self.composer.cancel_uploading(selected).is_some() {
            self.restore_text(None);
        }
    }

    // ---- images and downloads ---------------------------------------------------------------

    /// An occurrence of an image came on or went off screen during `visit`.
    pub fn image_seen(
        &mut self,
        key: &Key,
        occurrence: i32,
        visible: bool,
        visit: i32,
    ) -> Vec<Command> {
        if visible && !self.live() {
            return Vec::new();
        }
        if visible {
            self.reader.images.resume();
        }
        let requests = self
            .reader
            .images
            .set_visible(key, occurrence, visible, visit);
        self.load_images(requests)
    }

    fn load_images(&mut self, requests: Vec<StartRequest>) -> Vec<Command> {
        let mut commands = Vec::new();
        let mut queue = requests;
        while let Some(request) = queue.pop() {
            let size = self
                .attachment(&request.key.post, &request.key.attachment)
                .filter(|attachment| attachment.previewable)
                .map(|attachment| u64::from(attachment.byte_len));
            let (Some(size), Some(at)) = (size, self.channel_ref()) else {
                queue.extend(self.reader.images.abort_request(&request));
                continue;
            };
            if request.key.full
                && let Some(status) = source_limit_status(size)
            {
                let refused = Err(LoadError::permanent(status));
                let (_, next) = self
                    .reader
                    .images
                    .finish(&request.key, request.attempt, refused);
                queue.extend(next);
                continue;
            }
            commands.push(Command::Image {
                at,
                key: request.key,
                attempt: request.attempt,
                cancel: request.cancel,
            });
        }
        commands
    }

    /// Open an image full screen.
    pub fn open_image(&mut self, post: &str, id: &str) -> Vec<Command> {
        if !self.live() {
            return Vec::new();
        }
        let Some(attachment) = self
            .attachment(post, id)
            .filter(|attachment| attachment.previewable)
        else {
            return Vec::new();
        };
        let key = Key::full(post, id);
        self.viewer = Some(Viewer {
            key: key.clone(),
            title: attachment.name.clone(),
            fallback: if attachment.description.is_empty() {
                attachment.name.clone()
            } else {
                attachment.description.clone()
            },
        });
        self.reader.images.resume();
        let requests = self.reader.images.set_viewer(Some(key));
        self.load_images(requests)
    }

    /// Close the full-screen image.
    pub fn close_image(&mut self) -> Vec<Command> {
        self.viewer = None;
        let requests = self.reader.images.set_viewer(None);
        self.load_images(requests)
    }

    /// Run the widget at `key`, for the reader's own press of Run.
    pub fn run_widget(&mut self, key: chat_widgets::Key, support: &Support) -> Vec<Command> {
        if !self.live() {
            return Vec::new();
        }
        let Some(at) = self.channel_ref() else {
            return Vec::new();
        };
        let posted = self.rows().find(|row| row.id == key.post).and_then(|row| {
            let block = row.body.iter().find(|block| {
                block.kind == ChatBlockKind::Widget && block.image_slot == key.slot
            })?;
            let mut files = row.attachments.iter();
            Some(
                files
                    .find(|file| file.id == block.attachment)?
                    .posted
                    .clone(),
            )
        });
        let request = posted.and_then(|posted| self.widgets.start(key.clone(), &posted, support));
        self.arriving = request.is_some().then(|| Arriving::new(key));
        (request.into_iter())
            .map(|request| Command::Script {
                at: at.clone(),
                request,
            })
            .collect()
    }

    fn saving(&self) -> bool {
        self.card
            .as_ref()
            .is_some_and(|card| card.shows == CardContent::Saving)
    }

    /// Whether attachment actions are available: the channel is live and nothing is saving.
    pub fn may_transfer(&self) -> bool {
        self.live() && !self.saving()
    }

    /// The open card of this attachment.
    pub fn card_of(&self, post: &str, attachment: &str) -> Option<&Card> {
        self.card
            .as_ref()
            .filter(|card| card.post == post && card.attachment == attachment)
    }

    /// Close the open card, cancelling the download it was showing.
    fn close_card(&mut self) {
        self.card = None;
        self.download = None;
        self.reader.images.clear_preview_pin();
    }

    /// Open or close a post's attachment list.
    pub fn toggle_attachments(&mut self, sequence: u64) -> Vec<Command> {
        if !self.expanded.remove(&sequence) {
            self.expanded.insert(sequence);
            return Vec::new();
        }
        let owns = self.rows().any(|row| {
            row.sequence == sequence && self.card.as_ref().is_some_and(|c| c.post == row.id)
        });
        if !owns || self.saving() {
            return Vec::new();
        }
        self.close_card();
        let requests = self.reader.images.start_wanted();
        self.load_images(requests)
    }

    /// Open or close the image inside its attachment card.
    pub fn toggle_preview(&mut self, post: &str, id: &str) -> Vec<Command> {
        self.preview(post, id, false)
    }

    fn preview(&mut self, post: &str, id: &str, reveal: bool) -> Vec<Command> {
        if !self.may_transfer() {
            return Vec::new();
        }
        let open = self
            .card_of(post, id)
            .is_some_and(|card| card.shows == CardContent::Preview);
        if open && !reveal {
            self.close_card();
            let requests = self.reader.images.start_wanted();
            return self.load_images(requests);
        }
        let mut commands = Vec::new();
        if !open {
            if self
                .attachment(post, id)
                .is_none_or(|attachment| !attachment.previewable)
            {
                return Vec::new();
            }
            self.card = Some(Card {
                post: post.to_owned(),
                attachment: id.to_owned(),
                shows: CardContent::Preview,
            });
            self.reader.images.resume();
            let requests = self.reader.images.set_preview(Some(Key::full(post, id)));
            commands = self.load_images(requests);
        }
        if reveal {
            self.reveal_card();
        }
        commands
    }

    /// List the open card's post attachments and bring the card into view.
    fn reveal_card(&mut self) {
        let Some(card) = self.card.clone() else {
            return;
        };
        let sequence = self
            .rows()
            .find(|row| row.id == card.post)
            .map(|row| row.sequence);
        if let Some(sequence) = sequence {
            self.expanded.insert(sequence);
            self.position.follows = false;
            self.scroll = Some(Scroll::Reveal(card_key(&card.post, &card.attachment)));
        }
    }

    /// The attachment a caption link in a post body names.
    pub fn caption(&self, action: &str) -> Option<(&Row, &PostAttachment)> {
        self.rows().find_map(|row| {
            let attachment = row
                .attachments
                .iter()
                .find(|attachment| attachment.inline_action == action)?;
            Some((row, attachment))
        })
    }

    /// Show the image a caption names inside its card.
    pub fn reveal_preview(&mut self, post: &str, id: &str) -> Vec<Command> {
        self.preview(post, id, true)
    }

    /// Download an attachment into a file the user picked, or with `None` into the platform's
    /// own downloads.
    pub fn save(&mut self, post: &str, id: &str, destination: Option<FileHandle>) -> Vec<Command> {
        if self.saving() {
            return Vec::new();
        }
        let (Some(at), Some(name)) = (
            self.channel_ref(),
            self.attachment(post, id)
                .map(|attachment| attachment.name.clone()),
        ) else {
            return Vec::new();
        };
        self.reader.images.clear_preview_pin();
        self.card = Some(Card {
            post: post.to_owned(),
            attachment: id.to_owned(),
            shows: CardContent::Saving,
        });
        let (request, cancel) = (Occurrence::fresh(), Cancellation::new());
        self.download = Some(Download {
            request,
            _cancel: CancelOnDrop(cancel.clone()),
        });
        vec![Command::Save {
            at,
            request,
            key: Key::full(post, id),
            name,
            destination,
            cancel,
        }]
    }

    /// Report why a download could not start or finish.
    pub fn save_failed(&mut self, post: &str, id: &str, error: &str) {
        let error = format!("Could not save file: {error}");
        // The card shows inside its post, which may have left the window meanwhile.
        if self.attachment(post, id).is_none() {
            self.close_card();
            self.notify(error);
            return;
        }
        self.download = None;
        self.reader.images.clear_preview_pin();
        self.card = Some(Card {
            post: post.to_owned(),
            attachment: id.to_owned(),
            shows: CardContent::SaveFailed(error),
        });
        self.reveal_card();
    }

    // ---- results ----------------------------------------------------------------------------

    /// Whether `fault` ends this chat's authority, recording it.
    fn retires(&mut self, fault: &Fault) -> bool {
        let lost = fault.kind == FaultKind::Authority;
        self.authority_lost |= lost;
        lost
    }

    /// Show a failure above the composer, after a refusal no frame has shown yet.
    pub fn notify(&mut self, notice: impl Into<String>) {
        self.end_refusal_message();
        self.notice = Some(notice.into());
    }

    /// Take away the message above the composer. A refusal stays until a frame has shown it, and
    /// what came meanwhile follows it.
    fn dismiss(&mut self) {
        if !self.end_refusal_message() {
            self.notice = None;
        }
    }

    /// Stop showing the refusal if a frame has shown it. Returns whether that ended its message.
    fn end_refusal_message(&mut self) -> bool {
        (self.refusal.as_mut())
            .filter(|refusal| refusal.shown.get().is_some())
            .is_some_and(|refusal| refusal.message.take().is_some())
    }

    /// Apply a worker result; `generation` names the reads it starts.
    pub fn apply(&mut self, generation: u64, event: Event) -> Vec<Command> {
        match event {
            Event::Channels(read, result) if read == self.catalog_generation => {
                let Some((lookup, first)) = self.listing.take() else {
                    return Vec::new();
                };
                match result {
                    Ok(page) => match self.reader.catalog_read(page, first, lookup) {
                        CatalogNext::Open(id) => self.open(generation, id.as_ref()),
                        CatalogNext::FindTarget => self.find_target(generation),
                        CatalogNext::Stay => Vec::new(),
                    },
                    Err(fault) => {
                        if !self.retires(&fault) {
                            self.reader.catalog_lookup = LookupState::Failed(
                                lookup,
                                format!("Channels unavailable: {}", fault.message),
                            );
                        }
                        Vec::new()
                    }
                }
            }
            Event::ChannelFound(read, result) if read == self.catalog_generation => {
                self.reader.catalog_lookup = LookupState::Idle;
                match result {
                    Ok(Some(channel)) => {
                        let id = channel.id.clone();
                        if let Some(channels) = &mut self.reader.channels {
                            channels.insert(channel);
                        }
                        self.open(generation, id.as_ref())
                    }
                    Ok(None) => {
                        self.reader.target_channel_gone();
                        Vec::new()
                    }
                    Err(fault) => {
                        if !self.retires(&fault) {
                            self.reader.catalog_lookup = LookupState::Failed(
                                CatalogLookup::Target,
                                format!("Channel lookup failed: {}", fault.message),
                            );
                        }
                        Vec::new()
                    }
                }
            }
            Event::Channel(watch, update) if watch == self.watch_generation => self.updated(update),
            Event::WorkspaceChannels(watch, channels) if watch == self.watch_generation => {
                if let Some(channels) = &channels {
                    self.follow_posting(&channels.can_post);
                }
                self.reader.open_forms = channels.map(|channels| channels.open_forms);
                Vec::new()
            }
            Event::ChannelRoster(watch) if watch == self.watch_generation => {
                self.members.roster = Roster::Unread;
                self.read_members(self.retained_need_member_names())
                    .into_iter()
                    .collect()
            }
            Event::ChannelEnded(watch, result) if watch == self.watch_generation => {
                self.forget_members();
                if let Err(fault) = result
                    && !self.retires(&fault)
                    && self.reader.watch.active()
                {
                    self.reader.watch =
                        WatchState::Failed(format!("Live updates stopped: {}", fault.message));
                    self.reader.images.pause_loading();
                }
                Vec::new()
            }
            Event::ChannelMembers(request, result) if matches!(&self.members.roster, Roster::Reading { request: pending, .. } if *pending == request) =>
            {
                let observed =
                    matches!(self.members.roster, Roster::Reading { observed: true, .. });
                self.members.roster = match result {
                    Some(mut members) => {
                        sort_members(&mut members);
                        self.members.listed = Some(members);
                        Roster::Read { observed }
                    }
                    None => Roster::Failed { observed },
                };
                Vec::new()
            }
            Event::History(read, result) if read == self.history_request => {
                let Some((bound, tail)) = self.reading.take() else {
                    return Vec::new();
                };
                if let Err(fault) = &result
                    && self.retires(fault)
                {
                    return Vec::new();
                }
                let result = result.map_err(|fault| fault.message);
                let needed = if let Some(inserted) = self.reader.history_read(result, bound, tail) {
                    self.window_changed(inserted);
                    self.retained_need_member_names()
                } else {
                    false
                };
                self.follow_forms();
                let mut commands = self.advance_target();
                commands.extend(self.read_members(needed));
                commands
            }
            Event::Image(key, attempt, result) => {
                if !self.reader.images.is_live_attempt(&key, attempt) {
                    return Vec::new();
                }
                self.authority_lost |= result.as_ref().is_err_and(LoadError::is_authority);
                let (_, next) = self.reader.images.finish(&key, attempt, result);
                self.load_images(next)
            }
            Event::Script(run, result) => {
                // The script of a widget that ended meanwhile says nothing about this chat.
                if self.widgets.has(run) {
                    if let Err(fault) = &result {
                        self.retires(fault);
                    }
                    let script = result.map_err(|fault| fault.message);
                    self.widgets.loaded(run, script);
                }
                Vec::new()
            }
            Event::AttachmentPicked { request, file } => self.picked(request, file),
            Event::Saved(request, result) => {
                // An export accepted before its card went still finishes, but reports to no card.
                let current = (self.download.as_ref()).is_some_and(|save| save.request == request);
                if let Some(card) = self.card.clone().filter(|_| current) {
                    match result {
                        Ok(()) => self.close_card(),
                        Err(fault) => {
                            self.save_failed(&card.post, &card.attachment, &fault.message)
                        }
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn updated(&mut self, update: ChannelUpdate) -> Vec<Command> {
        let (page, snapshot) = match update {
            ChannelUpdate::Snapshot(page) => (page, true),
            ChannelUpdate::Appended(page) => (page, false),
            ChannelUpdate::Retrying => {
                if self.live() {
                    self.reader.watch = WatchState::Recovering;
                    self.reader.images.pause_loading();
                }
                return Vec::new();
            }
            ChannelUpdate::Current => {
                self.reader.watch = WatchState::Current;
                self.reader.images.resume();
                let wanted = self.reader.images.start_wanted();
                let mut commands = self.load_images(wanted);
                commands.extend(self.start_waiting());
                if let Some(at) = self.channel_ref() {
                    let target = Target::new(&at.session, &at.channel);
                    for post in self.composer.forms.unknown(target) {
                        commands.extend(self.check(at.clone(), MessageId(post)));
                    }
                }
                commands.extend(self.read_members(self.retained_need_member_names()));
                return commands;
            }
            ChannelUpdate::Form(post, status) => {
                if let Some(at) = self.channel_ref() {
                    self.observe_form(&at, post, status, false);
                }
                return Vec::new();
            }
            ChannelUpdate::Closed => {
                self.closed();
                return Vec::new();
            }
        };
        let need_members = matches!(self.members.roster, Roster::Unread)
            && page.messages.iter().any(needs_member_names);
        let arrival = !snapshot && self.takes_arrivals();
        let change = self.reader.live_page(page, snapshot, self.position.follows);
        if change == LiveChange::Replace {
            self.window_changed(arrival);
        }
        self.reader.clear_obsolete_history_failure();
        self.follow_forms();
        let mut commands = self.advance_target();
        commands.extend(self.read_members(need_members));
        commands
    }

    fn closed(&mut self) {
        self.cancel_uploads();
        self.forget_members();
        let Some(closed) = self.reader.close() else {
            return;
        };
        // The draft ends with its channel, so its word and focus must not reach the next one.
        if let Some(editor) = &mut self.editor {
            retire_editor(editor);
        }
        if self.composer.close(&self.place.session, &closed) {
            self.post = None;
        }
        self.forget_seek();
        self.refusal = None;
        self.pick = None;
        self.reading = None;
        self.close_card();
        self.widgets.clear();
        self.viewer = None;
        self.expanded.clear();
        self.dismiss();
        self.reader.images.clear();
        self.restore_text(None);
    }
}

fn writable_target<'a>(
    session: &'a SessionInfo,
    selected: Option<&'a ChannelEntry>,
) -> Option<Target<'a>> {
    let channel = selected.filter(|channel| channel.can_post)?;
    Some(Target::new(session, channel))
}

/// End input in the draft's editor: its focus, unfinished word and the input method's mark.
pub fn retire_editor(editor: &mut TextEdit) {
    editor.cancel_composition();
    editor.clear_composing_region();
    editor.focused = false;
}

/// The selection of the draft's editor.
pub fn editor_selection(editor: &TextEdit) -> Selection {
    let offset = |byte: usize| i32::try_from(byte).unwrap_or(i32::MAX);
    Selection {
        anchor: offset(editor.anchor),
        caret: offset(editor.focus),
    }
}

/// Key of a post's element in the transcript.
pub fn post_key(sequence: u64) -> String {
    format!("message-{sequence}")
}

/// Key of the element of a post's form in the transcript.
pub fn form_key(post: &str) -> String {
    format!("form-{post}")
}

/// Key of an attachment card's element in the transcript.
pub fn card_key(post: &str, attachment: &str) -> String {
    format!("attachment-{post}-{attachment}")
}
