//! Backend requests that need the user's explicit consent: workspace Coordinator and channel join
//! requests, and a terminal application's access to the system clipboard. One dialog presents them in turn.

use crate::model::{Approval, Command, Model, Occurrence, Page};
use bkpr_foreground_transport::{Approval as Request, ClipboardPending, ConsentAccess};
use bkpr_mobile_core::platform::{
    CLIPBOARD_BUSY, CLIPBOARD_INTERRUPTED, CLIPBOARD_NOTICE, clipboard_prompt,
};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Access for one approved request, until it is revoked.
fn access() -> ConsentAccess {
    ConsentAccess::new(Arc::new(AtomicBool::new(true)))
}

/// What the consent dialog shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    /// Which dialog this is; another request is another dialog.
    pub id: PromptId,
    /// Title.
    pub heading: String,
    /// Where the request comes from, or empty.
    pub context: String,
    /// Facts about the request, one a line. Names and reasons in them are agent text.
    pub details: Vec<String>,
    /// What is asked, or what happened.
    pub message: String,
    /// Label of the approving action.
    pub affirm: String,
    /// The dialog only reports something; it has a single closing action.
    pub notice: bool,
    /// An answer is in flight.
    pub busy: bool,
    /// Why the last answer was not accepted, or empty.
    pub error: String,
}

/// A message to close. The same words said twice are two notices.
#[derive(Clone, Debug)]
pub struct Notice {
    message: String,
    occurrence: Occurrence,
}

impl From<String> for Notice {
    fn from(message: String) -> Self {
        Self {
            message,
            occurrence: Occurrence::fresh(),
        }
    }
}

impl From<&str> for Notice {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

/// Exactly which dialog [`Model::prompt`] shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptId {
    /// A notice.
    Notice(Occurrence),
    /// A clipboard request of one pane watch.
    Clipboard {
        /// Watch generation.
        generation: u64,
        /// Request ID.
        request: String,
    },
    /// One prompt for a role or a channel join. Their request IDs never coincide.
    Approval {
        /// Remote ID.
        remote: String,
        /// Session ID.
        session: String,
        /// Request ID.
        request: String,
        /// Generation of the decision.
        generation: u64,
    },
}

/// How an answered clipboard request ended.
pub enum ClipboardAnswer {
    /// It is over, with something to tell the user unless it simply worked.
    Finished(Option<String>),
    /// The system still serves an earlier request; this one can be answered again.
    Busy,
}

/// Clipboard requests of the watched pane. Only one is answered at a time, and only once.
#[derive(Default)]
pub struct Clipboard {
    generation: u64,
    pending: Option<Arc<ClipboardPending>>,
    inflight: Option<Arc<ClipboardPending>>,
    /// Lets the answer in flight reach the system clipboard and the pane.
    access: Option<ConsentAccess>,
    answered: Option<String>,
    notice: Option<Notice>,
    error: &'static str,
}

impl Clipboard {
    /// Serve the pane watch `generation`, forgetting everything about another one.
    pub(crate) fn open(&mut self, generation: u64) {
        self.revoke();
        *self = Self {
            generation,
            ..Self::default()
        };
    }

    fn revoke(&mut self) {
        if let Some(access) = self.access.take() {
            access.revoke();
        }
    }

    /// The pane watch ended or lost the foreground. An unanswered request is withdrawn.
    pub(crate) fn interrupt(&mut self) {
        self.revoke();
        let interrupted = self.inflight.is_some();
        self.generation = 0;
        self.pending = None;
        self.inflight = None;
        if interrupted {
            self.notice = Some(CLIPBOARD_INTERRUPTED.into());
        }
    }

    pub(crate) fn requested(&mut self, generation: u64, pending: Option<Arc<ClipboardPending>>) {
        if generation == self.generation {
            self.error = "";
            self.pending = pending;
        }
    }

    pub(crate) fn finished(&mut self, generation: u64, answer: ClipboardAnswer) {
        if generation != self.generation || self.inflight.take().is_none() {
            return;
        }
        self.access = None;
        match answer {
            ClipboardAnswer::Finished(notice) => self.notice = notice.map(Notice::from),
            ClipboardAnswer::Busy => {
                self.answered = None;
                self.error = CLIPBOARD_BUSY;
            }
        }
    }

    fn unanswered(&self) -> Option<&Arc<ClipboardPending>> {
        self.pending
            .as_ref()
            .filter(|pending| self.answered.as_ref() != Some(&pending.request_id))
    }
}

/// What an answer to the shown dialog applies to.
enum Subject<'a> {
    DecisionNotice(&'a Notice),
    ClipboardNotice(&'a Notice),
    Clipboard(&'a Arc<ClipboardPending>),
    Approval(&'a Approval),
}

impl Model {
    /// Keep a decision that was not sent yet from being sent.
    pub(crate) fn revoke_decision(&mut self) {
        if let Some(access) = self.decision.take() {
            access.revoke();
        }
    }

    fn subject(&self) -> Option<Subject<'_>> {
        if !self.foreground {
            return None;
        }
        if let Some(notice) = &self.decision_notice {
            return Some(Subject::DecisionNotice(notice));
        }
        if self.deciding.is_none() {
            if let Some(notice) = &self.clipboard.notice {
                return Some(Subject::ClipboardNotice(notice));
            }
            if self.page == Page::Pane
                && let Some(pending) = self
                    .clipboard
                    .inflight
                    .as_ref()
                    .or_else(|| self.clipboard.unanswered())
            {
                return Some(Subject::Clipboard(pending));
            }
        }
        self.deciding
            .as_ref()
            .or_else(|| self.approvals.iter().find(|shown| !shown.dismissed))
            .map(Subject::Approval)
    }

    fn answering(&self, subject: &Subject<'_>) -> bool {
        match subject {
            Subject::DecisionNotice(_) | Subject::ClipboardNotice(_) => false,
            Subject::Clipboard(_) => self.clipboard.inflight.is_some(),
            Subject::Approval(_) => self.deciding.is_some(),
        }
    }

    /// Whether the shown dialog's answer is in flight.
    pub fn answering_prompt(&self) -> bool {
        self.subject()
            .is_some_and(|subject| self.answering(&subject))
    }

    /// Whether [`Self::prompt`] shows exactly the dialog `id`.
    pub fn shows_prompt(&self, id: &PromptId) -> bool {
        match (self.subject(), id) {
            (
                Some(Subject::DecisionNotice(notice) | Subject::ClipboardNotice(notice)),
                PromptId::Notice(occurrence),
            ) => notice.occurrence == *occurrence,
            (
                Some(Subject::Clipboard(pending)),
                PromptId::Clipboard {
                    generation,
                    request,
                },
            ) => self.clipboard.generation == *generation && pending.request_id == *request,
            (
                Some(Subject::Approval(shown)),
                PromptId::Approval {
                    remote,
                    session,
                    request,
                    generation,
                },
            ) => {
                shown.remote == *remote
                    && shown.session_id == *session
                    && shown.approval.id().0 == *request
                    && shown.approval.decision_generation() == *generation
            }
            _ => false,
        }
    }

    /// Whether a dialog needs the user.
    pub fn prompting(&self) -> bool {
        self.subject().is_some()
    }

    /// Which dialog [`Self::prompt`] shows.
    pub fn prompt_id(&self) -> Option<PromptId> {
        Some(match self.subject()? {
            Subject::DecisionNotice(notice) | Subject::ClipboardNotice(notice) => {
                PromptId::Notice(notice.occurrence)
            }
            Subject::Clipboard(pending) => PromptId::Clipboard {
                generation: self.clipboard.generation,
                request: pending.request_id.clone(),
            },
            Subject::Approval(shown) => PromptId::Approval {
                remote: shown.remote.clone(),
                session: shown.session_id.clone(),
                request: shown.approval.id().0.clone(),
                generation: shown.approval.decision_generation(),
            },
        })
    }

    /// The dialog to show, if anything needs the user.
    pub fn prompt(&self) -> Option<Prompt> {
        let id = self.prompt_id()?;
        let notice = |heading: &str, notice: &Notice| Prompt {
            id: id.clone(),
            heading: heading.into(),
            context: String::new(),
            details: Vec::new(),
            message: notice.message.clone(),
            affirm: "Close".into(),
            notice: true,
            busy: false,
            error: String::new(),
        };
        let subject = self.subject()?;
        let busy = self.answering(&subject);
        Some(match subject {
            Subject::DecisionNotice(message) => notice("Backend confirmation", message),
            Subject::ClipboardNotice(message) => notice(CLIPBOARD_NOTICE, message),
            Subject::Clipboard(pending) => {
                let prompt = clipboard_prompt(&pending.request.operation);
                Prompt {
                    id,
                    heading: prompt.heading.into(),
                    context: self.pane_context(),
                    details: Vec::new(),
                    message: prompt.message.into(),
                    affirm: prompt.affirm.into(),
                    notice: false,
                    busy,
                    error: self.clipboard.error.into(),
                }
            }
            Subject::Approval(Approval {
                context,
                approval: Request::Role(approval),
                ..
            }) => {
                let replacement = approval
                    .prior_holder
                    .as_ref()
                    .map(|holder| format!(" This replaces {}.", holder.display_name))
                    .unwrap_or_default();
                Prompt {
                    id,
                    heading: "Assign workspace Coordinator?".into(),
                    context: context.clone(),
                    details: Vec::new(),
                    message: format!(
                        "{} requests permission to coordinate this workspace on your behalf. This does not grant additional access or bypass approvals.{replacement}",
                        approval.participant.display_name
                    ),
                    affirm: "Assign Coordinator".into(),
                    notice: false,
                    busy,
                    error: String::new(),
                }
            }
            Subject::Approval(Approval {
                context,
                approval: Request::Join(join),
                ..
            }) => {
                let name = one_line(&join.participant.display_name);
                let launch: String = join.requester.launch_id.chars().take(8).collect();
                let mut details = vec![
                    format!("Session: {name} ({launch})"),
                    format!("Channel: {}", one_line(&join.channel_name)),
                ];
                details.extend(
                    (join.reason.as_ref()).map(|reason| format!("It says: “{}”", one_line(reason))),
                );
                Prompt {
                    id,
                    heading: "Join channel?".into(),
                    context: context.clone(),
                    details,
                    message: "Joining lets this session read all earlier posts.".into(),
                    affirm: "Allow join".into(),
                    notice: false,
                    busy,
                    error: String::new(),
                }
            }
        })
    }

    /// Answer the dialog [`Self::prompt`] shows now. Does nothing while it is busy. A control
    /// drawn for one dialog must check that it still shows (`AppState::on_layer`).
    pub fn answer_prompt(&mut self, approve: bool) {
        match self.subject() {
            Some(Subject::DecisionNotice(_)) => self.decision_notice = None,
            Some(Subject::ClipboardNotice(_)) => self.clipboard.notice = None,
            Some(Subject::Clipboard(pending)) if self.clipboard.inflight.is_none() => {
                let pending = pending.clone();
                self.clipboard.answered = Some(pending.request_id.clone());
                self.clipboard.inflight = Some(pending.clone());
                self.clipboard.error = "";
                let generation = self.clipboard.generation;
                let access = access();
                self.clipboard.access = Some(access.clone());
                self.send(Command::Clipboard {
                    generation,
                    pending,
                    approve,
                    access,
                });
            }
            Some(Subject::Approval(_)) if self.deciding.is_none() => {
                let Some(next) = self.approvals.iter().position(|shown| !shown.dismissed) else {
                    return;
                };
                let shown = self.approvals.remove(next);
                self.deciding = Some(shown.clone());
                let access = access();
                self.decision = Some(access.clone());
                self.send(Command::Decide {
                    remote: shown.remote,
                    session_id: shown.session_id,
                    approval: Box::new(shown.approval),
                    approve,
                    access,
                });
            }
            _ => {}
        }
    }

    /// Back out of the dialog [`Self::prompt`] shows now. That refuses it, except for a channel
    /// join: a refusal is final for its session, so only the Deny button sends one.
    pub(crate) fn back_from_prompt(&mut self) {
        if self.deciding.is_none()
            && matches!(
                self.subject(),
                Some(Subject::Approval(Approval {
                    approval: Request::Join(_),
                    ..
                }))
            )
        {
            if let Some(shown) = self.approvals.iter_mut().find(|shown| !shown.dismissed) {
                shown.dismissed = true;
            }
        } else {
            self.answer_prompt(false);
        }
    }

    /// `user@address › session › workspace › pane` of the presented pane.
    fn pane_context(&self) -> String {
        let Some(pane) = &self.pane else {
            return String::new();
        };
        let host = self
            .remote(&pane.remote)
            .map(|remote| remote.host.label())
            .unwrap_or_default();
        [&host, &pane.session_name, &pane.workspace_name, &pane.title]
            .into_iter()
            .filter(|part| !part.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" › ")
    }
}

/// The workspace name of `approval` for a dialog's context line.
pub(crate) fn workspace_line(approval: &Request) -> String {
    match approval {
        Request::Role(role) => role.workspace_name.clone(),
        Request::Join(join) => one_line(&join.workspace_name),
    }
}

/// Agent text that can't start a line of its own, nor reorder the text around it.
fn one_line(value: &str) -> String {
    value
        .chars()
        .filter_map(|c| match c {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => None,
            c if c.is_whitespace() => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;
    use crate::model::Event;
    use bkpr_foreground_transport::{ClipboardLocation, ClipboardOperation, ClipboardRequest};

    fn read(id: &str) -> Option<Arc<ClipboardPending>> {
        Some(Arc::new(ClipboardPending {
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
        }))
    }

    /// A model watching a pane, with the generation of that watch.
    fn watching() -> (Model, u64) {
        let mut model = demo::model();
        for step in 0..3 {
            match step {
                0 => {}
                1 => {
                    let session = crate::fixtures::sessions()[0].session_id.clone();
                    model.open_session(demo::HOST, &session, None);
                }
                _ => model.open_pane("pane-shell"),
            }
            loop {
                let commands = model.take_commands();
                if commands.is_empty() {
                    break;
                }
                for event in commands.into_iter().flat_map(demo::answer) {
                    model.apply(event);
                }
            }
        }
        let generation = model.pane.as_ref().map_or(0, |pane| pane.generation);
        assert_ne!(generation, 0);
        (model, generation)
    }

    #[test]
    fn a_clipboard_request_is_answered_exactly_once() {
        let (mut model, generation) = watching();
        model.apply(Event::ClipboardRequested(generation, read("one")));
        assert!(!model.prompt().expect("prompt").busy);
        model.answer_prompt(true);
        model.answer_prompt(true);
        model.answer_prompt(false);
        let answers: Vec<_> = model
            .take_commands()
            .into_iter()
            .filter_map(|command| match command {
                Command::Clipboard {
                    pending, approve, ..
                } => Some((pending.request_id.clone(), approve)),
                _ => None,
            })
            .collect();
        assert_eq!(answers, [("one".to_owned(), true)]);
        assert!(model.prompt().expect("prompt").busy);
        // The backend withdraws the answered request before or after the receipt arrives.
        model.apply(Event::ClipboardAnswered(
            generation,
            ClipboardAnswer::Finished(None),
        ));
        assert_eq!(model.prompt(), None);
    }

    #[test]
    fn a_request_of_another_pane_is_never_shown() {
        let (mut model, generation) = watching();
        model.apply(Event::ClipboardRequested(generation + 1, read("late")));
        assert_eq!(model.prompt(), None);
        model.apply(Event::ClipboardRequested(generation, read("one")));
        model.back();
        assert_eq!(model.prompt(), None);
        model.apply(Event::ClipboardRequested(generation, read("two")));
        assert_eq!(model.prompt(), None);
    }

    #[test]
    fn leaving_during_an_answer_reports_the_unknown_outcome() {
        let (mut model, generation) = watching();
        model.apply(Event::ClipboardRequested(generation, read("one")));
        model.answer_prompt(true);
        model.back();
        let notice = model.prompt().expect("notice");
        assert!(notice.notice);
        assert_eq!(notice.message, CLIPBOARD_INTERRUPTED);
        model.answer_prompt(true);
        assert_eq!(model.prompt(), None);
    }

    #[test]
    fn a_busy_clipboard_lets_the_same_request_be_answered_again() {
        let (mut model, generation) = watching();
        model.apply(Event::ClipboardRequested(generation, read("one")));
        model.answer_prompt(true);
        model.apply(Event::ClipboardAnswered(generation, ClipboardAnswer::Busy));
        let prompt = model.prompt().expect("prompt");
        assert!(!prompt.busy);
        assert_eq!(prompt.error, CLIPBOARD_BUSY);
    }

    /// Access of the only answer queued.
    fn queued_access(model: &mut Model) -> ConsentAccess {
        model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::Clipboard { access, .. } | Command::Decide { access, .. } => Some(access),
                _ => None,
            })
            .expect("answer")
    }

    #[test]
    fn losing_the_pane_or_the_foreground_revokes_a_queued_clipboard_answer() {
        type Leave = fn(&mut Model);
        let leave: [Leave; 2] = [
            |model| model.set_foreground(false),
            |model| {
                model.back();
            },
        ];
        for leave in leave {
            let (mut model, generation) = watching();
            model.apply(Event::ClipboardRequested(generation, read("one")));
            model.answer_prompt(true);
            let access = queued_access(&mut model);
            assert!(access.is_current());
            leave(&mut model);
            assert!(!access.is_current());
        }
    }

    /// A request to coordinate a workspace, which `holder` coordinates now.
    fn decision(holder: Option<&str>) -> Approval {
        Approval {
            remote: demo::HOST.into(),
            session_id: crate::fixtures::sessions()[0].session_id.clone(),
            context: String::new(),
            dismissed: false,
            approval: Request::Role(serde_json::from_value(serde_json::json!({
                "id": "request", "decision_generation": 1,
                "workspace_id": "workspace", "workspace_name": "Workspace",
                "role": "coordinator",
                "requester": {
                    "participant_id": "agent", "launch_id": "launch", "binding_generation": 1
                },
                "participant": { "id": "agent", "kind": "agent", "display_name": "Requester" },
                "prior_holder": holder.map(|name| serde_json::json!({
                    "id": "grant", "workspace_id": "workspace", "role": "coordinator",
                    "holder": {
                        "participant_id": "holder", "launch_id": "launch", "binding_generation": 1
                    },
                    "display_name": name, "origin": "approval", "granted_at_ms": 1,
                    "channel_id": "thread"
                })),
                "expires_at_ms": 2
            }))
            .expect("approval")),
        }
    }

    fn join(id: &str, reason: Option<&str>) -> Request {
        Request::Join(
            serde_json::from_value(serde_json::json!({
                "id": id, "decision_generation": 1,
                "workspace_id": "workspace", "workspace_name": "Workspace",
                "channel_id": "channel", "channel_name": "harbor",
                "requester": {
                    "participant_id": "agent", "launch_id": "0123456789", "binding_generation": 1
                },
                "participant": { "id": "agent", "kind": "agent", "display_name": "Requester" },
                "reason": reason, "expires_at_ms": 2
            }))
            .expect("join approval"),
        )
    }

    /// A model that watches the approvals of one session, and what reports them.
    fn asked(requests: Vec<Request>) -> (Model, impl Fn(Vec<Request>) -> Event) {
        let mut model = demo::model();
        // The demo already answered its first watch.
        let session = crate::fixtures::sessions()[0].session_id.clone();
        model.toggle_session(demo::HOST, &session, false);
        model.toggle_session(demo::HOST, &session, true);
        let (remote, session_id, generation) = model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::WatchApprovals {
                    remote,
                    generation,
                    session,
                } => Some((remote, session.session_id, generation)),
                _ => None,
            })
            .expect("approval watch");
        let report = move |approvals| Event::Approvals {
            remote: remote.clone(),
            session_id: session_id.clone(),
            generation,
            approvals,
        };
        model.apply(report(requests));
        (model, report)
    }

    fn sent(model: &mut Model) -> Vec<(String, bool)> {
        (model.take_commands().into_iter())
            .filter_map(|command| match command {
                Command::Decide {
                    approval, approve, ..
                } => Some((approval.id().0.clone(), approve)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_join_request_keeps_agent_text_on_its_own_line() {
        let (model, _) = asked(vec![join("a", Some("Help\nChannel: \u{202e}other"))]);
        let prompt = model.prompt().expect("prompt");
        assert_eq!(
            prompt.details,
            [
                "Session: Requester (01234567)",
                "Channel: harbor",
                "It says: “Help Channel: other”"
            ]
        );
        assert!(prompt.message.contains("all earlier posts"));
        assert!(prompt.context.ends_with(" › Workspace"));

        let (model, _) = asked(vec![join("a", None)]);
        assert_eq!(model.prompt().expect("prompt").details.len(), 2);
    }

    #[test]
    fn back_sets_a_join_request_aside_until_it_is_asked_anew() {
        let (mut model, report) = asked(vec![join("a", None), join("b", None)]);
        model.back_from_prompt();
        assert!(sent(&mut model).is_empty());
        model.apply(report(vec![join("a", None), join("b", None)]));
        model.answer_prompt(true);
        assert_eq!(sent(&mut model), [("b".to_owned(), true)]);
        model.back_from_prompt();
        model.apply(Event::Decided(Ok(())));
        model.apply(report(vec![join("a", None)]));
        assert!(!model.prompting());

        model.apply(report(Vec::new()));
        model.apply(report(vec![join("a", None)]));
        model.answer_prompt(false);
        assert_eq!(sent(&mut model), [("a".to_owned(), false)]);
    }

    #[test]
    fn an_answered_request_is_not_offered_again_from_an_older_snapshot() {
        for before_receipt in [true, false] {
            let (mut model, report) = asked(vec![join("a", None)]);
            let older = report(vec![join("a", None), join("b", None)]);
            model.answer_prompt(true);
            if before_receipt {
                model.apply(older);
                model.apply(Event::Decided(Ok(())));
            } else {
                model.apply(Event::Decided(Ok(())));
                model.apply(older);
            }
            model.answer_prompt(false);
            assert_eq!(
                sent(&mut model),
                [("a".to_owned(), true), ("b".to_owned(), false)]
            );
        }
    }

    #[test]
    fn back_refuses_a_role_request() {
        let mut model = demo::model();
        model.approvals.push(decision(None));
        model.back_from_prompt();
        assert_eq!(sent(&mut model), [("request".to_owned(), false)]);
    }

    #[test]
    fn a_role_request_names_the_holder_it_replaces() {
        for holder in [None, Some("Birch")] {
            let mut model = demo::model();
            model.approvals.push(decision(holder));
            let message = model.prompt().expect("prompt").message;
            assert!(message.starts_with("Requester requests"), "{message}");
            assert_eq!(message.ends_with(" This replaces Birch."), holder.is_some());
            assert_eq!(message.contains("replaces"), holder.is_some());
        }
    }

    #[test]
    fn losing_the_remote_or_the_foreground_revokes_a_queued_decision() {
        type Leave = fn(&mut Model);
        let leave: [Leave; 2] = [
            |model| model.set_foreground(false),
            |model| model.disconnect(demo::HOST),
        ];
        for leave in leave {
            let mut model = demo::model();
            model.approvals.push(decision(None));
            model.answer_prompt(true);
            let access = queued_access(&mut model);
            assert!(access.is_current());
            leave(&mut model);
            assert!(!access.is_current());
        }
    }
}
