//! What Back closes, and the system Back gesture that carries it there.
//!
//! A gesture holds the exact thing it started on. Once that thing is gone or can't be closed any
//! more the gesture does nothing, even when something alike takes its place.

use crate::app::AppState;
use crate::consent::PromptId;
use crate::model::{Modal, Occurrence, Page, UsageRef};
use crate::motion::Travel;
use crate::views::{chat, modals};
use bkpr_mobile_core::chat_images::Key;
use rune::{BackGestureEvent, El, Key as KeyCode, KeyEvent, Runtime, Tx};
use std::cell::{Cell, RefCell};
use std::time::Instant;

/// A surface Back can close, topmost first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackLayer {
    /// The exact notification activation being resolved.
    Alert,
    /// The consent dialog.
    Consent,
    /// The chat's full-screen image.
    Viewer,
    /// The chat's full-screen widget.
    Widget,
    /// A dialog for host setup or choosing a managed agent.
    Modal,
    /// The quota details.
    Usage,
    /// The New workspace page.
    NewWorkspace,
    /// The chat's list of channels or members.
    ChatList,
    /// The presented page.
    Page,
}

/// Exactly what a gesture holds, or what a control was drawn for.
#[derive(Clone)]
struct BackTarget {
    layer: BackLayer,
    subject: Subject,
    /// Back could close it, rather than having to wait for it.
    dismissible: bool,
}

#[derive(Clone)]
enum Subject {
    Alert(Occurrence),
    Prompt(PromptId),
    Image(Place, Key),
    Widget(Place, u64),
    Dialog(Place, Occurrence),
    Usage(UsageRef),
    Place(Place),
}

/// The presented page, and which visit to it.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Fixed(Page),
    Session(Option<Occurrence>),
    /// The generation of the pane's watch.
    Pane(Option<u64>),
    Chat(Option<Occurrence>),
}

/// The dialog or form on top, and when a frame first showed what it asks.
#[derive(Default)]
pub(crate) struct Shown(RefCell<Option<(BackTarget, Instant)>>);

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    /// A finger holds `target` this far towards closing.
    Held { target: BackTarget, progress: f32 },
    /// A finger is still down, but what it held is gone.
    Lost,
    /// Let go this far, and on its way back.
    Returning { target: BackTarget, from: f32 },
    /// Committed: the retained exit belongs to the view revealed by this Back.
    Finished {
        revealed: Option<BackTarget>,
        waiting: Option<PromptId>,
    },
}

/// Which part of predictive Back can still affect the paper on a drawn frame.
#[derive(Clone, Copy)]
pub(crate) enum PaperTravel {
    /// No gesture pose is visible.
    None,
    /// A previewed layer that is still open, under a finger or awaiting its answer.
    Open(BackLayer, u64),
    /// The held layer is settling open again.
    Returning(u64),
    /// The held layer can still be drawn as it exits.
    Finished(u64),
}

/// The system Back gesture in flight.
#[derive(Default)]
pub struct BackGesture {
    phase: Phase,
    /// Fences the last drawn pose from a newer gesture handled before the next frame.
    sequence: u64,
    committed: f32,
    /// How far the view last built shows what is held, which later steps of the same frame can
    /// leave behind.
    viewed: Cell<f32>,
    /// Whether the presented view reduces motion, so that nothing follows the finger.
    pub reduced_motion: Cell<bool>,
}

impl BackGesture {
    /// The view being built is what the gesture shows, under `reduced_motion` or not.
    pub fn present(&self, reduced_motion: bool) {
        self.reduced_motion.set(reduced_motion);
        self.viewed.set(match &self.phase {
            Phase::Held { target, progress } if target.dismissible && !reduced_motion => *progress,
            _ => 0.0,
        });
    }

    /// How far the gesture committing right now is shown to have carried what it closes, or 0
    /// for anything else.
    pub fn committed(&self) -> f32 {
        self.committed
    }

    /// Whether the end of a gesture is still to come.
    pub(crate) fn owed(&self) -> bool {
        matches!(self.phase, Phase::Held { .. } | Phase::Lost)
    }

    /// Where the gesture has `layer`. At most one layer is away from rest.
    fn travel(&self, layer: BackLayer) -> Travel {
        if self.reduced_motion.get() {
            return Travel::Rest;
        }
        match &self.phase {
            Phase::Held { target, progress } if target.layer == layer && target.dismissible => {
                Travel::Held(*progress)
            }
            Phase::Returning { target, from } if target.layer == layer => Travel::Returning(*from),
            _ => Travel::Rest,
        }
    }
}

impl AppState {
    /// Where a Back gesture has `layer`.
    pub fn travel(&self, layer: BackLayer) -> Travel {
        self.gesture.travel(layer)
    }

    /// The topmost surface Back can close, or `None` where Back leaves the app.
    pub(crate) fn back_layer(&self) -> Option<BackLayer> {
        if self.model.alert_opening().is_some() {
            Some(BackLayer::Alert)
        } else if self.model.prompting() {
            Some(BackLayer::Consent)
        } else {
            self.beneath_consent()
        }
    }

    fn beneath_consent(&self) -> Option<BackLayer> {
        let model = &self.model;
        let chat = model.chat.as_ref().filter(|_| model.page == Page::Chat);
        let creation = matches!(model.modal, Some(Modal::NewWorkspace { .. }));
        if chat.is_some_and(|chat| chat.viewer.is_some()) {
            Some(BackLayer::Viewer)
        } else if chat.is_some_and(|chat| chat.widgets.maximized().is_some()) {
            Some(BackLayer::Widget)
        } else if model.modal.is_some() && !creation {
            Some(BackLayer::Modal)
        } else if model.page == Page::Workspaces
            && model
                .visit()
                .is_some_and(|visit| visit.usage.open.is_some())
        {
            Some(BackLayer::Usage)
        } else if creation {
            Some(BackLayer::NewWorkspace)
        } else if chat.is_some() && self.lists.open().is_some() {
            Some(BackLayer::ChatList)
        } else {
            (model.page != Page::Home).then_some(BackLayer::Page)
        }
    }

    fn place(&self) -> Place {
        let model = &self.model;
        match model.page {
            page @ (Page::Home | Page::Manage | Page::Profile | Page::Settings) => {
                Place::Fixed(page)
            }
            Page::Workspaces => Place::Session(model.visit().map(|visit| visit.occurrence)),
            Page::Pane => Place::Pane(model.pane.as_ref().map(|pane| pane.generation)),
            Page::Chat => Place::Chat(model.chat.as_ref().map(|chat| chat.occurrence)),
        }
    }

    /// Whether Back can close `layer` now, rather than having to wait for it.
    fn dismissible(&self, layer: BackLayer) -> bool {
        match layer {
            BackLayer::Consent => !self.model.answering_prompt(),
            BackLayer::Modal | BackLayer::NewWorkspace | BackLayer::Page => {
                !self.model.creating() && !self.model.saving_profile()
            }
            BackLayer::Alert
            | BackLayer::Viewer
            | BackLayer::Widget
            | BackLayer::Usage
            | BackLayer::ChatList => true,
        }
    }

    fn back_target(&self) -> Option<BackTarget> {
        self.target(self.back_layer()?)
    }

    fn target(&self, layer: BackLayer) -> Option<BackTarget> {
        let model = &self.model;
        let subject = match layer {
            BackLayer::Alert => Subject::Alert(model.alert_opening()?),
            BackLayer::Consent => Subject::Prompt(model.prompt_id()?),
            BackLayer::Viewer => {
                let viewer = model.chat.as_ref()?.viewer.as_ref()?;
                Subject::Image(self.place(), viewer.key.clone())
            }
            BackLayer::Widget => {
                let (run, _) = model.chat.as_ref()?.widgets.maximized()?;
                Subject::Widget(self.place(), run)
            }
            BackLayer::Modal | BackLayer::NewWorkspace => {
                Subject::Dialog(self.place(), model.modal.as_ref()?.form())
            }
            BackLayer::Usage => Subject::Usage(model.visit()?.shown_usage()?),
            BackLayer::ChatList | BackLayer::Page => Subject::Place(self.place()),
        };
        Some(BackTarget {
            layer,
            subject,
            dismissible: self.dismissible(layer),
        })
    }

    /// Whether Back would still close exactly `target`, or still have to wait for it.
    fn presents(&self, target: &BackTarget) -> bool {
        self.back_layer() == Some(target.layer) && self.matches_target(target)
    }

    fn matches_target(&self, target: &BackTarget) -> bool {
        let model = &self.model;
        self.dismissible(target.layer) == target.dismissible
            && match &target.subject {
                Subject::Alert(id) => model.alert_opening() == Some(*id),
                Subject::Prompt(prompt) => model.shows_prompt(prompt),
                Subject::Image(place, key) => {
                    self.place() == *place
                        && (model.chat.as_ref())
                            .and_then(|chat| chat.viewer.as_ref())
                            .is_some_and(|viewer| viewer.key == *key)
                }
                Subject::Widget(place, run) => {
                    self.place() == *place
                        && (model.chat.as_ref())
                            .and_then(|chat| chat.widgets.maximized())
                            .is_some_and(|(shown, _)| shown == *run)
                }
                Subject::Dialog(place, form) => {
                    self.place() == *place && model.modal.as_ref().map(Modal::form) == Some(*form)
                }
                Subject::Usage(shown) => {
                    model.visit().is_some_and(|visit| visit.shows_usage(shown))
                }
                Subject::Place(place) => self.place() == *place,
            }
    }

    /// Close the topmost surface or walk up one page. Returns whether Back was used, which it
    /// also is by something that has to finish first.
    pub fn back(&mut self) -> bool {
        let Some(layer) = self.back_layer() else {
            return false;
        };
        match layer {
            // Nothing underneath moves. Only a channel join is set aside rather than refused.
            BackLayer::Consent => self.act(|model| model.back_from_prompt()),
            BackLayer::Viewer => self.chat(|chat, _| chat.close_image()),
            BackLayer::Widget => self.chat(|chat, _| {
                chat.widgets.restore();
                Vec::new()
            }),
            BackLayer::Usage => self.act(|model| {
                model.open_usage(None);
            }),
            BackLayer::ChatList => self.show_list(None),
            BackLayer::Alert | BackLayer::Modal | BackLayer::NewWorkspace | BackLayer::Page => self
                .act(|model| {
                    model.back();
                }),
        }
        true
    }

    /// `act` for a control on `layer`. It runs only while exactly what the control was drawn for
    /// is still topmost, and never for one drawn while that was busy: a press is handled at the
    /// next frame, when a request may cover it or its like have replaced it.
    pub(crate) fn on_layer<F>(
        &self,
        layer: BackLayer,
        act: F,
    ) -> impl Fn(&mut Self) + Clone + 'static + use<F>
    where
        F: Fn(&mut Self) + Clone + 'static,
    {
        let target =
            (self.back_target()).filter(|target| target.layer == layer && target.dismissible);
        move |s| {
            if s.model.foreground && target.as_ref().is_some_and(|target| s.presents(target)) {
                act(s);
            }
        }
    }

    /// An affirmative answer for exactly this request. Any press of a pointer must start after a
    /// frame showed the decision. Key capture already fences keys. Accessibility can read the
    /// dialog without scrolling it, so its actions do not need the decision text in the viewport.
    pub(crate) fn on_approval<F>(
        &self,
        layer: BackLayer,
        act: F,
    ) -> impl Fn(&mut Self, &mut Tx) + Clone + 'static + use<F>
    where
        F: Fn(&mut Self) + Clone + 'static,
    {
        let act = self.on_layer(layer, act);
        move |s, tx| {
            let point = tx.press_point();
            let contact = tx.touch_tap() || point.is_some();
            if !contact || s.after_decision(point.and_then(|point| point.started_at())) {
                act(s);
            }
        }
    }

    /// Closes `layer` as Back does, for a control on it.
    pub(crate) fn closes(&self, layer: BackLayer) -> impl Fn(&mut Self) + Clone + 'static + use<> {
        self.on_layer(layer, |s| {
            s.back();
        })
    }

    /// Whether what is on top asks for something a key could answer or submit.
    fn asks(&self) -> bool {
        matches!(
            self.back_layer(),
            Some(BackLayer::Consent | BackLayer::Modal | BackLayer::NewWorkspace)
        )
    }

    /// When a frame first showed exactly what is on top now.
    fn shown_since(&self) -> Option<Instant> {
        let shown = self.shown.0.borrow();
        let (_, since) = shown.as_ref().filter(|(top, _)| self.presents(top))?;
        Some(*since)
    }

    fn after_decision(&self, started: Option<Instant>) -> bool {
        started.is_some_and(|at| self.shown_since().is_some_and(|since| at > since))
    }

    /// Note what the frame `rt` just handed to the screen shows for the first time.
    pub(crate) fn drew(&self, rt: &Runtime<Self>) {
        // Only a built view knows how much room its widgets have.
        self.present_widgets();
        if self.model.foreground
            && self.asks()
            && self.shown_since().is_none()
            && modals::decision_shown(self, rt)
        {
            let top = self.back_target().map(|top| (top, Instant::now()));
            self.shown.0.replace(top);
        }
        if self.model.foreground
            && let Some(chat) = &self.model.chat
            && let Some(message) = chat.unseen_refusal()
            && chat::draft_shown(self, rt, message)
        {
            chat.showed_refusal();
        }
    }

    /// Forget what was on top once it is covered, replaced, busy or hidden.
    pub(crate) fn settle_shown(&self) {
        if !self.model.foreground || self.shown_since().is_none() {
            self.shown.0.take();
        }
    }

    /// Whether `key` may not press or submit anything in the dialog or form on top, because it
    /// `arrived` before a frame first showed what that asks, or at no known time. Keys go to
    /// whatever has focus once they are handled, which can be long after. Those that type into a
    /// field, move focus or scroll are free to, as is system Back, which refuses.
    pub(crate) fn precedes_decision(
        &self,
        key: &KeyEvent,
        typing: bool,
        arrived: Option<Instant>,
    ) -> bool {
        let presses = match &key.key {
            KeyCode::Enter => true,
            KeyCode::Text(text) => text == " " && !typing,
            _ => false,
        };
        presses && self.asks() && !self.after_decision(arrived)
    }

    /// Let go of what the gesture holds once it is no longer exactly what Back would close.
    pub(crate) fn settle_gesture(&mut self) {
        let next = match &self.gesture.phase {
            Phase::Held { target, .. } if !self.presents(target) => Phase::Lost,
            Phase::Returning { target, .. } if !self.presents(target) => Phase::Idle,
            Phase::Finished { revealed, waiting } => {
                let layer = if waiting.as_ref().is_some_and(|id| self.waits_for_answer(id)) {
                    self.beneath_consent()
                } else {
                    self.back_layer()
                };
                if revealed.as_ref().map(|target| target.layer) == layer
                    && revealed
                        .as_ref()
                        .is_none_or(|target| self.matches_target(target))
                {
                    return;
                }
                Phase::Idle
            }
            _ => return,
        };
        self.gesture.phase = next;
    }

    fn waits_for_answer(&self, prompt: &PromptId) -> bool {
        self.back_layer() == Some(BackLayer::Consent)
            && self.model.answering_prompt()
            && self.model.shows_prompt(prompt)
    }

    /// The native paper uses the drawn preview and release of this exact gesture.
    pub(crate) fn paper_travel(&self) -> PaperTravel {
        let sequence = self.gesture.sequence;
        match &self.gesture.phase {
            Phase::Held { target, .. } if target.dismissible => {
                PaperTravel::Open(target.layer, sequence)
            }
            Phase::Returning { .. } => PaperTravel::Returning(sequence),
            Phase::Finished {
                waiting: Some(id), ..
            } if self.waits_for_answer(id) => PaperTravel::Open(BackLayer::Consent, sequence),
            Phase::Finished { .. } => PaperTravel::Finished(sequence),
            _ => PaperTravel::None,
        }
    }

    fn finish_gesture(&mut self, target: BackTarget, viewed: f32) {
        self.gesture.committed = viewed;
        self.back();
        self.gesture.committed = 0.0;
        // A refusal can leave its scrim on screen until the exact answer comes back.
        let waiting = match target.subject {
            Subject::Prompt(id) if self.waits_for_answer(&id) => Some(id),
            _ => None,
        };
        let revealed = if waiting.is_some() {
            self.beneath_consent().and_then(|layer| self.target(layer))
        } else {
            self.back_target()
        };
        self.gesture.phase = Phase::Finished { revealed, waiting };
    }

    /// Follow one step of the system Back gesture. Returns whether it was used.
    fn back_gesture(&mut self, event: BackGestureEvent) -> bool {
        self.settle_gesture();
        match event {
            BackGestureEvent::Started { .. } => {
                self.gesture.sequence += 1;
                self.gesture.viewed.set(0.0);
                let target = self.back_target();
                if (target.as_ref()).is_some_and(|target| target.layer == BackLayer::Viewer) {
                    self.viewer.yield_to_back(Instant::now());
                }
                let used = target.is_some();
                self.gesture.phase = target.map_or(Phase::Idle, |target| Phase::Held {
                    target,
                    progress: 0.0,
                });
                used
            }
            BackGestureEvent::Progressed { progress: to, .. } => {
                if let Phase::Held { progress, .. } = &mut self.gesture.phase {
                    *progress = to;
                }
                true
            }
            BackGestureEvent::Cancelled => {
                self.gesture.phase = match std::mem::take(&mut self.gesture.phase) {
                    Phase::Held { target, progress } if target.dismissible => Phase::Returning {
                        from: progress,
                        target,
                    },
                    _ => Phase::Idle,
                };
                if self.model.open_confirmed_agent() {
                    self.flush();
                }
                true
            }
            BackGestureEvent::Committed => {
                match std::mem::take(&mut self.gesture.phase) {
                    Phase::Held { target, .. } => {
                        if target.dismissible {
                            self.finish_gesture(target, self.gesture.viewed.get());
                        }
                        true
                    }
                    Phase::Returning { target, .. } => {
                        self.finish_gesture(target, 0.0);
                        true
                    }
                    Phase::Lost => true,
                    // The Back button, or a system without gesture previews.
                    Phase::Idle | Phase::Finished { .. } => self.back(),
                }
            }
        }
    }

    /// `element` hears the system Back gesture while there is something to close or a gesture to
    /// finish. Otherwise Android keeps it, and previews leaving the app.
    pub(crate) fn takes_back(&self, element: El) -> El {
        if self.gesture.owed() || self.back_layer().is_some() {
            element.on_back_gesture(on_back_gesture)
        } else {
            element
        }
    }
}

fn on_back_gesture(state: &mut AppState, event: BackGestureEvent, tx: &mut Tx) -> bool {
    let closing = matches!(event, BackGestureEvent::Committed)
        .then(|| state.back_target().filter(|target| target.dismissible))
        .flatten();
    let page = state.model.page;
    let used = state.back_gesture(event);
    state.lists.follow(state.travel(BackLayer::ChatList));
    let moves = match event {
        BackGestureEvent::Committed => closing
            .as_ref()
            .is_some_and(|target| !state.presents(target)),
        BackGestureEvent::Cancelled => {
            page != state.model.page || matches!(state.gesture.phase, Phase::Returning { .. })
        }
        _ => false,
    };
    if moves && closing.is_some_and(|target| target.layer == BackLayer::Alert) {
        tx.instant();
    } else if moves {
        // Rune does not count the gesture as input, and drops what closes without a cause at once.
        tx.animated();
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Backend;
    use crate::chat::Viewer;
    use crate::fixtures;
    use crate::model::{Command, Discovery, Event};
    use crate::views::chat::lists::Side;
    use crate::views::scenes::SCENES;
    use bkpr_foreground_transport::UsageView;
    use bkpr_protocol::usage::UsageReportRef;
    use rune::BackSwipeEdge;

    fn scene(name: &str) -> AppState {
        let (_, setup) = SCENES
            .iter()
            .find(|(scene, _)| *scene == name)
            .expect("scene");
        let mut state = AppState::new(crate::demo::model(), Backend::Demo);
        setup(&mut state);
        state.act(|_| {});
        state
    }

    fn hold(state: &mut AppState, edge: BackSwipeEdge, progress: f32) {
        let touch_y = 400.0;
        assert!(state.back_gesture(BackGestureEvent::Started { touch_y, edge }));
        drag(state, edge, progress);
    }

    fn drag(state: &mut AppState, edge: BackSwipeEdge, progress: f32) {
        assert!(state.back_gesture(BackGestureEvent::Progressed {
            progress,
            touch_y: 400.0,
            edge,
        }));
    }

    fn commit(state: &mut AppState) -> bool {
        state.back_gesture(BackGestureEvent::Committed)
    }

    fn say(state: &mut AppState, notice: &str) {
        let notice = notice.into();
        state.act(|model| model.decision_notice = Some(notice));
    }

    /// Demo usage of one provider with a tile for each of `tiles`, the accounts it shows, all
    /// labelled alike.
    fn usage(instance: &str, tiles: &[&[&str]]) -> UsageView {
        let mut view = fixtures::usage(crate::chat::now_ms());
        view.instance_id = instance.into();
        let mut source = (*view.sources[0]).clone();
        let account = source.report.accounts[0].clone();
        source.report.accounts.clear();
        view.accounts.clear();
        let provider = &mut view.providers[0];
        let group = provider.summary[0].clone();
        provider.summary.clear();
        provider.multiple_accounts = tiles.len() > 1;
        for ids in tiles {
            let mut group = group.clone();
            group.accounts.clear();
            group.reports.clear();
            for id in *ids {
                let index = source.report.accounts.len();
                let mut account = account.clone();
                account.account.account_id = Some((*id).into());
                source.report.accounts.push(account);
                let report = UsageReportRef(0, index as u8);
                view.accounts.push(report);
                group.accounts.push(index as u16);
                group.reports.push(report);
            }
            group.selected = group.reports[0];
            for window in &mut group.windows {
                window.0 = group.selected;
            }
            provider.summary.push(group);
        }
        view.sources = [std::sync::Arc::new(source)].into();
        view
    }

    fn receive(state: &mut AppState, view: UsageView) {
        state.act(|model| model.receive_usage(view));
    }

    /// The Workspaces page with the details of the second of `tiles` open.
    fn details(tiles: &[&[&str]]) -> AppState {
        let mut state = scene("workspaces");
        receive(&mut state, usage("one", tiles));
        state.act(|model| {
            model.open_usage(Some(1));
        });
        state
    }

    fn open_tile(state: &AppState) -> Option<usize> {
        state.model.visit().expect("session").usage.open
    }

    #[test]
    fn back_carries_and_closes_the_topmost_surface_from_either_edge() {
        for (name, layer) in [
            ("consent", BackLayer::Consent),
            ("verify", BackLayer::Modal),
            ("password", BackLayer::Modal),
            ("usage-details", BackLayer::Usage),
            ("new-workspace", BackLayer::NewWorkspace),
            ("chat-channels", BackLayer::ChatList),
            ("pane", BackLayer::Page),
            ("settings", BackLayer::Page),
        ] {
            for edge in [BackSwipeEdge::Left, BackSwipeEdge::Right] {
                let mut state = scene(name);
                let page = state.model.page;
                hold(&mut state, edge, 0.4);
                assert_eq!(state.travel(layer), Travel::Held(0.4), "{name}");
                assert!(state.back_gesture(BackGestureEvent::Cancelled));
                assert_eq!(state.travel(layer), Travel::Returning(0.4), "{name}");
                assert_eq!(state.back_layer(), Some(layer), "{name} was closed");
                assert!(commit(&mut state));
                if layer == BackLayer::Page {
                    assert_ne!(state.model.page, page, "{name}");
                } else {
                    assert_eq!(state.model.page, page, "{name}");
                    assert_ne!(state.back_layer(), Some(layer), "{name} stayed open");
                }
            }
        }
    }

    #[test]
    fn back_leaves_the_app_only_from_an_empty_home() {
        let mut state = scene("home");
        assert!(state.back_layer().is_none() && !state.gesture.owed());
        assert!(!commit(&mut state));
        say(&mut state, "Unconfirmed.");
        assert!(commit(&mut state));
        assert!(!commit(&mut state));
    }

    #[test]
    fn a_gesture_never_closes_what_replaced_its_target() {
        let mut state = scene("home");
        // The same words again are still another notice.
        say(&mut state, "Unconfirmed.");
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        say(&mut state, "Unconfirmed.");
        assert_eq!(state.travel(BackLayer::Consent), Travel::Rest);
        drag(&mut state, BackSwipeEdge::Left, 0.8);
        assert_eq!(state.travel(BackLayer::Consent), Travel::Rest);
        assert!(commit(&mut state));
        assert!(
            state.model.prompting(),
            "a stale Back closed the new notice"
        );
        assert!(commit(&mut state));
        assert!(!state.model.prompting());
    }

    #[test]
    fn back_held_on_an_old_alert_cannot_cancel_its_replacement() {
        let mut state = scene("home");
        let start = |state: &mut AppState| {
            state.act(|model| {
                crate::notifications::tests::verifying(model);
            });
            state.model.alert_opening().expect("activation")
        };
        let old = start(&mut state);
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        let current = start(&mut state);
        assert_ne!(old, current);
        assert!(commit(&mut state));
        assert_eq!(state.model.alert_opening(), Some(current));
        assert!(commit(&mut state));
        assert!(state.model.alert_opening().is_none());
    }

    #[test]
    fn a_gesture_never_closes_another_image() {
        let mut state = scene("chat");
        let show = |state: &mut AppState, name: &str| {
            let viewer = Viewer {
                key: Key {
                    post: name.into(),
                    attachment: name.into(),
                    full: true,
                },
                title: name.into(),
                fallback: name.into(),
            };
            state.act(|model| model.chat.as_mut().expect("chat").viewer = Some(viewer));
        };
        show(&mut state, "one");
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        assert_eq!(state.travel(BackLayer::Viewer), Travel::Held(0.5));
        show(&mut state, "two");
        assert_eq!(state.travel(BackLayer::Viewer), Travel::Rest);
        assert!(commit(&mut state));
        assert_eq!(state.back_layer(), Some(BackLayer::Viewer));
        assert!(commit(&mut state));
        assert_eq!(state.back_layer(), Some(BackLayer::Page));
    }

    #[test]
    fn a_target_that_returns_does_not_get_its_gesture_back() {
        let mut state = scene("chat-channels");
        hold(&mut state, BackSwipeEdge::Right, 0.5);
        state.show_list(None);
        state.show_list(Some(Side::Channels));
        assert_eq!(state.travel(BackLayer::ChatList), Travel::Rest);
        assert!(commit(&mut state) && state.lists.open().is_some());
        assert!(commit(&mut state) && state.lists.open().is_none());

        // What is left behind a closed target is not a target either.
        state.show_list(Some(Side::Channels));
        hold(&mut state, BackSwipeEdge::Right, 0.5);
        state.show_list(None);
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Chat);
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Workspaces);
    }

    #[test]
    fn a_dialog_over_a_held_page_takes_only_the_next_back() {
        let mut state = scene("pane");
        hold(&mut state, BackSwipeEdge::Left, 0.6);
        say(&mut state, "Unconfirmed.");
        assert!(commit(&mut state));
        assert!(state.model.prompting() && state.model.page == Page::Pane);
        assert!(commit(&mut state));
        assert!(!state.model.prompting() && state.model.page == Page::Pane);
    }

    #[test]
    fn opening_the_same_page_again_ends_the_hold() {
        let mut state = scene("pane");
        state.act(|model| model.pane.as_mut().expect("pane").paused = true);
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        state.act(|model| model.resume_pane());
        assert_eq!(state.travel(BackLayer::Page), Travel::Rest);
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Pane);

        let mut state = scene("chat");
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        let workspace = |state: &AppState| {
            let chat = state.model.chat.as_ref().expect("chat");
            chat.place.workspace_id.clone()
        };
        let id = workspace(&state);
        state.act(|model| model.open_chat(&id));
        assert_eq!(state.travel(BackLayer::Page), Travel::Rest);
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Chat);
        assert_eq!(workspace(&state), id);

        let mut state = details(&[&["a"], &["b"]]);
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        let session = fixtures::sessions()[0].session_id.clone();
        state.act(|model| model.open_session(crate::demo::HOST, &session, None));
        assert_eq!(state.travel(BackLayer::Usage), Travel::Rest);
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Workspaces);
    }

    #[test]
    fn refreshing_the_same_usage_keeps_its_held_back() {
        let mut state = scene("workspaces");
        state.act(|model| {
            assert!(model.open_usage(Some(0)));
            model.set_foreground(false);
        });
        hold(&mut state, BackSwipeEdge::Left, 0.5);

        state.act(|model| model.set_foreground(true));
        assert!(state.model.visit_ready());
        assert_eq!(state.travel(BackLayer::Usage), Travel::Held(0.5));
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Workspaces);
        assert_eq!(state.back_layer(), Some(BackLayer::Page));
    }

    #[test]
    fn refreshing_the_same_session_keeps_back_unless_its_runtime_is_replaced() {
        for (daemon, instance) in [
            (None, None),
            (Some("new daemon"), None),
            (None, Some("new instance")),
        ] {
            let replaced = daemon.is_some() || instance.is_some();
            let mut state = scene("workspaces");
            state.act(|model| model.set_foreground(false));
            hold(&mut state, BackSwipeEdge::Left, 0.5);

            state.act(|model| {
                model.set_foreground(true);
                let mut sessions = fixtures::sessions();
                let mut catalog = fixtures::catalog();
                if let Some(daemon) = daemon {
                    sessions[0].daemon_id = Some(daemon.into());
                    catalog.session.daemon_id = daemon.into();
                }
                if let Some(instance) = instance {
                    catalog.session.session_instance_id = instance.into();
                }
                let connect = model
                    .take_commands()
                    .into_iter()
                    .find_map(|command| match command {
                        Command::Connect { generation, .. } => Some(generation),
                        _ => None,
                    })
                    .expect("reconnect");
                model.apply(Event::Discovery {
                    remote: crate::demo::HOST.into(),
                    generation: connect,
                    status: Discovery::Connected(sessions),
                });
                let catalog_read = model
                    .take_commands()
                    .into_iter()
                    .find_map(|command| match command {
                        Command::OpenSession { generation, .. } => Some(generation),
                        _ => None,
                    })
                    .expect("refresh catalog");
                model.apply(Event::Catalog {
                    generation: catalog_read,
                    result: Ok(catalog),
                });
            });
            assert!(state.model.visit_ready());
            assert_eq!(
                state.travel(BackLayer::Page),
                if replaced {
                    Travel::Rest
                } else {
                    Travel::Held(0.5)
                }
            );
            assert!(commit(&mut state));
            assert_eq!(
                state.model.page,
                if replaced {
                    Page::Workspaces
                } else {
                    Page::Home
                }
            );
        }
    }

    #[test]
    fn a_busy_page_is_not_carried_and_stays_put_once_ready() {
        let mut state = scene("new-workspace");
        let creation = |state: &mut AppState, creation| {
            state.act(|model| model.set_creation(creation));
        };
        creation(&mut state, crate::model::Creation::Creating);
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        assert_eq!(state.travel(BackLayer::NewWorkspace), Travel::Rest);
        creation(&mut state, crate::model::Creation::Idle);
        drag(&mut state, BackSwipeEdge::Left, 0.7);
        assert_eq!(state.travel(BackLayer::NewWorkspace), Travel::Rest);
        assert!(commit(&mut state) && state.model.modal.is_some());
        assert!(commit(&mut state) && state.model.modal.is_none());
    }

    #[test]
    fn a_control_drawn_while_busy_never_acts() {
        let mut state = scene("profile");
        state.model.editor.saving = true;
        let busy = state.closes(BackLayer::Page);
        busy(&mut state);
        assert_eq!(state.model.page, Page::Profile);
        state.model.editor.saving = false;
        busy(&mut state);
        assert_eq!(state.model.page, Page::Profile);
        let ready = state.closes(BackLayer::Page);
        state.model.editor.saving = true;
        ready(&mut state);
        assert_eq!(state.model.page, Page::Profile);
        state.model.editor.saving = false;
        ready(&mut state);
        assert_eq!(state.model.page, Page::Manage);
    }

    /// What a dialog runs on Escape, called late.
    #[test]
    fn a_dialog_never_dismisses_what_replaced_or_covers_it() {
        for (name, layer) in [
            ("consent", BackLayer::Consent),
            ("verify", BackLayer::Modal),
            ("password", BackLayer::Modal),
            ("replace-profile", BackLayer::Modal),
            ("new-workspace", BackLayer::NewWorkspace),
        ] {
            let mut state = scene(name);
            let dismiss = state.closes(layer);
            say(&mut state, "Unconfirmed.");
            let modal = state.model.modal.clone();
            dismiss(&mut state);
            assert!(state.model.prompting(), "{name} refused the new request");
            assert!(state.model.modal == modal, "{name} closed under it");
            assert!(commit(&mut state));
            if layer != BackLayer::Consent {
                // Uncovered again, it is still the dialog the action was made for.
                dismiss(&mut state);
                assert!(state.model.modal.is_none(), "{name} stayed open");
            }
        }
    }

    #[test]
    fn a_profile_being_saved_cannot_be_left() {
        let mut state = scene("profile");
        state.model.editor.saving = true;
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        assert_eq!(state.travel(BackLayer::Page), Travel::Rest);
        assert!(commit(&mut state));
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Profile);
        state.model.editor.saving = false;
        assert!(commit(&mut state));
        assert_eq!(state.model.page, Page::Manage);
    }

    #[test]
    fn a_password_is_forgotten_with_its_own_form_only() {
        let mut state = scene("password");
        state.password.text = "synthetic".into();
        say(&mut state, "Unconfirmed.");
        assert!(commit(&mut state));
        assert_eq!(state.password.text, "synthetic");
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        assert!(commit(&mut state));
        assert!(state.model.modal.is_none() && state.password.text.is_empty());
    }

    #[test]
    fn a_password_never_reaches_another_form() {
        // The same remote asking again is another form too.
        for remote in ["other", crate::demo::HOST] {
            let mut state = scene("password");
            state.password.text = "synthetic".into();
            state.act(|model| model.toggle_install());
            assert_eq!(state.password.text, "synthetic");
            hold(&mut state, BackSwipeEdge::Left, 0.5);
            state.act(|model| {
                model.modal = Some(Modal::Password {
                    remote: remote.into(),
                    install: false,
                    form: Occurrence::fresh(),
                });
            });
            assert!(state.password.text.is_empty(), "{remote}");
            assert_eq!(state.travel(BackLayer::Modal), Travel::Rest);
            assert!(commit(&mut state) && state.model.modal.is_some());
        }
    }

    #[test]
    fn a_replacement_does_not_take_over_a_cancelled_travel() {
        let mut state = scene("home");
        say(&mut state, "Unconfirmed.");
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        assert!(state.back_gesture(BackGestureEvent::Cancelled));
        assert_eq!(state.travel(BackLayer::Consent), Travel::Returning(0.5));
        say(&mut state, "Unconfirmed.");
        assert_eq!(state.travel(BackLayer::Consent), Travel::Rest);
    }

    #[test]
    fn quota_details_are_held_by_account_and_not_by_place_or_label() {
        let mut state = details(&[&["a"], &["b"]]);
        state.act(|model| model.toggle_usage_sources());
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        receive(&mut state, usage("one", &[&["b"], &["a"]]));
        assert_eq!(open_tile(&state), Some(0));
        assert_eq!(state.travel(BackLayer::Usage), Travel::Held(0.5));
        assert!(state.back_gesture(BackGestureEvent::Cancelled));
        assert_eq!(open_tile(&state), Some(0));
        assert!(state.model.visit().expect("session").usage.sources);

        hold(&mut state, BackSwipeEdge::Left, 0.5);
        assert!(commit(&mut state));
        assert_eq!(open_tile(&state), None);
        // The closing card stays with its account, and goes at once without it.
        assert_eq!(state.usage_card.closing_tile(), Some(0));
        receive(&mut state, usage("one", &[&["a"], &["b"]]));
        assert_eq!(state.usage_card.closing_tile(), Some(1));
        receive(&mut state, usage("one", &[&["a"]]));
        assert_eq!(state.usage_card.closing_tile(), None);
    }

    #[test]
    fn details_close_with_their_accounts_and_leave_nothing_to_a_stale_back() {
        let apart: &[&[&str]] = &[&["a"], &["b"]];
        let together: &[&[&str]] = &[&["c"], &["a", "b"]];
        for (case, before, after) in [
            ("replaced", apart, usage("one", &[&["a"], &["c"]])),
            ("duplicated", apart, usage("one", &[&["a"], &["b"], &["b"]])),
            ("merged", apart, usage("one", &[&["a", "b"]])),
            ("split", together, usage("one", &[&["c"], &["a"], &["b"]])),
            ("another service", apart, usage("two", apart)),
        ] {
            let mut state = details(before);
            hold(&mut state, BackSwipeEdge::Right, 0.5);
            receive(&mut state, after);
            assert_eq!(open_tile(&state), None, "{case}");
            assert_eq!(state.usage_card.closing_tile(), None, "{case}");
            assert_eq!(state.travel(BackLayer::Usage), Travel::Rest, "{case}");
            assert!(commit(&mut state));
            assert_eq!(state.model.page, Page::Workspaces, "{case}");
            assert!(commit(&mut state));
            assert_eq!(state.model.page, Page::Home, "{case}");
        }
    }

    #[test]
    fn reduced_motion_closes_without_travel() {
        let mut state = details(&[&["a"], &["b"]]);
        state.gesture.reduced_motion.set(true);
        hold(&mut state, BackSwipeEdge::Left, 0.5);
        assert_eq!(state.travel(BackLayer::Usage), Travel::Rest);
        assert!(commit(&mut state));
        assert_eq!(open_tile(&state), None);
    }
}
