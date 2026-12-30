//! Shared Bkpr pane metadata, based on main 9ad93bd809f8fb0dbd0c28bcbc267a682a21430b
//! ui.rs::PopupContent/PopupRow/tooltip (Copyright (c) 2026 Rémi Labeyrie, MIT).
//! Only supplied protocol facts are projected; no terminal or provider reads.
use bkpr_protocol::{
    ChangeSummary, HarnessModel, HarnessModelKind, PaneInfo, PaneSnapshot, PaneStatus,
    ProjectSnapshot, ProjectState, RegistrySnapshot,
};
use bkpr_tui_framework::button::Button;
use bkpr_tui_framework::window::FittedCaption;
use bkpr_tui_framework::{Rect, Role, RoleSpan};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
enum Ink {
    Role(Role),
    Project(Option<u32>),
}

#[derive(Clone, Copy)]
pub(crate) struct ProjectSpan {
    pub rect: Rect,
    pub slot: Option<u32>,
}

/// Which independent managed identity an explicit clipboard action exports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityKind {
    Conversation,
    Launch,
}

/// Identity bytes and the exact observed foreground binding that supplied them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdentityCopy {
    pane: String,
    process: bkpr_protocol::ProcessIdentity,
    launch: String,
    conversation: Option<bkpr_protocol::NativeConversation>,
    kind: IdentityKind,
}

impl IdentityCopy {
    fn new(pane: &PaneInfo, harness: &bkpr_protocol::HarnessInfo, kind: IdentityKind) -> Self {
        let managed = harness.managed.as_ref().expect("managed identity");
        Self {
            pane: pane.id.clone(),
            process: bkpr_protocol::ProcessIdentity {
                pid: harness.pid,
                birth: harness.birth.clone(),
            },
            launch: managed.launch_id.clone(),
            conversation: managed.conversation.clone(),
            kind,
        }
    }
    /// Owning native pane, independent of the attachment currently in focus.
    pub(crate) fn pane(&self) -> &str {
        &self.pane
    }
    /// Human label distinguishing conversation identity from launch identity.
    pub(crate) fn label(&self) -> &'static str {
        match self.kind {
            IdentityKind::Conversation => "Conversation ID",
            IdentityKind::Launch => "Launch ID",
        }
    }
    /// Original protocol bytes, independent of display cleaning or truncation.
    pub(crate) fn value(&self) -> &str {
        match self.kind {
            IdentityKind::Conversation => &self.conversation.as_ref().expect("bound identity").id,
            IdentityKind::Launch => &self.launch,
        }
    }
    /// Reject retired, rebound, background or process-reused observations.
    pub(crate) fn matches(&self, pane: &PaneInfo, snapshot: Option<&PaneSnapshot>) -> bool {
        pane.id == self.pane
            && crate::controller::recognized_harness(pane, snapshot).is_some_and(|harness| {
                harness.pid == self.process.pid
                    && harness.birth == self.process.birth
                    && harness.managed.as_ref().is_some_and(|managed| {
                        managed.launch_id == self.launch
                            && managed.conversation == self.conversation
                    })
            })
    }
}

/// A trailing metadata control; a loading CI source has no refresh target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ButtonAction {
    /// Export the original foreground identity bytes.
    Copy(IdentityCopy),
    /// Requery an exact CI source, when available.
    Refresh(Option<bkpr_protocol::CiRefreshTarget>),
}

/// Shared identity copy label and cell geometry.
pub(crate) fn copy_button() -> Button<'static> {
    Button::wide_icon("\u{f018f}")
}

impl ButtonAction {
    /// Shared geometry and text for either presentation.
    pub(crate) fn button(&self) -> Button<'static> {
        match self {
            Self::Copy(_) => copy_button(),
            Self::Refresh(_) => Button::wide_icon("\u{f021}"),
        }
    }
}

/// How a trailing field competes with the text before it for a narrow line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trailing {
    /// Clip to at most half of the line.
    Clip,
    /// Shorten the text first, but not to nothing: below two cells of it, show a
    /// marker instead of the field.
    Whole,
    /// Omit unless the text and field both fit.
    Omit,
}

pub(crate) struct Paragraph {
    pub text: String,
    pub role: Role,
    spans: Vec<(Range<usize>, Ink)>,
    right: Vec<(String, Role)>,
    trailing: Trailing,
    suffix: Vec<(String, Role)>,
    link: Option<String>,
    button: Option<ButtonAction>,
    truncate: bool,
    whole_numbers: bool,
}
pub(crate) struct PreviewLine {
    pub text: String,
    pub role: Role,
    pub spans: Vec<RoleSpan>,
    pub projects: Vec<ProjectSpan>,
    pub link: Option<(u16, String)>,
    pub button: Option<(Rect, ButtonAction)>,
}

impl Paragraph {
    pub(crate) fn new(text: impl AsRef<str>, role: Role) -> Self {
        Self {
            text: clean(text.as_ref()),
            role,
            spans: Vec::new(),
            right: Vec::new(),
            trailing: Trailing::Clip,
            suffix: Vec::new(),
            link: None,
            button: None,
            truncate: false,
            whole_numbers: false,
        }
    }
    pub(crate) fn project(text: impl AsRef<str>, role: Role, slot: Option<u32>) -> Self {
        let mut paragraph = Self::new(text, role);
        paragraph
            .spans
            .push((0..paragraph.text.len(), Ink::Project(slot)));
        paragraph
    }
    pub(crate) fn append(&mut self, text: impl AsRef<str>, role: Role) {
        let start = self.text.len();
        self.text.push_str(&clean(text.as_ref()));
        self.spans.push((start..self.text.len(), Ink::Role(role)));
    }
    pub(crate) fn right(&mut self, text: impl AsRef<str>, role: Role) {
        self.right.push((clean(text.as_ref()), role));
        self.truncate = true;
    }
    /// Add a trailing field that is never partly shown, at the expense of the text.
    pub(crate) fn right_whole(&mut self, text: impl AsRef<str>, role: Role) {
        self.right(text, role);
        self.trailing = Trailing::Whole;
    }
    /// Add a trailing field that yields to the text when they don't both fit.
    pub(crate) fn right_or_omit(&mut self, text: impl AsRef<str>, role: Role) {
        self.right(text, role);
        self.trailing = Trailing::Omit;
    }
    pub(crate) fn suffix(&mut self, text: impl AsRef<str>, role: Role) {
        self.suffix.push((clean(text.as_ref()), role));
        self.truncate = true;
    }
    pub(crate) fn linked(mut self, url: &str) -> Self {
        self.link = bkpr_protocol::safe_link(url).map(str::to_owned);
        self
    }
    pub(crate) fn single_line(mut self) -> Self {
        self.truncate = true;
        self
    }
    /// Elide a number wider than the line instead of breaking it across lines.
    pub(crate) fn whole_numbers(mut self) -> Self {
        self.whole_numbers = true;
        self
    }
    /// Reserve a refresh control without authorizing a loading target.
    pub(crate) fn with_refresh(&mut self, target: Option<bkpr_protocol::CiRefreshTarget>) {
        self.button = Some(ButtonAction::Refresh(target));
        self.truncate = true;
    }
    /// Current source for keyboard refresh, independent of scroll and clipping.
    pub(crate) fn refresh_target(&self) -> Option<&bkpr_protocol::CiRefreshTarget> {
        match &self.button {
            Some(ButtonAction::Refresh(target)) => target.as_ref(),
            _ => None,
        }
    }
    /// Whether this paragraph still represents the exact painted copy source.
    pub(crate) fn shows_copy(&self, target: &IdentityCopy) -> bool {
        matches!(&self.button, Some(ButtonAction::Copy(current)) if current == target)
    }
    fn right_width(&self) -> usize {
        self.button.as_ref().map_or_else(
            || self.right.iter().map(|(text, _)| width(text)).sum(),
            |action| usize::from(action.button().width()),
        )
    }
    /// Full text extent including trailing action buttons and semantic suffixes.
    pub(crate) fn preferred_width(&self) -> usize {
        width(&self.text)
            + self
                .suffix
                .iter()
                .map(|(text, _)| width(text))
                .sum::<usize>()
            + self.right_width()
            + usize::from(self.button.is_some() || !self.right.is_empty())
    }
    fn identity(target: IdentityCopy) -> Self {
        let mut row = Self::new(
            format!("{}: {}", target.label(), target.value()),
            Role::Muted,
        );
        row.button = Some(ButtonAction::Copy(target));
        row.truncate = true;
        row
    }
}

pub(crate) fn clean(text: &str) -> String {
    if text.chars().any(|c| c.is_whitespace() && c != ' ') {
        let normalized: String = text
            .chars()
            .map(|c| if c.is_whitespace() { ' ' } else { c })
            .collect();
        bkpr_tui_framework::window::clean(&normalized)
    } else {
        bkpr_tui_framework::window::clean(text)
    }
}
fn push(rows: &mut Vec<Paragraph>, text: impl AsRef<str>, role: Role) {
    rows.push(Paragraph::new(text, role));
}
fn heading(rows: &mut Vec<Paragraph>, title: &str) {
    push(rows, "", Role::Panel);
    push(rows, title, Role::Title);
}
pub(crate) fn activity_role(state: &str) -> Role {
    match state {
        "working" => Role::Info,
        "done" => Role::Success,
        "blocked" => Role::Warning,
        "error" => Role::Error,
        _ => Role::Muted,
    }
}

/// Render the effective pane title without harness-owned decoration.
pub(crate) fn pane_title<'a>(pane: &'a PaneInfo, known: Option<&PaneSnapshot>) -> &'a str {
    let title = pane.title.as_str();
    let Some(harness) = crate::controller::recognized_harness(pane, known) else {
        return title;
    };
    harness.kind.display_title(title)
}

pub(crate) fn pane_model<'a>(
    pane: &'a PaneInfo,
    known: Option<&PaneSnapshot>,
) -> Option<&'a HarnessModel> {
    harness_model(crate::controller::recognized_harness(pane, known)?)
}

fn harness_model(harness: &bkpr_protocol::HarnessInfo) -> Option<&HarnessModel> {
    harness.managed.as_ref()?.model.as_deref()
}

const MODEL_SEPARATOR: &str = " · ";
const MODEL_SEPARATOR_WIDTH: u16 = 3;

pub(crate) struct ModelCaption<'a>(FittedCaption<'a>);

impl<'a> ModelCaption<'a> {
    pub(crate) fn fit(model: &'a HarnessModel, width: u16) -> Option<Self> {
        let name = FittedCaption::fit(model.display_name(), width);
        (name.width > u16::from(name.ellipsis)).then_some(Self(name))
    }

    pub(crate) fn beside(
        model: Option<&'a HarnessModel>,
        width: u16,
        preferred_neighbor: u16,
        minimum_neighbor: u16,
    ) -> Option<Self> {
        let model = model?;
        let body = width.checked_sub(MODEL_SEPARATOR_WIDTH)?;
        let maximum = body.checked_sub(preferred_neighbor.min(minimum_neighbor))?;
        let available = (body / 2)
            .max(body.saturating_sub(preferred_neighbor))
            .max(3);
        Self::fit(model, maximum.min(available))
    }

    pub(crate) fn width_with_separator(&self) -> u16 {
        MODEL_SEPARATOR_WIDTH + self.0.width
    }

    pub(crate) fn push_after(&self, label: &mut String) {
        label.push_str(MODEL_SEPARATOR);
        self.push_to(label);
    }

    pub(crate) fn push_to(&self, label: &mut String) {
        self.0.push_to(label);
    }
}

pub(crate) fn content(
    pane: &PaneInfo,
    registry: &RegistrySnapshot,
    known: Option<&PaneSnapshot>,
    refresh_controls: bool,
    project_slot: Option<u32>,
) -> Vec<Paragraph> {
    let harness = crate::controller::recognized_harness(pane, known);
    let activity = crate::controller::harness_status(pane, known);
    let mut rows = Vec::new();
    let title = pane_title(pane, known);
    let title = if title.is_empty() {
        "Untitled terminal"
    } else {
        title
    };
    if let Some(harness) = harness {
        let brand = crate::branding::harness(harness.kind);
        let mut row = Paragraph::new(format!("{} ", brand.glyph), brand.role);
        row.append(title, Role::Title);
        rows.push(row);
    } else {
        push(&mut rows, title, Role::Title);
    }
    rows.push(pane_summary(pane, known, false));
    if let Some(workspace) = registry
        .workspaces
        .iter()
        .find(|w| Some(&w.id) == pane.workspace_id.as_ref())
    {
        let window = workspace
            .windows
            .iter()
            .find(|w| Some(&w.id) == pane.window_id.as_ref());
        push(
            &mut rows,
            window.map_or_else(
                || workspace.name.clone(),
                |window| format!("{} · {}", workspace.name, window.name),
            ),
            Role::Muted,
        );
    }
    push(
        &mut rows,
        format!(
            "\u{f07b} {}",
            pane.foreground_cwd.as_ref().unwrap_or(&pane.cwd).display()
        ),
        Role::Muted,
    );
    if let Some(model) = harness.and_then(harness_model) {
        let caption = match model.kind {
            HarnessModelKind::Selected => "Selected model",
            HarnessModelKind::LastUsed => "Last used model",
        };
        let name = model.display_name();
        push(&mut rows, format!("{caption}: {name}"), Role::Panel);
        if name != model.id {
            push(&mut rows, format!("Model ID: {}", model.id), Role::Muted);
        }
        if let Some(provider) = &model.provider {
            push(
                &mut rows,
                format!("Model provider: {provider}"),
                Role::Muted,
            );
        }
    }
    if let Some(harness) = harness.filter(|h| h.managed.is_some()) {
        if harness
            .managed
            .as_ref()
            .is_some_and(|managed| managed.conversation.is_some())
        {
            rows.push(Paragraph::identity(IdentityCopy::new(
                pane,
                harness,
                IdentityKind::Conversation,
            )));
        }
        rows.push(Paragraph::identity(IdentityCopy::new(
            pane,
            harness,
            IdentityKind::Launch,
        )));
    }
    if let Some(activity) = activity {
        heading(&mut rows, "Activity");
        push(&mut rows, &activity.state, activity_role(&activity.state));
        if !activity.title.is_empty() {
            push(&mut rows, &activity.title, Role::Panel);
        }
        if let Some(message) = &activity.message {
            push(&mut rows, message, Role::Panel);
        }
        if let Some(progress) = activity.progress {
            push(&mut rows, format!("Progress · {progress}%"), Role::Info);
        }
    }
    if let Some(error) = known
        .filter(|snapshot| snapshot.pane_id == pane.id)
        .and_then(|snapshot| snapshot.error.as_ref())
    {
        heading(&mut rows, "Terminal");
        push(&mut rows, error, Role::Error);
    }
    if let Some(error) = harness
        .and_then(|h| h.managed.as_ref())
        .and_then(|m| m.error.as_ref())
    {
        heading(&mut rows, "Capture");
        push(&mut rows, error, Role::Error);
    }
    heading(&mut rows, "Repository");
    if let Some(project) = &pane.project {
        rows.push(crate::ci::repository_heading(project, project_slot));
        if let Some(ci) = &project.ci {
            crate::ci::request_content(ci, &mut rows);
        }
    }
    project_content(pane.project.as_ref(), false, project_slot, &mut rows);
    crate::ci::content(
        pane.project.as_ref(),
        refresh_controls.then_some(pane.id.as_str()),
        true,
        &mut rows,
    );
    rows
}

pub(crate) fn project_content(
    project: Option<&ProjectSnapshot>,
    include_name: bool,
    project_slot: Option<u32>,
    rows: &mut Vec<Paragraph>,
) {
    let Some(project) = project else {
        push(rows, "Local project metadata unavailable", Role::Muted);
        return;
    };
    // Keep one freshness row even for ready data. A refresh changes this row,
    // not the identity, semantic colors or positions of last-known facts.
    let (status, role) = match (project.state, project.repository.is_some()) {
        (ProjectState::Ready, _) => ("Git: current", Role::Muted),
        (ProjectState::Loading, true) => ("Git: stale · refreshing", Role::Warning),
        (ProjectState::Loading, false) => ("Git: loading", Role::Muted),
        (ProjectState::Error, true) => ("Git: stale · refresh failed", Role::Error),
        (ProjectState::Error, false) => ("Git: unavailable", Role::Error),
        (ProjectState::NotRepository, true) => ("Git: stale · not a repository", Role::Warning),
        (ProjectState::NotRepository, false) => {
            ("Local directory · not a Git repository", Role::Muted)
        }
    };
    let mut status = Paragraph::new(status, role);
    status.truncate = true;
    rows.push(status);
    if let Some(error) = &project.error {
        push(rows, error, Role::Error);
    }
    let Some(repository) = &project.repository else {
        if project.state == ProjectState::Ready {
            push(rows, "Repository details unavailable", Role::Muted);
        }
        return;
    };
    if include_name {
        rows.push(crate::ci::repository_heading(project, project_slot));
    }
    push(
        rows,
        format!("Worktree · {}", repository.root.display()),
        Role::Muted,
    );
    let mut branch = Paragraph::new(
        match (&repository.branch, &repository.head_sha) {
            (Some(branch), _) => format!("\u{f062c} {branch}"),
            (None, Some(sha)) => format!(
                "\u{f062c} detached @ {}",
                sha.chars().take(10).collect::<String>()
            ),
            (None, None) => "Branch unavailable · no HEAD commit".to_owned(),
        },
        Role::Panel,
    );
    branch.truncate = true;
    if let Some(base) = project
        .ci
        .as_ref()
        .and_then(|ci| ci.change_request.as_ref())
        .and_then(|request| request.base.as_ref())
        .map(|base| base.branch.as_str())
        .or(repository.base_ref.as_deref())
    {
        branch.right(
            format!(
                "\u{f419} {}",
                base.strip_prefix("refs/heads/")
                    .or_else(|| base.strip_prefix("refs/remotes/"))
                    .unwrap_or(base)
            ),
            Role::Muted,
        );
    }
    if let Some(changes) = repository.committed {
        branch.suffix(format!(" +{}", changes.insertions), Role::Success);
        branch.suffix(format!(" -{}", changes.deletions), Role::Error);
    }
    rows.push(branch);
    heading(rows, "Worktree changes");
    if repository.staged == ChangeSummary::default()
        && repository.unstaged == ChangeSummary::default()
        && repository.untracked_files == 0
    {
        push(rows, "Clean working tree", Role::Success);
    } else {
        change_row(rows, "Staged", &repository.staged);
        change_row(rows, "Unstaged", &repository.unstaged);
        push(
            rows,
            format!("Untracked · {} files", repository.untracked_files),
            Role::Muted,
        );
    }
    heading(rows, "Branch changes");
    match (&repository.base_ref, &repository.committed) {
        (Some(base), Some(summary)) => {
            push(rows, format!("HEAD vs merge base of {base}"), Role::Muted);
            change_row(rows, "Committed", summary);
        }
        _ => push(
            rows,
            "Comparison unavailable · no suitable local base",
            Role::Muted,
        ),
    }
}

pub(crate) fn pane_summary(
    pane: &PaneInfo,
    known: Option<&PaneSnapshot>,
    include_title: bool,
) -> Paragraph {
    let lifecycle = match pane.status {
        PaneStatus::Running => "Running".to_owned(),
        PaneStatus::Stopped => "Stopped".to_owned(),
        PaneStatus::Exited => pane
            .exit_code
            .map_or_else(|| "Exited".into(), |code| format!("Exited ({code})")),
    };
    let mut row = Paragraph::new(
        if include_title {
            let title = pane_title(pane, known);
            if title.is_empty() {
                "Untitled terminal"
            } else {
                title
            }
        } else {
            &lifecycle
        },
        if include_title {
            Role::Panel
        } else {
            Role::Muted
        },
    );
    if let Some(harness) = crate::controller::recognized_harness(pane, known) {
        let brand = crate::branding::harness(harness.kind);
        row.append(" · ", Role::Muted);
        row.append(
            format!("{} {}", brand.glyph, harness.kind.display_name()),
            brand.role,
        );
    }
    if let Some(activity) = crate::controller::harness_status(pane, known) {
        row.append(" · ", Role::Muted);
        row.append(&activity.state, activity_role(&activity.state));
        if let Some(progress) = activity.progress {
            row.right(format!("{progress}%"), activity_role(&activity.state));
        }
    } else if include_title {
        row.right(lifecycle, Role::Muted);
    }
    row
}

fn change_row(rows: &mut Vec<Paragraph>, label: &str, summary: &ChangeSummary) {
    let mut row = Paragraph::new(format!("{label} · {} files · ", summary.files), Role::Muted);
    row.append(format!("+{}", summary.insertions), Role::Success);
    row.append(" ", Role::Muted);
    row.append(format!("−{}", summary.deletions), Role::Error);
    if summary.binary_files > 0 {
        row.append(format!(" · {} binary", summary.binary_files), Role::Muted);
    }
    rows.push(row);
}

fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Byte boundary of the longest complete grapheme prefix within a cell budget.
fn prefix(text: &str, budget: usize) -> usize {
    let mut used = 0;
    for (byte, glyph) in text.grapheme_indices(true) {
        let advance = width(glyph);
        if used + advance > budget {
            return byte;
        }
        used += advance;
    }
    text.len()
}

fn append_span(line: &mut PreviewLine, text: &str, role: Role) {
    let start = width(&line.text);
    line.text.push_str(text);
    let cells = width(text);
    if cells > 0 {
        line.spans.push(RoleSpan {
            rect: Rect {
                x: start as u16,
                y: 0,
                width: cells as u16,
                height: 1,
            },
            role,
        });
    }
}

/// Stands in for content that cannot fit the line.
fn elided_line(role: Role) -> PreviewLine {
    PreviewLine {
        text: "…".into(),
        role,
        spans: Vec::new(),
        projects: Vec::new(),
        link: None,
        button: None,
    }
}

fn body_line(paragraph: &Paragraph, range: Range<usize>) -> PreviewLine {
    let text = &paragraph.text[range.clone()];
    let mut line = PreviewLine {
        text: text.to_owned(),
        role: paragraph.role,
        spans: Vec::new(),
        projects: Vec::new(),
        link: paragraph
            .link
            .as_ref()
            .map(|url| (width(text) as u16, url.clone())),
        button: None,
    };
    for (span, ink) in &paragraph.spans {
        let start = span.start.max(range.start);
        let end = span.end.min(range.end);
        if start < end {
            let rect = Rect {
                x: width(&paragraph.text[range.start..start]) as u16,
                y: 0,
                width: width(&paragraph.text[start..end]) as u16,
                height: 1,
            };
            match ink {
                Ink::Role(role) => line.spans.push(RoleSpan { rect, role: *role }),
                Ink::Project(slot) => line.projects.push(ProjectSpan { rect, slot: *slot }),
            }
        }
    }
    line
}

fn truncate(paragraph: &Paragraph, columns: usize) -> PreviewLine {
    let right_width = paragraph.right_width();
    let elided = paragraph.trailing == Trailing::Whole && right_width + 3 > columns;
    let right = match paragraph.trailing {
        Trailing::Whole if elided => 1,
        Trailing::Whole => right_width,
        Trailing::Omit if paragraph.preferred_width() > columns => 0,
        Trailing::Omit => right_width,
        Trailing::Clip if paragraph.button.is_some() && right_width > columns / 2 => 0,
        Trailing::Clip => right_width.min(columns / 2),
    };
    let suffix_width = paragraph
        .suffix
        .iter()
        .map(|(text, _)| width(text))
        .sum::<usize>();
    let suffix_width = if suffix_width + right + 3 <= columns {
        suffix_width
    } else {
        0
    };
    let budget = columns.saturating_sub(right + usize::from(right > 0) + suffix_width);
    let clipped = width(&paragraph.text) > budget;
    let end = prefix(&paragraph.text, budget.saturating_sub(usize::from(clipped)));
    let mut line = body_line(paragraph, 0..end);
    if clipped && budget > 0 {
        append_span(&mut line, "…", Role::Muted);
    }
    if suffix_width > 0 {
        for (text, role) in &paragraph.suffix {
            append_span(&mut line, text, *role);
        }
    }
    if right > 0 {
        if let Some(action) = &paragraph.button {
            line.button = Some((
                Rect {
                    x: (columns - right) as u16,
                    y: 0,
                    width: right as u16,
                    height: 1,
                },
                action.clone(),
            ));
        } else {
            line.text.extend(std::iter::repeat_n(
                ' ',
                columns.saturating_sub(right + width(&line.text)),
            ));
            if elided {
                append_span(&mut line, "…", Role::Muted);
                return line;
            }
            let mut remaining = right;
            for (text, role) in &paragraph.right {
                let end = prefix(text, remaining);
                append_span(&mut line, &text[..end], *role);
                remaining = remaining.saturating_sub(width(&text[..end]));
            }
        }
    }
    line
}

/// Textwrap owns word breaking; this adapter only projects Bkpr semantic ranges
/// and protects full graphemes when an unbreakable token exceeds a tiny viewport.
pub(crate) fn wrap(paragraphs: &[Paragraph], columns: u16, lines: &mut Vec<PreviewLine>) {
    if columns == 0 {
        return;
    }
    let columns = usize::from(columns);
    let options = textwrap::Options::new(columns)
        .wrap_algorithm(textwrap::WrapAlgorithm::FirstFit)
        .word_splitter(textwrap::WordSplitter::NoHyphenation)
        .break_words(false);
    for paragraph in paragraphs {
        if paragraph.truncate {
            lines.push(truncate(paragraph, columns));
            continue;
        }
        let mut offset = 0;
        for wrapped in textwrap::wrap(&paragraph.text, &options) {
            let start = offset
                + paragraph.text[offset..]
                    .find(wrapped.as_ref())
                    .expect("textwrap does not insert metadata characters");
            let end = start + wrapped.len();
            offset = end;
            if paragraph.whole_numbers
                && end - start > columns
                && wrapped.bytes().all(|byte| byte.is_ascii_digit())
            {
                lines.push(elided_line(paragraph.role));
                continue;
            }
            let mut byte = start;
            while byte < end {
                let length = prefix(&paragraph.text[byte..end], columns);
                if length == 0 {
                    // A two-cell grapheme cannot occupy a one-cell body.
                    let glyph = paragraph.text[byte..end].graphemes(true).next().unwrap();
                    lines.push(elided_line(paragraph.role));
                    byte += glyph.len();
                } else {
                    lines.push(body_line(paragraph, byte..byte + length));
                    byte += length;
                }
            }
            if start == end {
                lines.push(body_line(paragraph, start..end));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::RepositoryInfo;

    fn project(state: ProjectState) -> ProjectSnapshot {
        ProjectSnapshot {
            cwd: "/project".into(),
            state,
            error: None,
            ci: None,
            repository: Some(RepositoryInfo {
                name: "project".into(),
                root: "/project".into(),
                common_dir: "/project/.git".into(),
                git_dir: "/project/.git".into(),
                branch: Some("feature/日本語/very-long-branch".into()),
                head_sha: Some("abcdef012345".into()),
                staged: ChangeSummary {
                    files: 1,
                    insertions: 8,
                    deletions: 3,
                    binary_files: 0,
                },
                unstaged: ChangeSummary::default(),
                untracked_files: 0,
                base_ref: None,
                base_sha: None,
                committed: None,
            }),
        }
    }

    #[test]
    fn trailing_button_prefers_full_geometry_and_keeps_links_outside_its_bounds() {
        let url = "https://github.com/org/repo";
        let mut row = Paragraph::new("Check 文字", Role::Panel).linked(url);
        row.with_refresh(None);
        let button_width = 4;
        assert_eq!(
            row.preferred_width(),
            width(&row.text) + 1 + usize::from(button_width)
        );
        for columns in [button_width * 2 - 1, button_width * 2, 24] {
            let mut lines = Vec::new();
            wrap(std::slice::from_ref(&row), columns, &mut lines);
            let line = &lines[0];
            let (linked_cells, link) = line.link.as_ref().unwrap();
            assert_eq!(link, url);
            assert!(!line.text.contains('\u{f021}'));
            assert!(width(&line.text) <= usize::from(columns));
            if columns < button_width * 2 {
                assert!(line.button.is_none());
            } else {
                let (rect, action) = line.button.as_ref().unwrap();
                assert_eq!(rect.width, button_width);
                assert_eq!(rect.x + rect.width, columns);
                assert!(*linked_cells < rect.x);
                assert_eq!(action, &ButtonAction::Refresh(None));
            }
        }
    }

    #[test]
    fn wrapping_projects_semantic_inks_across_words_and_graphemes() {
        let mut row = Paragraph::new("Changes · ", Role::Muted);
        row.append("界e\u{301}x +8", Role::Success);
        row.append(" −3", Role::Error);
        let rows = [row];
        for columns in [1, 2, 3, 8, 30] {
            let mut lines = Vec::new();
            wrap(&rows, columns, &mut lines);
            assert!(!lines.is_empty());
            for line in &lines {
                assert!(width(&line.text) <= usize::from(columns));
                assert!(!line.text.starts_with('\u{301}'));
                for span in &line.spans {
                    assert!(span.rect.x + span.rect.width <= columns);
                }
            }
            assert!(
                lines
                    .iter()
                    .any(|line| line.spans.iter().any(|span| span.role == Role::Success))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.spans.iter().any(|span| span.role == Role::Error))
            );
        }
        let mut lines = Vec::new();
        wrap(&[Paragraph::new("界e\u{301}x", Role::Panel)], 3, &mut lines);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            ["界e\u{301}", "x"]
        );
        lines.clear();
        wrap(&[Paragraph::new("界a", Role::Panel)], 1, &mut lines);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            ["…", "a"]
        );
    }

    #[test]
    fn project_ink_clips_at_graphemes_without_recoloring_status_or_progress() {
        let mut row = Paragraph::project("界e\u{301}x", Role::Panel, Some(7));
        row.append(" stale", Role::Warning);
        row.right("58%", Role::Info);
        for (columns, expected_width) in [(8, 3), (12, 4), (30, 4)] {
            let mut lines = Vec::new();
            wrap(std::slice::from_ref(&row), columns, &mut lines);
            let line = &lines[0];
            assert_eq!(
                line.projects
                    .iter()
                    .map(|span| (span.rect, span.slot))
                    .collect::<Vec<_>>(),
                [(
                    Rect {
                        x: 0,
                        y: 0,
                        width: expected_width,
                        height: 1
                    },
                    Some(7)
                )]
            );
            for project in &line.projects {
                for status in line
                    .spans
                    .iter()
                    .filter(|span| matches!(span.role, Role::Warning | Role::Info))
                {
                    assert!(
                        project.rect.x + project.rect.width <= status.rect.x
                            || status.rect.x + status.rect.width <= project.rect.x
                    );
                }
            }
        }
    }

    #[test]
    fn refresh_keeps_cached_fact_text_geometry_and_semantic_inks() {
        let ready = project(ProjectState::Ready);
        let mut refreshing = ready.clone();
        refreshing.state = ProjectState::Loading;
        for columns in [1, 3, 8, 24, 40, 80] {
            let render = |project: &ProjectSnapshot| {
                let mut rows = Vec::new();
                project_content(Some(project), true, Some(3), &mut rows);
                let mut lines = Vec::new();
                wrap(&rows, columns, &mut lines);
                lines
            };
            let current = render(&ready);
            let stale = render(&refreshing);
            assert_eq!(current.len(), stale.len());
            assert_eq!(current[0].role, Role::Muted);
            assert_eq!(stale[0].role, Role::Warning);
            for (current, stale) in current[1..].iter().zip(&stale[1..]) {
                assert_eq!(current.text, stale.text);
                assert_eq!(current.role, stale.role);
                assert_eq!(current.spans, stale.spans);
                assert_eq!(
                    current
                        .projects
                        .iter()
                        .map(|span| (span.rect, span.slot))
                        .collect::<Vec<_>>(),
                    stale
                        .projects
                        .iter()
                        .map(|span| (span.rect, span.slot))
                        .collect::<Vec<_>>(),
                );
            }
        }
    }

    #[test]
    fn unavailable_repository_states_never_claim_cached_success_is_current() {
        for state in [
            ProjectState::Loading,
            ProjectState::Error,
            ProjectState::NotRepository,
        ] {
            let mut project = project(state);
            project.error = Some("Git refresh failed\u{1b}\nretry later".into());
            let mut rows = Vec::new();
            project_content(Some(&project), true, None, &mut rows);
            assert!(rows.iter().any(|row| row.text.contains("stale")));
            assert!(
                rows.iter()
                    .any(|row| row.role == Role::Error && row.text.contains("refresh failed"))
            );
            let mut lines = Vec::new();
            wrap(&rows, 40, &mut lines);
            assert!(lines.iter().any(|line| line.text.contains("stale")));
            assert!(
                lines
                    .iter()
                    .all(|line| !line.text.contains('\u{1b}') && !line.text.contains('\n'))
            );
        }
    }

    #[test]
    fn missing_branch_comparison_is_not_zero_changes() {
        let mut project = project(ProjectState::Ready);
        let repository = project.repository.as_mut().unwrap();
        repository.branch = None;
        repository.head_sha = None;
        let mut rows = Vec::new();
        project_content(Some(&project), true, None, &mut rows);
        assert!(rows.iter().any(|row| row.text.contains("no HEAD commit")));
        assert!(
            rows.iter()
                .any(|row| row.text.contains("no suitable local base"))
        );
        assert!(!rows.iter().any(|row| row.text.starts_with("Committed")));
    }
}
