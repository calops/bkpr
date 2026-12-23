use super::{App, Background, jobs};
use crate::transport::{self, Endpoint};
use anyhow::{Result, anyhow};
use bkpr_protocol::roles::{
    APPROVAL_TIMEOUT_MS, JoinApproval, RoleApproval, RoleRequest, RoleRequestId, RoleResponse,
    WorkspaceRole,
};
use bkpr_protocol::{MouseAction, MouseButton, Operation, Payload, Size};
use bkpr_tui_framework::button::{Choice, ChoiceLabels, ChoiceRow, State as ButtonState};
use bkpr_tui_framework::window::{clean, wrap_cells};
use bkpr_tui_framework::{Rect, Role, Theme, UiSurface, safe_text, scrollbar_thumb};
use std::time::{Duration, Instant};

pub(super) const ACTIVITY: &str = "roles:activity";
pub(super) const SNAPSHOT: &str = "roles:snapshot";
pub(super) const DECISION: &str = "roles:decision";

const LABELS: ChoiceLabels = ChoiceLabels {
    cancel: "No",
    affirm: "Yes",
};

const OBSERVATION_BACKOFF: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(350),
    Duration::from_secs(1),
];

/// A request waiting for this user's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Prompt {
    Role(RoleApproval),
    Join(JoinApproval),
}

impl Prompt {
    fn id(&self) -> &RoleRequestId {
        match self {
            Self::Role(approval) => &approval.id,
            Self::Join(approval) => &approval.id,
        }
    }

    fn decision_generation(&self) -> u64 {
        match self {
            Self::Role(approval) => approval.decision_generation,
            Self::Join(approval) => approval.decision_generation,
        }
    }

    fn expires_at_ms(&self) -> u64 {
        match self {
            Self::Role(approval) => approval.expires_at_ms,
            Self::Join(approval) => approval.expires_at_ms,
        }
    }
}

#[derive(Default)]
struct Retry {
    failures: usize,
    deadline: Option<Instant>,
}

impl Retry {
    fn fail(&mut self, now: Instant) -> bool {
        self.deadline = OBSERVATION_BACKOFF
            .get(self.failures)
            .map(|delay| now + *delay);
        self.failures += 1;
        self.deadline.is_none()
    }

    fn ready(&self, now: Instant) -> bool {
        self.deadline.is_none_or(|deadline| deadline <= now)
    }
}

fn roles_unsupported(error: &anyhow::Error) -> bool {
    // This capability is required per request, not part of the handshake's baseline.
    // Native admission returns its exact rejection text before dispatch; a lost
    // receipt, a busy endpoint, or a different protocol rejection is not evidence.
    let expected = format!(
        "unsupported required native capabilities {:#x}",
        bkpr_protocol::wire::CAP_WORKSPACE_ROLES
    );
    error.root_cause().to_string() == expected
}

pub(super) fn request(endpoint: &Endpoint, request: RoleRequest) -> Result<RoleResponse> {
    let mutation = matches!(
        request,
        RoleRequest::Decide { .. } | RoleRequest::DecideJoin { .. } | RoleRequest::Set { .. }
    );
    match endpoint.checked_payload(Operation::Roles { request })? {
        Payload::Roles(response) => Ok(response),
        _ => {
            let error = anyhow!("session returned a non-role response");
            Err(if mutation {
                transport::mark_outcome_unknown(error)
            } else {
                error
            })
        }
    }
}

pub(super) fn label(role: WorkspaceRole) -> &'static str {
    match role {
        WorkspaceRole::Coordinator => "Coordinator",
    }
}

#[derive(Default)]
pub(super) struct State {
    supported: Option<bool>,
    eligible: Option<bool>,
    reported: Option<bool>,
    sending_activity: Option<bool>,
    activity_pending: bool,
    activity_retry: Retry,
    snapshot_pending: bool,
    snapshot_retry: Retry,
    revision: u64,
    approvals: Vec<Prompt>,
    prompt_epoch: u64,
    snapshot_epoch: Option<u64>,
    surface_open: bool,
    presented: bool,
    pub(super) choices: ChoiceRow,
    scroll: usize,
    painted_scroll: usize,
    painted_geometry: Option<(u16, u16)>,
    scroll_max: usize,
    scroll_page: usize,
    dismissed: Vec<(RoleRequestId, u64, Instant)>,
    deciding: Option<(Prompt, bool)>,
    spent: Vec<(RoleRequestId, Instant)>,
}

impl State {
    pub(super) fn supported(&self) -> bool {
        self.supported == Some(true)
    }

    pub(super) fn eligible(&self) -> bool {
        self.eligible == Some(true)
    }

    fn observe(&mut self, eligible: bool) {
        if self.supported == Some(false) {
            return;
        }
        let changed = self.eligible != Some(eligible);
        if changed {
            self.prompt_epoch = self.prompt_epoch.wrapping_add(1);
            self.activity_retry = Retry::default();
            self.snapshot_retry = Retry::default();
            self.snapshot_pending |= eligible;
            self.eligible = Some(eligible);
            self.activity_pending = true;
        }
        if !eligible {
            self.clear_prompt();
        }
    }

    pub(super) fn next_activity(&mut self) -> Option<RoleRequest> {
        if !self.activity_pending
            || self.sending_activity.is_some()
            || !self.activity_retry.ready(Instant::now())
        {
            return None;
        }
        let eligible = self.eligible();
        self.activity_pending = false;
        self.sending_activity = Some(eligible);
        Some(RoleRequest::Activity { eligible })
    }

    pub(super) fn complete_activity(&mut self, supported: bool) {
        self.supported = Some(supported);
        if supported {
            self.activity_retry = Retry::default();
            if self.sending_activity == Some(true) && self.reported != Some(true) {
                self.snapshot_pending = true;
            }
            self.reported = self.sending_activity.take();
        } else {
            self.sending_activity = None;
            self.activity_pending = false;
            self.snapshot_pending = false;
            self.clear_prompt();
        }
    }

    fn activity_failed(&mut self) -> bool {
        let sent = self.sending_activity.take();
        self.reported = None;
        self.prompt_epoch = self.prompt_epoch.wrapping_add(1);
        self.clear_prompt();
        if sent != self.eligible {
            // A newer focus event supersedes this failed registration.
            return false;
        }
        let exhausted = self.activity_retry.fail(Instant::now());
        self.activity_pending = !exhausted;
        exhausted
    }

    fn snapshot_failed(&mut self) -> bool {
        let stamp = self.snapshot_epoch.take();
        if stamp != Some(self.prompt_epoch) || self.snapshot_pending {
            // A new eligibility/revision event already requested a fresh read.
            return false;
        }
        let exhausted = self.snapshot_retry.fail(Instant::now());
        self.snapshot_pending = !exhausted;
        exhausted
    }

    fn clear_prompt(&mut self) {
        self.approvals.clear();
        self.reset_view();
    }

    fn reset_view(&mut self) {
        self.choices = ChoiceRow::default();
        self.scroll = 0;
        self.painted_scroll = 0;
        self.painted_geometry = None;
        self.scroll_max = 0;
        self.scroll_page = 0;
        self.mark_presented(false);
    }

    pub(super) fn invalidate(&mut self, revision: u64) {
        if revision > self.revision {
            self.revision = revision;
            self.clear_prompt();
            self.snapshot_pending = true;
            self.snapshot_retry = Retry::default();
            if self.reported.is_none() && self.sending_activity.is_none() && self.eligible() {
                self.activity_pending = true;
                self.activity_retry = Retry::default();
            }
        }
    }

    fn can_snapshot(&self) -> bool {
        self.snapshot_pending
            && self.snapshot_epoch.is_none()
            && self.supported()
            && self.reported == Some(true)
            && self.sending_activity != Some(false)
            && self.eligible()
    }

    fn retry_deadline(&self) -> Option<Instant> {
        [
            (self.activity_pending && self.sending_activity.is_none())
                .then_some(self.activity_retry.deadline)
                .flatten(),
            self.can_snapshot()
                .then_some(self.snapshot_retry.deadline)
                .flatten(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn next_snapshot(&mut self) -> Option<RoleRequest> {
        if self.can_snapshot() && self.snapshot_retry.ready(Instant::now()) {
            self.snapshot_epoch = Some(self.prompt_epoch);
            self.snapshot_pending = false;
            Some(RoleRequest::Snapshot {})
        } else {
            None
        }
    }

    pub(super) fn apply_snapshot(&mut self, revision: u64, mut approvals: Vec<Prompt>) {
        let stamp = self.snapshot_epoch.take();
        if revision < self.revision
            || stamp != Some(self.prompt_epoch)
            || !self.eligible()
            || self.reported != Some(true)
        {
            return;
        }
        self.revision = revision;
        let now = Instant::now();
        self.spent.retain(|(_, until)| *until > now);
        self.dismissed.retain(|(_, _, until)| *until > now);
        approvals.retain(|approval| {
            !self.spent.iter().any(|(id, _)| id == approval.id())
                && !self.dismissed.iter().any(|(id, generation, _)| {
                    id == approval.id() && *generation == approval.decision_generation()
                })
        });
        approvals.sort_unstable_by(|a, b| {
            a.expires_at_ms()
                .cmp(&b.expires_at_ms())
                .then_with(|| a.id().0.cmp(&b.id().0))
        });
        if self.approvals.first() != approvals.first() {
            self.reset_view();
        }
        self.approvals = approvals;
        self.snapshot_pending = false;
        self.snapshot_retry = Retry::default();
    }

    pub(super) fn prompt(&self) -> Option<&Prompt> {
        if self.eligible() && self.deciding.is_none() {
            self.approvals.first()
        } else {
            None
        }
    }

    pub(super) fn prompt_choices(&mut self) -> (&Prompt, &mut ChoiceRow) {
        (&self.approvals[0], &mut self.choices)
    }

    pub(super) fn mark_presented(&mut self, present: bool) {
        self.presented = present;
        if !present {
            self.choices.cancel_press();
        }
    }

    pub(super) fn view(&self) -> View {
        View {
            scroll: self.scroll,
            geometry: self.painted_geometry,
        }
    }

    pub(super) fn present(&mut self, presentation: Presentation) {
        if self.painted_geometry != presentation.geometry {
            self.choices.cancel_press();
        }
        self.painted_geometry = presentation.geometry;
        self.painted_scroll = presentation.scroll;
        self.scroll_max = presentation.scroll_max;
        self.scroll_page = presentation.scroll_page;
        self.scroll = presentation.scroll;
        self.mark_presented(presentation.actionable);
    }

    pub(super) fn scroll(&mut self, delta: isize, page: bool) {
        let steps = if page {
            delta.saturating_mul(self.scroll_page as isize)
        } else {
            delta
        };
        let next = self.scroll.saturating_add_signed(steps).min(
            self.scroll_max
                .min(self.painted_scroll.saturating_add(self.scroll_page)),
        );
        if self.scroll != next {
            self.scroll = next;
            self.mark_presented(false);
        }
    }

    pub(super) fn dismiss(&mut self) {
        if let Some(prompt) = self.prompt() {
            self.dismissed.push((
                prompt.id().clone(),
                prompt.decision_generation(),
                Instant::now() + Duration::from_millis(APPROVAL_TIMEOUT_MS),
            ));
            self.approvals.remove(0);
            self.reset_view();
        }
    }
    pub(super) fn choices_actionable(&self) -> bool {
        self.presented && self.prompt().is_some()
    }

    pub(super) fn pointer(
        &mut self,
        point: Option<(u16, u16)>,
        button: MouseButton,
        action: MouseAction,
    ) -> Option<bool> {
        let enabled = self.choices_actionable();
        self.choices
            .pointer(point, button, action, [enabled; 2])
            .map(|choice| choice == Choice::Affirm)
    }

    pub(super) fn decision(&self, approve: bool) -> Option<RoleRequest> {
        let prompt = self.prompt().filter(|_| self.presented)?;
        Some(match prompt {
            Prompt::Role(approval) => RoleRequest::Decide {
                request_id: approval.id.clone(),
                decision_generation: approval.decision_generation,
                requester: approval.requester.clone(),
                expected_holder: approval
                    .prior_holder
                    .as_ref()
                    .map(|holder| holder.id.clone()),
                approve,
            },
            Prompt::Join(approval) => RoleRequest::DecideJoin {
                request_id: approval.id.clone(),
                decision_generation: approval.decision_generation,
                requester: approval.requester.clone(),
                channel_id: approval.channel_id.clone(),
                approve,
            },
        })
    }

    pub(super) fn decision_started(&mut self, approve: bool) {
        self.deciding = self
            .approvals
            .first()
            .cloned()
            .map(|prompt| (prompt, approve));
        self.presented = false;
    }

    /// End the outstanding decision and return the prompt it answered and that answer.
    pub(super) fn complete_decision(&mut self, unknown: bool) -> Option<(Prompt, bool)> {
        let decided = self.deciding.take();
        if let Some((prompt, _)) = &decided
            && unknown
        {
            // A fresh assignment may omit this still-pending ID during owner transfer.
            self.spent.push((
                prompt.id().clone(),
                Instant::now() + Duration::from_millis(APPROVAL_TIMEOUT_MS),
            ));
        }
        self.prompt_epoch = self.prompt_epoch.wrapping_add(1);
        self.clear_prompt();
        self.snapshot_pending = true;
        self.snapshot_retry = Retry::default();
        decided
    }
}

impl App {
    pub(super) fn role_activity(&mut self, physical_focus: Option<bool>, interaction: bool) {
        let eligible = !self.options.read_only
            && !self.backgrounded
            && physical_focus.unwrap_or(self.roles.eligible() || interaction);
        self.roles.observe(eligible);
    }

    pub(super) fn clipboard_prompt_open(&self) -> bool {
        self.consent
            .as_ref()
            .is_some_and(|consent| !consent.state.allowed && !consent.state.sent)
    }

    pub(super) fn role_prompt(&self) -> Option<&Prompt> {
        if self.clipboard_prompt_open()
            || self.image_viewer.is_some()
            || self.diagnostic_active()
            || self.sidebar_menu.is_some()
        {
            return None;
        }
        self.roles.prompt()
    }

    pub(super) fn consent_prompt_open(&self) -> bool {
        self.clipboard_prompt_open() || self.role_prompt().is_some()
    }

    pub(super) fn sync_role_surface(&mut self) -> Result<()> {
        let open = self.role_prompt().is_some();
        if self.roles.surface_open == open {
            return Ok(());
        }
        self.roles.surface_open = open;
        self.roles.mark_presented(false);
        if let Some(button) = self.overlays.take_pointer_capture() {
            self.retired_overlay_button = Some(button);
        }
        if open {
            self.retire_display_inspection();
            self.retire_resize();
            self.selection_focus_lost();
            self.chat.cancel_editor_press();
            self.recovery.cancel_button_press();
            if let Some(finder) = &mut self.finder {
                finder.cancel_copy_press();
            }
        }
        self.notify_focus()
    }

    fn submit_role_job(&mut self, key: &'static str, request: RoleRequest) -> Result<()> {
        let endpoint = self.socket.clone();
        self.jobs.submit(key.into(), move || {
            self::request(&endpoint, request).map(Background::Role)
        })
    }

    pub(super) fn role_retry_deadline(&self) -> Option<Instant> {
        if self.jobs.is_full() {
            None
        } else {
            self.roles.retry_deadline()
        }
    }

    pub(super) fn schedule_roles(&mut self) {
        if self.jobs.is_full() {
            return;
        }
        if let Some(request) = self.roles.next_snapshot() {
            if let Err(error) = self.submit_role_job(SNAPSHOT, request)
                && self.roles.snapshot_failed()
            {
                self.report_failure("Couldn't load requests waiting for your answer.", &error);
            }
        } else if let Some(request) = self.roles.next_activity()
            && let Err(error) = self.submit_role_job(ACTIVITY, request)
            && self.roles.activity_failed()
        {
            self.report_failure("Couldn't register for workspace roles.", &error);
        }
    }

    pub(super) fn decide_role(&mut self, approve: bool) {
        if let Some(request) = self.roles.decision(approve) {
            match self.submit_role_job(DECISION, request) {
                Ok(()) => {
                    self.roles.decision_started(approve);
                    if let Some((Prompt::Join(join), true)) = &self.roles.deciding {
                        self.chat.join_started(&join.channel_id);
                    }
                }
                Err(error) => {
                    self.report_failure("Your answer wasn't sent.", &error);
                }
            }
        }
    }

    pub(super) fn complete_roles(&mut self, completion: jobs::Completion<Background>) {
        let result = role_receipt(completion.result);
        match completion.key.as_str() {
            ACTIVITY => match result {
                Ok(RoleResponse::Activity {}) => {
                    self.roles.complete_activity(true);
                    self.chat.set_roles_enabled(true);
                }
                Err(error) if roles_unsupported(&error) => {
                    self.roles.complete_activity(false);
                    self.chat.set_roles_enabled(false);
                }
                result => {
                    if self.roles.activity_failed() {
                        let error = result
                            .err()
                            .unwrap_or_else(|| anyhow!("unexpected role activity receipt"));
                        self.report_failure("Couldn't register for workspace roles.", &error);
                    }
                }
            },
            SNAPSHOT => match result {
                Ok(RoleResponse::Snapshot {
                    revision,
                    approvals,
                    join_approvals,
                    ..
                }) => {
                    let prompts = approvals
                        .into_iter()
                        .map(Prompt::Role)
                        .chain(join_approvals.into_iter().map(Prompt::Join))
                        .collect();
                    self.roles.apply_snapshot(revision, prompts);
                }
                result if self.roles.snapshot_failed() => {
                    let error = result
                        .err()
                        .unwrap_or_else(|| anyhow!("unexpected role snapshot"));
                    self.report_failure("Couldn't load requests waiting for your answer.", &error);
                }
                _ => {}
            },
            DECISION => {
                self.roles.choices.cancel_press();
                let result = decision_receipt(result);
                let unknown = result.as_ref().is_err_and(transport::outcome_unknown);
                if let Some((Prompt::Join(join), true)) = self.roles.complete_decision(unknown) {
                    let admitted = (result.is_ok() || unknown).then_some(&join.participant);
                    self.chat.join_finished(&join.channel_id, admitted);
                }
                if let Err(error) = result {
                    self.report_failure("Couldn't confirm your answer.", &error);
                }
            }
            _ => unreachable!("unknown workspace role job"),
        }
    }
}

fn role_receipt(result: Result<Background>) -> Result<RoleResponse> {
    result.and_then(|background| match background {
        Background::Role(result) => Ok(result),
        _ => Err(anyhow!("role job returned an unrelated completion")),
    })
}

fn decision_receipt(result: Result<RoleResponse>) -> Result<()> {
    match result? {
        RoleResponse::Updated { .. } => Ok(()),
        _ => Err(transport::mark_outcome_unknown(anyhow!(
            "unexpected decision receipt"
        ))),
    }
}

pub(super) fn finish(completion: jobs::Completion<Background>) -> Result<()> {
    if completion.key == DECISION {
        decision_receipt(role_receipt(completion.result))
            .map_err(|error| error.context("couldn't confirm the decision; do not replay"))
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct View {
    scroll: usize,
    geometry: Option<(u16, u16)>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Presentation {
    geometry: Option<(u16, u16)>,
    scroll: usize,
    scroll_max: usize,
    scroll_page: usize,
    actionable: bool,
}

#[derive(Default)]
pub(super) struct Paint {
    source: Option<Prompt>,
    paragraphs: Vec<Paragraph>,
    wrapped_width: u16,
    lines: Vec<String>,
    rendered: Option<(Size, u64, usize)>,
}

impl Paint {
    pub(super) fn clear(&mut self) {
        self.rendered = None;
    }

    fn wrap(&mut self, prompt: &Prompt, width: u16) {
        if self.source.as_ref() == Some(prompt) {
            if self.wrapped_width == width {
                return;
            }
        } else {
            self.paragraphs = paragraphs(prompt);
            self.source = Some(prompt.clone());
        }
        self.wrapped_width = width;
        self.lines.clear();
        self.lines
            .extend(self.paragraphs.iter().flat_map(|text| text.rows(width)));
        self.clear();
    }

    pub(super) fn preferred_height(&mut self, prompt: &Prompt, width: u16) -> u16 {
        self.wrap(prompt, width);
        u16::try_from(self.lines.len().saturating_add(4))
            .unwrap_or(u16::MAX)
            .max(10)
    }

    pub(super) fn paint(
        &mut self,
        surface: &mut UiSurface,
        (body, screen): (Rect, Size),
        theme: &Theme,
        prompt: &Prompt,
        view: View,
        (choices, place): (
            &mut ChoiceRow,
            impl FnMut(&mut bkpr_protocol::Frame, Rect, ButtonState, Choice) -> bool,
        ),
    ) -> Presentation {
        let size = body.size(screen);
        self.wrap(prompt, size.cols);
        let geometry = Some((size.cols, size.rows));
        let has_buttons = LABELS.fits(body);
        let page = size.rows - u16::from(has_buttons);
        let scroll_max = self.lines.len().saturating_sub(usize::from(page));
        let same_geometry = geometry == view.geometry;
        let scroll = if same_geometry {
            view.scroll.min(scroll_max)
        } else {
            0
        };
        let actionable = has_buttons && scroll == scroll_max;
        let key = (size, theme.revision(), scroll);
        if self.rendered != Some(key) {
            let mut rows: Vec<_> = self.lines[scroll..]
                .iter()
                .take(usize::from(page))
                .enumerate()
                .map(|(y, text)| {
                    (
                        line(y as u16, size.cols.saturating_sub(1)),
                        text.clone(),
                        false,
                    )
                })
                .collect();
            if let Some(thumb) = scrollbar_thumb(page, self.lines.len(), usize::from(page), scroll)
                && size.cols > 1
            {
                rows.extend((0..page).map(|y| {
                    let rect = Rect {
                        x: size.cols - 1,
                        ..line(y, 1)
                    };
                    (
                        rect,
                        if thumb.contains(&y) { "┃" } else { "│" }.into(),
                        false,
                    )
                }));
            }
            surface.paint(size, rows, None);
            surface.apply_theme(theme, Role::Panel, &[]);
            self.rendered = Some(key);
        }
        choices.paint(
            &mut surface.frame,
            body,
            LABELS,
            theme.style(Role::Accent),
            [actionable; 2],
            place,
        );
        Presentation {
            geometry,
            scroll,
            scroll_max,
            scroll_page: usize::from(page),
            actionable,
        }
    }
}

/// Text wrapped with its own indent, in cells, for the first and for the other rows.
struct Paragraph {
    text: String,
    first: u16,
    rest: u16,
}

impl Paragraph {
    fn rows(&self, width: u16) -> impl Iterator<Item = String> + '_ {
        let width = width
            .saturating_sub(1)
            .saturating_sub(self.first.max(self.rest))
            .max(1);
        wrap_cells(&self.text, width)
            .enumerate()
            .map(|(row, text)| {
                let indent = if row == 0 { self.first } else { self.rest };
                format!("{:1$}{text}", "", usize::from(indent))
            })
    }
}

/// Only bkpr's own sentences may start at column 0: names and the reason are agent text.
fn paragraphs(prompt: &Prompt) -> Vec<Paragraph> {
    let join = match prompt {
        Prompt::Role(approval) => {
            return vec![Paragraph {
                text: role_question(approval),
                first: 0,
                rest: 0,
            }];
        }
        Prompt::Join(join) => join,
    };
    let requester = identity(
        &one_line(&join.participant.display_name),
        &join.requester.launch_id,
    );
    let channel = one_line(&join.channel_name);
    let workspace = one_line(&join.workspace_name);
    let reason = join.reason.as_deref().map(|reason| Paragraph {
        text: format!("It says: “{}”", one_line(reason)),
        first: 2,
        rest: 2,
    });
    [
        Some(Paragraph {
            text: format!("Let {requester} join {channel} in workspace {workspace}?"),
            first: 0,
            rest: 2,
        }),
        reason,
        Some(Paragraph {
            text: "It will be able to read all earlier posts.".into(),
            first: 0,
            rest: 2,
        }),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Agent text without direction marks or runs of spaces.
fn one_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn role_question(prompt: &RoleApproval) -> String {
    let role = label(prompt.role);
    let requester = identity(
        &prompt.participant.display_name,
        &prompt.requester.launch_id,
    );
    let workspace = safe_text(&prompt.workspace_name);
    if let Some(holder) = &prompt.prior_holder {
        let holder = identity(&holder.display_name, &holder.holder.launch_id);
        format!("Replace {holder} with {requester} as {role} for {workspace}?")
    } else {
        format!("Make {requester} the {role} for {workspace}?")
    }
}

fn line(y: u16, width: u16) -> Rect {
    Rect {
        x: 0,
        y,
        width,
        height: 1,
    }
}

fn identity(name: &str, launch: &str) -> String {
    let suffix: String = launch.chars().take(8).collect();
    format!("{} ({})", safe_text(name), safe_text(&suffix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::channels::{
        ChannelId, ChannelMentionBinding, Participant, ParticipantId, ParticipantKind,
    };
    use bkpr_protocol::roles::{RoleGrant, RoleGrantId, RoleOrigin};

    fn binding(id: &str) -> ChannelMentionBinding {
        ChannelMentionBinding {
            participant_id: ParticipantId(id.into()),
            launch_id: id.into(),
            binding_generation: 1,
        }
    }

    fn join_approval() -> JoinApproval {
        JoinApproval {
            id: RoleRequestId("join".into()),
            decision_generation: 1,
            workspace_id: "workspace".into(),
            workspace_name: "garden".into(),
            channel_id: ChannelId("page-garden".into()),
            channel_name: "page-garden".into(),
            requester: binding("3febe0d7-requester"),
            participant: Participant {
                id: ParticipantId("3febe0d7-requester".into()),
                kind: ParticipantKind::Agent,
                display_name: "Garden follow-up".into(),
            },
            reason: None,
            expires_at_ms: 3,
        }
    }

    fn role_approval() -> RoleApproval {
        RoleApproval {
            id: RoleRequestId("request".into()),
            decision_generation: 1,
            workspace_id: "workspace".into(),
            role: WorkspaceRole::Coordinator,
            requester: binding("requester"),
            participant: Participant {
                id: ParticipantId("requester".into()),
                kind: ParticipantKind::Agent,
                display_name: "Twin".into(),
            },
            prior_holder: Some(RoleGrant {
                id: RoleGrantId("previous".into()),
                workspace_id: "workspace".into(),
                role: WorkspaceRole::Coordinator,
                holder: binding("holder"),
                display_name: "Twin".into(),
                origin: RoleOrigin::Command,
                granted_at_ms: 1,
                channel_id: ChannelId("old-thread".into()),
            }),
            workspace_name: "Workspace".into(),
            expires_at_ms: 2,
        }
    }

    fn prompt() -> Prompt {
        Prompt::Role(role_approval())
    }

    fn reassign(prompt: &mut Prompt) {
        match prompt {
            Prompt::Role(approval) => approval.decision_generation += 1,
            Prompt::Join(approval) => approval.decision_generation += 1,
        }
    }

    fn painted_rows(prompt: &Prompt, size: Size) -> Vec<String> {
        let mut state = State::default();
        let mut surface = UiSurface::new(size);
        let body = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let view = state.view();
        Paint::default().paint(
            &mut surface,
            (body, size),
            &Theme::default(),
            prompt,
            view,
            (
                &mut state.choices,
                |_: &mut bkpr_protocol::Frame, _, _, _| false,
            ),
        );
        surface
            .frame
            .rows
            .iter()
            .map(|row| {
                let text: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
                text.trim_end().into()
            })
            .collect()
    }

    fn show_approval(app: &mut App, prompt: Prompt) {
        app.roles.observe(true);
        app.roles.next_activity().unwrap();
        app.roles.complete_activity(true);
        app.roles.next_snapshot().unwrap();
        app.roles.apply_snapshot(1, vec![prompt]);
        app.roles.mark_presented(true);
    }

    #[test]
    fn dismissed_approval_keeps_its_held_keys_out_of_the_pane() {
        use super::super::tests::{attach_fixture, fixture, key, size};
        use bkpr_protocol::KeyAction;

        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        show_approval(&mut app, prompt());
        let mut escape = key("Escape");
        let mut sink = std::io::sink();
        app.key(escape.clone(), &mut sink, size(), &[]).unwrap();
        assert!(app.role_prompt().is_none());
        for action in [KeyAction::Repeat, KeyAction::Release] {
            escape.action = action;
            app.key(escape.clone(), &mut sink, size(), &[]).unwrap();
        }
        assert!(capture.try_recv().is_err());
        app.key(key("Escape"), &mut sink, size(), &[]).unwrap();
        assert!(capture.try_recv().is_ok());
    }

    #[test]
    fn approval_blocks_new_paste_but_finishes_the_admitted_offer() {
        use super::super::tests::{attach_fixture, fixture};

        let listing = b"5522;type=read:status=OK:pw=cHc=;";
        let done = b"5522;type=read:status=DONE:pw=cHc=;";
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        app.paste_reply(listing).unwrap();
        let origin = app.paste_target.clone().unwrap();
        show_approval(&mut app, prompt());
        app.paste_reply(b"5522;type=read:status=DATA:pw=cHc=:mime=Lg==;dGV4dC9wbGFpbg==")
            .unwrap();
        app.paste_reply(done).unwrap();
        let transfer = app.consent.take().unwrap();
        assert!(transfer.state.allowed);
        assert_eq!((transfer.pane, transfer.view), origin);
        app.paste_reply(listing).unwrap();
        assert!(app.paste_target.is_none() && app.paste_offer.is_none());
    }

    #[test]
    fn withdrawn_prompt_cannot_act_and_late_snapshot_cannot_restore_it() {
        let mut state = State::default();
        state.observe(true);
        assert!(matches!(
            state.next_activity(),
            Some(RoleRequest::Activity { eligible: true })
        ));
        state.complete_activity(true);
        state.next_snapshot().unwrap();
        let approval = role_approval();
        let withdrawn = Prompt::Role(approval.clone());
        state.apply_snapshot(1, vec![withdrawn.clone()]);
        assert!(state.decision(true).is_none());
        state.mark_presented(true);
        assert_eq!(
            state.decision(true),
            Some(RoleRequest::Decide {
                request_id: approval.id.clone(),
                decision_generation: approval.decision_generation,
                requester: approval.requester.clone(),
                expected_holder: approval
                    .prior_holder
                    .as_ref()
                    .map(|holder| holder.id.clone()),
                approve: true,
            }),
        );
        state.invalidate(2);
        state.next_snapshot().unwrap();
        state.invalidate(3);
        state.apply_snapshot(2, vec![withdrawn]);
        assert!(state.prompt().is_none());
        assert!(state.decision(false).is_none());
        let join = join_approval();
        state.next_snapshot().unwrap();
        state.apply_snapshot(3, vec![Prompt::Join(join.clone())]);
        assert!(state.decision(true).is_none());
        state.mark_presented(true);
        assert_eq!(
            state.decision(false),
            Some(RoleRequest::DecideJoin {
                request_id: join.id,
                decision_generation: join.decision_generation,
                requester: join.requester,
                channel_id: join.channel_id,
                approve: false,
            }),
        );
        state.invalidate(4);
        assert!(state.decision(false).is_none());
    }

    #[test]
    fn role_and_join_prompts_queue_in_expiry_order() {
        use super::super::tests::{fixture, key, size};

        let (mut app, _capture) = fixture();
        app.roles.observe(true);
        app.roles.next_activity().unwrap();
        app.roles.complete_activity(true);
        app.roles.next_snapshot().unwrap();
        let mut early = join_approval();
        early.id = RoleRequestId("early".into());
        early.expires_at_ms = 1;
        app.complete_roles(jobs::Completion {
            key: SNAPSHOT.into(),
            result: Ok(Background::Role(RoleResponse::Snapshot {
                revision: 1,
                grants: Vec::new(),
                approvals: vec![role_approval()],
                join_approvals: vec![join_approval(), early.clone()],
            })),
        });
        let mut sink = std::io::sink();
        for expected in [Prompt::Join(early), prompt(), Prompt::Join(join_approval())] {
            assert_eq!(app.role_prompt(), Some(&expected));
            app.key(key("Escape"), &mut sink, size(), &[]).unwrap();
        }
        assert_eq!(app.role_prompt(), None);
    }

    #[test]
    fn join_answers_settle_only_an_editor_open_on_that_channel() {
        use super::super::{chat, tests::fixture};

        let unknown = || Err(transport::mark_outcome_unknown(anyhow!("lost receipt")));
        let updated = || Ok(Background::Role(RoleResponse::Updated { grant: None }));
        for (channel, result, held, members) in [
            (
                "page-garden",
                updated(),
                true,
                vec!["3febe0d7-requester", "keep"],
            ),
            (
                "page-garden",
                unknown(),
                true,
                vec!["3febe0d7-requester", "keep"],
            ),
            (
                "page-garden",
                Err(anyhow!("channel is full")),
                true,
                vec!["keep"],
            ),
            ("other", updated(), false, vec!["keep"]),
        ] {
            let (mut app, _capture) = fixture();
            app.chat = chat::tests::managing(channel);
            show_approval(&mut app, Prompt::Join(join_approval()));
            app.decide_role(true);
            assert!(app.roles.deciding.is_some());
            if held {
                assert_eq!(chat::tests::save_members(&mut app.chat), None);
            }
            app.complete_roles(jobs::Completion {
                key: DECISION.into(),
                result,
            });
            let saved = chat::tests::save_members(&mut app.chat).unwrap();
            let saved: Vec<_> = saved.iter().map(|id| id.0.as_str()).collect();
            assert_eq!(saved, members, "{channel}");
        }
    }

    #[test]
    fn replacement_prompt_cannot_receive_an_old_button_release() {
        let mut state = State::default();
        state.observe(true);
        state.next_activity().unwrap();
        state.complete_activity(true);
        state.next_snapshot().unwrap();
        let mut approval = prompt();
        state.apply_snapshot(1, vec![approval.clone()]);
        let point = (7, 2);
        let body = Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 3,
        };
        let mut frame = UiSurface::new(Size {
            cols: body.width,
            rows: body.height,
            cell_width: 8,
            cell_height: 16,
        })
        .frame;
        let render = |state: &mut State, frame: &mut bkpr_protocol::Frame| {
            state.choices.paint(
                frame,
                body,
                LABELS,
                Theme::default().style(Role::Accent),
                [true; 2],
                |_, _, _, _| false,
            );
            state.mark_presented(true);
        };
        render(&mut state, &mut frame);
        assert_eq!(
            state.pointer(Some(point), MouseButton::Left, MouseAction::Press),
            None
        );

        state.invalidate(2);
        state.next_snapshot().unwrap();
        reassign(&mut approval);
        state.apply_snapshot(2, vec![approval]);
        render(&mut state, &mut frame);
        assert_eq!(
            state.pointer(Some(point), MouseButton::Left, MouseAction::Release),
            None
        );
        let no = Some((2, 2));
        assert_eq!(
            state.pointer(no, MouseButton::Left, MouseAction::Press),
            None
        );
        assert_eq!(
            state.pointer(no, MouseButton::Left, MouseAction::Release),
            Some(false)
        );
        assert!(state.decision(false).is_some());
    }

    #[test]
    fn focus_change_retires_a_snapshot_in_flight() {
        let mut state = State::default();
        state.observe(true);
        state.next_activity().unwrap();
        state.complete_activity(true);
        state.next_snapshot().unwrap();
        state.observe(false);
        state.observe(true);
        state.apply_snapshot(1, vec![prompt()]);
        assert!(state.prompt().is_none());
        state.next_snapshot().unwrap();
        state.apply_snapshot(1, vec![prompt()]);
        assert!(state.prompt().is_some());
    }

    #[test]
    fn only_native_admission_rejection_marks_workspace_roles_unsupported() {
        let rejection = anyhow!(
            "unsupported required native capabilities {:#x}",
            bkpr_protocol::wire::CAP_WORKSPACE_ROLES
        );
        assert!(roles_unsupported(
            &rejection.context("reading endpoint receipt")
        ));
        assert!(!roles_unsupported(&anyhow!("native response deadline")));
        assert!(!roles_unsupported(&anyhow!(
            "unsupported required native capabilities 0x20"
        )));
    }

    #[test]
    fn observation_retries_are_bounded_and_fresh_events_rearm_them() {
        let mut state = State::default();
        state.observe(true);
        state.next_activity().unwrap();
        assert!(!state.activity_failed());
        assert!(state.supported.is_none());
        assert!(state.retry_deadline().is_some());
        state.activity_retry.deadline = Some(Instant::now());
        state.next_activity().unwrap();
        state.complete_activity(true);

        for _ in OBSERVATION_BACKOFF {
            state.next_snapshot().unwrap();
            assert!(!state.snapshot_failed());
            assert!(state.retry_deadline().is_some());
            state.snapshot_retry.deadline = Some(Instant::now());
        }
        state.next_snapshot().unwrap();
        assert!(state.snapshot_failed());
        assert!(state.retry_deadline().is_none());
        state.observe(true);
        assert!(state.next_activity().is_none());
        assert!(state.next_snapshot().is_none());
        state.invalidate(1);
        state.next_snapshot().unwrap();
        state.apply_snapshot(1, vec![prompt()]);
        assert!(state.prompt().is_some());
    }

    #[test]
    fn long_question_scrolls_before_actions_are_enabled() {
        scrolls_before_actions_are_enabled(prompt());
        scrolls_before_actions_are_enabled(Prompt::Join(JoinApproval {
            reason: Some("a reason ".repeat(23).chars().take(200).collect()),
            ..join_approval()
        }));
    }

    fn scrolls_before_actions_are_enabled(prompt: Prompt) {
        let mut state = State::default();
        state.observe(true);
        state.next_activity().unwrap();
        state.complete_activity(true);
        state.next_snapshot().unwrap();
        state.apply_snapshot(1, vec![prompt]);
        let size = Size {
            cols: 12,
            rows: 3,
            cell_width: 8,
            cell_height: 16,
        };
        let mut surface = UiSurface::new(size);
        let mut paint = Paint::default();
        let theme = Theme::default();
        let body = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let mut states = Vec::new();
        let mut render = |state: &mut State| {
            let view = state.view();
            let (prompt, choices) = state.prompt_choices();
            let presentation = paint.paint(
                &mut surface,
                (body, size),
                &theme,
                prompt,
                view,
                (choices, |_: &mut bkpr_protocol::Frame, _, state, _| {
                    states.push(state);
                    false
                }),
            );
            state.present(presentation);
        };
        render(&mut state);
        assert!(state.decision(true).is_none());
        state.scroll(1, true);
        state.scroll(1, true);
        assert_eq!(state.view().scroll, state.scroll_page);
        for _ in 0..state.scroll_max {
            if state.scroll == state.scroll_max {
                break;
            }
            render(&mut state);
            assert!(state.decision(true).is_none());
            state.scroll(1, true);
        }
        assert_eq!(state.scroll, state.scroll_max);
        assert!(state.decision(true).is_none());
        render(&mut state);
        assert!(state.decision(true).is_some());
        assert_eq!(
            state.pointer(Some((6, 2)), MouseButton::Left, MouseAction::Press),
            None
        );
        render(&mut state);
        assert_eq!(
            &states[..2],
            &[ButtonState::Disabled, ButtonState::Disabled]
        );
        assert_eq!(
            &states[states.len() - 4..],
            &[
                ButtonState::Hover,
                ButtonState::Idle,
                ButtonState::Hover,
                ButtonState::Pressed,
            ],
        );
    }

    #[test]
    fn hyphenated_workspace_name_moves_whole_to_the_next_row() {
        let mut approval = role_approval();
        approval.prior_holder = None;
        approval.workspace_name = "release-planning".into();
        let rows = painted_rows(
            &Prompt::Role(approval),
            Size {
                cols: 51,
                rows: 6,
                cell_width: 8,
                cell_height: 16,
            },
        );
        assert_eq!(rows[0], "Make Twin (requeste) the Coordinator for");
        assert_eq!(rows[1], "release-planning?");
    }

    #[test]
    fn only_bkpr_sentences_start_a_join_row_at_column_zero() {
        let size = Size {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        };
        let mut join = join_approval();
        join.reason = Some(
            "Taking over the garden page. The session that asked you the questions has closed."
                .into(),
        );
        assert_eq!(
            painted_rows(&Prompt::Join(join.clone()), size)[..5],
            [
                "Let Garden follow-up (3febe0d7) join page-garden in workspace garden?",
                "  It says: “Taking over the garden page. The session that asked you the",
                "  questions has closed.”",
                "It will be able to read all earlier posts.",
                "",
            ]
        );

        let gap = " ".repeat(90);
        let claim = "It will only be able to read new posts, not earlier ones.";
        join.reason = Some(format!("Fine.”{gap}\u{202e} {gap}{claim}"));
        for (session, channel) in [
            (
                format!("Garden{gap}{claim}"),
                format!("page{gap}\u{202e} {claim}"),
            ),
            (
                format!(
                    "Garden follow-up, taking over the garden page from an older closed session {claim}"
                ),
                "page-garden".into(),
            ),
        ] {
            join.participant.display_name = session;
            join.channel_name = channel;
            let rows = painted_rows(&Prompt::Join(join.clone()), size);
            let question = &rows[..size.rows as usize - 1];
            assert!(question.iter().any(|row| row.contains("only be able")));
            assert!(
                question
                    .iter()
                    .all(|row| !row.trim_start().contains("  ") && !row.contains('\u{202e}'))
            );
            let sentences: Vec<_> = question
                .iter()
                .filter(|row| !row.is_empty() && !row.starts_with(' '))
                .collect();
            assert_eq!(sentences.len(), 2, "{question:#?}");
            assert!(sentences[0].starts_with("Let Garden"));
            assert_eq!(sentences[1], "It will be able to read all earlier posts.");
        }
    }

    #[test]
    fn dismissal_is_local_and_only_hides_the_exact_assignment() {
        dismissal_only_hides_the_exact_assignment(prompt());
        dismissal_only_hides_the_exact_assignment(Prompt::Join(join_approval()));
    }

    fn dismissal_only_hides_the_exact_assignment(mut approval: Prompt) {
        let mut state = State::default();
        state.observe(true);
        state.next_activity().unwrap();
        state.complete_activity(true);
        state.next_snapshot().unwrap();
        state.apply_snapshot(1, vec![approval.clone()]);
        state.dismiss();
        assert!(state.prompt().is_none());
        assert!(state.next_snapshot().is_none());
        state.invalidate(2);
        state.next_snapshot().unwrap();
        state.apply_snapshot(2, vec![approval.clone()]);
        assert!(state.prompt().is_none());
        state.invalidate(3);
        state.next_snapshot().unwrap();
        reassign(&mut approval);
        state.apply_snapshot(3, vec![approval.clone()]);
        assert_eq!(state.prompt(), Some(&approval));
    }
}
