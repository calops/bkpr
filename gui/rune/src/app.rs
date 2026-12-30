//! Rune presentation: application state, backend selection, lifecycle hooks and the root view.
//!
//! Views only read [`AppState`] and turn gestures into model intents; every side effect goes
//! through [`AppState::flush`] to the selected [`Backend`].

use crate::appearance::{self, GlassBlur, GlassPreference, RANGES};
use crate::back::{BackGesture, BackLayer, PaperTravel, Shown};
use crate::chat::{Chat, editor_selection, retire_editor};
use crate::consent::PromptId;
use crate::fonts::CellMetrics;
use crate::glass_plan::Layer;
use crate::model::{
    Command, Downloads, Event, Fault, Modal, Model, Occurrence, Page, SubmitFate, UsageRef,
};
use crate::motion::Travel;
use crate::theme::{self, Palette};
use crate::ui::{COMPOSER_HEIGHT, announced, begins, body, spinner, washed};
use crate::views::chat::lists::{Lists, Side};
use crate::views::chat::table::Tables;
use crate::views::chat::viewer::ViewerPose;
use crate::views::chat::{Arrivals, JumpHold};
use crate::views::pane::PaneLines;
use crate::views::usage::UsageCard;
use crate::widgets::{Room, Widgets};
use crate::worker::{Device, PushService, Services, Sink, Worker, endpoint};
use crate::{demo, fonts, motion, views};
use bkpr_foreground_transport::{ChannelUpdate, CreationOutcome, PostOutcome};
use bkpr_mobile_core::chat_widgets::Sight;
use bkpr_mobile_core::push::TAP_OPENING;
use bkpr_protocol::channels::ParticipantId;
use rune::{
    App, AppSpec, Cx, El, Key, KeyEvent, Runtime, ScrollPos, ScrollSource, TextEdit, Transition,
    Tx, col,
};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

mod bar_paper;

use bar_paper::{BackPaper, BarLayout, BarPresentation, PaperEffect};

/// Where commands go.
pub enum Backend {
    /// The live foreground SSH transport thread.
    Live(Worker),
    /// Offline fixtures answering through the real model and scene codec; never claims delivery.
    Demo,
    /// Record commands without executing them (tests and snapshot scenes).
    Recorded(Vec<String>),
}

/// How long a toast stays up.
const TOAST_SECONDS: f64 = 2.4;

/// Complete state of the Rune client.
pub struct AppState {
    /// Presentation-independent navigation and data.
    pub model: Model,
    /// Host profile form: address.
    pub address: TextEdit,
    /// Host profile form: SSH account.
    pub username: TextEdit,
    /// Host profile form: remote `bkpr` executable.
    pub binary: TextEdit,
    /// Host profile form: optional pasted host public key.
    pub pin: TextEdit,
    /// SSH password; masked and never stored.
    pub password: TextEdit,
    /// The form `password` was typed into.
    password_form: Option<Occurrence>,
    /// New workspace name.
    pub workspace_name: TextEdit,
    /// Chat composer, editing the selected channel's draft.
    pub composer: TextEdit,
    /// Private address ranges for the pairing being set up.
    pub networks: TextEdit,
    /// The empty editor standing in for `composer` while that is lent, kept for the next time.
    stand_in: Option<TextEdit>,
    /// The pane composer's line, and those of the panes visited before.
    pub lines: PaneLines,
    /// Where the usage tiles are drawn, for the open tile's details to grow from.
    pub usage_grid: rune::Live<[f32; 4]>,
    /// The chat's floating lists of channels and members.
    pub lists: Lists,
    /// Height of the chat's floating footer as laid out.
    pub chat_footer: f32,
    /// Height of the chat transcript's viewport as laid out.
    pub chat_viewport: f32,
    /// Largest scroll offset of the chat transcript as laid out.
    pub(crate) chat_end: f32,
    /// Top and bottom of the chat between its header and footer, in window points as presented.
    pub(crate) chat_band: Cell<[f32; 2]>,
    /// The presented system text scale for catalog status and chat widgets.
    pub(crate) type_scale: Cell<f32>,
    /// Whether the chat's posts, as laid out, are taller than its transcript shows at once.
    pub chat_overflows: bool,
    /// The jump circle as painted until the posts that change it are in place.
    pub jump_hold: JumpHold,
    /// The live posts eligible for an entrance in the active transcript.
    pub(crate) chat_arrivals: Arrivals,
    /// Horizontal scroll state of the tables in the active transcript.
    pub(crate) tables: Tables,
    /// The processes and pictures of the widgets the chat has running.
    pub(crate) widgets: Widgets,
    /// Zoom and pan of the chat image viewer.
    pub viewer: ViewerPose,
    /// How far the pages without a visit are scrolled, in points.
    page_scroll: HashMap<Page, f32>,
    /// The page last presented, to tell forward from back navigation.
    shown_page: Page,
    /// Which activation was shown by the root instead of a page.
    shown_alert: Option<Occurrence>,
    /// The latest route change left or entered the activation surface without motion.
    alert_cut: bool,
    /// Whether the latest page change walked up the hierarchy.
    pub navigated_back: bool,
    /// A page change is moving: pages are opaque until it lands, so the page underneath never
    /// shows through. Settled pages stay unfilled; a full-page fill under glass makes every
    /// small repaint (a caret, a terminal cursor) redraw the whole page.
    route_moving: bool,
    /// When `poll` first saw the current page change move.
    route_since: Option<f64>,
    /// How far a Back gesture had carried the page the latest page change left.
    route_carried: f32,
    /// The system Back gesture in flight.
    pub(crate) gesture: BackGesture,
    /// Since when the dialog or form on top has been shown.
    pub(crate) shown: Shown,
    /// The quota details as painted.
    pub usage_card: UsageCard,
    /// Which quota details that card shows or last showed.
    usage_shown: Option<UsageRef>,
    /// Next usage-clock deadline already shown, so an unchanged poll does not rebuild.
    usage_deadline: Option<u64>,
    toast_since: Option<(Occurrence, f64)>,
    /// The terminal already took focus for the hardware keyboard.
    pane_keys: bool,
    bars: BarPresentation,
    #[cfg(target_os = "android")]
    pending_chat_web_link: Option<String>,
    #[cfg(target_os = "android")]
    chat_web_request: Option<Occurrence>,
    /// The test APK's submitted-frame counter.
    #[cfg(all(target_os = "android", feature = "preview-fps"))]
    pub(crate) fps: crate::android::fps::Counter,
    /// The device that lays it, or `None` where the pages draw it themselves.
    pub(crate) device: Option<Arc<dyn Device>>,
    /// The command executor.
    pub backend: Backend,
}

impl AppState {
    /// A state over `model` that sends commands to `backend`.
    pub fn new(model: Model, backend: Backend) -> Self {
        Self {
            model,
            address: TextEdit::new(""),
            username: TextEdit::new(""),
            binary: TextEdit::new(""),
            pin: TextEdit::new(""),
            password: TextEdit::new("").secure(),
            password_form: None,
            workspace_name: TextEdit::new(""),
            composer: TextEdit::new(""),
            stand_in: None,
            networks: TextEdit::new(""),
            lines: PaneLines::default(),
            usage_grid: rune::Live::new([0.0; 4]),
            lists: Lists::default(),
            chat_footer: COMPOSER_HEIGHT,
            chat_viewport: 0.0,
            chat_end: 0.0,
            chat_band: Cell::new([0.0; 2]),
            type_scale: Cell::new(1.0),
            chat_overflows: false,
            jump_hold: JumpHold::default(),
            chat_arrivals: Arrivals::default(),
            tables: Tables::default(),
            widgets: Widgets::default(),
            viewer: ViewerPose::default(),
            page_scroll: HashMap::new(),
            shown_page: Page::Home,
            shown_alert: None,
            alert_cut: false,
            navigated_back: false,
            route_moving: false,
            route_since: None,
            route_carried: 0.0,
            gesture: BackGesture::default(),
            shown: Shown::default(),
            usage_card: UsageCard::default(),
            usage_shown: None,
            usage_deadline: None,
            toast_since: None,
            pane_keys: false,
            bars: BarPresentation::default(),
            #[cfg(target_os = "android")]
            pending_chat_web_link: None,
            #[cfg(target_os = "android")]
            chat_web_request: None,
            #[cfg(all(target_os = "android", feature = "preview-fps"))]
            fps: crate::android::fps::Counter::new(),
            device: None,
            backend,
        }
    }

    /// A state that immediately reads the device identity and saved remotes, and looks whether
    /// widgets can run.
    pub fn started(model: Model, backend: Backend) -> Self {
        let mut state = Self::new(model, backend);
        state.model.load_setup();
        state.model.find_widget_programs();
        state.flush();
        state
    }

    /// Run a model intent, then send the commands it queued.
    pub fn act(&mut self, intent: impl FnOnce(&mut Model)) {
        self.change(intent);
        self.flush();
    }

    /// Change the model, lending the chat its composer while that is in use: only the chat knows
    /// when it lets go of the draft being written.
    fn change(&mut self, change: impl FnOnce(&mut Model)) {
        if self.model.page == Page::Chat
            && (self.composer.focused || self.composer.is_composing())
            && let Some(chat) = &mut self.model.chat
        {
            let stand_in = self.stand_in.take().unwrap_or_default();
            chat.editor = Some(std::mem::replace(&mut self.composer, stand_in));
        }
        change(&mut self.model);
        if let Some(editor) = self.model.chat.as_mut().and_then(|chat| chat.editor.take()) {
            self.stand_in = Some(std::mem::replace(&mut self.composer, editor));
        }
    }

    /// What blurs the page behind glass, given whether the system asks for less transparency.
    fn glass_blur(&self, reduced: bool) -> GlassBlur {
        match self.device.as_ref().map(|device| device.glass_blur()) {
            Some(GlassBlur::System) if reduced => GlassBlur::Paused,
            Some(blur) => blur,
            None => GlassBlur::Rune,
        }
    }

    /// Open a validated link without changing the route. An external app still pauses Bkpr
    /// and retires password-only visits.
    #[cfg(target_os = "android")]
    pub(crate) fn open_chat_web_link(&mut self, url: String, tx: &mut Tx) {
        if self.model.foreground && self.chat_web_scope().is_some() {
            self.change(|model| {
                if let Some(chat) = &mut model.chat {
                    chat.finish_word();
                }
            });
            // A consent dialog shown while the web surface closes should restore transcript
            // focus, not reopen the composer keyboard.
            tx.focus(views::chat::TRANSCRIPT, false);
            self.pending_chat_web_link = Some(url);
            self.flush();
        }
    }

    #[cfg(target_os = "android")]
    fn chat_web_scope(&self) -> Option<Occurrence> {
        if self.model.page != Page::Chat || self.back_layer() != Some(BackLayer::Page) {
            return None;
        }
        self.model.chat.as_ref().map(|chat| chat.occurrence)
    }

    #[cfg(target_os = "android")]
    fn flush_chat_web_link(&mut self) {
        let scope = self.chat_web_scope();
        // Cancel not only a visible cover but also an open that Android hasn't delivered yet.
        if self.chat_web_request.is_some() && self.chat_web_request != scope {
            self.chat_web_request = None;
            if let Some(device) = &self.device {
                device.close_chat_web_link();
            }
        }
        if let Some(url) = self.pending_chat_web_link.take()
            && let Some(chat) = scope
            && self.model.foreground
        {
            if self
                .device
                .as_ref()
                .is_some_and(|device| device.open_chat_web_link(&url).is_ok())
            {
                self.chat_web_request = Some(chat);
            } else {
                self.model.show_toast("Could not open link");
            }
        }
    }

    /// Send every queued command to the backend.
    pub fn flush(&mut self) {
        self.want_members();
        loop {
            let commands = self.model.take_commands();
            if commands.is_empty() {
                break;
            }
            for command in commands {
                self.execute(command);
            }
        }
        #[cfg(target_os = "android")]
        self.flush_chat_web_link();
        self.settle();
    }

    fn execute(&mut self, command: Command) {
        match &mut self.backend {
            Backend::Live(worker) => {
                let (line, catalog, launch) = match &command {
                    Command::PaneInput { submit, .. } => (*submit, None, None),
                    Command::ListManagedHarnesses { generation, .. } => {
                        (None, Some(*generation), None)
                    }
                    Command::CreateAgent { generation, .. } => (None, None, Some(*generation)),
                    _ => (None, None, None),
                };
                if !worker.send(command) {
                    const STOPPED: &str = "The transport stopped. Restart the app.";
                    if let Some(line) = line {
                        self.lines.settle(line, SubmitFate::NotSent);
                    }
                    if let Some(generation) = catalog {
                        self.apply(Event::ManagedHarnesses {
                            generation,
                            result: Err(Fault::other(STOPPED)),
                        });
                    } else if let Some(generation) = launch {
                        self.apply(Event::Created {
                            generation,
                            outcome: CreationOutcome::Rejected(STOPPED.into()),
                        });
                    }
                    self.model.cancel_tap();
                    self.model.show_toast(STOPPED);
                }
            }
            Backend::Demo => {
                for event in demo::answer(command) {
                    self.apply(event);
                }
            }
            Backend::Recorded(log) => log.push(command.summary()),
        }
    }

    fn apply(&mut self, event: Event) {
        // Only these change which posts are retained.
        let history = matches!(
            event,
            Event::Channel(
                _,
                ChannelUpdate::Snapshot(_) | ChannelUpdate::Appended(_) | ChannelUpdate::Closed
            ) | Event::History(..)
                | Event::Posted {
                    outcome: PostOutcome::Accepted(_),
                    ..
                }
        );
        self.change(|model| model.apply(event));
        if history && let Some(chat) = &self.model.chat {
            self.tables.prune(chat);
        }
    }

    /// Apply a backend result and send any follow-up it requires.
    pub fn handle(&mut self, event: Event) {
        self.apply(event);
        if !self.gesture.owed() {
            self.model.open_confirmed_agent();
        }
        self.flush();
    }

    /// Apply a backend result as [`Self::handle`] does, animating only what it opens or closes.
    pub(crate) fn receive(&mut self, event: Event, tx: &mut Tx) {
        let (before, jump) = (self.presence(), views::chat::jump_offer(self));
        let alert = self.model.alert_opening();
        let tail = views::chat::before_arrival(self, &event);
        if matches!(
            event,
            Event::Channel(_, ChannelUpdate::Snapshot(_) | ChannelUpdate::Retrying)
                | Event::History(..)
        ) {
            self.chat_arrivals = Arrivals::default();
        }
        let older = match &event {
            Event::History(read, Ok(_)) => {
                (self.model.chat.as_ref()).and_then(|chat| chat.oldest_before(*read))
            }
            _ => None,
        };
        self.handle(event);
        if alert != self.model.alert_opening() {
            self.chat_arrivals = Arrivals::default();
            tx.instant();
            self.place_chat_scroll(true, tx);
            if let Some(workspace) = self.model.take_alert_workspace() {
                views::workspaces::reveal_alert(&workspace, tx);
            }
            return;
        }
        self.stay(tx);
        if let Some(tail) = tail {
            views::chat::arrive(self, tail, tx);
        }
        if let Some(first) = older
            && let Some(chat) = &self.model.chat
            && chat.scroll.is_none()
            && chat.oldest().is_some_and(|oldest| oldest < first)
        {
            views::chat::keep_reading(self, chat, first, tx);
        }
        // Backend results apply instantly unless asked otherwise; pages, dialogs and toasts they
        // open or close still move as they do after a tap.
        if self.presence() != before {
            tx.animated();
        }
        let offer = views::chat::jump_offer(self);
        self.jump_hold.keep(jump, offer);
    }

    fn place_chat_scroll(&mut self, instant: bool, tx: &mut Tx) {
        if self.model.alert_opening().is_none()
            && self.model.page == Page::Chat
            && let Some(chat) = &mut self.model.chat
            && let Some(scroll) = chat.scroll.take()
        {
            views::chat::perform(scroll, instant, tx);
        }
    }

    /// Keep where the viewport `key` of `place` is scrolled to, and return it there once it is
    /// laid out again: pages are rebuilt when they are shown.
    pub(crate) fn scrolled(&mut self, place: ScrollPlace, key: &str, at: ScrollPos, tx: &mut Tx) {
        tx.live_only();
        let kept = match place {
            ScrollPlace::Page(page) => self.page_scroll.entry(page).or_default(),
            ScrollPlace::Visit(visit) => {
                let mut visits = self.model.visits.iter_mut();
                let Some(visit) = visits.find(|shown| shown.occurrence == visit) else {
                    return;
                };
                &mut visit.scroll
            }
        };
        let max = at.max[1].max(0.0);
        let offset = at.offset[1].clamp(0.0, max);
        if at.source != ScrollSource::None {
            *kept = offset;
            return;
        }
        *kept = kept.min(max);
        if (*kept - offset).abs() > 0.5 {
            tx.scroll_to_instant(key, 0.0, *kept);
        }
    }

    /// Keep view-local drafts and the navigation direction in step with the model after any
    /// change.
    fn settle(&mut self) {
        let alert = self.model.alert_opening();
        let cut = alert != self.shown_alert;
        self.shown_alert = alert;
        if self.model.page != self.shown_page || cut {
            self.alert_cut = cut;
            self.navigated_back = !cut && depth(self.model.page) < depth(self.shown_page);
            self.shown_page = self.model.page;
            self.route_moving = !cut && alert.is_none();
            self.route_since = None;
            self.route_carried = if cut { 0.0 } else { self.gesture.committed() };
            self.lists.drop_all();
            // The composer outlives its page, and the page's last frame still takes input after
            // the change. Reopening the chat must find neither focus nor a word from it.
            retire_editor(&mut self.composer);
        }
        let form = self.model.modal.as_ref().map(Modal::form);
        if self.password_form != form {
            self.password_form = form;
            self.password.clear();
        }
        self.lines.follow(self.model.pane.as_ref());
        for (line, fate) in self.model.take_submit_receipts() {
            self.lines.settle(line, fate);
        }
        self.follow_usage();
        self.follow_widgets();
        if !views::chat::widget::uncovered(self) {
            self.touched();
        }
        self.settle_gesture();
        if (self.lists.shown()).is_some_and(|side| !self.lists_side(side)) {
            self.lists.drop_all();
        }
        self.want_members();
        self.lists.follow(self.travel(BackLayer::ChatList));
        self.settle_shown();
        if !self.model.foreground {
            self.viewer.retire_touch();
        }
        self.tables.follow(
            self.model
                .chat
                .as_ref()
                .filter(|_| self.model.page == Page::Chat),
        );
        let Some(chat) = &mut self.model.chat else {
            self.viewer.show(None);
            return;
        };
        if let Some((text, selection)) = chat.restore.take() {
            if self.composer.text != text {
                self.composer.clear_composing_region();
                self.composer.text = text;
            }
            let byte = |offset: i32| usize::try_from(offset).unwrap_or(0);
            self.composer
                .set_selection(byte(selection.anchor), byte(selection.caret));
        }
        self.viewer
            .show(chat.viewer.as_ref().map(|viewer| &viewer.key));
    }

    /// Run the widgets the chat has, and end every other.
    fn follow_widgets(&mut self) {
        match &mut self.model.chat {
            Some(chat) => {
                (self.widgets).follow(&mut chat.widgets, &self.model.widget_support);
                let shows = |post: &str| chat.rows().any(|row| row.id == post);
                (self.widgets).keep_last(chat.watching(), shows);
            }
            None => self.widgets.clear(),
        }
        self.present_widgets();
    }

    /// Let exactly the widgets in sight draw.
    pub(crate) fn present_widgets(&self) {
        let Some(chat) = &self.model.chat else {
            return;
        };
        let sight = if !self.model.foreground
            || self.model.page != Page::Chat
            || self.model.chat_web_visible
        {
            Sight::None
        } else {
            match self.back_layer() {
                Some(BackLayer::Widget) => Sight::Maximized,
                Some(BackLayer::Page | BackLayer::ChatList) => Sight::Transcript,
                _ => Sight::None,
            }
        };
        self.widgets.present(&chat.widgets, sight);
    }

    /// Show what the widgets have new.
    pub(crate) fn widgets_ready(&mut self, tx: &mut Tx) {
        let news = (self.model.chat.as_mut())
            .map(|chat| self.widgets.ready(&mut chat.widgets))
            .unwrap_or_default();
        if !news.changed {
            tx.live_only();
            return;
        }
        if news.moves {
            // As when the reader opens or closes it.
            tx.animated();
            self.stay(tx);
        }
        self.settle();
    }

    /// What the chat shows next must not take a reader along who doesn't follow its end. Rune does
    /// so again once a card that closed or lost a line there left the view short.
    fn stay(&self, tx: &mut Tx) {
        let chat = self.model.chat.as_ref();
        if chat.is_some_and(|chat| !chat.position.follows) {
            tx.release_stick_bottom(views::chat::TRANSCRIPT);
        }
    }

    /// The reader did something in the chat: a widget that starts no longer moves it.
    pub(crate) fn touched(&mut self) {
        if let Some(chat) = &mut self.model.chat {
            chat.arriving = None;
        }
    }

    /// Keep the painted quota details on the tile of their exact accounts, open or closing.
    fn follow_usage(&mut self) {
        let visit = (self.model.visit()).filter(|_| self.model.page == Page::Workspaces);
        if let Some(shown) = &self.usage_shown
            && visit.is_none_or(|visit| !visit.owns_usage(shown))
        {
            self.usage_card.retire();
            self.usage_shown = None;
        }
        let Some(visit) = visit else {
            return;
        };
        if visit.usage.open.is_some() {
            self.usage_card.follow(visit.usage.open, true, 0.0);
            if !(self.usage_shown.as_ref()).is_some_and(|shown| visit.shows_usage(shown)) {
                self.usage_shown = visit.shown_usage();
            }
        } else if let Some(shown) = &self.usage_shown {
            let tile = visit.usage_position(shown);
            self.usage_card
                .follow(tile, false, self.gesture.committed());
        }
    }

    /// Open one of the chat's lists, closing the other, or close the open one.
    pub fn show_list(&mut self, side: Option<Side>) {
        let side = side.filter(|side| self.lists_side(*side));
        let writing = self.composer.focused;
        (self.lists).show(side, writing, self.gesture.reduced_motion.get());
        self.flush();
    }

    /// Whether the chat has something to list on `side`.
    pub(crate) fn lists_side(&self, side: Side) -> bool {
        let chat = self
            .model
            .chat
            .as_ref()
            .filter(|_| self.model.page == Page::Chat);
        chat.is_some_and(|chat| match side {
            Side::Members => chat.lists_members(),
            Side::Channels => chat.reader.channels.is_some(),
        })
    }

    /// Follow roster changes while the list shows, including during a swipe.
    fn want_members(&mut self) {
        let wanted = self.lists.wanted() == Some(Side::Members);
        if (self.model.chat.as_ref()).is_some_and(|chat| chat.wants_members() != wanted) {
            self.model.with_chat(|chat, _| chat.want_members(wanted));
        }
    }

    /// Name a channel member in the draft, at its caret. Whether the reader is writing there, with
    /// the soft keyboard, stays as it is.
    pub fn mention(&mut self, id: &ParticipantId) {
        self.chat(|chat, _| {
            chat.mention(id);
            Vec::new()
        });
        self.show_list(None);
    }

    /// The user changed the text of the chat composer.
    pub fn draft_edited(&mut self) {
        self.touched();
        let selection = editor_selection(&self.composer);
        if let Some(chat) = &mut self.model.chat {
            chat.edit(self.composer.text.clone(), selection);
        }
        self.settle();
    }

    /// The caret or selection moved in the chat composer.
    pub fn draft_selected(&mut self) {
        let selection = editor_selection(&self.composer);
        if let Some(chat) = &mut self.model.chat {
            chat.selection = selection;
        }
    }

    /// Replace the chat draft with `text`, as typing it would.
    pub fn type_draft(&mut self, text: &str) {
        self.composer = TextEdit::new(text);
        self.draft_edited();
    }

    /// Replace the presented pane's line with `text`, as typing it would.
    pub fn type_line(&mut self, text: &str) {
        self.lines.type_text(text);
    }

    /// Run a chat intent.
    pub fn chat(&mut self, intent: impl FnOnce(&mut Chat, u64) -> Vec<Command>) {
        self.act(|model| model.with_chat(intent));
    }

    /// Run a chat intent that starts reading from the remote ([`Model::with_connected_chat`]).
    pub fn connected_chat(&mut self, intent: impl FnOnce(&mut Chat, u64) -> Vec<Command>) {
        self.act(|model| model.with_connected_chat(intent));
    }

    /// `rt` has just handed a frame to the screen.
    pub(crate) fn frame_drawn(&self, rt: &Runtime<Self>) {
        self.drew(rt);
        #[cfg(all(target_os = "android", feature = "preview-fps"))]
        self.fps.drawn();
        if let Some(device) = &self.device {
            self.bars.drawn(rt, self.paper_travel(), device.as_ref());
        }
    }

    #[cfg(test)]
    pub(crate) fn settled_bar_papers(&self) -> [crate::worker::BarPaper; 2] {
        self.bars.settled()
    }

    fn presence(&self) -> Presence {
        Presence {
            page: self.model.page,
            modal: self.model.modal.as_ref().map(std::mem::discriminant),
            toast: self.model.toast().map(|(occurrence, _)| occurrence),
            prompt: self.model.prompt_id(),
            viewer: (self.model.chat.as_ref()).is_some_and(|chat| chat.viewer.is_some()),
            widget: (self.model.chat.as_ref())
                .is_some_and(|chat| chat.widgets.maximized().is_some()),
            closing_usage: self.usage_card.closing_tile(),
        }
    }
}

/// What is presented as a page, dialog or toast; a change animates even when the backend
/// caused it.
#[derive(PartialEq)]
struct Presence {
    page: Page,
    modal: Option<std::mem::Discriminant<Modal>>,
    toast: Option<Occurrence>,
    prompt: Option<PromptId>,
    viewer: bool,
    widget: bool,
    closing_usage: Option<usize>,
}

/// How deep `page` sits in the default navigation hierarchy (Home 0).
pub fn depth(page: Page) -> u8 {
    page.parent().map_or(0, |parent| 1 + depth(parent))
}

/// How long pages stay opaque after a page change: the navigation transition and a margin.
const ROUTE_FILL_SECONDS: f64 = 0.45;

/// Logical size of the phone-shaped window used on desktop and for snapshots.
pub const PHONE: (f32, f32) = (390.0, 844.0);

/// The Rune application spec. `init` builds the offline demo; hosts replace it with
/// [`App::init`] to attach a live endpoint.
pub fn spec() -> AppSpec<AppState> {
    AppSpec {
        scenes: views::scenes::SCENES,
        fonts: fonts::FILES,
        families: fonts::FAMILIES,
        on_key: Some(on_key),
        poll: Some(poll),
        ..AppSpec::new(
            "Bkpr",
            PHONE,
            || AppState::new(demo::model(), Backend::Demo),
            view,
        )
    }
}

/// Android Back and desktop Escape walk up one level; on Home they are not consumed.
fn on_key(state: &mut AppState, key: &KeyEvent, tx: &mut Tx) -> bool {
    match key.key {
        // A held key walks up once.
        Key::Escape | Key::BrowserBack => {
            if state.model.alert_opening().is_some() {
                tx.instant();
            }
            tx.key_repeat() || state.back()
        }
        _ => {
            state.model.alert_opening().is_none()
                && state.model.page == Page::Chat
                && views::chat::scroll_key(state, key, tx)
        }
    }
}

/// Return and Space from before a dialog or form showed what it asks press nothing in it.
fn on_key_capture(state: &mut AppState, key: &KeyEvent, tx: &mut Tx) -> bool {
    state.touched();
    state.precedes_decision(key, tx.text_focused(), tx.input_time())
}

/// An app over [`spec`] with the hooks the live and demo apps share.
fn hooked() -> App<AppState> {
    App::new(spec())
        .on_visibility(visibility)
        .on_focus(focus)
        .on_key_capture(on_key_capture)
        .on_frame_drawn(|rt| rt.state.frame_drawn(rt))
}

/// Expire toasts, move the chat transcript and refresh usage clocks.
fn poll(state: &mut AppState, clock: f64, tx: &mut Tx) -> bool {
    let mut changed = views::chat::settle_jump(state, tx);
    state.place_chat_scroll(false, tx);
    let (retired, wait) = (state.usage_card).poll(clock, state.gesture.reduced_motion.get());
    changed |= retired;
    if let Some(wait) = wait {
        tx.wake_after(wait);
    }
    let (gone, wait) = state.lists.poll(clock);
    changed |= gone;
    if let Some(wait) = wait {
        tx.wake_after(wait);
    }
    let pane_keys = state.model.pane_takes_keys();
    if pane_keys && !state.pane_keys {
        tx.focus_when_shown(views::pane::WELL, false);
    }
    state.pane_keys = pane_keys;
    if let Some((occurrence, _)) = state.model.toast() {
        let since = match state.toast_since {
            Some((shown, since)) if shown == occurrence => since,
            _ => {
                state.toast_since = Some((occurrence, clock));
                clock
            }
        };
        let left = TOAST_SECONDS - (clock - since);
        if left <= 0.0 {
            state.model.dismiss_toast(occurrence);
            state.toast_since = None;
            tx.animated();
            changed = true;
        } else {
            tx.wake_after(Duration::from_secs_f64(left));
        }
    } else {
        state.toast_since = None;
    }
    if state.route_moving {
        let since = *state.route_since.get_or_insert(clock);
        let left = ROUTE_FILL_SECONDS - (clock - since);
        if left <= 0.0 {
            state.route_moving = false;
            state.route_since = None;
            changed = true;
        } else {
            tx.wake_after(Duration::from_secs_f64(left));
        }
    }
    if state.model.page == Page::Workspaces
        && let Some(next) = state.model.refresh_usage_time(crate::chat::now_ms())
    {
        let wait = next.saturating_sub(crate::chat::now_ms());
        tx.wake_after(Duration::from_millis(wait.max(250)));
        // The labels were recomputed only when the deadline moved.
        if state.usage_deadline != Some(next) {
            state.usage_deadline = Some(next);
            changed = true;
        }
    }
    changed
}

/// On Android an Activity is in the foreground only while resumed, which [`focus`] reports.
/// `onStop` can follow `onPause` by many seconds, too late to release SSH connections.
const FOCUS_IS_FOREGROUND: bool = cfg!(target_os = "android");

fn visibility(state: &mut AppState, visible: bool, _: &mut Tx) {
    if !(visible && FOCUS_IS_FOREGROUND) {
        state.act(|model| model.set_foreground(visible));
    }
}

fn focus(state: &mut AppState, focused: bool, _: &mut Tx) {
    if FOCUS_IS_FOREGROUND {
        state.act(|model| model.set_foreground(focused));
    }
}

/// Build the live app over the platform services `connect` makes. Platform and worker results
/// go through its sink and apply on the UI thread in order. Nothing connects until a remote's
/// switch is on.
pub fn live_app(
    connect: impl FnOnce(Sink) -> anyhow::Result<Services>,
) -> anyhow::Result<App<AppState>> {
    let app = hooked();
    let handle = app.handle();
    let widgets = handle.clone();
    let sink: Sink = Arc::new(move |event| {
        handle.update(move |state: &mut AppState, tx| state.receive(event, tx))
    });
    let mut services = connect(sink.clone())?;
    let mut model = Model::new();
    // A few bytes read once before the first frame, so the first frame already has the user's
    // glass; every later write goes through the worker's blocking pool.
    model.appearance_stored = services.appearance.is_some();
    model.hardware_keyboard = services.hardware_keyboard;
    model.appearance = services
        .appearance
        .as_deref()
        .map_or_else(appearance::defaults, |path| {
            GlassPreference::load(path, &RANGES)
        });
    model.downloads = services.exports.is_some().then(|| Downloads {
        folder: String::new(),
        system: services.system_downloads,
    });
    match std::mem::replace(&mut services.push, PushService::None) {
        PushService::None => {}
        PushService::Unavailable(status) => model.push_unavailable(status),
        PushService::Ready(platform) => {
            let identities = services.identities.clone();
            model.configure_push(
                platform,
                Arc::new(move |saved, fingerprint| {
                    endpoint(identities.as_ref(), saved.profile().clone(), fingerprint)
                }),
            );
        }
    }
    let device = services.device.clone();
    if let Some(device) = &device {
        device.system_glass(model.appearance.glass);
    }
    let initial_alert = services.initial_alert.take();
    let worker = Worker::spawn(services, sink)?;
    Ok(app.init(move || {
        let mut state = AppState {
            device,
            ..AppState::started(model, Backend::Live(worker))
        };
        if let Some(tap) = initial_alert {
            state.handle(Event::NotificationTapped(tap));
        }
        (state.widgets).wake_with(move || {
            widgets.update(|state: &mut AppState, tx| state.widgets_ready(tx));
        });
        state
    }))
}

/// What a page's scroll position belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollPlace {
    /// The page, for as long as the app runs.
    Page(Page),
    /// One visit of a session, which opening the session again continues.
    Visit(Occurrence),
}

/// The offline demo app.
pub fn demo_app() -> App<AppState> {
    hooked().init(|| AppState::new(demo::model(), Backend::Demo))
}

fn view_page(
    s: &AppState,
    page: Page,
    p: &Palette,
    insets: views::Insets,
    cx: &Cx<AppState>,
) -> El {
    let content = match page {
        Page::Home => views::catalog::home(s, p, insets),
        Page::Manage => views::catalog::manage(s, p, insets),
        Page::Profile => views::catalog::profile(s, p, insets),
        Page::Settings => views::settings::settings(s, p, insets),
        Page::Workspaces => views::workspaces::workspaces(s, p, insets),
        Page::Pane => views::pane::pane(s, p, insets, CellMetrics::new(cx.env().scale)),
        Page::Chat => views::chat::page(s, p, insets, cx.system_text_scale()),
    };
    views::framed(content, insets)
}

/// The colour a page lies on.
pub(crate) fn page_paper(page: Page, p: &Palette) -> rune::Color {
    if page == Page::Chat {
        p.card_face
    } else {
        p.backdrop
    }
}

/// The paper a settled `page` needs over the status bar and the navigation bar: its own colour
/// where it scrolls under them, and none over what it fixes there.
fn bar_papers(page: Page, p: &Palette) -> [Option<rune::Color>; 2] {
    let paper = Some(page_paper(page, p));
    match page {
        Page::Pane => [None, None],
        Page::Profile => [None, paper],
        _ => [paper, paper],
    }
}

/// Supported scale for text that follows the system size.
const TYPE_SCALES: (f32, f32) = (0.8, 2.0);

/// The root view: the presented page, safe-area insets, modals and the toast.
pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    cx.press_on_return();
    let blur = s.glass_blur(cx.system_reduced_transparency());
    let p = Palette::drawn(cx.system_dark(), s.model.appearance, blur);
    if let Some(device) = &s.device {
        device.system_glass(p.glass_on());
    }
    s.gesture.present(cx.is_reduced_motion());
    s.jump_hold.present();
    s.type_scale
        .set(cx.system_text_scale().clamp(TYPE_SCALES.0, TYPE_SCALES.1));
    let scale = cx.env().scale;
    let window = cx.window_size();
    let insets = views::Insets::new(cx.safe_area(), cx.keyboard_inset(), window);
    let bars = BarLayout {
        window,
        bars: [insets.bars.top, insets.bars.bottom],
        scale,
    };
    if let Some(id) = s.model.alert_opening() {
        s.bars
            .prepare(bars, [Some(p.backdrop); 2], PaperTravel::None, None);
        let loading = col()
            .center()
            .gap(12.0)
            .child(spinner(26.0, &p).key("notification-progress"))
            .child(announced(body(TAP_OPENING, 14.0, p.muted)));
        return s.takes_back(
            views::framed(loading, insets)
                .key(format!("notification-opening-{id}"))
                .w_full()
                .h_full()
                .min_h(0.0)
                .fill(p.backdrop)
                .transition(Transition::none())
                .mount_whole(),
        );
    }
    // Each page is a card over the one it came from: a deeper page grows in
    // over its parent, and Back recedes it to reveal the parent underneath. Deeper pages paint
    // above shallower ones, including while one of them is leaving.
    let back = s.navigated_back;
    let paper = page_paper(s.model.page, &p);
    let room = Room {
        scale,
        column: views::chat::widget::inside(views::chat::post::column_width(insets.width)),
        screen: views::chat::widget::screen(insets),
    };
    s.widgets.frame(room, &p);
    let page = |page: Page| {
        view_page(s, page, &p, insets, cx)
            .key(format!("page-{page:?}"))
            .w_full()
            .h_full()
            .min_h(0.0)
            .paint_order(i16::from(depth(page)))
            .exit_fill(page_paper(page, &p))
            .children(begins(Layer::Cover, &p))
    };
    let travel = s.travel(BackLayer::Page);
    let mut route = motion::route_page(
        page(s.model.page).fill(if s.route_moving {
            paper
        } else {
            rune::Color::TRANSPARENT
        }),
        travel,
    );
    if s.alert_cut && matches!(travel, Travel::Rest) {
        route = route.transition(Transition::none()).mount_whole();
    } else if back {
        route = route.transition(motion::route_underneath()).mount_whole();
    }
    let papers_travel = s.paper_travel();
    let follows = |layer| matches!(papers_travel, PaperTravel::Open(shown, _) if shown == layer);
    let mut papers = bar_papers(s.model.page, &p);
    let mut back_paper = if follows(BackLayer::Page)
        && let Some(parent) = s.model.back_page()
    {
        Some(BackPaper::from(
            &route,
            PaperEffect::Route {
                front: papers,
                parent: bar_papers(parent, &p),
                shade_key: motion::ROUTE_SHADE_KEY,
            },
        ))
    } else {
        None
    };
    let mut beneath = Vec::new();
    if let Some(held) = travel.held()
        && let Some(parent) = s.model.back_page()
    {
        beneath.push(
            motion::navigation(
                page(parent)
                    .fill(page_paper(parent, &p))
                    .inert()
                    .mount_whole(),
                motion::route_underneath(),
            )
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)),
        );
        beneath.push(motion::shade(held).paint_order(i16::from(depth(parent))));
    }
    // A cancelled gesture covers the parent again, whichever way the page itself was reached.
    let (leaving, leaving_on) = match travel {
        Travel::Returning(_) => (motion::route_covered(), travel.settling()),
        _ if back => (
            motion::route_from(s.route_carried),
            motion::finish(s.route_carried),
        ),
        _ => (motion::route_covered(), theme::NAVIGATION),
    };
    let shown_over = (!beneath.is_empty()).then_some(paper);
    route = route.child(motion::route_back(shown_over, leaving_on));
    let routes = col()
        .key("routes")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child_exit(leaving)
        .child_exit_motion(leaving_on)
        .children(beneath)
        .child(route);
    let mut root = col()
        .key("root")
        .w_full()
        .h_full()
        .fill(paper)
        .transition(Transition::none())
        .mount_whole()
        .child(routes);
    if let Some(page) = views::modals::new_workspace(s, &p, insets) {
        const SHADE_KEY: &str = "new-workspace-shade";
        if follows(BackLayer::NewWorkspace) {
            back_paper = Some(BackPaper::from(
                &page,
                PaperEffect::Route {
                    front: papers,
                    parent: papers,
                    shade_key: SHADE_KEY,
                },
            ));
        }
        if let Some(held) = s.travel(BackLayer::NewWorkspace).held() {
            root = root.child(motion::shade(held).key(SHADE_KEY));
        }
        root = root.child(s.takes_back(page));
    }
    if s.model.page == Page::Workspaces
        && let Some(details) = views::usage::details(s, &p, insets)
    {
        root = root.child(s.takes_back(details));
    }
    // The paper lies above the scrim, so tint it by the same wash as the page underneath.
    let wash = p.scrim();
    let dim = |papers: [Option<rune::Color>; 2]| {
        papers.map(|paper| paper.map(|paper| washed(paper, wash)))
    };
    let scrim = |dialog: &crate::ui::Dialog, under| {
        BackPaper::from(
            dialog.scrim.as_ref().unwrap_or(&dialog.surface),
            PaperEffect::Scrim { under, wash },
        )
    };
    if let Some(modal) = views::modals::modal_view(s, &p, insets) {
        if follows(BackLayer::Modal) {
            back_paper = Some(scrim(&modal, papers));
        }
        papers = dim(papers);
        root = root
            .children(modal.scrim)
            .child(s.takes_back(modal.surface));
    }
    if s.model.page == Page::Chat
        && let Some(widget) = views::chat::widget::maximized(s, &p, insets)
    {
        if follows(BackLayer::Widget) {
            back_paper = Some(BackPaper::from(
                &widget,
                PaperEffect::Cover { under: papers },
            ));
        }
        papers = [None, None];
        root = root.child(s.takes_back(widget));
    }
    if let Some(viewer) = views::chat::viewer::view(s, &p, insets) {
        if follows(BackLayer::Viewer) {
            back_paper = Some(BackPaper::from(
                &viewer,
                PaperEffect::Cover { under: papers },
            ));
        }
        papers = [None, None];
        root = root.child(s.takes_back(viewer));
    }
    if let Some(consent) = views::modals::consent(s, &p, insets) {
        if follows(BackLayer::Consent) {
            back_paper = Some(scrim(&consent, papers));
        }
        papers = dim(papers);
        root = root
            .children(consent.scrim)
            .child(s.takes_back(consent.surface));
    }
    if let Some(toast) = views::toast(s, &p, insets) {
        root = root.child(toast);
    }
    s.bars.prepare(bars, papers, papers_travel, back_paper);
    s.takes_back(root)
}
